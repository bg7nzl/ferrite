//! The radio's decoders against the Python reference (`tianmap/work/decode_bin.py`): a packed image is read
//! back with the same primitives the map job uses, and every layer's digest and first records must equal what
//! the reference decoder printed for the same tile.
//!
//! Set `TMAP_IMAGE` to an image packed from the four sample tiles (`tianmap`'s `f49c001004`, `f49c002004`,
//! `f50c001001`, `f50c002001`) to run it: `TMAP_IMAGE=four.tmap cargo test -p ferrite-core tmap::crosscheck`.
//! Without it the test reports that it was skipped.

use super::image::{
    le16, verify_directory, Check, Header, Read, Seg, SegCheck, Tile, ANCHORS, HYDA, POI, RAIL, RESA, ROADS, TEXT,
};
use super::stream::{block_entry, block_head, point, Reader, BLOCK_ENTRY_LEN};
use std::{format, string::String, vec, vec::Vec};

/// What the reference decoder printed for each sample tile: the five digests, the first road chain, the first
/// two POI points, the first rail chain and the first ring of the first water feature.
type Run = (i32, i32);

/// The first road chain: its point count, class runs, RN runs and first points.
struct Chain<T> {
    n: i32,
    runs: T,
    rnruns: T,
    pts: T,
}

struct Golden {
    id: &'static [u8; 10],
    digests: [&'static str; 5],
    chain: Chain<&'static [Run]>,
    poi: &'static [(&'static [u8; 2], &'static str, i32, i32)],
    rail: &'static [(i32, i32)],
    ring: &'static [(i32, i32)],
    anchors: u16,
    names: u16,
}

const GOLDEN: [Golden; 4] = [
    Golden {
        id: b"f49c001004",
        digests: ["fdccc7b01f37ac4a", "946dc38426b9ff16", "37771a3eb4140c33", "75c94812a3b15dfb", "6db8f130a81f9e7f"],
        chain: Chain {
            n: 31,
            runs: &[(30, 0)],
            rnruns: &[(30, 39)],
            pts: &[(341_144, 71_185), (341_169, 71_195), (341_216, 71_233), (341_243, 71_243)],
        },
        poi: &[(b"CA", "肇庆市行政服务中心", 337_502, 69_222), (b"DH", "大冲", 337_530, 69_339)],
        rail: &[(337_500, 69_328), (337_502, 69_330), (337_548, 69_373), (337_578, 69_412)],
        ring: &[(340_082, 69_209), (340_070, 69_231), (340_058, 69_236), (340_042, 69_228)],
        anchors: 964,
        names: 123,
    },
    Golden {
        id: b"f49c002004",
        digests: ["473c5464474ccee7", "58d1a9d23a3bd876", "ff38f0a7db42bd26", "3e9197f44ececf34", "ec72347fefd818bc"],
        chain: Chain {
            n: 23,
            runs: &[(22, 0)],
            rnruns: &[(22, 21)],
            pts: &[(338_796, 68_236), (338_768, 68_257), (338_745, 68_269), (338_666, 68_286)],
        },
        poi: &[(b"HB", "南坑顶", 337_533, 68_628), (b"HB", "帽仔顶", 337_557, 67_643)],
        rail: &[(342_000, 68_962), (341_971, 68_998), (341_970, 69_000)],
        ring: &[(341_759, 66_663), (341_766, 66_664), (341_773, 66_677), (341_784, 66_671)],
        anchors: 923,
        names: 191,
    },
    Golden {
        id: b"f50c001001",
        digests: ["d51fbd035541f306", "2112c0596f1b4c3d", "45acd9bff5613a56", "fd04574118b5e536", "c2740c290a11efc8"],
        chain: Chain {
            n: 115,
            runs: &[(114, 0)],
            rnruns: &[(114, 295)],
            pts: &[(343_017, 69_044), (342_995, 69_063), (342_987, 69_079), (342_985, 69_172)],
        },
        poi: &[(b"HB", "飞云顶", 342_051, 69_847), (b"HB", "耙答管", 342_069, 70_980)],
        rail: &[(342_894, 69_000), (342_905, 69_011), (342_923, 69_086), (342_953, 69_134)],
        ring: &[(345_299, 71_996), (345_304, 71_983), (345_290, 71_947), (345_251, 71_925)],
        anchors: 760,
        names: 159,
    },
    Golden {
        id: b"f50c002001",
        digests: ["49d5590cc45636a5", "1a23e0d5469d199d", "ad79d58d1d11cd6c", "ee759bd341b4b587", "3667d2d20404d7ac"],
        chain: Chain {
            n: 80,
            runs: &[(79, 0)],
            rnruns: &[(79, 202)],
            pts: &[(345_428, 68_441), (345_360, 68_434), (345_302, 68_411), (345_261, 68_401)],
        },
        poi: &[(b"DH", "东莞", 342_006, 68_956), (b"HB", "横岗", 342_025, 66_095)],
        rail: &[(342_000, 68_962), (342_002, 68_960)],
        ring: &[(342_762, 67_076), (342_778, 67_071), (342_773, 67_083), (342_782, 67_093)],
        anchors: 588,
        names: 240,
    },
];

/// FNV-1a over 32-bit little-endian values, the reference decoder's digest.
struct Digest(u64);

impl Digest {
    fn add(&mut self, v: i32) {
        for b in (v as u32).to_le_bytes() {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100_0000_01B3);
        }
    }

