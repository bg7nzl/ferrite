//! The APRS map screen: entering from the heard list, the default centres, the stations read from the heard
//! list, the keys and modes, and the empty state over the sample records.

use super::*;
use crate::data::{Data, Fix, Op, Pos, Station};
use crate::sample::Sample;
use crate::screens::aprs_map::{MapProbe, MapSession};
use crate::screens::nav::Dest;
use crate::Screen;
use ferrite_core::keys::Key;
use ferrite_core::msg::Device;
use ferrite_core::tmap::view::{to_grid, weighted_centre, Viewport, BEIJING, ZOOM_MAX, ZOOM_MIN};
use ferrite_ui::fb::FrameBuffer;
use ferrite_ui::panel::Panel;
use std::string::String;
use std::vec;
use std::vec::Vec;

struct H {
    app: App,
    s: Sample,
    t: u32,
    live: LiveAll,
}

impl H {
    fn new() -> Self {
        let mut app = App::new(crate::tests::set());
        app.set.backlight = 0;
        while app.pop_cmd().is_some() {}
        let mut h = H {
            app,
            s: Sample::new(),
            t: 1000,
            live: LiveAll::default(),
        };
        h.wait(100);
        h
    }

    fn tick(&mut self) {
        self.app.tick(self.t, &self.live, &self.s);
        while let Some(w) = self.app.pop_write() {
            self.s.apply(w);
        }
        while self.app.pop_cmd().is_some() {}
    }

    fn press(&mut self, k: Key, hold: u32) {
        self.app.key_down(k, self.t, &self.s);
        let end = self.t + hold;
        while self.t < end {
            self.t += 10;
            self.tick();
        }
        self.app.key_up(k, self.t, &self.s);
        self.t += 50;
        self.tick();
    }

    fn tap(&mut self, k: Key) {
        self.press(k, 100);
    }

    fn wait(&mut self, ms: u32) {
        let end = self.t + ms;
        while self.t < end {
            self.t += 100;
            self.tick();
        }
    }

    fn knob(&mut self, d: i8) {
        self.app.knob(d, self.t, &self.s);
        self.t += 20;
        self.tick();
    }

    fn open_heard(&mut self) {
        self.app.open(Dest::AprsHeard);
        self.t += 50;
        self.tick();
        assert!(matches!(self.app.screen(), Screen::Aprs(_)));
    }

    fn open_map(&mut self) {
        self.open_heard();
        self.tap(Key::Slot);
        assert!(
            matches!(self.app.screen(), Screen::AprsMap(_)),
            "A/B/C opens the map"
        );
    }

    fn probe(&self) -> MapProbe {
        self.s.aprs_map().expect("sample session").probe()
    }

    fn hints(&self) -> Vec<(&'static str, &'static str)> {
        self.app.screen().hints(&self.app).as_slice().to_vec()
    }

    fn render(&mut self, lcd: &mut impl Panel) {
        let dev = Device {
            clock_min: Some(14 * 60 + 32),
            ..Device::default()
        };
        self.app.render(lcd, &self.live, &dev, &self.s);
    }
}

fn with_fix(h: &mut H, lat: i32, lon: i32) {
    let f = *h.s.fix.get().as_ref().unwrap();
    h.s.fix.set(Some(Fix {
        pos: Pos { lat, lon },
        ..f
    }));
}

/// The sample's stations with a position, as the map reads them.
fn positioned(s: &Sample) -> Vec<Station> {
    (0..s.stations())
        .filter_map(|i| s.station_ram(i))
        .filter(|st| st.pos.is_some())
        .collect()
}

fn snapshot_points(s: &Sample) -> Vec<(i32, i32, u32)> {
    positioned(s)
        .iter()
        .filter_map(|st| st.pos.map(|p| (p.lat, p.lon, st.ago_s)))
        .take(50)
        .collect()
}

/// Their callsigns in the map's nine bytes.
fn calls(s: &Sample) -> Vec<[u8; 9]> {
    positioned(s)
        .iter()
        .map(|st| {
            let b = st.call.as_bytes();
            let n = b.len().min(9);
            let mut c = [0u8; 9];
            c[..n].copy_from_slice(&b[..n]);
            c
        })
        .collect()
}

