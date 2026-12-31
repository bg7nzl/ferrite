//! RS-44's linear transponder link: the pure frequency and Doppler math, with no `App` state, no command
//! queue and no UI. The RF model is the ordinary USB lower-sideband dial `dial_down`: `CENTER_HZ = 1500`
//! belongs only to the DSP mixer and appears nowhere here.
//!
//! The transponder pair (`tp`) is the operator's record (145.965 / 435.640 MHz for RS-44), not a field of the
//! profile: `SatProfile` has no nominal uplink/downlink pair (only the default downlink dial to enter the
//! satellite on, [`SatProfile::down_default_10`]), so the frequency functions take `(profile, tp)`.

use ferrite_core::freq::Freq10;
use ferrite_core::ftx_ft4::{FT4_NOM_START_MS, FT4_SLOT_MS, FT4_STEP_MHZ, FT4_SYM_US, FT4_TONES};
use ferrite_core::sat::look::{Observer, Tracker, C_KM_S};
use ferrite_core::sat::{Sat, Transponder};
use ferrite_core::txplan::{self, Refusal, Region};
/// `slope_q8` value meaning "no slope information". A real slope is a few times 256, so this
/// sentinel does not collide with a measured or configured value.
pub const SLOPE_UNKNOWN_Q8: i16 = i16::MIN;
/// Symbol the old injected slope was referenced to. Esftx observations carry their own `ref_ms`.
pub const SLOPE_REF_SYMBOL: u8 = 2;
/// One bin per symbol is 217.0 Hz/s. Kept so injected test slopes still convert.
const HZ_S_PER_BIN_PER_SYMBOL_X10: i32 = 2_170;

fn div_round(num: i32, den: i32) -> i32 {
    if num >= 0 { (num + den / 2) / den } else { (num - den / 2) / den }
}

/// `1/256` bin per symbol to centihertz per second.
#[must_use]
pub fn slope_c_hz_s_from_q8(slope_q8: i16) -> i32 {
    div_round(i32::from(slope_q8) * HZ_S_PER_BIN_PER_SYMBOL_X10 * 10, 256)
}

/// The one static transponder description: RS-44's inverting linear transponder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SatProfile {
    /// Satellite name shown in the status line.
    pub name: &'static str,
    /// NORAD catalogue number.
    pub norad: u32,
    /// True for the inverting transponder (`tx_tone = 3 - tone`).
    pub inverting: bool,
    /// Uplink + downlink nominal sum (`Freq10`, 581.605 MHz).
    pub sum_10: u32,
    /// The lowest `sub` dial's offset from `tp.down` (`Freq10`, -30 kHz).
    pub lo_off_10: i32,
    /// Number of 1 kHz sub-dials (`0..sub_count`).
    pub sub_count: u8,
    /// Spacing between sub-dials (`Freq10`, 100 = 1 kHz).
    pub step_10: u16,
    /// F-06: the 2 m uplink band (inclusive).
    pub up_band: (Freq10, Freq10),
    /// F-06: the 70 cm downlink band (inclusive).
    pub down_band: (Freq10, Freq10),
    /// The downlink dial to enter this satellite on (`Freq10`, 435.612 MHz for RS-44). Not a nominal
    /// uplink/downlink pair: the transponder frequencies still come from the operator's record `tp`.
    pub down_default_10: Freq10,
}

/// RS-44 (RADIOSPUTNIK): 145.965 / 435.640 MHz, the inverting linear transponder.
pub const RS44_PROFILE: SatProfile = SatProfile {
    name: "RS-44",
    norad: 44_909,
    inverting: true,
    sum_10: 58_160_500,
    lo_off_10: -3_000,
    sub_count: 58,
    step_10: 100,
    up_band: (14_400_000, 14_800_000),
    down_band: (43_000_000, 44_000_000),
    down_default_10: 43_561_200,
};

/// A mixed or unknown sub-dial attribution (`u8` value outside `0..sub_count`).
pub const SUB_UNKNOWN: u8 = 0xFF;

