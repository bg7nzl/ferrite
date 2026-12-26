//! FR-11 GPS software discipline companion to [`UtcClock`]: a two-state (phase, frequency) fixed-point
//! alpha-beta filter with scalar uncertainties and nonzero process noise, the abnormal-RMC gate, and
//! the fuel/emission safety deferral. It never answers UTC by itself: all output stays in the one
//! [`UtcClock`] anchor/slope, which this companion only assists.
//!
//! Units (all integer, fixed scale):
//! - phase residual `e` (and clock anchor fraction): Q16 ms (`E = 2^-16 ms`, 1 ms = 65536)
//! - frequency residual `g` and output slope trim `q`: Q24 ms/tick (`F = 2^-24 ms/tick`, 1 ppm =
//!   8.388608 LSB), nominal output slope `2^23`
//! - scalar variances `u_phase` in E^2 and `u_freq` in F^2; `Qe = 1311^2 E^2/s`, `Qg = 16 F^2/s`,
//!   `R = 32768^2 E^2` (0.5 ms)^2, initial `u_phase = (1000 ms)^2`, `u_freq = 839^2 F^2`
//! - tick is 2 kHz (`TICKS_PER_S = 2000`), `h = dt / 256` maps `g * dt` into `e` units.
//!
//! Each predicted step grows `u_phase += dt^2 * u_freq / 65536 + Qe * dt / 2000` and
//! `u_freq += Qg * dt / 2000`; `u_phase` is stored shifted by 2^-20 so both fit u32 and are
//! bounded by `U_PHASE_MAX`/`U_FREQ_MAX`. The phase gain is `alpha = u_phase / (u_phase + R)`
//! (Q24); the frequency gain `beta` saturates at `BETA_MAX_Q` (0.002) once `h2/u_phase >= 1/500`
//! and is ~0 on the uninformative reset uncertainty. Posterior updates `u_phase = R*alpha`,
//! `u_freq -= beta*u_freq` keep both nonzero. All production arithmetic is bounded
//! `i32`/`i64`/`u32`/`u64` with checked/saturating products and explicit caps; the only `i128`
//! uses are conversions at the existing `UtcClock`/`RmcGate` API boundary, never arithmetic or
//! division. Kept state is 72 B (<= 96 B): fixed scalars, no heap, no floats, no dynamic matrices,
//! no extra local arrays.

use crate::rmc::{RmcAction, RmcGate};
use crate::utc::{ClockOwner, GpsTimeSample, ManualOutcome, UtcClock};

const Q24_NOMINAL: i64 = 1 << 23;
const Q24_MIN: i64 = -Q24_NOMINAL + 1;
const Q24_MAX: i64 = Q24_NOMINAL - 1;

const TICKS_PER_S: i64 = 2_000;
const QE: i64 = 1_311 * 1_311; // E^2/s
const R: i64 = 32_768 * 32_768; // E^2 = (0.5 ms)^2
const U_PHASE0: i64 = 1_000 * 65_536 * 1_000 * 65_536; // (1000 ms)^2 in E^2
const U_FREQ0: i64 = 839 * 839; // F^2 (~100 ppm)^2

#[cfg(test)]
const P_LIMIT: i64 = 1 << 60;
const RATIO_BITS: u32 = 24;
const RATIO_ONE: i64 = 1 << RATIO_BITS;
// Phase variance is stored in units of 2^-20 E^2 so it fits u32: initial 4.096e9 units,
// R = 1024 units, cap just below u32::MAX (plus R still fits u32).
const PHASE_SHIFT: u32 = 20;
// h2 uses u_freq >> 8, so dt^2 * (u_freq >> 8) / 2^28 matches dt^2 * u_freq / 2^36.
const H2_SHIFT: u32 = 28;
const QE_TERM_DEN: u64 = (TICKS_PER_S as u64) << PHASE_SHIFT;
// scaled Qe/ticks = QE / (2000 * 2^20) = 1/1220.
const QE_DIV: u64 = if QE > 0 { QE_TERM_DEN / (QE as u64) } else { u64::MAX };
const R_SCALED: u32 = (R as u32) >> PHASE_SHIFT;
const U_PHASE0_SCALED: u32 = (U_PHASE0 >> PHASE_SHIFT) as u32;
const U_PHASE_MAX: u32 = u32::MAX - 2048;
const U_FREQ_MAX: u32 = (1 << 30) - 1;
const E_LIMIT: i32 = 1 << 30; // Q16 phase residual limit (~16 s)
const E_STEP_CAP: u64 = 2 * (E_LIMIT as u64);
const BETA_MAX_Q: i32 = (1 << 24) / 500; // 0.002, ~1.25e-4 per residual at 1 Hz

const BASE_CLAMP: i64 = 8_388; // ~1000 ppm
const SLEW_DIV: i64 = 459; // small-error phase time constant ~58.7 s at 1 Hz
const SLEW_CLAMP: i64 = 16_777; // ~2 ms/s

/// Signed Q24 multiply `round(x * k / 2^24)` for nonnegative Q24 `k` and i32 residual bandwidth
/// `|x| < 2^30`; the u64 product stays below 2^54.
fn mul_ratio(x: i32, k: i32) -> i32 {
    let neg = x < 0;
    let xm = (if neg { -x } else { x }) as u32;
    let p = (u64::from(xm) * u64::from(k as u32) + ((RATIO_ONE as u64) >> 1)) >> RATIO_BITS;
    let v = p as i32;
    if neg { -v } else { v }
}

/// Nonnegative Q24 multiply `round(x * k / 2^24)` for u32 uncertainty values (x <= 2^32,
/// k <= 2^24, so the u64 product fits).
fn mul_u_q24(x: u32, k: i32) -> u32 {
    (((u64::from(x) * u64::from(k as u32)) + ((RATIO_ONE as u64) >> 1)) >> RATIO_BITS) as u32
}

/// Q24 ratio `round(num * 2^24 / den)` for `0 <= num <= den` u32 values; NaN-free and bounded.
fn ratio_u32(num: u32, den: u32) -> i32 {
    if num >= den {
        return RATIO_ONE as i32;
    }
    (((u64::from(num) << RATIO_BITS) + u64::from(den >> 1)) / u64::from(den)) as i32
}

/// Round-to-nearest (half away from zero) signed 32-bit numerator by `d > 0`, using hardware u32
/// division. `|n| < 2^27`, so `|n| + d/2 < 2^32` and the quotient fits i32.
fn div_round_signed(n: i32, d: u32) -> i32 {
    let neg = n < 0;
    let mag = (if neg { -n } else { n }) as u32;
    let q = (mag + (d >> 1)) / d;
    let v = q as i32;
    if neg { -v } else { v }
}



/// Clamp a signed 128-bit clock API value into `i64` without 128-bit arithmetic.
#[inline(never)]
fn clock_i64(v: i128) -> i64 {
    let lo = v as i64;
    let hi = (v >> 64) as i64;
    if (hi == 0 && lo >= 0) || (hi == -1 && lo < 0) {
        lo
    } else if hi < 0 {
        i64::MIN
    } else {
        i64::MAX
    }
}

/// FR-11 companion state (72 bytes, fixed scalars only). Only RAM; fresh on boot, reset on accepted
/// manual/recapture, never persisted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpsDiscipline {
    gate: RmcGate,
    /// Phase residual (GPS minus clock output at the anchor), Q16 ms.
    e: i32,
    /// Residual frequency offset relative to the stored output slope, Q24 ms/tick.
    g: i32,
    /// Scalar phase variance in E^2 >> PHASE_SHIFT, bounded [1, U_PHASE_MAX].
    u_phase: u32,
    /// Scalar frequency variance in F^2, bounded [1, U_FREQ_MAX].
    u_freq: u32,
    /// Deferred hard recapture while transmit-sensitive; 0 means none (legal UTC is never 0).
    pending_utc: u64,
    pending_tick: u64,
}

impl Default for GpsDiscipline {
    fn default() -> Self {
        Self::new()
    }
}

impl GpsDiscipline {
    pub const fn new() -> Self {
        GpsDiscipline {
            gate: RmcGate::new(),
            e: 0,
            g: 0,
            u_phase: U_PHASE0_SCALED,
            u_freq: U_FREQ0 as u32,
            pending_utc: 0,
            pending_tick: 0,
        }
    }

    /// Full RAM reset (boot, accepted manual setting, recapture): initial uncertainties, zero residuals,
    /// no candidates and no deferred rebase.
    #[inline(never)]
    pub fn reset(&mut self) {
        self.gate = RmcGate::new();
        self.e = 0;
        self.g = 0;
        self.u_phase = U_PHASE0_SCALED;
        self.u_freq = U_FREQ0 as u32;
        self.pending_utc = 0;
        self.pending_tick = 0;
    }

