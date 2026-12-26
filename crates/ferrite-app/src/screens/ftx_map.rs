//! The FT8 monitor's map views (FT8MAP-1 to FT8MAP-20): a fixed Mercator world map and a great-circle
//! (azimuthal equidistant) disc around the radio's own grid. The heard fields come from
//! [`crate::ftx_recent::RecentFields`]; the current band's confirmed QSOs are red dots from the QSO log.
//!
//! Both views draw the whole image themselves (a palette through [`ferrite_ui::theme::map`], then
//! [`ferrite_ui::gfx::blend`]), never `lcd.fill` for the map: `fill` treats the map as a theme colour and
//! outlines `LINE`/`DIM` in night red. Updates after the first draw only repaint the old and new fields' boxes.

use crate::data::{Data, Pos};
use crate::ftx;
use crate::ftx_recent::{self, RecentFields, CAP as RING_CAP};
use crate::screens::ftx::Ftx;
use crate::screens::lists::grid_pos;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
use core::f32::consts::PI;
use ferrite_core::ftx_qso::band_id;
use ferrite_core::sat::fmath::{atan2, cos, floor, sin, sin_cos, sqrt};
use ferrite_ui::assets::UI_12;
use ferrite_ui::gfx::*;
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ferrite_ui::theme;
use ufmt::uwrite;

use crate::screens::shared::Mix;

/// The map strap: rows 48..283, with the caption on 283..300 (FT8MAP-5, FT8MAP-12).
pub(crate) const MAP_Y: i32 = 48;
pub(crate) const MAP_H: i32 = 235;
pub(crate) const MAP_W: i32 = 240;
/// The great-circle disc, in the map's own coordinates: centre (120, 117), radius 114 px = 180 degrees.
const GC_CX: f32 = 120.0;
const GC_CY: f32 = 117.0;
const GC_R: f32 = 114.0;

// The map is drawn from the theme's own tokens (FT8MAP-15): sea is the surface ground, land a green
// blended into it, heard fields amber, QSOs red, and the radio blue. Under night red the blends become
// distinct red levels; under Colour the same levels follow the chosen colour; daylight and cyberpunk get
// their own light and neon grounds.

/// A field's box in the map's local coordinates (x 0..239, y 0..234), inclusive.
#[derive(Clone, Copy, Default)]
struct Box2 {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    any: bool,
}

fn ceilf(x: f32) -> f32 {
    -floor(-x)
}

fn roundf(x: f32) -> f32 {
    floor(x + 0.5)
}

impl Box2 {
    fn add(&mut self, x: f32, y: f32) {
        let x0 = floor(x) as i32 - 1;
        let y0 = floor(y) as i32 - 1;
        let x1 = ceilf(x) as i32 + 1;
        let y1 = ceilf(y) as i32 + 1;
        if !self.any {
            *self = Box2 { x0, y0, x1, y1, any: true };
        } else {
            self.x0 = self.x0.min(x0);
            self.y0 = self.y0.min(y0);
            self.x1 = self.x1.max(x1);
            self.y1 = self.y1.max(y1);
        }
    }

    fn clip(&mut self) -> Option<(i32, i32, i32, i32)> {
        if !self.any {
            return None;
        }
        let x0 = self.x0.max(0);
        let y0 = self.y0.max(0);
        let x1 = self.x1.min(MAP_W - 1);
        let y1 = self.y1.min(MAP_H - 1);
        (x0 <= x1 && y0 <= y1).then_some((x0, y0, x1, y1))
    }
}

/// The themed palette, mixed once a draw (FT8MAP-15): the two heard alphas over sea and land.
struct Palette {
    sea: u16,
    land: u16,
    heard: u16,
    qso: u16,
    me: u16,
}

impl Palette {
    fn new() -> Self {
        let sea = theme::map(SURFACE);
        Self {
            sea,
            land: blend(sea, theme::map(GREEN), 8),
            heard: theme::map(AMBER),
            qso: theme::map(RED),
            me: theme::map(BLUE),
        }
    }
}

/// The palette as the current theme draws it, for the tests and the theme coverage check.
#[cfg(test)]
pub(crate) fn colors() -> (u16, u16, u16, u16, u16) {
    let p = Palette::new();
    (p.sea, p.land, p.heard, p.qso, p.me)
}

/// FT8MAP-11, FT8MAP-15: the alpha a filled heard triangle would use. Kept for a future terrain map;
/// today the current band is solid and the other bands are outlines only (see [`cell_row`]).
#[allow(dead_code)]
pub(crate) const fn heard_alpha(current: bool) -> u8 {
    if current { 7 } else { 3 }
}

/// What the map last drew: its 32 drawn cells (field + band + triangle, as the ring encodes them) and the
/// identity that would make their boxes wrong (view, own grid, clock, theme, band). About 90 B in
/// `RadioData`; no 7 KB base map is kept (FT8MAP-12, FT8MAP-13).
pub struct MapMarks(RefCell<Marks>);

struct Marks {
    valid: bool,
    view: u8,
    own: [u8; 4],
    clock: bool,
    theme: u8,
    theme_color: u8,
    /// The previous frame's `band_id`, for erasing its red dots (FT8MAP-17).
    band: u8,
    cells: [u16; RING_CAP],
    len: u8,
    qso_n: u16,
    qso_ver: u32,
    /// The log's clear counter: a cleared and refilled log redraws whole, even at the same count.
    qso_gen: u32,
}

const _: () = assert!(core::mem::size_of::<MapMarks>() <= 128);

impl Default for MapMarks {
    fn default() -> Self {
        Self::new()
    }
}

impl MapMarks {
    pub const fn new() -> Self {
        Self(RefCell::new(Marks {
            valid: false,
            view: 0,
            own: [0; 4],
            clock: false,
            theme: 0,
            theme_color: 0,
            band: 0,
            cells: [0; RING_CAP],
            len: 0,
            qso_n: 0,
            qso_ver: 0,
            qso_gen: 0,
        }))
    }

