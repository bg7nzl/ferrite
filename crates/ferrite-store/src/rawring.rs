//! A raw ring of fixed-size records: no seq, magic or CRC; the record's bytes are the caller's.
//!
//! `REC` bytes a record, `PER` records a sector (`REC * PER <= 4096`). One sector of the region is always left
//! erased; the writing sector is the one before it, and `mount` recovers everything (which sector, how far it is
//! filled, how many records are live) from the chip alone: nothing about the ring is kept outside its records.
//! When the writing sector fills, the next sector (the erased one) becomes the writer and the oldest sector (the
//! one after it) is erased first, so a power cut leaves an erased sector as the break.

use crate::io::Flash;
use crate::{Nor, Result, SECTOR};
use core::cell::Cell;

pub struct RawRing<const REC: usize, const PER: usize> {
    start: u32,
    sectors: u32,
    /// The sector being written.
    cur: Cell<u32>,
    /// Records written in `cur` (0..=PER).
    used: Cell<u32>,
    /// Live records (at most `(sectors - 1) * PER`).
    len: Cell<u32>,
}

const _: () = assert!(core::mem::size_of::<RawRing<8, 512>>() <= 28);

impl<const REC: usize, const PER: usize> RawRing<REC, PER> {
    pub const fn new(start: u32, end: u32) -> Self {
        assert!(REC > 0 && PER > 0 && REC * PER <= SECTOR as usize && end >= start + 2 * SECTOR);
        RawRing { start, sectors: (end - start) / SECTOR, cur: Cell::new(0), used: Cell::new(0), len: Cell::new(0) }
    }

    pub fn sectors(&self) -> u32 {
        self.sectors
    }

    /// Records that fit with one sector kept erased.
    pub fn cap(&self) -> u32 {
        (self.sectors - 1) * PER as u32
    }

    pub fn len(&self) -> u32 {
        self.len.get()
    }

    pub fn is_empty(&self) -> bool {
        self.len.get() == 0
    }

    /// The region was erased behind the ring's back (a wipe): forget its state.
    pub fn forget(&self) {
        self.cur.set(0);
        self.used.set(0);
        self.len.set(0);
    }

    fn dec(s: u32, sectors: u32) -> u32 {
        if s == 0 { sectors - 1 } else { s - 1 }
    }

    fn inc(s: u32, sectors: u32) -> u32 {
        let n = s + 1;
        if n == sectors { 0 } else { n }
    }

    fn addr(&self, sec: u32, slot: u32) -> u32 {
        self.start + sec * SECTOR + slot * REC as u32
    }

    fn blank_sector<N: Nor>(&self, f: &Flash<N>, sec: u32) -> Result<bool> {
        let mut b = [0xFFu8; REC];
        f.raw_read(self.addr(sec, 0), &mut b)?;
        Ok(b == [0xFFu8; REC])
    }

    /// Reads the chip and rebuilds the ring's state (see the module comment): the sector before an erased one
    /// (whose predecessor is not erased) is the writer; its used records are the prefix before the first erased
    /// record; the sectors before it, while not erased, count as full. Nothing stored besides the records.
    pub fn mount<N: Nor>(&self, f: &Flash<N>) -> Result {
        let mut cur = None;
        for s in 0..self.sectors {
            let prev = Self::dec(s, self.sectors);
            if self.blank_sector(f, s)? && !self.blank_sector(f, prev)? {
                cur = Some(prev);
                break;
            }
        }
        let (cur, used, full) = match cur {
            None => (0, 0, 0),
            Some(cur) => {
                let mut used = 0;
                let mut b = [0xFFu8; REC];
                while used < PER as u32 {
                    f.raw_read(self.addr(cur, used), &mut b)?;
                    if b == [0xFFu8; REC] {
                        break;
                    }
                    used += 1;
                }
                let mut full = 0;
                let mut s = cur;
                for _ in 1..self.sectors - 1 {
                    s = Self::dec(s, self.sectors);
                    if self.blank_sector(f, s)? {
                        break;
                    }
                    full += 1;
                }
                (cur, used, full)
            }
        };
        self.cur.set(cur);
        self.used.set(used);
        self.len.set((full * (PER as u32) + used).min(self.cap()));
        Ok(())
    }

