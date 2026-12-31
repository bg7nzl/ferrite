//! The viewport: a grid centre, zoom scale and the projection of grid units to map-area pixels.
//!
//! The projection is local equirectangular around the viewport's centre latitude. One grid unit is
//! 1/3000 degree; screen x grows east, screen y grows south while grid y grows north. Everything is
//! fixed-point integer arithmetic, so the firmware and the host tests see exactly the same pixels.

use super::{CENTRE, MAP_H, MAP_W};

pub const ZOOM_MIN: i32 = -4;
pub const ZOOM_MAX: i32 = 4;
/// Grid units per pixel, × 65536, for k = -4..=4 (index = k - ZOOM_MIN). k = 0 is 2025 units across 240 px ≈ 75 km.
pub const SCALE_Q16: [u32; 9] = [
    34_560, 69_120, 138_240, 276_480, 552_960, 1_105_920, 2_211_840, 4_423_680, 8_847_360,
];
/// Beijing (39.9042°N, 116.4074°E) in grid units.
pub const BEIJING: (i32, i32) = (349_222, 119_713);

/// cos of whole degrees 0..=90 in Q15.
const COS_DEG: [u32; 91] = [
    32768, 32763, 32748, 32723, 32688, 32643, 32588, 32524, 32449, 32365, 32270, 32166, 32052, 31928, 31795, 31651,
    31499, 31336, 31164, 30983, 30792, 30592, 30382, 30163, 29935, 29698, 29452, 29197, 28932, 28660, 28378, 28088,
    27789, 27482, 27166, 26842, 26510, 26170, 25822, 25466, 25102, 24730, 24351, 23965, 23571, 23170, 22763, 22348,
    21926, 21498, 21063, 20622, 20174, 19720, 19261, 18795, 18324, 17847, 17364, 16877, 16384, 15886, 15384, 14876,
    14365, 13848, 13328, 12803, 12275, 11743, 11207, 10668, 10126, 9580, 9032, 8481, 7927, 7371, 6813, 6252, 5690,
    5126, 4560, 3993, 3425, 2856, 2286, 1715, 1144, 572, 0,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub cx: i32,
    pub cy: i32,
    pub scale_q16: u32,
    /// Pixels per grid unit horizontally, Q32 (already scaled by cos of the centre latitude).
    pub kx: u64,
    /// Pixels per grid unit vertically, Q32.
    pub ky: u64,
}

fn cos_q15(cy: i32) -> u64 {
    let units = (cy as i64).unsigned_abs();
    let deg = units / 3000;
    if deg >= 90 {
        return COS_DEG[90] as u64;
    }
    let frac = units % 3000;
    let a = COS_DEG[deg as usize] as u64;
    let b = COS_DEG[deg as usize + 1] as u64;
    // Linear interpolation between whole degrees.
    if b >= a {
        a + (b - a) * frac / 3000
    } else {
        a - (a - b) * frac / 3000
    }
}

/// Rounded division (half away from zero) for `den > 0`. `num` is `dx << 32` with `dx: i32`, whose
/// magnitude is at most 2^63, and `den` is `kx`/`ky` at most 2^48; the unsigned magnitude avoids
/// overflow in `-num` (for `i32::MIN`) and in `num + den/2`, and the result saturates at i64 bounds.
fn div_round_wide(num: i64, den: i64) -> i64 {
    debug_assert!(den > 0);
    let half = den as u64 / 2;
    let q = (num.unsigned_abs() + half) / den as u64;
    if num >= 0 {
        q.min(i64::MAX as u64) as i64
    } else if q > i64::MAX as u64 {
        i64::MIN
    } else {
        -(q as i64)
    }
}

fn floor_div(num: i64, den: i64) -> i64 {
    debug_assert!(den != 0);
    let q = num / den;
    let r = num % den;
    if r != 0 && ((r < 0) != (den < 0)) {
        q - 1
    } else {
        q
    }
}

