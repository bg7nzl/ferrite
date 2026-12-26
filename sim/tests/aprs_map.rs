//! The APRS map in the simulator: a small TMAP image written into the `MAP` region, opened from the heard list,
//! stepped page by page, and read back from the screen's pixels; and the empty state with no image.

mod common;

use common::Radio;
use ferrite_app::sample::HERE;
use ferrite_core::keys::Key;
use ferrite_core::layout::MAP;
use ferrite_core::part::crc32;
use ferrite_core::tmap::image::{DIR_OFF, SEGMENTS, VERSION};
use ferrite_core::tmap::view::to_grid;
use ferrite_sim::simcore::rgb565_to_rgb;
use ferrite_store::Nor;
use ferrite_ui::gfx::rgb565;
use ferrite_ui::theme;

fn put(s: &mut Vec<u8>, v: i32) {
    let mut u = ((v << 1) ^ (v >> 31)) as u32;
    loop {
        let b = (u & 0x7F) as u8;
        u >>= 7;
        if u == 0 {
            s.push(b);
            return;
        }
        s.push(b | 0x80);
    }
}

const BLOCK: i32 = 375;

fn roads_head(rn: &str) -> (Vec<u8>, u32) {
    let mut s = vec![3u8];
    put(&mut s, 1);
    put(&mut s, rn.len() as i32);
    let rn_off = s.len() as u32;
    s.extend_from_slice(rn.as_bytes());
    (s, rn_off)
}

fn road_record(a: (i32, i32), b: (i32, i32)) -> Vec<u8> {
    let mut s = Vec::new();
    put(&mut s, 2);
    s.push(0);
    put(&mut s, 0);
    let (mut px, mut py) = (0, 0);
    for (x, y) in [a, b] {
        put(&mut s, x - px);
        put(&mut s, y - py);
        (px, py) = (x, y);
    }
    s
}

