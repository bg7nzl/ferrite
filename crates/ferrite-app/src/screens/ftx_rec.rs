//! Persistent FT8 QSO records screen: newest-first list and 9-field detail view.

use super::lists::{mhz_text, Cursor, Txt};
use super::shared::*;
use super::{Cx, Hints, View};
use crate::chan::ChannelStore;
use crate::keys::{KeyEvent, Press};
use crate::{App, Screen};
use ferrite_core::ftx_qso::{band_id, FtxQso, LogMode, NO_RST};
use ferrite_core::keys::Key;
use ferrite_ui::assets::*;
use ferrite_ui::gfx::*;
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ufmt::uwrite;

const ROWS: u16 = 6;
const ROW_H: i32 = 38;
const LIST_Y: i32 = 46;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FtxRecords {
    pub cur: Cursor,
    pub detail: bool,
}

impl FtxRecords {
    pub const fn new() -> Self {
        Self { cur: Cursor { sel: 0, top: 0 }, detail: false }
    }
}

pub fn open(_app: &mut App) -> Screen {
    Screen::FtxRecords(FtxRecords::new())
}

fn put(app: &mut App, s: FtxRecords) {
    app.screen = Screen::FtxRecords(s);
}

fn stage_label(stage: u8) -> &'static str {
    match stage {
        1 => "TX1 CQ",
        2 => "TX2 Grid",
        3 => "TX3 Report",
        4 => "TX4 R-report",
        5 => "TX5 RR73",
        6 => "TX6 73",
        _ => "?",
    }
}

fn band_name(freq: u32) -> &'static str {
    // RS-44 logs the downlink dial, 435.610–435.667 MHz. The 70 cm FT8 dials are 430.510 and 432.174.
    if (43_561_000..=43_566_700).contains(&freq) {
        return "RS-44";
    }
    match band_id(freq) {
        160 => "160m",
        80 => "80m",
        60 => "60m",
        40 => "40m",
        30 => "30m",
        20 => "20m",
        17 => "17m",
        15 => "15m",
        12 => "12m",
        10 => "10m",
        6 => "6m",
        2 => "2m",
        125 => "1.25m",
        70 => "70cm",
        _ => "",
    }
}