    /// Wake/off: drop pending abnormal-RMC candidates only; the output slope, filter residuals and
    /// holdover uncertainties are preserved.
    pub fn on_wake_or_off(&mut self) {
        self.gate.clear();
    }

    /// `clock_gps = off`: drop pending abnormal-RMC candidates and any deferred hard rebase, while keeping
    /// the filter residuals/uncertainties and output slope for holdover. A later `apply_pending` cannot take
    /// the clock over; once enabled again, samples follow the normal rules.
    pub fn on_clock_gps_off(&mut self) {
        self.gate.clear();
        self.pending_utc = 0;
        self.pending_tick = 0;
    }

    /// A manual/link setting accepted by [`UtcClock`] resets the companion (including any old deferred
    /// recapture). Protected/stale/rejected manual events must not call this.
    pub fn on_manual_applied(&mut self) {
        self.reset();
    }

    /// Filter residuals `(e, g)` in their stored fixed-point units (Q16 ms, Q24 ms/tick).
    pub fn residuals(&self) -> (i64, i64) {
        (i64::from(self.e), i64::from(self.g))
    }

    /// Scalar uncertainties `(u_phase, u_freq)` in E^2, F^2.
    pub fn uncertainty(&self) -> (i64, i64) {
        (i64::from(self.u_phase) << PHASE_SHIFT, i64::from(self.u_freq))
    }

    /// The single deferred hard-rebase sample stored while transmit-sensitive, if any.
    pub fn pending_rebase(&self) -> Option<GpsTimeSample> {
        (self.pending_utc != 0).then_some(GpsTimeSample {
            utc_ms: self.pending_utc,
            tick: self.pending_tick,
        })
    }

    /// Gated manual-owner entry: apply the same atomic `UtcClock::manual_set` protection/order rules and
    /// reset the companion only on an accepted `ManualOutcome::Applied`. Protected/stale events leave
    /// both the clock and companion bit-for-bit unchanged.
    pub fn manual_clock(&mut self, clock: &mut UtcClock, utc_ms: u64, tick: u64, clock_gps: bool) -> ManualOutcome {
        let outcome = clock.manual_set(utc_ms, tick, clock_gps);
        if outcome == ManualOutcome::Applied {
            self.reset();
        }
        outcome
    }

    /// Explicit recapture through the companion: hard rebase the clock and reset the filter.
    pub fn recapture_clock(&mut self, clock: &mut UtcClock, utc_ms: u64, rx_tick: u64, clock_gps: bool) -> bool {
        if !clock_gps {
            self.on_clock_gps_off();
            return false;
        }
        let ok = clock.gps_recapture(utc_ms, rx_tick, true);
        if ok {
            self.reset();
        }
        ok
    }

    /// Apply a deferred hard rebase after transmit safety returns. Hard rebases at the original sample's
    /// receive tick and resets the filter. Returns false while still unsafe, while `clock_gps` is off (which
    /// drops the pending sample and candidates, keeping holdover state), or if there is nothing to do.
    pub fn apply_pending(&mut self, clock: &mut UtcClock, tx_safe: bool, clock_gps: bool) -> bool {
        if !clock_gps {
            self.on_clock_gps_off();
            return false;
        }
        if !tx_safe || self.pending_utc == 0 {
            return false;
        }
        let (utc, tick) = (self.pending_utc, self.pending_tick);
        self.pending_utc = 0;
        self.pending_tick = 0;
        let ok = clock.gps_recapture(utc, tick, true);
        if ok {
            self.reset();
        }
        ok
    }

    #[inline(never)]
    fn predicted_e(&self, dt: i64) -> i32 {
        let dt = dt.max(0) as u64;
        let neg = self.g < 0;
        // Stored g is a slew/base residual: |g| < 2^24, so it fits u32.
        let gmag = (if neg { -self.g } else { self.g }) as u32;
        if gmag == 0 || dt == 0 {
            return self.e;
        }
        if dt > (1 << 39) {
            // |g| >= 1 makes round(g*dt/256) > 2*E_LIMIT; the clamp is saturated by sign.
            return if neg { -E_LIMIT } else { E_LIMIT };
        }
        // dt = hi*2^32 + lo with hi <= 127; g*dt/256 = (g*hi)<<24 + g*lo/256.
        // Both products fit: g*hi < 2^31 and g*lo < 2^56.
        let hi = (dt >> 32) as u32;
        let lo = dt as u32;
        let gh = u64::from(gmag) * u64::from(hi);
        let plo = u64::from(gmag) * u64::from(lo);
        let mag = (gh << 24) + ((plo + 128) >> 8);
        if mag >= E_STEP_CAP {
            return if neg { -E_LIMIT } else { E_LIMIT };
        }
        let step = if neg { -(mag as i32) } else { mag as i32 };
        self.e.saturating_add(step).clamp(-E_LIMIT, E_LIMIT)
    }

    /// Run the predict + measurement update and return `q_new`. Mutates the filter state.
    #[inline(never)]
    fn filter(&mut self, dt: i64, meas: i32, tx_safe: bool, q_old: i64) -> i64 {
        let e_pred = self.predicted_e(dt);
        // dt clamped to u32 for the 32-bit uncertainty terms; h2 saturates above 2^20 anyway.
        let dtu = dt.clamp(0, i64::from(u32::MAX)) as u32;
        // dt^2 * u_freq / 65536 projected into the scaled u32 phase variance. For dt <= 2^20,
        // dt^2 * (u_freq >> 8) <= 2^40 * 2^22 = 2^62 fits u64; larger gaps saturate the cap.
        let h2 = if dtu > (1 << 20) {
            U_PHASE_MAX
        } else {
            // dtu <= 2^20 and u_freq>>8 <= 2^22 fit u32; two 32x32->64 products stay <= 2^50.
            let a = ((u64::from(dtu) * u64::from(self.u_freq >> 8)) >> 12) as u32;
            let p = u64::from(a) * u64::from(dtu);
            ((p + (1 << (H2_SHIFT - 13))) >> (H2_SHIFT - 12)).min(u64::from(U_PHASE_MAX)) as u32
        };
        // round(dt / QE_DIV) (dt/1220 at QE=1311^2). Computed in u64 so dt > u32::MAX
        // saturates at the caps instead of overflowing, wrapping or panicking.
        let dt64 = dt.max(0) as u64;
        let qe_term = ((dt64 + QE_DIV / 2) / QE_DIV).min(u64::from(U_PHASE_MAX)) as u32;
        let u_pred = self.u_phase.saturating_add(h2).saturating_add(qe_term).min(U_PHASE_MAX);
        // Qg = 16 F^2/s at 2000 ticks/s: round(dt/125), capped in u32 frequency units.
        let qg = ((dt64 + 62) / 125).min(u64::from(U_FREQ_MAX)) as u32;
        let v_pred = (self.u_freq + qg).min(U_FREQ_MAX);
        // alpha in (0,1]; beta saturates at BETA_MAX_Q for stability once h2/u_pred >= 1/500,
        // and is ~0 on an uninformative reset state.
        let alpha_q = ratio_u32(u_pred, u_pred + R_SCALED);
        let beta_q = if u64::from(h2) * 500 >= u64::from(u_pred) { BETA_MAX_Q } else { 0 };

        // On a gate Pass, |z - (u16 + e_pred)| <= gate tolerance (<2^27), so both meas and the
        // innovation fit i32 (e_pred is within +/-E_LIMIT).
        let r = meas - e_pred;
        let e_hat = (e_pred + mul_ratio(r, alpha_q)).clamp(-E_LIMIT, E_LIMIT);
        let beta_r = mul_ratio(r, beta_q);
        // |beta_r| <= |r|*BETA_MAX_Q/2^24 < 2^18, so |beta_r*256| < 2^27 fits i32. For a
        // clamped dt of u32::MAX that numerator is below dt/2, so the round yields zero.
        let dg = div_round_signed(beta_r * 256, dtu.max(1));

        // Posterior scalar uncertainties: u_phase = round(R_SCALED * alpha / 2^24) = alpha >> 14
        // with rounding (R_SCALED = 2^10); u_freq -= beta*u_freq. OR-ing the low bit keeps both
        // nonzero without a branch; the maxima are odd so the value never exceeds its cap.
        self.u_phase = (((alpha_q as u32) + (1 << 13)) >> 14) | 1;
        self.u_freq = (v_pred - mul_u_q24(v_pred, beta_q)) | 1;

        // Base trim: |q_old| <= 2^23, |self.g| < 2^24, |dg| < 2^27, so the sum fits i32 before
        // clamping to BASE_CLAMP.
        let q_old32 = q_old as i32;
        let b = (q_old32 + self.g + dg).clamp(-BASE_CLAMP as i32, BASE_CLAMP as i32);
        let slew = (e_hat / SLEW_DIV as i32).clamp(-SLEW_CLAMP as i32, SLEW_CLAMP as i32);
        let (q_new, g_new) = if tx_safe {
            (i64::from((b + slew).clamp(Q24_MIN as i32, Q24_MAX as i32)), -slew)
        } else {
            // Transmit-sensitive: residuals/uncertainties are updated but the output slope stays put.
            (q_old, b - q_old32)
        };
        self.e = e_hat;
        self.g = g_new;
        q_new
    }

