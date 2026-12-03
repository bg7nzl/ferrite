//! FT8 monitor and minimal TX PoC (MENU 0 3 9): a fixed dial, three decoders, and `PTT1` pure-carrier
//! Vernier transmit (`CQ BG7NZL OL63`, Low power, within the first 5 s of a 15 s UTC slot). Leaving sends
//! the radio back to normal receive.

use super::lists::{mhz_text, Cursor};
use super::shared::*;
use super::{Cx, Hints, View};
use crate::chan::ChannelStore;
use crate::ft8::{self, Heard, Item};
use crate::keys::{KeyEvent, Press};
use crate::{App, Screen};
use ferrite_core::freq::mhz;
use ferrite_core::ft8tx::{pack_tones, FT8_AUDIO_HZ, FT8_MAX_START_MS, FT8_POC_TEXT, FT8_TONES};
use ferrite_core::keys::{Key, PTT_A};
use ferrite_core::msg::{Ft8Mode, RadioCmd};
use ferrite_core::txplan;
use ferrite_ui::assets::*;
use ferrite_ui::gfx::*;
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ufmt::uwrite;

/// Rows of the decoded list.
const ROWS: u16 = 13;
const ROW_H: i32 = 18;
const LIST_Y: i32 = 52;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ft8 {
    /// Index into [`ft8::BANDS`]. 20 m until ◀▶ moves it.
    pub band: u8,
    pub mode: Ft8Mode,
    pub lsb: bool,
    /// Index into [`ft8::WINDOWS`].
    pub win: u8,
    pub seq: u8,
    /// Last UTC slot (`unix / 15`) the screen has seen.
    pub slot: u32,
    /// `slot` has been recorded, so the next change is a boundary.
    pub primed: bool,
    /// An FT8 frame was launched in `slot` and has not yet finished or been cancelled.
    pub tx: bool,
    pub cur: Cursor,
}

impl Ft8 {
    pub const fn new() -> Self {
        Self {
            band: ft8::BAND_DEFAULT,
            mode: Ft8Mode::Stream,
            lsb: false,
            win: ft8::WINDOW_DEFAULT,
            seq: 1,
            slot: 0,
            primed: false,
            tx: false,
            cur: Cursor { sel: 0, top: 0 },
        }
    }
}

/// Refused while transmitting or repeating. A running scan stops so it cannot walk the receiver off the dial.
pub fn open(app: &mut App) -> Screen {
    if app.radio.keyed.is_some() || app.radio.mode == super::activity::Mode::Xb {
        app.show_toast(b"FT8", if app.radio.keyed.is_some() { b"not keyed" } else { b"stop repeater first" }, false);
        return app.screen;
    }
    stop_scans(app);
    Screen::Ft8(Ft8::new())
}

fn stop_scans(app: &mut App) {
    for s in 0..crate::SLOTS as u8 {
        if app.scan_mask & 1 << s != 0 {
            app.out.push(RadioCmd::Scan { slot: s, on: false });
            app.scan_mask &= !(1 << s);
        }
    }
}

/// Retune FT8 receive to the screen's dial and sideband when FT8 mode is running.
pub(crate) fn send_rx(app: &mut App) {
    if app.radio.mode != super::activity::Mode::Ft8 {
        return;
    }
    let Some(s) = ft8::view(app) else { return };
    let (freq, _) = ft8::band(s.band);
    app.out.push(RadioCmd::Ft8Rx { freq, lsb: s.lsb });
    app.radio.lease_at = app.now;
}

fn put(app: &mut App, s: Ft8) {
    app.screen = Screen::Ft8(s);
}