    /// A confirmed QSO: the map redraws its red dots (FT8MAP-17).
    pub fn qso_changed(&self) {
        let mut m = self.0.borrow_mut();
        m.qso_ver = m.qso_ver.wrapping_add(1);
    }

    pub fn qso_version(&self) -> u32 {
        self.0.borrow().qso_ver
    }

    /// The page was cleared: the next draw is whole, not a patch.
    pub fn invalidate(&self) {
        self.0.borrow_mut().valid = false;
    }
}

/// A record's key within its field: which triangle, independent of the band (for current-band priority).
fn key(entry: u16) -> u16 {
    ftx_recent::field_of(entry) << 3 | ftx_recent::triangle_of(entry) as u16
}

/// The cells to draw, current band first in priority but drawn in any order: a non-current entry with the same
/// field and triangle is skipped when the current band has it (FT8MAP-19).
fn draw_cells(ring: Option<&RecentFields>, current_code: Option<u8>) -> ([u16; RING_CAP], usize) {
    let mut out = [0u16; RING_CAP];
    let mut n = 0usize;
    let Some(ring) = ring else { return (out, 0) };
    let len = ring.len();
    let mut keys = [0u16; RING_CAP];
    let mut nk = 0usize;
    // Current band's cells first, then the other bands' cells for a field + triangle the current band does not
    // already have (FT8MAP-19). One cell per field + triangle per frame.
    for pass in 0..2 {
        let mut i = 0;
        while i < len && n < RING_CAP {
            let e = ring.at(i).unwrap_or(0);
            let is_cur = Some(ftx_recent::band_of(e)) == current_code;
            let wanted = if pass == 0 { is_cur } else { !is_cur };
            if wanted && !out[..n].contains(&e) {
                let k = key(e);
                if !keys[..nk].contains(&k) {
                    keys[nk] = k;
                    nk += 1;
                    out[n] = e;
                    n += 1;
                }
            }
            i += 1;
        }
    }
    (out, n)
}

/// The current band's unique confirmed QSO grids, for the caption's `QSO` count and the red dots. A grid can be
/// in several records; it is drawn once (FT8MAP-17).
#[inline(never)]
pub(crate) fn qso_grids(data: &dyn Data, band: u8, out: &mut [u32]) -> usize {
    let mut n = 0usize;
    let total = data.ftx_qsos();
    for i in 0..total {
        let Some(q) = data.ftx_qso(i) else { continue };
        if !q.complete || band_id(q.rx_carrier_hz / 10) != band || q.peer_grid == [0; 4] {
            continue;
        }
        if grid_pos(&q.peer_grid).is_none() {
            continue;
        }
        let g = u32::from_le_bytes(q.peer_grid);
        if !out[..n].contains(&g) {
            if n == out.len() {
                break;
            }
            out[n] = g;
            n += 1;
        }
    }
    n
}

/// The caption's `fields` count: the current band's unique field + triangle (FT8MAP-20).
pub(crate) fn field_count(ring: Option<&RecentFields>, current_code: Option<u8>) -> u16 {
    let Some(ring) = ring else { return 0 };
    let Some(code) = current_code else { return 0 };
    let mut keys = [0u16; RING_CAP];
    let mut n = 0usize;
    for i in 0..ring.len() {
        let e = ring.at(i).unwrap_or(0);
        if ftx_recent::band_of(e) != code {
            continue;
        }
        let k = key(e);
        if !keys[..n].contains(&k) {
            keys[n] = k;
            n += 1;
        }
    }
    n as u16
}

/// Where this draw reads the map. On the radio the tables are the SPI part; a host build with no part uses the
/// tables built into it, so the tests and the simulator keep the map.
struct MapSrc<'a> {
    data: &'a dyn Data,
    spi: bool,
    /// Recent SPI pages, so a map draw is not one flash read a byte.
    cache: RefCell<[(u32, [u8; 64]); 4]>,
    /// Recent `LAND` rows. A great-circle row walks nearby latitudes, so one row read serves many pixels.
    land_rows: RefCell<[(u16, [u8; 90]); 4]>,
}

/// 0: not checked yet, 1: the SPI map is good, 2: it is missing or damaged. Checked once per power-on.
static MAP_CHECK: AtomicU8 = AtomicU8::new(0);

fn map_on_spi(data: &dyn Data) -> bool {
    match MAP_CHECK.load(Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let ok = ferrite_core::ftx_map::check(&mut |a, b| data.data_read(a, b));
            MAP_CHECK.store(if ok { 1 } else { 2 }, Relaxed);
            ok
        }
    }
}

impl<'a> MapSrc<'a> {
    fn open(data: &'a dyn Data) -> Self {
        let spi = map_on_spi(data);
        Self { data, spi, cache: RefCell::new([(u32::MAX, [0; 64]); 4]), land_rows: RefCell::new([(u16::MAX, [0; 90]); 4]) }
    }

    /// Whether equirectangular cell `(u, v)` is land.
    fn land_bit(&self, u: usize, v: usize) -> bool {
        if self.spi {
            let slot = v % 4;
            let mut rows = self.land_rows.borrow_mut();
            if rows[slot].0 != v as u16 {
                let mut row = [0u8; 90];
                if !self.land_row(v, &mut row) {
                    return false;
                }
                rows[slot] = (v as u16, row);
            }
            let row = rows[slot].1;
            return row[u / 8] & (0x80 >> (u % 8)) != 0;
        }
        let bit = self.byte(ferrite_core::ftx_map::LAND_OFF + (v * 90 + u / 8) as u32);
        bit & (0x80 >> (u % 8)) != 0
    }

    /// One equirectangular land row, 90 bytes, in storage order.
    fn land_row(&self, v: usize, out: &mut [u8; 90]) -> bool {
        let off = ferrite_core::ftx_map::LAND_OFF + (v * 90) as u32;
        if self.spi {
            return ferrite_core::ftx_map::read_body(&mut |a, b| self.data.data_read(a, b), off, out);
        }
        self.bytes(off, out)
    }

