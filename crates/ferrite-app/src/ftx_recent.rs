//! The FT8 map's recent fields (FT8MAP-2 to FT8MAP-4): a 32-entry ring of 16-bit records, one for each
//! four-character grid heard on a CQ, a tx1 (`TO DE GRID`) or an RGrid (`TO DE R GRID`). The ring is the map's
//! sampling source; the 16-row decoded list is not, because one busy slot can scroll a field away.
//!
//! Each record is `field 9 | band 4 | triangle 3`:
//! - `field` is the Maidenhead field (`(g[0]-'A') * 18 + (g[1]-'A')`, 0..323);
//! - `band` is the 14 amateur bands' code (see [`band_code`]);
//! - `triangle` is which eighth of the field the heard square sits in (see [`triangle_from_grid`]).
//!
//! The ring is updated from the UI task, as [`crate::ftx::FtxLive`] is, so its interior is a `RefCell`.

use core::cell::RefCell;

/// Records kept. The list keeps 16; the map's ring keeps twice that, so several slots of decodes survive.
pub const CAP: usize = 32;
/// The ring's record: field 0..8, band 9..12, triangle 13..15.
pub const FIELD_BITS: u16 = 0x01FF;
pub const BAND_SHIFT: u8 = 9;
pub const TRI_SHIFT: u8 = 13;

/// The 14 logical bands, in code order: `band_id` (160, 80, 60, ...) to the ring's 4-bit code.
pub const BAND_IDS: [u8; 14] = [160, 80, 60, 40, 30, 20, 17, 15, 12, 10, 6, 2, 125, 70];

/// The code of a [`ferrite_core::ftx_qso::band_id`], or None for an unknown frequency (0).
pub const fn band_code(band_id: u8) -> Option<u8> {
    let mut i = 0;
    while i < BAND_IDS.len() {
        if BAND_IDS[i] == band_id {
            return Some(i as u8);
        }
        i += 1;
    }
    None
}

/// The `band_id` a code stands for.
pub const fn code_band(code: u8) -> u8 {
    BAND_IDS[code as usize % BAND_IDS.len()]
}

/// A record's field index (0..323).
pub const fn field_of(entry: u16) -> u16 {
    entry & FIELD_BITS
}

/// A record's band code (0..13).
pub const fn band_of(entry: u16) -> u8 {
    ((entry >> BAND_SHIFT) & 0x0F) as u8
}

/// A record's triangle (0..7).
pub const fn triangle_of(entry: u16) -> u8 {
    ((entry >> TRI_SHIFT) & 0x07) as u8
}

/// The record for `field`, `code` and `triangle`.
pub const fn entry_of(field: u16, code: u8, triangle: u8) -> u16 {
    (field & FIELD_BITS) | (((code & 0x0F) as u16) << BAND_SHIFT) | (((triangle & 0x07) as u16) << TRI_SHIFT)
}

/// Which of a field's eight triangles a four-character grid's centre falls in (FT8MAP-4, FT8MAP-16).
///
/// The field is cut by its middle lines into four quadrants; each quadrant is cut by the diagonal from its
/// north-west corner to its south-east one. Two bits choose the quadrant, one the side of the diagonal, so the
/// eight triangles are `q_lon << 2 | q_lat << 1 | side`.
pub fn triangle_from_grid(g: &[u8; 4]) -> u8 {
    let d2 = g[2].wrapping_sub(b'0') as i32; // 0..9 within the field, west to east
    let d3 = g[3].wrapping_sub(b'0') as i32; // 0..9 within the field, south to north
    let q_lon = u8::from(d2 >= 5);
    let q_lat = u8::from(d3 >= 5);
    // The square's centre, in degrees from the field's centre: -9..9 east and -4.5..4.5 north.
    let lon_local = 2 * d2 - 9;
    // In half-degrees, so the diagonal test stays integral: -9..9.
    let lat_half = 2 * d3 - 9;
    let u = lon_local + if q_lon == 0 { 10 } else { 0 }; // 1..9, degrees from the quadrant's west edge
    let v = lat_half + if q_lat == 0 { 10 } else { 0 }; // 1..9, half-degrees from its south edge
    // The diagonal runs from (u = 0, v = 5) to (u = 10, v = 0); with v in half-degrees that is v = 10 - u.
    let side = u8::from(v > 10 - u);
    (q_lon << 2) | (q_lat << 1) | side
}

/// The field's centre and its eight triangles' three vertices, in degrees. `tri` is the ring's 3-bit code.
/// The vertices are the field's middle lines and the same NW-SE diagonal in each quadrant.
pub fn triangle_vertices(field: u16, tri: u8) -> ([(f32, f32); 3], (f32, f32)) {
    // field = lon letter * 18 + lat letter (as `note` packs it).
    let f0 = (field / 18) as f32;
    let f1 = (field % 18) as f32;
    let west = -180.0 + 20.0 * f0;
    let south = -90.0 + 10.0 * f1;
    let centre = (west + 10.0, south + 5.0);
    let q_lon = (tri >> 2) & 1;
    let q_lat = (tri >> 1) & 1;
    let side = tri & 1;
    // (u, v) in the quadrant: u 0..10 east, v 0..5 north.
    let uv = if side == 0 { [(0.0, 0.0), (10.0, 0.0), (0.0, 5.0)] } else { [(10.0, 5.0), (10.0, 0.0), (0.0, 5.0)] };
    let mut out = [(0.0, 0.0); 3];
    let mut i = 0;
    while i < 3 {
        let (u, v) = uv[i];
        let x = if q_lon == 1 { u } else { -10.0 + u };
        let y = if q_lat == 1 { v } else { -5.0 + v };
        out[i] = (centre.1 + y, centre.0 + x); // (lat, lon)
        i += 1;
    }
    (out, centre)
}

