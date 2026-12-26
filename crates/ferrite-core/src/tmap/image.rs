//! The image's header and tile directory, what is checked when the map opens, and a segment's lazy CRC
//! (`console/docs/TMAP_FORMAT.md` §2, §4).

use crate::layout::MAP;
use crate::part::crc32;

pub const MAGIC: [u8; 4] = *b"TMAP";
pub const GLYPH_MAGIC: [u8; 4] = *b"TMGL";
/// The format version the packer writes, and the only one this firmware reads.
pub const VERSION: u16 = 2;
pub const HEADER_LEN: u32 = 64;
pub const DIR_OFF: u32 = 4096;
pub const TILE_LEN: u32 = 128;
/// The most tiles an image may hold.
pub const MAX_TILES: u16 = 64;
/// The most bytes an image may hold: the whole `MAP` region.
pub const IMAGE_MAX: u32 = MAP.end - MAP.start;
/// Segments per tile: the five layers, the anchor table and the text table.
pub const SEGMENTS: usize = 7;
pub const ROADS: usize = 0;
pub const HYDA: usize = 1;
pub const RESA: usize = 2;
pub const RAIL: usize = 3;
pub const POI: usize = 4;
pub const ANCHORS: usize = 5;
pub const TEXT: usize = 6;
/// Bytes of one anchor record.
pub const ANCHOR_LEN: u32 = 12;

/// Reads `buf.len()` bytes of SPI flash at an absolute address: false when it can't.
pub type Read<'a> = &'a mut dyn FnMut(u32, &mut [u8]) -> bool;

/// Why an image was refused. None of them is a reason to read anything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The flash could not be read.
    Missing,
    /// No `TMAP` magic: the region is erased or holds something else.
    Magic,
    /// A format version this firmware does not read.
    Version,
    /// The header is damaged or incomplete (its CRC, its `VALID` bit, its sizes).
    Header,
    /// The directory is damaged (its CRC).
    Directory,
    /// A segment lies outside the image or overlaps another.
    Layout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seg {
    pub off: u32,
    pub len: u32,
    pub crc: u32,
}