impl Viewport {
    fn recompute_k(&mut self) {
        let scale_q16 = self.scale_q16.clamp(1, 1 << 26);
        let inv_q32 = (1u64 << 48) / scale_q16 as u64;
        self.ky = inv_q32;
        self.kx = (inv_q32 * cos_q15(self.cy)) >> 15;
    }

    pub fn new(cx: i32, cy: i32, scale_q16: u32) -> Viewport {
        let scale_q16 = scale_q16.clamp(1, 1 << 26);
        let mut v = Viewport {
            cx,
            cy,
            scale_q16,
            kx: 0,
            ky: 0,
        };
        v.recompute_k();
        v
    }

    /// Grid units to map-area pixels; [`CENTRE`] is the centre.
    pub fn project(&self, gx: i32, gy: i32) -> (i32, i32) {
        let dx = gx as i64 - self.cx as i64;
        let dy = gy as i64 - self.cy as i64;
        // Data coordinates stay well inside the range where the products fit, but saturating here keeps
        // damaged coordinates from panicking in a debug build.
        let px = (CENTRE.0 as i64).saturating_add(dx.saturating_mul(self.kx as i64) >> 32);
        let py = (CENTRE.1 as i64).saturating_sub(dy.saturating_mul(self.ky as i64) >> 32);
        (px as i32, py as i32)
    }

    /// Moves the centre by whole screen pixels.
    pub fn pan_px(&mut self, dx: i32, dy: i32) {
        // `dx << 32` fits i64 for every i32 (magnitude ≤ 2^63) and kx/ky ≤ 2^48. The update saturates
        // before clamping to ±2^30, so extreme pans cannot overflow.
        // Near the poles cos is 0 so kx is 0; keep horizontal panning possible with the vertical scale.
        let kx = if self.kx != 0 { self.kx } else { self.ky };
        if kx != 0 {
            let d = div_round_wide((dx as i64) << 32, kx as i64);
            self.cx = (self.cx as i64)
                .saturating_add(d)
                .clamp(-(1i64 << 30), 1i64 << 30) as i32;
        }
        if self.ky != 0 {
            // Screen y grows south, grid y grows north.
            let d = div_round_wide((dy as i64) << 32, self.ky as i64);
            self.cy = (self.cy as i64)
                .saturating_sub(d)
                .clamp(-(1i64 << 30), 1i64 << 30) as i32;
        }
        self.recompute_k();
    }

    /// The grid rectangle of the map area plus a 4-pixel margin: (x0, y0, x1, y1), inclusive.
    pub fn grid_bbox(&self) -> (i32, i32, i32, i32) {
        if self.kx == 0 || self.ky == 0 {
            return (self.cx, self.cy, self.cx, self.cy);
        }
        // Pixel bounds with the 4-pixel margin: x in [-4, MAP_W + 4], y in [-4, MAP_H + 4].
        let (ccx, ccy) = (CENTRE.0 as i64, CENTRE.1 as i64);
        let left = -(ccx + 4) << 32;
        let right = (MAP_W as i64 - ccx + 4) << 32;
        let top = (ccy - (-4)) << 32;
        let bottom = (ccy - (MAP_H as i64 + 4)) << 32;
        let x0 = self.cx as i64 + floor_div(left, self.kx as i64);
        let x1 = self.cx as i64 + floor_div(right, self.kx as i64) + 1;
        let y0 = self.cy as i64 + floor_div(bottom, self.ky as i64);
        let y1 = self.cy as i64 + floor_div(top, self.ky as i64) + 1;
        (
            x0.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            y0.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            x1.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            y1.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        )
    }

    /// Grid units across the map area.
    pub fn width_units(&self) -> u32 {
        ((MAP_W as u64 * self.scale_q16 as u64) >> 16) as u32
    }
}