/// `PTT1` (`PTT_A`) launches the fixed FT8 PoC frame when inside the 0..5 s slot window on a `>= 18 MHz` band.
/// `PTT2` and the external PTT are ignored.
pub(crate) fn on_ptt(s: Ft8, app: &mut App, ptt: u8, down: bool, data: &dyn crate::data::Data) {
    if !down || ptt != PTT_A || app.qmenu.is_some() || app.remote_tx_refused() {
        return;
    }
    if s.tx {
        return;
    }
    if !app.radio.tx_built {
        app.show_toast(b"FT8", b"Receive-only build", false);
        return;
    }
    if app.sat_now().is_none() {
        app.show_toast(b"FT8", b"Waiting for clock", false);
        return;
    }
    let (freq, _) = ft8::band(s.band);
    if freq < mhz(18) {
        app.show_toast(b"FT8", b"Receive only here", false);
        return;
    }
    if app.radio.keyed.is_some() || app.radio.data_keyed {
        app.show_toast(b"FT8", b"In progress", false);
        return;
    }
    if app.radio.batt_cut {
        app.show_toast(b"FT8", b"Low battery", false);
        return;
    }
    let tx_f = freq + u32::from(FT8_AUDIO_HZ) / 10;
    if let Err(r) = txplan::check(tx_f, app.set.tx_region(), app.set.extend_tx) {
        app.show_toast(b"FT8", super::transmit::short(r).as_bytes(), false);
        return;
    }
    let (sec, ms) = ft8::utc_clock(app, data);
    let elapsed_ms = (sec % 15) * 1000 + u32::from(ms);
    if elapsed_ms >= u32::from(FT8_MAX_START_MS) {
        app.show_toast(b"FT8", b"Past 5s window", false);
        return;
    }
    let Ok(payload) = uft8::encode_message(FT8_POC_TEXT, &mut uft8::NoHash) else {
        return;
    };
    let mut tones = [0u8; FT8_TONES];
    uft8::encode_tones(&payload, &mut tones);
    let chunks = pack_tones(&tones);
    for (i, c) in chunks.iter().enumerate() {
        app.out.push(RadioCmd::Ft8Tones { chunk: i as u8, packed: *c });
    }
    let region = txplan::Region::ALL.iter().position(|&r| r == app.set.tx_region()).unwrap_or(0) as u8;
    app.out.push(RadioCmd::TxPlan { tx: tx_f, region, extend: app.set.extend_tx, confirmed: false });
    app.out.push(RadioCmd::Ft8Tx { elapsed_ms: elapsed_ms as u16, audio_hz: FT8_AUDIO_HZ });
    app.radio.lease_at = app.now;
    put(app, Ft8 { tx: true, seq: s.seq.wrapping_add(1), ..s });
    if let Some(live) = data.ft8() {
        live.new_slot();
    }
    ft8::record_tx(app, data, FT8_AUDIO_HZ, FT8_POC_TEXT.as_bytes());
}

fn on_key(s: Ft8, app: &mut App, e: KeyEvent, data: &dyn crate::data::Data) {
    use Press::*;
    match (e.key, e.press) {
        (Key::Up | Key::Down, Short | Repeat) => on_knob(s, app, if e.key == Key::Up { -1 } else { 1 }, data),
        (Key::Left | Key::Right, Short | Repeat) => {
            if s.tx {
                app.out.push(RadioCmd::Ft8Tx { elapsed_ms: 0, audio_hz: 0 });
            }
            let d = if e.key == Key::Left { -1 } else { 1 };
            let band = (s.band as i32 + d).rem_euclid(ft8::BANDS.len() as i32) as u8;
            // Every band starts on USB. The decoder slot resets with the dial.
            put(app, Ft8 { band, lsb: false, tx: false, ..s });
            ft8::bump_seq(app, data);
            ft8::retitle(app, data);
            send_rx(app);
        }
        (Key::Hash, Short) => {
            let mode = match s.mode {
                Ft8Mode::Stream => Ft8Mode::Wide,
                Ft8Mode::Wide => Ft8Mode::Zoom,
                Ft8Mode::Zoom => Ft8Mode::Stream,
            };
            put(app, Ft8 { mode, ..s });
            ft8::bump_seq(app, data);
        }
        (Key::Star, Short) => {
            if s.mode == Ft8Mode::Stream {
                app.show_toast(b"FT8", b"Full band", false);
            } else {
                let win = (s.win + 1) % ft8::WINDOWS.len() as u8;
                // A new centre must not keep the previous window's rows (two centres in one waterfall).
                put(app, Ft8 { win, ..s });
                ft8::bump_seq(app, data);
            }
        }
        (Key::Star, Long) => {
            put(app, Ft8 { lsb: !s.lsb, ..s });
            ft8::bump_seq(app, data);
            send_rx(app);
        }
        (Key::Digit(0), Short) => {
            if let Some(live) = data.ft8() {
                live.clear();
            }
            put(app, Ft8 { cur: Cursor::default(), ..s });
            ft8::bump_seq(app, data);
        }
        (Key::Exit, Short) => {
            if s.tx {
                app.out.push(RadioCmd::Ft8Tx { elapsed_ms: 0, audio_hz: 0 });
                put(app, Ft8 { tx: false, ..s });
                ft8::bump_seq(app, data);
            } else {
                app.back();
            }
        }
        _ => {}
    }
}

