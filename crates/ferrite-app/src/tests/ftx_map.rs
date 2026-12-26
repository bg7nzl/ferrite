//! The FT8 map views (FT8MAP-1 to FT8MAP-20): the ring, the projections, the views and their pixels.

use crate::chan::ChannelStore;
use crate::data::{Data, Op};
use crate::ftx;
use crate::ftx_recent::{self, RecentFields};
use crate::screens::ftx_map::{self, MAP_Y};
use crate::screens::lists::grid_pos;
use crate::screens::nav::Dest;
use crate::screens::Screen;
use crate::sample::Sample;
use crate::App;
use ferrite_core::ftx_qso::{FtxProp, FtxQso, StrBuf};
use ferrite_core::keys::Key;
use ferrite_core::msg::{Device, LiveAll};
use ferrite_ui::fb::FrameBuffer;
use ferrite_ui::gfx::{blend, BG};
use ferrite_ui::theme;

fn g(s: &str) -> [u8; 4] {
    let b = s.as_bytes();
    [b[0], b[1], b[2], b[3]]
}

fn field_grid(field: u16) -> [u8; 4] {
    [b'A' + (field / 18) as u8, b'A' + (field % 18) as u8, b'0', b'0']
}

fn sample_app() -> (App, Sample, LiveAll, u32) {
    theme::set(theme::DARK);
    let mut app = App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"FN25\0\0");
    app.open(Dest::Ftx);
    app.sat_clock(Some(1_700_000_000), false, None);
    let s = Sample::new();
    let live = LiveAll::default();
    let mut t = 1_000;
    app.tick(t, &live, &s);
    t += 50;
    app.tick(t, &live, &s);
    (app, s, live, t)
}

fn tap(app: &mut App, s: &Sample, live: &LiveAll, t: &mut u32, key: Key) {
    app.key_down(key, *t, s);
    *t += 100;
    app.tick(*t, live, s);
    app.key_up(key, *t, s);
    *t += 50;
    app.tick(*t, live, s);
}

fn inject(app: &mut App, s: &Sample, live: &LiveAll, t: &mut u32, text: &str) {
    let payload = crate::ftx::pack_ftx(text).expect("encode");
    let slot = (app.utc_ms_now().unwrap_or(0) / 15_000) as u32;
    app.ftx_heard(s, &payload, 14_820, -5, 6, 0, slot);
    *t += 50;
    app.tick(*t, live, s);
}

fn view(app: &App) -> u8 {
    match app.screen() {
        Screen::Ftx(s) => s.view,
        other => panic!("not FT8: {other:?}"),
    }
}

fn render(app: &mut App, s: &Sample, live: &LiveAll) -> FrameBuffer {
    let mut fb = FrameBuffer::new();
    let dev = Device { clock_min: Some(14 * 60 + 32), ..Default::default() };
    app.render(&mut fb, live, &dev, s);
    fb
}

fn qso(peer_grid: [u8; 4], freq: u32) -> FtxQso {
    FtxQso {
        start_time: 1_700_000_000,
        end_time: 1_700_000_060,
        my_call: StrBuf::from_bytes(b"BG7NZL"),
        peer_call: StrBuf::from_bytes(b"K1ABC"),
        stage: 6,
        complete: true,
        rst_sent: -5,
        rst_rcvd: -5,
        my_grid: *b"FN25",
        peer_grid,
        tx_freq_hz: freq * 10 + 1_500,
        tx_offset_hz: 1_500,
        rx_carrier_hz: freq * 10,
        rx_offset_hz: 1_500,
        proto: ferrite_core::msg::FtxProto::Ft8,
        prop: FtxProp::Terrestrial,
        submode: 0,
    }
}


fn entry_centroid_merc(e: u16) -> (i32, i32) {
    let (v, _) = ftx_recent::triangle_vertices(ftx_recent::field_of(e), ftx_recent::triangle_of(e));
    let lat = (v[0].0 + v[1].0 + v[2].0) / 3.0;
    let lon = (v[0].1 + v[1].1 + v[2].1) / 3.0;
    ftx_map::merc_xy((lat * 1e7) as i32, (lon * 1e7) as i32)
}

