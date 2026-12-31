//! The APRS map view (APRS map v2): the tile map in the `MAP` region, drawn a page at a time, with the heard
//! stations and this radio's own position over it. A/B/C on the heard list opens it; the viewport, the selected
//! callsign and the paged job live in the store's [`MapSession`], while the screen state itself stays a few bytes.
//! The stations and the position are not copied: each time the overlay is drawn they are read from the radio's
//! tables, so the map shows the heard list as it is then.
//!
//! The map writes raw pixels through `window`/`push` and `Panel::push_buf` (the job's [`PanelPainter`]), never
//! `lcd.fill` for the map: like the FT8 map, its colours are role colours passed through [`ferrite_ui::theme::map`]
//! once when the palette is made and again where each raw pixel is written.

use super::lists::{age_text, compass_name, dist_bearing, dist_text, Txt};
use super::{Cx, Hints, View};
use crate::chan::ChannelStore;
use crate::data::{Data, Station};
use crate::keys::{KeyEvent, Press};
use crate::{App, Screen};
use core::cell::RefCell;
use ferrite_core::beaconlog;
use ferrite_core::keys::Key;
use ferrite_core::tmap::image::{verify_directory, Header, Tile};
use ferrite_core::tmap::job::{MapJob, Verified};
use ferrite_core::tmap::view::{
    fit_view, nearest_level, scale_for_level, to_grid, weighted_centre, Viewport, BEIJING,
    ZOOM_MAX, ZOOM_MIN,
};
use ferrite_core::tmap::{JobStatus, MapPalette, Painter, StationMark, CENTRE, MAP_H, MAP_W};
use ferrite_ui::assets::{UI_12, UI_12B};
use ferrite_ui::gfx::{rgb565, text4_width, Gfx as _, LINE, SUB, SURFACE, TEXT};
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ferrite_ui::theme;
use ferrite_ui::widgets::SBAR_H;
use ufmt::uwrite;

/// The map view's own state: just whether a paged draw is in progress, plus the mode and detail flag the hint bar
/// reads (the hint bar gets no store, so those few bits are mirrored here).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AprsMap {
    /// A paged draw is in progress: the UI loop comes back for the next page at once.
    pub busy: bool,
    /// 0 crosshair, 1 select.
    pub(crate) mode: u8,
    /// The detail card is open.
    pub(crate) detail: bool,
}

impl AprsMap {
    /// A fresh visit: the job is about to start its first page.
    pub(crate) const fn opening() -> Self {
        AprsMap {
            busy: true,
            mode: 0,
            detail: false,
        }
    }
}

/// Everything one visit to the map keeps: the viewport, the mode, the selected callsign and the paged job. The
/// heard stations and this radio's position are not copied: they are read from the radio's tables whenever the
/// overlay is drawn.
pub struct MapSession {
    s: RefCell<Session>,
}

struct Session {
    /// The image passed its header and directory checks when the map was entered.
    has_image: bool,
    level: i32,
    fit: bool,
    mode: u8,
    /// The selected station's callsign (up to 9 bytes, with SSID) and its length; 0 none. The station itself is
    /// looked up in the heard list each time, so a selection follows its station's place in the list.
    sel: [u8; 9],
    sel_len: u8,
    detail: bool,
    job: MapJob,
    /// The segments already CRC-checked during this visit; cleared in `enter`.
    verified: Verified,
    job_live: bool,
    own_c: u16,
    station_c: u16,
    station_dim_c: u16,
    selected_c: u16,
    crosshair_c: u16,
    theme: u8,
    hue: u8,
    /// The empty state is already on the panel (drawn once per state until something changes).
    empty_drawn: bool,
    /// The canvas's recording pass came (the panel is drawn from scratch): the direct pass starts the map again.
    fresh: bool,
}

/// Role colours (RGB565) of one theme family: the map's layers and the screen-side overlay. Raw role colours: the
/// painter maps each one through [`ferrite_ui::theme::map`] as it writes pixels (the text and glyph kit maps its
/// own), and the palette is computed once per visit or theme change.
struct Colours {
    map: MapPalette,
    track: u16,
    own: u16,
    station: u16,
    selected: u16,
    crosshair: u16,
}

const PAPER: Colours = Colours {
    map: MapPalette {
        land: rgb565(0xc4, 0xdb, 0xa6),
        resa: rgb565(0xff, 0xff, 0xff),
        water: rgb565(0x6b, 0xb8, 0xea),
        road: [
            rgb565(0xb3, 0x00, 0x00),
            rgb565(0xd9, 0x7a, 0x00),
            rgb565(0x7b, 0x2c, 0xbf),
        ],
        rail: rgb565(0x11, 0x11, 0x11),
        // Canonical class order: AD, AE, AF, CA, DA, DH, HA, HB, IE, IG.
        poi: [
            rgb565(0x8b, 0x00, 0x00),
            rgb565(0xb2, 0x22, 0x22),
            rgb565(0xd0, 0x5a, 0x5a),
            rgb565(0x6a, 0x1b, 0x9a),
            rgb565(0x11, 0x11, 0x11),
            rgb565(0x11, 0x11, 0x11),
            rgb565(0x8b, 0x5a, 0x2b),
            rgb565(0xa0, 0x70, 0x40),
            rgb565(0x00, 0x88, 0xaa),
            rgb565(0x00, 0x55, 0xcc),
        ],
        poi_text: rgb565(0x20, 0x20, 0x20),
        road_text: rgb565(0x1a, 0x1a, 0x1a),
        station_text: rgb565(0x20, 0x20, 0x20),
        label_bg: rgb565(0xff, 0xff, 0xff),
    },
    track: rgb565(0xd0, 0x20, 0x90),
    own: rgb565(0x00, 0x57, 0xc2),
    station: rgb565(0x9a, 0x67, 0x00),
    selected: rgb565(0xc2, 0x1a, 0x1a),
    crosshair: rgb565(0x3d, 0x46, 0x52),
};