/// The conservative nominal FT4 capture window: `105 * 48 ms = 5040 ms` from the frame start. Past it a
/// tune cannot prove it built the capture.
pub const FT4_CAPTURE_WINDOW_MS: u64 = (FT4_TONES as u64) * (FT4_SYM_US / 1_000);

/// RS-44's downlink is retuned this long before the 7.5 s slot boundary: the FT4 frame nominally starts
/// [`FT4_NOM_START_MS`] (`0.5 s`) after it, so the command leaves the receiver time to settle before the
/// capture that matters begins.
pub const RETUNE_SETTLE_MS: u64 = 100;
/// The lead before the boundary a retune is sent: `0.5 s` (to the frame start) plus the settle.
pub const RETUNE_LEAD_MS: u64 = FT4_NOM_START_MS as u64 + RETUNE_SETTLE_MS;
/// The receiver's lead: the DSP task starts feeding this long before an FT4 boundary so the frame's first
/// sync block is inside the capture (FT4-3). The configured slope follows the same slot the firmware's
/// `want_cfg` names from `slot_phase(utc + 1000)`.
pub const RX_LEAD_MS: u64 = 1_000;
/// The start window stops this much before the firmware's `FT4_MAX_START_MS`. The firmware recomputes the
/// frame's elapsed time from when it received the command, so a key-up the App counts at `+1.490 s` could
/// reach the Radio at `+1.500 s` and be dropped while the App already believed it was on air.
pub const WINDOW_MARGIN_MS: u32 = 10;
/// `retune_slot` before the screen has tuned anything (a real slot number cannot reach `u32::MAX` here).
pub const NO_SLOT: u32 = u32::MAX;

/// One own-signal slope check: the prediction carried to the row's reference symbol, and the receiver's
/// measured rate when block 2 refined it. `measured_c_hz_s` is `None` for a prediction fallback
/// (`slope_q8 == init_q8` or the unknown sentinel), which is a distinct result from a zero residual.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlopeResidual {
    pub predicted_c_hz_s: i32,
    pub measured_c_hz_s: Option<i32>,
}

impl SlopeResidual {
    /// Measured minus predicted, in cHz/s. `None` for a prediction fallback.
    #[must_use]
    pub fn residual_c_hz_s(&self) -> Option<i32> {
        self.measured_c_hz_s.map(|m| m - self.predicted_c_hz_s)
    }

    /// `true` when the receiver kept or reverted to the configured prediction, so no measured residual
    /// exists (it must not be recorded as zero).
    #[must_use]
    pub fn is_prediction_fallback(&self) -> bool {
        self.measured_c_hz_s.is_none()
    }
}

/// The slope provenance of one listed row, beside the [`crate::ftx::Heard`] the screen already reads.
///
/// `slope_q8` is the receiver's final per-track slope in `1/256` bin per symbol, referenced to
/// `ref_symbol`; `init_q8` is the slope the track was configured with. Task 9b compares a
/// predicted rate with the receiver's slope only when [`Self::is_measured`] is true, and carries the
/// prediction forward to `ref_symbol` before the subtraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlopeProvenance {
    pub slope_q8: i16,
    pub init_q8: i16,
    pub ref_symbol: u8,
    /// The decoded originator (`de`) is our own callsign: this line is our own signal heard back.
    pub own: bool,
    /// The UTC slot the row was decoded in.
    pub slot_id: u16,
    /// That slot's parity (`slot_id & 1 != 0`).
    pub odd: bool,
}

impl SlopeProvenance {
    /// `true` when `slope_q8` is an independent block-2 measurement. When it equals `init_q8` (or
    /// both are [`SLOPE_UNKNOWN_Q8`]) the receiver kept or reverted to the configured prediction,
    /// so the value must not be recorded as a measured rate.
    #[must_use]
    pub fn is_measured(&self) -> bool {
        self.slope_q8 != SLOPE_UNKNOWN_Q8 && self.slope_q8 != self.init_q8
    }

