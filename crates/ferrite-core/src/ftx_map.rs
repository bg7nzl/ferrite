//! The FTX world map in SPI flash ([`crate::layout::FTX_MAP`]): the land masks and the Mercator row table, so they
//! cost the MCU's flash nothing. Every `.ffw` carries it as `ftx-map.bin`. Like the airline table it has no build
//! header: the map is the same for every build, and its own header is checked.
//!
//! Little-endian:
//!
//! ```text
//! header (16): magic "FMAP" | version u16 (1) | 0 u16 | CRC-32 of the body (zlib's) u32 | 0 u32
//! body:        LAND 32,400 | MERC 7,050 | MERC_Y 361
//! ```
//!
//! `LAND` is the 720 x 360 equirectangular land mask the great-circle view samples. `MERC` is the 240 x 235
//! Mercator bitmap. `MERC_Y` is the latitude-to-row table. The firmware reads them through the store's raw reader.

use crate::layout::FTX_MAP;

pub const MAGIC: [u8; 4] = *b"FMAP";
/// Its file in the `.ffw` (`spi/ftx-map.bin`).
pub const FILE: &str = "ftx-map.bin";
pub const VERSION: u16 = 1;
pub const HEADER: usize = 16;
/// 720 x 360, 1 bit a pixel.
pub const LAND_LEN: usize = 720 * 360 / 8;
/// 240 x 235, 1 bit a pixel.
pub const MERC_LEN: usize = 240 * 235 / 8;
/// Latitude -90..90 in 0.5 degree steps, to the Mercator bitmap's row.
pub const MERC_Y_LEN: usize = 361;
pub const BODY: usize = LAND_LEN + MERC_LEN + MERC_Y_LEN;
pub const LAND_OFF: u32 = 0;
pub const MERC_OFF: u32 = LAND_LEN as u32;
pub const MERC_Y_OFF: u32 = (LAND_LEN + MERC_LEN) as u32;

const _: () = assert!(HEADER + BODY <= (FTX_MAP.end - FTX_MAP.start) as usize);

/// Reads `buf.len()` bytes of the SPI flash at an address (false: it can't).
pub type Read<'a> = &'a mut dyn FnMut(u32, &mut [u8]) -> bool;

/// Whether the map in SPI flash has this header and the body's CRC holds. Reads the body once, 256 bytes at a time.
#[inline(never)]
pub fn check(read: Read) -> bool {
    let mut h = [0u8; HEADER];
    if !read(FTX_MAP.start, &mut h) {
        return false;
    }
    if h[..4] != MAGIC || u16::from_le_bytes([h[4], h[5]]) != VERSION {
        return false;
    }
    let want = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
    let (mut crc, mut at, mut b) = (0u32, 0u32, [0u8; 256]);
    while (at as usize) < BODY {
        let n = (BODY - at as usize).min(b.len());
        if !read(FTX_MAP.start + HEADER as u32 + at, &mut b[..n]) {
            return false;
        }
        crc = crate::part::crc32(crc, &b[..n]);
        at += n as u32;
    }
    crc == want
}

/// The map's bytes in memory (a file): true when the header is good, the size is exactly the header and the body,
/// and the body's CRC holds.
pub fn check_file(b: &[u8]) -> bool {
    if b.len() != HEADER + BODY {
        return false;
    }
    let mut r = |a: u32, buf: &mut [u8]| {
        let o = (a - FTX_MAP.start) as usize;
        b.get(o..o + buf.len()).map(|s| buf.copy_from_slice(s)).is_some()
    };
    check(&mut r)
}

/// Body bytes at `off`. False when they lie past the body or the read fails.
pub fn read_body(read: Read, off: u32, buf: &mut [u8]) -> bool {
    let end = off as usize + buf.len();
    end <= BODY && read(FTX_MAP.start + HEADER as u32 + off, buf)
}

/// The packed file for `land`, `merc` and `merc_y` (the packer's; `tools/mkworld.py` writes the same).
#[cfg(test)]
pub fn pack(land: &[u8], merc: &[u8], merc_y: &[u8]) -> std::vec::Vec<u8> {
    assert_eq!((land.len(), merc.len(), merc_y.len()), (LAND_LEN, MERC_LEN, MERC_Y_LEN));
    let mut body = std::vec::Vec::with_capacity(BODY);
    body.extend_from_slice(land);
    body.extend_from_slice(merc);
    body.extend_from_slice(merc_y);
    let mut out = std::vec![0u8; HEADER];
    out[..4].copy_from_slice(&MAGIC);
    out[4..6].copy_from_slice(&VERSION.to_le_bytes());
    out[8..12].copy_from_slice(&crate::part::crc32(0, &body).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packed_map_checks_and_a_flipped_byte_does_not() {
        let land = [0x11u8; LAND_LEN];
        let merc = [0x22u8; MERC_LEN];
        let ys = [0x33u8; MERC_Y_LEN];
        let mut b = pack(&land, &merc, &ys);
        assert!(check_file(&b));
        b[HEADER + 10] ^= 1;
        assert!(!check_file(&b));
    }
}
