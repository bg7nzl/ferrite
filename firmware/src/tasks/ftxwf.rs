//! Mode-independent FT8 waterfall bridge: a single 240-byte peak-hold row shared between DSP
//! hops, Radio TX keying and the UI task's ST7789 hardware scroll (`VSCRDEF` / `VSCSAD`).
//!
//! History lives exclusively in ST7789 GRAM (32 rows × 240 px); MCU SRAM holds the active
//! 1.875 s row (`HOLD`, 240 B), the 4-byte live carrier marker (`TX_MARK`), and the sparse
//! 15 × 32 byte shadow for the blue pending window edges.

#[cfg(feature = "tx")]
use core::sync::atomic::Ordering::Release;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering::Acquire};
use ferrite_core::wfdisp::{self, EDGE_COLS, WF_COLS, WF_ROWS};

const TX_ON: u32 = 1 << 31;

/// Peak-hold columns for the active 1.875 s waterfall row (`0` = black, `1..=252` = RX, `253..=255` = TX).
static HOLD: [AtomicU8; WF_COLS] = [const { AtomicU8::new(0) }; WF_COLS];

/// Live FT8 carrier on air: `TX_ON | ((power.min(2) as u32) << 16) | audio_hz as u32`, or `0` while RX / Armed.
static TX_MARK: AtomicU32 = AtomicU32::new(0);

/// Install the per-hop spectrum hook once at DSP task startup.
pub fn init() {
    ferrite_core::wfdisp::set_spectrum_hook(Some(on_spectrum));
}

/// DSP interrupt callback (zero-wait flash): fold one FFT hop into `HOLD`, ignored while carrier is on air.
fn on_spectrum(first_hz: f32, step_hz: f32, levels: &[i8], drift_hz_s: f32, center_ms: i64) {
    if TX_MARK.load(Acquire) & TX_ON != 0 {
        return;
    }
    wfdisp::fold_levels_drift(&HOLD, first_hz, step_hz, levels, drift_hz_s, center_ms);
}

/// DSP interrupt callback: fold one 50 Hz coarse frame. `skip` is the high-resolution decode
/// window that the narrow rows own. During decode that path is stopped, so `skip` is `None`
/// and the coarse frame fills the whole row.
pub fn on_coarse(bins: &[u8; ferrite_core::wfcoarse::COARSE_BINS], skip: Option<(u16, u16)>) {
    if TX_MARK.load(Acquire) & TX_ON != 0 {
        return;
    }
    let skip = skip.map(|(lo, hi)| (usize::from(lo), usize::from(hi)));
    wfdisp::fold_rx_span(&HOLD, bins, 0, 0, ferrite_core::wfcoarse::COARSE_STEP_MHZ, skip);
}

#[inline]
fn restamp_if_tx() {
    let m = TX_MARK.load(Acquire);
    if m & TX_ON != 0 {
        let audio_hz = (m & 0xFFFF) as u16;
        let power = ((m >> 16) & 0x3) as u8;
        wfdisp::stamp_tx(&HOLD, audio_hz, power);
    }
}

/// Carrier just keyed on air (`live.tx.keyed = true`): lock TX marker and stamp the current row.
#[cfg(feature = "tx")]
pub fn tx_keyed(audio_hz: u16, power: u8) {
    let p = power.min(2);
    let packed = TX_ON | (u32::from(p) << 16) | u32::from(audio_hz);
    TX_MARK.store(packed, Release);
    wfdisp::stamp_tx(&HOLD, audio_hz, p);
}

/// Periodic symbol tick while carrier is on air: keep the current row stamped across row flips.
#[cfg(feature = "tx")]
pub fn tx_tick() {
    restamp_if_tx();
}

/// Carrier unkeyed (completed, cancelled, retuned or faulted): resume folding RX hops into `HOLD`.
#[cfg(feature = "tx")]
pub fn tx_unkeyed() {
    TX_MARK.store(0, Release);
}

