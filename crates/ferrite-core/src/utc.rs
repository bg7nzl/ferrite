//! The radio's one UTC clock service (FR-5, FR-9, FR-10): its RAM state, the GPS protection and manual
//! override state machine, and the unified `utc_at(tick)` reading. Pure `no_std`, integer only and no
//! allocation; every state change is an explicit event carrying its monotonic 2000 Hz `u64` tick.
//!
//! The UTC clock is a single Q16 millisecond anchor extrapolated with a Q24 ms/tick slope. While
//! `GpsOwned` the 40 bits that manual mode uses for its age hold a 24-bit signed slope trim and the
//! 16-bit sub-millisecond anchor fraction; `ManualOverride` keeps the original 1:1 age meaning and
//! `Unset` keeps them cleared. The state is RAM only: it is never stored or read from flash. The
//! external `GpsDiscipline` companion estimates the slope/phase residual and only drives this service.

use crate::rmc::{RmcAction, RmcGate};

/// Ticks in one millisecond: embassy-time's TMR3 tick is 2 kHz (0.5 ms).
pub const TICKS_PER_MS: u64 = 2;
/// FR-5: a fresh valid RMC keeps the GPS protection window for this long after its receive tick.
pub const GPS_GUARD_MS: u64 = 5_000;
/// [`GPS_GUARD_MS`] in monotonic ticks.
pub const GPS_GUARD_TICKS: u64 = GPS_GUARD_MS * TICKS_PER_MS;

// Packed RAM state: 16 bytes of metadata + one u64 anchor tick = 24 bytes.
// bits 0..42 anchor UTC ms; 42..84 last accepted GPS UTC ms; 84..86 owner; 86..126 age at manual (ms).
const UTC_BITS: u32 = 42;
const UTC_MASK: u64 = (1 << UTC_BITS) - 1;
const NO_UTC: u64 = UTC_MASK;
const LAST_LO_BITS: u32 = 22;
const LAST_LO_MASK: u64 = (1 << LAST_LO_BITS) - 1;
const LAST_HI_BITS: u32 = UTC_BITS - LAST_LO_BITS; // 20
const LAST_HI_MASK: u64 = (1 << LAST_HI_BITS) - 1;
const AGE_BITS: u32 = 40;
const AGE_MASK: u64 = (1 << AGE_BITS) - 1;
const OWNER_HI_SHIFT: u32 = LAST_HI_BITS; // 20
const AGE_HI_SHIFT: u32 = OWNER_HI_SHIFT + 2; // 22

// GpsOwned reuse of the 40 manual-age bits: low 24 = signed Q24 output slope, high 16 = Q16 anchor
// sub-millisecond fraction. ManualOverride uses the same 40 bits as the age at the manual event.
const Q16_PER_MS: i128 = 1 << 16;
const Q24_NOMINAL: i64 = 1 << 23;
const Q24_MIN: i64 = -(1 << 23) + 1; // total slope (Q24_NOMINAL + q) stays strictly positive
const Q24_MAX: i64 = (1 << 23) - 1;
const TRIM_Q_BITS: u32 = 24;
const TRIM_Q_MASK: u64 = (1 << TRIM_Q_BITS) - 1;
const TRIM_FRAC_MASK: u64 = (1 << 16) - 1;

fn trunc_div(n: i128, d: i128) -> i128 {
    if n >= 0 { n / d } else { -((-n) / d) }
}

/// FR-5 clock ownership. `Unset` has no clock; `GpsOwned` is owned by legal RMC time samples (also while
/// its anchor is extrapolated in holdover); `ManualOverride` is a manual/link setting and suppresses any
/// retained GPS holdover until the next new legal RMC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClockOwner {
    #[default]
    Unset,
    GpsOwned,
    ManualOverride,
}

impl ClockOwner {
    const fn code(self) -> u64 {
        match self {
            ClockOwner::Unset => 0,
            ClockOwner::GpsOwned => 1,
            ClockOwner::ManualOverride => 2,
        }
    }
}

/// A legal RMC time sample: UTC milliseconds and the monotonic tick of the sentence's `$` first byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpsTimeSample {
    pub utc_ms: u64,
    pub tick: u64,
}

/// One consistent reading of the clock at a monotonic tick (FR-5/FR-10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockSnapshot {
    /// A UTC clock exists (its source is not `Unset`).
    pub valid: bool,
    pub owner: ClockOwner,
    /// Link `CLOCK` source byte: 0 none, 1 GPS-owned, 2 manual/set.
    pub source: u8,
    /// FR-10: `utc_at(tick)` at this tick.
    pub utc_ms: Option<u64>,
    /// Age of the last accepted legal RMC time report, in milliseconds (None: none ever).
    pub gps_age_ms: Option<u64>,
    /// FR-5: within the 5 s GPS protection window and `clock_gps` is on.
    pub protected: bool,
}