    fn bytes(&self, off: u32, buf: &mut [u8]) -> bool {
        if self.spi {
            return self.spi_bytes(off, buf);
        }
        #[cfg(not(target_os = "none"))]
        {
            host_bytes(off, buf)
        }
        #[cfg(target_os = "none")]
        {
            let _ = (off, buf);
            false
        }
    }

    fn byte(&self, off: u32) -> u8 {
        let mut b = [0u8; 1];
        if self.bytes(off, &mut b) { b[0] } else { 0 }
    }

    fn spi_bytes(&self, off: u32, buf: &mut [u8]) -> bool {
        let mut done = 0usize;
        while done < buf.len() {
            let at = off + done as u32;
            let page = at / 64;
            let slot = (page as usize) % 4;
            let mut cache = self.cache.borrow_mut();
            if cache[slot].0 != page {
                let mut piece = [0u8; 64];
                let base = page * 64;
                let n = (ferrite_core::ftx_map::BODY as u32 - base).min(64) as usize;
                if n == 0 || !ferrite_core::ftx_map::read_body(&mut |a, b| self.data.data_read(a, b), base, &mut piece[..n]) {
                    return false;
                }
                cache[slot] = (page, piece);
            }
            let i = (at % 64) as usize;
            let n = (64 - i).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&cache[slot].1[i..i + n]);
            done += n;
        }
        true
    }
}

#[cfg(not(target_os = "none"))]
fn host_bytes(off: u32, buf: &mut [u8]) -> bool {
    use crate::screens::ftx_map_data::{LAND, MERC, MERC_Y};
    let land = LAND.len();
    let merc = land + MERC.len();
    let all = merc + MERC_Y.len();
    let start = off as usize;
    if start + buf.len() > all {
        return false;
    }
    for (i, d) in buf.iter_mut().enumerate() {
        let at = start + i;
        *d = if at < land {
            LAND[at]
        } else if at < merc {
            MERC[at - land]
        } else {
            MERC_Y[at - merc]
        };
    }
    true
}

/// A latitude/longitude (degrees) to the Mercator bitmap's pixel (FT8MAP-5). The latitude is clamped to ±84°
/// before the `u8` table is read: a 4-character square's centre can be at ±89.5°.
pub fn merc_xy(lat: i32, lon: i32) -> (i32, i32) {
    merc_xy_on(None, lat, lon)
}

fn merc_xy_on(src: Option<&MapSrc<'_>>, lat: i32, lon: i32) -> (i32, i32) {
    let lat = lat.clamp(-840_000_000, 840_000_000);
    let idx = ((lat as i64 + 900_000_000) * 2 + 5_000_000) / 10_000_000;
    let x = ((lon as i64 + 1_800_000_000) * 240 + 1_800_000_000) / 3_600_000_000;
    (x.clamp(0, 239) as i32, merc_y(src, idx.clamp(0, 360) as usize) as i32)
}

fn merc_y(src: Option<&MapSrc<'_>>, idx: usize) -> u8 {
    match src {
        Some(s) => s.byte(ferrite_core::ftx_map::MERC_Y_OFF + idx as u32),
        None => {
            #[cfg(not(target_os = "none"))]
            {
                crate::screens::ftx_map_data::MERC_Y[idx]
            }
            #[cfg(target_os = "none")]
            {
                let _ = idx;
                0
            }
        }
    }
}

fn merc_pt(src: &MapSrc<'_>, lat: f32, lon: f32) -> (f32, f32) {
    let lat = lat.clamp(-84.0, 84.0);
    let idx = roundf((lat + 90.0) * 2.0).clamp(0.0, 360.0) as usize;
    let y = merc_y(Some(src), idx) as f32;
    let x = (lon + 180.0) / 360.0 * MAP_W as f32;
    (x, y)
}

/// The great-circle (azimuthal equidistant) projection: the radio at (120, 117), north up, `c / π * R` from
/// the centre (FT8MAP-6). Returns the local point and the angular distance.
fn gc_point(lat: f32, lon: f32, own_lat: f32, own_lon: f32) -> Option<(f32, f32, f32)> {
    let p1 = own_lat.to_radians();
    let l1 = own_lon.to_radians();
    let p2 = lat.to_radians();
    let l2 = lon.to_radians();
    let dp = p2 - p1;
    let dl = l2 - l1;
    let a = sin(dp * 0.5) * sin(dp * 0.5) + cos(p1) * cos(p2) * sin(dl * 0.5) * sin(dl * 0.5);
    let c = 2.0 * atan2(sqrt(a), sqrt(1.0 - a));
    if c > PI + 0.0005 {
        return None;
    }
    let th = atan2(sin(dl) * cos(p2), cos(p1) * sin(p2) - sin(p1) * cos(p2) * cos(dl));
    let r = c / PI * GC_R;
    Some((GC_CX + r * sin(th), GC_CY - r * cos(th), c))
}

/// A great-circle point as the disc draws it (FT8MAP-6), for the tests and the fixed point checks.
pub fn project_gc(lat: f32, lon: f32, own_lat: f32, own_lon: f32) -> Option<(f32, f32)> {
    gc_point(lat, lon, own_lat, own_lon).map(|(x, y, _)| (x, y))
}

fn gc_vertex(lat: f32, lon: f32, own_lat: f32, own_lon: f32) -> Option<(f32, f32)> {
    gc_point(lat, lon, own_lat, own_lon).and_then(|(x, y, c)| (c <= PI - 0.0005).then_some((x, y)))
}

fn land_uv(lat: f32, lon: f32) -> (usize, usize) {
    let mut lon = lon;
    while lon < -180.0 {
        lon += 360.0;
    }
    while lon >= 180.0 {
        lon -= 360.0;
    }
    let u = (((lon + 180.0) / 360.0 * 720.0) as i32).clamp(0, 719) as usize;
    let v = (((90.0 - lat.clamp(-90.0, 90.0)) / 180.0 * 360.0) as i32).clamp(0, 359) as usize;
    (u, v)
}

