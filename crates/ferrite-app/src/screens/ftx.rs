//! FT8 monitor, `ft8d`-aligned QSO control, and settings page (MENU 0 4 1).
//!
//! - `PTT1` (`PTT_A`): toggle CQ Even/Odd matching the current slot's parity (Auto → RES, 12 repeats).
//! - `PTT2` (`PTT_B`): cycle Auto level (`OFF → RES → FULL → PRE → OFF`).
//! - Short `OK`: select highlighted decoded row to start a manual sticky QSO (`on_user_message`).
//! - Long `OK`: open FT8 settings (`Grid`, `TX offset`, `Hold offset`, `Power`, `Records`, `Mode`, `QSO mode`, `RS44 XIT`,
//!   `Modulation`).
//! - Long `A/B/C` on RS-44's decoded list: hear our own free-text echo and correct RS44 XIT. Ignored on the ground and on the map.

use super::lists::{mhz_text, Cursor};
use super::shared::*;
use super::text::TextFor;
use super::{Cx, Hints, View};
use crate::chan::ChannelStore;
use crate::ftx::{self, FtxOp, Heard, Item};
use crate::keys::{KeyEvent, Press};
use crate::settings::QsoMode;
use crate::{App, Screen};
use ferrite_core::ftx_qso::{parse_rx_text, FtxProp, TX_DELTA_MAX_HZ, TX_DELTA_MIN_HZ};
use ferrite_core::keys::{Key, PTT_A, PTT_B};
use ferrite_core::msg::{FtxMode, FtxProto, RadioCmd};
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

const OPT_ROWS: [(&str, &str); 9] = [
    ("Grid", "4-char locator, or blank for GPS"),
    ("TX offset", "Base audio tone (100-2600 Hz)"),
    ("Hold offset", "Off follows reply; On holds TX Hz"),
    ("Power", "Low, Mid or High on 18 MHz and up"),
    ("Records", "Saved FTX QSO log"),
    ("Mode", "FT8, FT4 or SAT at the next slot"),
    ("QSO mode", "Stateless per reply; State keeps QSO"),
    ("RS44 XIT", "Uplink trim, step 0.1 kHz"),
    ("Modulation", "FSK, GFSK-1 or GFSK-2"),
];

/// TX-9 names for [`crate::settings::Settings::ftx_power`].
const POWER_NAMES: [&str; 3] = ["Low", "Mid", "High"];
/// [`crate::settings::Settings::ftx_shape`] names: the carrier steps to each tone, or it stays put and the tones
/// are a Gaussian-smoothed offset from it (the `b = 1.0` and `b = 2.0` pulses).
const SHAPE_NAMES: [&str; 3] = ["FSK", "GFSK-1", "GFSK-2"];
/// The settings page's row height: nine rows and the help under them stay above the hint bar.
const OPT_ROW_H: i32 = 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ftx {
    /// Index into [`ftx::bands_of`] for the active mode. 20 m (or the first satellite) until ◀▶ moves it.
    pub band: u8,
    pub mode: FtxMode,
    /// SAT mode (whose air protocol is FT4). `lsb` is never set: FTX is always USB.
    pub sat: bool,
    /// Index into [`ftx::windows`] for the current mode.
    pub win: u8,
    pub seq: u8,
    /// Last UTC slot (`unix / 15`, or `slot_phase`'s 7.5 s slot for FT4) the screen has seen.
    pub slot: u32,
    /// `slot` has been recorded, so the next change is a boundary.
    pub primed: bool,
    /// An FT8 frame was launched in `slot` and has not yet finished or been cancelled.
    pub tx: bool,
    /// `0` = live monitor; `1..=9` = FT8 settings page row (the struct is 20 B: 19 B of fields and 1 B of
    /// padding, which is a phase 4 `sub: u8`'s whole budget).
    pub opt: u8,
    /// The monitor page's view (FT8MAP-1): `0` decoded list, `1` Mercator, `2` great circle. Not persisted.
    pub view: u8,
    /// Pending decoder/mode change applied only at a slot boundary. `0` = none; bits 0..3 window, bit 4 mode,
    /// bit 5 SAT, 6 = valid, 7 = FT4 (the air protocol; SAT also sets it). The active `mode` / `win` / `sat` /
    /// `ft4` stay untouched until `slot_tick()`.
    pub pending: u8,
    /// FT4 selected (active air protocol; SAT is always FT4). The settings target follows the mode; [`Ftx::new`]
    /// starts on it, so a queued switch survives leaving the screen.
    pub ft4: bool,
    pub cur: Cursor,
    /// Satellite sub-dial index (`0..profile.sub_count`, RS-44: 58). `0` is the low end (`435.610 MHz`);
    /// entering SAT resets it to the satellite's default dial (`default_sub`, standard pair `2`). Only
    /// meaningful in SAT mode.
    pub sub: u8,
}

impl Ftx {
    const PENDING_VALID: u8 = 1 << 6;
    const PENDING_SAT: u8 = 1 << 5;
    const PENDING_PROTO: u8 = 1 << 7;

    pub const fn new(op: FtxOp) -> Self {
        Self {
            band: ftx::default_index_of(op),
            mode: FtxMode::Stream,
            sat: matches!(op, FtxOp::Sat),
            win: ftx::WIDE_DEFAULT,
            seq: 1,
            slot: 0,
            primed: false,
            tx: false,
            opt: 0,
            view: 0,
            pending: 0,
            ft4: !matches!(op, FtxOp::Ft8),
            cur: Cursor { sel: 0, top: 0 },
            sub: 0,
        }
    }

