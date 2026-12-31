//! A small buffered reader over one segment of the image, and the source layers' record heads
//! (`tianmap/BIN_FORMAT.md` §2, §4, §5, §6). A record (a chain, a ring, a feature) is decoded in one go; the
//! job keeps the offset of the next record between pages, so nothing here has to survive a page boundary.

use super::image::{le16, le32, Read};

/// The most points a road or rail chain may have. The longest in the four sample tiles is 115.
pub const MAX_CHAIN: usize = 128;
/// The most POI classes a tile may name (the canonical ten).
pub const MAX_CLASSES: usize = 10;
/// The side of a version 2 spatial block, in grid units (TMAP_FORMAT.md §3.1).
pub const BLOCK: i32 = 375;
/// Bytes of a version 2 block header: `nbx`, `nby`, reserved.
pub const BLOCK_HEAD_LEN: u32 = 8;
/// Bytes of one block entry.
pub const BLOCK_ENTRY_LEN: u32 = 12;

/// A version 2 block header (`nbx`, `nby`, reserved and where the entries start).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHead {
    pub nbx: u16,
    pub nby: u16,
    /// The offset in the segment of the first entry.
    pub entries_at: u32,
    pub nblocks: u32,
}

/// Reads and checks a version 2 block header at `at` in the segment at `base`.
pub fn block_head(read: Read, base: u32, at: u32, seg_len: u32) -> Option<BlockHead> {
    if at.checked_add(BLOCK_HEAD_LEN).is_none_or(|end| end > seg_len) {
        return None;
    }
    let mut b = [0u8; BLOCK_HEAD_LEN as usize];
    read(base.checked_add(at)?, &mut b).then_some(())?;
    let nbx = le16(&b, 0);
    let nby = le16(&b, 2);
    if nbx == 0 || nby == 0 || le32(&b, 4) != 0 {
        return None;
    }
    let nblocks = nbx as u32 * nby as u32;
    let entries_at = at + BLOCK_HEAD_LEN;
    let table_end = (entries_at as u64).checked_add(nblocks as u64 * BLOCK_ENTRY_LEN as u64)?;
    if table_end > seg_len as u64 {
        return None;
    }
    Some(BlockHead { nbx, nby, entries_at, nblocks })
}

/// One version 2 block entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockEntry {
    pub off: u32,
    pub count: u16,
    pub reach: u16,
    pub key: u32,
}

/// Reads one block entry at an absolute flash address.
pub fn block_entry(read: Read, addr: u32) -> Option<BlockEntry> {
    let mut b = [0u8; BLOCK_ENTRY_LEN as usize];
    if !read(addr, &mut b) {
        return None;
    }
    Some(BlockEntry {
        off: le32(&b, 0),
        count: le16(&b, 4),
        reach: le16(&b, 6),
        key: le32(&b, 8),
    })
}

/// A record that does not follow the source format. The layer stops there; nothing else is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damaged;

/// Reads a segment forward through a caller-owned buffer of a few dozen bytes.
pub struct Reader<'a> {
    read: Read<'a>,
    /// The absolute address of the segment's first byte.
    base: u32,
    /// The offset, in the segment, of the next byte to fetch from flash.
    pos: u32,
    /// The offset one past the segment's last byte.
    end: u32,
    buf: &'a mut [u8],
    at: usize,
    len: usize,
}

impl<'a> Reader<'a> {
    /// A reader over `[pos, end)` of the segment at `base` (absolute flash address).
    pub fn new(read: Read<'a>, base: u32, pos: u32, end: u32, buf: &'a mut [u8]) -> Self {
        Reader { read, base, pos, end, buf, at: 0, len: 0 }
    }

    /// The offset, in the segment, of the next byte to be handed out.
    pub fn pos(&self) -> u32 {
        self.pos - (self.len - self.at) as u32
    }

    /// Bytes left before the end of the segment.
    pub fn left(&self) -> u32 {
        self.end - self.pos()
    }

