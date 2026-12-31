//! Polygon storage, scanline filling, band clipping and line clipping in map-area pixels.

use super::{Painter, MAP_H, MAP_W};

pub const POLY_PTS: usize = 512;
pub const POLY_RINGS: usize = 128;

pub struct PolyBuf {
    pub n: u16,
    pub rings: u16,
    pub ring_end: [u16; POLY_RINGS],
    pub pt: [(i16, i16); POLY_PTS],
}

impl PolyBuf {
    #[inline(always)]
    pub fn new() -> Self {
        let mut p = core::mem::MaybeUninit::<PolyBuf>::uninit();
        unsafe {
            core::ptr::write_bytes(p.as_mut_ptr(), 0, 1);
            p.assume_init()
        }
    }

    pub fn clear(&mut self) {
        self.n = 0;
        self.rings = 0;
    }

    /// Starts a new ring; false when the ring table is full.
    pub fn start_ring(&mut self) -> bool {
        if self.rings as usize >= POLY_RINGS {
            return false;
        }
        self.rings += 1;
        self.ring_end[self.rings as usize - 1] = self.n;
        true
    }

    /// Adds a point, clamping it to `i16`; false when the point table is full.
    pub fn push(&mut self, x: i32, y: i32) -> bool {
        if self.n as usize >= POLY_PTS {
            return false;
        }
        self.pt[self.n as usize] = (
            x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        );
        self.n += 1;
        if self.rings > 0 {
            self.ring_end[self.rings as usize - 1] = self.n;
        }
        true
    }

    pub fn is_full(&self) -> bool {
        self.n as usize >= POLY_PTS
    }
}

fn floor_div_64(num: i64, den: i64) -> i64 {
    let q = num / den;
    let r = num % den;
    if r != 0 && ((r < 0) != (den < 0)) {
        q - 1
    } else {
        q
    }
}

fn sort_crossings(a: &mut [i16]) {
    for i in 1..a.len() {
        let v = a[i];
        let mut j = i;
        while j > 0 && a[j - 1] > v {
            a[j] = a[j - 1];
            j -= 1;
        }
        a[j] = v;
    }
}

/// Even-odd fill of every ring in the buffer, eight rows at a time, through `p.span`.
#[inline(never)]
pub fn fill_poly(buf: &PolyBuf, color: u16, p: &mut dyn Painter) {
    let mut cross = [0i16; POLY_PTS];
    let mut r0 = 0i32;
    let mut band = 8i32;
    'bands: while r0 < MAP_H {
        let r1 = (r0 + band).min(MAP_H);
        let mut r = r0;
        while r < r1 {
            let mut nc = 0usize;
            let yc = 2 * r as i64 + 1;
            for ri in 0..buf.rings as usize {
                let start = if ri == 0 { 0usize } else { buf.ring_end[ri - 1] as usize };
                let end = buf.ring_end[ri] as usize;
                if end <= start {
                    continue;
                }
                let len = end - start;
                for i in 0..len {
                    let (x0, y0) = buf.pt[start + i];
                    let (x1, y1) = buf.pt[start + (i + 1) % len];
                    let (x0, y0, x1, y1) = (x0 as i64, y0 as i64, x1 as i64, y1 as i64);
                    let miny = y0.min(y1);
                    let maxy = y0.max(y1);
                    if 2 * miny > yc || yc >= 2 * maxy {
                        continue;
                    }
                    let den = 2 * (y1 - y0);
                    let num = (yc - 2 * y0) * (x1 - x0);
                    let x = x0 + floor_div_64(num, den);
                    if nc >= cross.len() {
                        // The table is full: halve the band and start it again. With at most POLY_PTS
                        // points this cannot happen for a valid buffer; stop the band if it already is
                        // one row high.
                        if band > 1 {
                            band /= 2;
                            continue 'bands;
                        }
                        break;
                    }
                    cross[nc] = x.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                    nc += 1;
                }
            }
            if nc >= 2 {
                sort_crossings(&mut cross[..nc]);
                let mut k = 0;
                while k + 1 < nc {
                    let a = cross[k] as i32;
                    let b = cross[k + 1] as i32;
                    // Both crossings beyond the same edge: drop the span instead of clamping it to a
                    // one-pixel column at the edge.
                    if b < 0 || a > MAP_W - 1 {
                        k += 2;
                        continue;
                    }
                    let x0 = a.clamp(0, MAP_W - 1);
                    let x1 = b.clamp(0, MAP_W - 1);
                    if x0 <= x1 {
                        p.span(r, x0, x1, color);
                    }
                    k += 2;
                }
            }
            r += 1;
        }
        r0 = r1;
    }
}