fn projected(s: &Sample, view: &Viewport) -> Vec<Option<(i32, i32)>> {
    positioned(s)
        .iter()
        .filter_map(|st| st.pos)
        .map(|p| {
            let (x, y) = view.project(to_grid(p.lon), to_grid(p.lat));
            ((0..240).contains(&x) && (0..280).contains(&y)).then_some((x, y))
        })
        .collect()
}

/// The index of the station a direction picks; `selected` is the current one's index + 1 (0 none).
fn expected_pick(proj: &[Option<(i32, i32)>], selected: usize, ux: i32, uy: i32) -> Option<usize> {
    let (rx, ry) = if selected == 0 {
        (120, 160)
    } else {
        proj[selected - 1].unwrap_or((120, 160))
    };
    let mut fwd: Option<(i64, usize)> = None;
    let mut wrap: Option<(i64, usize)> = None;
    for (i, p) in proj.iter().enumerate() {
        let Some((px, py)) = p else { continue };
        let (dx, dy) = ((px - rx) as i64, (py - ry) as i64);
        let dot = dx * ux as i64 + dy * uy as i64;
        let d2 = dx * dx + dy * dy;
        if dot > 0 {
            if fwd.is_none_or(|(b, _)| d2 < b) {
                fwd = Some((d2, i));
            }
        } else if wrap.is_none_or(|(b, _)| dot < b) {
            wrap = Some((dot, i));
        }
    }
    fwd.or(wrap).map(|(_, i)| i)
}

#[test]
fn map_session_fits_the_static_ram_budget() {
    let n = core::mem::size_of::<MapSession>();
    // A visit's own state: the job's bookmark, viewport and palette, the segment CRC marks (32 bytes, so a
    // segment checked once in a visit is not hashed again on every redraw), the selected callsign and a few
    // flags. The stations, the labels' candidates and the tile directory entries are not kept: they are read
    // again for every redraw or every label pass.
    assert!(n <= 400, "MapSession is {n} bytes");
    let scr = core::mem::size_of::<Screen>();
    std::println!("MapSession: {n} bytes; Screen: {scr} bytes");
}

#[test]
fn slot_enters_the_map_from_the_heard_list() {
    let mut h = H::new();
    h.open_heard();
    h.tap(Key::Slot);
    assert!(
        matches!(h.app.screen(), Screen::AprsMap(m) if m.busy),
        "opening starts a paged draw"
    );
    let p = h.probe();
    assert!(!p.has_image, "the sample has no map image");
    assert_eq!(
        (p.mode, p.selected.1, p.detail, p.fit, p.level),
        (0, 0, false, false, -2)
    );
    assert_eq!(h.app.screen().name(), "Map");
    assert!(h.app.screen().own_arrows());
    assert_eq!(h.hints()[0], ("Arrows", "Pan"));
}

#[test]
fn default_centre_is_fix_then_weighted_then_beijing() {
    // A fix: its own grid position.
    let mut h = H::new();
    h.open_map();
    let p = h.probe();
    let want = (
        to_grid(crate::sample::HERE.lon),
        to_grid(crate::sample::HERE.lat),
    );
    assert_eq!((p.view.cx, p.view.cy), want);

    // No fix: the time-weighted centre of the stations with a position.
    let mut h = H::new();
    h.s.fix.set(None);
    let want = weighted_centre(&snapshot_points(&h.s)).expect("stations");
    h.open_map();
    let p = h.probe();
    assert_eq!((p.view.cx, p.view.cy), want);

    // Neither: Beijing.
    let mut h = H::new();
    h.s.fix.set(None);
    assert!(h.s.request(Op::ClearHeard));
    h.open_map();
    let p = h.probe();
    assert_eq!((p.view.cx, p.view.cy), BEIJING);
}