const DARK: Colours = Colours {
    map: MapPalette {
        land: rgb565(0x17, 0x25, 0x1e),
        resa: rgb565(0x4a, 0x46, 0x3c),
        water: rgb565(0x2a, 0x72, 0xc4),
        road: [
            rgb565(0xff, 0x5a, 0x4d),
            rgb565(0xff, 0xb3, 0x47),
            rgb565(0xb3, 0x88, 0xff),
        ],
        rail: rgb565(0xe0, 0xe0, 0xe0),
        poi: [
            rgb565(0xff, 0x6b, 0x6b),
            rgb565(0xff, 0x8f, 0x8f),
            rgb565(0xff, 0xb3, 0xb3),
            rgb565(0xce, 0x93, 0xd8),
            rgb565(0xff, 0xff, 0xff),
            rgb565(0xff, 0xff, 0xff),
            rgb565(0xd7, 0xa8, 0x6e),
            rgb565(0xe6, 0xc0, 0x8f),
            rgb565(0x4d, 0xd0, 0xe1),
            rgb565(0x64, 0xb5, 0xf6),
        ],
        poi_text: rgb565(0xff, 0xff, 0xff),
        road_text: rgb565(0xff, 0xff, 0xff),
        station_text: rgb565(0xff, 0xff, 0xff),
        label_bg: rgb565(0x10, 0x14, 0x18),
    },
    track: rgb565(0xff, 0x60, 0xe0),
    own: rgb565(0x4f, 0xc3, 0xf7),
    station: rgb565(0xff, 0xd5, 0x4f),
    selected: rgb565(0xff, 0x52, 0x52),
    crosshair: rgb565(0xb9, 0xa6, 0xd9),
};

/// Night red and the Colour theme keep only brightness. These greys are spaced so land, water, roads and
/// labels stay apart after `theme::map` turns them into one hue.
const NIGHT: Colours = Colours {
    map: MapPalette {
        land: rgb565(0x18, 0x18, 0x18),
        resa: rgb565(0x3a, 0x3a, 0x3a),
        water: rgb565(0x62, 0x62, 0x62),
        road: [
            rgb565(0xf2, 0xf2, 0xf2),
            rgb565(0xc4, 0xc4, 0xc4),
            rgb565(0x8e, 0x8e, 0x8e),
        ],
        rail: rgb565(0xdc, 0xdc, 0xdc),
        poi: [
            rgb565(0xff, 0xff, 0xff),
            rgb565(0xf0, 0xf0, 0xf0),
            rgb565(0xe0, 0xe0, 0xe0),
            rgb565(0xd0, 0xd0, 0xd0),
            rgb565(0xc0, 0xc0, 0xc0),
            rgb565(0xb0, 0xb0, 0xb0),
            rgb565(0xa0, 0xa0, 0xa0),
            rgb565(0x90, 0x90, 0x90),
            rgb565(0x80, 0x80, 0x80),
            rgb565(0x70, 0x70, 0x70),
        ],
        poi_text: rgb565(0xff, 0xff, 0xff),
        road_text: rgb565(0xff, 0xff, 0xff),
        station_text: rgb565(0xff, 0xff, 0xff),
        label_bg: rgb565(0x10, 0x10, 0x10),
    },
    track: rgb565(0x80, 0x80, 0x80),
    own: rgb565(0xff, 0xff, 0xff),
    station: rgb565(0xe8, 0xe8, 0xe8),
    selected: rgb565(0xff, 0xff, 0xff),
    crosshair: rgb565(0xb0, 0xb0, 0xb0),
};

fn colours(theme_id: u8) -> &'static Colours {
    if theme_id == theme::DARK || theme_id == theme::CYBERPUNK {
        &DARK
    } else if theme_id == theme::NIGHT_RED || theme_id == theme::COLOR {
        &NIGHT
    } else {
        &PAPER
    }
}

/// Stations older than this are drawn in the dim station colour.
const STALE_S: u32 = 30 * 60;
/// A short arrow pans this many pixels; a held arrow pans twice as far.
const PAN_PX: i32 = 40;
/// The fixed zoom level a new visit opens on (5 km bar).
const DEFAULT_LEVEL: i32 = -2;

impl Session {
    const NEW: Session = Session {
        has_image: false,
        level: DEFAULT_LEVEL,
        fit: false,
        mode: 0,
        sel: [0; 9],
        sel_len: 0,
        detail: false,
        job: MapJob::new(),
        verified: Verified::new(),
        job_live: false,
        own_c: PAPER.own,
        station_c: PAPER.station,
        station_dim_c: rgb565(0x6a, 0x58, 0x20),
        selected_c: PAPER.selected,
        crosshair_c: PAPER.crosshair,
        theme: 0,
        hue: 0,
        empty_drawn: false,
        fresh: false,
    };

    fn recolour(&mut self, theme_id: u8, hue: u8) {
        let c = colours(theme_id);
        self.job.set_palette(c.map);
        self.own_c = c.own;
        self.station_c = c.station;
        self.station_dim_c = if theme_id == theme::DARK || theme_id == theme::CYBERPUNK {
            rgb565(0x8a, 0x74, 0x28)
        } else if theme_id == theme::NIGHT_RED || theme_id == theme::COLOR {
            rgb565(0x78, 0x78, 0x78)
        } else {
            rgb565(0x6a, 0x58, 0x20)
        };
        self.selected_c = c.selected;
        self.crosshair_c = c.crosshair;
        self.theme = theme_id;
        self.hue = hue;
    }

    /// The viewport or overlay changed: the old job is dropped and the next render starts a fresh one (the panel
    /// cannot be read back, so the overlay is only right after a full redraw).
    fn restart(&mut self) {
        self.job_live = false;
        self.empty_drawn = false;
    }

    /// The selection, as the pickers and the overlay pass it around.
    fn selection(&self) -> ([u8; 9], u8) {
        (self.sel, self.sel_len)
    }

    /// A selection whose station has left the heard list goes, and its detail card with it. True when it did.
    fn drop_gone(&mut self, data: &dyn Data) -> bool {
        if self.sel_len > 0 && find_selected(data, &self.selection()).is_none() {
            self.sel_len = 0;
            self.detail = false;
            return true;
        }
        false
    }
}

/// A station's callsign in the map's nine bytes.
fn call9(st: &Station) -> ([u8; 9], u8) {
    let b = st.call.as_bytes();
    let len = b.len().min(9);
    let mut c = [0u8; 9];
    c[..len].copy_from_slice(&b[..len]);
    (c, len as u8)
}