    fn fill(&mut self) -> bool {
        if self.pos >= self.end || self.buf.is_empty() {
            return false;
        }
        let n = ((self.end - self.pos) as usize).min(self.buf.len());
        if !(self.read)(self.base + self.pos, &mut self.buf[..n]) {
            return false;
        }
        self.pos += n as u32;
        self.at = 0;
        self.len = n;
        true
    }

    pub fn u8(&mut self) -> Option<u8> {
        if self.at == self.len && !self.fill() {
            return None;
        }
        let b = self.buf[self.at];
        self.at += 1;
        Some(b)
    }

    /// The source format's integer: zigzag, then unsigned LEB128. `None` at the end of the segment or when it
    /// does not fit 32 bits.
    pub fn svarint(&mut self) -> Option<i32> {
        let mut u = 0u32;
        let mut shift = 0;
        loop {
            let b = self.u8()?;
            if shift > 28 || (shift == 28 && b > 0x0F) {
                return None;
            }
            u |= ((b & 0x7F) as u32) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        Some(((u >> 1) as i32) ^ -((u & 1) as i32))
    }

    /// Moves forward `n` bytes: false when the segment ends first.
    pub fn skip(&mut self, n: u32) -> bool {
        let have = (self.len - self.at) as u32;
        if n <= have {
            self.at += n as usize;
            return true;
        }
        self.pos += n - have;
        self.at = 0;
        self.len = 0;
        self.pos <= self.end
    }

    /// Hands out exactly `out.len()` bytes: false when the segment ends first.
    pub fn take(&mut self, out: &mut [u8]) -> bool {
        let mut done = 0;
        while done < out.len() {
            if self.at == self.len && !self.fill() {
                return false;
            }
            let n = (self.len - self.at).min(out.len() - done);
            out[done..done + n].copy_from_slice(&self.buf[self.at..self.at + n]);
            self.at += n;
            done += n;
        }
        true
    }
}

/// Reads `buf.len()` bytes at an absolute flash address: false when it can't.
pub fn read_at(read: Read, addr: u32, buf: &mut [u8]) -> bool {
    read(addr, buf)
}

/// One chain's class runs: the chain has `n` points, so `n - 1` edges, in runs of one class.
pub struct ClassRuns {
    pub n: u16,
    pub nruns: u8,
    /// Each run's length in edges and its class (0 expressway, 1 class 1–3, 2 other).
    pub len: [u8; MAX_CHAIN],
    pub class: [u8; MAX_CHAIN],
}

impl ClassRuns {
    pub const fn new() -> Self {
        ClassRuns { n: 0, nruns: 0, len: [0; MAX_CHAIN], class: [0; MAX_CHAIN] }
    }
}

/// Reads one road chain's head: its point count and class runs. The RN runs are read and dropped, so the
/// reader is left at the chain's first point. `Ok(false)` at the end of the layer; `Err(Damaged)` on damaged data.
pub fn chain_classes(r: &mut Reader, nstrings: u16, out: &mut ClassRuns) -> Result<bool, Damaged> {
    if r.left() == 0 {
        return Ok(false);
    }
    let Some(n) = r.svarint() else { return Err(Damaged) };
    if !(2..=MAX_CHAIN as i32).contains(&n) {
        return Err(Damaged);
    }
    out.n = n as u16;
    let tag = r.u8().ok_or(Damaged)?;
    let mut edges = 0i32;
    if tag <= 2 {
        out.nruns = 1;
        out.len[0] = (n - 1) as u8;
        out.class[0] = tag;
        edges = n - 1;
    } else if tag == 3 {
        let nruns = r.svarint().ok_or(Damaged)?;
        if !(1..=MAX_CHAIN as i32).contains(&nruns) {
            return Err(Damaged);
        }
        out.nruns = nruns as u8;
        for i in 0..nruns as usize {
            let len = r.svarint().ok_or(Damaged)? + 1;
            let class = r.u8().ok_or(Damaged)?;
            if !(1..=MAX_CHAIN as i32).contains(&len) || class > 2 {
                return Err(Damaged);
            }
            out.len[i] = len as u8;
            out.class[i] = class;
            edges += len;
        }
    } else {
        return Err(Damaged);
    }
    if edges != n - 1 {
        return Err(Damaged);
    }
    let rn = r.svarint().ok_or(Damaged)?;
    if rn == nstrings as i32 + 1 {
        let nruns = r.svarint().ok_or(Damaged)?;
        if !(1..=MAX_CHAIN as i32).contains(&nruns) {
            return Err(Damaged);
        }
        let mut rn_edges = 0i32;
        for _ in 0..nruns {
            let len = r.svarint().ok_or(Damaged)? + 1;
            let idx = r.svarint().ok_or(Damaged)?;
            if !(1..=MAX_CHAIN as i32).contains(&len) || idx < 0 || idx > nstrings as i32 {
                return Err(Damaged);
            }
            rn_edges += len;
        }
        if rn_edges != n - 1 {
            return Err(Damaged);
        }
    } else if rn < 0 || rn > nstrings as i32 + 1 {
        return Err(Damaged);
    }
    Ok(true)
}

/// A rail (or other plain line) chain's point count: `Ok(None)` at the end of the layer, `Err(Damaged)` on damaged data.
pub fn line_count(r: &mut Reader) -> Result<Option<u16>, Damaged> {
    if r.left() == 0 {
        return Ok(None);
    }
    let Some(n) = r.svarint() else { return Err(Damaged) };
    if !(2..=MAX_CHAIN as i32).contains(&n) {
        return Err(Damaged);
    }
    Ok(Some(n as u16))
}

/// The next point of a chain or ring: its delta from the one before. `Err(Damaged)` on damaged data.
pub fn point(r: &mut Reader, x: &mut i32, y: &mut i32) -> Result<(), Damaged> {
    let dx = r.svarint().ok_or(Damaged)?;
    let dy = r.svarint().ok_or(Damaged)?;
    *x = x.checked_add(dx).ok_or(Damaged)?;
    *y = y.checked_add(dy).ok_or(Damaged)?;
    Ok(())
}

/// A POI layer's head: its classes, how many names and points it has, and where the points start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoiHead {
    pub n_classes: u8,
    pub class: [[u8; 2]; MAX_CLASSES],
    pub n_names: u16,
    pub n_points: u16,
    /// The offset, in the segment, of the first point record.
    pub points_at: u32,
}