/// Whether the inverse sample of disc pixel `(x, y)` is land, from the tables built into a host build.
#[cfg(test)]
pub(crate) fn gc_sample_land(x: i32, y: i32, own_lat: f32, own_lon: f32) -> Option<bool> {
    let (lat, lon) = gc_latlon_at(x, y, GcOwn::new(own_lat, own_lon))?;
    let (u, v) = land_uv(lat, lon);
    let bit = crate::screens::ftx_map_data::LAND[v * 90 + u / 8];
    Some(bit & (0x80 >> (u % 8)) != 0)
}

fn land_at(src: &MapSrc<'_>, lat: f32, lon: f32) -> bool {
    let (u, v) = land_uv(lat, lon);
    src.land_bit(u, v)
}

/// The radio's position, with the sine and cosine the inverse projection reuses for every pixel.
#[derive(Clone, Copy)]
struct GcOwn {
    lon: f32,
    sin_p: f32,
    cos_p: f32,
}

impl GcOwn {
    fn new(own_lat: f32, own_lon: f32) -> Self {
        let (sin_p, cos_p) = sin_cos(own_lat.to_radians());
        Self { lon: own_lon.to_radians(), sin_p, cos_p }
    }
}

/// The latitude and longitude a disc pixel samples. `None` outside the disc. Same inverse as the old per-pixel draw.
fn gc_latlon_at(x: i32, y: i32, own: GcOwn) -> Option<(f32, f32)> {
    let dx = x as f32 - GC_CX;
    let dy = GC_CY - y as f32;
    let r = sqrt(dx * dx + dy * dy);
    if r > GC_R {
        return None;
    }
    let c = r / GC_R * PI;
    // Forward: x = cx + r sin θ, y = cy - r cos θ, so dx = r sin θ and dy = cy - y = r cos θ.
    let th = atan2(dx, dy);
    let (sin_c, cos_c) = sin_cos(c);
    let (sin_th, cos_th) = sin_cos(th);
    let v = (cos_c * own.sin_p + sin_c * own.cos_p * cos_th).clamp(-1.0, 1.0);
    let phi = atan2(v, sqrt(1.0 - v * v));
    let lam = own.lon + atan2(sin_th * sin_c * own.cos_p, cos_c - own.sin_p * sin(phi));
    Some((phi.to_degrees(), lam.to_degrees()))
}

fn gc_base(src: &MapSrc<'_>, x: i32, y: i32, own: GcOwn, pal: &Palette) -> u16 {
    match gc_latlon_at(x, y, own) {
        Some((lat, lon)) if land_at(src, lat, lon) => pal.land,
        _ => pal.sea,
    }
}

fn merc_base(src: &MapSrc<'_>, x: i32, y: i32, pal: &Palette) -> u16 {
    let byte = src.byte(ferrite_core::ftx_map::MERC_OFF + (y as usize * 30 + (x as usize) / 8) as u32);
    if byte & (0x80 >> (x as usize % 8)) != 0 {
        pal.land
    } else {
        pal.sea
    }
}

/// A triangle's horizontal span at pixel centre `yc`: two edge crossings, clipped by the caller.
fn tri_span(v: &[(i16, i16); 3], yc: f32) -> Option<(i32, i32)> {
    let mut xs = [0.0f32; 3];
    let mut n = 0usize;
    for i in 0..3 {
        let (x0, y0) = (v[i].0 as f32, v[i].1 as f32);
        let (x1, y1) = (v[(i + 1) % 3].0 as f32, v[(i + 1) % 3].1 as f32);
        if (y0 <= yc && yc < y1) || (y1 <= yc && yc < y0) {
            let t = (yc - y0) / (y1 - y0);
            xs[n] = x0 + t * (x1 - x0);
            n += 1;
        }
    }
    if n < 2 {
        return None;
    }
    let (mut a, mut b) = (xs[0], xs[1]);
    if a > b {
        core::mem::swap(&mut a, &mut b);
    }
    Some((ceilf(a) as i32, floor(b) as i32))
}

/// One pixel of a cell outline (absolute screen x, clipped to the row buffer).
fn outline_px(row: &mut [u16], x0: i32, x: f32, heard: u16) {
    let x = roundf(x) as i32;
    if x >= x0 && x < x0 + row.len() as i32 {
        row[(x - x0) as usize] = heard;
    }
}

/// A cell's row: the current band is solid, the other bands are a one-pixel outline (FT8MAP-19).
fn cell_row(row: &mut [u16], x0: i32, c: &Cell, y: i32, heard: u16) {
    if c.current {
        let span = tri_span(&c.tri, y as f32 + 0.5);
        let Some((a, b)) = span else { return };
        let (a, b) = (a.max(x0), b.min(x0 + row.len() as i32 - 1));
        for x in a..=b {
            let i = (x - x0) as usize;
            row[i] = blend(row[i], heard, 15);
        }
        return;
    }
    // Outline only: all three edges, so the other bands stay readable without hiding the current one.
    let yc = y as f32 + 0.5;
    for i in 0..3 {
        let (ax, ay) = (c.tri[i].0 as f32, c.tri[i].1 as f32);
        let (bx, by) = (c.tri[(i + 1) % 3].0 as f32, c.tri[(i + 1) % 3].1 as f32);
        if (by - ay).abs() < 0.01 {
            if ay >= y as f32 && ay < y as f32 + 1.0 {
                let (mut a, mut b) = (ax, bx);
                if a > b {
                    core::mem::swap(&mut a, &mut b);
                }
                let a = ceilf(a) as i32;
                let b = floor(b) as i32;
                for x in a.max(x0)..=b.min(x0 + row.len() as i32 - 1) {
                    row[(x - x0) as usize] = heard;
                }
            }
        } else if (ay <= yc && yc < by) || (by <= yc && yc < ay) {
            let t = (yc - ay) / (by - ay);
            outline_px(row, x0, ax + t * (bx - ax), heard);
        }
    }
}

