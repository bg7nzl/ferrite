//! Fixed 0–3000 Hz FT8 waterfall strip helpers (240 columns × 32 rows, 12.5 Hz/col, 1.875 s/row).
//!
//! Pure `no_std`, zero-allocation logic shared between the decoders' hop hook (DSP interrupt
//! context, zero-wait flash) and the UI row renderer (thread mode, slow flash).

#![allow(clippy::needless_range_loop)]

use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed};

/// Display columns across the fixed 0–3000 Hz axis (`12.5 Hz` per column).
pub const WF_COLS: usize = 240;
/// History rows kept in ST7789 GRAM (`4 slots × 8 rows = 32 rows`).
pub const WF_ROWS: usize = 32;
/// Rows per 15 s FT8 slot (`8 × 1,875 ms = 15,000 ms`).
pub const WF_SLOT_ROWS: u8 = 8;
/// Duration of one waterfall row in milliseconds.
pub const WF_ROW_MS: u32 = 1_875;
/// Logical top Y of the waterfall strip on the 240×320 panel (`y = 48..80`).
pub const WF_TOP_Y: u16 = 48;
/// Panel height (pixels) for ST7789 `MADCTL = 0xC0` physical GRAM mapping.
pub const PANEL_H: u16 = 320;
/// ST7789 `VSCRDEF` Top Fixed Area in physical GRAM lines (`logical y = 80..320`, 240 rows).
pub const VSCR_TFA: u16 = PANEL_H - (WF_TOP_Y + WF_ROWS as u16);
/// ST7789 `VSCRDEF` Bottom Fixed Area in physical GRAM lines (`logical y = 0..48`, 48 rows).
pub const VSCR_BFA: u16 = WF_TOP_Y;

/// Total displayed audio span in millihertz (`3,000 Hz`).
pub const WF_SPAN_MHZ: i32 = 3_000_000;
/// Width of one column in millihertz (`3_000_000 / 240 = 12_500`).
pub const WF_COL_MHZ: i32 = WF_SPAN_MHZ / WF_COLS as i32;
/// Span of the 8 FT8 tones (`7 × 6.25 Hz = 43.75 Hz`) in millihertz.
const FT8_TONE_SPAN_MHZ: i32 = 7 * 6_250;

/// Highest value reserved for RX spectrum levels (`0` = out of passband / black, `1..=252` = RX).
pub const RX_MAX: u8 = 252;
/// Deterministic TX marker values in `HOLD`, ordered strictly above [`RX_MAX`] so `fetch_max`
/// from RX hops never overwrites a TX marker in the same row.
pub const MARK_LOW: u8 = 253;
pub const MARK_MID: u8 = 254;
pub const MARK_HIGH: u8 = 255;

/// Plain function pointer installed by firmware at startup (`None` in host tests).
///
/// Arguments: `(first_hz, step_hz, levels, drift_hz_s, center_ms)`.
pub type SpectrumHook = fn(f32, f32, &[i8], f32, i64);

static SPECTRUM_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Install or clear the per-hop spectrum hook called by [`crate::StreamReceiver`] and
/// [`crate::WaterfallReceiver`].
pub fn set_spectrum_hook(hook: Option<SpectrumHook>) {
    let addr = match hook {
        Some(f) => f as usize,
        None => 0,
    };
    SPECTRUM_HOOK.store(addr, Relaxed);
}

#[inline]
pub(crate) fn emit_spectrum(
    first_hz: f32,
    step_hz: f32,
    levels: &[i8],
    drift_hz_s: f32,
    center_ms: i64,
) {
    let addr = SPECTRUM_HOOK.load(Relaxed);
    if addr != 0 {
        // SAFETY: `SPECTRUM_HOOK` only ever stores `0` or a `SpectrumHook` function pointer.
        let f: SpectrumHook = unsafe { core::mem::transmute::<usize, SpectrumHook>(addr) };
        f(first_hz, step_hz, levels, drift_hz_s, center_ms);
    }
}

