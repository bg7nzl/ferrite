//! FR-9 abnormal RMC gate: a bounded re-capture filter over `UtcClock::gps_sample`, kept as small integer
//! state outside the one long-term UTC clock. The GPS-owned clock accepts a sample within the tolerance of
//! its predicted UTC at the receive tick; a jump beyond it only becomes a candidate. Three consistent
//! advancing abnormal samples in the same direction and with the same receive/UTC slope let the caller
//! re-capture the clock with the latest sample.

use crate::utc::{GpsTimeSample, TICKS_PER_MS};

/// Q16 milliseconds per millisecond, for the trim-aware gate prediction.
pub const Q16_PER_MS: i128 = 1 << 16;

/// Allowed difference between the expected UTC (last accepted UTC plus receive interval) and a sample,
/// and between a sample's UTC progress and its receive-tick progress.
pub const RMC_TOLERANCE_MS: u64 = 1_500;
/// How many consistent abnormal samples (the first included) let the caller re-capture the clock.
pub const RMC_RECAPTURE_N: u8 = 3;

/// What the caller does with a gated sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RmcAction {
    /// Hand the sample to the normal `gps_sample` entry (possibly an idempotent duplicate/older reject).
    Pass,
    /// The third consistent abnormal sample: re-capture with this latest sample.
    Recapture,
    /// Ignored, or held as a candidate; the clock must not change.
    Drop,
}

/// Pending abnormal-jump candidates (the long-term UTC state stays in `UtcClock`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RmcGate {
    first_utc: u64,
    first_tick: u64,
    last_utc: u64,
    last_tick: u64,
    count: u8,
    dir: i8,
}

impl RmcGate {
    pub const fn new() -> Self {
        RmcGate { first_utc: 0, first_tick: 0, last_utc: 0, last_tick: 0, count: 0, dir: 0 }
    }

    /// Wake/off/reset: drop candidates only; the clock anchor, last accepted sample and age stay untouched.
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    /// Alias for [`RmcGate::clear`]: a module wake/off/reset forgets pending candidates only.
    pub fn reset(&mut self) {
        self.clear();
    }

    /// FR-9: classify a legal RMC `(utc_ms, rx_tick)`. `baseline` is the last accepted GPS-owned sample
    /// (None while Unset or ManualOverride, which keeps the existing immediate rules); `clock_gps` off
    /// ignores the sample and clears any candidates.
    pub fn gate(&mut self, baseline: Option<GpsTimeSample>, clock_gps: bool, sample: GpsTimeSample) -> RmcAction {
        if !clock_gps {
            self.clear();
            return RmcAction::Drop;
        }
        let Some(base) = baseline else {
            self.clear();
            return RmcAction::Pass;
        };
        let d = sample.tick.wrapping_sub(base.tick) as i64;
        if d < 0 {
            // RX backwards against the last accepted sample: no count, no refresh.
            return RmcAction::Drop;
        }
        let elapsed_ms = i128::from(d) / i128::from(TICKS_PER_MS);
        let expected = i128::from(base.utc_ms) + elapsed_ms;
        let err = i128::from(sample.utc_ms) - expected;
        if err.abs() <= i128::from(RMC_TOLERANCE_MS) {
            self.clear();
            return RmcAction::Pass;
        }
        self.abnormal(sample, if err > 0 { 1i8 } else { -1i8 })
    }

    /// FR-9 trim-aware gate: classify against `expected_utc_q16` (the clock's predicted
    /// `U16(rx) + e-` at `sample.tick`, Q16 ms) instead of the old sample's 1:1 extrapolation. The
    /// 1500 ms tolerance, three-sentence recapture and candidate advance/slope rules are unchanged.
    /// `baseline_tick` is the last accepted GPS receive tick; `None` (Unset/Manual) passes immediately.
    pub fn gate_expected(&mut self, baseline_tick: Option<u64>, expected_utc_q16: i128, clock_gps: bool, sample: GpsTimeSample) -> RmcAction {
        if !clock_gps {
            self.clear();
            return RmcAction::Drop;
        }
        let Some(base_tick) = baseline_tick else {
            self.clear();
            return RmcAction::Pass;
        };
        let d = sample.tick.wrapping_sub(base_tick) as i64;
        if d < 0 {
            return RmcAction::Drop;
        }
        let err = i128::from(sample.utc_ms) * Q16_PER_MS - expected_utc_q16;
        if err.abs() <= i128::from(RMC_TOLERANCE_MS) * Q16_PER_MS {
            self.clear();
            return RmcAction::Pass;
        }
        self.abnormal(sample, if err > 0 { 1i8 } else { -1i8 })
    }