    fn text(&mut self, s: &[u8]) {
        self.add(s.len() as i32);
        for b in s {
            self.add(*b as i32);
        }
    }

    fn hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

fn reader<'a>(read: Read<'a>, seg: Seg, buf: &'a mut [u8]) -> Reader<'a> {
    Reader::new(read, seg.addr(), 0, seg.len, buf)
}

/// The five layers' digests, and the first records the reference printed.
struct Decoded {
    digests: [String; 5],
    chain: Chain<Vec<Run>>,
    poi: Vec<([u8; 2], String, i32, i32)>,
    rail: Vec<(i32, i32)>,
    ring: Vec<(i32, i32)>,
    names: u16,
}

/// Canonical digest order: first point, record byte length, and the record's own digest to break ties.
type OrderKey = (i32, i32, i32, u64);

struct RoadRec {
    n: i32,
    runs: Vec<(i32, i32)>,
    rnruns: Vec<(i32, i32)>,
    pts: Vec<(i32, i32)>,
    len: i32,
}

impl RoadRec {
    fn first(&self) -> Run {
        self.pts[0]
    }

    fn primary_class(&self) -> i32 {
        self.runs.iter().map(|&(_, c)| c).min().unwrap_or(0)
    }

    fn geometric_len(&self) -> f64 {
        self.pts
            .windows(2)
            .map(|w| {
                let dx = (w[1].0 - w[0].0) as f64;
                let dy = (w[1].1 - w[0].1) as f64;
                (dx * dx + dy * dy).sqrt()
            })
            .sum()
    }
}

struct PolyRec {
    nr: i32,
    rings: Vec<Vec<Run>>,
    len: i32,
}

impl PolyRec {
    fn first(&self) -> Run {
        self.rings[0][0]
    }