    /// The hardware waterfall is drawn for the decoded list only (FT8MAP-10): a map view would be covered by it.
    pub fn shows_waterfall(self) -> bool {
        self.opt == 0 && self.view == 0
    }

    /// The pending mode and window, if a change is waiting for the next slot boundary. A mode-only change
    /// is not reported here (the badge shows it separately).
    pub fn pending_mode_win(self) -> Option<(FtxMode, u8)> {
        if self.pending & Self::PENDING_VALID == 0 {
            return None;
        }
        let win = self.pending & 0x0F;
        let mode = mode_from_bits((self.pending >> 4) & 0x01);
        if mode == self.mode && (mode == FtxMode::Stream || win == self.win) {
            None
        } else {
            Some((mode, win))
        }
    }

    /// The pending operating mode, if it differs from the active one.
    pub fn pending_op(self) -> Option<FtxOp> {
        if self.pending & Self::PENDING_VALID == 0 {
            return None;
        }
        let op = pending_bits_op(self.pending);
        if op == self.op() {
            None
        } else {
            Some(op)
        }
    }

    /// The active operating mode.
    pub fn op(self) -> FtxOp {
        if self.sat {
            FtxOp::Sat
        } else if self.ft4 {
            FtxOp::Ft4
        } else {
            FtxOp::Ft8
        }
    }

    /// The active air protocol (SAT uses FT4).
    pub fn proto(self) -> FtxProto {
        if self.ft4 {
            FtxProto::Ft4
        } else {
            FtxProto::Ft8
        }
    }

    /// Operating mode used while a change is still pending.
    pub fn effective_op(self) -> FtxOp {
        self.pending_op().unwrap_or(self.op())
    }

    /// Mode used by `◀▶` and `#` before a pending change is committed.
    pub fn effective_mode(self) -> FtxMode {
        self.pending_mode_win().map_or(self.mode, |(m, _)| m)
    }

    /// Window used by `◀▶` before a pending change is committed.
    pub fn effective_win(self) -> u8 {
        self.pending_mode_win().map_or(self.win, |(_, w)| w)
    }

    /// Set a pending change, or clear it when it would equal the active state.
    pub fn set_pending(&mut self, mode: FtxMode, win: u8) {
        let op = self.effective_op();
        self.set_pending_full(mode, win, op);
    }

    /// Set a pending mode, window and operating mode together.
    pub fn set_pending_full(&mut self, mode: FtxMode, win: u8, op: FtxOp) {
        if mode == self.mode && (mode == FtxMode::Stream || win == self.win) && op == self.op() {
            self.pending = 0;
        } else {
            let proto_bit = if op == FtxOp::Ft8 { 0 } else { Self::PENDING_PROTO };
            let sat_bit = if op == FtxOp::Sat { Self::PENDING_SAT } else { 0 };
            self.pending = (win & 0x0F)
                | (((mode as u8) & 0x01) << 4)
                | Self::PENDING_VALID
                | proto_bit
                | sat_bit;
        }
    }
}

fn pending_bits_op(pending: u8) -> FtxOp {
    if pending & Ftx::PENDING_SAT != 0 {
        FtxOp::Sat
    } else if pending & Ftx::PENDING_PROTO != 0 {
        FtxOp::Ft4
    } else {
        FtxOp::Ft8
    }
}

/// Refused while transmitting or repeating. A running scan stops so it cannot walk the receiver off the dial.
pub fn open(app: &mut App) -> Screen {
    if app.radio.keyed.is_some() || app.radio.mode == super::activity::Mode::Xb {
        app.show_toast(b"FTX", if app.radio.keyed.is_some() { b"not keyed" } else { b"stop repeater first" }, false);
        return app.screen;
    }
    stop_scans(app);
    // The saved mode is the target: the screen opens on it, so a switch queued before the screen was left (or a
    // saved FT4 / satellite) starts on it even though the case flags were not kept. SAT resolves its NORAD id
    // into `SATS` (an unknown id falls back to the first satellite and writes it back), lands on the satellite's
    // default dial; the ground dial item is restored when it belongs to that protocol.
    let op = ftx::op_from_settings(app.set.ftx_proto, app.set.ftx_prop);
    let mut s = Ftx::new(op);
    if op == FtxOp::Sat {
        let idx = ftx::resolve_sat_index(&mut app.set.ftx_sat_name);
        s.band = idx;
        let profile = ftx::sat_profile_at(idx);
        s.sub = ftx::default_sub_for(app, profile);
    } else {
        let proto = FtxProto::from_byte(app.set.ftx_proto);
        s.band = ftx::saved_band(proto, app.set.ftx_band);
    }
    // Reopening while FTX already runs does not restart the mode (`reconcile_mode` sends the start commands only
    // on a change), so retune to the new screen's dial here. A first open from another mode retunes in
    // `start_cmds`; sending a second time then would be an extra command.
    if app.radio.mode == super::activity::Mode::Ftx {
        send_rx_screen(app, &s, None);
    }
    Screen::Ftx(s)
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
    let Some(s) = ftx::view(app) else { return };
    send_rx_screen(app, &s, None);
}

/// [`send_rx`] when the caller has the store, so the tuned carrier reaches `FtxLive`.
pub(crate) fn send_rx_with(app: &mut App, data: &dyn crate::data::Data) {
    let Some(s) = ftx::view(app) else { return };
    send_rx_screen(app, &s, Some(data));
}

