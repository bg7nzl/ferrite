//! Who owns the shared decoder slot, and which generation of that ownership is current.
//!
//! The DSP task is the only writer of decoder memory. Other tasks may read [`SlotStatus::mark`]
//! and drop work whose epoch no longer matches. Empty [`on_close`] / [`on_open`] hooks are the
//! later cache-migration points; this stage they do nothing and do not delay a switch.

use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::{Acquire, Release};

/// The decoder or screen that currently owns the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SlotOwner {
    None = 0,
    Afsk = 1,
    Dsc = 2,
    Sstv = 3,
    Acars = 4,
    Ftx = 5,
}

impl SlotOwner {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Afsk,
            2 => Self::Dsc,
            3 => Self::Sstv,
            4 => Self::Acars,
            5 => Self::Ftx,
            _ => Self::None,
        }
    }
}

/// A snapshot of owner and epoch, for callbacks that must notice a later switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotMark {
    pub owner: SlotOwner,
    pub epoch: u32,
}

/// The single published owner and epoch. Packed as `epoch << 8 | owner` so a reader sees one value.
pub struct SlotStatus {
    packed: AtomicU32,
}

impl SlotStatus {
    pub const fn new() -> Self {
        Self { packed: AtomicU32::new(0) }
    }

    pub fn mark(&self) -> SlotMark {
        unpack(self.packed.load(Acquire))
    }

    pub fn owner(&self) -> SlotOwner {
        self.mark().owner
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
        if old.owner != owner || reinstalled {
            self.close();
            self.open(owner)
        } else {
            old
        }
    }

    /// Drop the current owner before its memory is reused. Readers that still hold the old mark
    /// see a new epoch and owner `None`, so they must not touch the union.
    pub fn close(&self) -> SlotMark {
        let old = self.mark();
        on_close(old);
        let next = SlotMark { owner: SlotOwner::None, epoch: old.epoch.wrapping_add(1) };
        self.packed.store(pack(next), Release);
        next
    }

    /// Publish the owner whose memory is now installed. After [`Self::close`] the epoch stays,
    /// so the closed generation and the new owner share one epoch step.
    pub fn open(&self, owner: SlotOwner) -> SlotMark {
        let old = self.mark();
        let epoch = if old.owner == SlotOwner::None { old.epoch } else { old.epoch.wrapping_add(1) };
        let next = SlotMark { owner, epoch };
        self.packed.store(pack(next), Release);
        on_open(next);
        next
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

/// APRS lists may sit in the slot tail: the tail is open, and neither FT8 nor ACARS owns it.
pub fn aprs_cache_ok(mark: SlotMark, tail_open: bool) -> bool {
    tail_open && mark.owner != SlotOwner::Ftx && mark.owner != SlotOwner::Acars
}

/// The ACARS log may sit in the slot tail only while ACARS owns the slot.
pub fn acars_log_ok(mark: SlotMark) -> bool {
    mark.owner == SlotOwner::Acars
}

fn pack(mark: SlotMark) -> u32 {
    (mark.epoch << 8) | mark.owner as u32
}

fn unpack(v: u32) -> SlotMark {
    SlotMark { owner: SlotOwner::from_u8((v & 0xff) as u8), epoch: v >> 8 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_moves_on_owner_change_and_reinstall_only() {
        let s = SlotStatus::new();
        assert_eq!(s.mark(), SlotMark { owner: SlotOwner::None, epoch: 0 });

        let a = s.publish(SlotOwner::Afsk, true);
        assert_eq!(a, SlotMark { owner: SlotOwner::Afsk, epoch: 1 });

        let same = s.publish(SlotOwner::Afsk, false);
        assert_eq!(same, a, "same owner keep-alive must not bump epoch");

        let re = s.publish(SlotOwner::Afsk, true);
        assert_eq!(re.epoch, 2);
        assert_eq!(re.owner, SlotOwner::Afsk);

        let sstv = s.publish(SlotOwner::Sstv, true);
        assert_eq!(sstv, SlotMark { owner: SlotOwner::Sstv, epoch: 3 });
        assert!(!s.is_current(a));
        assert!(s.is_current(sstv));
    }

    #[test]
    fn close_hides_the_old_owner_before_open() {
        let s = SlotStatus::new();
        let afsk = s.publish(SlotOwner::Afsk, true);
        let closed = s.close();
        assert_eq!(closed.owner, SlotOwner::None);
        assert_ne!(closed.epoch, afsk.epoch);
        assert!(!s.is_current(afsk));
        let sstv = s.open(SlotOwner::Sstv);
        assert_eq!(sstv.owner, SlotOwner::Sstv);
        assert_eq!(sstv.epoch, closed.epoch);
        assert!(s.is_current(sstv));
    }

    #[test]
    fn tail_caches_follow_owner_and_open_tail() {
        let none = SlotMark { owner: SlotOwner::None, epoch: 1 };
        let afsk = SlotMark { owner: SlotOwner::Afsk, epoch: 1 };
        let sstv = SlotMark { owner: SlotOwner::Sstv, epoch: 2 };
        let acars = SlotMark { owner: SlotOwner::Acars, epoch: 3 };
        let ftx = SlotMark { owner: SlotOwner::Ftx, epoch: 4 };
        assert!(aprs_cache_ok(none, true));
        assert!(aprs_cache_ok(afsk, true));
        assert!(aprs_cache_ok(sstv, true));
        assert!(!aprs_cache_ok(acars, true));
        assert!(!aprs_cache_ok(ftx, true));
        assert!(!aprs_cache_ok(afsk, false), "a closed tail hides the APRS cache");
        assert!(acars_log_ok(acars));
        assert!(!acars_log_ok(sstv));
        assert!(!acars_log_ok(none));
        let s = SlotStatus::new();
        s.publish(SlotOwner::Afsk, true);
        let closed = s.close();
        assert_eq!(closed.owner, SlotOwner::None);
        assert!(aprs_cache_ok(closed, true), "idle None still keeps the APRS tail");
        assert!(!aprs_cache_ok(closed, false), "a switch closes the tail before reuse");
        assert!(!acars_log_ok(closed));
    }
}
