//! Who owns the shared decoder slot, and which generation of that ownership is current.
//!
//! The DSP task is the only writer of decoder memory. Other tasks read [`SlotStatus::mark`] and drop work
//! whose epoch no longer matches. The same snapshot carries the arm phase and a derived reason: a closed
//! switch is `SlotPhase::Switching` with owner `None`, while the APRS arm (its decoder Off or running AFSK)
//! is `SlotOwner::Aprs`, `SlotPhase::Restoring` until the UI task finishes its RAM restore, then
//! `SlotPhase::Open` in the same epoch. The empty [`on_close`] / [`on_open`] hooks stay synchronous and
//! non-blocking; later stages use them as the cache-migration points.

use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::{Acquire, Release};
use crate::msg::DecoderKind;

/// The decoder arm that currently owns the slot. `Aprs` covers both its decoder Off and AFSK running; `None`
/// is only published while a switch is closing the old owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SlotOwner {
    Aprs = 0,
    None = 1,
    Dsc = 2,
    Sstv = 3,
    Acars = 4,
    Ftx = 5,
}

impl SlotOwner {
    /// The availability reason of an open arm with this owner (`Aprs` is available; `None` is a close).
    #[must_use]
    pub fn reason(self) -> SlotReason {
        match self {
            SlotOwner::Aprs => SlotReason::None,
            SlotOwner::Ftx => SlotReason::Ftx,
            SlotOwner::Sstv => SlotReason::Sstv,
            SlotOwner::Acars => SlotReason::Acars,
            SlotOwner::Dsc => SlotReason::Dsc,
            SlotOwner::None => SlotReason::Switching,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Aprs,
            2 => Self::Dsc,
            3 => Self::Sstv,
            4 => Self::Acars,
            5 => Self::Ftx,
            _ => Self::None,
        }
    }
}

/// What the owner is doing. `Open` means the announced arm's memory is installed; `Switching` is the close
/// between owners; `Aborting` is the bounded safe exit of an APRS transmission before a non-APRS owner takes the
/// arm; `AbortFailed` holds the APRS arm untouched after that exit could not be confirmed; `Restoring` waits for
/// the UI task's APRS RAM/Flash restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SlotPhase {
    Open = 0,
    Switching = 1,
    Aborting = 2,
    Restoring = 3,
    AbortFailed = 4,
}

impl SlotPhase {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Open,
            1 => Self::Switching,
            2 => Self::Aborting,
            3 => Self::Restoring,
            4 => Self::AbortFailed,
            _ => Self::Switching,
        }
    }
}

/// Why the APRS arm is not available, derived from the one snapshot. `None` means the APRS arm is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SlotReason {
    None = 0,
    Ftx = 1,
    Sstv = 2,
    Acars = 3,
    Dsc = 4,
    Switching = 5,
    Aborting = 6,
    Restoring = 7,
    AbortFailed = 8,
}

impl SlotReason {
    /// The reason a packed snapshot carried (unknown values read as `Switching`, as [`SlotPhase::from_u8`] does).
    #[must_use]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::None,
            1 => Self::Ftx,
            2 => Self::Sstv,
            3 => Self::Acars,
            4 => Self::Dsc,
            5 => Self::Switching,
            6 => Self::Aborting,
            7 => Self::Restoring,
            8 => Self::AbortFailed,
            _ => Self::Switching,
        }
    }

    #[must_use]
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// A snapshot of owner, arm phase and epoch, for callbacks that must notice a later switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotMark {
    pub owner: SlotOwner,
    pub phase: SlotPhase,
    pub epoch: u32,
}

impl SlotMark {
    /// The single derived availability reason of this snapshot.
    #[must_use]
    pub fn reason(self) -> SlotReason {
        match self.phase {
            SlotPhase::Aborting => SlotReason::Aborting,
            SlotPhase::AbortFailed => SlotReason::AbortFailed,
            SlotPhase::Restoring => SlotReason::Restoring,
            SlotPhase::Switching => SlotReason::Switching,
            SlotPhase::Open => self.owner.reason(),
        }
    }

    /// True while the APRS arm is open (decoder Off or AFSK); false for another arm or a transition.
    #[must_use]
    pub fn is_aprs_arm(self) -> bool {
        self.phase == SlotPhase::Open && self.owner == SlotOwner::Aprs
    }
}