#[test]
fn the_stations_come_from_the_heard_list_whenever_the_map_draws() {
    let mut h = H::new();
    let ve3kpw = (0..h.s.stations())
        .filter_map(|i| h.s.station_ram(i))
        .find(|s| s.call.as_bytes() == b"VE3KPW-9")
        .unwrap();
    let p = ve3kpw.pos.unwrap();
    with_fix(&mut h, p.lat, p.lon);
    h.open_map();
    // OK opens the station at the centre.
    h.tap(Key::Menu);
    let first = h.probe();
    assert!(
        first.detail && first.selected.1 > 0,
        "the station at the centre is selected"
    );
    // It leaves the heard list while the map is open: the next key drops the selection and its card.
    assert!(h.s.request(Op::ClearHeard));
    h.tap(Key::Right);
    let now = h.probe();
    assert_eq!(
        now.selected.1, 0,
        "a station that left the list is no longer selected"
    );
    assert!(!now.detail, "and its detail card closes");
    // With no stations left, OK does nothing.
    h.tap(Key::Menu);
    assert!(!h.probe().detail);
    // Leaving and opening the map again starts a fresh visit.
    h.tap(Key::Exit);
    assert!(matches!(h.app.screen(), Screen::Aprs(_)));
    h.tap(Key::Slot);
    let again = h.probe();
    assert_eq!((again.selected.1, again.detail), (0, false));
}

#[test]
fn arrows_pan_and_the_knob_zooms() {
    let mut h = H::new();
    h.open_map();
    let p0 = h.probe();
    assert_eq!(p0.level, -2);
    h.tap(Key::Right);
    let p1 = h.probe();
    assert!(
        p1.view.cx > p0.view.cx && p1.view.cy == p0.view.cy,
        "Right pans east"
    );
    let (px, _) = p1.view.project(p0.view.cx, p0.view.cy);
    assert!((120 - px - 40).abs() <= 1, "40 px a press: {px}");
    h.tap(Key::Up);
    let p2 = h.probe();
    assert!(
        p2.view.cy > p1.view.cy && p2.view.cx == p1.view.cx,
        "Up pans north"
    );
    h.tap(Key::Left);
    let p3 = h.probe();
    assert!(p3.view.cx < p2.view.cx);
    h.tap(Key::Down);
    let p4 = h.probe();
    assert!(p4.view.cy < p3.view.cy);
    // Repeat presses pan too.
    h.press(Key::Right, 800);
    assert!(h.probe().view.cx > p4.view.cx, "a held arrow repeats");
    // The knob: fixed levels, clamped at both ends.
    h.knob(1);
    let p = h.probe();
    assert_eq!(p.level, -1);
    assert_eq!(
        p.view.scale_q16,
        ferrite_core::tmap::view::scale_for_level(-1)
    );
    assert_eq!((p.view.cx, p.view.cy), (h.probe().view.cx, p.view.cy));
    for _ in 0..20 {
        h.knob(1);
    }
    assert_eq!(h.probe().level, ZOOM_MAX);
    for _ in 0..40 {
        h.knob(-1);
    }
    assert_eq!(h.probe().level, ZOOM_MIN);
}

#[test]
fn v_m_toggles_modes_and_hints() {
    let mut h = H::new();
    h.open_map();
    assert_eq!(h.hints()[0], ("Arrows", "Pan"));
    h.tap(Key::VfoMem);
    assert_eq!(h.probe().mode, 1);
    assert_eq!(h.probe().selected.1, 0);
    assert_eq!(
        h.hints(),
        [("Arrows", "Pick"), ("OK", "Detail"), ("V/M", "Cross")]
    );
    h.tap(Key::VfoMem);
    assert_eq!(h.probe().mode, 0);
    assert_eq!(h.hints()[0], ("Arrows", "Pan"));
}