fn entry_edge_merc(e: u16) -> (i32, i32) {
    let (v, _) = ftx_recent::triangle_vertices(ftx_recent::field_of(e), ftx_recent::triangle_of(e));
    let lat = (v[0].0 + v[1].0) / 2.0;
    let lon = (v[0].1 + v[1].1) / 2.0;
    ftx_map::merc_xy((lat * 1e7) as i32, (lon * 1e7) as i32)
}


fn gc_centroid(e: u16, own: (f32, f32)) -> (i32, i32) {
    let (v, _) = ftx_recent::triangle_vertices(ftx_recent::field_of(e), ftx_recent::triangle_of(e));
    let mut x = 0.0;
    let mut y = 0.0;
    for (lat, lon) in v {
        let p = ftx_map::project_gc(lat, lon, own.0, own.1).unwrap();
        x += p.0;
        y += p.1;
    }
    ((x / 3.0) as i32, (y / 3.0) as i32)
}

fn near(fb: &FrameBuffer, x: i32, y: i32, color: u16) -> bool {
    (-1..=1).any(|dy| (-1..=1).any(|dx| fb.at(x + dx, MAP_Y + y + dy) == color))
}

#[test]
fn map_data_shape_checks_and_points() {
    use crate::screens::ftx_map_data::{LAND, LAND_CRC, MERC, MERC_CRC, MERC_Y, MERC_Y_CRC};
    assert_eq!(LAND.len(), 720 * 360 / 8);
    assert_eq!(MERC.len(), 240 * 235 / 8);
    assert_eq!(MERC_Y.len(), 361);
    assert_eq!(ferrite_core::part::crc32(0, &LAND), LAND_CRC);
    assert_eq!(ferrite_core::part::crc32(0, &MERC), MERC_CRC);
    assert_eq!(ferrite_core::part::crc32(0, &MERC_Y), MERC_Y_CRC);
    // The generator's fixed output (FT8MAP-5, FT8MAP-7): regenerated data that moved fails here.
    assert_eq!((LAND_CRC, MERC_CRC, MERC_Y_CRC), (0x7B31_6F9E, 0x7C48_6BC0, 0xA1B4_9EA7));
    let land = |lat: f32, lon: f32| {
        let u = (((lon + 180.0) / 360.0 * 720.0) as usize).min(719);
        let v = (((90.0 - lat) / 180.0 * 360.0) as usize).min(359);
        LAND[v * 90 + u / 8] & (0x80 >> (u % 8)) != 0
    };
    assert!(land(51.5, -0.1), "London is land");
    assert!(land(0.0, 20.0), "the Congo basin is land");
    assert!(!land(0.0, -150.0), "the mid-Pacific is sea");
    assert!(!land(0.0, -30.0), "the Atlantic is sea");
}

#[test]
fn every_map_hint_bar_fits() {
    let (app, _, _, _) = sample_app();
    let mut fb = FrameBuffer::new();
    for view in 0..3u8 {
        let mut s = crate::screens::ftx::Ftx::new(crate::ftx::FtxOp::Ft8);
        s.view = view;
        let h = crate::screens::View::hints(s, &app);
        let items = h.as_slice();
        let total = ferrite_ui::widgets::hint_width(&mut fb, items);
        assert!(items.len() <= ferrite_ui::widgets::HINT_MAX && total <= 224, "view {view}: {items:?} is {total} px");
    }
}

#[test]
fn waterfall_is_only_for_the_list() {
    let mut s = crate::screens::ftx::Ftx::new(crate::ftx::FtxOp::Ft8);
    assert!(s.shows_waterfall());
    s.view = 1;
    assert!(!s.shows_waterfall(), "FT8MAP-10: a map view has no hardware waterfall");
    s.view = 2;
    assert!(!s.shows_waterfall());
    s.view = 0;
    s.opt = 1;
    assert!(!s.shows_waterfall(), "the settings page has none either");
}