fn on_knob(s: Ft8, app: &mut App, d: i32, data: &dyn crate::data::Data) {
    let n = data.ft8().map_or(0, |l| l.len());
    if n == 0 {
        return;
    }
    let cur = s.cur.step(d, n, ROWS, &|_| true);
    put(app, Ft8 { cur, ..s });
}

fn draw(s: Ft8, app: &mut App, lcd: &mut dyn Panel, cx_live: &ferrite_core::msg::LiveAll, data: &dyn crate::data::Data) {
    let (freq, name) = ft8::band(s.band);
    let clock = app.sat_now().is_some();
    let (sec, _) = ft8::utc_clock(app, data);
    // No status-bar clock: the bar stays empty. The decoder may still be turning on the boot clock.
    let slot_s = if clock { (sec % 15) as u8 } else { 0 };
    let tx_on = s.tx || ft8::tx_live(cx_live);
    let live = data.ft8();
    let n = live.map_or(0, |l| l.len());
    let ver = live.map_or(0, |l| l.version());
    let mode = s.mode as u8;
    let patch = ft8::patch_pct(cx_live);
    let rssi = ft8::rssi(cx_live);
    if app.dirty(R_TOP, Mix::new().h(&s.band).h(&mode).h(&s.lsb).h(&s.win).h(&patch).h(&rssi).h(&tx_on).get()) {
        draw_head(lcd, s, freq, name, cx_live, tx_on);
    }
    if app.dirty(R_NOTE, Mix::new().h(&slot_s).h(&tx_on).get()) {
        paint_bar(lcd, slot_s, tx_on);
    }
    if app.dirty(R_ROW, Mix::new().h(&s.cur.sel).h(&s.cur.top).h(&n).h(&ver).h(&clock).get()) {
        draw_rows(lcd, s, live, n, clock);
    }
}

fn bar_w(slot_s: u8) -> i32 {
    i32::from(slot_s) * 240 / 15
}

/// The 15 s bar, green (or red while transmitting) then the rest of the track.
fn paint_bar(lcd: &mut dyn Panel, slot_s: u8, tx: bool) {
    let w = bar_w(slot_s);
    if w > 0 {
        lcd.fill(0, 44, w, 4, if tx { RED } else { GREEN });
    }
    if w < 240 {
        lcd.fill(w, 44, 240 - w, 4, LINE);
    }
}

fn draw_head(lcd: &mut dyn Panel, s: Ft8, freq: u32, name: &str, live: &ferrite_core::msg::LiveAll, tx: bool) {
    lcd.fill(0, 20, 240, 24, BG);
    let mut left = Buf::<28>::new();
    if let Some(pct) = ft8::patch_pct(live) {
        let _ = uwrite!(left, "Patch {}%", pct);
    } else {
        let mut f = Buf::<16>::new();
        mhz_text(freq, &mut f);
        left.push(f.as_bytes());
        left.push(if s.lsb { b" LSB " } else { b" USB " });
        left.push(name.as_bytes());
        if tx {
            left.push(b" TX");
        } else if let Some(rssi) = ft8::rssi(live) {
            let _ = uwrite!(left, " {}", rssi as i32);
        }
    }
    let badge = badge(s);
    let bw = text4_width(badge.as_bytes(), &UI_12);
    lcd.text4(8, 36, ferrite_ui::widgets::fit(left.as_bytes(), &UI_12, 220 - bw), &UI_12, if tx { RED } else { TEXT }, BG);
    lcd.text4(232 - bw, 36, badge.as_bytes(), &UI_12, BLUE, BG);
}

fn badge(s: Ft8) -> Buf<12> {
    let mut b = Buf::new();
    match s.mode {
        Ft8Mode::Stream => b.set(b"STRM"),
        Ft8Mode::Wide => {
            let _ = uwrite!(b, "WIDE {}", ft8::center_hz(s.win));
        }
        Ft8Mode::Zoom => {
            let _ = uwrite!(b, "ZOOM {}", ft8::center_hz(s.win));
        }
    }
    b
}