/// The heard stations with a position, newest first: what the map draws.
fn positioned(data: &dyn Data) -> impl Iterator<Item = Station> + '_ {
    (0..data.stations())
        .filter_map(move |i| data.station_ram(i))
        .filter(|st| st.pos.is_some())
}

/// Where a station falls on the panel for a viewport.
fn project(view: &Viewport, st: &Station) -> (i32, i32) {
    let p = st.pos.unwrap_or_default();
    view.project(to_grid(p.lon), to_grid(p.lat))
}

fn on_map((px, py): (i32, i32)) -> bool {
    (0..MAP_W).contains(&px) && (0..MAP_H).contains(&py)
}

/// The selected station, when it is still in the heard list.
fn find_selected(data: &dyn Data, sel: &([u8; 9], u8)) -> Option<Station> {
    if sel.1 == 0 {
        return None;
    }
    positioned(data).find(|st| call9(st) == *sel)
}

/// The station picked by an arrow in select mode: `(ux, uy)` is the screen direction. Candidates are the
/// stations inside the map area. Forward of the reference, the closest wins; none forward, the one with the
/// smallest dot (from the other side of the circle).
fn pick_direction(view: &Viewport, data: &dyn Data, sel: &([u8; 9], u8), ux: i32, uy: i32) -> Option<([u8; 9], u8)> {
    let (rx, ry) = find_selected(data, sel)
        .map(|st| project(view, &st))
        .unwrap_or(CENTRE);
    let mut forward: Option<(i64, ([u8; 9], u8))> = None;
    let mut wrap: Option<(i64, ([u8; 9], u8))> = None;
    for st in positioned(data) {
        let (px, py) = project(view, &st);
        if !on_map((px, py)) {
            continue;
        }
        let dx = (px - rx) as i64;
        let dy = (py - ry) as i64;
        let dot = dx * ux as i64 + dy * uy as i64;
        let d2 = dx * dx + dy * dy;
        if dot > 0 {
            if forward.is_none_or(|(best, _)| d2 < best) {
                forward = Some((d2, call9(&st)));
            }
        } else if wrap.is_none_or(|(best, _)| dot < best) {
            wrap = Some((dot, call9(&st)));
        }
    }
    forward.or(wrap).map(|(_, c)| c)
}

/// The station nearest the crosshair within 28 px (squared distance at most 784).
fn nearest_centre(view: &Viewport, data: &dyn Data) -> Option<([u8; 9], u8)> {
    let mut best: Option<(i64, ([u8; 9], u8))> = None;
    for st in positioned(data) {
        let (px, py) = project(view, &st);
        let dx = (px - CENTRE.0) as i64;
        let dy = (py - CENTRE.1) as i64;
        let d2 = dx * dx + dy * dy;
        if d2 <= 784 && best.is_none_or(|(b, _)| d2 < b) {
            best = Some((d2, call9(&st)));
        }
    }
    best.map(|(_, c)| c)
}

impl MapSession {
    pub const fn new() -> Self {
        MapSession {
            s: RefCell::new(Session::NEW),
        }
    }

    /// An APRS soft restart invalidates the visit's RAM view: selection, detail and empty/redraw state go,
    /// while the viewport and image check stay as the screen's cheap defaults.
    pub fn reset(&self) {
        let mut s = self.s.borrow_mut();
        s.sel = [0; 9];
        s.sel_len = 0;
        s.detail = false;
        s.mode = 0;
        s.restart();
    }

    /// A new visit: the image check and the default view.
    pub fn enter(&self, data: &dyn Data) {
        self.enter_on(data, None);
    }

    /// A visit centred on `station` when it has a position, otherwise the same as [`Self::enter`].
    pub fn enter_on(&self, data: &dyn Data, station: Option<&Station>) {
        let mut s = self.s.borrow_mut();
        s.verified.clear();
        // The default centre: the chosen station, else this radio's position, else the time-weighted
        // centre of the stations with one.
        let centre = if let Some(p) = station.and_then(|st| st.pos) {
            (to_grid(p.lon), to_grid(p.lat))
        } else {
            match data.fix().map(|f| f.pos) {
                Some(p) => (to_grid(p.lon), to_grid(p.lat)),
                None => {
                    let mut pts = [(0i32, 0i32, 0u32); 50];
                    let mut n = 0;
                    for st in positioned(data).take(50) {
                        let p = st.pos.unwrap_or_default();
                        pts[n] = (p.lat, p.lon, st.ago_s);
                        n += 1;
                    }
                    weighted_centre(&pts[..n]).unwrap_or(BEIJING)
                }
            }
        };

        // The image: header and directory first, then every tile's bbox for the union and the inside test.
        let mut read = |a: u32, b: &mut [u8]| data.data_read(a, b);
        let hdr = Header::load(&mut read).ok();
        let mut img = match hdr {
            Some(h) if verify_directory(&mut read, &h).is_ok() && h.ntiles > 0 => Some(h),
            _ => None,
        };
        let mut union = (0, 0, 0, 0);
        let mut inside = false;
        if let Some(h) = img {
            let mut u = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
            let mut ok = true;
            for i in 0..h.ntiles {
                match Tile::load(&mut read, i) {
                    Some(t) => {
                        u.0 = u.0.min(t.x0);
                        u.1 = u.1.min(t.y0);
                        u.2 = u.2.max(t.x1);
                        u.3 = u.3.max(t.y1);
                        if centre.0 >= t.x0
                            && centre.0 <= t.x1
                            && centre.1 >= t.y0
                            && centre.1 <= t.y1
                        {
                            inside = true;
                        }
                    }
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                union = u;
            } else {
                img = None;
                inside = false;
            }
        }
        s.has_image = img.is_some();

        s.level = DEFAULT_LEVEL;
        if s.has_image && !inside {
            // Fit the tiles alone. Including a far-away centre overflows the scale clamp and draws nothing.
            let mid = ((union.0 + union.2) / 2, (union.1 + union.3) / 2);
            s.job.set_view(fit_view(mid, &[union]));
            s.fit = true;
        } else {
            s.job.set_view(Viewport::new(centre.0, centre.1, scale_for_level(DEFAULT_LEVEL)));
            s.fit = false;
        }
        s.mode = 0;
        if let Some(st) = station.filter(|st| st.pos.is_some()) {
            let (c, n) = call9(st);
            s.sel = c;
            s.sel_len = n;
        } else {
            s.sel = [0; 9];
            s.sel_len = 0;
        }
        s.detail = false;
        s.restart();
        s.recolour(theme::get(), theme::color());
    }
}

impl Default for MapSession {
    fn default() -> Self {
        Self::new()
    }
}

/// What the host tests read back of a visit.
#[cfg(test)]
pub(crate) struct MapProbe {
    pub view: Viewport,
    pub level: i32,
    pub fit: bool,
    pub mode: u8,
    /// The selected station's callsign and its length (0 none).
    pub selected: ([u8; 9], u8),
    pub detail: bool,
    pub has_image: bool,
    pub empty_drawn: bool,
    pub job_live: bool,
}

#[cfg(test)]
impl MapSession {
    pub(crate) fn probe(&self) -> MapProbe {
        let s = self.s.borrow();
        MapProbe {
            view: *s.job.view(),
            level: s.level,
            fit: s.fit,
            mode: s.mode,
            selected: s.selection(),
            detail: s.detail,
            has_image: s.has_image,
            empty_drawn: s.empty_drawn,
            job_live: s.job_live,
        }
    }