/// What a manual/link setting did at its event tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualOutcome {
    /// The time was accepted: the clock and owner are now `ManualOverride`.
    Applied,
    /// FR-5/FR-7: `clock_gps` is on and the last legal RMC is younger than 5 s: no clock change, no manual
    /// ownership, no trim reset. The old 4-byte `CLOCK` still answers Ok for compatibility.
    GpsProtected,
    /// A manual event older (by its own monotonic tick) than the clock's current anchor: a late old event
    /// never overwrites a newer GPS or manual state. Nothing changes.
    Stale,
}

/// The unified RAM-only UTC clock service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtcClock {
    /// Low metadata word: anchor UTC ms in bits 0..42, low 22 bits of the last GPS UTC at 42..64.
    lo: u64,
    /// High metadata word: high 20 bits of last GPS UTC, owner (2 bits), age at manual (40 bits).
    hi: u64,
    /// Monotonic tick of the anchor (the legal RMC receive tick when GPS-owned, or the manual event tick).
    anchor_tick: u64,
}

impl Default for UtcClock {
    fn default() -> Self {
        Self::new()
    }
}

impl UtcClock {
    pub const fn new() -> Self {
        // NO_UTC in the last-GPS field marks "no legal RMC seen yet".
        let lo = (NO_UTC & LAST_LO_MASK) << UTC_BITS;
        let hi = (NO_UTC >> LAST_LO_BITS) & LAST_HI_MASK;
        UtcClock { lo, hi, anchor_tick: 0 }
    }

    /// Start again with no clock (tests and a fresh App; FR-10 state is RAM only).
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    fn anchor_utc(&self) -> Option<u64> {
        let v = self.lo & UTC_MASK;
        (v != 0).then_some(v)
    }

    fn set_anchor_bits(&mut self, utc_ms: u64) {
        self.lo = (self.lo & !UTC_MASK) | (utc_ms & UTC_MASK);
    }

    fn last_gps_utc(&self) -> u64 {
        ((self.lo >> UTC_BITS) & LAST_LO_MASK) | ((self.hi & LAST_HI_MASK) << LAST_LO_BITS)
    }

    fn set_last_gps_utc(&mut self, utc_ms: u64) {
        self.lo = (self.lo & !(LAST_LO_MASK << UTC_BITS)) | ((utc_ms & LAST_LO_MASK) << UTC_BITS);
        self.hi = (self.hi & !LAST_HI_MASK) | ((utc_ms >> LAST_LO_BITS) & LAST_HI_MASK);
    }

    fn owner_raw(&self) -> ClockOwner {
        match (self.hi >> OWNER_HI_SHIFT) & 3 {
            1 => ClockOwner::GpsOwned,
            2 => ClockOwner::ManualOverride,
            _ => ClockOwner::Unset,
        }
    }

    fn set_owner(&mut self, owner: ClockOwner) {
        self.hi = (self.hi & !(3 << OWNER_HI_SHIFT)) | (owner.code() << OWNER_HI_SHIFT);
    }

    fn age_at_manual(&self) -> u64 {
        (self.hi >> AGE_HI_SHIFT) & AGE_MASK
    }

    fn set_age_at_manual(&mut self, age_ms: u64) {
        self.hi = (self.hi & !(AGE_MASK << AGE_HI_SHIFT)) | (age_ms.min(AGE_MASK) << AGE_HI_SHIFT);
    }

    pub(crate) fn trim_q(&self) -> i64 {
        let raw = (self.hi >> AGE_HI_SHIFT) & TRIM_Q_MASK;
        if raw & (1 << (TRIM_Q_BITS - 1)) != 0 {
            raw as i64 - (1 << TRIM_Q_BITS)
        } else {
            raw as i64
        }
    }

    fn trim_frac(&self) -> u16 {
        ((self.hi >> (AGE_HI_SHIFT + TRIM_Q_BITS)) & TRIM_FRAC_MASK) as u16
    }

    fn set_trim(&mut self, q: i64, frac: u16) {
        let q = q.clamp(Q24_MIN, Q24_MAX);
        let raw = (q as u64 & TRIM_Q_MASK) | (u64::from(frac) & TRIM_FRAC_MASK) << TRIM_Q_BITS;
        self.hi = (self.hi & !(AGE_MASK << AGE_HI_SHIFT)) | ((raw & AGE_MASK) << AGE_HI_SHIFT);
    }

    /// Current GPS-owned output slope trim in Q24 ms/tick (None outside `GpsOwned`).
    pub fn output_slope(&self) -> Option<i64> {
        (self.owner() == ClockOwner::GpsOwned).then(|| self.trim_q())
    }

    /// Current owner (`Unset` when there is no clock).
    pub fn owner(&self) -> ClockOwner {
        if self.anchor_utc().is_none() { ClockOwner::Unset } else { self.owner_raw() }
    }