#[test]
fn select_mode_arrows_pick_by_direction_and_wrap() {
    // North of the sample stations, so every station in view is below the centre.
    let mut h = H::new();
    with_fix(&mut h, 456_600_000, -756_972_000);
    h.open_map();
    let p = h.probe();
    let proj = projected(&h.s, &p.view);
    assert!(
        proj.iter().flatten().any(|&(_, y)| y > 160),
        "stations below the centre"
    );
    assert!(proj.iter().flatten().all(|&(_, y)| y > 160));
    let calls = calls(&h.s);
    let view0 = (p.view.cx, p.view.cy);
    h.tap(Key::VfoMem);
    // Up: none forward, so the smallest dot (the one farthest below).
    let want_up = expected_pick(&proj, 0, 0, -1).expect("a wrap candidate");
    h.tap(Key::Up);
    let p1 = h.probe();
    assert_eq!(p1.selected.0, calls[want_up]);
    assert_eq!(
        (p1.view.cx, p1.view.cy),
        view0,
        "select mode does not move the map"
    );
    // Down from the selected station: the nearest forward candidate.
    let want_down = expected_pick(&proj, want_up + 1, 0, 1).expect("a forward candidate");
    h.tap(Key::Down);
    assert_eq!(h.probe().selected.0, calls[want_down]);
    assert_eq!((h.probe().view.cx, h.probe().view.cy), view0);
    // Right/Left pick something (or keep the selection when there are no candidates).
    let cur = h.probe();
    let cur_i = calls
        .iter()
        .position(|c| *c == cur.selected.0)
        .expect("the selection is in the list");
    let want_r = expected_pick(&proj, cur_i + 1, 1, 0);
    h.tap(Key::Right);
    if let Some(i) = want_r {
        assert_eq!(h.probe().selected.0, calls[i]);
    }
    assert_eq!((h.probe().view.cx, h.probe().view.cy), view0);
    // No candidates at all: the arrows do nothing.
    let mut h = H::new();
    h.s.fix.set(None);
    assert!(h.s.request(Op::ClearHeard));
    h.open_map();
    h.tap(Key::VfoMem);
    let before = h.probe();
    h.tap(Key::Up);
    h.tap(Key::Right);
    h.tap(Key::Menu);
    let after = h.probe();
    assert_eq!(
        (after.selected, after.detail),
        (before.selected, before.detail)
    );
}

#[test]
fn crosshair_ok_picks_within_28_px_and_does_nothing_otherwise() {
    // The fix on a station: it projects to the centre (120, 160), distance 0.
    let mut h = H::new();
    let ve3kpw = (0..h.s.stations())
        .filter_map(|i| h.s.station_ram(i))
        .find(|s| s.call.as_bytes() == b"VE3KPW-9")
        .unwrap();
    let p = ve3kpw.pos.unwrap();
    with_fix(&mut h, p.lat, p.lon);
    h.open_map();
    let view = h.probe().view;
    let proj = projected(&h.s, &view);
    let calls = calls(&h.s);
    let want = proj
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.map(|(x, y)| ((x as i64 - 120).pow(2) + (y as i64 - 160).pow(2), i)))
        .filter(|&(d, _)| d <= 784)
        .min_by_key(|&(d, i)| (d, i))
        .map(|(_, i)| i)
        .expect("a station at the centre");
    h.tap(Key::Menu);
    let p = h.probe();
    assert_eq!(p.selected.0, calls[want]);
    assert!(p.detail, "OK opens the detail card");
    assert_eq!(h.hints(), [("BACK", "Map")]);
    // Already open: OK does nothing.
    h.tap(Key::Menu);
    assert_eq!((h.probe().selected, h.probe().detail), (p.selected, true));

    // No stations: OK does nothing.
    let mut h = H::new();
    assert!(h.s.request(Op::ClearHeard));
    h.open_map();
    h.tap(Key::Menu);
    let p = h.probe();
    assert_eq!((p.selected.1, p.detail), (0, false));
}

#[test]
fn back_steps_detail_map_crosshair_heard_and_slot_returns() {
    let mut h = H::new();
    let ve3kpw = (0..h.s.stations())
        .filter_map(|i| h.s.station_ram(i))
        .find(|s| s.call.as_bytes() == b"VE3KPW-9")
        .unwrap();
    let p = ve3kpw.pos.unwrap();
    with_fix(&mut h, p.lat, p.lon);
    h.open_map();
    // Crosshair OK opens the detail of the station at the centre.
    h.tap(Key::Menu);
    assert!(h.probe().detail);
    // Detail -> map (still crosshair).
    h.tap(Key::Exit);
    assert!(matches!(h.app.screen(), Screen::AprsMap(_)));
    assert!(!h.probe().detail);
    assert_eq!(h.probe().mode, 0);
    // Select mode, OK opens the detail of the selected station.
    h.tap(Key::VfoMem);
    assert_eq!(h.probe().mode, 1);
    h.tap(Key::Menu);
    assert!(h.probe().detail);
    // Detail -> select map -> crosshair map -> heard list.
    h.tap(Key::Exit);
    assert!(matches!(h.app.screen(), Screen::AprsMap(_)));
    assert_eq!((h.probe().mode, h.probe().detail), (1, false));
    h.tap(Key::Exit);
    assert!(matches!(h.app.screen(), Screen::AprsMap(_)));
    assert_eq!((h.probe().mode, h.probe().detail), (0, false));
    h.tap(Key::Exit);
    assert!(matches!(h.app.screen(), Screen::Aprs(_)));

    // A/B/C from the map returns to the heard list (in either mode and with the detail open).
    h.open_map();
    h.tap(Key::Menu);
    assert!(h.probe().detail);
    h.tap(Key::Slot);
    assert!(matches!(h.app.screen(), Screen::Aprs(_)));
    h.open_map();
    h.tap(Key::VfoMem);
    h.tap(Key::Slot);
    assert!(matches!(h.app.screen(), Screen::Aprs(_)));
}