/// Fold one esftx spectrum row onto the 240 columns. `levels` is already relative to that
/// row's noise floor. Each bin lands on `first_hz + i * step_hz`; a column keeps the stronger level.
pub fn fold_levels(hold: &[AtomicU8; WF_COLS], first_hz: f32, step_hz: f32, levels: &[i8]) {
    let col_hz = WF_COL_MHZ as f32 / 1000.0;
    for (i, &level) in levels.iter().enumerate() {
        let hz = first_hz + i as f32 * step_hz;
        if !(0.0..3_000.0).contains(&hz) {
            continue;
        }
        let col = (hz / col_hz) as usize;
        if col >= WF_COLS {
            continue;
        }
        // Shift into `1..=252`. Zero stays "no bin", so an empty column is still black.
        let v = i16::from(level).saturating_add(13).clamp(1, i16::from(RX_MAX)) as u8;
        if hold[col].load(Relaxed) < v {
            let _ = hold[col].fetch_max(v, Relaxed);
        }
    }
}

/// Fold one esftx spectrum row after removing the receiver's slope offset at `center_ms`.
///
/// A zero drift uses [`fold_levels`] unchanged (ground FT8/FT4). Otherwise each bin's frequency
/// `first_hz + i * step_hz` is shifted by `drift_hz_s * center_ms / 1000` before the same
/// `0..3000 Hz` range check and peak-hold mapping.
pub fn fold_levels_drift(
    hold: &[AtomicU8; WF_COLS],
    first_hz: f32,
    step_hz: f32,
    levels: &[i8],
    drift_hz_s: f32,
    center_ms: i64,
) {
    if drift_hz_s == 0.0 {
        fold_levels(hold, first_hz, step_hz, levels);
        return;
    }
    let col_hz = WF_COL_MHZ as f32 / 1000.0;
    let shift_hz = drift_hz_s * center_seconds(center_ms);
    for (i, &level) in levels.iter().enumerate() {
        let hz = first_hz + i as f32 * step_hz - shift_hz;
        if !(0.0..3_000.0).contains(&hz) {
            continue;
        }
        let col = (hz / col_hz) as usize;
        if col >= WF_COLS {
            continue;
        }
        // Shift into `1..=252`. Zero stays "no bin", so an empty column is still black.
        let v = i16::from(level).saturating_add(13).clamp(1, i16::from(RX_MAX)) as u8;
        if hold[col].load(Relaxed) < v {
            let _ = hold[col].fetch_max(v, Relaxed);
        }
    }
}

/// Convert `center_ms` to seconds without an `i64`-to-`f32` library call in the DSP hook.
#[inline]
fn center_seconds(center_ms: i64) -> f32 {
    let mag = center_ms.unsigned_abs();
    let ms = ((mag >> 32) as u32 as f32) * 4_294_967_296.0 + (mag as u32 as f32);
    let s = ms / 1000.0;
    if center_ms < 0 { -s } else { s }
}

/// Fold one hop of quantized half-dB bins into the 240-column peak-hold row.
///
/// Bins outside `0..3000 Hz` are ignored. Bins inside the active passband map to `1..=RX_MAX`
/// (leaving out-of-passband columns at `0` = pure black) and combine with `fetch_max`. Because
/// TX markers sit at `253..=255 > RX_MAX`, RX hops can never overwrite a TX marker.
#[allow(clippy::manual_range_contains)]
pub fn fold_rx(hold: &[AtomicU8; WF_COLS], bins: &[u8], floor_sub: u8, start_mhz: i32, step_mhz: u32) {
    let step = step_mhz as i32;
    let mut hz = start_mhz;
    for &raw in bins {
        if hz >= 0 && hz < WF_SPAN_MHZ {
            let col = (hz / WF_COL_MHZ) as usize;
            let v = raw.saturating_sub(floor_sub).clamp(1, RX_MAX);
            if hold[col].load(Relaxed) < v {
                let _ = hold[col].fetch_max(v, Relaxed);
            }
        }
        hz += step;
    }
}

/// Fold coarse bins whose step is wider than one column: each bin fills every column it covers.
///
/// `skip` columns are left untouched (the high-resolution decoder window). The value is the same
/// maxpool as [`fold_rx`]: `raw - floor_sub`, clamped to `1..=RX_MAX`.
#[allow(clippy::manual_range_contains)]
pub fn fold_rx_span(
    hold: &[AtomicU8; WF_COLS],
    bins: &[u8],
    floor_sub: u8,
    start_mhz: i32,
    step_mhz: u32,
    skip: Option<(usize, usize)>,
) {
    let step = step_mhz as i32;
    let mut hz = start_mhz;
    for &raw in bins {
        if hz >= 0 && hz < WF_SPAN_MHZ && step > 0 {
            let c0 = (hz / WF_COL_MHZ) as usize;
            let c1 = ((hz + step - 1) / WF_COL_MHZ) as usize;
            let v = raw.saturating_sub(floor_sub).clamp(1, RX_MAX);
            let mut c = c0;
            while c <= c1 && c < WF_COLS {
                if !skip.is_some_and(|(lo, hi)| c >= lo && c <= hi) && hold[c].load(Relaxed) < v {
                    let _ = hold[c].fetch_max(v, Relaxed);
                }
                c += 1;
            }
        }
        hz += step;
    }
}