#[test]
fn mercator_xy_known() {
    assert_eq!(ftx_map::merc_xy(0, 0), (120, 117));
    assert_eq!(ftx_map::merc_xy(0, -1_800_000_000).0, 0);
    assert_eq!(ftx_map::merc_xy(0, 1_800_000_000).0, 239);
    assert_eq!(ftx_map::merc_xy(840_000_000, 0).1, 0);
    assert_eq!(ftx_map::merc_xy(-840_000_000, 0).1, 234);
    assert_eq!(ftx_map::merc_xy(895_000_000, 0).1, 0, "a polar square is clamped, not wrapped");
    assert_eq!(ftx_map::merc_xy(-895_000_000, 0).1, 234);
}

#[test]
fn great_circle_project_known() {
    let (x, y) = ftx_map::project_gc(0.0, 90.0, 0.0, 0.0).unwrap();
    assert!((x - 177.0).abs() < 0.02 && (y - 117.0).abs() < 0.02, "90 degrees east is half the radius right: {x},{y}");
    let (x, y) = ftx_map::project_gc(90.0, 0.0, 0.0, 0.0).unwrap();
    assert!((x - 120.0).abs() < 0.02 && (y - 60.0).abs() < 0.02, "the pole is half the radius up: {x},{y}");
    let (x, y) = ftx_map::project_gc(0.0, 180.0, 0.0, 0.0).unwrap();
    let r = ((x - 120.0) * (x - 120.0) + (y - 117.0) * (y - 117.0)).sqrt();
    assert!((r - 114.0).abs() < 0.1, "the antipode is on the rim: {r}");
    let (x, y) = ftx_map::project_gc(0.0, 0.0, 0.0, 0.0).unwrap();
    assert!((x - 120.0).abs() < 0.02 && (y - 117.0).abs() < 0.02, "the radio is the centre");
}

#[test]
fn ring_entry_layout_and_band_filter() {
    let r = RecentFields::new();
    r.note(g("OL63"), 0);
    assert_eq!(r.len(), 0, "an unknown frequency does not enter the ring");
    r.note(g("OL63"), 20);
    assert_eq!(r.len(), 1);
    let e = r.at(0).unwrap();
    assert_eq!((ftx_recent::field_of(e), ftx_recent::band_of(e), ftx_recent::triangle_of(e)), ((b'O' - b'A') as u16 * 18 + (b'L' - b'A') as u16, 5, 4));
    assert_eq!(e, ftx_recent::entry_of(ftx_recent::field_of(e), 5, 4));
    for &b in &ftx_recent::BAND_IDS {
        assert!(ftx_recent::band_code(b).is_some(), "{b}");
    }
    for b in ftx::bands_of(ftx::FtxOp::Ft8).iter().chain(ftx::bands_of(ftx::FtxOp::Ft4)).chain(ftx::bands_of(ftx::FtxOp::Sat)) {
        let id = ferrite_core::ftx_qso::band_id(b.freq());
        assert!(ftx_recent::band_code(id).is_some(), "{}: band_id {id} has no ring code", b.label());
    }
}

#[test]
fn ring_dedupes_trailing_same_band() {
    let r = RecentFields::new();
    r.note(g("AA00"), 20);
    r.note(g("AA00"), 20);
    r.note(g("AA44"), 20);
    assert_eq!(r.len(), 1, "the same field in the newest same-band run is one record");
    assert_eq!(ftx_recent::triangle_of(r.at(0).unwrap()), 0, "the first triangle is kept");
}

#[test]
fn ring_ignores_fields_beyond_last_band_run() {
    let r = RecentFields::new();
    r.note(g("AA00"), 20);
    r.note(g("AA00"), 40);
    assert_eq!(r.len(), 2, "another band is a new record");
    r.note(g("AA00"), 40);
    assert_eq!(r.len(), 2, "the newest same-band run is still deduped");
    r.note(g("BB00"), 20);
    assert_eq!(r.len(), 3, "a new band run starts");
}

#[test]
fn map_uses_the_ring_not_the_list() {
    let (_, s, _, _) = sample_app();
    for f in 0..32u16 {
        s.ftx_recent().unwrap().note(field_grid(f), 20);
    }
    assert_eq!(s.ftx_recent().unwrap().len(), 32);
    assert!(s.ftx().unwrap().len() <= 16, "the map's ring does not depend on the 16-row list");
}