/// One layer: `table` (the roads' RN string table, or empty for polygons) then blocks holding one record.
fn one_record_blocks(
    table: &[u8],
    bbox: (i32, i32, i32, i32),
    rec: &[u8],
    rec_bbox: (i32, i32, i32, i32),
    key: u32,
) -> (Vec<u8>, u32) {
    let (x0, y0, x1, y1) = bbox;
    let nbx = (((x1 - x0) as i64 + BLOCK as i64 - 1) / BLOCK as i64).max(1) as usize;
    let nby = (((y1 - y0) as i64 + BLOCK as i64 - 1) / BLOCK as i64).max(1) as usize;
    let nblocks = nbx * nby;
    let cx = (rec_bbox.0 as i64 + rec_bbox.2 as i64).div_euclid(2);
    let cy = (rec_bbox.1 as i64 + rec_bbox.3 as i64).div_euclid(2);
    let bx = ((cx - x0 as i64).div_euclid(BLOCK as i64)).clamp(0, nbx as i64 - 1) as usize;
    let by = ((cy - y0 as i64).div_euclid(BLOCK as i64)).clamp(0, nby as i64 - 1) as usize;
    let target = by * nbx + bx;
    let rx0 = x0 + bx as i32 * BLOCK;
    let rx1 = (x0 + (bx as i32 + 1) * BLOCK).min(x1);
    let ry0 = y0 + by as i32 * BLOCK;
    let ry1 = (y0 + (by as i32 + 1) * BLOCK).min(y1);
    let reach = (rx0 - rec_bbox.0)
        .max(rec_bbox.2 - rx1)
        .max(ry0 - rec_bbox.1)
        .max(rec_bbox.3 - ry1)
        .max(0)
        .clamp(0, 0xFFFF) as u16;
    let table_off = nblocks * 12 + 8;
    let base = table_off + table.len();
    let mut entries = Vec::new();
    let mut at = base;
    for idx in 0..nblocks {
        if idx == target {
            entries.extend_from_slice(&(at as u32).to_le_bytes());
            entries.extend_from_slice(&1u16.to_le_bytes());
            entries.extend_from_slice(&reach.to_le_bytes());
            entries.extend_from_slice(&key.to_le_bytes());
            at += rec.len();
        } else {
            entries.extend_from_slice(&(at as u32).to_le_bytes());
            entries.extend_from_slice(&0u16.to_le_bytes());
            entries.extend_from_slice(&0u16.to_le_bytes());
            entries.extend_from_slice(&0u32.to_le_bytes());
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(&(nbx as u16).to_le_bytes());
    out.extend_from_slice(&(nby as u16).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&entries);
    out.extend_from_slice(table);
    out.extend_from_slice(rec);
    (out, table_off as u32)
}

/// One polygon record: the ring count, then each ring's point count and its points.
fn poly_record(ring: &[(i32, i32)]) -> Vec<u8> {
    let mut s = Vec::new();
    put(&mut s, 1); // one ring
    put(&mut s, ring.len() as i32);
    let (mut px, mut py) = (0, 0);
    for &(x, y) in ring {
        put(&mut s, x - px);
        put(&mut s, y - py);
        (px, py) = (x, y);
    }
    s
}

fn poly_area(ring: &[(i32, i32)]) -> u32 {
    let mut a = 0i64;
    for i in 0..ring.len() {
        let (x1, y1) = ring[i];
        let (x2, y2) = ring[(i + 1) % ring.len()];
        a += x1 as i64 * y2 as i64 - x2 as i64 * y1 as i64;
    }
    a.unsigned_abs().min(u32::MAX as u64) as u32
}

/// A POI layer with one pinyin-mode point; returns the segment and the name record's offset in it.
fn poi(class: [u8; 2], zh: &[u8], py: &[u8], x: i32, y: i32) -> (Vec<u8>, u32) {
    let mut s = vec![2u8];
    put(&mut s, 1); // one class
    put(&mut s, 2);
    s.extend_from_slice(&class);
    put(&mut s, 1); // one name
    let name_off = s.len() as u32;
    put(&mut s, zh.len() as i32);
    s.extend_from_slice(zh);
    put(&mut s, py.len() as i32);
    s.extend_from_slice(py);
    put(&mut s, 1); // one point
    put(&mut s, 0); // class index 0
    put(&mut s, 0); // name index 0
    put(&mut s, x);
    put(&mut s, y);
    (s, name_off)
}

/// The text table: one pinyin entry (initials, no glyphs, the POI name's offset).
fn text_table(initials: &str, zh_len: u8, py_len: u8, adv: u16, poi_off: u32) -> Vec<u8> {
    let table = 2 * 2;
    let mut s = vec![0u8; table];
    let off = table as u16;
    s[0..2].copy_from_slice(&off.to_le_bytes());
    let body = &mut s;
    body.push(initials.len() as u8);
    body.push(0); // no glyphs: pinyin mode
    body.push(0); // flags
    body.push(zh_len);
    body.push(py_len);
    body.push(0);
    body.extend_from_slice(&adv.to_le_bytes());
    body.extend_from_slice(&poi_off.to_le_bytes());
    body.extend_from_slice(initials.as_bytes());
    let end = s.len() as u16;
    s[2..4].copy_from_slice(&end.to_le_bytes());
    s
}

/// One anchor record (12 bytes), relative to the tile's south-west corner.
fn anchors(tile_xy: (i32, i32), x: i32, y: i32, rn_off: u32, rn_len: u8, cls: u8) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(&((x - tile_xy.0) as u16).to_le_bytes());
    s.extend_from_slice(&((y - tile_xy.1) as u16).to_le_bytes());
    s.extend_from_slice(&rn_off.to_le_bytes());
    s.push(rn_len);
    s.push(cls);
    s.push(0); // prefix priority
    s.push(0);
    s
}

struct TileSpec {
    bbox: (i32, i32, i32, i32),
    segs: [Vec<u8>; SEGMENTS],
    anchors: u16,
    names: u16,
}

/// A one-tile image: header, directory, five layers (roads, residential, POI pinyin), anchors and text table;
/// no glyph segment (every class is pinyin). The CRCs are the format's own.
fn build_image(tile: TileSpec) -> Vec<u8> {
    assert_eq!(tile.segs.len(), SEGMENTS);
    let dir_off = DIR_OFF;
    let dir_len = 128u32;
    let mut off = dir_off + dir_len;
    let mut meta = [(0u32, 0u32, 0u32); SEGMENTS];
    for k in 0..SEGMENTS {
        off = (off + 3) & !3;
        let len = tile.segs[k].len() as u32;
        let crc = if len > 0 { crc32(0, &tile.segs[k]) } else { 0 };
        meta[k] = (off, len, crc);
        off += len;
    }
    off = (off + 3) & !3;
    let total = off;
    let mut img = vec![0xFFu8; total as usize];
    for k in 0..SEGMENTS {
        if !tile.segs[k].is_empty() {
            let at = meta[k].0 as usize;
            img[at..at + tile.segs[k].len()].copy_from_slice(&tile.segs[k]);
        }
    }
    let mut dir = vec![0u8; 128];
    dir[..11].copy_from_slice(b"testtile001");
    dir[12..16].copy_from_slice(&tile.bbox.0.to_le_bytes());
    dir[16..20].copy_from_slice(&tile.bbox.1.to_le_bytes());
    dir[20..24].copy_from_slice(&tile.bbox.2.to_le_bytes());
    dir[24..28].copy_from_slice(&tile.bbox.3.to_le_bytes());
    for k in 0..SEGMENTS {
        let (o, l, c) = meta[k];
        dir[32 + k * 12..36 + k * 12].copy_from_slice(&o.to_le_bytes());
        dir[36 + k * 12..40 + k * 12].copy_from_slice(&l.to_le_bytes());
        dir[40 + k * 12..44 + k * 12].copy_from_slice(&c.to_le_bytes());
    }
    dir[116..118].copy_from_slice(&tile.anchors.to_le_bytes());
    dir[118..120].copy_from_slice(&tile.names.to_le_bytes());
    let dir_crc = crc32(0, &dir);
    img[DIR_OFF as usize..DIR_OFF as usize + 128].copy_from_slice(&dir);
    img[0..4].copy_from_slice(b"TMAP");
    img[4..6].copy_from_slice(&VERSION.to_le_bytes());
    img[6..8].copy_from_slice(&64u16.to_le_bytes());
    img[8..12].copy_from_slice(&total.to_le_bytes());
    img[12..16].copy_from_slice(&2u32.to_le_bytes());
    img[16..18].copy_from_slice(&1u16.to_le_bytes()); // one tile
    img[18..20].copy_from_slice(&1u16.to_le_bytes()); // VALID
    img[20..24].copy_from_slice(&DIR_OFF.to_le_bytes());
    img[24..28].copy_from_slice(&dir_len.to_le_bytes());
    img[28..32].copy_from_slice(&dir_crc.to_le_bytes());
    img[32..36].copy_from_slice(&total.to_le_bytes()); // empty glyph segment at the end
    img[36..40].copy_from_slice(&0u32.to_le_bytes());
    img[40..44].copy_from_slice(&0u32.to_le_bytes());
    img[44..48].copy_from_slice(&0u32.to_le_bytes());
    img[48..58].fill(0); // all classes pinyin
    let hc = crc32(0, &img[..60]);
    img[60..64].copy_from_slice(&hc.to_le_bytes());
    img
}

/// Programs `img` into the simulated chip's `MAP` region: sectors erased, then 256-byte pages, waiting while busy.
fn program_map(r: &mut Radio, img: &[u8]) {
    let mut nor = r.sim.store().nor();
    let sectors = img.len().div_ceil(4096) as u32;
    for s in 0..sectors {
        nor.start_erase(MAP.start + s * 4096).expect("erase MAP");
        while nor.busy().expect("busy") {}
    }
    for (i, page) in img.chunks(256).enumerate() {
        nor.start_program(MAP.start + (i * 256) as u32, page)
            .expect("program MAP");
        while nor.busy().expect("busy") {}
    }
}

fn test_image() -> Vec<u8> {
    let (cx, cy) = (to_grid(HERE.lon), to_grid(HERE.lat));
    let bbox = (cx - 1500, cy - 1500, cx + 1500, cy + 1500);
    let ring = [
        (cx - 500, cy - 450),
        (cx - 500, cy - 250),
        (cx - 250, cy - 250),
        (cx - 250, cy - 450),
    ];
    let (head, old_rn_off) = roads_head("G1");
    let table = &head[1..];
    let rec = road_record((cx - 600, cy), (cx + 600, cy));
    let (roads_s, table_off) = one_record_blocks(table, bbox, &rec, (cx - 600, cy, cx + 600, cy), 0);
    let rn_off = table_off + old_rn_off - 1;
    let rec = poly_record(&ring);
    let resa_s = one_record_blocks(&[], bbox, &rec, (ring[0].0, ring[0].1, ring[2].0, ring[2].1), poly_area(&ring)).0;
    let (poi_s, name_off) = poi(*b"AD", "北京".as_bytes(), b"Beijing", cx + 80, cy - 140);
    let text_s = text_table("BJ", 6, 7, 40, name_off);
    let anchor_s = anchors((bbox.0, bbox.1), cx - 300, cy + 60, rn_off, 2, 0);
    let segs = [
        roads_s,
        Vec::new(),
        resa_s,
        Vec::new(),
        poi_s,
        anchor_s,
        text_s,
    ];
    build_image(TileSpec {
        bbox,
        segs,
        anchors: 1,
        names: 1,
    })
}

fn wait_map_done(r: &mut Radio) {
    let mut n = 0u32;
    while r.sim.app().map_busy() {
        r.t += 20;
        r.sim.step(r.t);
        n += 1;
        assert!(n < 5000, "the map draw did not finish");
    }
    r.wait(20);
}

fn count_in_map(rgb: &[u32], c: u32) -> usize {
    (20..300)
        .flat_map(|y| (0..240).map(move |x| (x, y)))
        .filter(|&(x, y)| rgb[y * 240 + x] == c)
        .count()
}

#[test]
fn the_map_draws_a_tile_and_its_stations_then_returns_on_slot() {
    let mut r = Radio::new();
    let img = test_image();
    program_map(&mut r, &img);
    r.run("menu 0 5 1; expect screen \"APRS heard\"");
    r.press(Key::Slot);
    wait_map_done(&mut r);
    r.expect_screen("Map");
    let rgb = r.sim.screen_rgb();
    theme::set(theme::DARK);
    let colour = |raw: u16| rgb565_to_rgb(theme::map(raw));
    let land = colour(rgb565(0x17, 0x25, 0x1e));
    let resa = colour(rgb565(0x4a, 0x46, 0x3c));
    let road = colour(rgb565(0xff, 0x5a, 0x4d));
    let station = colour(rgb565(0xff, 0xd5, 0x4f));
    let n_land = count_in_map(&rgb, land);
    let n_resa = count_in_map(&rgb, resa);
    let n_road = count_in_map(&rgb, road);
    let n_station = count_in_map(&rgb, station);
    assert!(
        n_land > 1000,
        "the land colour fills the map area: {n_land}"
    );
    assert!(n_resa > 0, "the residential area is drawn: {n_resa}");
    assert!(n_road > 10, "the road chain is drawn: {n_road}");
    assert!(n_station > 0, "a station marker is drawn: {n_station}");
    // A/B/C goes back to the heard list.
    r.press(Key::Slot);
    r.expect_screen("APRS heard");
}

#[test]
fn no_image_shows_the_empty_state() {
    let mut r = Radio::new();
    r.run("menu 0 5 1; expect screen \"APRS heard\"");
    r.press(Key::Slot);
    wait_map_done(&mut r);
    r.expect_screen("Map");
    r.expect_text("No map data");
    r.expect_text("Write a map in Ferrite Console");
    r.press(Key::Slot);
    r.expect_screen("APRS heard");
}
