//! FT8 pure receive (MENU 0 3 9). The dial is a fixed table of standard FT8 frequencies, kept in RAM
//! with the screen. Decoded text lives in [`Ft8Live`] beside the ACARS list (the store's `extra`), never
//! in the App and never in flash.

use core::cell::RefCell;
use ferrite_core::freq::Freq10;
use ferrite_core::msg::{Ft8DspCfg, LiveAll, ModeLive};
use uft8::{decode_message, CallHashTable};

use crate::data::Data;
use crate::screens::activity::Mode;
use crate::screens::ft8::Ft8;
use crate::screens::Screen;
use crate::App;

/// Messages kept, newest first (the screen shows 13 rows at once).
pub const KEEP: usize = 16;
/// Characters kept per decoded FT8 line (`<11-char> <11-char> R-15` is 28).
pub const TEXT_CAP: usize = 28;
/// Callsigns remembered in the 22-bit hash ring (`CallHashTable<16>` is 242 B).
const HASH_CAP: usize = 16;
/// Audio windows `*` steps through in Wide and Zoom (Hz). The middle one is the default.
pub const WINDOWS: [u16; 3] = [800, 1_500, 2_100];
pub const WINDOW_DEFAULT: u8 = 1;

/// Standard FT8 dial frequencies (10 Hz units) and the band each one is known by. ◀▶ walks this table.
/// Nothing here reads or writes slot A.
pub const BANDS: [(Freq10, &str); 10] = [
    (707_400, "40m"),
    (1_013_600, "30m"),
    (1_407_400, "20m"),
    (1_810_000, "17m"),
    (2_107_400, "15m"),
    (2_491_500, "12m"),
    (2_807_400, "10m"),
    (5_031_300, "6m"),
    (14_417_400, "2m"),
    (43_217_400, "70cm"),
];
/// 20 m, 14.074 MHz.
pub const BAND_DEFAULT: u8 = 2;
/// BK4829 Zero-IF starts here (10 Hz units). Below it the SI4732 sideband is already upright.
const ZIF_HZ: Freq10 = 2_400_000;

/// Band `i` of [`BANDS`], wrapping.
pub fn band(i: u8) -> (Freq10, &'static str) {
    BANDS[i as usize % BANDS.len()]
}

/// Waterfall centre for window index `win` ([`WINDOWS`]).
pub fn center_hz(win: u8) -> u16 {
    WINDOWS[win as usize % WINDOWS.len()]
}

/// `true` when lower sideband on a Zero-IF receiver must flip FT8 tones (`7 - t`).
pub fn invert(lsb: bool, freq: Freq10) -> bool {
    lsb && freq >= ZIF_HZ
}

/// One decoded line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    pub snr: i8,
    /// Audio frequency in hertz (the decoder reports tenths).
    pub hz: u16,
    pub text: [u8; TEXT_CAP],
    pub len: u8,
}

impl Heard {
    pub fn text(&self) -> &[u8] {
        &self.text[..self.len as usize]
    }

    /// A CQ, including `CQ DX` and the other directed calls.
    pub fn is_cq(&self) -> bool {
        self.text().starts_with(b"CQ")
    }
}

#[derive(Clone, Copy)]
struct Msg {
    snr: i8,
    len: u8,
    hz: u16,
    text: [u8; TEXT_CAP],
}

impl Msg {
    const EMPTY: Self = Self { snr: 0, len: 0, hz: 0, text: [0; TEXT_CAP] };

    fn heard(self) -> Heard {
        Heard { snr: self.snr, hz: self.hz, text: self.text, len: self.len }
    }
}

struct Inner {
    hash: CallHashTable<HASH_CAP>,
    msg: [Msg; KEEP],
    /// FNV-1a tags of `msg[0..n]`; `msg[0..this_slot]` were heard in the current 15 s slot.
    tag: [u32; KEEP],
    ver: u32,
    n: u8,
    this_slot: u8,
}

/// Decodes since power-on, and the callsign hash the unpacker fills as it goes. RAM only (< 1 KB).
pub struct Ft8Live(RefCell<Inner>);

const _: () = assert!(core::mem::size_of::<Ft8Live>() <= 1024);

impl Default for Ft8Live {
    fn default() -> Self {
        Self::new()
    }
}

impl Ft8Live {
    pub const fn new() -> Self {
        Self(RefCell::new(Inner {
            hash: CallHashTable::new(),
            msg: [Msg::EMPTY; KEEP],
            tag: [0; KEEP],
            ver: 0,
            n: 0,
            this_slot: 0,
        }))
    }

