//! The paged draw job for one viewport: one [`Step`](JobStatus) page at a time, no borrowed state
//! between calls, and a fixed-size state of a few hundred bytes.

use super::geom::{clip_line, fill_poly, BandClip, PolyBuf};
use super::image::{
    le16, le32, Check, Header, Read, Seg, SegCheck, Tile, ANCHORS, GLYPH_MAGIC, HYDA, POI, RAIL, RESA, ROADS, SEGMENTS,
    TEXT,
};
use super::label::{self, box_of, Cand, Placed, Pool, KIND_POI, KIND_ROAD, KIND_STATION, POOL};
use super::stream::{
    block_entry, block_head, chain_classes, line_count, poi_head, point, read_at, ClassRuns, BLOCK, BLOCK_ENTRY_LEN,
};
use super::view::{self, Viewport};
use super::{class_index, JobStatus, MapPalette, Painter, StationMark, CLASS_RANK, MAP_H, MAP_W};

const MAX_VIS: usize = 16;
const MAX_ST: usize = 8;
const BUF_LEN: usize = 128;
const ST_SIZE: usize = 9;

const PH_INIT: u8 = 0;
const PH_TILES: u8 = 1;
const PH_VERIFY: u8 = 2;
const PH_GLYPH: u8 = 3;
const PH_DRAW_EARLY: u8 = 4;
const PH_LAYERS: u8 = 5;
const PH_DRAW: u8 = 6;
const PH_DONE: u8 = 7;
const PH_FAILED: u8 = 8;
const PH_NOT_STARTED: u8 = 9;

/// The segments a label pass reads, in the order [`MapJob::step_verify`] checks them.
const LABEL_SEGS: [usize; 4] = [POI, TEXT, ANCHORS, ROADS];
const VER_PICK: u8 = 0;
const VER_HASH: u8 = 1;

/// How a gather ended.
enum Gather {
    Done,
    /// The stream or a text entry is damaged: what was gathered stays, the rest of the tile is left.
    Damaged,
    /// A key or knob is waiting: the pass is abandoned and runs again from its start.
    Paused,
}

const V2_HEAD: u8 = 0;
const V2_ENTRY: u8 = 1;
const V2_RECORDS: u8 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobStats {
    pub tiles: u32,
    pub chains: u32,
    pub features: u32,
    pub labels: u32,
    pub damaged: u32,
    pub skipped: u32,
}

/// The segments already checked during one visit to the map: bit `tile_index * 7 + segment` for the first
/// [`COVERED_TILES`] tiles' seven segments, and [`Verified::glyph_bit`] for the glyph segment. An OK segment is
/// decoded without hashing again; a bad one is skipped as damaged. A tile past the covered ones is not marked:
/// its segments are hashed again on every redraw. The screen clears the marks in `enter` (a new visit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verified {
    ok: [u64; 2],
    bad: [u64; 2],
}

/// How many tiles' segments are marked; the radio's map region holds fewer than that of any real tile.
const COVERED_TILES: usize = 16;
const VERIFIED_BITS: usize = 128;

impl Verified {
    pub const fn new() -> Self {
        Verified { ok: [0; 2], bad: [0; 2] }
    }

    /// Forgets every mark: the next job hashes each segment again.
    pub fn clear(&mut self) {
        self.ok = [0; 2];
        self.bad = [0; 2];
    }

    /// The bit of tile `tile`'s segment `seg` (`SEGMENTS` per tile).
    pub fn bit(tile: u16, seg: usize) -> usize {
        tile as usize * SEGMENTS + seg
    }

    /// The glyph segment's bit, after the covered tiles' segments.
    pub const fn glyph_bit() -> usize {
        COVERED_TILES * SEGMENTS
    }

    /// Whether no segment has been marked yet.
    pub fn is_empty(&self) -> bool {
        self.ok.iter().chain(self.bad.iter()).all(|&w| w == 0)
    }

    /// `Some(true)` when the segment is known good, `Some(false)` when known bad, `None` unchecked (or past
    /// the covered tiles: it is hashed, and never marked).
    pub fn get(&self, bit: usize) -> Option<bool> {
        if bit >= VERIFIED_BITS {
            return None;
        }
        let (w, m) = (bit / 64, 1u64 << (bit % 64));
        if self.ok[w] & m != 0 {
            Some(true)
        } else if self.bad[w] & m != 0 {
            Some(false)
        } else {
            None
        }
    }

    fn mark_ok(&mut self, bit: usize) {
        if bit >= VERIFIED_BITS {
            return;
        }
        let (w, m) = (bit / 64, 1u64 << (bit % 64));
        self.ok[w] |= m;
        self.bad[w] &= !m;
    }

    fn mark_bad(&mut self, bit: usize) {
        if bit >= VERIFIED_BITS {
            return;
        }
        let (w, m) = (bit / 64, 1u64 << (bit % 64));
        self.bad[w] |= m;
        self.ok[w] &= !m;
    }
}

impl Default for Verified {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
struct StationText {
    call: [u8; ST_SIZE],
    len: u8,
}

const NONE_HEADER: Header = Header {
    version: 0,
    total_len: 0,
    generation: 0,
    ntiles: 0,
    dir_crc: 0,
    glyph: Seg::NONE,
    glyph_count: 0,
    class_mode: [0; 10],
};

const NONE_VIEW: Viewport = Viewport {
    cx: 0,
    cy: 0,
    scale_q16: 1,
    kx: 0,
    ky: 0,
};

const NONE_PAL: MapPalette = MapPalette {
    land: 0,
    resa: 0,
    water: 0,
    road: [0; 3],
    rail: 0,
    poi: [0; 10],
    poi_text: 0,
    road_text: 0,
    station_text: 0,
    label_bg: 0,
};

/// What the page decoder of the segment being drawn carries from page to page: which sub-step it is in, where
/// its next record starts, and the slab or block it is in the middle of. [`SegState::FRESH`] is its state
/// before a segment's first page.
#[derive(Clone, Copy)]
struct SegState {
    lsub: u8,
    nstrings: u16,
    pos: u32,
    feat_start: u32,
    feat_end: u32,
    big: bool,
    slab_y: u16,
    slab_h: u8,
    v2_nbx: u16,
    v2_nby: u16,
    v2_tab: u32,
    v2_blk: u32,
    v2_end: u32,
    v2_left: u16,
    v2_state: u8,
}

impl SegState {
    const FRESH: SegState = SegState {
        lsub: 0,
        nstrings: 0,
        pos: 0,
        feat_start: 0,
        feat_end: 0,
        big: false,
        slab_y: 0,
        slab_h: 32,
        v2_nbx: 0,
        v2_nby: 0,
        v2_tab: 0,
        v2_blk: 0,
        v2_end: 0,
        v2_left: 0,
        v2_state: V2_HEAD,
    };
}

pub struct MapJob {
    hdr: Header,
    view: Viewport,
    pal: MapPalette,
    check: SegCheck,
    /// The segment the layers are drawing, and its tile's bounding box (west, south, east, north).
    seg: Seg,
    bbox: (i32, i32, i32, i32),
    vis: [u16; MAX_VIS],
    nvis: u8,
    tile_scan: u16,
    /// The label segments' check: the visible tile, which of its four segments, and whether one is being hashed.
    ver_vti: u8,
    ver_seg: u8,
    ver_sub: u8,

    phase: u8,
    layer: u8,
    vti: u8,
    seg_state: SegState,

    glyph_sub: u8,
    glyph_ok: bool,
    glyph_asc: u16,
    glyph_desc: u16,
    glyph_dir: u32,