/// Columns of the high-resolution decoder window: `center ± 400 Hz` (Wide) or `center ± 200 Hz`
/// (Zoom). Clamped to the 240-column strip.
#[must_use]
pub fn window_cols(wide: bool, center_hz: u16) -> (u16, u16) {
    let half = if wide { 400 } else { 200 };
    let center = i32::from(center_hz);
    let lo = ((center - half).max(0) * 1_000) / WF_COL_MHZ;
    let hi = ((center + half).max(0) * 1_000) / WF_COL_MHZ;
    (lo.clamp(0, WF_COLS as i32 - 1) as u16, hi.clamp(0, WF_COLS as i32 - 1) as u16)
}

/// Stamp the deterministic 8-tone TX bar (`audio_hz ..= audio_hz + 43.75 Hz`) into `hold`
/// using the power colour (`0` Low -> yellow, `1` Mid -> orange, `2+` High -> red).
///
/// Columns outside the TX tones are left untouched so RX before/after mid-row TX is preserved.
pub fn stamp_tx(hold: &[AtomicU8; WF_COLS], audio_hz: u16, power: u8) {
    let mark = match power {
        0 => MARK_LOW,
        1 => MARK_MID,
        _ => MARK_HIGH,
    };
    let start_mhz = i32::from(audio_hz) * 1_000;
    let end_mhz = start_mhz + FT8_TONE_SPAN_MHZ;
    if end_mhz < 0 || start_mhz >= WF_SPAN_MHZ {
        return;
    }
    let c0 = (start_mhz.max(0) / WF_COL_MHZ) as usize;
    let c1 = (end_mhz.min(WF_SPAN_MHZ - 1) / WF_COL_MHZ) as usize;
    let mut c = c0;
    while c <= c1 {
        let _ = hold[c].fetch_max(mark, Relaxed);
        c += 1;
    }
}

/// Atomically drain `hold` into `out` and reset every column to `0`.
pub fn take_row(hold: &[AtomicU8; WF_COLS], out: &mut [u8; WF_COLS]) {
    let mut i = 0;
    while i < WF_COLS {
        out[i] = hold[i].swap(0, Relaxed);
        i += 1;
    }
}

/// Clear `hold` to `0` across all columns.
pub fn clear_hold(hold: &[AtomicU8; WF_COLS]) {
    let mut i = 0;
    while i < WF_COLS {
        hold[i].store(0, Relaxed);
        i += 1;
    }
}

/// Row index (`0..=7`) inside the current 15 s FT8 slot (`1,875 ms` per row).
pub fn row_index(sec: u32, ms: u16) -> u8 {
    let into_ms = (sec % 15) * 1_000 + u32::from(ms);
    let r = into_ms / WF_ROW_MS;
    if r >= u32::from(WF_SLOT_ROWS) { WF_SLOT_ROWS - 1 } else { r as u8 }
}

/// Logical write row `write_y` (`48..=79`) and ST7789 `VSCSAD` scroll pointer `vsp` (`240..=271`)
/// for scroll step `step` (`0..32`), placing each new row at the bottom of the strip (`y = 79`)
/// and scrolling older rows upward under `MADCTL = 0xC0` (`MY = 1, ML = 0`).
pub fn scroll_step(step: u8) -> (u16, u16) {
    let s = step & 31;
    let off = (WF_ROWS as u8 - s) & 31;
    let vsp = VSCR_TFA + u16::from(off);
    let write_y = (PANEL_H - 1) - vsp;
    (write_y, vsp)
}

const fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | (b as u16 >> 3)
}