/// One horizontal Sutherland–Hodgman boundary, as a streaming transducer.
struct OneClip {
    y: i32,
    lower: bool,
    prev: (i32, i32),
    start: (i32, i32),
    has: bool,
}

impl OneClip {
    fn new(y: i32, lower: bool) -> Self {
        OneClip {
            y,
            lower,
            prev: (0, 0),
            start: (0, 0),
            has: false,
        }
    }

    fn reset(&mut self) {
        self.has = false;
    }

    fn inside(&self, y: i32) -> bool {
        if self.lower {
            y >= self.y
        } else {
            y < self.y
        }
    }

    fn intersect(&self, a: (i32, i32), b: (i32, i32)) -> (i32, i32) {
        // Projected pixels are within about ±1.1e9, so the products below stay under about 4.6e18
        // and fit i64. Saturating arithmetic keeps arbitrary i32 inputs outside that range from
        // overflowing in a debug build or wrapping in release.
        let (x0, y0) = (a.0 as i64, a.1 as i64);
        let (x1, y1) = (b.0 as i64, b.1 as i64);
        let dy = y1 - y0;
        let c = self.y as i64;
        if dy == 0 {
            return (a.0, self.y);
        }
        let num = (c - y0).saturating_mul(x1 - x0);
        let mut den = dy;
        let n = if den < 0 {
            den = -den;
            num.saturating_neg()
        } else {
            num
        };
        let q = round_div_i64(n, den);
        (x0.saturating_add(q).clamp(i32::MIN as i64, i32::MAX as i64) as i32, self.y)
    }

    /// Feeds one input vertex; returns up to two emitted vertices.
    fn feed(&mut self, pt: (i32, i32)) -> ([(i32, i32); 2], usize) {
        let mut out = [(0, 0); 2];
        let mut n = 0;
        if !self.has {
            self.has = true;
            self.prev = pt;
            self.start = pt;
            return (out, 0);
        }
        let pin = self.inside(self.prev.1);
        let cin = self.inside(pt.1);
        if cin {
            if !pin {
                out[n] = self.intersect(self.prev, pt);
                n += 1;
            }
            out[n] = pt;
            n += 1;
        } else if pin {
            out[n] = self.intersect(self.prev, pt);
            n += 1;
        }
        self.prev = pt;
        (out, n)
    }

    fn close(&mut self) -> ([(i32, i32); 2], usize) {
        if !self.has {
            return ([(0, 0); 2], 0);
        }
        let s = self.start;
        self.feed(s)
    }
}

/// Clips a ring to the rows `[ya, yb)` while it is decoded: Sutherland–Hodgman against two horizontal
/// lines, fed as a two-stage stream so no intermediate point list is needed.
pub struct BandClip {
    ya: i32,
    yb: i32,
    lo: OneClip,
    hi: OneClip,
    ring_started: bool,
    old_n: u16,
    old_rings: u16,
    ring_n: u16,
    failed: bool,
}

impl BandClip {
    pub fn new(ya: i32, yb: i32) -> Self {
        BandClip {
            ya,
            yb,
            lo: OneClip::new(ya, true),
            hi: OneClip::new(yb, false),
            ring_started: false,
            old_n: 0,
            old_rings: 0,
            ring_n: 0,
            failed: false,
        }
    }

