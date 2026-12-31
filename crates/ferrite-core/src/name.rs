//! Channel names (CHAN-31 and CHANUTF): the 16-byte ASCII set, the v3 name-pool pointer, and the small structures
//! the radio and Console share for the user glyph pack.

/// The most raw UTF-8 bytes one channel name holds (CHANUTF).
pub const NAME_RAW_MAX: usize = 256;
/// The most shaped glyphs one channel name holds.
pub const NAME_GLYPHS_MAX: usize = 128;
/// The first byte of a v3 name field (`b[32]` of the channel record). CHAN-31 names never start with it.
pub const NAME_REF_TAG: u8 = 0xF1;
/// The pointer format version.
pub const NAME_REF_VERSION: u8 = 1;
/// A pool/font-pack chunk on the link (`WRITE_MANY` of `what::NAME_POOL` / `FONT_PACK`).
pub const NAME_CHUNK: usize = 200;
/// The largest glyph mask the radio decodes (the pack builder checks these).
pub const GLYPH_W_MAX: u8 = 48;
pub const GLYPH_H_MAX: u8 = 48;
/// The largest RLE glyph bitmap one size may take.
pub const GLYPH_BITS_MAX: usize = 1024;
/// Size indexes in [`GlyphRef`] and the font pack.
pub const SIZE_26: u8 = 0;
pub const SIZE_22: u8 = 1;
pub const SIZE_12: u8 = 2;

/// The symbols a channel name may hold, besides letters, digits and space (CHAN-31).
pub const NAME_SYMBOLS: &[u8] = b"-./_#+&()'!";

/// What a character outside the set becomes (CHAN-31).
pub const NAME_STAND_IN: u8 = b'-';

/// A byte a channel name may hold (CHAN-31): A-Z, a-z, 0-9, space and [`NAME_SYMBOLS`].
pub fn name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b' ' || NAME_SYMBOLS.contains(&c)
}

/// One byte of a name into the set: itself, or [`NAME_STAND_IN`] (CHAN-31; a 2-byte UTF-8 letter gives two).
pub fn map_name(c: u8) -> u8 {
    if name_char(c) { c } else { NAME_STAND_IN }
}

/// The 16-byte v3 channel name field: where the raw UTF-8 and its glyphs are in the name pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NameRef {
    pub off: u32,
    pub raw_len: u16,
    pub glyphs: u16,
    pub flags: u8,
    pub crc: u16,
}

impl NameRef {
    /// A pointer from a channel record's name field; None for an inline v2 name or a bad pointer. Offsets must lie
    /// inside the current layout's name pool.
    pub fn from_bytes(b: &[u8; 16]) -> Option<Self> {
        if b[0] != NAME_REF_TAG || b[1] != NAME_REF_VERSION {
            return None;
        }
        let off = u32::from_le_bytes([b[2], b[3], b[4], b[5]]);
        let raw_len = u16::from_le_bytes([b[6], b[7]]);
        let glyphs = u16::from_le_bytes([b[8], b[9]]);
        let pool = crate::layout::NAME_POOL;
        let pool_len = (pool.end - pool.start) as u32;
        if !off.is_multiple_of(4)
            || off >= pool_len
            || !(1..=NAME_RAW_MAX as u16).contains(&raw_len)
            || !(1..=NAME_GLYPHS_MAX as u16).contains(&glyphs)
        {
            return None;
        }
        Some(NameRef { off, raw_len, glyphs, flags: b[10], crc: u16::from_le_bytes([b[11], b[12]]) })
    }

    pub fn to_bytes(self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0] = NAME_REF_TAG;
        b[1] = NAME_REF_VERSION;
        b[2..6].copy_from_slice(&self.off.to_le_bytes());
        b[6..8].copy_from_slice(&self.raw_len.to_le_bytes());
        b[8..10].copy_from_slice(&self.glyphs.to_le_bytes());
        b[10] = self.flags;
        b[11..13].copy_from_slice(&self.crc.to_le_bytes());
        b
    }
}

/// One glyph of a name pool record: pack glyph id (or built-in code point) and its advance at each size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct GlyphRef {
    pub id: u16,
    pub adv26: u8,
    pub adv22: u8,
    pub adv12: u8,
    pub flags: u8,
}

impl GlyphRef {
    /// The glyph is in the radio's own `NAME_26`/`NAME_22`/`UI_12B`; `id` is its code point.
    pub const BUILTIN: u8 = 1;

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let b: &[u8; 6] = b.get(..6)?.try_into().ok()?;
        Some(GlyphRef { id: u16::from_le_bytes([b[0], b[1]]), adv26: b[2], adv22: b[3], adv12: b[4], flags: b[5] })
    }

    pub fn adv(self, size: u8) -> u8 {
        match size {
            SIZE_26 => self.adv26,
            SIZE_22 => self.adv22,
            _ => self.adv12,
        }
    }
}

/// A glyph bitmap read from the font pack: RLE 4-bit rows, w×h, with its bearing.
#[derive(Clone)]
pub struct GlyphBuf {
    pub w: u8,
    pub h: u8,
    pub x: i8,
    pub y: i8,
    pub len: u16,
    pub bits: [u8; GLYPH_BITS_MAX],
}

impl GlyphBuf {
    pub fn new() -> Self {
        GlyphBuf { w: 0, h: 0, x: 0, y: 0, len: 0, bits: [0; GLYPH_BITS_MAX] }
    }
}

impl Default for GlyphBuf {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CHAN-31: the set is A-Z, a-z, 0-9, space and - . / _ # + & ( ) ' !; anything else maps to '-'.
    #[test]
    fn chan_31_name_set() {
        let set: std::vec::Vec<u8> = (0..=255u8).filter(|&c| name_char(c)).collect();
        assert_eq!(set.len(), 26 * 2 + 10 + 1 + 11);
        for c in b"AZaz09 -./_#+&()'!" {
            assert!(name_char(*c) && map_name(*c) == *c);
        }
        for c in b"?*@=:;%\"<>[]$^~|{}\\`,\x00\x7f\xc3\xa9" {
            assert_eq!(map_name(*c), b'-', "{:?}", *c as char);
        }
    }

    #[test]
    fn a_name_ref_round_trips_inside_the_pool() {
        let r = NameRef { off: 32, raw_len: 6, glyphs: 2, flags: 1, crc: 0x1234 };
        assert_eq!(NameRef::from_bytes(&r.to_bytes()), Some(r));
        let mut b = r.to_bytes();
        b[2] += 2;
        assert_eq!(NameRef::from_bytes(&b), None, "not 4-byte aligned");
        b = r.to_bytes();
        b[0] = 0;
        assert_eq!(NameRef::from_bytes(&b), None, "inline");
        b = r.to_bytes();
        b[6..8].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(NameRef::from_bytes(&b), None, "empty");
        b = r.to_bytes();
        b[8..10].copy_from_slice(&(NAME_GLYPHS_MAX as u16 + 1).to_le_bytes());
        assert_eq!(NameRef::from_bytes(&b), None, "too many glyphs");
    }

    #[test]
    fn a_glyph_ref_reads_its_six_bytes() {
        let g = GlyphRef { id: 300, adv26: 26, adv22: 22, adv12: 12, flags: GlyphRef::BUILTIN };
        let b = [0x2C, 0x01, 26, 22, 12, 1];
        assert_eq!(GlyphRef::from_bytes(&b), Some(g));
        assert_eq!(g.adv(SIZE_26), 26);
        assert_eq!(g.adv(SIZE_12), 12);
    }
}