/// RGB565 colours for RX levels (`0` = black out-of-band, `1..=15` = dark navy → teal → green).
/// Yellow, orange and red are reserved strictly for TX markers (`253..=255`).
const RX_LUT: [u16; 16] = [
    rgb565(0x00, 0x00, 0x00), // 0: no data / out of passband
    rgb565(0x05, 0x0E, 0x1C), // 1: in-band floor
    rgb565(0x09, 0x1A, 0x34), // 2
    rgb565(0x0E, 0x28, 0x4E), // 3
    rgb565(0x13, 0x3B, 0x6B), // 4
    rgb565(0x18, 0x50, 0x86), // 5
    rgb565(0x1C, 0x68, 0x9C), // 6
    rgb565(0x20, 0x82, 0xAE), // 7
    rgb565(0x24, 0x9C, 0xB8), // 8
    rgb565(0x2C, 0xB4, 0xB4), // 9
    rgb565(0x3A, 0xCA, 0xAC), // 10
    rgb565(0x4E, 0xDC, 0x9C), // 11
    rgb565(0x68, 0xEC, 0x8C), // 12
    rgb565(0x88, 0xF6, 0x80), // 13
    rgb565(0xAA, 0xFC, 0x88), // 14
    rgb565(0xD0, 0xFF, 0xA8), // 15
];

/// Low-power TX colour (yellow).
pub const COLOR_TX_LOW: u16 = rgb565(0xFF, 0xF0, 0x40);
/// Mid-power TX colour (orange).
pub const COLOR_TX_MID: u16 = rgb565(0xFF, 0x98, 0x00);
/// High-power TX colour (red, matching Ferrite `RED`).
pub const COLOR_TX_HIGH: u16 = rgb565(0xE5, 0x48, 0x4D);
/// Decode-window edge colour (red). The vertical edge uses the same red as TX High for now; the
/// shapes differ (vertical line vs. horizontal tone bar).
pub const COLOR_EDGE: u16 = COLOR_TX_HIGH;
/// Pending decode-window edge colour (blue): the range that will apply at the next 15 s boundary.
pub const COLOR_PENDING: u16 = rgb565(0x30, 0x90, 0xFF);

/// Every column a Wide/Zoom window edge or centre can occupy (15 columns).
pub const EDGE_COLS: [u8; 15] = [0, 16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224];

/// Index of `col` in [`EDGE_COLS`], or `None` when it is not a possible window edge.
#[must_use]
pub fn edge_index(col: u16) -> Option<usize> {
    EDGE_COLS.iter().position(|&c| u16::from(c) == col)
}

/// Map one held byte (`0` = black, `1..=252` = RX half-dB above floor, `253..=255` = TX) to RGB565.
pub fn color_of(v: u8) -> u16 {
    match v {
        0 => 0x0000,
        MARK_LOW => COLOR_TX_LOW,
        MARK_MID => COLOR_TX_MID,
        MARK_HIGH => COLOR_TX_HIGH,
        rx => {
            let idx = ((usize::from(rx) + 3) / 6).clamp(1, 15);
            RX_LUT[idx]
        }
    }
}

/// Convert a 240-byte peak-hold row into 240 RGB565 pixels for `St7789::blit`.
///
/// Pure colour mapping: `0` is black, `1..=252` is RX, `253..=255` is TX. Window edges are drawn
/// separately with [`draw_window_edges`].
pub fn colorize_row(hold: &[u8; WF_COLS], out: &mut [u16; WF_COLS]) {
    let mut i = 0;
    while i < WF_COLS {
        out[i] = color_of(hold[i]);
        i += 1;
    }
}

/// Draw the two vertical decode-window edges (`lo`, `hi`) in red over a colorized row.
///
/// A TX marker at either column is kept as-is; an all-black row still gets both edges.
pub fn draw_window_edges(hold: &[u8; WF_COLS], out: &mut [u16; WF_COLS], lo: u16, hi: u16) {
    for col in [lo, hi] {
        let i = usize::from(col);
        if i < WF_COLS && hold[i] < MARK_LOW {
            out[i] = COLOR_EDGE;
        }
    }
}

/// Draw the two pending decode-window edges in blue over a colorized row, keeping TX markers.
pub fn draw_pending_edges(hold: &[u8; WF_COLS], out: &mut [u16; WF_COLS], lo: u16, hi: u16) {
    for col in [lo, hi] {
        let i = usize::from(col);
        if i < WF_COLS && hold[i] < MARK_LOW {
            out[i] = COLOR_PENDING;
        }
    }
}

/// Build one full-height overlay column from the saved raw rows: TX rows keep their TX colour,
/// every other row gets `color`.
pub fn overlay_column(shadow: &[u8; WF_ROWS], out: &mut [u16; WF_ROWS], color: u16) {
    let mut row = 0;
    while row < WF_ROWS {
        out[row] = if shadow[row] >= MARK_LOW {
            color_of(shadow[row])
        } else {
            color
        };
        row += 1;
    }
}

