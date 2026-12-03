//! FT8 monitor and minimal TX PoC (MENU 0 3 9). The dial is a fixed table of standard FT8 frequencies,
//! kept in RAM with the screen. Decoded and transmitted lines live in [`Ft8Live`] beside the ACARS list
//! (the store's `extra`), never in the App and never in flash.

use core::cell::RefCell;
use ferrite_core::freq::Freq10;
use ferrite_core::msg::{Ft8DspCfg, LiveAll, ModeLive};
use uft8::{decode_message, CallHashTable};

use crate::data::Data;
use crate::screens::activity::Mode;
use crate::screens::ft8::Ft8;
use crate::screens::Screen;
use crate::App;

/// Rows kept, oldest first (the screen shows 13 at once). The newest title is rewritten until a line lands under it.
pub const KEEP: usize = 16;
/// Characters kept per FT8 line (`<11-char> <11-char> R-15` is 28).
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

const KIND_HEARD: u8 = 0;
const KIND_TITLE: u8 = 1;
const KIND_TX: u8 = 2;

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

/// One list row: a slot title (`hh:mm:ss 20m RX` / `TX`), a decoded line, or a transmitted line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Title([u8; TEXT_CAP], u8),
    Heard(Heard),
    Tx { hz: u16, text: [u8; TEXT_CAP], len: u8 },
}

/// One decoded line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    pub snr: i8,
    /// WSJT-X DT in tenths of a second. `0` is the nominal start, 0.5 s after the UTC slot.
    pub dt: i8,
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
    /// [`Heard::dt`].
    dt: i8,
    len: u8,
    hz: u16,
    kind: u8,
    text: [u8; TEXT_CAP],
}

impl Msg {
    const EMPTY: Self = Self { snr: 0, dt: 0, len: 0, hz: 0, kind: KIND_HEARD, text: [0; TEXT_CAP] };

    fn heard(self) -> Heard {
        Heard { snr: self.snr, dt: self.dt, hz: self.hz, text: self.text, len: self.len }
    }
}

struct Inner {
    hash: CallHashTable<HASH_CAP>,
    msg: [Msg; KEEP],
    /// FNV-1a tags of `msg`. The last `this_slot` rows are the current dedup window.
    tag: [u32; KEEP],
    ver: u32,
    n: u8,
    this_slot: u8,
}

