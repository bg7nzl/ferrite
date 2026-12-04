//! FT8 monitor, `ft8d`-aligned QSO control, and settings page (MENU 0 3 9).
//!
//! - `PTT1` (`PTT_A`): toggle CQ Even/Odd matching the current slot's parity (Auto → RES, 12 repeats).
//! - `PTT2` (`PTT_B`): cycle Auto level (`OFF → RES → FULL → PRE → OFF`).
//! - Short `OK`: select highlighted decoded row to start a manual sticky QSO (`on_user_message`).
//! - Long `OK`: open FT8 settings (`Grid`, `TX offset`, `Hold offset`, `Power`, `Records`).

use super::lists::{mhz_text, Cursor};
use super::opts::OPTS_ROW_H;
use super::shared::*;
use super::text::TextFor;
use super::{Cx, Hints, View};
use crate::chan::ChannelStore;
use crate::ft8::{self, Heard, Item};
use crate::keys::{KeyEvent, Press};
use crate::{App, Screen};
use ferrite_core::ft8qso::{parse_rx_text, TX_DELTA_MAX_HZ, TX_DELTA_MIN_HZ};
use ferrite_core::keys::{Key, PTT_A, PTT_B};
use ferrite_core::msg::{Ft8Mode, RadioCmd};
use ferrite_ui::assets::*;
use ferrite_ui::gfx::*;
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ufmt::uwrite;

/// Waterfall strip between the 15 s bar (`y = 44..48`) and the decoded list.
const WF_Y: i32 = 48;
const WF_H: i32 = 32;
/// Rows of the decoded list (`12 × 18 = 216 px`, `y = 80..296`, above `HINT_Y = 300`).
const ROWS: u16 = 12;
const ROW_H: i32 = 18;
const LIST_Y: i32 = 80;

/// `ft8d`-aligned row colours (`ft8.html` / `MainScreen.kt`).
const BG_TX: u16 = rgb565(0x3B, 0x30, 0x10);
const BG_TO_ME: u16 = rgb565(0x16, 0x4A, 0x22);
const BG_WK_CALL: u16 = rgb565(0x1E, 0x88, 0xE5);
const BG_WK_GRID: u16 = rgb565(0x2E, 0x7D, 0x32);
const BG_WK_NEW: u16 = rgb565(0x7B, 0x1F, 0xA2);
const BG_SLOT_ODD: u16 = rgb565(0x16, 0x1B, 0x26);
const WHITE: u16 = rgb565(0xFF, 0xFF, 0xFF);

const OPT_ROWS: [(&str, &str); 5] = [
    ("Grid", "4-char locator, or blank for GPS"),
    ("TX offset", "Base audio tone (100-2600 Hz)"),
    ("Hold offset", "Off follows reply; On holds TX Hz"),
    ("Power", "Low, Mid or High on 18 MHz and up"),
    ("Records", "Saved FT8 QSO log"),
];