    pub(crate) fn verified_empty(&self) -> bool {
        self.s.borrow().verified.is_empty()
    }
}

/// The painter the map job draws through: map-area coordinates shifted by the status bar's height, clipped to the
/// map area for raw pixel runs; colours are role colours and go through the theme on each raw write.
struct PanelPainter<'a, P: Panel> {
    lcd: &'a mut P,
}

impl<P: Panel> PanelPainter<'_, P> {
    fn raw(&mut self, y: i32, x0: i32, x1: i32, color: u16) {
        if !(0..MAP_H).contains(&y) {
            return;
        }
        let x0 = x0.max(0);
        let x1 = x1.min(MAP_W - 1);
        if x0 > x1 {
            return;
        }
        self.lcd.window(x0, y + SBAR_H, x1, y + SBAR_H);
        self.lcd.push(theme::map(color), (x1 - x0 + 1) as u32);
    }

    fn bresenham(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u16) {
        let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
        let (sx, sy) = (if x0 < x1 { 1 } else { -1 }, if y0 < y1 { 1 } else { -1 });
        let (mut x, mut y, mut err) = (x0, y0, dx + dy);
        loop {
            self.dot(x, y, color);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }
}

impl<P: Panel> Painter for PanelPainter<'_, P> {
    fn span(&mut self, y: i32, x0: i32, x1: i32, color: u16) {
        self.raw(y, x0, x1, color);
    }

    fn dot(&mut self, x: i32, y: i32, color: u16) {
        self.raw(y, x, x, color);
    }

    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u16, thick: bool) {
        self.bresenham(x0, y0, x1, y1, color);
        if thick {
            self.bresenham(x0 + 1, y0, x1 + 1, y1, color);
        }
    }

    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u16) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w - 1).min(MAP_W - 1);
        let y1 = (y + h - 1).min(MAP_H - 1);
        if x0 > x1 || y0 > y1 {
            return;
        }
        self.lcd.window(x0, y0 + SBAR_H, x1, y1 + SBAR_H);
        self.lcd
            .push(theme::map(color), ((x1 - x0 + 1) * (y1 - y0 + 1)) as u32);
    }

    fn glyph(&mut self, x: i32, y: i32, w: i32, h: i32, bits: &[u8], fg: u16, bg: u16) {
        // The kit maps the colours itself (the palette holds role colours).
        self.lcd.glyph_mask(x, y + SBAR_H, w, h, bits, fg, bg);
    }

    fn text(&mut self, x: i32, baseline: i32, s: &[u8], fg: u16, bg: u16) {
        let _ = self.lcd.text4(x, baseline + SBAR_H, s, &UI_12B, fg, bg);
    }

    fn text_width(&self, s: &[u8]) -> i32 {
        text4_width(s, &UI_12B)
    }

    fn text_metrics(&self) -> (i32, i32) {
        let asc = UI_12B.ascent as i32;
        (asc, UI_12B.line_h as i32 - asc)
    }

    /// A label pass's page boundary: the watchdog is fed, and a waiting key or knob stops the pass.
    fn pause(&self) -> bool {
        self.lcd.keep_alive();
        self.lcd.input_pending()
    }
}

// ---- overlay ----

/// The most beacon-log points drawn on the track overlay (every second record, newest first).
const TRACK_POINTS: i32 = 100;

/// Cohen-Sutherland outcodes for the map rectangle `0..MAP_W-1 × 0..MAP_H-1`.
fn outcode(x: i64, y: i64) -> u8 {
    (if x < 0 { 1 } else if x >= MAP_W as i64 { 2 } else { 0 })
        | (if y < 0 { 4 } else if y >= MAP_H as i64 { 8 } else { 0 })
}

/// Clip a segment to the map rectangle with integer arithmetic; `None` when it misses the map.
fn clip_segment(x0: i32, y0: i32, x1: i32, y1: i32) -> Option<(i32, i32, i32, i32)> {
    let (mut ax, mut ay, mut bx, mut by) = (x0 as i64, y0 as i64, x1 as i64, y1 as i64);
    let mut ca = outcode(ax, ay);
    let mut cb = outcode(bx, by);
    while (ca | cb) != 0 {
        if ca & cb != 0 {
            return None;
        }
        let c = if ca != 0 { ca } else { cb };
        let (x, y) = if c & 1 != 0 {
            (0, ay + (by - ay).saturating_mul(-ax) / (bx - ax))
        } else if c & 2 != 0 {
            let r = (MAP_W - 1) as i64;
            (r, ay + (by - ay).saturating_mul(r - ax) / (bx - ax))
        } else if c & 4 != 0 {
            (ax + (bx - ax).saturating_mul(-ay) / (by - ay), 0)
        } else {
            let b = (MAP_H - 1) as i64;
            (ax + (bx - ax).saturating_mul(b - ay) / (by - ay), b)
        };
        if c == ca {
            ax = x;
            ay = y;
            ca = outcode(ax, ay);
        } else {
            bx = x;
            by = y;
            cb = outcode(bx, by);
        }
    }
    Some((ax as i32, ay as i32, bx as i32, by as i32))
}