#[test]
fn caption_counts_unique_fields_and_qsos() {
    let (_, s, _, _) = sample_app();
    let r = s.ftx_recent().unwrap();
    r.note(g("AA00"), 20);
    r.note(g("AA44"), 20); // same field: the trailing run keeps one
    r.note(g("AA00"), 40); // the same field + triangle on another band is still one for the caption
    r.note(g("AB00"), 20);
    assert_eq!(ftx_map::field_count(Some(r), ftx_recent::band_code(20)), 2);
    assert!(s.request(Op::AppendFtxQso(qso(*b"FN31", 1_407_400))));
    assert!(s.request(Op::AppendFtxQso(qso(*b"FN31", 1_407_400))));
    assert!(s.request(Op::AppendFtxQso(qso(*b"FM18", 1_407_400))));
    let mut grids = [0u32; 64];
    let n = ftx_map::qso_grids(&s, 20, &mut grids);
    assert_eq!(n, 2, "the same 4-character grid is one QSO dot and one count");
    let gen = s.ftx_qso_clear_gen();
    assert!(s.request(Op::ClearFtxQsos));
    assert_ne!(s.ftx_qso_clear_gen(), gen, "a cleared log moves the map's clear counter");
    assert_eq!(ftx_map::qso_grids(&s, 20, &mut grids), 0);
}

#[test]
fn qso_changed_bumps_the_map_only_when_asked() {
    let (_, s, _, _) = sample_app();
    let m = s.map_marks().unwrap();
    let v = m.qso_version();
    m.qso_changed();
    assert_eq!(m.qso_version(), v.wrapping_add(1));
    m.invalidate();
}

#[test]
fn ring_evicts_oldest() {
    let r = RecentFields::new();
    for f in 0..33u16 {
        r.note(field_grid(f), 20);
    }
    assert_eq!(r.len(), 32);
    assert_eq!(ftx_recent::field_of(r.at(0).unwrap()), 1, "the oldest field went");
    assert_eq!(ftx_recent::field_of(r.at(31).unwrap()), 32);
}

#[test]
fn abc_cycles_three_views() {
    let (mut app, s, live, mut t) = sample_app();
    assert_eq!(view(&app), 0);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    assert_eq!(view(&app), 1);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    assert_eq!(view(&app), 2);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    assert_eq!(view(&app), 0);
    app.key_down(Key::Menu, t, &s);
    t += 800;
    app.tick(t, &live, &s);
    app.key_up(Key::Menu, t, &s);
    assert!(matches!(app.screen(), Screen::Ftx(v) if v.opt == 1));
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    assert_eq!(view(&app), 0, "ABC does nothing in the settings page");
}

#[test]
fn heard_grid_notes_the_ring() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC FN31");
    let r = s.ftx_recent().unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(s.data().ftx().unwrap().len(), 2, "the title and the line");
    inject(&mut app, &s, &live, &mut t, "BG7NZL K1ABC FN31");
    assert_eq!(r.len(), 1, "the same field in the band run is not duplicated");
    inject(&mut app, &s, &live, &mut t, "BG7NZL K1ABC R FN31");
    assert_eq!(r.len(), 1, "an RGrid is accepted (and deduped here)");
    inject(&mut app, &s, &live, &mut t, "BG7NZL K1ABC RR73");
    assert_eq!(r.len(), 1, "RR73 has no grid");
    inject(&mut app, &s, &live, &mut t, "CQ BG7NZL FN25");
    assert_eq!(r.len(), 1, "our own callsign is skipped");
}

#[test]
fn ring_survives_ftx_reopen_and_zero_clears_it() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC FN31");
    assert_eq!(s.ftx_recent().unwrap().len(), 1);
    tap(&mut app, &s, &live, &mut t, Key::Exit);
    assert_eq!(app.screen(), Screen::Home);
    app.open(Dest::Ftx);
    assert_eq!(s.ftx_recent().unwrap().len(), 1, "leaving FT8 keeps the map's ring");
    tap(&mut app, &s, &live, &mut t, Key::Digit(0));
    assert_eq!(s.ftx_recent().unwrap().len(), 0, "0 clears the ring");
}