/// Build one full-height column from the saved raw rows, restoring the real waterfall colours.
pub fn restore_column(shadow: &[u8; WF_ROWS], out: &mut [u16; WF_ROWS]) {
    let mut row = 0;
    while row < WF_ROWS {
        out[row] = color_of(shadow[row]);
        row += 1;
    }
}

/// Pixel order for a 1×32 `blit` at `y = 48..79`: `order[j]` is the screen row (0 = top) that
/// belongs at buffer index `j`. `off` is `vsp - VSCR_TFA` (0..32).
#[must_use]
pub fn column_order(off: u8) -> [u8; WF_ROWS] {
    let off = usize::from(off & (WF_ROWS as u8 - 1));
    let mut order = [0u8; WF_ROWS];
    let mut row = 0;
    while row < WF_ROWS {
        let k = (WF_ROWS - 1 - row) & (WF_ROWS - 1);
        let g = (off + k) & (WF_ROWS - 1);
        order[WF_ROWS - 1 - g] = row as u8;
        row += 1;
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_hold() -> [AtomicU8; WF_COLS] {
        [const { AtomicU8::new(0) }; WF_COLS]
    }

    fn snap(hold: &[AtomicU8; WF_COLS]) -> [u8; WF_COLS] {
        let mut out = [0u8; WF_COLS];
        for i in 0..WF_COLS {
            out[i] = hold[i].load(Relaxed);
        }
        out
    }

    fn peak_col(hold: &[AtomicU8; WF_COLS]) -> usize {
        let mut best = 0;
        let mut at = 0;
        for (c, slot) in hold.iter().enumerate() {
            let v = slot.load(Relaxed);
            if v > best {
                best = v;
                at = c;
            }
        }
        at
    }

    #[test]
    fn esftx_levels_land_on_their_audio_column() {
        let hold = empty_hold();
        // 1500 Hz is column 120. A second bin in the same column must keep the stronger level.
        fold_levels(&hold, 1_500.0, 6.25, &[10, 4]);
        let s = snap(&hold);
        assert_eq!(s[120], 23);
        assert_eq!(s[121], 0);
    }

    #[test]
    fn zero_drift_fold_matches_ground_fold_byte_for_byte() {
        fn check(first_hz: f32, step_hz: f32, levels: &[i8]) {
            let old = empty_hold();
            fold_levels(&old, first_hz, step_hz, levels);
            let old = snap(&old);
            for center_ms in [0, 1_875, 7_488, 15_000] {
                let new = empty_hold();
                fold_levels_drift(&new, first_hz, step_hz, levels, 0.0, center_ms);
                assert_eq!(
                    snap(&new),
                    old,
                    "first {first_hz} step {step_hz} center {center_ms}"
                );
            }
        }

        for &(first_hz, step_hz, levels) in &[
            (1_500.0, 6.25, &[10i8, 4][..]),
            (-50.0, 12.5, &[-128i8, -12, 0, 64, 127][..]),
            (0.0, 6.25, &[-12i8, 0, 64, -12, 64][..]),
            (2_990.0, 12.5, &[-128i8, 127, 0, 64][..]),
            (5_000.0, 6.25, &[64i8, -12][..]),
        ] {
            check(first_hz, step_hz, levels);
        }
        let ft8: [i8; 432] = core::array::from_fn(|i| ((i * 37) % 77) as i8 - 12);
        let ft4: [i8; 288] = core::array::from_fn(|i| ((i * 53) % 77) as i8 - 12);
        check(200.0, 6.25, &ft8);
        check(125.0, 1_000.0 / 48.0 * 0.5, &ft4);
    }

    #[test]
    fn ft4_slot_trajectory_is_straightened_in_the_display_fold() {
        const STEP_HZ: f32 = 1_000.0 / 48.0 * 0.5;
        const FIRST_HZ: f32 = 12.0 * STEP_HZ;
        for &(drift, target_col) in &[(20.0f32, 80usize), (-56.0f32, 120usize)] {
            let base_hz = target_col as f32 * (WF_COL_MHZ as f32 / 1000.0) + 6.25;
            let unshifted = empty_hold();
            let shifted = empty_hold();
            let mut first_peak = usize::MAX;
            let mut saw_other_peak = false;
            let mut shifted_stable = true;
            for hop in 0..=624 {
                let center_ms: i64 = hop * 12;
                let raw_hz = base_hz + drift * (center_ms as f32 / 1000.0);
                let bin = ((raw_hz - FIRST_HZ) / STEP_HZ).round() as usize;
                assert!(bin < 288, "drift {drift}: bin {bin} outside the FT4 row");
                let mut levels = [-12i8; 288];
                levels[bin] = 64;

                let plain = empty_hold();
                fold_levels(&plain, FIRST_HZ, STEP_HZ, &levels);
                let peak = peak_col(&plain);
                if first_peak == usize::MAX {
                    first_peak = peak;
                } else if peak != first_peak {
                    saw_other_peak = true;
                }
                fold_levels(&unshifted, FIRST_HZ, STEP_HZ, &levels);

                let fixed = empty_hold();
                fold_levels_drift(&fixed, FIRST_HZ, STEP_HZ, &levels, drift, center_ms);
                shifted_stable &= peak_col(&fixed) == target_col;
                fold_levels_drift(&shifted, FIRST_HZ, STEP_HZ, &levels, drift, center_ms);
            }
            assert!(saw_other_peak, "drift {drift}: raw peak stayed in one column");
            assert!(
                shifted_stable,
                "drift {drift}: compensated hop peak left column {target_col}"
            );

            let unshifted = snap(&unshifted);
            let shifted = snap(&shifted);
            let mut unshifted_signal_cols = 0;
            for c in 0..WF_COLS {
                if unshifted[c] > 50 {
                    unshifted_signal_cols += 1;
                }
                if c == target_col {
                    assert_eq!(shifted[c], 77, "drift {drift}: target column {c}");
                } else {
                    assert!(
                        shifted[c] <= 1,
                        "drift {drift}: column {c} holds {}",
                        shifted[c]
                    );
                }
            }
            assert!(
                unshifted_signal_cols > 1,
                "drift {drift}: raw slot spread over {unshifted_signal_cols} signal columns"
            );
        }
    }

    #[test]
    fn stream_bins_fill_the_axis_and_take_max() {
        let hold = empty_hold();
        let mut bins = [24u8; 400];
        bins[0] = 34; // col 0: above = 10
        bins[1] = 44; // col 0: above = 20 -> max wins
        bins[398] = 54; // col 199: above = 30
        bins[399] = 40; // col 199: above = 16
        fold_rx(&hold, &bins, 24, 0, 6_250);
        let s = snap(&hold);
        assert_eq!(s[0], 20);
        assert_eq!(s[199], 30);
        for c in 0..200 {
            assert!(s[c] >= 1, "in-band col {c} should be >= 1");
        }
        for c in 200..WF_COLS {
            assert_eq!(s[c], 0, "col {c} above 2500 Hz must stay black");
        }
    }

    #[test]
    fn wide_1500_lights_only_cols_88_to_151() {
        let hold = empty_hold();
        let bins = [30u8; 128];
        fold_rx(&hold, &bins, 10, 1_100_000, 6_250);
        let s = snap(&hold);
        for c in 0..WF_COLS {
            if (88..=151).contains(&c) {
                assert_eq!(s[c], 20, "col {c}");
            } else {
                assert_eq!(s[c], 0, "col {c} outside Wide 1500 must be 0");
            }
        }
    }

    #[test]
    fn zoom_1500_lights_only_cols_104_to_135() {
        let hold = empty_hold();
        let bins = [25u8; 128];
        fold_rx(&hold, &bins, 10, 1_300_000, 3_125);
        let s = snap(&hold);
        for c in 0..WF_COLS {
            if (104..=135).contains(&c) {
                assert_eq!(s[c], 15, "col {c}");
            } else {
                assert_eq!(s[c], 0, "col {c} outside Zoom 1500 must be 0");
            }
        }
    }

    #[test]
    fn retuning_center_shifts_band_without_erasing_prior_cols() {
        let hold = empty_hold();
        let bins = [20u8; 128];
        // Center 800 Hz Wide: 400..1194 Hz -> cols 32..=95
        fold_rx(&hold, &bins, 5, 400_000, 6_250);
        // Center 2100 Hz Wide: 1700..2494 Hz -> cols 136..=199
        fold_rx(&hold, &bins, 5, 1_700_000, 6_250);
        let s = snap(&hold);
        for c in 32..=95 {
            assert_eq!(s[c], 15, "first window col {c} preserved");
        }
        for c in 96..=135 {
            assert_eq!(s[c], 0, "gap col {c} stays 0");
        }
        for c in 136..=199 {
            assert_eq!(s[c], 15, "second window col {c} lit");
        }
    }

    #[test]
    fn tx_marks_four_cols_preserves_rx_and_blocks_rx_overwrite() {
        let hold = empty_hold();
        let bins = [50u8; 400];
        fold_rx(&hold, &bins, 24, 0, 6_250);
        stamp_tx(&hold, 1_500, 0); // Low -> 253 at cols 120..=123
        let s = snap(&hold);
        assert_eq!(s[119], 26);
        assert_eq!(&s[120..=123], &[MARK_LOW; 4]);
        assert_eq!(s[124], 26);

        // Subsequent louder RX hop must NOT overwrite TX marks, while updating neighbours.
        let louder = [120u8; 400];
        fold_rx(&hold, &louder, 24, 0, 6_250);
        let s2 = snap(&hold);
        assert_eq!(s2[119], 96);
        assert_eq!(&s2[120..=123], &[MARK_LOW; 4]);
        assert_eq!(s2[124], 96);

        // Mid and High markers map to their distinct codes and colours.
        let mut out = [0u8; WF_COLS];
        take_row(&hold, &mut out);
        assert_eq!(snap(&hold), [0u8; WF_COLS], "take_row zeroes hold");
        stamp_tx(&hold, 1_500, 1);
        assert_eq!(&snap(&hold)[120..=123], &[MARK_MID; 4]);
        clear_hold(&hold);
        stamp_tx(&hold, 1_500, 2);
        assert_eq!(&snap(&hold)[120..=123], &[MARK_HIGH; 4]);
        assert_eq!(color_of(0), 0x0000);
        assert_eq!(color_of(MARK_LOW), COLOR_TX_LOW);
        assert_eq!(color_of(MARK_MID), COLOR_TX_MID);
        assert_eq!(color_of(MARK_HIGH), COLOR_TX_HIGH);
    }

    #[test]
    fn coarse_bins_fill_four_columns_and_skip_the_window() {
        let hold = empty_hold();
        let bins = [30u8; 60];
        fold_rx_span(&hold, &bins, 10, 0, 50_000, Some((80, 112)));
        let s = snap(&hold);
        for c in 0..80 {
            assert_eq!(s[c], 20, "coarse col {c}");
        }
        for c in 80..=112 {
            assert_eq!(s[c], 0, "skipped window col {c}");
        }
        for c in 113..WF_COLS {
            assert_eq!(s[c], 20, "coarse col {c}");
        }
    }

    #[test]
    fn window_edges_mark_wide_and_zoom_ranges() {
        assert_eq!(window_cols(true, 1_200), (64, 128));
        assert_eq!(window_cols(false, 1_200), (80, 112));

        let mut hold = [0u8; WF_COLS];
        let mut px = [0u16; WF_COLS];
        colorize_row(&hold, &mut px);
        draw_window_edges(&hold, &mut px, 80, 112);
        assert_eq!((px[80], px[112]), (COLOR_EDGE, COLOR_EDGE));
        assert_eq!(px[79], 0);
        assert_eq!(px[113], 0);

        // A TX marker at an edge keeps its TX colour.
        hold[80] = MARK_HIGH;
        colorize_row(&hold, &mut px);
        draw_window_edges(&hold, &mut px, 80, 112);
        assert_eq!(px[80], COLOR_TX_HIGH);
    }

    #[test]
    fn black_columns_stay_black_without_window_edges() {
        let mut hold = [0u8; WF_COLS];
        for c in 88..=151 {
            hold[c] = 20;
        }
        let mut px = [0u16; WF_COLS];
        colorize_row(&hold, &mut px);
        assert_eq!(px[87], 0);
        assert_eq!(px[152], 0);
        assert_ne!(px[88], COLOR_TX_HIGH);
        assert_ne!(px[151], COLOR_TX_HIGH);

        let full = [1u8; WF_COLS];
        colorize_row(&full, &mut px);
        assert!(px.iter().all(|&c| c != COLOR_TX_HIGH));
    }

    #[test]
    fn row_index_splits_15s_slot_into_eight_equal_rows() {
        assert_eq!(row_index(0, 0), 0);
        assert_eq!(row_index(1, 874), 0);
        assert_eq!(row_index(1, 875), 1);
        assert_eq!(row_index(7, 500), 4);
        assert_eq!(row_index(13, 124), 6);
        assert_eq!(row_index(13, 125), 7);
        assert_eq!(row_index(14, 999), 7);
        assert_eq!(row_index(15, 0), 0);
    }

    #[test]
    fn scroll_step_places_newest_at_bottom_and_shifts_older_up() {
        assert_eq!(VSCR_TFA + WF_ROWS as u16 + VSCR_BFA, PANEL_H);
        assert_eq!(scroll_step(0), (79, 240));
        assert_eq!(scroll_step(1), (48, 271));
        assert_eq!(scroll_step(2), (49, 270));
        assert_eq!(scroll_step(31), (78, 241));
        assert_eq!(scroll_step(32), (79, 240));

        // Simulate ST7789 physical GRAM readout under MADCTL 0xC0 (MY=1, ML=0):
        // logical y = 79 is physical scan line 240 (k = 0); logical y = 48 is physical 271 (k = 31).
        let mut gram = [0u16; WF_ROWS];
        let mut vsp = VSCR_TFA;
        for row_id in 1u16..=40 {
            let (write_y, next_vsp) = scroll_step((row_id - 1) as u8);
            assert!((48..=79).contains(&write_y));
            assert!((240..=271).contains(&next_vsp));
            let phys = (PANEL_H - 1) - write_y;
            gram[(phys - VSCR_TFA) as usize] = row_id;
            vsp = next_vsp;
        }
        // Bottom visible row (k=0, y=79) must be row 40; top visible row (k=31, y=48) must be row 9.
        let off = (vsp - VSCR_TFA) as usize;
        for k in 0..WF_ROWS {
            let shown = gram[(off + k) % WF_ROWS];
            assert_eq!(shown, 40 - k as u16, "k={k} (y={})", 79 - k);
        }
    }

    #[test]
    fn column_order_matches_the_scroll_test() {
        // Same mapping as scroll_step_places_newest_at_bottom_and_shifts_older_up: for each vsp offset,
        // order[j] is the screen row at blit index j; screen row 0 = top, row 31 = bottom.
        for off in 0u8..32 {
            let order = column_order(off);
            let mut seen = [false; WF_ROWS];
            for &row in &order {
                assert!(!seen[row as usize], "row {row} appears twice");
                seen[row as usize] = true;
            }
            assert!(seen.iter().all(|&s| s), "off {off} misses a row");
            for (j, &s) in order.iter().enumerate() {
                let g = (WF_ROWS - 1 - j) & (WF_ROWS - 1);
                let want = (usize::from(off) + WF_ROWS - 1 - usize::from(s)) & (WF_ROWS - 1);
                assert_eq!(g, want, "off {off}, blit index {j}, screen row {s}");
            }
        }
        // off 0: bottom row 31 sits at blit y=79 (index 31); top row 0 at index 0.
        let order = column_order(0);
        assert_eq!(order[31], 31);
        assert_eq!(order[0], 0);
    }

    #[test]
    fn edge_columns_cover_every_window_edge() {
        for center in [400, 800, 1_200, 1_600, 2_000, 2_400] {
            let (lo, hi) = window_cols(true, center);
            assert!(edge_index(lo).is_some(), "Wide {center} lo {lo}");
            assert!(edge_index(hi).is_some(), "Wide {center} hi {hi}");
        }
        for center in [
            200, 400, 600, 800, 1_000, 1_200, 1_400, 1_600, 1_800, 2_000, 2_200, 2_400,
        ] {
            let (lo, hi) = window_cols(false, center);
            assert!(edge_index(lo).is_some(), "Zoom {center} lo {lo}");
            assert!(edge_index(hi).is_some(), "Zoom {center} hi {hi}");
        }
    }

    #[test]
    fn overlay_and_restore_keep_tx_rows() {
        let mut shadow = [0u8; WF_ROWS];
        shadow[0] = 20;
        shadow[5] = MARK_HIGH;
        let mut px = [0u16; WF_ROWS];
        overlay_column(&shadow, &mut px, COLOR_PENDING);
        assert_eq!(px[0], COLOR_PENDING);
        assert_eq!(px[5], COLOR_TX_HIGH);
        restore_column(&shadow, &mut px);
        assert_eq!(px[0], color_of(20));
        assert_eq!(px[5], COLOR_TX_HIGH);

        let mut hold = [0u8; WF_COLS];
        hold[80] = MARK_MID;
        let mut row = [0u16; WF_COLS];
        colorize_row(&hold, &mut row);
        draw_pending_edges(&hold, &mut row, 80, 112);
        assert_eq!(row[80], COLOR_TX_MID);
        assert_eq!(row[112], COLOR_PENDING);
    }
}