/// Drain the completed row into `out`, clear `HOLD`, and re-stamp if carrier is still keyed.
pub fn take_row(out: &mut [u8; WF_COLS]) {
    wfdisp::take_row(&HOLD, out);
    restamp_if_tx();
}

/// Discard accumulated samples when entering the FT8 monitor page.
pub fn clear() {
    wfdisp::clear_hold(&HOLD);
    restamp_if_tx();
}

fn slot_row_key(sec: u32, ms: u16) -> u16 {
    let slot = ((sec / 15) as u16) & 0x1FFF;
    (slot << 3) | u16::from(wfdisp::row_index(sec, ms))
}

/// Sparse shadow of every column a Wide/Zoom window edge can occupy: 15 × 32 raw `HOLD` bytes
/// (screen top to bottom), plus the blue-line mask last drawn. Red edges stay per-row stamped.
pub struct EdgeShadow {
    rows: [[u8; WF_ROWS]; EDGE_COLS.len()],
    blue_mask: u16,
}

impl EdgeShadow {
    pub const fn new() -> Self {
        Self {
            rows: [[0; WF_ROWS]; EDGE_COLS.len()],
            blue_mask: 0,
        }
    }

    pub fn clear(&mut self) {
        self.rows = [[0; WF_ROWS]; EDGE_COLS.len()];
        self.blue_mask = 0;
    }

    /// The 32 saved rows for candidate column `i` (screen top to bottom).
    pub fn rows(&self, i: usize) -> &[u8; WF_ROWS] {
        &self.rows[i]
    }

    pub fn blue_mask(&self) -> u16 {
        self.blue_mask
    }

    pub fn set_blue_mask(&mut self, mask: u16) {
        self.blue_mask = mask;
    }

    /// Shift every candidate column up one row and append this row's real values.
    pub fn new_row(&mut self, hold: &[u8; WF_COLS]) {
        let mut i = 0;
        while i < EDGE_COLS.len() {
            let col = EDGE_COLS[i] as usize;
            let rows = &mut self.rows[i];
            let mut j = 1;
            while j < WF_ROWS {
                rows[j - 1] = rows[j];
                j += 1;
            }
            rows[WF_ROWS - 1] = hold[col];
            i += 1;
        }
    }
}

/// UI-side scroll cursor (kept in `tasks::ui`; zero display-driver imports here to preserve `one_owner_per_chip`).
pub struct UiState {
    active: bool,
    step: u8,
    vsp_off: u8,
    last_slot_row: u16,
    /// Sparse raw-pixel shadow for the blue pending window edges.
    pub shadow: EdgeShadow,
}

impl UiState {
    pub const fn new() -> Self {
        Self {
            active: false,
            step: 0,
            vsp_off: 0,
            last_slot_row: 0,
            shadow: EdgeShadow::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn activate(&mut self, sec: u32, ms: u16) {
        self.active = true;
        self.step = 0;
        self.vsp_off = 0;
        self.last_slot_row = slot_row_key(sec, ms);
        self.shadow.clear();
        clear();
    }

    pub fn deactivate(&mut self) {
        self.active = false;
    }

    /// Current ST7789 `VSCSAD` scroll line (`240..=271`).
    pub fn vsp(&self) -> u16 {
        wfdisp::VSCR_TFA + u16::from(self.vsp_off)
    }

    /// Returns `Some((write_y, vsp))` whenever the 1.875 s row index advances.
    pub fn poll_row(&mut self, sec: u32, ms: u16) -> Option<(u16, u16)> {
        let key = slot_row_key(sec, ms);
        if key == self.last_slot_row {
            return None;
        }
        self.last_slot_row = key;
        let (write_y, vsp) = wfdisp::scroll_step(self.step);
        self.step = (self.step + 1) & 31;
        self.vsp_off = (vsp - wfdisp::VSCR_TFA) as u8;
        Some((write_y, vsp))
    }
}