    /// Link `CLOCK` source: 0 none, 1 GPS-owned, 2 manual.
    pub fn source(&self) -> u8 {
        match self.owner() {
            ClockOwner::Unset => 0,
            ClockOwner::GpsOwned => 1,
            ClockOwner::ManualOverride => 2,
        }
    }

    /// Q16 UTC value before integer-ms truncation. `GpsOwned` uses the Q16 anchor fraction and Q24
    /// slope: `A16 + floor((t - ta) * (2^23 + q) / 256)`. `ManualOverride` is the original 1:1 ms
    /// extrapolation. Tick differences use wrapping-safe signed math (i128 for the product).
    pub(crate) fn output_q16_at(&self, tick: u64) -> Option<i128> {
        let utc = self.anchor_utc()?;
        let d = tick.wrapping_sub(self.anchor_tick) as i64 as i128;
        let a16 = i128::from(utc) * Q16_PER_MS;
        if self.owner() == ClockOwner::GpsOwned {
            let slope = i128::from(Q24_NOMINAL) + i128::from(self.trim_q());
            let delta = (d * slope).div_euclid(256); // floor, as specified
            Some(a16 + i128::from(self.trim_frac()) + delta)
        } else {
            let ms = trunc_div(d, i128::from(TICKS_PER_MS));
            Some((i128::from(utc) + ms) * Q16_PER_MS)
        }
    }

    /// Unified UTC integer-ms reading at `tick`, `None` while `Unset`. The Q16 output is truncated
    /// toward zero relative to the integer anchor ms, which keeps q=0 exactly identical to the old
    /// 1:1 tick formula on both sides of the anchor; the Q16 slope is always positive.
    pub fn utc_at(&self, tick: u64) -> Option<u64> {
        let utc = self.anchor_utc()?;
        let u16 = self.output_q16_at(tick)?;
        let ms = trunc_div(u16 - i128::from(utc) * Q16_PER_MS, Q16_PER_MS);
        if ms >= 0 {
            Some(utc.saturating_add(ms.min(i128::from(u64::MAX)) as u64))
        } else {
            Some(utc.saturating_sub((-ms).min(i128::from(u64::MAX)) as u64))
        }
    }

    /// GPS-owned sample acceptance rule (same ordering/duplicate/ownership checks as [`Self::gps_sample`])
    /// without mutating the clock; `GpsDiscipline` uses it before committing a filtered update.
    pub(crate) fn gps_accepts(&self, utc_ms: u64, rx_tick: u64, clock_gps: bool) -> bool {
        if !clock_gps || utc_ms == 0 || utc_ms >= NO_UTC {
            return false;
        }
        let last = self.last_gps_utc();
        let owner = self.owner();
        if owner == ClockOwner::GpsOwned && (rx_tick.wrapping_sub(self.anchor_tick) as i64) < 0 {
            return false;
        }
        if owner == ClockOwner::ManualOverride {
            if (rx_tick.wrapping_sub(self.anchor_tick) as i64) < 0 {
                return false;
            }
            if last != NO_UTC && utc_ms == last {
                return false;
            }
        } else if last != NO_UTC && utc_ms <= last {
            return false;
        }
        true
    }

    /// Commit a filtered GPS sample: re-anchor the output at `anchor_q16` (the old output at the
    /// sample's receive tick), store the raw sample UTC/receive tick and the new signed Q24 slope.
    pub(crate) fn gps_commit_trim(&mut self, sample: GpsTimeSample, anchor_q16: i128, q: i64) {
        let a16 = anchor_q16.max(0);
        let ms = a16.div_euclid(Q16_PER_MS);
        let frac = (a16 - ms * Q16_PER_MS) as u16;
        let int = ms.clamp(1, i128::from(UTC_MASK - 1)) as u64;
        self.set_last_gps_utc(sample.utc_ms);
        self.set_anchor_bits(int);
        self.anchor_tick = sample.tick;
        self.set_age_at_manual(0); // clears the trim region before writing the new values
        self.set_owner(ClockOwner::GpsOwned);
        self.set_trim(q, frac);
    }

    fn age_since(tick: u64, then: u64) -> u64 {
        let d = tick.wrapping_sub(then) as i64;
        if d > 0 { d as u64 / TICKS_PER_MS } else { 0 }
    }

    /// FR-5/FR-10 fresh GPS age from the last accepted legal RMC's receive tick, never from extrapolated
    /// time or a position fix. In `ManualOverride` it keeps growing from the age at the manual event.
    pub fn gps_age_ms(&self, tick: u64) -> Option<u64> {
        if self.last_gps_utc() == NO_UTC {
            return None;
        }
        match self.owner() {
            ClockOwner::Unset => None,
            ClockOwner::GpsOwned => Some(Self::age_since(tick, self.anchor_tick)),
            ClockOwner::ManualOverride => {
                let age = self.age_at_manual().saturating_add(Self::age_since(tick, self.anchor_tick));
                Some(age)
            }
        }
    }