    /// The receiver's measured rate in centihertz per second, or `None` unless [`Self::is_measured`].
    ///
    /// The gate is essential: [`slope_c_hz_s_from_q8`] would turn [`SLOPE_UNKNOWN_Q8`] into a large
    /// negative number, and the configured prediction is not a measurement either.
    #[must_use]
    pub fn measured_c_hz_s(&self) -> Option<i32> {
        self.is_measured().then(|| slope_c_hz_s_from_q8(self.slope_q8))
    }
}

/// F-06: the record's pair is in the right direction and sums to the profile's nominal sum. A reversed
/// 70 cm uplink / 2 m downlink pair, or one outside its band, is refused.
pub fn valid_pair(profile: &SatProfile, tp: Transponder) -> bool {
    let in_band = |f: Freq10, (lo, hi): (Freq10, Freq10)| (lo..=hi).contains(&f);
    in_band(tp.up, profile.up_band)
        && in_band(tp.down, profile.down_band)
        && tp.up.checked_add(tp.down) == Some(profile.sum_10)
}

/// The USB lower-sideband downlink dial for sub-dial `sub`: `tp.down + lo_off_10 + sub * step_10`.
/// `None` for an invalid pair (F-06) or a `sub` outside `0..sub_count`.
pub fn dial_down(profile: &SatProfile, tp: Transponder, sub: u8) -> Option<Freq10> {
    if !valid_pair(profile, tp) || sub >= profile.sub_count {
        return None;
    }
    let f = i64::from(tp.down) + i64::from(profile.lo_off_10) + i64::from(sub) * i64::from(profile.step_10);
    Freq10::try_from(f).ok()
}

/// The sub-dial whose [`dial_down`] lands on `profile.down_default_10`: exact when the target is on the
/// `step_10` grid, otherwise the nearest reachable dial, clamped to `0..sub_count`. `None` for an invalid
/// pair (F-06), a profile without sub-dials, or a dial that does not fit `Freq10`.
pub fn default_sub(profile: &SatProfile, tp: Transponder) -> Option<u8> {
    if !valid_pair(profile, tp) || profile.sub_count == 0 {
        return None;
    }
    let base = i64::from(tp.down) + i64::from(profile.lo_off_10);
    let target = i64::from(profile.down_default_10);
    let last = i64::from(profile.sub_count) - 1;
    let step = i64::from(profile.step_10);
    let sub = if step == 0 {
        0
    } else {
        let delta = target - base;
        let want = if delta >= 0 { (delta + step / 2) / step } else { (delta - step / 2) / step };
        want.clamp(0, last)
    };
    let sub = u8::try_from(sub).ok()?;
    dial_down(profile, tp, sub)?;
    Some(sub)
}

/// The mirrored uplink tone index for an original FT4 tone (`tx_tone = 3 - tone`).
pub const fn mirror_tone(tone: u8) -> u8 {
    3 - (tone & 3)
}

/// The Doppler plan at one time in centihertz, ported from `Rs44Doppler`: `f0` is the Doppler at the
/// frame start, `rate` cHz/s and `accel` cHz/s² across it (`d(t) = f0 + rate*t + accel*t²/2`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DopplerPlan {
    pub f0: i32,
    pub rate: i32,
    pub accel: i32,
}

/// The downlink local oscillator and decoder slope at a frame start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownlinkLo {
    /// `SatRx`: `round_10hz(dial_down + plan_down.f0)`.
    pub sat_rx: Freq10,
    /// The decoder's initial `freq_slope_c_hz_s = plan_down.rate`.
    pub freq_slope_c_hz_s: i32,
}

/// The uplink transmit Doppler correction for `FtxDoppler` and `TxPlan.tx`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FtxDoppler {
    /// Residual at the frame start, cHz (`|start_chz| <= 500`, inside `i16`).
    pub start_chz: i16,
    /// The transmitted rate, cHz/s (the negated physical rate).
    pub rate_chz_s: i16,
    /// The transmitted acceleration, cHz/s² (the negated physical acceleration).
    pub accel_chz_s2: i16,
}