/// TX-9 names for [`crate::settings::Settings::ft8_power`].
const POWER_NAMES: [&str; 3] = ["Low", "Mid", "High"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ft8 {
    /// Index into [`ft8::BANDS`]. 20 m until ◀▶ moves it.
    pub band: u8,
    pub mode: Ft8Mode,
    pub lsb: bool,
    /// Index into [`ft8::windows`] for the current mode.
    pub win: u8,
    pub seq: u8,
    /// Last UTC slot (`unix / 15`) the screen has seen.
    pub slot: u32,
    /// `slot` has been recorded, so the next change is a boundary.
    pub primed: bool,
    /// An FT8 frame was launched in `slot` and has not yet finished or been cancelled.
    pub tx: bool,
    /// `0` = live monitor; `1..=5` = FT8 settings page row (fills the struct's alignment pad: 16 B total).
    pub opt: u8,
    pub cur: Cursor,
}

impl Ft8 {
    pub const fn new() -> Self {
        Self {
            band: ft8::BAND_DEFAULT,
            mode: Ft8Mode::Stream,
            lsb: false,
            win: ft8::WIDE_DEFAULT,
            seq: 1,
            slot: 0,
            primed: false,
            tx: false,
            opt: 0,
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

/// `PTT1` (`PTT_A`) toggles CQ Even/Odd for the current slot parity; `PTT2` (`PTT_B`) cycles Auto `OFF/RES/FULL/PRE`.
pub(crate) fn on_ptt(s: Ft8, app: &mut App, ptt: u8, down: bool, data: &dyn crate::data::Data) {
    if !down || s.opt != 0 || app.qmenu.is_some() || app.remote_tx_refused() {
        return;
    }
    match ptt {
        PTT_A => ft8::on_ptt_a(s, app, data),
        PTT_B => ft8::on_ptt_b(app, data),
        _ => {}
    }
}

fn on_key(s: Ft8, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
    use Press::*;
    let data = st.data();
    if s.opt != 0 {
        on_opt_key(s, app, e, st);
        return;
    }
    match (e.key, e.press) {
        (Key::Up | Key::Down, Short | Repeat) => on_knob(s, app, if e.key == Key::Up { -1 } else { 1 }, data),
        (Key::Left | Key::Right, Short | Repeat) => {
            if s.tx {
                app.out.push(RadioCmd::Ft8Tx { elapsed_ms: 0, audio_hz: 0, power: 0 });
            }
            if let Some(live) = data.ft8() {
                live.cancel_all();
            }
            let d = if e.key == Key::Left { -1 } else { 1 };
            let band = (s.band as i32 + d).rem_euclid(ft8::BANDS.len() as i32) as u8;
            // Every band starts on USB. The decoder slot resets with the dial.
            put(app, Ft8 { band, lsb: false, tx: false, ..s });
            ft8::bump_seq(app, data);
            ft8::retitle(app, data);
            send_rx(app);
        }
        (Key::Menu, Short) => {
            ft8::on_click_row(s, app, data);
        }
        (Key::Hash, Short) => {
            let mode = match s.mode {
                Ft8Mode::Stream => Ft8Mode::Wide,
                Ft8Mode::Wide => Ft8Mode::Zoom,
                Ft8Mode::Zoom => Ft8Mode::Stream,
            };
            let win = match mode {
                Ft8Mode::Stream => s.win,
                other => ft8::window_default(other),
            };
            put(app, Ft8 { mode, win, ..s });
            ft8::bump_seq(app, data);
        }
        (Key::Star, Short) => {
            if s.mode == Ft8Mode::Stream {
                app.show_toast(b"FT8", b"Full band", false);
            } else {
                let n = ft8::windows(s.mode).len() as u8;
                let win = (s.win + 1) % n;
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
                if !s.tx {
                    live.cancel_all();
                }
            }
            put(app, Ft8 { cur: Cursor::default(), ..s });
            ft8::bump_seq(app, data);
        }
        (Key::Exit, Short) => {
            if s.tx {
                app.out.push(RadioCmd::Ft8Tx { elapsed_ms: 0, audio_hz: 0, power: 0 });
                if let Some(live) = data.ft8() {
                    live.cancel_all();
                }
                put(app, Ft8 { tx: false, ..s });
                ft8::bump_seq(app, data);
            } else if data.ft8().is_some_and(|l| l.has_pending_or_target()) {
                if let Some(live) = data.ft8() {
                    live.cancel_all();
                }
                app.show_toast(b"FT8", b"Stopped", false);
            } else {
                app.back();
            }
        }
        _ => {}
    }
}

fn on_opt_key(s: Ft8, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
    use Press::*;
    let n = OPT_ROWS.len() as u8;
    match (e.key, e.press) {
        (Key::Up, Short | Repeat) => put(app, Ft8 { opt: if s.opt > 1 { s.opt - 1 } else { n }, ..s }),
        (Key::Down, Short | Repeat) => put(app, Ft8 { opt: if s.opt < n { s.opt + 1 } else { 1 }, ..s }),
        (Key::Left | Key::Right, Short | Repeat) => {
            opt_step(app, s.opt, if e.key == Key::Right { 1 } else { -1 });
        }
        (Key::Digit(0), Short) => {
            put(app, Ft8 { opt: 0, ..s });
            app.open(super::nav::Dest::Advanced);
        }
        (Key::Digit(d), Short) if d >= 1 && d <= n => put(app, Ft8 { opt: d, ..s }),
        (Key::Hash, Short) => match s.opt {
            1 => {
                app.set.ft8_grid = crate::settings::Text::EMPTY;
                app.show_toast(b"FT8 grid", b"Auto (GPS)", false);
            }
            2 => app.set.ft8_tx_hz = 1500,
            3 => app.set.ft8_hold_tx = false,
            4 => app.set.ft8_power = 0,
            _ => {}
        },
        (Key::Menu, Short) => match s.opt {
            1 => {
                app.text = TextFor::GridFt8.current(app, st);
                app.open_screen(Screen::Text(super::text::Text::new(TextFor::GridFt8)));
            }
            2 => opt_step(app, 2, 1),
            3 => app.set.ft8_hold_tx = !app.set.ft8_hold_tx,
            4 => opt_step(app, 4, 1),
            5 => {
                let next = super::ft8_rec::open(app);
                app.open_screen(next);
            }
            _ => {}
        },
        (Key::Exit, Short) => put(app, Ft8 { opt: 0, ..s }),
        _ => {}
    }
}

fn opt_step(app: &mut App, row: u8, d: i32) {
    match row {
        2 => {
            let v = (i32::from(app.set.ft8_tx_hz) + d * 50).clamp(i32::from(TX_DELTA_MIN_HZ), i32::from(TX_DELTA_MAX_HZ));
            app.set.ft8_tx_hz = v as u16;
        }
        3 => app.set.ft8_hold_tx = !app.set.ft8_hold_tx,
        4 => {
            let n = POWER_NAMES.len() as i32;
            app.set.ft8_power = (i32::from(app.set.ft8_power.min(2)) + d).rem_euclid(n) as u8;
        }
        _ => {}
    }
}

fn on_knob(s: Ft8, app: &mut App, d: i32, data: &dyn crate::data::Data) {
    if s.opt != 0 {
        let n = OPT_ROWS.len() as i32;
        let next = ((s.opt as i32 - 1 + d).rem_euclid(n) + 1) as u8;
        put(app, Ft8 { opt: next, ..s });
        return;
    }
    let n = data.ft8().map_or(0, |l| l.len());
    if n == 0 {
        return;
    }
    let cur = s.cur.step(d, n, ROWS, &|_| true);
    put(app, Ft8 { cur, ..s });
}

fn draw(s: Ft8, app: &mut App, lcd: &mut impl Panel, cx_live: &ferrite_core::msg::LiveAll, data: &dyn crate::data::Data) {
    // Monitor (false) and settings (true) are the two pages; moving `s.opt` within 1..=5 must NOT clear the page.
    app.page(lcd, s.opt != 0);
    if s.opt != 0 {
        draw_opts(s, app, lcd, data);
        return;
    }
    let (freq, name) = ft8::band(s.band);
    let clock = app.sat_now().is_some();
    let (sec, _) = ft8::utc_clock(app, data);
    let slot_s = if clock { (sec % 15) as u8 } else { 0 };
    let tx_on = s.tx || ft8::tx_live(cx_live);
    let live = data.ft8();
    let n = live.map_or(0, |l| l.len());
    let ver = live.map_or(0, |l| l.version());
    let mode = s.mode as u8;
    let patch = ft8::patch_pct(cx_live);
    let rssi = ft8::rssi(cx_live);
    let auto_lvl = live.map_or(0u8, |l| l.auto_level() as u8);
    if app.dirty(
        R_TOP,
        Mix::new()
            .h(&s.band)
            .h(&mode)
            .h(&s.lsb)
            .h(&s.win)
            .h(&patch)
            .h(&rssi)
            .h(&tx_on)
            .h(&auto_lvl)
            .h(&ver)
            .get(),
    ) {
        draw_head(lcd, s, freq, name, cx_live, live, tx_on);
    }
    if app.dirty(R_NOTE, Mix::new().h(&slot_s).h(&tx_on).get()) {
        paint_bar(lcd, slot_s, tx_on);
    }
    if app.dirty(R_LINE, 1) {
        lcd.fill(0, WF_Y, 240, WF_H, BLACK);
    }
    if app.dirty(R_ROW, Mix::new().h(&s.cur.sel).h(&s.cur.top).h(&n).h(&ver).h(&clock).get()) {
        draw_rows(lcd, s, app, live, n, clock);
    }
}

#[inline(never)]
fn draw_opts(s: Ft8, app: &mut App, lcd: &mut dyn Panel, data: &dyn crate::data::Data) {
    let qso_n = data.ft8_qsos();
    let mut vals = [Buf::<16>::new(); OPT_ROWS.len()];
    // Row 1: Grid
    if !app.set.ft8_grid.is_empty() {
        vals[0].set(app.set.ft8_grid.as_bytes());
    } else if let Some(g) = ft8::effective_grid4(app, data) {
        vals[0].push(b"Auto ");
        vals[0].push(&g);
    } else {
        vals[0].set(b"None");
    }
    // Row 2: TX offset
    let _ = uwrite!(vals[1], "{} Hz", app.set.ft8_tx_hz);
    // Row 3: Hold offset
    vals[2].set(if app.set.ft8_hold_tx { b"On" } else { b"Off" });
    // Row 4: Power
    vals[3].set(POWER_NAMES[app.set.ft8_power as usize % POWER_NAMES.len()].as_bytes());
    // Row 5: Records count
    let _ = uwrite!(vals[4], "{}", qso_n);

    // Draw rows directly (zero off-screen band buffer on the main stack while FT8 DSP runs every 8 ms).
    let sel = s.opt.saturating_sub(1);
    for i in 0..OPT_ROWS.len() {
        let selected = i as u8 == sel;
        let label = OPT_ROWS[i].0.as_bytes();
        let val = vals[i].as_bytes();
        if app.dirty(R_ROW + i, Mix::new().h(&selected).h(&label).h(&val).get()) {
            draw_opt_row(lcd, 23 + OPTS_ROW_H * i as i32, i as u8 + 1, label, val, selected);
        }
    }
    let full_i = OPT_ROWS.len();
    if app.dirty(R_ROW + full_i, Mix::new().h(&0u8).get()) {
        draw_opt_row(lcd, 23 + OPTS_ROW_H * full_i as i32, 0, b"Full menu", b">", false);
    }
    let help = OPT_ROWS[sel as usize % OPT_ROWS.len()].1;
    let y = super::opts::opts_help_y(OPT_ROWS.len());
    if app.dirty(R_HELP, Mix::new().h(&s.opt).get()) {
        lcd.fill(0, y, 240, 56, BG);
        lcd.fill(8, y, 224, 1, LINE);
        lcd.text4(8, y + 18, b"FT8 SETTINGS", &UI_12, BLUE, BG);
        lcd.text4(8, y + 36, help.as_bytes(), &UI_12, SUB, BG);
    }
}

fn draw_opt_row(lcd: &mut dyn Panel, y: i32, num: u8, name: &[u8], val: &[u8], sel: bool) {
    let bg = if sel { BLUE } else { BG };
    let fg = if sel { BLUE_FG } else { TEXT };
    let sub = if sel { BLUE_FG } else { SUB };
    let base = y + OPTS_ROW_H / 2 + 6;
    lcd.fill(0, y, 240, OPTS_ROW_H - 1, bg);
    lcd.fill(0, y + OPTS_ROW_H - 1, 240, 1, LINE);
    let digit = [b'0' + (num % 10)];
    lcd.text4(9, base, &digit, &UI_14, sub, bg);
    lcd.text4(26, base, name, &UI_14, fg, bg);
    let vw = text4_width(val, &UI_14);
    lcd.text4(232 - vw, base, val, &UI_14, sub, bg);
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

fn draw_head(
    lcd: &mut dyn Panel,
    s: Ft8,
    freq: u32,
    name: &str,
    live_all: &ferrite_core::msg::LiveAll,
    live: Option<&ft8::Ft8Live>,
    tx: bool,
) {
    lcd.fill(0, 20, 240, 24, BG);
    let mut left = Buf::<28>::new();
    let mut armed = false;
    if let Some(pct) = ft8::patch_pct(live_all) {
        let _ = uwrite!(left, "Patch {}%", pct);
    } else {
        let mut f = Buf::<16>::new();
        mhz_text(freq, &mut f);
        left.push(f.as_bytes());
        left.push(b" ");
        left.push(name.as_bytes());
        if tx {
            left.push(b" TX");
        } else {
            let mut arm = Buf::<16>::new();
            if live.is_some_and(|l| l.arm_badge(&mut arm)) {
                left.push(b" ");
                left.push(arm.as_bytes());
                armed = true;
            } else if let Some(rssi) = ft8::rssi(live_all) {
                let _ = uwrite!(left, " {}", rssi as i32);
            }
        }
    }
    let badge = badge(s, live);
    let bw = text4_width(badge.as_bytes(), &UI_12);
    let lc = if tx { RED } else if armed { AMBER } else { TEXT };
    lcd.text4(8, 36, ferrite_ui::widgets::fit(left.as_bytes(), &UI_12, 220 - bw), &UI_12, lc, BG);
    lcd.text4(232 - bw, 36, badge.as_bytes(), &UI_12, BLUE, BG);
}

fn badge(s: Ft8, live: Option<&ft8::Ft8Live>) -> Buf<16> {
    let mut b = Buf::new();
    match s.mode {
        Ft8Mode::Stream => b.set(b"STRM"),
        Ft8Mode::Wide => {
            let _ = uwrite!(b, "W{}", ft8::center_hz(s.mode, s.win) / 100);
        }
        Ft8Mode::Zoom => {
            let _ = uwrite!(b, "Z{}", ft8::center_hz(s.mode, s.win) / 100);
        }
    }
    if let Some(l) = live {
        let lvl = l.auto_level();
        if lvl != ferrite_core::ft8qso::AutoLevel::Off {
            b.push(b" ");
            b.push(lvl.short().as_bytes());
        }
    }
    b
}

fn draw_rows(lcd: &mut dyn Panel, s: Ft8, app: &App, live: Option<&ft8::Ft8Live>, n: u16, clock: bool) {
    if n == 0 {
        lcd.fill(0, LIST_Y, 240, ROW_H * ROWS as i32, BG);
        let t: &[u8] = if clock { b"Listening..." } else { b"Waiting for clock" };
        let x = (240 - text4_width(t, &UI_12)) / 2;
        lcd.text4(x, LIST_Y + 16, t, &UI_12, SUB, BG);
        return;
    }
    let my_call = app.set.callsign.as_bytes();
    for row in 0..ROWS {
        let y = LIST_Y + row as i32 * ROW_H;
        let i = s.cur.top.saturating_add(row);
        if i >= n {
            lcd.fill(0, y, 240, ROW_H, BG);
            continue;
        }
        match live.and_then(|l| l.at(i)) {
            Some(Item::Title(text, len)) => paint_title(lcd, y, &text[..len as usize], i == s.cur.sel),
            Some(Item::Heard(h)) => paint_row(lcd, y, &h, my_call, i == s.cur.sel),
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
    let bg = if sel { BLUE } else { BG_TX };
    let fg = if sel { BLUE_FG } else { AMBER };
    lcd.fill(0, y, 240, ROW_H - 1, bg);
    if sel {
        lcd.fill(0, y, 3, ROW_H - 1, AMBER);
    }
    lcd.fill(0, y + ROW_H - 1, 240, 1, LINE);
    let mut line = Buf::<48>::new();
    let _ = uwrite!(line, "TX {} ", hz);
    line.push(text);
    lcd.text4(8, y + 13, ferrite_ui::widgets::fit(line.as_bytes(), &UI_12, 224), &UI_12, fg, bg);
}

/// `ft8d`-aligned row colours (`listTone()`) + odd/even slot stripe + call/grid/text strikethrough.
fn paint_row(lcd: &mut dyn Panel, y: i32, h: &Heard, my_call: &[u8], sel: bool) {
    let (tone_bg, tone_fg) = if h.to_me {
        (BG_TO_ME, WHITE)
    } else if h.call_worked && !h.grid_worked && h.has_grid {
        (BG_WK_CALL, WHITE)
    } else if !h.call_worked && h.grid_worked {
        (BG_WK_GRID, WHITE)
    } else if !h.call_worked && !h.grid_worked {
        (BG_WK_NEW, WHITE)
    } else {
        (if h.odd { BG_SLOT_ODD } else { BG }, SUB)
    };
    let bg = if sel { BLUE } else { tone_bg };
    let fg = if sel { BLUE_FG } else { tone_fg };
    lcd.fill(0, y, 240, ROW_H - 1, bg);
    if sel {
        // Keep a 3 px semantic colour bar on the left so the worked/to-me tone stays visible under selection.
        lcd.fill(0, y, 3, ROW_H - 1, tone_bg);
    }
    lcd.fill(0, y + ROW_H - 1, 240, 1, LINE);

    let mut prefix = Buf::<24>::new();
    let mut dt = [0u8; 4];
    ft8::dt_text(h.dt, &mut dt);
    prefix.push(&dt);
    prefix.push(b" ");
    let sn = h.snr.clamp(-99, 99);
    prefix.push(if sn < 0 { b"-" } else { b"+" });
    let a = sn.unsigned_abs();
    if a < 10 {
        prefix.push(b"0");
    }
    let _ = uwrite!(prefix, "{} {} ", a, h.hz);

    let mut line = Buf::<48>::new();
    line.push(prefix.as_bytes());
    let text_off = line.len();
    line.push(h.text());
    let fitted = ferrite_ui::widgets::fit(line.as_bytes(), &UI_12, 224);
    lcd.text4(8, y + 13, fitted, &UI_12, fg, bg);

    // Draw horizontal strikethroughs matching `ft8.html` (`both` = whole text, `call_worked` = call, `grid_worked` = grid).
    let both = h.call_worked && h.grid_worked;
    let y_mid = y + 9;
    if fitted.len() > text_off {
        let text_x = 8 + text4_width(&fitted[..text_off], &UI_12);
        let vis_text = &fitted[text_off..];
        if both {
            let w = text4_width(vis_text, &UI_12);
            if w > 0 {
                lcd.fill(text_x, y_mid, w, 1, fg);
            }
        } else if h.call_worked || h.grid_worked {
            let meta = parse_rx_text(my_call, h.text(), h.snr, h.hz);
            if h.call_worked && !meta.call_de.is_empty() {
                strike_token(lcd, text_x, y_mid, vis_text, meta.call_de.as_bytes(), fg);
            }
            if h.grid_worked && meta.has_grid {
                strike_token(lcd, text_x, y_mid, vis_text, &meta.grid, fg);
            }
        }
    }
}

fn strike_token(lcd: &mut dyn Panel, base_x: i32, y_mid: i32, vis_text: &[u8], tok: &[u8], fg: u16) {
    if tok.is_empty() || vis_text.len() < tok.len() {
        return;
    }
    let mut i = 0usize;
    while i < vis_text.len() {
        while i < vis_text.len() && vis_text[i] == b' ' {
            i += 1;
        }
        let start = i;
        while i < vis_text.len() && vis_text[i] != b' ' {
            i += 1;
        }
        let word = &vis_text[start..i];
        let bare = if word.len() >= 2 && word[0] == b'<' && word[word.len() - 1] == b'>' {
            &word[1..word.len() - 1]
        } else {
            word
        };
        if ferrite_core::ft8qso::ieq(bare, tok) {
            let x0 = base_x + text4_width(&vis_text[..start], &UI_12);
            let w = text4_width(word, &UI_12);
            if w > 0 {
                lcd.fill(x0, y_mid, w, 1, fg);
            }
            return;
        }
    }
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

    /// MENU-25: hold OK opens FT8 settings (`opt = 1`) unless transmitting.
    fn options(self, app: &mut App) -> bool {
        if self.opt != 0 {
            return true;
        }
        if self.tx {
            app.show_toast(b"FT8", b"In progress", false);
            return true;
        }
        put(app, Ft8 { opt: 1, ..self });
        true
    }

    fn key(self, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
        on_key(self, app, e, st);
    }

    fn knob(self, app: &mut App, d: i32, st: &impl ChannelStore) {
        on_knob(self, app, d, st.data());
    }

    fn ptt(self, _app: &mut App, _down: bool) {}

    fn render(self, app: &mut App, lcd: &mut impl Panel, cx: &Cx<impl ChannelStore>) {
        draw(self, app, lcd, cx.live, cx.store.data());
    }

    fn hints(self, _: &App) -> Hints {
        if self.opt != 0 {
            Hints::new(&[("OK", "Edit"), ("#", "Reset"), ("BACK", "Close")])
        } else {
            Hints::new(&[(ARROWS_LR, "Band"), ("OK", "Reply/Set"), ("*", "Win/SB")])
        }
    }
}