    /// FR-5 GPS protection window at `tick`: only while `clock_gps` is on and a legal RMC report is
    /// younger than 5 s.
    pub fn protected(&self, tick: u64, clock_gps: bool) -> bool {
        clock_gps && self.gps_age_ms(tick).is_some_and(|age| age < GPS_GUARD_MS)
    }

    /// FR-5/FR-10 one consistent snapshot at `tick`.
    pub fn snapshot(&self, tick: u64, clock_gps: bool) -> ClockSnapshot {
        let valid = self.anchor_utc().is_some();
        ClockSnapshot {
            valid,
            owner: self.owner(),
            source: self.source(),
            utc_ms: self.utc_at(tick),
            gps_age_ms: self.gps_age_ms(tick),
            protected: self.protected(tick, clock_gps),
        }
    }

    /// The last accepted GPS-owned sample baseline `(utc_ms, rx_tick)` (read only; None while no GPS
    /// sample has been accepted or the clock is not GPS-owned).
    pub fn last_gps_sample(&self) -> Option<GpsTimeSample> {
        if self.owner() != ClockOwner::GpsOwned {
            return None;
        }
        let utc = self.last_gps_utc();
        (utc != NO_UTC).then_some(GpsTimeSample { utc_ms: utc, tick: self.anchor_tick })
    }

    /// FR-9 explicit re-capture: accept `utc_ms` at `rx_tick` as the new GPS time base even when it is
    /// older than the last accepted GPS UTC. Still requires legal UTC, `clock_gps` on, a new UTC (not the
    /// current duplicate) and non-regressing RX against the clock's current anchor.
    pub fn gps_recapture(&mut self, utc_ms: u64, rx_tick: u64, clock_gps: bool) -> bool {
        if !clock_gps || utc_ms == 0 || utc_ms >= NO_UTC {
            return false;
        }
        if self.owner() != ClockOwner::Unset && (rx_tick.wrapping_sub(self.anchor_tick) as i64) < 0 {
            return false;
        }
        let last = self.last_gps_utc();
        if last != NO_UTC && utc_ms == last {
            return false;
        }
        self.set_last_gps_utc(utc_ms);
        self.set_anchor_bits(utc_ms);
        self.anchor_tick = rx_tick;
        self.set_age_at_manual(0);
        self.set_owner(ClockOwner::GpsOwned);
        true
    }

    /// FR-9 gated legal RMC entry: an `RmcGate` outside this clock holds only pending abnormal-jump
    /// candidates; the long-term accepted state stays here. Normal samples go through [`UtcClock::gps_sample`];
    /// the third consistent abnormal sample goes through [`UtcClock::gps_recapture`].
    pub fn gps_sample_gated(&mut self, gate: &mut RmcGate, utc_ms: u64, rx_tick: u64, clock_gps: bool) -> bool {
        if !clock_gps {
            gate.clear();
            return false;
        }
        if utc_ms == 0 || utc_ms >= NO_UTC {
            return false;
        }
        let baseline = self.last_gps_sample();
        match gate.gate(baseline, true, GpsTimeSample { utc_ms, tick: rx_tick }) {
            RmcAction::Pass => self.gps_sample(utc_ms, rx_tick, true),
            RmcAction::Recapture => self.gps_recapture(utc_ms, rx_tick, true),
            RmcAction::Drop => false,
        }
    }

    /// A legal RMC time report `(utc_ms, rx_tick)` (FR-5/FR-9/FR-10). Returns true when it became the new
    /// GPS time sample and ownership is `GpsOwned`. Duplicate or older UTC/tick samples are ignored
    /// (idempotent, no freshness refresh); a sample older than an accepted manual event is too late to take
    /// over. With `clock_gps` off GPS time is ignored: it neither takes ownership nor refreshes freshness.
    pub fn gps_sample(&mut self, utc_ms: u64, rx_tick: u64, clock_gps: bool) -> bool {
        if !clock_gps || utc_ms == 0 || utc_ms >= NO_UTC {
            return false;
        }
        let last = self.last_gps_utc();
        let owner = self.owner();
        // Non-monotonic receive order is an old sample (the anchor carries its receive tick).
        if owner == ClockOwner::GpsOwned && (rx_tick.wrapping_sub(self.anchor_tick) as i64) < 0 {
            return false;
        }
        // Manual override: only a new RMC received at or after the manual event may take the clock back.
        // An explicit resync may correct even to an older UTC than the pre-manual GPS sample (bounded jump),
        // but the exact same UTC re-sent is still a duplicate and cannot take over.
        if owner == ClockOwner::ManualOverride {
            if (rx_tick.wrapping_sub(self.anchor_tick) as i64) < 0 {
                return false;
            }
            if last != NO_UTC && utc_ms == last {
                return false;
            }
        } else if last != NO_UTC && utc_ms <= last {
            // GPS-owned/unset path: duplicate or older UTC is ignored without refreshing freshness.
            return false;
        }
        self.set_last_gps_utc(utc_ms);
        self.set_anchor_bits(utc_ms);
        self.anchor_tick = rx_tick;
        self.set_age_at_manual(0);
        self.set_owner(ClockOwner::GpsOwned);
        true
    }