/// A tiny valid one-tile map image covering the sample's area, for the paged draw tests.
fn sample_map_image() -> Vec<u8> {
    use ferrite_core::part::crc32;
    const TOTAL: usize = 4096 + 128;
    let mut img = vec![0xFFu8; TOTAL];
    let mut dir = vec![0u8; 128];
    dir[..10].copy_from_slice(b"t000000000");
    let bbox = (-240_000i32, 130_000i32, -220_000i32, 145_000i32);
    dir[12..16].copy_from_slice(&bbox.0.to_le_bytes());
    dir[16..20].copy_from_slice(&bbox.1.to_le_bytes());
    dir[20..24].copy_from_slice(&bbox.2.to_le_bytes());
    dir[24..28].copy_from_slice(&bbox.3.to_le_bytes());
    for k in 0..7 {
        dir[32 + k * 12..36 + k * 12].copy_from_slice(&(TOTAL as u32).to_le_bytes());
    }
    img[4096..4224].copy_from_slice(&dir);
    img[..4].copy_from_slice(b"TMAP");
    img[4..6].copy_from_slice(&2u16.to_le_bytes());
    img[6..8].copy_from_slice(&64u16.to_le_bytes());
    img[8..12].copy_from_slice(&(TOTAL as u32).to_le_bytes());
    img[12..16].copy_from_slice(&1u32.to_le_bytes());
    img[16..18].copy_from_slice(&1u16.to_le_bytes());
    img[18..20].copy_from_slice(&1u16.to_le_bytes());
    img[20..24].copy_from_slice(&4096u32.to_le_bytes());
    img[24..28].copy_from_slice(&128u32.to_le_bytes());
    let dc = crc32(0, &dir);
    img[28..32].copy_from_slice(&dc.to_le_bytes());
    img[32..36].copy_from_slice(&(TOTAL as u32).to_le_bytes());
    img[36..48].fill(0);
    img[48..58].fill(0);
    let hc = crc32(0, &img[..60]);
    img[60..64].copy_from_slice(&hc.to_le_bytes());
    img
}

#[test]
fn the_first_render_leaves_the_station_overlay_on_the_map() {
    let mut h = H::new();
    *h.s.map_img.borrow_mut() = Some(sample_map_image());
    h.open_map();
    let p = h.probe();
    assert!(p.has_image, "the sample image opens");
    let view = p.view;
    let mut marker = None;
    for i in 0..h.s.stations() {
        if let Some(st) = h.s.station_ram(i) {
            if let Some(pos) = st.pos {
                let (x, y) = view.project(to_grid(pos.lon), to_grid(pos.lat));
                if (10..230).contains(&x) && (10..270).contains(&y) && ((x - 120).abs() > 20 || (y - 160).abs() > 20) {
                    marker = Some((x, y));
                    break;
                }
            }
        }
    }
    let (mx, my) = marker.expect("a visible station marker");
    let mut fb = FrameBuffer::new();
    h.render(&mut fb);
    assert!(matches!(h.app.screen(), Screen::AprsMap(m) if m.busy), "still paged after Init");
    let land = fb.at(2, 22);
    assert_ne!(fb.at(mx, my + 20), land, "the station marker is drawn over the land fill");
}

