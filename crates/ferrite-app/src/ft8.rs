//! FT8 monitor, the one-exchange-at-a-time QSO engine, and pure-carrier Vernier TX (MENU 0 3 9).
//!
//! Decoded and transmitted lines, the callsign hash ring, and the [`ferrite_core::qso::Engine`] live in
//! [`Ft8Live`] beside the ACARS list (the store's `extra`), never in `App` and never in flash.
//! Persistent QSO records live in SPI flash (`FT8_QSO`) through [`crate::data::Data`] and [`Op::PutFt8Qso`].

use core::cell::RefCell;
use ferrite_core::freq::{mhz, Freq10};
use ferrite_core::ft8qso::{
    band_id, next_tx_slot, parse_grid4, StrBuf, CALL_CAP, MSG_CAP, TX_DELTA_MAX_HZ, TX_DELTA_MIN_HZ,
};
use ferrite_core::ft8tx::{pack_tones, FT8_END_MS, FT8_MAX_START_MS, FT8_TONES};
use ferrite_core::msg::{Ft8DspCfg, LiveAll, ModeLive, RadioCmd};
use ferrite_core::qso::{self, Engine, Reply};
use ferrite_core::txplan;
use uft8::{decode_message, encode_std};

use crate::data::{Data, Op};
use crate::screens::activity::Mode;
use crate::screens::ft8::Ft8;
use crate::screens::lists::grid;
use crate::screens::Screen;
use crate::App;

/// Rows kept, oldest first (the screen shows 12 at once). The newest title is rewritten until a line lands under it.
pub const KEEP: usize = 16;
/// Characters kept per FT8 line (`<11-char> <11-char> R-15` is 28).
pub const TEXT_CAP: usize = 28;
/// Audio windows `*` steps through (Hz). Each is ±400 Hz; neighbours overlap by 50 Hz:
/// 1 100–1 900, 1 850–2 650, 350–1 150.
pub const WIDE_WINDOWS: [u16; 3] = [1_500, 2_250, 750];
/// 1 500 Hz, the standard FT8 window.
pub const WIDE_DEFAULT: u8 = 0;
/// Half-width of every Wide window (Hz).
const WIDE_HALF_HZ: u16 = 400;

/// Standard FT8 dial frequencies (10 Hz units) and the band each one is known by. ◀▶ walks this table.
/// Nothing here reads or writes slot A.
pub const BANDS: [(Freq10, &str); 19] = [
    (184_000, "160m"),
    (353_100, "80m"),
    (357_300, "80m"),
    (535_700, "60m"),
    (704_100, "40m"),
    (707_400, "40m"),
    (1_013_600, "30m"),
    (1_407_400, "20m"),
    (1_810_000, "17m"),
    (2_107_400, "15m"),
    (2_491_500, "12m"),
    (2_807_400, "10m"),
    (5_031_300, "6m"),
    (5_032_300, "6m"),
    (14_417_400, "2m"),
    (14_446_000, "2m"),
    (22_217_400, "1.25m"),
    (43_051_000, "70cm"),
    (43_217_400, "70cm"),
];
/// 20 m, 14.074 MHz. Index 7: 160 m through the JA 40 m dial sit in front of it.
pub const BAND_DEFAULT: u8 = 7;
/// BK4829 Zero-IF starts here (10 Hz units). Below it the SI4732 sideband is already upright.
const ZIF_HZ: Freq10 = 2_400_000;

const KIND_HEARD: u8 = 0;
const KIND_TITLE: u8 = 1;
const KIND_TX: u8 = 2;

const FLAG_ODD: u8 = 1 << 0;
const FLAG_TO_ME: u8 = 1 << 1;
const FLAG_CALL_WORKED: u8 = 1 << 2;

/// Band `i` of [`BANDS`], wrapping.
pub fn band(i: u8) -> (Freq10, &'static str) {
    BANDS[i as usize % BANDS.len()]
}

/// Centers `*` steps through.
pub fn windows() -> &'static [u16] {
    &WIDE_WINDOWS
}

/// Window `i` of [`windows`], wrapping.
pub fn center_hz(i: u8) -> u16 {
    let w = windows();
    w[i as usize % w.len()]
}