impl Seg {
    pub const NONE: Seg = Seg { off: 0, len: 0, crc: 0 };
    /// The absolute flash address of the segment's first byte.
    pub fn addr(&self) -> u32 {
        MAP.start + self.off
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// The image format version: 2.
    pub version: u16,
    pub total_len: u32,
    pub generation: u32,
    pub ntiles: u16,
    pub dir_crc: u32,
    pub glyph: Seg,
    pub glyph_count: u32,
    /// Each POI class's text mode in canonical order: 0 pinyin, 1 UTF-8.
    pub class_mode: [u8; 10],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tile {
    pub id: [u8; 12],
    /// The bbox in grid units: west, south, east, north.
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub seg: [Seg; SEGMENTS],
    pub n_anchors: u16,
    pub n_names: u16,
}

pub const fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub const fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl Header {
    /// Checks the 64 header bytes: magic, version, `VALID`, the header CRC and the sizes.
    pub fn parse(b: &[u8]) -> Result<Header, Error> {
        if b.len() < HEADER_LEN as usize {
            return Err(Error::Header);
        }
        if b[..4] != MAGIC {
            return Err(Error::Magic);
        }
        let version = le16(b, 4);
        if version != VERSION {
            return Err(Error::Version);
        }
        let flags = le16(b, 18);
        if le16(b, 6) != HEADER_LEN as u16
            || flags & !1 != 0
            || flags & 1 == 0
            || crc32(0, &b[..60]) != le32(b, 60)
        {
            return Err(Error::Header);
        }
        let total_len = le32(b, 8);
        let ntiles = le16(b, 16);
        let dir_len = le32(b, 24);
        let glyph = Seg { off: le32(b, 32), len: le32(b, 36), crc: le32(b, 40) };
        let glyph_count = le32(b, 44);
        if ntiles > MAX_TILES
            || !total_len.is_multiple_of(4)
            || total_len < DIR_OFF + ntiles as u32 * TILE_LEN
            || total_len > IMAGE_MAX
            || (ntiles == 0 && total_len != DIR_OFF)
            || le32(b, 20) != DIR_OFF
            || dir_len != ntiles as u32 * TILE_LEN
        {
            return Err(Error::Header);
        }
        if glyph.len == 0 {
            if glyph.off != total_len || glyph.crc != 0 || glyph_count != 0 {
                return Err(Error::Header);
            }
        } else if !glyph.off.is_multiple_of(4)
            || glyph.off.checked_add(glyph.len).is_none_or(|end| end > total_len)
            || glyph_count == 0
            || glyph_count >= 0xFFFF
        {
            return Err(Error::Header);
        }
        let mut class_mode = [0u8; 10];
        for (i, m) in class_mode.iter_mut().enumerate() {
            *m = b[48 + i];
            if *m > 1 {
                return Err(Error::Header);
            }
        }
        if class_mode.contains(&1) && (glyph.len == 0 || glyph_count == 0) {
            return Err(Error::Header);
        }
        Ok(Header {
            version,
            total_len,
            generation: le32(b, 12),
            ntiles,
            dir_crc: le32(b, 28),
            glyph,
            glyph_count,
            class_mode,
        })
    }

    /// Reads and checks the header at the start of the `MAP` region.
    pub fn load(read: Read) -> Result<Header, Error> {
        let mut b = [0u8; HEADER_LEN as usize];
        if !read(MAP.start, &mut b) {
            return Err(Error::Missing);
        }
        Header::parse(&b)
    }

    /// Whether a canonical class shows its names in Chinese.
    pub fn class_utf8(&self, class: u8) -> bool {
        self.class_mode.get(class as usize).copied() == Some(1)
    }
}

impl Tile {
    pub fn parse(b: &[u8; TILE_LEN as usize]) -> Tile {
        let mut id = [0u8; 12];
        id.copy_from_slice(&b[..12]);
        let seg = core::array::from_fn(|i| Seg {
            off: le32(b, 32 + i * 12),
            len: le32(b, 36 + i * 12),
            crc: le32(b, 40 + i * 12),
        });
        Tile {
            id,
            x0: le32(b, 12) as i32,
            y0: le32(b, 16) as i32,
            x1: le32(b, 20) as i32,
            y1: le32(b, 24) as i32,
            seg,
            n_anchors: le16(b, 116),
            n_names: le16(b, 118),
        }
    }

    /// Reads directory entry `index`.
    pub fn load(read: Read, index: u16) -> Option<Tile> {
        let mut b = [0u8; TILE_LEN as usize];
        if !read(MAP.start + DIR_OFF + index as u32 * TILE_LEN, &mut b) {
            return None;
        }
        Some(Tile::parse(&b))
    }

    /// Whether the tile's bbox touches the rectangle `x0..=x1`, `y0..=y1` (grid units).
    pub fn touches(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> bool {
        self.x0 <= x1 && x0 <= self.x1 && self.y0 <= y1 && y0 <= self.y1
    }
}

/// The check the radio makes when the map opens, after [`Header::load`]: the directory's CRC, and that every
/// segment lies inside the image and overlaps no other. Reads the directory only. About 3.6 KB of stack.
#[inline(never)]
pub fn verify_directory(read: Read, h: &Header) -> Result<(), Error> {
    let mut seen = [(0u32, 0u32); MAX_TILES as usize * SEGMENTS + 3];
    let mut n = 0;
    seen[n] = (0, HEADER_LEN);
    n += 1;
    seen[n] = (DIR_OFF, h.ntiles as u32 * TILE_LEN);
    n += 1;
    if h.glyph.len > 0 {
        if seen[..n]
            .iter()
            .any(|&(o, l)| h.glyph.off < o + l && o < h.glyph.off + h.glyph.len)
        {
            return Err(Error::Layout);
        }
        seen[n] = (h.glyph.off, h.glyph.len);
        n += 1;
    }
    let mut crc = 0;
    let mut buf = [0u8; TILE_LEN as usize];
    for i in 0..h.ntiles {
        if !read(MAP.start + DIR_OFF + i as u32 * TILE_LEN, &mut buf) {
            return Err(Error::Missing);
        }
        crc = crc32(crc, &buf);
        let t = Tile::parse(&buf);
        if t.x0 > t.x1
            || t.y0 > t.y1
            || (t.x1 as i64 - t.x0 as i64) > 0xFFFF
            || (t.y1 as i64 - t.y0 as i64) > 0xFFFF
        {
            return Err(Error::Layout);
        }
        for (k, s) in t.seg.iter().enumerate() {
            if !s.off.is_multiple_of(4) || s.off > h.total_len || s.off as u64 + s.len as u64 > h.total_len as u64 {
                return Err(Error::Layout);
            }
            if s.len == 0 {
                continue;
            }
            if k == ANCHORS && s.len != t.n_anchors as u32 * ANCHOR_LEN {
                return Err(Error::Layout);
            }
            if seen[..n].iter().any(|&(o, l)| s.off < o + l && o < s.off + s.len) {
                return Err(Error::Layout);
            }
            seen[n] = (s.off, s.len);
            n += 1;
        }
    }
    if crc != h.dir_crc {
        return Err(Error::Directory);
    }
    Ok(())
}

/// A segment's CRC, checked a chunk at a time while the segment is first read for drawing.
pub struct SegCheck {
    seg: Seg,
    done: u32,
    crc: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    More,
    Ok,
    Bad,
}

impl SegCheck {
    pub const fn new(seg: Seg) -> Self {
        SegCheck { seg, done: 0, crc: 0 }
    }

    /// Hashes the next chunk into `buf`. `Ok` once the whole segment matched (an empty segment always does).
    pub fn step(&mut self, read: Read, buf: &mut [u8]) -> Check {
        if self.done >= self.seg.len {
            return if self.crc == self.seg.crc { Check::Ok } else { Check::Bad };
        }
        let n = ((self.seg.len - self.done) as usize).min(buf.len());
        if !read(self.seg.addr() + self.done, &mut buf[..n]) {
            return Check::Bad;
        }
        self.crc = crc32(self.crc, &buf[..n]);
        self.done += n as u32;
        if self.done < self.seg.len {
            return Check::More;
        }
        if self.crc == self.seg.crc {
            Check::Ok
        } else {
            Check::Bad
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{format, vec, vec::Vec};

    /// A two-tile image with every kind of segment, laid out as the format says.
    fn image() -> Vec<u8> {
        let mut img = vec![0xFFu8; 8192 + 400];
        let dir_at = DIR_OFF as usize;
        let mut off = 4096 + 2 * 128;
        let mut dir = Vec::new();
        for t in 0..2u8 {
            let mut e = vec![0u8; 128];
            e[..10].copy_from_slice(format!("f49c00100{t}").as_bytes());
            e[12..16].copy_from_slice(&337_500i32.to_le_bytes());
            e[16..20].copy_from_slice(&(69_000 + 3000 * t as i32).to_le_bytes());
            e[20..24].copy_from_slice(&342_000i32.to_le_bytes());
            e[24..28].copy_from_slice(&(72_000 + 3000 * t as i32).to_le_bytes());
            for k in 0..SEGMENTS {
                let len = if k == ROADS {
                    300usize
                } else if k == ANCHORS {
                    24
                } else {
                    0
                };
                e[32 + k * 12..36 + k * 12].copy_from_slice(&(off as u32).to_le_bytes());
                e[36 + k * 12..40 + k * 12].copy_from_slice(&(len as u32).to_le_bytes());
                if len > 0 {
                    for b in img[off..off + len].iter_mut() {
                        *b = (t * 7 + k as u8) ^ 0x5A;
                    }
                }
                let seg_crc = crc32(0, &img[off..off + len]);
                e[40 + k * 12..44 + k * 12].copy_from_slice(&seg_crc.to_le_bytes());
                off += (len + 3) & !3;
            }
            e[116..118].copy_from_slice(&2u16.to_le_bytes());
            e[118..120].copy_from_slice(&5u16.to_le_bytes());
            dir.extend_from_slice(&e);
        }
        img[dir_at..dir_at + dir.len()].copy_from_slice(&dir);
        let glyph_off = off;
        img[glyph_off..glyph_off + 4].copy_from_slice(&GLYPH_MAGIC);
        img[glyph_off + 12..glyph_off + 16].copy_from_slice(&1u32.to_le_bytes());
        let total = (glyph_off + 32) as u32;
        img[..4].copy_from_slice(&MAGIC);
        img[4..6].copy_from_slice(&VERSION.to_le_bytes());
        img[6..8].copy_from_slice(&64u16.to_le_bytes());
        img[8..12].copy_from_slice(&total.to_le_bytes());
        img[12..16].copy_from_slice(&7u32.to_le_bytes());
        img[16..18].copy_from_slice(&2u16.to_le_bytes());
        img[18..20].copy_from_slice(&1u16.to_le_bytes());
        img[20..24].copy_from_slice(&DIR_OFF.to_le_bytes());
        img[24..28].copy_from_slice(&256u32.to_le_bytes());
        let dir_crc = crc32(0, &img[dir_at..dir_at + 256]);
        img[28..32].copy_from_slice(&dir_crc.to_le_bytes());
        img[32..36].copy_from_slice(&(glyph_off as u32).to_le_bytes());
        img[36..40].copy_from_slice(&32u32.to_le_bytes());
        let glyph_crc = crc32(0, &img[glyph_off..glyph_off + 32]);
        img[40..44].copy_from_slice(&glyph_crc.to_le_bytes());
        img[44..48].copy_from_slice(&1u32.to_le_bytes());
        img[48..58].fill(0);
        img[48] = 1;
        let header_crc = crc32(0, &img[..60]);
        img[60..64].copy_from_slice(&header_crc.to_le_bytes());
        img
    }

    /// The directory's CRC again, after a test changed an entry.
    fn reseal_dir(img: &mut [u8]) {
        let crc = crc32(0, &img[DIR_OFF as usize..DIR_OFF as usize + 256]);
        let at = DIR_OFF as usize + 28;
        img[at..at + 4].copy_from_slice(&crc.to_le_bytes());
    }

    fn flash(img: &[u8]) -> impl FnMut(u32, &mut [u8]) -> bool + '_ {
        move |addr, buf| {
            let at = (addr - MAP.start) as usize;
            buf.copy_from_slice(&img[at..at + buf.len()]);
            true
        }
    }

    fn open(img: &[u8]) -> Result<(), Error> {
        let mut f = flash(img);
        let h = Header::load(&mut f)?;
        verify_directory(&mut f, &h)
    }

    fn reseal_header(img: &mut [u8]) {
        let crc = crc32(0, &img[..60]);
        img[60..64].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn a_packed_image_opens_and_its_segments_hash() {
        let img = image();
        let mut f = flash(&img);
        let h = Header::load(&mut f).unwrap();
        assert_eq!((h.ntiles, h.generation, h.glyph_count, h.class_utf8(0), h.class_utf8(1)), (2, 7, 1, true, false));
        verify_directory(&mut f, &h).unwrap();
        let t = Tile::load(&mut f, 1).unwrap();
        assert_eq!(&t.id[..10], b"f49c001001");
        assert_eq!((t.x0, t.y0, t.x1, t.y1), (337_500, 72_000, 342_000, 75_000));
        assert_eq!((t.n_anchors, t.n_names, t.seg[ANCHORS].len), (2, 5, 24));
        assert!(t.touches(340_000, 72_500, 340_001, 72_501) && !t.touches(0, 0, 10, 10));
        let mut c = SegCheck::new(t.seg[ROADS]);
        let mut buf = [0u8; 128];
        let mut n = 0;
        loop {
            match c.step(&mut f, &mut buf) {
                Check::More => n += 1,
                Check::Ok => break,
                Check::Bad => panic!("the roads segment hashes"),
            }
        }
        assert_eq!(n, 2, "300 bytes in 128-byte chunks");
        assert_eq!(SegCheck::new(t.seg[RAIL]).step(&mut f, &mut buf), Check::Ok, "an empty segment");
    }

    #[test]
    fn sixty_four_tiles_with_every_segment_open() {
        let ntiles = MAX_TILES as usize;
        let dir_at = DIR_OFF as usize;
        let dir_len = ntiles * TILE_LEN as usize;
        let lens = [4u32, 4, 4, 4, 4, 12, 4];
        let mut off = dir_at + dir_len;
        let mut dir = vec![0u8; dir_len];
        for ti in 0..ntiles {
            let e = &mut dir[ti * 128..ti * 128 + 128];
            let id = format!("t{ti:010}");
            e[..id.len()].copy_from_slice(id.as_bytes());
            e[12..16].copy_from_slice(&0i32.to_le_bytes());
            e[16..20].copy_from_slice(&0i32.to_le_bytes());
            e[20..24].copy_from_slice(&100i32.to_le_bytes());
            e[24..28].copy_from_slice(&100i32.to_le_bytes());
            for (k, &len) in lens.iter().enumerate() {
                e[32 + k * 12..36 + k * 12].copy_from_slice(&(off as u32).to_le_bytes());
                e[36 + k * 12..40 + k * 12].copy_from_slice(&len.to_le_bytes());
                off += len as usize;
            }
            e[116..118].copy_from_slice(&1u16.to_le_bytes());
            e[118..120].copy_from_slice(&1u16.to_le_bytes());
        }
        let glyph_off = off;
        let glyph_len = 32usize;
        let total = glyph_off + glyph_len;
        let mut img = vec![0xFFu8; total];
        img[dir_at..dir_at + dir_len].copy_from_slice(&dir);
        img[..4].copy_from_slice(&MAGIC);
        img[4..6].copy_from_slice(&VERSION.to_le_bytes());
        img[6..8].copy_from_slice(&64u16.to_le_bytes());
        img[8..12].copy_from_slice(&(total as u32).to_le_bytes());
        img[16..18].copy_from_slice(&MAX_TILES.to_le_bytes());
        img[18..20].copy_from_slice(&1u16.to_le_bytes());
        img[20..24].copy_from_slice(&DIR_OFF.to_le_bytes());
        img[24..28].copy_from_slice(&(dir_len as u32).to_le_bytes());
        let dc = crc32(0, &dir);
        img[28..32].copy_from_slice(&dc.to_le_bytes());
        img[32..36].copy_from_slice(&(glyph_off as u32).to_le_bytes());
        img[36..40].copy_from_slice(&32u32.to_le_bytes());
        let gc = crc32(0, &img[glyph_off..total]);
        img[40..44].copy_from_slice(&gc.to_le_bytes());
        img[44..48].copy_from_slice(&1u32.to_le_bytes());
        img[48..58].fill(0);
        img[48] = 1;
        reseal_header(&mut img);
        assert_eq!(open(&img), Ok(()));
    }

    #[test]
    fn an_extreme_bbox_extent_is_refused_without_overflow() {
        let mut img = image();
        let e = DIR_OFF as usize;
        img[e + 12..e + 16].copy_from_slice(&i32::MIN.to_le_bytes());
        img[e + 20..e + 24].copy_from_slice(&i32::MAX.to_le_bytes());
        reseal_dir(&mut img);
        assert_eq!(open(&img), Err(Error::Layout));
        let mut img = image();
        let e = DIR_OFF as usize + 128;
        img[e + 16..e + 20].copy_from_slice(&i32::MIN.to_le_bytes());
        img[e + 24..e + 28].copy_from_slice(&i32::MAX.to_le_bytes());
        reseal_dir(&mut img);
        assert_eq!(open(&img), Err(Error::Layout));
    }

    #[test]
    fn the_glyph_segment_may_not_overlap_the_header_or_directory() {
        let mut img = image();
        img[32..36].copy_from_slice(&0u32.to_le_bytes());
        reseal_header(&mut img);
        assert_eq!(open(&img), Err(Error::Layout));
        let mut img = image();
        img[32..36].copy_from_slice(&DIR_OFF.to_le_bytes());
        reseal_header(&mut img);
        assert_eq!(open(&img), Err(Error::Layout));
    }

    #[test]
    fn header_flags_must_be_valid_only() {
        let mut img = image();
        img[18..20].copy_from_slice(&3u16.to_le_bytes());
        reseal_header(&mut img);
        assert_eq!(open(&img), Err(Error::Header));
    }

    #[test]
    fn a_utf8_class_needs_the_glyph_segment() {
        let mut img = image();
        let total = le32(&img, 8);
        img[32..36].copy_from_slice(&total.to_le_bytes());
        img[36..40].copy_from_slice(&0u32.to_le_bytes());
        img[40..44].copy_from_slice(&0u32.to_le_bytes());
        img[44..48].copy_from_slice(&0u32.to_le_bytes());
        img[48] = 1;
        reseal_header(&mut img);
        assert_eq!(open(&img), Err(Error::Header));
    }

    #[test]
    fn an_empty_image_is_exactly_the_header_and_directory() {
        let mut img = image();
        img[16..18].copy_from_slice(&0u16.to_le_bytes());
        img[24..28].copy_from_slice(&0u32.to_le_bytes());
        reseal_header(&mut img);
        assert_eq!(open(&img), Err(Error::Header));
        let mut img = image();
        img[8..12].copy_from_slice(&DIR_OFF.to_le_bytes());
        img[16..18].copy_from_slice(&0u16.to_le_bytes());
        img[24..28].copy_from_slice(&0u32.to_le_bytes());
        img[28..32].copy_from_slice(&0u32.to_le_bytes());
        img[32..36].copy_from_slice(&DIR_OFF.to_le_bytes());
        img[36..48].fill(0);
        img[48..58].fill(0);
        reseal_header(&mut img);
        assert_eq!(open(&img), Ok(()));
    }

    #[test]
    fn a_damaged_image_is_refused() {
        let good = image();
        let open = |img: &[u8]| {
            let mut f = flash(img);
            let h = Header::load(&mut f)?;
            verify_directory(&mut f, &h)
        };
        assert_eq!(open(&good), Ok(()));
        let mut erased = good.clone();
        erased[..64].fill(0xFF);
        assert_eq!(open(&erased), Err(Error::Magic), "an erased region");
        let mut other = good.clone();
        other[..4].copy_from_slice(b"FMAP");
        assert_eq!(open(&other), Err(Error::Magic));
        for bad in [0u16, 1, 3, 0xFFFF] {
            let mut other = good.clone();
            other[4..6].copy_from_slice(&bad.to_le_bytes());
            reseal_header(&mut other);
            assert_eq!(open(&other), Err(Error::Version), "version {bad}");
        }
        let mut unsealed = good.clone();
        unsealed[18] = 0;
        assert_eq!(open(&unsealed), Err(Error::Header), "the VALID bit");
        let mut flipped = good.clone();
        flipped[12] ^= 1;
        assert_eq!(open(&flipped), Err(Error::Header), "a flipped header byte");
        let mut dir = good.clone();
        dir[DIR_OFF as usize + 13] ^= 1;
        assert_eq!(open(&dir), Err(Error::Directory), "a flipped directory byte");
        let mut over = good.clone();
        over[DIR_OFF as usize + 32] = over[DIR_OFF as usize + 44]; // tile 0's roads start inside its anchors
        reseal_dir(&mut over);
        assert_eq!(open(&over), Err(Error::Layout), "two segments overlapping");
        let mut far = good.clone();
        far[DIR_OFF as usize + 36..DIR_OFF as usize + 40].copy_from_slice(&8192u32.to_le_bytes()); // past the end
        reseal_dir(&mut far);
        assert_eq!(open(&far), Err(Error::Layout));
    }

    #[test]
    fn a_segment_that_does_not_hash_is_bad() {
        let mut img = image();
        let mut buf = [0u8; 512];
        let off = {
            let mut f = flash(&img);
            let t = Tile::load(&mut f, 0).unwrap();
            assert_eq!(SegCheck::new(t.seg[ROADS]).step(&mut f, &mut buf), Check::Ok);
            t.seg[ROADS].off as usize
        };
        img[off] ^= 1; // a bit rotted after the image was written
        let mut f = flash(&img);
        assert_eq!(SegCheck::new(Tile::load(&mut f, 0).unwrap().seg[ROADS]).step(&mut f, &mut buf), Check::Bad);
    }
}