/// The scale for fixed zoom level `k`, clamped to the fixed range.
pub fn scale_for_level(k: i32) -> u32 {
    let k = k.clamp(ZOOM_MIN, ZOOM_MAX);
    SCALE_Q16[(k - ZOOM_MIN) as usize]
}

/// The fixed zoom level nearest to `scale_q16`, clamped to `ZOOM_MIN..=ZOOM_MAX`.
pub fn nearest_level(scale_q16: u32) -> i32 {
    let s = scale_q16 as u64;
    let mut best = 0usize;
    let mut best_d = u64::MAX;
    for (i, &v) in SCALE_Q16.iter().enumerate() {
        let d = s.abs_diff(v as u64);
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    ZOOM_MIN + best as i32
}

/// A viewport that contains the centre point and every tile (x0, y0, x1, y1), with an 8 px margin each
/// side. The centre is the middle of the combined bounding box; the scale is at least 1 unit per pixel.
pub fn fit_view(centre: (i32, i32), tiles: &[(i32, i32, i32, i32)]) -> Viewport {
    let mut min_x = centre.0;
    let mut max_x = centre.0;
    let mut min_y = centre.1;
    let mut max_y = centre.1;
    for &(x0, y0, x1, y1) in tiles {
        min_x = min_x.min(x0).min(x1);
        max_x = max_x.max(x0).max(x1);
        min_y = min_y.min(y0).min(y1);
        max_y = max_y.max(y0).max(y1);
    }
    let w = (max_x as i64 - min_x as i64).max(0) as u64;
    let h = (max_y as i64 - min_y as i64).max(0) as u64;
    const AV_W: u64 = (MAP_W - 16) as u64;
    const AV_H: u64 = (MAP_H - 16) as u64;
    let mid_x = ((min_x as i64 + max_x as i64) / 2) as i32;
    let mid_y = (min_y as i64 + max_y as i64) / 2;
    let cos = cos_q15(mid_y as i32);
    let need_x = w.saturating_mul(cos).saturating_mul(65536).div_ceil(AV_W * 32768);
    let need_y = (h * 65536).div_ceil(AV_H);
    let scale = need_x.max(need_y).clamp(65536, 1u64 << 26);
    // The projection's centre is `CENTRE`, not the geometric centre of the map area, so shift the grid
    // centre a little south to centre the bbox in the 8..272 band.
    let shift = ((CENTRE.1 - MAP_H / 2) as u64 * scale + 32768) / 65536;
    let cy = (mid_y - shift as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    Viewport::new(mid_x, cy, scale as u32)
}

/// Time weight of a station position: newer is larger.
pub fn weight(ago_s: u32) -> u32 {
    1024 / (1 + ago_s.min(86_400) / 60)
}

/// Time-weighted centre of station positions `(lat, lon, ago_s)` in 1e-7 degrees, as grid units.
pub fn weighted_centre(points: &[(i32, i32, u32)]) -> Option<(i32, i32)> {
    let mut slat = 0i64;
    let mut slon = 0i64;
    let mut sw = 0i64;
    for &(lat, lon, ago) in points {
        let w = weight(ago) as i64;
        slat += w * to_grid(lat) as i64;
        slon += w * to_grid(lon) as i64;
        sw += w;
    }
    if sw == 0 {
        return None;
    }
    // The viewport's centre is (x, y) = (lon, lat) in grid units.
    Some(((slon / sw) as i32, (slat / sw) as i32))
}

/// 1e-7 degrees to grid units (1/3000°), rounded to nearest.
pub fn to_grid(v_1e7: i32) -> i32 {
    let n = v_1e7 as i64 * 3;
    if n >= 0 {
        ((n + 5000) / 10_000) as i32
    } else {
        (-((-n + 5000) / 10_000)) as i32
    }
}

/// The smallest polygon net area (grid units²) drawn at this scale: max(2, 1.5·s²).
pub fn poly_min_area(scale_q16: u32) -> u32 {
    // 1.5 * (scale_q16 / 65536)^2 = 3 * scale_q16^2 / (2 * 2^32), rounded up so that
    // `area < poly_min_area` is exactly `area < 1.5 * s^2` for integer areas.
    let s = scale_q16 as u64;
    let num = 3u64.saturating_mul(s).saturating_mul(s);
    let den = 2u64 << 32;
    let v = num / den + u64::from(!num.is_multiple_of(den));
    (v.min(u32::MAX as u64) as u32).max(2)
}

/// The highest road class drawn at this scale. Class 2 (local roads) only when the view spans at most
/// 1012 units (about 37 km, zoom k ≤ −1). Class 1 up to 4050 units (about 150 km); expressways only
/// above that. The default 5 km view (k = −2) therefore shows local roads.
pub fn road_class_limit(scale_q16: u32) -> u8 {
    let w = (MAP_W as u64 * scale_q16 as u64) >> 16;
    if w <= 1012 {
        2
    } else if w <= 4050 {
        1
    } else {
        0
    }
}

/// The highest POI [`CLASS_RANK`] drawn at this scale. Street zooms show every class; the default 5 km
/// view (k = −2) shows every class too; farther out only major places and then cities remain.
pub fn poi_rank_limit(scale_q16: u32) -> u8 {
    let w = (MAP_W as u64 * scale_q16 as u64) >> 16;
    if w <= 1012 {
        9
    } else if w <= 2025 {
        4
    } else if w <= 8100 {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_round_trips_a_grid_point() {
        let v = Viewport::new(BEIJING.0, BEIJING.1, scale_for_level(0));
        for &(gx, gy) in &[
            (BEIJING.0, BEIJING.1),
            (BEIJING.0 + 5000, BEIJING.1 - 3000),
            (350_000, 121_000),
        ] {
            let (px, py) = v.project(gx, gy);
            let scale_units = v.scale_q16.div_ceil(65536) as i64;
            let rx = v.cx as i64 + ((px as i64 - 120) << 32) / v.kx as i64;
            let ry = v.cy as i64 - ((py as i64 - 160) << 32) / v.ky as i64;
            assert!((rx - gx as i64).abs() <= scale_units + 1, "x {rx} vs {gx}");
            assert!((ry - gy as i64).abs() <= scale_units + 1, "y {ry} vs {gy}");
        }
        assert_eq!(v.project(BEIJING.0, BEIJING.1), (120, 160));
    }

    #[test]
    fn weights_are_monotone() {
        let mut last = weight(0);
        for t in [0u32, 1, 30, 60, 600, 3600, 86_400, 100_000] {
            let w = weight(t);
            assert!(w <= last, "weight at {t}");
            last = w;
        }
        assert_eq!(weighted_centre(&[(399_042_000, 1_164_074_000, 0)]), Some(BEIJING));
        assert_eq!(to_grid(399_042_000), 119_713);
    }

    #[test]
    fn fit_view_contains_the_centre_and_tiles() {
        let tiles = [(337_500, 69_000, 342_000, 72_000), (342_000, 69_000, 346_500, 72_000)];
        let v = fit_view(BEIJING, &tiles);
        for &(x0, y0, x1, y1) in &tiles {
            for (gx, gy) in [(x0, y0), (x1, y1), (x0, y1), (x1, y0)] {
                let (px, py) = v.project(gx, gy);
                assert!(
                    (8..=MAP_W - 8).contains(&px) && (8..=MAP_H - 8).contains(&py),
                    "({px},{py})"
                );
            }
        }
        let (px, py) = v.project(BEIJING.0, BEIJING.1);
        assert!((8..=MAP_W - 8).contains(&px) && (8..=MAP_H - 8).contains(&py));
    }

    #[test]
    fn zoom_levels_and_limits() {
        for k in ZOOM_MIN..=ZOOM_MAX {
            assert_eq!(nearest_level(scale_for_level(k)), k);
        }
        assert_eq!(nearest_level(1), ZOOM_MIN);
        assert_eq!(nearest_level(u32::MAX), ZOOM_MAX);
        assert_eq!(road_class_limit(scale_for_level(-4)), 2);
        assert_eq!(road_class_limit(scale_for_level(-1)), 2);
        assert_eq!(road_class_limit(scale_for_level(0)), 1);
        assert_eq!(road_class_limit(scale_for_level(1)), 1);
        assert_eq!(road_class_limit(scale_for_level(2)), 0);
        assert_eq!(road_class_limit(scale_for_level(4)), 0);
        assert_eq!(poi_rank_limit(scale_for_level(-4)), 9);
        assert_eq!(poi_rank_limit(scale_for_level(-3)), 9);
        assert_eq!(poi_rank_limit(scale_for_level(0)), 4);
        assert_eq!(poi_rank_limit(scale_for_level(2)), 2);
        assert_eq!(poi_rank_limit(scale_for_level(4)), 1);
        assert!(poly_min_area(scale_for_level(0)) >= 2);
    }

    #[test]
    fn pan_recomputes_k_for_the_new_latitude() {
        let mut v = Viewport::new(0, 0, scale_for_level(0));
        let old_kx = v.kx;
        v.pan_px(0, -1000);
        assert!(v.cy > 0);
        assert_ne!(v.kx, old_kx, "kx follows the centre latitude");
        let want = Viewport::new(v.cx, v.cy, v.scale_q16);
        assert_eq!((v.kx, v.ky), (want.kx, want.ky));
    }

    #[test]
    fn poly_min_area_is_the_ceiling_of_one_and_a_half_s_squared() {
        assert_eq!(poly_min_area(65536), 2);
        assert_eq!(poly_min_area(2 * 65536), 6);
        assert_eq!(poly_min_area(3 * 65536), 14, "ceil(13.5)");
        assert_eq!(poly_min_area(1), 2);
    }

    #[test]
    fn fit_view_scales_the_x_extent_by_cos_of_the_mid_latitude() {
        let centre = (0, 180_000); // 60 degrees north: cos = 0.5
        let tiles = [(0, 180_000, 10_000, 180_000)];
        let v = fit_view(centre, &tiles);
        let cos = cos_q15(180_000);
        let want_x = (10_000u64 * cos * 65536).div_ceil((MAP_W as u64 - 16) * 32768);
        assert_eq!(v.scale_q16 as u64, want_x.max(65536));
        let unscaled = (10_000u64 * 65536).div_ceil(MAP_W as u64 - 16);
        assert!(v.scale_q16 as u64 <= unscaled / 2 + 4);
    }

    #[test]
    fn pan_moves_the_centre_about_a_whole_pixel() {
        let mut v = Viewport::new(0, 0, scale_for_level(0));
        let (px, py) = v.project(0, 0);
        v.pan_px(80, -40);
        let (nx, ny) = v.project(0, 0);
        assert!((px - nx - 80).abs() <= 1);
        assert!((py - ny + 40).abs() <= 1);
    }

    #[test]
    fn pan_clamps_at_the_centre_limit() {
        let mut v = Viewport::new(0, 0, scale_for_level(0));
        v.pan_px(i32::MAX, i32::MIN);
        assert_eq!((v.cx, v.cy), (1 << 30, 1 << 30));
        v.pan_px(i32::MIN, i32::MAX);
        assert_eq!((v.cx, v.cy), (-(1 << 30), -(1 << 30)));

        // Smallest scale: largest kx/ky, so the rounded numerator addition would overflow i64
        // without the magnitude-based division.
        let mut w = Viewport::new(0, 0, 1);
        w.pan_px(i32::MAX, i32::MIN);
        assert_eq!((w.cx, w.cy), (32_768, 32_768));
        let mut w2 = Viewport::new(0, 0, 1);
        w2.pan_px(i32::MIN, i32::MAX);
        assert_eq!((w2.cx, w2.cy), (-32_768, -32_768));
    }
}