/// One uplink frame's plan: the coarse 10 Hz carrier for `TxPlan.tx`, its residual/rate/acceleration, and
/// the nominal values the split came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UplinkPlan {
    /// The nominal uplink LSB dial: `sum_10 - dial_down`.
    pub up_dial: Freq10,
    /// The mirrored tone 0 nominal carrier in millihertz.
    pub f_tx_nom_mhz: i64,
    /// The 10 Hz coarse transmitted carrier (`TxPlan.tx`).
    pub tx: Freq10,
    /// The residual at the start, and the negated rate and acceleration, for `FtxDoppler`.
    pub doppler: FtxDoppler,
}

/// Why `uplink_plan` refused a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UplinkError {
    /// F-06: the transponder pair is not the in-band 2 m / 70 cm pair summing to `sum_10`.
    Pair,
    /// SGP4 could not propagate at the requested time.
    Doppler,
    /// A frequency or `i16` split did not fit its field.
    Range,
    /// F-07: `txplan::check` refused the coarse dial or a frame edge (tone 0/3, Doppler start/end).
    Band(Refusal),
}

/// RS-44's SGP4 Doppler planner, the pure part of `Rs44Doppler` without its transponder frequencies.
pub struct SatDoppler {
    tracker: Tracker,
}

impl SatDoppler {
    /// From one satellite record and the observer (latitude, longitude in 1e-7°, height in m): the same
    /// construction as `Rs44Doppler::from_sat`, with no transponder coupling. `None` when SGP4 can't use the
    /// elements.
    pub fn from_sat(s: &Sat, here: (i32, i32, i32)) -> Option<SatDoppler> {
        let tracker = Tracker::new(&s.el, Observer::new(here.0, here.1, here.2)).ok()?;
        Some(SatDoppler { tracker })
    }

    /// The plan for a frame starting at UTC `t_frame_start_ms` on a `Freq10` nominal, ported unchanged from
    /// `Rs44Doppler::plan`: three looks at `t`, `t+1 s` and `t+2 s`, `accel = d2 - 2*d1 + d0` and
    /// `rate = (d1 - d0) - accel/2`.
    pub fn plan(&self, t_frame_start_ms: u64, nominal: Freq10) -> Option<DopplerPlan> {
        let d0 = self.doppler(t_frame_start_ms, nominal)?;
        let d1 = self.doppler(t_frame_start_ms + 1000, nominal)?;
        let d2 = self.doppler(t_frame_start_ms + 2000, nominal)?;
        let accel = d2 - 2 * d1 + d0;
        let rate = (d1 - d0) - accel / 2;
        Some(DopplerPlan { f0: d0, rate, accel })
    }

    /// The same three-point plan for a nominal frequency in millihertz (the uplink carrier).
    pub fn plan_mhz(&self, t_frame_start_ms: u64, nominal_mhz: i64) -> Option<DopplerPlan> {
        let d0 = self.doppler_mhz(t_frame_start_ms, nominal_mhz)?;
        let d1 = self.doppler_mhz(t_frame_start_ms + 1000, nominal_mhz)?;
        let d2 = self.doppler_mhz(t_frame_start_ms + 2000, nominal_mhz)?;
        let accel = d2 - 2 * d1 + d0;
        let rate = (d1 - d0) - accel / 2;
        Some(DopplerPlan { f0: d0, rate, accel })
    }

    /// The physical Doppler in cHz at `t_ms` for a `Freq10` nominal, ported unchanged from `Rs44Doppler`.
    fn doppler(&self, t_ms: u64, nominal: Freq10) -> Option<i32> {
        let l = self.tracker.look_ms(t_ms).ok()?;
        // a Freq10 is 10 Hz, which is 1000 cHz; rate and c are both km/s
        let x = -(nominal as f32) * 1000.0 * l.rate / C_KM_S;
        Some((if x < 0.0 { x - 0.5 } else { x + 0.5 }) as i32)
    }

    /// The physical Doppler in cHz at `t_ms` for a millihertz nominal (one mHz is 0.1 cHz).
    fn doppler_mhz(&self, t_ms: u64, nominal_mhz: i64) -> Option<i32> {
        let l = self.tracker.look_ms(t_ms).ok()?;
        let x = -(nominal_mhz as f32) * 0.1 * l.rate / C_KM_S;
        Some((if x < 0.0 { x - 0.5 } else { x + 0.5 }) as i32)
    }