    fn abnormal(&mut self, sample: GpsTimeSample, dir: i8) -> RmcAction {
        if self.count == 0 {
            self.start(sample, dir);
            return RmcAction::Drop;
        }
        // A changed abnormal direction restarts at the latest sample before the same-direction ordering
        // checks: an earlier future candidate must not permanently block consistent low/old samples.
        if dir != self.dir {
            self.start(sample, dir);
            return RmcAction::Drop;
        }
        // Same-direction candidates must strictly advance both RX and UTC; duplicates and backwards samples
        // do not count and do not refresh the candidate baseline.
        let rx_adv = (sample.tick.wrapping_sub(self.last_tick) as i64) > 0;
        let utc_adv = sample.utc_ms > self.last_utc;
        if !rx_adv || !utc_adv {
            return RmcAction::Drop;
        }
        let d_utc = i128::from(sample.utc_ms) - i128::from(self.first_utc);
        let d_tick = i128::from(sample.tick.wrapping_sub(self.first_tick) as i64);
        let slope_ok = (d_utc * i128::from(TICKS_PER_MS) - d_tick).abs()
            <= i128::from(RMC_TOLERANCE_MS) * i128::from(TICKS_PER_MS);
        if !slope_ok {
            // A changed abnormal baseline/slope restarts at the latest sample.
            self.start(sample, dir);
            return RmcAction::Drop;
        }
        self.last_utc = sample.utc_ms;
        self.last_tick = sample.tick;
        self.count = self.count.saturating_add(1);
        if self.count >= RMC_RECAPTURE_N {
            self.clear();
            RmcAction::Recapture
        } else {
            RmcAction::Drop
        }
    }

    fn start(&mut self, sample: GpsTimeSample, dir: i8) {
        self.first_utc = sample.utc_ms;
        self.first_tick = sample.tick;
        self.last_utc = sample.utc_ms;
        self.last_tick = sample.tick;
        self.count = 1;
        self.dir = dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utc::{ClockOwner, UtcClock};

    const T0: u64 = 10_000;
    const UTC0: u64 = 1_791_383_530_000; // 2026-10-07 14:32:10 UTC
    const FUTURE: u64 = 4_070_908_800_000; // 2099-01-01 00:00:00 UTC

    fn t(ms: u64) -> u64 {
        T0 + ms * TICKS_PER_MS
    }

    fn gps(clock: &mut UtcClock, gate: &mut RmcGate, utc: u64, tick: u64, clock_gps: bool) -> bool {
        clock.gps_sample_gated(gate, utc, tick, clock_gps)
    }

    #[test]
    fn unset_and_manual_are_immediate_exceptions() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        // Unset: the first legal sample establishes the clock at once (even a far-future one).
        assert!(gps(&mut c, &mut g, FUTURE, t(0), true));
        assert_eq!((c.owner(), c.source()), (ClockOwner::GpsOwned, 1));
        assert_eq!(c.utc_at(t(0)), Some(FUTURE));
        // ManualOverride: a new legal RMC takes over at once even if its UTC is older than GPS history.
        assert_eq!(c.manual_set(UTC0 + 100_000, t(6_000), true), crate::utc::ManualOutcome::Applied);
        assert_eq!(c.owner(), ClockOwner::ManualOverride);
        assert!(gps(&mut c, &mut g, UTC0 + 50_000, t(6_500), true));
        assert_eq!((c.owner(), c.source()), (ClockOwner::GpsOwned, 1));
        assert_eq!(c.utc_at(t(6_500)), Some(UTC0 + 50_000));
    }

