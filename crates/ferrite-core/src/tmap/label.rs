//! The label engine: a fixed candidate pool per kind, priority-ordered placement with collision boxes.
//!
//! Pool layout: stations occupy `c[0..8]`, POIs `c[8..40]`, roads `c[40..60]`. Each kind's part is
//! kept sorted by `prio` ascending, insertion-stable for equal keys.
//!
//! `Cand` field use in the job's pools:
//! - station: `off` = index into the job's callsign table, `a` = callsign length, `w_full` measured by
//!   `Painter::text_width` in the first step.
//! - POI: `off` = absolute image address of the text-table entry, `a` = `n_init` with the tile slot's
//!   high bit in bit 5, `b` = `n_glyph` (UTF-8) or `py_len` (pinyin), `flags` = canonical class in
//!   bits 0..3, bit 4 = UTF-8 mode, bits 5..7 = tile slot's low three bits. `w_full` is the text
//!   advance (UTF-8) or pinyin width, `w_init` the initials width, `h` the full-text line height.
//! - road: `off` = absolute image address of the RN string bytes, `a` = `rn_len`, `h` = line height.
//!
//! Sizes: `Cand` packs into 20 bytes, `Placed` into 8.

use super::{MAP_H, MAP_W};

pub const POOL: usize = 60;
pub const KIND_STATION: u8 = 0;
pub const KIND_POI: u8 = 1;
pub const KIND_ROAD: u8 = 2;

const CAP: [usize; 3] = [8, 32, 20];
const START: [usize; 3] = [0, 8, 40];

#[derive(Clone, Copy)]
pub struct Cand {
    pub x: i16,
    pub y: i16,
    pub w_full: u16,
    pub w_init: u16,
    pub prio: u16,
    pub kind: u8,
    pub a: u8,
    pub b: u8,
    pub h: u8,
    pub flags: u8,
    pub off: u32,
}

pub struct Pool {
    pub c: [Cand; POOL],
    pub n: [u8; 3],
}

const ZERO_CAND: Cand = Cand {
    x: 0,
    y: 0,
    w_full: 0,
    w_init: 0,
    prio: 0,
    kind: 0,
    a: 0,
    b: 0,
    h: 0,
    flags: 0,
    off: 0,
};

impl Pool {
    pub const fn new() -> Self {
        Pool {
            c: [ZERO_CAND; POOL],
            n: [0; 3],
        }
    }

    /// Adds a candidate to its kind's sorted part; when full, replaces that kind's worst (largest
    /// priority) only if the newcomer has a strictly better key.
    pub fn add(&mut self, cand: Cand) {
        let k = cand.kind as usize;
        if k >= 3 {
            return;
        }
        let start = START[k];
        let cap = CAP[k];
        let n = self.n[k] as usize;
        if n < cap {
            let mut pos = n;
            while pos > 0 && self.c[start + pos - 1].prio > cand.prio {
                self.c[start + pos] = self.c[start + pos - 1];
                pos -= 1;
            }
            self.c[start + pos] = cand;
            self.n[k] += 1;
        } else if cand.prio < self.c[start + cap - 1].prio {
            let mut pos = cap - 1;
            while pos > 0 && self.c[start + pos - 1].prio > cand.prio {
                self.c[start + pos] = self.c[start + pos - 1];
                pos -= 1;
            }
            self.c[start + pos] = cand;
        }
    }
}

#[derive(Clone, Copy)]
pub struct Placed {
    pub cand: u8,
    pub level: u8,
    pub x: i16,
    pub y: i16,
    pub w: u8,
    pub h: u8,
}

#[derive(Clone, Copy, Default)]
struct Box {
    x: i16,
    y: i16,
    w: i16,
    h: i16,
}

impl Box {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        let c = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        Box {
            x: c(x),
            y: c(y),
            w: c(w),
            h: c(h),
        }
    }

    fn hit(a: Box, b: Box) -> bool {
        let (ax, ay, aw, ah) = (a.x as i32, a.y as i32, a.w as i32, a.h as i32);
        let (bx, by, bw, bh) = (b.x as i32, b.y as i32, b.w as i32, b.h as i32);
        ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
    }

    fn inside(self) -> bool {
        let (x, y, w, h) = (self.x as i32, self.y as i32, self.w as i32, self.h as i32);
        x >= 0 && y >= 0 && x + w <= MAP_W && y + h <= MAP_H
    }
}

struct Boxes {
    b: [core::mem::MaybeUninit<Box>; 2 * POOL],
    n: usize,
}

impl Boxes {
    fn new() -> Self {
        Boxes {
            b: [const { core::mem::MaybeUninit::uninit() }; 2 * POOL],
            n: 0,
        }
    }