/// The single published owner, phase and epoch. Packed as `epoch << 8 | phase << 4 | owner` so a reader sees
/// one value; `SlotStatus::new()` is the default APRS arm at epoch zero, waiting for the UI task's boot restore
/// (`Restoring`, not yet available).
pub struct SlotStatus {
    packed: AtomicU32,
}

impl SlotStatus {
    pub const fn new() -> Self {
        Self { packed: AtomicU32::new(pack(SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Restoring, epoch: 0 })) }
    }

    pub fn mark(&self) -> SlotMark {
        unpack(self.packed.load(Acquire))
    }

    pub fn owner(&self) -> SlotOwner {
        self.mark().owner
    }

    pub fn phase(&self) -> SlotPhase {
        self.mark().phase
    }

    pub fn reason(&self) -> SlotReason {
        self.mark().reason()
    }

    pub fn epoch(&self) -> u32 {
        self.mark().epoch
    }

    pub fn is_current(&self, mark: SlotMark) -> bool {
        self.mark() == mark
    }

    /// Publish a completed switch. Epoch advances when the owner changes or decoder memory is
    /// reinstalled. Same-owner keep-alive (FTX `seq` step that does not reset) leaves epoch alone.
    pub fn publish(&self, owner: SlotOwner, reinstalled: bool) -> SlotMark {
        let old = self.mark();
        if old.owner != owner || !matches!(old.phase, SlotPhase::Open | SlotPhase::Restoring) || reinstalled {
            self.close();
            self.open(owner)
        } else {
            old
        }
    }

    /// Enter the bounded APRS abort handshake before a non-APRS owner takes the arm. The owner stays `Aprs` and the
    /// epoch stays put (the arm memory is still valid for the APRS task's cleanup; it is only unavailable). True
    /// when this call moved an open APRS arm to `Aborting`.
    #[inline(always)]
    pub fn begin_abort(&self) -> bool {
        let v = self.packed.load(Acquire);
        if v & 0xf != SlotOwner::Aprs as u32 || (v >> 4) & 0xf != SlotPhase::Open as u32 {
            return false;
        }
        let next = (v & !(0xf << 4)) | ((SlotPhase::Aborting as u32) << 4);
        self.packed.compare_exchange(v, next, Release, Acquire).is_ok()
    }

    /// Target withdrawn during an abort/failed abort: after the safe exit is confirmed, go straight to a fresh
    /// `Restoring` epoch (the UI task rebuilds the APRS state; the arm memory was never overwritten). Same owner;
    /// the epoch advances so no stale restored epoch matches. Kept for callers that choose a full soft restart;
    /// the firmware's abort-resume uses [`Self::abort_resumed`] (same epoch, no rebuild).
    pub fn abort_withdrawn(&self) -> Result<SlotMark, SlotMark> {
        let v = self.packed.load(Acquire);
        let phase = (v >> 4) & 0xf;
        if v & 0xf != SlotOwner::Aprs as u32 || (phase != SlotPhase::Aborting as u32 && phase != SlotPhase::AbortFailed as u32) {
            return Err(self.mark());
        }
        let epoch = (v >> 8).wrapping_add(1);
        let next = SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Restoring, epoch };
        if self.packed.compare_exchange(v, pack(next), Release, Acquire).is_ok() { Ok(next) } else { Err(self.mark()) }
    }

    /// The safe exit was confirmed and no non-APRS owner is taking the arm: reopen the APRS arm in the same epoch.
    /// Its memory was never overwritten during the abort, so it stays valid and no soft restart is needed.
    pub fn abort_resumed(&self) -> Result<SlotMark, SlotMark> {
        let old = self.mark();
        if old.owner != SlotOwner::Aprs || !matches!(old.phase, SlotPhase::Aborting | SlotPhase::AbortFailed) {
            return Err(old);
        }
        let next = SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Open, epoch: old.epoch };
        if self.packed.compare_exchange(pack(old), pack(next), Release, Acquire).is_ok() { Ok(next) } else { Err(self.mark()) }
    }

    /// The bounded wait ran out or a required confirmation is missing. Keeps the APRS arm/epoch and its memory
    /// untouched, and publishes the explicit failure phase so the gate stays unavailable and no automatic switch
    /// happens.
    pub fn abort_failed(&self) -> Result<SlotMark, SlotMark> {
        let old = self.mark();
        if old.owner != SlotOwner::Aprs || old.phase != SlotPhase::Aborting {
            return Err(old);
        }
        let next = SlotMark { phase: SlotPhase::AbortFailed, ..old };
        if self.packed.compare_exchange(pack(old), pack(next), Release, Acquire).is_ok() { Ok(next) } else { Err(self.mark()) }
    }

    /// Re-enter the abort wait from `AbortFailed` after a new target request (a user action, never automatic). Same
    /// owner and epoch: the arm memory is still the APRS arm's.
    pub fn retry_abort(&self) -> Result<SlotMark, SlotMark> {
        let old = self.mark();
        if old.owner != SlotOwner::Aprs || !matches!(old.phase, SlotPhase::AbortFailed | SlotPhase::Aborting) {
            return Err(old);
        }
        if old.phase == SlotPhase::Aborting {
            return Ok(old);
        }
        let next = SlotMark { phase: SlotPhase::Aborting, ..old };
        if self.packed.compare_exchange(pack(old), pack(next), Release, Acquire).is_ok() { Ok(next) } else { Err(self.mark()) }
    }

    /// Drop the current owner before its memory is reused. Readers that still hold the old mark
    /// see a new epoch, owner `None` and phase `Switching`, so they must not touch the union.
    pub fn close(&self) -> SlotMark {
        let old = self.mark();
        on_close(old);
        let next = SlotMark { owner: SlotOwner::None, phase: SlotPhase::Switching, epoch: old.epoch.wrapping_add(1) };
        self.packed.store(pack(next), Release);
        next
    }

    /// Publish the owner whose memory is now installed. After [`Self::close`] the epoch stays,
    /// so the closed generation and the new owner share one epoch step. The APRS arm opens in
    /// `Restoring`; the UI task publishes `Open` in the same epoch once its RAM restore is complete.
    pub fn open(&self, owner: SlotOwner) -> SlotMark {
        let old = self.mark();
        let epoch = if old.owner == SlotOwner::None && old.phase == SlotPhase::Switching { old.epoch } else { old.epoch.wrapping_add(1) };
        let phase = if owner == SlotOwner::Aprs { SlotPhase::Restoring } else { SlotPhase::Open };
        let next = SlotMark { owner, phase, epoch };
        self.packed.store(pack(next), Release);
        on_open(next);
        next
    }

    /// UI finish of the APRS restore: `Restoring` -> `Open` in the same epoch (never bumps the epoch).
    /// `Ok(mark)` is the restored snapshot; `Err(current)` means the epoch/owner moved meanwhile.
    #[inline(always)]
    pub fn restore_done(&self, epoch: u32) -> Result<SlotMark, SlotMark> {
        let old = self.mark();
        if old.owner != SlotOwner::Aprs || old.epoch != epoch || !matches!(old.phase, SlotPhase::Restoring | SlotPhase::Open) {
            return Err(old);
        }
        if old.phase == SlotPhase::Open {
            return Ok(old);
        }
        let next = SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Open, epoch };
        if self.packed.compare_exchange(pack(old), pack(next), Release, Acquire).is_ok() {
            on_open(next);
            Ok(next)
        } else {
            Err(self.mark())
        }
    }
}