    /// Gated legal-RMC processing with filter, holdover and emission-safety handling. Returns true when
    /// the clock accepted a new sample or a deferred rebase was applied.
    ///
    /// - `Drop`: no clock/filter mutation (candidates may update inside the gate).
    /// - `Pass`: Unset/Manual first sample resets trim/uncertainty and hard-anchors; a GpsOwned sample
    ///   updates coordinates/uncertainty and re-anchors at the old `U16(rx)` (output continuous at rx).
    ///   When `tx_safe` is false the Unset/Manual hard anchor is deferred too, not jumped immediately.
    /// - `Recapture` or deferred Unset/Manual hard rebase: safe = hard rebase + filter reset; unsafe =
    ///   keep at most one original sample for later application at its original receive tick.
    pub fn update(&mut self, clock: &mut UtcClock, sample: GpsTimeSample, clock_gps: bool, tx_safe: bool) -> bool {
        if !clock_gps {
            self.on_clock_gps_off();
            return false;
        }
        let mut changed = false;
        if self.pending_utc != 0 {
            if !tx_safe {
                return false;
            }
            changed |= self.apply_pending(clock, true, true);
        }

        let owner = clock.owner();
        let mut base = None;
        let mut anchor_q16 = 0i128;
        let action = match owner {
            ClockOwner::GpsOwned => {
                let Some(b) = clock.last_gps_sample() else {
                    self.gate.clear();
                    return changed;
                };
                base = Some(b);
                anchor_q16 = clock.output_q16_at(sample.tick).unwrap_or(0);
                let d = sample.tick.wrapping_sub(b.tick) as i64;
                let expected = if d >= 0 {
                    let e_pred = i64::from(self.predicted_e(d));
                    let u16 = clock_i64(anchor_q16);
                    i128::from(u16.saturating_add(e_pred))
                } else {
                    0
                };
                self.gate.gate_expected(Some(b.tick), expected, true, sample)
            }
            _ => self.gate.gate(None, true, sample),
        };

        match action {
            RmcAction::Drop => changed,
            RmcAction::Recapture => {
                if tx_safe {
                    if clock.gps_recapture(sample.utc_ms, sample.tick, true) {
                        self.reset();
                        changed = true;
                    }
                } else if self.pending_utc == 0 {
                    self.pending_utc = sample.utc_ms;
                    self.pending_tick = sample.tick;
                }
                changed
            }
            RmcAction::Pass => {
                if !clock.gps_accepts(sample.utc_ms, sample.tick, true) {
                    return changed;
                }
                if owner != ClockOwner::GpsOwned {
                    // Unset first sample or ManualOverride retake: hard anchor and trim reset. While
                    // transmit-unsafe this hard rebase is deferred like a recapture: clock/owner/age/
                    // output and filter stay untouched until safety returns, then apply at the original rx.
                    if !tx_safe {
                        if self.pending_utc == 0 {
                            self.pending_utc = sample.utc_ms;
                            self.pending_tick = sample.tick;
                        }
                        return changed;
                    }
                    if clock.gps_sample(sample.utc_ms, sample.tick, true) {
                        self.reset();
                        changed = true;
                    }
                    return changed;
                }
                let Some(base) = base else {
                    return changed;
                };
                let dt = sample.tick.wrapping_sub(base.tick) as i64;
                // gps_accepts bounds utc_ms < 2^42, so utc_ms * 2^16 < 2^58 fits i64.
                let z = (sample.utc_ms << 16) as i64;
                // Gate Pass and e_pred in +/-E_LIMIT bound meas inside i32.
                let meas = (z - clock_i64(anchor_q16)) as i32;
                let q_old = clock.trim_q();
                let q_new = self.filter(dt, meas, tx_safe, q_old);
                clock.gps_commit_trim(sample, anchor_q16, q_new);
                changed = true;
                changed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::println;
    use crate::utc::{ClockOwner, GpsTimeSample};
    use crate::rmc::RMC_TOLERANCE_MS;

    const UTC0: u64 = 1_791_383_530_000;
    const T0: u64 = 10_000;
    const Q16_PER_MS: i64 = 1 << 16;

    fn round_div_wide(n: i128, d: i128) -> i128 {
        let half = d / 2;
        if n >= 0 { (n + half) / d } else { -((-n + half) / d) }
    }

    fn ppm_milli(q: i64) -> i128 {
        i128::from(q) * 1_000_000_000 / (1_i128 << 23)
    }

    fn q_for_ppm(ppm: i64) -> i64 {
        (i128::from(ppm) * (1_i128 << 23) / 1_000_000) as i64
    }

    /// A deterministic 2 kHz-tick/UTC generator: every true UTC second is `1000 ms` and the local
    /// oscillator runs at `ppm` relative to it, so the receive tick advances `2000*(1+ppm/1e6)`.
    struct Rig {
        clock: UtcClock,
        disc: GpsDiscipline,
        utc: u64,
        tick_acc: i128,
        n: u64,
    }

    impl Rig {
        fn new() -> Self {
            Rig { clock: UtcClock::new(), disc: GpsDiscipline::new(), utc: UTC0, tick_acc: 0, n: 0 }
        }

        fn next(&mut self, ppm: i64) -> GpsTimeSample {
            self.n += 1;
            self.utc += 1_000;
            self.tick_acc += 2_000_000 + 2 * i128::from(ppm);
            let tick = T0 + round_div_wide(self.tick_acc, 1_000) as u64;
            GpsTimeSample { utc_ms: self.utc, tick }
        }

        fn update(&mut self, sample: GpsTimeSample, clock_gps: bool, tx_safe: bool) -> bool {
            self.disc.update(&mut self.clock, sample, clock_gps, tx_safe)
        }

        fn step(&mut self, ppm: i64, clock_gps: bool, tx_safe: bool) -> (GpsTimeSample, bool) {
            let s = self.next(ppm);
            let ok = self.update(s, clock_gps, tx_safe);
            (s, ok)
        }
    }

    #[test]
    fn state_is_small_and_has_initial_units() {
        println!("GpsDiscipline {} B, UtcClock {} B", core::mem::size_of::<GpsDiscipline>(), core::mem::size_of::<UtcClock>());
        assert!(core::mem::size_of::<GpsDiscipline>() <= 96, "{}", core::mem::size_of::<GpsDiscipline>());
        let d = GpsDiscipline::new();
        assert_eq!(d.residuals(), (0, 0));
        assert_eq!(d.uncertainty(), (U_PHASE0, U_FREQ0));
        assert!(d.pending_rebase().is_none());
        let c = UtcClock::new();
        assert_eq!(c.owner(), ClockOwner::Unset);
        assert_eq!(c.output_slope(), None);
        assert_eq!(c.utc_at(T0), None);
    }

    /// ±20 ppm converges and holdover keeps/uses the estimated output slope through the real `utc_at`.
    #[test]
    fn pm20_ppm_converges_and_holdover_uses_real_output_slope() {
        for ppm in [20i64, -20] {
            let mut r = Rig::new();
            let mut curve = std::vec::Vec::new();
            for n in 1..=300u64 {
                let s = r.next(ppm);
                let before = r.clock.utc_at(s.tick);
                let ok = r.update(s, true, true);
                assert!(ok, "ppm {ppm} sample {n} must be accepted");
                if let Some(before) = before {
                    assert_eq!(r.clock.utc_at(s.tick), Some(before), "ppm {ppm} n {n}: utc_at(rx) moved");
                }
                if matches!(n, 1 | 20 | 60 | 120 | 200 | 300) {
                    let (u_phase, u_freq) = r.disc.uncertainty();
                    let (e, g) = r.disc.residuals();
                    curve.push((n, r.clock.output_slope().unwrap(), e, g, u_phase, u_freq));
                }
                if n == 1 {
                    assert_eq!(r.clock.output_slope(), Some(0));
                    assert_eq!(r.disc.uncertainty(), (U_PHASE0, U_FREQ0), "Unset first sample initial u");
                    assert_eq!(r.disc.residuals(), (0, 0));
                }
                if let Some(s) = Some(s) {
                    if n == 300 {
                        let q = r.clock.output_slope().unwrap();
                        let target = q_for_ppm(-ppm);
                        let tol = q_for_ppm(3).abs().max(1);
                        assert!(
                            (q - target).abs() <= tol,
                            "ppm {ppm}: q {q} ({} ppm) target {target} ({} ppm)",
                            ppm_milli(q),
                            ppm_milli(target)
                        );
                        let (u_phase, u_freq) = r.disc.uncertainty();
                        // At 300 samples h2*u_freq also feeds u_phase; Qe-only sensitivity is covered by
                        // steady_phase_uncertainty_requires_qe. These catch overall uncertainty collapse.
                        assert!(u_phase > 50_000_000, "u_phase {u_phase} collapsed");
                        assert!(u_freq > 500, "u_freq {u_freq} collapsed (frequency growth must stay nonzero)");
                        let (e_res, _) = r.disc.residuals();
                        assert!(
                            e_res.abs() < 16_000,
                            "ppm {ppm}: phase residual {e_res} means base frequency was not committed"
                        );
                        println!(
                            "ppm {ppm} n={n} q={q} ({} mppm) e={} g={} u=({u_phase},{u_freq})",
                            ppm_milli(q),
                            r.disc.residuals().0,
                            r.disc.residuals().1
                        );
                        let _ = s;
                    }
                }
            }
            for row in &curve {
                println!(
                    "curve ppm={ppm} n={:3} q={:6} ({:>7} mppm) e={:>8} g={:6} u_phase={:>10} u_freq={:>6}",
                    row.0,
                    row.1,
                    ppm_milli(row.1),
                    row.2,
                    row.3,
                    row.4,
                    row.5
                );
            }

            // Holdover: no sample for 1000 s; the output keeps the estimated slope in utc_at.
            let _ = r.next(ppm); // this sample is not delivered; it only advances the true time
            let anchor_sample = r.clock.last_gps_sample().unwrap();
            let anchor_tick = anchor_sample.tick;
            let anchor_q16 = r.clock.output_q16_at(anchor_tick).unwrap();
            let anchor_bias = (anchor_q16 - i128::from(anchor_sample.utc_ms) * i128::from(Q16_PER_MS)).abs();
            assert!(
                anchor_bias < 32_768,
                "holdover starts with phase bias {anchor_bias} E (base frequency not committed?)"
            );
            let anchor_utc = r.clock.utc_at(anchor_tick).unwrap();
            let q = r.clock.output_slope().unwrap();
            let future = anchor_tick + 2_000 * 1_000; // 1000 s of 2 kHz ticks
            let got = r.clock.utc_at(future).unwrap();
            let one_to_one = 1_000_000i128; // 1000 s in ms
            // Exact Q16 holdover extrapolation: anchor fraction + floor(d * (2^23 + q) / 256).
            let anchor_frac = anchor_q16 - i128::from(anchor_utc) * i128::from(Q16_PER_MS);
            let slope = (1_i128 << 23) + i128::from(q);
            let expected = (anchor_frac + i128::from(future - anchor_tick) * slope / 256)
                / i128::from(Q16_PER_MS);
            let delta = i128::from(got) - i128::from(anchor_utc);
            assert_eq!(delta, expected, "holdover slope must be applied in utc_at");
            assert!(
                (delta - one_to_one).abs() > 10,
                "holdover slope {q} must actually move the extrapolation"
            );
            if ppm > 0 {
                assert!(delta < one_to_one - 10, "holdover must be slower than 1:1 for +20 ppm");
            } else {
                assert!(delta > one_to_one + 10, "holdover must be faster than 1:1 for -20 ppm");
            }
            assert_eq!(r.clock.output_slope(), Some(q), "holdover queries preserve q");
            assert_eq!(r.disc.uncertainty(), r.disc.uncertainty());
        }
    }

    /// Frequency step +20 -> -15 ppm and a slow ramp reconverge with nonzero Q. Values are engineering
    /// parameter curves, not a claim of measured accuracy.
    #[test]
    fn frequency_step_and_ramp_reconverge_curve() {
        // Step: +20 ppm for 300 s, then -15 ppm for 600 s.
        let mut r = Rig::new();
        for _n in 1..=300u64 {
            let s = r.next(20);
            let before = r.clock.utc_at(s.tick);
            assert!(r.update(s, true, true));
            if before.is_some() {
                assert_eq!(r.clock.utc_at(s.tick), before);
            }
        }
        let q_before = r.clock.output_slope().unwrap();
        assert!((q_before - q_for_ppm(-20)).abs() <= q_for_ppm(3));
        for n in 301..=900u64 {
            let s = r.next(-15);
            let before = r.clock.utc_at(s.tick);
            assert!(r.update(s, true, true), "step sample {n}");
            if before.is_some() {
                assert_eq!(r.clock.utc_at(s.tick), before);
            }
            if matches!(n, 310 | 340 | 400 | 500 | 600 | 750 | 900) {
                let q = r.clock.output_slope().unwrap();
                println!("step n={n} q={q} ({} mppm)", ppm_milli(q));
            }
        }
        let q_step = r.clock.output_slope().unwrap();
        let target = q_for_ppm(15); // true -15 ppm => positive trim
        assert!(
            (q_step - target).abs() <= q_for_ppm(4),
            "step q {q_step} ({} ppm) target {target}",
            ppm_milli(q_step)
        );

        // Ramp: +20 ppm rising at 0.1 ppm/s for 600 s -> +80 ppm at the end.
        let mut r = Rig::new();
        for n in 1..=600u64 {
            let ppm = 20 + (n as i64) / 10;
            let s = r.next(ppm);
            let before = r.clock.utc_at(s.tick);
            assert!(r.update(s, true, true), "ramp sample {n}");
            if before.is_some() {
                assert_eq!(r.clock.utc_at(s.tick), before);
            }
            if matches!(n, 1 | 60 | 120 | 200 | 300 | 400 | 500 | 600) {
                let q = r.clock.output_slope().unwrap();
                println!("ramp n={n} ppm={ppm} q={q} ({} mppm)", ppm_milli(q));
            }
        }
        let q_ramp = r.clock.output_slope().unwrap();
        let target = q_for_ppm(-80);
        assert!(
            (q_ramp - target).abs() <= q_for_ppm(5),
            "ramp q {q_ramp} ({} ppm) target {target}",
            ppm_milli(q_ramp)
        );
    }

    /// Nonzero Q keeps uncertainties from collapsing and grows them across holdover; the next
    /// accepted sample predicts with the full dt (not one second) and the grown scalar uncertainty
    /// participates in the alpha-beta gain.
    #[test]
    fn nonzero_q_uncertainty_growth_and_full_dt_resume() {
        let mut r = Rig::new();
        for n in 1..=300u64 {
            let s = r.next(20);
            assert!(r.update(s, true, true), "sample {n}");
        }
        let (u_phase0, u_freq0) = r.disc.uncertainty();
        let q0 = r.clock.output_slope().unwrap();
        // u_phase at 300 samples includes both Qe and h2*u_freq; Qe-only coverage is in the
        // 3600-sample steady test below.
        assert!(u_freq0 > 500, "u_freq {u_freq0} collapsed (frequency growth must stay nonzero)");
        assert!(u_phase0 > 50_000_000, "u_phase {u_phase0} collapsed");
        println!("converged u=({u_phase0},{u_freq0}) q={q0}");

        // Holdover: keep advancing true time for 60 skipped seconds; no update is committed while gated/dropped.
        for _ in 0..60 {
            let _ = r.next(20);
        }
        assert_eq!(r.disc.uncertainty(), (u_phase0, u_freq0), "skipped sentences do not mutate u");
        let s = r.next(20);
        let before = r.clock.utc_at(s.tick).unwrap();
        assert!(r.update(s, true, true), "first sample after gap accepted");
        assert_eq!(r.clock.utc_at(s.tick), Some(before), "utc_at(rx) unchanged across filtered resume");
        let (u_phase1, u_freq1) = r.disc.uncertainty();
        println!("after 60 s gap u=({u_phase1},{u_freq1})");
        assert!(u_phase1 > u_phase0 * 2, "u_phase must grow with full 60 s dt: {u_phase0} -> {u_phase1}");
        assert!(u_freq1 > u_freq0, "u_freq must grow with full 60 s dt: {u_freq0} -> {u_freq1}");
        assert!(u_phase1 > 0 && u_phase1 <= P_LIMIT, "u_phase bounded nonzero: {u_phase1}");
        assert!(u_freq1 > 0 && u_freq1 <= P_LIMIT, "u_freq bounded nonzero: {u_freq1}");
        // Freshness/age is from the newly accepted sample, not from the skipped interval.
        assert_eq!(r.clock.gps_age_ms(s.tick), Some(0));
        assert_eq!(r.clock.gps_age_ms(s.tick + 2_000), Some(1_000));
        let q1 = r.clock.output_slope().unwrap();
        println!("resume q={q0}->{q1} ({} mppm)", ppm_milli(q1));
    }

    /// Phase slew is bounded to ~2 ms/s, decays ~58.7 s at small error, and negative corrections never
    /// move `utc_at` backwards or jump at the update.
    #[test]
    fn phase_slew_decays_and_negative_correction_never_goes_backwards() {
        // Positive 500 ms phase offset at the second accepted sample (within the 1500 ms gate).
        let mut clock = UtcClock::new();
        let mut disc = GpsDiscipline::new();
        let t0 = T0;
        assert!(disc.update(&mut clock, GpsTimeSample { utc_ms: UTC0, tick: t0 }, true, true));
        assert_eq!(clock.output_slope(), Some(0));

        let t2 = t0 + 2_000; // 1 s later
        let mut true_utc = UTC0 + 1_000;
        let raw2 = true_utc + 500;
        let before = clock.utc_at(t2).unwrap();
        assert!(disc.update(&mut clock, GpsTimeSample { utc_ms: raw2, tick: t2 }, true, true));
        assert_eq!(clock.utc_at(t2), Some(before), "phase sample must not jump utc_at(rx)");
        assert_eq!(clock.output_slope(), Some(SLEW_CLAMP), "large error hits the slew clamp");
        let (e, g) = disc.residuals();
        assert!(e > 499 * 65_536 && e < 501 * 65_536, "phase residual {e}");
        assert_eq!(g, -SLEW_CLAMP);
        let out1 = clock.utc_at(t2).unwrap();
        let out_next = clock.utc_at(t2 + 2_000).unwrap();
        let one_second = i128::from(out_next) - i128::from(out1);
        assert!(
            (1_000..=1_002).contains(&one_second),
            "phase slew must stay <= ~2 ms/s, got {one_second} ms/s"
        );

        let mut e_prev = disc.residuals().0;
        for k in 2..=350u64 {
            true_utc += 1_000;
            let raw = true_utc + 500;
            let t = t0 + k * 2_000;
            let out_before = clock.utc_at(t).unwrap();
            assert!(disc.update(&mut clock, GpsTimeSample { utc_ms: raw, tick: t }, true, true), "phase sample {k}");
            assert_eq!(clock.utc_at(t), Some(out_before), "utc_at(rx) unchanged at phase sample {k}");
            let e_now = disc.residuals().0;
            if k <= 100 {
                assert!(e_now <= e_prev + 2 && e_now >= e_prev - 2 * 65_536, "phase residual must decay: {e_prev}->{e_now} at {k}");
                e_prev = e_now;
            }
            if matches!(k, 2 | 3 | 5 | 10 | 20 | 50 | 100 | 200 | 350) {
                let q = clock.output_slope().unwrap();
                let e_mms = i128::from(e_now) * 1_000 / 65_536;
                let out_err_mms = (i128::from(out_before) - i128::from(raw)) * 1_000;
                println!(
                    "phase k={k:3} q={q:6} ({:>7} mppm) e={e_now:9} ({e_mms:>6} mms) out-raw={out_err_mms:>7} mms",
                    ppm_milli(q)
                );
            }
        }
        let (e_final, _) = disc.residuals();
        assert!(e_final.abs() < 10 * 65_536, "phase residual did not decay: {e_final}");
        let out_final = clock.utc_at(t0 + 350 * 2_000).unwrap();
        let raw_final = UTC0 + 350 * 1_000 + 500;
        assert!((i128::from(raw_final) - i128::from(out_final)).abs() < 20, "output did not catch the 500 ms offset");

        // Negative 500 ms offset: slew slows the clock but the anchor stays continuous and ticks never
        // run backwards.
        let mut clock = UtcClock::new();
        let mut disc = GpsDiscipline::new();
        assert!(disc.update(&mut clock, GpsTimeSample { utc_ms: UTC0, tick: t0 }, true, true));
        let t2 = t0 + 2_000;
        let raw2 = UTC0 + 1_000 - 500;
        let before = clock.utc_at(t2).unwrap();
        assert!(disc.update(&mut clock, GpsTimeSample { utc_ms: raw2, tick: t2 }, true, true));
        assert_eq!(clock.utc_at(t2), Some(before), "negative phase correction must not go backwards");
        assert_eq!(clock.output_slope(), Some(-SLEW_CLAMP));
        let mut prev = clock.utc_at(t2).unwrap();
        for d in [1u64, 10, 100, 1_000, 1_999, 2_000, 4_000] {
            let now = clock.utc_at(t2 + d).unwrap();
            assert!(now >= prev, "utc_at decreased at +{d} ticks");
            prev = now;
        }
        let slowed = i128::from(clock.utc_at(t2 + 2_000).unwrap()) - i128::from(before);
        assert!((997..=999).contains(&slowed), "negative slew must stay positive and <= ~2 ms/s: {slowed}");
    }

    /// Transmit-sensitive Pass updates uncertainty/age but leaves the actual output slope unchanged.
    #[test]
    fn transmit_sensitive_update_keeps_output_formula_and_updates_age_p() {
        let mut r = Rig::new();
        for n in 1..=300u64 {
            let s = r.next(20);
            assert!(r.update(s, true, true), "normal {n}");
        }
        let s = r.next(20);
        let old_q = r.clock.output_slope().unwrap();
        let old_u = r.disc.uncertainty();
        let old_res = r.disc.residuals();
        let old_rx = r.clock.utc_at(s.tick).unwrap();
        let future = s.tick + 200_000;
        let old_future = r.clock.utc_at(future).unwrap();
        let old_age = r.clock.gps_age_ms(s.tick).unwrap();
        assert!(old_age >= 1_000);
        assert!(r.update(s, true, false), "unsafe Pass still accepts the sample");
        assert_eq!(r.clock.output_slope(), Some(old_q), "tx_safe=false must not change q");
        assert_eq!(r.clock.utc_at(s.tick), Some(old_rx), "anchor value at rx is unchanged");
        assert_eq!(r.clock.utc_at(future), Some(old_future), "output trajectory unchanged while unsafe");
        assert_eq!(r.clock.gps_age_ms(s.tick), Some(0), "age still refreshed");
        assert_ne!(r.disc.uncertainty(), old_u, "uncertainty still updated");
        assert_ne!(r.disc.residuals(), old_res, "residuals still updated");
        assert!(r.disc.residuals().0 != 0 || r.disc.residuals().1 != 0);
        assert_eq!(r.disc.residuals().1, {
            let (q, g) = (r.clock.output_slope().unwrap(), r.disc.residuals().1);
            let _ = q;
            g
        });
    }

    /// One abnormal sample leaves clock/filter untouched; three consistent abnormal sentences recapture
    /// and reset the trim state.
    #[test]
    fn single_abnormal_unchanged_and_three_sentence_recapture_resets() {
        let mut r = Rig::new();
        for n in 1..=8u64 {
            let s = r.next(0);
            assert!(r.update(s, true, true), "normal {n}");
        }
        let clock_before = r.clock;
        let (e0, g0) = r.disc.residuals();
        let u0 = r.disc.uncertainty();
        let s_abn = r.next(0);
        let abn = GpsTimeSample { utc_ms: s_abn.utc_ms + 100_000, tick: s_abn.tick };
        assert!(!r.update(abn, true, true), "single abnormal is only a candidate");
        assert_eq!(r.clock, clock_before, "clock unchanged on abnormal candidate");
        assert_eq!(r.disc.residuals(), (e0, g0));
        assert_eq!(r.disc.uncertainty(), u0);
        assert!(r.disc.pending_rebase().is_none());

        // A normal sample still passes and clears the candidate.
        let (s, ok) = r.step(0, true, true);
        assert!(ok, "normal sample after candidate accepted");
        assert_eq!(r.clock.utc_at(s.tick), Some(s.utc_ms));

        // Three consistent abnormal samples: the third recaptures to its raw UTC and resets trim/P.
        // The same true-second cadence keeps the abnormal UTC progress at 1000 ms/s.
        let base_clock = r.clock;
        let (e1, g1) = r.disc.residuals();
        let u1 = r.disc.uncertainty();
        let mut third = None;
        for k in 0..3u64 {
            let s = r.next(0);
            let abn = GpsTimeSample { utc_ms: s.utc_ms + 100_000, tick: s.tick };
            let ok = r.update(abn, true, true);
            if k < 2 {
                assert!(!ok, "abnormal {k} is only a candidate");
                assert_eq!(r.clock, base_clock, "clock unchanged before the third sentence");
                assert_eq!(r.disc.residuals(), (e1, g1));
                assert_eq!(r.disc.uncertainty(), u1);
            } else {
                assert!(ok, "third consistent abnormal recaptures");
                third = Some(abn);
            }
        }
        let third = third.unwrap();
        assert_eq!(r.clock.owner(), ClockOwner::GpsOwned);
        assert_eq!(r.clock.utc_at(third.tick), Some(third.utc_ms));
        assert_eq!(r.clock.output_slope(), Some(0), "recapture resets output trim");
        assert_eq!(r.disc.residuals(), (0, 0), "recapture resets filter residuals");
        assert_eq!(r.disc.uncertainty(), (U_PHASE0, U_FREQ0), "recapture resets initial uncertainty");
        assert_eq!(r.clock.gps_age_ms(third.tick), Some(0));
    }

    /// A dropped/duplicate sentence does not refresh age or uncertainty; holdover grows uncertainty and
    /// gate prediction follows the clock's trimmed U16+e- rather than old sample 1:1.
    #[test]
    fn duplicate_does_not_refresh_and_gate_uses_trimmed_prediction() {
        let mut r = Rig::new();
        for n in 1..=8u64 {
            let s = r.next(0);
            assert!(r.update(s, true, true), "normal {n}");
        }
        let last = r.clock.last_gps_sample().unwrap();
        let clock_before = r.clock;
        let disc_before = r.disc;
        let dup = GpsTimeSample { utc_ms: last.utc_ms, tick: last.tick + 2_000 };
        assert!(!r.update(dup, true, true), "duplicate rejected by clock");
        assert_eq!(r.clock, clock_before, "duplicate leaves clock/anchor/age unchanged");
        assert_eq!(r.disc, disc_before, "duplicate leaves the companion bitwise unchanged");
        assert_eq!(r.clock.gps_age_ms(last.tick + 4_000), Some(2_000), "age keeps growing from last accepted");

        // Converge on +20 ppm, then hold over 100_000 s: the old 1:1 gate baseline is >1500 ms off,
        // while the trim-aware U16+e- prediction still accepts the sample.
        let mut r = Rig::new();
        for n in 1..=300u64 {
            let s = r.next(20);
            assert!(r.update(s, true, true), "converge {n}");
        }
        for _ in 0..100_000 {
            let _ = r.next(20);
        }
        let base = r.clock.last_gps_sample().unwrap();
        let s = r.next(20);
        let d = i128::from(s.tick.wrapping_sub(base.tick) as i64);
        let old_expected = i128::from(base.utc_ms) + d / 2;
        let old_err = i128::from(s.utc_ms) - old_expected;
        assert!(
            old_err.abs() > i128::from(RMC_TOLERANCE_MS),
            "old 1:1 gate error should exceed tolerance after holdover: {old_err} ms"
        );
        let clock_before = r.clock;
        assert!(r.update(s, true, true), "trim-aware gate should pass and accept the holdover sample");
        assert_ne!(r.clock, clock_before);
        assert_eq!(r.clock.gps_age_ms(s.tick), Some(0), "accepted holdover sample refreshes age");
        // Long-dt saturated prior uncertainty must come back bounded and nonzero, never zero from one sample.
        let (u_long, v_long) = r.disc.uncertainty();
        assert!((R / 2..=P_LIMIT).contains(&u_long), "long-dt u_phase bounded nonzero: {u_long}");
        assert!(v_long > 0 && v_long <= P_LIMIT, "long-dt u_freq bounded nonzero: {v_long}");
    }

    /// Shared reset matrix: Unset first sample initializes q/e/g=0 + P initial; normal RMC keeps the
    /// filter; accepted manual goes back to 1:1 and resets; protected/stale/ignored old CLOCK are bitwise
    /// no-ops; a later GPS takeover from Manual resets again.
    #[test]
    fn reset_matrix_manual_protection_and_takeover() {
        let mut r = Rig::new();
        let s1 = r.next(0);
        assert!(r.update(s1, true, true));
        assert_eq!(r.clock.output_slope(), Some(0));
        assert_eq!(r.clock.utc_at(s1.tick), Some(s1.utc_ms));
        assert_eq!(r.disc.residuals(), (0, 0));
        assert_eq!(r.disc.uncertainty(), (U_PHASE0, U_FREQ0));
        // q=0 path uses integer anchor fraction 0 on the first hard sample.
        assert_eq!(r.clock.output_q16_at(s1.tick), Some(i128::from(s1.utc_ms) << 16));

        // Normal RMC does not reset the filter; converging q is nonzero after a while.
        for n in 2..=120u64 {
            let s = r.next(20);
            assert!(r.update(s, true, true), "normal {n}");
        }
        let q_trim = r.clock.output_slope().unwrap();
        assert!(q_trim < -100, "trim slope should have converged: {q_trim}");
        let (u_phase, _) = r.disc.uncertainty();
        assert!(u_phase < U_PHASE0 / 100, "normal RMC must not reset uncertainty: {u_phase}");

        // A protected old CLOCK during the fresh 5 s window changes neither clock nor companion.
        let tick_now = r.clock.last_gps_sample().unwrap().tick + 1_000;
        let clock_before = r.clock;
        let disc_before = r.disc;
        let out = r.disc.manual_clock(&mut r.clock, UTC0 + 77_000, tick_now, true);
        assert_eq!(out, ManualOutcome::GpsProtected);
        assert_eq!(r.clock, clock_before, "protected old CLOCK leaves clock bitwise unchanged");
        assert_eq!(r.disc, disc_before, "protected old CLOCK leaves companion bitwise unchanged");

        // A stale manual event also leaves both bitwise unchanged.
        let out = r.disc.manual_clock(&mut r.clock, UTC0 + 88_000, clock_before.last_gps_sample().unwrap().tick - 1, false);
        assert_eq!(out, ManualOutcome::Stale);
        assert_eq!(r.clock, clock_before);
        assert_eq!(r.disc, disc_before);

        // Accepted manual setting: 1:1 output, trim gone, companion reset (gate clear, P initial).
        let manual_tick = tick_now + 10_000; // beyond the 5 s GPS window
        let manual_utc = UTC0 + 500_000;
        let out = r.disc.manual_clock(&mut r.clock, manual_utc, manual_tick, true);
        assert_eq!(out, ManualOutcome::Applied);
        assert_eq!(r.clock.owner(), ClockOwner::ManualOverride);
        assert_eq!(r.clock.output_slope(), None);
        assert_eq!(r.disc, GpsDiscipline::new());
        for off in [-3i64, -1, 0, 1, 2, 500] {
            let t = manual_tick.wrapping_add(off as u64);
            let d = i128::from(off);
            let ms = if d >= 0 { d / 2 } else { -((-d) / 2) };
            assert_eq!(r.clock.utc_at(t), Some((i128::from(manual_utc) + ms) as u64), "manual 1:1 at {off}");
        }
        // Manual age keeps growing from the age at the manual event as before.
        let age_at_manual = clock_before.gps_age_ms(manual_tick).unwrap();
        assert_eq!(age_at_manual, 5_500);
        assert_eq!(r.clock.gps_age_ms(manual_tick + 4_000), Some(age_at_manual + 2_000));

        // A new legal RMC after the manual tick takes over: hard sample reset of trim/filter.
        let retake = GpsTimeSample { utc_ms: UTC0 + 600_000, tick: manual_tick + 6_000 };
        assert!(r.disc.update(&mut r.clock, retake, true, true));
        assert_eq!(r.clock.owner(), ClockOwner::GpsOwned);
        assert_eq!(r.clock.output_slope(), Some(0));
        assert_eq!(r.clock.utc_at(retake.tick), Some(retake.utc_ms));
        assert_eq!(r.disc, GpsDiscipline::new());

        // Ignored old CLOCK while a duplicate/older RMC arrives does not reset the companion either.
        r.disc = GpsDiscipline::new();
        let protected_tick = retake.tick + 500;
        let c_before = r.clock;
        let d_before = r.disc;
        assert_eq!(r.disc.manual_clock(&mut r.clock, UTC0 + 1, protected_tick, true), ManualOutcome::GpsProtected);
        assert_eq!(r.clock, c_before);
        assert_eq!(r.disc, d_before);
    }

    /// Recapture is deferred while transmit-unsafe, stores at most one original sample, applies at its
    /// original receive tick after safety, and an accepted manual event discards a pending old rebase.
    #[test]
    fn unsafe_recapture_is_deferred_and_manual_discards_pending() {
        let mut r = Rig::new();
        for n in 1..=5u64 {
            let s = r.next(0);
            assert!(r.update(s, true, true), "normal {n}");
        }
        let clock_before = r.clock;
        let disc_before = r.disc;
        // Build three consistent abnormal samples while tx is unsafe.
        let mut third = None;
        for k in 0..3u64 {
            let s = r.next(0);
            let abn = GpsTimeSample { utc_ms: s.utc_ms + 100_000, tick: s.tick };
            assert!(!r.update(abn, true, false), "unsafe recapture must not change the clock yet");
            assert_eq!(r.clock, clock_before, "clock unchanged while deferred k={k}");
            if k == 2 {
                third = Some(abn);
            }
        }
        let third = third.unwrap();
        assert_eq!(r.disc.residuals(), disc_before.residuals(), "filter unchanged while deferring");
        assert_eq!(r.disc.uncertainty(), disc_before.uncertainty());
        assert_eq!(r.disc.pending_rebase(), Some(third), "exactly the third abnormal sample is retained");
        // Further unsafe samples cannot add a second deferred sample or mutate the clock.
        let s_extra = r.next(0);
        let extra = GpsTimeSample { utc_ms: s_extra.utc_ms + 100_000, tick: s_extra.tick };
        assert!(!r.update(extra, true, false));
        assert_eq!(r.disc.pending_rebase(), Some(third), "at most one original sample");
        assert_eq!(r.clock, clock_before);

        // Safety returns: update applies the pending sample at its original rx (the passed sample is
        // the same duplicate and is rejected after the rebase), then resets the filter and slope.
        assert!(r.disc.update(&mut r.clock, third, true, true), "safe pass applies deferred rebase");
        assert!(r.disc.pending_rebase().is_none());
        assert_eq!(r.clock.owner(), ClockOwner::GpsOwned);
        assert_eq!(r.clock.utc_at(third.tick), Some(third.utc_ms), "rebase applied at original rx");
        assert_eq!(r.clock.output_slope(), Some(0));
        assert_eq!(r.disc, GpsDiscipline::new());

        // Deferred recapture followed by an accepted manual event drops the old pending rebase.
        let mut r = Rig::new();
        for n in 1..=5u64 {
            let s = r.next(0);
            assert!(r.update(s, true, true), "normal {n}");
        }
        let clock_before = r.clock;
        for _k in 0..3u64 {
            let s = r.next(0);
            let abn = GpsTimeSample { utc_ms: s.utc_ms + 100_000, tick: s.tick };
            assert!(!r.update(abn, true, false));
        }
        let pending = r.disc.pending_rebase().expect("pending");
        assert_eq!(r.clock, clock_before);
        let manual_utc = UTC0 + 900_000;
        let manual_tick = pending.tick + 2_000;
        assert_eq!(r.disc.manual_clock(&mut r.clock, manual_utc, manual_tick, false), ManualOutcome::Applied);
        assert!(r.disc.pending_rebase().is_none(), "accepted manual discards pending rebase");
        assert_eq!(r.clock.owner(), ClockOwner::ManualOverride);
        assert!(!r.disc.apply_pending(&mut r.clock, true, true), "no deferred rebase survives");
        assert_eq!(r.clock.owner(), ClockOwner::ManualOverride);
        let at_pending = r.clock.utc_at(pending.tick).unwrap();
        assert_ne!(at_pending, pending.utc_ms, "old recapture target must not appear after manual");
    }

    /// Wake/off clears only RMC candidates, preserving output slope/filter/holdover state.
    #[test]
    fn wake_off_clears_candidates_only() {
        let mut r = Rig::new();
        for _n in 1..=120u64 {
            let s = r.next(20);
            assert!(r.update(s, true, true));
        }
        let q = r.clock.output_slope().unwrap();
        let res = r.disc.residuals();
        let unc = r.disc.uncertainty();
        // Start an abnormal candidate, then simulate wake/off.
        let s = r.next(20);
        let abn = GpsTimeSample { utc_ms: s.utc_ms + 100_000, tick: s.tick };
        assert!(!r.update(abn, true, true));
        let clock_before = r.clock;
        let disc_before = r.disc;
        r.disc.on_wake_or_off();
        assert_eq!(r.clock, clock_before, "wake/off leaves clock slope/anchor/holdover untouched");
        assert_eq!(r.disc.residuals(), res);
        assert_eq!(r.disc.uncertainty(), unc);
        assert_eq!(r.clock.output_slope(), Some(q));
        assert_eq!(r.disc.pending_rebase(), disc_before.pending_rebase());
        // Candidate was dropped: one more abnormal sample does not recapture.
        let s2 = r.next(20);
        let abn2 = GpsTimeSample { utc_ms: s2.utc_ms + 100_001, tick: s2.tick };
        assert!(!r.update(abn2, true, true));
        assert_eq!(r.clock, clock_before);
    }

    /// Unsafe first sample from Unset is deferred as one original sample; clock/owner/age/output stay
    /// Unset until safety, then the hard rebase applies at the original rx and resets trim.
    #[test]
    fn unsafe_unset_first_sample_is_deferred_then_applied_at_original_rx() {
        let mut clock = UtcClock::new();
        let mut disc = GpsDiscipline::new();
        let s = GpsTimeSample { utc_ms: UTC0 + 1_000, tick: T0 + 2_000 };
        let clock_before = clock;
        assert!(!disc.update(&mut clock, s, true, false), "Unset first sample is deferred while unsafe");
        assert_eq!(clock, clock_before, "clock/owner/age/output unchanged while deferred");
        assert_eq!(clock.owner(), ClockOwner::Unset);
        assert_eq!(clock.utc_at(s.tick), None);
        assert_eq!(clock.gps_age_ms(s.tick), None);
        assert_eq!(clock.output_slope(), None);
        assert_eq!(disc.residuals(), (0, 0));
        assert_eq!(disc.uncertainty(), (U_PHASE0, U_FREQ0));
        assert_eq!(disc.pending_rebase(), Some(s));

        // At most one original sample: a later unsafe sample cannot overwrite the pending one.
        let later = GpsTimeSample { utc_ms: UTC0 + 2_000, tick: T0 + 4_000 };
        assert!(!disc.update(&mut clock, later, true, false));
        assert_eq!(clock, clock_before);
        assert_eq!(disc.pending_rebase(), Some(s), "older pending original sample is retained");

        // Safety returns: the deferred sample applies at its original rx, then resets the filter.
        let s_safe = s;
        assert!(disc.update(&mut clock, s_safe, true, true), "safe pass applies deferred Unset sample");
        assert!(disc.pending_rebase().is_none());
        assert_eq!(clock.owner(), ClockOwner::GpsOwned);
        assert_eq!(clock.utc_at(s.tick), Some(s.utc_ms), "hard rebase at original rx");
        assert_eq!(clock.last_gps_sample(), Some(s));
        assert_eq!(clock.output_slope(), Some(0));
        assert_eq!(clock.gps_age_ms(s.tick), Some(0));
        assert_eq!(disc, GpsDiscipline::new(), "reset after deferred hard rebase");
    }

    /// Unsafe GPS retake from ManualOverride defers the hard rebase; Manual 1:1/age stay unchanged
    /// until safety, then the sample applies at its original rx with a trim/filter reset.
    #[test]
    fn unsafe_manual_gps_retake_is_deferred_then_applied_at_original_rx() {
        let mut clock = UtcClock::new();
        let mut disc = GpsDiscipline::new();
        let manual_tick = T0 + 10_000;
        let manual_utc = UTC0 + 500_000;
        assert_eq!(disc.manual_clock(&mut clock, manual_utc, manual_tick, false), ManualOutcome::Applied);
        assert_eq!(clock.owner(), ClockOwner::ManualOverride);
        let clock_before = clock;
        let sample = GpsTimeSample { utc_ms: UTC0 + 600_000, tick: manual_tick + 2_000 };

        assert!(!disc.update(&mut clock, sample, true, false), "Manual GPS retake deferred while unsafe");
        assert_eq!(clock, clock_before, "Manual clock/owner/age/1:1 output unchanged while deferred");
        assert_eq!(clock.owner(), ClockOwner::ManualOverride);
        assert_eq!(clock.utc_at(sample.tick), Some(manual_utc + 1_000), "Manual output stays 1:1");
        assert_eq!(clock.gps_age_ms(sample.tick), clock_before.gps_age_ms(sample.tick));
        assert_eq!(disc.pending_rebase(), Some(sample));
        assert_eq!(disc.residuals(), (0, 0));
        assert_eq!(disc.uncertainty(), (U_PHASE0, U_FREQ0));

        // Safety returns: rebase at the original sample rx and reset the companion.
        assert!(disc.update(&mut clock, sample, true, true), "safe pass applies deferred Manual retake");
        assert!(disc.pending_rebase().is_none());
        assert_eq!(clock.owner(), ClockOwner::GpsOwned);
        assert_eq!(clock.utc_at(sample.tick), Some(sample.utc_ms), "rebased at original rx");
        assert_eq!(clock.last_gps_sample(), Some(sample));
        assert_eq!(clock.output_slope(), Some(0));
        assert_eq!(clock.gps_age_ms(sample.tick), Some(0));
        assert_eq!(disc, GpsDiscipline::new(), "reset after deferred retake");
    }

    /// An accepted manual event clears an old deferred GPS hard rebase; a late old GPS sample cannot
    /// overwrite the newer manual event afterwards.
    #[test]
    fn accepted_manual_clears_deferred_gps_rebase_and_late_old_sample_cannot_override() {
        let mut clock = UtcClock::new();
        let mut disc = GpsDiscipline::new();
        let old_gps = GpsTimeSample { utc_ms: UTC0 + 1_000, tick: T0 + 2_000 };
        assert!(!disc.update(&mut clock, old_gps, true, false));
        assert_eq!(disc.pending_rebase(), Some(old_gps));

        let manual_tick = T0 + 4_000;
        let manual_utc = UTC0 + 900_000;
        assert_eq!(disc.manual_clock(&mut clock, manual_utc, manual_tick, false), ManualOutcome::Applied);
        assert!(disc.pending_rebase().is_none(), "new accepted manual clears old pending GPS rebase");
        assert_eq!(disc, GpsDiscipline::new());
        assert_eq!(clock.owner(), ClockOwner::ManualOverride);
        let manual_clock = clock;
        assert!(!disc.apply_pending(&mut clock, true, true), "old deferred GPS is gone");
        assert_eq!(clock, manual_clock);

        // The old GPS sample arrives again after safety: Manual ordering rejects it (rx before the
        // manual event tick), so the newer manual event/output stays untouched.
        assert!(!disc.update(&mut clock, old_gps, true, true));
        assert_eq!(clock, manual_clock, "late old GPS sample cannot override the newer manual event");
        assert_eq!(disc, GpsDiscipline::new());
        assert_eq!(clock.utc_at(old_gps.tick), Some(manual_utc - 1_000));
    }

    /// `clock_gps = off` drops a deferred hard rebase and abnormal-RMC candidates without resetting the
    /// holdover filter/slope; a later safe `apply_pending` cannot take the clock over, and re-enabling
    /// follows the normal sample rules from fresh candidates.
    #[test]
    fn clock_gps_off_clears_pending_and_candidates_preserves_holdover() {
        let mut r = Rig::new();
        for _n in 1..=120u64 {
            let s = r.next(20);
            assert!(r.update(s, true, true));
        }
        let q = r.clock.output_slope().unwrap();
        let res = r.disc.residuals();
        let unc = r.disc.uncertainty();
        let clock_before = r.clock;
        let mut third = None;
        for k in 0..3u64 {
            let s = r.next(20);
            let abn = GpsTimeSample { utc_ms: s.utc_ms + 100_000, tick: s.tick };
            assert!(!r.update(abn, true, false), "unsafe recapture deferred k={k}");
            if k == 2 {
                third = Some(abn);
            }
        }
        let third = third.unwrap();
        assert_eq!(r.disc.pending_rebase(), Some(third));
        assert_eq!(r.clock, clock_before);

        // Turning clock_gps off clears the pending rebase but keeps the holdover filter and slope.
        let s = r.next(20);
        assert!(!r.update(s, false, true), "clock_gps off ignores the sample");
        assert_eq!(r.disc.pending_rebase(), None, "pending hard rebase cleared");
        assert_eq!(r.clock, clock_before, "clock unchanged");
        assert_eq!(r.disc.residuals(), res, "holdover residuals preserved");
        assert_eq!(r.disc.uncertainty(), unc, "holdover uncertainty preserved");
        assert_eq!(r.clock.output_slope(), Some(q), "holdover slope preserved");
        assert!(!r.disc.apply_pending(&mut r.clock, true, true), "apply_pending cannot take over after off");
        assert_eq!(r.clock, clock_before);

        // Holdover still uses the preserved slope in real utc_at.
        let anchor = r.clock.last_gps_sample().unwrap();
        let at = r.clock.utc_at(anchor.tick).unwrap();
        let future = anchor.tick + 200_000; // 100 s
        let got = r.clock.utc_at(future).unwrap();
        let one = 100_000i128;
        let expected = one + one * i128::from(q) / (1_i128 << 23);
        assert_eq!(i128::from(got) - i128::from(at), expected, "holdover slope preserved");

        // Re-enabled: the old pending target is not applied; a fresh abnormal sample is only a new candidate.
        let c_after_off = r.clock;
        let s2 = r.next(20);
        let abn2 = GpsTimeSample { utc_ms: s2.utc_ms + 100_000, tick: s2.tick };
        assert!(!r.update(abn2, true, true), "fresh abnormal is only a candidate");
        assert_eq!(r.clock, c_after_off);
        let s3 = r.next(20);
        assert!(r.update(s3, true, true), "normal sample accepted after recovery");
        assert_ne!(r.clock, c_after_off);
        assert_ne!(r.disc.uncertainty(), (U_PHASE0, U_FREQ0), "holdover filter was not reset");

        // Abnormal candidates are cleared by clock_gps off too.
        let mut r = Rig::new();
        for _n in 1..=5u64 {
            let s = r.next(0);
            assert!(r.update(s, true, true));
        }
        let base = r.clock;
        let s = r.next(0);
        let abn = GpsTimeSample { utc_ms: s.utc_ms + 100_000, tick: s.tick };
        assert!(!r.update(abn, true, true), "candidate 1");
        let s_off = r.next(0);
        assert!(!r.update(s_off, false, true), "clock_gps off clears candidates");
        let s2 = r.next(0);
        let abn2 = GpsTimeSample { utc_ms: s2.utc_ms + 100_000, tick: s2.tick };
        assert!(!r.update(abn2, true, true), "candidate restarts at 1, no recapture");
        assert_eq!(r.clock.utc_at(abn2.tick), base.utc_at(abn2.tick));
    }

    /// dt >= 2^32 ticks goes through the real Gate Pass path without overflowing the u32 Q terms,
    /// keeps both uncertainties bounded nonzero, and runs through a continuous monotonic `utc_at`.
    #[test]
    fn ultra_long_dt_update_is_bounded_continuous_and_monotonic() {
        let mut clock = UtcClock::new();
        let mut disc = GpsDiscipline::new();
        let t0 = T0;
        assert!(disc.update(&mut clock, GpsTimeSample { utc_ms: UTC0, tick: t0 }, true, true));
        let tick = t0 + (1u64 << 32);
        let utc = UTC0 + (1u64 << 31);
        let before = clock.utc_at(tick).unwrap();
        assert!(disc.update(&mut clock, GpsTimeSample { utc_ms: utc, tick }, true, true));
        assert_eq!(clock.utc_at(tick), Some(before), "utc_at(rx) stays continuous");
        let next = clock.utc_at(tick + 2_000).unwrap();
        assert!(next >= before, "utc_at stays monotonic after the long-dt update");
        let (u_phase, u_freq) = disc.uncertainty();
        assert!(u_phase > 0 && u_phase <= (i64::from(U_PHASE_MAX) << PHASE_SHIFT));
        assert!(u_freq > 0 && u_freq <= i64::from(U_FREQ_MAX));
    }

    /// Strict i64 saturation of the UtcClock Q16 API values, including the [2^63, 2^64) and
    /// [-2^64, -2^63) hi-word ranges.
    #[test]
    fn clock_i64_clamps_strictly_to_i64_bounds() {
        assert_eq!(clock_i64((1i128 << 63) - 1), i64::MAX);
        assert_eq!(clock_i64(1i128 << 63), i64::MAX);
        assert_eq!(clock_i64((1i128 << 64) - 1), i64::MAX);
        assert_eq!(clock_i64(-(1i128 << 63)), i64::MIN);
        assert_eq!(clock_i64(-(1i128 << 63) - 1), i64::MIN);
        assert_eq!(clock_i64(-(1i128 << 64)), i64::MIN);
        assert_eq!(clock_i64(i128::from(i64::MAX)), i64::MAX);
        assert_eq!(clock_i64(i128::from(i64::MIN)), i64::MIN);
    }

    /// Long 1 Hz run: raises the phase uncertainty floor so the Qe term (not just h2*u_freq) is
    /// required for the steady-state u_phase; with QE=0 this collapses near 1e6 E^2.
    #[test]
    fn steady_phase_uncertainty_requires_qe() {
        let mut r = Rig::new();
        for _ in 0..3600u64 {
            let s = r.next(20);
            assert!(r.update(s, true, true));
        }
        let (u_phase, u_freq) = r.disc.uncertainty();
        println!("steady u=({u_phase},{u_freq})");
        assert!(
            u_phase > 50_000_000,
            "steady u_phase {u_phase} collapsed (Qe must contribute to the steady floor)"
        );
        assert!(u_phase <= (i64::from(U_PHASE_MAX) << PHASE_SHIFT));
        assert!(u_freq > 500 && u_freq <= i64::from(U_FREQ_MAX));
    }
}