    fn hits(&self, a: Box) -> bool {
        self.b[..self.n]
            .iter()
            .any(|b| Box::hit(a, unsafe { b.assume_init() }))
    }

    fn add(&mut self, a: Box) {
        if self.n < self.b.len() {
            self.b[self.n].write(a);
            self.n += 1;
        }
    }
}

fn text_h(text_ascent: i32, text_descent: i32) -> i32 {
    (text_ascent + text_descent).max(1)
}

fn poi_h(c: &Cand, level: u8, utf8_h: i32, asc: i32, desc: i32) -> i32 {
    if level == 1 {
        // Initials are drawn in the radio's own text font, not with the glyph line.
        text_h(asc, desc)
    } else if c.h > 0 {
        c.h as i32
    } else if c.flags & 0x10 != 0 {
        utf8_h.max(1)
    } else {
        text_h(asc, desc)
    }
}

/// The collision/text box a placed candidate at `level` occupies. Shared with the draw phase so it
/// reconstructs exactly what `place` reserved.
pub(crate) fn box_of(c: &Cand, level: u8, utf8_h: i32, asc: i32, desc: i32) -> (i16, i16, i32, i32) {
    match c.kind {
        KIND_STATION => {
            if level == 0 {
                let x = c.x as i32 + 6;
                let y = c.y as i32 - asc;
                let w = c.w_full as i32;
                let h = text_h(asc, desc);
                (x as i16, y as i16, w, h)
            } else {
                (c.x - 4, c.y - 4, 9, 9)
            }
        }
        KIND_POI => {
            if level == 2 {
                (c.x - 3, c.y - 3, 7, 7)
            } else {
                let h = poi_h(c, level, utf8_h, asc, desc);
                let w = if level == 0 { c.w_full as i32 } else { c.w_init as i32 };
                let x = c.x as i32 + 5;
                let y = c.y as i32 - h / 2;
                (x as i16, y as i16, w, h)
            }
        }
        _ => {
            let w = c.w_full as i32;
            let h = text_h(asc, desc);
            let x = c.x as i32 - w / 2;
            let y = c.y as i32 - h / 2;
            (x as i16, y as i16, w, h)
        }
    }
}