#[test]
fn map_draws_inside_the_strap_and_covers_48_300() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC FN31");
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let fb = render(&mut app, &s, &live);
    let map_ink = (48..283).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != BG).count();
    assert!(map_ink > 40_000, "the map fills the strap, ink {map_ink}");
    assert!((48..80).any(|y| (0..240).any(|x| fb.at(x, y) != 0)), "no waterfall row is left in the map view");
    let caption = (283..300).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != BG).count();
    assert!(caption > 20, "the caption drew, ink {caption}");
    let (sea, land, _, _, _) = ftx_map::colors();
    let outside = (300..320)
        .flat_map(|y| (0..240).map(move |x| (x, y)))
        .filter(|&(x, y)| matches!(fb.at(x, y), c if c == sea || c == land))
        .count();
    // Text anti-aliasing can land on the same RGB565 value as a palette level, so exact-colour matching
    // counts a few hint pixels; a leaking map would paint thousands.
    assert!(outside < 64, "the map leaked into the hint bar: {outside} pixels");
}

#[test]
fn great_circle_draws_the_disc() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC FN31");
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    assert_eq!(view(&app), 2);
    let fb = render(&mut app, &s, &live);
    let ink = (48..283).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != BG).count();
    assert!(ink > 30_000, "the disc fills the strap, ink {ink}");
    let (sea, _, _, _, me) = ftx_map::colors();
    // The corners are outside the disc: sea, as the whole strap is clipped to 48..283.
    assert_eq!(fb.at(0, 49), sea);
    assert_eq!(fb.at(239, 282), sea);
    // A patch erases whole field boxes; the own marker at the centre is drawn again on top.
    s.ftx_recent().unwrap().clear();
    s.ftx_recent().unwrap().note(g("JN58"), 20);
    let fb = render(&mut app, &s, &live);
    assert_eq!(fb.at(120, MAP_Y + 117), me, "the own marker survives a patch");
}

#[test]
fn map_redraws_after_returning_through_the_list() {
    let (mut app, s, live, mut t) = sample_app();
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let _ = render(&mut app, &s, &live);
    tap(&mut app, &s, &live, &mut t, Key::Menu); // OK on a map goes back to the list
    assert_eq!(view(&app), 0);
    let _ = render(&mut app, &s, &live);
    tap(&mut app, &s, &live, &mut t, Key::Slot); // and ABC brings the map back whole
    let fb = render(&mut app, &s, &live);
    let ink = (48..283).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != BG).count();
    assert!(ink > 40_000, "the map is whole again, ink {ink}");
}

#[test]
fn great_circle_land_matches_the_inverse_sample() {
    let (mut app, s, live, mut t) = sample_app();
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    assert_eq!(view(&app), 2);
    let fb = render(&mut app, &s, &live);
    let own = grid_pos(&g("FN25")).unwrap();
    let (own_lat, own_lon) = (own.lat as f32 / 1e7, own.lon as f32 / 1e7);
    let (sea, land, _, _, _) = ftx_map::colors();
    let mut miss = 0usize;
    for y in 0..235i32 {
        for x in 0..240i32 {
            if (x - 120).abs() <= 4 && (y - 117).abs() <= 4 {
                continue;
            }
            let want = match ftx_map::gc_sample_land(x, y, own_lat, own_lon) {
                Some(true) => land,
                _ => sea,
            };
            if fb.at(x, MAP_Y + y) != want {
                miss += 1;
            }
        }
    }
    assert_eq!(miss, 0, "great-circle land differs from the inverse sample at {miss} pixels");
}

#[test]
fn great_circle_north_is_north() {
    let (mut app, s, live, mut t) = sample_app();
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let fb = render(&mut app, &s, &live);
    // Straight north of Ottawa (45.5 N, 75 W) at 60 N is northern Quebec: land. A vertically mirrored inverse
    // would sample the south Atlantic there.
    let p = ftx_map::project_gc(60.0, -75.0, 45.5, -75.0).unwrap();
    let (_, land, _, _, _) = ftx_map::colors();
    assert!((p.0 - 120.0).abs() < 0.5, "due north stays on the centre column: {p:?}");
    assert_eq!(fb.at(p.0 as i32, MAP_Y + p.1 as i32), land, "the great-circle base map is north up");
}


