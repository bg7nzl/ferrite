//! Satellite pulsed-carrier session guards (FTX State + RS-44's PTT2 carrier): the App sends repeated keyed
//! windows, so the Radio task bounds the session by the user's TX timeout and enforces a minimum off-air gap
//! between windows.
//!
//! Pure logic (host-tested): the Radio task keeps one [`CarrierSession`] in its transmit state.

use crate::txplan::Refusal;

/// The PA stays off at least this long after a carrier unkeys before another window may key.
pub const CARRIER_MIN_OFF_MS: u32 = 200;

/// One pulsed-carrier session's guards.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CarrierSession {
    /// When the current session's first window was admitted (ms); `None` between sessions. Cleared by a stop,
    /// a refusal or leaving satellite mode; kept across the windows of one session.
    pub t0_ms: Option<u32>,
    /// When the last carrier unkeyed (ms), the hardware guard's start. Kept across sessions and stops; cleared
    /// only when satellite mode is left.
    pub last_off_ms: Option<u32>,
}

impl CarrierSession {
    pub const fn new() -> Self {
        CarrierSession { t0_ms: None, last_off_ms: None }
    }

    /// Admit a carrier window at `now_ms`: refused while the PA has been off for less than
    /// [`CARRIER_MIN_OFF_MS`] (`Busy`), or when the session has reached `timeout_s` (`ReleasePtt`, cleared).
    /// The first window of a session starts its `t0_ms`; every refusal clears the session start.
    pub fn admit(&mut self, now_ms: u32, timeout_s: u16) -> Result<(), Refusal> {
        if let Some(off) = self.last_off_ms {
            if now_ms.wrapping_sub(off) < CARRIER_MIN_OFF_MS {
                self.t0_ms = None;
                return Err(Refusal::Busy);
            }
        }
        if let Some(t0) = self.t0_ms {
            if now_ms.wrapping_sub(t0) >= u32::from(timeout_s) * 1_000 {
                self.t0_ms = None;
                return Err(Refusal::ReleasePtt);
            }
        } else {
            self.t0_ms = Some(now_ms);
        }
        Ok(())
    }

    /// The carrier unkeyed at `now_ms`: the hardware guard runs from here; the session start stays.
    pub fn note_off(&mut self, now_ms: u32) {
        self.last_off_ms = Some(now_ms);
    }

    /// Stop the session: its start is cleared; the hardware guard remains.
    pub fn stop(&mut self) {
        self.t0_ms = None;
    }

    /// Leaving satellite mode: both the session start and the hardware guard are invalidated.
    pub fn leave(&mut self) {
        self.t0_ms = None;
        self.last_off_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_window_admits_and_starts_session() {
        let mut s = CarrierSession::new();
        assert_eq!(s.admit(1_000, 30), Ok(()));
        assert_eq!(s.t0_ms, Some(1_000));
        // A later window in the same session keeps the original start.
        assert_eq!(s.admit(1_500, 30), Ok(()));
        assert_eq!(s.t0_ms, Some(1_000));
    }

    #[test]
    fn min_off_boundary_refusal_clears_session() {
        let mut s = CarrierSession::new();
        assert_eq!(s.admit(1_000, 30), Ok(()));
        s.note_off(1_750);
        assert_eq!(s.admit(1_949, 30), Err(Refusal::Busy));
        assert_eq!(s.t0_ms, None);
        // Exactly 200 ms after the unkey is allowed, and starts a new session.
        assert_eq!(s.admit(1_950, 30), Ok(()));
        assert_eq!(s.t0_ms, Some(1_950));
    }

    #[test]
    fn timeout_boundary_refuses_and_clears_session() {
        let mut s = CarrierSession::new();
        assert_eq!(s.admit(1_000, 30), Ok(()));
        s.note_off(1_750);
        assert_eq!(s.admit(30_999, 30), Ok(()));
        assert_eq!(s.t0_ms, Some(1_000));
        assert_eq!(s.admit(31_000, 30), Err(Refusal::ReleasePtt));
        assert_eq!(s.t0_ms, None);
        // After the refusal the next window opens a fresh session.
        assert_eq!(s.admit(31_001, 30), Ok(()));
        assert_eq!(s.t0_ms, Some(31_001));
    }

    #[test]
    fn stop_keeps_hardware_guard_and_reopen() {
        let mut s = CarrierSession::new();
        assert_eq!(s.admit(1_000, 30), Ok(()));
        s.note_off(1_750);
        s.stop();
        assert_eq!((s.t0_ms, s.last_off_ms), (None, Some(1_750)));
        assert_eq!(s.admit(1_900, 30), Err(Refusal::Busy));
        assert_eq!(s.admit(1_950, 30), Ok(()));
        assert_eq!(s.t0_ms, Some(1_950));
    }

    #[test]
    fn leave_clears_session_and_hardware_guard() {
        let mut s = CarrierSession::new();
        assert_eq!(s.admit(1_000, 30), Ok(()));
        s.note_off(1_750);
        s.leave();
        assert_eq!((s.t0_ms, s.last_off_ms), (None, None));
        // Leaving satellite mode is the one place the hardware guard is invalidated.
        assert_eq!(s.admit(1_800, 30), Ok(()));
        assert_eq!(s.t0_ms, Some(1_800));
    }

    #[test]
    fn u32_wrap_min_off_boundary() {
        let mut s = CarrierSession { t0_ms: None, last_off_ms: Some(u32::MAX - 99) };
        assert_eq!(s.admit(99, 30), Err(Refusal::Busy)); // wrapping gap 199 ms
        assert_eq!(s.t0_ms, None);
        assert_eq!(s.admit(100, 30), Ok(())); // wrapping gap 200 ms
        assert_eq!(s.t0_ms, Some(100));
    }

    #[test]
    fn u32_wrap_timeout_boundary() {
        let mut s = CarrierSession { t0_ms: Some(u32::MAX - 4_999), last_off_ms: None };
        assert_eq!(s.admit(0, 30), Ok(())); // wrapping elapsed 5_000 ms
        assert_eq!(s.admit(24_999, 30), Ok(())); // wrapping elapsed 29_999 ms
        assert_eq!(s.t0_ms, Some(u32::MAX - 4_999));
        assert_eq!(s.admit(25_000, 30), Err(Refusal::ReleasePtt)); // wrapping elapsed 30_000 ms
        assert_eq!(s.t0_ms, None);
    }
}