struct Inner {
    entries: [u16; CAP],
    /// The oldest entry.
    head: u8,
    len: u8,
    ver: u32,
}

/// The map's 32 recent fields (FT8MAP-2 to FT8MAP-4). RAM only; it survives leaving and entering FT8.
pub struct RecentFields(RefCell<Inner>);

const _: () = assert!(core::mem::size_of::<RecentFields>() <= 80);

impl Default for RecentFields {
    fn default() -> Self {
        Self::new()
    }
}

impl RecentFields {
    pub const fn new() -> Self {
        Self(RefCell::new(Inner { entries: [0; CAP], head: 0, len: 0, ver: 0 }))
    }

    pub fn len(&self) -> u16 {
        self.0.borrow().len as u16
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> u32 {
        self.0.borrow().ver
    }

    /// Entry `i`, oldest first (0 is the oldest, `len() - 1` the newest).
    pub fn at(&self, i: u16) -> Option<u16> {
        let s = self.0.borrow();
        if i >= s.len as u16 {
            return None;
        }
        Some(s.entries[(s.head as usize + i as usize) % CAP])
    }

    /// A grid was heard on `band_id`. Only the newest run of the same band is searched for the same field: a
    /// repeated CQ in one band does not fill the ring, while the same field on another band is a new record
    /// (FT8MAP-2, FT8MAP-4). The first triangle seen for a field in that run wins.
    pub fn note(&self, grid: [u8; 4], band_id: u8) {
        let Some(code) = band_code(band_id) else { return };
        let field = (grid[0].to_ascii_uppercase().wrapping_sub(b'A')) as u16 * 18 + (grid[1].to_ascii_uppercase().wrapping_sub(b'A')) as u16;
        let entry = entry_of(field, code, triangle_from_grid(&grid));
        let mut s = self.0.borrow_mut();
        let len = s.len as usize;
        let head = s.head as usize;
        // The newest run of this band: from the newest record back while the band code matches.
        let mut i = 0;
        while i < len {
            let idx = (head + len - 1 - i) % CAP;
            let e = s.entries[idx];
            if band_of(e) != code {
                break;
            }
            if field_of(e) == field {
                return;
            }
            i += 1;
        }
        let at = if len < CAP {
            let at = (head + len) % CAP;
            s.len += 1;
            at
        } else {
            // Full: the oldest goes, and the new record takes its place as the newest.
            let at = head;
            s.head = ((head + 1) % CAP) as u8;
            at
        };
        s.entries[at] = entry;
        s.ver = s.ver.wrapping_add(1);
    }

    /// `0` on the monitor clears the map's triangles.
    pub fn clear(&self) {
        let mut s = self.0.borrow_mut();
        s.len = 0;
        s.head = 0;
        s.ver = s.ver.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_and_entries_round_trip() {
        for (i, &b) in BAND_IDS.iter().enumerate() {
            assert_eq!(band_code(b), Some(i as u8));
            assert_eq!(code_band(i as u8), b);
        }
        assert_eq!(band_code(0), None);
        let e = entry_of(323, 13, 7);
        assert_eq!((field_of(e), band_of(e), triangle_of(e)), (323, 13, 7));
    }

    #[test]
    fn triangle_follows_the_digits() {
        // The south-west corner square is below the diagonal; the north-east corner above it.
        assert_eq!(triangle_from_grid(b"AA00"), 0);
        assert_eq!(triangle_from_grid(b"AA09"), 0b010);
        assert_eq!(triangle_from_grid(b"AA90"), 0b100);
        assert_eq!(triangle_from_grid(b"AA99"), 0b111);
        // The quadrants are the field's middle lines (digit 5 starts the east/north half).
        assert_eq!(triangle_from_grid(b"AA40"), 0b000);
        assert_eq!(triangle_from_grid(b"AA50"), 0b100);
        assert_eq!(triangle_from_grid(b"AA44"), 0b001);
    }

    #[test]
    fn every_triangle_stays_in_its_field() {
        for field in [0u16, 100, 200, 323] {
            let f0 = (field / 18) as f32;
            let f1 = (field % 18) as f32;
            let (west, south) = (-180.0 + 20.0 * f0, -90.0 + 10.0 * f1);
            for tri in 0..8u8 {
                let (v, centre) = triangle_vertices(field, tri);
                assert!((centre.0 - (west + 10.0)).abs() < 0.01 && (centre.1 - (south + 5.0)).abs() < 0.01);
                for (lat, lon) in v {
                    assert!((south - 0.01..=south + 10.01).contains(&lat), "field {field} tri {tri}: lat {lat}");
                    assert!((west - 0.01..=west + 20.01).contains(&lon), "field {field} tri {tri}: lon {lon}");
                }
                assert_ne!(v[0], v[1]);
                assert_ne!(v[1], v[2]);
                assert_ne!(v[0], v[2]);
            }
        }
    }
}