#[test]
fn current_band_is_solid_others_are_outlines() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC JN58");
    app.knob(-3, t, &s); // 20 m -> 40 m
    t += 50;
    app.tick(t, &live, &s);
    inject(&mut app, &s, &live, &mut t, "CQ VE3XYZ PM95");
    app.knob(3, t, &s); // back to 20 m
    t += 50;
    app.tick(t, &live, &s);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let fb = render(&mut app, &s, &live);
    let (_, _, heard, _, _) = ftx_map::colors();
    let r = s.ftx_recent().unwrap();
    assert_eq!(r.len(), 2);
    let (x, y) = entry_centroid_merc(r.at(0).unwrap());
    assert_eq!(fb.at(x, MAP_Y + y), heard, "the current band's field is solid");
    let (x, y) = entry_centroid_merc(r.at(1).unwrap());
    assert_ne!(fb.at(x, MAP_Y + y), heard, "the other band's field is not filled");
    let (x, y) = entry_edge_merc(r.at(1).unwrap());
    assert!(near(&fb, x, y, heard), "the other band's field has a heard-coloured outline");
}

#[test]
fn gc_patch_keeps_the_older_fields() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC JN58");
    inject(&mut app, &s, &live, &mut t, "CQ W1AW PM95");
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let _ = render(&mut app, &s, &live);
    let r = s.ftx_recent().unwrap();
    let first = r.at(0).unwrap();
    let second = r.at(1).unwrap();
    r.note(g("EN93"), 20);
    let fb = render(&mut app, &s, &live);
    let (_, _, heard, _, _) = ftx_map::colors();
    let own = (45.5f32, -75.0f32);
    for e in [first, second] {
        let (x, y) = gc_centroid(e, own);
        assert_eq!(fb.at(x, MAP_Y + y), heard, "an old great-circle field survived the patch");
    }
}


#[test]
fn merc_patch_keeps_the_older_fields() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC JN58");
    inject(&mut app, &s, &live, &mut t, "CQ W1AW PM95");
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let _ = render(&mut app, &s, &live);
    let r = s.ftx_recent().unwrap();
    let first = r.at(0).unwrap();
    let second = r.at(1).unwrap();
    r.note(g("EN93"), 20);
    let fb = render(&mut app, &s, &live);
    let (_, _, heard, _, _) = ftx_map::colors();
    for e in [first, second] {
        let (x, y) = entry_centroid_merc(e);
        assert_eq!(fb.at(x, MAP_Y + y), heard, "an old Mercator field survived the patch");
    }
}

#[test]
fn qso_red_dots_follow_the_current_band() {
    let (mut app, s, live, mut t) = sample_app();
    assert!(s.request(Op::AppendFtxQso(qso(*b"FN31", 1_407_400))));
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let fb = render(&mut app, &s, &live);
    let (_, _, _, qso, _) = ftx_map::colors();
    let p = grid_pos(b"FN31").unwrap();
    let (x, y) = ftx_map::merc_xy(p.lat, p.lon);
    assert_eq!(fb.at(x, MAP_Y + y), qso, "the 20 m QSO's dot is on the map");
    app.knob(-3, t, &s); // 20 m -> 40 m
    t += 50;
    app.tick(t, &live, &s);
    let fb = render(&mut app, &s, &live);
    assert_ne!(fb.at(x, MAP_Y + y), qso, "the old band's dot is gone");
    let p40 = grid_pos(b"FN31").unwrap();
    let (x40, y40) = ftx_map::merc_xy(p40.lat, p40.lon);
    assert_ne!(fb.at(x40, MAP_Y + y40), qso, "a 20 m record does not draw as 40 m");
}