impl Default for SlotStatus {
    fn default() -> Self {
        Self::new()
    }
}

/// Close the old owner. Empty in this stage: must stay synchronous and non-blocking.
pub fn on_close(_old: SlotMark) {}

/// Open the new owner. Empty in this stage: must stay synchronous and non-blocking.
pub fn on_open(_new: SlotMark) {}

/// Identity and acceptance rule for one APRS AFSK send: the APRS arm epoch it belongs to and a per-send token.
/// The token makes an old `AFSK_DONE` unable to end a later send in the same session; the epoch makes an old
/// `AFSK_TX`/`AFSK_DONE` unable to cross a switch or soft restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendTag {
    pub epoch: u32,
    pub token: u32,
}

impl SendTag {
    #[must_use]
    pub const fn new(epoch: u32, token: u32) -> Self {
        Self { epoch, token }
    }

    /// Whether the DSP task may play a burst tagged `self` in the current snapshot, given whether an abort is in
    /// progress. Only an open APRS arm at the same epoch plays; a stale epoch, another arm, or an abort drops it.
    #[must_use]
    pub fn accepts_burst(self, mark: SlotMark, aborting: bool) -> bool {
        !aborting && self.token != 0 && mark.owner == SlotOwner::Aprs && mark.phase == SlotPhase::Open && mark.epoch == self.epoch
    }