    #[test]
    fn future_jump_then_normal_sample_does_not_deadlock() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        let before = c;
        // One 2099 sentence is only a candidate: no clock change.
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_000), true));
        assert_eq!(c, before, "candidate leaves anchor/last/age unchanged");
        // The next normal 2026 sentence is within tolerance of the last accepted anchor and wins again.
        assert!(gps(&mut c, &mut g, UTC0 + 2_000, t(2_000), true));
        assert_eq!((c.owner(), c.source()), (ClockOwner::GpsOwned, 1));
        assert_eq!(c.utc_at(t(2_000)), Some(UTC0 + 2_000));
    }

    #[test]
    fn old_2099_recaptures_to_2026_on_the_third_consistent_sentence() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, FUTURE, t(0), true));
        let before = c;
        assert!(!gps(&mut c, &mut g, UTC0, t(1_000), true));
        assert!(!gps(&mut c, &mut g, UTC0 + 1_000, t(2_000), true));
        assert_eq!(c, before, "two candidate samples change nothing");
        assert_eq!(c.gps_age_ms(t(2_000)), Some(2_000));
        assert!(gps(&mut c, &mut g, UTC0 + 2_000, t(3_000), true));
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
        assert_eq!(c.utc_at(t(3_000)), Some(UTC0 + 2_000));
        assert_eq!(c.gps_age_ms(t(3_000)), Some(0));
    }

    #[test]
    fn three_consistent_2099_sentences_rebase_the_clock() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_000), true));
        assert!(!gps(&mut c, &mut g, FUTURE + 1_000, t(2_000), true));
        assert_eq!(c.utc_at(t(2_000)), Some(UTC0 + 2_000), "not rebased before the third");
        assert!(gps(&mut c, &mut g, FUTURE + 2_000, t(3_000), true));
        assert_eq!(c.utc_at(t(3_000)), Some(FUTURE + 2_000));
        assert_eq!(c.gps_age_ms(t(3_500)), Some(500));
    }

    #[test]
    fn third_sentence_with_a_changed_base_restarts_the_count() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_000), true));
        assert!(!gps(&mut c, &mut g, FUTURE + 1_000, t(2_000), true));
        // Third sentence is still abnormal but its offset/slope changed (>1.5 s): restart, no recapture.
        let shifted = FUTURE + 1_000 + 5_000;
        assert!(!gps(&mut c, &mut g, shifted, t(3_000), true));
        assert_eq!(c.utc_at(t(3_000)), Some(UTC0 + 3_000), "still the old anchor");
        // Two more consistent with the new base (total three including the restarted one) recapture.
        assert!(!gps(&mut c, &mut g, shifted + 1_000, t(4_000), true));
        assert!(gps(&mut c, &mut g, shifted + 2_000, t(5_000), true));
        assert_eq!(c.utc_at(t(5_000)), Some(shifted + 2_000));
    }

    #[test]
    fn future_candidates_then_consistent_low_direction_recaptures_on_third() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        // Two future abnormal candidates (direction +1).
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_000), true));
        assert!(!gps(&mut c, &mut g, FUTURE + 1_000, t(2_000), true));
        assert_eq!(c.utc_at(t(2_000)), Some(UTC0 + 2_000), "future candidates do not move the clock");
        // A consistent low-direction series (3 s behind the moving baseline): the first restarts at the
        // latest sample, so the old future candidate's UTC never blocks it.
        assert!(!gps(&mut c, &mut g, UTC0 - 3_000, t(3_000), true));
        assert_eq!(c.utc_at(t(3_000)), Some(UTC0 + 3_000), "first low sample only restarts candidates");
        assert!(!gps(&mut c, &mut g, UTC0 - 2_000, t(4_000), true));
        assert_eq!(c.utc_at(t(4_000)), Some(UTC0 + 4_000), "second low sample still no recapture");
        assert!(gps(&mut c, &mut g, UTC0 - 1_000, t(5_000), true));
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
        assert_eq!(c.utc_at(t(5_000)), Some(UTC0 - 1_000));
        assert_eq!(c.gps_age_ms(t(5_000)), Some(0));
    }

    #[test]
    fn same_direction_duplicates_and_backwards_still_do_not_count() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        // A low-direction candidate series is still strict: repeats/backwards do not count. The offset is
        // -6 s from the moving baseline (at t(1000): UTC0-5000 vs UTC0+1000).
        assert!(!gps(&mut c, &mut g, UTC0 - 5_000, t(1_000), true));
        assert!(!gps(&mut c, &mut g, UTC0 - 5_000, t(2_000), true), "same UTC repeat");
        assert!(!gps(&mut c, &mut g, UTC0 - 6_000, t(3_000), true), "UTC backwards");
        assert!(!gps(&mut c, &mut g, UTC0 - 4_000, t(500), true), "RX backwards");
        assert_eq!(c.utc_at(t(3_000)), Some(UTC0 + 3_000), "still no recapture");
        // Two advancing consistent samples are needed after the first candidate.
        assert!(!gps(&mut c, &mut g, UTC0 - 2_000, t(4_000), true));
        assert_eq!(c.utc_at(t(4_000)), Some(UTC0 + 4_000));
        assert!(gps(&mut c, &mut g, UTC0 - 1_000, t(5_000), true));
        assert_eq!(c.utc_at(t(5_000)), Some(UTC0 - 1_000));
    }

    #[test]
    fn duplicates_and_backwards_samples_do_not_count_or_refresh() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_000), true));
        // Duplicate UTC at a later tick: no count, candidate unchanged.
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_500), true));
        // RX backwards with advancing UTC: no count, candidate unchanged.
        assert!(!gps(&mut c, &mut g, FUTURE + 500, t(900), true));
        // UTC backwards with advancing RX from the candidate last: no count, no refresh.
        assert!(!gps(&mut c, &mut g, FUTURE - 5_000, t(2_000), true));
        // Still only the first candidate; next advancing consistent sentence is count 2.
        assert!(!gps(&mut c, &mut g, FUTURE + 1_000, t(2_000), true));
        assert_eq!(c.utc_at(t(2_000)), Some(UTC0 + 2_000), "old anchor retained");
        // A repeat of that still does not count; the following advancing consistent one is count 3.
        assert!(!gps(&mut c, &mut g, FUTURE + 1_000, t(2_500), true));
        assert!(gps(&mut c, &mut g, FUTURE + 2_000, t(3_000), true));
        assert_eq!(c.utc_at(t(3_000)), Some(FUTURE + 2_000));
    }

    #[test]
    fn clock_gps_off_ignores_and_clears_candidates() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_000), true));
        let before = c;
        assert!(!gps(&mut c, &mut g, FUTURE + 1_000, t(2_000), false));
        assert_eq!(c, before);
        // Candidate was cleared: with clock_gps on again it takes three fresh sentences, not one.
        assert!(!gps(&mut c, &mut g, FUTURE + 2_000, t(3_000), true));
        assert!(!gps(&mut c, &mut g, FUTURE + 3_000, t(4_000), true));
        assert!(gps(&mut c, &mut g, FUTURE + 4_000, t(5_000), true));
        assert_eq!(c.utc_at(t(5_000)), Some(FUTURE + 4_000));
    }

    #[test]
    fn wake_off_reset_clear_candidates_only() {
        let mut c = UtcClock::new();
        let mut g = RmcGate::new();
        assert!(gps(&mut c, &mut g, UTC0, t(0), true));
        assert!(!gps(&mut c, &mut g, FUTURE, t(1_000), true));
        let before = c;
        g.clear();
        assert_eq!(c, before, "clearing candidates does not touch the clock or age");
        assert_eq!(c.gps_age_ms(t(1_000)), Some(1_000));
        assert_eq!(c.utc_at(t(1_000)), Some(UTC0 + 1_000));
        // No unconditional jump on reset: the next abnormal sentence starts over instead of recapturing.
        assert!(!gps(&mut c, &mut g, FUTURE + 1_000, t(2_000), true));
        assert!(!gps(&mut c, &mut g, FUTURE + 2_000, t(3_000), true));
        assert_eq!(c.utc_at(t(3_000)), Some(UTC0 + 3_000));
        assert!(gps(&mut c, &mut g, FUTURE + 3_000, t(4_000), true));
        assert_eq!(c.utc_at(t(4_000)), Some(FUTURE + 3_000));
    }

    #[test]
    fn recapture_entry_requires_legal_utc_clock_on_and_non_regressing_rx() {
        let mut c = UtcClock::new();
        assert!(c.gps_sample(UTC0, t(0), true));
        let before = c;
        assert!(!c.gps_recapture(0, t(1_000), true), "UTC 0 is not legal");
        assert!(!c.gps_recapture(u64::MAX, t(1_000), true), "out-of-range UTC is not legal");
        assert!(!c.gps_recapture(UTC0 + 1_000, t(1_000), false), "clock_gps off");
        assert!(!c.gps_recapture(UTC0 + 1_000, t(0) - 2, true), "RX before the anchor");
        assert!(!c.gps_recapture(UTC0, t(1_000), true), "same UTC duplicate cannot re-anchor");
        assert_eq!(c, before);
        // Older than the old last is allowed on explicit recapture with non-regressing RX.
        assert!(c.gps_recapture(UTC0 - 50_000, t(1_000), true));
        assert_eq!(c.owner(), ClockOwner::GpsOwned);
        assert_eq!(c.utc_at(t(1_000)), Some(UTC0 - 50_000));
    }
}