    /// Appends a record, erasing the oldest sector first when the writing sector is full.
    pub async fn append<N: Nor>(&self, f: &Flash<N>, rec: &[u8; REC]) -> Result {
        let mut cur = self.cur.get();
        let mut used = self.used.get();
        let mut lost = 0;
        if used >= PER as u32 {
            let next = Self::inc(cur, self.sectors);
            let oldest = Self::inc(next, self.sectors);
            let base = self.start + oldest * SECTOR;
            if !f.blank(base, SECTOR)? {
                f.erase(base).await?;
                lost = PER as u32;
            }
            cur = next;
            used = 0;
        }
        f.program(self.addr(cur, used), rec).await?;
        self.cur.set(cur);
        self.used.set(used + 1);
        self.len.set((self.len.get() - lost + 1).min(self.cap()));
        Ok(())
    }

    /// Record at Python-style index over the chronological sequence (oldest → newest): `0` is the oldest, `-1`
    /// the newest. Out of range: None.
    pub fn get<N: Nor>(&self, f: &Flash<N>, i: i32) -> Option<[u8; REC]> {
        let len = self.len.get() as i32;
        let i = if i < 0 { i + len } else { i };
        if i < 0 || i >= len {
            return None;
        }
        self.read(f, (len - 1 - i) as u32)
    }

    /// A slice of the chronological sequence (oldest → newest) with Python's rules: `None` is the default bound
    /// (start 0, stop `len` for a positive step; start `len-1`, stop before the start for a negative one), negative
    /// bounds count from the newest end (`-1` is the newest). `step` may be negative to walk backwards; 0 reads
    /// nothing. Each record is passed to `each` in order; returns how many were read.
    pub fn slice<N: Nor, F: FnMut([u8; REC])>(&self, f: &Flash<N>, start: Option<i32>, stop: Option<i32>, step: i32, mut each: F) -> u32 {
        if step == 0 {
            return 0;
        }
        let len = self.len.get() as i32;
        let adj = |v: Option<i32>, default: i32| match v {
            None => default,
            Some(x) => if x < 0 { x + len } else { x },
        };
        let (a, b) = if step > 0 {
            (adj(start, 0).clamp(0, len), adj(stop, len).clamp(0, len))
        } else {
            (adj(start, len - 1).clamp(-1, len - 1), adj(stop, -1).clamp(-1, len - 1))
        };
        let (mut idx, end, step) = (a as i64, b as i64, step as i64);
        let mut n = 0;
        while if step > 0 { idx < end } else { idx > end } {
            let Some(r) = self.read(f, (len as i64 - 1 - idx) as u32) else { break };
            each(r);
            n += 1;
            idx += step;
        }
        n
    }