    /// Whether an `AFSK_DONE` carrying `done` belongs to the send tagged `self`: only the same epoch and token.
    #[must_use]
    pub fn accepts_done(self, done: Self) -> bool {
        self.token != 0 && self == done
    }
}

/// A per-session source of nonzero send tokens. Wraps without yielding zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendTokens {
    next: u32,
}

impl SendTokens {
    #[must_use]
    pub const fn new() -> Self {
        Self { next: 1 }
    }

    #[must_use]
    pub fn take(&mut self) -> u32 {
        let t = self.next;
        self.next = self.next.wrapping_add(1);
        if self.next == 0 {
            self.next = 1;
        }
        t
    }
}

impl Default for SendTokens {
    fn default() -> Self {
        Self::new()
    }
}

/// The bounded wait for an APRS abort's safe exit (DSP play stopped and Radio unkey confirmed), ms.
pub const ABORT_TIMEOUT_MS: u32 = 2_000;

/// Whether an abort wait that began at `since_ms` has run past [`ABORT_TIMEOUT_MS`] at `now_ms` (wrapping).
#[must_use]
pub fn abort_timed_out(since_ms: u32, now_ms: u32) -> bool {
    now_ms.wrapping_sub(since_ms) > ABORT_TIMEOUT_MS
}

/// The Radio-unkey confirmation rule for an APRS abort: our data key-up flag is clear, the Radio task processed the
/// data unkey (`ack_moved` since the unkey was handed over), and the live snapshot no longer reports the APRS slot
/// keyed (`live_keyed_aprs`). A hardware PTT/cross-band key-up that is not ours is never unkeyed; while it holds
/// slot C the confirmation waits (and the abort times out into `AbortFailed` instead of touching it).
#[must_use]
pub fn aprs_unkey_confirmed(data_keyed: bool, live_keyed_aprs: bool, ack_moved: bool) -> bool {
    !data_keyed && !live_keyed_aprs && ack_moved
}

/// Drop a stale APRS AFSK request when the APRS arm is not the open owner (another owner took the slot, or
/// the arm is Restoring after a soft restart). The DSP task calls this before deciding the next arm; leaving a
/// local `Afsk` request behind would install AFSK on the next unrelated `sync_slot` even when APRS decoding is off.
#[inline(always)]
pub fn normalize_aprs_request(request: &mut DecoderKind, owner: SlotOwner, arm_open: bool) {
    if *request == DecoderKind::Afsk && !(owner == SlotOwner::Aprs && arm_open) {
        *request = DecoderKind::Off;
    }
}

/// The ACARS log sits in the ACARS arm: it is live only while that arm is open.
pub fn acars_log_ok(mark: SlotMark) -> bool {
    mark.phase == SlotPhase::Open && mark.owner == SlotOwner::Acars
}

const fn pack(mark: SlotMark) -> u32 {
    (mark.epoch << 8) | ((mark.phase as u32) << 4) | mark.owner as u32
}