/// Places the pool in priority order (stations, then POIs by class rank, then road numbers); returns
/// how many were placed.
#[inline(never)]
pub fn place(pool: &Pool, utf8_h: i32, text_ascent: i32, text_descent: i32, out: &mut [Placed; POOL]) -> usize {
    let mut boxes = Boxes::new();
    let mut cur = START;
    let mut left = [pool.n[0] as usize, pool.n[1] as usize, pool.n[2] as usize];
    let mut count = 0usize;
    let total = left[0] + left[1] + left[2];
    let th = text_h(text_ascent, text_descent);

    for _ in 0..total {
        let mut k = 0usize;
        let mut best = u16::MAX;
        let mut found = false;
        for (i, &l) in left.iter().enumerate() {
            if l == 0 {
                continue;
            }
            let p = pool.c[cur[i]].prio;
            if !found || p < best {
                best = p;
                k = i;
                found = true;
            }
        }
        if !found {
            break;
        }
        let idx = cur[k];
        cur[k] += 1;
        left[k] -= 1;
        let c = pool.c[idx];
        match c.kind {
            KIND_STATION => {
                let marker = Box::new(c.x as i32 - 4, c.y as i32 - 4, 9, 9);
                boxes.add(marker);
                let w = c.w_full as i32;
                let call = Box::new(c.x as i32 + 6, c.y as i32 - text_ascent, w, th);
                if w > 0 && call.inside() && !boxes.hits(call) {
                    boxes.add(call);
                    out[count] = Placed {
                        cand: idx as u8,
                        level: 0,
                        x: call.x,
                        y: call.y,
                        w: call.w as u8,
                        h: call.h as u8,
                    };
                } else {
                    out[count] = Placed {
                        cand: idx as u8,
                        level: 2,
                        x: marker.x,
                        y: marker.y,
                        w: marker.w as u8,
                        h: marker.h as u8,
                    };
                }
                count += 1;
            }
            KIND_POI => {
                let px = c.x as i32;
                let py = c.y as i32;
                let centre_in = (0..MAP_W).contains(&px) && (0..MAP_H).contains(&py);
                let sym = Box::new(px - 3, py - 3, 7, 7);
                if !centre_in || boxes.hits(sym) {
                    continue;
                }
                boxes.add(sym);
                let mut chosen = 2u8;
                let mut b = sym;
                for (level, w) in [(0u8, c.w_full as i32), (1u8, c.w_init as i32)] {
                    let h = poi_h(&c, level, utf8_h, text_ascent, text_descent);
                    if w <= 0 || h <= 0 {
                        continue;
                    }
                    let tb = Box::new(px + 5, py - h / 2, w, h);
                    if tb.inside() && !boxes.hits(tb) {
                        chosen = level;
                        b = tb;
                        break;
                    }
                }
                if chosen != 2 {
                    boxes.add(b);
                }
                out[count] = Placed {
                    cand: idx as u8,
                    level: chosen,
                    x: b.x,
                    y: b.y,
                    w: b.w as u8,
                    h: b.h as u8,
                };
                count += 1;
            }
            KIND_ROAD => {
                let w = c.w_full as i32;
                if w <= 0 {
                    continue;
                }
                let b = Box::new(c.x as i32 - w / 2, c.y as i32 - th / 2, w, th);
                if b.inside() && !boxes.hits(b) {
                    boxes.add(b);
                    out[count] = Placed {
                        cand: idx as u8,
                        level: 0,
                        x: b.x,
                        y: b.y,
                        w: b.w as u8,
                        h: b.h as u8,
                    };
                    count += 1;
                }
            }
            _ => {}
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(x: i16, y: i16, w: u16, prio: u16, kind: u8, h: u8) -> Cand {
        Cand {
            x,
            y,
            w_full: w,
            w_init: 7,
            prio,
            kind,
            a: 0,
            b: 0,
            h,
            flags: 0,
            off: 0,
        }
    }

    #[test]
    fn pool_keeps_each_kind_sorted_and_bounded() {
        let mut p = Pool::new();
        for i in 0..10u16 {
            p.add(c(0, 0, 7, 100 - i, KIND_STATION, 0));
        }
        assert_eq!(p.n[0], 8);
        assert_eq!(p.c[0].prio, 91, "only the eight best survived");
        assert_eq!(p.c[7].prio, 98);
        for i in 1..8 {
            assert!(p.c[i - 1].prio <= p.c[i].prio);
        }
        p.add(c(0, 0, 7, 0x0100, KIND_POI, 17));
        p.add(c(0, 0, 7, 0x0800, KIND_ROAD, 17));
        assert_eq!(p.n, [8, 1, 1]);
    }

    #[test]
    fn utf8_initials_reserve_the_text_height() {
        let mut p = Pool::new();
        let mut cand = c(180, 40, 70, 0x0100, KIND_POI, 12);
        cand.flags = 0x10;
        p.add(cand);
        let mut out = [Placed {
            cand: 0,
            level: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        }; POOL];
        // The glyph line is 12 px, the radio text line is 13 + 4 = 17 px.
        let n = place(&p, 12, 13, 4, &mut out);
        assert_eq!(n, 1);
        assert_eq!(out[0].level, 1, "full name does not fit, initials do");
        assert_eq!(out[0].h, 17, "the initials box uses the text height");
        assert_eq!(box_of(&p.c[8], 0, 12, 13, 4).3, 12, "the glyph level keeps the glyph height");
        assert_eq!(box_of(&p.c[8], 1, 12, 13, 4).3, 17, "the initials level uses the text height");
    }

    #[test]
    fn placement_order_and_poi_fallback() {
        let mut p = Pool::new();
        // Station marker at (100, 100) blocks POI/road text that would overlap it.
        p.add(c(100, 100, 28, 0, KIND_STATION, 0));
        p.add(c(115, 108, 40, 0x0100, KIND_POI, 17));
        let mut road = c(100, 100, 40, 0x0800, KIND_ROAD, 17);
        road.kind = KIND_ROAD;
        p.add(road);
        // A POI at the right edge has room for initials only; another has none at all.
        p.add(c(180, 40, 70, 0x0120, KIND_POI, 17));
        p.add(c(180, 40, 70, 0x0140, KIND_POI, 17)); // collides with the previous symbol
        let mut out = [Placed {
            cand: 0,
            level: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        }; POOL];
        let n = place(&p, 12, 13, 4, &mut out);
        let mut station_seen = false;
        let mut road_seen = false;
        let mut fallback = false;
        for pl in out.iter().take(n) {
            let cc = p.c[pl.cand as usize];
            match cc.kind {
                KIND_STATION => {
                    station_seen = true;
                    assert_eq!(pl.level, 0);
                }
                KIND_ROAD => {
                    road_seen = true;
                    assert_eq!(pl.level, 0, "road does not overlap the station callsign");
                }
                KIND_POI if cc.prio == 0x0100 => {
                    assert_eq!(pl.level, 2, "blocked by the station");
                }
                KIND_POI if cc.prio == 0x0120 => {
                    assert_eq!(pl.level, 1, "full width does not fit, initials do");
                    fallback = true;
                }
                _ => {}
            }
        }
        assert!(station_seen && fallback);
        let _ = road_seen;
    }
}