/// A projected cell: its screen triangle and whether the current band draws it.
#[derive(Clone, Copy)]
struct Cell {
    /// Screen pixels: the map is 240 x 235, so 16 bits keep the whole scratch table in 512 B.
    tri: [(i16, i16); 3],
    current: bool,
    field: u16,
}

impl Cell {
    fn bbox(&self) -> Box2 {
        let mut b = Box2::default();
        for &(x, y) in &self.tri {
            b.add(x as f32, y as f32);
        }
        b
    }
}

#[inline(never)]
fn cells_merc(src: &MapSrc<'_>, entries: &[u16], current_code: Option<u8>) -> ([Cell; RING_CAP], usize) {
    let mut out = [Cell { tri: [(0, 0); 3], current: false, field: 0 }; RING_CAP];
    let mut n = 0usize;
    for &e in entries {
        let field = ftx_recent::field_of(e);
        let (verts, _) = ftx_recent::triangle_vertices(field, ftx_recent::triangle_of(e));
        let mut tri = [(0.0, 0.0); 3];
        let mut ok = true;
        for i in 0..3 {
            let (lat, lon) = verts[i];
            // A field vertex beyond ±84° would fall off the Mercator table: skip the whole triangle (FT8MAP-5).
            if lat.abs() > 84.0 {
                ok = false;
                break;
            }
            tri[i] = merc_pt(src, lat, lon);
        }
        if ok {
            let tri = [(tri[0].0 as i16, tri[0].1 as i16), (tri[1].0 as i16, tri[1].1 as i16), (tri[2].0 as i16, tri[2].1 as i16)];
            out[n] = Cell { tri, current: Some(ftx_recent::band_of(e)) == current_code, field };
            n += 1;
        }
    }
    (out, n)
}