#[test]
fn zero_keeps_qso_dots() {
    let (mut app, s, live, mut t) = sample_app();
    assert!(s.request(Op::AppendFtxQso(qso(*b"FN31", 1_407_400))));
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC FN31");
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let _ = render(&mut app, &s, &live);
    tap(&mut app, &s, &live, &mut t, Key::Digit(0));
    let fb = render(&mut app, &s, &live);
    let (_, _, _, qso, _) = ftx_map::colors();
    let p = grid_pos(b"FN31").unwrap();
    let (x, y) = ftx_map::merc_xy(p.lat, p.lon);
    assert_eq!(fb.at(x, MAP_Y + y), qso, "QSO dots come from the log, not the ring");
}

#[test]
fn stale_triangles_are_erased() {
    let (mut app, s, live, mut t) = sample_app();
    inject(&mut app, &s, &live, &mut t, "CQ K1ABC JN58");
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let _ = render(&mut app, &s, &live);
    let e = s.ftx_recent().unwrap().at(0).unwrap();
    let (x, y) = entry_centroid_merc(e);
    let before = render(&mut app, &s, &live).at(x, MAP_Y + y);
    let (sea, land, _, _, _) = ftx_map::colors();
    assert_ne!(before, sea);
    assert_ne!(before, land);
    // A new field; the old triangle's area must return to the base map.
    s.ftx_recent().unwrap().clear();
    s.ftx_recent().unwrap().note(g("PM95"), 20);
    let after = render(&mut app, &s, &live).at(x, MAP_Y + y);
    assert_ne!(before, after, "the old triangle left no yellow behind");
}

#[test]
fn night_red_sea_and_land_stay_apart() {
    theme::set(theme::NIGHT_RED);
    let (sea, land, heard, _, _) = ftx_map::colors();
    let level = |c: u16| (c >> 11) as i32;
    assert!(level(sea) < level(land), "night red: sea {sea:04x}, land {land:04x}");
    let cur = blend(land, heard, 7);
    let oth = blend(land, heard, 3);
    assert_ne!(cur, oth, "7/15 and 3/15 read differently");
    assert_eq!(ftx_map::heard_alpha(true), 7);
    assert_eq!(ftx_map::heard_alpha(false), 3);
    theme::set(theme::DARK);
}

#[test]
fn every_theme_has_its_own_map_colours() {
    let level = |c: u16| (c >> 11) as i32;
    let mut seen = std::vec::Vec::new();
    for t in [theme::DARK, theme::DAYLIGHT, theme::NIGHT_RED, theme::CYBERPUNK, theme::COLOR] {
        theme::set(t);
        let colours = ftx_map::colors();
        let (sea, land, _, _, _) = colours;
        assert_ne!(sea, land, "theme {t}: sea and land must differ");
        if t == theme::NIGHT_RED {
            assert!((level(sea) - level(land)).abs() >= 4, "theme {t}: sea/land too close");
        }
        seen.push(colours);
    }
    theme::set(theme::DARK);
    assert!(seen.windows(2).all(|w| w[0] != w[1]), "a theme that keeps another's map colours");
}

#[test]
fn map_empty_states() {
    let (mut app, s, live, mut t) = sample_app();
    app.sat_clock(None, false, None);
    app.set.ftx_grid = crate::settings::Text::EMPTY;
    app.set.fixed_on = false;
    s.fix.set(None);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    let fb = render(&mut app, &s, &live);
    let (sea, land, _, _, _) = ftx_map::colors();
    let mapish = (48..283)
        .flat_map(|y| (0..240).map(move |x| (x, y)))
        .filter(|&(x, y)| matches!(fb.at(x, y), c if c == sea || c == land))
        .count();
    assert!(mapish < 64, "no clock: the strap has no map ({mapish} stray pixels)");
    app.sat_clock(Some(1_700_000_000), false, None);
    t += 50;
    app.tick(t, &live, &s);
    tap(&mut app, &s, &live, &mut t, Key::Slot);
    assert_eq!(view(&app), 2);
    let fb = render(&mut app, &s, &live);
    let (sea, land, _, _, _) = ftx_map::colors();
    let mapish = (48..283)
        .flat_map(|y| (0..240).map(move |x| (x, y)))
        .filter(|&(x, y)| matches!(fb.at(x, y), c if c == sea || c == land))
        .count();
    assert!(mapish < 64, "no own grid: the great circle has no base map ({mapish} stray pixels)");
}