/// Retune FT8 receive to `s`'s dial and sideband when FT8 mode is running.
fn send_rx_screen(app: &mut App, s: &Ftx, data: Option<&dyn crate::data::Data>) {
    if app.radio.mode != super::activity::Mode::Ftx || ftx::is_sat(s) {
        return; // the satellite item is Mode::Off: SatZif + SatRx drive the receiver, never FtxRx
    }
    let freq = ftx::rx_freq(s);
    app.out.push(RadioCmd::FtxRx { freq, lsb: false });
    if let Some(d) = data {
        if let Some(l) = d.ftx() {
            if freq != 0 {
                l.set_rx_carrier_hz(freq.saturating_mul(10));
            }
        }
    }
    app.radio.lease_at = app.now();
}

fn put(app: &mut App, s: Ftx) {
    app.screen = Screen::Ftx(s);
}

/// `PTT1` (`PTT_A`) toggles CQ Even/Odd for the current slot parity; `PTT2` (`PTT_B`) cycles Auto `OFF/RES/FULL/PRE`
/// on the ground/Stateless, or holds the pulsed carrier on RS-44 in State.
/// `held_before`: the key was already held before this down (a bounce or PC auto-repeat of the same press).
pub(crate) fn on_ptt(s: Ftx, app: &mut App, ptt: u8, down: bool, held_before: bool, data: &dyn crate::data::Data) {
    if !down {
        if ptt == PTT_B {
            ftx::carrier_ptt_up(app, data);
        }
        return;
    }
    if s.opt != 0 || app.qmenu.is_some() || app.remote_tx_refused() {
        return;
    }
    match ptt {
        PTT_A => ftx::on_ptt_a(s, app, data),
        PTT_B => {
            if data.ftx().is_some_and(|l| l.carrier_active()) {
                return;
            }
            if ftx::carrier_eligible(&s, data) {
                // A repeated down while PTT2 is still held is the same press: never re-arm a Hold (including
                // after a cancelled session whose record is gone), cancel it, or restart the session.
                if held_before {
                    return;
                }
                ftx::carrier_ptt_down(app, data);
            } else {
                ftx::on_ptt_b(app, data);
            }
        }
        _ => {}
    }
}