#[inline(never)]
fn cells_gc(entries: &[u16], current_code: Option<u8>, own: Pos) -> ([Cell; RING_CAP], usize) {
    let own_lat = own.lat as f32 / 1e7;
    let own_lon = own.lon as f32 / 1e7;
    let mut out = [Cell { tri: [(0, 0); 3], current: false, field: 0 }; RING_CAP];
    let mut n = 0usize;
    for &e in entries {
        let field = ftx_recent::field_of(e);
        let (verts, _) = ftx_recent::triangle_vertices(field, ftx_recent::triangle_of(e));
        let mut tri = [(0.0, 0.0); 3];
        let mut ok = true;
        for i in 0..3 {
            let (lat, lon) = verts[i];
            match gc_vertex(lat, lon, own_lat, own_lon) {
                Some(p) => tri[i] = p,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let tri = [(tri[0].0 as i16, tri[0].1 as i16), (tri[1].0 as i16, tri[1].1 as i16), (tri[2].0 as i16, tri[2].1 as i16)];
            out[n] = Cell { tri, current: Some(ftx_recent::band_of(e)) == current_code, field };
            n += 1;
        }
    }
    (out, n)
}

fn own_marker(lcd_row: &mut [u16], x0: i32, y: i32, own: (i32, i32), pal: &Palette) {
    let (ox, oy) = own;
    for dy in -4..=4 {
        for dx in -4..=4 {
            let x = ox + dx;
            let yy = oy + dy;
            if !(0..MAP_W).contains(&x) || yy != y || x < x0 || x >= x0 + lcd_row.len() as i32 {
                continue;
            }
            let i = (x - x0) as usize;
            lcd_row[i] = BLACK;
        }
    }
    for dy in -3..=3 {
        for dx in -3..=3 {
            if dx * dx + dy * dy > 9 {
                continue;
            }
            let x = ox + dx;
            let yy = oy + dy;
            if !(0..MAP_W).contains(&x) || yy != y || x < x0 || x >= x0 + lcd_row.len() as i32 {
                continue;
            }
            lcd_row[(x - x0) as usize] = pal.me;
        }
    }
}

fn draw_dot(lcd: &mut impl Panel, x: i32, y: i32, c: u16) {
    if !(0..MAP_W).contains(&x) || !(0..MAP_H).contains(&y) {
        return;
    }
    let x0 = (x - 1).clamp(0, MAP_W - 1);
    let x1 = (x + 1).clamp(0, MAP_W - 1);
    let y0 = (y - 1).clamp(0, MAP_H - 1);
    let y1 = (y + 1).clamp(0, MAP_H - 1);
    lcd.window(x0, MAP_Y + y0, x1, MAP_Y + y1);
    let w = (x1 - x0 + 1) as u32;
    for _ in y0..=y1 {
        lcd.push(c, w);
    }
}

fn mercator_dot(src: &MapSrc<'_>, g: u32) -> Option<(i32, i32)> {
    let grid = g.to_le_bytes();
    let p = grid_pos(&grid)?;
    Some(merc_xy_on(Some(src), p.lat, p.lon))
}

fn gc_dot(g: u32, own: Pos) -> Option<(i32, i32)> {
    let grid = g.to_le_bytes();
    let p = grid_pos(&grid)?;
    let (x, y) = project_gc(p.lat as f32 / 1e7, p.lon as f32 / 1e7, own.lat as f32 / 1e7, own.lon as f32 / 1e7)?;
    ((0.0..MAP_W as f32).contains(&x) && (0.0..MAP_H as f32).contains(&y)).then_some((x as i32, y as i32))
}

#[inline(never)]
fn draw_mercator_full(src: &MapSrc<'_>, lcd: &mut impl Panel, pal: &Palette, cells: &[Cell], own: Option<(i32, i32)>, dots: &[u32]) {
    let mut y = 0;
    while y < MAP_H {
        for half in 0..2i32 {
            let x0 = half * 120;
            let mut row = [pal.sea; 120];
            for (i, px) in row.iter_mut().enumerate() {
                *px = merc_base(src, x0 + i as i32, y, pal);
            }
            for c in cells {
                cell_row(&mut row, x0, c, y, pal.heard);
            }
            if let Some(own) = own {
                own_marker(&mut row, x0, y, own, pal);
            }
            lcd.window(x0, MAP_Y + y, x0 + 119, MAP_Y + y);
            lcd.push_buf(&row);
        }
        y += 1;
    }
    for &g in dots {
        if let Some((x, y)) = mercator_dot(src, g) {
            draw_dot(lcd, x, y, pal.qso);
        }
    }
}

/// The great-circle base (FT8MAP-14): each disc pixel is inverse-sampled once. Projecting every land cell
/// and then inverse-checking its box did the same test about fifty times per cell, long enough for the
/// watchdog to reset the radio. Heard cells, the own marker and QSO dots go on afterwards.
#[inline(never)]
fn draw_gc_full(src: &MapSrc<'_>, lcd: &mut impl Panel, pal: &Palette, cells: &[Cell], own: Pos, dots: &[u32]) {
    let own_gc = GcOwn::new(own.lat as f32 / 1e7, own.lon as f32 / 1e7);
    for y in 0..MAP_H {
        let mut row = [pal.sea; MAP_W as usize];
        for x in 0..MAP_W {
            row[x as usize] = gc_base(src, x, y, own_gc, pal);
        }
        lcd.window(0, MAP_Y + y, MAP_W - 1, MAP_Y + y);
        lcd.push_buf(&row);
    }
    draw_cells_gc(src, lcd, pal, cells, own);
    for &g in dots {
        if let Some((x, y)) = gc_dot(g, own) {
            draw_dot(lcd, x, y, pal.qso);
        }
    }
}

/// Repaint one box of the base image (Mercator or the disc), for erasing old cells and old red dots.
#[inline(never)]
fn repaint_box_merc(src: &MapSrc<'_>, lcd: &mut impl Panel, pal: &Palette, b: (i32, i32, i32, i32)) {
    let (x0, y0, x1, y1) = b;
    for y in y0..=y1 {
        for half in 0..2i32 {
            let hx = half * 120;
            let a = x0.max(hx);
            let e = x1.min(hx + 119);
            if a > e {
                continue;
            }
            let mut row = [pal.sea; 120];
            for x in a..=e {
                row[(x - hx) as usize] = merc_base(src, x, y, pal);
            }
            lcd.window(a, MAP_Y + y, e, MAP_Y + y);
            lcd.push_buf(&row[(a - hx) as usize..=(e - hx) as usize]);
        }
    }
}

#[inline(never)]
fn repaint_box_gc(src: &MapSrc<'_>, lcd: &mut impl Panel, pal: &Palette, own: Pos, b: (i32, i32, i32, i32)) {
    let (x0, y0, x1, y1) = b;
    let own_gc = GcOwn::new(own.lat as f32 / 1e7, own.lon as f32 / 1e7);
    for y in y0..=y1 {
        for half in 0..2i32 {
            let hx = half * 120;
            let a = x0.max(hx);
            let e = x1.min(hx + 119);
            if a > e {
                continue;
            }
            let mut row = [pal.sea; 120];
            for x in a..=e {
                row[(x - hx) as usize] = gc_base(src, x, y, own_gc, pal);
            }
            lcd.window(a, MAP_Y + y, e, MAP_Y + y);
            lcd.push_buf(&row[(a - hx) as usize..=(e - hx) as usize]);
        }
    }
}

/// Draw the cells of one field atomically in their box, so that two of its triangles never erase each other.
#[inline(never)]
fn draw_field_merc(src: &MapSrc<'_>, lcd: &mut impl Panel, pal: &Palette, cells: &[Cell], field: u16) {
    let mut b = Box2::default();
    for c in cells.iter().filter(|c| c.field == field) {
        for &(x, y) in &c.tri {
            b.add(x as f32, y as f32);
        }
    }
    let Some((x0, y0, x1, y1)) = b.clip() else { return };
    for y in y0..=y1 {
        for half in 0..2i32 {
            let hx = half * 120;
            let a = x0.max(hx);
            let e = x1.min(hx + 119);
            if a > e {
                continue;
            }
            let mut row = [pal.sea; 120];
            for x in a..=e {
                row[(x - hx) as usize] = merc_base(src, x, y, pal);
            }
            for c in cells.iter().filter(|c| c.field == field) {
                cell_row(&mut row, hx, c, y, pal.heard);
            }
            lcd.window(a, MAP_Y + y, e, MAP_Y + y);
            lcd.push_buf(&row[(a - hx) as usize..=(e - hx) as usize]);
        }
    }
}

/// Draw all new cells in one pass over their union box. Great-circle field boxes can overlap (a field near
/// the rim projects far across the disc), so drawing them one at a time would let a later box erase an
/// earlier field.
#[inline(never)]
fn draw_cells_gc(src: &MapSrc<'_>, lcd: &mut impl Panel, pal: &Palette, cells: &[Cell], own: Pos) {
    let own_gc = GcOwn::new(own.lat as f32 / 1e7, own.lon as f32 / 1e7);
    let mut b = Box2::default();
    for c in cells {
        for &(x, y) in &c.tri {
            b.add(x as f32, y as f32);
        }
    }
    let Some((x0, y0, x1, y1)) = b.clip() else { return };
    for y in y0..=y1 {
        for half in 0..2i32 {
            let hx = half * 120;
            let a = x0.max(hx);
            let e = x1.min(hx + 119);
            if a > e {
                continue;
            }
            let mut row = [pal.sea; 120];
            for x in a..=e {
                row[(x - hx) as usize] = gc_base(src, x, y, own_gc, pal);
            }
            for c in cells {
                cell_row(&mut row, hx, c, y, pal.heard);
            }
            lcd.window(a, MAP_Y + y, e, MAP_Y + y);
            lcd.push_buf(&row[(a - hx) as usize..=(e - hx) as usize]);
        }
    }
}

fn clear_strap(lcd: &mut impl Panel) {
    lcd.fill(0, MAP_Y, MAP_W, 300 - MAP_Y, BG);
}

fn centre_text(lcd: &mut impl Panel, text: &[u8], y: i32, color: u16) {
    let x = (MAP_W - text4_width(text, &UI_12)) / 2;
    lcd.text4(x, y, text, &UI_12, color, BG);
}

#[inline(never)]
fn draw_caption(lcd: &mut impl Panel, s: Ftx, own: Option<[u8; 4]>, fields: u16, qsos: u16) {
    lcd.fill(0, 283, MAP_W, 17, BG);
    let name = ftx::band_label(&s);
    lcd.text4(6, 296, name.as_bytes(), &UI_12, SUB, BG);
    let bx = 6 + text4_width(name.as_bytes(), &UI_12) + 4;
    // The raw constant: `fill` runs it through `theme::map` itself, so the block matches the triangles once.
    lcd.fill(bx, 290, 6, 6, AMBER);
    let mut text = Buf::<32>::new();
    let _ = uwrite!(text, "{} fields  {} QSO", fields, qsos);
    lcd.text4(bx + 10, 296, text.as_bytes(), &UI_12, SUB, BG);
    if let Some(g) = own {
        let w = text4_width(&g, &UI_12);
        lcd.text4(MAP_W - 6 - w, 296, &g, &UI_12, TEXT, BG);
    } else {
        let w = text4_width(b"Set grid", &UI_12);
        lcd.text4(MAP_W - 6 - w, 296, b"Set grid", &UI_12, AMBER, BG);
    }
}

fn same_cells(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len() && a.iter().all(|e| b.contains(e))
}

#[allow(clippy::too_many_arguments)]
fn remember(m: &mut Marks, view: u8, own: [u8; 4], clock: bool, theme: u8, color: u8, band: u8, qn: u16, gen: u32, entries: &[u16]) {
    let n = entries.len().min(RING_CAP);
    m.cells[..n].copy_from_slice(&entries[..n]);
    m.len = n as u8;
    m.valid = true;
    m.view = view;
    m.own = own;
    m.clock = clock;
    m.theme = theme;
    m.theme_color = color;
    m.band = band;
    m.qso_n = qn;
    m.qso_gen = gen;
}

/// Draw the monitor page's map view. `cleared` says the page was emptied (a new screen, settings round trip).
#[inline(never)]
pub(crate) fn draw(s: Ftx, app: &mut crate::App, lcd: &mut impl Panel, data: &dyn Data, cleared: bool) {
    // The map writes pixels row by row and can never be replayed by `canvas::fresh`. Make that recording pass
    // fall over at once: a full great-circle pass would otherwise be computed here and thrown away, then
    // computed again by the direct pass (twice the work and twice the watch-dog window).
    if lcd.offscreen() {
        lcd.window(0, 0, 0, 0);
        return;
    }
    // A recording pass may be thrown away (`canvas::fresh` falls back when the screen writes pixels itself);
    let clock = app.utc_ms_now().is_some();
    let own_grid = ftx::effective_grid4(app, data);
    let own_g = own_grid.unwrap_or([0; 4]);
    let ring = data.ftx_recent();
    let ring_ver = ring.map_or(0, |r| r.version());
    let band = band_id(ftx::rx_freq(&s));
    let current_code = ftx_recent::band_code(band);
    let marks = data.map_marks();
    let qver = marks.map_or(0, |m| m.qso_version());
    let qso_gen = data.ftx_qso_clear_gen();
    let theme_id = theme::get();
    let color = theme::color();
    let hash = (Mix::new()
        .h(&s.view)
        .h(&s.band)
        .h(&ring_ver)
        .h(&own_grid)
        .h(&clock)
        .h(&qver)
        .h(&qso_gen)
        .h(&theme_id)
        .h(&color)
        .h(&data.version())
        .get())
        | 0x8000_0000;
    if !app.dirty(crate::screens::shared::R_MAP, hash) {
        return;
    }
    if !clock {
        if let Some(m) = marks {
            m.invalidate();
        }
        clear_strap(lcd);
        centre_text(lcd, b"Waiting for clock", MAP_Y + MAP_H / 2, SUB);
        draw_caption(lcd, s, own_grid, 0, 0);
        return;
    }
    let pal = Palette::new();
    let mut grids = [0u32; 64];
    let qn = qso_grids(data, band, &mut grids);
    let qsos = qn as u16;
    let (entries, n) = draw_cells(ring, current_code);
    let fields = field_count(ring, current_code);
    if s.view == 2 && own_grid.is_none() {
        if let Some(m) = marks {
            m.invalidate();
        }
        clear_strap(lcd);
        centre_text(lcd, b"Set grid", MAP_Y + MAP_H / 2, AMBER);
        draw_caption(lcd, s, own_grid, fields, qsos);
        return;
    }
    let src = MapSrc::open(data);
    let (cells, cn) = if s.view == 2 {
        cells_gc(&entries[..n], current_code, grid_pos(&own_grid.unwrap()).unwrap())
    } else {
        cells_merc(&src, &entries[..n], current_code)
    };
    let full = cleared
        || marks.is_none()
        || {
            let m = marks.unwrap().0.borrow();
            !m.valid
                || m.view != s.view
                || m.own != own_g
                || m.clock != clock
                || m.theme != theme_id
                || m.theme_color != color
                || qn < m.qso_n as usize
                || m.qso_gen != qso_gen
        };
    /// The old cells to erase, copied out of [`MapMarks`] before it is updated.
    #[derive(Clone, Copy)]
    struct Patch {
        old: [u16; RING_CAP],
        old_len: u8,
        band_changed: bool,
        old_band: u8,
    }
    let mut patch: Option<Patch> = None;
    if !full {
        let mm = marks.unwrap();
        let mut m = mm.0.borrow_mut();
        let mut old = [0u16; RING_CAP];
        let old_len = m.len;
        old[..old_len as usize].copy_from_slice(&m.cells[..old_len as usize]);
        let band_changed = m.band != band;
        let cells_changed = !same_cells(&old[..old_len as usize], &entries[..n]);
        if band_changed || cells_changed {
            patch = Some(Patch { old, old_len, band_changed, old_band: m.band });
        }
        remember(&mut m, s.view, own_g, clock, theme_id, color, band, qn as u16, qso_gen, &entries[..n]);
    } else if let Some(mm) = marks {
        remember(
            &mut mm.0.borrow_mut(),
            s.view,
            own_g,
            clock,
            theme_id,
            color,
            band,
            qn as u16,
            qso_gen,
            &entries[..n],
        );
    }

    if s.view == 2 {
        let own = grid_pos(&own_grid.unwrap()).unwrap();
        if let Some(p) = patch {
            // Erase all old fields' boxes; then the old band's red dots (FT8MAP-13, FT8MAP-17).
            let (old_cells, ocn) = cells_gc(&p.old[..p.old_len as usize], current_code, own);
            for c in &old_cells[..ocn] {
                if let Some(b) = c.bbox().clip() {
                    repaint_box_gc(&src, lcd, &pal, own, b);
                }
            }
            if p.band_changed {
                let mut old_grids = [0u32; 64];
                let old_n = qso_grids(data, p.old_band, &mut old_grids);
                for &g in &old_grids[..old_n] {
                    if let Some((x, y)) = gc_dot(g, own) {
                        let b = (x - 1, y - 1, x + 1, y + 1);
                        repaint_box_gc(&src, lcd, &pal, own, (b.0.max(0), b.1.max(0), b.2.min(MAP_W - 1), b.3.min(MAP_H - 1)));
                    }
                }
            }
            draw_cells_gc(&src, lcd, &pal, &cells[..cn], own);
        } else if full {
            draw_gc_full(&src, lcd, &pal, &cells[..cn], own, &grids[..qn]);
        }
        {
            // A patched box may have covered the centre: draw the own marker again (FT8MAP-13). Nine by nine
            // pixels, so doing it on every map draw is cheap and cannot leave the centre patched over.
            let own_xy = (GC_CX as i32, GC_CY as i32);
            let mut row = [pal.sea; 240];
            let x0 = (own_xy.0 - 4).max(0);
            let x1 = (own_xy.0 + 4).min(MAP_W - 1);
            for y in (own_xy.1 - 4).max(0)..=(own_xy.1 + 4).min(MAP_H - 1) {
                for x in x0..=x1 {
                    row[x as usize] = gc_base(&src, x, y, GcOwn::new(own.lat as f32 / 1e7, own.lon as f32 / 1e7), &pal);
                }
                own_marker(&mut row, 0, y, own_xy, &pal);
                lcd.window(x0, MAP_Y + y, x1, MAP_Y + y);
                lcd.push_buf(&row[x0 as usize..x1 as usize + 1]);
            }
        }
        // Dots go on top of every triangle. With the cells unchanged, drawing them again is enough.
        for &g in &grids[..qn] {
            if let Some((x, y)) = gc_dot(g, own) {
                draw_dot(lcd, x, y, pal.qso);
            }
        }
    } else {
        let own_xy = own_grid.and_then(|g| grid_pos(&g)).map(|p| merc_xy_on(Some(&src), p.lat, p.lon));
        if let Some(p) = patch {
            let (old_cells, ocn) = cells_merc(&src, &p.old[..p.old_len as usize], current_code);
            for c in &old_cells[..ocn] {
                if let Some(b) = c.bbox().clip() {
                    repaint_box_merc(&src, lcd, &pal, b);
                }
            }
            if p.band_changed {
                let mut old_grids = [0u32; 64];
                let old_n = qso_grids(data, p.old_band, &mut old_grids);
                for &g in &old_grids[..old_n] {
                    if let Some((x, y)) = mercator_dot(&src, g) {
                        let b = (x - 1, y - 1, x + 1, y + 1);
                        repaint_box_merc(&src, lcd, &pal, (b.0.max(0), b.1.max(0), b.2.min(MAP_W - 1), b.3.min(MAP_H - 1)));
                    }
                }
            }
            let mut fields_done = [0u16; RING_CAP];
            let mut nd = 0usize;
            for c in &cells[..cn] {
                if !fields_done[..nd].contains(&c.field) {
                    fields_done[nd] = c.field;
                    nd += 1;
                    draw_field_merc(&src, lcd, &pal, &cells[..cn], c.field);
                }
            }
        } else if full {
            draw_mercator_full(&src, lcd, &pal, &cells[..cn], own_xy, &grids[..qn]);
        }
        if let Some(own) = own_xy {
            // The marker is part of the base image, so a patch that missed it is repainted with the field boxes.
            if full {
                // already drawn with each row
            } else if patch.is_none() {
                // only the dots moved: the marker is still there
            } else {
                // The marker may have sat in an erased box; draw it again in its own 9 x 9 box.
                let mut row = [pal.sea; 240];
                let x0 = (own.0 - 4).max(0);
                let x1 = (own.0 + 4).min(MAP_W - 1);
                for y in (own.1 - 4).max(0)..=(own.1 + 4).min(MAP_H - 1) {
                    for x in x0..=x1 {
                        row[x as usize] = merc_base(&src, x, y, &pal);
                    }
                    own_marker(&mut row, 0, y, own, &pal);
                    lcd.window(x0, MAP_Y + y, x1, MAP_Y + y);
                    lcd.push_buf(&row[x0 as usize..x1 as usize + 1]);
                }
            }
        }
        for &g in &grids[..qn] {
            if let Some((x, y)) = mercator_dot(&src, g) {
                draw_dot(lcd, x, y, pal.qso);
            }
        }
    }
    draw_caption(lcd, s, own_grid, fields, qsos);
}