fn unpack(v: u32) -> SlotMark {
    SlotMark {
        owner: SlotOwner::from_u8((v & 0xf) as u8),
        phase: SlotPhase::from_u8(((v >> 4) & 0xf) as u8),
        epoch: v >> 8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(owner: SlotOwner, epoch: u32) -> SlotMark {
        SlotMark { owner, phase: SlotPhase::Open, epoch }
    }

    fn switching(epoch: u32) -> SlotMark {
        SlotMark { owner: SlotOwner::None, phase: SlotPhase::Switching, epoch }
    }

    fn restoring(epoch: u32) -> SlotMark {
        SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Restoring, epoch }
    }

    fn aprs_available(m: SlotMark, restored: Option<u32>) -> bool {
        m.is_aprs_arm() && restored == Some(m.epoch)
    }

    fn aprs_gate_reason(m: SlotMark, restored: Option<u32>) -> SlotReason {
        if aprs_available(m, restored) {
            SlotReason::None
        } else if m.owner == SlotOwner::Aprs && matches!(m.phase, SlotPhase::Open | SlotPhase::Restoring) {
            SlotReason::Restoring
        } else {
            m.reason()
        }
    }

    #[test]
    fn epoch_moves_on_owner_change_and_reinstall_only() {
        let s = SlotStatus::new();
        assert_eq!(s.mark(), restoring(0), "the default arm is APRS waiting for its boot restore");
        assert!(!s.mark().is_aprs_arm());
        assert_eq!(s.reason(), SlotReason::Restoring);

        let done = s.restore_done(0).unwrap();
        assert_eq!(done, open(SlotOwner::Aprs, 0), "UI restore opens the same epoch");
        assert!(s.is_current(done));

        let a = s.publish(SlotOwner::Aprs, true);
        assert_eq!(a, restoring(1), "reinstall opens Restoring again");

        let same = s.publish(SlotOwner::Aprs, false);
        assert_eq!(same, a, "same owner keep-alive must not bump epoch");

        let re = s.publish(SlotOwner::Aprs, true);
        assert_eq!(re.epoch, 2);
        assert_eq!(re.owner, SlotOwner::Aprs);

        let sstv = s.publish(SlotOwner::Sstv, true);
        assert_eq!(sstv, open(SlotOwner::Sstv, 3));
        assert!(!s.is_current(a));
        assert!(s.is_current(sstv));
    }

    /// T2 review: APRS was running AFSK, then FTX took the arm; on returning during Restoring and after the
    /// restore with decoding off, the stale request must be Off (never install AFSK again).
    #[test]
    fn stale_aprs_afsk_request_resets_after_switch_and_restore() {
        let s = SlotStatus::new();
        let restored = s.restore_done(0).unwrap();
        assert!(s.mark().is_aprs_arm());
        let mut req = DecoderKind::Afsk;
        normalize_aprs_request(&mut req, SlotOwner::Aprs, s.mark().is_aprs_arm());
        assert_eq!(req, DecoderKind::Afsk, "restored APRS arm keeps a live request");
        // FTX takes the arm: close/open FTX, request reset.
        s.close();
        let ftx = s.open(SlotOwner::Ftx);
        normalize_aprs_request(&mut req, SlotOwner::Ftx, ftx.is_aprs_arm());
        assert_eq!(req, DecoderKind::Off);
        // Back to APRS: DSP opens Restoring in the same epoch step; a stale Afsk request resets again.
        s.close();
        let restoring = s.open(SlotOwner::Aprs);
        assert_eq!(restoring.phase, SlotPhase::Restoring);
        let mut stale = DecoderKind::Afsk;
        normalize_aprs_request(&mut stale, SlotOwner::Aprs, restoring.is_aprs_arm());
        assert_eq!(stale, DecoderKind::Off);
        let done = s.restore_done(restoring.epoch).unwrap();
        assert_eq!(done.epoch, restoring.epoch);
        assert_eq!(restored.epoch + 2, done.epoch);
        assert_eq!(stale, DecoderKind::Off, "UI restore with decoding off leaves the decoder Off");
    }

    #[test]
    fn restore_done_is_same_epoch_and_not_repeated() {
        let s = SlotStatus::new();
        let good = s.restore_done(0).unwrap();
        assert_eq!(good, open(SlotOwner::Aprs, 0));
        assert_eq!(s.restore_done(0).unwrap(), good, "idempotent while open");
        let closed = s.close();
        assert_eq!(closed.epoch, 1);
        assert!(s.restore_done(0).is_err(), "old epoch or closed arm refuses");
        assert_eq!(s.mark(), closed);
        let sstv = s.open(SlotOwner::Sstv);
        assert!(s.restore_done(sstv.epoch).is_err(), "not an APRS arm");
    }

    #[test]
    fn close_hides_the_old_owner_before_open() {
        let s = SlotStatus::new();
        let aprs = s.restore_done(0).unwrap();
        let closed = s.close();
        assert_eq!(closed.owner, SlotOwner::None);
        assert_eq!(closed.phase, SlotPhase::Switching);
        assert_ne!(closed.epoch, aprs.epoch);
        assert!(!s.is_current(aprs));
        assert_eq!(s.reason(), SlotReason::Switching);
        let sstv = s.open(SlotOwner::Sstv);
        assert_eq!(sstv.owner, SlotOwner::Sstv);
        assert_eq!(sstv.phase, SlotPhase::Open);
        assert_eq!(sstv.epoch, closed.epoch);
        assert!(s.is_current(sstv));
        assert_eq!(s.reason(), SlotReason::Sstv);
    }

    #[test]
    fn snapshot_distinguishes_aprs_off_from_switching_and_other_owners() {
        let aprs_off = open(SlotOwner::Aprs, 4);
        assert!(aprs_off.is_aprs_arm());
        assert_eq!(aprs_off.reason(), SlotReason::None);
        assert!(aprs_available(aprs_off, Some(4)));
        assert_eq!(aprs_gate_reason(aprs_off, None), SlotReason::Restoring);
        assert!(!acars_log_ok(aprs_off));

        let restoring = restoring(8);
        assert!(!restoring.is_aprs_arm());
        assert_eq!(restoring.reason(), SlotReason::Restoring);
        assert_eq!(aprs_gate_reason(restoring, Some(8)), SlotReason::Restoring);
        assert!(!acars_log_ok(restoring));

        let closed = switching(5);
        assert!(!closed.is_aprs_arm());
        assert_eq!(closed.reason(), SlotReason::Switching);
        assert_eq!(aprs_gate_reason(closed, Some(4)), SlotReason::Switching);
        assert!(!acars_log_ok(closed));

        for (owner, reason) in [
            (SlotOwner::Ftx, SlotReason::Ftx),
            (SlotOwner::Sstv, SlotReason::Sstv),
            (SlotOwner::Acars, SlotReason::Acars),
            (SlotOwner::Dsc, SlotReason::Dsc),
        ] {
            let m = open(owner, 6);
            assert!(!m.is_aprs_arm());
            assert_eq!(m.reason(), reason);
            assert_eq!(aprs_gate_reason(m, Some(4)), reason);
            assert_eq!(acars_log_ok(m), owner == SlotOwner::Acars);
        }
    }

    #[test]
    fn abort_transitions_keep_the_arm_and_epoch_until_the_switch() {
        let s = SlotStatus::new();
        let opened = s.restore_done(0).unwrap();
        assert!(s.begin_abort());
        let abort = s.mark();
        assert_eq!(abort, SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Aborting, epoch: opened.epoch });
        assert!(!s.begin_abort(), "not again while aborting");
        assert!(!s.mark().is_aprs_arm());
        assert_eq!(s.reason(), SlotReason::Aborting);
        assert!(s.restore_done(0).is_err(), "no restore during abort");
        let failed = s.abort_failed().unwrap();
        assert_eq!(failed, SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::AbortFailed, epoch: opened.epoch });
        assert_eq!(s.reason(), SlotReason::AbortFailed);
        assert!(!s.mark().is_aprs_arm());
        assert!(s.abort_failed().is_err(), "not twice");
        let retry = s.retry_abort().unwrap();
        assert_eq!(retry, abort, "retry re-enters the same epoch");
        let closed = s.close();
        assert_eq!(closed.epoch, opened.epoch + 1);
        assert_eq!(closed.phase, SlotPhase::Switching);
        let ftx = s.open(SlotOwner::Ftx);
        assert_eq!(ftx, open(SlotOwner::Ftx, opened.epoch + 1));
        // No abort can begin from a restored/other arm or a non-open APRS arm.
        let s = SlotStatus::new();
        assert!(!s.begin_abort(), "restoring is not an open arm");
        let _ = s.restore_done(0).unwrap();
        let _ = s.close();
        let _ = s.open(SlotOwner::Sstv);
        assert!(!s.begin_abort());
        assert!(s.abort_failed().is_err());
        assert!(s.retry_abort().is_err());
    }

    #[test]
    fn abort_withdraw_transitions_straight_to_a_fresh_restoring_epoch() {
        let s = SlotStatus::new();
        let opened = s.restore_done(0).unwrap();
        let _ = s.begin_abort();
        let restoring = s.abort_withdrawn().unwrap();
        assert_eq!(restoring, SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Restoring, epoch: opened.epoch + 1 });
        assert!(!s.mark().is_aprs_arm());
        assert_eq!(s.reason(), SlotReason::Restoring);
        let done = s.restore_done(restoring.epoch).unwrap();
        assert_eq!(done, SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Open, epoch: restoring.epoch });
        // Failed abort and aborting both allow it; not an open/other arm.
        let s2 = SlotStatus::new();
        assert!(s2.abort_withdrawn().is_err(), "restoring is not an abort");
        let _ = s2.restore_done(0).unwrap();
        assert!(s2.abort_withdrawn().is_err(), "open is not an abort");
        let _ = s2.begin_abort();
        let _ = s2.abort_failed().unwrap();
        assert!(s2.abort_withdrawn().is_ok());
    }

    /// T4: a safe exit with no non-APRS owner taking the arm reopens the same APRS arm/epoch without a soft restart.
    #[test]
    fn abort_without_a_taking_owner_reopens_the_same_arm() {
        let s = SlotStatus::new();
        let opened = s.restore_done(0).unwrap();
        assert!(s.begin_abort());
        assert_eq!(s.abort_resumed().unwrap(), opened, "same epoch and owner, Open again");
        assert!(s.mark().is_aprs_arm());
        assert_eq!(s.reason(), SlotReason::None);
        // AbortFailed can also resume once the safe exit is confirmed, and refuses a non-abort phase/owner.
        assert!(s.begin_abort());
        let _ = s.abort_failed().unwrap();
        assert_eq!(s.abort_resumed().unwrap(), opened);
        assert!(s.abort_resumed().is_err(), "open arm is not an abort");
        let _ = s.close();
        let _ = s.open(SlotOwner::Ftx);
        assert!(s.abort_resumed().is_err(), "another owner is not the APRS arm");
    }

    #[test]
    fn withdrawing_an_abort_target_soft_restores_aprs() {
        let s = SlotStatus::new();
        let opened = s.restore_done(0).unwrap();
        assert!(s.begin_abort());
        let closed = s.close();
        let restoring = s.open(SlotOwner::Aprs);
        assert_eq!(restoring.epoch, opened.epoch + 1);
        assert_eq!(closed.epoch, restoring.epoch);
        assert_eq!(restoring.phase, SlotPhase::Restoring);
        assert!(!restoring.is_aprs_arm());
        let done = s.restore_done(restoring.epoch).unwrap();
        assert_eq!(done, open(SlotOwner::Aprs, restoring.epoch));
        assert_eq!(s.reason(), SlotReason::None);
    }

    #[test]
    fn abort_wait_timeout_is_bounded_and_wrap_safe() {
        assert!(!abort_timed_out(1_000, 1_000));
        assert!(!abort_timed_out(1_000, 1_000 + ABORT_TIMEOUT_MS));
        assert!(abort_timed_out(1_000, 1_000 + ABORT_TIMEOUT_MS + 1));
        assert!(abort_timed_out(u32::MAX - 100, 1_900), "wrapping elapsed 2001 ms");
    }

    #[test]
    fn send_tags_isolate_stale_bursts_and_completions() {
        let mark = open(SlotOwner::Aprs, 7);
        let tag = SendTag::new(7, 1);
        assert!(tag.accepts_burst(mark, false));
        assert!(!tag.accepts_burst(mark, true), "aborting never starts a burst");
        assert!(!tag.accepts_burst(open(SlotOwner::Aprs, 8), false), "old epoch");
        assert!(!tag.accepts_burst(open(SlotOwner::Ftx, 7), false), "other owner");
        assert!(!tag.accepts_burst(SlotMark { owner: SlotOwner::Aprs, phase: SlotPhase::Aborting, epoch: 7 }, false));
        assert!(!SendTag::new(7, 0).accepts_burst(mark, false), "zero token never accepted");

        assert!(tag.accepts_done(SendTag::new(7, 1)));
        assert!(!tag.accepts_done(SendTag::new(7, 2)), "stale completion token");
        assert!(!tag.accepts_done(SendTag::new(6, 1)), "stale epoch");
        assert!(!tag.accepts_done(SendTag::new(7, 0)));

        let mut tokens = SendTokens::new();
        let a = tokens.take();
        let b = tokens.take();
        assert_ne!(a, 0);
        assert_ne!(a, b);
        assert_eq!((a, b), (1, 2));
    }

    #[test]
    fn unkey_confirmation_needs_the_radio_ack_and_clear_aprs_key() {
        assert!(aprs_unkey_confirmed(false, false, true));
        assert!(!aprs_unkey_confirmed(true, false, true), "still marked data keyed");
        assert!(!aprs_unkey_confirmed(false, true, true), "slot C still keyed in live");
        assert!(!aprs_unkey_confirmed(false, false, false), "unkey not acknowledged yet");
        assert_eq!(SlotOwner::Ftx.reason(), SlotReason::Ftx);
        assert_eq!(SlotOwner::Aprs.reason(), SlotReason::None);
    }
}