/// Reads a POI layer's head: version, the class codes, then skips the name table. `None` when it is not
/// version 2 or the head does not fit.
pub fn poi_head(r: &mut Reader) -> Option<PoiHead> {
    if r.u8()? != 2 {
        return None;
    }
    let nc = r.svarint()?;
    if !(0..=MAX_CLASSES as i32).contains(&nc) {
        return None;
    }
    let mut class = [[0u8; 2]; MAX_CLASSES];
    for c in class.iter_mut().take(nc as usize) {
        if r.svarint()? != 2 || !r.take(c) {
            return None;
        }
    }
    let nn = r.svarint()?;
    if !(0..=0xFFFF).contains(&nn) {
        return None;
    }
    for _ in 0..nn {
        let zh = r.svarint()?;
        if !(0..64).contains(&zh) || !r.skip(zh as u32) {
            return None;
        }
        let py = r.svarint()?;
        if !(0..64).contains(&py) || !r.skip(py as u32) {
            return None;
        }
    }
    let np = r.svarint()?;
    if !(0..=0xFFFF).contains(&np) {
        return None;
    }
    Some(PoiHead { n_classes: nc as u8, class, n_names: nn as u16, n_points: np as u16, points_at: r.pos() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{vec, vec::Vec};

    fn put(buf: &mut Vec<u8>, v: i32) {
        let mut u = ((v << 1) ^ (v >> 31)) as u32;
        loop {
            let b = (u & 0x7F) as u8;
            u >>= 7;
            if u == 0 {
                buf.push(b);
                return;
            }
            buf.push(b | 0x80);
        }
    }

    /// A reader over a segment in RAM, as the flash would answer it: `reader!(r, &data, &mut buf);`.
    macro_rules! reader {
        ($r:ident, $data:expr, $buf:expr) => {
            let data: &[u8] = $data;
            let mut read = move |at: u32, out: &mut [u8]| {
                let at = at as usize;
                if at + out.len() > data.len() {
                    return false;
                }
                out.copy_from_slice(&data[at..at + out.len()]);
                true
            };
            let mut $r = Reader::new(&mut read, 0, 0, data.len() as u32, $buf);
        };
    }

    #[test]
    fn svarints_round_trip_across_the_buffer() {
        let values = [0, -1, 1, -2, 2, 63, 64, -64, -65, 300, -300, 346_500, -346_500, i32::MAX, i32::MIN];
        let mut data = Vec::new();
        for v in values {
            put(&mut data, v);
        }
        data.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0x1F]); // not a number: too long
        for size in [1usize, 2, 3, 7, 64] {
            let mut buf = [0u8; 64];
            reader!(r, &data, &mut buf[..size]);
            for v in values {
                assert_eq!(r.svarint(), Some(v), "{v} with a {size}-byte buffer");
            }
            assert_eq!(r.svarint(), None, "an overlong varint");
            assert_eq!(r.left(), 0, "the overlong one used up its five bytes");
        }
    }

    #[test]
    fn skip_and_take_move_the_position() {
        let data: Vec<u8> = (0..40u8).collect();
        let mut buf = [0u8; 4];
        reader!(r, &data, &mut buf);
        let mut got = [0u8; 9];
        assert!(r.take(&mut got));
        assert_eq!(got, [0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(r.pos(), 9);
        assert!(r.skip(30));
        assert_eq!(r.left(), 1);
        assert!(r.take(&mut got[..1]));
        assert_eq!(got[0], 39);
        assert!(!r.skip(1), "past the end");
        assert!(!r.take(&mut got[..1]), "past the end");
    }

    #[test]
    fn a_road_chain_head_gives_its_class_runs() {
        let mut data = Vec::new();
        // chain 1: 5 points, one class, one RN (the layer has two RN strings)
        put(&mut data, 5);
        data.push(1);
        put(&mut data, 1);
        for _ in 0..5 {
            put(&mut data, 1);
            put(&mut data, 1);
        }
        // chain 2: 6 points, mixed classes (2 + 3 edges) and mixed RN (2 + 3 edges)
        put(&mut data, 6);
        data.push(3);
        put(&mut data, 2);
        put(&mut data, 1);
        data.push(0);
        put(&mut data, 2);
        data.push(2);
        put(&mut data, 3);
        put(&mut data, 2);
        put(&mut data, 1);
        put(&mut data, 2);
        put(&mut data, 2);
        put(&mut data, 0);
        for _ in 0..6 {
            put(&mut data, 1);
            put(&mut data, 1);
        }
        let mut buf = [0u8; 8];
        reader!(r, &data, &mut buf);
        let mut runs = ClassRuns::new();
        assert_eq!(chain_classes(&mut r, 2, &mut runs), Ok(true));
        assert_eq!((runs.n, runs.nruns, runs.len[0], runs.class[0]), (5, 1, 4, 1));
        let (mut x, mut y) = (0, 0);
        for _ in 0..5 {
            point(&mut r, &mut x, &mut y).unwrap();
        }
        assert_eq!((x, y), (5, 5));
        assert_eq!(chain_classes(&mut r, 2, &mut runs), Ok(true));
        assert_eq!((runs.n, runs.nruns), (6, 2));
        assert_eq!((runs.len[0], runs.class[0], runs.len[1], runs.class[1]), (2, 0, 3, 2));
        assert_eq!(r.left(), 12, "six points left");
        for _ in 0..6 {
            point(&mut r, &mut x, &mut y).unwrap();
        }
        assert_eq!((x, y), (11, 11));
        assert_eq!(chain_classes(&mut r, 2, &mut runs), Ok(false), "the end of the layer");
    }

    #[test]
    fn a_damaged_chain_head_is_an_error() {
        let mut buf = [0u8; 8];
        // four points, but its one class run covers two edges
        let mut data = vec![4u8];
        data.push(3);
        put(&mut data, 1);
        put(&mut data, 1);
        data.push(0);
        reader!(r, &data, &mut buf);
        assert_eq!(chain_classes(&mut r, 0, &mut ClassRuns::new()), Err(Damaged));
        // an RN code past the string table
        let mut data = vec![4u8];
        data.push(1);
        put(&mut data, 3);
        reader!(r, &data, &mut buf);
        assert_eq!(chain_classes(&mut r, 1, &mut ClassRuns::new()), Err(Damaged));
        // a chain of one point
        let mut data = vec![1u8];
        data.push(0);
        reader!(r, &data, &mut buf);
        assert_eq!(chain_classes(&mut r, 0, &mut ClassRuns::new()), Err(Damaged));
    }

    #[test]
    fn a_truncated_varint_is_damaged_not_a_clean_end() {
        let mut buf = [0u8; 8];
        let empty: &[u8] = &[];
        reader!(r, empty, &mut buf);
        assert_eq!(line_count(&mut r), Ok(None), "a true end has no bytes left");
        assert_eq!(chain_classes(&mut r, 0, &mut ClassRuns::new()), Ok(false));
        let data = [0x80u8];
        reader!(r, &data, &mut buf);
        assert_eq!(line_count(&mut r), Err(Damaged));
        reader!(r, &data, &mut buf);
        assert_eq!(chain_classes(&mut r, 0, &mut ClassRuns::new()), Err(Damaged));
    }

    #[test]
    fn a_poi_head_refuses_a_name_64_bytes_or_longer() {
        let mut buf = [0u8; 8];
        for (zh, py, ok) in [(64usize, 1usize, false), (1, 64, false), (63, 63, true)] {
            let mut data = vec![2u8];
            put(&mut data, 0); // no classes
            put(&mut data, 1); // one name
            put(&mut data, zh as i32);
            data.extend(std::iter::repeat_n(b'a', zh));
            put(&mut data, py as i32);
            data.extend(std::iter::repeat_n(b'b', py));
            put(&mut data, 0);
            reader!(r, &data, &mut buf);
            assert_eq!(poi_head(&mut r).is_some(), ok, "zh {zh}, py {py}");
        }
    }

    #[test]
    fn a_poi_head_skips_the_name_table() {
        let mut data = vec![2u8];
        put(&mut data, 2);
        put(&mut data, 2);
        data.extend_from_slice(b"AD");
        put(&mut data, 2);
        data.extend_from_slice(b"IG");
        put(&mut data, 2); // two names
        put(&mut data, 9);
        data.extend_from_slice("鼎湖山".as_bytes());
        put(&mut data, 11);
        data.extend_from_slice(b"Dinghu Shan");
        put(&mut data, 6);
        data.extend_from_slice("鼎湖".as_bytes());
        put(&mut data, 6);
        data.extend_from_slice(b"Dinghu");
        put(&mut data, 1); // one point
        let at = data.len();
        put(&mut data, 0);
        put(&mut data, 1);
        put(&mut data, 337_533);
        put(&mut data, 66_003);
        let mut buf = [0u8; 5];
        reader!(r, &data, &mut buf);
        let h = poi_head(&mut r).unwrap();
        assert_eq!((h.n_classes, h.class[0], h.class[1], h.n_names, h.n_points), (2, *b"AD", *b"IG", 2, 1));
        assert_eq!(h.points_at, at as u32);
        let (mut x, mut y) = (0, 0);
        assert_eq!(r.svarint(), Some(0));
        assert_eq!(r.svarint(), Some(1));
        point(&mut r, &mut x, &mut y).unwrap();
        assert_eq!((x, y), (337_533, 66_003), "the first point is absolute");
    }
}