    fn net_area(&self) -> i128 {
        let mut area = 0i128;
        for ring in &self.rings {
            let mut ring_area = 0i128;
            for i in 0..ring.len() {
                let (x1, y1) = ring[i];
                let (x2, y2) = ring[(i + 1) % ring.len()];
                ring_area += x1 as i128 * y2 as i128 - x2 as i128 * y1 as i128;
            }
            area += ring_area;
        }
        area.abs()
    }
}

fn read_road_record(r: &mut Reader, nstrings: u16) -> RoadRec {
    let start = r.pos();
    let n = r.svarint().expect("chain count");
    let tag = r.u8().expect("class tag");
    let mut runs = Vec::new();
    if tag == 3 {
        for _ in 0..r.svarint().expect("class runs") {
            runs.push((r.svarint().expect("run") + 1, r.u8().expect("class") as i32));
        }
    } else {
        runs.push((n - 1, tag as i32));
    }
    let rn = r.svarint().expect("rn");
    let mut rnruns = Vec::new();
    if rn == nstrings as i32 + 1 {
        for _ in 0..r.svarint().expect("rn runs") {
            rnruns.push((r.svarint().expect("run") + 1, r.svarint().expect("rn index")));
        }
    } else {
        rnruns.push((n - 1, rn));
    }
    let (mut x, mut y) = (0i32, 0i32);
    let mut pts = Vec::new();
    for _ in 0..n {
        point(r, &mut x, &mut y).expect("point");
        pts.push((x, y));
    }
    RoadRec { n, runs, rnruns, pts, len: (r.pos() - start) as i32 }
}

fn feed_road(d: &mut Digest, rec: &RoadRec) {
    d.add(rec.n);
    for &(l, c) in &rec.runs {
        d.add(l);
        d.add(c);
    }
    for &(l, i) in &rec.rnruns {
        d.add(l);
        d.add(i);
    }
    for &(x, y) in &rec.pts {
        d.add(x);
        d.add(y);
    }
}

fn roads_digest(recs: &[RoadRec]) -> String {
    // Version 2 regroups the records into spatial blocks: hash them in a canonical order both the reference
    // and the radio agree on, by the first point and the record's byte length (content breaks ties).
    let mut order: Vec<(OrderKey, &RoadRec)> = recs
        .iter()
        .map(|r| {
            let mut h = Digest(0xCBF2_9CE4_8422_2325);
            feed_road(&mut h, r);
            ((r.first().0, r.first().1, r.len, h.0), r)
        })
        .collect();
    order.sort_by_key(|x| x.0);
    let mut d = Digest(0xCBF2_9CE4_8422_2325);
    for (_, rec) in order {
        feed_road(&mut d, rec);
    }
    d.hex()
}

fn read_road_records(read: Read, seg: Seg, buf: &mut [u8]) -> Vec<RoadRec> {
    let mut recs = Vec::new();
    let head = block_head(&mut *read, seg.addr(), 0, seg.len).expect("roads block head");
    let table_at = head.entries_at + head.nblocks * BLOCK_ENTRY_LEN;
    let nstrings = {
        let mut r = Reader::new(&mut *read, seg.addr(), table_at, seg.len, buf);
        let n = r.svarint().expect("roads nstrings");
        assert!((0..=0xFFFF).contains(&n));
        n as u16
    };
    for idx in 0..head.nblocks {
        let at = seg.addr() + head.entries_at + idx * BLOCK_ENTRY_LEN;
        let e = block_entry(&mut *read, at).expect("road block entry");
        let end = if idx + 1 < head.nblocks {
            block_entry(&mut *read, at + BLOCK_ENTRY_LEN).expect("next road block entry").off
        } else {
            seg.len
        };
        let mut br = Reader::new(&mut *read, seg.addr(), e.off, end, buf);
        for _ in 0..e.count {
            recs.push(read_road_record(&mut br, nstrings));
        }
    }
    recs
}

fn read_poly_record(r: &mut Reader) -> PolyRec {
    let start = r.pos();
    let nr = r.svarint().expect("rings");
    let mut rings = Vec::new();
    for _ in 0..nr {
        let np = r.svarint().expect("points");
        let (mut x, mut y) = (0i32, 0i32);
        let mut pts = Vec::new();
        for _ in 0..np {
            point(r, &mut x, &mut y).expect("point");
            pts.push((x, y));
        }
        rings.push(pts);
    }
    PolyRec { nr, rings, len: (r.pos() - start) as i32 }
}

fn poly_records(read: Read, seg: Seg, buf: &mut [u8]) -> Vec<PolyRec> {
    let mut recs = Vec::new();
    if seg.len == 0 {
        let mut r = reader(read, seg, buf);
        while r.left() > 0 {
            recs.push(read_poly_record(&mut r));
        }
        return recs;
    }
    let head = block_head(&mut *read, seg.addr(), 0, seg.len).expect("poly block head");
    for idx in 0..head.nblocks {
        let at = seg.addr() + head.entries_at + idx * BLOCK_ENTRY_LEN;
        let e = block_entry(&mut *read, at).expect("poly block entry");
        let end = if idx + 1 < head.nblocks {
            block_entry(&mut *read, at + BLOCK_ENTRY_LEN).expect("next poly block entry").off
        } else {
            seg.len
        };
        let mut br = Reader::new(&mut *read, seg.addr(), e.off, end, buf);
        for _ in 0..e.count {
            recs.push(read_poly_record(&mut br));
        }
    }
    recs
}

fn feed_poly(d: &mut Digest, rec: &PolyRec) {
    d.add(rec.nr);
    for ring in &rec.rings {
        d.add(ring.len() as i32);
        for &(x, y) in ring {
            d.add(x);
            d.add(y);
        }
    }
}

fn polys_digest(recs: &[PolyRec]) -> String {
    let mut order: Vec<(OrderKey, &PolyRec)> = recs
        .iter()
        .map(|r| {
            let mut h = Digest(0xCBF2_9CE4_8422_2325);
            feed_poly(&mut h, r);
            ((r.first().0, r.first().1, r.len, h.0), r)
        })
        .collect();
    order.sort_by_key(|x| x.0);
    let mut d = Digest(0xCBF2_9CE4_8422_2325);
    for (_, rec) in order {
        feed_poly(&mut d, rec);
    }
    d.hex()
}

fn decode(read: Read, t: &Tile) -> Decoded {
    let mut buf = [0u8; 64];
    // roads
    let road_recs = read_road_records(&mut *read, t.seg[ROADS], &mut buf);
    let roads = roads_digest(&road_recs);
    let first = road_recs
        .iter()
        .min_by(|a, b| {
            a.primary_class()
                .cmp(&b.primary_class())
                .then_with(|| b.geometric_len().total_cmp(&a.geometric_len()))
        })
        .expect("a road chain");
    let chain = Chain {
        n: first.n,
        runs: first.runs.clone(),
        rnruns: first.rnruns.clone(),
        pts: first.pts.iter().copied().take(4).collect(),
    };
    // polygons
    let hyda_recs = poly_records(&mut *read, t.seg[HYDA], &mut buf);
    let resa_recs = poly_records(&mut *read, t.seg[RESA], &mut buf);
    let polys = [polys_digest(&hyda_recs), polys_digest(&resa_recs)];
    let first_water = hyda_recs.iter().max_by_key(|f| f.net_area()).expect("a water feature");
    let ring = first_water.rings[0].iter().copied().take(4).collect();
    // rail
    let mut d = Digest(0xCBF2_9CE4_8422_2325);
    let mut rail = Vec::new();
    {
        let mut r = reader(&mut *read, t.seg[RAIL], &mut buf);
        let mut first = true;
        while r.left() > 0 {
            let n = r.svarint().expect("chain count");
            d.add(n);
            let (mut x, mut y) = (0i32, 0i32);
            for i in 0..n {
                point(&mut r, &mut x, &mut y).expect("point");
                d.add(x);
                d.add(y);
                if first && i < 4 {
                    rail.push((x, y));
                }
            }
            first = false;
        }
    }
    let rail_d = d.hex();
    // poi
    let mut d = Digest(0xCBF2_9CE4_8422_2325);
    let mut poi = Vec::new();
    let names: u16;
    {
        let mut r = reader(&mut *read, t.seg[POI], &mut buf);
        assert_eq!(r.u8(), Some(2), "poi version");
        let nc = r.svarint().expect("classes");
        d.add(nc);
        let mut classes = Vec::new();
        for _ in 0..nc {
            let len = r.svarint().expect("class length") as usize;
            let mut c = [0u8; 2];
            assert!(r.take(&mut c[..len.min(2)]), "class code");
            d.text(&c);
            classes.push(c);
        }
        let nn = r.svarint().expect("names");
        d.add(nn);
        names = nn as u16;
        let mut zh: Vec<Vec<u8>> = Vec::new();
        for _ in 0..nn {
            let len = r.svarint().expect("name length") as usize;
            let mut name = vec![0u8; len];
            assert!(r.take(&mut name), "name");
            d.text(&name);
            zh.push(name);
            let len = r.svarint().expect("pinyin length") as usize;
            let mut py = [0u8; 96];
            assert!(r.take(&mut py[..len]), "pinyin");
            d.text(&py[..len]);
        }
        let np = r.svarint().expect("points");
        d.add(np);
        let (mut x, mut y) = (0i32, 0i32);
        for i in 0..np {
            let c = r.svarint().expect("class id");
            let nid = r.svarint().expect("name id");
            point(&mut r, &mut x, &mut y).expect("point");
            d.add(c);
            d.add(nid);
            d.add(x);
            d.add(y);
            if i < 2 {
                poi.push((classes[c as usize], String::from_utf8(zh[nid as usize].clone()).unwrap(), x, y));
            }
        }
    }
    Decoded { digests: [roads, polys[0].clone(), polys[1].clone(), rail_d, d.hex()], chain, poi, rail, ring, names }
}

#[test]
fn the_radio_decodes_what_the_reference_decoder_decodes() {
    let Ok(path) = std::env::var("TMAP_IMAGE") else {
        std::eprintln!("skipped: set TMAP_IMAGE to an image packed from the four sample tiles");
        return;
    };
    let img = std::fs::read(&path).expect("the image file");
    let mut flash = |addr: u32, buf: &mut [u8]| {
        let at = (addr - crate::layout::MAP.start) as usize;
        if at + buf.len() > img.len() {
            return false;
        }
        buf.copy_from_slice(&img[at..at + buf.len()]);
        true
    };
    let h = Header::load(&mut flash).expect("the header");
    verify_directory(&mut flash, &h).expect("the directory");
    assert_eq!((h.ntiles, h.glyph_count, h.class_mode), (4, 551, [1; 10]), "four tiles, every class in Chinese");
    for (i, g) in GOLDEN.iter().enumerate() {
        let t = Tile::load(&mut flash, i as u16).expect("a tile");
        assert_eq!(&t.id[..10], g.id, "tile {i}");
        assert_eq!((t.n_anchors, t.n_names), (g.anchors, g.names), "{}: anchors and names", g.id_str());
        assert_eq!(t.seg[ANCHORS].len, t.n_anchors as u32 * 12);
        let mut buf = [0u8; 128];
        for s in t.seg.iter().chain([&h.glyph]) {
            let mut check = SegCheck::new(*s);
            loop {
                match check.step(&mut flash, &mut buf) {
                    Check::More => {}
                    other => {
                        assert_eq!(other, Check::Ok, "{}: a segment hashes", g.id_str());
                        break;
                    }
                }
            }
        }
        let d = decode(&mut flash, &t);
        for (k, want) in g.digests.iter().enumerate() {
            assert_eq!(d.digests[k], *want, "{}: layer {k} is what the reference decoder printed", g.id_str());
        }
        let (c, want) = (&d.chain, &g.chain);
        assert_eq!(
            (c.n, c.runs.as_slice(), c.rnruns.as_slice(), c.pts.as_slice()),
            (want.n, want.runs, want.rnruns, want.pts),
            "{}: the first road chain",
            g.id_str()
        );
        assert_eq!(d.rail, g.rail, "{}: the first rail chain", g.id_str());
        assert_eq!(d.ring, g.ring, "{}: the first water ring", g.id_str());
        assert_eq!(d.names, g.names);
        for (k, (class, name, x, y)) in d.poi.iter().enumerate() {
            let (c, n, gx, gy) = g.poi[k];
            assert_eq!((class, name.as_str(), *x, *y), (c, n, gx, gy), "{}: POI point {k}", g.id_str());
        }
        // every anchor's RN text is ASCII and lies inside the tile's roads segment
        let mut rec = [0u8; 12];
        for a in 0..t.n_anchors {
            assert!(flash(t.seg[ANCHORS].addr() + a as u32 * 12, &mut rec));
            let (off, len) = (u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]), rec[8]);
            assert!(rec[9] <= 2 && rec[10] <= 5 && len <= 8, "{}: anchor {a} class and prefix", g.id_str());
            assert!(
                len > 0 && off + len as u32 <= t.seg[ROADS].len,
                "{}: anchor {a} inside the roads segment",
                g.id_str()
            );
            let mut text = [0u8; 8];
            assert!(flash(t.seg[ROADS].addr() + off, &mut text[..len as usize]));
            assert!(text[..len as usize].iter().all(|b| b.is_ascii()), "{}: anchor {a} is ASCII", g.id_str());
        }
        // the text table's offsets are monotonic and inside the segment
        let mut offs = [0u8; 4];
        let mut last = 0u16;
        for n in 0..=t.n_names {
            assert!(flash(t.seg[TEXT].addr() + n as u32 * 2, &mut offs[..2]));
            let off = le16(&offs, 0);
            assert!(off >= last && off as u32 <= t.seg[TEXT].len, "{}: text offset {n}", g.id_str());
            last = off;
        }
    }
}