    stats: JobStats,
}

fn hash_page(check: &mut SegCheck, buf: &mut [u8; BUF_LEN], read: Read) -> Check {
    for _ in 0..4 {
        match check.step(&mut *read, buf) {
            Check::More => {}
            other => return other,
        }
    }
    Check::More
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

fn width_u16(p: &dyn Painter, s: &[u8]) -> u16 {
    p.text_width(s).clamp(0, u16::MAX as i32) as u16
}

enum PolyDec {
    End,
    Damaged,
    Feature { end: u32, area: u64, fit: bool },
}

#[inline(never)]
fn decode_poly_feature(
    read: Read,
    seg: Seg,
    start: u32,
    v: &Viewport,
    buf: &mut [u8; BUF_LEN],
    poly: &mut PolyBuf,
) -> PolyDec {
    let mut r = super::stream::Reader::new(read, seg.addr(), start, seg.len, &mut buf[..]);
    if r.left() == 0 {
        return PolyDec::End;
    }
    let Some(nr_i) = r.svarint() else {
        return PolyDec::Damaged;
    };
    if !(1..=0xFFFF).contains(&nr_i) {
        return PolyDec::Damaged;
    }
    let nr = nr_i as usize;
    poly.clear();
    let mut fit = nr <= super::geom::POLY_RINGS;
    let mut area: i64 = 0;
    for _ in 0..nr {
        let Some(np_i) = r.svarint() else {
            return PolyDec::Damaged;
        };
        if !(3..=1_000_000).contains(&np_i) {
            return PolyDec::Damaged;
        }
        let np = np_i as usize;
        if fit && !poly.start_ring() {
            fit = false;
        }
        let (mut x, mut y) = (0i32, 0i32);
        let (mut fx, mut fy) = (0i64, 0i64);
        let (mut px, mut py) = (0i64, 0i64);
        let mut ring_area = 0i64;
        for pi in 0..np {
            if point(&mut r, &mut x, &mut y).is_err() {
                return PolyDec::Damaged;
            }
            let gx = x as i64;
            let gy = y as i64;
            if pi == 0 {
                fx = gx;
                fy = gy;
            } else {
                ring_area = ring_area.saturating_add(px.saturating_mul(gy).saturating_sub(py.saturating_mul(gx)));
            }
            px = gx;
            py = gy;
            if fit {
                let (sx, sy) = v.project(x, y);
                if !poly.push(sx, sy) {
                    fit = false;
                }
            }
        }
        ring_area = ring_area
            .saturating_add(px.saturating_mul(fy))
            .saturating_sub(py.saturating_mul(fx));
        area = area.saturating_add(ring_area);
    }
    PolyDec::Feature {
        end: r.pos(),
        area: area.saturating_abs() as u64,
        fit,
    }
}

enum BandDec {
    Ok,
    Overflow,
    Damaged,
}

#[inline(never)]
fn decode_band_feature(
    read: Read,
    seg: Seg,
    start: u32,
    clip: &mut BandClip,
    v: &Viewport,
    buf: &mut [u8; BUF_LEN],
    poly: &mut PolyBuf,
) -> BandDec {
    let mut r = super::stream::Reader::new(read, seg.addr(), start, seg.len, &mut buf[..]);
    let Some(nr_i) = r.svarint() else {
        return BandDec::Damaged;
    };
    if !(1..=0xFFFF).contains(&nr_i) {
        return BandDec::Damaged;
    }
    for _ in 0..nr_i {
        let Some(np_i) = r.svarint() else {
            return BandDec::Damaged;
        };
        if !(3..=1_000_000).contains(&np_i) {
            return BandDec::Damaged;
        }
        if !clip.start_ring() {
            return BandDec::Overflow;
        }
        let (mut x, mut y) = (0i32, 0i32);
        for _ in 0..np_i {
            if point(&mut r, &mut x, &mut y).is_err() {
                return BandDec::Damaged;
            }
            let (sx, sy) = v.project(x, y);
            if !clip.push(poly, sx, sy) {
                return BandDec::Overflow;
            }
        }
        if !clip.close_ring(poly) {
            return BandDec::Overflow;
        }
    }
    BandDec::Ok
}

fn make_poi_cand(
    read: Read,
    tile: &Tile,
    nid: u16,
    slot: u8,
    canon: u8,
    utf8: bool,
    px: i32,
    py: i32,
    th: i32,
    p: &mut dyn Painter,
) -> Result<Cand, ()> {
    let text = tile.seg[TEXT];
    let poi = tile.seg[POI];
    let pair_off = (nid as u32).checked_mul(2).ok_or(())?;
    if (pair_off as u64).checked_add(4).ok_or(())? > text.len as u64 {
        return Err(());
    }
    let pair_addr = text.addr().checked_add(pair_off).ok_or(())?;
    let mut pair = [0u8; 4];
    if !read_at(read, pair_addr, &mut pair) {
        return Err(());
    }
    let off0 = le16(&pair, 0) as u32;
    let off1 = le16(&pair, 2) as u32;
    if off1 < off0 {
        return Err(());
    }
    let entry_len = off1 - off0;
    let hdr_end = off0.checked_add(12).ok_or(())?;
    if hdr_end as u64 > text.len as u64 || hdr_end > off1 {
        return Err(());
    }
    let mut h = [0u8; 12];
    let entry_addr = text.addr().checked_add(off0).ok_or(())?;
    if !read_at(read, entry_addr, &mut h) {
        return Err(());
    }
    let n_init = h[0];
    let n_glyph = h[1];
    let _flags = h[2];
    let zh_len = h[3];
    let py_len = h[4];
    let adv = le16(&h, 6);
    let poi_off = le32(&h, 8);
    if n_init > 16 || n_glyph > 32 || zh_len >= 128 || py_len >= 128 {
        return Err(());
    }
    let need = 12u32
        .checked_add(n_init as u32)
        .and_then(|v| v.checked_add(2 * n_glyph as u32))
        .ok_or(())?;
    if need > entry_len || (off0 as u64 + need as u64) > text.len as u64 {
        return Err(());
    }
    let mut init = [0u8; 16];
    if n_init > 0 {
        let ia = entry_addr.checked_add(12).ok_or(())?;
        if !read_at(read, ia, &mut init[..n_init as usize]) {
            return Err(());
        }
    }
    let w_init = if n_init > 0 {
        width_u16(p, &init[..n_init as usize])
    } else {
        0
    };
    let slot_bits = slot & 0x0F;
    let flags_byte = canon | (if utf8 { 0x10 } else { 0 }) | ((slot_bits & 7) << 5);
    let a_byte = (n_init & 0x1F) | (((slot_bits >> 3) & 1) << 5);
    let (w_full, h_field, b_byte) = if utf8 {
        // Height is filled in once the glyph segment header is read.
        let w = if n_glyph == 0 { 0 } else { adv };
        (w, 0u8, n_glyph)
    } else {
        let py_rel = (poi_off as u64)
            .checked_add(2)
            .and_then(|v| v.checked_add(zh_len as u64))
            .ok_or(())?;
        let py_end = py_rel.checked_add(py_len as u64).ok_or(())?;
        if py_end > poi.len as u64 {
            return Err(());
        }
        let w = if py_len == 0 || py_len as usize > 96 {
            0
        } else {
            let py_addr = poi.addr().checked_add(py_rel as u32).ok_or(())?;
            let mut py = [0u8; 96];
            if !read_at(read, py_addr, &mut py[..py_len as usize]) {
                return Err(());
            }
            width_u16(p, &py[..py_len as usize])
        };
        (w, th.clamp(1, 255) as u8, py_len)
    };
    Ok(Cand {
        x: clamp_i16(px),
        y: clamp_i16(py),
        w_full,
        w_init,
        prio: 0x0100 + (CLASS_RANK[canon as usize] as u16) * 0x20,
        kind: KIND_POI,
        a: a_byte,
        b: b_byte,
        h: h_field,
        flags: flags_byte,
        off: entry_addr,
    })
}

impl MapJob {
    /// A blank job that has not been started; [`MapJob::step`] fails until [`MapJob::start`] is called.
    pub const fn new() -> MapJob {
        MapJob {
            hdr: NONE_HEADER,
            view: NONE_VIEW,
            pal: NONE_PAL,
            check: SegCheck::new(Seg::NONE),
            seg: Seg::NONE,
            bbox: (0, 0, 0, 0),
            vis: [0; MAX_VIS],
            nvis: 0,
            tile_scan: 0,
            ver_vti: 0,
            ver_seg: 0,
            ver_sub: VER_PICK,
            phase: PH_NOT_STARTED,
            layer: 0,
            vti: 0,
            seg_state: SegState::FRESH,
            glyph_sub: 0,
            glyph_ok: false,
            glyph_asc: 0,
            glyph_desc: 0,
            glyph_dir: 0,
            stats: JobStats {
                tiles: 0,
                chains: 0,
                features: 0,
                labels: 0,
                damaged: 0,
                skipped: 0,
            },
        }
    }

    /// The viewport the next redraw is for; set it before [`MapJob::start`].
    pub fn set_view(&mut self, view: Viewport) {
        self.view = view;
    }

    /// The viewport the job draws.
    pub fn view(&self) -> &Viewport {
        &self.view
    }

    /// The viewport, to pan it.
    pub fn view_mut(&mut self) -> &mut Viewport {
        &mut self.view
    }

    /// The palette the next redraw paints with; set it before [`MapJob::start`].
    pub fn set_palette(&mut self, pal: MapPalette) {
        self.pal = pal;
    }

    /// The palette the job paints with.
    pub fn palette(&self) -> &MapPalette {
        &self.pal
    }

    /// Prepares the job for a new redraw of its viewport and palette, resetting all page state.
    pub fn start(&mut self, hdr: Header) {
        *self = MapJob {
            hdr,
            view: self.view,
            pal: self.pal,
            phase: PH_INIT,
            ..MapJob::new()
        };
    }

    /// One page. `stations` fills the marks of the stations on the map area (it returns how many it wrote); the
    /// job asks for them when a label pass starts, so the screen reads its heard list only then.
    pub fn step(
        &mut self,
        read: Read,
        p: &mut dyn Painter,
        verified: &mut Verified,
        stations: &mut dyn FnMut(&mut [StationMark]) -> usize,
    ) -> JobStatus {
        match self.phase {
            PH_INIT => self.step_init(p),
            PH_TILES => self.step_tiles(read),
            PH_VERIFY => self.step_verify(read, verified),
            PH_GLYPH => self.step_glyph(read, verified),
            PH_DRAW_EARLY => self.step_labels(read, p, verified, stations, true),
            PH_LAYERS => self.step_layers(read, p, verified),
            PH_DRAW => self.step_labels(read, p, verified, stations, false),
            PH_DONE => JobStatus::Done,
            _ => JobStatus::Failed,
        }
    }

    pub fn done(&self) -> bool {
        self.phase == PH_DONE
    }

    pub fn stats(&self) -> JobStats {
        self.stats
    }

    // Never inlined: a copy of the fresh state in every page that starts a segment cost 328 B of flash.
    #[inline(never)]
    fn reset_segment(&mut self) {
        self.seg_state = SegState::FRESH;
    }

    fn stop_layer_tile(&mut self) {
        self.vti += 1;
        self.reset_segment();
    }

    #[inline(never)]
    fn step_init(&mut self, p: &mut dyn Painter) -> JobStatus {
        p.rect(0, 0, MAP_W, MAP_H, self.pal.land);
        self.phase = PH_TILES;
        self.tile_scan = 0;
        self.nvis = 0;
        JobStatus::More
    }

    #[inline(never)]
    fn step_tiles(&mut self, read: Read) -> JobStatus {
        if self.tile_scan >= self.hdr.ntiles {
            self.phase = PH_VERIFY;
            self.ver_vti = 0;
            self.ver_seg = 0;
            self.ver_sub = VER_PICK;
            return JobStatus::More;
        }
        let idx = self.tile_scan;
        let Some(t) = Tile::load(read, idx) else {
            self.phase = PH_FAILED;
            return JobStatus::Failed;
        };
        let (x0, y0, x1, y1) = self.view.grid_bbox();
        if t.touches(x0, y0, x1, y1) {
            if (self.nvis as usize) < MAX_VIS {
                self.vis[self.nvis as usize] = idx;
                self.nvis += 1;
                self.stats.tiles += 1;
            } else {
                self.stats.skipped += 1;
            }
        }
        self.tile_scan += 1;
        JobStatus::More
    }

    #[inline(never)]
    fn step_layers(&mut self, read: Read, p: &mut dyn Painter, verified: &mut Verified) -> JobStatus {
        let mut buf = [0u8; BUF_LEN];
        self.layers_work(&mut *read, p, &mut buf, verified)
    }

    fn layers_work(&mut self, read: Read, p: &mut dyn Painter, buf: &mut [u8; BUF_LEN], verified: &mut Verified) -> JobStatus {
        if self.layer >= 4 {
            self.phase = PH_DRAW;
            return JobStatus::More;
        }
        if self.vti >= self.nvis {
            self.layer += 1;
            self.vti = 0;
            self.reset_segment();
            return JobStatus::More;
        }
        let seg_k = match self.layer {
            0 => RESA,
            1 => HYDA,
            2 => ROADS,
            _ => RAIL,
        };
        if self.seg_state.lsub == 0 {
            let ti = self.vis[self.vti as usize];
            let Some(t) = Tile::load(&mut *read, ti) else {
                self.phase = PH_FAILED;
                return JobStatus::Failed;
            };
            let seg = t.seg[seg_k];
            self.seg = seg;
            self.bbox = (t.x0, t.y0, t.x1, t.y1);
            self.reset_segment();
            if seg.len == 0 {
                self.vti += 1;
                return JobStatus::More;
            }
            match verified.get(Verified::bit(ti, seg_k)) {
                Some(true) => {
                    self.seg_state.lsub = 2;
                    return JobStatus::More;
                }
                Some(false) => {
                    self.stats.damaged += 1;
                    self.stop_layer_tile();
                    return JobStatus::More;
                }
                None => {
                    self.check = SegCheck::new(seg);
                    self.seg_state.lsub = 1;
                    return JobStatus::More;
                }
            }
        }
        if self.seg_state.lsub == 1 {
            let ti = self.vis[self.vti as usize];
            let bit = Verified::bit(ti, seg_k);
            match hash_page(&mut self.check, buf, &mut *read) {
                Check::More => JobStatus::More,
                Check::Bad => {
                    verified.mark_bad(bit);
                    self.stats.damaged += 1;
                    self.stop_layer_tile();
                    JobStatus::More
                }
                Check::Ok => {
                    verified.mark_ok(bit);
                    self.seg_state.lsub = 2;
                    JobStatus::More
                }
            }
        } else {
            match self.layer {
                0 | 1 => self.poly_block_page(&mut *read, p, buf),
                2 => self.roads_block_page(&mut *read, p, buf),
                _ => self.rail_page(&mut *read, p, buf),
            }
        }
    }

    /// Reads a version 2 block header or scans block entries (32 a page), leaving `self.seg_state.pos` and
    /// `self.seg_state.v2_end` at the next block whose records are to be decoded. `Some(status)` means the page
    /// is finished.
    fn v2_prepare(&mut self, read: Read, seg: Seg, buf: &mut [u8; BUF_LEN]) -> Option<JobStatus> {
        match self.seg_state.v2_state {
            V2_HEAD => {
                let Some(h) = block_head(&mut *read, seg.addr(), 0, seg.len) else {
                    self.stats.damaged += 1;
                    self.stop_layer_tile();
                    return Some(JobStatus::More);
                };
                self.seg_state.v2_nbx = h.nbx;
                self.seg_state.v2_nby = h.nby;
                self.seg_state.v2_tab = h.entries_at;
                if self.layer == 2 {
                    // The RN string table sits after the entries and before the first records. Only its
                    // nstrings count is needed to decode RN runs; blocks are located by their own off.
                    let table_at = h
                        .entries_at
                        .checked_add(h.nblocks.checked_mul(BLOCK_ENTRY_LEN)?);
                    let Some(table_at) = table_at else {
                        self.stats.damaged += 1;
                        self.stop_layer_tile();
                        return Some(JobStatus::More);
                    };
                    let nstrings = {
                        let mut r = super::stream::Reader::new(&mut *read, seg.addr(), table_at, seg.len, &mut buf[..]);
                        r.svarint()
                    };
                    match nstrings {
                        Some(n) if (0..=0xFFFF).contains(&n) => self.seg_state.nstrings = n as u16,
                        _ => {
                            self.stats.damaged += 1;
                            self.stop_layer_tile();
                            return Some(JobStatus::More);
                        }
                    }
                }
                self.seg_state.v2_blk = 0;
                self.seg_state.v2_state = V2_ENTRY;
                Some(JobStatus::More)
            }
            V2_ENTRY => {
                let nblocks = self.seg_state.v2_nbx as u32 * self.seg_state.v2_nby as u32;
                let records_at = self.seg_state.v2_tab as u64 + nblocks as u64 * BLOCK_ENTRY_LEN as u64;
                let (vp_x0, vp_y0, vp_x1, vp_y1) = self.view.grid_bbox();
                let min_area = view::poly_min_area(self.view.scale_q16) as u64;
                let limit = view::road_class_limit(self.view.scale_q16) as u32;
                let (tx0, ty0, tx1, ty1) = self.bbox;
                let mut scanned = 0u32;
                while self.seg_state.v2_blk < nblocks && scanned < 32 {
                    let idx = self.seg_state.v2_blk;
                    let entry_at = seg
                        .addr()
                        .checked_add(self.seg_state.v2_tab)
                        .and_then(|a| a.checked_add(idx.checked_mul(BLOCK_ENTRY_LEN)?));
                    let Some(entry_at) = entry_at else {
                        self.stats.damaged += 1;
                        self.stop_layer_tile();
                        return Some(JobStatus::More);
                    };
                    let Some(e) = block_entry(&mut *read, entry_at) else {
                        self.stats.damaged += 1;
                        self.stop_layer_tile();
                        return Some(JobStatus::More);
                    };
                    let next_off = if idx + 1 < nblocks {
                        let Some(ne) = block_entry(&mut *read, entry_at + BLOCK_ENTRY_LEN) else {
                            self.stats.damaged += 1;
                            self.stop_layer_tile();
                            return Some(JobStatus::More);
                        };
                        ne.off
                    } else {
                        seg.len
                    };
                    let count = e.count as u32;
                    let valid = e.off <= seg.len
                        && (e.off as u64) >= records_at
                        && e.off <= next_off
                        && (count == 0 || (e.off < seg.len && e.off < next_off));
                    if !valid {
                        self.stats.damaged += 1;
                        self.stop_layer_tile();
                        return Some(JobStatus::More);
                    }
                    let bx = (idx % self.seg_state.v2_nbx as u32) as i64;
                    let by = (idx / self.seg_state.v2_nbx as u32) as i64;
                    let rx0 = tx0 as i64 + bx * BLOCK as i64;
                    let rx1 = (tx0 as i64 + (bx + 1) * BLOCK as i64).min(tx1 as i64);
                    let ry0 = ty0 as i64 + by * BLOCK as i64;
                    let ry1 = (ty0 as i64 + (by + 1) * BLOCK as i64).min(ty1 as i64);
                    let reach = e.reach as i64;
                    let meets = vp_x0 as i64 <= rx1 + reach
                        && rx0 - reach <= vp_x1 as i64
                        && vp_y0 as i64 <= ry1 + reach
                        && ry0 - reach <= vp_y1 as i64;
                    let skip_key = if self.layer == 2 {
                        e.key > limit
                    } else {
                        (e.key as u64) < min_area
                    };
                    if !meets || skip_key || e.count == 0 {
                        self.seg_state.v2_blk += 1;
                        scanned += 1;
                        continue;
                    }
                    self.seg_state.pos = e.off;
                    self.seg_state.v2_end = next_off.min(seg.len);
                    self.seg_state.v2_left = e.count;
                    self.seg_state.v2_blk = idx + 1;
                    self.seg_state.v2_state = V2_RECORDS;
                    return Some(JobStatus::More);
                }
                if self.seg_state.v2_blk >= nblocks {
                    self.stop_layer_tile();
                }
                Some(JobStatus::More)
            }
            _ => None,
        }
    }

    #[inline(never)]
    fn poly_block_page(&mut self, read: Read, p: &mut dyn Painter, buf: &mut [u8; BUF_LEN]) -> JobStatus {
        let seg = self.seg;
        if let Some(st) = self.v2_prepare(read, seg, buf) {
            return st;
        }
        let color = if self.layer == 0 { self.pal.resa } else { self.pal.water };
        let mut bseg = seg;
        bseg.len = self.seg_state.v2_end;
        if self.seg_state.big {
            let ya = self.seg_state.slab_y as i32;
            let yb = (ya + self.seg_state.slab_h as i32).min(MAP_H);
            let mut poly = PolyBuf::new();
            let mut clip = BandClip::new(ya, yb);
            match decode_band_feature(
                &mut *read,
                bseg,
                self.seg_state.feat_start,
                &mut clip,
                &self.view,
                buf,
                &mut poly,
            ) {
                BandDec::Damaged => {
                    self.stats.damaged += 1;
                    self.stop_layer_tile();
                }
                BandDec::Overflow => {
                    if self.seg_state.slab_h > 1 {
                        self.seg_state.slab_h /= 2;
                    } else {
                        self.stats.damaged += 1;
                        self.seg_state.slab_y += 1;
                        if self.seg_state.slab_y as i32 >= MAP_H {
                            self.seg_state.big = false;
                            self.seg_state.pos = self.seg_state.feat_end;
                        }
                    }
                }
                BandDec::Ok => {
                    fill_poly(&poly, color, p);
                    self.seg_state.slab_y += self.seg_state.slab_h as u16;
                    if self.seg_state.slab_y as i32 >= MAP_H {
                        self.seg_state.big = false;
                        self.seg_state.pos = self.seg_state.feat_end;
                    }
                }
            }
            return JobStatus::More;
        }
        if self.seg_state.v2_left == 0 {
            self.seg_state.v2_state = V2_ENTRY;
            return JobStatus::More;
        }
        if self.seg_state.pos >= self.seg_state.v2_end {
            self.stats.damaged += 1;
            self.stop_layer_tile();
            return JobStatus::More;
        }
        let start = self.seg_state.pos;
        let mut poly = PolyBuf::new();
        match decode_poly_feature(&mut *read, bseg, start, &self.view, buf, &mut poly) {
            PolyDec::End => {
                self.seg_state.v2_state = V2_ENTRY;
            }
            PolyDec::Damaged => {
                self.stats.damaged += 1;
                self.stop_layer_tile();
            }
            PolyDec::Feature { end, area, fit } => {
                if area < view::poly_min_area(self.view.scale_q16) as u64 {
                    self.seg_state.v2_state = V2_ENTRY;
                } else {
                    self.stats.features += 1;
                    self.seg_state.v2_left -= 1;
                    if fit {
                        fill_poly(&poly, color, p);
                        self.seg_state.pos = end;
                    } else {
                        self.seg_state.big = true;
                        self.seg_state.feat_start = start;
                        self.seg_state.feat_end = end;
                        self.seg_state.slab_y = 0;
                        self.seg_state.slab_h = 32;
                    }
                }
            }
        }
        JobStatus::More
    }

    #[inline(never)]
    fn roads_block_page(&mut self, read: Read, p: &mut dyn Painter, buf: &mut [u8; BUF_LEN]) -> JobStatus {
        let seg = self.seg;
        if let Some(st) = self.v2_prepare(read, seg, buf) {
            return st;
        }
        let limit = view::road_class_limit(self.view.scale_q16);
        let mut r = super::stream::Reader::new(
            &mut *read,
            seg.addr(),
            self.seg_state.pos,
            self.seg_state.v2_end,
            &mut buf[..],
        );
        let mut chains = 0u32;
        while chains < 32 && self.seg_state.v2_left > 0 {
            if r.pos() >= self.seg_state.v2_end {
                self.stats.damaged += 1;
                self.stop_layer_tile();
                return JobStatus::More;
            }
            let mut runs = ClassRuns::new();
            match chain_classes(&mut r, self.seg_state.nstrings, &mut runs) {
                Err(_) => {
                    self.stats.damaged += 1;
                    self.stop_layer_tile();
                    return JobStatus::More;
                }
                Ok(false) => {
                    self.stats.damaged += 1;
                    self.stop_layer_tile();
                    return JobStatus::More;
                }
                Ok(true) => {
                    // The chain's class key is its best (lowest-numbered) edge class.
                    let mut primary = 3u8;
                    for k in 0..runs.nruns as usize {
                        if runs.len[k] > 0 && runs.class[k] < primary {
                            primary = runs.class[k];
                        }
                    }
                    if primary > limit {
                        self.seg_state.v2_state = V2_ENTRY;
                        return JobStatus::More;
                    }
                    let n = runs.n as usize;
                    let (mut x, mut y) = (0i32, 0i32);
                    let (mut ppx, mut ppy) = (0i32, 0i32);
                    let mut run_k = 0usize;
                    let mut run_left = if runs.nruns > 0 { runs.len[0] as i32 } else { 0 };
                    let mut cls = if runs.nruns > 0 { runs.class[0] } else { 0 };
                    let mut bad = false;
                    for j in 0..n {
                        if point(&mut r, &mut x, &mut y).is_err() {
                            bad = true;
                            break;
                        }
                        let (px, py) = self.view.project(x, y);
                        if j > 0 {
                            if let Some((ax, ay, bx, by)) = clip_line(ppx, ppy, px, py) {
                                p.line(ax, ay, bx, by, self.pal.road[cls as usize], cls == 0);
                            }
                            run_left -= 1;
                            if run_left <= 0 && run_k + 1 < runs.nruns as usize {
                                run_k += 1;
                                run_left = runs.len[run_k] as i32;
                                cls = runs.class[run_k];
                            }
                        }
                        ppx = px;
                        ppy = py;
                    }
                    if bad {
                        self.stats.damaged += 1;
                        self.stop_layer_tile();
                        return JobStatus::More;
                    }
                    self.stats.chains += 1;
                    self.seg_state.v2_left -= 1;
                    chains += 1;
                }
            }
        }
        self.seg_state.pos = r.pos();
        if self.seg_state.v2_left == 0 {
            self.seg_state.v2_state = V2_ENTRY;
        }
        JobStatus::More
    }

    #[inline(never)]
    fn rail_page(&mut self, read: Read, p: &mut dyn Painter, buf: &mut [u8; BUF_LEN]) -> JobStatus {
        let seg = self.seg;
        if self.seg_state.pos >= seg.len {
            self.stop_layer_tile();
            return JobStatus::More;
        }
        let mut r = super::stream::Reader::new(&mut *read, seg.addr(), self.seg_state.pos, seg.len, &mut buf[..]);
        let mut chains = 0u32;
        while chains < 32 {
            match line_count(&mut r) {
                Err(_) => {
                    self.stats.damaged += 1;
                    self.stop_layer_tile();
                    return JobStatus::More;
                }
                Ok(None) => {
                    self.stop_layer_tile();
                    return JobStatus::More;
                }
                Ok(Some(n)) => {
                    let (mut x, mut y) = (0i32, 0i32);
                    let (mut ppx, mut ppy) = (0i32, 0i32);
                    let mut bad = false;
                    for j in 0..n as usize {
                        if point(&mut r, &mut x, &mut y).is_err() {
                            bad = true;
                            break;
                        }
                        let (px, py) = self.view.project(x, y);
                        if j > 0 {
                            if let Some((ax, ay, bx, by)) = clip_line(ppx, ppy, px, py) {
                                p.line(ax, ay, bx, by, self.pal.rail, false);
                            }
                        }
                        ppx = px;
                        ppy = py;
                    }
                    if bad {
                        self.stats.damaged += 1;
                        self.stop_layer_tile();
                        return JobStatus::More;
                    }
                    self.stats.chains += 1;
                    chains += 1;
                }
            }
        }
        self.seg_state.pos = r.pos();
        JobStatus::More
    }

    /// The CRC of the segments a label pass reads (each visible tile's POIs, text table, anchors and roads), a
    /// page at a time. A segment already marked this visit is skipped; a bad one is marked so and counted (the
    /// roads segment is counted by the layers, when it is their turn to draw it).
    #[inline(never)]
    fn step_verify(&mut self, read: Read, verified: &mut Verified) -> JobStatus {
        let mut buf = [0u8; BUF_LEN];
        loop {
            if self.ver_vti as usize >= self.nvis as usize {
                self.phase = PH_GLYPH;
                self.glyph_sub = 0;
                return JobStatus::More;
            }
            let ti = self.vis[self.ver_vti as usize];
            if self.ver_sub == VER_PICK {
                if self.ver_seg as usize >= LABEL_SEGS.len() {
                    self.ver_vti += 1;
                    self.ver_seg = 0;
                    continue;
                }
                let k = LABEL_SEGS[self.ver_seg as usize];
                self.ver_seg += 1;
                let Some(t) = Tile::load(&mut *read, ti) else {
                    self.phase = PH_FAILED;
                    return JobStatus::Failed;
                };
                let seg = t.seg[k];
                if seg.len == 0 || verified.get(Verified::bit(ti, k)).is_some() {
                    continue;
                }
                self.check = SegCheck::new(seg);
                self.ver_sub = VER_HASH;
            }
            let k = LABEL_SEGS[self.ver_seg as usize - 1];
            match hash_page(&mut self.check, &mut buf, &mut *read) {
                Check::More => return JobStatus::More,
                Check::Bad => {
                    verified.mark_bad(Verified::bit(ti, k));
                    if k != ROADS {
                        self.stats.damaged += 1;
                    }
                    self.ver_sub = VER_PICK;
                }
                Check::Ok => {
                    verified.mark_ok(Verified::bit(ti, k));
                    self.ver_sub = VER_PICK;
                }
            }
        }
    }

    /// One pass over the labels: the stations and every visible tile's POIs and anchors are gathered into a pool
    /// in this frame, placed against each other, and the placed ones drawn. Nothing about the labels is kept
    /// between the passes, so the pass after the base layers gathers and places again and draws the same
    /// picture. `early` is the pass before the base layers. A key or knob that waits while the pass runs makes
    /// it stop ([`Painter::pause`]); the next step runs it again from its start.
    #[inline(never)]
    fn step_labels(
        &mut self,
        read: Read,
        p: &mut dyn Painter,
        verified: &Verified,
        stations: &mut dyn FnMut(&mut [StationMark]) -> usize,
        early: bool,
    ) -> JobStatus {
        let (ta, td) = p.text_metrics();
        let utf8_h = self.utf8_height(ta, td);
        let mut pool = Pool::new();
        let mut st = [StationText {
            call: [0; ST_SIZE],
            len: 0,
        }; MAX_ST];
        let mut buf = [0u8; BUF_LEN];

        // The stations on the map, in the order the screen gives them.
        let mut marks = [StationMark {
            x: 0,
            y: 0,
            call: [0; ST_SIZE],
            call_len: 0,
        }; MAX_ST];
        let n = stations(&mut marks).min(MAX_ST);
        for m in marks[..n].iter() {
            let (x, y) = (m.x as i32, m.y as i32);
            if !(0..MAP_W).contains(&x) || !(0..MAP_H).contains(&y) {
                continue;
            }
            let i = pool.n[0] as usize;
            if i >= MAX_ST {
                break;
            }
            let len = (m.call_len as usize).min(ST_SIZE);
            st[i] = StationText {
                call: m.call,
                len: len as u8,
            };
            pool.add(Cand {
                x: m.x,
                y: m.y,
                w_full: width_u16(p, &m.call[..len]),
                w_init: 0,
                prio: i as u16,
                kind: KIND_STATION,
                a: len as u8,
                b: 0,
                h: 0,
                flags: 0,
                off: i as u32,
            });
        }

        // Each visible tile's POIs and anchors.
        for vi in 0..self.nvis as usize {
            let ti = self.vis[vi];
            let Some(t) = Tile::load(&mut *read, ti) else {
                self.phase = PH_FAILED;
                return JobStatus::Failed;
            };
            if t.seg[POI].len != 0
                && verified.get(Verified::bit(ti, POI)) == Some(true)
                && verified.get(Verified::bit(ti, TEXT)) == Some(true)
            {
                match self.gather_poi(&mut *read, p, &t, vi as u8, &mut pool, &mut buf) {
                    Gather::Done => {}
                    // The second pass gathers the same data again: what it finds is counted once.
                    Gather::Damaged if early => self.stats.damaged += 1,
                    Gather::Damaged => {}
                    Gather::Paused => return JobStatus::More,
                }
            }
            // The anchors' road numbers come out of the roads segment: a tile whose roads are damaged has none.
            let roads_ok = t.seg[ROADS].len == 0 || verified.get(Verified::bit(ti, ROADS)) == Some(true);
            if t.seg[ANCHORS].len != 0
                && t.n_anchors != 0
                && verified.get(Verified::bit(ti, ANCHORS)) == Some(true)
                && roads_ok
            {
                match self.gather_anchors(&mut *read, p, &t, &mut pool, early) {
                    Gather::Done => {}
                    Gather::Damaged if early => self.stats.damaged += 1,
                    Gather::Damaged => {}
                    Gather::Paused => return JobStatus::More,
                }
            }
        }

        // A UTF-8 name's height comes from the glyph segment's header; without it the name has no box and is
        // not placed.
        let line_h = (self.glyph_asc as u32 + self.glyph_desc as u32).min(255) as u8;
        for c in pool.c[8..8 + pool.n[1] as usize].iter_mut() {
            if c.kind == KIND_POI && c.flags & 0x10 != 0 {
                if self.glyph_ok {
                    c.h = line_h;
                } else {
                    c.w_full = 0;
                }
            }
        }
        let zero = Placed {
            cand: 0,
            level: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
        let mut out = [zero; POOL];
        let n = label::place(&pool, utf8_h, ta, td, &mut out);
        for (i, pl) in out[..n].iter().enumerate() {
            self.draw_one(&mut *read, p, &pool.c[pl.cand as usize], pl.level, &st, ta, td, utf8_h);
            if !early {
                self.stats.labels += 1;
            }
            if (i + 1) % 8 == 0 && p.pause() {
                return JobStatus::More;
            }
        }
        if early {
            self.phase = PH_LAYERS;
            self.layer = 0;
            self.vti = 0;
            self.reset_segment();
            JobStatus::More
        } else {
            self.phase = PH_DONE;
            JobStatus::Done
        }
    }

    /// A tile's POI labels into `pool`: the points inside the map area, each with its text entry's widths.
    fn gather_poi(
        &mut self,
        read: Read,
        p: &mut dyn Painter,
        t: &Tile,
        slot: u8,
        pool: &mut Pool,
        buf: &mut [u8; BUF_LEN],
    ) -> Gather {
        let seg = t.seg[POI];
        let (ta, td) = p.text_metrics();
        let th = (ta + td).max(1);
        let head = {
            let mut r = super::stream::Reader::new(&mut *read, seg.addr(), 0, seg.len, &mut buf[..]);
            poi_head(&mut r)
        };
        let Some(head) = head else {
            return Gather::Damaged;
        };
        let mut pos = head.points_at;
        let mut left = head.n_points;
        let (mut x, mut y) = (0i32, 0i32);
        let mut recs = [(0i32, 0i32, 0i32, 0i32); 16];
        while left > 0 {
            // Sixteen points at a time: the reader is dropped before the text entries are read.
            let mut rec_n = 0usize;
            let mut bad = false;
            {
                let mut r = super::stream::Reader::new(&mut *read, seg.addr(), pos, seg.len, &mut buf[..]);
                while rec_n < 16 && left > 0 {
                    let Some(cid) = r.svarint() else {
                        bad = true;
                        break;
                    };
                    let Some(nid) = r.svarint() else {
                        bad = true;
                        break;
                    };
                    if point(&mut r, &mut x, &mut y).is_err()
                        || cid < 0
                        || cid >= head.n_classes as i32
                        || nid < 0
                        || nid >= head.n_names as i32
                    {
                        bad = true;
                        break;
                    }
                    recs[rec_n] = (cid, nid, x, y);
                    rec_n += 1;
                    left -= 1;
                    pos = r.pos();
                }
            }
            if bad {
                return Gather::Damaged;
            }
            for &(cid, nid, gx, gy) in recs[..rec_n].iter() {
                let Some(canon) = class_index(head.class[cid as usize]) else {
                    continue;
                };
                if CLASS_RANK[canon as usize] > view::poi_rank_limit(self.view.scale_q16) {
                    continue;
                }
                let (px, py) = self.view.project(gx, gy);
                if !(0..MAP_W).contains(&px) || !(0..MAP_H).contains(&py) {
                    continue;
                }
                let utf8 = self.hdr.class_utf8(canon);
                match make_poi_cand(&mut *read, t, nid as u16, slot, canon, utf8, px, py, th, p) {
                    Ok(c) => pool.add(c),
                    Err(()) => return Gather::Damaged,
                }
            }
            if p.pause() {
                return Gather::Paused;
            }
        }
        Gather::Done
    }

    /// A tile's road numbers into `pool`: the anchors inside the map area whose class the view still shows.
    fn gather_anchors(&mut self, read: Read, p: &mut dyn Painter, t: &Tile, pool: &mut Pool, count: bool) -> Gather {
        let seg = t.seg[ANCHORS];
        let roads = t.seg[ROADS];
        let limit = view::road_class_limit(self.view.scale_q16);
        let (ta, td) = p.text_metrics();
        let th = (ta + td).max(1).clamp(1, 255) as u8;
        let mut i = 0u16;
        while i < t.n_anchors {
            let stop = i.saturating_add(64).min(t.n_anchors);
            while i < stop {
                let rec_off = i as u32 * 12;
                if rec_off as u64 + 12 > seg.len as u64 {
                    return Gather::Damaged;
                }
                let Some(rec_addr) = seg.addr().checked_add(rec_off) else {
                    return Gather::Damaged;
                };
                let mut rec = [0u8; 12];
                if !read_at(&mut *read, rec_addr, &mut rec) {
                    return Gather::Damaged;
                }
                let x_rel = le16(&rec, 0);
                let y_rel = le16(&rec, 2);
                let rn_off = le32(&rec, 4);
                let rn_len = rec[8];
                let cls = rec[9];
                let prio = rec[10];
                if !(1..=8).contains(&rn_len) || cls > 2 {
                    return Gather::Damaged;
                }
                if prio > 5 {
                    if count {
                        self.stats.damaged += 1;
                    }
                    i += 1;
                    continue;
                }
                if cls <= limit {
                    let gx = (t.x0 as i64 + x_rel as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                    let gy = (t.y0 as i64 + y_rel as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                    let (px, py) = self.view.project(gx, gy);
                    if (0..MAP_W).contains(&px) && (0..MAP_H).contains(&py) {
                        let rn_end = (rn_off as u64).checked_add(rn_len as u64);
                        if rn_end.is_none_or(|e| e > roads.len as u64) {
                            return Gather::Damaged;
                        }
                        let Some(rn_addr) = roads.addr().checked_add(rn_off) else {
                            return Gather::Damaged;
                        };
                        let mut rn = [0u8; 8];
                        if !read_at(&mut *read, rn_addr, &mut rn[..rn_len as usize]) {
                            return Gather::Damaged;
                        }
                        let w = width_u16(p, &rn[..rn_len as usize]);
                        pool.add(Cand {
                            x: clamp_i16(px),
                            y: clamp_i16(py),
                            w_full: w,
                            w_init: 0,
                            prio: 0x0800 + (cls as u16) * 0x40 + (prio as u16) * 8,
                            kind: KIND_ROAD,
                            a: rn_len,
                            b: 0,
                            h: th,
                            flags: 0,
                            off: rn_addr,
                        });
                    }
                }
                i += 1;
            }
            if p.pause() {
                return Gather::Paused;
            }
        }
        Gather::Done
    }

    #[inline(never)]
    fn step_glyph(&mut self, read: Read, verified: &mut Verified) -> JobStatus {
        if !self.hdr.class_mode.contains(&1) {
            self.phase = PH_DRAW_EARLY;
            return JobStatus::More;
        }
        match self.glyph_sub {
            0 => {
                let seg = self.hdr.glyph;
                if seg.len < 32 {
                    self.stats.damaged += 1;
                    self.glyph_ok = false;
                    self.phase = PH_DRAW_EARLY;
                    return JobStatus::More;
                }
                let bit = Verified::glyph_bit();
                match verified.get(bit) {
                    Some(true) => self.glyph_sub = 2,
                    Some(false) => {
                        self.stats.damaged += 1;
                        self.glyph_ok = false;
                        self.phase = PH_DRAW_EARLY;
                    }
                    None => {
                        self.check = SegCheck::new(seg);
                        self.glyph_sub = 1;
                    }
                }
                JobStatus::More
            }
            1 => {
                let bit = Verified::glyph_bit();
                let mut buf = [0u8; BUF_LEN];
                let res = hash_page(&mut self.check, &mut buf, &mut *read);
                match res {
                    Check::More => JobStatus::More,
                    Check::Bad => {
                        verified.mark_bad(bit);
                        self.stats.damaged += 1;
                        self.glyph_ok = false;
                        self.phase = PH_DRAW_EARLY;
                        JobStatus::More
                    }
                    Check::Ok => {
                        verified.mark_ok(bit);
                        self.glyph_sub = 2;
                        JobStatus::More
                    }
                }
            }
            _ => {
                let seg = self.hdr.glyph;
                let mut h = [0u8; 32];
                let ok = read_at(&mut *read, seg.addr(), &mut h) && h[..4] == GLYPH_MAGIC && le16(&h, 4) == 1;
                let mut good = false;
                if ok {
                    let asc = le16(&h, 6);
                    let desc = le16(&h, 8);
                    let mut dir_off = le32(&h, 16);
                    if dir_off < 32 {
                        dir_off = 32;
                    }
                    let dir_end = (dir_off as u64).checked_add(12 * self.hdr.glyph_count as u64);
                    if dir_end.is_some_and(|e| e <= seg.len as u64) {
                        self.glyph_asc = asc;
                        self.glyph_desc = desc;
                        self.glyph_dir = dir_off;
                        self.glyph_ok = true;
                        good = true;
                    }
                }
                if !good {
                    self.stats.damaged += 1;
                    self.glyph_ok = false;
                }
                self.phase = PH_DRAW_EARLY;
                JobStatus::More
            }
        }
    }

    fn utf8_height(&self, ta: i32, td: i32) -> i32 {
        if self.glyph_ok {
            self.glyph_asc as i32 + self.glyph_desc as i32
        } else {
            (ta + td).max(1)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_one(
        &self,
        read: Read,
        p: &mut dyn Painter,
        c: &Cand,
        level: u8,
        st: &[StationText; MAX_ST],
        ta: i32,
        td: i32,
        utf8_h: i32,
    ) {
        let (bx, by, bw, bh) = box_of(c, level, utf8_h, ta, td);
        let (bx, by) = (bx as i32, by as i32);
        match c.kind {
            KIND_STATION => {
                if level != 0 {
                    return;
                }
                let si = c.off as usize;
                if si >= MAX_ST {
                    return;
                }
                let s = st[si];
                let len = (c.a as usize).min(ST_SIZE).min(s.len as usize);
                if len == 0 || bw <= 0 {
                    return;
                }
                p.rect(bx, by, bw, bh, self.pal.label_bg);
                p.text(bx, by + ta, &s.call[..len], self.pal.station_text, self.pal.label_bg);
            }
            KIND_POI => {
                let class = (c.flags & 0x0F) as usize;
                if level <= 1 {
                    p.rect(bx, by, bw, bh, self.pal.label_bg);
                    if level == 1 {
                        let n_init = (c.a & 0x1F) as usize;
                        if n_init > 0 && n_init <= 16 {
                            if let Some(addr) = c.off.checked_add(12) {
                                let mut buf = [0u8; 16];
                                if read_at(&mut *read, addr, &mut buf[..n_init]) {
                                    p.text(bx, by + ta, &buf[..n_init], self.pal.poi_text, self.pal.label_bg);
                                }
                            }
                        }
                    } else if c.flags & 0x10 != 0 {
                        self.draw_glyphs(&mut *read, p, c, bx, by);
                    } else {
                        self.draw_pinyin(&mut *read, p, c, bx, by, ta);
                    }
                }
                if class < 10 {
                    draw_symbol(p, class, c.x as i32, c.y as i32, self.pal.poi[class]);
                }
            }
            KIND_ROAD => {
                if level != 0 {
                    return;
                }
                let rn_len = c.a as usize;
                if rn_len == 0 || rn_len > 8 || bw <= 0 {
                    return;
                }
                let mut rn = [0u8; 8];
                if !read_at(&mut *read, c.off, &mut rn[..rn_len]) {
                    return;
                }
                p.rect(bx, by, bw, bh, self.pal.label_bg);
                p.text(bx, by + ta, &rn[..rn_len], self.pal.road_text, self.pal.label_bg);
            }
            _ => {}
        }
    }

    #[inline(never)]
    fn draw_glyphs(&self, read: Read, p: &mut dyn Painter, c: &Cand, x: i32, y: i32) {
        if !self.glyph_ok {
            return;
        }
        let n_init = (c.a & 0x1F) as usize;
        let n_glyph = c.b as usize;
        if n_init > 16 || n_glyph == 0 || n_glyph > 32 {
            return;
        }
        let Some(idx_addr) = c.off.checked_add(12).and_then(|v| v.checked_add(n_init as u32)) else {
            return;
        };
        let mut gbuf = [0u8; 64];
        if !read_at(&mut *read, idx_addr, &mut gbuf[..n_glyph * 2]) {
            return;
        }
        let base = self.hdr.glyph.addr();
        let seg_len = self.hdr.glyph.len as u64;
        let mut pen = x;
        let baseline = y + self.glyph_asc as i32;
        let mut bits = [0u8; 256];
        for gi in 0..n_glyph {
            let idx = le16(&gbuf, gi * 2) as u32;
            if idx >= self.hdr.glyph_count {
                break;
            }
            let Some(dir_rel) = self.glyph_dir.checked_add(idx.saturating_mul(12)) else {
                break;
            };
            if dir_rel as u64 + 12 > seg_len {
                break;
            }
            let Some(dir_addr) = base.checked_add(dir_rel) else {
                break;
            };
            let mut db = [0u8; 12];
            if !read_at(&mut *read, dir_addr, &mut db) {
                break;
            }
            let w = db[0] as i32;
            let h = db[1] as i32;
            let xb = db[2] as i8 as i32;
            let yb = db[3] as i8 as i32;
            let adv = db[4] as i32;
            let rle_len = le16(&db, 6) as usize;
            let data_off = le32(&db, 8);
            if !(1..=32).contains(&w)
                || !(1..=32).contains(&h)
                || !(1..=32).contains(&adv)
                || !(1..=256).contains(&rle_len)
                || data_off as u64 + rle_len as u64 > seg_len
            {
                break;
            }
            let Some(data_addr) = base.checked_add(data_off) else {
                break;
            };
            if !read_at(&mut *read, data_addr, &mut bits[..rle_len]) {
                break;
            }
            p.glyph(
                pen + xb,
                baseline + yb,
                w,
                h,
                &bits[..rle_len],
                self.pal.poi_text,
                self.pal.label_bg,
            );
            pen += adv;
        }
    }

    #[inline(never)]
    fn draw_pinyin(&self, read: Read, p: &mut dyn Painter, c: &Cand, x: i32, y: i32, ta: i32) {
        let py_len = c.b as usize;
        if py_len == 0 || py_len > 96 {
            return;
        }
        let mut h = [0u8; 12];
        if !read_at(&mut *read, c.off, &mut h) {
            return;
        }
        let zh_len = h[3] as u64;
        let poi_off = le32(&h, 8) as u64;
        let slot = ((c.flags >> 5) & 7) as usize | ((((c.a >> 5) & 1) as usize) << 3);
        if slot >= self.nvis as usize {
            return;
        }
        let Some(tile) = Tile::load(&mut *read, self.vis[slot]) else {
            return;
        };
        let poi = tile.seg[POI];
        let Some(rel) = poi_off.checked_add(2).and_then(|v| v.checked_add(zh_len)) else {
            return;
        };
        let Some(end) = rel.checked_add(py_len as u64) else {
            return;
        };
        if end > poi.len as u64 {
            return;
        }
        let Some(addr) = poi.addr().checked_add(rel as u32) else {
            return;
        };
        let mut py = [0u8; 96];
        if !read_at(&mut *read, addr, &mut py[..py_len]) {
            return;
        }
        p.text(x, y + ta, &py[..py_len], self.pal.poi_text, self.pal.label_bg);
    }
}

fn draw_symbol(p: &mut dyn Painter, class: usize, px: i32, py: i32, color: u16) {
    match class {
        0..=2 => p.rect(px - 2, py - 2, 5, 5, color),
        3 => {
            p.rect(px - 2, py, 5, 1, color);
            p.rect(px, py - 2, 1, 5, color);
        }
        4 | 6 | 7 => {
            let rows = [(3, 1), (2, 3), (1, 5), (0, 7), (0, 7)];
            for (i, &(dx, w)) in rows.iter().enumerate() {
                p.rect(px - 3 + dx, py - 2 + i as i32, w, 1, color);
            }
        }
        5 => p.rect(px - 1, py - 1, 3, 3, color),
        8 => {
            let rows = [(0, 1), (-1, 3), (-2, 5), (-1, 3), (0, 1)];
            for (i, &(dx, w)) in rows.iter().enumerate() {
                p.rect(px + dx, py - 2 + i as i32, w, 1, color);
            }
        }
        9 => {
            let rows = [(-1, 3), (-2, 5), (-2, 5), (-2, 5), (-1, 3)];
            for (i, &(dx, w)) in rows.iter().enumerate() {
                p.rect(px + dx, py - 2 + i as i32, w, 1, color);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use crate::layout::MAP;
    use crate::part::crc32;
    use crate::tmap::image::VERSION;
    use std::format;
    use std::vec;
    use std::vec::Vec;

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

    struct RoadChain {
        pts: Vec<(i32, i32)>,
        classes: Vec<(u8, u8)>,
        mixed: bool,
        rn: i32,
    }

    fn road_record(c: &RoadChain) -> Vec<u8> {
        let mut s = Vec::new();
        put(&mut s, c.pts.len() as i32);
        if c.mixed {
            s.push(3);
            put(&mut s, c.classes.len() as i32);
            for &(len, cls) in &c.classes {
                put(&mut s, len as i32 - 1);
                s.push(cls);
            }
        } else {
            s.push(c.classes[0].1);
        }
        put(&mut s, c.rn);
        let (mut px, mut py) = (0, 0);
        for &(x, y) in &c.pts {
            put(&mut s, x - px);
            put(&mut s, y - py);
            px = x;
            py = y;
        }
        s
    }

    fn roads_head(rns: &[&str]) -> (Vec<u8>, Vec<u32>) {
        let mut s = vec![3u8];
        put(&mut s, rns.len() as i32);
        let mut roffs = Vec::new();
        for r in rns {
            put(&mut s, r.len() as i32);
            roffs.push(s.len() as u32);
            s.extend_from_slice(r.as_bytes());
        }
        (s, roffs)
    }

    fn rail(chains: &[Vec<(i32, i32)>]) -> Vec<u8> {
        let mut s = Vec::new();
        for pts in chains {
            put(&mut s, pts.len() as i32);
            let (mut px, mut py) = (0, 0);
            for &(x, y) in pts {
                put(&mut s, x - px);
                put(&mut s, y - py);
                px = x;
                py = y;
            }
        }
        s
    }

    fn poly_record(rings: &[Vec<(i32, i32)>]) -> Vec<u8> {
        let mut s = Vec::new();
        put(&mut s, rings.len() as i32);
        for ring in rings {
            put(&mut s, ring.len() as i32);
            let (mut px, mut py) = (0, 0);
            for &(x, y) in ring {
                put(&mut s, x - px);
                put(&mut s, y - py);
                px = x;
                py = y;
            }
        }
        s
    }

    struct BlockRec {
        bytes: Vec<u8>,
        bbox: (i32, i32, i32, i32),
        key: u32,
        rank: i64,
    }

    fn point_bbox(pts: impl Iterator<Item = (i32, i32)>) -> (i32, i32, i32, i32) {
        let mut b = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for (x, y) in pts {
            b.0 = b.0.min(x);
            b.1 = b.1.min(y);
            b.2 = b.2.max(x);
            b.3 = b.3.max(y);
        }
        b
    }

    fn net_area(rings: &[Vec<(i32, i32)>]) -> u64 {
        let mut area = 0i64;
        for ring in rings {
            let mut a = 0i64;
            for i in 0..ring.len() {
                let (x1, y1) = ring[i];
                let (x2, y2) = ring[(i + 1) % ring.len()];
                a += x1 as i64 * y2 as i64 - x2 as i64 * y1 as i64;
            }
            area += a;
        }
        area.unsigned_abs()
    }

    fn build_blocks(
        table: &[u8],
        bbox: (i32, i32, i32, i32),
        mut recs: Vec<BlockRec>,
        roads_key: bool,
    ) -> (Vec<u8>, u32) {
        let (x0, y0, x1, y1) = bbox;
        let nbx = (((x1 - x0) as i64 + BLOCK as i64 - 1) / BLOCK as i64).max(1) as u16;
        let nby = (((y1 - y0) as i64 + BLOCK as i64 - 1) / BLOCK as i64).max(1) as u16;
        let nblocks = nbx as usize * nby as usize;
        let mut groups: Vec<Vec<BlockRec>> = (0..nblocks).map(|_| Vec::new()).collect();
        for r in recs.drain(..) {
            let cx = (r.bbox.0 as i64 + r.bbox.2 as i64).div_euclid(2);
            let cy = (r.bbox.1 as i64 + r.bbox.3 as i64).div_euclid(2);
            let bx = ((cx - x0 as i64).div_euclid(BLOCK as i64)).clamp(0, nbx as i64 - 1) as usize;
            let by = ((cy - y0 as i64).div_euclid(BLOCK as i64)).clamp(0, nby as i64 - 1) as usize;
            groups[by * nbx as usize + bx].push(r);
        }
        for g in &mut groups {
            g.sort_by_key(|r| r.rank);
        }
        let table_off = 8 + nblocks * 12;
        let base = table_off + table.len();
        let mut entries = Vec::new();
        let mut body: Vec<u8> = Vec::new();
        for (idx, g) in groups.iter().enumerate() {
            let bx = (idx % nbx as usize) as i32;
            let by = (idx / nbx as usize) as i32;
            let rx0 = x0 + bx * BLOCK;
            let rx1 = (x0 + (bx + 1) * BLOCK).min(x1);
            let ry0 = y0 + by * BLOCK;
            let ry1 = (y0 + (by + 1) * BLOCK).min(y1);
            let off = (base + body.len()) as u32;
            let mut reach = 0i32;
            let mut key: Option<u32> = None;
            for r in g {
                reach = reach
                    .max(rx0 - r.bbox.0)
                    .max(r.bbox.2 - rx1)
                    .max(ry0 - r.bbox.1)
                    .max(r.bbox.3 - ry1)
                    .max(0);
                key = Some(match key {
                    None => r.key,
                    Some(k) if roads_key => k.min(r.key),
                    Some(k) => k.max(r.key),
                });
                body.extend_from_slice(&r.bytes);
            }
            let key = key.unwrap_or(0);
            entries.extend_from_slice(&off.to_le_bytes());
            entries.extend_from_slice(&(g.len() as u16).to_le_bytes());
            entries.extend_from_slice(&(reach.clamp(0, 0xFFFF) as u16).to_le_bytes());
            entries.extend_from_slice(&key.to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(&nbx.to_le_bytes());
        out.extend_from_slice(&nby.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&entries);
        out.extend_from_slice(table);
        out.extend_from_slice(&body);
        (out, table_off as u32)
    }

    fn roads_v2(bbox: (i32, i32, i32, i32), rns: &[&str], chains: &[RoadChain]) -> (Vec<u8>, Vec<u32>) {
        let (head, roffs) = roads_head(rns);
        let table = &head[1..];
        let recs = chains
            .iter()
            .map(|c| {
                let primary = if c.mixed {
                    c.classes.iter().map(|&(_, cls)| cls).min().unwrap_or(0)
                } else {
                    c.classes[0].1
                };
                BlockRec {
                    bytes: road_record(c),
                    bbox: point_bbox(c.pts.iter().copied()),
                    key: primary as u32,
                    rank: primary as i64,
                }
            })
            .collect();
        let (seg, table_off) = build_blocks(table, bbox, recs, true);
        let roffs = roffs.into_iter().map(|o| table_off + o - 1).collect();
        (seg, roffs)
    }

    fn polys_v2(bbox: (i32, i32, i32, i32), features: &[Vec<Vec<(i32, i32)>>]) -> Vec<u8> {
        let recs = features
            .iter()
            .map(|rings| {
                let area = net_area(rings);
                BlockRec {
                    bytes: poly_record(rings),
                    bbox: point_bbox(rings.iter().flat_map(|r| r.iter().copied())),
                    key: area.min(u32::MAX as u64) as u32,
                    rank: -(area.min(i64::MAX as u64) as i64),
                }
            })
            .collect();
        build_blocks(&[], bbox, recs, false).0
    }

    struct PoiName {
        zh: &'static str,
        py: &'static str,
    }

    fn poi(codes: &[[u8; 2]], names: &[PoiName], points: &[(i32, i32, i32, i32)]) -> (Vec<u8>, Vec<u32>) {
        let mut s = vec![2u8];
        put(&mut s, codes.len() as i32);
        for c in codes {
            put(&mut s, 2);
            s.extend_from_slice(c);
        }
        put(&mut s, names.len() as i32);
        let mut noffs = Vec::new();
        for n in names {
            noffs.push(s.len() as u32);
            put(&mut s, n.zh.len() as i32);
            s.extend_from_slice(n.zh.as_bytes());
            put(&mut s, n.py.len() as i32);
            s.extend_from_slice(n.py.as_bytes());
        }
        put(&mut s, points.len() as i32);
        let (mut px, mut py) = (0, 0);
        for &(cid, nid, x, y) in points {
            put(&mut s, cid);
            put(&mut s, nid);
            put(&mut s, x - px);
            put(&mut s, y - py);
            px = x;
            py = y;
        }
        (s, noffs)
    }

    struct TEntry {
        initials: &'static str,
        glyphs: &'static [u16],
        flags: u8,
        zh_len: u8,
        py_len: u8,
        adv: u16,
        poi_off: u32,
    }

    fn mk_entry(
        initials: &'static str,
        glyphs: &'static [u16],
        adv: u16,
        poi_off: u32,
        zh_len: u8,
        py_len: u8,
    ) -> TEntry {
        TEntry {
            initials,
            glyphs,
            flags: 1,
            zh_len,
            py_len,
            adv,
            poi_off,
        }
    }

    fn text_table(entries: &[TEntry]) -> Vec<u8> {
        let table = 2 * (entries.len() + 1);
        let mut offs = vec![0u16; entries.len() + 1];
        let mut body = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            offs[i] = (table + body.len()) as u16;
            body.push(e.initials.len() as u8);
            body.push(e.glyphs.len() as u8);
            body.push(e.flags);
            body.push(e.zh_len);
            body.push(e.py_len);
            body.push(0);
            body.extend_from_slice(&e.adv.to_le_bytes());
            body.extend_from_slice(&e.poi_off.to_le_bytes());
            body.extend_from_slice(e.initials.as_bytes());
            for &g in e.glyphs {
                body.extend_from_slice(&g.to_le_bytes());
            }
        }
        offs[entries.len()] = (table + body.len()) as u16;
        let mut s = Vec::new();
        for o in &offs {
            s.extend_from_slice(&o.to_le_bytes());
        }
        s.extend_from_slice(&body);
        s
    }

    fn anchors(tile_bbox: (i32, i32, i32, i32), recs: &[(i32, i32, u32, u8, u8, u8)]) -> Vec<u8> {
        let mut s = Vec::new();
        for &(x, y, rn_off, rn_len, cls, prio) in recs {
            s.extend_from_slice(&((x - tile_bbox.0) as u16).to_le_bytes());
            s.extend_from_slice(&((y - tile_bbox.1) as u16).to_le_bytes());
            s.extend_from_slice(&rn_off.to_le_bytes());
            s.push(rn_len);
            s.push(cls);
            s.push(prio);
            s.push(0);
        }
        s
    }

    fn glyph_seg() -> Vec<u8> {
        let gs: [(u8, u8, i8, i8, u8, Vec<u8>); 3] = [
            (5, 8, 0, -8, 6, vec![0x44; 8]),
            (5, 8, 0, -8, 6, vec![0x44; 8]),
            (3, 8, 0, -8, 4, vec![0x42; 8]),
        ];
        let count = gs.len() as u32;
        let dir_off = 32u32;
        let data_off = (dir_off + 12 * count + 3) & !3;
        let mut data = Vec::new();
        let mut dir = Vec::new();
        for (w, h, x, y, adv, bits) in &gs {
            let at = data_off + data.len() as u32;
            dir.push(*w);
            dir.push(*h);
            dir.push(*x as u8);
            dir.push(*y as u8);
            dir.push(*adv);
            dir.push(0);
            dir.extend_from_slice(&(bits.len() as u16).to_le_bytes());
            dir.extend_from_slice(&at.to_le_bytes());
            data.extend_from_slice(bits);
        }
        let mut s = vec![0u8; 32];
        s[0..4].copy_from_slice(b"TMGL");
        s[4..6].copy_from_slice(&1u16.to_le_bytes());
        s[6..8].copy_from_slice(&9u16.to_le_bytes());
        s[8..10].copy_from_slice(&3u16.to_le_bytes());
        s[12..16].copy_from_slice(&count.to_le_bytes());
        s[16..20].copy_from_slice(&dir_off.to_le_bytes());
        s[20..24].copy_from_slice(&data_off.to_le_bytes());
        s[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
        s.extend_from_slice(&dir);
        while s.len() < data_off as usize {
            s.push(0);
        }
        s.extend_from_slice(&data);
        s
    }

    struct TileSpec {
        id: [u8; 12],
        bbox: (i32, i32, i32, i32),
        segs: [Vec<u8>; SEGMENTS],
        anchors: u16,
        names: u16,
    }

    fn mk_tile(id: &str, bbox: (i32, i32, i32, i32), segs: [Vec<u8>; SEGMENTS], anchors: u16, names: u16) -> TileSpec {
        let mut idb = [0u8; 12];
        idb[..id.len()].copy_from_slice(id.as_bytes());
        TileSpec {
            id: idb,
            bbox,
            segs,
            anchors,
            names,
        }
    }

    fn build_image(tiles: Vec<TileSpec>, glyph: Vec<u8>, glyph_count: u32, class_mode: [u8; 10]) -> Vec<u8> {
        let n = tiles.len();
        let dir_off = 4096u32;
        let dir_len = (n * 128) as u32;
        let mut off = dir_off + dir_len;
        let mut meta = Vec::new();
        for t in &tiles {
            let mut m = [(0u32, 0u32, 0u32); SEGMENTS];
            for k in 0..SEGMENTS {
                off = (off + 3) & !3;
                let len = t.segs[k].len() as u32;
                let crc = if len > 0 { crc32(0, &t.segs[k]) } else { 0 };
                m[k] = (off, len, crc);
                if len > 0 {
                    off += len;
                }
            }
            meta.push(m);
        }
        off = (off + 3) & !3;
        let glyph_off = off;
        let glyph_crc = if glyph.is_empty() { 0 } else { crc32(0, &glyph) };
        let total = (off + glyph.len() as u32 + 3) & !3;
        let mut img = vec![0xFFu8; total as usize];
        for (ti, t) in tiles.iter().enumerate() {
            for k in 0..SEGMENTS {
                if !t.segs[k].is_empty() {
                    let at = meta[ti][k].0 as usize;
                    img[at..at + t.segs[k].len()].copy_from_slice(&t.segs[k]);
                }
            }
        }
        if !glyph.is_empty() {
            let at = glyph_off as usize;
            img[at..at + glyph.len()].copy_from_slice(&glyph);
        }
        let mut dir = vec![0u8; n * 128];
        for (ti, t) in tiles.iter().enumerate() {
            let e = &mut dir[ti * 128..ti * 128 + 128];
            e[..12].copy_from_slice(&t.id);
            e[12..16].copy_from_slice(&t.bbox.0.to_le_bytes());
            e[16..20].copy_from_slice(&t.bbox.1.to_le_bytes());
            e[20..24].copy_from_slice(&t.bbox.2.to_le_bytes());
            e[24..28].copy_from_slice(&t.bbox.3.to_le_bytes());
            for k in 0..SEGMENTS {
                let (o, l, c) = meta[ti][k];
                e[32 + k * 12..36 + k * 12].copy_from_slice(&o.to_le_bytes());
                e[36 + k * 12..40 + k * 12].copy_from_slice(&l.to_le_bytes());
                e[40 + k * 12..44 + k * 12].copy_from_slice(&c.to_le_bytes());
            }
            e[116..118].copy_from_slice(&t.anchors.to_le_bytes());
            e[118..120].copy_from_slice(&t.names.to_le_bytes());
        }
        let dir_crc = crc32(0, &dir);
        img[4096..4096 + dir.len()].copy_from_slice(&dir);
        img[0..4].copy_from_slice(b"TMAP");
        img[4..6].copy_from_slice(&VERSION.to_le_bytes());
        img[6..8].copy_from_slice(&64u16.to_le_bytes());
        img[8..12].copy_from_slice(&total.to_le_bytes());
        img[12..16].copy_from_slice(&2u32.to_le_bytes());
        img[16..18].copy_from_slice(&(n as u16).to_le_bytes());
        img[18..20].copy_from_slice(&1u16.to_le_bytes());
        img[20..24].copy_from_slice(&4096u32.to_le_bytes());
        img[24..28].copy_from_slice(&dir_len.to_le_bytes());
        img[28..32].copy_from_slice(&dir_crc.to_le_bytes());
        img[32..36].copy_from_slice(&glyph_off.to_le_bytes());
        img[36..40].copy_from_slice(&(glyph.len() as u32).to_le_bytes());
        img[40..44].copy_from_slice(&glyph_crc.to_le_bytes());
        img[44..48].copy_from_slice(&glyph_count.to_le_bytes());
        img[48..58].copy_from_slice(&class_mode);
        let hc = crc32(0, &img[..60]);
        img[60..64].copy_from_slice(&hc.to_le_bytes());
        img
    }

    fn flash(img: &[u8]) -> impl FnMut(u32, &mut [u8]) -> bool + '_ {
        move |addr, buf| {
            let Some(rel) = addr.checked_sub(MAP.start) else {
                return false;
            };
            let at = rel as usize;
            if at.checked_add(buf.len()).is_none_or(|e| e > img.len()) {
                return false;
            }
            buf.copy_from_slice(&img[at..at + buf.len()]);
            true
        }
    }

    fn test_image() -> Vec<u8> {
        let class_mode = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let codes = [*b"AD", *b"AE", *b"CA", *b"IG", *b"DA"];
        let names = [
            PoiName {
                zh: "北京",
                py: "Beijing",
            },
            PoiName {
                zh: "测试",
                py: "CeShi",
            },
            PoiName {
                zh: "上海",
                py: "Shanghai",
            },
            PoiName {
                zh: "鼎湖",
                py: "Dinghu",
            },
            PoiName {
                zh: "肇庆",
                py: "Zhaoqing",
            },
            PoiName {
                zh: "济南",
                py: "Jinan",
            },
        ];
        // tile 0: many POIs of both text modes, including the two fallbacks and the edge symbol.
        let points0 = [
            (0, 0, 60, 40),
            (0, 1, 60, 20),
            (0, 0, 115, 40),
            (1, 4, -40, 20),
            (1, 4, 60, -20),
            (2, 2, -80, 40),
            (3, 3, -80, -40),
            (4, 5, 0, -100),
            (2, 2, 30, 91),
        ];
        let (poi0, noff0) = poi(&codes, &names, &points0);
        let text0 = text_table(&[
            mk_entry("BJ", &[0, 1], 24, noff0[0], 6, 7),
            mk_entry("CS", &[0, 1], 70, noff0[1], 6, 5),
            mk_entry("SH", &[0, 1], 18, noff0[2], 6, 8),
            mk_entry("DH", &[2, 0], 16, noff0[3], 6, 6),
            mk_entry("ZQ", &[0, 1], 14, noff0[4], 6, 8),
            mk_entry("JN", &[0, 1], 14, noff0[5], 6, 5),
        ]);
        let rns = ["G105", "S111", "G321"];
        let chains0 = [
            RoadChain {
                pts: vec![(-300, 0), (300, 0)],
                classes: vec![(1, 0)],
                mixed: false,
                rn: 1,
            },
            RoadChain {
                pts: vec![(-60, 60), (60, 60)],
                classes: vec![(1, 1)],
                mixed: false,
                rn: 2,
            },
            RoadChain {
                pts: vec![(-60, -60), (60, -60)],
                classes: vec![(1, 2)],
                mixed: false,
                rn: 0,
            },
        ];
        let bbox0 = (-300, -300, 500, 500);
        let (roads0, roff0) = roads_v2(bbox0, &rns, &chains0);
        // 600 points around an 80x80 square: larger than the 512-point buffer, taking the slab path.
        let mut big_ring = Vec::new();
        for i in 0..150 {
            big_ring.push((-100 + (80 * i) / 150, 60));
        }
        for i in 0..150 {
            big_ring.push((-20, 60 + (80 * i) / 150));
        }
        for i in 0..150 {
            big_ring.push((-20 - (80 * i) / 150, 140));
        }
        for i in 0..150 {
            big_ring.push((-100, 140 - (80 * i) / 150));
        }
        let large = vec![vec![(100, 100), (100, 400), (400, 400), (400, 100)]];
        // outer clockwise, hole counter-clockwise
        let hole = vec![
            vec![(10, -90), (10, -10), (90, -10), (90, -90)],
            vec![(30, -70), (70, -70), (70, -30), (30, -30)],
        ];
        let two = vec![
            vec![(-110, -110), (-110, -70), (-70, -70), (-70, -110)],
            vec![(-60, -110), (-60, -70), (-20, -70), (-20, -110)],
        ];
        let small = vec![vec![(80, 100), (82, 100), (80, 101)]];
        let resa0_feats = vec![large, vec![big_ring], hole, two, small];
        let hyda0_feats = vec![vec![vec![(0, 0), (0, 20), (20, 20), (20, 0)]]];
        let (resa0, hyda0) = (polys_v2(bbox0, &resa0_feats), polys_v2(bbox0, &hyda0_feats));
        let rail0 = rail(&[vec![(-100, 120), (100, 120)]]);
        let anch0 = anchors(bbox0, &[(30, 100, roff0[0], 4, 0, 0), (0, -60, roff0[2], 4, 2, 1)]);

        // tile 1: a mixed road chain, a rail chain, a small resa and a POI.
        let names1 = [PoiName {
            zh: "北京",
            py: "Beijing",
        }];
        let (poi1, noff1) = poi(&codes, &names1, &[(0, 0, 80, -100)]);
        let text1 = text_table(&[mk_entry("BJ", &[0, 1], 24, noff1[0], 6, 7)]);
        let chains1 = [RoadChain {
            pts: vec![(20, -100), (20, -60), (100, -60)],
            classes: vec![(1, 0), (1, 2)],
            mixed: true,
            rn: 0,
        }];
        let bbox1 = (0, -200, 300, 300);
        let (roads1, roff1) = roads_v2(bbox1, &rns, &chains1);
        let rail1 = rail(&[vec![(20, 150), (250, 150)]]);
        let resa1_feats = vec![vec![vec![(100, -150), (100, -90), (180, -90), (180, -150)]]];
        let resa1 = polys_v2(bbox1, &resa1_feats);
        let anch1 = anchors(bbox1, &[(60, 100, roff1[0], 4, 0, 0), (100, 120, roff1[1], 4, 1, 1)]);

        let segs0 = [roads0, hyda0, resa0, rail0, poi0, anch0, text0];
        let segs1 = [roads1, Vec::new(), resa1, rail1, poi1, anch1, text1];
        let t0 = mk_tile("f49c001000", bbox0, segs0, 2, 6);
        let t1 = mk_tile("f49c001001", bbox1, segs1, 2, 1);
        build_image(vec![t0, t1], glyph_seg(), 3, class_mode)
    }

    fn pal() -> MapPalette {
        MapPalette {
            land: 1,
            resa: 2,
            water: 3,
            road: [4, 5, 6],
            rail: 7,
            poi: [10, 11, 12, 13, 14, 15, 16, 17, 18, 19],
            poi_text: 20,
            road_text: 21,
            station_text: 22,
            label_bg: 23,
        }
    }

    struct TestPainter {
        bitmap: Vec<u16>,
        spans: u32,
        lines: Vec<(i32, i32, i32, i32, u16, bool)>,
        rects: u32,
        glyphs: u32,
        texts: Vec<(i32, i32, Vec<u8>, u16)>,
    }

    impl TestPainter {
        fn new() -> Self {
            TestPainter {
                bitmap: vec![0; (MAP_W * MAP_H) as usize],
                spans: 0,
                lines: Vec::new(),
                rects: 0,
                glyphs: 0,
                texts: Vec::new(),
            }
        }
        fn px(&self, x: i32, y: i32) -> u16 {
            self.bitmap[(y * MAP_W + x) as usize]
        }
    }

    impl Painter for TestPainter {
        fn span(&mut self, y: i32, x0: i32, x1: i32, color: u16) {
            if !(0..MAP_H).contains(&y) {
                return;
            }
            self.spans += 1;
            let a = x0.max(0);
            let b = x1.min(MAP_W - 1);
            for x in a..=b {
                self.bitmap[(y * MAP_W + x) as usize] = color;
            }
        }
        fn dot(&mut self, x: i32, y: i32, color: u16) {
            if (0..MAP_W).contains(&x) && (0..MAP_H).contains(&y) {
                self.bitmap[(y * MAP_W + x) as usize] = color;
            }
        }
        fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u16, thick: bool) {
            self.lines.push((x0, y0, x1, y1, color, thick));
            let (mut x, mut y) = (x0, y0);
            let dx = (x1 - x0).abs();
            let dy = -(y1 - y0).abs();
            let sx = if x0 < x1 { 1 } else { -1 };
            let sy = if y0 < y1 { 1 } else { -1 };
            let mut err = dx + dy;
            loop {
                self.dot(x, y, color);
                if thick {
                    self.dot(x + 1, y, color);
                }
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
        fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u16) {
            self.rects += 1;
            for yy in y..y + h {
                self.span(yy, x, x + w - 1, color);
            }
        }
        fn glyph(&mut self, _x: i32, _y: i32, _w: i32, _h: i32, _bits: &[u8], _fg: u16, _bg: u16) {
            self.glyphs += 1;
        }
        fn text(&mut self, x: i32, baseline: i32, s: &[u8], fg: u16, _bg: u16) {
            self.texts.push((x, baseline, s.to_vec(), fg));
        }
        fn text_width(&self, s: &[u8]) -> i32 {
            7 * s.len() as i32
        }
        fn text_metrics(&self) -> (i32, i32) {
            (13, 4)
        }
    }

    /// The label passes take the stations from a callback; this feeds one fixed list.
    fn feed(stations: &[StationMark]) -> impl FnMut(&mut [StationMark]) -> usize + '_ {
        move |marks: &mut [StationMark]| {
            let n = stations.len().min(marks.len());
            marks[..n].copy_from_slice(&stations[..n]);
            n
        }
    }

    fn run_reader(
        read: &mut dyn FnMut(u32, &mut [u8]) -> bool,
        view: Viewport,
        stations: &[StationMark],
        verified: &mut Verified,
    ) -> (TestPainter, JobStats, MapJob, u32) {
        let h = Header::load(&mut *read).unwrap();
        let mut job = MapJob::new();
        job.set_view(view);
        job.set_palette(pal());
        job.start(h);
        let mut p = TestPainter::new();
        let mut pages = 0u32;
        let mut early_labels = true;
        loop {
            match job.step(&mut *read, &mut p, verified, &mut feed(stations)) {
                JobStatus::More => {
                    pages += 1;
                    assert!(pages < 50_000, "the job loops");
                    if early_labels && job.phase == PH_LAYERS {
                        // Existing tests inspect the final label draw; drop the early pass's duplicate log.
                        early_labels = false;
                        p.texts.clear();
                        p.glyphs = 0;
                    }
                }
                JobStatus::Done => break,
                JobStatus::Failed => panic!("image failed"),
            }
        }
        let st = job.stats();
        (p, st, job, pages)
    }

    fn run(img: &[u8], view: Viewport, stations: &[StationMark]) -> (TestPainter, JobStats, MapJob, u32) {
        let mut f = flash(img);
        let mut verified = Verified::new();
        run_reader(&mut f, view, stations, &mut verified)
    }

    #[allow(clippy::type_complexity)]
    fn run_counted(
        img: &[u8],
        view: Viewport,
        stations: &[StationMark],
        verified: &mut Verified,
        ranges: &[(usize, usize)],
    ) -> (TestPainter, JobStats, MapJob, u32, usize, Vec<usize>) {
        let mut bytes = 0usize;
        let mut counts = vec![0usize; ranges.len()];
        let mut f = |addr: u32, buf: &mut [u8]| {
            let Some(rel) = addr.checked_sub(MAP.start) else {
                return false;
            };
            let at = rel as usize;
            if at.checked_add(buf.len()).is_none_or(|e| e > img.len()) {
                return false;
            }
            buf.copy_from_slice(&img[at..at + buf.len()]);
            bytes += buf.len();
            let b = at + buf.len();
            for (i, &(lo, hi)) in ranges.iter().enumerate() {
                if at < hi && lo < b {
                    counts[i] += b.min(hi) - at.max(lo);
                }
            }
            true
        };
        let (p, st, job, pages) = run_reader(&mut f, view, stations, verified);
        (p, st, job, pages, bytes, counts)
    }

    fn block_ranges(seg: &[u8]) -> Vec<(usize, usize)> {
        let nbx = u16::from_le_bytes([seg[0], seg[1]]) as usize;
        let nby = u16::from_le_bytes([seg[2], seg[3]]) as usize;
        let nblocks = nbx * nby;
        let mut ranges = Vec::new();
        for idx in 0..nblocks {
            let e = &seg[8 + idx * 12..8 + idx * 12 + 12];
            let count = u16::from_le_bytes([e[4], e[5]]);
            if count == 0 {
                continue;
            }
            let off = u32::from_le_bytes([e[0], e[1], e[2], e[3]]) as usize;
            let next = if idx + 1 < nblocks {
                let n = &seg[8 + (idx + 1) * 12..];
                u32::from_le_bytes([n[0], n[1], n[2], n[3]]) as usize
            } else {
                seg.len()
            };
            ranges.push((off, next));
        }
        ranges
    }

    fn patch_segment(img: &mut [u8], tile: u16, k: usize, f: impl FnOnce(&mut [u8])) {
        let t = {
            let mut fl = flash(img);
            Tile::load(&mut fl, tile).unwrap()
        };
        let off = t.seg[k].off as usize;
        let len = t.seg[k].len as usize;
        f(&mut img[off..off + len]);
        let crc = crc32(0, &img[off..off + len]);
        let dir = 4096 + tile as usize * 128;
        img[dir + 40 + k * 12..dir + 44 + k * 12].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn job_size_is_bounded() {
        std::println!("MapJob: {} bytes", core::mem::size_of::<MapJob>());
        assert!(
            core::mem::size_of::<MapJob>() <= 2048,
            "{}",
            core::mem::size_of::<MapJob>()
        );
    }

    #[test]
    fn paints_the_layers_and_is_deterministic() {
        let img = test_image();
        let view = Viewport::new(0, 0, 65536);
        let stations = [StationMark {
            x: 150,
            y: 60,
            call: *b"BG7NZL\0\0\0",
            call_len: 6,
        }];
        let (p, st, job, pages) = run(&img, view, &stations);
        assert!(job.done());
        assert!(pages >= 5, "{pages} pages");
        assert_eq!(st.tiles, 2);
        assert_eq!(st.damaged, 0);
        assert!(st.chains >= 4);
        assert!(st.features >= 4);
        assert!(st.labels >= 4);

        // The long class-0 chain was clipped to the map area and drawn thick.
        assert!(p.lines.contains(&(0, 160, 239, 160, 4, true)), "clipped road line");

        // Polygon: the 600-point feature fills its rectangle.
        assert_eq!(p.px(60, 60), 2);
        // Square with a hole: ring filled, hole untouched.
        assert_eq!(p.px(140, 180), 2, "outer ring");
        assert_eq!(p.px(170, 210), 1, "hole stays land");
        // Two outer rings in one feature both fill; the gap does not.
        assert_eq!(p.px(30, 250), 2);
        assert_eq!(p.px(80, 250), 2);
        assert_eq!(p.px(55, 250), 1);
        // Water layer.
        assert_eq!(p.px(130, 150), 3);

        // POI fallbacks: pinyin initials, UTF-8 initials, and glyphs for the full labels.
        let has = |s: &[u8]| p.texts.iter().any(|t| t.2 == s);
        assert!(has(b"CS"), "UTF-8 full name too wide, initials shown");
        assert!(has(b"ZQ"), "pinyin full name too wide, initials shown");
        assert!(has(b"Shanghai"));
        assert!(has(b"Dinghu"));
        assert!(has(b"Jinan"));
        assert!(p.glyphs >= 2, "UTF-8 glyph labels drawn");
        assert!(has(b"BG7NZL"), "station callsign drawn");

        // Determinism: a second job draws the same picture and logs.
        let (p2, st2, _, pages2) = run(&img, view, &stations);
        assert_eq!(p.bitmap, p2.bitmap);
        assert_eq!(p.texts, p2.texts);
        assert_eq!(p.lines, p2.lines);
        assert_eq!(p.glyphs, p2.glyphs);
        assert_eq!(p.rects, p2.rects);
        assert_eq!(st, st2);
        assert_eq!(pages, pages2);
    }

    #[test]
    fn labels_are_drawn_before_the_layers() {
        let img = test_image();
        let view = Viewport::new(0, 0, 65536);
        let stations = [StationMark {
            x: 150,
            y: 60,
            call: *b"BG7NZL\0\0\0",
            call_len: 6,
        }];
        let mut f = flash(&img);
        let h = Header::load(&mut f).unwrap();
        let mut job = MapJob::new();
        job.set_view(view);
        job.set_palette(pal());
        job.start(h);
        let mut verified = Verified::new();
        let mut p = TestPainter::new();
        loop {
            match job.step(&mut f, &mut p, &mut verified, &mut feed(&stations)) {
                JobStatus::More => {
                    assert_ne!(job.phase, PH_FAILED, "image failed");
                    if job.phase == PH_LAYERS {
                        break;
                    }
                }
                JobStatus::Failed => panic!("image failed"),
                JobStatus::Done => panic!("finished before the layers"),
            }
        }
        // The early draw pass is over, and no layer page has run yet.
        assert!(p.lines.is_empty(), "no road or rail line before the layers");
        assert!(
            p.bitmap.iter().any(|&c| c == pal().label_bg),
            "label ground rectangles were drawn early"
        );
        assert!(!p.texts.is_empty(), "label texts were drawn early");
        assert!(p.glyphs > 0, "glyph labels were drawn early");
        assert!(p.texts.iter().any(|t| t.2 == b"BG7NZL"), "station call drawn early");

        loop {
            match job.step(&mut f, &mut p, &mut verified, &mut feed(&stations)) {
                JobStatus::More => {}
                JobStatus::Done => break,
                JobStatus::Failed => panic!("image failed"),
            }
        }
        let st = job.stats();

        // A second job that skips the early draw pass draws the same final picture.
        let mut f2 = flash(&img);
        let h2 = Header::load(&mut f2).unwrap();
        let mut job2 = MapJob::new();
        job2.set_view(view);
        job2.set_palette(pal());
        job2.start(h2);
        let mut verified2 = Verified::new();
        let mut p2 = TestPainter::new();
        let mut skipped = false;
        loop {
            if job2.phase == PH_DRAW_EARLY {
                assert!(!skipped);
                skipped = true;
                job2.phase = PH_LAYERS;
                job2.layer = 0;
                job2.vti = 0;
                job2.reset_segment();
            }
            match job2.step(&mut f2, &mut p2, &mut verified2, &mut feed(&stations)) {
                JobStatus::More => {}
                JobStatus::Done => break,
                JobStatus::Failed => panic!("image failed"),
            }
        }
        assert!(skipped, "the early pass was skipped");
        assert_eq!(p.bitmap, p2.bitmap);
        assert_eq!(p.lines, p2.lines);
        assert_eq!(st, job2.stats());
    }

    #[test]
    fn far_zoom_drops_small_features_class2_roads_and_class2_anchors() {
        let img = test_image();
        let near = Viewport::new(0, 0, 65536);
        let far = Viewport::new(0, 0, view::scale_for_level(view::ZOOM_MAX));
        let (pn, sn, _, _) = run(&img, near, &[]);
        let (pf, sf, _, _) = run(&img, far, &[]);
        assert!(sn.features > 1);
        assert_eq!(sf.features, 1, "only the large polygon survives far zoom");
        assert!(sn.chains > sf.chains, "class 2 chains stop far zoom drawing");
        assert!(
            pn.texts.iter().any(|t| t.2 == b"G321"),
            "near labels the class-2 anchor"
        );
        assert!(
            !pf.texts.iter().any(|t| t.2 == b"G321"),
            "far zoom skips class-2 anchors"
        );
    }

    #[test]
    fn a_damaged_segment_is_counted_and_skipped() {
        let mut img = test_image();
        let t = {
            let mut f = flash(&img);
            Tile::load(&mut f, 0).unwrap()
        };
        assert!(t.seg[HYDA].len > 0);
        let at = (t.seg[HYDA].off + 1) as usize;
        img[at] ^= 0x55;
        let view = Viewport::new(0, 0, 65536);
        let (p, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert_eq!(st.damaged, 1);
        // The rest of the map still drew.
        assert_eq!(p.px(170, 210), 1);
        assert!(st.labels > 0);
    }

    #[test]
    fn a_utf8_entry_without_glyphs_shows_initials() {
        let class_mode = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let codes = [*b"AD"];
        let names = [PoiName {
            zh: "北京",
            py: "Beijing",
        }];
        let (poi0, noff0) = poi(&codes, &names, &[(0, 0, 60, 40)]);
        let text0 = text_table(&[mk_entry("BJ", &[], 24, noff0[0], 6, 7)]);
        let mut segs = core::array::from_fn(|_| Vec::new());
        segs[POI] = poi0;
        segs[TEXT] = text0;
        let t = mk_tile("t000000000", (0, 0, 100, 100), segs, 0, 1);
        let img = build_image(vec![t], glyph_seg(), 3, class_mode);
        let view = Viewport::new(0, 0, 65536);
        let (p, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert_eq!(st.damaged, 0);
        assert!(p.texts.iter().any(|t| t.2 == b"BJ"), "initials shown instead of a blank box");
    }

    #[test]
    fn a_bad_glyph_segment_falls_back_to_initials() {
        let mut img = test_image();
        let h = {
            let mut f = flash(&img);
            Header::load(&mut f).unwrap()
        };
        img[(h.glyph.off as usize) + 32] ^= 0x55;
        let view = Viewport::new(0, 0, 65536);
        let (p, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert!(st.damaged >= 1, "the glyph segment is counted");
        assert_eq!(p.glyphs, 0, "no glyphs can be drawn");
        assert!(p.texts.iter().any(|t| t.2 == b"BJ"), "UTF-8 POI falls back to initials");
    }

    #[test]
    fn an_off_map_high_rank_poi_does_not_evict_a_visible_one() {
        let codes = [*b"CA", *b"AD"];
        let names = [
            PoiName {
                zh: "Name",
                py: "A",
            },
            PoiName {
                zh: "Out",
                py: "O",
            },
        ];
        let mut points = Vec::new();
        for row in 0..4 {
            for col in 0..8 {
                let px = 20 + col * 20;
                let py = 30 + row * 50;
                points.push((0, 0, px - 120, 160 - py));
            }
        }
        points.push((1, 1, 124, 20)); // projected to x = 244, just outside the right edge
        points.sort_by_key(|&(_, _, x, y)| (x, y));
        let (poi0, noff0) = poi(&codes, &names, &points);
        let text0 = text_table(&[
            mk_entry("A", &[], 0, noff0[0], 4, 1),
            mk_entry("O", &[], 0, noff0[1], 3, 1),
        ]);
        let mut segs = core::array::from_fn(|_| Vec::new());
        segs[POI] = poi0;
        segs[TEXT] = text0;
        let t = mk_tile("t000000000", (-200, -200, 200, 200), segs, 0, 2);
        let img = build_image(vec![t], Vec::new(), 0, [0; 10]);
        let view = Viewport::new(0, 0, 65536);
        let (_, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert_eq!(st.damaged, 0);
        assert_eq!(st.labels, 32, "all 32 visible POIs stay in the pool");
    }

    #[test]
    fn a_bad_roads_segment_skips_that_tiles_anchors() {
        let mut img = test_image();
        let t = {
            let mut f = flash(&img);
            Tile::load(&mut f, 0).unwrap()
        };
        img[t.seg[ROADS].off as usize] ^= 0x55;
        let view = Viewport::new(0, 0, 65536);
        let (p, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert_eq!(st.damaged, 1);
        assert!(!p.texts.iter().any(|t| t.2 == b"G321"), "tile 0's anchor is skipped");
        assert!(p.texts.iter().any(|t| t.2 == b"S111"), "tile 1's anchor stays");
        assert_eq!(p.texts.iter().filter(|t| t.3 == pal().road_text).count(), 1);
    }

    #[test]
    fn tiles_beyond_the_sixteen_slots_are_skipped_and_counted() {
        let mut tiles = Vec::new();
        for i in 0..17 {
            let id = format!("t{i:010}");
            let segs = core::array::from_fn(|_| Vec::new());
            tiles.push(mk_tile(&id, (-10, -10, 10, 10), segs, 0, 0));
        }
        let img = build_image(tiles, Vec::new(), 0, [0; 10]);
        let view = Viewport::new(0, 0, 65536);
        let (_, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert_eq!(st.tiles, 16);
        assert_eq!(st.skipped, 1);
    }

    #[test]
    fn a_truncated_feature_varint_is_damaged() {
        let data = [0x80u8];
        let mut read = |addr: u32, buf: &mut [u8]| {
            let at = (addr - MAP.start) as usize;
            if at + buf.len() > data.len() {
                return false;
            }
            buf.copy_from_slice(&data[at..at + buf.len()]);
            true
        };
        let seg = Seg {
            off: 0,
            len: 1,
            crc: 0,
        };
        let view = Viewport::new(0, 0, 65536);
        let mut buf = [0u8; BUF_LEN];
        let mut poly = PolyBuf::new();
        assert!(matches!(
            decode_poly_feature(&mut read, seg, 0, &view, &mut buf, &mut poly),
            PolyDec::Damaged
        ));
        assert!(matches!(
            decode_poly_feature(&mut read, seg, 1, &view, &mut buf, &mut poly),
            PolyDec::End
        ));
    }

    #[test]
    fn an_anchor_with_prio_above_five_is_skipped_and_counted() {
        let rns = ["G105"];
        let (roads0, roff0) = roads_v2(
            (0, 0, 100, 100),
            &rns,
            &[RoadChain {
                pts: vec![(-50, 0), (50, 0)],
                classes: vec![(1, 0)],
                mixed: false,
                rn: 0,
            }],
        );
        let anch0 = anchors(
            (0, 0, 100, 100),
            &[(50, 50, roff0[0], 4, 0, 1), (100, 100, roff0[0], 4, 0, 6)],
        );
        let mut segs = core::array::from_fn(|_| Vec::new());
        segs[ROADS] = roads0;
        segs[ANCHORS] = anch0;
        let t = mk_tile("t000000000", (0, 0, 100, 100), segs, 2, 0);
        let img = build_image(vec![t], Vec::new(), 0, [0; 10]);
        let view = Viewport::new(0, 0, 65536);
        let (p, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert_eq!(st.damaged, 1);
        assert_eq!(p.texts.iter().filter(|t| t.2 == b"G105").count(), 1);
    }

    #[test]
    fn an_overflowing_one_row_band_counts_as_damaged() {
        let square = vec![(0, 0), (0, 10), (10, 10), (10, 0)];
        let feature = vec![square; 129]; // more rings than the polygon buffer holds
        let resa0 = polys_v2((0, 0, 10, 10), &[feature]);
        let mut segs = core::array::from_fn(|_| Vec::new());
        segs[RESA] = resa0;
        let t = mk_tile("t000000000", (0, 0, 10, 10), segs, 0, 0);
        let img = build_image(vec![t], Vec::new(), 0, [0; 10]);
        let view = Viewport::new(0, 0, 65536);
        let (_, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert!(st.damaged > 0, "the unpainted rows are damaged");
        assert_eq!(st.skipped, 0, "not counted as skipped");
    }

    #[test]
    fn a_second_job_skips_hashing_with_the_same_marks() {
        let img = test_image();
        let view = Viewport::new(0, 0, 65536);
        let stations = [StationMark {
            x: 150,
            y: 60,
            call: *b"BG7NZL\0\0\0",
            call_len: 6,
        }];
        let mut hashed = 0usize;
        {
            let mut f = flash(&img);
            let h = Header::load(&mut f).unwrap();
            for i in 0..h.ntiles {
                let t = Tile::load(&mut f, i).unwrap();
                for s in t.seg {
                    if s.len > 0 {
                        hashed += s.len as usize;
                    }
                }
            }
            if h.class_mode.contains(&1) && h.glyph.len >= 32 {
                hashed += h.glyph.len as usize;
            }
        }
        let mut verified = Verified::new();
        let (p1, st1, _, pages1, bytes1, _) = run_counted(&img, view, &stations, &mut verified, &[]);
        let (p2, st2, _, pages2, bytes2, _) = run_counted(&img, view, &stations, &mut verified, &[]);
        assert!(pages1 > pages2, "the second job has fewer pages");
        assert_eq!(bytes1 - bytes2, hashed, "only the first job hashes the segments");
        assert_eq!(p1.bitmap, p2.bitmap);
        assert_eq!(p1.texts, p2.texts);
        assert_eq!(p1.lines, p2.lines);
        assert_eq!(p1.glyphs, p2.glyphs);
        assert_eq!(p1.rects, p2.rects);
        assert_eq!(st1, st2);
        assert_eq!(verified.get(Verified::bit(0, ROADS)), Some(true));
        assert_eq!(verified.get(Verified::bit(0, TEXT)), Some(true));
        assert_eq!(verified.get(Verified::glyph_bit()), Some(true));
    }

    #[test]
    fn a_damaged_segment_is_skipped_by_both_jobs() {
        let mut img = test_image();
        let t = {
            let mut f = flash(&img);
            Tile::load(&mut f, 0).unwrap()
        };
        let hy = t.seg[HYDA];
        let range = (hy.off as usize, (hy.off + hy.len) as usize);
        img[range.0 + 1] ^= 0x55;
        let view = Viewport::new(0, 0, 65536);
        let mut verified = Verified::new();
        let (p1, st1, job1, _, _, c1) = run_counted(&img, view, &[], &mut verified, &[range]);
        assert!(job1.done());
        assert_eq!(st1.damaged, 1);
        assert!(c1[0] > 0, "the first job hashed the damaged segment");
        assert_eq!(verified.get(Verified::bit(0, HYDA)), Some(false));
        let (p2, st2, job2, _, _, c2) = run_counted(&img, view, &[], &mut verified, &[range]);
        assert!(job2.done());
        assert_eq!(st2.damaged, 1, "the second job still skips it as damaged");
        assert_eq!(c2[0], 0, "the second job reads none of it");
        assert_eq!(p1.bitmap, p2.bitmap);
        assert_eq!(p1.texts, p2.texts);
        assert_eq!(p1.lines, p2.lines);
        assert_eq!(st1, st2);
    }

    #[test]
    fn clearing_the_marks_hashes_the_segments_again() {
        let img = test_image();
        let view = Viewport::new(0, 0, 65536);
        let mut verified = Verified::new();
        let (p1, _, _, _, bytes1, _) = run_counted(&img, view, &[], &mut verified, &[]);
        assert_eq!(verified.get(Verified::bit(0, RESA)), Some(true));
        verified.clear();
        for bit in 0..Verified::glyph_bit() + 1 {
            assert_eq!(verified.get(bit), None, "bit {bit}");
        }
        let (p2, _, _, _, bytes2, _) = run_counted(&img, view, &[], &mut verified, &[]);
        assert_eq!((bytes1, p1.bitmap), (bytes2, p2.bitmap));
    }

    #[test]
    fn version_2_skips_blocks_off_the_viewport_and_below_the_key() {
        // Viewport skip: one feature in block (0,0), another in block (1,1).
        let bbox = (0, 0, 750, 750);
        let feats = vec![
            vec![vec![(50, 50), (50, 150), (150, 150), (150, 50)]],
            vec![vec![(550, 550), (550, 650), (650, 650), (650, 550)]],
        ];
        let seg = polys_v2(bbox, &feats);
        let mut segs = core::array::from_fn(|_| Vec::new());
        segs[HYDA] = seg;
        let img = build_image(vec![mk_tile("t000000000", bbox, segs, 0, 0)], Vec::new(), 0, [0; 10]);
        let t = {
            let mut f = flash(&img);
            Tile::load(&mut f, 0).unwrap()
        };
        let off = t.seg[HYDA].off as usize;
        let len = t.seg[HYDA].len as usize;
        let ranges = block_ranges(&img[off..off + len]);
        assert_eq!(ranges.len(), 2);
        let abs: Vec<(usize, usize)> = ranges.iter().map(|&(a, b)| (off + a, off + b)).collect();
        let view = Viewport::new(100, 100, 65536);
        let mut verified = Verified::new();
        let (_, _, _, _, _, _) = run_counted(&img, view, &[], &mut verified, &[]);
        let (_, st, job, _, _, counts) = run_counted(&img, view, &[], &mut verified, &abs);
        assert!(job.done());
        assert_eq!(st.damaged, 0);
        assert!(counts[0] > 0, "the visible block's records are read");
        assert_eq!(counts[1], 0, "the off-viewport block is skipped");

        // Key skip: a tiny feature in block (0,0), a large one in block (1,1); at this scale the small one
        // is below poly_min_area.
        let feats = vec![
            vec![vec![(100, 100), (101, 100), (100, 101)]],
            vec![vec![(400, 400), (400, 500), (500, 500), (500, 400)]],
        ];
        let seg = polys_v2(bbox, &feats);
        let mut segs = core::array::from_fn(|_| Vec::new());
        segs[HYDA] = seg;
        let img = build_image(vec![mk_tile("t000000000", bbox, segs, 0, 0)], Vec::new(), 0, [0; 10]);
        let t = {
            let mut f = flash(&img);
            Tile::load(&mut f, 0).unwrap()
        };
        let off = t.seg[HYDA].off as usize;
        let len = t.seg[HYDA].len as usize;
        let ranges = block_ranges(&img[off..off + len]);
        assert_eq!(ranges.len(), 2);
        let abs: Vec<(usize, usize)> = ranges.iter().map(|&(a, b)| (off + a, off + b)).collect();
        let view = Viewport::new(300, 300, 262_144);
        assert!(view::poly_min_area(view.scale_q16) > 1);
        let mut verified = Verified::new();
        let (_, _, _, _, _, _) = run_counted(&img, view, &[], &mut verified, &[]);
        let (_, st, job, _, _, counts) = run_counted(&img, view, &[], &mut verified, &abs);
        assert!(job.done());
        assert_eq!(st.damaged, 0);
        assert_eq!(counts[0], 0, "the block whose key is below the zoom's minimum is skipped");
        assert!(counts[1] > 0, "the block whose key passes is decoded");
    }

    #[test]
    fn a_damaged_block_entry_ends_the_segment() {
        let bbox = (0, 0, 1125, 375);
        let feats = vec![
            vec![vec![(100, 100), (100, 180), (180, 180), (180, 100)]],
            vec![vec![(500, 100), (500, 180), (580, 180), (580, 100)]],
            vec![vec![(900, 100), (900, 180), (980, 180), (980, 100)]],
        ];
        let seg = polys_v2(bbox, &feats);
        assert_eq!(block_ranges(&seg).len(), 3);
        let mut segs = core::array::from_fn(|_| Vec::new());
        segs[HYDA] = seg;
        let mut img = build_image(vec![mk_tile("t000000000", bbox, segs, 0, 0)], Vec::new(), 0, [0; 10]);
        patch_segment(&mut img, 0, HYDA, |s| {
            // Block 1's off is outside the segment: damage, and block 2 after it is not read.
            let len = s.len() as u32;
            let at = 8 + 12 + 0;
            s[at..at + 4].copy_from_slice(&(len + 4).to_le_bytes());
        });
        let view = Viewport::new(560, 140, 552_960);
        let (p, st, job, _) = run(&img, view, &[]);
        assert!(job.done());
        assert_eq!(st.damaged, 1);
        let (ax, ay) = view.project(140, 140);
        let (cx, cy) = view.project(940, 140);
        assert_eq!(p.px(ax, ay), pal().water, "the block before the damage is drawn");
        assert_ne!(p.px(cx, cy), pal().water, "the block after the damage is skipped");
    }

    #[test]
    fn an_unreadable_directory_entry_fails() {
        let img = test_image();
        let mut f = flash(&img);
        let h = Header::load(&mut f).unwrap();
        let mut job = MapJob::new();
        job.set_view(Viewport::new(0, 0, 65536));
        job.set_palette(pal());
        job.start(h);
        let mut p = TestPainter::new();
        let mut rd = |addr: u32, buf: &mut [u8]| {
            if addr >= MAP.start + 4096 {
                return false;
            }
            let at = (addr - MAP.start) as usize;
            buf.copy_from_slice(&img[at..at + buf.len()]);
            true
        };
        let mut verified = Verified::new();
        let mut status = JobStatus::More;
        for _ in 0..10 {
            status = job.step(&mut rd, &mut p, &mut verified, &mut feed(&[]));
            if status != JobStatus::More {
                break;
            }
        }
        assert_eq!(status, JobStatus::Failed);
    }
}