/// Decodes and TX entries since power-on, and the callsign hash the unpacker fills as it goes. RAM only (< 1 KB).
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

    pub fn at(&self, i: u16) -> Option<Item> {
        let s = self.0.borrow();
        if i >= s.n as u16 {
            return None;
        }
        let m = s.msg[i as usize];
        Some(match m.kind {
            KIND_TITLE => Item::Title(m.text, m.len),
            KIND_TX => Item::Tx { hz: m.hz, text: m.text, len: m.len },
            _ => Item::Heard(m.heard()),
        })
    }

    fn ends_with_title(&self) -> bool {
        let s = self.0.borrow();
        s.n > 0 && s.msg[s.n as usize - 1].kind == KIND_TITLE
    }

    /// `hh:mm:ss`, the band, and `RX` or `TX`. The last row is already a title: rewrite it. Otherwise add one.
    fn put_title(&self, sec: u32, band: u8, tx: bool) {
        let mut text = [0u8; TEXT_CAP];
        let len = format_title(sec, band, tx, &mut text);
        let mut s = self.0.borrow_mut();
        if s.n > 0 && s.msg[s.n as usize - 1].kind == KIND_TITLE {
            let i = s.n as usize - 1;
            s.msg[i].text = text;
            s.msg[i].len = len;
            s.ver = s.ver.wrapping_add(1);
            return;
        }
        append(&mut s, Msg { snr: 0, dt: 0, len, hz: 0, kind: KIND_TITLE, text }, 0, false);
    }

    fn put_tx(&self, hz: u16, line: &[u8]) {
        let mut text = [0u8; TEXT_CAP];
        let n = line.len().min(TEXT_CAP);
        text[..n].copy_from_slice(&line[..n]);
        let mut s = self.0.borrow_mut();
        append(&mut s, Msg { snr: 0, dt: 0, len: n as u8, hz, kind: KIND_TX, text }, 0, false);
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
    /// `start_hop` is symbol 0 in 80 ms hops from the capture. `origin_ms` is how far that capture's hop 0
    /// sits into the UTC slot.
    pub fn push(&self, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8, start_hop: i16, origin_ms: u16) {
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
        push_line(&mut s, payload_tag(payload), freq_hz_tenths / 10, snr_db, dt_tenths(i32::from(start_hop), i32::from(origin_ms)), bytes, len);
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

fn push_line(s: &mut Inner, tag: u32, hz: u16, snr: i8, dt: i8, text: [u8; TEXT_CAP], len: u8) {
    let n = s.n as usize;
    let start = n - s.this_slot as usize;
    if let Some(at) = (start..n).find(|&i| s.msg[i].kind == KIND_HEARD && s.tag[i] == tag) {
        if snr > s.msg[at].snr {
            s.msg[at].snr = snr;
            s.msg[at].dt = dt;
            s.ver = s.ver.wrapping_add(1);
        }
        return;
    }
    append(s, Msg { snr, dt, len, hz, kind: KIND_HEARD, text }, tag, true);
}

/// WSJT-X DT in tenths of a second. `0` is 0.5 s after the UTC slot. `start_hop` is symbol 0 in 80 ms hops
/// from the capture, and `origin_ms` is where that capture's hop 0 sits in the slot. Rounded to the nearest tenth.
pub fn dt_tenths(start_hop: i32, origin_ms: i32) -> i8 {
    let ms = origin_ms + start_hop.saturating_mul(80) - 500;
    let tenths = if ms >= 0 { (ms + 50) / 100 } else { -((50 - ms) / 100) };
    tenths.clamp(-99, 99) as i8
}

/// `+0.5`, `-1.2`, `+0.0`. Four bytes, sign and one decimal place.
pub fn dt_text(tenths: i8, out: &mut [u8; 4]) {
    let t = tenths.clamp(-99, 99);
    let a = t.unsigned_abs();
    out[0] = if t < 0 { b'-' } else { b'+' };
    out[1] = b'0' + a / 10;
    out[2] = b'.';
    out[3] = b'0' + a % 10;
}

/// Add `row` at the bottom. A full list drops the oldest row first.
fn append(s: &mut Inner, row: Msg, tag: u32, in_window: bool) {
    if s.n as usize == KEEP {
        for i in 1..KEEP {
            s.msg[i - 1] = s.msg[i];
            s.tag[i - 1] = s.tag[i];
        }
        if s.this_slot == s.n {
            s.this_slot -= 1;
        }
        s.n -= 1;
    }
    let i = s.n as usize;
    s.msg[i] = row;
    s.tag[i] = tag;
    s.n += 1;
    if in_window {
        s.this_slot = (s.this_slot + 1).min(s.n);
    }
    s.ver = s.ver.wrapping_add(1);
}

/// `hh:mm:ss 20m RX` (or `TX`) at UTC `sec`.
fn format_title(sec: u32, band_i: u8, tx: bool, text: &mut [u8; TEXT_CAP]) -> u8 {
    let tod = sec % 86_400;
    let mut n = 0;
    put2(text, &mut n, tod / 3_600);
    text[n] = b':';
    n += 1;
    put2(text, &mut n, (tod % 3_600) / 60);
    text[n] = b':';
    n += 1;
    put2(text, &mut n, tod % 60);
    text[n] = b' ';
    n += 1;
    let name = band(band_i).1.as_bytes();
    text[n..n + name.len()].copy_from_slice(name);
    n += name.len();
    text[n] = b' ';
    n += 1;
    text[n] = if tx { b'T' } else { b'R' };
    text[n + 1] = b'X';
    (n + 2) as u8
}

fn put2(text: &mut [u8], n: &mut usize, v: u32) {
    text[*n] = b'0' + (v / 10) as u8;
    text[*n + 1] = b'0' + (v % 10) as u8;
    *n += 2;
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
/// Once a transmission reaches `13.14 s` (or the slot boundary), `s.tx` clears so receive capture resumes.
pub fn slot_tick(app: &mut App, data: &dyn Data) {
    let Some(mut s) = view(app) else { return };
    let (sec, ms) = utc_clock(app, data);
    let slot = sec / 15;
    let started = !s.primed;
    let boundary = s.primed && s.slot != slot;
    if boundary {
        s.tx = false;
        s.seq = s.seq.wrapping_add(1);
        if let Some(live) = data.ft8() {
            live.new_slot();
        }
    } else if s.tx && app.sat_now().is_some() {
        let into_ms = (sec % 15) * 1000 + u32::from(ms);
        if into_ms >= u32::from(ferrite_core::ft8tx::FT8_END_MS) {
            s.tx = false;
            s.seq = s.seq.wrapping_add(1);
        }
    }
    s.primed = true;
    s.slot = slot;
    write_view(app, s);
    if started || boundary || data.ft8().is_some_and(|live| live.is_empty()) {
        retitle(app, data);
    }
}

/// Write the `RX` title for the band on screen, at this UTC second. Nothing is written without a status-bar clock.
pub(crate) fn retitle(app: &mut App, data: &dyn Data) {
    retitle_as(app, data, false);
}

fn retitle_as(app: &mut App, data: &dyn Data, tx: bool) {
    if app.sat_now().is_none() {
        return;
    }
    let Some(screen) = view(app) else { return };
    let Some(live) = data.ft8() else { return };
    let (sec, _) = utc_clock(app, data);
    let before = live.len();
    let overwrite = live.ends_with_title();
    live.put_title(sec, screen.band, tx);
    if !overwrite {
        follow(app, before, live.len());
    }
}

/// Mark the current slot's title as `TX` and append `TX <hz> <msg>` underneath it.
pub(crate) fn record_tx(app: &mut App, data: &dyn Data, hz: u16, msg: &[u8]) {
    retitle_as(app, data, true);
    let Some(live) = data.ft8() else { return };
    let before = live.len();
    live.put_tx(hz, msg);
    follow(app, before, live.len());
}

/// The highlight stays on its row. One that is already on the last row follows a row added below it.
fn follow(app: &mut App, before: u16, after: u16) {
    let Some(mut s) = view(app) else { return };
    let dropped = before == KEEP as u16 && after == before;
    let at_tail = before == 0 || s.cur.sel.saturating_add(1) >= before;
    if dropped {
        s.cur.sel = s.cur.sel.saturating_sub(1);
        s.cur.top = s.cur.top.saturating_sub(1);
    }
    if at_tail && after > 0 {
        s.cur.sel = after - 1;
    } else if s.cur.sel >= after {
        s.cur.sel = after.saturating_sub(1);
    }
    const PAGE: u16 = 13;
    if after == 0 {
        s.cur.sel = 0;
        s.cur.top = 0;
    } else if s.cur.sel < s.cur.top {
        s.cur.top = s.cur.sel;
    } else if s.cur.top + PAGE <= s.cur.sel {
        s.cur.top = s.cur.sel + 1 - PAGE;
    }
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
    /// What the DSP task should install. `None` once the screen has left or while transmitting: the claim is released.
    pub fn ft8_dsp_cfg(&self, live: &LiveAll, store: &impl crate::chan::ChannelStore) -> Option<Ft8DspCfg> {
        dsp_cfg(self, live, store.data())
    }

    /// A payload the decoder just finished. Unpacked into the RAM list, under the current title.
    pub fn ft8_heard(&mut self, store: &impl crate::chan::ChannelStore, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8, start_hop: i16, origin_ms: u16) {
        heard(self, store.data(), payload, freq_hz_tenths, snr_db, start_hop, origin_ms)
    }
}

fn dsp_cfg(app: &App, live: &LiveAll, data: &dyn Data) -> Option<Ft8DspCfg> {
    let _ = (live.mode, data.ft8().map(|l| l.version()));
    if app.radio.mode != Mode::Ft8 {
        return None;
    }
    let s = view(app)?;
    if s.tx {
        return None;
    }
    let (freq, _) = band(s.band);
    Some(Ft8DspCfg { mode: s.mode, band: s.band, center_hz: center_hz(s.win), invert: invert(s.lsb, freq), seq: s.seq })
}

fn heard(app: &mut App, data: &dyn Data, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8, start_hop: i16, origin_ms: u16) {
    // The decoder keeps running on the boot clock. Nothing is listed until the status bar has a time.
    if app.sat_now().is_none() {
        return;
    }
    if view(app).is_some_and(|s| s.tx) {
        return;
    }
    let Some(live) = data.ft8() else { return };
    if live.is_empty() {
        retitle(app, data);
    }
    let before = live.len();
    live.push(payload, freq_hz_tenths, snr_db, start_hop, origin_ms);
    if live.len() != before {
        follow(app, before, live.len());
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
        ModeLive::Ft8 { rssi, tx: false, .. } => Some(rssi),
        _ => None,
    }
}

/// True while the Radio task reports an armed or active FT8 transmission.
pub fn tx_live(live: &LiveAll) -> bool {
    matches!(live.mode, ModeLive::Ft8 { tx: true, .. })
}