    /// Downlink local oscillator and decoder slope at a frame start: `plan_down = plan(t, dial_down)`,
    /// `SatRx = round_10hz(dial_down + plan_down.f0)`, `freq_slope_c_hz_s = plan_down.rate`. No ±1500 Hz
    /// offset appears here; `CENTER_HZ` is only the DSP mixer's centre.
    pub fn downlink_lo(&self, t_frame_start_ms: u64, dial_down: Freq10) -> Option<DownlinkLo> {
        let plan_down = self.plan(t_frame_start_ms, dial_down)?;
        downlink_from_plan(dial_down, plan_down)
    }

    /// The uplink frame plan at the actual start `t_actual_start_ms` for `dial_down` and audio offset
    /// `tx_hz`: F-06 pair check, the inverting transponder's mirror math, SGP4 uplink Doppler and the F-07
    /// band-edge checks.
    ///
    /// `up_dial = sum_10 - dial_down`; the mirrored tone 0 nominal carrier is
    /// `f_tx_nom = up_dial*10000 - tx_hz*1000 - 3*20833` mHz; the transmitted carrier is `f_tx_nom - f0_up`.
    /// RS44 XIT is 0 here. [`Self::uplink_plan_xit`] applies a non-zero trim.
    pub fn uplink_plan(
        &self,
        profile: &SatProfile,
        tp: Transponder,
        t_actual_start_ms: u64,
        dial_down: Freq10,
        tx_hz: u16,
        region: Region,
        extend: bool,
    ) -> Result<UplinkPlan, UplinkError> {
        self.uplink_plan_xit(profile, tp, t_actual_start_ms, dial_down, tx_hz, region, extend, 0)
    }

    /// [`Self::uplink_plan`] with an RS44 XIT of `xit_100hz` steps of 0.1 kHz added to the uplink dial.
    /// Positive raises the uplink; the downlink dial is not an argument and does not move.
    #[allow(clippy::too_many_arguments)]
    pub fn uplink_plan_xit(
        &self,
        profile: &SatProfile,
        tp: Transponder,
        t_actual_start_ms: u64,
        dial_down: Freq10,
        tx_hz: u16,
        region: Region,
        extend: bool,
        xit_100hz: i16,
    ) -> Result<UplinkPlan, UplinkError> {
        if !valid_pair(profile, tp) {
            return Err(UplinkError::Pair);
        }
        debug_assert!(profile.inverting, "RS-44's transponder is inverting");
        let (_, f_tx_nom_mhz) = uplink_nominal(profile, dial_down, tx_hz, xit_100hz)?;
        let plan_up = self.plan_mhz(t_actual_start_ms, f_tx_nom_mhz).ok_or(UplinkError::Doppler)?;
        uplink_from_plan_xit(profile, tp, dial_down, tx_hz, plan_up, region, extend, xit_100hz)
    }
}

/// Scale a downlink `DopplerPlan` into `SatRx` and slope.
pub fn downlink_from_plan(dial_down: Freq10, plan_down: DopplerPlan) -> Option<DownlinkLo> {
    let chz = i64::from(dial_down) * 1000 + i64::from(plan_down.f0);
    let sat_rx = Freq10::try_from(round_div(chz, 1000)).ok()?;
    Some(DownlinkLo { sat_rx, freq_slope_c_hz_s: plan_down.rate })
}

/// The inverting transponder's nominal uplink dial and mirrored tone 0 carrier (mHz).
/// `xit_100hz` is added to the uplink dial: one step is 0.1 kHz, which is 10 `Freq10` (10 Hz) units.
fn uplink_nominal(profile: &SatProfile, dial_down: Freq10, tx_hz: u16, xit_100hz: i16) -> Result<(Freq10, i64), UplinkError> {
    let up = i64::from(profile.sum_10) - i64::from(dial_down) + i64::from(xit_100hz) * 10;
    let up_dial = Freq10::try_from(up).map_err(|_| UplinkError::Range)?;
    let f_tx_nom_mhz = i64::from(up_dial) * 10_000
        - i64::from(tx_hz) * 1_000
        - 3 * FT4_STEP_MHZ as i64;
    if f_tx_nom_mhz <= 0 {
        return Err(UplinkError::Range);
    }
    Ok((up_dial, f_tx_nom_mhz))
}