/// The sample image plus a tiny valid rail segment, so a visit has a segment to check and mark.
fn sample_map_image_with_rail() -> Vec<u8> {
    use ferrite_core::part::crc32;
    let mut img = sample_map_image();
    let rail_off = img.len() as u32;
    let rail = [4u8, 0, 0, 2, 0]; // two points: (0, 0) then (1, 0)
    img.extend_from_slice(&rail);
    while !img.len().is_multiple_of(4) {
        img.push(0);
    }
    let total = img.len() as u32;
    let dir = 4096;
    let k = 3; // RAIL
    img[dir + 32 + k * 12..dir + 36 + k * 12].copy_from_slice(&rail_off.to_le_bytes());
    img[dir + 36 + k * 12..dir + 40 + k * 12].copy_from_slice(&(rail.len() as u32).to_le_bytes());
    let seg_crc = crc32(0, &rail);
    img[dir + 40 + k * 12..dir + 44 + k * 12].copy_from_slice(&seg_crc.to_le_bytes());
    let dc = crc32(0, &img[dir..dir + 128]);
    img[28..32].copy_from_slice(&dc.to_le_bytes());
    img[8..12].copy_from_slice(&total.to_le_bytes());
    img[32..36].copy_from_slice(&total.to_le_bytes());
    let hc = crc32(0, &img[..60]);
    img[60..64].copy_from_slice(&hc.to_le_bytes());
    img
}

#[test]
fn a_new_visit_clears_the_verified_segments() {
    let mut h = H::new();
    *h.s.map_img.borrow_mut() = Some(sample_map_image_with_rail());
    h.open_map();
    assert!(h.s.aprs_map().unwrap().verified_empty(), "enter starts with no marks");
    let mut fb = FrameBuffer::new();
    for _ in 0..200 {
        h.render(&mut fb);
        if !matches!(h.app.screen(), Screen::AprsMap(m) if m.busy) {
            break;
        }
    }
    assert!(
        !h.s.aprs_map().unwrap().verified_empty(),
        "the rail segment was checked during the visit"
    );
    h.tap(Key::Exit);
    h.tap(Key::Slot);
    assert!(
        h.s.aprs_map().unwrap().verified_empty(),
        "the new visit cleared the marks"
    );
}

#[test]
fn slot_refuses_the_map_while_it_is_being_written() {
    let mut h = H::new();
    h.open_heard();
    h.s.map_writing_on.set(true);
    h.tap(Key::Slot);
    assert!(matches!(h.app.screen(), Screen::Aprs(_)), "the map does not open");
    let t = h.app.toast.expect("a refusal toast");
    assert_eq!(t.head.as_bytes(), b"Map is being written");
    let p = h.probe();
    assert_eq!(
        (p.view.cx, p.view.cy),
        (0, 0),
        "the map session was not entered"
    );
}

struct TextPanel {
    fb: FrameBuffer,
    texts: Vec<String>,
}

impl Panel for TextPanel {
    fn window(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        self.fb.window(x0, y0, x1, y1);
    }
    fn push(&mut self, c: u16, count: u32) {
        self.fb.push(c, count);
    }
    fn push_buf(&mut self, px: &[u16]) {
        self.fb.push_buf(px);
    }
    fn text_hint(&mut self, _x0: i32, _y0: i32, _x1: i32, _y1: i32, s: &[u8]) {
        self.texts.push(String::from_utf8_lossy(s).into_owned());
    }
}

#[test]
fn the_empty_state_draws_its_lines_once() {
    let mut h = H::new();
    h.open_map();
    let mut p = TextPanel {
        fb: FrameBuffer::new(),
        texts: Vec::new(),
    };
    h.render(&mut p);
    assert!(p.texts.iter().any(|t| t == "No map data"), "{:?}", p.texts);
    assert!(
        p.texts
            .iter()
            .any(|t| t == "Write a map in Ferrite Console"),
        "{:?}",
        p.texts
    );
    assert!(!h.app.map_busy(), "nothing paged to draw");
    assert!(h.probe().empty_drawn);
    p.texts.clear();
    h.render(&mut p);
    assert!(
        p.texts.is_empty(),
        "the empty state is already on screen: {:?}",
        p.texts
    );
}

#[test]
fn hash_recentres_on_this_radio() {
    let mut h = H::new();
    h.open_map();
    let home = h.probe();
    h.tap(Key::Right);
    h.tap(Key::Right);
    assert_ne!((h.probe().view.cx, h.probe().view.cy), (home.view.cx, home.view.cy));
    h.tap(Key::Hash);
    let back = h.probe();
    assert_eq!((back.view.cx, back.view.cy), (home.view.cx, home.view.cy));
    assert_eq!(back.level, home.level);
}