    /// A manual/manual-like setting at `tick` (FR-5/FR-6/FR-7). Protected while GPS is fresh and enabled;
    /// otherwise accepted into `ManualOverride`. Rejected events change nothing (including no trim reset).
    pub fn manual_set(&mut self, utc_ms: u64, tick: u64, clock_gps: bool) -> ManualOutcome {
        // An event older than the current anchor is out of order: it cannot replace a newer GPS or manual
        // state. Equal ticks keep the event order (GPS is applied before link input on one pass, and a fresh
        // GPS at the same tick still protects below).
        if self.owner() != ClockOwner::Unset && (tick.wrapping_sub(self.anchor_tick) as i64) < 0 {
            return ManualOutcome::Stale;
        }
        if self.protected(tick, clock_gps) {
            return ManualOutcome::GpsProtected;
        }
        let age = self.gps_age_ms(tick).unwrap_or(0);
        self.set_anchor_bits(utc_ms);
        self.anchor_tick = tick;
        self.set_age_at_manual(age);
        self.set_owner(ClockOwner::ManualOverride);
        ManualOutcome::Applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 10_000; // 5 s boot ticks
    const UTC0: u64 = 1_791_383_530_000; // 7 Oct 2026 14:32:10.000 UTC

    fn tick(ms: u64) -> u64 {
        T0 + ms * TICKS_PER_MS
    }

    #[test]
    fn unset_has_no_time_source_or_age() {
        let c = UtcClock::new();
        assert_eq!(c.owner(), ClockOwner::Unset);
        assert_eq!(c.source(), 0);
        assert_eq!(c.utc_at(tick(0)), None);
        assert_eq!(c.gps_age_ms(tick(0)), None);
        let s = c.snapshot(tick(0), true);
        assert!(!s.valid && s.utc_ms.is_none() && !s.protected && s.source == 0);
    }

    #[test]
    fn gps_owns_and_anchor_is_stable() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0 + 900, tick(0), true));
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
        assert_eq!(c.source(), 1);
        assert_eq!(c.utc_at(tick(0)), Some(UTC0 + 900));
        assert_eq!(c.utc_at(tick(1)), Some(UTC0 + 901));
        assert_eq!(c.utc_at(tick(250)), Some(UTC0 + 900 + 250));
        assert_eq!(c.gps_age_ms(tick(1_000)), Some(1_000));
        let s = c.snapshot(tick(1_000), true);
        assert!(s.valid && s.owner == ClockOwner::GpsOwned && s.source == 1 && s.utc_ms == Some(UTC0 + 1900));
        assert!(s.protected && s.gps_age_ms == Some(1_000));
    }

    #[test]
    fn protection_window_is_five_seconds_and_clock_gps_gated() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, tick(0), true));
        // Strictly less than 5 s protects.
        assert!(c.protected(tick(4_999), true));
        // Exactly 5 s does not.
        assert!(!c.protected(tick(5_000), true));
        // clock_gps off never protects.
        assert!(!c.protected(tick(1), false));
        assert_eq!(c.manual_set(UTC0 + 1_000, tick(1), true), ManualOutcome::GpsProtected);
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
        assert_eq!(c.utc_at(tick(1)), Some(UTC0 + 1));
        // Outside the window manual is accepted and takes ownership.
        assert_eq!(c.manual_set(UTC0 + 5_000, tick(5_000), true), ManualOutcome::Applied);
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        assert_eq!(c.source(), 2);
        assert_eq!(c.utc_at(tick(5_000)), Some(UTC0 + 5_000));
        assert_eq!(c.utc_at(tick(5_250)), Some(UTC0 + 5_250));
    }

    #[test]
    fn manual_age_keeps_growing_from_the_manual_event() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, tick(0), true));
        assert_eq!(c.manual_set(UTC0 + 20_000, tick(6_000), true), ManualOutcome::Applied);
        assert_eq!(c.gps_age_ms(tick(6_000)), Some(6_000));
        assert_eq!(c.gps_age_ms(tick(7_250)), Some(7_250), "age continues from the last RMC tick");
        assert!(!c.protected(tick(7_250), true));
    }

    #[test]
    fn clock_gps_off_manual_always_applies_and_rmc_does_not_take() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, tick(0), true));
        // With clock_gps off, manual is accepted even inside the window.
        let manual = UTC0 + 1_234;
        assert_eq!(c.manual_set(manual, tick(100), false), ManualOutcome::Applied);
        assert_eq!((c.owner(), c.source()), (ClockOwner::ManualOverride, 2));
        // A new legal RMC while clock_gps is off does not take the clock or refresh freshness.
        assert!(!c.gps_sample(UTC0 + 2_000, tick(1_000), false));
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        assert_eq!(c.utc_at(tick(1_000)), Some(manual + 900));
        assert_eq!(c.gps_age_ms(tick(1_000)), Some(1_000));
        assert!(!c.protected(tick(1_000), false));
    }

    #[test]
    fn manual_rejects_while_protected_and_changes_nothing() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, tick(0), true));
        let before = c;
        assert_eq!(c.manual_set(UTC0 + 99_000, tick(1_000), true), ManualOutcome::GpsProtected);
        assert_eq!(c, before, "protected manual is a no-op");
        assert_eq!(c.gps_age_ms(tick(1_000)), Some(1_000), "freshness still from RMC");
    }

    #[test]
    fn manual_override_is_retaken_only_by_a_new_later_rmc() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, tick(0), true));
        assert_eq!(c.manual_set(UTC0 + 50_000, tick(6_000), true), ManualOutcome::Applied);
        assert_eq!(c.source(), 2);
        // Retained GPS extrapolation never overwrites manual.
        assert_eq!(c.utc_at(tick(8_000)), Some(UTC0 + 52_000));
        // A late old RMC (received before the manual event) cannot take back even if processed now.
        assert!(!c.gps_sample(UTC0 + 6_000, tick(5_999), true));
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        // Duplicate of the last accepted UTC also cannot take back.
        assert!(!c.gps_sample(UTC0, tick(7_000), true));
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        // A new legal RMC received after the manual event takes over (explicit resync, bounded).
        assert!(c.gps_sample(UTC0 + 8_000, tick(8_000), true));
        assert_eq!((c.owner(), c.source()), (ClockOwner::GpsOwned, 1));
        assert_eq!(c.utc_at(tick(8_000)), Some(UTC0 + 8_000));
        assert_eq!(c.gps_age_ms(tick(8_500)), Some(500));
    }

    #[test]
    fn manual_retake_allows_an_older_utc_but_still_rejects_same_utc_duplicate() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, tick(0), true));
        assert_eq!(c.manual_set(UTC0 + 100_000, tick(6_000), true), ManualOutcome::Applied);
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        // Same UTC re-sent after the manual event is a duplicate: still no takeover.
        assert!(!c.gps_sample(UTC0, tick(7_000), true));
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        // A new legal RMC received at/after the manual tick may be older than the old GPS UTC (explicit
        // resync after a bad source or long manual run): it takes over with a bounded correction.
        let resync = UTC0 - 5_000;
        assert!(c.gps_sample(resync, tick(8_000), true));
        assert_eq!((c.owner(), c.source()), (ClockOwner::GpsOwned, 1));
        assert_eq!(c.utc_at(tick(8_000)), Some(resync));
        assert_eq!(c.gps_age_ms(tick(8_250)), Some(250));
        // The resynced UTC becomes the new ordering floor; a still-older sample is gated again.
        assert!(!c.gps_sample(resync - 1, tick(9_000), true));
        assert_eq!(c.utc_at(tick(9_000)), Some(resync + 1_000));
    }

    #[test]
    fn duplicate_old_and_non_monotonic_samples_are_idempotent() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0 + 500, tick(10), true));
        let before = c;
        assert!(!c.gps_sample(UTC0 + 500, tick(20), true), "same utc duplicate");
        assert_eq!(c, before, "duplicate leaves anchor and freshness untouched");
        assert_eq!(c.gps_age_ms(tick(30)), Some(20));
        assert!(!c.gps_sample(UTC0 + 400, tick(30), true), "older utc");
        assert_eq!(c, before);
        assert!(!c.gps_sample(UTC0 + 1_500, tick(9), true), "non-monotonic rx tick");
        assert_eq!(c, before);
        // Next legal second accepted, cross-midnight and all.
        assert!(c.gps_sample(UTC0 + 1_500, tick(1_000), true));
        assert_eq!(c.utc_at(tick(1_000)), Some(UTC0 + 1_500));
        assert_eq!(c.gps_age_ms(tick(1_250)), Some(250));
    }

    #[test]
    fn wake_reset_does_not_refresh_freshness_or_retake() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, tick(0), true));
        assert_eq!(c.manual_set(UTC0 + 100_000, tick(6_000), true), ManualOutcome::Applied);
        // Simulate a module wake/reset with no legal RMC: nothing changes, age keeps growing.
        let age_t = tick(60_000);
        assert_eq!(c.gps_age_ms(age_t), Some(60_000));
        assert!(!c.protected(age_t, true));
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        assert_eq!(c.utc_at(age_t), Some(UTC0 + 154_000));
        // No sample means no takeover; only a legal sample later does.
        assert!(c.gps_sample(UTC0 + 60_000, age_t, true));
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
    }

    #[test]
    fn prefix_tick_bits_wrap_safe_and_extrapolation_is_signed() {
        let mut c = UtcClock::new();
        let t0 = u64::MAX - 100;
        assert!(c.gps_sample(UTC0, t0, true));
        assert_eq!(c.utc_at(t0), Some(UTC0));
        assert_eq!(c.utc_at(t0 - 100), Some(UTC0 - 50));
        let t1 = t0.wrapping_add(200); // crosses the u64 wrap
        assert!(c.gps_sample(UTC0 + 150, t1, true));
        assert_eq!(c.gps_age_ms(t1), Some(0));
        assert_eq!(c.gps_age_ms(t1.wrapping_add(100)), Some(50));
    }

    #[test]
    fn fixed_internal_delay_only_and_no_house_steps() {
        // Parse a real RMC sentence through the NMEA parser: .900 must be preserved as 900 ms.
        let body = "GNRMC,143210.900,A,4525.2950,N,07541.8600,W,12.6,87.3,071026,,,A,V";
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        let line = std::format!("${body}*{sum:02X}\r\n");
        let mut nmea = crate::gps::Nmea::new();
        for b in line.bytes() {
            nmea.feed(b);
        }
        let utc_ms = nmea.rmc_utc_ms().expect("legal RMC time");
        assert_eq!(utc_ms, 1_791_383_530_900, "fractional ms parsed, not truncated");
        // First byte receive tick; the module's internal delay D (not observable from RMC) is the only fixed
        // residual. Querying at arbitrary ticks (including across a 500 ms boundary) has no sub-second or house
        // stair-step: reference = sample + D + elapsed; utc_at = sample + elapsed; difference is always D.
        let rx_tick = 20_000u64;
        let d_ms = 37u64;
        let mut clock = UtcClock::new();
        assert!(clock.gps_sample(utc_ms, rx_tick, true));
        for offset_ms in [0u64, 1, 47, 499, 500, 501, 999, 1_000, 1_234, 5_000] {
            let t = rx_tick + offset_ms * TICKS_PER_MS;
            let reference = utc_ms + d_ms + offset_ms;
            let got = clock.utc_at(t).unwrap();
            assert_eq!(reference - got, d_ms, "fixed D only at +{offset_ms} ms");
        }
    }

    #[test]
    fn older_manual_events_are_stale_and_newer_events_win() {
        let mut c = UtcClock::new();
        // GPS anchor at tick(0); an older manual event is stale even when the clock is not fresh.
        assert!(c.gps_sample(UTC0, tick(0), true));
        assert_eq!(c.manual_set(UTC0 + 50_000, tick(6_000), true), ManualOutcome::Applied);
        assert_eq!((c.owner(), c.source()), (ClockOwner::ManualOverride, 2));
        let manual = c;
        // A late manual event from before the applied one changes nothing.
        assert_eq!(c.manual_set(UTC0 + 1, tick(5_999), true), ManualOutcome::Stale);
        assert_eq!(c, manual);
        // A legal GPS sample later takes over; older manual events stay stale.
        assert!(c.gps_sample(UTC0 + 8_000, tick(8_000), true));
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
        let gps = c;
        assert_eq!(c.manual_set(UTC0 + 99_000, tick(7_999), true), ManualOutcome::Stale);
        assert_eq!(c, gps);
        // Outside the GPS window a newer manual event applies; a newer GPS sample still takes back.
        assert_eq!(c.manual_set(UTC0 + 100_000, tick(13_000), true), ManualOutcome::Applied);
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        assert!(c.gps_sample(UTC0 + 110_000, tick(14_000), true));
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
    }

    #[test]
    fn size_is_small_and_const_new() {
        assert!(core::mem::size_of::<UtcClock>() <= 24, "{}", core::mem::size_of::<UtcClock>());
        const _: UtcClock = UtcClock::new();
        assert!(core::mem::size_of::<ClockSnapshot>() <= 40);
    }

    #[test]
    fn q_zero_matches_old_one_to_one_on_every_tick() {
        let mut c = UtcClock::new();
        let t0 = 20_000u64;
        assert!(c.gps_sample(UTC0, t0, true));
        assert_eq!(c.output_slope(), Some(0));
        assert_eq!(c.output_q16_at(t0), Some(i128::from(UTC0) << 16));
        for off in -401i64..=401 {
            let t = t0.wrapping_add(off as u64);
            let d = i128::from(off);
            let ms = if d >= 0 { d / i128::from(TICKS_PER_MS) } else { -((-d) / i128::from(TICKS_PER_MS)) };
            let expected = if ms >= 0 {
                UTC0 + ms as u64
            } else {
                UTC0 - (-ms) as u64
            };
            assert_eq!(c.utc_at(t), Some(expected), "q=0 tick offset {off}");
        }
        // The same holds in ManualOverride (its own anchor and age bits, 1:1 output).
        let mt = t0 + 600_000;
        assert_eq!(c.manual_set(UTC0 + 123_456, mt, true), ManualOutcome::Applied);
        assert_eq!(c.output_slope(), None);
        for off in -401i64..=401 {
            let t = mt.wrapping_add(off as u64);
            let d = i128::from(off);
            let ms = if d >= 0 { d / 2 } else { -((-d) / 2) };
            let expected = if ms >= 0 {
                UTC0 + 123_456 + ms as u64
            } else {
                UTC0 + 123_456 - (-ms) as u64
            };
            assert_eq!(c.utc_at(t), Some(expected), "manual tick offset {off}");
        }
    }

    #[test]
    fn gps_slope_q16_output_is_monotonic_across_negative_wrap_and_holdover() {
        let mut c = UtcClock::new();
        let t0 = u64::MAX - 100;
        assert!(c.gps_sample(UTC0, t0, true));
        c.set_trim(-168, 25_000);
        assert_eq!(c.trim_frac(), 25_000);
        assert_eq!(c.trim_q(), -168);
        let slope = i128::from(Q24_NOMINAL) + i128::from(c.trim_q());
        assert!(slope > 0);

        for off in [-5_000i64, -1_001, -1_000, -1, 0, 1, 999, 1_000, 5_000] {
            let t = t0.wrapping_add(off as u64);
            let d = i128::from(off);
            let a16 = i128::from(UTC0) * Q16_PER_MS + 25_000;
            let expected16 = a16 + (d * slope).div_euclid(256);
            assert_eq!(c.output_q16_at(t), Some(expected16), "Q16 at offset {off}");
            let delta16 = expected16 - i128::from(UTC0) * Q16_PER_MS;
            let ms = trunc_div(delta16, Q16_PER_MS);
            let expected = if ms >= 0 {
                UTC0 + ms as u64
            } else {
                UTC0 - (-ms) as u64
            };
            assert_eq!(c.utc_at(t), Some(expected), "utc_at at offset {off}");
        }

        // Sorted ticks crossing the u64 wrap stay monotonic, including negative history.
        let mut prev = None;
        for off in -2_000i64..=4_000 {
            let v = c.utc_at(t0.wrapping_add(off as u64)).unwrap();
            if let Some(p) = prev {
                assert!(v >= p, "not monotonic at offset {off}: {p} -> {v}");
            }
            prev = Some(v);
        }
        // Deterministic pseudo-random tick offsets across the same wrapped range stay monotonic.
        let mut seed = 0x1234_5678u64;
        let mut offs = std::vec::Vec::new();
        for _ in 0..256 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            offs.push((seed >> 32) as i64 - (1i64 << 31));
        }
        offs.sort_unstable();
        let mut prev = None;
        for off in offs {
            let v = c.utc_at(t0.wrapping_add(off as u64)).unwrap();
            if let Some(p) = prev {
                assert!(v >= p, "random ticks not monotonic at offset {off}: {p} -> {v}");
            }
            prev = Some(v);
        }

        // Long holdover: ~15.8 years of ticks stays finite and uses the slope.
        let at_anchor = c.utc_at(t0).unwrap();
        let long = 1_000_000_000_000i64;
        let long_t = t0.wrapping_add(long as u64);
        let long_v = c.utc_at(long_t).unwrap();
        assert!(long_v > at_anchor, "long holdover must advance");
        let one_to_one = (i128::from(long) / 2) as u64;
        assert!(long_v - at_anchor < one_to_one, "negative q must be slower than 1:1 in holdover");
        // Extreme positive and negative differences saturate rather than overflow or invert.
        let max_t = t0.wrapping_add(i64::MAX as u64);
        let max_v = c.utc_at(max_t).unwrap();
        assert!(max_v > long_v);
        let min_t = t0.wrapping_sub(i64::MAX as u64);
        assert_eq!(c.utc_at(min_t), Some(0));
        // The stored slope is clamped to keep the total slope strictly positive.
        c.set_trim(-(1 << 23), 0);
        assert_eq!(c.output_slope(), Some(Q24_MIN));
        assert!(i128::from(Q24_NOMINAL) + i128::from(c.trim_q()) > 0);
        let next = c.utc_at(t0.wrapping_add(4_000)).unwrap();
        assert!(next >= at_anchor);
    }
}