/// Apply one uplink `DopplerPlan` to the inverting transponder math, split the carrier into the 10 Hz
/// `TxPlan.tx` coarse value plus the cHz `FtxDoppler` residual/rates, and run F-07's `txplan::check` over
/// the coarse dial and the tone 0/3 and Doppler start/end frame edges.
pub fn uplink_from_plan(
    profile: &SatProfile,
    tp: Transponder,
    dial_down: Freq10,
    tx_hz: u16,
    plan_up: DopplerPlan,
    region: Region,
    extend: bool,
) -> Result<UplinkPlan, UplinkError> {
    uplink_from_plan_xit(profile, tp, dial_down, tx_hz, plan_up, region, extend, 0)
}

/// [`uplink_from_plan`] with an RS44 XIT of `xit_100hz` steps of 0.1 kHz on the uplink dial.
#[allow(clippy::too_many_arguments)]
pub fn uplink_from_plan_xit(
    profile: &SatProfile,
    tp: Transponder,
    dial_down: Freq10,
    tx_hz: u16,
    plan_up: DopplerPlan,
    region: Region,
    extend: bool,
    xit_100hz: i16,
) -> Result<UplinkPlan, UplinkError> {
    if !valid_pair(profile, tp) {
        return Err(UplinkError::Pair);
    }
    debug_assert!(profile.inverting, "RS-44's transponder is inverting");
    let (up_dial, f_tx_nom_mhz) = uplink_nominal(profile, dial_down, tx_hz, xit_100hz)?;
    let carrier_mhz = f_tx_nom_mhz - i64::from(plan_up.f0) * 10;
    if carrier_mhz <= 0 {
        return Err(UplinkError::Range);
    }
    let tx10 = round_div(carrier_mhz, 10_000);
    let tx = Freq10::try_from(tx10).map_err(|_| UplinkError::Range)?;
    let residual_mhz = carrier_mhz - tx10 * 10_000;
    let start_chz = i16::try_from(round_div(residual_mhz, 10)).map_err(|_| UplinkError::Range)?;
    let rate_chz_s = i16::try_from(-i64::from(plan_up.rate)).map_err(|_| UplinkError::Range)?;
    let accel_chz_s2 = i16::try_from(-i64::from(plan_up.accel)).map_err(|_| UplinkError::Range)?;
    let plan = UplinkPlan {
        up_dial,
        f_tx_nom_mhz,
        tx,
        doppler: FtxDoppler { start_chz, rate_chz_s, accel_chz_s2 },
    };
    check_band_edges(&plan, region, extend).map_err(UplinkError::Band)?;
    Ok(plan)
}

/// F-07: the frame's actual transmitted carrier over its 5.04 s length. Tone 0/3 bound the four tones,
/// and the Doppler start/end bound the frame. `txplan::check` runs on the coarse dial and every edge;
/// millihertz is floored to `Freq10` (exact for both inclusive low and exclusive high band edges).
fn check_band_edges(plan: &UplinkPlan, region: Region, extend: bool) -> Result<(), Refusal> {
    txplan::check(plan.tx, region, extend)?;
    let frame_end_us = (FT4_TONES as i64) * (FT4_SYM_US as i64);
    for tone in [0u8, 3] {
        for dt_us in [0i64, frame_end_us] {
            let mhz = i64::from(plan.tx) * 10_000
                + i64::from(tone) * FT4_STEP_MHZ as i64
                + tx_offset_mhz(&plan.doppler, dt_us);
            let f10 = mhz.div_euclid(10_000);
            let f10 = Freq10::try_from(f10).map_err(|_| Refusal::OutOfBand)?;
            txplan::check(f10, region, extend)?;
        }
    }
    Ok(())
}