    pub fn start_ring(&mut self) -> bool {
        if self.yb <= self.ya {
            self.failed = true;
            return false;
        }
        self.lo.reset();
        self.hi.reset();
        self.ring_started = false;
        self.ring_n = 0;
        self.failed = false;
        true
    }

    fn emit(&mut self, buf: &mut PolyBuf, pt: (i32, i32)) -> bool {
        if self.failed {
            return false;
        }
        if !self.ring_started {
            self.old_n = buf.n;
            self.old_rings = buf.rings;
            if !buf.start_ring() {
                self.failed = true;
                return false;
            }
            self.ring_started = true;
        }
        if !buf.push(pt.0, pt.1) {
            self.failed = true;
            return false;
        }
        self.ring_n += 1;
        true
    }

    fn feed_hi(&mut self, buf: &mut PolyBuf, pts: [(i32, i32); 2], n: usize) -> bool {
        for &pt in pts.iter().take(n) {
            let (out, m) = self.hi.feed(pt);
            for &q in out.iter().take(m) {
                if !self.emit(buf, q) {
                    return false;
                }
            }
        }
        true
    }

    pub fn push(&mut self, buf: &mut PolyBuf, x: i32, y: i32) -> bool {
        if self.failed {
            return false;
        }
        let (pts, n) = self.lo.feed((x, y));
        self.feed_hi(buf, pts, n)
    }

    /// Closes the ring back to its first point.
    pub fn close_ring(&mut self, buf: &mut PolyBuf) -> bool {
        if self.failed {
            return false;
        }
        let (pts, n) = self.lo.close();
        if !self.feed_hi(buf, pts, n) {
            return false;
        }
        let (pts, n) = self.hi.close();
        for &pt in pts.iter().take(n) {
            if !self.emit(buf, pt) {
                return false;
            }
        }
        // A sliver of fewer than three points has no area and its two degenerate edges could otherwise
        // put a stray pixel on a row.
        if self.ring_started && self.ring_n < 3 {
            buf.n = self.old_n;
            buf.rings = self.old_rings;
        }
        self.ring_started = false;
        true
    }
}

/// Rounded division (half away from zero) for `den > 0`. Products in map geometry stay inside i64
/// in the projected range (|coord| ≤ about 1.1e9, |dx|,|dy| ≤ about 2.1e9, products and sums
/// ≤ about 4.6e18); saturating keeps extreme i32 inputs from overflowing.
fn round_div_i64(num: i64, den: i64) -> i64 {
    debug_assert!(den > 0);
    let half = den / 2;
    if num >= 0 {
        num.saturating_add(half) / den
    } else {
        -(num.saturating_neg().saturating_add(half) / den)
    }
}

fn frac_gt(a: i64, b: i64, c: i64, d: i64) -> bool {
    // a/b > c/d with b,d > 0. Exact inside the projected range (products ≤ about 4.6e18); saturating
    // for inputs outside it.
    a.saturating_mul(d) > c.saturating_mul(b)
}