/// This radio's recent beacon positions and the lines between them, newest first, as far as they fall on the map.
fn draw_track<P: Panel>(p: &mut PanelPainter<'_, P>, view: &Viewport, data: &dyn Data, c: u16) {
    let mut prev = None;
    data.beacon_log_slice(Some(-1), Some(-(2 * TRACK_POINTS + 1)), -2, &mut |rec| {
        let Some((_, lat, lon)) = beaconlog::decode(rec) else {
            return;
        };
        let (px, py) = view.project(to_grid(lon), to_grid(lat));
        if on_map((px, py)) {
            p.dot(px, py, c);
        }
        if let Some((ox, oy)) = prev {
            if let Some((x0, y0, x1, y1)) = clip_segment(ox, oy, px, py) {
                p.line(x0, y0, x1, y1, c, false);
            }
        }
        prev = Some((px, py));
    });
}

/// A 7 × 7 ring with a centre dot: this radio's own position.
fn draw_own<P: Panel>(p: &mut PanelPainter<'_, P>, x: i32, y: i32, c: u16) {
    p.span(y - 3, x - 1, x + 1, c);
    p.dot(x - 2, y - 2, c);
    p.dot(x + 2, y - 2, c);
    for dy in -1..=1 {
        p.dot(x - 3, y + dy, c);
        p.dot(x + 3, y + dy, c);
    }
    p.dot(x - 2, y + 2, c);
    p.dot(x + 2, y + 2, c);
    p.span(y + 3, x - 1, x + 1, c);
    p.dot(x, y, c);
}

/// A 7 × 7 diamond: a heard station.
fn draw_station<P: Panel>(p: &mut PanelPainter<'_, P>, x: i32, y: i32, c: u16) {
    for (i, w) in [1, 3, 5, 7, 5, 3, 1].into_iter().enumerate() {
        let r = w / 2;
        p.span(y - 3 + i as i32, x - r, x + r, c);
    }
}

/// Clamp an off-map point onto the map edge, inset so the mark stays visible.
fn edge_xy(px: i32, py: i32) -> (i32, i32) {
    (px.clamp(4, MAP_W - 5), py.clamp(4, MAP_H - 5))
}

/// A small arrow at the map edge, pointing toward an off-map position.
fn draw_edge<P: Panel>(p: &mut PanelPainter<'_, P>, px: i32, py: i32, c: u16) {
    let (x, y) = edge_xy(px, py);
    let dx = (px - x).signum();
    let dy = (py - y).signum();
    p.dot(x, y, c);
    p.dot(x + dx, y + dy, c);
    p.dot(x + dx * 2, y + dy * 2, c);
    p.dot(x - dy, y + dx, c);
    p.dot(x + dy, y - dx, c);
}

/// Ground metres across one map pixel. One grid unit is 1/3000 degree ≈ 37 m; the projection's `kx`
/// already carries cos(latitude), so east-west and north-south metres per pixel are the same and
/// independent of latitude.
fn metres_per_px(view: &Viewport) -> u32 {
    ((view.scale_q16 as u64 * 37 / 65536).max(1)) as u32
}

/// The scale bar's label in km and its length in pixels.
fn scale_bar(view: &Viewport) -> (u32, i32) {
    let mpp = metres_per_px(view);
    let mut km = 500u32;
    for cand in [1u32, 2, 5, 10, 20, 30, 50, 100, 200, 500] {
        km = cand;
        if cand * 1000 / mpp >= 36 {
            break;
        }
    }
    (km, ((km * 1000) / mpp).clamp(8, 80) as i32)
}

/// A scale bar in the lower-left of the map area.
fn draw_scale<P: Panel>(p: &mut PanelPainter<'_, P>, view: &Viewport, ink: u16, bg: u16) {
    let (km, px) = scale_bar(view);
    let y = MAP_H - 10;
    p.rect(6, y, 5 + px, 5, bg);
    p.span(y, 8, 8 + px, ink);
    for yy in y - 2..=y + 2 {
        p.dot(8, yy, ink);
        p.dot(8 + px, yy, ink);
    }
    let mut t = Buf::<8>::new();
    let _ = uwrite!(t, "{} km", km);
    let _ = p.lcd.text4(8, y - 3 + SBAR_H, t.as_bytes(), &UI_12, ink, bg);
}

/// A 9 × 9 frame: the selected station.
fn draw_selected<P: Panel>(p: &mut PanelPainter<'_, P>, x: i32, y: i32, c: u16) {
    p.span(y - 4, x - 4, x + 4, c);
    p.span(y + 4, x - 4, x + 4, c);
    for yy in y - 4..=y + 4 {
        p.dot(x - 4, yy, c);
        p.dot(x + 4, yy, c);
    }
}

/// The crosshair: four 6-px lines with a 3-px gap around the map's centre.
fn draw_crosshair<P: Panel>(p: &mut PanelPainter<'_, P>, c: u16) {
    let (cx, cy) = CENTRE;
    p.span(cy, cx - 9, cx - 4, c);
    p.span(cy, cx + 4, cx + 9, c);
    for yy in cy - 9..=cy - 4 {
        p.dot(cx, yy, c);
    }
    for yy in cy + 4..=cy + 9 {
        p.dot(cx, yy, c);
    }
}

/// The stations on the map area for a viewport, in the heard list's order: what the job's label passes place
/// around. At most `marks.len()` of them; the job keeps the first eight.
#[inline(never)]
fn station_marks(view: &Viewport, data: &dyn Data, marks: &mut [StationMark]) -> usize {
    let mut n = 0;
    for st in positioned(data) {
        let (px, py) = project(view, &st);
        if on_map((px, py)) && n < marks.len() {
            let (call, call_len) = call9(&st);
            marks[n] = StationMark {
                x: px as i16,
                y: py as i16,
                call,
                call_len,
            };
            n += 1;
        }
    }
    n
}