    pub fn len(&self) -> u16 {
        self.0.borrow().n as u16
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> u32 {
        self.0.borrow().ver
    }

    pub fn get(&self, i: u16) -> Option<Heard> {
        let s = self.0.borrow();
        (i < s.n as u16).then(|| s.msg[i as usize].heard())
    }

    /// Drop the list. The callsign hash stays, so a later hashed call can still be resolved.
    pub fn clear(&self) {
        let mut s = self.0.borrow_mut();
        s.msg = [Msg::EMPTY; KEEP];
        s.tag = [0; KEEP];
        s.n = 0;
        s.this_slot = 0;
        s.ver = s.ver.wrapping_add(1);
    }

    /// A new 15 s slot: the same payload may be listed again. The lines already shown stay.
    pub fn new_slot(&self) {
        self.0.borrow_mut().this_slot = 0;
    }

    /// Unpack `payload` and keep the line, unless this slot already has that payload.
    pub fn push(&self, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8) {
        let mut s = self.0.borrow_mut();
        let (bytes, len) = match decode_message(payload, &mut s.hash) {
            Ok(t) if !t.is_empty() => {
                let mut bytes = [0u8; TEXT_CAP];
                let n = t.len().min(TEXT_CAP);
                bytes[..n].copy_from_slice(&t.as_bytes()[..n]);
                (bytes, n as u8)
            }
            _ => return,
        };
        push_line(&mut s, payload_tag(payload), freq_hz_tenths / 10, snr_db, bytes, len);
    }
}

fn payload_tag(payload: &[u8; 10]) -> u32 {
    let mut h = 0x811c_9dc5u32;
    for &b in payload {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn push_line(s: &mut Inner, tag: u32, hz: u16, snr: i8, text: [u8; TEXT_CAP], len: u8) {
    if let Some(at) = (0..s.this_slot as usize).find(|&i| s.tag[i] == tag) {
        if snr > s.msg[at].snr {
            s.msg[at].snr = snr;
            s.ver = s.ver.wrapping_add(1);
        }
        return;
    }
    let n = s.n as usize;
    let last = n.min(KEEP - 1);
    for i in (1..=last).rev() {
        s.msg[i] = s.msg[i - 1];
        s.tag[i] = s.tag[i - 1];
    }
    s.msg[0] = Msg { snr, len, hz, text };
    s.tag[0] = tag;
    if n < KEEP {
        s.n = (n + 1) as u8;
    }
    s.this_slot = (s.this_slot + 1).min(KEEP as u8);
    s.ver = s.ver.wrapping_add(1);
}

/// UTC now as (unix seconds, milliseconds within that second). The status-bar clock (`sat.utc`: GPS, the
/// serial `CLOCK` command, or set by hand). Without one, the app's own millisecond clock, so the decoder
/// still turns; those lines are dropped until a clock arrives.
pub fn utc_clock(app: &App, _data: &dyn Data) -> (u32, u16) {
    if let Some((sec, at)) = app.sat.utc {
        let elapsed = app.now.wrapping_sub(at);
        return (sec.wrapping_add(elapsed / 1000), (elapsed % 1000) as u16);
    }
    (app.now / 1000, (app.now % 1000) as u16)
}

/// The FT8 screen up now, or the one BACK returns to.
pub fn view(app: &App) -> Option<Ft8> {
    if let Screen::Ft8(s) = app.screen {
        return Some(s);
    }
    app.back.iter().flatten().find_map(|s| match s {
        Screen::Ft8(f) => Some(*f),
        _ => None,
    })
}

fn write_view(app: &mut App, s: Ft8) {
    if let Screen::Ft8(_) = app.screen {
        app.screen = Screen::Ft8(s);
        return;
    }
    for slot in &mut app.back {
        if let Some(Screen::Ft8(_)) = slot {
            *slot = Some(Screen::Ft8(s));
            return;
        }
    }
}

/// A 15 s boundary crossed: bump `seq` so the decoder starts the new slot, and allow the payload again.
pub fn slot_tick(app: &mut App, data: &dyn Data) {
    let Some(mut s) = view(app) else { return };
    let (sec, _) = utc_clock(app, data);
    let slot = sec / 15;
    if s.primed && s.slot != slot {
        s.seq = s.seq.wrapping_add(1);
        if let Some(live) = data.ft8() {
            live.new_slot();
        }
    }
    s.primed = true;
    s.slot = slot;
    write_view(app, s);
}

/// `seq` moves on (mode, band, sideband, clear, or a slot boundary) and this slot's duplicates reset.
pub fn bump_seq(app: &mut App, data: &dyn Data) {
    let Some(mut s) = view(app) else { return };
    s.seq = s.seq.wrapping_add(1);
    write_view(app, s);
    if let Some(live) = data.ft8() {
        live.new_slot();
    }
}

impl App {
    /// What the DSP task should install. `None` once the screen has left: the claim is released.
    pub fn ft8_dsp_cfg(&self, live: &LiveAll, store: &impl crate::chan::ChannelStore) -> Option<Ft8DspCfg> {
        dsp_cfg(self, live, store.data())
    }

    /// A payload the decoder just finished. Unpacked into the RAM list, newest first.
    pub fn ft8_heard(&mut self, store: &impl crate::chan::ChannelStore, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8) {
        heard(self, store.data(), payload, freq_hz_tenths, snr_db)
    }
}

fn dsp_cfg(app: &App, live: &LiveAll, data: &dyn Data) -> Option<Ft8DspCfg> {
    // The snapshot is the firmware task's. The claim follows the screen, not whether the radio has
    // reported `ModeLive::Ft8` yet (it does, a turn later). The list's version is not part of the claim.
    let _ = (live.mode, data.ft8().map(|l| l.version()));
    if app.radio.mode != Mode::Ft8 {
        return None;
    }
    let s = view(app)?;
    let (freq, _) = band(s.band);
    Some(Ft8DspCfg { mode: s.mode, band: s.band, center_hz: center_hz(s.win), invert: invert(s.lsb, freq), seq: s.seq })
}

fn heard(app: &mut App, data: &dyn Data, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8) {
    // The decoder keeps running on the boot clock. Nothing is listed until the status bar has a time.
    if app.sat_now().is_none() {
        return;
    }
    if let Some(live) = data.ft8() {
        live.push(payload, freq_hz_tenths, snr_db);
    }
}

/// Patch load shown in the header, when the SI4732 is still loading SSB.
pub fn patch_pct(live: &LiveAll) -> Option<u8> {
    match live.mode {
        ModeLive::Ft8 { si4732: true, loading, .. } if loading < 100 => Some(loading),
        _ => None,
    }
}

/// RSSI (dBm) once the radio reports FT8 receive.
pub fn rssi(live: &LiveAll) -> Option<i16> {
    match live.mode {
        ModeLive::Ft8 { rssi, .. } => Some(rssi),
        _ => None,
    }
}