fn draw_rows(lcd: &mut dyn Panel, s: Ft8, live: Option<&ft8::Ft8Live>, n: u16, clock: bool) {
    if n == 0 {
        lcd.fill(0, LIST_Y, 240, ROW_H * ROWS as i32, BG);
        let t: &[u8] = if clock { b"Listening..." } else { b"Waiting for clock" };
        let x = (240 - text4_width(t, &UI_12)) / 2;
        lcd.text4(x, LIST_Y + 16, t, &UI_12, SUB, BG);
        return;
    }
    for row in 0..ROWS {
        let y = LIST_Y + row as i32 * ROW_H;
        let i = s.cur.top.saturating_add(row);
        if i >= n {
            lcd.fill(0, y, 240, ROW_H, BG);
            continue;
        }
        match live.and_then(|l| l.at(i)) {
            Some(Item::Title(text, len)) => paint_title(lcd, y, &text[..len as usize], i == s.cur.sel),
            Some(Item::Heard(h)) => paint_row(lcd, y, &h, i == s.cur.sel),
            Some(Item::Tx { hz, text, len }) => paint_tx(lcd, y, hz, &text[..len as usize], i == s.cur.sel),
            None => lcd.fill(0, y, 240, ROW_H, BG),
        }
    }
}

fn paint_title(lcd: &mut dyn Panel, y: i32, text: &[u8], sel: bool) {
    let bg = if sel { BLUE } else { BG };
    let fg = if sel { BLUE_FG } else { SUB };
    lcd.fill(0, y, 240, ROW_H - 1, bg);
    lcd.fill(0, y + ROW_H - 1, 240, 1, LINE);
    lcd.text4(8, y + 13, ferrite_ui::widgets::fit(text, &UI_12, 224), &UI_12, fg, bg);
}

fn paint_tx(lcd: &mut dyn Panel, y: i32, hz: u16, text: &[u8], sel: bool) {
    let bg = if sel { BLUE } else { BG };
    let fg = if sel { BLUE_FG } else { RED };
    lcd.fill(0, y, 240, ROW_H - 1, bg);
    lcd.fill(0, y + ROW_H - 1, 240, 1, LINE);
    let mut line = Buf::<48>::new();
    let _ = uwrite!(line, "TX {} ", hz);
    line.push(text);
    lcd.text4(8, y + 13, ferrite_ui::widgets::fit(line.as_bytes(), &UI_12, 224), &UI_12, fg, bg);
}

fn paint_row(lcd: &mut dyn Panel, y: i32, h: &Heard, sel: bool) {
    let bg = if sel { BLUE } else { BG };
    let fg = if sel {
        BLUE_FG
    } else if h.is_cq() {
        GREEN
    } else if h.snr < 0 {
        AMBER
    } else {
        TEXT
    };
    lcd.fill(0, y, 240, ROW_H - 1, bg);
    lcd.fill(0, y + ROW_H - 1, 240, 1, LINE);
    let mut line = Buf::<48>::new();
    let mut dt = [0u8; 4];
    ft8::dt_text(h.dt, &mut dt);
    line.push(&dt);
    line.push(b" ");
    let sn = h.snr.clamp(-99, 99);
    line.push(if sn < 0 { b"-" } else { b"+" });
    let a = sn.unsigned_abs();
    if a < 10 {
        line.push(b"0");
    }
    let _ = uwrite!(line, "{} {} ", a, h.hz);
    line.push(h.text());
    lcd.text4(8, y + 13, ferrite_ui::widgets::fit(line.as_bytes(), &UI_12, 224), &UI_12, fg, bg);
}

impl View for Ft8 {
    fn name(self) -> &'static str {
        "FT8"
    }

    fn title(self, _: &App, b: &mut Buf<10>) {
        b.set(b"FT8");
    }

    fn own_arrows(self) -> bool {
        true
    }

    fn key(self, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
        on_key(self, app, e, st.data());
    }

    fn knob(self, app: &mut App, d: i32, st: &impl ChannelStore) {
        on_knob(self, app, d, st.data());
    }

    fn ptt(self, _app: &mut App, _down: bool) {}

    fn render(self, app: &mut App, lcd: &mut impl Panel, cx: &Cx<impl ChannelStore>) {
        draw(self, app, lcd, cx.live, cx.store.data());
    }

    fn hints(self, _: &App) -> Hints {
        Hints::new(&[(ARROWS_LR, "Band"), ("#", "Mode"), ("*", "Win/SB")])
    }
}