#[test]
fn a_centre_outside_every_tile_fits_the_tiles_alone() {
    let mut h = H::new();
    let mut img = sample_map_image();
    // A tile over the sample Guangzhou longitudes, far from the Ottawa fix.
    let bbox = (337_500i32, 69_000i32, 342_000i32, 72_000i32);
    img[4096 + 12..4096 + 16].copy_from_slice(&bbox.0.to_le_bytes());
    img[4096 + 16..4096 + 20].copy_from_slice(&bbox.1.to_le_bytes());
    img[4096 + 20..4096 + 24].copy_from_slice(&bbox.2.to_le_bytes());
    img[4096 + 24..4096 + 28].copy_from_slice(&bbox.3.to_le_bytes());
    let dc = ferrite_core::part::crc32(0, &img[4096..4224]);
    img[28..32].copy_from_slice(&dc.to_le_bytes());
    let hc = ferrite_core::part::crc32(0, &img[..60]);
    img[60..64].copy_from_slice(&hc.to_le_bytes());
    *h.s.map_img.borrow_mut() = Some(img);
    h.open_map();
    let p = h.probe();
    assert!(p.has_image);
    assert!(p.fit, "an off-tile centre opens the tile overview");
    let mid = ((bbox.0 + bbox.2) / 2, (bbox.1 + bbox.3) / 2);
    assert!(
        (p.view.cx - mid.0).abs() < 50,
        "overview is centred on the tiles, not on Ottawa: {}",
        p.view.cx
    );
}

#[test]
fn the_knob_at_the_zoom_limits_does_not_reload() {
    let mut h = H::new();
    *h.s.map_img.borrow_mut() = Some(sample_map_image());
    h.open_map();
    let mut fb = FrameBuffer::new();
    let mut render_done = |h: &mut H| {
        for _ in 0..200 {
            h.render(&mut fb);
            if !matches!(h.app.screen(), Screen::AprsMap(m) if m.busy) {
                break;
            }
        }
    };
    render_done(&mut h);
    assert!(h.probe().job_live, "the first draw finished");
    // Zoom down to ZOOM_MIN, letting each redraw finish.
    while h.probe().level > ZOOM_MIN {
        h.knob(-1);
        render_done(&mut h);
    }
    assert!(h.probe().job_live);
    // At the limit another step the same way changes nothing and does not restart the job.
    h.knob(-1);
    let p = h.probe();
    assert_eq!(p.level, ZOOM_MIN);
    assert!(p.job_live, "no redraw at the minimum");
    assert!(!matches!(h.app.screen(), Screen::AprsMap(m) if m.busy));
    // A real step back up restarts the draw.
    h.knob(1);
    let p = h.probe();
    assert_eq!(p.level, ZOOM_MIN + 1);
    assert!(!p.job_live, "a real zoom step restarts the job");
    assert!(matches!(h.app.screen(), Screen::AprsMap(m) if m.busy));
    render_done(&mut h);
    assert!(h.probe().job_live);
    // The same at ZOOM_MAX.
    while h.probe().level < ZOOM_MAX {
        h.knob(1);
        render_done(&mut h);
    }
    assert!(h.probe().job_live);
    h.knob(1);
    let p = h.probe();
    assert_eq!(p.level, ZOOM_MAX);
    assert!(p.job_live, "no redraw at the maximum");
    h.knob(-1);
    let p = h.probe();
    assert_eq!(p.level, ZOOM_MAX - 1);
    assert!(!p.job_live, "a real step down restarts the job");
}

#[test]
fn slot_on_a_station_opens_the_map_on_that_station() {
    let mut h = H::new();
    h.open_heard();
    h.tap(Key::Menu);
    assert!(matches!(h.app.screen(), Screen::Aprs(a) if a.station));
    let st = h.s.station_ram(0).expect("a station");
    h.tap(Key::Slot);
    if st.pos.is_some() {
        assert!(matches!(h.app.screen(), Screen::AprsMap(_)));
        let p = h.probe();
        assert_eq!(p.selected.1, st.call.as_bytes().len().min(9) as u8);
        let pos = st.pos.unwrap();
        assert_eq!(
            (p.view.cx, p.view.cy),
            (to_grid(pos.lon), to_grid(pos.lat))
        );
    }
}