impl Golden {
    fn id_str(&self) -> std::string::String {
        String::from_utf8(self.id.to_vec()).unwrap()
    }
}

/// The whole draw job over the real image, at the default zoom in the middle of every tile and at the overview
/// fit: it must finish and draw something in each. Set `TMAP_IMAGE` as for the test above.
#[cfg(test)]
mod job_over_real_image {
    use super::super::image::{verify_directory, Header, Tile};
    use super::super::job::{MapJob, Verified};
    use super::super::view::{fit_view, scale_for_level, Viewport};
    use super::super::{JobStatus, MapPalette, Painter};
    use std::{format, string::String, vec::Vec};

    /// What a job drew, counted instead of painted.
    struct CountPainter {
        px: u64,
        lines: u64,
        rects: u64,
        glyphs: u64,
        texts: u64,
    }

    impl Painter for CountPainter {
        fn span(&mut self, _y: i32, x0: i32, x1: i32, _color: u16) {
            self.px += (x1 - x0 + 1).max(0) as u64;
        }
        fn dot(&mut self, _x: i32, _y: i32, _color: u16) {
            self.px += 1;
        }
        fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, _color: u16, thick: bool) {
            let n = ((x1 - x0).abs() + (y1 - y0).abs()).max(1) as u64;
            self.lines += 1;
            self.px += if thick { n * 2 } else { n };
        }
        fn rect(&mut self, _x: i32, _y: i32, _w: i32, _h: i32, _color: u16) {
            self.rects += 1;
        }
        fn glyph(&mut self, _x: i32, _y: i32, _w: i32, _h: i32, _bits: &[u8], _fg: u16, _bg: u16) {
            self.glyphs += 1;
        }
        fn text(&mut self, _x: i32, _baseline: i32, _s: &[u8], _fg: u16, _bg: u16) {
            self.texts += 1;
        }
        fn text_width(&self, s: &[u8]) -> i32 {
            7 * s.len() as i32
        }
        fn text_metrics(&self) -> (i32, i32) {
            (13, 4)
        }
    }

    const TEST_PAL: MapPalette = MapPalette {
        land: 1,
        resa: 2,
        water: 3,
        road: [4, 5, 6],
        rail: 7,
        poi: [8; 10],
        poi_text: 9,
        road_text: 10,
        station_text: 11,
        label_bg: 12,
    };

    #[test]
    fn the_job_draws_the_real_image() {
        let Ok(path) = std::env::var("TMAP_IMAGE") else {
            std::eprintln!("skipped: set TMAP_IMAGE to a packed image");
            return;
        };
        let img = std::fs::read(&path).expect("the image file");
        let mut flash = |addr: u32, buf: &mut [u8]| {
            let at = (addr - crate::layout::MAP.start) as usize;
            if at + buf.len() > img.len() {
                return false;
            }
            buf.copy_from_slice(&img[at..at + buf.len()]);
            true
        };
        let h = Header::load(&mut flash).expect("the header");
        verify_directory(&mut flash, &h).expect("the directory");
        let mut tiles = Vec::new();
        for i in 0..h.ntiles {
            let t = Tile::load(&mut flash, i).expect("a tile");
            tiles.push((t.x0, t.y0, t.x1, t.y1));
        }
        let mut views: Vec<(String, Viewport)> = tiles
            .iter()
            .enumerate()
            .map(|(i, b)| (format!("tile {i}"), Viewport::new((b.0 + b.2) / 2, (b.1 + b.3) / 2, scale_for_level(0))))
            .collect();
        let c = ((tiles[0].0 + tiles[0].2) / 2, (tiles[0].1 + tiles[0].3) / 2);
        views.push((String::from("overview"), fit_view(c, &tiles)));
        for (name, view) in views {
            let mut job = MapJob::new();
            job.set_view(view);
            job.set_palette(TEST_PAL);
            job.start(h);
            let mut verified = Verified::new();
            let mut p = CountPainter { px: 0, lines: 0, rects: 0, glyphs: 0, texts: 0 };
            let mut pages = 0u32;
            loop {
                match job.step(&mut flash, &mut p, &mut verified, &mut |_| 0) {
                    JobStatus::More => {
                        pages += 1;
                        assert!(pages < 200_000, "{name}: the job does not finish");
                    }
                    JobStatus::Done => break,
                    JobStatus::Failed => panic!("{name}: the job failed"),
                }
            }
            let s = job.stats();
            std::println!(
                "{name}: {pages} pages, {s:?}, {} px, {} lines, {} rects, {} glyphs, {} texts",
                p.px,
                p.lines,
                p.rects,
                p.glyphs,
                p.texts
            );
            assert!(p.px > 500, "{name}: nothing drawn ({s:?})");
            assert!(s.chains > 0, "{name}: no road chain drawn ({s:?})");
        }
    }
}