/// The firmware's `offset_mhz` integer polynomial in millihertz at `dt_us` after the frame start.
fn tx_offset_mhz(d: &FtxDoppler, dt_us: i64) -> i64 {
    const US_PER_S: i128 = 1_000_000;
    let dt = i128::from(dt_us);
    let dt2 = dt * dt;
    let mhz = i128::from(d.start_chz) * 10
        + i128::from(d.rate_chz_s) * 10 * dt / US_PER_S
        + i128::from(d.accel_chz_s2) * 10 * dt2 / (2 * US_PER_S * US_PER_S);
    mhz as i64
}

/// Round `n / d` to the nearest integer, halves away from zero (Rust's `/` truncates toward zero).
fn round_div(n: i64, d: i64) -> i64 {
    if n >= 0 {
        (n + d / 2) / d
    } else {
        (n - d / 2) / d
    }
}

/// The three-slot attribution ring for satellite captures: `slot` low 16 bits -> `sub` `0..sub_count`, or
/// [`SUB_UNKNOWN`] for a mixed/unprovable capture. Oldest entry is dropped when full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubRing {
    ring: [(u16, u8); 3],
    ring_len: u8,
}

impl SubRing {
    pub const fn new() -> Self {
        SubRing { ring: [(u16::MAX, SUB_UNKNOWN); 3], ring_len: 0 }
    }

    /// Clear the live entries (a leave or a radio loss).
    pub fn clear(&mut self) {
        self.ring_len = 0;
    }

    /// The live entries, oldest first.
    pub fn entries(&self) -> &[(u16, u8)] {
        &self.ring[..self.ring_len as usize]
    }

    /// The entry for an exact slot key (low 16 bits), if present: `Some(sub)` known or `Some(SUB_UNKNOWN)`
    /// mixed, never a nearest-slot fallback.
    pub fn get(&self, slot: u16) -> Option<u8> {
        self.entries().iter().find(|e| e.0 == slot).map(|e| e.1)
    }

    /// The sub-dial for `slot`, or [`SUB_UNKNOWN`] when absent/evicted (no current-sub fallback).
    pub fn sub_for_slot(&self, slot: u16) -> u8 {
        self.get(slot).unwrap_or(SUB_UNKNOWN)
    }

    /// Insert or replace a slot's attribution, dropping the oldest when the ring is full.
    pub fn set(&mut self, slot: u16, sub: u8) {
        let len = self.ring_len as usize;
        if let Some(e) = self.ring[..len].iter_mut().find(|e| e.0 == slot) {
            e.1 = sub;
            return;
        }
        if len < self.ring.len() {
            self.ring[len] = (slot, sub);
            self.ring_len += 1;
        } else {
            self.ring[0] = self.ring[1];
            self.ring[1] = self.ring[2];
            self.ring[2] = (slot, sub);
        }
    }

    /// Attribute a capture `slot` from a tune sent at UTC `now_ms`, per the nominal capture window:
    /// - before the frame start: register or replace the known sub;
    /// - inside `[frame_start, frame_start + 5040 ms)` with no entry: register the first capture tune;
    /// - inside it with the same known sub: keep it; with a different sub (or already mixed): mark unknown;
    /// - at/after the capture end: never rewrite an entry, and never claim an unowned slot.
    pub fn attribute_tune(&mut self, slot: u64, sub: u8, now_ms: u64) {
        let start = slot * FT4_SLOT_MS + u64::from(FT4_NOM_START_MS);
        let end = start + FT4_CAPTURE_WINDOW_MS;
        let key = slot as u16;
        if now_ms < start {
            self.set(key, sub);
            return;
        }
        if now_ms >= end {
            return;
        }
        match self.get(key) {
            None => self.set(key, sub),
            Some(known) if known == sub => {}
            Some(_) => self.set(key, SUB_UNKNOWN),
        }
    }
}

impl Default for SubRing {
    fn default() -> Self {
        Self::new()
    }
}