/// Audio passband `(low, high)` of window `i`, in Hz.
pub fn window_range(i: u8) -> (u16, u16) {
    let c = center_hz(i);
    (c.saturating_sub(WIDE_HALF_HZ), c + WIDE_HALF_HZ)
}

/// Tone inversion for the decoder. Below 24 MHz the SI4732 selects USB or LSB itself; from 24 MHz up the
/// BK4829 zero-IF receiver flips the spectrum when LSB is picked.
pub fn invert(lsb: bool, freq: Freq10) -> bool {
    lsb && freq >= ZIF_HZ
}

/// One decoded FT8 line shown on the screen, with `ft8d` worked/to-me/odd flags for colouring and strikethrough.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    pub snr: i8,
    /// WSJT-X DT in tenths of a second (`0` = +0.5 s after the UTC slot, clamped to `-99..=99`).
    pub dt: i8,
    pub hz: u16,
    pub slot_id: u16,
    pub odd: bool,
    pub to_me: bool,
    pub call_worked: bool,
    pub text: [u8; TEXT_CAP],
    pub len: u8,
}

/// One row of the FT8 list: a UTC slot title, a decoded FT8 message, or a transmitted frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Title([u8; TEXT_CAP], u8),
    Heard(Heard),
    Tx { hz: u16, text: [u8; TEXT_CAP], len: u8 },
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
    dt: i8,
    len: u8,
    hz: u16,
    slot_id: u16,
    kind: u8,
    flags: u8,
    text: [u8; TEXT_CAP],
}

impl Msg {
    const EMPTY: Self =
        Self { snr: 0, dt: 0, len: 0, hz: 0, slot_id: 0, kind: KIND_HEARD, flags: 0, text: [0; TEXT_CAP] };

    fn heard(self) -> Heard {
        Heard {
            snr: self.snr,
            dt: self.dt,
            hz: self.hz,
            slot_id: self.slot_id,
            odd: self.flags & FLAG_ODD != 0,
            to_me: self.flags & FLAG_TO_ME != 0,
            call_worked: self.flags & FLAG_CALL_WORKED != 0,
            text: self.text,
            len: self.len,
        }
    }
}

#[derive(Clone, Copy)]
struct Pending {
    reply: Reply,
    text: StrBuf<MSG_CAP>,
    peer: StrBuf<CALL_CAP>,
}

#[derive(Clone, Copy)]
struct InFlight {
    reply: Reply,
}

struct Inner {
    msg: [Msg; KEEP],
    /// FNV-1a tags of `msg`. The last `this_slot` rows are the current dedup window.
    tag: [u32; KEEP],
    ver: u32,
    n: u8,
    this_slot: u8,

    /// One exchange at a time: CQ, then the first answer, or a clicked row.
    engine: Engine,
    pending_tx: Option<(u32, Pending)>,
    in_flight: Option<InFlight>,
    last_tx_done: u8,
    tx_done_primed: bool,
    decided_slot: u32,
}

/// Decodes, TX entries, callsign hash ring, and the QSO engine. RAM only (lives in `STORE_MEM`).
pub struct Ft8Live(RefCell<Inner>);

const _: () = assert!(core::mem::size_of::<Ft8Live>() <= 2048);

impl Default for Ft8Live {
    fn default() -> Self {
        Self::new()
    }
}