/// The detail card over the bottom of the map area: the selected station as the heard list has it now.
fn draw_detail<P: Panel>(p: &mut PanelPainter<'_, P>, s: &Session, data: &dyn Data, app: &App) {
    let Some(st) = find_selected(data, &s.selection()) else {
        return;
    };
    let rows = 84;
    let top = (MAP_H - rows) + SBAR_H;
    p.rect(0, MAP_H - rows, MAP_W, rows, SURFACE);
    p.span(MAP_H - rows, 0, MAP_W - 1, LINE);
    p.lcd.text4(8, top + 15, st.call.as_bytes(), &UI_12B, TEXT, SURFACE);
    let mut kind = Buf::<24>::new();
    kind.set(st.sym.name().as_bytes());
    if let Some((course, speed)) = st.course {
        let _ = uwrite!(kind, "  {}\u{b0} {} km/h", course, speed);
    }
    p.lcd.text4(8, top + 30, kind.as_bytes(), &UI_12, SUB, SURFACE);
    let mut line = Buf::<32>::new();
    match (data.fix().map(|f| f.pos), st.pos) {
        (Some(own), Some(p)) => {
            let (m, deg) = dist_bearing(own, p);
            let mut d = Buf::<12>::new();
            dist_text(m, app.set.units, &mut d);
            let _ = uwrite!(
                line,
                "{} {} {}\u{b0}",
                Txt(d.as_bytes()),
                compass_name(deg),
                deg
            );
        }
        _ => line.set(b"No GPS fix here"),
    }
    p.lcd.text4(8, top + 45, line.as_bytes(), &UI_12, TEXT, SURFACE);
    if !st.comment.is_empty() {
        p.lcd.text4(8, top + 60, st.comment.as_bytes(), &UI_12, SUB, SURFACE);
    }
    let mut age = Buf::<12>::new();
    age_text(st.ago_s, &mut age);
    let mut heard = Buf::<24>::new();
    let _ = uwrite!(heard, "Heard {} ago", Txt(age.as_bytes()));
    p.lcd.text4(8, top + 75, heard.as_bytes(), &UI_12, SUB, SURFACE);
}

fn draw_overlay<P: Panel>(p: &mut PanelPainter<'_, P>, s: &Session, data: &dyn Data, app: &App) {
    let view = s.job.view();
    draw_track(p, view, data, colours(s.theme).track);
    let mut own_xy = None;
    if let Some(f) = data.fix() {
        let (px, py) = view.project(to_grid(f.pos.lon), to_grid(f.pos.lat));
        if on_map((px, py)) {
            draw_own(p, px, py, s.own_c);
            own_xy = Some((px, py));
        } else {
            draw_edge(p, px, py, s.own_c);
        }
    }
    let sel = s.selection();
    let mut selected_xy = None;
    for st in positioned(data) {
        let (px, py) = project(view, &st);
        let c = if st.ago_s > STALE_S {
            s.station_dim_c
        } else {
            s.station_c
        };
        if on_map((px, py)) {
            draw_station(p, px, py, c);
        }
        if sel.1 > 0 && call9(&st) == sel {
            selected_xy = Some((px, py));
        }
    }
    if let Some((px, py)) = selected_xy {
        if let Some((ox, oy)) = own_xy {
            if on_map((px, py)) {
                p.line(ox, oy, px, py, s.selected_c, false);
            }
        }
        if on_map((px, py)) {
            draw_station(p, px, py, s.station_c);
            draw_selected(p, px, py, s.selected_c);
        } else {
            draw_edge(p, px, py, s.selected_c);
        }
    }
    if s.mode == 0 {
        draw_crosshair(p, s.crosshair_c);
    }
    if s.detail {
        draw_detail(p, s, data, app);
    } else {
        draw_scale(p, view, s.crosshair_c, s.job.palette().land);
    }
}

/// The empty state: the map area in the land colour, the overlay, and the two centred lines.
fn draw_empty<P: Panel>(p: &mut PanelPainter<'_, P>, s: &Session, data: &dyn Data, app: &App) {
    let land = s.job.palette().land;
    p.rect(0, 0, MAP_W, MAP_H, land);
    draw_overlay(p, s, data, app);
    let l1 = b"No map data";
    let w1 = text4_width(l1, &UI_12B);
    p.lcd.text4((MAP_W - w1) / 2, 136 + SBAR_H, l1, &UI_12B, TEXT, land);
    let l2 = b"Write a map in Ferrite Console";
    let w2 = text4_width(l2, &UI_12);
    p.lcd.text4((MAP_W - w2) / 2, 153 + SBAR_H, l2, &UI_12, SUB, land);
}

/// The screen the map view reports after a key or a render: the session's mode and detail flag (the hint bar
/// reads them from the screen, not from the store) and whether a paged draw is still running.
fn screen(s: &Session, busy: bool) -> Screen {
    Screen::AprsMap(AprsMap {
        busy,
        mode: s.mode,
        detail: s.detail,
    })
}

