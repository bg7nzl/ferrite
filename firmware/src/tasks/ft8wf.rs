//! Mode-independent FT8 waterfall bridge: a single 240-byte peak-hold row shared between DSP
//! hops, Radio TX keying and the UI task's ST7789 hardware scroll (`VSCRDEF` / `VSCSAD`).
//!
//! History lives exclusively in ST7789 GRAM (32 rows × 240 px); MCU SRAM holds only the active
//! 1.875 s row (`HOLD`, 240 B) and the 4-byte live carrier marker (`TX_MARK`).

use core::sync::atomic::{AtomicU32, AtomicU8, Ordering::Acquire};
#[cfg(feature = "tx")]
use core::sync::atomic::Ordering::Release;
use ferrite_core::uft8::wfdisp::{self, WF_COLS};

const TX_ON: u32 = 1 << 31;

/// Peak-hold columns for the active 1.875 s waterfall row (`0` = black, `1..=252` = RX, `253..=255` = TX).
static HOLD: [AtomicU8; WF_COLS] = [const { AtomicU8::new(0) }; WF_COLS];

/// Live FT8 carrier on air: `TX_ON | ((power.min(2) as u32) << 16) | audio_hz as u32`, or `0` while RX / Armed.
static TX_MARK: AtomicU32 = AtomicU32::new(0);

/// Install the per-hop spectrum hook once at DSP task startup.
pub fn init() {
    ferrite_core::uft8::set_spectrum_hook(Some(on_spectrum));
}

/// DSP interrupt callback (zero-wait flash): fold one FFT hop into `HOLD`, ignored while carrier is on air.
fn on_spectrum(bins: &[u8], floor_sub: u8, start_mhz: i32, step_mhz: u32) {
    if TX_MARK.load(Acquire) & TX_ON != 0 {
        return;
    }
    wfdisp::fold_rx(&HOLD, bins, floor_sub, start_mhz, step_mhz);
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

/// UI-side scroll cursor (kept in `tasks::ui`; zero display-driver imports here to preserve `one_owner_per_chip`).
pub struct UiState {
    active: bool,
    step: u8,
    vsp_off: u8,
    last_slot_row: u16,
}

impl UiState {
    pub const fn new() -> Self {
        Self { active: false, step: 0, vsp_off: 0, last_slot_row: 0 }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn activate(&mut self, sec: u32, ms: u16) {
        self.active = true;
        self.step = 0;
        self.vsp_off = 0;
        self.last_slot_row = slot_row_key(sec, ms);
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