/// Liang–Barsky clipping of a line to the map area `0..MAP_W`, `0..MAP_H` (pixel coordinates
/// `0..=MAP_W-1`, `0..=MAP_H-1`).
///
/// Everything is i64: projected pixels are i32 within about ±1.1e9, so |dx|,|dy| and the `p`, `q`
/// values are at most about 2.1e9, and every product (`q·p`, `x0·t0d`, `dx·t0n`) and sum is at most
/// about 4.6e18, inside i64. Saturating arithmetic covers arbitrary i32 inputs outside that range.
pub fn clip_line(x0: i32, y0: i32, x1: i32, y1: i32) -> Option<(i32, i32, i32, i32)> {
    let (x0, y0, x1, y1) = (x0 as i64, y0 as i64, x1 as i64, y1 as i64);
    let dx = x1 - x0;
    let dy = y1 - y0;
    let xmax = (MAP_W - 1) as i64;
    let ymax = (MAP_H - 1) as i64;
    let mut t0n = 0i64;
    let mut t0d = 1i64;
    let mut t1n = 1i64;
    let mut t1d = 1i64;
    let edges = [(-dx, x0), (dx, xmax - x0), (-dy, y0), (dy, ymax - y0)];
    for (p, q) in edges {
        if p == 0 {
            if q < 0 {
                return None;
            }
            continue;
        }
        let (num, den) = if p < 0 { (-q, -p) } else { (q, p) };
        if p < 0 {
            if frac_gt(num, den, t0n, t0d) {
                t0n = num;
                t0d = den;
            }
        } else if frac_gt(t1n, t1d, num, den) {
            t1n = num;
            t1d = den;
        }
    }
    if frac_gt(t0n, t0d, t1n, t1d) {
        return None;
    }
    let ax = round_div_i64(x0.saturating_mul(t0d).saturating_add(dx.saturating_mul(t0n)), t0d)
        .clamp(0, xmax) as i32;
    let ay = round_div_i64(y0.saturating_mul(t0d).saturating_add(dy.saturating_mul(t0n)), t0d)
        .clamp(0, ymax) as i32;
    let bx = round_div_i64(
        x1.saturating_mul(t1d).saturating_add(dx.saturating_mul(t1n - t1d)),
        t1d,
    )
    .clamp(0, xmax) as i32;
    let by = round_div_i64(
        y1.saturating_mul(t1d).saturating_add(dy.saturating_mul(t1n - t1d)),
        t1d,
    )
    .clamp(0, ymax) as i32;
    Some((ax, ay, bx, by))
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::{vec, vec::Vec};

    struct P {
        bm: Vec<u16>,
        spans: u32,
    }
    impl P {
        fn new() -> Self {
            P {
                bm: vec![0; (MAP_W * MAP_H) as usize],
                spans: 0,
            }
        }
        fn on(&self, x: i32, y: i32) -> bool {
            self.bm[(y * MAP_W + x) as usize] != 0
        }
    }
    impl Painter for P {
        fn span(&mut self, y: i32, x0: i32, x1: i32, color: u16) {
            self.spans += 1;
            for x in x0..=x1 {
                self.bm[(y * MAP_W + x) as usize] = color;
            }
        }
        fn dot(&mut self, x: i32, y: i32, color: u16) {
            self.bm[(y * MAP_W + x) as usize] = color;
        }
        fn line(&mut self, _x0: i32, _y0: i32, _x1: i32, _y1: i32, _color: u16, _thick: bool) {}
        fn rect(&mut self, _x: i32, _y: i32, _w: i32, _h: i32, _color: u16) {}
        fn glyph(&mut self, _x: i32, _y: i32, _w: i32, _h: i32, _b: &[u8], _f: u16, _g: u16) {}
        fn text(&mut self, _x: i32, _b: i32, _s: &[u8], _f: u16, _g: u16) {}
        fn text_width(&self, s: &[u8]) -> i32 {
            7 * s.len() as i32
        }
        fn text_metrics(&self) -> (i32, i32) {
            (13, 4)
        }
    }

    fn ring(buf: &mut PolyBuf, pts: &[(i32, i32)]) {
        assert!(buf.start_ring());
        for &(x, y) in pts {
            assert!(buf.push(x, y));
        }
    }

    #[test]
    fn even_odd_fills_rings_and_leaves_the_hole() {
        let mut b = PolyBuf::new();
        ring(&mut b, &[(10, 10), (10, 30), (30, 30), (30, 10)]);
        ring(&mut b, &[(15, 15), (25, 15), (25, 25), (15, 25)]);
        ring(&mut b, &[(40, 10), (40, 20), (50, 20), (50, 10)]);
        let mut p = P::new();
        fill_poly(&b, 7, &mut p);
        assert!(p.on(12, 12));
        assert!(p.on(12, 22));
        assert!(!p.on(20, 20), "the hole stays empty");
        assert!(p.on(45, 15), "the second outer ring fills too");
        assert!(!p.on(35, 15));
    }

    #[test]
    fn spans_beyond_the_edges_are_dropped() {
        let left = [(-100, 10), (-100, 60), (-50, 60), (-50, 10)];
        let right = [(300, 10), (300, 60), (350, 60), (350, 10)];
        for pts in [left, right] {
            let mut b = PolyBuf::new();
            ring(&mut b, &pts);
            let mut p = P::new();
            fill_poly(&b, 7, &mut p);
            assert_eq!(p.spans, 0, "no span for {pts:?}");
            assert!(p.bm.iter().all(|&c| c == 0));
        }
    }

    #[test]
    fn band_clip_matches_full_fill_inside_the_band() {
        let pts = [(10, 10), (10, 40), (60, 40), (60, 10)];
        let mut full = PolyBuf::new();
        ring(&mut full, &pts);
        let mut pf = P::new();
        fill_poly(&full, 3, &mut pf);
        let mut band = PolyBuf::new();
        let mut c = BandClip::new(20, 30);
        assert!(c.start_ring());
        for &(x, y) in &pts {
            assert!(c.push(&mut band, x, y));
        }
        assert!(c.close_ring(&mut band));
        let mut pb = P::new();
        fill_poly(&band, 3, &mut pb);
        for y in 20..30 {
            for x in 10..=60 {
                assert_eq!(pf.on(x, y), pb.on(x, y), "({x},{y})");
            }
        }
    }

    #[test]
    fn clip_line_clips_both_ends() {
        assert_eq!(clip_line(-100, 140, 400, 140), Some((0, 140, 239, 140)));
        assert_eq!(clip_line(120, -50, 120, 500), Some((120, 0, 120, 279)));
        assert_eq!(clip_line(-10, -10, -1, -1), None);
        assert_eq!(clip_line(-100, -100, 340, 340), Some((0, 0, 239, 239)));
    }

    #[test]
    fn clip_line_handles_extreme_and_long_segments() {
        assert_eq!(
            clip_line(-1_073_741_824, -1_073_741_824, 1_073_741_824, 1_073_741_824),
            Some((0, 0, 239, 239))
        );
        // Crosses only the left edge.
        assert_eq!(
            clip_line(-1_073_741_824, 140, 100, 140),
            Some((0, 140, 100, 140))
        );
        // Long, nearly vertical and nearly horizontal.
        assert_eq!(
            clip_line(120, -1_000_000_000, 121, 1_000_000_000),
            Some((121, 0, 121, 279))
        );
        assert_eq!(
            clip_line(-1_000_000_000, 140, 1_000_000_000, 141),
            Some((0, 141, 239, 141))
        );
        // Wholly outside and zero length.
        assert_eq!(clip_line(300, 300, 400, 400), None);
        assert_eq!(clip_line(-100, -100, -10, -10), None);
        assert_eq!(clip_line(100, 100, 100, 100), Some((100, 100, 100, 100)));
        assert_eq!(clip_line(-5, -5, -5, -5), None);
    }

    #[test]
    fn band_clip_spans_extreme_x() {
        let x = 1_073_741_824;
        let pts = [(-x, 0), (-x, 100), (x, 100), (x, 0)];
        let mut band = PolyBuf::new();
        let mut c = BandClip::new(40, 60);
        assert!(c.start_ring());
        for &(px, py) in &pts {
            assert!(c.push(&mut band, px, py));
        }
        assert!(c.close_ring(&mut band));
        assert_eq!(band.rings, 1);
        assert!(band.n >= 4);
        let mut saw_min = false;
        let mut saw_max = false;
        for &(px, py) in band.pt.iter().take(band.n as usize) {
            assert!((40..=60).contains(&py), "({px},{py})");
            saw_min |= px == i16::MIN;
            saw_max |= px == i16::MAX;
        }
        assert!(saw_min && saw_max, "both extreme sides survive the band clip");
        let mut p = P::new();
        fill_poly(&band, 1, &mut p);
        assert!(p.on(0, 40) && p.on(239, 59));
    }
}