impl View for AprsMap {
    fn name(self) -> &'static str {
        "Map"
    }

    /// KEY-19: the arrow keys pan the map (or pick a station), so ◀▶ must not turn into the knob.
    fn own_arrows(self) -> bool {
        true
    }

    fn key(self, app: &mut App, e: KeyEvent, store: &impl ChannelStore) {
        use Press::*;
        let data = store.data();
        let Some(map) = data.aprs_map() else {
            if matches!((e.key, e.press), (Key::Exit | Key::Slot, Short)) {
                app.back();
            }
            return;
        };
        let mut s = map.s.borrow_mut();
        let mut changed = false;
        if s.drop_gone(data) {
            s.restart();
            changed = true;
        }
        match (e.key, e.press) {
            (Key::Slot, Short) => {
                drop(s);
                app.back();
                return;
            }
            (Key::VfoMem, Short) => {
                s.mode ^= 1;
                s.restart();
                changed = true;
            }
            (Key::Hash, Short) => {
                if let Some(p) = data.fix().map(|f| f.pos) {
                    let scale = if s.fit {
                        s.level = DEFAULT_LEVEL;
                        s.fit = false;
                        scale_for_level(DEFAULT_LEVEL)
                    } else {
                        s.job.view().scale_q16
                    };
                    s.job
                        .set_view(Viewport::new(to_grid(p.lon), to_grid(p.lat), scale));
                    s.restart();
                    changed = true;
                }
            }
            (Key::Up | Key::Down | Key::Left | Key::Right, Short | Repeat) => {
                let (dx, dy) = match e.key {
                    Key::Up => (0, -1),
                    Key::Down => (0, 1),
                    Key::Left => (-1, 0),
                    _ => (1, 0),
                };
                if s.mode == 0 {
                    let step = if e.press == Repeat { PAN_PX * 2 } else { PAN_PX };
                    s.job.view_mut().pan_px(dx * step, dy * step);
                    s.restart();
                    changed = true;
                } else if let Some(c) = pick_direction(s.job.view(), data, &s.selection(), dx, dy) {
                    if c != s.selection() {
                        (s.sel, s.sel_len) = c;
                        s.restart();
                        changed = true;
                    }
                }
            }
            (Key::Menu, Short) if !s.detail => match s.mode {
                0 => {
                    if let Some(c) = nearest_centre(s.job.view(), data) {
                        (s.sel, s.sel_len) = c;
                        s.detail = true;
                        s.restart();
                        changed = true;
                    }
                }
                _ => {
                    if find_selected(data, &s.selection()).is_some() {
                        s.detail = true;
                        s.restart();
                        changed = true;
                    }
                }
            },
            (Key::Exit, Short) => {
                if s.detail {
                    s.detail = false;
                    s.restart();
                    changed = true;
                } else if s.mode != 0 {
                    s.mode = 0;
                    s.restart();
                    changed = true;
                } else {
                    drop(s);
                    app.back();
                    return;
                }
            }
            _ => {}
        }
        if changed {
            app.screen = screen(&s, true);
        }
    }

    fn knob(self, app: &mut App, d: i32, store: &impl ChannelStore) {
        let data = store.data();
        let Some(map) = data.aprs_map() else { return };
        let mut s = map.s.borrow_mut();
        let (cx, cy, old_scale) = {
            let v = s.job.view();
            (v.cx, v.cy, v.scale_q16)
        };
        if s.fit {
            s.level = nearest_level(old_scale);
            s.fit = false;
        } else {
            s.level = (s.level + d).clamp(ZOOM_MIN, ZOOM_MAX);
        }
        let scale = scale_for_level(s.level);
        if scale == old_scale {
            return;
        }
        s.job.set_view(Viewport::new(cx, cy, scale));
        s.restart();
        app.screen = screen(&s, true);
    }

    // Never inlined into the screen dispatcher: its frame holds the map job's page buffers, and every other
    // screen's canvas pass would reserve them (tools/stackcheck.py).
    #[inline(never)]
    fn render(self, app: &mut App, lcd: &mut impl Panel, cx: &Cx<impl ChannelStore>) {
        let data = cx.store.data();
        let Some(map) = data.aprs_map() else { return };
        // The map writes raw pixels and can never be replayed by `canvas::fresh`; fail its recording pass at once
        // (the FT8 map does the same), and the App draws the screen directly just after. That pass means the panel
        // is drawn from scratch (a new screen, a repaint after sleep), so the direct pass starts the map again.
        if lcd.offscreen() {
            map.s.borrow_mut().fresh = true;
            lcd.window(0, 0, 0, 0);
            return;
        }
        if data.map_writing() {
            app.screen = screen(&map.s.borrow(), false);
            return;
        }
        let mut s = map.s.borrow_mut();
        if s.fresh {
            s.fresh = false;
            s.restart();
        }
        let (th, hue) = (theme::get(), theme::color());
        if s.theme != th || s.hue != hue {
            s.recolour(th, hue);
            s.restart();
        }
        if !s.has_image {
            if !s.empty_drawn {
                draw_empty(&mut PanelPainter { lcd: &mut *lcd }, &s, data, app);
                s.empty_drawn = true;
            }
            app.screen = screen(&s, false);
            return;
        }
        if s.job_live && s.job.done() {
            app.screen = screen(&s, false);
            return;
        }
        if !s.job_live {
            s.drop_gone(data);
            // The header again for every redraw (64 bytes); the job keeps it while it draws.
            let hdr = Header::load(&mut |a, b| data.data_read(a, b))
                .ok()
                .filter(|h| h.ntiles > 0);
            let Some(hdr) = hdr else {
                s.has_image = false;
                draw_empty(&mut PanelPainter { lcd: &mut *lcd }, &s, data, app);
                s.empty_drawn = true;
                app.screen = screen(&s, false);
                return;
            };
            s.job.start(hdr);
            s.job_live = true;
            let status = {
                let mut painter = PanelPainter { lcd: &mut *lcd };
                let Session { job, verified, .. } = &mut *s;
                let view = *job.view();
                let mut stations = |marks: &mut [StationMark]| station_marks(&view, data, marks);
                job.step(&mut |a, b| data.data_read(a, b), &mut painter, verified, &mut stations)
            };
            if status == JobStatus::Failed {
                s.has_image = false;
                s.job_live = false;
                draw_empty(&mut PanelPainter { lcd: &mut *lcd }, &s, data, app);
                s.empty_drawn = true;
                app.screen = screen(&s, false);
            } else {
                draw_overlay(&mut PanelPainter { lcd: &mut *lcd }, &s, data, app);
                app.screen = screen(&s, true);
            }
            return;
        }
        lcd.keep_alive();
        if lcd.input_pending() {
            app.screen = screen(&s, true);
            return;
        }
        let status = {
            let mut painter = PanelPainter { lcd: &mut *lcd };
            let Session { job, verified, .. } = &mut *s;
            let view = *job.view();
            let mut stations = |marks: &mut [StationMark]| station_marks(&view, data, marks);
            job.step(&mut |a, b| data.data_read(a, b), &mut painter, verified, &mut stations)
        };
        let busy = match status {
            JobStatus::More => true,
            JobStatus::Done => {
                s.drop_gone(data);
                draw_overlay(&mut PanelPainter { lcd: &mut *lcd }, &s, data, app);
                false
            }
            JobStatus::Failed => {
                s.has_image = false;
                s.job_live = false;
                draw_empty(&mut PanelPainter { lcd: &mut *lcd }, &s, data, app);
                s.empty_drawn = true;
                false
            }
        };
        app.screen = screen(&s, busy);
    }

    fn hints(self, _: &App) -> Hints {
        if self.detail {
            Hints::new(&[("BACK", "Map")])
        } else if self.mode != 0 {
            Hints::new(&[("Arrows", "Pick"), ("OK", "Detail"), ("V/M", "Cross")])
        } else {
            Hints::new(&[("Arrows", "Pan"), ("Knob", "Zoom"), ("#", "Home")])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The level `ferrite_ui::theme` keeps for a colour in night red and the Colour theme (Rec. 601 weights).
    fn level(c: u16) -> u32 {
        let r = ((c >> 11) & 31) as u32 * 255 / 31;
        let g = ((c >> 5) & 63) as u32 * 255 / 63;
        let b = (c & 31) as u32 * 255 / 31;
        (((77 * r + 150 * g + 29 * b) >> 8) * 268 / 255).min(255)
    }

    /// The pairs that must be told apart: the three grounds with each other, and every road class and the
    /// railway with every ground.
    fn pairs(p: &MapPalette) -> [(u16, u16); 15] {
        let g = [p.land, p.resa, p.water];
        let l = [p.road[0], p.road[1], p.road[2], p.rail];
        [
            (g[0], g[1]),
            (g[0], g[2]),
            (g[1], g[2]),
            (l[0], g[0]),
            (l[0], g[1]),
            (l[0], g[2]),
            (l[1], g[0]),
            (l[1], g[1]),
            (l[1], g[2]),
            (l[2], g[0]),
            (l[2], g[1]),
            (l[2], g[2]),
            (l[3], g[0]),
            (l[3], g[1]),
            (l[3], g[2]),
        ]
    }

    /// Plan §6: in the themes that keep the colours, the grounds are 20 levels apart and a road or the railway
    /// is 20 levels from every ground; label ink is 100 levels from the ground it is drawn on.
    #[test]
    fn the_layers_are_apart_in_brightness() {
        for (name, set) in [("paper", &PAPER), ("dark", &DARK), ("night", &NIGHT)] {
            for (a, b) in pairs(&set.map) {
                assert!(level(a).abs_diff(level(b)) >= 20, "{name}: {a:04x} ({}) and {b:04x} ({}) are too close", level(a), level(b));
            }
            for ink in [set.map.poi_text, set.map.road_text, set.map.station_text] {
                assert!(level(ink).abs_diff(level(set.map.label_bg)) >= 100, "{name}: ink {ink:04x} on {:04x}", set.map.label_bg);
            }
        }
    }

    /// T2: an APRS soft restart clears the map session's RAM selection/detail/empty state.
    #[test]
    fn reset_clears_the_selection_and_empty_state() {
        let m = MapSession::new();
        {
            let mut s = m.s.borrow_mut();
            s.sel = *b"VE3ABCDEF";
            s.sel_len = 9;
            s.detail = true;
            s.mode = 1;
            s.empty_drawn = true;
            s.job_live = true;
        }
        m.reset();
        let s = m.s.borrow();
        assert_eq!((s.sel, s.sel_len, s.detail, s.mode, s.empty_drawn, s.job_live), ([0; 9], 0, false, 0, false, false));
    }

    #[test]
    fn clip_segment_inside_outside_and_crossing() {
        assert_eq!(clip_segment(10, 20, 100, 120), Some((10, 20, 100, 120)));
        assert_eq!(clip_segment(-20, 10, -5, 100), None);
        assert_eq!(clip_segment(10, -20, 100, -5), None);
        assert_eq!(clip_segment(-10, 10, 10, 20), Some((0, 15, 10, 20)));
        assert_eq!(clip_segment(100, 300, 180, 100), Some((108, MAP_H - 1, 180, 100)));
    }

    #[test]
    fn clipped_endpoints_stay_on_the_map() {
        for (x0, y0, x1, y1) in [
            (-1000, -1000, 1000, 1000),
            (-1000, 500, 1000, -300),
            (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            (i32::MIN, 0, i32::MAX, MAP_H - 1),
            (0, i32::MIN, MAP_W - 1, i32::MAX),
        ] {
            if let Some((ax, ay, bx, by)) = clip_segment(x0, y0, x1, y1) {
                for (x, y) in [(ax, ay), (bx, by)] {
                    assert!((0..MAP_W).contains(&x) && (0..MAP_H).contains(&y), "({x},{y}) out of map");
                }
            }
        }
    }

    /// The nine fixed levels each pick their own scale bar label, all inside 8..=80 px, and the default
    /// level shows 5 km.
    #[test]
    fn the_scale_bar_has_nine_distinct_labels() {
        let want = [1u32, 2, 5, 10, 20, 30, 50, 100, 200];
        assert_eq!(want.len(), (ZOOM_MAX - ZOOM_MIN + 1) as usize);
        let mut last = 0;
        for (i, k) in (ZOOM_MIN..=ZOOM_MAX).enumerate() {
            let view = Viewport::new(BEIJING.0, BEIJING.1, scale_for_level(k));
            let (km, px) = scale_bar(&view);
            assert_eq!(km, want[i], "k = {k}");
            assert!((8..=80).contains(&px), "k = {k}: {px} px");
            assert_ne!(km, last, "adjacent repeat at k = {k}");
            last = km;
        }
        let view = Viewport::new(BEIJING.0, BEIJING.1, scale_for_level(DEFAULT_LEVEL));
        assert_eq!(scale_bar(&view), (5, 64), "the default view is 5 km");
    }

    /// Night red keeps one channel: the paper set must still be two steps apart there.
    #[test]
    fn night_red_keeps_the_layers_apart() {
        theme::set(theme::NIGHT_RED);
        for (a, b) in pairs(&NIGHT.map) {
            let (ra, rb) = (theme::map(a) >> 11, theme::map(b) >> 11);
            assert!(ra.abs_diff(rb) >= 2, "night red: {a:04x} ({ra}) and {b:04x} ({rb}) are too close");
        }
        theme::set(theme::DARK);
    }

    /// The Colour theme scales every level by its hue: the order must survive.
    #[test]
    fn the_colour_theme_keeps_the_order() {
        theme::set(theme::COLOR);
        for hue in 0..theme::COLORS.len() as u8 {
            theme::set_color(hue);
            for (a, b) in pairs(&NIGHT.map) {
                if level(a) < level(b) {
                    assert!(level(theme::map(a)) <= level(theme::map(b)), "hue {hue}: {a:04x} and {b:04x} swapped");
                }
            }
        }
        theme::set(theme::DARK);
    }
}