impl Ft8Live {
    pub const fn new() -> Self {
        Self(RefCell::new(Inner {
            msg: [Msg::EMPTY; KEEP],
            tag: [0; KEEP],
            ver: 0,
            n: 0,
            this_slot: 0,
            engine: Engine::new(),
            pending_tx: None,
            in_flight: None,
            last_tx_done: 0,
            tx_done_primed: false,
            decided_slot: 0,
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

    pub fn has_pending_or_target(&self) -> bool {
        let s = self.0.borrow();
        s.pending_tx.is_some() || s.engine.armed().is_some() || s.engine.qso.is_some()
    }

    /// Tests and the top-bar badge: is a CQ still repeating?
    pub fn is_calling_cq(&self) -> bool {
        self.0.borrow().engine.is_calling_cq()
    }

    /// Short status label for the top bar when armed/waiting (`">K1ABC"` or `"CQ E12"`).
    pub fn arm_badge(&self, out: &mut ferrite_ui::text::Buf<16>) -> bool {
        out.clear();
        let s = self.0.borrow();
        if let Some((_, ref p)) = s.pending_tx {
            if p.reply == Reply::Cq {
                out.push(if s.engine.cq_odd { b"CQ O" } else { b"CQ E" });
                let _ = ufmt::uwrite!(out, "{}", s.engine.cq_left);
                return true;
            }
            if let Some(q) = s.engine.qso {
                out.push(b">");
                out.push(q.call.as_bytes());
                return true;
            }
        }
        if let Some(q) = s.engine.qso {
            out.push(b">");
            out.push(q.call.as_bytes());
            return true;
        }
        if s.engine.cq_left > 0 {
            out.push(if s.engine.cq_odd { b"CQ O" } else { b"CQ E" });
            let _ = ufmt::uwrite!(out, "{}", s.engine.cq_left);
            return true;
        }
        false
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

    /// `hh:mm:ssE`, the band, and `RX` or `TX`. The last row is already a title: rewrite it. Otherwise add one.
    fn put_title(&self, sec: u32, band: u8, tx: bool) {
        let mut text = [0u8; TEXT_CAP];
        let len = format_title(sec, band, tx, &mut text);
        let odd_flag = if ((sec / 15) & 1) != 0 { FLAG_ODD } else { 0 };
        let mut s = self.0.borrow_mut();
        if s.n > 0 && s.msg[s.n as usize - 1].kind == KIND_TITLE {
            let i = s.n as usize - 1;
            s.msg[i].text = text;
            s.msg[i].len = len;
            s.msg[i].flags = odd_flag;
            s.ver = s.ver.wrapping_add(1);
            return;
        }
        append(
            &mut s,
            Msg { snr: 0, dt: 0, len, hz: 0, slot_id: (sec / 15) as u16, kind: KIND_TITLE, flags: odd_flag, text },
            0,
            false,
        );
    }

    fn put_tx(&self, hz: u16, slot_id: u16, line: &[u8]) {
        let mut text = [0u8; TEXT_CAP];
        let n = line.len().min(TEXT_CAP);
        text[..n].copy_from_slice(&line[..n]);
        let mut s = self.0.borrow_mut();
        append(
            &mut s,
            Msg { snr: 0, dt: 0, len: n as u8, hz, slot_id, kind: KIND_TX, flags: 0, text },
            0,
            false,
        );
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

    /// Stop CQ, clear the exchange, and drop any pending/in-flight TX (band change / Exit).
    pub fn cancel_all(&self) {
        let mut s = self.0.borrow_mut();
        s.engine.stop();
        s.pending_tx = None;
        s.in_flight = None;
        s.ver = s.ver.wrapping_add(1);
    }

    /// A new 15 s slot: the same payload may be listed again. The lines already shown stay.
    pub fn new_slot(&self) {
        self.0.borrow_mut().this_slot = 0;
    }

    /// Unpack `payload` and keep the line, unless this slot already has that payload.
    pub fn push(&self, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8, start_hop: i16, origin_ms: u16) {
        self.push_with_meta(payload, freq_hz_tenths, snr_db, start_hop, origin_ms, 0, b"", None, 0, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_with_meta(
        &self,
        payload: &[u8; 10],
        freq_hz_tenths: u16,
        snr_db: i8,
        start_hop: i16,
        origin_ms: u16,
        slot_id: u16,
        my_call: &[u8],
        _my_grid4: Option<[u8; 4]>,
        band: u8,
        data: Option<&dyn Data>,
    ) {
        let mut s = self.0.borrow_mut();
        let (bytes, len) = match decode_message(payload) {
            Ok(t) if !t.is_empty() => {
                let mut bytes = [0u8; TEXT_CAP];
                let n = t.len().min(TEXT_CAP);
                bytes[..n].copy_from_slice(&t.as_bytes()[..n]);
                (bytes, n as u8)
            }
            _ => return,
        };
        let hz = freq_hz_tenths / 10;
        let odd = (slot_id & 1) != 0;
        let Some(parsed) = qso::Heard::from_text(&bytes[..len as usize], snr_db, odd, hz) else {
            return;
        };
        let to_me = !my_call.is_empty() && parsed.to.as_bytes().eq_ignore_ascii_case(my_call);
        let worked = match data {
            Some(d) if !parsed.de.is_empty() && !my_call.is_empty() => {
                worked_before(d, my_call, band, parsed.de.as_bytes())
            }
            _ => false,
        };
        let mut flags = if odd { FLAG_ODD } else { 0 };
        if to_me {
            flags |= FLAG_TO_ME;
        }
        if worked {
            flags |= FLAG_CALL_WORKED;
        }
        push_line(
            &mut s,
            payload_tag(payload),
            hz,
            snr_db,
            dt_tenths(i32::from(start_hop), i32::from(origin_ms)),
            slot_id,
            flags,
            bytes,
            len,
        );
    }

    /// Re-evaluate the `call_worked` flag on visible rows (called after a QSO is logged).
    pub(crate) fn refresh_worked(&self, my_call: &[u8], _my_grid4: Option<[u8; 4]>, band: u8, data: &dyn Data) {
        if my_call.is_empty() {
            return;
        }
        let mut s = self.0.borrow_mut();
        let n = s.n as usize;
        for i in 0..n {
            if s.msg[i].kind != KIND_HEARD {
                continue;
            }
            let m = s.msg[i];
            let Some(parsed) = qso::Heard::from_text(&m.text[..m.len as usize], m.snr, m.flags & FLAG_ODD != 0, m.hz)
            else {
                continue;
            };
            if parsed.de.is_empty() {
                continue;
            }
            let worked = worked_before(data, my_call, band, parsed.de.as_bytes());
            let flags = if worked { m.flags | FLAG_CALL_WORKED } else { m.flags & !FLAG_CALL_WORKED };
            if flags != s.msg[i].flags {
                s.msg[i].flags = flags;
                s.ver = s.ver.wrapping_add(1);
            }
        }
    }
}

/// Worked-before for strikethrough: same band and call, confirmed records only.
fn worked_before(data: &dyn Data, my_call: &[u8], band: u8, peer: &[u8]) -> bool {
    if my_call.is_empty() || peer.is_empty() {
        return false;
    }
    (0..data.ft8_qsos())
        .any(|i| data.ft8_qso(i).is_some_and(|rec| ferrite_core::ft8qso::worked_call(&rec, my_call, band, peer)))
}

fn payload_tag(payload: &[u8; 10]) -> u32 {    let mut h = 0x811c_9dc5u32;
    for &b in payload {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

#[allow(clippy::too_many_arguments)]
fn push_line(
    s: &mut Inner,
    tag: u32,
    hz: u16,
    snr: i8,
    dt: i8,
    slot_id: u16,
    flags: u8,
    text: [u8; TEXT_CAP],
    len: u8,
) {
    let n = s.n as usize;
    let start = n - s.this_slot as usize;
    if let Some(at) = (start..n).find(|&i| s.msg[i].kind == KIND_HEARD && s.tag[i] == tag) {
        if snr > s.msg[at].snr {
            s.msg[at].snr = snr;
            s.msg[at].dt = dt;
            s.msg[at].flags = flags;
            s.ver = s.ver.wrapping_add(1);
        }
        return;
    }
    append(s, Msg { snr, dt, len, hz, slot_id, kind: KIND_HEARD, flags, text }, tag, true);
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

/// Effective 4-char Maidenhead grid: manual `ft8_grid` -> GPS/fix position -> global fixed position -> None.
pub fn effective_grid4(app: &App, data: &dyn Data) -> Option<[u8; 4]> {
    if !app.set.ft8_grid.is_empty() {
        if let Some(g) = parse_grid4(app.set.ft8_grid.as_bytes()) {
            return Some(g);
        }
    }
    let pos = data
        .gps()
        .and_then(|g| g.position())
        .or_else(|| data.fix().map(|f| f.pos))
        .or_else(|| app.set.fixed_on.then_some(app.set.fixed));
    pos.map(|p| {
        let g6 = grid(p);
        [g6[0], g6[1], g6[2], g6[3]]
    })
}

/// Encode the engine's sentence directly from its fields, without a text round-trip.
fn encode_reply(reply: Reply, my_call: &[u8], my_grid: Option<[u8; 4]>, peer: &[u8]) -> Option<[u8; 10]> {
    let me = StrBuf::<CALL_CAP>::from_upper(my_call);
    let theirs = StrBuf::<CALL_CAP>::from_upper(peer);
    let mut extra = StrBuf::<8>::EMPTY;
    match reply {
        Reply::Cq => {
            if let Some(g) = my_grid {
                extra.push_bytes(&g);
            }
        }
        Reply::Grid => extra.push_bytes(&my_grid?),
        Reply::Report(db) => extra.push_snr(db),
        Reply::RogerReport(db) => {
            extra.push_byte(b'R');
            extra.push_snr(db);
        }
        Reply::Rr73 => extra.push_bytes(b"RR73"),
        Reply::S73 => extra.push_bytes(b"73"),
    }
    let to = if reply == Reply::Cq { "CQ" } else { theirs.as_str() };
    encode_std(to, me.as_str(), extra.as_str()).ok()
}

/// Validate that the configured local callsign is present and encodable as a structured FT8 callsign.
pub(crate) fn check_tx_preconditions(app: &mut App, s: Ft8, data: &dyn Data) -> bool {
    if !app.radio.tx_built {
        app.show_toast(b"FT8", b"Receive-only build", false);
        return false;
    }
    if app.sat_now().is_none() {
        app.show_toast(b"FT8", b"Waiting for clock", false);
        return false;
    }
    if app.set.callsign.is_empty() {
        app.show_toast(b"FT8", b"Set callsign", false);
        return false;
    }
    let (freq, _) = band(s.band);
    if freq < mhz(18) {
        app.show_toast(b"FT8", b"Receive only here", false);
        return false;
    }
    if app.radio.batt_cut {
        app.show_toast(b"FT8", b"Low battery", false);
        return false;
    }
    // Check that local callsign encodes structurally as CQ <CALL> [<GRID4>].
    if encode_reply(Reply::Cq, app.set.callsign.as_bytes(), effective_grid4(app, data), b"").is_none() {
        app.show_toast(b"FT8", b"Bad FT8 call", false);
        return false;
    }
    true
}

/// UTC now as (unix seconds, milliseconds within that second).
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

/// Write any finished exchange to the log, then repaint the worked-before strikethrough.
#[inline(never)]
fn drain_log(app: &App, data: &dyn Data, live: &Ft8Live, s: Ft8, now_sec: u32) {
    let rec = {
        let mut inner = live.0.borrow_mut();
        let Some(q) = inner.engine.take_log() else { return };
        let (freq, _) = band(s.band);
        let grid = effective_grid4(app, data).unwrap_or([0; 4]);
        qso::log_record(&q, app.set.callsign.as_bytes(), grid, now_sec, freq, app.set.ft8_tx_hz)
    };
    data.request(Op::PutFt8Qso(rec));
    let (freq, _) = band(s.band);
    live.refresh_worked(app.set.callsign.as_bytes(), effective_grid4(app, data), band_id(freq), data);
}

/// Build the engine's current sentence and schedule it for the next slot of its parity.
/// If it fits in the current slot (`< 5.0 s`), launches immediately; otherwise stores in `pending_tx`.
pub(crate) fn arm(app: &mut App, data: &dyn Data) {
    let Some(s) = view(app) else { return };
    let Some(live) = data.ft8() else { return };
    let (reply, odd, peer, rx_hz) = {
        let inner = live.0.borrow();
        let Some((reply, odd)) = inner.engine.armed() else { return };
        let (peer, rx_hz) = inner.engine.qso.map_or((StrBuf::EMPTY, 0), |q| (q.call, q.rx_hz));
        (reply, odd, peer, rx_hz)
    };
    let text = reply.text(app.set.callsign.as_bytes(), effective_grid4(app, data), peer.as_bytes());
    if text.is_empty() {
        return;
    }
    // Hold offset = Off: follow the peer's RX audio Hz for non-CQ replies.
    if !app.set.ft8_hold_tx && reply != Reply::Cq && rx_hz > 0 {
        app.set.ft8_tx_hz = rx_hz.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ);
    }
    let (sec, ms) = utc_clock(app, data);
    let cur_slot = sec / 15;
    let elapsed_ms = (sec % 15) * 1000 + u32::from(ms);
    let target_slot = next_tx_slot(odd, cur_slot, elapsed_ms, u32::from(FT8_MAX_START_MS));
    {
        let mut inner = live.0.borrow_mut();
        inner.pending_tx = Some((target_slot, Pending { reply, text, peer }));
        inner.ver = inner.ver.wrapping_add(1);
    }
    if target_slot == cur_slot && !s.tx {
        let _ = launch_pending_now(app, data, cur_slot, elapsed_ms);
    }
}

#[inline(never)]
fn launch_pending_now(app: &mut App, data: &dyn Data, cur_slot: u32, elapsed_ms: u32) -> bool {
    let Some(s) = view(app) else { return false };
    let Some(live) = data.ft8() else { return false };
    if s.tx || elapsed_ms >= u32::from(FT8_MAX_START_MS) {
        return false;
    }
    if app.radio.keyed.is_some() || app.radio.data_keyed || app.radio.batt_cut || !app.radio.tx_built {
        return false;
    }
    if app.sat_now().is_none() || app.set.callsign.is_empty() {
        return false;
    }
    let (freq, _) = band(s.band);
    if freq < mhz(18) {
        return false;
    }
    let pending = {
        let inner = live.0.borrow();
        match inner.pending_tx {
            Some((slot, p)) if slot == cur_slot => p,
            _ => return false,
        }
    };
    let audio_hz = app.set.ft8_tx_hz.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ);
    let tx_f = freq + u32::from(audio_hz) / 10;
    if let Err(r) = txplan::check(tx_f, app.set.tx_region(), app.set.extend_tx) {
        app.show_toast(b"FT8", crate::screens::transmit::short(r).as_bytes(), false);
        live.0.borrow_mut().pending_tx = None;
        return false;
    }
    let payload = encode_reply(pending.reply, app.set.callsign.as_bytes(), effective_grid4(app, data), pending.peer.as_bytes());
    let Some(payload) = payload else {
        app.show_toast(b"FT8", b"Bad FT8 call", false);
        live.0.borrow_mut().pending_tx = None;
        return false;
    };

    let mut tones = [0u8; FT8_TONES];
    uft8::encode_tones(&payload, &mut tones);
    let chunks = pack_tones(&tones);
    for (i, c) in chunks.iter().enumerate() {
        app.out.push(RadioCmd::Ft8Tones { chunk: i as u8, packed: *c });
    }
    let region = txplan::Region::ALL.iter().position(|&r| r == app.set.tx_region()).unwrap_or(0) as u8;
    app.out.push(RadioCmd::TxPlan { tx: tx_f, region, extend: app.set.extend_tx, confirmed: false });
    app.out.push(RadioCmd::Ft8Tx { elapsed_ms: elapsed_ms as u16, audio_hz, power: app.set.ft8_power.min(2) });
    app.radio.lease_at = app.now;

    {
        let mut inner = live.0.borrow_mut();
        inner.pending_tx = None;
        inner.in_flight = Some(InFlight { reply: pending.reply });
        inner.ver = inner.ver.wrapping_add(1);
    }

    write_view(app, Ft8 { tx: true, seq: s.seq.wrapping_add(1), ..s });
    live.new_slot();
    record_tx(app, data, audio_hz, cur_slot as u16, pending.text.as_bytes());
    true
}

/// `PTT1` (`PTT_A`): call CQ on this slot's parity, or switch an active CQ off.
pub(crate) fn on_ptt_a(s: Ft8, app: &mut App, data: &dyn Data) {
    let Some(live) = data.ft8() else { return };
    if live.0.borrow().engine.is_calling_cq() {
        {
            let mut inner = live.0.borrow_mut();
            inner.engine.stop();
            inner.pending_tx = None;
            inner.ver = inner.ver.wrapping_add(1);
        }
        app.show_toast(b"FT8", b"CQ OFF", false);
        return;
    }
    if !check_tx_preconditions(app, s, data) {
        return;
    }
    let (sec, _) = utc_clock(app, data);
    let cur_odd = ((sec / 15) & 1) != 0;
    {
        let mut inner = live.0.borrow_mut();
        inner.engine.on_cq(cur_odd);
        inner.pending_tx = None;
        inner.ver = inner.ver.wrapping_add(1);
    }
    arm(app, data);
    app.show_toast(b"FT8", if cur_odd { b"CQ ODD" } else { b"CQ EVEN" }, false);
}

/// Short `OK` on a highlighted `Item::Heard` row: start at TX2 (`peer me my grid`) with that station.
pub(crate) fn on_click_row(s: Ft8, app: &mut App, data: &dyn Data) {
    let Some(live) = data.ft8() else { return };
    let Some(Item::Heard(h)) = live.at(s.cur.sel) else {
        return;
    };
    if !check_tx_preconditions(app, s, data) {
        return;
    }
    if effective_grid4(app, data).is_none() {
        app.show_toast(b"FT8", b"Set grid", false);
        return;
    }
    let Some(heard) = qso::Heard::from_text(h.text(), h.snr, h.odd, h.hz) else {
        app.show_toast(b"FT8", b"Invalid message", false);
        return;
    };
    let (sec, _) = utc_clock(app, data);
    {
        let mut inner = live.0.borrow_mut();
        inner.engine.on_click(&heard, sec);
        inner.pending_tx = None;
        inner.ver = inner.ver.wrapping_add(1);
    }
    arm(app, data);
}

#[inline(never)]
fn handle_tx_done(app: &mut App, live_all: &LiveAll, data: &dyn Data, s: Ft8, now_sec: u32) {
    let ModeLive::Ft8 { tx_done, .. } = live_all.mode else { return };
    let Some(live) = data.ft8() else { return };
    let finished = {
        let mut inner = live.0.borrow_mut();
        if !inner.tx_done_primed {
            inner.last_tx_done = tx_done;
            inner.tx_done_primed = true;
            return;
        }
        if tx_done == inner.last_tx_done {
            return;
        }
        inner.last_tx_done = tx_done;
        inner.in_flight.take()
    };
    let Some(flight) = finished else { return };
    let was_cq = flight.reply == Reply::Cq;
    {
        let mut inner = live.0.borrow_mut();
        inner.engine.tx_done(now_sec);
        inner.ver = inner.ver.wrapping_add(1);
    }
    drain_log(app, data, live, s, now_sec);
    if was_cq && !live.0.borrow().engine.is_calling_cq() {
        app.show_toast(b"FT8", b"CQ OFF", false);
    }
}

/// Run the engine over the lines decoded in `prev_slot` (the slot that just ended).
#[inline(never)]
fn run_slot_end_decide(app: &mut App, data: &dyn Data, s: Ft8, prev_slot: u32, cur_slot: u32, now_sec: u32) {
    let Some(live) = data.ft8() else { return };
    if app.sat_now().is_none() || app.set.callsign.is_empty() {
        return;
    }
    let (freq, _) = band(s.band);
    if freq < mhz(18) || !app.radio.tx_built {
        return;
    }
    let mut snap = [Msg::EMPTY; KEEP];
    let n_snap = {
        let mut inner = live.0.borrow_mut();
        if inner.decided_slot == cur_slot {
            return;
        }
        inner.decided_slot = cur_slot;
        let want = prev_slot as u16;
        let mut n = 0usize;
        for i in 0..inner.n as usize {
            if inner.msg[i].kind == KIND_HEARD && inner.msg[i].slot_id == want {
                snap[n] = inner.msg[i];
                n += 1;
            }
        }
        n
    };
    {
        let mut inner = live.0.borrow_mut();
        for m in &snap[..n_snap] {
            let odd = m.flags & FLAG_ODD != 0;
            if let Some(h) = qso::Heard::from_text(&m.text[..m.len as usize], m.snr, odd, m.hz) {
                inner.engine.on_decoded(app.set.callsign.as_bytes(), &h, now_sec);
            }
        }
        inner.ver = inner.ver.wrapping_add(1);
    }
    drain_log(app, data, live, s, now_sec);
}

/// A 15 s boundary crossed: commit finished TX, bump `seq`, run `ft8d` slot-end decision, and launch due TX.
pub fn slot_tick(app: &mut App, live_all: &LiveAll, data: &dyn Data) {
    let Some(mut s) = view(app) else { return };
    let (sec, ms) = utc_clock(app, data);
    let slot = sec / 15;
    let into_ms = (sec % 15) * 1000 + u32::from(ms);

    // 1) Process hardware 79-symbol TX completion before slot-boundary cleanup.
    handle_tx_done(app, live_all, data, s, sec);

    let started = !s.primed;
    let boundary = s.primed && s.slot != slot;
    if boundary {
        s.tx = false;
        s.seq = s.seq.wrapping_add(1);
        if let Some(live) = data.ft8() {
            live.new_slot();
        }
    } else if s.tx && app.sat_now().is_some() && into_ms >= u32::from(FT8_END_MS) {
        s.tx = false;
        s.seq = s.seq.wrapping_add(1);
    }
    s.primed = true;
    s.slot = slot;
    write_view(app, s);
    if started || boundary || data.ft8().is_some_and(|live| live.is_empty()) {
        retitle(app, data);
    }

    // 2) On a new UTC slot (after clock is set), run `ft8d` `on_slot_end` for the just-finished RX slot.
    if app.sat_now().is_some() && !s.tx {
        // Drop any stale pending TX whose target slot has already passed.
        if let Some(live) = data.ft8() {
            let mut inner = live.0.borrow_mut();
            if inner.pending_tx.is_some_and(|(ts, _)| ts < slot) {
                inner.pending_tx = None;
            }
        }
        if boundary && slot > 0 {
            run_slot_end_decide(app, data, s, slot - 1, slot, sec);
            arm(app, data);
        }
        // 3) Launch any pending TX scheduled for this slot while still inside the 5 s start window.
        let _ = launch_pending_now(app, data, slot, into_ms);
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
pub(crate) fn record_tx(app: &mut App, data: &dyn Data, hz: u16, slot_id: u16, msg: &[u8]) {
    retitle_as(app, data, true);
    let Some(live) = data.ft8() else { return };
    let before = live.len();
    live.put_tx(hz, slot_id, msg);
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
    const PAGE: u16 = 14;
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
    pub fn ft8_heard(
        &mut self,
        store: &impl crate::chan::ChannelStore,
        payload: &[u8; 10],
        freq_hz_tenths: u16,
        snr_db: i8,
        start_hop: i16,
        origin_ms: u16,
    ) {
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

fn heard(
    app: &mut App,
    data: &dyn Data,
    payload: &[u8; 10],
    freq_hz_tenths: u16,
    snr_db: i8,
    start_hop: i16,
    origin_ms: u16,
) {
    // The decoder keeps running on the boot clock. Nothing is listed until the status bar has a time.
    if app.sat_now().is_none() {
        return;
    }
    let Some(s) = view(app) else { return };
    if s.tx {
        return;
    }
    let Some(live) = data.ft8() else { return };
    if live.is_empty() {
        retitle(app, data);
    }
    let (sec, ms) = utc_clock(app, data);
    // Attribute cross-boundary waterfall decodes (decoded in the first 2 s of the new slot) to the slot that captured them.
    let into_ms = (sec % 15) * 1000 + u32::from(ms);
    let slot_num = if into_ms < 2_500 && u32::from(origin_ms) > into_ms {
        (sec / 15).saturating_sub(1)
    } else {
        sec / 15
    };
    let (freq, _) = band(s.band);
    let before = live.len();
    live.push_with_meta(
        payload,
        freq_hz_tenths,
        snr_db,
        start_hop,
        origin_ms,
        slot_num as u16,
        app.set.callsign.as_bytes(),
        effective_grid4(app, data),
        band_id(freq),
        Some(data),
    );
    follow(app, before, live.len());
}

/// Patch download progress (0-100%) while the SI4732 SSB patch loads on <24 MHz bands; `None` once loaded.
pub(crate) fn patch_pct(live: &LiveAll) -> Option<u8> {
    match live.mode {
        ModeLive::Ft8 { loading, .. } if loading <= 100 => Some(loading),
        _ => None,
    }
}

/// Receiver signal level (dBm) reported by the Radio task in FT8 mode.
pub(crate) fn rssi(live: &LiveAll) -> Option<i16> {
    match live.mode {
        ModeLive::Ft8 { rssi, .. } if rssi > -127 => Some(rssi),
        _ => None,
    }
}

/// Whether the Radio task is currently armed or transmitting an FT8 frame.
pub(crate) fn tx_live(live: &LiveAll) -> bool {
    matches!(live.mode, ModeLive::Ft8 { tx: true, .. })
}