/// Format Unix UTC seconds into `YYYY-MM-DD HH:MM:SS` (Howard Hinnant's integer civil algorithm).
pub(crate) fn fmt_utc(sec: u32, out: &mut Buf<24>) {
    out.clear();
    let days = (sec / 86_400) as i64 + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = (days - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = (y + i64::from(m <= 2)) as u32;
    let tod = sec % 86_400;
    let hh = tod / 3_600;
    let mm = (tod % 3_600) / 60;
    let ss = tod % 60;
    let _ = uwrite!(
        out,
        "{}-{}{}-{}{} {}{}:{}{}:{}{}",
        y,
        m / 10,
        m % 10,
        d / 10,
        d % 10,
        hh / 10,
        hh % 10,
        mm / 10,
        mm % 10,
        ss / 10,
        ss % 10
    );
}

fn fmt_short_utc(sec: u32, out: &mut Buf<16>) {
    let mut full = Buf::<24>::new();
    fmt_utc(sec, &mut full);
    out.clear();
    // "YYYY-MM-DD HH:MM:SS" -> "MM-DD HH:MM"
    let b = full.as_bytes();
    if b.len() >= 16 {
        out.push(&b[5..16]);
    }
}

fn fmt_rst(v: i8, out: &mut Buf<12>) {
    out.clear();
    if v == NO_RST {
        out.set(b"--");
        return;
    }
    out.push(if v < 0 { b"-" } else { b"+" });
    let a = v.unsigned_abs();
    if a < 10 {
        out.push(b"0");
    }
    let _ = uwrite!(out, "{}", a);
}

fn fmt_grid(g: [u8; 4], out: &mut Buf<8>) {
    out.clear();
    if g == [0; 4] {
        out.set(b"--");
    } else {
        out.push(&g);
    }
}

fn on_key(s: FtxRecords, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
    use Press::*;
    let n = st.data().ftx_qsos();
    match (e.key, e.press) {
        (Key::Up | Key::Down, Short | Repeat) if !s.detail => {
            on_knob(s, app, if e.key == Key::Up { -1 } else { 1 }, st);
        }
        (Key::Left | Key::Right, Short | Repeat) if s.detail && n > 0 => {
            let d = if e.key == Key::Left { -1 } else { 1 };
            let cur = s.cur.step(d, n, ROWS, &|_| true);
            put(app, FtxRecords { cur, ..s });
        }
        (Key::Menu, Short) if !s.detail && n > 0 => {
            put(app, FtxRecords { detail: true, ..s });
        }
        (Key::Exit, Short) => {
            if s.detail {
                put(app, FtxRecords { detail: false, ..s });
            } else {
                app.back();
            }
        }
        _ => {}
    }
}

fn on_knob(s: FtxRecords, app: &mut App, d: i32, st: &impl ChannelStore) {
    let n = st.data().ftx_qsos();
    if n == 0 {
        return;
    }
    let cur = s.cur.step(d, n, ROWS, &|_| true);
    put(app, FtxRecords { cur, ..s });
}

fn draw(s: FtxRecords, app: &mut App, lcd: &mut impl Panel, st: &impl ChannelStore) {
    app.page(lcd, s.detail);
    let data = st.data();
    let n = data.ftx_qsos();
    let ver = data.version();
    if s.detail {
        let rec = data.ftx_qso(s.cur.sel);
        if app.dirty(R_ROW, Mix::new().h(&true).h(&s.cur.sel).h(&n).h(&ver).get()) {
            draw_detail(lcd, rec);
        }
        return;
    }
    if app.dirty(R_TOP, Mix::new().h(&false).h(&n).get()) {
        lcd.fill(0, 20, 240, 26, BG);
        let mut h = Buf::<24>::new();
        let _ = uwrite!(h, "FTX Records ({})", n);
        lcd.text4(8, 38, h.as_bytes(), &UI_14, TEXT, BG);
        lcd.fill(0, 45, 240, 1, LINE);
    }
    if app.dirty(R_ROW, Mix::new().h(&false).h(&s.cur.sel).h(&s.cur.top).h(&n).h(&ver).get()) {
        draw_list(lcd, s, data, n);
    }
}

fn draw_list(lcd: &mut dyn Panel, s: FtxRecords, data: &dyn crate::data::Data, n: u16) {
    if n == 0 {
        lcd.fill(0, LIST_Y, 240, ROW_H * ROWS as i32, BG);
        let t = b"No QSO records";
        let x = (240 - text4_width(t, &UI_12)) / 2;
        lcd.text4(x, LIST_Y + 24, t, &UI_12, SUB, BG);
        return;
    }
    for row in 0..ROWS {
        let y = LIST_Y + row as i32 * ROW_H;
        let i = s.cur.top.saturating_add(row);
        if i >= n {
            lcd.fill(0, y, 240, ROW_H, BG);
            continue;
        }
        let Some(rec) = data.ftx_qso(i) else {
            lcd.fill(0, y, 240, ROW_H, BG);
            continue;
        };
        let sel = i == s.cur.sel;
        let bg = if sel { BLUE } else { BG };
        let fg = if sel { BLUE_FG } else { TEXT };
        let sub = if sel { BLUE_FG } else { SUB };
        lcd.fill(0, y, 240, ROW_H - 1, bg);
        lcd.fill(0, y + ROW_H - 1, 240, 1, LINE);

        // Top line: peer_call + band on left, TXn stage on right.
        let mut l1 = Buf::<24>::new();
        l1.push(rec.peer_call.as_bytes());
        let bn = band_name(rec.freq);
        if !bn.is_empty() {
            l1.push(b" ");
            l1.push(bn.as_bytes());
        }
        lcd.text4(8, y + 15, l1.as_bytes(), &UI_14, fg, bg);

        let mut st = Buf::<8>::new();
        let _ = uwrite!(st, "TX{}", rec.stage);
        if rec.doubtful {
            st.push(b"*");
        }
        let sc = if sel {
            BLUE_FG
        } else if rec.doubtful {
            AMBER
        } else {
            GREEN
        };
        let sw = text4_width(st.as_bytes(), &UI_12);
        lcd.text4(232 - sw, y + 15, st.as_bytes(), &UI_12, sc, bg);

        // Second line: S:.. R:.. on left, start MM-DD HH:MM on right.
        let mut rs = Buf::<12>::new();
        let mut rr = Buf::<12>::new();
        fmt_rst(rec.rst_sent, &mut rs);
        fmt_rst(rec.rst_rcvd, &mut rr);
        let mut l2 = Buf::<28>::new();
        let _ = uwrite!(l2, "S:{} R:{}", Txt(rs.as_bytes()), Txt(rr.as_bytes()));
        lcd.text4(8, y + 32, l2.as_bytes(), &UI_12, sub, bg);

        let mut tm = Buf::<16>::new();
        fmt_short_utc(rec.start_time, &mut tm);
        let tw = text4_width(tm.as_bytes(), &UI_12);
        lcd.text4(232 - tw, y + 32, tm.as_bytes(), &UI_12, sub, bg);
    }
}

/// `FT8`, `FT4`, a reserved nibble `2..=14`, or nothing for an old record (`15`).
fn push_mode(mode: LogMode, out: &mut Buf<4>) {
    out.clear();
    match mode.nibble() {
        0 => out.set(b"FT8"),
        1 => out.set(b"FT4"),
        15 => {}
        n => {
            let _ = uwrite!(out, "{}", n);
        }
    }
}

fn draw_detail(lcd: &mut dyn Panel, rec: Option<FtxQso>) {
    lcd.fill(0, 20, 240, 260, BG);
    let Some(r) = rec else {
        lcd.text4(8, 48, b"Record missing", &UI_12, SUB, BG);
        return;
    };
    let mut head = Buf::<28>::new();
    head.push(r.peer_call.as_bytes());
    head.push(if r.doubtful { b" (Unfinished)" } else { b" (Confirmed)" });
    lcd.text4(8, 36, head.as_bytes(), &UI_14, if r.doubtful { AMBER } else { GREEN }, BG);

    let mut f = Buf::<16>::new();
    mhz_text(r.freq, &mut f);
    let mut mode = Buf::<4>::new();
    push_mode(r.mode, &mut mode);
    let mut sub = Buf::<40>::new();
    if mode.as_bytes().is_empty() {
        let _ = uwrite!(sub, "{} MHz  TX {} Hz", Txt(f.as_bytes()), r.tx_hz);
    } else {
        let _ = uwrite!(sub, "{}  {} MHz  TX {} Hz", Txt(mode.as_bytes()), Txt(f.as_bytes()), r.tx_hz);
    }
    lcd.text4(8, 52, sub.as_bytes(), &UI_12, SUB, BG);
    lcd.fill(0, 58, 240, 1, LINE);

    let mut start = Buf::<24>::new();
    let mut end = Buf::<24>::new();
    fmt_utc(r.start_time, &mut start);
    fmt_utc(r.end_time, &mut end);
    let mut rs = Buf::<12>::new();
    let mut rr = Buf::<12>::new();
    fmt_rst(r.rst_sent, &mut rs);
    fmt_rst(r.rst_rcvd, &mut rr);
    let mut mg = Buf::<8>::new();
    let mut pg = Buf::<8>::new();
    fmt_grid(r.my_grid, &mut mg);
    fmt_grid(r.peer_grid, &mut pg);

    let rows: [(&[u8], &[u8]); 9] = [
        (b"Start", start.as_bytes()),
        (b"End", end.as_bytes()),
        (b"My call", r.my_call.as_bytes()),
        (b"Peer", r.peer_call.as_bytes()),
        (b"Stage", stage_label(r.stage).as_bytes()),
        (b"RST sent", rs.as_bytes()),
        (b"RST rcvd", rr.as_bytes()),
        (b"My grid", mg.as_bytes()),
        (b"Peer grid", pg.as_bytes()),
    ];
    for (i, (k, v)) in rows.iter().enumerate() {
        let y = 76 + i as i32 * 22;
        lcd.text4(8, y, k, &UI_12, SUB, BG);
        let vw = text4_width(v, &UI_12);
        lcd.text4(232 - vw, y, v, &UI_12, TEXT, BG);
        lcd.fill(8, y + 5, 224, 1, LINE);
    }
}

impl View for FtxRecords {
    fn name(self) -> &'static str {
        "FTX Records"
    }

    fn title(self, _: &App, b: &mut Buf<10>) {
        b.set(b"FTX LOG");
    }

    fn own_arrows(self) -> bool {
        self.detail
    }

    fn key(self, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
        on_key(self, app, e, st);
    }

    fn knob(self, app: &mut App, d: i32, st: &impl ChannelStore) {
        on_knob(self, app, d, st);
    }

    fn ptt(self, _app: &mut App, _down: bool) {}

    fn render(self, app: &mut App, lcd: &mut impl Panel, cx: &Cx<impl ChannelStore>) {
        draw(self, app, lcd, cx.store);
    }

    fn hints(self, _: &App) -> Hints {
        if self.detail {
            Hints::new(&[(ARROWS_LR, "Prev/Next"), ("BACK", "List")])
        } else {
            Hints::new(&[("OK", "Detail"), ("BACK", "Settings")])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::band_name;

    #[test]
    fn rs44_downlink_is_not_labelled_70cm() {
        assert_eq!(band_name(43_217_400), "70cm");
        assert_eq!(band_name(43_051_000), "70cm");
        assert_eq!(band_name(43_561_000), "RS-44");
        assert_eq!(band_name(43_564_000), "RS-44");
        assert_eq!(band_name(43_566_700), "RS-44");
    }
}
