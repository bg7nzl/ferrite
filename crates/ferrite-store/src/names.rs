//! CHANUTF: the name pool, the user glyph pack and the maintenance mark as the store reads them from NOR.

use crate::io::Flash;
use crate::Nor;
use ferrite_core::layout::{FONTS, NAME_MARK, NAME_POOL};
use ferrite_core::name::{
    GlyphBuf, GlyphRef, NameRef, GLYPH_BITS_MAX, GLYPH_H_MAX, GLYPH_W_MAX, NAME_REF_TAG, SIZE_12, SIZE_22, SIZE_26,
};

fn crc_feed(mut crc: u16, b: &[u8]) -> u16 {
    for &x in b {
        crc ^= (x as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { crc << 1 ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

/// Whether the name-pool maintenance mark is set (a valid `FNM1` record with state 1).
pub fn mark_set<N: Nor>(f: &Flash<N>) -> bool {
    let mut m = [0u8; 16];
    if f.raw_read(NAME_MARK.start, &mut m).is_err() {
        return false;
    }
    if &m[0..4] != b"FNM1" || m[4] != 1 {
        return false;
    }
    ferrite_core::link::crc16(&m[..14]) == u16::from_le_bytes([m[14], m[15]])
}

/// Whether the pool's `FNP1` header is good: magic, format version 1, header length 32, capacity inside the
/// layout's pool region and the header CRC-16 good.
fn pool_header_ok<N: Nor>(f: &Flash<N>) -> bool {
    let pool_len = NAME_POOL.end - NAME_POOL.start;
    let mut h = [0u8; 32];
    if f.raw_read(NAME_POOL.start, &mut h).is_err() || &h[0..4] != b"FNP1" || h[4] != 1 || h[5] != 32 {
        return false;
    }
    if ferrite_core::link::crc16(&h[..28]) != u16::from_le_bytes([h[28], h[29]]) {
        return false;
    }
    let cap = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
    (32..=pool_len).contains(&cap)
}

/// Whether a v3 pointer resolves: mark clear, pool header good, record header and counts match the pointer, and
/// its CRC-16 is good.
pub fn record_valid<N: Nor>(f: &Flash<N>, r: &NameRef) -> bool {
    let pool_len = NAME_POOL.end - NAME_POOL.start;
    if mark_set(f) || !r.off.is_multiple_of(4) || r.off >= pool_len || !pool_header_ok(f) {
        return false;
    }
    let abs = NAME_POOL.start + r.off;
    let mut h = [0u8; 16];
    if f.raw_read(abs, &mut h).is_err() || &h[0..4] != b"NAR1" || h[4] != 1 {
        return false;
    }
    let size = u16::from_le_bytes([h[6], h[7]]) as u32;
    let raw_len = u16::from_le_bytes([h[8], h[9]]);
    let glyphs = u16::from_le_bytes([h[10], h[11]]);
    let crc = u16::from_le_bytes([h[12], h[13]]);
    if size < 16
        || !size.is_multiple_of(4)
        || r.off + size > pool_len
        || raw_len != r.raw_len
        || glyphs != r.glyphs
        || crc != r.crc
    {
        return false;
    }
    let mut c = crc_feed(0xFFFF, &h[..12]);
    c = crc_feed(c, &[0xFF, 0xFF]);
    c = crc_feed(c, &h[14..16]);
    let mut at = abs + 16;
    let end = abs + size;
    let mut buf = [0u8; 64];
    while at < end {
        let n = (end - at).min(64) as usize;
        if f.raw_read(at, &mut buf[..n]).is_err() {
            return false;
        }
        c = crc_feed(c, &buf[..n]);
        at += n as u32;
    }
    c == crc
}

/// Glyph `i` of a validated pool record.
pub fn record_glyph<N: Nor>(f: &Flash<N>, r: &NameRef, i: u16) -> Option<GlyphRef> {
    let pool_len = NAME_POOL.end - NAME_POOL.start;
    if i >= r.glyphs || r.off >= pool_len {
        return None;
    }
    let rel = r.off + 16 + 6 * i as u32;
    if rel + 6 > pool_len {
        return None;
    }
    let mut b = [0u8; 6];
    f.raw_read(NAME_POOL.start + rel, &mut b).ok()?;
    GlyphRef::from_bytes(&b)
}

/// Reads one size of a packed glyph from `FONTS`, with its RLE bitmap. Bounds are checked against the header.
pub fn glyph<N: Nor>(f: &Flash<N>, id: u16, size: u8, out: &mut GlyphBuf) -> bool {
    let mut h = [0u8; 32];
    if f.raw_read(FONTS.start, &mut h).is_err() || &h[0..4] != b"FFP1" || h[4] != 1 {
        return false;
    }
    if ferrite_core::link::crc16(&h[..28]) != u16::from_le_bytes([h[28], h[29]]) {
        return false;
    }
    let count = u16::from_le_bytes([h[6], h[7]]) as u32;
    let dir_off = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
    let data_off = u32::from_le_bytes([h[12], h[13], h[14], h[15]]);
    let data_len = u32::from_le_bytes([h[16], h[17], h[18], h[19]]);
    let pack_len = FONTS.end - FONTS.start;
    if dir_off < 32
        || dir_off.saturating_add(count.saturating_mul(32)) > pack_len
        || data_off < dir_off.saturating_add(count.saturating_mul(32))
        || data_off.saturating_add(data_len) > pack_len
    {
        return false;
    }
    // The directory is sorted by glyph id.
    let (mut lo, mut hi) = (0u32, count);
    let mut entry = [0u8; 32];
    let mut found = false;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if f.raw_read(FONTS.start + dir_off + mid * 32, &mut entry).is_err() {
            return false;
        }
        match u16::from_le_bytes([entry[0], entry[1]]).cmp(&id) {
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
            core::cmp::Ordering::Equal => {
                found = true;
                break;
            }
        }
    }
    if !found {
        return false;
    }
    let (w_at, off_at) = match size {
        SIZE_26 => (3usize, 8usize),
        SIZE_22 => (12usize, 16usize),
        SIZE_12 => (20usize, 24usize),
        _ => return false,
    };
    let (w, hh) = (entry[w_at], entry[w_at + 1]);
    if w == 0 || hh == 0 || w > GLYPH_W_MAX || hh > GLYPH_H_MAX {
        return false;
    }
    let off = u32::from_le_bytes([entry[off_at], entry[off_at + 1], entry[off_at + 2], entry[off_at + 3]]);
    if off >= data_len {
        return false;
    }
    let n = ((data_len - off) as usize).min(GLYPH_BITS_MAX);
    if f.raw_read(FONTS.start + data_off + off, &mut out.bits[..n]).is_err() {
        return false;
    }
    out.w = w;
    out.h = hh;
    out.x = entry[w_at + 2] as i8;
    out.y = entry[w_at + 3] as i8;
    out.len = n as u16;
    true
}

/// Whether a raw 16-byte field starts a v3 pointer (even if malformed).
pub fn is_ref(b: &[u8; 16]) -> bool {
    b[0] == NAME_REF_TAG && b[1] == ferrite_core::name::NAME_REF_VERSION
}