fn on_key(s: Ftx, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
    use Press::*;
    let data = st.data();
    if s.opt != 0 {
        on_opt_key(s, app, e, st);
        return;
    }
    match (e.key, e.press) {
        (Key::Slot, Short) => put(app, Ftx { view: (s.view + 1) % 3, ..s }),
        (Key::Slot, Long) if s.opt == 0 && s.view == 0 && ftx::is_sat(&s) => ftx::start_xit_scan(s, app, data),
        (Key::Up | Key::Down, Short | Repeat) if s.view != 0 => {}
        (Key::Up | Key::Down, Short | Repeat) => move_cursor(s, app, if e.key == Key::Up { -1 } else { 1 }, data),
        (Key::Left | Key::Right, Short | Repeat) => step_window(s, app, if e.key == Key::Left { -1 } else { 1 }, data),
        (Key::Menu, Short) if s.view != 0 => put(app, Ftx { view: 0, ..s }),
        (Key::Menu, Short) => {
            ftx::on_click_row(s, app, data);
        }
        (Key::Hash, Short) => step_mode(s, app),
        // RS-44's arrows walk the 1 kHz sub-dial. `*` walks the NRRW window instead.
        (Key::Star, Short) if ftx::is_sat(&s) && s.effective_mode() == FtxMode::Narrow => step_listen_window(s, app, 1),
        (Key::Digit(0), Short) => {
            if s.tx {
                app.show_toast(b"FTX", b"In progress", false);
                return;
            }
            if let Some(live) = data.ftx() {
                live.clear();
                ftx::restore_xit(app, live.cancel_all());
            }
            if let Some(r) = data.ftx_recent() {
                r.clear();
            }
            put(app, Ftx { cur: Cursor::default(), ..s });
            ftx::bump_seq(app);
        }
        (Key::Exit, Short) => {
            if s.tx {
                if ftx::is_sat(&s) {
                    app.out.push(RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
                } else {
                    app.out.push(RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
                }
                if let Some(live) = data.ftx() {
                    ftx::restore_xit(app, live.cancel_all());
                }
                put(app, Ftx { tx: false, ..s });
                ftx::bump_seq(app);
            } else if data.ftx().is_some_and(|l| l.scan_on() || l.has_pending_or_target()) {
                if let Some(live) = data.ftx() {
                    if live.in_flight() && ftx::is_sat(&s) {
                        app.out.push(RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
                    }
                    ftx::restore_xit(app, live.cancel_all());
                }
                put(app, Ftx { tx: false, ..s });
                app.show_toast(b"FTX", b"Stopped", false);
            } else {
                ftx::sat_release(app, data);
                app.back();
            }
        }
        _ => {}
    }
}

/// Apply a pending mode, window and operating mode. Called at a slot boundary.
/// A mode switch resets the selected item to the new mode's default (20 m for FT8/FT4, first satellite for SAT).
pub(crate) fn apply_pending(s: &mut Ftx) {
    if s.pending & Ftx::PENDING_VALID == 0 {
        return;
    }
    let was = s.op();
    s.mode = mode_from_bits((s.pending >> 4) & 0x01);
    s.win = s.pending & 0x0F;
    s.sat = s.pending & Ftx::PENDING_SAT != 0;
    s.ft4 = s.sat || s.pending & Ftx::PENDING_PROTO != 0;
    s.pending = 0;
    if s.op() != was {
        s.band = ftx::default_index_of(s.op());
    }
}

/// Commit a pending decoder mode and window now. A pending operating-mode change stays queued for the next
/// slot, so a knob turn keeps walking the mode that is on the air.
fn apply_listen_pending(s: &mut Ftx) {
    if s.pending & Ftx::PENDING_VALID == 0 {
        return;
    }
    let op = pending_bits_op(s.pending);
    let keep_op = op != s.op();
    s.mode = mode_from_bits((s.pending >> 4) & 0x01);
    s.win = s.pending & 0x0F;
    if keep_op {
        s.set_pending_full(s.mode, s.win, op);
    } else {
        s.pending = 0;
    }
}

/// Write the target operating mode into the settings record at once.
fn write_target(app: &mut App, op: FtxOp) {
    match op {
        FtxOp::Ft8 => {
            app.set.ftx_proto = 0;
            app.set.ftx_prop = FtxProp::Terrestrial.byte();
        }
        FtxOp::Ft4 => {
            app.set.ftx_proto = 1;
            app.set.ftx_prop = FtxProp::Terrestrial.byte();
        }
        FtxOp::Sat => {
            app.set.ftx_proto = 1;
            app.set.ftx_prop = FtxProp::Satellite.byte();
            ftx::resolve_sat_index(&mut app.set.ftx_sat_name);
        }
    }
}

/// Cycle the pending operating mode (`FT8 -> FT4 -> SAT -> FT8`). `d` is `+1` for ▶ / OK and `-1` for ◀. The
/// change waits for the next slot boundary, like the decoder mode and window; the settings record is written
/// at once as the target, so a screen left and reopened before the boundary starts on it.
fn cycle_mode_pending(s: Ftx, app: &mut App, d: i32) {
    let cur = match s.effective_op() {
        FtxOp::Ft8 => 0i32,
        FtxOp::Ft4 => 1,
        FtxOp::Sat => 2,
    };
    let op = match (cur + d).rem_euclid(3) {
        0 => FtxOp::Ft8,
        1 => FtxOp::Ft4,
        _ => FtxOp::Sat,
    };
    let mut next = s;
    next.set_pending_full(s.effective_mode(), s.effective_win(), op);
    write_target(app, op);
    put(app, next);
}

/// The `QSO mode` row (7): `◀▶` and OK flip State ↔ Stateless at once, through the one entry
/// [`ftx::set_qso_mode`]. `#` resets it to State, the default.
fn toggle_qso_mode(app: &mut App, data: &dyn crate::data::Data) {
    let mode = match QsoMode::from_byte(app.set.ftx_qso_mode) {
        QsoMode::State => QsoMode::Stateless,
        QsoMode::Stateless => QsoMode::State,
    };
    ftx::set_qso_mode(app, data, mode);
}

/// `▲▼`: move the decoded-list cursor (the knob no longer does this on FT8).
fn move_cursor(s: Ftx, app: &mut App, d: i32, data: &dyn crate::data::Data) {
    let n = data.ftx().map_or(0, |l| l.len());
    if n == 0 {
        return;
    }
    let cur = s.cur.step(d, n, ROWS, &|_| true);
    put(app, Ftx { cur, ..s });
}

/// The knob on the monitor page: next/previous preset dial of the active mode's table. FT8 and FT4 walk their
/// ground tables (FT4's 2 m wraps to 80 m); SAT switches satellites only (with one satellite the turn leaves it
/// unchanged) and never leaves the satellite.
fn step_band(mut s: Ftx, app: &mut App, d: i32, data: &dyn crate::data::Data) {
    if ftx::carrier_cancel(app, data) {
        if let Screen::Ftx(cur) = app.screen {
            s = cur;
        }
    }
    if s.tx {
        app.show_toast(b"FTX", b"In progress", false);
        return;
    }
    // A band change restarts decoding, so a pending window lands now. The mode change still waits for the
    // slot: this turn walks the table of the mode that is on the air.
    let before = s;
    apply_listen_pending(&mut s);
    let op = s.op();
    let n = ftx::bands_of(op).len() as i32;
    let band = (i32::from(s.band) + d).rem_euclid(n) as u8;
    if op == FtxOp::Sat && band == s.band {
        // One satellite: the turn changes neither item nor sub. Only a pending window the turn landed does
        // anything.
        if s != before {
            put(app, s);
            ftx::bump_seq(app);
        }
        return;
    }
    if let Some(live) = data.ftx() {
        ftx::restore_xit(app, live.cancel_all());
        live.reset_tx_feedback();
    }
    s.band = band;
    if op == FtxOp::Sat {
        // Satellite switch: save the star, land its default dial, clear attributions and ask the link to
        // retune while keeping its owner. Never write the ground `ftx_band` preference.
        let profile = ftx::sat_profile_at(band);
        app.set.ftx_sat_name = profile.norad;
        s.sub = ftx::default_sub_for(app, profile);
        if let Some(live) = data.ftx() {
            live.sat_clear_ring();
            live.clear_retune_slot();
            live.set_sat_tuned_sub(crate::ftx::SAT_SUB_NONE);
        }
    } else {
        app.set.ftx_band = ftx::encode_band(s.proto(), s.band);
    }
    put(app, Ftx { tx: false, ..s });
    ftx::bump_seq(app);
    ftx::retitle(app, data);
    send_rx_with(app, data);
}

/// `◀▶`: in SAT step the current satellite's 1 kHz sub-dial (`0..sub_count`, wrapping both ends and following
/// key repeat). On the ground, NRRW steps its 800 Hz window; STRM is the whole passband.
fn step_window(mut s: Ftx, app: &mut App, d: i32, data: &dyn crate::data::Data) {
    if ftx::carrier_cancel(app, data) {
        if let Screen::Ftx(cur) = app.screen {
            s = cur;
        }
    }
    if let Some(profile) = ftx::sat_profile(&s) {
        let n = i32::from(profile.sub_count);
        if n > 0 {
            let sub = (i32::from(s.sub) + d).rem_euclid(n) as u8;
            put(app, Ftx { sub, ..s });
            ftx::retitle(app, data);
        }
        return;
    }
    step_listen_window(s, app, d);
}

/// Move the pending NRRW window. STRM has no window, on the ground or in SAT.
fn step_listen_window(s: Ftx, app: &mut App, d: i32) {
    let mode = s.effective_mode();
    if mode != FtxMode::Narrow {
        app.show_toast(b"FTX", b"Full band", false);
        return;
    }
    let n = ftx::windows(mode).len() as i32;
    let win = (i32::from(s.effective_win()) + d).rem_euclid(n) as u8;
    let mut next = s;
    next.set_pending(mode, win);
    put(app, next);
}

/// `#`: STRM and NRRW, for FT8, FT4 and SAT. It takes effect at the next slot boundary.
fn step_mode(s: Ftx, app: &mut App) {
    let mode = match s.effective_mode() {
        FtxMode::Stream => FtxMode::Narrow,
        FtxMode::Narrow => FtxMode::Stream,
    };
    let mut next = s;
    next.set_pending(mode, s.effective_win());
    put(app, next);
}

fn mode_from_bits(bits: u8) -> FtxMode {
    if bits == FtxMode::Narrow as u8 {
        FtxMode::Narrow
    } else {
        FtxMode::Stream
    }
}

fn on_opt_key(s: Ftx, app: &mut App, e: KeyEvent, st: &impl ChannelStore) {
    use Press::*;
    let n = OPT_ROWS.len() as u8;
    match (e.key, e.press) {
        (Key::Up, Short | Repeat) => put(app, Ftx { opt: if s.opt > 1 { s.opt - 1 } else { n }, ..s }),
        (Key::Down, Short | Repeat) => put(app, Ftx { opt: if s.opt < n { s.opt + 1 } else { 1 }, ..s }),
        (Key::Left | Key::Right, Short) if s.opt == 6 => cycle_mode_pending(s, app, if e.key == Key::Right { 1 } else { -1 }),
        (Key::Left | Key::Right, Short) if s.opt == 7 => toggle_qso_mode(app, st.data()),
        (Key::Left | Key::Right, Short | Repeat) => opt_step(app, s.opt, if e.key == Key::Right { 1 } else { -1 }),
        (Key::Digit(d), Short) if d >= 1 && d <= n => put(app, Ftx { opt: d, ..s }),
        (Key::Hash, Short) => match s.opt {
            1 => {
                app.set.ftx_grid = crate::settings::Text::EMPTY;
                app.show_toast(b"FTX grid", b"Auto (GPS)", false);
            }
            2 => app.set.ftx_tx_hz = 1500,
            3 => app.set.ftx_hold_tx = false,
            4 => app.set.ftx_power = 0,
            6 => {
                let mut next = s;
                next.set_pending_full(s.effective_mode(), s.effective_win(), FtxOp::Ft8);
                write_target(app, FtxOp::Ft8); // # resets the saved target to FT8 (ground) too
                put(app, next);
            }
            7 => ftx::set_qso_mode(app, st.data(), QsoMode::State), // # resets the QSO mode to State (T3-01)
            8 => app.set.ftx_rs44_xit = 0,
            9 => app.set.ftx_shape = 0, // # resets the modulation to FSK
            _ => {}
        },
        (Key::Menu, Short) => match s.opt {
            1 => {
                app.text = TextFor::GridFtx.current(app, st);
                app.open_screen(Screen::Text(super::text::Text::new(TextFor::GridFtx)));
            }
            2 => opt_step(app, 2, 1),
            3 => app.set.ftx_hold_tx = !app.set.ftx_hold_tx,
            4 => opt_step(app, 4, 1),
            5 => {
                let next = super::ftx_rec::open(app);
                app.open_screen(next);
            }
            6 => cycle_mode_pending(s, app, 1),
            7 => toggle_qso_mode(app, st.data()),
            8 => opt_step(app, 8, 1),
            9 => opt_step(app, 9, 1),
            _ => {}
        },
        (Key::Exit, Short) => put(app, Ftx { opt: 0, ..s }),
        _ => {}
    }
}

fn opt_step(app: &mut App, row: u8, d: i32) {
    match row {
        2 => {
            let v = (i32::from(app.set.ftx_tx_hz) + d * 50).clamp(i32::from(TX_DELTA_MIN_HZ), i32::from(TX_DELTA_MAX_HZ));
            app.set.ftx_tx_hz = v as u16;
        }
        3 => app.set.ftx_hold_tx = !app.set.ftx_hold_tx,
        4 => {
            let n = POWER_NAMES.len() as i32;
            app.set.ftx_power = (i32::from(app.set.ftx_power.min(2)) + d).rem_euclid(n) as u8;
        }
        8 => {
            let v = i32::from(app.set.ftx_rs44_xit) + d;
            app.set.ftx_rs44_xit = v.clamp(-100, 100) as i16;
        }
        9 => {
            let n = SHAPE_NAMES.len() as i32;
            app.set.ftx_shape = (i32::from(app.set.ftx_shape.min(2)) + d).rem_euclid(n) as u8;
        }
        _ => {}
    }
}

fn on_knob(s: Ftx, app: &mut App, d: i32, data: &dyn crate::data::Data) {
    if s.opt != 0 {
        let n = OPT_ROWS.len() as i32;
        let next = ((s.opt as i32 - 1 + d).rem_euclid(n) + 1) as u8;
        put(app, Ftx { opt: next, ..s });
        return;
    }
    step_band(s, app, d, data);
}

fn draw(s: Ftx, app: &mut App, lcd: &mut impl Panel, cx_live: &ferrite_core::msg::LiveAll, data: &dyn crate::data::Data) {
    // Monitor (false) and settings (true) are the two pages; moving `s.opt` within 1..=9 must NOT clear the page.
    let cleared = app.page(lcd, s.opt != 0);
    if s.opt != 0 {
        draw_opts(s, app, lcd, data);
        return;
    }
    let freq = ftx::rx_freq(&s);
    let name = ftx::band_label(&s);
    let clock = app.utc_ms_now();
    // The bar is 15 whole units in both protocols: FT8's 15 s slots, FT4's 7.5 s slots in half seconds.
    let slot_s = match clock {
        None => 0,
        Some(utc_ms) if s.ft4 => (u32::from(ferrite_core::ftx_ft4::slot_phase(utc_ms).elapsed_ms) / 500) as u8,
        Some(utc_ms) => ((utc_ms / 1000) % 15) as u8,
    };
    let clock = clock.is_some();
    let tx_on = s.tx || ftx::tx_live(cx_live);
    let live = data.ftx();
    let n = live.map_or(0, |l| l.len());
    let ver = live.map_or(0, |l| l.version());
    let mode = s.mode as u8;
    let ft4 = s.ft4 as u8;
    let patch = ftx::patch_pct(cx_live);
    let rssi = ftx::rssi(cx_live);
    let auto_lvl = live.map_or(0u8, |l| l.auto_level() as u8);
    let sat = sat_head(app, &s);
    if app.dirty(
        R_TOP,
        Mix::new()
            .h(&s.band)
            .h(&s.sub)
            .h(&mode)
            .h(&s.sat)
            .h(&s.win)
            .h(&s.pending)
            .h(&ft4)
            .h(&patch)
            .h(&rssi)
            .h(&tx_on)
            .h(&auto_lvl)
            .h(&ver)
            .h(&sat.map(|h| h.left))
            .h(&sat.and_then(|h| h.right))
            .get(),
    ) {
        draw_head(lcd, s, freq, name, cx_live, live, tx_on, sat);
    }
    if app.dirty(R_NOTE, Mix::new().h(&slot_s).h(&tx_on).get()) {
        paint_bar(lcd, slot_s, tx_on);
    }
    if s.view != 0 {
        super::ftx_map::draw(s, app, lcd, data, cleared);
        return;
    }
    // Back from a map view (or a new page): the list owns 48..300 again, and its rows must be redrawn even if
    // their hashes match what they were before the map.
    let list_mark = (Mix::new().h(&s.view).get() & 0x7FFF_FFFF) | 1;
    if app.dirty(R_MAP, list_mark) {
        lcd.fill(0, WF_Y, 240, 300 - WF_Y, BG);
        app.forget(R_LINE, 1);
        app.forget(R_ROW, 1);
        // The map's pixels went with the strap: its next draw must be whole, not a patch (FT8MAP-13).
        if let Some(m) = data.map_marks() {
            m.invalidate();
        }
    }
    if app.dirty(R_LINE, 1) {
        lcd.fill(0, WF_Y, 240, WF_H, BLACK);
    }
    let gate = sat.and_then(|h| h.right);
    if app.dirty(R_ROW, Mix::new().h(&s.cur.sel).h(&s.cur.top).h(&n).h(&ver).h(&clock).h(&gate).get()) {
        draw_rows(lcd, s, app, live, n, clock, gate);
    }
}

#[inline(never)]
fn draw_opts(s: Ftx, app: &mut App, lcd: &mut dyn Panel, data: &dyn crate::data::Data) {
    let qso_n = data.ftx_qsos();
    let mut vals = [Buf::<16>::new(); OPT_ROWS.len()];
    // Row 1: Grid
    if !app.set.ftx_grid.is_empty() {
        vals[0].set(app.set.ftx_grid.as_bytes());
    } else if let Some(g) = ftx::effective_grid4(app, data) {
        vals[0].push(b"Auto ");
        vals[0].push(&g);
    } else {
        vals[0].set(b"None");
    }
    // Row 2: TX offset
    let _ = uwrite!(vals[1], "{} Hz", app.set.ftx_tx_hz);
    // Row 3: Hold offset
    vals[2].set(if app.set.ftx_hold_tx { b"On" } else { b"Off" });
    // Row 4: Power
    vals[3].set(POWER_NAMES[app.set.ftx_power as usize % POWER_NAMES.len()].as_bytes());
    // Row 5: Records count
    let _ = uwrite!(vals[4], "{}", qso_n);
    // Row 6: Mode (the value shown is the one the next slot will use)
    vals[5].set(s.effective_op().name().as_bytes());
    if s.pending_op().is_some() {
        vals[5].push(b" next");
    }
    // Row 7: QSO mode (T3-01: the setting is the mode at once). Stateless is experimental.
    vals[6].set(QsoMode::from_byte(app.set.ftx_qso_mode).name().as_bytes());
    if QsoMode::from_byte(app.set.ftx_qso_mode) == QsoMode::Stateless {
        vals[6].push(b" (Exp)");
    }
    // Row 8: RS44 XIT, 0.1 kHz steps. Positive raises the uplink.
    let xit = app.set.ftx_rs44_xit;
    if xit == 0 {
        vals[7].set(b"0.0");
    } else {
        let neg = xit < 0;
        let a = xit.unsigned_abs();
        let _ = uwrite!(vals[7], "{}{}.{}", if neg { "-" } else { "+" }, a / 10, a % 10);
    }
    // Row 9: Modulation (the setting is what the next key-up sends).
    vals[8].set(SHAPE_NAMES[app.set.ftx_shape as usize % SHAPE_NAMES.len()].as_bytes());

    // Draw rows directly (zero off-screen band buffer on the main stack while FT8 DSP runs every 8 ms).
    let sel = s.opt.saturating_sub(1);
    for i in 0..OPT_ROWS.len() {
        let selected = i as u8 == sel;
        let label = OPT_ROWS[i].0.as_bytes();
        let val = vals[i].as_bytes();
        if app.dirty(R_ROW + i, Mix::new().h(&selected).h(&label).h(&val).get()) {
            draw_opt_row(lcd, 23 + OPT_ROW_H * i as i32, OPT_ROW_H, i as u8 + 1, label, val, selected);
        }
    }
    let help = OPT_ROWS[sel as usize % OPT_ROWS.len()].1;
    // No "0 Full menu" row: the full menu would put a drawn screen over a running FT8 decoder.
    let y = (23 + OPT_ROW_H * OPT_ROWS.len() as i32 + 6).max(super::opts::OPTS_HELP_Y);
    if app.dirty(R_HELP, Mix::new().h(&s.opt).get()) {
        lcd.fill(0, y, 240, 56, BG);
        lcd.fill(8, y, 224, 1, LINE);
        lcd.text4(8, y + 18, b"FTX SETTINGS", &UI_12, BLUE, BG);
        lcd.text4(8, y + 36, help.as_bytes(), &UI_12, SUB, BG);
    }
}

fn draw_opt_row(lcd: &mut dyn Panel, y: i32, h: i32, num: u8, name: &[u8], val: &[u8], sel: bool) {
    let bg = if sel { BLUE } else { BG };
    let fg = if sel { BLUE_FG } else { TEXT };
    let sub = if sel { BLUE_FG } else { SUB };
    let base = y + h / 2 + 6;
    lcd.fill(0, y, 240, h - 1, bg);
    lcd.fill(0, y + h - 1, 240, 1, LINE);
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

/// The satellite item's status-line texts: left `RS-44 435.610` (frequency only once all gates pass) and
/// right the gate text, if any.
#[derive(Clone, Copy)]
struct SatHead {
    left: Buf<24>,
    right: Option<&'static str>,
}

fn sat_head(app: &App, s: &Ftx) -> Option<SatHead> {
    let profile = ftx::sat_profile(s)?;
    let gate = ftx::sat_gate(app, s);
    let mut left = Buf::<24>::new();
    left.push(profile.name.as_bytes());
    if gate.is_none() {
        if let Some(freq) = ftx::sat_dial(app, s) {
            left.push(b" ");
            left.push(crate::slot::mhz3(freq).as_bytes());
        }
    }
    Some(SatHead { left, right: gate })
}

fn draw_head(
    lcd: &mut dyn Panel,
    s: Ftx,
    freq: u32,
    name: &str,
    live_all: &ferrite_core::msg::LiveAll,
    live: Option<&ftx::FtxLive>,
    tx: bool,
    sat: Option<SatHead>,
) {
    lcd.fill(0, 20, 240, 24, BG);
    if let Some(h) = sat {
        let badge = badge(s, live);
        let (right, rcolor): (&[u8], u16) = match h.right {
            Some(g) => (g.as_bytes(), SUB),
            None => (badge.as_bytes(), BLUE),
        };
        let bw = text4_width(right, &UI_12);
        let lc = if tx { RED } else { TEXT };
        lcd.text4(8, 36, ferrite_ui::widgets::fit(h.left.as_bytes(), &UI_12, 220 - bw), &UI_12, lc, BG);
        lcd.text4(232 - bw, 36, right, &UI_12, rcolor, BG);
        return;
    }
    let mut left = Buf::<28>::new();
    let mut armed = false;
    if let Some(pct) = ftx::patch_pct(live_all) {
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
            } else if let Some(rssi) = ftx::rssi(live_all) {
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

fn mode_badge(b: &mut Buf<24>, mode: FtxMode, win: u8) {
    match mode {
        FtxMode::Stream => b.push(b"STRM"),
        FtxMode::Narrow => {
            let _ = uwrite!(b, "N{}", ftx::center_hz(mode, win) / 100);
        }
    }
}

fn badge(s: Ftx, live: Option<&ftx::FtxLive>) -> Buf<24> {
    let mut b = Buf::new();
    let active = s.op();
    if active == FtxOp::Ft8 {
        mode_badge(&mut b, s.mode, s.win);
    } else {
        b.push(active.name().as_bytes());
    }
    if let Some(op) = s.pending_op() {
        b.push(b">");
        b.push(op.name().as_bytes());
    } else if active != FtxOp::Ft4 {
        if let Some((mode, win)) = s.pending_mode_win() {
            b.push(b">");
            mode_badge(&mut b, mode, win);
        }
    }
    if let Some(l) = live {
        b.push(b" ");
        b.push(l.mode().name().as_bytes());
        let lvl = l.auto_level();
        if lvl != ferrite_core::ftx_qso::AutoLevel::Off {
            b.push(b" ");
            b.push(lvl.short().as_bytes());
        }
    }
    b
}

fn draw_rows(
    lcd: &mut dyn Panel,
    s: Ftx,
    app: &App,
    live: Option<&ftx::FtxLive>,
    n: u16,
    clock: bool,
    gate: Option<&'static str>,
) {
    if n == 0 {
        lcd.fill(0, LIST_Y, 240, ROW_H * ROWS as i32, BG);
        // A satellite gate means the receiver is not running. Say that, not "Listening...".
        let t: &[u8] = if let Some(g) = gate {
            g.as_bytes()
        } else if clock {
            b"Listening..."
        } else {
            b"Waiting for clock"
        };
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
            Some(Item::Heard(h)) => {
                let unknown = live.is_some_and(|l| l.row_sat(i) && l.row_sub(i) == crate::ftx_sat::SUB_UNKNOWN);
                paint_row(lcd, y, &h, my_call, i == s.cur.sel, unknown);
            }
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
fn paint_row(lcd: &mut dyn Panel, y: i32, h: &Heard, my_call: &[u8], sel: bool, unknown: bool) {
    let (tone_bg, tone_fg) = if unknown {
        (if h.odd { BG_SLOT_ODD } else { BG }, DIM)
    } else if h.to_me {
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
    ftx::dt_text(h.dt, &mut dt);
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
        if ferrite_core::ftx_qso::ieq(bare, tok) {
            let x0 = base_x + text4_width(&vis_text[..start], &UI_12);
            let w = text4_width(word, &UI_12);
            if w > 0 {
                lcd.fill(x0, y_mid, w, 1, fg);
            }
            return;
        }
    }
}

impl View for Ftx {
    fn name(self) -> &'static str {
        "FTX"
    }

    fn title(self, _: &App, b: &mut Buf<10>) {
        b.set(b"FTX");
    }

    fn own_arrows(self) -> bool {
        true
    }

    /// SIDE1 has no job on the FTX monitor for now: swallow the key (no `Monitor` command, no toast).
    fn own_side1(self) -> bool {
        true
    }

    /// MENU-25: hold OK opens FT8 settings (`opt = 1`) unless transmitting.
    fn options(self, app: &mut App) -> bool {
        if self.opt != 0 {
            return true;
        }
        if self.tx {
            app.show_toast(b"FTX", b"In progress", false);
            return true;
        }
        put(app, Ftx { opt: 1, ..self });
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
            match self.view {
                1 => Hints::new(&[("ABC", "GC"), ("Knob", "Band"), ("Hold MENU", "More")]),
                2 => Hints::new(&[("ABC", "List"), ("Knob", "Band"), ("Hold MENU", "More")]),
                _ => Hints::new(&[("ABC", "Map"), ("Knob", "Band"), ("OK", "Reply/Set")]),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_shows_active_then_pending() {
        let mut s = Ftx::new(FtxOp::Ft8);
        assert_eq!(badge(s, None).as_bytes(), b"STRM");
        s.set_pending(FtxMode::Narrow, ftx::WIDE_DEFAULT);
        assert_eq!(badge(s, None).as_bytes(), b"STRM>N12");
        s.mode = FtxMode::Narrow;
        s.win = ftx::WIDE_DEFAULT;
        s.set_pending(FtxMode::Stream, s.win);
        assert_eq!(badge(s, None).as_bytes(), b"N12>STRM");
        s.set_pending(FtxMode::Narrow, ftx::WIDE_DEFAULT);
        assert_eq!(badge(s, None).as_bytes(), b"N12");

        // Three-state mode badges: SAT active reads SAT; a pending target reads >FT8 / >FT4 / >SAT.
        let mut sat = Ftx::new(FtxOp::Sat);
        assert_eq!(badge(sat, None).as_bytes(), b"SAT");
        sat.set_pending(FtxMode::Narrow, ftx::WIDE_DEFAULT);
        assert_eq!(badge(sat, None).as_bytes(), b"SAT>N12");
        sat.set_pending_full(FtxMode::Stream, sat.win, FtxOp::Ft8);
        assert_eq!(badge(sat, None).as_bytes(), b"SAT>FT8");
        sat.set_pending_full(FtxMode::Stream, sat.win, FtxOp::Ft4);
        assert_eq!(badge(sat, None).as_bytes(), b"SAT>FT4");

        let mut ft8 = Ftx::new(FtxOp::Ft8);
        ft8.set_pending_full(FtxMode::Stream, ft8.win, FtxOp::Sat);
        assert_eq!(badge(ft8, None).as_bytes(), b"STRM>SAT");
        let mut ft4 = Ftx::new(FtxOp::Ft4);
        ft4.set_pending_full(FtxMode::Stream, ft4.win, FtxOp::Sat);
        assert_eq!(badge(ft4, None).as_bytes(), b"FT4>SAT");
        ft4.set_pending_full(FtxMode::Stream, ft4.win, FtxOp::Ft8);
        assert_eq!(badge(ft4, None).as_bytes(), b"FT4>FT8");
    }
}