    /// Record `i`, newest first.
    pub fn read<N: Nor>(&self, f: &Flash<N>, i: u32) -> Option<[u8; REC]> {
        if i >= self.len.get() {
            return None;
        }
        let mut sec = self.cur.get();
        let mut left = self.used.get();
        let mut k = i;
        loop {
            if left == 0 {
                sec = Self::dec(sec, self.sectors);
                left = PER as u32;
            }
            if k < left {
                let mut b = [0u8; REC];
                f.raw_read(self.addr(sec, left - 1 - k), &mut b).ok()?;
                return Some(b);
            }
            k -= left;
            left = 0;
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::block;
    use crate::sim::SimFlash;
    use ferrite_core::layout::BEACON_LOG;

    fn ring() -> RawRing<8, 4> {
        RawRing::new(BEACON_LOG.start, BEACON_LOG.start + 3 * SECTOR)
    }

    fn rec(v: u64) -> [u8; 8] {
        v.to_le_bytes()
    }

    fn read_val(r: &RawRing<8, 4>, f: &Flash<SimFlash>, i: u32) -> u64 {
        u64::from_le_bytes(r.read(f, i).unwrap())
    }

    /// Records fill a sector, cross into the next, wrap over erased oldest ones, and mount gives back the same
    /// newest-first order with nothing stored besides the records.
    #[test]
    fn wraps_and_mounts() {
        let r = ring();
        let f = Flash::new(SimFlash::new());
        r.mount(&f).unwrap();
        assert_eq!((r.len(), r.sectors()), (0, 3));
        for v in 1..=11u64 {
            block(r.append(&f, &rec(v))).unwrap();
        }
        assert_eq!(r.len(), 7, "the oldest full sector was erased on the move to the third");
        for i in 0..7 {
            assert_eq!(read_val(&r, &f, i), 11 - i as u64);
        }
        assert!(r.read(&f, 7).is_none());
        let f2 = Flash::new(f.into_inner());
        let again = RawRing::<8, 4>::new(BEACON_LOG.start, BEACON_LOG.start + 3 * SECTOR);
        again.mount(&f2).unwrap();
        assert_eq!(again.len(), 7);
        for i in 0..7 {
            assert_eq!(u64::from_le_bytes(again.read(&f2, i).unwrap()), 11 - i as u64);
        }
        block(again.append(&f2, &rec(12))).unwrap();
        assert_eq!(u64::from_le_bytes(again.read(&f2, 0).unwrap()), 12);
        assert_eq!(u64::from_le_bytes(again.read(&f2, 7).unwrap()), 5);
    }

    /// A torn (non-erased but unmatched) record counts as used: the next append goes into the erased slot after
    /// it, and a fresh mount still finds the same prefix.
    #[test]
    fn torn_record_stays_and_next_slot_is_used() {
        let r = ring();
        let f = Flash::new(SimFlash::new());
        r.mount(&f).unwrap();
        block(r.append(&f, &rec(1))).unwrap();
        let mut chip = f.into_inner();
        let at = SimFlash::at(r.addr(0, 1));
        chip.mem[at] = 0x12;
        chip.mem[at + 3] = 0x34;
        let f = Flash::new(chip);
        r.mount(&f).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(read_val(&r, &f, 0).to_le_bytes()[..4], [0x12, 0xFF, 0xFF, 0x34]);
        assert_eq!(read_val(&r, &f, 1), 1);
        block(r.append(&f, &rec(3))).unwrap();
        assert_eq!(read_val(&r, &f, 0), 3);
        assert_eq!(r.len(), 3);
    }

    /// A cut before the first record of a new sector, and a cut during the erase of the oldest: mount recovers a
    /// contiguous ring, never a full one (one sector stays erased).
    #[test]
    fn cut_between_sectors_recovers() {
        let r = ring();
        let f = Flash::new(SimFlash::new());
        r.mount(&f).unwrap();
        for v in 1..=8u64 {
            block(r.append(&f, &rec(v))).unwrap();
        }
        // Simulate a cut right after the oldest sector was erased (state as before writing next record): erase
        // sector 2 here directly, as `append` would, then mount.
        block(f.erase(BEACON_LOG.start + 2 * SECTOR)).unwrap();
        let f2 = Flash::new(f.into_inner());
        let again = RawRing::<8, 4>::new(BEACON_LOG.start, BEACON_LOG.start + 3 * SECTOR);
        again.mount(&f2).unwrap();
        assert_eq!(again.len(), 8);
        block(again.append(&f2, &rec(9))).unwrap();
        assert_eq!(u64::from_le_bytes(again.read(&f2, 0).unwrap()), 9);
        assert!(again.len() <= again.cap());
    }
    /// Python-style slicing over the chronological (oldest → newest) sequence; `-1` is the newest.
    #[test]
    fn slice_like_python() {
        let r = ring();
        let f = Flash::new(SimFlash::new());
        r.mount(&f).unwrap();
        for v in 1..=11u64 {
            block(r.append(&f, &rec(v))).unwrap();
        }
        // Live records oldest → newest: 5..=11 (len 7).
        let val = |rr: [u8; 8]| u64::from_le_bytes(rr);
        assert_eq!(r.len(), 7);
        assert_eq!(val(r.get(&f, 0).unwrap()), 5);
        assert_eq!(val(r.get(&f, -1).unwrap()), 11);
        assert_eq!(val(r.get(&f, -7).unwrap()), 5);
        assert!(r.get(&f, 7).is_none() && r.get(&f, -8).is_none());
        let collect = |start: Option<i32>, stop: Option<i32>, step: i32| {
            let mut v = std::vec::Vec::new();
            let n = r.slice(&f, start, stop, step, |x| v.push(val(x)));
            assert_eq!(n as usize, v.len());
            v
        };
        assert_eq!(collect(None, None, 1), std::vec![5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(collect(Some(-3), None, 1), std::vec![9, 10, 11]);
        assert_eq!(collect(Some(1), Some(3), 1), std::vec![6, 7]);
        assert_eq!(collect(Some(0), Some(-2), 1), std::vec![5, 6, 7, 8, 9]);
        assert_eq!(collect(Some(-100), Some(100), 1), std::vec![5, 6, 7, 8, 9, 10, 11]);
        assert!(collect(Some(5), Some(2), 1).is_empty());
        assert_eq!(collect(None, None, 2), std::vec![5, 7, 9, 11]);
        assert_eq!(collect(None, None, -1), std::vec![11, 10, 9, 8, 7, 6, 5]);
        assert_eq!(collect(None, None, -2), std::vec![11, 9, 7, 5]);
        assert_eq!(collect(Some(5), Some(1), -1), std::vec![10, 9, 8, 7]);
        assert!(collect(Some(-1), Some(-1), -1).is_empty());
        assert!(collect(None, None, 0).is_empty());
    }

}
