//! FT8 pure receive (MENU 0 4 1): the fixed dial, the decoder switch, and the RAM list.

use super::{store, T};
use crate::chan::ChannelStore;
use std::vec::Vec;
use crate::ftx::{self, FtxLive, FtxOp};
use crate::sample::Sample;
use crate::screens::activity::Mode;
use crate::screens::ftx::Ftx;
use crate::screens::lists::Cursor;
use crate::screens::nav::Dest;
use crate::screens::Screen;
use crate::uistate;
use ferrite_core::ftx_ft4;
use ferrite_core::ftx_qso::{CqState, CQ_MAX_REPEATS};
use ferrite_core::ftx_state::{Reply, RETRIES};
use ferrite_core::keys::{Key, PTT_A};
use ferrite_core::msg::{Device, FtxMode, FtxProto, LiveAll, ModeLive, RadioCmd, SatTxMiss};
use ferrite_core::sat::data::{Live, Prefs, SatData, State};
use ferrite_core::sat::look::{Look, Observer, Tracker, C_KM_S};
use ferrite_core::sat::pass::Pass;
use ferrite_core::sat::{Kind, Sat, Transponder};
use ferrite_ui::fb::FrameBuffer;
use ferrite_ui::gfx::{BG, GREEN, LINE, RED};
use ferrite_ui::text::Buf;

fn scr(t: &T) -> Ftx {
    match t.app.screen() {
        Screen::Ftx(s) => s,
        other => panic!("not FT8: {other:?}"),
    }
}

fn app_scr(app: &crate::App) -> Ftx {
    match app.screen() {
        Screen::Ftx(s) => s,
        other => panic!("not FT8: {other:?}"),
    }
}

fn tick_app(app: &mut crate::App, now: &mut u32, live: &LiveAll, s: &Sample, dt: u32) {
    *now += dt;
    app.tick(*now, live, s);
}

fn tap_app(app: &mut crate::App, now: &mut u32, live: &LiveAll, s: &Sample, k: Key) {
    app.key_down(k, *now, s);
    *now += 100;
    app.tick(*now, live, s);
    app.key_up(k, *now, s);
    *now += 50;
    app.tick(*now, live, s);
}

/// Hold `k` for `ms` (a tick every 10 ms), then release and tick once.
fn hold_app(app: &mut crate::App, now: &mut u32, live: &LiveAll, s: &Sample, k: Key, ms: u32) {
    app.key_down(k, *now, s);
    let end = *now + ms;
    while *now < end {
        *now += 10;
        app.tick(*now, live, s);
    }
    app.key_up(k, *now, s);
    *now += 50;
    app.tick(*now, live, s);
}

fn toast(app: &crate::App) -> Option<std::string::String> {
    app.toast.map(|x| std::string::String::from_utf8_lossy(x.body.as_bytes()).into_owned())
}

fn drain_cmds(app: &mut crate::App) -> Vec<RadioCmd> {
    let mut v = Vec::new();
    while let Some(c) = app.pop_cmd() {
        v.push(c);
    }
    v
}

/// The list row of the heard line with `text`, if it is still listed.
fn heard_index(list: &FtxLive, text: &[u8]) -> Option<u16> {
    (0..list.len()).find(|&i| matches!(list.at(i), Some(ftx::Item::Heard(h)) if h.text() == text))
}

/// The text of the newest `Item::Tx` row, if one is listed.
fn last_tx_text(list: &FtxLive) -> Option<Vec<u8>> {
    (0..list.len()).rev().find_map(|i| match list.at(i) {
        Some(ftx::Item::Tx { text, len, .. }) => Some(text[..len as usize].to_vec()),
        _ => None,
    })
}

/// Put the cursor on the heard row with `text`.
fn select_row(app: &mut crate::App, s: &Sample, text: &[u8]) {
    let idx = s.data().ftx().and_then(|l| heard_index(l, text)).expect("the heard row is listed");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { cur: Cursor { sel: idx, top: 0 }, ..f });
    }
}

/// Short OK on the heard row with `text`.
fn click_heard(app: &mut crate::App, now: &mut u32, s: &Sample, live: &LiveAll, text: &[u8]) {
    select_row(app, s, text);
    app.key_down(Key::Menu, *now, s);
    *now += 80;
    app.key_up(Key::Menu, *now, s);
    *now += 20;
    app.tick(*now, live, s);
}

/// Feed one decoded line into the FTX list at `hz` in the current slot.
fn heard_line(app: &mut crate::App, s: &Sample, text: &str, hz: u16) {
    let slot = slot_now(app, s);
        let payload = ftx::pack_ftx(text).expect("encode");
    app.ftx_heard(s, &payload, hz * 10, -8, 6, 0, slot);
}

/// Toggle the Mode row between FT8 and FT4 (or SAT -> FT8), then return to the monitor. Takes effect at the next
/// slot. The 3-state cycle's own tests press the arrows directly.
fn toggle_proto(app: &mut crate::App, now: &mut u32, live: &LiveAll, s: &Sample) {
    let key = match app_scr(app).effective_op() {
        FtxOp::Ft4 => Key::Left,
        FtxOp::Ft8 | FtxOp::Sat => Key::Right,
    };
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(app, now, live, s, key);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
}

fn cfg(t: &T) -> ferrite_core::msg::FtxDspCfg {
    t.app.ftx_dsp_cfg(&t.live, &store()).expect("FT8 decoder claimed")
}

fn slot_now(app: &crate::App, _s: &Sample) -> u32 {
    (app.utc_ms_now().unwrap_or(0) / 15_000) as u32
}

/// MENU 0 4 1 opens on 14.074 MHz USB, streaming, and claims the decoder.
#[test]
fn menu_opens_on_20m_usb_stream() {
    let mut t = T::new();
    let slot = t.freq();
    for k in [Key::Menu, Key::Digit(0), Key::Digit(4), Key::Digit(1)] {
        t.tap(k);
    }
    assert!(matches!(t.app.screen(), Screen::Ftx(_)));
    assert_eq!(t.app.radio.mode, Mode::Ftx);
    let s = scr(&t);
    assert_eq!((s.band, s.sat, s.mode, s.win), (ftx::BAND_DEFAULT, false, FtxMode::Stream, ftx::WIDE_DEFAULT));
    assert_eq!(ftx::rx_freq(&s), 1_407_400);
    let c = cfg(&t);
    assert_eq!((c.mode, c.center_hz, c.invert), (FtxMode::Stream, 1_200, false));
    assert!(t.cmds().contains(&RadioCmd::FtxRx { freq: 1_407_400, lsb: false }));
    assert_eq!(t.freq(), slot, "slot A stays where it was");
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::TuneSlot { .. } | RadioCmd::Tune(_))));
}

/// OK on the Grid row opens the editor while FT8 receive stays up. The page is drawn
/// without a band buffer; that buffer overflowed the main stack on the radio.
#[test]
fn grid_editor_opens_while_ftx_runs() {
    let mut t = T::new();
    t.open(Dest::Ftx);
    t.hold(Key::Menu);
    assert!(matches!(t.app.screen(), Screen::Ftx(s) if s.opt == 1));
    t.tap(Key::Menu);
    assert!(matches!(t.app.screen(), Screen::Text(s) if s.to == crate::screens::text::TextFor::GridFtx));
    assert_eq!(t.app.radio.mode, Mode::Ftx);
    let mut fb = FrameBuffer::new();
    t.render(&mut fb);
    let ink = (24..280).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != ferrite_ui::gfx::BG).count();
    assert!(ink > 400, "grid editor drew, ink {ink}");
}

/// The knob walks the FT8 dial frequencies and wraps. Slot A is not retuned.
#[test]
fn knob_walks_the_dial_and_wraps() {
    let mut t = T::new();
    t.open(Dest::Ftx);
    let slot = t.freq();
    let ft8 = ftx::bands(FtxProto::Ft8);
    let freq = |t: &T| ftx::rx_freq(&scr(t));
    let mut got = Vec::new();
    got.push(freq(&t));
    for _ in 0..ft8.len() {
        t.knob(1);
        let f = freq(&t);
        got.push(f);
        assert!(!scr(&t).sat && !scr(&t).ft4, "a new band stays on FT8/USB");
        assert!(t.cmds().contains(&RadioCmd::FtxRx { freq: f, lsb: false }), "{f}");
    }
    let mut expect = ft8.iter().map(|b| b.freq()).collect::<Vec<_>>();
    expect.rotate_left(ftx::BAND_DEFAULT as usize);
    expect.push(ft8[ftx::BAND_DEFAULT as usize].freq());
    assert_eq!(got, expect);
    t.knob(-1);
    assert_eq!(freq(&t), 1_013_600, "◀ from 20 m is 30 m");
    for _ in 0..ft8.len() {
        if freq(&t) == 184_000 {
            break;
        }
        t.knob(-1);
    }
    assert_eq!(freq(&t), 184_000, "◀ reaches 160 m");
    t.knob(-1);
    let last = ft8[ft8.len() - 1].freq();
    assert_eq!(freq(&t), last, "◀ from 160 m wraps to the FT8 table's last entry (70cm)");
    let cmds = t.cmds();
    assert_eq!(t.freq(), slot);
    assert!(!cmds.iter().any(|c| matches!(c, RadioCmd::TuneSlot { .. } | RadioCmd::Tune(_))));
    assert!(cmds.contains(&RadioCmd::FtxRx { freq: last, lsb: false }));
}

/// The selected dial item is saved with its protocol: leaving FTX and returning stays on it instead of the
/// protocol's default, while a switch to the other protocol still opens on that protocol's default.
#[test]
fn dial_item_survives_leaving_and_reopening() {
    let mut t = T::new();
    t.open(Dest::Ftx);
    t.knob(1);
    t.knob(1);
    let band = scr(&t).band;
    assert_eq!(band, ftx::BAND_DEFAULT + 2);
    let freq = ftx::rx_freq(&scr(&t));
    t.tap(Key::Exit);
    assert!(!matches!(t.app.screen(), Screen::Ftx(_)));
    t.cmds();
    t.open(Dest::Ftx);
    assert_eq!(scr(&t).band, band, "the FT8 dial item is restored");
    assert_eq!(ftx::rx_freq(&scr(&t)), freq);
    assert!(t.cmds().contains(&RadioCmd::FtxRx { freq, lsb: false }), "the receiver follows the restored dial");

    // Its FT8 tag does not select an FT4 item: the other protocol opens on its own 20 m default.
    t.tap(Key::Exit);
    t.app.set.ftx_proto = 1;
    t.open(Dest::Ftx);
    assert!(scr(&t).ft4);
    assert_eq!(scr(&t).band, ftx::FT4_BAND_DEFAULT);
    assert_eq!(ftx::rx_freq(&scr(&t)), 1_408_000);
    t.knob(-1);
    let ft4_band = scr(&t).band;
    assert_eq!(ft4_band, ftx::FT4_BAND_DEFAULT - 1);
    t.tap(Key::Exit);
    t.open(Dest::Ftx);
    assert_eq!(scr(&t).band, ft4_band, "the FT4 dial item is restored too");

    // A damaged saved byte falls back to the default without panicking.
    assert_eq!(ftx::saved_band(FtxProto::Ft8, 0x7f), ftx::BAND_DEFAULT);
    assert_eq!(ftx::saved_band(FtxProto::Ft4, ftx::encode_band(FtxProto::Ft8, 0)), ftx::FT4_BAND_DEFAULT);
    assert_eq!(ftx::sanitize_band(0x7f), 0);
}

/// Each ground protocol has its own table and 20 m default; a stale index falls back, never wraps. SAT has its
/// own satellite table, reached only through the mode layer.
#[test]
fn bands_are_per_protocol_and_stale_items_fall_back() {
    assert_eq!(ftx::bands(FtxProto::Ft8).len(), 19);
    assert_eq!(ftx::bands(FtxProto::Ft4).len(), 10);
    assert_eq!(ftx::bands_of(FtxOp::Ft8).len(), 19);
    assert_eq!(ftx::bands_of(FtxOp::Ft4).len(), 10);
    assert_eq!(ftx::bands_of(FtxOp::Sat), &ftx::SATS[..]);
    assert_eq!(ftx::default_index(FtxProto::Ft8), ftx::BAND_DEFAULT);
    assert_eq!(ftx::default_index(FtxProto::Ft4), ftx::FT4_BAND_DEFAULT);
    assert_eq!(ftx::default_index_of(FtxOp::Sat), 0);
    assert_eq!((ftx::item(FtxProto::Ft8, ftx::BAND_DEFAULT).freq(), ftx::item(FtxProto::Ft8, ftx::BAND_DEFAULT).label()), (1_407_400, "20m"));
    assert_eq!((ftx::item(FtxProto::Ft4, ftx::FT4_BAND_DEFAULT).freq(), ftx::item(FtxProto::Ft4, ftx::FT4_BAND_DEFAULT).label()), (1_408_000, "20m"));
    // An FT8 index that FT4 does not have is stale after a switch: the default item, not a wrapped one.
    assert_eq!(ftx::item(FtxProto::Ft4, 19).freq(), 1_408_000);
    assert_eq!(ftx::item(FtxProto::Ft4, u8::MAX).freq(), 1_408_000);
    assert_eq!(ftx::item(FtxProto::Ft8, u8::MAX).freq(), 1_407_400);
    // Every item stays in its own table; FT4 now has only its ten ground dials (no satellite).
    assert_eq!(ftx::item(FtxProto::Ft8, 18).freq(), 43_217_400);
    assert_eq!(ftx::item(FtxProto::Ft4, 9).freq(), 14_417_000);
    assert!(ftx::bands(FtxProto::Ft4).iter().all(|b| !matches!(b, crate::ftx::FtxBand::Sat(_))));
    // The mode layer reaches SAT's table; a stale satellite index falls back, never panics.
    assert!(matches!(ftx::item_of(FtxOp::Sat, 0), crate::ftx::FtxBand::Sat(p) if p.norad == 44_909));
    assert_eq!(ftx::item_of(FtxOp::Sat, 0).label(), "RS-44");
    assert_eq!(ftx::item_of(FtxOp::Sat, 99).label(), "RS-44");
}

/// A knob turn while a protocol switch is pending steps the band of the protocol that is on the air.
/// The switch itself still waits for the next slot, which lands on that protocol's 20 m default.
#[test]
fn pending_proto_knob_turn_keeps_the_active_protocol() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // this test drives the Stateless engine
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    // 10 s into the slot: a response cannot start now, so it waits for a later slot.
    app.sat_clock(Some(1_800_000_010), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert_eq!(app_scr(&app).band, ftx::BAND_DEFAULT);

    // Queue FT4, then turn the knob before the boundary: FT8 stays on the air and the band steps.
    let resp = TxResponse { tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"), ..TxResponse::EMPTY };
    ftx::schedule_tx(&mut app, sample.data(), resp, false);
    assert!(sample.data().ftx().unwrap().has_pending_or_target(), "a later-slot TX is queued");
    toggle_proto(&mut app, &mut now, &live, &sample);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft4));
    app.knob(1, now, &sample);
    now += 50;
    app.tick(now, &live, &sample);
    let s = app_scr(&app);
    assert!(!s.ft4, "FT8 stays on the air");
    assert_eq!(s.pending_op(), Some(FtxOp::Ft4), "the switch still waits for the slot");
    assert_eq!(s.band, ftx::BAND_DEFAULT + 1, "the knob steps to the next FT8 dial");
    assert_eq!(ftx::rx_freq(&s), 1_810_000);
    assert!(!sample.data().ftx().unwrap().has_pending_or_target(), "the knob path cancels the queued TX");
    assert!(drain_cmds(&mut app).contains(&RadioCmd::FtxRx { freq: 1_810_000, lsb: false }));

    // The slot applies the queued FT4 switch and lands on FT4's 20 m, not on the band the knob picked.
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let s = app_scr(&app);
    assert!(s.ft4, "FT4 starts at the boundary");
    assert_eq!(s.pending_op(), None);
    assert_eq!(s.band, ftx::FT4_BAND_DEFAULT);

    // Queue the return to FT8 and turn the other way: stay on FT4 and step one band down.
    toggle_proto(&mut app, &mut now, &live, &sample);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8));
    app.knob(-1, now, &sample);
    now += 50;
    app.tick(now, &live, &sample);
    let s = app_scr(&app);
    assert!(s.ft4, "FT4 stays on the air");
    assert_eq!(s.pending_op(), Some(FtxOp::Ft8));
    assert_eq!(s.band, ftx::FT4_BAND_DEFAULT - 1);
    assert_eq!(ftx::rx_freq(&s), 1_014_000);
    assert!(drain_cmds(&mut app).contains(&RadioCmd::FtxRx { freq: 1_014_000, lsb: false }));
}

/// `#` queues NRRW for the next slot. Until then `◀▶` says Full band. `*` does not select LSB.
#[test]
fn hash_arrows_pending_at_boundary_and_locked_usb() {
    let mut t = T::new();
    t.open(Dest::Ftx);
    assert_eq!(scr(&t).mode, FtxMode::Stream);
    assert_eq!(scr(&t).pending_mode_win(), None);
    let seq = cfg(&t).seq;

    t.tap(Key::Right);
    assert_eq!(scr(&t).pending_mode_win(), None);
    assert_eq!(cfg(&t).center_hz, 1_200);
    assert_eq!(t.app.toast.map(|x| std::string::String::from_utf8_lossy(x.body.as_bytes()).into_owned()).as_deref(), Some("Full band"));

    let before = (scr(&t).mode, scr(&t).win, scr(&t).pending_mode_win(), scr(&t).sat);
    t.tap(Key::Star);
    t.hold(Key::Star);
    assert_eq!((scr(&t).mode, scr(&t).win, scr(&t).pending_mode_win(), scr(&t).sat), before);
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::FtxRx { lsb: true, .. })));

    t.tap(Key::Hash);
    assert_eq!(scr(&t).mode, FtxMode::Stream);
    assert_eq!(scr(&t).pending_mode_win(), Some((FtxMode::Narrow, ftx::WIDE_DEFAULT)));
    assert_eq!(cfg(&t).mode, FtxMode::Stream, "the window waits for the slot");
    assert_eq!(cfg(&t).seq, seq, "queueing NRRW does not bump seq");

    t.tap(Key::Right);
    assert_eq!(scr(&t).pending_mode_win(), Some((FtxMode::Narrow, ftx::WIDE_DEFAULT + 1)));
    assert_eq!(cfg(&t).center_hz, 1_200, "the live centre stays until the slot");
}

/// Ground FT4 in STRM is the whole passband. NRRW steps the same windows as FT8.
#[test]
fn ft4_arrows_say_full_band_in_stream_and_step_nrrw() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.set.ftx_proto = 1;
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { ft4: true, mode: FtxMode::Stream, win: ftx::WIDE_DEFAULT, ..s });
    }
    for key in [Key::Left, Key::Right] {
        let before = (app_scr(&app).mode, app_scr(&app).win, app_scr(&app).pending);
        tap_app(&mut app, &mut now, &live, &sample, key);
        assert_eq!(toast(&app).as_deref(), Some("Full band"), "{key:?}");
        assert_eq!((app_scr(&app).mode, app_scr(&app).win, app_scr(&app).pending), before, "{key:?}: stream has no window");
    }
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { mode: FtxMode::Narrow, ..s });
    }
    tap_app(&mut app, &mut now, &live, &sample, Key::Right);
    assert_eq!(app_scr(&app).pending_mode_win(), Some((FtxMode::Narrow, ftx::WIDE_DEFAULT + 1)));
    let c = app.ftx_dsp_cfg(&live, &sample).expect("FT4 claimed");
    assert_eq!((c.mode, c.center_hz), (FtxMode::Narrow, 1_200), "the stepped window waits for the slot");
}

/// A real payload is unpacked into the list. 0 clears it. BACK releases the radio and the decoder.
#[test]
fn heard_lines_clear_and_back() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let mut t = 1000u32;
    let live = LiveAll::default();
    let tap = |app: &mut crate::App, t: &mut u32, k: Key| {
        app.key_down(k, *t, &s);
        *t += 100;
        app.tick(*t, &live, &s);
        app.key_up(k, *t, &s);
        *t += 50;
        app.tick(*t, &live, &s);
    };
    app.open(Dest::Ftx);
    t += 50;
    app.tick(t, &live, &s);
    app.sat_clock(Some(1_700_000_000), false, None);
        let payload = ftx::pack_ftx("CQ DX BG7NZL OL63").expect("encode");
    app.ftx_heard(&s, &payload, 14_820, 5, 13, 0, slot_now(&app, &s));
    let row = match s.data().ftx().and_then(|l| l.at(1)) {
        Some(ftx::Item::Heard(h)) => h,
        other => panic!("the decode sits under the title, got {other:?}"),
    };
    assert_eq!((row.snr, row.dt, row.hz, row.text()), (5, 5, 1482, b"CQ DX BG7NZL OL63".as_slice()));
    assert!(row.is_cq());
    app.ftx_heard(&s, &payload, 14_820, -3, 0, 0, slot_now(&app, &s));
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(2), "the same payload in this slot is one line under the title");
    assert_eq!(s.data().ftx().and_then(|l| l.at(1)).map(|r| match r {
        ftx::Item::Heard(h) => h.snr,
        _ => i8::MIN,
    }), Some(5), "a weaker copy does not replace it");
    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    // Waterfall band sits between the 15 s bar (`y = 44..48`) and the decoded list (`y = 80..296`).
    assert!((48..80).all(|y| (0..240).all(|x| fb.at(x, y) == ferrite_ui::gfx::BLACK)), "waterfall band y=48..80 is black");
    let list_ink = (80..296).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != ferrite_ui::gfx::BG).count();
    assert!(list_ink > 200, "decoded rows render below y=80");
    let green = (0..320).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) == GREEN).count();
    assert!(green > 20, "progress bar / status indicators drawn in green");
    let mut line = crate::term::cmd::Line::new();
    let mut i = 0;
    let mut saw = false;
    while uistate::line(&app, &s, &Device::default(), &live, i, &mut line) {
        let text = std::string::String::from_utf8_lossy(line.as_bytes());
        if text.contains("+0.5") && text.contains("CQ DX BG7NZL OL63") {
            saw = true;
        }
        i += 1;
    }
    assert!(saw, "the readback lists the decode with its DT");
    tap(&mut app, &mut t, Key::Digit(0));
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(1), "clear drops the decode and puts the title back");
    assert!(matches!(s.data().ftx().and_then(|l| l.at(0)), Some(ftx::Item::Title(_, _))));
    tap(&mut app, &mut t, Key::Exit);
    assert_eq!(app.screen(), Screen::Home);
    assert_eq!(app.radio.mode, Mode::Off);
    assert!(app.ftx_dsp_cfg(&live, &s).is_none(), "BACK releases the decoder");
    let mut cmds = Vec::new();
    while let Some(c) = app.pop_cmd() {
        cmds.push(c);
    }
    assert!(cmds.contains(&RadioCmd::FtxRx { freq: 0, lsb: false }), "{cmds:?}");
    // The list type is the one the radio keeps, not a second buffer.
    let _ = FtxLive::new();
}

/// PTT does not transmit. A keyed radio, or the crossband repeater, refuses to open.
#[test]
fn ptt_is_ignored_and_open_can_refuse() {
    let mut t = T::new();
    t.app.scan_mask = 1;
    t.open(Dest::Ftx);
    assert!(t.cmds().iter().any(|c| matches!(c, RadioCmd::Scan { slot: 0, on: false })), "a scan stops on the way in");
    let slot = t.freq();
    t.app.key_down(Key::PTT, t.t, &store());
    t.app.key_up(Key::PTT, t.t + 200, &store());
    assert!(matches!(t.app.screen(), Screen::Ftx(_)));
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::Transmit { on: true, .. } | RadioCmd::TxPlan { .. })));
    assert_eq!(t.freq(), slot);
    t.tap(Key::Exit);
    t.app.radio.keyed = Some(0);
    t.open(Dest::Ftx);
    assert_eq!(t.app.screen(), Screen::Home);
    t.app.radio.keyed = None;
    t.app.radio.mode = Mode::Xb;
    t.open(Dest::Ftx);
    assert_eq!(t.app.screen(), Screen::Home);
}

/// Crossing a UTC 15 s boundary bumps the decoder sequence.
#[test]
fn utc_slot_bumps_seq() {
    let mut t = T::new();
    t.app.set_now(t.t);
    t.app.sat_clock(Some(1_800_000_000), false, None);
    t.open(Dest::Ftx);
    let seq = scr(&t).seq;
    t.wait(20_000);
    assert_ne!(scr(&t).seq, seq);
}

/// No status-bar clock: a decode is dropped and the decoder stays claimed. Once the clock is set, a boot
/// 15 s boundary does not move `seq`; the next UTC boundary does, and a payload is listed.
#[test]
fn no_clock_drops_lines_and_utc_owns_the_slot() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    app.open(Dest::Ftx);
    app.tick(1_050, &live, &s);
        let payload = ftx::pack_ftx("CQ DX BG7NZL OL63").expect("encode");
    app.ftx_heard(&s, &payload, 14_820, 5, 13, 0, slot_now(&app, &s));
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(0), "no clock: the line is dropped");
    assert!(app.ftx_dsp_cfg(&live, &s).is_some(), "the decoder still runs");

    // Second 14 is still boot slot 0, so this tick does not bump. Stamp UTC 1000 (10 s into its slot).
    app.tick(14_900, &live, &s);
    app.sat_clock(Some(1_000), false, None);
    app.tick(14_950, &live, &s);
    let seq = match app.screen() {
        Screen::Ftx(v) => v.seq,
        other => panic!("not FT8: {other:?}"),
    };
    assert!(matches!(s.data().ftx().and_then(|l| l.at(0)), Some(ftx::Item::Title(_, _))), "the clock puts up a title");
    app.ftx_heard(&s, &payload, 14_820, 5, 13, 0, slot_now(&app, &s));
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(2), "a clock lists the line under the title");

    // 15_100 ms crosses the boot boundary. UTC has only moved 200 ms, still second 1000.
    app.tick(15_100, &live, &s);
    let mid = match app.screen() {
        Screen::Ftx(v) => v.seq,
        other => panic!("not FT8: {other:?}"),
    };
    assert_eq!(mid, seq, "a boot 15 s boundary does not move the slot");

    // 5.1 s after the stamp is UTC second 1005, the next 15 s boundary.
    app.tick(20_000, &live, &s);
    let end = match app.screen() {
        Screen::Ftx(v) => v.seq,
        other => panic!("not FT8: {other:?}"),
    };
    assert_ne!(end, seq, "a UTC 15 s boundary bumps seq");
}

/// Automatic transmissions pause while FT8 is open, and band/sideband keys in Low Power Mode do not start FT8 behind `reconcile_mode`.
#[test]
fn auto_tx_paused_and_lpm_does_not_leak_rx_cmd() {
    let mut t = T::new();
    assert!(!t.app.auto_tx_paused());
    t.open(Dest::Ftx);
    assert_eq!(t.app.auto_tx_pause(), Some("FTX"));
    t.app.set.lpm = 1; // Always Low Power Mode
    t.wait(100);
    assert_eq!(t.app.radio.mode, Mode::Off);
    let _ = t.cmds();
    t.knob(1);
    t.hold(Key::Star);
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::FtxRx { freq, .. } if *freq != 0)), "LPM must not emit FtxRx");
}

/// A title is the UTC second, the band and RX. While it is the last row, the next write replaces it.
/// A decoded line keeps it, and the next write is a new row underneath.
#[test]
fn titles_replace_until_a_line_then_append() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut t = 1000u32;
    let tap = |app: &mut crate::App, t: &mut u32, k: Key| {
        app.key_down(k, *t, &s);
        *t += 100;
        app.tick(*t, &live, &s);
        app.key_up(k, *t, &s);
        *t += 50;
        app.tick(*t, &live, &s);
    };
    let knob = |app: &mut crate::App, t: &mut u32, d: i8| {
        app.knob(d, *t, &s);
        *t += 100;
        app.tick(*t, &live, &s);
        *t += 50;
        app.tick(*t, &live, &s);
    };
    let text = |i: u16| -> std::string::String {
        match s.data().ftx().and_then(|l| l.at(i)) {
            Some(ftx::Item::Title(buf, n)) => std::string::String::from_utf8_lossy(&buf[..n as usize]).into_owned(),
            Some(ftx::Item::Heard(h)) => std::string::String::from_utf8_lossy(h.text()).into_owned(),
            Some(ftx::Item::Tx { text, len, .. }) => std::string::String::from_utf8_lossy(&text[..len as usize]).into_owned(),
            None => std::string::String::new(),
        }
    };
    app.open(Dest::Ftx);
    t += 50;
    app.tick(t, &live, &s);
    app.sat_clock(Some(1_700_000_000), false, None);
    t += 50;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(1));
    assert_eq!(text(0), "22:13:20 20m RX");
    let ver = s.data().ftx().map(|l| l.version()).unwrap();
    t += 200;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(1), "the same slot does not write the title again");
    assert_eq!(s.data().ftx().map(|l| l.version()), Some(ver));
    tap(&mut app, &mut t, Key::Hash);
    assert_eq!(s.data().ftx().map(|l| l.version()), Some(ver), "mode is not a title write");
    assert_eq!(text(0), "22:13:20 20m RX");

    app.sat_clock(Some(1_700_000_010), false, None);
    t += 50;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(1), "an empty title is replaced at the next slot");
    assert_eq!(text(0), "22:13:30 20m RX");

    knob(&mut app, &mut t, 1);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(1), "a band change with nothing under the title rewrites it");
    assert_eq!(text(0), "22:13:30 17m RX");

        let payload = ftx::pack_ftx("CQ DX BG7NZL OL63").expect("encode");
    app.ftx_heard(&s, &payload, 14_820, 5, 13, 0, slot_now(&app, &s));
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(2));
    assert!(matches!(s.data().ftx().and_then(|l| l.at(1)), Some(ftx::Item::Heard(_))));

    knob(&mut app, &mut t, 1);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(3), "a band change after a decode appends");
    assert_eq!(text(0), "22:13:30 17m RX");
    assert_eq!(text(2), "22:13:30 15m RX");

    app.sat_clock(Some(1_700_000_025), false, None);
    t += 50;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(3), "the newest row is still a title, so the boundary rewrites it");
    assert_eq!(text(2), "22:13:45 15m RX");
}

/// A decode that returns after `:15` still carries the slot that captured it, and is listed under that slot's
/// title rather than the new one.
#[test]
fn late_decode_stays_under_its_slot_title() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut t = 1_000u32;
    app.open(Dest::Ftx);
    app.tick(t, &live, &s);
    app.sat_clock(Some(1_700_000_000), false, None);
    t += 50;
    app.tick(t, &live, &s);

    let slot = 1_700_000_000u32 / 15;
        let first = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    let late = ftx::pack_ftx("CQ K2XYZ FN31").expect("encode");
    app.ftx_heard(&s, &first, 14_820, -5, 6, 0, slot);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(2), "title and the first decode");

    // Cross :15; the boundary title lands below the old one.
    app.sat_clock(Some(1_700_000_015), false, None);
    t += 50;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ftx().map(|l| l.len()), Some(3), "the new slot title");

    // The late decode is inserted before the new title, not after it.
    app.ftx_heard(&s, &late, 14_500, -7, 6, 0, slot);
    let list = s.data().ftx().unwrap();
    assert_eq!(list.len(), 4);
    let h = match list.at(2) {
        Some(ftx::Item::Heard(h)) => h,
        other => panic!("the late decode sits above the new title, got {other:?}"),
    };
    assert_eq!(h.slot_id, slot as u16, "the capture slot, not the return slot");
    assert_eq!(h.odd, slot & 1 != 0);
    assert_eq!(h.text(), b"CQ K2XYZ FN31");
    assert!(matches!(list.at(3), Some(ftx::Item::Title(_, _))), "the new title stays last");
}

/// A late copy of a payload already listed in an older slot updates that row; it does not append a second one.
#[test]
fn late_duplicate_updates_the_same_row() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut t = 1_000u32;
    app.open(Dest::Ftx);
    app.tick(t, &live, &s);
    app.sat_clock(Some(1_700_000_000), false, None);
    t += 50;
    app.tick(t, &live, &s);

    let slot = 1_700_000_000u32 / 15;
        let p = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    app.ftx_heard(&s, &p, 14_820, -12, 6, 0, slot);
    app.sat_clock(Some(1_700_000_015), false, None);
    t += 50;
    app.tick(t, &live, &s);
    app.ftx_heard(&s, &p, 14_820, -8, 6, 0, slot);

    let list = s.data().ftx().unwrap();
    assert_eq!(list.len(), 3, "no second copy of the late payload");
    let h = match list.at(1) {
        Some(ftx::Item::Heard(h)) => h,
        other => panic!("the older slot's row, got {other:?}"),
    };
    assert_eq!((h.slot_id, h.snr), (slot as u16, -8), "the stronger copy updates it");
}

/// DT is tenths of a second from the nominal start, 0.5 s after the slot, with a sign and one decimal.
#[test]
fn dt_is_tenths_from_the_nominal_half_second() {
    assert_eq!(ftx::dt_tenths(0, 0), -5, "the slot boundary is -0.5 s");
    assert_eq!(ftx::dt_tenths(6, 0), 0, "0.48 s rounds to +0.0");
    assert_eq!(ftx::dt_tenths(13, 0), 5, "1.04 s rounds to +0.5");
    assert_eq!(ftx::dt_tenths(-4, 0), -8, "-0.32 s rounds to -0.8");
    assert_eq!(ftx::dt_tenths(2, 320), ftx::dt_tenths(6, 0), "a late reset does not move the same signal");
    let mut b = [0u8; 4];
    ftx::dt_text(5, &mut b);
    assert_eq!(&b, b"+0.5");
    ftx::dt_text(-12, &mut b);
    assert_eq!(&b, b"-1.2");
    ftx::dt_text(0, &mut b);
    assert_eq!(&b, b"+0.0");
}

/// The list really is not inside the App, `Ftx` stays <= 20 B, and `FtxLive` (with `StatelessEngine`) stays <= 2 KB.
#[test]
fn the_list_is_not_in_the_app() {
    let n = core::mem::size_of::<crate::App>();
    std::println!(
        "App {n} B, Ftx {} B, FtxLive {} B",
        core::mem::size_of::<Ftx>(),
        core::mem::size_of::<FtxLive>()
    );
    assert_eq!(core::mem::size_of::<Screen>(), 20, "Screen stays 20 B");
    // 2464 + 8 with padding for CHANUTF's continuous name scroll (NameScroll key/start u16 -> u32), and the
    // single channel-slot scanner (to 2680); the satellite binding in the App's AprsCfg (0 5 4 4 - 0 5 4 6, 29
    // bytes), 32 with padding, to 2712; the satellite APRS activation cache SatBind (32 bytes) to 2744; the F4
    // snapshotted uplink (`key_sat_up`, 4 bytes) to 2752
    assert!(n <= 2752, "App is {n} bytes");
    assert_eq!(core::mem::size_of::<Ftx>(), 20, "the screen state stays 20 bytes");
    // Stage-5 ceiling (1856): the ELF statics end net dropped 1064 B against bac2df3a when `Rs44Live` was removed.
    assert!(core::mem::size_of::<FtxLive>() <= 1856, "FtxLive is {} bytes", core::mem::size_of::<FtxLive>());
    let _ = Buf::<4>::new();
}

/// PTT1 (`PTT_A`) requires configured callsign, toggles CQ Even/Odd by current slot parity (launches inside
/// `0..5.0 s`, schedules next same-parity slot when `>= 5.0 s`), rewrites title to `TX`, pauses DSP until
/// `13.14 s`, and `PTT2` (`PTT_B`) cycles Auto `OFF -> RES -> FULL -> PRE -> OFF`.
#[test]
fn ptt1_tx_poc_window_title_row_and_recovery() {
    use ferrite_core::ftx_qso::{AutoLevel, CqState};
    use ferrite_core::ftx_tx::{set_chunk, unpack_tone, FT8_AUDIO_HZ, FT8_PACKED_BYTES};
    use ferrite_core::keys::{PTT_A, PTT_B};

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // PTT1/PTT2 are Stateless behaviour
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;

    app.open(Dest::Ftx);
    now += 50;
    app.tick(now, &live, &s);

    // No clock yet: PTT1 refuses.
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 50, &s);
    assert_eq!(app.toast.map(|x| std::string::String::from_utf8_lossy(x.body.as_bytes()).into_owned()).as_deref(), Some("Waiting for clock"));

    // Stamp UTC 1_800_000_000 (exact 15 s even boundary: 00:00:00). Empty callsign refuses first.
    now = 2_000;
    app.tick(now, &live, &s);
    app.sat_clock(Some(1_800_000_000), false, None);
    now += 100;
    app.tick(now, &live, &s);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 50, &s);
    assert_eq!(app.toast.map(|x| std::string::String::from_utf8_lossy(x.body.as_bytes()).into_owned()).as_deref(), Some("Set callsign"));

    // Configure callsign and manual grid OL63. Still on 20 m (< 18 MHz): refuses.
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 50, &s);
    assert_eq!(app.toast.map(|x| std::string::String::from_utf8_lossy(x.body.as_bytes()).into_owned()).as_deref(), Some("Receive only here"));

    // Five steps right from 20 m: 17 m, 15 m, 12 m, 10 m, then 50.313 MHz.
    for _ in 0..5 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    while app.pop_cmd().is_some() {}

    let drain_tx_cmds = |app: &mut crate::App| -> bool {
        let mut any = false;
        while let Some(c) = app.pop_cmd() {
            if matches!(c, RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. }) {
                any = true;
            }
        }
        any
    };

    // Past 5.0 s into even slot (5_200 ms): PTT1 arms CQ EVEN for the next even slot (does not TX immediately).
    now = 2_000 + 5_200;
    app.tick(now, &live, &s);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 50, &s);
    assert!(!drain_tx_cmds(&mut app), "past 5s defers to next same-parity slot");
    assert_eq!(s.data().ftx().unwrap().cq_state().0, CqState::Even);
    assert_eq!(s.data().ftx().unwrap().auto_level(), AutoLevel::Res);

    // Pressing PTT1 again turns CQ OFF.
    app.key_down(Key::Ptt(PTT_A), now + 100, &s);
    app.key_up(Key::Ptt(PTT_A), now + 150, &s);
    assert_eq!(s.data().ftx().unwrap().cq_state().0, CqState::Off);

    // PTT2 cycles Auto: RES -> FULL -> PRE -> OFF (note PTT1 had set RES).
    app.key_down(Key::Ptt(PTT_B), now + 200, &s);
    app.key_up(Key::Ptt(PTT_B), now + 240, &s);
    assert_eq!(s.data().ftx().unwrap().auto_level(), AutoLevel::Full);
    app.key_down(Key::Ptt(PTT_B), now + 300, &s);
    app.key_up(Key::Ptt(PTT_B), now + 340, &s);
    assert_eq!(s.data().ftx().unwrap().auto_level(), AutoLevel::Pre);
    app.key_down(Key::Ptt(PTT_B), now + 400, &s);
    app.key_up(Key::Ptt(PTT_B), now + 440, &s);
    assert_eq!(s.data().ftx().unwrap().auto_level(), AutoLevel::Off);

    // Advance to the next 15 s odd slot (+15.0 s + 1.2 s = 16_200 ms -> 1_200 ms into slot).
    now = 2_000 + 16_200;
    app.tick(now, &live, &s);
    let _ = drain_tx_cmds(&mut app);

    // PTT1 inside 0..5.0 s launches CQ ODD immediately!
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 40, &s);

    let mut cmds = Vec::new();
    while let Some(c) = app.pop_cmd() {
        cmds.push(c);
    }
    let mut packed = [0u8; FT8_PACKED_BYTES];
    let mut tone_chunks = 0;
    for c in &cmds {
        if let RadioCmd::FtxTones { chunk, packed: p } = c {
            set_chunk(&mut packed, *chunk, p);
            tone_chunks += 1;
        }
    }
    assert_eq!(tone_chunks, 6);
    assert!(cmds.contains(&RadioCmd::FtxProto(0)), "plain FT8 key-up selects FT8");
    assert!(cmds.contains(&RadioCmd::FtxEmit(0)), "and FSK, the default modulation");
    assert!(cmds.contains(&RadioCmd::FtxDoppler { start_chz: 0, rate_chz_s: 0, accel_chz_s2: 0 }));
    let want_payload = ftx::pack_ftx("CQ BG7NZL OL63").unwrap();
    let want_tones = esftx::Payload::from_bytes(want_payload).unwrap().ft8_tones();
    for (i, &wt) in want_tones.iter().enumerate() {
        assert_eq!(unpack_tone(&packed, i), wt, "tone {i}");
    }
    assert!(cmds.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx: 5_031_450, confirmed: false, .. })));
    assert!(cmds.contains(&RadioCmd::FtxTx { elapsed_ms: 1_200, audio_hz: FT8_AUDIO_HZ, power: 0 }));

    // DSP claim is paused during TX; list has rewritten title to TX and added TX 1500 CQ BG7NZL OL63.
    assert!(app.ftx_dsp_cfg(&live, &s).is_none());
    let ftx_list = s.data().ftx().unwrap();
    match ftx_list.at(ftx_list.len() - 2) {
        Some(ftx::Item::Title(buf, n)) => {
            let t = std::string::String::from_utf8_lossy(&buf[..n as usize]);
            assert!(t.ends_with(" 6m TX"), "got title {t}");
        }
        other => panic!("expected TX title, got {other:?}"),
    }
    match ftx_list.at(ftx_list.len() - 1) {
        Some(ftx::Item::Tx { hz, text, len }) => {
            assert_eq!(hz, 1_500);
            assert_eq!(&text[..len as usize], b"CQ BG7NZL OL63");
        }
        other => panic!("expected TX line, got {other:?}"),
    }

    // Readback outputs `"TX 1500"` and `"CQ BG7NZL OL63"`.
    let mut line = crate::term::cmd::Line::new();
    let mut idx = 0;
    let mut saw_tx_row = false;
    while uistate::line(&app, &s, &Device::default(), &live, idx, &mut line) {
        let txt = std::string::String::from_utf8_lossy(line.as_bytes());
        if txt.contains("\"TX 1500\"") && txt.contains("\"CQ BG7NZL OL63\"") {
            saw_tx_row = true;
        }
        idx += 1;
    }
    assert!(saw_tx_row, "readback includes TX row");

    // At 13.200 s into the slot (> 13.140 s), TX clears and DSP RX resumes.
    now = 2_000 + 15_000 + 13_200;
    app.tick(now, &live, &s);
    assert!(app.ftx_dsp_cfg(&live, &s).is_some(), "DSP RX resumed after 13.14s");

    // Next 15 s boundary appends a new RX title below the TX line.
    now = 2_000 + 30_100;
    app.tick(now, &live, &s);
    match ftx_list.at(ftx_list.len() - 1) {
        Some(ftx::Item::Title(buf, n)) => {
            let t = std::string::String::from_utf8_lossy(&buf[..n as usize]);
            assert!(t.ends_with(" 6m RX"), "next slot restored RX title, got {t}");
        }
        other => panic!("expected new RX title, got {other:?}"),
    }

    // Cancel CQ, start another TX and pressing BACK cancels TX without leaving the FT8 screen.
    ftx_list.cancel_all();
    while app.pop_cmd().is_some() {}
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 40, &s);
    while app.pop_cmd().is_some() {}
    app.key_down(Key::Exit, now + 100, &s);
    app.key_up(Key::Exit, now + 150, &s);
    assert!(matches!(app.screen(), Screen::Ftx(v) if !v.tx), "BACK cancelled TX and kept FT8 screen");
    let mut cancel_cmds = Vec::new();
    while let Some(c) = app.pop_cmd() {
        cancel_cmds.push(c);
    }
    assert!(cancel_cmds.contains(&RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 }));
}

/// Long OK opens the 8-row FT8 settings page (Grid / TX offset / Hold offset / Power / Records / Protocol /
/// QSO mode / RS44 XIT), short OK selects a heard row for a sticky QSO, and `tx_done` commits the QSO to persistent Records.
#[test]
fn settings_click_qso_commit_and_records_screen() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // this test drives the Stateless engine
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    let s = Sample::new();
    let mut live = LiveAll::default();
    let mut now = 1_000u32;

    app.open(Dest::Ftx);
    app.sat_clock(Some(1_800_000_000), false, None);
    now += 100;
    app.tick(now, &live, &s);
    // Move to 10m (index 6: 28.074 MHz).
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }

    // Prime `tx_done` counter.
    live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 };
    app.tick(now, &live, &s);

    // Long OK opens FT8 settings page (`opt == 1`).
    app.key_down(Key::Menu, now, &s);
    now += 700;
    app.tick(now, &live, &s);
    app.key_up(Key::Menu, now, &s);
    assert!(matches!(app.screen(), Screen::Ftx(v) if v.opt == 1), "Long OK opens settings");

    // The FT8 settings page has no "0 Full menu": 0 is ignored, so the full menu cannot draw over a running decoder.
    app.key_down(Key::Digit(0), now + 20, &s);
    app.key_up(Key::Digit(0), now + 40, &s);
    assert!(matches!(app.screen(), Screen::Ftx(v) if v.opt == 1), "0 stays on FT8 settings");

    // Step down to TX offset (row 2) and bump +50 Hz -> 1550 Hz.
    app.key_down(Key::Down, now + 50, &s);
    app.key_up(Key::Down, now + 100, &s);
    app.key_down(Key::Right, now + 150, &s);
    app.key_up(Key::Right, now + 200, &s);
    assert_eq!(app.set.ftx_tx_hz, 1550);

    // Step down to Hold offset (row 3) and toggle On -> Off (back to Off so reply follows peer Hz).
    app.key_down(Key::Down, now + 250, &s);
    app.key_up(Key::Down, now + 300, &s);
    app.key_down(Key::Menu, now + 350, &s);
    app.key_up(Key::Menu, now + 400, &s);
    assert!(app.set.ftx_hold_tx);
    app.key_down(Key::Menu, now + 450, &s);
    app.key_up(Key::Menu, now + 500, &s);
    assert!(!app.set.ftx_hold_tx);

    // Step down to Power (row 4): Right moves Low -> Mid, # returns to Low.
    app.key_down(Key::Down, now + 510, &s);
    app.key_up(Key::Down, now + 520, &s);
    assert_eq!(app.set.ftx_power, 0);
    app.key_down(Key::Right, now + 530, &s);
    app.key_up(Key::Right, now + 540, &s);
    assert_eq!(app.set.ftx_power, 1, "Power steps Low to Mid");
    app.key_down(Key::Hash, now + 545, &s);
    app.key_up(Key::Hash, now + 548, &s);
    assert_eq!(app.set.ftx_power, 0, "# resets Power to Low");

    // Exit settings back to live monitor.
    app.key_down(Key::Exit, now + 550, &s);
    app.key_up(Key::Exit, now + 600, &s);
    assert!(matches!(app.screen(), Screen::Ftx(v) if v.opt == 0));

    // Receive `BG7NZL K1ABC -12` at 1320 Hz in even slot 0, then click OK on it!
    let p_rep = ftx::pack_ftx("BG7NZL K1ABC -12").unwrap();
    app.ftx_heard(&s, &p_rep, 13_200, -8, 6, 0, slot_now(&app, &s));
    // Advance into odd slot 1 (+15.5 s from stamp at 1_000 -> 16_500 ms, 500 ms into odd slot).
    now = 1_000 + 15_500;
    app.tick(now, &live, &s);
    // Highlight the heard row (second-to-last, above the new odd slot title).
    app.key_down(Key::Up, now + 20, &s);
    app.key_up(Key::Up, now + 40, &s);
    // Click OK -> follows peer Hz 1320 (Hold Off) and transmits `K1ABC BG7NZL R-08` immediately in odd slot!
    app.key_down(Key::Menu, now + 60, &s);
    app.key_up(Key::Menu, now + 80, &s);
    assert_eq!(app.set.ftx_tx_hz, 1320, "Hold Off follows peer audio Hz");
    assert!(matches!(app.screen(), Screen::Ftx(v) if v.tx));

    // Hardware finishes 79 symbols (`tx_done: 0 -> 1`): commits `R-08`, upserts unfinished QSO (complete=false).
    now += 13_200;
    live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1);
    let q_unfin = s.data().ftx_qso(0).unwrap();
    assert!(!q_unfin.complete);
    assert_eq!(q_unfin.peer_call.as_str(), "K1ABC");
    assert_eq!(q_unfin.rst_sent, -8);
    assert_eq!(q_unfin.rst_rcvd, -12);
    // Ground TX absolute frequency = dial (28.074 MHz) * 10 + the untruncated audio offset (1320 Hz).
    assert_eq!(q_unfin.tx_freq_hz, 28_074_000 + 1_320);
    assert_eq!(q_unfin.tx_offset_hz, 1_320);
    assert_eq!(q_unfin.rx_carrier_hz, 28_074_000);
    assert_eq!(q_unfin.rx_offset_hz, 1_320);
    assert_eq!(q_unfin.proto, FtxProto::Ft8);
    assert_eq!(q_unfin.prop, ferrite_core::ftx_qso::FtxProp::Terrestrial);
    assert_eq!(q_unfin.submode, 0);

    // Next even slot receives `BG7NZL K1ABC RR73` -> completes QSO in place (`complete=true`) on slot end!
    now = 1_000 + 30_500;
    app.tick(now, &live, &s);
    let p_rr73 = ftx::pack_ftx("BG7NZL K1ABC RR73").unwrap();
    app.ftx_heard(&s, &p_rr73, 13_200, -6, 6, 0, slot_now(&app, &s));
    now = 1_000 + 45_200;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "completed QSO updated in place");
    let q_done = s.data().ftx_qso(0).unwrap();
    assert!(q_done.complete);
    assert_eq!(q_done.stage, 5);
    assert_eq!(q_done.proto, FtxProto::Ft8);
    assert_eq!(q_done.tx_freq_hz, q_unfin.tx_freq_hz, "RX snapshot's 0 TX frequency merged with the TX snapshot");
    assert_eq!(q_done.tx_offset_hz, 1_320);
    assert_eq!(q_done.rx_carrier_hz, 28_074_000);

    // Give the record distinct protocol/propagation/submode values so the 73 patch's preservation is visible.
    let mut tagged = q_done;
    tagged.proto = FtxProto::Ft4;
    tagged.prop = ferrite_core::ftx_qso::FtxProp::Satellite;
    tagged.submode = 7;
    assert!(s.data().request(crate::data::Op::PutFtxQso(tagged)));

    // Follow-up `73` finishes on air (`tx_done: 1 -> 2`) -> bumps stage to 6!
    now += 13_200;
    live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 2 };
    app.tick(now, &live, &s);
    let q73 = s.data().ftx_qso(0).unwrap();
    assert_eq!(q73.stage, 6);
    assert_eq!(q73.tx_freq_hz, 28_074_000 + 1_320, "the 73 patch carries that frame's TX frequency");
    assert_eq!(q73.tx_offset_hz, 1_320);
    assert_eq!(q73.proto, FtxProto::Ft4, "the 73 patch keeps the record's protocol");
    assert_eq!(q73.prop, ferrite_core::ftx_qso::FtxProp::Satellite, "the 73 patch keeps the record's propagation");
    assert_eq!(q73.submode, 7, "the 73 patch keeps the record's submode");

    // Open settings -> row 5 Records -> list & detail view.
    app.key_down(Key::Menu, now + 50, &s);
    now += 750;
    app.tick(now, &live, &s);
    app.key_up(Key::Menu, now, &s);
    app.key_down(Key::Digit(5), now + 50, &s);
    app.key_up(Key::Digit(5), now + 80, &s);
    app.key_down(Key::Menu, now + 100, &s);
    app.key_up(Key::Menu, now + 130, &s);
    assert!(matches!(app.screen(), Screen::FtxRecords(r) if !r.detail));
    app.key_down(Key::Menu, now + 160, &s);
    app.key_up(Key::Menu, now + 190, &s);
    assert!(matches!(app.screen(), Screen::FtxRecords(r) if r.detail));
}

/// The Protocol row queues FT8 <-> FT4; the active protocol, the DSP config and a new `seq` all change only at
/// a slot boundary. The FT4 config uses its own mixer centre and a zero slope.
#[test]
fn proto_switch_pending_until_boundary_and_dsp_cfg() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // schedule_tx is exercised through the Stateless engine
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);

    assert!(!app_scr(&app).ft4, "the screen opens on FT8");
    let c = app.ftx_dsp_cfg(&live, &sample).expect("FT8 claimed");
    assert_eq!((c.proto, c.center_hz, c.freq_slope_c_hz_s), (FtxProto::Ft8, 1_200, 0));
    let seq = app_scr(&app).seq;

    // The Protocol row only queues FT4: active protocol and the DSP config stay FT8.
    toggle_proto(&mut app, &mut now, &live, &sample);
    let s = app_scr(&app);
    assert!(!s.ft4);
    assert_eq!(s.pending_op(), Some(FtxOp::Ft4));
    assert_eq!(app.ftx_dsp_cfg(&live, &sample).expect("still FT8").proto, FtxProto::Ft8);
    assert_eq!(app.ftx_dsp_cfg(&live, &sample).expect("still FT8").center_hz, 1_200);
    assert_eq!(app_scr(&app).seq, seq, "a pending change does not bump seq");

    // A queued TX must not survive the protocol switch at the boundary.
    let resp = TxResponse { tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"), ..TxResponse::EMPTY };
    ftx::schedule_tx(&mut app, sample.data(), resp, false);
    assert!(sample.data().ftx().unwrap().has_pending_or_target(), "a TX is queued");

    // The 15 s boundary is also a 7.5 s boundary: FT4 takes over with the bumped seq.
    while app.pop_cmd().is_some() {}
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let s = app_scr(&app);
    assert!(s.ft4);
    assert_eq!(s.pending_op(), None);
    assert_ne!(s.seq, seq);
    assert_eq!(s.band, ftx::FT4_BAND_DEFAULT, "the switch resets to FT4's 20 m default");
    assert_eq!(ftx::rx_freq(&s), 1_408_000);
    assert!(drain_cmds(&mut app).contains(&RadioCmd::FtxRx { freq: 1_408_000, lsb: false }), "the receiver retunes to the new default");
    assert!(!sample.data().ftx().unwrap().has_pending_or_target(), "the boundary path cancels the queued TX");
    let c = app.ftx_dsp_cfg(&live, &sample).expect("FT4 claimed");
    assert_eq!((c.proto, c.center_hz, c.freq_slope_c_hz_s), (FtxProto::Ft4, 1_500, 0));

    // Back to FT8 at the next 7.5 s boundary (UTC x.5 s).
    toggle_proto(&mut app, &mut now, &live, &sample);
    assert!(app_scr(&app).ft4, "FT4 stays active until the boundary");
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8));
    app.sat_clock(Some(1_800_000_022), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 600);
    let s = app_scr(&app);
    assert!(!s.ft4);
    assert_eq!(s.pending_op(), None);
    assert_eq!(s.band, ftx::BAND_DEFAULT, "back on FT8's 20 m default");
    assert_eq!(ftx::rx_freq(&s), 1_407_400);
    let c = app.ftx_dsp_cfg(&live, &sample).expect("FT8 claimed again");
    assert_eq!((c.proto, c.center_hz), (FtxProto::Ft8, 1_200));
}

/// The Protocol row writes the saved setting at once (the target) while the active protocol waits for a slot
/// boundary; leaving and reopening the screen starts on the target. `#` resets the target to FT8, and a held
/// arrow does not flip it again (only a Short press is taken). A knob turn does not apply the switch.
#[test]
fn protocol_is_a_saved_target_and_a_held_arrow_does_not_flip_it() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let on_row6 = |app: &mut crate::App| {
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
        }
    };
    let to_monitor = |app: &mut crate::App| {
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
        }
    };

    assert_eq!(app.set.ftx_proto, 0, "the screen opens on FT8");
    on_row6(&mut app);
    tap_app(&mut app, &mut now, &live, &sample, Key::Right);
    assert_eq!(app.set.ftx_proto, 1, "the target is FT4 at once");
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft4));
    assert!(!app_scr(&app).ft4, "the active protocol waits for the slot");

    // The boundary converges the active protocol on the target.
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4, "FT4 is active at the boundary");
    assert_eq!(app.set.ftx_proto, 1, "the target was already FT4");

    // # resets the target to FT8. The knob steps the FT4 band and leaves the switch queued.
    on_row6(&mut app);
    tap_app(&mut app, &mut now, &live, &sample, Key::Hash);
    assert_eq!(app.set.ftx_proto, 0, "# resets the saved protocol");
    assert!(app_scr(&app).ft4, "FT4 stays active until the change lands");
    to_monitor(&mut app);
    app.knob(1, now, &sample);
    now += 50;
    app.tick(now, &live, &sample);
    assert!(app_scr(&app).ft4, "a band change does not apply the queued protocol");
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8));
    assert_eq!(app_scr(&app).band, ftx::FT4_BAND_DEFAULT + 1);
    assert_eq!(app.set.ftx_proto, 0);

    // A held arrow repeats: if a Repeat were taken the target would flip back and forth. 5 repeats (400..800
    // ms) would leave it on FT4, so the target staying FT8 proves only a Short press is taken and the repeat is
    // not.
    on_row6(&mut app);
    app.key_down(Key::Right, now, &sample);
    for _ in 0..80 {
        now += 10;
        app.tick(now, &live, &sample);
    }
    app.key_up(Key::Right, now, &sample);
    now += 50;
    app.tick(now, &live, &sample);
    assert_eq!(app.set.ftx_proto, 0, "the repeats are not taken: the target stays FT8");
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8), "the queued return is still waiting");

    // A Short press flips it once; leaving and reopening before the boundary starts on the target.
    tap_app(&mut app, &mut now, &live, &sample, Key::Right);
    assert_eq!(app.set.ftx_proto, 1);
    to_monitor(&mut app);
    // Drop the commands still queued from the boundary switches above, so the assertion below sees only what
    // reopening produces (the stale FtxRx{1_408_000} used to pass it by accident).
    drain_cmds(&mut app);
    app.open(Dest::Ftx);
    assert!(app_scr(&app).ft4, "reopening starts on the target (FT4)");
    assert_eq!(app_scr(&app).band, ftx::FT4_BAND_DEFAULT + 1, "the active FT4 dial item is restored");
    assert_eq!(ftx::rx_freq(&app_scr(&app)), 1_810_400);
    assert_eq!(app_scr(&app).pending_op(), None);
    assert_eq!(app.set.ftx_proto, 1);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(drain_cmds(&mut app).contains(&RadioCmd::FtxRx { freq: 1_810_400, lsb: false }), "the receiver follows the target");
    assert_eq!(app.ftx_dsp_cfg(&live, &sample).expect("FT4 claimed").proto, FtxProto::Ft4);
}

/// T3-01: the `QSO mode` row (7) flips State ↔ Stateless at once through the one entry (`ftx::set_qso_mode`),
/// `#` resets it to State, and a held arrow's repeats are not taken (they land in `opt_step(7, ..)`, a no-op).
/// A frame on the air is cut when the mode changes, as Exit cuts one.
#[test]
fn qso_mode_row_persists_and_cuts_a_frame_in_flight() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let on_row7 = |app: &mut crate::App| {
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 7, ..f });
        }
    };

    assert_eq!(app.set.ftx_qso_mode, 1, "State by default");
    on_row7(&mut app);
    tap_app(&mut app, &mut now, &live, &sample, Key::Right);
    assert_eq!(app.set.ftx_qso_mode, 0, "Right: Stateless at once");
    tap_app(&mut app, &mut now, &live, &sample, Key::Left);
    assert_eq!(app.set.ftx_qso_mode, 1, "Left: State again");
    tap_app(&mut app, &mut now, &live, &sample, Key::Menu);
    assert_eq!(app.set.ftx_qso_mode, 0, "OK flips it too");
    tap_app(&mut app, &mut now, &live, &sample, Key::Hash);
    assert_eq!(app.set.ftx_qso_mode, 1, "# resets the saved QSO mode to State");

    // A held arrow repeats: if a Repeat were taken the mode would flip back and forth. 5 repeats (400..800 ms)
    // would leave it on Stateless, so State staying proves only a Short press is taken.
    on_row7(&mut app);
    app.key_down(Key::Left, now, &sample);
    for _ in 0..80 {
        now += 10;
        app.tick(now, &live, &sample);
    }
    app.key_up(Key::Left, now, &sample);
    now += 50;
    app.tick(now, &live, &sample);
    assert_eq!(app.set.ftx_qso_mode, 1, "the repeats are not taken: State stays");

    // A frame on the air is cut when the mode changes, as Exit cuts one.
    app.screen = Screen::Ftx(Ftx { opt: 7, tx: true, ..app_scr(&app) });
    let seq = app_scr(&app).seq;
    tap_app(&mut app, &mut now, &live, &sample, Key::Right);
    assert_eq!(app.set.ftx_qso_mode, 0);
    assert!(!app_scr(&app).tx, "the frame is cut");
    assert_ne!(app_scr(&app).seq, seq, "the decoder restarts");
    assert!(
        drain_cmds(&mut app).contains(&RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 }),
        "the radio is told to stop the frame"
    );
}

/// RS44 XIT (row 8) steps 0.1 kHz, clamps at ±10.0 kHz, and `#` returns it to 0.0.
#[test]
fn rs44_xit_row_steps_by_a_tenth_and_resets() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    hold_app(&mut app, &mut now, &live, &s, Key::Menu, 700);
    assert!(matches!(app.screen(), Screen::Ftx(v) if v.opt == 1), "long OK opens settings");
    tap_app(&mut app, &mut now, &live, &s, Key::Digit(8));
    assert!(matches!(app.screen(), Screen::Ftx(v) if v.opt == 8), "digit 8 selects RS44 XIT");
    assert_eq!(app.set.ftx_rs44_xit, 0);
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app.set.ftx_rs44_xit, 1, "+0.1 kHz");
    tap_app(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app.set.ftx_rs44_xit, 0);
    tap_app(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app.set.ftx_rs44_xit, -1, "−0.1 kHz");
    tap_app(&mut app, &mut now, &live, &s, Key::Hash);
    assert_eq!(app.set.ftx_rs44_xit, 0, "# resets to 0");
    app.set.ftx_rs44_xit = 100;
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app.set.ftx_rs44_xit, 100, "+10.0 kHz does not step further");
    app.set.ftx_rs44_xit = -100;
    tap_app(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app.set.ftx_rs44_xit, -100, "−10.0 kHz does not step further");
}

/// P-1: a protocol written into the settings from outside the screen (the Console's `SETTINGS` record) queues no
/// pending switch, so the active protocol would never follow it. The slot tick synthesizes the switch once, and
/// the next boundary lands it; an agreeing setting changes nothing.
#[test]
fn external_protocol_write_converges_at_the_next_boundary() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(!app_scr(&app).ft4, "the screen opens on FT8");
    let seq = app_scr(&app).seq;
    while app.pop_cmd().is_some() {}

    // What `apply_settings` leaves: the saved byte changed, no pending queued.
    app.set.ftx_proto = 1;
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let s = app_scr(&app);
    assert!(!s.ft4, "the active protocol waits for the slot");
    assert_eq!(s.pending_op(), Some(FtxOp::Ft4), "the tick queues the switch");
    assert_eq!(s.seq, seq, "queueing does not bump seq");
    assert!(drain_cmds(&mut app).is_empty(), "nothing goes out before the boundary");

    // A second tick sees the pending: it neither re-queues nor touches it.
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft4));
    assert!(drain_cmds(&mut app).is_empty());

    // The 15 s boundary lands it and retunes to FT4's own default.
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let s = app_scr(&app);
    assert!(s.ft4);
    assert_eq!(s.pending_op(), None);
    assert_eq!(s.band, ftx::FT4_BAND_DEFAULT, "on FT4's own 20 m default");
    assert!(drain_cmds(&mut app).contains(&RadioCmd::FtxRx { freq: 1_408_000, lsb: false }));

    // Already agreeing: no pending is synthesized and nothing is sent.
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert_eq!(app_scr(&app).pending, 0);
    assert!(drain_cmds(&mut app).is_empty(), "no command when the protocol already agrees");
}

/// The Mode row cycles FT8 -> FT4 -> SAT -> FT8, waits for the slot boundary, ignores held repeats, and `#`
/// resets the target and pending to FT8 (ground). Entering SAT opens the link in the boundary tick and lands on
/// 435.612; leaving SAT tears the link down and retunes the ground receiver in the same tick.
#[test]
fn mode_row_cycles_three_states_pending_boundary_and_hash() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let on_row6 = |app: &mut crate::App| {
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
        }
    };
    let to_monitor = |app: &mut crate::App| {
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
        }
    };
    let row6 = |app: &mut crate::App, now: &mut u32, live: &LiveAll, s: &Sample, k: Key| {
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
        }
        tap_app(app, now, live, s, k);
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
        }
    };

    assert_eq!(app_scr(&app).op(), FtxOp::Ft8);
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (0, 0));

    row6(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft4));
    assert_eq!(app_scr(&app).op(), FtxOp::Ft8, "active waits for the boundary");
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (1, 0));

    row6(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Sat));
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (1, 1));
    assert_eq!(app.set.ftx_sat_name, 44_909, "an unknown saved NORAD falls back to table 0 and is written back");

    row6(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).pending_op(), None, "SAT -> FT8 lands back on the active FT8");
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (0, 0));

    // Queue SAT and let the next FT8 15 s boundary land it.
    row6(&mut app, &mut now, &live, &s, Key::Right);
    row6(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Sat));
    let cur = utc_ms(&app, &s);
    let b = (cur / 15_000 + 1) * 15_000;
    jump_utc(&app, &s, &mut now, b + 50);
    let _ = drain_cmds(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let f = app_scr(&app);
    assert_eq!((f.op(), f.band, f.sub, f.ft4, f.sat), (FtxOp::Sat, 0, 2, true, true));
    assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200), "enters on 435.612 MHz");
    assert_eq!(f.pending, 0);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatZif(true)) && c.iter().any(|x| matches!(x, RadioCmd::SatRx(r) if *r != 0)), "same-tick link open: {c:?}");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::FtxRx { freq, .. } if *freq != 0)), "{c:?}");
    let z = c.iter().position(|x| *x == RadioCmd::SatZif(true)).expect("SatZif(true)");
    let r = c.iter().position(|x| matches!(x, RadioCmd::SatRx(freq) if *freq != 0)).expect("SatRx");
    assert!(z < r, "SatZif(true) precedes SatRx: {c:?}");
    assert!(
        !c[z..].iter().any(|x| matches!(x, RadioCmd::FtxRx { .. })),
        "no FtxRx (including freq 0) after the satellite link opens: {c:?}"
    );
    let stop = c.iter().position(|x| *x == RadioCmd::FtxRx { freq: 0, lsb: false });
    assert!(stop.is_some_and(|i| i < z), "the ground FTX stop precedes SatZif(true): {c:?}");
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NEW);

    // In SAT, ◀ queues FT4; `#` resets the target and pending to FT8 while SAT stays active until the boundary.
    row6(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft4));
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (1, 0));
    row6(&mut app, &mut now, &live, &s, Key::Hash);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8));
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (0, 0));
    assert!(ftx::is_sat(&app_scr(&app)), "the active mode waits for the boundary");

    let cur = utc_ms(&app, &s);
    let b = (cur / 7_500 + 1) * 7_500;
    jump_utc(&app, &s, &mut now, b + 50);
    let _ = drain_cmds(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let f = app_scr(&app);
    assert_eq!((f.op(), f.band, f.ft4, f.sat), (FtxOp::Ft8, ftx::BAND_DEFAULT, false, false));
    let c = drain_cmds(&mut app);
    let z = c.iter().position(|x| *x == RadioCmd::SatZif(false)).expect("SatZif(false) same tick");
    let r = c.iter().position(|x| *x == RadioCmd::SatRx(0)).expect("SatRx(0) same tick");
    let g = c
        .iter()
        .position(|x| *x == RadioCmd::FtxRx { freq: 1_407_400, lsb: false })
        .expect("ground FtxRx to the FT8 20 m default");
    assert!(z < r && r < g, "teardown precedes the ground receive command: {c:?}");
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NONE);

    // A held arrow's repeats are not taken: a long press changes neither target nor pending.
    on_row6(&mut app);
    app.key_down(Key::Right, now, &s);
    for _ in 0..80 {
        now += 10;
        app.tick(now, &live, &s);
    }
    app.key_up(Key::Right, now, &s);
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (0, 0), "a long press does not cycle");
    assert_eq!(app_scr(&app).pending_op(), None, "nor queue a pending switch");
    to_monitor(&mut app);

    // Short OK cycles forward too: FT8 -> FT4 -> SAT.
    row6(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft4));
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (1, 0));
    row6(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Sat));
    assert_eq!((app.set.ftx_proto, app.set.ftx_prop), (1, 1));
    to_monitor(&mut app);
}

/// An outside write of the satellite target synthesizes the pending switch once, lands at the boundary and
/// normalizes an unknown NORAD; it never writes the ground `ftx_band`.
#[test]
fn external_mode_write_converges_to_sat() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(app_scr(&app).op(), FtxOp::Ft8);
    let seq = app_scr(&app).seq;
    let band_before = ftx::encode_band(FtxProto::Ft8, 5);
    app.set.ftx_band = band_before;
    while app.pop_cmd().is_some() {}

    // What an outside writer leaves: target SAT, unknown NORAD, no pending queued.
    app.set.ftx_proto = 1;
    app.set.ftx_prop = ferrite_core::ftx_qso::FtxProp::Satellite.byte();
    app.set.ftx_sat_name = 12_345;
    tick_app(&mut app, &mut now, &live, &s, 50);
    let st = app_scr(&app);
    assert_eq!(st.pending_op(), Some(FtxOp::Sat), "the tick queues the switch");
    assert_eq!(st.op(), FtxOp::Ft8, "the active mode waits for the slot");
    assert_eq!(st.seq, seq, "queueing does not bump seq");
    assert_eq!(app.set.ftx_band, band_before, "target SAT does not write ftx_band");
    assert!(drain_cmds(&mut app).is_empty(), "nothing goes out before the boundary");

    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Sat), "no duplicate pending");

    let cur = utc_ms(&app, &s);
    let b = (cur / 15_000 + 1) * 15_000;
    jump_utc(&app, &s, &mut now, b + 50);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let f = app_scr(&app);
    assert_eq!((f.op(), f.band, f.sub), (FtxOp::Sat, 0, 2));
    assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200));
    assert_eq!(app.set.ftx_sat_name, 44_909, "the entry boundary writes back table 0's NORAD");
    assert_eq!(app.set.ftx_band, band_before, "ground band preference is kept");
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatZif(true)) && c.iter().any(|x| matches!(x, RadioCmd::SatRx(r) if *r != 0)), "{c:?}");
}

/// The settings row 6 labels itself `Mode`, shows FT8 / FT4 / SAT (with ` next` while pending), and the top bar
/// shows SAT as the active badge with `>FT8` / `>FT4` / `>SAT` pending targets.
#[test]
fn mode_row_label_values_and_sat_badge_render() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    hold_app(&mut app, &mut now, &live, &s, Key::Menu, 700);
    tap_app(&mut app, &mut now, &live, &s, Key::Digit(6));
    let texts = |app: &mut crate::App, live: &LiveAll, s: &Sample| {
        let mut d = Drawn(Vec::new());
        app.render(&mut d, live, &Device::default(), s);
        d.0
    };
    let v = texts(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "Mode"), "{v:?}");
    assert!(!v.iter().any(|l| l == "Protocol"), "{v:?}");
    assert!(v.iter().any(|l| l == "FT8, FT4 or SAT at the next slot"), "{v:?}");
    assert!(v.iter().any(|l| l == "FT8"), "{v:?}");
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    let v = texts(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "FT4 next"), "{v:?}");
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    let v = texts(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "SAT next"), "{v:?}");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    // Active FT8 with pending SAT: the badge shows the pending target with `>`.
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l.contains(">SAT")), "{v:?}");

    // SAT active and pending targets.
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l.starts_with("SAT")), "the satellite badge says SAT: {v:?}");
    let row6 = |app: &mut crate::App, now: &mut u32, live: &LiveAll, s: &Sample, k: Key| {
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
        }
        tap_app(app, now, live, s, k);
        if let Screen::Ftx(f) = app.screen() {
            app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
        }
    };
    row6(&mut app, &mut now, &live, &s, Key::Right); // SAT -> FT8 pending
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l.contains(">FT8")), "{v:?}");
    row6(&mut app, &mut now, &live, &s, Key::Left); // effective FT8 -> SAT: clears the pending round-trip
    row6(&mut app, &mut now, &live, &s, Key::Left); // SAT -> FT4 pending
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l.contains(">FT4")), "{v:?}");
}

/// Opening FTX on a satellite target resolves its NORAD id (an unknown one falls back to table 0 and is written
/// back) and lands on the satellite's default dial (435.612 MHz), tuning the link with no FtxRx.
#[test]
fn open_sat_target_resolves_norad_and_default_dial() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = sat_live(0, 0, SatTxMiss::None);
    let mut now = 1_000u32;
    attach_sat_sample(&mut app);
    app.set.ftx_proto = 0; // satellite wins over the air protocol byte
    app.set.ftx_prop = ferrite_core::ftx_qso::FtxProp::Satellite.byte();
    app.set.ftx_sat_name = 12_345;
    app.open(Dest::Ftx);
    assert_eq!(app.set.ftx_sat_name, 44_909, "unknown NORAD rewritten to table 0");
    let f = app_scr(&app);
    assert_eq!((f.op(), f.band, f.sub, f.ft4, f.sat), (FtxOp::Sat, 0, 2, true, true));
    assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200));
    tick_app(&mut app, &mut now, &live, &s, 50);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatZif(true)) && c.iter().any(|x| matches!(x, RadioCmd::SatRx(r) if *r != 0)), "{c:?}");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::FtxRx { freq, .. } if *freq != 0)), "{c:?}");
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "RS-44 435.612"), "{v:#?}");
    let title = match s.data().ftx().and_then(|l| l.at(0)) {
        Some(ftx::Item::Title(text, len)) => std::string::String::from_utf8_lossy(&text[..len as usize]).into_owned(),
        other => panic!("title, got {other:?}"),
    };
    assert!(title.ends_with(" 435.612 RX"), "{title:?}");
}

/// `open()` normalizes both a zero `ftx_sat_name` and an unknown NORAD to the satellite table's entry 0
/// (RS-44), writes its id back, and lands on the default 435.612 MHz downlink.
#[test]
fn open_sat_target_normalizes_zero_and_unknown_sat_name_to_table_zero() {
    for saved in [0u32, 12_345] {
        let mut app = crate::App::new(crate::tests::set());
        while app.pop_cmd().is_some() {}
        attach_sat_sample(&mut app);
        app.set.ftx_proto = 0; // satellite wins over the air protocol byte
        app.set.ftx_prop = ferrite_core::ftx_qso::FtxProp::Satellite.byte();
        app.set.ftx_sat_name = saved;
        app.open(Dest::Ftx);
        assert_eq!(app.set.ftx_sat_name, 44_909, "saved {saved}: written back to table 0's NORAD");
        let f = app_scr(&app);
        assert_eq!((f.op(), f.band, f.sub), (FtxOp::Sat, 0, 2), "saved {saved}: SAT, entry 0, default dial");
        let p = ftx::sat_profile(&f).expect("satellite profile");
        assert_eq!((p.name, p.norad), ("RS-44", 44_909), "saved {saved}: table entry 0 is RS-44");
        assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200), "saved {saved}: 435.612 MHz downlink");
    }
}

/// The satellite table stays a single RS-44 entry; the index lookup, NORAD normalization and DSP band token
/// are pure: index 0 -> 0x80, and a multi-satellite table's next entries would be 0x81, 0x82...
#[test]
fn sat_index_resolution_and_dsp_band_token() {
    assert_eq!(ftx::SATS.len(), 1, "the product table holds only RS-44");
    assert_eq!(ftx::sat_index_of(44_909), Some(0), "RS-44 is entry 0");
    assert_eq!(ftx::sat_index_of(12_345), None, "an unknown NORAD has no entry");

    let mut known = 44_909;
    assert_eq!(ftx::resolve_sat_index(&mut known), 0);
    assert_eq!(known, 44_909, "a known NORAD is kept");
    let mut unknown = 12_345;
    assert_eq!(ftx::resolve_sat_index(&mut unknown), 0);
    assert_eq!(unknown, 44_909, "an unknown NORAD falls back to entry 0 and is written back");
    let mut zero = 0;
    assert_eq!(ftx::resolve_sat_index(&mut zero), 0);
    assert_eq!(zero, 44_909, "0 also resolves to entry 0");
    assert_eq!(ftx::sat_profile_at(0).norad, 44_909);
    assert_eq!(ftx::sat_profile_at(7).norad, 44_909, "an out-of-table index falls back to entry 0");

    assert_eq!(ftx::sat_band_token(0), 0x80, "RS-44's token");
    assert_eq!(ftx::sat_band_token(1), 0x81, "a hypothetical second satellite");
    assert_eq!(ftx::sat_band_token(2), 0x82, "a hypothetical third satellite");
    let token = ftx::sat_band_token(ftx::sat_index_of(ftx::sat_profile_at(0).norad).unwrap_or(0));
    assert_eq!(token, 0x80, "RS-44's profile maps to token 0x80");
}

/// FT4's knob walks exactly its ten ground dials; 2 m (the last item) wraps to 80 m and never enters RS-44.
#[test]
fn ft4_knob_has_ten_items_and_wraps_2m_to_80m() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    app.radio.tx_built = true;
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.set.ftx_proto = 1;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(app_scr(&app).op(), FtxOp::Ft4);
    assert_eq!(ftx::bands_of(FtxOp::Ft4).len(), 10);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 9, ..f }); // 2 m
    }
    assert_eq!(ftx::rx_freq(&app_scr(&app)), 14_417_000);
    let _ = drain_cmds(&mut app);
    app.knob(1, now, &s);
    let f = app_scr(&app);
    assert_eq!((f.band, f.ft4, f.sat), (0, true, false), "2 m wraps to 80 m, not SAT");
    assert_eq!(ftx::rx_freq(&f), 357_500);
    assert_eq!(app.set.ftx_band, ftx::encode_band(FtxProto::Ft4, 0));
    assert!(drain_cmds(&mut app).contains(&RadioCmd::FtxRx { freq: 357_500, lsb: false }));
    app.knob(-1, now, &s);
    let f = app_scr(&app);
    assert_eq!((f.band, f.op()), (9, FtxOp::Ft4), "80 m wraps back to 2 m");
    assert_eq!(ftx::rx_freq(&f), 14_417_000);
}

/// Switching mode, band or satellite keeps the shared decoded list; only `0` clears it.
#[test]
fn mode_band_and_sat_switch_keep_the_decoded_list() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let slot = slot_now(&app, &s);
    let payload = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    app.ftx_heard(&s, &payload, 1_500, -5, 6, 0, slot);
    let has = |s: &Sample| heard_index(s.data().ftx().unwrap(), b"CQ K1ABC FN42").is_some();
    assert!(has(&s));

    // Band change on the ground.
    app.knob(1, now, &s);
    now += 50;
    app.tick(now, &live, &s);
    assert!(has(&s), "a band change keeps the row");
    let _ = drain_cmds(&mut app);

    // Mode FT8 -> FT4 at the 15 s boundary.
    toggle_proto(&mut app, &mut now, &live, &s);
    let cur = utc_ms(&app, &s);
    let b = (cur / 15_000 + 1) * 15_000;
    jump_utc(&app, &s, &mut now, b + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    assert_eq!(app_scr(&app).op(), FtxOp::Ft4);
    assert!(has(&s), "a mode switch keeps the row");

    // Mode FT4 -> SAT at the 7.5 s boundary.
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    let cur = utc_ms(&app, &s);
    let b = (cur / 7_500 + 1) * 7_500;
    jump_utc(&app, &s, &mut now, b + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    assert_eq!(app_scr(&app).op(), FtxOp::Sat);
    assert!(has(&s), "switching to SAT keeps the row");
    let _ = drain_cmds(&mut app);

    // Knob in SAT keeps it too.
    app.knob(1, now, &s);
    now += 50;
    app.tick(now, &live, &s);
    assert!(ftx::is_sat(&app_scr(&app)));
    assert!(has(&s), "the SAT knob keeps the row");

    // `0` clears it.
    app.key_down(Key::Digit(0), now, &s);
    app.key_up(Key::Digit(0), now, &s);
    assert_eq!(s.data().ftx().unwrap().len(), 0, "0 clears the list");
    assert!(!has(&s));
}

/// SAT's DSP config is FT4 / Stream / 1500 / invert=false with an independent band token; ground and satellite
/// configs reset the receiver on every crossing, as a different satellite index does.
#[test]
fn sat_dsp_token_is_independent_and_resets_receiver() {
    let (mut app, s, live, mut now) = ftx_app();
    put_ft4_band(&mut app, 7); // ground FT4 10 m
    tick_app(&mut app, &mut now, &live, &s, 50);
    let ground = app.ftx_dsp_cfg(&live, &s).expect("ground FT4 claimed");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: true, ..f });
    }
    assert!(app.ftx_dsp_cfg(&live, &s).is_none(), "ground FTX releases the decoder while transmitting");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: false, ..f });
    }

    attach_sat_sample(&mut app);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let sat_cfg = app.ftx_dsp_cfg(&live, &s).expect("SAT decoder claimed");
    assert_eq!(sat_cfg.band, 0x80);
    assert_eq!(sat_cfg.band, ftx::sat_band_token(0), "sat_dsp_cfg uses the satellite index token");
    assert_eq!((sat_cfg.proto, sat_cfg.mode, sat_cfg.center_hz, sat_cfg.invert), (FtxProto::Ft4, FtxMode::Stream, 1_500, false));
    assert!(sat_cfg.band >= 0x80 && sat_cfg.band != ground.band);
    assert!(sat_cfg.resets_receiver(Some(ground)), "SAT after ground resets the receiver");
    assert!(ground.resets_receiver(Some(sat_cfg)), "ground after SAT resets the receiver");
    assert!(!sat_cfg.resets_receiver(Some(sat_cfg)), "the same satellite config does not reset");
    let next_sat = ferrite_core::msg::FtxDspCfg { band: 0x81, ..sat_cfg };
    assert!(next_sat.resets_receiver(Some(sat_cfg)), "a different satellite index resets the receiver");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: true, ..f });
    }
    assert!(app.ftx_dsp_cfg(&live, &s).is_some(), "SAT is full duplex: the decoder stays while transmitting");
}

/// Readback always reports `sb=USB` (FTX is USB), including SAT where the uplink LSB is the transponder's mirror.
#[test]
fn readback_sb_is_always_usb() {
    let find_ftx = |app: &crate::App, s: &Sample, live: &LiveAll| -> std::string::String {
        readback_lines(app, s, live)
            .into_iter()
            .find(|l| l.starts_with("ftx "))
            .expect("a ftx readback line")
    };
    let (mut app, s, live, mut now) = ftx_app();
    let line = find_ftx(&app, &s, &live);
    assert!(line.contains("sb=\"USB\""), "{line}");

    put_ft4_band(&mut app, 7);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let line = find_ftx(&app, &s, &live);
    assert!(line.contains("sb=\"USB\"") && line.contains("proto=\"FT4\""), "{line}");

    attach_sat_sample(&mut app);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let line = find_ftx(&app, &s, &live);
    assert!(line.contains("sb=\"USB\"") && line.contains("band=\"RS-44\""), "{line}");
}

/// FT4's slot tick advances every 7.5 s; FT8's 15 s arithmetic is untouched (the existing UTC-slot test).
#[test]
fn ft4_slot_tick_7p5s() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let s = app_scr(&app);
    assert!(s.ft4);
    let slot = s.slot;
    let seq = s.seq;

    // 7.0 s later is still inside the same 7.5 s slot.
    tick_app(&mut app, &mut now, &live, &sample, 7_000);
    let s = app_scr(&app);
    assert_eq!(s.slot, slot, "7.0 s is inside the 7.5 s FT4 slot");
    assert_eq!(s.seq, seq);

    // 0.6 s later crosses the 7.5 s boundary.
    tick_app(&mut app, &mut now, &live, &sample, 600);
    let s = app_scr(&app);
    assert_eq!(s.slot, slot + 1);
    assert_ne!(s.seq, seq);
}

/// The ten FT4 dials are their own table; 80/40/30 m (all below 18 MHz) refuse transmit.
#[test]
fn ft4_dials_separate_and_low_ones_receive_only() {
    use ferrite_core::keys::PTT_A;
    let want = [
        (357_500, "80m"),
        (704_750, "40m"),
        (1_014_000, "30m"),
        (1_408_000, "20m"),
        (1_810_400, "17m"),
        (2_114_000, "15m"),
        (2_491_900, "12m"),
        (2_818_000, "10m"),
        (5_031_800, "6m"),
        (14_417_000, "2m"),
    ];
    let ft4 = ftx::bands(FtxProto::Ft4);
    assert_eq!(ft4.len(), 10);
    let got = ft4.iter().map(|b| (b.freq(), b.label())).collect::<Vec<_>>();
    assert_eq!(got.as_slice(), &want[..]);
    assert!(ft4.iter().all(|b| !matches!(b, crate::ftx::FtxBand::Sat(_))), "no satellite in FT4's ground table");

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // PTT1 is Stateless behaviour
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);

    for band in [0u8, 1, 2] {
        if let Screen::Ftx(s) = app.screen() {
            app.screen = Screen::Ftx(Ftx { ft4: true, band, ..s });
        }
        while app.pop_cmd().is_some() {}
        app.key_down(Key::Ptt(PTT_A), now, &sample);
        app.key_up(Key::Ptt(PTT_A), now + 50, &sample);
        assert_eq!(toast(&app).as_deref(), Some("Receive only here"), "band {band}");
        let cmds = drain_cmds(&mut app);
        assert!(!cmds.iter().any(|c| matches!(c, RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. })), "{cmds:?}");
    }
}

/// A key-up sends the protocol and Doppler before the FT4 tones; the tones are the FT4 encoder's, not FT8's.
#[test]
fn ft4_keyup_sends_proto_doppler_and_ft4_tones() {
    use ferrite_core::keys::PTT_A;
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // PTT1 is Stateless behaviour
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    // The switch lands on FT4's 20 m default; select FT4 10 m (index 7, 28.180 MHz) to transmit.
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 7, ..s });
    }
    // 200 ms into the even FT4 slot: PTT1 launches CQ immediately.
    tick_app(&mut app, &mut now, &live, &sample, 150);
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    app.key_up(Key::Ptt(PTT_A), now + 40, &sample);

    let mut cmds = Vec::new();
    while let Some(c) = app.pop_cmd() {
        cmds.push(c);
    }
    let want_payload = ftx::pack_ftx("CQ BG7NZL OL63").unwrap();
    let want = esftx::Payload::from_bytes(want_payload).unwrap().ft4_tones();
    let mut packed = [0u8; ferrite_core::ftx_ft4::FT4_PACKED_BYTES];
    let mut chunks = 0;
    for c in &cmds {
        if let RadioCmd::FtxTones { chunk, packed: p } = c {
            ferrite_core::ftx_ft4::set_chunk(&mut packed, *chunk, p);
            chunks += 1;
        }
    }
    assert_eq!(chunks, ferrite_core::ftx_ft4::FT4_CHUNKS);
    for (i, &w) in want.iter().enumerate() {
        assert_eq!(ferrite_core::ftx_ft4::unpack_tone(&packed, i), w, "tone {i}");
    }
    assert!(cmds.contains(&RadioCmd::FtxProto(1)), "FT4 selects protocol 1");
    assert!(cmds.contains(&RadioCmd::FtxEmit(0)), "and FSK, the default modulation");
    assert!(cmds.contains(&RadioCmd::FtxDoppler { start_chz: 0, rate_chz_s: 0, accel_chz_s2: 0 }));
    assert!(cmds.contains(&RadioCmd::FtxTx { elapsed_ms: 200, audio_hz: 1_500, power: 0 }), "{cmds:?}");
    assert!(cmds.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx: 2_818_150, confirmed: false, .. })));
    let proto_at = cmds.iter().position(|c| matches!(c, RadioCmd::FtxProto(1))).unwrap();
    let tones_at = cmds.iter().position(|c| matches!(c, RadioCmd::FtxTones { .. })).unwrap();
    let tx_at = cmds.iter().position(|c| matches!(c, RadioCmd::FtxTx { .. })).unwrap();
    assert!(proto_at < tones_at && tones_at < tx_at, "protocol before tones before key-up");
}

/// Past +1.5 s in an FT4 slot the App refuses before keying and says why; nothing is sent to the Radio.
#[test]
fn ft4_late_keyup_refused_with_reason() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // schedule_tx is exercised through the Stateless engine
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    app.set.ftx_proto = 1; // the saved target agrees with the FT4 screen the test builds
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { ft4: true, band: 7, ..s });
    }
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 1_350);

    let resp = TxResponse { tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"), ..TxResponse::EMPTY };
    // Schedule while "transmitting", so the same-slot request stays pending instead of launching at 1.4 s.
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: true, ..s });
    }
    ftx::schedule_tx(&mut app, sample.data(), resp, false);
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: false, ..s });
    }
    tick_app(&mut app, &mut now, &live, &sample, 300);
    assert_eq!(toast(&app).as_deref(), Some("Too late"), "the App says why it refused");
    let cmds = drain_cmds(&mut app);
    assert!(!cmds.iter().any(|c| matches!(c, RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::FtxProto(_) | RadioCmd::TxPlan { .. })), "{cmds:?}");
}

/// FT4 DT removes the receiver's analysis/group-delay bias before rounding; the residual stays within a tenth.
#[test]
fn ft4_dt_calibration_residual_after_bias() {
    let mut worst = 0i32;
    for true_dt in -1_000i32..=1_000 {
        // The firmware folds symbol 0's 24 ms hop, its ~13 ms group delay and a +40 ms round into 80 ms hops.
        let start_hop = (500 + true_dt + 37 + 40).div_euclid(80);
        let estimate = i32::from(ftx::dt_tenths(start_hop, -ftx::FT4_DT_BIAS_MS)) * 100;
        worst = worst.max((estimate - true_dt).abs());
    }
    std::println!("ft4 dt worst residual {worst} ms");
    assert!(worst <= 90, "worst {worst} ms (80 ms hop rounding + 100 ms tenth rounding)");
}

/// B-1: a continuous receiver's candidates over 16 slots map to their own later slot and DT; the
/// slot advances by whole 7.5 s (FT4) or 15 s (FT8) periods from the anchored capture.
#[test]
fn es_slot_dt_tracks_a_continuous_receiver_across_sixteen_slots() {
    let capture_slot = 240_000_002u32;
    let origin_ms = -995;
    for k in 0..16i64 {
        let dt_off = ((k % 4) * 100 - 50) as i32;
        let start_ms = i32::try_from(995 + 500 + i64::from(dt_off) + k * 7_500).unwrap();
        let (slot, dt_ms) = ftx::es_slot_dt(capture_slot, origin_ms, start_ms, true);
        assert_eq!(slot, capture_slot + k as u32, "FT4 slot k={k}");
        assert_eq!(dt_ms, dt_off, "FT4 dt k={k}");
    }
    let (slot, dt_ms) = ftx::es_slot_dt(100, 0, 3 * 15_000 + 500 + 250, false);
    assert_eq!((slot, dt_ms), (103, 250), "FT8 period is 15 s");
}

/// QA negative-DT case: FT4 capture started 700 ms before its slot boundary (`origin_ms = -700`)
/// and the frame starts ~203 ms into the capture (`abs = -497`). It belongs to the capture slot
/// with DT -0.997 s (`-1.0` s in tenths), not the previous slot at +6.5 s. Exercise both modes.
#[test]
fn es_slot_dt_keeps_negative_dt_in_its_capture_slot() {
    for ft4 in [true, false] {
        let (slot, dt_ms) = ftx::es_slot_dt(10, -700, 203, ft4);
        assert_eq!((slot, dt_ms), (10, -997), "ft4={ft4}: abs=-497 stays in slot 10");
        let tenths = if dt_ms >= 0 { (dt_ms + 50) / 100 } else { -((50 - dt_ms) / 100) };
        assert_eq!(tenths, -10, "ft4={ft4}: DT displays as -1.0 s");
    }
}

/// Full DT sweep across the centred fold and across slot boundaries for both modes: every
/// -2.5 s .. +3.0 s frame (a clock 2 s behind included) stays in its own slot with that exact DT,
/// including later slots of a continuous receiver (the anchor's later periods advance the slot by
/// whole periods).
#[test]
fn es_slot_dt_scans_the_dt_range_for_ft4_and_ft8() {
    for ft4 in [true, false] {
        let period: i64 = if ft4 { 7_500 } else { 15_000 };
        let capture_slot = 10_000u32;
        let origin_ms = if ft4 { -700 } else { 0 };
        for k in 0i64..3 {
            for dt_ms in (-2_500..=3_000).step_by(25) {
                let abs = 500 + i64::from(dt_ms) + k * period;
                let start_ms = i32::try_from(abs - i64::from(origin_ms)).unwrap();
                let (slot, got) = ftx::es_slot_dt(capture_slot, origin_ms, start_ms, ft4);
                assert_eq!(slot, capture_slot + k as u32, "ft4={ft4} k={k} dt={dt_ms}");
                assert_eq!(got, dt_ms, "ft4={ft4} k={k} dt={dt_ms}");
            }
        }
    }
}

/// Degenerate points: `abs` on and ±1 ms around a UTC slot boundary and the fold seam (±half a
/// period), negative `origin_ms`, and `start_ms` zero or negative.
#[test]
fn es_slot_dt_handles_slot_boundaries_and_negative_offsets() {
    for ft4 in [true, false] {
        let period: i64 = if ft4 { 7_500 } else { 15_000 };
        let fold = period / 2;
        let cap = 20_000u32;
        let seam_wrap_dt = (period - fold - 501) as i32;
        let low_dt = (-fold - 500) as i32;
        // origin_ms = 0, so abs = start_ms throughout these boundary cases.
        let cases: &[(i64, u32, i32)] = &[
            (0, cap, -500),
            (1, cap, -499),
            (-1, cap, -501),
            (period - 1, cap + 1, -501),
            (period, cap + 1, -500),
            (period + 1, cap + 1, -499),
            (-fold, cap, low_dt),
            (-fold + 1, cap, low_dt + 1),
            (-fold - 1, cap - 1, seam_wrap_dt),
            (fold - 1, cap, seam_wrap_dt),
            (fold, cap + 1, low_dt),
            (fold + 1, cap + 1, low_dt + 1),
        ];
        for &(abs, want_slot, want_dt) in cases {
            let start_ms = i32::try_from(abs).unwrap();
            let (slot, dt_ms) = ftx::es_slot_dt(cap, 0, start_ms, ft4);
            assert_eq!((slot, dt_ms), (want_slot, want_dt), "ft4={ft4} abs={abs}");
        }
        // Negative origin_ms and zero/negative start_ms.
        let offset_cases: &[(i32, i32, u32, i32)] = &[
            (-995, 0, cap, -1_495),
            (-1_000, 0, cap, -1_500),
            (-700, 0, cap, -1_200),
            (-700, -300, cap, -1_500),
            (0, -1, cap, -501),
            (0, 0, cap, -500),
            (4_000, -4_000, cap, -500),
        ];
        for &(origin_ms, start_ms, want_slot, want_dt) in offset_cases {
            let (slot, dt_ms) = ftx::es_slot_dt(cap, origin_ms, start_ms, ft4);
            assert_eq!(
                (slot, dt_ms),
                (want_slot, want_dt),
                "ft4={ft4} origin={origin_ms} start={start_ms}"
            );
        }
    }
}

/// B-1: `ftx_heard_es` over 16 continuous FT4 slots lists every later candidate under its own
/// slot with DT from the anchored capture's origin, never under the capture's first slot.
#[test]
fn ft4_heard_es_attributes_sixteen_continuous_slots() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);

    let capture_slot = ferrite_core::ftx_ft4::slot_phase(1_800_000_015_050).slot as u32;
    let origin_ms = -995;
    for k in 0..16u32 {
        let dt_off = ((k % 4) * 100) as i32 - 50;
        let start_ms = 1_495 + i64::from(k) * 7_500 + i64::from(dt_off);
        let start_ms = i32::try_from(start_ms).unwrap();
        let payload = ftx::pack_ftx(&std::format!("CQ K{}ABC FN42", k % 10)).expect("encode");
        app.ftx_heard_es(&sample, &payload, 1_500, -5, start_ms, origin_ms, capture_slot, true, None);
        let list = sample.data().ftx().expect("FTX list");
        let h = match list.at(list.len() - 1) {
            Some(ftx::Item::Heard(h)) => h,
            other => panic!("slot {k}: newest row is a heard decode, got {other:?}"),
        };
        assert_eq!(h.slot_id, (capture_slot + k) as u16, "slot {k}: listed under its own slot");
        assert_eq!(h.odd, ((capture_slot + k) & 1) != 0, "slot {k}: odd flag follows its slot");
        let want_dt = if dt_off >= 0 { (dt_off + 50) / 100 } else { -((50 - dt_off) / 100) };
        assert_eq!(i32::from(h.dt), want_dt, "slot {k}: DT from the anchored origin");
    }
}

/// A negative-DT candidate received through `ftx_heard_es` is listed under its capture slot with
/// DT -1.0 s for both FT4 and FT8 (same numbers as the old uftx path).
#[test]
fn ftx_heard_es_attributes_negative_dt_for_ft4_and_ft8() {
    for ft4 in [true, false] {
        let mut app = crate::App::new(crate::tests::set());
        app.radio.tx_built = true;
        while app.pop_cmd().is_some() {}
        let sample = Sample::new();
        let live = LiveAll::default();
        let mut now = 1_000u32;
        app.open(Dest::Ftx);
        tick_app(&mut app, &mut now, &live, &sample, 50);
        app.sat_clock(Some(1_800_000_000), false, None);
        tick_app(&mut app, &mut now, &live, &sample, 50);
        if ft4 {
            toggle_proto(&mut app, &mut now, &live, &sample);
            app.sat_clock(Some(1_800_000_015), false, None);
            tick_app(&mut app, &mut now, &live, &sample, 50);
            assert!(app_scr(&app).ft4);
        }
        let capture_slot = if ft4 {
            ferrite_core::ftx_ft4::slot_phase(1_800_000_015_050).slot as u32
        } else {
            1_800_000_000u32 / 15
        };
        let payload = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
        app.ftx_heard_es(&sample, &payload, 1_500, -5, 203, -700, capture_slot, ft4, None);
        let list = sample.data().ftx().expect("FTX list");
        let h = match list.at(list.len() - 1) {
            Some(ftx::Item::Heard(h)) => h,
            other => panic!("ft4={ft4}: newest row is a heard decode, got {other:?}"),
        };
        assert_eq!(h.slot_id, capture_slot as u16, "ft4={ft4}: capture slot, not the previous one");
        assert_eq!(h.odd, (capture_slot & 1) != 0, "ft4={ft4}: odd flag follows the slot");
        assert_eq!(h.dt, -10, "ft4={ft4}: DT -1.0 s, not +6.5 s");
        assert_eq!(h.text(), b"CQ K1ABC FN42");
    }
}

/// A decode received under FT4 is listed under the FT4 7.5 s slot and its DT is the calibrated one.
#[test]
fn ft4_heard_lists_under_ft4_slot_and_calibrated_dt() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    let slot = match sample.data().ftx().and_then(|l| l.at(0)) {
        Some(ftx::Item::Title(_, _)) => ferrite_core::ftx_ft4::slot_phase(1_800_000_015_050).slot as u16,
        _ => panic!("the FT4 switch writes a title"),
    };

        let payload = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    // The firmware gives FT4 an 80 ms hop from the boundary (origin 0). Hop 7 is +0.06 s before the bias.
    app.ftx_heard(&sample, &payload, 1_500, -5, 7, 0, u32::from(slot));
    let h = match sample.data().ftx().and_then(|l| l.at(1)) {
        Some(ftx::Item::Heard(h)) => h,
        other => panic!("the FT4 decode sits under its title, got {other:?}"),
    };
    assert_eq!(h.slot_id, slot);
    assert_eq!(h.odd, slot & 1 != 0);
    assert_eq!(h.dt, 0, "the +37 ms receiver bias is removed before rounding to tenths");
    assert_eq!(h.text(), b"CQ K1ABC FN42");
    assert_eq!(ftx::dt_tenths(7, 0), 1, "the same hop without the FT4 bias rounds to +0.1 s");
}

/// A CQ armed past FT4's +1.5 s start window waits for the next even 7.5 s slot; its repeat count then ticks.
#[test]
fn ft4_cq_defers_to_next_even_slot_and_counts_repeats() {
    use ferrite_core::ftx_qso::{CqState, CQ_MAX_REPEATS};
    use ferrite_core::keys::PTT_A;
    use ferrite_core::msg::ModeLive;
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // PTT1 and the CQ budget are Stateless behaviour
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    // Prime `tx_done` so the later 0 -> 1 is a finished frame, as the Radio reports it.
    let mut live = LiveAll {
        mode: ModeLive::Ftx { freq: 2_818_000, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    // The switch lands on FT4's 20 m default; select FT4 10 m (index 7, 28.180 MHz) to transmit.
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 7, ..s });
    }

    // +2.0 s into an even FT4 slot is past the start window: arm CQ for the next even slot, send nothing.
    tick_app(&mut app, &mut now, &live, &sample, 1_950);
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    app.key_up(Key::Ptt(PTT_A), now + 40, &sample);
    let (state, repeats) = sample.data().ftx().unwrap().cq_state();
    assert_eq!((state, repeats), (CqState::Even, CQ_MAX_REPEATS));
    assert!(!drain_cmds(&mut app).iter().any(|c| matches!(c, RadioCmd::FtxTx { .. })), "deferred");

    // The odd slot between does not send; the next even slot's boundary launches it.
    tick_app(&mut app, &mut now, &live, &sample, 7_500);
    assert!(!drain_cmds(&mut app).iter().any(|c| matches!(c, RadioCmd::FtxTx { .. })), "odd slot skipped");
    tick_app(&mut app, &mut now, &live, &sample, 5_500);
    let cmds = drain_cmds(&mut app);
    assert!(cmds.iter().any(|c| matches!(c, RadioCmd::FtxTx { .. })), "the next even 7.5 s slot keyed: {cmds:?}");
    assert!(cmds.contains(&RadioCmd::FtxProto(1)));

    // A finished CQ transmission spends one repeat (the count is per slot, whatever its length).
    live.mode = ModeLive::Ftx { freq: 2_818_000, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    tick_app(&mut app, &mut now, &live, &sample, 100);
    assert_eq!(sample.data().ftx().unwrap().cq_state(), (CqState::Even, CQ_MAX_REPEATS - 1));
}

/// Switching to FT4 and back leaves FT8's decode list and DSP claim working on the same screen.
#[test]
fn proto_round_trip_keeps_ftx_decoding() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
        let first = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    app.ftx_heard(&sample, &first, 1_500, -5, 6, 0, 1_800_000_000u32 / 15);

    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_022), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 600);
    assert!(!app_scr(&app).ft4);
    assert_eq!(app_scr(&app).mode, FtxMode::Stream, "the decoder mode survives the round trip");
    assert_eq!(app.ftx_dsp_cfg(&live, &sample).expect("FT8 still claimed").proto, FtxProto::Ft8);
    {
        let list = sample.data().ftx().unwrap();
        let kept = (0..list.len()).any(|i| matches!(list.at(i), Some(ftx::Item::Heard(h)) if h.text() == b"CQ K1ABC FN42"));
        assert!(kept, "the shared list keeps the first decode");
    }

    let before2 = sample.data().ftx().map(|l| l.len()).unwrap();
    let second = ftx::pack_ftx("CQ K2XYZ FN31").expect("encode");
    app.ftx_heard(&sample, &second, 1_400, -7, 6, 0, 1_800_000_022u32 / 15);
    assert_eq!(sample.data().ftx().map(|l| l.len()), Some(before2 + 1));
    let last = sample.data().ftx().and_then(|l| l.at(before2));
    assert!(matches!(last, Some(ftx::Item::Heard(h)) if h.text() == b"CQ K2XYZ FN31"));
}

/// Cross-protocol slots share one UTC ordering key: a decode after an FT8 -> FT4 -> FT8 (or the reverse)
/// switch sits after the other protocol's rows and under the newest title.
#[test]
fn proto_switch_orders_decodes_by_utc_both_ways() {
        let p8a = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    let p4a = ftx::pack_ftx("CQ K2XYZ FN31").expect("encode");
    let p8b = ftx::pack_ftx("CQ K3QRS FN20").expect("encode");
    let p4b = ftx::pack_ftx("CQ K4LMN FN30").expect("encode");

    // FT8 decode -> FT4 decode -> FT8 decode.
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.ftx_heard(&sample, &p8a, 1_500, -5, 6, 0, 1_800_000_000u32 / 15);

    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    let f1 = ferrite_core::ftx_ft4::slot_phase(1_800_000_015_050).slot as u32;
    app.ftx_heard(&sample, &p4a, 1_500, -5, 6, 0, f1);

    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_022), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 600);
    assert!(!app_scr(&app).ft4);
    app.ftx_heard(&sample, &p8b, 1_500, -5, 6, 0, 1_800_000_022u32 / 15);

    let list = sample.data().ftx().unwrap();
    let i4 = heard_index(list, b"CQ K2XYZ FN31").expect("the FT4 decode is listed");
    let i8 = heard_index(list, b"CQ K3QRS FN20").expect("the new FT8 decode is listed");
    assert!(i8 > i4, "the new FT8 decode is after the FT4 row: {i4} then {i8}");
    assert_eq!(i8, list.len() - 1, "the new FT8 decode is the last row");
    assert!(matches!(list.at(i8 - 1), Some(ftx::Item::Title(_, _))), "it sits under the newest title");

    // FT4 decode -> FT8 decode -> FT4 decode.
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    let f1 = ferrite_core::ftx_ft4::slot_phase(1_800_000_015_050).slot as u32;
    app.ftx_heard(&sample, &p4a, 1_500, -5, 6, 0, f1);

    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_022), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 600);
    assert!(!app_scr(&app).ft4);
    app.ftx_heard(&sample, &p8b, 1_500, -5, 6, 0, 1_800_000_022u32 / 15);

    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_030), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    let f2 = ferrite_core::ftx_ft4::slot_phase(1_800_000_030_050).slot as u32;
    app.ftx_heard(&sample, &p4b, 1_500, -5, 6, 0, f2);

    let list = sample.data().ftx().unwrap();
    let i8b = heard_index(list, b"CQ K3QRS FN20").expect("the FT8 decode is listed");
    let i4b = heard_index(list, b"CQ K4LMN FN30").expect("the new FT4 decode is listed");
    assert!(i4b > i8b, "the new FT4 decode is after the FT8 row: {i8b} then {i4b}");
    assert_eq!(i4b, list.len() - 1, "the new FT4 decode is the last row");
    assert!(matches!(list.at(i4b - 1), Some(ftx::Item::Title(_, _))), "it sits under the newest title");
}

/// A late FT4 decode still joins its own slot's title after a newer title has been written below it.
#[test]
fn ft4_late_decode_stays_under_its_slot() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    let slot = ferrite_core::ftx_ft4::slot_phase(1_800_000_015_050).slot as u32;

        let first = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    let late = ftx::pack_ftx("CQ K2XYZ FN31").expect("encode");
    app.ftx_heard(&sample, &first, 1_500, -5, 7, 0, slot);
    assert_eq!(sample.data().ftx().map(|l| l.len()), Some(2), "title and the first FT4 decode");

    // The next 7.5 s boundary writes a new title below the decode.
    app.sat_clock(Some(1_800_000_022), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 600);
    assert_eq!(sample.data().ftx().map(|l| l.len()), Some(3), "the new slot title");

    // The late decode is inserted before the new title, not after it.
    app.ftx_heard(&sample, &late, 1_500, -5, 7, 0, slot);
    let list = sample.data().ftx().unwrap();
    assert_eq!(list.len(), 4);
    let h = match list.at(2) {
        Some(ftx::Item::Heard(h)) => h,
        other => panic!("the late FT4 decode sits above the new title, got {other:?}"),
    };
    assert_eq!(h.slot_id, slot as u16, "the capture slot, not the return slot");
    assert_eq!(h.odd, slot & 1 != 0);
    assert_eq!(h.text(), b"CQ K2XYZ FN31");
    assert!(matches!(list.at(3), Some(ftx::Item::Title(_, _))), "the new title stays last");
}

/// A protocol switch at the slot boundary can give the new title a smaller ordering key than the FT4 title
/// it follows. Clamping that key keeps a later decode at the bottom, not above the old rows.
#[test]
fn step_band_proto_switch_keeps_decode_below_newest_title() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);

    // FT4 at the 15 s boundary rewrites the single title to the first-half key 2S+2; the 22.5 s boundary
    // rewrites it again to the second-half key 2S+3.
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(app_scr(&app).ft4);
    app.sat_clock(Some(1_800_000_022), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 600);
    assert!(app_scr(&app).ft4);

        let p4 = ftx::pack_ftx("CQ K4LMN FN30").expect("encode");
    let f2 = ferrite_core::ftx_ft4::slot_phase(1_800_000_022_600).slot as u32;
    app.ftx_heard(&sample, &p4, 1_500, -5, 6, 0, f2);

    // Queue FT8. The next 15 s boundary applies it and appends a title whose natural key (2S+2) is smaller
    // than the FT4 title's (2S+3). The clamp must hold the appended title at 2S+3.
    toggle_proto(&mut app, &mut now, &live, &sample);
    app.sat_clock(Some(1_800_000_030), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert!(!app_scr(&app).ft4);

    // A decode from the new FT8 slot has key 2S+2, below the newest title's clamped 2S+3. It has no title of
    // its own, so it must append under the newest title rather than jumping above the older FT4 rows.
    let p8 = ftx::pack_ftx("CQ K3QRS FN20").expect("encode");
    app.ftx_heard(&sample, &p8, 1_500, -5, 6, 0, 1_800_000_030u32 / 15);

    let list = sample.data().ftx().unwrap();
    let i4 = heard_index(list, b"CQ K4LMN FN30").expect("the FT4 decode is listed");
    let i8 = heard_index(list, b"CQ K3QRS FN20").expect("the new FT8 decode is listed");
    assert!(i8 > i4, "the new FT8 decode is after the FT4 decode: {i4} then {i8}");
    assert_eq!(i8, list.len() - 1, "the new FT8 decode is the last row");
    assert!(matches!(list.at(i8 - 1), Some(ftx::Item::Title(_, _))), "it sits under the newest title");
    assert!(matches!(list.at(0), Some(ftx::Item::Title(_, _))), "the older title stays first");
}

/// The App's UTC milliseconds from its one UtcClock at the current tick.
fn anchored_utc_ms(app: &crate::App) -> u64 {
    app.utc_at(app.now_tick()).expect("a clock")
}

/// PM-2 (audit F-01): the UI establishes the current time base before GPS and FT8 read it, so the anchor is at or
/// behind the clock (never in the future, no `wrapping_sub` epoch) and FT8's own read is the injected UTC.
#[test]
fn pre_f01_time_is_current_before_ftx_poll() {
    use ferrite_core::utc::GpsTimeSample;
    let unix = 1_791_383_530u32;
    let at_ms = 7_250u32;
    let now = 9_000u32; // 1.75 s after the report: 750 ms into the next second
    let mut app = crate::App::new(crate::tests::set());
    // The UI order from F-01: its clock is current before the GPS sample / FT8 poll.
    app.set_now(now);
    assert!(app.gps_time_sample(GpsTimeSample { utc_ms: u64::from(unix) * 1000, tick: u64::from(at_ms) * 2 }));
    let referenced = u64::from(unix) * 1000 + u64::from(now - at_ms);
    assert_eq!(app.utc_ms_now(), Some(referenced));
    let (sec, ms) = app.clock_snapshot().utc_ms.map(|v| ((v / 1000) as u32, (v % 1000) as u16)).expect("a time");
    assert_eq!(ms, 750);
    // What `ftx.poll`'s config and launch paths read.
    let (psec, pms) = app.utc_ms_now().map(|v| ((v / 1000) as u32, (v % 1000) as u16)).expect("a time");
    assert_eq!((psec, pms), (sec, ms));
    assert_eq!(u64::from(psec) * 1000 + u64::from(pms), referenced, "FT8 reads the injected UTC");
    // The clock's sample anchor is never ahead of its receive tick.
    assert!(app.utc_at(app.now_tick()).unwrap() >= referenced);
}

/// PM-3/PM-4/PM-5 (audit F-01): a manual clock set once does not pick up per-house jitter; the simulator's per-frame
/// `(whole second, its start on the same clock)` sequence is continuous across a second, so the FT4 slot phase does
/// not stutter or re-bind to an old base. Manual absolute accuracy is not claimed.
#[test]
fn pre_f01_manual_and_sim_keep_continuous_slot_phase() {
    // Manual (minute-resolution input, no extra jitter): the firmware keeps one anchor and derives the whole second
    // and its start from it each house step.
    let set_ms = 1_000u32;
    let set_sec = 1_791_400_020u32;
    let mut app = crate::App::new(crate::tests::set());
    app.set_now(set_ms);
    app.sat_clock_at(Some((set_sec, set_ms)), false, None);
    let mut prev = None;
    for k in 1..=6u32 {
        let now = set_ms + k * 1_000;
        let elapsed = now - set_ms;
        let sec = set_sec + elapsed / 1_000;
        let at = set_ms + (elapsed / 1_000) * 1_000;
        app.set_now(now);
        app.sat_clock_at(Some((sec, at)), false, None);
        let got = anchored_utc_ms(&app);
        assert_eq!(got, u64::from(set_sec) * 1000 + u64::from(elapsed), "manual continuity at {now}");
        if let Some(p) = prev {
            assert_eq!(got - p, 1_000, "the manual house update added jitter: {p} -> {got}");
        }
        prev = Some(got);
    }
    // Simulator: every frame reports the whole second and its exact start on the same clock, as `simcore` now does.
    let base_sec = 1_700_000_000u32;
    let mut sim = crate::App::new(crate::tests::set());
    let mut prev = None;
    for now in (0u32..=2_500).step_by(20) {
        let sec = base_sec + now / 1_000;
        let at = now - now % 1_000;
        sim.set_now(now);
        sim.sat_clock_at(Some((sec, at)), true, None);
        let got = anchored_utc_ms(&sim);
        assert_eq!(got, u64::from(base_sec) * 1000 + u64::from(now), "sim UTC at {now} ms");
        let phase = ferrite_core::ftx_ft4::slot_phase(got);
        assert_eq!(phase.elapsed_ms as u64, got % 7_500, "slot phase at {now} ms");
        if let Some(p) = prev {
            assert_eq!(got - p, 20, "sim frame step at {now}: {p} -> {got}");
        }
        prev = Some(got);
    }
}

/// F-03: a late Report completion cannot change the reply chosen by a received TX4.
#[test]
fn state_tx4_logs_before_our_rr73_and_report_tx_done_cannot_change_it() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let mut live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);

    // Odd slot 1, 0.45 s in: the click starts TX2 (`Grid`) at once on this odd slot.
    now = 1_050 + 15_450;
    app.tick(now, &live, &s);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    assert!(app_scr(&app).tx, "the Grid frame is on air");

    // Receive the grid in the next peer slot.
    now = 1_050 + 30_500;
    app.tick(now, &live, &s);
    assert!(!app_scr(&app).tx, "the slot end cleared the live flag");
    heard_line(&mut app, &s, "BG7NZL K1ABC JO62", 1_320);
    live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    now += 100;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 0, "the Grid frame's completion does not log");

    // Slot 3: the Report goes out. TX4 in slot 4 must log immediately.
    now = 1_050 + 45_500;
    app.tick(now, &live, &s);
    assert!(app_scr(&app).tx, "the Report frame is on air");
    now = 1_050 + 60_500;
    app.tick(now, &live, &s);
    assert!(!app_scr(&app).tx);
    heard_line(&mut app, &s, "BG7NZL K1ABC R+05", 1_320);
    assert_eq!(s.data().ftx_qsos(), 1, "TX4 logs before the Radio reports completion");
    live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 2 };
    now += 100;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "Report completion does not log again");
    assert!(!app_scr(&app).tx);

    // The next frame is RR73, not the courtesy 73: the earlier tx_done did not advance the exchange.
    now = 1_050 + 75_500;
    app.tick(now, &live, &s);
    assert!(app_scr(&app).tx, "the RR73 frame is on air");
    assert_eq!(
        last_tx_text(s.data().ftx().unwrap()).as_deref(),
        Some(&b"K1ABC BG7NZL RR73"[..]),
        "the engine still owes RR73"
    );
    assert_eq!(s.data().ftx_qsos(), 1);
}

/// F-03 / HF-3: the RX log survives a click while our RR73 is in flight.
#[test]
fn state_rr73_tx_done_after_a_click_leaves_the_rx_log_alone() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let mut live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    heard_line(&mut app, &s, "CQ K2XYZ FN31", 1_400);

    // Past the start window: the click arms Grid for the next odd slot and sends nothing.
    now = 1_050 + 10_000;
    app.tick(now, &live, &s);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    assert!(!app_scr(&app).tx);
    heard_line(&mut app, &s, "BG7NZL K1ABC JO62", 1_320);
    heard_line(&mut app, &s, "BG7NZL K1ABC R+05", 1_320);

    // Slot 1: RR73 goes out.
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    assert!(app_scr(&app).tx, "the RR73 frame is on air");
    assert_eq!(s.data().ftx_qsos(), 1);

    // Click a different row while that frame flies.
    click_heard(&mut app, &mut now, &s, &live, b"CQ K2XYZ FN31");
    let list = s.data().ftx().unwrap();
    assert_eq!(list.mode(), crate::settings::QsoMode::State);
    assert_eq!(s.data().ftx_qsos(), 1, "the old exchange was already logged on TX4");

    // Its tx_done must neither log again nor advance K2XYZ.
    live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    now += 100;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1);
    let rec = s.data().ftx_qso(0).unwrap();
    assert_eq!(rec.peer_call.as_str(), "K1ABC");
    assert_eq!(rec.stage, 6, "State's log uses log_record's 6");
    assert!(rec.complete);
    assert_eq!(rec.proto, FtxProto::Ft8);

    // A second tick at the same counter writes nothing more.
    now += 100;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "the old exchange is logged exactly once");

    // The click's new exchange is still K2XYZ and still armed.
    let list = s.data().ftx().unwrap();
    assert!(list.has_pending_or_target());
    let mut badge = Buf::<16>::new();
    assert!(list.arm_badge(&mut badge));
    assert_eq!(badge.as_bytes(), b">K2XYZ");
}

/// Switching `QsoMode` constructs the other engine (a full reset), while the decoded list and the flash log stay.
#[test]
fn qso_mode_switch_empties_both_engines_and_keeps_list_and_log() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);

    // One flash record already exists.
    let rec = ferrite_core::ftx_qso::FtxQso {
        start_time: 1_800_000_000,
        end_time: 1_800_000_100,
        my_call: ferrite_core::ftx_qso::StrBuf::from_bytes(b"BG7NZL"),
        peer_call: ferrite_core::ftx_qso::StrBuf::from_bytes(b"K1ABC"),
        stage: 6,
        complete: true,
        rst_sent: -8,
        rst_rcvd: -12,
        my_grid: *b"OL63",
        peer_grid: *b"JO62",
        tx_freq_hz: 28_074_000 + 1_320,
        tx_offset_hz: 1_320,
        rx_carrier_hz: 28_074_000,
        rx_offset_hz: 1_320,
        proto: FtxProto::Ft8,
        prop: ferrite_core::ftx_qso::FtxProp::Terrestrial,
        submode: 0,
    };
    assert!(s.data().request(crate::data::Op::PutFtxQso(rec)));
    assert_eq!(s.data().ftx_qsos(), 1);

    // A State exchange is under way.
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    let list = s.data().ftx().unwrap();
    let rows = list.len();
    assert_eq!(list.mode(), crate::settings::QsoMode::State);
    assert!(list.has_pending_or_target(), "State exchange started");
    assert!(heard_index(list, b"CQ K1ABC JO62").is_some(), "the decode is listed");

    ftx::set_qso_mode(&mut app, s.data(), crate::settings::QsoMode::Stateless);
    let list = s.data().ftx().unwrap();
    assert_eq!(list.mode(), crate::settings::QsoMode::Stateless);
    assert!(!list.has_pending_or_target(), "the Stateless engine is fresh");
    assert_eq!(list.cq_state(), (ferrite_core::ftx_qso::CqState::Off, 0));
    assert_eq!(list.auto_level(), ferrite_core::ftx_qso::AutoLevel::Off);
    assert_eq!(list.len(), rows, "decoded rows stay");
    assert_eq!(s.data().ftx_qsos(), 1, "the flash log stays");

    // Back to State: that variant is fresh too.
    ftx::set_qso_mode(&mut app, s.data(), crate::settings::QsoMode::State);
    let list = s.data().ftx().unwrap();
    assert_eq!(list.mode(), crate::settings::QsoMode::State);
    assert!(!list.has_pending_or_target(), "the State engine is fresh");
    assert_eq!(list.len(), rows);
    assert_eq!(s.data().ftx_qsos(), 1);
}

/// An outside write of `ftx_qso_mode` converges on the next tick, through the same entry the settings row uses.
#[test]
fn external_qso_mode_write_converges_on_the_next_tick() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert_eq!(sample.data().ftx().unwrap().mode(), crate::settings::QsoMode::State, "State is the default");

    app.set.ftx_qso_mode = 0; // what `apply_settings` leaves: the byte changed, nothing else
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert_eq!(sample.data().ftx().unwrap().mode(), crate::settings::QsoMode::Stateless);

    app.set.ftx_qso_mode = 1;
    tick_app(&mut app, &mut now, &live, &sample, 50);
    assert_eq!(sample.data().ftx().unwrap().mode(), crate::settings::QsoMode::State);
}

/// The `QSO mode` row's held-arrow `Repeat` is a no-op: it changes neither the setting nor the active engine.
#[test]
fn qso_mode_row_repeat_has_no_side_effect() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    for _ in 0..4 {
        app.knob(1, now, &sample);
        now += 50;
        app.tick(now, &live, &sample);
    }
    heard_line(&mut app, &sample, "CQ K1ABC JO62", 1_320);
    now = 1_050 + 15_500;
    app.tick(now, &live, &sample);
    click_heard(&mut app, &mut now, &sample, &live, b"CQ K1ABC JO62");
    let list = sample.data().ftx().unwrap();
    let rows = list.len();
    assert_eq!(list.mode(), crate::settings::QsoMode::State);
    assert!(list.has_pending_or_target());
    assert!(heard_index(list, b"CQ K1ABC JO62").is_some());

    // Row 7 of the settings page, then hold ▶ (Repeat).
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 7, ..f });
    }
    app.key_down(Key::Right, now, &sample);
    for _ in 0..80 {
        now += 10;
        app.tick(now, &live, &sample);
    }
    app.key_up(Key::Right, now, &sample);
    now += 50;
    app.tick(now, &live, &sample);

    assert_eq!(app.set.ftx_qso_mode, 1, "the mode did not change");
    let list = sample.data().ftx().unwrap();
    assert_eq!(list.mode(), crate::settings::QsoMode::State, "the engine was not swapped");
    assert!(list.has_pending_or_target(), "the State exchange was not reset");
    assert_eq!(list.len(), rows, "the decoded list was not reset");
}

/// State's PTT1 still runs the receive-only refusal first: a band below 18 MHz says why and arms nothing.
#[test]
fn state_ptt_a_refuses_receive_only_band() {
    use ferrite_core::keys::PTT_A;

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);

    // 20 m is receive-only: the CQ entry must not hide that refusal.
    let list = sample.data().ftx().unwrap();
    assert_eq!(list.mode(), crate::settings::QsoMode::State);
    assert!(!list.has_pending_or_target());
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_A), now, &sample);
    assert_eq!(toast(&app).as_deref(), Some("Receive only here"));
    assert!(!sample.data().ftx().unwrap().has_pending_or_target());
    assert!(!drain_cmds(&mut app).iter().any(|c| matches!(
        c,
        RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. }
    )));
}

/// PTT1 in State opens the engine's CQ on the pressed slot's parity, and a second press closes it. The CQ is a
/// real frame on air (the same TX shape the Stateless path uses), not a toast.
#[test]
fn state_ptt_a_opens_and_closes_cq() {
    use ferrite_core::ftx_qso::CqState;
    use ferrite_core::keys::PTT_A;

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    for _ in 0..4 {
        app.knob(1, now, &sample);
        now += 50;
        app.tick(now, &live, &sample);
    }
    // Exactly on a slot start inside the launch window: the CQ frame keys at once. The slot is odd.
    now = 1_050 + 15_000;
    app.tick(now, &live, &sample);
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_A), now, &sample);

    assert!(app_scr(&app).tx, "the CQ frame is on air");
    let list = sample.data().ftx().unwrap();
    assert_eq!(list.cq_state(), (CqState::Odd, CQ_MAX_REPEATS), "CQ on the pressed odd slot with its 12-send budget");
    assert!(list.state_qso().is_none(), "a CQ is not an exchange");
    assert_eq!(last_tx_text(list).as_deref(), Some(&b"CQ BG7NZL OL63"[..]));
    assert!(list.has_pending_or_target());

    // A second press turns the CQ off (Stateless's toggle semantics) and clears its queued frame.
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_A), now, &sample);
    assert_eq!(toast(&app).as_deref(), Some("CQ OFF"));
    let list = sample.data().ftx().unwrap();
    assert_eq!(list.cq_state().0, CqState::Off);
    assert!(!list.has_pending_or_target(), "the CQ is no longer armed");
}

/// A call addressed to us during a CQ takes it over: the engine locks that call, stops the CQ and arms the
/// reply (Report) to the call. The CQ counter is spent, not restarted.
#[test]
fn state_cq_is_taken_over_by_a_call() {
    use ferrite_core::ftx_qso::CqState;
    use ferrite_core::keys::PTT_A;

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    for _ in 0..4 {
        app.knob(1, now, &sample);
        now += 50;
        app.tick(now, &live, &sample);
    }
    // Slot N (odd): the CQ keys at once.
    now = 1_050 + 15_000;
    app.tick(now, &live, &sample);
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_A), now, &sample);
    assert!(app_scr(&app).tx);
    assert_eq!(sample.data().ftx().unwrap().cq_state().0, CqState::Odd);

    // The next slot (even) carries the answer to our CQ; our frame's slot has passed.
    now = 1_050 + 30_000;
    app.tick(now, &live, &sample);
    assert!(!app_scr(&app).tx);
    heard_line(&mut app, &sample, "BG7NZL K1ABC JO62", 1_320);

    let list = sample.data().ftx().unwrap();
    assert_eq!(list.cq_state().0, CqState::Off, "the CQ stopped");
    let q = list.state_qso().expect("the call took the CQ over");
    assert_eq!(q.call.as_bytes(), b"K1ABC");
    assert_eq!(q.reply.stage(), 2, "the answer to a CQ is our report");
    assert_eq!(q.tx_left, RETRIES, "the exchange's own budget, not the CQ's last count");
    assert!(q.odd, "the answer goes on the opposite slot to the call");
    assert!(list.has_pending_or_target());
}

/// Short OK on their TX2 (`MY THEM GRID`) starts at TX3.
#[test]
fn state_ok_on_a_grid_addressed_to_us_starts_at_the_report() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    for _ in 0..4 {
        app.knob(1, now, &sample);
        now += 50;
        app.tick(now, &live, &sample);
    }
    now = 1_050 + 15_000;
    app.tick(now, &live, &sample);

    heard_line(&mut app, &sample, "BG7NZL K1ABC JO62", 1_320);
    click_heard(&mut app, &mut now, &sample, &live, b"BG7NZL K1ABC JO62");
    let q = sample.data().ftx().unwrap().state_qso().expect("their grid armed a reply");
    assert_eq!(q.reply, Reply::Report(-8));
    assert_eq!(q.call.as_bytes(), b"K1ABC");
    let text = q.reply.text(app.set.callsign.as_bytes(), ftx::effective_grid4(&app, sample.data()), q.call.as_bytes());
    assert_eq!(text.as_bytes(), b"K1ABC BG7NZL -08");
}

/// The CQ repeats while nobody answers, then stops by itself after the engine's `CQ_MAX_REPEATS` sends. No frame may
/// keep leaving after the budget is spent.
#[test]
fn state_cq_stops_after_twelve_sends() {
    use ferrite_core::ftx_qso::CqState;
    use ferrite_core::keys::PTT_A;

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let mut live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    for _ in 0..4 {
        app.knob(1, now, &sample);
        now += 50;
        app.tick(now, &live, &sample);
    }
    now = 1_050 + 15_000;
    app.tick(now, &live, &sample);
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_A), now, &sample);
    assert!(app_scr(&app).tx, "send 1 of 12");

    let mut sends = 1u16;
    let mut launched_at = now;
    let mut prev_tx = app_scr(&app).tx;
    let mut tx_done = 0u8;
    let mut steps = 0;
    while sends < u16::from(CQ_MAX_REPEATS) || sample.data().ftx().unwrap().cq_state().0 != CqState::Off {
        now += 500;
        app.tick(now, &live, &sample);
        let tx = app_scr(&app).tx;
        if !prev_tx && tx {
            sends += 1;
            launched_at = now;
        }
        prev_tx = tx;
        // The Radio reports each finished frame; the engine spends one repeat and re-arms the next.
        if tx && now.saturating_sub(launched_at) >= 12_000 {
            tx_done += 1;
            live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done };
            app.tick(now, &live, &sample);
            prev_tx = app_scr(&app).tx;
        }
        steps += 1;
        assert!(steps < 2000, "the CQ budget must be bounded");
    }

    assert_eq!(sends, u16::from(CQ_MAX_REPEATS), "exactly the engine's 12 sends");
    let list = sample.data().ftx().unwrap();
    assert_eq!(list.cq_state().0, CqState::Off, "the CQ stopped itself");
    assert!(!list.has_pending_or_target());
    assert!(!list.in_flight());

    // Nothing keeps leaving afterwards: once the last frame ends, the screen stays idle.
    let mut idle = false;
    let mut keyed_again = false;
    for _ in 0..60 {
        now += 1_000;
        app.tick(now, &live, &sample);
        if app_scr(&app).tx {
            if idle {
                keyed_again = true;
            }
        } else {
            idle = true;
        }
    }
    assert!(idle, "the last CQ frame ended");
    assert!(!keyed_again, "no frame leaves after the budget is spent");
    assert_eq!(sample.data().ftx().unwrap().cq_state().0, CqState::Off);
}

/// A CQ on a band the TX plan refuses must stay bounded by the same starvation cutoff as an exchange: after
/// [`STATE_STARVE_SLOTS`] refused due frames it is dropped instead of retrying for ever.
#[test]
fn state_cq_on_a_refused_band_is_bounded() {
    use ferrite_core::ftx_qso::CqState;
    use ferrite_core::keys::PTT_A;

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 22_217_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    // FT8_BANDS[16] is 1.25 m: the default ITU plan refuses to transmit there.
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 16, ..f });
    }
    now = 1_050 + 15_000;
    app.tick(now, &live, &sample);
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_A), now, &sample);
    assert!(!app_scr(&app).tx, "the TX plan refused the CQ frame");
    assert_eq!(sample.data().ftx().unwrap().cq_state().0, CqState::Odd, "the CQ is still armed");

    let mut slots = 0;
    while sample.data().ftx().unwrap().has_pending_or_target() {
        now += 15_000;
        app.tick(now, &live, &sample);
        slots += 1;
        assert!(slots <= 8, "a CQ that never keys must be bounded");
    }
    assert_eq!(sample.data().ftx().unwrap().cq_state().0, CqState::Off);
    assert_eq!(toast(&app).as_deref(), Some("QSO abandoned"), "one give-up toast");
    assert!(!app_scr(&app).tx);
}

/// State's PTT2 stays a report-only key: it never touches the CQ or the exchange.
#[test]
fn state_ptt_b_still_only_toasts() {
    use ferrite_core::ftx_qso::CqState;
    use ferrite_core::keys::{PTT_A, PTT_B};

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let sample = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &sample, 50);
    for _ in 0..4 {
        app.knob(1, now, &sample);
        now += 50;
        app.tick(now, &live, &sample);
    }

    app.key_down(Key::Ptt(PTT_B), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_B), now, &sample);
    assert_eq!(toast(&app).as_deref(), Some("No auto in State"));
    assert!(!sample.data().ftx().unwrap().has_pending_or_target());

    // Even with a CQ running, PTT2 changes nothing.
    now = 1_050 + 15_000;
    app.tick(now, &live, &sample);
    app.key_down(Key::Ptt(PTT_A), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_A), now, &sample);
    assert_eq!(sample.data().ftx().unwrap().cq_state().0, CqState::Odd);
    app.key_down(Key::Ptt(PTT_B), now, &sample);
    now += 40;
    app.key_up(Key::Ptt(PTT_B), now, &sample);
    assert_eq!(toast(&app).as_deref(), Some("No auto in State"));
    let list = sample.data().ftx().unwrap();
    assert_eq!(list.cq_state().0, CqState::Odd, "PTT2 did not touch the CQ");
    assert!(app_scr(&app).tx);
}

/// `#` on FT4 queues NRRW, and keeps a pending return to FT8.
#[test]
fn hash_on_ft4_queues_nrrw() {
    let (mut app, s, live, mut now) = ftx_app();
    put_ft4_band(&mut app, ftx::FT4_BAND_DEFAULT);
    app.key_down(Key::Hash, now, &s);
    now += 40;
    app.key_up(Key::Hash, now, &s);
    assert_eq!(app_scr(&app).pending_mode_win(), Some((FtxMode::Narrow, ftx::WIDE_DEFAULT)));
    assert_eq!(app_scr(&app).mode, FtxMode::Stream);
    assert!(app_scr(&app).ft4);

    if let Screen::Ftx(f) = app.screen() {
        let mut next = f;
        next.set_pending_full(FtxMode::Stream, f.win, FtxOp::Ft8);
        app.set.ftx_proto = 0;
        app.screen = Screen::Ftx(next);
    }
    app.key_down(Key::Hash, now, &s);
    now += 40;
    app.key_up(Key::Hash, now, &s);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8));
    assert_eq!(app_scr(&app).pending_mode_win(), Some((FtxMode::Narrow, ftx::WIDE_DEFAULT)));

    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { mode: FtxMode::Narrow, win: ftx::WIDE_DEFAULT, pending: 0, ..f });
    }
    let c = app.ftx_dsp_cfg(&live, &s).expect("FT4 claimed");
    assert_eq!((c.mode, c.center_hz, c.proto), (FtxMode::Narrow, 1_200, FtxProto::Ft4));
}

/// `0` while a frame is on the air does not wipe the list or stop the transmission.
#[test]
fn zero_during_transmit_leaves_the_list() {
    let (mut app, s, live, mut now) = ftx_app();
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_500);
    let n = s.data().ftx().unwrap().len();
    assert!(n > 0);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: true, ..f });
    }
    app.key_down(Key::Digit(0), now, &s);
    now += 40;
    app.key_up(Key::Digit(0), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("In progress"));
    assert_eq!(s.data().ftx().unwrap().len(), n);
    assert!(app_scr(&app).tx);
}

/// A completion from the peer's RRR/RR73 logs the TX offset of the frame we last put on air, not 0.
#[test]
fn state_receive_completion_logs_the_last_tx_offset() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    assert!(app_scr(&app).tx, "the Grid frame is on air");
    let sent_hz = app.set.ftx_tx_hz;
    assert_ne!(sent_hz, 0);

    // In the next peer slot, the RX path logs using the offset we actually sent.
    now = 1_050 + 30_500;
    app.tick(now, &live, &s);
    assert!(!app_scr(&app).tx);
    heard_line(&mut app, &s, "BG7NZL K1ABC -12", 1_320);
    heard_line(&mut app, &s, "BG7NZL K1ABC RR73", 1_320);
    assert_eq!(s.data().ftx_qsos(), 1);
    let rec = s.data().ftx_qso(0).unwrap();
    assert_eq!(rec.peer_call.as_str(), "K1ABC");
    assert_ne!(rec.tx_offset_hz, 0, "the responder's record must not say TX 0 Hz");
    assert_eq!(rec.tx_offset_hz, sent_hz, "the log carries the last frame's offset");
    assert_eq!(
        rec.tx_freq_hz,
        rec.rx_carrier_hz + u32::from(sent_hz),
        "the log carries the last frame's TX carrier, not 0"
    );
}

/// C-1: a refused frame never receives a `tx_done`. At the next slot boundary its in-flight mark must go, so
/// the launch guard cannot lock FTX out for ever and the next frame really goes out.
#[test]
fn refused_frame_is_abandoned_at_the_next_slot_and_the_next_frame_launches() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    let list = s.data().ftx().unwrap();
    assert!(app_scr(&app).tx);
    assert!(list.in_flight(), "the frame is in flight");

    // The Radio refused it: `tx_done` never moves. At the next slot boundary the mark must be dropped, even
    // though no new command or refusal status reached the App.
    now = 1_050 + 30_100;
    app.tick(now, &live, &s);
    let list = s.data().ftx().unwrap();
    assert!(!list.in_flight(), "a frame from the past slot cannot still be in flight");
    assert!(!app_scr(&app).tx);

    // The next matching slot really keys again (without the C-1 fix the guard keeps refusing here).
    now = 1_050 + 45_500;
    app.tick(now, &live, &s);
    assert!(app_scr(&app).tx, "the next frame was launched");
    let list = s.data().ftx().unwrap();
    assert!(list.in_flight());
    assert_eq!(last_tx_text(list).as_deref(), Some(&b"K1ABC BG7NZL OL63"[..]));
}

/// C-2: the same `stage` on another call is not the exchange the frame belonged to. An old Grid's `tx_done`
/// must not consume the new Grid's retry budget.
#[test]
fn old_frame_tx_done_does_not_advance_a_same_stage_other_call() {

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let mut live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    heard_line(&mut app, &s, "CQ K2XYZ FN31", 1_400);

    // Arm A past the window, launch its Grid in slot 1, then click B while that frame flies.
    now = 1_050 + 10_000;
    app.tick(now, &live, &s);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    assert!(app_scr(&app).tx);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K2XYZ FN31");
    let list = s.data().ftx().unwrap();
    let b = list.state_qso().expect("B is the current exchange");
    assert_eq!(b.call.as_bytes(), b"K2XYZ");
    assert_eq!(b.reply.stage(), 1);
    assert_eq!(b.tx_left, RETRIES);

    // A's tx_done arrives. Same stage (Grid), different call: B must keep its full retry budget.
    live.mode = ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    now += 100;
    app.tick(now, &live, &s);
    let list = s.data().ftx().unwrap();
    let b = list.state_qso().expect("B is still the current exchange");
    assert_eq!(b.call.as_bytes(), b"K2XYZ");
    assert_eq!(b.tx_left, RETRIES, "the old Grid's tx_done consumed B's retry");
    assert_eq!(s.data().ftx_qsos(), 0, "Grid is not a completed exchange");
}

/// B-1a: an outside write of `ftx_qso_mode` converges even while a State exchange is armed but cannot key.
/// The old guard asked the engine for `has_target`, which a State exchange never clears, so the setting was
/// silently lost. Converging must also stay off a frame that is on the air or in flight.
#[test]
fn external_qso_mode_write_converges_over_an_exchange_that_never_keys() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 22_217_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    // FT8_BANDS[16] is 1.25 m: the default ITU plan refuses to transmit there.
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 16, ..f });
    }
    // Past the start window: the click arms Grid for the next matching slot and sends nothing yet.
    now = 1_050 + 10_000;
    app.tick(now, &live, &s);
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    assert_eq!(s.data().ftx().unwrap().mode(), crate::settings::QsoMode::State);
    assert!(s.data().ftx().unwrap().state_qso().is_some(), "the exchange is armed");
    assert!(!app_scr(&app).tx, "nothing keyed");

    // Its due slot tries and is refused: the exchange stays armed but unsendable.
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    assert!(s.data().ftx().unwrap().state_qso().is_some(), "still armed");
    assert!(!app_scr(&app).tx, "the frame was refused");
    assert!(!s.data().ftx().unwrap().in_flight());

    // An outside writer changes the saved mode (what `apply_settings` leaves: the byte only).
    while app.pop_cmd().is_some() {}
    app.set.ftx_qso_mode = 0;
    now = 1_050 + 30_500;
    app.tick(now, &live, &s);
    let list = s.data().ftx().unwrap();
    assert_eq!(list.mode(), crate::settings::QsoMode::Stateless, "the setting landed over the stale exchange");
    assert!(list.state_qso().is_none(), "the switch dropped the old exchange");
    // Nothing was on the air, so the switch itself emits no key-up/cut command.
    assert!(!drain_cmds(&mut app).iter().any(|c| matches!(
        c,
        RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. }
    )));

    // Already consistent: another boundary neither swaps the engine again nor sends anything.
    now += 15_000;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx().unwrap().mode(), crate::settings::QsoMode::Stateless);
    assert!(drain_cmds(&mut app).iter().all(|c| !matches!(
        c,
        RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. }
    )));
}

/// B-1b: an exchange that can never key is dropped after [`STATE_STARVE_SLOTS`] tried slots, so later decodes
/// neither re-arm it nor repeat the refusal toast. A band that can transmit is untouched.
#[test]
fn unsendable_state_exchange_is_dropped_after_a_few_slots() {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 22_217_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 16, ..f });
    }
    // 1.25 m: the click arms an exchange the default TX plan will always refuse.
    now = 1_050 + 10_000;
    app.tick(now, &live, &s);
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    assert!(s.data().ftx().unwrap().state_qso().is_some(), "the exchange started");

    // Its due slot: the frame is refused before key-up; the boundary after it counts the starved slot.
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    assert!(s.data().ftx().unwrap().state_qso().is_some());
    assert!(!app_scr(&app).tx, "the TX plan refused the frame");
    assert!(!s.data().ftx().unwrap().in_flight());
    assert_eq!(s.data().ftx().unwrap().state_starved(), 0, "counted at the boundary");

    let mut slots = 0;
    while s.data().ftx().unwrap().state_qso().is_some() {
        now += 15_000;
        app.tick(now, &live, &s);
        slots += 1;
        assert!(slots <= 8, "an unsendable exchange must be bounded");
    }
    assert_eq!(toast(&app).as_deref(), Some("QSO abandoned"), "one give-up toast");
    assert!(!s.data().ftx().unwrap().has_pending_or_target());

    // A later decode does not revive it: no re-arm and no repeated refusal toast.
    heard_line(&mut app, &s, "CQ K2XYZ FN31", 1_400);
    now += 15_000;
    app.tick(now, &live, &s);
    let list = s.data().ftx().unwrap();
    assert!(list.state_qso().is_none(), "the dropped exchange stays dropped");
    assert!(!list.has_pending_or_target(), "a new decode did not re-arm it");
    assert!(!app_scr(&app).tx);

    // Control: 10 m can transmit, so the same setup keys every matching slot and is never abandoned.
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll {
        mode: ferrite_core::msg::ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    now = 1_050 + 10_000;
    app.tick(now, &live, &s);
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC JO62");
    now = 1_050 + 15_500;
    app.tick(now, &live, &s);
    assert!(app_scr(&app).tx, "the 10 m frame keyed");
    assert!(s.data().ftx().unwrap().in_flight());
    for _ in 0..6 {
        now += 15_000;
        app.tick(now, &live, &s);
    }
    let list = s.data().ftx().unwrap();
    assert!(list.state_qso().is_some(), "a transmittable exchange is not abandoned");
    assert_eq!(list.state_starved(), 0, "it never starved");
}

// ---- T4-02a: RS-44 as the 11th FT4 band item (link only, no satellite QSO) ----

const SAT_HERE: (i32, i32, i32) = (45_300_000, -75_600_000, 70);

fn attach_sat_sample(app: &mut crate::App) {
    use ferrite_core::sat::data::Live;
    app.sat_attach(std::boxed::Box::leak(std::boxed::Box::new(Live::new(crate::sat::SimSats::new(crate::sat::sample())))));
    app.sat_clock(Some(crate::sat::SIM_T0), true, Some(SAT_HERE));
}

fn put_ft4_band(app: &mut crate::App, band: u8) {
    app.set.ftx_proto = 1; // the saved target follows the active protocol (P-1)
    app.set.ftx_prop = ferrite_core::ftx_qso::FtxProp::Terrestrial.byte();
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { ft4: true, sat: false, band, sub: 0, ..s });
    }
}

/// Direct SAT-mode screen fixture (bypasses the entry path): first satellite, its default dial, saved target SAT.
fn put_sat(app: &mut crate::App) {
    app.set.ftx_proto = 1;
    app.set.ftx_prop = ferrite_core::ftx_qso::FtxProp::Satellite.byte();
    app.set.ftx_sat_name = 44_909;
    let sub = crate::ftx::default_sub_for(app, &crate::ftx_sat::RS44_PROFILE);
    if let Screen::Ftx(s) = app.screen() {
        app.screen = Screen::Ftx(Ftx { ft4: true, sat: true, band: 0, sub, ..s });
    }
}

fn ftx_app() -> (crate::App, Sample, LiveAll, u32) {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    now += 50;
    app.tick(now, &live, &s);
    (app, s, live, now)
}

fn sat_live(tx_done: u8, miss: u8, miss_why: SatTxMiss) -> LiveAll {
    LiveAll { mode: ModeLive::Sat { rssi: -100, open: false, tx_done, miss, miss_why }, ..Default::default() }
}

/// A fresh FTX screen on the satellite item with RX+TX enabled, the sample RS-44 record, time and observer,
/// one tick done (link tuned and `ModeLive::Sat` primed at zero) and the command queue drained.
fn sat_tx_app() -> (crate::App, Sample, LiveAll, u32) {
    let (mut app, s, _, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    let live = sat_live(0, 0, SatTxMiss::None);
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_sat(&mut app);
    set_sat_sub(&mut app, 0); // the legacy satellite-behaviour fixture pins sub 0; entry default is tested separately
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    (app, s, live, now)
}

fn utc_ms(app: &crate::App, _s: &Sample) -> u64 {
    app.utc_ms_now().unwrap_or(0)
}

/// Advance the App clock to UTC millisecond `target_ms` without ticking along the way.
fn jump_utc(app: &crate::App, s: &Sample, now: &mut u32, target_ms: u64) {
    let cur = utc_ms(app, s);
    assert!(target_ms >= cur, "target {target_ms} behind current {cur}");
    *now += u32::try_from(target_ms - cur).expect("delta fits u32");
}

/// Seed the satellite attribution ring for `slot` with `sub` and feed one decoded line at `hz`.
#[allow(clippy::too_many_arguments)]
fn sat_feed_text_snr(
    app: &mut crate::App,
    s: &Sample,
    text: &str,
    slot: u32,
    sub: u8,
    hz: u16,
    slope_q8: i16,
    init_q8: i16,
    snr: i8,
) {
    s.data().ftx().unwrap().sat_attribute_tune(u64::from(slot), sub, 0);
        let p = ftx::pack_ftx(text).expect("encode");
    app.ftx_heard_ft4(s, &p, hz * 10, snr, 6, 0, slot, slope_q8, init_q8);
}

fn sat_feed_text(app: &mut crate::App, s: &Sample, text: &str, slot: u32, sub: u8, hz: u16, slope_q8: i16, init_q8: i16) {
    sat_feed_text_snr(app, s, text, slot, sub, hz, slope_q8, init_q8, -8);
}

/// The downlink rate prediction the residual check compares against, computed independently from the
/// RS-44 sample record (same block-2 reference formula as the old RS-44 residual).
fn sat_expected_rate(app: &crate::App, slot: u32) -> i32 {
    let sat = crate::ftx::record(app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 record");
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let plan = dop
        .plan(u64::from(slot) * ferrite_core::ftx_ft4::FT4_SLOT_MS + u64::from(ferrite_core::ftx_ft4::FT4_NOM_START_MS), tp.down)
        .expect("plan");
    let ref_symbol = crate::ftx_sat::SLOPE_REF_SYMBOL;
    let quarter = i64::from(ref_symbol) * 2 + 1 + 34 + 37;
    let dt_ms = quarter * 48 / 4;
    let carried = i64::from(plan.accel) * dt_ms;
    let carried = if carried >= 0 { (carried + 500) / 1000 } else { (carried - 500) / 1000 };
    (i64::from(plan.rate) + carried) as i32
}

/// A satellite State exchange at `RR73` with its RR73 frame launched and in flight.
fn sat_rr73_in_flight() -> (crate::App, Sample, LiveAll, u32) {
    let (mut app, s, live, mut now) = sat_tx_app();
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let slot = if p.elapsed_ms < 2000 { p.slot } else { p.slot + 1 };
    let target = slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 2000;
    jump_utc(&app, &s, &mut now, target);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    let slot = slot as u32;
    sat_feed_text(&mut app, &s, "BG7NZL K1ABC FN42", slot, 0, 1200, crate::ftx_sat::SLOPE_UNKNOWN_Q8, crate::ftx_sat::SLOPE_UNKNOWN_Q8);
    click_heard(&mut app, &mut now, &s, &live, b"BG7NZL K1ABC FN42");
    assert_eq!(s.data().ftx().unwrap().state_qso().unwrap().reply, Reply::Report(-8));
    let slot = slot + 2;
    sat_tick_utc(&mut app, &s, &live, &mut now, u64::from(slot - 1) * ftx_ft4::FT4_SLOT_MS + 600);
    sat_tick_utc(&mut app, &s, &live, &mut now, u64::from(slot) * ftx_ft4::FT4_SLOT_MS + 600);
    sat_feed_text(&mut app, &s, "BG7NZL K1ABC R-12", slot, 0, 1200, crate::ftx_sat::SLOPE_UNKNOWN_Q8, crate::ftx_sat::SLOPE_UNKNOWN_Q8);
    let q = s.data().ftx().unwrap().state_qso().expect("exchange");
    assert_eq!(q.reply, ferrite_core::ftx_state::Reply::Rr73, "the exchange is at RR73");
    assert_eq!(s.data().ftx_qsos(), 1, "TX4 logs before RR73 launches");
    let reply_slot = u64::from(slot) + 1;
    let target_ms = reply_slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600;
    jump_utc(&app, &s, &mut now, target_ms);
    tick_app(&mut app, &mut now, &live, &s, 0);
    assert!(app_scr(&app).tx, "the RR73 frame launched");
    assert!(s.data().ftx().unwrap().in_flight(), "the RR73 frame is in flight");
    let _ = drain_cmds(&mut app);
    (app, s, live, now)
}

#[test]
fn sat_band_item_knob_sub_dial_titles_and_link() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_ft4_band(&mut app, 9); // FT4 2m (144.170 MHz)
    app.set.ftx_band = ftx::encode_band(FtxProto::Ft4, 9);
    now += 50;
    app.tick(now, &live, &s);
    let _ = drain_cmds(&mut app);

    // Queue SAT on the Mode row just before the next 7.5 s boundary, then land it.
    let utc_ms_now = app.utc_ms_now().expect("a clock");
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms_now);
    let into_next = (p.slot + 1) * ferrite_core::ftx_ft4::FT4_SLOT_MS + 100;
    if into_next.saturating_sub(utc_ms_now) > 1_500 {
        now += u32::try_from(into_next - utc_ms_now - 1_000).expect("delta");
        app.tick(now, &live, &s);
    }
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Sat));
    assert!(!ftx::is_sat(&app_scr(&app)), "still ground until the boundary");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    let utc_now = app.utc_ms_now().expect("a clock");
    let p = ferrite_core::ftx_ft4::slot_phase(utc_now);
    let next = (p.slot + 1) * ferrite_core::ftx_ft4::FT4_SLOT_MS + 50;
    now += u32::try_from(next.saturating_sub(utc_now)).expect("delta");
    let _ = drain_cmds(&mut app);
    app.tick(now, &live, &s);

    // The boundary enters SAT on its default dial (435.612 MHz) and opens the link in the same tick.
    let f = app_scr(&app);
    assert_eq!((f.band, f.sub, f.sat, f.ft4), (0, 2, true, true));
    assert!(ftx::is_sat(&f));
    assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200));
    assert_eq!(app.set.ftx_prop, ferrite_core::ftx_qso::FtxProp::Satellite.byte());
    assert_eq!(app.set.ftx_sat_name, 44_909);
    assert_eq!(app.set.ftx_band, ftx::encode_band(FtxProto::Ft4, 9), "SAT switch does not touch ftx_band");
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::FtxRx { freq, .. } if *freq != 0)), "{c:?}");
    let sat = crate::ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).unwrap();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).unwrap();
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 2).unwrap();
    let slot = crate::ftx::rx_slot(&app);
    let d = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).unwrap();
    let want = d.downlink_lo(slot * 7_500 + 500, dial).unwrap();
    assert!(c.contains(&RadioCmd::SatZif(true)), "same-tick link open: {c:?}");
    assert!(c.contains(&RadioCmd::SatRx(want.sat_rx)), "{c:?}");
    assert!(c.iter().position(|x| *x == RadioCmd::SatZif(true)).unwrap() < c.iter().position(|x| *x == RadioCmd::SatRx(want.sat_rx)).unwrap());
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NEW);

    // Status line and slot title show the default dial.
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "RS-44 435.612"), "{v:#?}");
    let title = match s.data().ftx().and_then(|l| l.at(0)) {
        Some(ftx::Item::Title(text, len)) => std::string::String::from_utf8_lossy(&text[..len as usize]).into_owned(),
        other => panic!("title, got {other:?}"),
    };
    assert!(title.ends_with(" 435.612 RX"), "{title:?}");

    // DSP config: independent satellite token 0x80 (never FT8/FT4 band ids), stream FT4, 1500 Hz, no invert.
    let cfg = app.ftx_dsp_cfg(&live, &s).expect("sat decoder claimed");
    assert_eq!(cfg.band, 0x80);
    assert_eq!((cfg.mode, cfg.center_hz, cfg.invert, cfg.proto), (FtxMode::Stream, 1_500, false, FtxProto::Ft4));
    assert_eq!(cfg.freq_slope_c_hz_s, i16::try_from(want.freq_slope_c_hz_s).unwrap());
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { mode: FtxMode::Narrow, ..f });
    }
    let narrow = app.ftx_dsp_cfg(&live, &s).expect("sat NRRW claimed");
    assert_eq!((narrow.mode, narrow.center_hz, narrow.proto), (FtxMode::Narrow, 1_200, FtxProto::Ft4));
    assert_eq!(narrow.freq_slope_c_hz_s, cfg.freq_slope_c_hz_s, "NRRW keeps the downlink slope");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { mode: FtxMode::Stream, ..f });
    }

    // ◀▶ steps 1 kHz: left twice reaches 435.610, another left wraps to 57, right wraps to 0.
    tap_app(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app_scr(&app).sub, 1);
    assert_eq!(ftx::sat_dial(&app, &app_scr(&app)), Some(43_561_100));
    tap_app(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app_scr(&app).sub, 0);
    assert_eq!(ftx::sat_dial(&app, &app_scr(&app)), Some(43_561_000), "435.610 MHz is reachable");
    let title = match s.data().ftx().and_then(|l| l.at(0)) {
        Some(ftx::Item::Title(text, len)) => std::string::String::from_utf8_lossy(&text[..len as usize]).into_owned(),
        other => panic!("title, got {other:?}"),
    };
    assert!(title.ends_with(" 435.610 RX"), "{title:?}");
    tap_app(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app_scr(&app).sub, 57, "0 - 1 wraps to 57");
    assert_eq!(ftx::sat_dial(&app, &app_scr(&app)), Some(43_566_700));
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).sub, 0, "57 + 1 wraps to 0");
    for i in 1..=57u8 {
        tap_app(&mut app, &mut now, &live, &s, Key::Right);
        assert_eq!(app_scr(&app).sub, i);
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).sub, 0, "57 + 1 wraps to 0 again");

    // A held ◀▶ repeats through the sub-dials (no 57-item clamp).
    let before = app_scr(&app).sub;
    app.key_down(Key::Right, now, &s);
    for _ in 0..80 {
        now += 10;
        app.tick(now, &live, &s);
    }
    app.key_up(Key::Right, now, &s);
    now += 50;
    app.tick(now, &live, &s);
    assert_ne!(app_scr(&app).sub, before, "a held arrow repeats steps");

    // The knob in SAT never leaves the satellite, changes its sub or writes the ground band preference.
    let sub_before = app_scr(&app).sub;
    let band_before = app.set.ftx_band;
    let _ = drain_cmds(&mut app);
    app.knob(1, now, &s);
    let f = app_scr(&app);
    assert!(ftx::is_sat(&f), "knob in SAT stays in SAT");
    assert_eq!((f.band, f.sub), (0, sub_before), "one satellite: the turn changes neither item nor sub");
    assert_eq!(app.set.ftx_band, band_before, "SAT knob never writes ftx_band");
    assert_eq!(app.set.ftx_sat_name, 44_909);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatZif(false) | RadioCmd::SatRx(0) | RadioCmd::FtxRx { .. })), "{c:?}");
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NEW, "link ownership is kept");

    // Leaving the screen with BACK tears the link down at once (`SatZif(false)` + `SatRx(0)`).
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Exit, now, &s);
    now += 100;
    app.key_up(Key::Exit, now, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert_eq!(app.screen(), Screen::Home);
}

#[test]
fn sat_gates_status_texts_dsp_and_gps_demand() {
    let (mut app, s, live, mut now) = ftx_app();
    put_sat(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let f = app_scr(&app);

    // No RS-44 record: no data, no dial, no decoder.
    assert_eq!(ftx::sat_gate(&app, &f), Some("no data"));
    assert_eq!(ftx::sat_dial(&app, &f), None);
    assert!(app.ftx_dsp_cfg(&live, &s).is_none());

    // Record and pair, no time / no observer.
    attach_sat_sample(&mut app);
    app.sat_clock(None, false, Some(SAT_HERE));
    assert_eq!(ftx::sat_gate(&app, &f), Some("need time"));
    assert!(app.ftx_dsp_cfg(&live, &s).is_none());
    app.sat_clock(Some(crate::sat::SIM_T0), true, None);
    assert_eq!(ftx::sat_gate(&app, &f), Some("need place"));
    assert!(app.ftx_dsp_cfg(&live, &s).is_none());

    // Complete: 435.610 shown and the FT4 decoder claimed at band 10.
    app.sat_clock(Some(crate::sat::SIM_T0), true, Some(SAT_HERE));
    assert_eq!(ftx::sat_gate(&app, &f), None);
    assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200));
    assert_eq!(app.ftx_dsp_cfg(&live, &s).expect("claimed").band, 0x80);

    // GPS Auto: the satellite item asks for a position unless a fixed one stands in.
    assert!(!app.settings().fixed_on);
    assert!(crate::gpsdata::needs(&app, false).sat);
    crate::gpsdata::auto_step(&mut app, &s, false, 60_000);
    assert!(app.gps_cfg().on, "Auto powers the GPS for the satellite item");
    app.settings_mut().fixed_on = true;
    assert!(!crate::gpsdata::needs(&app, false).sat, "a fixed position stands in");
    app.settings_mut().fixed_on = false;

    // A record whose pair is not the valid 2 m / 70 cm RS-44 pair: no usable pair, no decoder.
    {
        use ferrite_core::sat::{Kind, Transponder};
        let mut list = crate::sat::sample();
        let sat = list.iter_mut().find(|s| s.id == 44_909).unwrap();
        sat.tps = [
            Transponder { up: 14_593_500, down: 43_560_500, tone: 0, arm: 0, kind: Kind::Beacon },
            Transponder::default(),
            Transponder::default(),
            Transponder::default(),
            Transponder::default(),
        ];
        sat.ntp = 1;
        use ferrite_core::sat::data::Live;
        app.sat_attach(std::boxed::Box::leak(std::boxed::Box::new(Live::new(crate::sat::SimSats::new(list)))));
        app.sat_clock(Some(crate::sat::SIM_T0), true, Some(SAT_HERE));
    }
    assert_eq!(ftx::sat_gate(&app, &f), Some("no usable pair"));
    assert!(app.ftx_dsp_cfg(&live, &s).is_none());

    // Low Power Mode refuses first.
    app.settings_mut().lpm = 1;
    now += 100;
    app.tick(now, &live, &s);
    assert!(app.low_power());
    assert_eq!(ftx::sat_gate(&app, &f), Some("Low Power Mode"));
    app.screen = Screen::Ftx(f);
    assert!(app.ftx_dsp_cfg(&live, &s).is_none());
}

#[test]
fn sat_link_owner_is_the_ftx_item() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_eq!(c.iter().filter(|c| matches!(c, RadioCmd::SatRx(f) if *f != 0)).count(), 1, "one owner tunes: {c:?}");
    assert_eq!(app.ftx_dsp_cfg(&live, &s).unwrap().band, 0x80);
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NEW);

    // Leaving the item releases the owner and stops the downlink.
    app.back();
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatRx(0)), "the item stops its downlink: {c:?}");
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NONE);
    assert!(!ftx::sat_link_open(&app));
}

// ---- T4-02b: satellite QSO transmit, attribution and frame feedback ----

fn has_tx_mark(list: &FtxLive) -> bool {
    (0..list.len()).any(|i| match list.at(i) {
        Some(ftx::Item::Tx { .. }) => true,
        Some(ftx::Item::Title(t, n)) => t[..n as usize].ends_with(b" TX"),
        _ => false,
    })
}

#[test]
fn sat_item_ptt_launches_sat_ftx_commands_with_uplink_plan() {
    let (mut app, s, live, mut now) = sat_tx_app();
    // Put the clock 600 ms into the next FT4 slot (inside the start window, on a matching parity).
    let p0 = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let slot = p0.slot + 1;
    let target_ms = slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600;
    jump_utc(&app, &s, &mut now, target_ms);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);

    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    assert_eq!((p.slot, p.elapsed_ms), (slot, 600));
    let sat = crate::ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 record");
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let audio = app.set.ftx_tx_hz;
    let region = app.set.tx_region();
    let actual = p.boundary_ms + u64::from(p.elapsed_ms.max(ferrite_core::ftx_ft4::FT4_NOM_START_MS));
    let up = dop
        .uplink_plan(&crate::ftx_sat::RS44_PROFILE, tp, actual, dial, audio, region, false)
        .expect("uplink plan");

    let f = app_scr(&app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);

    // The ground half-duplex key-up and the voice uplink commands are never sent.
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::FtxTx { .. } | RadioCmd::SatUp(_) | RadioCmd::SatTone { .. } | RadioCmd::FtxRx { .. }
        )),
        "{c:?}"
    );
    let pos = |pred: &dyn Fn(&RadioCmd) -> bool| c.iter().position(pred).unwrap_or_else(|| panic!("missing in {c:?}"));
    let p_proto = pos(&|x| matches!(x, RadioCmd::FtxProto(1)));
    let p_dop = pos(&|x| matches!(x, RadioCmd::FtxDoppler { .. }));
    let p_tone = pos(&|x| matches!(x, RadioCmd::FtxTones { .. }));
    let p_plan = pos(&|x| matches!(x, RadioCmd::TxPlan { .. }));
    let p_sat = pos(&|x| matches!(x, RadioCmd::SatFtxTx { .. }));
    assert!(p_proto < p_dop && p_dop < p_tone && p_tone < p_plan && p_plan < p_sat, "order: {c:?}");
    assert!(c.iter().filter(|x| matches!(x, RadioCmd::FtxTones { .. })).count() >= 1);

    let expected_dop = RadioCmd::FtxDoppler {
        start_chz: up.doppler.start_chz - 1000,
        rate_chz_s: up.doppler.rate_chz_s,
        accel_chz_s2: up.doppler.accel_chz_s2,
    };
    assert!(c.contains(&expected_dop), "Doppler residual split: {c:?}");
    let region_idx = txplan_region_index(region);
    assert!(c.contains(&RadioCmd::TxPlan { tx: up.tx, region: region_idx, extend: false, confirmed: false }), "{c:?}");
    assert!(c.contains(&RadioCmd::SatFtxTx { elapsed_ms: 600, audio_hz: 10, power: 0 }), "{c:?}");
    assert_eq!(f.band, 0);
    assert!(app_scr(&app).tx, "the satellite item sets the TX flag");
    assert!(s.data().ftx().unwrap().in_flight(), "the launched frame awaits its Satellite tx_done");
    assert!(has_tx_mark(s.data().ftx().unwrap()), "a TX title and row were recorded");
}

/// A non-zero RS44 XIT is the uplink the satellite key-up actually plans. The receive dial is not retuned.
#[test]
fn rs44_xit_is_the_uplink_the_satellite_frame_plans() {
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set.ftx_rs44_xit = -30;
    let p0 = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let slot = p0.slot + 1;
    let target_ms = slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600;
    jump_utc(&app, &s, &mut now, target_ms);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let sat = crate::ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 record");
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let actual = p.boundary_ms + u64::from(p.elapsed_ms.max(ferrite_core::ftx_ft4::FT4_NOM_START_MS));
    let up = dop
        .uplink_plan_xit(&crate::ftx_sat::RS44_PROFILE, tp, actual, dial, app.set.ftx_tx_hz, app.set.tx_region(), false, -30)
        .expect("trimmed plan");
    let plain = dop
        .uplink_plan(&crate::ftx_sat::RS44_PROFILE, tp, actual, dial, app.set.ftx_tx_hz, app.set.tx_region(), false)
        .expect("plain plan");
    assert_ne!(up.tx, plain.tx, "the trim moves the carrier");
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    let rx_before = c.iter().filter(|x| matches!(x, RadioCmd::SatRx(f) if *f != 0)).count();
    assert_eq!(rx_before, 0, "key-up does not retune the downlink: {c:?}");
    assert!(
        c.contains(&RadioCmd::TxPlan { tx: up.tx, region: txplan_region_index(app.set.tx_region()), extend: false, confirmed: false }),
        "the planned carrier is the trimmed one: {c:?}"
    );
}

fn txplan_region_index(r: ferrite_core::txplan::Region) -> u8 {
    ferrite_core::txplan::Region::ALL.iter().position(|&x| x == r).unwrap_or(0) as u8
}

#[test]
fn sat_item_slot_boundary_launches_pending_sat_tx() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};

    let (mut app, s, live, mut now) = sat_tx_app();
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let target = p.slot + 1;
    let tx_odd = (target & 1) != 0; // the next slot's parity: the frame is queued for it
    let resp = TxResponse {
        tx_odd,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "queued for the next slot");
    assert!(!app_scr(&app).tx);
    let target_ms = target * ferrite_core::ftx_ft4::FT4_SLOT_MS + 100;
    jump_utc(&app, &s, &mut now, target_ms);
    let _ = drain_cmds(&mut app);
    app.tick(now, &live, &s);

    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. } | RadioCmd::SatUp(_) | RadioCmd::SatTone { .. })),
        "{c:?}"
    );
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxProto(1))), "{c:?}");
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxDoppler { .. })), "{c:?}");
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxTones { .. })), "{c:?}");
    assert!(c.iter().any(|x| matches!(x, RadioCmd::TxPlan { .. })), "{c:?}");
    assert!(c.contains(&RadioCmd::SatFtxTx { elapsed_ms: 100, audio_hz: 10, power: 0 }), "{c:?}");
    assert!(!s.data().ftx().unwrap().has_pending_or_target(), "the due frame left the pending slot");
    assert!(app_scr(&app).tx);
    assert!(s.data().ftx().unwrap().in_flight());
    assert!(has_tx_mark(s.data().ftx().unwrap()), "a TX title and row were recorded");
}

#[test]
fn sat_protocol_switch_at_boundary_tears_down_in_same_tick() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    assert!(ftx::is_sat(&app_scr(&app)));

    // Move to the start of an FT4 slot, so the settings tap does not cross a boundary.
    let utc_ms = app.utc_ms_now().expect("a clock");
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms);
    let into_next = (p.slot + 1) * ferrite_core::ftx_ft4::FT4_SLOT_MS + 100;
    if into_next.saturating_sub(utc_ms) > 1_500 {
        now += u32::try_from(into_next - utc_ms - 1_000).expect("delta");
        app.tick(now, &live, &s);
    }
    toggle_proto(&mut app, &mut now, &live, &s);
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8));
    assert!(ftx::is_sat(&app_scr(&app)), "still on the satellite item until the boundary");

    let utc_ms = app.utc_ms_now().expect("a clock");
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms);
    let next = (p.slot + 1) * ferrite_core::ftx_ft4::FT4_SLOT_MS + 50;
    now += u32::try_from(next.saturating_sub(utc_ms)).expect("delta");
    let _ = drain_cmds(&mut app);
    app.tick(now, &live, &s);

    let c = drain_cmds(&mut app);
    let z = c.iter().position(|x| *x == RadioCmd::SatZif(false)).expect("SatZif(false) in the same tick");
    let r = c.iter().position(|x| *x == RadioCmd::SatRx(0)).expect("SatRx(0) in the same tick");
    assert!(z < r, "teardown order: {c:?}");
    assert!(!ftx::is_sat(&app_scr(&app)), "the protocol switch reset the band to ground");
}

struct RefusingData<'a> {
    s: &'a Sample,
    refuse: core::cell::Cell<bool>,
    calls: core::cell::Cell<u32>,
}

impl crate::data::Data for RefusingData<'_> {
    fn ftx(&self) -> Option<&crate::ftx::FtxLive> {
        Some(&self.s.ftx)
    }
    fn request(&self, op: crate::data::Op) -> bool {
        if matches!(op, crate::data::Op::PutFtxQso(_)) {
            self.calls.set(self.calls.get() + 1);
            if self.refuse.get() {
                return false;
            }
        }
        self.s.request(op)
    }
}

impl crate::chan::ChannelStore for RefusingData<'_> {
    fn zones(&self) -> crate::chan::ZoneId {
        self.s.zones()
    }
    fn zone_name(&self, zone: crate::chan::ZoneId) -> Option<crate::chan::Name> {
        self.s.zone_name(zone)
    }
    fn zone_len(&self, zone: crate::chan::ZoneId) -> u16 {
        self.s.zone_len(zone)
    }
    fn zone_at(&self, zone: crate::chan::ZoneId, i: u16) -> Option<crate::chan::Channel> {
        self.s.zone_at(zone, i)
    }
    fn count(&self) -> u16 {
        self.s.count()
    }
    fn data(&self) -> &dyn crate::data::Data {
        self
    }
}

/// The satellite DSP branch keeps the shared FT4 decoder claimed while `s.tx` is true (full duplex).
#[test]
fn sat_dsp_cfg_does_not_drop_while_tx_flag_is_set() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert!(app.ftx_dsp_cfg(&live, &s).is_some());
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: true, ..f });
    }
    let cfg = app.ftx_dsp_cfg(&live, &s).expect("full-duplex satellite keeps the decoder");
    assert_eq!(cfg.band, 0x80);
}


#[test]
fn sat_state_attribution_constraint_and_unknown_click_rejected() {
    // Unknown attribution and another sub-dial never take over a CQ in State; the current sub-dial does.
    for (sub, expect) in [
        (crate::ftx_sat::SUB_UNKNOWN, false),
        (1u8, false),
        (0u8, true),
    ] {
        let (mut app, s, live, mut now) = sat_tx_app();
        let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
        let slot = if p.elapsed_ms < 2000 { p.slot } else { p.slot + 1 };
        let target = slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 2000;
        jump_utc(&app, &s, &mut now, target);
        tick_app(&mut app, &mut now, &live, &s, 0);
        let _ = drain_cmds(&mut app);
        let f = app_scr(&app);
        ftx::on_ptt_a(f, &mut app, s.data());
        assert!(!app_scr(&app).tx, "CQ queued past the start window");
        assert!(s.data().ftx().unwrap().has_pending_or_target());
        let _ = drain_cmds(&mut app);
        let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
        sat_feed_text(
            &mut app,
            &s,
            "BG7NZL K1ABC -12",
            slot,
            sub,
            1200,
            crate::ftx_sat::SLOPE_UNKNOWN_Q8,
            crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        );
        let q = s.data().ftx().unwrap().state_qso();
        assert_eq!(q.is_some(), expect, "sub {sub:?}");
        if expect {
            assert_eq!(q.unwrap().call.as_bytes(), b"K1ABC");
        }
    }

    // Clicking an unknown-attribution row toasts Freq unknown, leaves the sub-dial alone and sends nothing.
    let (mut app, s, live, mut now) = sat_tx_app();
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text(
        &mut app,
        &s,
        "BG7NZL K1ABC -12",
        slot,
        crate::ftx_sat::SUB_UNKNOWN,
        1200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let idx = heard_index(s.data().ftx().unwrap(), b"BG7NZL K1ABC -12").expect("row");
    assert!(s.data().ftx().unwrap().row_sat(idx));
    assert_eq!(s.data().ftx().unwrap().row_sub(idx), crate::ftx_sat::SUB_UNKNOWN);
    select_row(&mut app, &s, b"BG7NZL K1ABC -12");
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(toast(&app).as_deref(), Some("Freq unknown"));
    assert_eq!(app_scr(&app).sub, 0, "the click did not change the current sub-dial");
    assert!(s.data().ftx().unwrap().state_qso().is_none());
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::SatFtxTx { .. } | RadioCmd::FtxTx { .. } | RadioCmd::FtxProto(_) | RadioCmd::TxPlan { .. }
        )),
        "{c:?}"
    );
}

#[test]
fn sat_stateless_attribution_constraint_and_unknown_click_rejected() {
    for (sub, expect) in [
        (crate::ftx_sat::SUB_UNKNOWN, false),
        (1u8, false),
        (0u8, true),
    ] {
        let (mut app, s, live, mut now) = sat_tx_app();
        ftx::set_qso_mode(&mut app, s.data(), crate::settings::QsoMode::Stateless);
        ftx::on_ptt_b(&mut app, s.data()); // Auto RES
        let _ = drain_cmds(&mut app);
        let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
        let cap_slot = (p.slot + 1) as u32;
        sat_feed_text(
            &mut app,
            &s,
            "BG7NZL K1ABC -12",
            cap_slot,
            sub,
            1200,
            crate::ftx_sat::SLOPE_UNKNOWN_Q8,
            crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        );
        let target_slot = p.slot + 2;
        jump_utc(&app, &s, &mut now, target_slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600);
        tick_app(&mut app, &mut now, &live, &s, 0);
        let c = drain_cmds(&mut app);
        let launched = c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0));
        assert_eq!(launched, expect, "sub {sub:?}: {c:?}");
        assert_eq!(app_scr(&app).tx, expect, "sub {sub:?}");
    }

    let (mut app, s, live, mut now) = sat_tx_app();
    ftx::set_qso_mode(&mut app, s.data(), crate::settings::QsoMode::Stateless);
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text(
        &mut app,
        &s,
        "BG7NZL K1ABC -12",
        slot,
        crate::ftx_sat::SUB_UNKNOWN,
        1200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let idx = heard_index(s.data().ftx().unwrap(), b"BG7NZL K1ABC -12").expect("row");
    assert_eq!(s.data().ftx().unwrap().row_sub(idx), crate::ftx_sat::SUB_UNKNOWN);
    select_row(&mut app, &s, b"BG7NZL K1ABC -12");
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(toast(&app).as_deref(), Some("Freq unknown"));
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { .. } | RadioCmd::FtxTx { .. } | RadioCmd::TxPlan { .. })), "{c:?}");
    assert!(!app_scr(&app).tx);
}

#[test]
fn sat_miss_lost_and_tx_done_preserve_the_tx4_log() {
    // Our RR73 missing the air must not undo the record made on RX.
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let mut live = live;
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 0, miss: 1, miss_why: SatTxMiss::Late };
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Not sent: late"));
    assert!(!s.data().ftx().unwrap().in_flight(), "miss abandoned the frame");
    assert_eq!(s.data().ftx_qsos(), 1);
    let q = s.data().ftx().unwrap().state_qso().expect("exchange kept");
    assert_eq!(q.reply, ferrite_core::ftx_state::Reply::Rr73);
    assert!(q.logged);
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 1, miss_why: SatTxMiss::Late };
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "a later tx_done cannot log twice");
    assert_eq!(s.data().ftx().unwrap().state_qso().unwrap(), q);

    // A lost lease/downlink abandons the same way, never as a completion.
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let mut live = live;
    live.lease_drops = live.lease_drops.wrapping_add(1);
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Frame not sent: RX off"));
    assert!(!s.data().ftx().unwrap().in_flight(), "lost downlink abandoned the frame");
    assert_eq!(s.data().ftx_qsos(), 1);
    let q = s.data().ftx().unwrap().state_qso().expect("exchange kept");
    assert!(q.logged);
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1);

    // Completing RR73 changes neither the reply nor the repeat count.
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let mut live = live;
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1);
    sat_check_logged(&s);
    let q = s.data().ftx().unwrap().state_qso().unwrap();
    assert_eq!((q.reply, q.tx_left), (Reply::Rr73, 5));
    let slot = ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32 + 1;
    sat_tick_utc(&mut app, &s, &live, &mut now, u64::from(slot) * ftx_ft4::FT4_SLOT_MS + 600);
    sat_feed_text(
        &mut app,
        &s,
        "BG7NZL K1ABC R-05",
        slot,
        0,
        1200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let q = s.data().ftx().unwrap().state_qso().expect("still on RR73");
    assert_eq!(q.reply, ferrite_core::ftx_state::Reply::Rr73);
    assert_eq!(q.tx_left, RETRIES);
    assert!(q.logged);
    assert_eq!(s.data().ftx_qsos(), 1, "their R-05 does not write a second record");
    sat_tick_utc(&mut app, &s, &live, &mut now, u64::from(slot + 1) * ftx_ft4::FT4_SLOT_MS + 600);
    assert!(app_scr(&app).tx);
    assert_eq!(last_tx_text(s.data().ftx().unwrap()).as_deref(), Some(&b"K1ABC BG7NZL RR73"[..]));
    assert_eq!(s.data().ftx().unwrap().state_qso().unwrap().tx_left, 5);
}

#[test]
fn state_only_a_peer_call_to_us_prevents_a_repeat_and_zero_keeps_listening() {
    use crate::ftx_sat::SLOPE_UNKNOWN_Q8 as UNKNOWN;
    let (mut app, s, _, mut now) = sat_rr73_in_flight();
    let list = s.data().ftx().unwrap();
    let start = ftx_ft4::slot_phase(utc_ms(&app, &s)).slot;
    let at = |n: u64| (start + n) * ftx_ft4::FT4_SLOT_MS + 600;
    for n in 1..=6u8 {
        let live = sat_live(n, 0, SatTxMiss::None);
        let peer = u64::from(n) * 2 - 1;
        sat_tick_utc(&mut app, &s, &live, &mut now, at(peer));
        let slot = (start + peer) as u32;
        sat_feed_text(&mut app, &s, "W1AW K1ABC RR73", slot, 0, 1200, UNKNOWN, UNKNOWN);
        sat_feed_text(&mut app, &s, "BG7NZL W1AW 73", slot, 0, 1200, UNKNOWN, UNKNOWN);
        sat_tick_utc(&mut app, &s, &live, &mut now, at(peer + 1));
        let q = list.state_qso().expect("the QSO survives silence");
        assert_eq!((q.reply, q.tx_left), (Reply::Rr73, 5u8.saturating_sub(n)));
        assert_eq!(list.in_flight(), n <= 5);
        if n <= 5 {
            assert_eq!(last_tx_text(list).as_deref(), Some(&b"K1ABC BG7NZL RR73"[..]));
        }
        let _ = drain_cmds(&mut app);
    }
    let live = sat_live(6, 0, SatTxMiss::None);
    sat_tick_utc(&mut app, &s, &live, &mut now, at(13));
    sat_feed_text(&mut app, &s, "BG7NZL K1ABC R-12", start as u32 + 13, 0, 1200, UNKNOWN, UNKNOWN);
    sat_tick_utc(&mut app, &s, &live, &mut now, at(14));
    assert!(list.in_flight());
    assert_eq!(list.state_qso().unwrap().tx_left, 5);
    assert_eq!(last_tx_text(list).as_deref(), Some(&b"K1ABC BG7NZL RR73"[..]));
    assert_eq!(s.data().ftx_qsos(), 1);
}

#[test]
fn sat_state_skipped_report_repeats_then_fills_the_original_log() {
    use crate::ftx_sat::SLOPE_UNKNOWN_Q8 as UNKNOWN;
    use ferrite_core::ftx_qso::NO_RST;
    for (first, early, repeated, report, reply) in [
        ("CQ K1ABC FN42", "BG7NZL K1ABC RR73", "K1ABC BG7NZL OL63", "BG7NZL K1ABC -12", "K1ABC BG7NZL R-08"),
        ("BG7NZL K1ABC FN42", "BG7NZL K1ABC 73", "K1ABC BG7NZL -08", "BG7NZL K1ABC R-12", "K1ABC BG7NZL RR73"),
    ] {
        let (mut app, s, live, mut now) = sat_tx_app();
        let (slot, start) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
        let at = |n: u64| start + n * ftx_ft4::FT4_SLOT_MS + 600;
        let list = s.data().ftx().unwrap();
        sat_feed_text(&mut app, &s, first, slot, 0, 1200, UNKNOWN, UNKNOWN);
        click_heard(&mut app, &mut now, &s, &live, first.as_bytes());
        let key = list.state_qso().unwrap().start;
        sat_tick_utc(&mut app, &s, &live, &mut now, at(1));
        let _ = drain_cmds(&mut app);
        let live = sat_live(1, 0, SatTxMiss::None);
        sat_tick_utc(&mut app, &s, &live, &mut now, at(2));
        sat_feed_text_snr(&mut app, &s, early, slot + 2, 0, 1200, UNKNOWN, UNKNOWN, -17);
        let partial = s.data().ftx_qso(0).expect("logged before the retry");
        assert_eq!((partial.start_time, partial.rst_rcvd), (key, NO_RST));
        sat_tick_utc(&mut app, &s, &live, &mut now, at(3));
        assert_eq!(last_tx_text(list).as_deref(), Some(repeated.as_bytes()));
        assert_eq!(list.state_qso().unwrap().tx_left, RETRIES - 1);
        let _ = drain_cmds(&mut app);
        let live = sat_live(2, 0, SatTxMiss::None);
        sat_tick_utc(&mut app, &s, &live, &mut now, at(4));
        sat_feed_text(&mut app, &s, report, slot + 4, 0, 1200, UNKNOWN, UNKNOWN);
        let after_report = s.data().ftx_qso(0).unwrap();
        assert_eq!(after_report.rst_rcvd, if report.ends_with("R-12") { -12 } else { NO_RST });
        sat_tick_utc(&mut app, &s, &live, &mut now, at(5));
        assert_eq!(last_tx_text(list).as_deref(), Some(reply.as_bytes()));
        let _ = drain_cmds(&mut app);
        let live = sat_live(3, 0, SatTxMiss::None);
        sat_tick_utc(&mut app, &s, &live, &mut now, at(6));
        sat_feed_text(&mut app, &s, early, slot + 6, 0, 1200, UNKNOWN, UNKNOWN);
        let filled = s.data().ftx_qso(0).unwrap();
        assert_eq!(s.data().ftx_qsos(), 1);
        assert_eq!((filled.start_time, filled.rst_sent, filled.rst_rcvd), (key, -8, -12));
        assert!(filled.end_time > partial.end_time);
        if report.ends_with("R-12") {
            assert_eq!(filled, after_report, "73 did not rewrite a complete record");
            assert!(!list.has_pending_or_target());
        }
    }
}

#[test]
fn sat_state_late_report_merges_into_a_refused_write() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    let list = s.data().ftx().unwrap();
    let data = RefusingData { s: &s, refuse: core::cell::Cell::new(true), calls: core::cell::Cell::new(0) };
    ftx::on_ptt_a(app_scr(&app), &mut app, &data);
    for (n, text) in ["BG7NZL K1ABC FN42", "BG7NZL K1ABC 73", "BG7NZL K1ABC R-12"].iter().enumerate() {
        let peer = slot + 2 * n as u32;
        list.sat_attribute_tune(u64::from(peer), 0, 0);
        app.ftx_heard_es(&data, &ftx::pack_ftx(text).unwrap(), 12_000, -8, 500, 0, peer, true, None);
    }
    assert_eq!(data.calls.get(), 2);
    assert_eq!(s.data().ftx_qsos(), 0);
    data.refuse.set(false);
    ftx::slot_tick(&mut app, &live, &data);
    assert_eq!(s.data().ftx_qsos(), 1);
    let rec = s.data().ftx_qso(0).unwrap();
    assert_eq!((rec.rst_sent, rec.rst_rcvd), (-8, -12));
}

#[test]
fn state_click_tx5_sends_one_73_plus_one_repeat() {
    use crate::ftx_sat::SLOPE_UNKNOWN_Q8 as UNKNOWN;
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, start) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text(&mut app, &s, "BG7NZL K1ABC RR73", slot, 0, 1200, UNKNOWN, UNKNOWN);
    click_heard(&mut app, &mut now, &s, &live, b"BG7NZL K1ABC RR73");
    sat_check_logged(&s);
    let list = s.data().ftx().unwrap();
    for n in 1..=5 {
        let live = sat_live((n / 2) as u8, 0, SatTxMiss::None);
        sat_tick_utc(&mut app, &s, &live, &mut now, start + n * ftx_ft4::FT4_SLOT_MS + 600);
        assert_eq!(list.in_flight(), n == 1 || n == 3);
        assert_eq!(last_tx_text(list).as_deref(), Some(&b"K1ABC BG7NZL 73"[..]));
        assert_eq!(list.state_qso().unwrap().tx_left, u8::from(n < 3));
        let _ = drain_cmds(&mut app);
    }
    assert_eq!(s.data().ftx_qsos(), 1);
}

#[test]
fn state_third_party_and_free_text_clicks_do_not_log_and_tx6_cancels_pending() {
    use crate::ftx_sat::SLOPE_UNKNOWN_Q8 as UNKNOWN;
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, start) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text(&mut app, &s, "W1AW K1ABC RR73", slot, 0, 1200, UNKNOWN, UNKNOWN);
    click_heard(&mut app, &mut now, &s, &live, b"W1AW K1ABC RR73");
    let list = s.data().ftx().unwrap();
    let q = list.state_qso().unwrap();
    assert_eq!(q.reply, Reply::Grid);
    for text in ["TNX FER QSO", "TNX FER 73"] {
        let p = esftx::Payload::free_text(text).unwrap().to_bytes();
        app.ftx_heard_ft4(&s, &p, 12_000, -8, 6, 0, slot, UNKNOWN, UNKNOWN);
        click_heard(&mut app, &mut now, &s, &live, text.as_bytes());
        assert_eq!(toast(&app).as_deref(), Some("Invalid message"));
        assert_eq!(list.state_qso(), Some(q));
    }
    assert_eq!(s.data().ftx_qsos(), 0);
    sat_feed_text(&mut app, &s, "BG7NZL K1ABC 73", slot, 0, 1200, UNKNOWN, UNKNOWN);
    assert!(!list.has_pending_or_target());
    assert_eq!(s.data().ftx_qsos(), 1);
    sat_tick_utc(&mut app, &s, &live, &mut now, start + ftx_ft4::FT4_SLOT_MS + 600);
    assert!(!list.in_flight());
}

#[test]
fn state_click_on_own_echo_keeps_cq() {
    let (mut app, s, live, mut now) = sat_tx_app();
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "CQ is armed");
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text(
        &mut app,
        &s,
        "CQ BG7NZL OL63",
        slot,
        0,
        1200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    click_heard(&mut app, &mut now, &s, &live, b"CQ BG7NZL OL63");
    assert_eq!(toast(&app).as_deref(), Some("Own signal"));
    assert!(s.data().ftx().unwrap().state_qso().is_none(), "the echo did not start an exchange");
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "CQ is still armed");
}

#[test]
fn sat_f09_in_flight_frame_keeps_lease_and_need_place_is_not_masked() {
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let mut live = live;
    assert!(s.data().ftx().unwrap().in_flight());
    app.sat.here = None; // the GPS fix expired and there is no fixed position
    assert_eq!(ftx::sat_gate(&app, &app_scr(&app)), Some("need place"));
    let _ = drain_cmds(&mut app);
    now += ferrite_core::lease::RENEW_MS + 100;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::Lease), "F-09 renews the lease while the frame flies: {c:?}");
    assert!(s.data().ftx().unwrap().in_flight(), "the frame is not cut by the position gate");
    assert_eq!(ftx::sat_gate(&app, &app_scr(&app)), Some("need place"), "the status keeps need place");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatRx(f) if *f != 0)), "no retune under need place");

    // Once the frame finishes, the lease renewal stops and need place remains visible.
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    now += 50;
    app.tick(now, &live, &s);
    let _ = drain_cmds(&mut app);
    assert!(!s.data().ftx().unwrap().in_flight());
    now += ferrite_core::lease::RENEW_MS + 100;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.contains(&RadioCmd::Lease), "the lease renewal stops after the frame: {c:?}");
    assert_eq!(ftx::sat_gate(&app, &app_scr(&app)), Some("need place"));
}

#[test]
fn sat_tx_done_source_selection_and_item_switch_reprime() {
    // A satellite frame/exchange is not completed by the ground ModeLive::Ftx counter (the mode change is
    // also seen as the downlink dropping, which abandons the frame without completing it).
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let ground_live = LiveAll {
        mode: ModeLive::Ftx { freq: 14_074_000, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 9 },
        ..Default::default()
    };
    now += 50;
    app.tick(now, &ground_live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "the wrong counter cannot change the TX4 log");
    let q = s.data().ftx().unwrap().state_qso().expect("exchange kept");
    assert_eq!(q.reply, ferrite_core::ftx_state::Reply::Rr73);
    assert!(q.logged);
    let _ = live;

    // A ground frame is not completed by the satellite ModeLive::Sat counter.
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    let s = Sample::new();
    let mut g_live = LiveAll {
        mode: ModeLive::Ftx { freq: 14_074_000, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 11, ..f }); // FT8 10 m, above 18 MHz
    }
    tick_app(&mut app, &mut now, &g_live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &g_live, &s, 50);
    let sec = app.utc_ms_now().map_or(0, |v| (v / 1000) as u32);
    let target_slot = (sec / 15) + 1;
    jump_utc(&app, &s, &mut now, u64::from(target_slot) * 15_000 + 600);
    tick_app(&mut app, &mut now, &g_live, &s, 0);
    let _ = drain_cmds(&mut app);
    let sec = app.utc_ms_now().map_or(0, |v| (v / 1000) as u32);
    let cur_slot = sec / 15;
    let tx_odd = (cur_slot & 1) != 0;
    let resp = ferrite_core::ftx_qso::TxResponse {
        tx_odd,
        tx_msg: ferrite_core::ftx_qso::StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: ferrite_core::ftx_qso::StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight());
    let _ = drain_cmds(&mut app);
    g_live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 9, miss: 0, miss_why: SatTxMiss::None };
    now += 50;
    app.tick(now, &g_live, &s);
    assert!(s.data().ftx().unwrap().in_flight(), "ModeLive::Sat tx_done did not complete the ground frame");

    // Sat item (primed at 7) -> ground 20m: a ground frame launched before the next tick is not completed by
    // the ground counter value 2 read as a change from the satellite item's 7.
    let (mut app, s, mut live, mut now) = sat_tx_app();
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 7, miss: 0, miss_why: SatTxMiss::None };
    tick_app(&mut app, &mut now, &live, &s, 0);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Left); // SAT -> FT4 at the boundary
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let slot = p.slot + 1;
    jump_utc(&app, &s, &mut now, slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 7, ..f }); // ground FT4 10 m
    }
    assert_eq!((app_scr(&app).band, app_scr(&app).ft4, app_scr(&app).sat), (7, true, false));

    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight());
    let gc = drain_cmds(&mut app);
    assert!(gc.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "ground key-up uses FtxTx: {gc:?}");
    assert!(!gc.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { .. })));
    live.mode = ModeLive::Ftx { freq: 0, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 2 };
    now += 50;
    app.tick(now, &live, &s);
    assert!(
        s.data().ftx().unwrap().in_flight(),
        "the item switch re-primed tx_done: the ground frame survived the stale counter"
    );
    assert_eq!(s.data().ftx_qsos(), 0);

    // Ground 20m (primed at 2) -> satellite item: a satellite frame launched before the next tick is not
    // completed by the satellite counter value 7 read as a change from the ground item's 2.
    let (mut app, s, _, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_ft4_band(&mut app, 7); // FT4 10 m
    let mut live = LiveAll {
        mode: ModeLive::Ftx { freq: 0, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 2 },
        ..Default::default()
    };
    tick_app(&mut app, &mut now, &live, &s, 0);
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let slot = p.slot + 1;
    jump_utc(&app, &s, &mut now, slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Right); // ground FT4 -> SAT at the boundary
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let slot = p.slot + 1;
    jump_utc(&app, &s, &mut now, slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    assert_eq!(app_scr(&app).band, 0);
    assert!(ftx::is_sat(&app_scr(&app)));
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight());
    let sc = drain_cmds(&mut app);
    assert!(sc.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { .. })), "satellite key-up uses SatFtxTx: {sc:?}");
    assert!(!sc.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })));
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 7, miss: 0, miss_why: SatTxMiss::None };
    app.tick(now, &live, &s);
    assert!(
        s.data().ftx().unwrap().in_flight(),
        "the item switch re-primed tx_done: the satellite frame survived the stale counter"
    );
}

#[test]
fn sat_residual_records_own_measured_and_prediction_fallback() {
    let (mut app, s, _live, _now) = sat_tx_app();
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    let pred = sat_expected_rate(&app, slot);
    sat_feed_text(
        &mut app,
        &s,
        "CQ BG7NZL FN42",
        slot,
        0,
        1500,
        83,
        71,
    );
    let r = s.data().ftx().unwrap().residual().expect("own residual recorded");
    assert_eq!(r.predicted_c_hz_s, pred);
    assert_eq!(r.measured_c_hz_s, Some(crate::ftx_sat::slope_c_hz_s_from_q8(83)));
    assert_eq!(r.residual_c_hz_s(), Some(crate::ftx_sat::slope_c_hz_s_from_q8(83) - pred));

    // A configured-prediction fallback stays a fallback, never a zero residual.
    sat_feed_text(
        &mut app,
        &s,
        "CQ BG7NZL EL63",
        slot + 1,
        0,
        1500,
        71,
        71,
    );
    let r = s.data().ftx().unwrap().residual().expect("fallback residual recorded");
    assert!(r.is_prediction_fallback());
    assert_eq!(r.measured_c_hz_s, None);
    assert_eq!(r.residual_c_hz_s(), None);

    // Another station's row never overwrites the recorded own-signal residual.
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot + 2,
        0,
        1500,
        90,
        70,
    );
    let r2 = s.data().ftx().unwrap().residual().expect("still recorded");
    assert_eq!(r2, r, "non-own row left the residual alone");
}

#[test]
fn sat_tune_attributes_capture_slots_and_leaving_clears_the_ring() {
    let (mut app, s, _live, now) = sat_tx_app();
    let slot = crate::ftx::rx_slot(&app);
    let list = s.data().ftx().unwrap();
    assert_eq!(list.sat_sub_for_slot(slot as u16), 0, "the tune attributed its capture slot");
    assert_eq!(list.sat_tuned_sub(), 0);
    app.key_down(Key::Exit, now, &s); // BACK leaves SAT and releases the link at once
    app.key_up(Key::Exit, now, &s);
    assert_eq!(app.screen(), Screen::Home);
    assert_eq!(
        s.data().ftx().unwrap().sat_sub_for_slot(slot as u16),
        crate::ftx_sat::SUB_UNKNOWN,
        "leaving the satellite item cleared the live attributions"
    );
}


/// Blocking 1a: switching between two ground band items (both `ModeLive::Ftx`, so the source check cannot
/// help) must re-prime `last_tx_done`; the old item's tx_done must not complete the new item's frame.
#[test]
fn ground_item_switch_reprimes_tx_done_feedback() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    let s = Sample::new();
    let mut live = LiveAll {
        mode: ModeLive::Ftx { freq: 28_074_000, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { band: 11, ..f }); // FT8 10 m (ground A)
    }
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let sec = app.utc_ms_now().map_or(0, |v| (v / 1000) as u32);
    let target_slot = (sec / 15) + 1;
    jump_utc(&app, &s, &mut now, u64::from(target_slot) * 15_000 + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);

    // Launch a frame on ground A; its Radio completion (tx_done -> 1) is still pending.
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight());
    let _ = drain_cmds(&mut app);
    // Cancel it (Exit sends the cancel and clears the item's TX flag so the knob can walk to B).
    tap_app(&mut app, &mut now, &live, &s, Key::Exit);
    assert!(!app_scr(&app).tx, "Exit cancelled the ground-A frame");
    assert_eq!(app_scr(&app).band, 11);

    // Knob to ground B (FT8 6 m, 50.313 MHz): both ModeLive::Ftx, so only reset_tx_feedback distinguishes.
    app.knob(1, now, &s);
    assert_eq!((app_scr(&app).band, app_scr(&app).ft4), (12, false));
    let _ = drain_cmds(&mut app);

    // Queue and launch a frame on B immediately, before any tick re-primes.
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight());
    assert_eq!(s.data().ftx().unwrap().cq_state().1, ferrite_core::ftx_qso::CQ_MAX_REPEATS);
    let _ = drain_cmds(&mut app);

    // A's old frame completion arrives: this must only prime B's counter, never complete B's frame.
    live.mode = ModeLive::Ftx { freq: 0, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    now += 50;
    app.tick(now, &live, &s);
    assert!(
        s.data().ftx().unwrap().in_flight(),
        "old ground-A tx_done completed the new ground-B frame"
    );
    assert_eq!(
        s.data().ftx().unwrap().cq_state().1,
        ferrite_core::ftx_qso::CQ_MAX_REPEATS,
        "old ground-A tx_done called engine.tx_done on the new exchange"
    );
    assert_eq!(s.data().ftx_qsos(), 0, "no log written from the old ground-A counter");
}

/// Blocking 1b: ground FTX -> FTX satellite item (no sat_teardown reset). The first ModeLive::Sat
/// tx_done/miss values only prime FtxLive; they must not complete or abandon the satellite frame launched
/// between the owner switch's first tick.
#[test]
fn ground_to_sat_item_primes_old_counts_without_sat_teardown() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    let s = Sample::new();
    let ground_live = LiveAll {
        mode: ModeLive::Ftx { freq: 14_074_000, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &ground_live, &s, 50); // primes FtxLive on ModeLive::Ftx (ground source)

    attach_sat_sample(&mut app);
    put_sat(&mut app); // direct screen set: bypasses step_band/apply_pending resets
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let target_slot = p.slot + 1;
    jump_utc(&app, &s, &mut now, target_slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600);

    // Launch a satellite frame before the first satellite-item tick, then let the Sat counters read 5 / 3.
    let sat_live = sat_live(5, 3, SatTxMiss::Late);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight());
    assert_eq!(s.data().ftx().unwrap().cq_state().1, ferrite_core::ftx_qso::CQ_MAX_REPEATS);
    let _ = drain_cmds(&mut app);
    now += 50;
    app.tick(now, &sat_live, &s);
    assert!(
        s.data().ftx().unwrap().in_flight(),
        "the first satellite tx_done/miss counts were consumed instead of primed"
    );
    assert_eq!(
        s.data().ftx().unwrap().cq_state().1,
        ferrite_core::ftx_qso::CQ_MAX_REPEATS,
        "the old counters called engine.tx_done after the ground-to-satellite switch"
    );
    assert_eq!(toast(&app).as_deref().map(|t| t.starts_with("Not sent:")), Some(false));
}

/// Blocking 1c: `miss_primed` is reset on a band item switch; a miss value that changed while away must only
/// prime the new item's counter, never abandon the frame launched before the first tick.
#[test]
fn sat_item_switch_reprimes_miss_feedback() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let mut live = live;
    // Leave SAT by mode at a boundary, then come back through the mode row at the next boundary (the state
    // switch resets the tx feedback each time).
    toggle_proto(&mut app, &mut now, &live, &s); // SAT -> FT8
    let cur = utc_ms(&app, &s);
    let b1 = (cur / ftx_ft4::FT4_SLOT_MS + 1) * ftx_ft4::FT4_SLOT_MS;
    jump_utc(&app, &s, &mut now, b1 + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    assert!(!ftx::is_sat(&app_scr(&app)));
    let _ = drain_cmds(&mut app);

    // The Sat miss counter moved while away: the entry tick must only prime it.
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 0, miss: 1, miss_why: SatTxMiss::Late };
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Left); // FT8 -> SAT (backwards around the cycle)
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    let cur = utc_ms(&app, &s);
    let b2 = (cur / 15_000 + 1) * 15_000; // the active mode is FT8 now
    jump_utc(&app, &s, &mut now, b2 + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    assert!(ftx::is_sat(&app_scr(&app)));
    assert_eq!(app_scr(&app).sub, 2, "re-entry lands on the default dial");
    let _ = drain_cmds(&mut app);

    // Launch a satellite frame; the primed miss=1 staying put must not abandon it.
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight());
    let _ = drain_cmds(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    assert!(
        s.data().ftx().unwrap().in_flight(),
        "a stale miss count abandoned the new item's frame instead of priming"
    );
}

/// Blocking 2a: cross-item rows are rejected by click in both directions: toast Freq unknown, the sub-dial
/// unchanged, no TX commands and the TX preconditions are never reached.
#[test]
fn sat_cross_item_click_rejected_both_ways() {
    // SAT screen with a ground decode row from before the mode turn.
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_ft4_band(&mut app, 9); // ground FT4 2m
    tick_app(&mut app, &mut now, &live, &s, 50);
    heard_line(&mut app, &s, "CQ K1ABC JO62", 1_320);
    assert!(heard_index(s.data().ftx().unwrap(), b"CQ K1ABC JO62").is_some());
    put_sat(&mut app);
    assert!(ftx::is_sat(&app_scr(&app)));
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    select_row(&mut app, &s, b"CQ K1ABC JO62");
    let rows_before = s.data().ftx().unwrap().len();
    app.radio.tx_built = false; // if preconditions were reached this would toast "Receive-only build"
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(toast(&app).as_deref(), Some("Freq unknown"));
    assert_eq!(app_scr(&app).sub, 2, "the rejected ground row did not change the sub-dial");
    assert_eq!(s.data().ftx().unwrap().len(), rows_before);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::SatFtxTx { .. } | RadioCmd::FtxTx { .. } | RadioCmd::TxPlan { .. } | RadioCmd::FtxProto(_)
        )),
        "{c:?}"
    );

    // Ground item with a satellite decode row left in the list from before the mode turn.
    let (mut app, s, live, mut now) = sat_tx_app();
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let idx = heard_index(s.data().ftx().unwrap(), b"CQ K1ABC FN42").expect("satellite row");
    assert!(s.data().ftx().unwrap().row_sat(idx));
    put_ft4_band(&mut app, 0); // SAT -> ground FT4 80 m
    assert!(!ftx::is_sat(&app_scr(&app)));
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    app.radio.tx_built = false; // if preconditions were reached this would toast "Receive-only build"
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(toast(&app).as_deref(), Some("Freq unknown"));
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::SatFtxTx { .. } | RadioCmd::FtxTx { .. } | RadioCmd::TxPlan { .. } | RadioCmd::FtxProto(_)
        )),
        "{c:?}"
    );
}

/// Blocking 2b: clicking a valid satellite row locks its attribution into `Ftx.sub`, and the reply frame's
/// uplink plan is made for that row's sub-dial (5), not the previous current sub (0).
#[test]
fn sat_valid_row_click_syncs_sub_and_plans_reply_for_that_sub() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let p0 = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let target_slot = p0.slot + 1;
    jump_utc(&app, &s, &mut now, target_slot * ferrite_core::ftx_ft4::FT4_SLOT_MS + 600);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let row_slot = (p.slot - 1) as u32; // previous slot's parity, so the reply is due on the current slot
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        row_slot,
        5,
        1200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let idx = heard_index(s.data().ftx().unwrap(), b"CQ K1ABC FN42").expect("row");
    assert!(s.data().ftx().unwrap().row_sat(idx));
    assert_eq!(s.data().ftx().unwrap().row_sub(idx), 5);
    assert_eq!(app_scr(&app).sub, 0);
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(app_scr(&app).sub, 5, "clicking the row locked its sub-dial as current");
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight(), "reply frame launched");
    let c = drain_cmds(&mut app);
    let sat_tx = c
        .iter()
        .find_map(|x| match x {
            RadioCmd::SatFtxTx { elapsed_ms, audio_hz, .. } => Some((*elapsed_ms, *audio_hz)),
            _ => None,
        })
        .expect("SatFtxTx");
    assert_ne!(sat_tx.1, 0);

    let sat = crate::ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 record");
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial5 = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 5).expect("dial5");
    let dial0 = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial0");
    assert_ne!(dial5, dial0, "the two sub-dials are different frequencies");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let now_ms = utc_ms(&app, &s);
    let p_now = ferrite_core::ftx_ft4::slot_phase(now_ms);
    let actual = p_now.boundary_ms + u64::from(sat_tx.0.max(ferrite_core::ftx_ft4::FT4_NOM_START_MS));
    let region = app.set.tx_region();
    let up5 = dop
        .uplink_plan(&crate::ftx_sat::RS44_PROFILE, tp, actual, dial5, 1200, region, false)
        .expect("plan for sub 5");
    let up0 = dop
        .uplink_plan(&crate::ftx_sat::RS44_PROFILE, tp, actual, dial0, 1200, region, false)
        .expect("plan for sub 0");
    assert_ne!(up5.tx, up0.tx);
    assert!(
        c.contains(&RadioCmd::TxPlan { tx: up5.tx, region: txplan_region_index(region), extend: false, confirmed: false }),
        "reply used sub 5's uplink plan: {c:?}"
    );
    assert!(c.contains(&RadioCmd::FtxDoppler {
        start_chz: up5.doppler.start_chz - 1000,
        rate_chz_s: up5.doppler.rate_chz_s,
        accel_chz_s2: up5.doppler.accel_chz_s2,
    }));
}

// ---- Stage-4 close: C-1 owner predicate, C-2 teardown cancellation, P-2 residual ----

/// C-1: the pass alarm's OK opens `Screen::Sat` over the FTX satellite item. The item must release the link
/// owner (teardown `SatZif(false)` only — the pass page keeps its own `SatRx`), free the shared decoder, never
/// tune over the passage at the next boundary, and reject `heard()` into its hidden list.
#[test]
fn sat_alarm_takeover_releases_owner_without_overriding_passage_and_heard_rejected() {
    let (mut app, s, live, mut now) = sat_tx_app();
    assert!(ftx::is_sat(&app_scr(&app)));
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NEW);

    // Predict passes on Satellites, set the 1-minute alarm through the screen's keys, then BACK to the item.
    app.open(Dest::Satellites);
    let mut tries = 0;
    while app.sat_data().passes() == 0 && tries < 300 {
        tick_app(&mut app, &mut now, &live, &s, 50);
        tries += 1;
    }
    assert!(app.sat_data().passes() > 0, "a pass predicted");
    tap_app(&mut app, &mut now, &live, &s, Key::Hash);
    tap_app(&mut app, &mut now, &live, &s, Key::Digit(1));
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    let alarm = app.sat_data().alarm().expect("alarm set by the picker");
    tap_app(&mut app, &mut now, &live, &s, Key::Exit);
    assert!(matches!(app.screen(), Screen::Ftx(_)) && ftx::is_sat(&app_scr(&app)), "back on the item");
    let _ = drain_cmds(&mut app);

    // The alarm fires at its lead; OK on the toast opens the pass page over the FTX satellite item.
    let base = (alarm.aos - 30) / 15 * 15;
    app.sat_clock(Some(base), true, Some(SAT_HERE));
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert!(app.toast.is_some() && app.sat.toast_at != 0, "alarm toast is up");
    let _ = drain_cmds(&mut app);

    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert!(matches!(app.screen(), Screen::Sat(x) if x.on_pass()), "alarm OK opened the pass page");
    assert!(
        app.back.iter().flatten().any(|x| matches!(x, Screen::Ftx(f) if ftx::is_sat(f))),
        "the FTX satellite item is buried under the pass page"
    );
    let c = drain_cmds(&mut app);
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NONE, "owner released: {c:?}");
    assert!(!ftx::sat_link_open(&app), "no satellite link owner while the pass page is up");
    assert!(c.contains(&RadioCmd::SatZif(false)), "zero-IF mark restored: {c:?}");
    assert!(!c.contains(&RadioCmd::SatRx(0)), "the pass page keeps its own SatRx: {c:?}");
    assert!(
        c.iter().any(|x| matches!(x, RadioCmd::SatRx(f) if *f != 0)),
        "the pass page tuned its downlink: {c:?}"
    );
    assert!(app.ftx_dsp_cfg(&live, &s).is_none(), "shared FT4 decoder released by the buried item");

    // The next FT4 boundary sends no second SatZif(true)+SatRx from the buried item.
    let cur = utc_ms(&app, &s);
    let boundary = (cur / ferrite_core::ftx_ft4::FT4_SLOT_MS + 1) * ferrite_core::ftx_ft4::FT4_SLOT_MS;
    jump_utc(&app, &s, &mut now, boundary - 500);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(!c.contains(&RadioCmd::SatZif(true)), "no buried FTX tune: {c:?}");
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatRx(f) if *f != 0)),
        "no second SatRx: {c:?}"
    );

    // heard() does not write into the hidden FTX list while the pass page is the current screen.
    let before = s.data().ftx().unwrap().len();
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        (boundary / ferrite_core::ftx_ft4::FT4_SLOT_MS) as u32,
        0,
        1200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    assert_eq!(s.data().ftx().unwrap().len(), before, "heard() rejects the buried satellite item");
}

/// C-2 (long BACK): `go_home()` bypasses the FTX Exit path; `sat_teardown` must cancel the in-flight RR73
/// frame and clear the satellite exchange.
#[test]
fn sat_teardown_on_long_exit_cancels_in_flight_qso() {
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let l = s.data().ftx().unwrap();
    assert!(l.in_flight() && l.has_pending_or_target(), "RR73 frame in flight and exchange armed");
    let _ = drain_cmds(&mut app);

    hold_app(&mut app, &mut now, &live, &s, Key::Exit, 800);
    assert_eq!(app.screen(), Screen::Home, "long BACK goes home");
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatZif(false)), "{c:?}");
    assert!(c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert!(
        c.contains(&RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 }),
        "in-flight frame cancelled: {c:?}"
    );
    let l = s.data().ftx().unwrap();
    assert!(!l.in_flight(), "in_flight cleared");
    assert!(!l.has_pending_or_target(), "armed/pending cleared");
    assert!(l.state_qso().is_none(), "exchange cleared");

    // Reopening FTX starts clean: the first short Exit leaves for Home, no phantom Stopped toast.
    app.sat_clock(Some(1_800_000_000), true, Some(SAT_HERE));
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    app.toast = None;
    tap_app(&mut app, &mut now, &live, &s, Key::Exit);
    assert_eq!(app.screen(), Screen::Home, "first Exit leaves with no ghost exchange");
    assert_ne!(toast(&app).as_deref(), Some("Stopped"), "no phantom Stopped toast");
}

/// C-2 (Low Power Mode): `lpm_enter() -> go_home()` bypasses the FTX Exit path; `sat_teardown` must cancel
/// the armed/pending satellite frame (`pending_tx`) and clear it.
#[test]
fn sat_teardown_on_lpm_enter_cancels_pending_tx() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};

    let (mut app, s, live, mut now) = sat_tx_app();
    let p = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s));
    let target = p.slot + 1;
    let resp = TxResponse {
        tx_odd: (target & 1) != 0,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "pending TX armed");
    assert!(!s.data().ftx().unwrap().in_flight());
    let _ = drain_cmds(&mut app);

    app.set.lpm = 1;
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(app.screen(), Screen::Home, "LPM enters home");
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatZif(false)), "{c:?}");
    assert!(c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert!(
        c.contains(&RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 }),
        "armed/pending frame cancelled: {c:?}"
    );
    let l = s.data().ftx().unwrap();
    assert!(!l.has_pending_or_target(), "pending_tx cleared");
    assert!(!l.in_flight(), "in_flight cleared");
    assert_eq!(l.sat_owner(), ftx::SAT_OWNER_NONE, "owner released");
}

/// P-2: a weaker duplicate of the same own-satellite payload on the same slot must not overwrite the stored
/// residual; a stronger copy updates it.
#[test]
fn sat_residual_weaker_duplicate_does_not_overwrite() {
    let (mut app, s, _live, _now) = sat_tx_app();
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text_snr(&mut app, &s, "CQ BG7NZL FN42", slot, 0, 1500, 83, 71, -5);
    let r1 = s.data().ftx().unwrap().residual().expect("own residual recorded");
    let pred = sat_expected_rate(&app, slot);
    assert_eq!(r1.predicted_c_hz_s, pred);
    assert_eq!(r1.measured_c_hz_s, Some(crate::ftx_sat::slope_c_hz_s_from_q8(83)));
    let rows = s.data().ftx().unwrap().len();

    // Same slot and payload, weaker and with a different slope provenance: the row is ignored and the
    // residual keeps the stronger copy.
    sat_feed_text_snr(&mut app, &s, "CQ BG7NZL FN42", slot, 0, 1500, 90, 70, -15);
    assert_eq!(s.data().ftx().unwrap().len(), rows, "weaker duplicate added no row");
    let r2 = s.data().ftx().unwrap().residual().expect("residual kept");
    assert_eq!(r2, r1, "weaker duplicate did not overwrite the residual");

    // A stronger copy updates the row in place and refreshes the residual.
    sat_feed_text_snr(&mut app, &s, "CQ BG7NZL FN42", slot, 0, 1500, 91, 70, 0);
    assert_eq!(s.data().ftx().unwrap().len(), rows, "stronger copy updated in place");
    let r3 = s.data().ftx().unwrap().residual().expect("residual updated");
    assert_eq!(r3.predicted_c_hz_s, pred);
    assert_eq!(r3.measured_c_hz_s, Some(crate::ftx_sat::slope_c_hz_s_from_q8(91)));
}

// ---- Stage-5 first batch: seven gaps the old RS-44 path guarded and the shared path lost ----

/// A ground FT4 transmitter on 10 m (28.180 MHz), time and station set, opened and ticked once.
fn ground_ft4_tx_app() -> (crate::App, Sample, LiveAll, u32) {
    let (mut app, s, live, mut now) = ftx_app();
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_ft4_band(&mut app, 7);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    (app, s, live, now)
}

/// Put the App at `offset_ms` into the next 7.5 s FT4 slot, ticked once, with the command queue drained.
fn at_next_ft4_slot(
    app: &mut crate::App,
    s: &Sample,
    live: &LiveAll,
    now: &mut u32,
    offset_ms: u64,
) -> (u32, u64) {
    let cur = utc_ms(app, s);
    let slot = cur / 7_500 + 1;
    let boundary = slot * 7_500;
    jump_utc(app, s, now, boundary + offset_ms);
    tick_app(app, now, live, s, 0);
    let _ = drain_cmds(app);
    (slot as u32, boundary)
}

fn sat_ft4_at_offset(offset_ms: u64) -> (crate::App, Sample, LiveAll, u32) {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, offset_ms);
    (app, s, live, now)
}

/// Gap 1 (#16): pressing PTT while another transmission is keyed says Busy and arms nothing, matching the
/// old screen's `tx_blockers` check.
#[test]
fn ptt_says_busy_when_another_transmission_is_keyed() {
    for (keyed, data_keyed) in [(Some(0), false), (None, true)] {
        let (mut app, s, _live, now) = sat_tx_app();
        app.radio.keyed = keyed;
        app.radio.data_keyed = data_keyed;
        let _ = drain_cmds(&mut app);
        app.key_down(Key::Ptt(PTT_A), now, &s);
        app.key_up(Key::Ptt(PTT_A), now, &s);
        assert_eq!(toast(&app).as_deref(), Some("Busy"), "keyed={keyed:?} data_keyed={data_keyed}");
        assert!(!app_scr(&app).tx, "nothing keyed");
        let c = drain_cmds(&mut app);
        assert!(
            !c.iter().any(|x| matches!(
                x,
                RadioCmd::FtxTx { .. } | RadioCmd::SatFtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. } | RadioCmd::FtxProto(_)
            )),
            "{c:?}"
        );
        assert!(!s.data().ftx().unwrap().has_pending_or_target(), "CQ was not armed");
    }
}

/// Gap 2 (#19/#20): the FT4 start window stops 10 ms before the firmware's `FT4_MAX_START_MS` for both
/// ground FT4 and the satellite item: +1.489 s launches, +1.490 s sends nothing.
#[test]
fn ft4_start_window_stops_margin_before_firmware_limit() {
    // Ground FT4: the last millisecond inside the window launches.
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 1_489);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "ground FT4 launches at +1.489 s: {c:?}");

    // Ground FT4: the first millisecond outside the window sends nothing.
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 1_490);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. } | RadioCmd::FtxProto(_)
        )),
        "ground FT4 sends nothing at +1.490 s: {c:?}"
    );
    assert!(!app_scr(&app).tx);

    // Satellite FT4: the same boundary.
    for (offset, launches) in [(1_489u64, true), (1_490u64, false)] {
        let (mut app, s, _live, now) = sat_ft4_at_offset(offset);
        app.key_down(Key::Ptt(PTT_A), now, &s);
        app.key_up(Key::Ptt(PTT_A), now, &s);
        let c = drain_cmds(&mut app);
        let sent = c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0));
        assert_eq!(sent, launches, "satellite FT4 at +{offset} ms: {c:?}");
        assert_eq!(app_scr(&app).tx, launches, "satellite FT4 tx flag at +{offset} ms");
        if !launches {
            assert_ne!(toast(&app).as_deref(), Some("Too late"), "satellite +{offset} ms is deferred, not attempted");
        }
    }
}

/// Gap 2: a CQ scheduled by the slot-end decision at +1.490 s is queued for its next matching slot, not for the
/// closed current one (and the deferred frame launches there).
#[test]
fn ft4_cq_at_the_margin_is_scheduled_for_the_next_matching_slot() {
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    ftx::set_qso_mode(&mut app, s.data(), crate::settings::QsoMode::Stateless);
    let cur = utc_ms(&app, &s);
    let slot = (cur / 7_500 + 1) & !1;
    let slot = if slot * 7_500 <= cur { slot + 2 } else { slot };
    let boundary = slot * 7_500;
    jump_utc(&app, &s, &mut now, boundary + 200);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(drain_cmds(&mut app).iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "CQ launched");
    // Forget the in-flight mark and the TX flag directly: the CQ state stays armed with no pending frame.
    assert!(s.data().ftx().unwrap().abandon_in_flight());
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: false, ..f });
    }
    app.toast = None;

    // Skip the odd slot; the next even slot's boundary tick arrives at +1.490 s.
    let boundary2 = (slot + 2) * 7_500;
    jump_utc(&app, &s, &mut now, boundary2 + 1_490);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "nothing launches at +1.490 s: {c:?}");
    assert_ne!(toast(&app).as_deref(), Some("Too late"), "the CQ is deferred for the next matching slot");

    // The next matching (even) slot launches it.
    let boundary3 = (slot + 4) * 7_500;
    jump_utc(&app, &s, &mut now, boundary3 + 200);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "the deferred CQ launches on its slot: {c:?}");
}

/// Gap 2: a frame already pending for this FT4 slot is refused once the margin-shortened window closes.
#[test]
fn ft4_pending_frame_at_margin_is_refused() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    let (slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 1_400);
    let resp = TxResponse {
        tx_odd: (slot & 1) != 0,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: true, ..f });
    }
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "queued for this slot");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { tx: false, ..f });
    }
    let _ = drain_cmds(&mut app);
    jump_utc(&app, &s, &mut now, boundary + 1_490);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert_eq!(toast(&app).as_deref(), Some("Too late"), "the App says the start window closed");
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. } | RadioCmd::FtxTones { .. } | RadioCmd::TxPlan { .. })),
        "nothing launches at +1.490 s: {c:?}"
    );
}

/// Gap 2: a frame deferred to a later slot is not "too late" while it waits in the current slot, and launches
/// at its own next same-parity slot.
#[test]
fn ft4_frame_armed_at_the_margin_waits_for_the_next_slot() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    let (slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 1_490);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "not launched at +1.490 s: {c:?}");
    assert!(!app_scr(&app).tx);
    assert_ne!(toast(&app).as_deref(), Some("Too late"), "a key-up at +1.490 s is deferred, not attempted");

    app.toast = None;
    jump_utc(&app, &s, &mut now, boundary + 2_000);
    tick_app(&mut app, &mut now, &live, &s, 0);
    assert_ne!(toast(&app).as_deref(), Some("Too late"), "the deferred frame is still waiting, not late");
    assert!(!app_scr(&app).tx);

    let next = u64::from(slot + 2) * 7_500 + 200;
    jump_utc(&app, &s, &mut now, next);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "launches on the next matching slot: {c:?}");

    // A response scheduled directly at +1.490 s is queued for the next matching slot, not for the closed one.
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    let (slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 1_490);
    let resp = TxResponse {
        tx_odd: (slot & 1) != 0,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    app.toast = None;
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "queued for the next matching slot");
    assert_ne!(toast(&app).as_deref(), Some("Too late"), "deferred, not attempted at +1.490 s");
    assert!(!drain_cmds(&mut app).iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })));
    let next = u64::from(slot + 2) * 7_500 + 200;
    jump_utc(&app, &s, &mut now, next);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "it launches on its slot: {c:?}");
}

/// Gap 3 (#69): a stronger duplicate of the same satellite frame updates the row in place but keeps the first
/// sub-dial attribution, even after the knob moved on.
#[test]
fn stronger_satellite_duplicate_keeps_the_rows_first_sub_dial() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text(&mut app, &s, "CQ K1ABC FN42", slot, 0, 1_200, crate::ftx_sat::SLOPE_UNKNOWN_Q8, crate::ftx_sat::SLOPE_UNKNOWN_Q8);
    let idx = heard_index(s.data().ftx().unwrap(), b"CQ K1ABC FN42").expect("the row");
    assert_eq!(s.data().ftx().unwrap().row_sub(idx), 0, "attributed to the first sub-dial");

    // Move the knob to sub 1 and let a stronger copy of the same frame arrive there.
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app_scr(&app).sub, 1);
    let rows = s.data().ftx().unwrap().len();
    sat_feed_text_snr(&mut app, &s, "CQ K1ABC FN42", slot, 1, 1_200, crate::ftx_sat::SLOPE_UNKNOWN_Q8, crate::ftx_sat::SLOPE_UNKNOWN_Q8, 0);
    assert_eq!(s.data().ftx().unwrap().len(), rows, "the stronger copy updated the row, not a new one");
    let idx2 = heard_index(s.data().ftx().unwrap(), b"CQ K1ABC FN42").expect("the same row");
    assert_eq!(idx2, idx);
    assert_eq!(s.data().ftx().unwrap().row_sub(idx), 0, "the row keeps its first sub-dial");
    let Some(ftx::Item::Heard(h)) = s.data().ftx().unwrap().at(idx) else { panic!("a heard row") };
    assert_eq!(h.snr, 0, "the stronger signal updated the row");
}

/// Gap 4 (#82/#133): another screen over FTX still records decodes and the next slot's title, but moves neither
/// the cursor under it nor the one restored by BACK.
#[test]
fn overlay_over_ftx_records_rows_without_moving_the_cursor() {
    let (mut app, s, live, mut now) = ftx_app();
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let slot = slot_now(&app, &s);
        let p1 = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    app.ftx_heard(&s, &p1, 14_000, -8, 6, 0, slot);
    let sel = app_scr(&app).cur.sel;
    let top = app_scr(&app).cur.top;
    assert_eq!(sel, 1, "the cursor sits on the tail decode");

    // A decode under another screen enters the list; the cursor there does not move.
    app.open(Dest::EventLog);
    assert!(matches!(app.screen(), Screen::Log(_)));
    let before = s.data().ftx().unwrap().len();
    let p2 = ftx::pack_ftx("CQ K2XYZ FN31").expect("encode");
    app.ftx_heard(&s, &p2, 14_200, -7, 6, 0, slot);
    assert_eq!(s.data().ftx().unwrap().len(), before + 1, "the decode still enters the list");
    let under = app
        .back
        .iter()
        .flatten()
        .find_map(|x| match x { Screen::Ftx(f) => Some(*f), _ => None })
        .expect("FTX under the screen");
    assert_eq!((under.cur.sel, under.cur.top), (sel, top), "a decode under the screen does not move the cursor");
    app.back();
    assert!(matches!(app.screen(), Screen::Ftx(_)));
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (sel, top), "and BACK restores it where it was");

    // Put the cursor on the tail and let the next slot's title append under another screen.
    let tail = s.data().ftx().unwrap().len() - 1;
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { cur: Cursor { sel: tail, top: 0 }, ..f });
    }
    app.open(Dest::EventLog);
    assert!(matches!(app.screen(), Screen::Log(_)));
    let before = s.data().ftx().unwrap().len();
    app.sat_clock(Some(1_800_000_015), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(s.data().ftx().unwrap().len(), before + 1, "the next slot's title still enters the list");
    let under = app
        .back
        .iter()
        .flatten()
        .find_map(|x| match x { Screen::Ftx(f) => Some(*f), _ => None })
        .expect("FTX under the screen");
    assert_eq!((under.cur.sel, under.cur.top), (tail, 0), "a title under the screen does not move the cursor");
    app.back();
    assert!(matches!(app.screen(), Screen::Ftx(_)));
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (tail, 0), "and BACK restores it where it was");
}

/// Gap 5 (#134): a stronger copy updating a row in place on a full list is not a scroll and keeps the cursor.
#[test]
fn duplicate_decode_at_full_keeps_the_cursor() {
    let (mut app, s, live, mut now) = ftx_app();
    app.sat_clock(Some(1_700_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let list = s.data().ftx().unwrap();
    list.clear();
    let mut payloads = Vec::new();
    for i in 0..16u8 {
        let text = std::format!("CQ K1AA{} FN42", (b'A' + i) as char);
        let p = ftx::pack_ftx(&text).expect("encode");
        list.push(&p, 14_000, -5, 6, 0);
        payloads.push(p);
    }
    assert_eq!(list.len(), 16, "the list is full");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { cur: Cursor { sel: 8, top: 4 }, ..f });
    }
    // A stronger copy of the row at index 9 (slot_id 0 in this direct fill) updates it in place.
    app.ftx_heard(&s, &payloads[9], 14_000, 5, 6, 0, 0);
    assert_eq!(s.data().ftx().unwrap().len(), 16, "an in-place update does not change the row count");
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (8, 4), "and does not move the cursor");
    let Some(ftx::Item::Heard(h)) = s.data().ftx().unwrap().at(9) else { panic!("the row at 9") };
    assert_eq!(h.snr, 5, "the stronger copy updated its own row");
}

// ---- Stage-5 T5-02a: satellite-behaviour tests migrated from tests/rs44.rs ----

fn sat_record() -> Sat {
    *crate::sat::sample().iter().find(|s| s.id == 44_909).expect("RS-44 in the sample")
}

fn sat_tracker() -> Tracker {
    let s = sat_record();
    Tracker::new(&s.el, Observer::new(SAT_HERE.0, SAT_HERE.1, SAT_HERE.2)).expect("RS-44's elements")
}

fn sat_tp(up: u32, down: u32, kind: Kind) -> Transponder {
    Transponder { up, down, tone: 0, arm: 0, kind }
}

fn sat_with(tps: [Transponder; 5], ntp: u8) -> [Sat; 5] {
    let mut list = crate::sat::sample();
    let s = list.iter_mut().find(|s| s.id == 44_909).expect("RS-44 in the sample");
    s.tps = tps;
    s.ntp = ntp;
    list
}

fn sat_attach_sats(app: &mut crate::App, sats: [Sat; 5]) {
    app.sat_attach(std::boxed::Box::leak(std::boxed::Box::new(Live::new(crate::sat::SimSats::new(sats)))));
    app.sat_clock(Some(crate::sat::SIM_T0), true, Some(SAT_HERE));
}

/// A busy FT4 frame after the sample epoch: range rate over 2 km/s, a Doppler difference over the half second
/// and over 5 cHz/s² acceleration. `(boundary, frame start)`.
fn sat_busy_frame(tr: &Tracker) -> (u64, u64) {
    let nominal = sat_record().tp(0).expect("a transponder").down;
    let d = |t: u64| -(nominal as f32) * 1000.0 * tr.look_ms(t).expect("look_ms").rate / C_KM_S;
    let mut t = u64::from(crate::sat::SIM_T0) * 1000 + 60_000;
    for _ in 0..6000 {
        let p = ftx_ft4::slot_phase(t);
        if p.frame_start_ms % 1000 == 500 {
            if let (Ok(f), Ok(b)) = (tr.look_ms(p.frame_start_ms), tr.look_ms(p.boundary_ms)) {
                let accel = d(p.frame_start_ms + 2000) - 2.0 * d(p.frame_start_ms + 1000) + d(p.frame_start_ms);
                if f.rate.abs() > 2.0 && (f.rate - b.rate).abs() > 0.002 && accel.abs() > 5.0 {
                    return (p.boundary_ms, p.frame_start_ms);
                }
            }
        }
        t += ftx_ft4::FT4_SLOT_MS;
    }
    panic!("no busy FT4 frame within a day");
}

fn sat_tick_utc(app: &mut crate::App, s: &Sample, live: &LiveAll, now: &mut u32, target_ms: u64) {
    jump_utc(app, s, now, target_ms);
    app.tick(*now, live, s);
    let _ = app.wake(*now);
}

fn sat_rx_cmds(c: &[RadioCmd]) -> Vec<u32> {
    c.iter()
        .filter_map(|x| match x {
            RadioCmd::SatRx(f) => Some(*f),
            _ => None,
        })
        .collect()
}

fn sat_zif_before_every_satrx(c: &[RadioCmd]) -> bool {
    let zif = c.iter().filter(|x| matches!(x, RadioCmd::SatZif(true))).count();
    let rx = c.iter().filter(|x| matches!(x, RadioCmd::SatRx(_))).count();
    zif == rx
        && !c.iter().any(|x| matches!(x, RadioCmd::SatZif(false)))
        && c.windows(2).all(|w| match w[1] {
            RadioCmd::SatRx(_) => matches!(w[0], RadioCmd::SatZif(true)),
            _ => !matches!(w[0], RadioCmd::SatZif(false)),
        })
}

/// One frame's commands, pulled out of a drain: mirrored tone table, per-symbol Doppler, uplink dial, audio base.
fn sat_frame_in(c: &[RadioCmd]) -> ([u8; ftx_ft4::FT4_TONES], (i16, i16, i16), u32, u16) {
    let mut packed = [0u8; ftx_ft4::FT4_PACKED_BYTES];
    let mut dop = None;
    let mut tx = None;
    let mut audio = None;
    for cmd in c {
        match cmd {
            RadioCmd::FtxDoppler { start_chz, rate_chz_s, accel_chz_s2 } => {
                dop = Some((*start_chz, *rate_chz_s, *accel_chz_s2));
            }
            RadioCmd::FtxTones { chunk, packed: p } => ftx_ft4::set_chunk(&mut packed, *chunk, p),
            RadioCmd::TxPlan { tx: f, .. } => tx = Some(*f),
            RadioCmd::SatFtxTx { audio_hz, .. } => audio = Some(*audio_hz),
            _ => {}
        }
    }
    let audio = audio.expect("a SatFtxTx");
    assert_ne!(audio, 0, "a frame, not a cancel");
    let mut tones = [0u8; ftx_ft4::FT4_TONES];
    for (k, t) in tones.iter_mut().enumerate() {
        *t = ftx_ft4::unpack_tone(&packed, k);
    }
    (tones, dop.expect("an FtxDoppler"), tx.expect("a TxPlan"), audio)
}

fn sat_full_sequence(c: &[RadioCmd]) -> bool {
    let Some(at) = c.iter().position(|x| matches!(x, RadioCmd::FtxProto(1))) else { return false };
    if !matches!(c.get(at + 1), Some(RadioCmd::FtxEmit(_))) {
        return false;
    }
    if !matches!(c.get(at + 2), Some(RadioCmd::FtxDoppler { .. })) {
        return false;
    }
    for i in 0..6 {
        if !matches!(c.get(at + 3 + i), Some(RadioCmd::FtxTones { chunk, .. }) if usize::from(*chunk) == i) {
            return false;
        }
    }
    matches!(c.get(at + 9), Some(RadioCmd::TxPlan { confirmed: false, .. }))
        && matches!(c.get(at + 10), Some(RadioCmd::SatFtxTx { audio_hz, .. }) if *audio_hz != 0)
        && !c.iter().any(|x| matches!(x, RadioCmd::SatUp(_) | RadioCmd::SatTone { .. }))
}

struct Drawn(Vec<std::string::String>);

impl ferrite_ui::panel::Panel for Drawn {
    fn window(&mut self, _: i32, _: i32, _: i32, _: i32) {}
    fn push(&mut self, _: u16, _: u32) {}
    fn push_buf(&mut self, _: &[u16]) {}
    fn text_hint(&mut self, _: i32, _: i32, _: i32, _: i32, s: &[u8]) {
        self.0.push(std::string::String::from_utf8_lossy(s).into_owned());
    }
    fn offscreen(&self) -> bool {
        true
    }
    fn text_only(&self) -> bool {
        true
    }
}

fn sat_screen_text(app: &mut crate::App, live: &LiveAll, s: &Sample) -> Vec<std::string::String> {
    let mut drawn = Drawn(Vec::new());
    app.render(&mut drawn, live, &Device::default(), s);
    drawn.0
}

fn set_sat_sub(app: &mut crate::App, sub: u8) {
    match app.screen {
        Screen::Ftx(f) => app.screen = Screen::Ftx(Ftx { sub, ..f }),
        ref other => panic!("not on FTX: {other:?}"),
    }
}

/// A raw decode of `text` at `hz` with no attribution fixture (only a real capture tune can own its slot).
fn sat_feed_raw(app: &mut crate::App, s: &Sample, text: &str, slot: u32, hz: u16) {
        let p = ftx::pack_ftx(text).expect("encode");
    app.ftx_heard(s, &p, hz * 10, -5, 6, 0, slot);
}

fn sat_tx_item_rows(live: &FtxLive) -> usize {
    (0..live.len()).filter(|&i| matches!(live.at(i), Some(ftx::Item::Tx { .. }))).count()
}

fn sat_rx_at(t_ms: u64, sub: u8) -> u32 {
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("transponder pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, sub).expect("dial");
    let d = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    d.downlink_lo(t_ms, dial).expect("downlink lo").sat_rx
}

/// A fresh FTX satellite item on active slot C with the chosen 0 5 3 APRS slot-C owner.
fn sat_tx_app_slot_c(aprs_select: u8) -> (crate::App, Sample, LiveAll, u32) {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = sat_live(0, 0, SatTxMiss::None);
    let mut now = 1_000u32;
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    app.set_region(Some(ferrite_core::txplan::Region::Us), false);
    app.set_aprs_select(aprs_select);
    now += 50;
    app.tick(now, &live, &s);
    tap_app(&mut app, &mut now, &live, &s, Key::Slot);
    tap_app(&mut app, &mut now, &live, &s, Key::Slot);
    assert_eq!(app.active(), crate::aprs::APRS_SLOT);
    attach_sat_sample(&mut app);
    app.open(Dest::Ftx);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    (app, s, live, now)
}

// #18
#[test]
fn sat_late_start_uses_the_actual_frame_start() {
    let profile = &crate::ftx_sat::RS44_PROFILE;
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(profile, tp, 0).expect("dial");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let (boundary, _) = sat_busy_frame(&sat_tracker());
    let target_slot = (boundary / ftx_ft4::FT4_SLOT_MS) as u32;
    for (elapsed, click) in [(600u64, false), (1_000, true), (1_489, false)] {
        let (mut app, s, live, mut now) = sat_tx_app();
        let tx_hz = if click {
            1_200
        } else {
            app.set.ftx_tx_hz = 1_500;
            1_500
        };
        let c = if click {
            sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 3_000);
            let _ = drain_cmds(&mut app);
            let row_slot = target_slot - 1; // opposite parity to the target slot
            sat_feed_text(
                &mut app,
                &s,
                "CQ K1ABC FN42",
                row_slot,
                0,
                1_200,
                crate::ftx_sat::SLOPE_UNKNOWN_Q8,
                crate::ftx_sat::SLOPE_UNKNOWN_Q8,
            );
            select_row(&mut app, &s, b"CQ K1ABC FN42");
            tap_app(&mut app, &mut now, &live, &s, Key::Menu);
            sat_tick_utc(&mut app, &s, &live, &mut now, boundary + elapsed);
            drain_cmds(&mut app)
        } else {
            sat_tick_utc(&mut app, &s, &live, &mut now, boundary + elapsed);
            let _ = drain_cmds(&mut app);
            app.key_down(Key::Ptt(PTT_A), now, &s);
            app.key_up(Key::Ptt(PTT_A), now, &s);
            drain_cmds(&mut app)
        };
        let (_tones, got_dop, tx_f, audio_hz) = sat_frame_in(&c);
        let got_elapsed = c
            .iter()
            .find_map(|x| match x {
                RadioCmd::SatFtxTx { elapsed_ms, audio_hz, .. } if *audio_hz != 0 => Some(u64::from(*elapsed_ms)),
                _ => None,
            })
            .expect("a frame");
        assert_eq!(got_elapsed, elapsed, "the key-up carries the actual elapsed time");
        let actual = boundary + elapsed.max(u64::from(ftx_ft4::FT4_NOM_START_MS));
        let region = app.set.tx_region();
        let up = dop.uplink_plan(profile, tp, actual, dial, tx_hz, region, false).expect("plan at the actual start");
        let nominal = dop
            .uplink_plan(profile, tp, boundary + u64::from(ftx_ft4::FT4_NOM_START_MS), dial, tx_hz, region, false)
            .expect("plan at the nominal start");
        assert_ne!(
            up.doppler.start_chz, nominal.doppler.start_chz,
            "the busy frame tells the actual start from the nominal one (click={click})"
        );
        assert!(up.doppler.start_chz.abs() <= 500, "residual within half a 10 Hz step: {}", up.doppler.start_chz);
        assert_eq!(
            got_dop,
            (up.doppler.start_chz - 1000, up.doppler.rate_chz_s, up.doppler.accel_chz_s2),
            "start_chz is at boundary + max(500, {elapsed})"
        );
        assert_eq!(tx_f, up.tx);
        let region_idx = txplan_region_index(region);
        assert!(
            c.contains(&RadioCmd::TxPlan { tx: up.tx, region: region_idx, extend: false, confirmed: false }),
            "elapsed {elapsed}: {c:?}"
        );
        assert_eq!(audio_hz, 10, "the cancel-safe audio byte");
    }
}

// #24
#[test]
fn sat_own_slot_decode_and_tx_done_leave_the_reply_unchanged() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert_eq!(
        s.data().ftx().unwrap().state_qso().map(|q| q.reply),
        Some(Reply::Grid),
        "the click started the exchange"
    );
    sat_feed_text_snr(
        &mut app,
        &s,
        "BG7NZL K1ABC -14",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    let q = s.data().ftx().unwrap().state_qso().expect("exchange");
    assert_eq!(q.reply, Reply::RogerReport(-5));
    assert_eq!(q.rx_hz, 1_200);

    let target = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS + 600;
    sat_tick_utc(&mut app, &s, &live, &mut now, target);
    let _ = drain_cmds(&mut app);
    assert!(s.data().ftx().unwrap().in_flight(), "the RogerReport frame is on air");

    // A report on our own parity is display-only, even on a full-duplex satellite.
    sat_feed_text_snr(
        &mut app,
        &s,
        "BG7NZL K1ABC -12",
        slot + 1,
        0,
        1_400,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -6,
    );
    let q = s.data().ftx().unwrap().state_qso().expect("still the same exchange");
    assert_eq!(q.call.as_bytes(), b"K1ABC");
    assert_eq!(q.reply, Reply::RogerReport(-5));
    assert_eq!(q.rst_rcvd, -14);
    assert_eq!(q.rx_hz, 1_200);
    assert_eq!(q.tx_left, RETRIES);

    let mut live_done = live;
    live_done.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    now += 50;
    app.tick(now, &live_done, &s);
    assert!(!s.data().ftx().unwrap().in_flight());
    let q = s.data().ftx().unwrap().state_qso().expect("the same exchange still runs");
    assert_eq!(q.call.as_bytes(), b"K1ABC");
    assert_eq!(q.tx_left, RETRIES, "completion does not spend a repeat");
    assert_eq!(s.data().ftx_qsos(), 0, "a RogerReport completion is not a log");
}

fn sat_logged_exchange(app: &mut crate::App, s: &Sample, live: &LiveAll, now: &mut u32) {
    let (slot, _) = at_next_ft4_slot(app, s, live, now, 2_000);
    sat_feed_text_snr(
        app,
        s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    select_row(app, s, b"CQ K1ABC FN42");
    tap_app(app, now, live, s, Key::Menu);
    sat_feed_text_snr(
        app,
        s,
        "BG7NZL K1ABC -14",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    let target = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS + 600;
    sat_tick_utc(app, s, live, now, target);
    sat_tick_utc(app, s, live, now, target + ftx_ft4::FT4_SLOT_MS);
    let _ = drain_cmds(app);
    sat_feed_text_snr(
        app,
        s,
        "BG7NZL K1ABC RRR",
        slot + 2,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    assert_eq!(s.data().ftx_qsos(), 1, "the RRR heard logged the exchange");
    assert!(s.data().ftx().unwrap().state_qso().is_some_and(|q| q.logged));
}

/// One Stateless satellite R-report frame (a peer report addressed to us). Returns the record the TX
/// commit wrote, the expected TX absolute frequency from the emitted plan, the expected RX carrier (last
/// non-zero `SatRx` * 10), and the frame's TX audio offset.
fn sat_stateless_rreport(
    xit: i16,
    sub: u8,
    leave_screen: bool,
) -> (ferrite_core::ftx_qso::FtxQso, u32, u32, u16) {
    use crate::ftx_sat::SLOPE_UNKNOWN_Q8 as UNKNOWN;
    use crate::settings::QsoMode;
    let (mut app, s, live, mut now) = sat_tx_app();
    if sub != 0 {
        set_sat_sub(&mut app, sub);
    }
    app.set.ftx_rs44_xit = xit;
    ftx::set_qso_mode(&mut app, s.data(), QsoMode::Stateless);
    let _ = drain_cmds(&mut app);
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text_snr(&mut app, &s, "BG7NZL K1ABC -12", slot, sub, 1_200, UNKNOWN, UNKNOWN, -5);
    select_row(&mut app, &s, b"BG7NZL K1ABC -12");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "the R-report is queued");
    let _ = drain_cmds(&mut app);
    let target = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS + 600;
    sat_tick_utc(&mut app, &s, &live, &mut now, target);
    let launch_cmds = drain_cmds(&mut app);
    assert!(app_scr(&app).tx, "the satellite frame launched");
    let (_tones, (start_chz, _rate, _accel), plan_tx, audio_step) = sat_frame_in(&launch_cmds);
    assert_eq!(audio_step, 10, "the carrier accounting step, not the TX audio offset");
    // The App sends `start_chz - 1000`; the record uses the unmodified plan residual.
    let plan_start_chz = i32::from(start_chz) + 1000;
    let num = i64::from(plan_tx) * 10_000 + i64::from(plan_start_chz) * 10;
    let expected_tx = (if num >= 0 { (num + 500) / 1000 } else { (num - 500) / 1000 }) as u32;
    let tx_offset = app.set.ftx_tx_hz;
    if leave_screen {
        hide_ftx_screen(&mut app);
    }
    let done = sat_live(1, 0, SatTxMiss::None);
    sat_tick_utc(&mut app, &s, &done, &mut now, target + 100);
    let done_cmds = drain_cmds(&mut app);
    let last_sat_rx = launch_cmds
        .iter()
        .chain(done_cmds.iter())
        .rev()
        .find_map(|c| match c {
            RadioCmd::SatRx(f) if *f != 0 => Some(*f),
            _ => None,
        })
        .expect("the link tuned the downlink");
    let rec = s.data().ftx_qso(0).expect("the TX commit wrote a record");
    assert!(!rec.complete, "the R-report TX commit leaves the exchange unfinished");
    (rec, expected_tx, last_sat_rx * 10, tx_offset)
}

fn sat_check_logged(s: &Sample) {
    let rec = s.data().ftx_qso(0).expect("the record");
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial");
    assert_eq!(rec.tx_offset_hz, 1_200);
    assert_eq!(rec.rx_offset_hz, 1_200);
    assert!(
        rec.tx_freq_hz == 0 || (144_000_000..148_000_000).contains(&rec.tx_freq_hz),
        "a satellite log's TX frequency is the 2 m uplink (or 0 only when no frame was sent): {}",
        rec.tx_freq_hz
    );
    assert_eq!(rec.rx_carrier_hz % 10, 0, "SatRx is a 10 Hz unit");
    assert_ne!(rec.rx_carrier_hz, dial * 10, "the RX carrier includes the downlink Doppler");
    assert_eq!(rec.my_call.as_bytes(), b"BG7NZL");
    assert_eq!(rec.peer_call.as_bytes(), b"K1ABC");
    assert_eq!(rec.stage, 6);
    assert!(rec.complete);
    assert_eq!(rec.proto, FtxProto::Ft4, "RS-44 is FT4");
    assert_eq!(rec.prop, ferrite_core::ftx_qso::FtxProp::Satellite);
    assert_eq!(rec.submode, 1, "RS-44's stable sub-form value");
}

// #26
#[test]
fn sat_completed_log_survives_click_ptt_and_leaving() {
    // 1) Click another row straight after RRR completed the exchange.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_logged_exchange(&mut app, &s, &live, &mut now);
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ VE3XYZ FN25",
        900,
        0,
        800,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    select_row(&mut app, &s, b"CQ VE3XYZ FN25");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    tick_app(&mut app, &mut now, &live, &s, 1_000);
    assert_eq!(s.data().ftx_qsos(), 1, "the finished exchange was logged before the click replaced it");
    sat_check_logged(&s);
    let sent = s.data().ftx_qso(0).unwrap();
    assert!(
        (144_000_000..148_000_000).contains(&sent.tx_freq_hz),
        "State's RX-side log carries the uplink of the frame we sent: {}",
        sent.tx_freq_hz
    );
    tick_app(&mut app, &mut now, &live, &s, 1_000);
    assert_eq!(s.data().ftx_qsos(), 1, "and only once");

    // 2) PTT starts CQ straight after RRR.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_logged_exchange(&mut app, &s, &live, &mut now);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    tick_app(&mut app, &mut now, &live, &s, 1_000);
    assert_eq!(s.data().ftx_qsos(), 1, "PTT dropped the QSO only after the log was written");
    sat_check_logged(&s);
    tick_app(&mut app, &mut now, &live, &s, 1_000);
    assert_eq!(s.data().ftx_qsos(), 1, "and only once");

    // 3) BACK leaves straight after RRR.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_logged_exchange(&mut app, &s, &live, &mut now);
    app.back();
    tick_app(&mut app, &mut now, &live, &s, 1_000);
    assert_eq!(s.data().ftx_qsos(), 1, "leaving kept the log");
    sat_check_logged(&s);
    tick_app(&mut app, &mut now, &live, &s, 1_000);
    assert_eq!(s.data().ftx_qsos(), 1, "and only once");

    // 4) A store that refuses keeps the completed log until a later tick retries it.
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    sat_feed_text_snr(
        &mut app,
        &s,
        "BG7NZL K1ABC -14",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    let target = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS + 600;
    sat_tick_utc(&mut app, &s, &live, &mut now, target);
    sat_tick_utc(&mut app, &s, &live, &mut now, target + ftx_ft4::FT4_SLOT_MS);
    let _ = drain_cmds(&mut app);
    let data = RefusingData { s: &s, refuse: core::cell::Cell::new(true), calls: core::cell::Cell::new(0) };
    let p = ftx::pack_ftx("BG7NZL K1ABC 73").expect("encode");
    s.data().ftx().unwrap().sat_attribute_tune(u64::from(slot + 2), 0, 0);
    app.ftx_heard_ft4(
        &data,
        &p,
        12_000,
        -5,
        6,
        0,
        slot + 2,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    assert_eq!(data.calls.get(), 1, "the store was asked once");
    assert!(s.data().ftx().unwrap().state_qso().is_none(), "TX6 closed the QSO before the retry");
    assert_eq!(s.data().ftx_qsos(), 0, "and refused the write");
    app.back();
    crate::ftx::slot_tick(&mut app, &live, &data);
    assert_eq!(data.calls.get(), 2, "leaving retried the held log");
    assert_eq!(s.data().ftx_qsos(), 0, "still refused");
    data.refuse.set(false);
    crate::ftx::slot_tick(&mut app, &live, &data);
    assert_eq!(s.data().ftx_qsos(), 1, "the next tick wrote it");
    assert_eq!(data.calls.get(), 3);
    sat_check_logged(&s);
    crate::ftx::slot_tick(&mut app, &live, &data);
    assert_eq!(s.data().ftx_qsos(), 1, "once written, nothing retries");
    assert_eq!(data.calls.get(), 3);
}

// #27
#[test]
fn sat_leave_and_ptt_preserve_the_rx_log_once() {
    // Leaving after TX4 keeps its record.
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let mut live = live;
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    app.back();
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "leaving after our RR73 keeps the record");
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1);

    // The old RR73 completion after PTT must not touch the new CQ or log again.
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let mut live = live;
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "PTT kept the single RX log");
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1);
}

// #29
#[test]
fn sat_click_with_pending_tx_done_logs_once() {
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let slot = ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ VE3XYZ FN25",
        slot + 1,
        0,
        800,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    let mut live = live;
    // The old frame finished on the Radio, but no tick has consumed that yet.
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    assert!(s.data().ftx().unwrap().in_flight(), "the App has not consumed the moved counter");
    select_row(&mut app, &s, b"CQ VE3XYZ FN25");
    app.key_down(Key::Menu, now, &s);
    now += 80;
    app.key_up(Key::Menu, now, &s);
    assert_eq!(
        s.data().ftx().unwrap().state_qso().expect("the new exchange").call.as_bytes(),
        b"VE3XYZ",
        "the click started the new exchange at once"
    );
    assert!(s.data().ftx().unwrap().in_flight(), "the old RR73 frame is still on air");
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "the pending completion left the RX log alone");
    let rec = s.data().ftx_qso(0).expect("the record");
    assert_eq!(rec.peer_call.as_bytes(), b"K1ABC");
    assert_eq!(s.data().ftx().unwrap().state_qso().expect("the new exchange").call.as_bytes(), b"VE3XYZ");
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(s.data().ftx_qsos(), 1, "and only once");
}

// #33
#[test]
fn sat_every_frame_resends_the_command_sequence() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(sat_full_sequence(&c), "first frame: {c:?}");

    let mut live = live;
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    sat_tick_utc(&mut app, &s, &live, &mut now, (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS + 600);
    let _ = drain_cmds(&mut app);
    sat_tick_utc(&mut app, &s, &live, &mut now, (u64::from(slot) + 2) * ftx_ft4::FT4_SLOT_MS + 600);
    let c = drain_cmds(&mut app);
    assert!(sat_full_sequence(&c), "second frame is complete again: {c:?}");
}

/// The modulation setting rides on every key-up: FSK by default, GFSK-1 or GFSK-2 as set, on the ground and on
/// the satellite.
#[test]
fn modulation_rides_on_every_key_up() {
    use ferrite_core::keys::PTT_A;

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // PTT1 is Stateless behaviour
    app.set.ftx_shape = 2;
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    now += 50;
    app.tick(now, &live, &s);
    now = 2_000;
    app.tick(now, &live, &s);
    app.sat_clock(Some(1_800_000_000), false, None); // an exact 15 s boundary
    now += 100;
    app.tick(now, &live, &s);
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    for _ in 0..5 {
        app.knob(1, now, &s); // 20 m up to 50.313 MHz: transmit is allowed from 18 MHz
        now += 50;
        app.tick(now, &live, &s);
    }
    let _ = drain_cmds(&mut app);
    now = 2_000 + 16_200; // 1.2 s into the next slot
    app.tick(now, &live, &s);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 40, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::FtxEmit(2)), "the ground key-up sends GFSK-2: {c:?}");
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "{c:?}");

    let (mut app, s, live, mut now) = sat_tx_app();
    app.set.ftx_shape = 1;
    let _ = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(sat_full_sequence(&c), "{c:?}");
    assert!(c.contains(&RadioCmd::FtxEmit(1)), "the satellite key-up sends GFSK-1: {c:?}");
}

/// The settings page's ninth row, Modulation: `9` selects it, ◀▶ cycles FSK, GFSK-1, GFSK-2 and wraps, `#` resets
/// to FSK.
#[test]
fn modulation_row_cycles_and_resets() {
    let (mut app, s, live, mut now) = ftx_app();
    assert_eq!(app.set.ftx_shape, 0, "FSK by default");
    hold_app(&mut app, &mut now, &live, &s, Key::Menu, 700); // long OK: the settings page
    tap_app(&mut app, &mut now, &live, &s, Key::Digit(9));
    assert_eq!(app_scr(&app).opt, 9);
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app.set.ftx_shape, 1, "GFSK-1");
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app.set.ftx_shape, 2, "GFSK-2");
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    assert_eq!(app.set.ftx_shape, 0, "wraps to FSK");
    tap_app(&mut app, &mut now, &live, &s, Key::Left);
    assert_eq!(app.set.ftx_shape, 2, "and back the other way");
    tap_app(&mut app, &mut now, &live, &s, Key::Hash);
    assert_eq!(app.set.ftx_shape, 0, "# resets to FSK");
    assert_eq!(app_scr(&app).opt, 9, "the row stays selected");
}

/// The settings page stays inside the content area (UI-RULES 8): with its ninth row the help under the rows
/// still ends above the hint bar at y = 300.
#[test]
fn settings_page_help_stays_above_the_hint_bar() {
    struct Boxes(Vec<(i32, i32, std::string::String)>);
    impl ferrite_ui::panel::Panel for Boxes {
        fn window(&mut self, _: i32, _: i32, _: i32, _: i32) {}
        fn push(&mut self, _: u16, _: u32) {}
        fn push_buf(&mut self, _: &[u16]) {}
        fn text_hint(&mut self, _: i32, y0: i32, _: i32, y1: i32, s: &[u8]) {
            self.0.push((y0, y1, std::string::String::from_utf8_lossy(s).into_owned()));
        }
        fn offscreen(&self) -> bool {
            true
        }
        fn text_only(&self) -> bool {
            true
        }
    }
    let (mut app, s, live, mut now) = ftx_app();
    hold_app(&mut app, &mut now, &live, &s, Key::Menu, 700);
    tap_app(&mut app, &mut now, &live, &s, Key::Digit(9));
    let mut drawn = Boxes(Vec::new());
    app.render(&mut drawn, &live, &Device::default(), &s);
    let find = |text: &str| drawn.0.iter().find(|t| t.2 == text).unwrap_or_else(|| panic!("{text} is not drawn: {:?}", drawn.0)).clone();
    let (row_y0, row_y1, _) = find("Modulation");
    let (_, value_y1, _) = find("FSK");
    let (help_y0, _, _) = find("FSK, GFSK-1 or GFSK-2");
    assert!(row_y1 < 300 && value_y1 < 300, "the row: y {row_y0}..{row_y1}, the value to {value_y1}");
    // The help block is filled from 36 px above its text to 19 px below it.
    assert!(help_y0 >= 20 && help_y0 + 19 < 300, "the help block ends at y {}", help_y0 + 19);
    assert!(row_y0 < help_y0 && help_y0 - row_y0 <= 60, "the ninth row is the last one, just above the help: {row_y0}, {help_y0}");
}

// #34
#[test]
fn sat_tx_offset_is_the_peer_for_a_reply_and_the_setting_for_cq() {
    let profile = &crate::ftx_sat::RS44_PROFILE;
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(profile, tp, 0).expect("dial");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");

    // Reply: the peer's 1 234 Hz wins over the 1 700 Hz setting.
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set.ftx_tx_hz = 1_700;
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_234,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    let reply_boundary = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS;
    sat_tick_utc(&mut app, &s, &live, &mut now, reply_boundary + 600);
    let c = drain_cmds(&mut app);
    let (_tones, got_dop, tx_f, audio) = sat_frame_in(&c);
    let actual = reply_boundary + 600;
    let region = app.set.tx_region();
    let up = dop.uplink_plan(profile, tp, actual, dial, 1_234, region, false).expect("reply plan");
    assert_eq!(tx_f, up.tx, "the reply uses the peer's audio");
    assert_eq!(got_dop, (up.doppler.start_chz - 1000, up.doppler.rate_chz_s, up.doppler.accel_chz_s2));
    assert_eq!(audio, 10);
    let other = dop.uplink_plan(profile, tp, actual, dial, 1_700, region, false).expect("other plan");
    assert_ne!(tx_f, other.tx, "the reply did not use the setting");
    assert_eq!(app.set.ftx_tx_hz, 1_234, "Hold offset Off follows the peer's rx Hz");

    // CQ: the 1 600 Hz setting is the offset.
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set.ftx_tx_hz = 1_600;
    let (slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    let (tones, got_dop, tx_f, audio) = sat_frame_in(&c);
    let actual = boundary + 600;
    let region = app.set.tx_region();
    let up = dop.uplink_plan(profile, tp, actual, dial, 1_600, region, false).expect("CQ plan");
    assert_eq!(tx_f, up.tx, "CQ uses the setting");
    assert_eq!(got_dop, (up.doppler.start_chz - 1000, up.doppler.rate_chz_s, up.doppler.accel_chz_s2));
    assert_eq!(audio, 10);
    let other = dop.uplink_plan(profile, tp, actual, dial, 1_500, region, false).expect("other plan");
    assert_ne!(tx_f, other.tx, "CQ did not fall back to 1 500 Hz");
    // The transmitted tone table is the mirror (3 - tone) of the encoded CQ payload.
    let payload = ftx::pack_ftx("CQ BG7NZL OL63").expect("encode");
    let std_tones = esftx::Payload::from_bytes(payload).unwrap().ft4_tones();
    for k in 0..ftx_ft4::FT4_TONES {
        assert_eq!(tones[k], crate::ftx_sat::mirror_tone(std_tones[k]), "mirror tone {k}");
    }
    let _ = slot;
}

// #36
#[test]
fn sat_stop_then_leaving_still_cancels_the_frame() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "{c:?}");
    let live_list = s.data().ftx().unwrap();
    assert!(live_list.in_flight(), "the CQ frame is on air");
    assert_eq!(sat_tx_item_rows(live_list), 1, "the sent CQ frame is recorded");

    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert_eq!(live_list.cq_state().0, CqState::Off, "PTT turned CQ off");
    assert!(live_list.in_flight(), "stop did not pretend the Radio's frame is gone");
    let _ = drain_cmds(&mut app);

    app.key_down(Key::Exit, now, &s);
    now += 100;
    app.tick(now, &live, &s);
    app.key_up(Key::Exit, now, &s);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(
        c.contains(&RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 }),
        "leaving cancels the frame: {c:?}"
    );
    assert!(!live_list.in_flight(), "only the cancel cleared the mark");
    assert_eq!(sat_tx_item_rows(live_list), 1, "the cancel keeps the already-sent TX row");
    let later = utc_ms(&app, &s) + 200;
    sat_tick_utc(&mut app, &s, &live, &mut now, later);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)),
        "no later frame: {c:?}"
    );
}

fn sat_readback_line(app: &crate::App, s: &Sample, live: &LiveAll) -> std::string::String {
    use crate::term::cmd::Line;
    let mut line = Line::new();
    let mut i = 0;
    while uistate::line(app, s, &Device::default(), live, i, &mut line) {
        let text = std::string::String::from_utf8_lossy(line.as_bytes()).into_owned();
        if text.starts_with("ftx ") {
            return text;
        }
        i += 1;
        assert!(i < 200, "the readback never ends");
    }
    panic!("no ftx line in the readback");
}

// #39
#[test]
fn sat_no_time_or_place_claims_nothing() {
    for (utc, here, gate) in [
        (None, Some(SAT_HERE), "need time"),
        (Some(crate::sat::SIM_T0), None, "need place"),
        (None, None, "need time"),
    ] {
        let (mut app, s, live, mut now) = ftx_app();
        attach_sat_sample(&mut app);
        app.sat_clock(utc, utc.is_some(), here);
        put_sat(&mut app);
        tick_app(&mut app, &mut now, &live, &s, 50);
        let c = drain_cmds(&mut app);
        let f = app_scr(&app);
        assert_eq!(ftx::sat_gate(&app, &f), Some(gate), "gate {gate}");
        assert!(ftx::sat_dial(&app, &f).is_none());
        assert!(app.ftx_dsp_cfg(&live, &s).is_none(), "no decoder with {gate}");
        assert!(
            !c.iter().any(|x| matches!(x, RadioCmd::SatZif(true) | RadioCmd::SatRx(_))),
            "nothing tuned with {gate}: {c:?}"
        );
        let text = sat_readback_line(&app, &s, &live);
        assert!(text.contains("radio=0"), "the decoder slot is free: {text}");
        let v = sat_screen_text(&mut app, &live, &s);
        assert!(v.iter().any(|l| l == gate), "the status line says {gate}: {v:#?}");
        assert!(!v.iter().any(|l| l.contains("435.")), "no nominal downlink claimed: {v:#?}");
        tick_app(&mut app, &mut now, &live, &s, 10_000);
        let c = drain_cmds(&mut app);
        assert!(
            !c.iter().any(|x| matches!(x, RadioCmd::SatZif(true) | RadioCmd::SatRx(_))),
            "still nothing tuned with {gate}: {c:?}"
        );
    }
}

// #41
#[test]
fn sat_low_power_refuses_the_item() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    app.lpm |= crate::lpm::LPM_ON;
    tick_app(&mut app, &mut now, &live, &s, 50);
    let c = drain_cmds(&mut app);
    let f = app_scr(&app);
    assert_eq!(ftx::sat_gate(&app, &f), Some("Low Power Mode"));
    assert!(app.ftx_dsp_cfg(&live, &s).is_none(), "the decoder slot stays free");
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatZif(true) | RadioCmd::SatRx(_))),
        "nothing tuned in Low Power Mode: {c:?}"
    );
    let text = sat_readback_line(&app, &s, &live);
    assert!(text.contains("radio=0"), "the decoder is not claimed: {text}");
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "Low Power Mode"), "{v:#?}");

    let _ = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("Low Power Mode"), "PTT says why");
    assert!(!app_scr(&app).tx);
    assert!(app.ftx_dsp_cfg(&live, &s).is_none());
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::SatFtxTx { .. }
                | RadioCmd::FtxProto(_)
                | RadioCmd::FtxDoppler { .. }
                | RadioCmd::FtxTones { .. }
                | RadioCmd::TxPlan { .. }
        )),
        "no frame in Low Power Mode: {c:?}"
    );
}

// #48
#[test]
fn sat_a_beacon_entry_before_the_transponder_is_skipped() {
    let list = sat_with(
        [
            sat_tp(14_593_500, 43_560_500, Kind::Beacon),
            sat_tp(14_596_500, 43_564_000, Kind::Voice),
            Transponder::default(),
            Transponder::default(),
            Transponder::default(),
        ],
        2,
    );
    let sat = *list.iter().find(|s| s.id == 44_909).expect("RS-44 in the sample");
    let t0 = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("the transponder, not the beacon");
    assert_eq!((t0.up, t0.down), (14_596_500, 43_564_000), "the second entry");
    assert!(crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).is_some(), "the planner finds it");

    let (mut app, s, live, mut now) = ftx_app();
    sat_attach_sats(&mut app, list);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let c = drain_cmds(&mut app);
    let rx = sat_rx_cmds(&c);
    assert_eq!(rx.len(), 1, "opening tunes the downlink once: {c:?}");
    assert!(
        (crate::ftx_sat::RS44_PROFILE.down_band.0..=crate::ftx_sat::RS44_PROFILE.down_band.1).contains(&rx[0]),
        "inside the transponder's downlink band: {}",
        rx[0]
    );
    assert!(sat_zif_before_every_satrx(&c), "{c:?}");
    let f = app_scr(&app);
    assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200));
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, t0, f.sub).expect("dial");
    let frame_start = crate::ftx::rx_slot(&app) * ftx_ft4::FT4_SLOT_MS + u64::from(ftx_ft4::FT4_NOM_START_MS);
    let expected = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE)
        .expect("SGP4")
        .downlink_lo(frame_start, dial)
        .expect("downlink lo")
        .sat_rx;
    assert_eq!(rx[0], expected, "the second entry's downlink, not the beacon's");
    assert_eq!(app.ftx_dsp_cfg(&live, &s).expect("claimed").band, 0x80);
}

// #49
#[test]
fn sat_downlink_retune_only_at_slot_boundary() {
    let (boundary, frame) = sat_busy_frame(&sat_tracker());
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 3_000);
    let _ = drain_cmds(&mut app);

    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS - 1);
    let c = drain_cmds(&mut app);
    assert!(sat_rx_cmds(&c).is_empty(), "not before the fire time");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatZif(_))), "no zero-IF mark without a tune: {c:?}");

    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS);
    let c = drain_cmds(&mut app);
    assert_eq!(sat_rx_cmds(&c).len(), 1, "one retune at boundary - 0.5 s - settle");
    assert!(sat_zif_before_every_satrx(&c), "SatZif(true) immediately before the retune: {c:?}");

    for at in [boundary - 500, boundary - 1, boundary, frame, frame + 1_000] {
        sat_tick_utc(&mut app, &s, &live, &mut now, at);
        let c = drain_cmds(&mut app);
        assert!(sat_rx_cmds(&c).is_empty(), "no retune at {at} inside the slot: {c:?}");
        assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatZif(_))), "no zero-IF mark at {at}: {c:?}");
    }
}

// #50
#[test]
fn sat_downlink_retunes_every_slot() {
    let (boundary, _) = sat_busy_frame(&sat_tracker());
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 3_000);
    let _ = drain_cmds(&mut app);

    let mut seen = Vec::new();
    for n in 0..3u64 {
        let b = boundary + n * ftx_ft4::FT4_SLOT_MS;
        sat_tick_utc(&mut app, &s, &live, &mut now, b - crate::ftx_sat::RETUNE_LEAD_MS);
        let c = drain_cmds(&mut app);
        let got = sat_rx_cmds(&c);
        assert_eq!(got.len(), 1, "slot {n} retuned once: {got:?}");
        assert!(sat_zif_before_every_satrx(&c), "slot {n}: SatZif(true) before the retune: {c:?}");
        seen.push(got[0]);
    }
    assert_ne!(seen[0], seen[1], "the next slot's Doppler differs: {seen:?}");
    assert_ne!(seen[1], seen[2], "the next slot's Doppler differs: {seen:?}");
}

// #60
#[test]
fn sat_leave_radio_lost_and_ring_expiry_never_use_current_sub() {
    let (boundary, frame) = sat_busy_frame(&sat_tracker());
    let target = (boundary / ftx_ft4::FT4_SLOT_MS) as u16;

    // a) Leave/reopen: the old slot is unknown, and clicking it does not arm.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 3_000);
    let _ = drain_cmds(&mut app);
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS);
    let _ = drain_cmds(&mut app);
    set_sat_sub(&mut app, 7);
    toggle_proto(&mut app, &mut now, &live, &s); // SAT -> FT8 at the boundary
    sat_tick_utc(&mut app, &s, &live, &mut now, frame + 2_000);
    let _ = drain_cmds(&mut app);
    assert!(!ftx::is_sat(&app_scr(&app)), "the mode switch left SAT");
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Left); // FT8 -> SAT (backwards)
    if let Screen::Ftx(f) = app.screen() {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    let cur = utc_ms(&app, &s);
    sat_tick_utc(&mut app, &s, &live, &mut now, (cur / 15_000 + 1) * 15_000 + 600);
    assert!(ftx::is_sat(&app_scr(&app)));
    assert_eq!(app_scr(&app).sub, 2, "re-entry lands on the satellite's default dial");
    let _ = drain_cmds(&mut app);
    sat_feed_raw(&mut app, &s, "CQ K1ABC FN42", u32::from(target), 1_200);
    let list = s.data().ftx().unwrap();
    let idx = heard_index(list, b"CQ K1ABC FN42").expect("row");
    assert_eq!(list.row_sub(idx), crate::ftx_sat::SUB_UNKNOWN, "old session: unknown, not the new +7 knob");
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    app.key_down(Key::Menu, now, &s);
    now += 80;
    app.key_up(Key::Menu, now, &s);
    assert_eq!(toast(&app).as_deref(), Some("Freq unknown"));
    assert!(list.state_qso().is_none() && !list.has_pending_or_target(), "an unowned row does not arm");

    // b) A lease drop clears the session's ring; a decode of that slot cannot use the knob left at +7.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 3_000);
    let _ = drain_cmds(&mut app);
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS);
    let _ = drain_cmds(&mut app);
    set_sat_sub(&mut app, 7);
    let mut live_lost = live;
    live_lost.lease_drops = live_lost.lease_drops.wrapping_add(1);
    sat_tick_utc(&mut app, &s, &live_lost, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS + 100);
    let c = drain_cmds(&mut app);
    assert!(!c.contains(&RadioCmd::SatRx(0)));
    let list = s.data().ftx().unwrap();
    assert_eq!(list.sat_sub_for_slot(target), crate::ftx_sat::SUB_UNKNOWN, "radio lost: ring cleared");
    sat_feed_raw(&mut app, &s, "CQ K1ABC FN42", u32::from(target), 1_200);
    let idx = heard_index(list, b"CQ K1ABC FN42").expect("row");
    assert_eq!(list.row_sub(idx), crate::ftx_sat::SUB_UNKNOWN, "radio lost: no old attribution");
    assert!(list.state_qso().is_none() && !list.has_pending_or_target(), "an unowned row does not arm");

    // c) The ring boundary is an exact-slot boundary: an evicted slot has no attribution and no fallback.
    let list = FtxLive::new();
    for (i, sub) in [0u8, 1, 2, 3].into_iter().enumerate() {
        list.sat_attribute_tune(500 + i as u64, sub, 0);
    }
    assert_eq!(list.sat_sub_for_slot(500), crate::ftx_sat::SUB_UNKNOWN, "an evicted slot is unknown");
    assert_eq!(list.sat_sub_for_slot(501), 1);
    assert_eq!(list.sat_sub_for_slot(503), 3);
}

// #64
#[test]
fn sat_status_line_shows_the_dial() {
    let (mut app, s, live, mut now) = sat_tx_app();
    set_sat_sub(&mut app, 2); // the satellite's default dial: 435.612 MHz
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "RS-44 435.612"), "sub 2 (the default) shows 435.612: {v:#?}");

    for _ in 0..7 {
        tap_app(&mut app, &mut now, &live, &s, Key::Right);
    }
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "RS-44 435.619"), "sub +7 shows the shifted dial: {v:#?}");
    assert!(!v.iter().any(|l| l == "RS-44 435.612"), "the old dial is gone: {v:#?}");

    for _ in 0..14 {
        tap_app(&mut app, &mut now, &live, &s, Key::Left);
    }
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "RS-44 435.663"), "sub 53 shows the other side: {v:#?}");
}

// #67
#[test]
fn sat_cq_dial_and_self_audio_follow_the_same_model() {
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let profile = &crate::ftx_sat::RS44_PROFILE;
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let step = ftx_ft4::FT4_STEP_MHZ as i64;
    let mut cases = 0;
    for sub in [0u8, 28, 57] {
        let dial = crate::ftx_sat::dial_down(profile, tp, sub).expect("dial");
        for f in [167u16, 1_500, 2_600] {
            let (mut app, s, live, mut now) = sat_tx_app();
            app.set.ftx_tx_hz = f;
            set_sat_sub(&mut app, sub);
            if f == 1_500 {
                let v = sat_screen_text(&mut app, &live, &s);
                let want = std::format!(
                    "RS-44 {}",
                    std::string::String::from_utf8_lossy(crate::slot::mhz3(dial).as_bytes())
                );
                assert!(v.iter().any(|l| l == &want), "sub {sub}: status shows {want}: {v:#?}");
                app.radio.tx_built = true; // the status render used Device::default() (no TX build)
            }
            let (_, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
            app.key_down(Key::Ptt(PTT_A), now, &s);
            app.key_up(Key::Ptt(PTT_A), now, &s);
            let c = drain_cmds(&mut app);
            assert!(
                c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)),
                "sub {sub} F {f}: no frame went out: toast={:?} cmds={c:?}",
                toast(&app)
            );
            let (_tones, got_dop, tx_f, audio) = sat_frame_in(&c);
            let actual = boundary + 600;
            let region = app.set.tx_region();
            let up = dop.uplink_plan(profile, tp, actual, dial, f, region, false).expect("CQ plan");
            assert_eq!(tx_f, up.tx, "sub {sub} F {f}: TxPlan.tx");
            assert_eq!(got_dop, (up.doppler.start_chz - 1000, up.doppler.rate_chz_s, up.doppler.accel_chz_s2));
            assert_eq!(audio, 10, "sub {sub} F {f}: cancel-safe audio byte");

            // Our tone 0 is sent mirrored as tone 3; through the inverting transponder it returns at
            // dial + F, so the self-heard audio relative to the dial is F.
            let sum_mhz = i64::from(crate::ftx_sat::RS44_PROFILE.sum_10) * 10_000;
            let returned_mhz = sum_mhz - (up.f_tx_nom_mhz + 3 * step);
            assert_eq!(returned_mhz, i64::from(dial) * 10_000 + i64::from(f) * 1_000, "sub {sub} F {f}: self audio is F");
            if sub != 0 {
                let dial0 = crate::ftx_sat::dial_down(profile, tp, 0).expect("dial 0");
                let up0 = dop.uplink_plan(profile, tp, actual, dial0, f, region, false).expect("dial 0 plan");
                assert_ne!(tx_f, up0.tx, "sub {sub} F {f}: the current sub-dial sets the CQ dial");
            }
            cases += 1;
        }
    }
    assert_eq!(cases, 9, "three sub-dials x three CQ audio values");
}

// #73
#[test]
fn sat_cq_follows_the_current_sub() {
    let profile = &crate::ftx_sat::RS44_PROFILE;
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set.ftx_tx_hz = 1_500;
    set_sat_sub(&mut app, 21); // 9 sub-dials below the nominal centre (sub 30)
    let (slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    let (_tones, got_dop, tx1, audio1) = sat_frame_in(&c);
    let actual = boundary + 600;
    let region = app.set.tx_region();
    let dial1 = crate::ftx_sat::dial_down(profile, tp, 21).expect("dial 21");
    let up1 = dop.uplink_plan(profile, tp, actual, dial1, 1_500, region, false).expect("plan 21");
    assert_eq!(tx1, up1.tx);
    assert_eq!(got_dop, (up1.doppler.start_chz - 1000, up1.doppler.rate_chz_s, up1.doppler.accel_chz_s2));
    assert_eq!(audio1, 10, "CQ uses the setting");
    let dial30 = crate::ftx_sat::dial_down(profile, tp, 30).expect("dial 30");
    let up30 = dop.uplink_plan(profile, tp, actual, dial30, 1_500, region, false).expect("plan 30");
    let diff1 = (i64::from(tx1) - i64::from(up30.tx)) * 10;
    assert!((diff1 - 9_000).abs() <= 20, "CQ TxPlan.tx vs the nominal sub is {diff1} Hz, want +9000 Hz");

    // Finish that frame, turn the sub-dial, and the next CQ follows it.
    let mut live = live;
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 1, miss: 0, miss_why: SatTxMiss::None };
    sat_tick_utc(&mut app, &s, &live, &mut now, (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS + 600);
    let _ = drain_cmds(&mut app);
    set_sat_sub(&mut app, 27); // 3 sub-dials below the nominal centre
    let at2 = (u64::from(slot) + 2) * ftx_ft4::FT4_SLOT_MS + 600;
    sat_tick_utc(&mut app, &s, &live, &mut now, at2);
    let c = drain_cmds(&mut app);
    let (_tones2, got_dop2, tx2, _audio2) = sat_frame_in(&c);
    let dial2 = crate::ftx_sat::dial_down(profile, tp, 27).expect("dial 27");
    let up2 = dop.uplink_plan(profile, tp, at2, dial2, 1_500, region, false).expect("plan 27");
    assert_eq!(tx2, up2.tx);
    assert_eq!(got_dop2, (up2.doppler.start_chz - 1000, up2.doppler.rate_chz_s, up2.doppler.accel_chz_s2));
    let up30_2 = dop.uplink_plan(profile, tp, at2, dial30, 1_500, region, false).expect("plan 30 at2");
    let diff2 = (i64::from(tx2) - i64::from(up30_2.tx)) * 10;
    assert!((diff2 - 3_000).abs() <= 20, "next CQ TxPlan.tx vs the nominal sub is {diff2} Hz, want +3000 Hz");
}

// #74
#[test]
fn sat_click_aligns_the_receive_sub() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        6,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let idx = heard_index(s.data().ftx().unwrap(), b"CQ K1ABC FN42").expect("row");
    assert!(s.data().ftx().unwrap().row_sat(idx));
    assert_eq!(s.data().ftx().unwrap().row_sub(idx), 6);
    assert_eq!(app_scr(&app).sub, 0, "the knob is at sub 0 before the click");
    click_heard(&mut app, &mut now, &s, &live, b"CQ K1ABC FN42");
    assert_eq!(app_scr(&app).sub, 6, "clicking the sub-6 row aligns the receiver");
    let c = drain_cmds(&mut app);
    let t_ms = utc_ms(&app, &s);
    assert_eq!(sat_rx_cmds(&c), [sat_rx_at(t_ms, 6)], "the receive sub followed the click: {c:?}");
    assert!(sat_zif_before_every_satrx(&c), "{c:?}");
}

// #76
#[test]
fn sat_retune_cache_clears_when_the_lease_drops() {
    let (boundary, _) = sat_busy_frame(&sat_tracker());

    // a) the Radio task dropped the mode: its lease_drops counter moved.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 3_000);
    let _ = drain_cmds(&mut app);
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS);
    let c = drain_cmds(&mut app);
    let rs44 = s.data().ftx().expect("the copy");
    assert_eq!(sat_rx_cmds(&c).len(), 1, "tuned first: {c:?}");
    assert_eq!(rs44.retune_slot(), Some((boundary / ftx_ft4::FT4_SLOT_MS) as u32), "the boundary's slot is cached");

    let mut live_lost = live;
    live_lost.lease_drops = live_lost.lease_drops.wrapping_add(1);
    sat_tick_utc(&mut app, &s, &live_lost, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS + 100);
    let c = drain_cmds(&mut app);
    assert_eq!(rs44.retune_slot(), None, "the cache is cleared");
    assert!(sat_rx_cmds(&c).is_empty(), "no tune on the drop tick: {c:?}");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatZif(_))), "no zero-IF mark on the drop tick: {c:?}");

    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - crate::ftx_sat::RETUNE_LEAD_MS + 200);
    let c = drain_cmds(&mut app);
    assert_eq!(sat_rx_cmds(&c).len(), 1, "the next tick tunes again: {c:?}");
    assert!(sat_zif_before_every_satrx(&c), "SatZif(true) before the tune: {c:?}");
    assert!(rs44.retune_slot().is_some(), "the new slot is cached");

    // b) ModeLive leaves Sat after the radio was seen in it.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 3_000);
    let _ = drain_cmds(&mut app);
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary - 2_750);
    let rs44 = s.data().ftx().expect("the copy");
    assert!(rs44.retune_slot().is_some(), "still tuned while the radio is in Sat");

    let mut live_off = live;
    live_off.mode = ModeLive::Off;
    sat_tick_utc(&mut app, &s, &live_off, &mut now, boundary - 2_500);
    let c = drain_cmds(&mut app);
    assert_eq!(rs44.retune_slot(), None, "leaving Sat clears the cache");
    assert!(sat_rx_cmds(&c).is_empty(), "no tune on the drop tick: {c:?}");

    sat_tick_utc(&mut app, &s, &live_off, &mut now, boundary - 2_250);
    let c = drain_cmds(&mut app);
    assert_eq!(sat_rx_cmds(&c).len(), 1, "the next tick tunes again: {c:?}");
    assert!(sat_zif_before_every_satrx(&c), "SatZif(true) before the tune: {c:?}");
}

#[test]
fn sat_radio_lost_reads_the_ftx_in_flight_source() {
    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let ftx = s.data().ftx().unwrap();
    assert!(ftx.in_flight(), "an RR73 frame is on air");
    // With the retune cache already empty, the in-flight frame is the only reason a drop still counts as
    // losing the satellite downlink (the old screen's own `in_flight` is false on the FTX satellite item).
    ftx.clear_retune_slot();
    let mut live_lost = live;
    live_lost.lease_drops = live_lost.lease_drops.wrapping_add(1);
    now += 50;
    app.tick(now, &live_lost, &s);
    assert_eq!(toast(&app).as_deref(), Some("Frame not sent: RX off"));
    assert!(!s.data().ftx().unwrap().in_flight(), "the in-flight frame was abandoned on the drop");
    assert_eq!(s.data().ftx_qsos(), 1, "the abandoned frame left the RX log alone");
}

// #80
#[test]
fn sat_miss_without_an_in_flight_frame_is_silent() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, _) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    let list = s.data().ftx().unwrap();
    let armed = list.state_qso().expect("an armed sentence");
    assert!(!list.in_flight(), "nothing is on air before the frame's slot");
    assert!(list.has_pending_or_target(), "the reply is queued for its slot");

    // A miss counter change with nothing in flight only consumes the count.
    let mut live_miss = live;
    live_miss.mode = ModeLive::Sat {
        rssi: -100,
        open: false,
        tx_done: 0,
        miss: 1,
        miss_why: SatTxMiss::Refused(ferrite_core::txplan::Refusal::Locked),
    };
    let t_miss = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS - 2_000;
    sat_tick_utc(&mut app, &s, &live_miss, &mut now, t_miss);
    assert!(!list.in_flight(), "still nothing on air");
    let q = list.state_qso().expect("the armed sentence is untouched");
    assert_eq!(q.call.as_bytes(), armed.call.as_bytes());
    assert_eq!(q.reply, armed.reply);
    assert_eq!(q.tx_left, armed.tx_left);
    assert!(list.has_pending_or_target(), "the exchange stays armed");
    assert!(toast(&app).is_none(), "nothing to report without a frame to forget");

    // The armed sentence still goes out on its own slot.
    let target = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS + 600;
    sat_tick_utc(&mut app, &s, &live_miss, &mut now, target);
    let c = drain_cmds(&mut app);
    assert!(
        c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)),
        "the armed reply still goes out on its slot: {c:?}"
    );
    let q = list.state_qso().expect("still the same exchange");
    assert_eq!(q.call.as_bytes(), b"K1ABC");
    assert_eq!(q.reply, Reply::Grid);
}

// #81
// #84
#[test]
fn sat_log_and_compose_over_the_item_close_it() {
    let dest = Dest::Compose;
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let _ = drain_cmds(&mut app);
    let list = s.data().ftx().unwrap();
    assert!(list.in_flight(), "the CQ frame is on air");

    app.open(dest);
    assert!(
        app.back.iter().flatten().any(|x| matches!(x, Screen::Ftx(f) if ftx::is_sat(f))),
        "{dest:?} is over the satellite item"
    );
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatRx(0)), "{dest:?} stops the downlink: {c:?}");
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz: 0, .. })), "{dest:?} cancels the frame: {c:?}");
    assert!(!list.in_flight() && !list.has_pending_or_target(), "{dest:?} stops the exchange");
    assert_eq!(list.sat_owner(), ftx::SAT_OWNER_NONE, "{dest:?} releases the owner");
    assert!(app.ftx_dsp_cfg(&live, &s).is_none(), "{dest:?} releases the decoder");
}

// #87
#[test]
fn sat_retune_no_symbol_loss() {
    let settle = crate::ftx_sat::RETUNE_SETTLE_MS;
    let n = settle.div_ceil(48);
    std::println!("retune settle {settle} ms, allowed lost symbols N = {n}");
    let boundary = ftx_ft4::FT4_SLOT_MS * 4;
    let frame_start = boundary + u64::from(ftx_ft4::FT4_NOM_START_MS);
    let nominal = boundary - crate::ftx_sat::RETUNE_LEAD_MS;
    assert_eq!(crate::ftx_sat::RETUNE_LEAD_MS, u64::from(ftx_ft4::FT4_NOM_START_MS) + settle);
    let lost = |actual: u64| {
        let margin = frame_start.saturating_sub(actual);
        settle.saturating_sub(margin).div_ceil(48)
    };
    for delay in [0u64, 100, 500, 1_000] {
        let actual = nominal + delay;
        let dt_ms = -(delay as i64);
        if dt_ms >= 0 {
            assert_eq!(lost(actual), 0, "DT >= 0");
        } else {
            assert!(lost(actual) <= n, "DT {dt_ms} ms lost {} > {n}", lost(actual));
        }
    }
    assert_eq!(lost(nominal), 0, "the scheduled retune loses no symbol");
}

// #91
#[test]
fn sat_satrx_frequency_stays_in_the_transponder_band() {
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("the sample's transponder pair");
    assert_eq!((tp.up, tp.down), (14_596_500, 43_564_000), "both sides from the same entry");
    assert_eq!(tp.up + tp.down, crate::ftx_sat::RS44_PROFILE.sum_10, "the identifying sum");
    let profile = &crate::ftx_sat::RS44_PROFILE;
    let d = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let (lo, hi) = profile.down_band;
    let mut min = u32::MAX;
    let mut max = 0u32;
    let mut t = u64::from(crate::sat::SIM_T0) * 1000;
    let slots = 24u64 * 3600 * 1000 / ftx_ft4::FT4_SLOT_MS;
    for _ in 0..slots {
        let p = ftx_ft4::slot_phase(t);
        for sub in [0u8, 57] {
            let dial = crate::ftx_sat::dial_down(profile, tp, sub).expect("dial");
            if let Some(lo_info) = d.downlink_lo(p.frame_start_ms, dial) {
                min = min.min(lo_info.sat_rx);
                max = max.max(lo_info.sat_rx);
            }
        }
        t += ftx_ft4::FT4_SLOT_MS;
    }
    std::println!(
        "SatRx downlink {:.4}-{:.4} MHz, band {:.3}-{:.3} MHz",
        min as f64 / 100_000.0,
        max as f64 / 100_000.0,
        lo as f64 / 100_000.0,
        hi as f64 / 100_000.0
    );
    assert!(min >= lo, "lowest {} below {}", min, lo);
    assert!(max <= hi, "highest {} above {}", max, hi);
}

// #95
#[derive(Default)]
struct Counts {
    sats: std::cell::Cell<u32>,
    sat: std::cell::Cell<u32>,
    tick: std::cell::Cell<u32>,
    work: std::cell::Cell<u32>,
    look: std::cell::Cell<u32>,
    passes: std::cell::Cell<u32>,
    alarm: std::cell::Cell<u32>,
}

struct Spy {
    sats: [Sat; 5],
    c: std::rc::Rc<Counts>,
}

impl SatData for Spy {
    fn version(&self) -> u32 {
        0
    }
    fn state(&self) -> State {
        State::Ready
    }
    fn sats(&self) -> u8 {
        self.c.sats.set(self.c.sats.get() + 1);
        self.sats.len() as u8
    }
    fn sat(&self, i: u8) -> Option<Sat> {
        self.c.sat.set(self.c.sat.get() + 1);
        self.sats.get(i as usize).copied()
    }
    fn passes(&self) -> u8 {
        self.c.passes.set(self.c.passes.get() + 1);
        panic!("the satellite item asked SatData for passes")
    }
    fn pass(&self, _i: u8) -> Option<Pass> {
        None
    }
    fn look(&self, _sat: u8, _t: u32) -> Option<Look> {
        self.c.look.set(self.c.look.get() + 1);
        panic!("the satellite item asked SatData for a look")
    }
    fn tick(&mut self, _now: Option<u32>, _obs: Option<Observer>, _open: bool, _budget: u32) {
        self.c.tick.set(self.c.tick.get() + 1);
        panic!("the satellite item ticked SatData")
    }
    fn work(&mut self, _budget: u32) {
        self.c.work.set(self.c.work.get() + 1);
        panic!("the satellite item worked SatData")
    }
    fn alarm(&self) -> Option<Pass> {
        self.c.alarm.set(self.c.alarm.get() + 1);
        panic!("the satellite item asked SatData for the alarm")
    }
    fn set_alarm(&mut self, _p: Option<Pass>) {}
    fn prefs(&self, _sat: u8) -> Prefs {
        Prefs::default()
    }
    fn set_prefs(&mut self, _sat: u8, _p: Prefs) {}
}

#[test]
fn sat_no_satdata_in_the_item_path() {
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let c = std::rc::Rc::new(Counts::default());
    app.sat_attach(std::boxed::Box::leak(std::boxed::Box::new(Spy { sats: crate::sat::sample(), c: c.clone() })));
    app.sat_clock(Some(crate::sat::SIM_T0), true, Some(SAT_HERE));
    app.open(Dest::Ftx);
    put_sat(&mut app);
    let f = app_scr(&app);

    assert_eq!(ftx::sat_gate(&app, &f), None);
    assert_eq!(ftx::sat_dial(&app, &f), Some(43_561_200));
    let live = LiveAll::default();
    let s = Sample::new();
    assert_eq!(app.ftx_dsp_cfg(&live, &s).expect("decoder claimed").band, 0x80);
    let sat = crate::ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 found through the source");
    let d = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("planner");
    let slot = crate::ftx::rx_slot(&app);
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair"), f.sub)
        .expect("dial");
    let lo = d
        .downlink_lo(slot * ftx_ft4::FT4_SLOT_MS + u64::from(ftx_ft4::FT4_NOM_START_MS), dial)
        .expect("a plan");
    assert_ne!(lo.sat_rx, 0);

    assert!(c.sats.get() > 0, "sats() was read");
    assert!(c.sat.get() > 0, "sat(i) was read");
    assert_eq!(c.tick.get(), 0, "tick");
    assert_eq!(c.work.get(), 0, "work");
    assert_eq!(c.look.get(), 0, "look");
    assert_eq!(c.passes.get(), 0, "passes");
    assert_eq!(c.alarm.get(), 0, "alarm");
}

// #96
#[test]
fn sat_look_not_in_draw_path() {
    let sat = sat_record();
    let d = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("planner");
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial");
    let frame = (u64::from(crate::sat::SIM_T0) * 1000 / ftx_ft4::FT4_SLOT_MS + 10) * ftx_ft4::FT4_SLOT_MS + 500;
    let _ = d.downlink_lo(frame, dial).expect("a plan");
    let (tr, sgp4, obs, look, dop) = (
        core::mem::size_of::<Tracker>(),
        core::mem::size_of::<ferrite_core::sat::sgp4::Sgp4>(),
        core::mem::size_of::<Observer>(),
        core::mem::size_of::<Look>(),
        core::mem::size_of::<crate::ftx_sat::SatDoppler>(),
    );
    std::println!("Tracker {tr} [176] Sgp4 {sgp4} [136] Observer {obs} [36] Look {look} [16] SatDoppler {dop}");
    assert!(tr <= 200, "Tracker: {tr}");
    assert_eq!(look, 16);
    assert!(dop <= tr + 8, "one Tracker and at most two Freq10: {dop} vs {tr}");
    let live = core::mem::size_of::<FtxLive>();
    std::println!("FtxLive {live} B");
    assert!(live <= 1856, "the list stays within the stage-5 ceiling: {live}");
}

// #97
#[test]
fn sat_item_pauses_auto_tx() {
    use crate::aprs::APRS_SLOT;

    // The same data key-up goes out on home, so the refusal below is the satellite item's pause.
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    app.set_region(Some(ferrite_core::txplan::Region::Us), false);
    app.set_callsign(b"BG7NZL");
    app.radio.tx_built = true;
    let _ = drain_cmds(&mut app);
    assert!(crate::screens::transmit::data_key(&mut app, 0, 0, b"KISS"), "a KISS frame on home goes out");
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::TransmitData { slot: 0, on: true, .. })), "{c:?}");
    crate::screens::transmit::data_unkey(&mut app, 0);

    // Home -> the satellite item: the back stack holds home, so sat_open() alone cannot pause this one.
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = sat_live(0, 0, SatTxMiss::None);
    let mut now = 1_000u32;
    app.set_region(Some(ferrite_core::txplan::Region::Us), false);
    app.set_callsign(b"BG7NZL");
    app.radio.tx_built = true;
    app.set_aprs_select(2); // APRS mode, so C is the APRS slot
    now += 50;
    app.tick(now, &live, &s);
    let _ = drain_cmds(&mut app);
    assert!(crate::screens::transmit::data_key(&mut app, APRS_SLOT, 0, b"KISS"), "KISS on the APRS slot goes on home");
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::TransmitData { slot: APRS_SLOT, on: true, .. })), "{c:?}");
    crate::screens::transmit::data_unkey(&mut app, APRS_SLOT);

    attach_sat_sample(&mut app);
    app.open(Dest::Ftx);
    put_sat(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let _ = drain_cmds(&mut app);
    assert!(matches!(app.screen(), Screen::Ftx(_)) && ftx::is_sat(&app_scr(&app)));
    assert!(!app.sat_open(), "home -> satellite item leaves no satellite screen under it");
    assert_eq!(app.auto_tx_pause(), Some("RS-44"));
    assert!(app.auto_tx_paused());
    assert!(!crate::screens::transmit::data_key(&mut app, 0, 0, b"KISS"), "data_key refuses on the satellite item");
    assert!(!crate::screens::transmit::data_key(&mut app, APRS_SLOT, 0, b"KISS"), "the APRS slot is refused too");
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::TransmitData { on: true, .. })), "no data key-up: {c:?}");

    // BACK to home ends the pause.
    app.back();
    assert_eq!(app.screen(), Screen::Home);
    assert!(!app.auto_tx_paused(), "leaving the satellite item resumes automatic transmissions");

    // Satellites -> satellite item: sat_open() already paused it.
    let mut app = crate::App::new(crate::tests::set());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = sat_live(0, 0, SatTxMiss::None);
    let mut now = 1_000u32;
    app.set_region(Some(ferrite_core::txplan::Region::Us), false);
    app.set_callsign(b"BG7NZL");
    app.radio.tx_built = true;
    app.open(Dest::Satellites);
    now += 50;
    app.tick(now, &live, &s);
    attach_sat_sample(&mut app);
    app.open(Dest::Ftx);
    put_sat(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let _ = drain_cmds(&mut app);
    assert!(matches!(app.screen(), Screen::Ftx(_)) && ftx::is_sat(&app_scr(&app)));
    assert!(app.sat_open(), "the satellite screen is under the item");
    assert!(app.auto_tx_paused());
    assert!(!crate::screens::transmit::data_key(&mut app, 0, 0, b"KISS"), "data_key refuses here too");
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::TransmitData { on: true, .. })), "no data key-up: {c:?}");
}

// #98
#[test]
fn sat_item_ptt_wins_over_aprs_slot_c() {
    use crate::aprs::APRS_SLOT;
    let (mut app, s, live, mut now) = sat_tx_app_slot_c(2);
    assert!(app.aprs_slot(APRS_SLOT));
    let _ = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);

    app.key_down(Key::Ptt(PTT_A), now, &s);
    assert!(matches!(app.screen(), Screen::Ftx(_)) && ftx::is_sat(&app_scr(&app)), "PTT stays on the item, not Compose");
    let c = drain_cmds(&mut app);
    assert_ne!(s.data().ftx().unwrap().cq_state().0, CqState::Off, "the item PTT armed CQ");
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "{c:?}");
    assert!(matches!(app.screen(), Screen::Ftx(_)) && ftx::is_sat(&app_scr(&app)));
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(matches!(app.screen(), Screen::Ftx(_)) && ftx::is_sat(&app_scr(&app)));
    assert_eq!(app.active(), APRS_SLOT);
}

// #100
#[test]
fn sat_item_pauses_but_compose_resumes_auto_tx() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(app.auto_tx_pause(), Some("RS-44"));

    app.open(Dest::Compose);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert!(matches!(app.screen(), Screen::Compose(_)));
    assert_eq!(app.auto_tx_pause(), None, "Compose over the item resumes automatic transmissions");
    assert!(!app.auto_tx_paused());

    app.back();
    assert!(matches!(app.screen(), Screen::Ftx(_)) && ftx::is_sat(&app_scr(&app)));
}

// #101
#[test]
fn sat_satellites_takeover_pauses_as_satellites() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(app.auto_tx_pause(), Some("RS-44"));

    app.open(Dest::Satellites);
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert!(matches!(app.screen(), Screen::Sat(_)));
    assert!(app.sat_open());
    assert!(app.auto_tx_paused(), "Satellites still pauses automatic transmissions");
    assert_eq!(app.auto_tx_pause(), Some("satellites"), "the reason is satellites, not the item under it");
    assert!(
        app.back.iter().flatten().any(|x| matches!(x, Screen::Ftx(f) if ftx::is_sat(f))),
        "the satellite item is still in the back stack"
    );
}

// #103
// #104
#[test]
fn sat_fixed_position_does_not_require_gps() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    app.settings_mut().fixed_on = true;
    tick_app(&mut app, &mut now, &live, &s, 50);
    crate::gpsdata::auto_step(&mut app, &s, false, 60_000);
    let n = crate::gpsdata::needs(&app, false);
    assert!(!n.sat, "the fixed position stands in");
    assert!(!app.gps_auto().clock_pending(), "the clock's one fix is taken");
    assert!(!app.gps_cfg().on, "Auto does not power the GPS");

    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    crate::gpsdata::auto_step(&mut app, &s, false, 60_000);
    assert!(crate::gpsdata::needs(&app, false).sat, "the item asks without a fixed position");
    app.go_home();
    assert!(!crate::gpsdata::needs(&app, false).sat, "leaving the item ends the need");
    crate::gpsdata::auto_step(&mut app, &s, false, 120_000);
    assert!(!app.gps_cfg().on, "the minute's hold, then off");
}

// ---- Stage-5 T5-02b: the FTX screen's own list, cursor, bar, readback and size tests migrated from
// tests/rs44.rs ----

/// Every readback line of the screen.
fn readback_lines(app: &crate::App, s: &Sample, live: &LiveAll) -> Vec<std::string::String> {
    use crate::term::cmd::Line;
    let mut out = Vec::new();
    let mut l = Line::new();
    let mut i = 0;
    while uistate::line(app, s, &Device::default(), live, i, &mut l) {
        out.push(std::string::String::from_utf8_lossy(l.as_bytes()).into_owned());
        i += 1;
        assert!(i < 300, "the readback never ends");
    }
    out
}

/// Feed one decoded line at a chosen capture slot through the App's FTX path.
fn feed_ftx(app: &mut crate::App, s: &Sample, text: &str, slot: u32, hz: u16) {
        let p = ftx::pack_ftx(text).expect("encode");
    app.ftx_heard(s, &p, hz * 10, -5, 6, 0, slot);
}

/// Push `n` distinct heard rows straight into the FTX list (no auto-title, no follow).
fn push_raw_heard_rows(s: &Sample, n: usize) {
    let list = s.data().ftx().unwrap();
    for i in 0..n {
        let text = std::format!("CQ K1AA{} FN42", (b'A' + i as u8) as char);
        let p = ftx::pack_ftx(&text).expect("encode");
        list.push(&p, 14_000, -5, 6, 0);
    }
}

/// Pick the text of the heard row at `i`.
fn heard_text_at(list: &FtxLive, i: u16) -> Vec<u8> {
    match list.at(i) {
        Some(ftx::Item::Heard(h)) => h.text().to_vec(),
        other => panic!("row {i} is not heard: {other:?}"),
    }
}

/// Put the FTX cursor at `(sel, top)`.
fn set_ftx_cursor(app: &mut crate::App, sel: u16, top: u16) {
    match app.screen {
        Screen::Ftx(f) => app.screen = Screen::Ftx(Ftx { cur: Cursor { sel, top }, ..f }),
        ref other => panic!("not FTX: {other:?}"),
    }
}

/// A fresh ground FTX screen with a UTC clock and an empty list.
fn ground_ftx_clocked(utc: u32) -> (crate::App, Sample, LiveAll, u32) {
    let (mut app, s, live, mut now) = ftx_app();
    app.sat_clock(Some(utc), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    s.data().ftx().unwrap().clear();
    (app, s, live, now)
}

/// How many pixels in row `y` from the left edge are the progress bar's filled colour.
fn bar_fill_width(fb: &FrameBuffer, y: i32) -> usize {
    (0..240).take_while(|&x| fb.at(x, y) == GREEN || fb.at(x, y) == RED).count()
}

/// The pixels of screen rows `y0..y1` (row-major), for comparing a band before and after a repaint.
fn fb_band(fb: &FrameBuffer, y0: i32, y1: i32) -> Vec<u16> {
    let mut v = Vec::with_capacity(((y1 - y0) * 240) as usize);
    for y in y0..y1 {
        for x in 0..240 {
            v.push(fb.at(x, y));
        }
    }
    v
}

fn no_ftx_frame(c: &[RadioCmd]) -> bool {
    !c.iter().any(|x| {
        matches!(
            x,
            RadioCmd::SatFtxTx { .. }
                | RadioCmd::FtxTx { .. }
                | RadioCmd::FtxProto(_)
                | RadioCmd::FtxDoppler { .. }
                | RadioCmd::FtxTones { .. }
                | RadioCmd::TxPlan { .. }
                | RadioCmd::SatUp(_)
                | RadioCmd::SatTone { .. }
        )
    })
}

// #3 — drawing and reading back are reads.
#[test]
fn p1_draw_and_readback_are_side_effect_free() {
    let (mut app, s, live, mut now) = ground_ftx_clocked(1_800_000_010);
    if let Screen::Ftx(f) = app.screen {
        app.screen = Screen::Ftx(Ftx { band: 11, ..f }); // 10 m: transmit-capable ground band
    }
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    crate::ftx::retitle(&mut app, s.data());
    let slot = slot_now(&app, &s);
    feed_ftx(&mut app, &s, "CQ K1ABC FN42", slot, 1500);
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert!(s.data().ftx().unwrap().state_qso().is_some(), "the click armed an exchange");

    // Append rows directly that the engine does not consume (another station's report).
    let list = s.data().ftx().unwrap();
    for text in ["BG7NZL W1AW -14", "BG7NZL W1AW -12"] {
        let p = ftx::pack_ftx(text).expect("encode");
        list.push(&p, 15_000, -5, 6, 0);
    }

    let n = list.len();
    let ver = list.version();
    let qso = list.state_qso();
    let pending = list.has_pending_or_target();
    let in_flight = list.in_flight();
    let logged = s.data().ftx_qsos();

    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    let _ = readback_lines(&app, &s, &live);
    app.render(&mut fb, &live, &Device::default(), &s);
    let _ = readback_lines(&app, &s, &live);

    assert_eq!(list.len(), n, "a draw/readback adds no row");
    assert_eq!(list.version(), ver, "the list version does not move");
    assert_eq!(list.state_qso(), qso, "neither draw nor readback feeds the engine");
    assert_eq!(list.has_pending_or_target(), pending, "the engine state is unchanged");
    assert_eq!(list.in_flight(), in_flight, "no frame moved by a draw or readback");
    assert_eq!(s.data().ftx_qsos(), logged, "nothing is logged by a draw or readback");
}

// #4 — clicking arms the pending reply; the click itself sends no frame.
#[test]
fn a_click_shows_the_pending_sentence() {
    let (mut app, s, live, mut now) = sat_tx_app();
    // Late in the slot (past FT4's start window): the click arms, it cannot launch.
    let (slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    let row_slot = if slot.is_multiple_of(2) { slot + 1 } else { slot };
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        row_slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);

    let list = s.data().ftx().unwrap();
    let q = list.state_qso().expect("a QSO is armed");
    assert_eq!(q.call.as_bytes(), b"K1ABC");
    assert_eq!(q.reply, Reply::Grid);
    assert!(!q.odd, "clicked odd CQ, reply on the even slot");
    let text = q.reply.text(app.set.callsign.as_bytes(), ftx::effective_grid4(&app, s.data()), q.call.as_bytes());
    assert_eq!(text.as_bytes(), b"K1ABC BG7NZL OL63");

    let mut badge = ferrite_ui::text::Buf::<16>::new();
    assert!(list.arm_badge(&mut badge), "the status badge shows the armed target");
    assert_eq!(badge.as_bytes(), b">K1ABC");

    // Nothing has gone out yet: no frame in flight, no TX row, no uplink command.
    assert!(list.has_pending_or_target(), "the reply is queued");
    assert!(!list.in_flight(), "the click armed, it did not transmit");
    assert!(!app_scr(&app).tx, "the screen is not transmitting");
    assert_eq!(sat_tx_item_rows(list), 0, "no TX row for an armed, unsent reply");

    let v = readback_lines(&app, &s, &live);
    let line = v.iter().find(|l| l.starts_with("ftx ")).expect("the FTX line");
    assert!(line.contains(&std::format!("n={}", list.len())), "{line}");
    assert!(line.contains("radio=1"), "{line}");
    assert!(!v.iter().any(|l| l.contains("\"TX ")), "no TX row in the readback: {v:#?}");
    let hints = v.iter().find(|l| l.starts_with("hints ")).expect("a hint line");
    assert!(hints.contains("\"OK\" \"Reply/Set\""), "{hints}");

    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "clicking sent no frame: {c:?}");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatUp(_) | RadioCmd::SatTone { .. } | RadioCmd::Monitor { .. } | RadioCmd::Transmit { .. })), "{c:?}");
    assert!(sat_zif_before_every_satrx(&c), "every SatRx follows its zif mark: {c:?}");
}

// #14 — PTT toggles CQ and SIDE1 is not the monitor key on the satellite item.
#[test]
fn ptt_toggles_cq_and_side1_says_no_monitor() {
    let (mut app, s, live, mut now) = sat_tx_app();
    // Land late in an even FT4 slot (2 s in, past the start window).
    let cur = utc_ms(&app, &s);
    let next_slot = cur / 7_500 + 1;
    let even_slot = if next_slot.is_multiple_of(2) { next_slot } else { next_slot + 1 };
    let boundary = even_slot * 7_500;
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary + 2_000);
    let _ = drain_cmds(&mut app);

    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let list = s.data().ftx().unwrap();
    assert_eq!(list.cq_state().0, CqState::Even, "PTT armed CQ on the even slot");
    assert_eq!(toast(&app).as_deref(), Some("CQ EVEN"), "an even slot calls CQ on the even parity");
    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "no frame in the late window: {c:?}");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatUp(_) | RadioCmd::SatTone { .. })), "no voice-path command: {c:?}");

    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert_eq!(list.cq_state().0, CqState::Off, "a second PTT turns CQ off");
    assert_eq!(toast(&app).as_deref(), Some("CQ OFF"), "and says so");
    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "{c:?}");

    // SIDE1 is a dead key on the whole FTX screen: no Monitor command, no monitor latch, no toast.
    app.toast = None;
    let monitor = app.monitor;
    tap_app(&mut app, &mut now, &live, &s, Key::Side(1));
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::Monitor { .. })), "short SIDE1 sends no Monitor: {c:?}");
    assert_eq!(app.monitor, monitor, "short SIDE1 does not flip the monitor latch");
    assert_eq!(app.mon_held, 0, "short SIDE1 holds nothing");
    assert!(toast(&app).is_none(), "short SIDE1 says nothing: {:?}", toast(&app));

    app.toast = None;
    hold_app(&mut app, &mut now, &live, &s, Key::Side(1), 800);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::Monitor { .. })), "long SIDE1 sends no Monitor: {c:?}");
    assert_eq!(app.monitor, monitor, "long SIDE1 does not flip the monitor latch");
    assert_eq!(app.mon_held, 0, "long SIDE1 holds nothing");
    assert!(toast(&app).is_none(), "long SIDE1 says nothing: {:?}", toast(&app));

    // The same on a ground FTX item (20 m FT8), Short and Long alike.
    let (mut app, s, live, mut now) = ftx_app();
    app.toast = None;
    let monitor = app.monitor;
    tap_app(&mut app, &mut now, &live, &s, Key::Side(1));
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::Monitor { .. })), "ground short SIDE1 sends no Monitor: {c:?}");
    assert_eq!(app.monitor, monitor, "ground short SIDE1 does not flip the monitor latch");
    assert_eq!(app.mon_held, 0);
    assert!(toast(&app).is_none(), "ground short SIDE1 says nothing: {:?}", toast(&app));

    app.toast = None;
    hold_app(&mut app, &mut now, &live, &s, Key::Side(1), 800);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::Monitor { .. })), "ground long SIDE1 sends no Monitor: {c:?}");
    assert_eq!(app.monitor, monitor, "ground long SIDE1 does not flip the monitor latch");
    assert_eq!(app.mon_held, 0);
    assert!(toast(&app).is_none(), "ground long SIDE1 says nothing: {:?}", toast(&app));
}

// #15 — PTT says why it cannot arm and sends no frame command.
#[test]
fn ptt_says_why_it_cannot_arm() {
    // No RS-44 record at all (a clock and an observer, but the source has nothing).
    let (mut app, s, live, mut now) = ftx_app();
    app.sat_clock(Some(crate::sat::SIM_T0), true, Some(SAT_HERE));
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("no data"), "no record: names the missing record");
    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "{c:?}");
    assert!(!s.data().ftx().unwrap().has_pending_or_target());

    // A record with the old beacon pair: present, but no usable transponder entry.
    let (mut app, s, live, mut now) = ftx_app();
    sat_attach_sats(
        &mut app,
        sat_with(
            [
                sat_tp(14_593_500, 43_560_500, Kind::Beacon),
                Transponder::default(),
                Transponder::default(),
                Transponder::default(),
                Transponder::default(),
            ],
            1,
        ),
    );
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("no usable pair"), "the beacon pair is refused");
    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "{c:?}");
    assert!(!s.data().ftx().unwrap().has_pending_or_target());

    // No transmit build: the PTT check refuses before it looks at the record.
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("Receive-only build"), "and the build is named");
    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "{c:?}");
    assert!(!s.data().ftx().unwrap().has_pending_or_target());
}

// #37 — every place the user sees the name has the hyphen, and none says `RS44`.
#[test]
fn the_screen_never_shows_rs44_without_the_hyphen() {
    // The satellite item with no record still names RS-44 on its status line and readback.
    let (mut app, s, live, _now) = ftx_app();
    put_sat(&mut app);
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l.contains("RS-44")), "{v:#?}");
    assert!(v.iter().filter(|l| l.as_str() == "no data").count() >= 2, "status and the empty list both name the gate: {v:#?}");
    assert!(!v.iter().any(|l| l == "Listening..."), "{v:#?}");
    let rb = readback_lines(&app, &s, &live);
    assert!(rb.iter().any(|l| l.contains("band=\"RS-44\"")), "{rb:#?}");
    assert!(!v.iter().any(|l| l.contains("RS44")), "{v:#?}");
    assert!(!rb.iter().any(|l| l.contains("RS44")), "{rb:#?}");

    // With the record the status line shows the hyphenated name and default dial.
    let (mut app, s, live, _now) = sat_tx_app();
    set_sat_sub(&mut app, 2);
    let v = sat_screen_text(&mut app, &live, &s);
    assert!(v.iter().any(|l| l == "RS-44 435.612"), "{v:#?}");
    assert!(!v.iter().any(|l| l.contains("RS44")), "{v:#?}");
    let rb = readback_lines(&app, &s, &live);
    assert!(!rb.iter().any(|l| l.contains("RS44")), "{rb:#?}");
    assert_eq!(crate::ftx_sat::RS44_PROFILE.name, "RS-44");
}

// #92 — `look_ms` at the frame start.
#[test]
fn look_ms_at_frame_start() {
    let tr = sat_tracker();
    let (_, frame) = sat_busy_frame(&tr);
    let sec = (frame / 1000) as u32;
    let l0 = tr.look(sec).expect("look");
    let l1 = tr.look(sec + 1).expect("look");
    let lm = tr.look_ms(frame).expect("look_ms");

    assert_eq!(tr.look_ms(u64::from(sec) * 1000).expect("look_ms"), l0, "a whole second is still `look`");
    assert_ne!(lm, l0, "the frame starts between seconds");
    let between = |x: f32, a: f32, b: f32| x >= a.min(b) && x <= a.max(b);
    assert!(between(lm.range, l0.range, l1.range), "range {} between {} and {}", lm.range, l0.range, l1.range);
    assert!(between(lm.rate, l0.rate, l1.rate), "rate {} between {} and {}", lm.rate, l0.rate, l1.rate);

    let sat = sat_record();
    let dt_ms = frame as i64 - i64::from(sat.el.epoch_unix()) * 1000 - i64::from(sat.el.epoch_ms);
    let state = tr.g.propagate((dt_ms as f64 / 60_000.0) as f32).expect("propagate");
    let want = tr.obs.look(&state, sec);
    assert!((lm.range - want.range).abs() < 0.1, "range {} vs {}", lm.range, want.range);
    assert!((lm.rate - want.rate).abs() < 0.01, "rate {} vs {}", lm.rate, want.rate);
}

// #106 — the same payload in the next capture slot is a new row; a stronger copy updates its own row.
#[test]
fn pre_f02_seen_cannot_poison_the_next_capture() {
    let (mut app, s, _live, _now) = sat_tx_app();
    let list = s.data().ftx().unwrap();
    list.clear();
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        10,
        0,
        1_500,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let pairs = |l: &FtxLive| -> Vec<(u16, bool, i8)> {
        (0..l.len())
            .filter_map(|i| match l.at(i) {
                Some(ftx::Item::Heard(h)) if h.text() == b"CQ K1ABC FN42" => Some((h.slot_id, h.odd, h.snr)),
                _ => None,
            })
            .collect()
    };
    let first = pairs(list);
    assert_eq!(first.len(), 1);
    assert_eq!((first[0].0, first[0].1), (10, false));

    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        11,
        0,
        1_500,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    let two = pairs(list);
    assert_eq!(two.len(), 2, "slot 10's payload suppressed slot 11");
    assert_eq!((two[0].0, two[1].0), (10, 11));
    assert!(two[1].1, "parity follows the capture slot");

    // A stronger copy of slot 11 updates that row in place.
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        11,
        0,
        1_500,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        3,
    );
    let after = pairs(list);
    assert_eq!(after.len(), 2, "a stronger copy must not add a row");
    assert_eq!(after[1].2, 3, "the stronger copy did not update");
    assert_eq!(after[0].2, -8, "the old capture's row changed");
}

// #107 — the bar fills in 500 ms steps across the 240 px track.
#[test]
fn ftx_bar_fills_in_half_second_steps() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 0);
    let mut fb = FrameBuffer::new();
    for unit in 0..=14u8 {
        sat_tick_utc(&mut app, &s, &live, &mut now, boundary + u64::from(unit) * 500);
        app.render(&mut fb, &live, &Device::default(), &s);
        let want = usize::from(unit) * 16;
        for y in 44..48 {
            assert_eq!(bar_fill_width(&fb, y), want, "unit {unit} at elapsed {} ms, row {y}", u64::from(unit) * 500);
            assert_eq!(fb.at(0, y), if want == 0 { LINE } else { GREEN }, "the bar's left edge, unit {unit}, row {y}");
            if want < 240 {
                assert_eq!(fb.at(want as i32, y), LINE, "the track after the fill, unit {unit}, row {y}");
            }
        }
    }
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary + 7_500);
    app.render(&mut fb, &live, &Device::default(), &s);
    assert_eq!(bar_fill_width(&fb, 44), 0, "7500 ms is the next slot's boundary: unit 0 again");
}

// #108 — a frame on air paints the filled part red; off air it is green.
#[test]
fn ftx_bar_is_red_while_a_frame_is_on_air() {
    // No frame: four half-seconds is green.
    let (mut app, s, live, mut now) = sat_tx_app();
    at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    assert_eq!(bar_fill_width(&fb, 44), 64, "four half-seconds");
    for y in 44..48 {
        assert_eq!(fb.at(0, y), GREEN, "no frame: green, row {y}");
    }

    // Launch a real CQ frame 600 ms into a slot, then advance to 2 s: the 64 px fill is red.
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "{c:?}");
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight(), "the frame is on air");
    sat_tick_utc(&mut app, &s, &live, &mut now, boundary + 2_000);
    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    for y in 44..48 {
        assert_eq!(fb.at(0, y), RED, "on air: red, row {y}");
    }
    assert_eq!(fb.at(63, 44), RED, "the fill is red to its edge");
    assert_eq!(fb.at(64, 44), LINE, "only the fill is red");

    // Back off air (short Exit cancels the frame): green again at the same unit.
    tap_app(&mut app, &mut now, &live, &s, Key::Exit);
    assert!(!app_scr(&app).tx && !s.data().ftx().unwrap().in_flight(), "the frame was cancelled");
    app.render(&mut fb, &live, &Device::default(), &s);
    assert_eq!(fb.at(0, 44), GREEN, "back off air: green again");
    assert_eq!(bar_fill_width(&fb, 44), 64, "still four half-seconds");
}

// #109 — without a UTC clock there is no progress: the whole band is the empty track.
#[test]
fn ftx_bar_is_empty_without_a_clock() {
    let (mut app, s, live, mut now) = sat_tx_app();
    app.sat_clock(None, false, Some(SAT_HERE));
    assert!(app.utc_ms_now().is_none(), "the clock was cleared");
    tick_app(&mut app, &mut now, &live, &s, 50);
    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    for y in 44..48 {
        for x in 0..240 {
            assert_eq!(fb.at(x, y), LINE, "no clock: an empty track at ({x}, {y})");
        }
    }
}

// #110 — a bar-only repaint leaves every pixel of the waterfall band `48..80` alone.
#[test]
fn ftx_bar_repaint_leaves_the_waterfall_band_untouched() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 0);
    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    let waterfall_before = fb_band(&fb, 48, 80);
    let bar_before = fb_band(&fb, 44, 48);

    sat_tick_utc(&mut app, &s, &live, &mut now, boundary + 1_500);
    app.render(&mut fb, &live, &Device::default(), &s);
    let waterfall_after = fb_band(&fb, 48, 80);
    let bar_after = fb_band(&fb, 44, 48);

    assert_eq!(bar_fill_width(&fb, 44), 48, "the bar moved to unit 3");
    assert_eq!(waterfall_before, waterfall_after, "the waterfall band 48..80 was repainted");
    assert_ne!(bar_before, bar_after, "the bar band 44..48 did not change");
}

// #111 — a text readback does not move the bar's "already on the panel" state ahead of the panel.
#[test]
fn ftx_bar_survives_a_text_readback() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 1_000);
    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    assert_eq!(bar_fill_width(&fb, 44), 32, "the bar starts at unit 2");

    sat_tick_utc(&mut app, &s, &live, &mut now, boundary + 1_500);
    let mut texts = Drawn(Vec::new());
    app.render_texts(&mut texts, &live, &Device::default(), &s);
    app.render(&mut fb, &live, &Device::default(), &s);

    assert_eq!(bar_fill_width(&fb, 44), 48, "the panel caught up to unit 3 after the readback");
    assert_eq!(fb.at(47, 44), GREEN, "the new unit's last column is filled");
    assert_eq!(fb.at(48, 44), LINE, "the track starts right after it");
}

// #117 — no title without a clock, an observer or a usable pair.
#[test]
fn ftx_no_title_without_clock_or_observer_or_pair() {
    // No UTC time.
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    app.sat_clock(None, false, Some(SAT_HERE));
    put_sat(&mut app);
    s.data().ftx().unwrap().clear();
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(s.data().ftx().unwrap().len(), 0, "no clock, no title");

    // A clock but no observer.
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    app.sat_clock(Some(crate::sat::SIM_T0), true, None);
    put_sat(&mut app);
    s.data().ftx().unwrap().clear();
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(s.data().ftx().unwrap().len(), 0, "no observer, no title");

    // A clock and an observer, but the old beacon pair is not usable.
    let (mut app, s, live, mut now) = ftx_app();
    sat_attach_sats(
        &mut app,
        sat_with(
            [
                sat_tp(14_593_500, 43_560_500, Kind::Beacon),
                Transponder::default(),
                Transponder::default(),
                Transponder::default(),
                Transponder::default(),
            ],
            1,
        ),
    );
    put_sat(&mut app);
    s.data().ftx().unwrap().clear();
    tick_app(&mut app, &mut now, &live, &s, 50);
    assert_eq!(s.data().ftx().unwrap().len(), 0, "no usable pair, no title");
}

// #118 — a title-only list is not the empty "Listening..." state.
#[test]
fn ftx_no_listening_with_a_title_only() {
    let (mut app, s, live, _now) = sat_tx_app();
    let list = s.data().ftx().unwrap();
    assert_eq!(list.len(), 1, "opening retunes a slot and titles it");
    let title = match list.at(0) {
        Some(ftx::Item::Title(buf, n)) => std::string::String::from_utf8_lossy(&buf[..n as usize]).into_owned(),
        other => panic!("the first row is a title, got {other:?}"),
    };
    assert!(title.ends_with(" RX"), "{title}");

    let texts = sat_screen_text(&mut app, &live, &s);
    assert!(texts.iter().any(|l| l == &title), "the title is drawn: {texts:#?}");
    assert!(!texts.iter().any(|l| l == "Listening..."), "a tuned slot is not an empty list: {texts:#?}");

    let v = readback_lines(&app, &s, &live);
    let line = v.iter().find(|l| l.starts_with("ftx ")).expect("the FTX line");
    assert!(line.contains("n=1"), "{line}");
    assert!(!v.iter().any(|l| l == "Listening..."), "no Listening... row: {v:#?}");
}

// #120 — OK on a title or TX row does nothing.
/// Stream delivers a slot's decodes a few seconds before the boundary title exists. The rows
/// append under the previous title at first, then the boundary title is inserted ahead of them.
#[test]
fn early_rows_move_under_their_title_at_the_boundary() {
    let (mut app, s, live, mut now) = ground_ftx_clocked(1_700_000_000);
    let list = s.data().ftx().unwrap();
    crate::ftx::retitle(&mut app, s.data());
    let slot = slot_now(&app, &s);
    let payload = ftx::pack_ftx("CQ K1ABC FN42").expect("encode");
    app.ftx_heard(&s, &payload, 15_000, -5, 6, 0, slot + 1);
    assert_eq!(list.len(), 2, "old title then the early row");
    assert!(matches!(list.at(0), Some(ftx::Item::Title(..))));
    assert!(matches!(list.at(1), Some(ftx::Item::Heard(h)) if h.slot_id == (slot + 1) as u16));

    app.sat_clock(Some(1_700_000_015), false, None);
    now += 50;
    app.tick(now, &live, &s);
    assert_eq!(list.len(), 3, "the new title is inserted above its early row");
    assert!(matches!(list.at(0), Some(ftx::Item::Title(..))));
    assert!(matches!(list.at(1), Some(ftx::Item::Title(..))));
    assert!(matches!(list.at(2), Some(ftx::Item::Heard(h)) if h.slot_id == (slot + 1) as u16));
}

#[test]
fn ok_on_a_title_or_tx_row_does_nothing() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let list = s.data().ftx().unwrap();
    list.clear();
    crate::ftx::retitle(&mut app, s.data());
    let slot = ferrite_core::ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_500,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    set_ftx_cursor(&mut app, 0, 0);
    assert!(matches!(list.at(0), Some(ftx::Item::Title(_, _))), "the title is highlighted");
    app.toast = None;
    let sub = app_scr(&app).sub;
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert!(list.state_qso().is_none(), "OK on a title arms nothing");
    assert!(!list.has_pending_or_target(), "and leaves nothing armed");
    assert_eq!(app_scr(&app).sub, sub, "and does not move the receiver");
    assert!(toast(&app).is_none(), "and says nothing");
    assert!(no_ftx_frame(&drain_cmds(&mut app)));

    // A TX row is display-only too.
    list.clear();
    crate::ftx::record_tx(&mut app, s.data(), 1_500, slot as u16, b"K1ABC BG7NZL OL63");
    set_ftx_cursor(&mut app, 1, 0);
    assert!(matches!(list.at(1), Some(ftx::Item::Tx { .. })), "the TX row is highlighted");
    app.toast = None;
    let sub = app_scr(&app).sub;
    let _ = drain_cmds(&mut app);
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    assert!(list.state_qso().is_none(), "OK on a TX row arms nothing");
    assert!(!list.has_pending_or_target(), "and leaves nothing armed");
    assert_eq!(app_scr(&app).sub, sub, "and does not move the receiver");
    assert!(toast(&app).is_none(), "and says nothing");
    assert!(no_ftx_frame(&drain_cmds(&mut app)));
}

// #121 — a title and a TX row appended after an exchange started never feed the engine.
#[test]
fn title_and_tx_rows_never_feed_the_engine() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    let list = s.data().ftx().unwrap();
    list.clear();
    crate::ftx::retitle(&mut app, s.data());
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_200,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    let qso = list.state_qso().expect("the decode armed");
    assert_eq!(qso.reply, Reply::Grid);
    let pending = list.has_pending_or_target();

    // A title appended after the exchange started is still only a display row.
    let before = list.len();
    crate::ftx::retitle(&mut app, s.data());
    assert_eq!(list.len(), before + 1, "the title appended");
    assert_eq!(list.state_qso(), Some(qso), "the title left the exchange alone");
    assert_eq!(list.has_pending_or_target(), pending);

    // A TX row (and the title above it) appended after the exchange started is just as inert.
    let before = list.len();
    crate::ftx::record_tx(&mut app, s.data(), 1_500, slot as u16, b"K1ABC BG7NZL OL63");
    assert_eq!(list.len(), before + 1, "the TX row appended");
    assert_eq!(list.state_qso(), Some(qso), "the TX row left the exchange alone");
    assert_eq!(list.has_pending_or_target(), pending);
    assert_eq!(sat_tx_item_rows(list), 1, "the TX row is only a display row");
}

// #122 — the shared 16-row budget rolls titles, decodes and TX rows alike.
#[test]
fn full_list_rolls_all_row_kinds() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    let list = s.data().ftx().unwrap();
    assert_eq!(crate::ftx::KEEP, 16, "the list budget");

    // A title then 15 decodes fills the budget; one more decode rolls the title out.
    crate::ftx::retitle(&mut app, s.data());
    for slot in 2..=16u32 {
        feed_ftx(&mut app, &s, "CQ K1ABC FN42", slot, 1500);
    }
    assert_eq!(list.len(), 16, "a title and 15 decodes fill the shared budget");
    assert!(matches!(list.at(0), Some(ftx::Item::Title(_, _))));
    feed_ftx(&mut app, &s, "CQ VE3XYZ FN25", 17, 1500);
    assert_eq!(list.len(), 16);
    match list.at(0) {
        Some(ftx::Item::Heard(h)) => assert_eq!(h.slot_id, 2, "the oldest decode is now first"),
        other => panic!("row 0 is a decode, got {other:?}"),
    }
    match list.at(15) {
        Some(ftx::Item::Heard(h)) => assert_eq!(h.slot_id, 17),
        other => panic!("row 15 is the new decode, got {other:?}"),
    }

    // A title appended to the full list rolls the oldest decode out and stays at the tail.
    crate::ftx::retitle(&mut app, s.data());
    assert_eq!(list.len(), 16);
    match list.at(0) {
        Some(ftx::Item::Heard(h)) => assert_eq!(h.slot_id, 3, "the next-oldest decode rolled out"),
        other => panic!("row 0 is a decode, got {other:?}"),
    }
    assert!(matches!(list.at(15), Some(ftx::Item::Title(_, _))), "the title is the tail");

    // A TX row shares the same budget: its TX title and the TX row take two slots, rolling the oldest rows out.
    list.clear();
    crate::ftx::retitle(&mut app, s.data());
    for slot in 1..=7u32 {
        feed_ftx(&mut app, &s, "CQ K1ABC FN42", slot, 1500);
    }
    crate::ftx::retitle(&mut app, s.data());
    for slot in 8..=15u32 {
        feed_ftx(&mut app, &s, "CQ K1ABC FN42", slot, 1500);
    }
    assert_eq!(list.len(), 16, "15 decodes and a title fill the shared budget");
    crate::ftx::record_tx(&mut app, s.data(), 1_500, 30, b"K1ABC BG7NZL OL63");
    assert_eq!(list.len(), 16, "the TX row keeps the 16-row budget");
    assert_eq!(sat_tx_item_rows(list), 1, "the TX row is only a display row");
    assert!(matches!(list.at(15), Some(ftx::Item::Tx { hz: 1_500, .. })), "the TX row is the tail");
    assert!(matches!(list.at(14), Some(ftx::Item::Title(buf, n)) if buf[..n as usize].ends_with(b" TX")), "the TX title sits above it");
}

// #123 — the readback lists title, TX and RX rows.
#[test]
fn readback_lists_title_tx_and_rx_rows() {
    let (mut app, s, live, _now) = sat_tx_app();
    let list = s.data().ftx().unwrap();
    list.clear();
    crate::ftx::retitle(&mut app, s.data());
    sat_feed_text(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        10,
        0,
        1_500,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    sat_feed_text(
        &mut app,
        &s,
        "CQ VE3XYZ FN25",
        11,
        0,
        1_500,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
    );
    crate::ftx::record_tx(&mut app, s.data(), 1_234, 12, b"K1ABC BG7NZL OL63");
    assert_eq!(list.len(), 5, "two titles, two decodes and one TX row");
    set_ftx_cursor(&mut app, 0, 0);

    let rx_title = match list.at(0) {
        Some(ftx::Item::Title(buf, n)) => std::string::String::from_utf8_lossy(&buf[..n as usize]).into_owned(),
        other => panic!("row 0 is the RX title, got {other:?}"),
    };
    let tx_title = match list.at(3) {
        Some(ftx::Item::Title(buf, n)) => std::string::String::from_utf8_lossy(&buf[..n as usize]).into_owned(),
        other => panic!("row 3 is the TX title, got {other:?}"),
    };
    assert!(rx_title.ends_with(" RX"), "{rx_title}");
    assert!(tx_title.ends_with(" TX"), "{tx_title}");

    let v = readback_lines(&app, &s, &live);
    let line = v.iter().find(|l| l.starts_with("ftx ")).expect("the FTX line");
    assert!(line.contains("n=5"), "n is the display rows, TX rows included: {line}");
    assert!(line.contains("sel=0"), "{line}");
    assert!(v.iter().any(|l| *l == std::format!("row 0 \"\" \"{rx_title}\" sel grey")), "the RX title row: {v:#?}");
    assert!(v.iter().any(|l| l.contains("CQ K1ABC FN42") && !l.contains("grey")), "the first decode: {v:#?}");
    assert!(v.iter().any(|l| l.contains("CQ VE3XYZ FN25") && !l.contains("grey")), "the second decode: {v:#?}");
    assert!(v.iter().any(|l| *l == std::format!("row 0 \"\" \"{tx_title}\" grey")), "the TX title row: {v:#?}");
    assert!(v.iter().any(|l| *l == "row 0 \"TX 1234\" \"K1ABC BG7NZL OL63\""), "the TX row: {v:#?}");
    assert!(!v.iter().any(|l| l == "Listening..."), "{v:#?}");
}

// #124 — the TX row matches the sent sentence and uses the downlink audio.
#[test]
fn tx_row_matches_the_sent_sentence_and_uses_downlink_audio() {
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set.ftx_tx_hz = 1_700; // distinct from the peer's 1 234: a reply must record the peer's hz
    let (slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    sat_feed_text_snr(
        &mut app,
        &s,
        "CQ K1ABC FN42",
        slot,
        0,
        1_234,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        crate::ftx_sat::SLOPE_UNKNOWN_Q8,
        -5,
    );
    select_row(&mut app, &s, b"CQ K1ABC FN42");
    tap_app(&mut app, &mut now, &live, &s, Key::Menu);
    let list = s.data().ftx().unwrap();
    let q = list.state_qso().expect("the click started the exchange");
    assert_eq!(q.reply, Reply::Grid);
    let expected = q.reply.text(app.set.callsign.as_bytes(), ftx::effective_grid4(&app, s.data()), q.call.as_bytes());

    let reply_boundary = (u64::from(slot) + 1) * ftx_ft4::FT4_SLOT_MS;
    sat_tick_utc(&mut app, &s, &live, &mut now, reply_boundary + 600);
    let c = drain_cmds(&mut app);
    let (_tones, _dop, _tx, audio) = sat_frame_in(&c);
    assert_ne!(audio, 1_234, "the mirrored uplink audio is not the downlink position");

    let last = list.len() - 1;
    let Some(ftx::Item::Tx { hz, text, len }) = list.at(last) else { panic!("the sent frame ends the list") };
    assert_eq!(hz, 1_234, "the downlink audio of the replied-to row, not the mirrored audio {audio}");
    assert_eq!(&text[..len as usize], expected.as_bytes(), "the sentence really encoded and sent");
    assert_eq!(std::string::String::from_utf8_lossy(&text[..len as usize]), "K1ABC BG7NZL OL63");
    assert!(
        matches!(list.at(last - 1), Some(ftx::Item::Title(buf, n)) if buf[..n as usize].ends_with(b" TX")),
        "the sent frame marks its title TX"
    );
}

// #126 — a refused frame adds no TX row.
#[test]
fn refused_frame_adds_no_tx_row() {
    // A frame txplan refuses: the pair is valid for RS-44, but a 147.5 MHz uplink is outside Europe's 2 m band.
    let (mut app, s, live, mut now) = sat_tx_app();
    sat_attach_sats(
        &mut app,
        sat_with(
            [
                sat_tp(14_750_000, 43_410_500, Kind::Voice),
                Transponder::default(),
                Transponder::default(),
                Transponder::default(),
                Transponder::default(),
            ],
            1,
        ),
    );
    app.set_region(Some(ferrite_core::txplan::Region::Europe), false);
    s.data().ftx().unwrap().clear();
    let _ = drain_cmds(&mut app);
    // Arm the CQ late in a slot (queued for the next matching slot), then let the boundary launch it.
    let (slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 2_000);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(s.data().ftx().unwrap().has_pending_or_target(), "the late CQ is queued");
    let _ = drain_cmds(&mut app);
    let target = (u64::from(slot) + 2) * ftx_ft4::FT4_SLOT_MS + 600;
    sat_tick_utc(&mut app, &s, &live, &mut now, target);
    let c = drain_cmds(&mut app);
    assert_eq!(
        toast(&app).as_deref(),
        Some(crate::screens::transmit::short(ferrite_core::txplan::Refusal::OutOfBand)),
        "the frame got as far as txplan, which refused it"
    );
    assert!(no_ftx_frame(&c), "the refused frame sent no uplink command: {c:?}");
    assert!(!app_scr(&app).tx, "the refused frame is not on air");
    assert!(!s.data().ftx().unwrap().in_flight(), "the refused frame is not in flight");
    assert_eq!(sat_tx_item_rows(s.data().ftx().unwrap()), 0, "a refused frame adds no TX row");

    // A frame whose callsign cannot be encoded: the precondition refuses before any TX row.
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set_callsign(b"BG 7NZL");
    s.data().ftx().unwrap().clear();
    let _ = drain_cmds(&mut app);
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert_eq!(toast(&app).as_deref(), Some("Bad FT8 call"), "encoding refused it");
    assert!(no_ftx_frame(&c), "the unencodable frame sent no uplink command: {c:?}");
    assert!(!app_scr(&app).tx, "the unencodable frame is not on air");
    assert!(!s.data().ftx().unwrap().in_flight(), "the unencodable frame is not in flight");
    assert_eq!(sat_tx_item_rows(s.data().ftx().unwrap()), 0, "an encoding failure adds no TX row");
}

// #127 — a TX row append keeps the highlight on its row.
#[test]
fn tx_row_append_keeps_the_highlight_on_its_row() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    let list = s.data().ftx().unwrap();

    // Tail: the highlight follows the TX row (and its title above it).
    push_raw_heard_rows(&s, 2);
    set_ftx_cursor(&mut app, 1, 0);
    crate::ftx::record_tx(&mut app, s.data(), 1_500, 3, b"K1ABC BG7NZL OL63");
    assert_eq!(app_scr(&app).cur.sel, list.len() - 1, "a tail highlight follows the TX row");
    assert!(matches!(list.at(2), Some(ftx::Item::Title(buf, n)) if buf[..n as usize].ends_with(b" TX")));
    assert!(matches!(list.at(3), Some(ftx::Item::Tx { hz: 1_500, .. })));

    // Middle: a TX row below it does not steal the highlight.
    list.clear();
    push_raw_heard_rows(&s, 3);
    let row1 = heard_text_at(list, 1);
    set_ftx_cursor(&mut app, 1, 0);
    crate::ftx::record_tx(&mut app, s.data(), 1_500, 4, b"K1ABC BG7NZL OL63");
    assert_eq!(app_scr(&app).cur.sel, 1, "a middle highlight stays on its own row");
    assert_eq!(heard_text_at(list, 1), row1, "the same heard row is still highlighted");

    // Full list ending in a title: overwriting it with the TX title then appending the TX row shifts once.
    list.clear();
    crate::ftx::retitle(&mut app, s.data());
    push_raw_heard_rows(&s, 14);
    crate::ftx::retitle(&mut app, s.data());
    assert_eq!(list.len(), 16);
    let highlighted = heard_text_at(list, 8);
    set_ftx_cursor(&mut app, 8, 3);
    crate::ftx::record_tx(&mut app, s.data(), 1_500, 30, b"K1ABC BG7NZL OL63");
    assert_eq!(list.len(), 16, "the full list stays at its budget");
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (7, 2), "sel and top shifted down one");
    assert_eq!(heard_text_at(list, 7), highlighted, "the same content is still highlighted");
    assert!(matches!(list.at(14), Some(ftx::Item::Title(buf, n)) if buf[..n as usize].ends_with(b" TX")), "the TX title survived the roll");
    assert!(matches!(list.at(15), Some(ftx::Item::Tx { hz: 1_500, .. })), "the TX row is the tail");
}

// #128 — a real TX record that must backfill its title on a full list rolls two rows; the middle highlight
// follows its decoded row down two.
#[test]
fn tx_title_and_row_roll_twice_keep_the_middle_highlight() {
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_boundary, frame) = sat_busy_frame(&sat_tracker());
    sat_tick_utc(&mut app, &s, &live, &mut now, frame);
    let list = s.data().ftx().unwrap();
    list.clear();
    push_raw_heard_rows(&s, 16);
    assert_eq!(list.len(), 16);
    let highlighted = heard_text_at(list, 8);
    set_ftx_cursor(&mut app, 8, 3);

    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "{c:?}");
    assert!(list.in_flight(), "the frame went out");
    assert_eq!(list.len(), 16, "two appends keep the list at its 16-row budget");
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (6, 1), "sel and top shifted down by the two evicted rows");
    assert_eq!(heard_text_at(list, 6), highlighted, "the same decoded row is still highlighted");
    assert!(
        matches!(list.at(14), Some(ftx::Item::Title(buf, n)) if buf[..n as usize].ends_with(b" TX")),
        "the backfilled title sits above the TX row"
    );
    let txrow = list.at(15);
    assert!(matches!(txrow, Some(ftx::Item::Tx { hz, .. }) if hz == app.set.ftx_tx_hz), "the TX row is the tail: {txrow:?}");
}

// #129 — an appended title keeps the highlight on its row (unless it was the tail).
#[test]
fn appended_title_keeps_the_highlight_on_its_row() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    let list = s.data().ftx().unwrap();

    // Tail: the highlight follows the new title.
    push_raw_heard_rows(&s, 2);
    set_ftx_cursor(&mut app, 1, 0);
    crate::ftx::retitle(&mut app, s.data());
    assert_eq!(app_scr(&app).cur.sel, 2, "a tail highlight follows the appended title");
    assert!(matches!(list.at(2), Some(ftx::Item::Title(buf, n)) if buf[..n as usize].ends_with(b" RX")));

    // Middle: a new title does not steal the highlight.
    list.clear();
    push_raw_heard_rows(&s, 3);
    let row1 = heard_text_at(list, 1);
    set_ftx_cursor(&mut app, 1, 0);
    crate::ftx::retitle(&mut app, s.data());
    assert_eq!(app_scr(&app).cur.sel, 1, "a middle highlight stays on its own row");
    assert_eq!((app_scr(&app).cur.top, list.len()), (0, 4));
    assert_eq!(heard_text_at(list, 1), row1);

    // Full list: the left shift moves sel and top down with it.
    list.clear();
    push_raw_heard_rows(&s, 16);
    let second = heard_text_at(list, 1);
    set_ftx_cursor(&mut app, 5, 5);
    crate::ftx::retitle(&mut app, s.data());
    assert_eq!(list.len(), 16, "the full list stays at 16 rows");
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (4, 4), "sel and top both shifted down one");
    assert_eq!(heard_text_at(list, 0), second, "the oldest row rolled out");
    assert!(matches!(list.at(15), Some(ftx::Item::Title(buf, n)) if buf[..n as usize].ends_with(b" RX")));
}

// #130 — a decoded row appended to the list follows the cursor in display rows.
#[test]
fn decode_append_follows_in_display_rows() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    let list = s.data().ftx().unwrap();
    crate::ftx::retitle(&mut app, s.data());
    set_ftx_cursor(&mut app, 0, 0);
    assert_eq!(list.len(), 1);

    // Tail: the highlight follows the appended decode.
    feed_ftx(&mut app, &s, "CQ K1ABC FN42", 10, 1500);
    assert_eq!(app_scr(&app).cur.sel, 1, "the tail followed the new decode");
    match list.at(1) {
        Some(ftx::Item::Heard(h)) => assert_eq!(h.slot_id, 10),
        other => panic!("row 1 is the decode, got {other:?}"),
    }

    // Middle: more rows below it, so the highlight stays on its own row.
    feed_ftx(&mut app, &s, "CQ VE3XYZ FN25", 11, 1500);
    feed_ftx(&mut app, &s, "BG7NZL K1ABC -14", 12, 1500);
    set_ftx_cursor(&mut app, 1, 0);
    feed_ftx(&mut app, &s, "BG7NZL K1ABC R-14", 13, 1500);
    assert_eq!(app_scr(&app).cur.sel, 1, "a middle highlight does not move");
    match list.at(1) {
        Some(ftx::Item::Heard(h)) => assert_eq!(h.slot_id, 10),
        other => panic!("row 1 is still the first decode, got {other:?}"),
    }

    // Full list: the append rolls it, and sel/top stay on the display rows they name.
    list.clear();
    crate::ftx::retitle(&mut app, s.data());
    for slot in 21..=35u32 {
        feed_ftx(&mut app, &s, "CQ K1ABC FN42", slot, 1500);
    }
    assert_eq!(list.len(), 16);
    set_ftx_cursor(&mut app, 15, 4);
    feed_ftx(&mut app, &s, "CQ VE3XYZ FN25", 36, 1500);
    assert_eq!(list.len(), 16, "the full list stayed at its budget");
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (15, 4), "tail and page still name visible display rows");
    match list.at(15) {
        Some(ftx::Item::Heard(h)) => assert_eq!(h.slot_id, 36, "the new decode is the tail"),
        other => panic!("row 15 is the new decode, got {other:?}"),
    }
    assert!(app_scr(&app).cur.sel < list.len() && app_scr(&app).cur.top <= app_scr(&app).cur.sel, "sel/top are in range");
}

// #131 — clearing and scrolling the list leave no stale pixels.
#[test]
fn rows_clear_and_scroll_leave_no_stale_pixels() {
    let (mut app, s, live, _now) = ground_ftx_clocked(1_800_000_000);
    let list = s.data().ftx().unwrap();
    push_raw_heard_rows(&s, 16);
    let mut fb = FrameBuffer::new();
    app.drawn.screen = None;
    app.render(&mut fb, &live, &Device::default(), &s);
    app.drawn.screen = None;
    let shown = sat_screen_text(&mut app, &live, &s);
    assert!(shown.iter().any(|l| l.contains("K1AA")), "rows are on the page");
    assert!(shown.iter().any(|l| l.contains("State")), "the monitor names the QSO mode: {shown:#?}");

    // Scrolling to the end leaves the rows past the list blank, not the old row's text.
    set_ftx_cursor(&mut app, 8, 8);
    app.drawn.screen = None;
    app.render(&mut fb, &live, &Device::default(), &s);
    for row in 8..12 {
        assert_eq!(fb.at(0, 80 + 18 * row), BG, "row {row} is past the 16-row list and must be blank");
    }

    // clear() turns every old content row blank; the empty list says Listening... on row 0.
    list.clear();
    app.drawn.screen = None;
    app.render(&mut fb, &live, &Device::default(), &s);
    app.drawn.screen = None;
    assert!(!sat_screen_text(&mut app, &live, &s).iter().any(|l| l.contains("K1AA")), "no old decode text");
    for row in 1..12 {
        assert_eq!(fb.at(0, 80 + 18 * row), BG, "cleared row {row} is blank");
    }
    app.drawn.screen = None;
    assert!(sat_screen_text(&mut app, &live, &s).iter().any(|l| l == "Listening..."), "an empty list says so on row 0");
}

// #132 — a decode appended at full keeps the middle highlight, and a tail highlight follows to the tail.
#[test]
fn decode_append_at_full_keeps_the_middle_highlight() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    let list = s.data().ftx().unwrap();
    push_raw_heard_rows(&s, 16);
    set_ftx_cursor(&mut app, 8, 4);
    let highlighted = heard_text_at(list, 8);
    let next = heard_text_at(list, 9);

    // The full list rolls left: the same content moves to 7, so the highlight must move with it.
    feed_ftx(&mut app, &s, "CQ VE3XYZ FN25", 17, 1500);
    assert_eq!(list.len(), 16, "the full list stays at its budget");
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (7, 3), "sel and top both shifted down one");
    assert_eq!(heard_text_at(list, 7), highlighted, "the same row's content is still highlighted");
    assert_eq!(heard_text_at(list, 8), next, "the next row is not the highlight");

    // The tail still follows a decode appended to the same full list.
    set_ftx_cursor(&mut app, 15, 3);
    feed_ftx(&mut app, &s, "CQ K1ABC FN42", 18, 1500);
    assert_eq!(list.len(), 16);
    assert_eq!((app_scr(&app).cur.sel, app_scr(&app).cur.top), (15, 4), "the tail followed, on a full page (PAGE clamp)");
    match list.at(15) {
        Some(ftx::Item::Heard(h)) => assert_eq!(h.slot_id, 18),
        other => panic!("row 15 is the new decode, got {other:?}"),
    }
}

#[test]
fn xit_from_an_echo_rounds_to_a_tenth() {
    assert_eq!(ftx::xit_steps_from_echo(-30, 0, 1_800, 1_500), -27);
    assert_eq!(ftx::xit_steps_from_echo(0, 0, 1_200, 1_500), -3);
    assert_eq!(ftx::xit_steps_from_echo(100, 0, 2_000, 1_500), 100);
}

/// Long A/B/C on RS-44 sends one free-text frame at the saved XIT. Hearing it 300 Hz high
/// writes XIT 0.3 kHz higher and does not send the next trial.
#[test]
fn rs44_long_abc_sets_xit_from_one_echo() {
    let (mut app, s, live, mut now) = sat_ft4_at_offset(200);
    app.set.ftx_rs44_xit = -30;
    app.set.ftx_tx_hz = 1_500;
    hold_app(&mut app, &mut now, &live, &s, Key::Slot, 800);
    assert_eq!(toast(&app).as_deref(), Some("XIT scan"));
    assert_eq!(app.set.ftx_rs44_xit, -30, "the first trial is the saved XIT");
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "{c:?}");
    let slot = ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    let payload = esftx::Payload::free_text("BG7NZL TEST").unwrap().to_bytes();
    app.ftx_heard(&s, &payload, 18_000, -8, 6, 0, slot);
    assert_eq!(app.set.ftx_rs44_xit, -27, "300 Hz high becomes +0.3 kHz");
    assert_eq!(toast(&app).as_deref(), Some("XIT -2.7"));
    let next = (utc_ms(&app, &s) / 7_500 + 1) * 7_500 + 600;
    jump_utc(&app, &s, &mut now, next);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "{c:?}");
}

/// Seven unanswered trials put the setting back. The steps are 0.7 kHz.
#[test]
fn rs44_xit_scan_restores_the_original_after_seven_misses() {
    let (mut app, s, live, mut now) = sat_ft4_at_offset(200);
    app.set.ftx_rs44_xit = -30;
    hold_app(&mut app, &mut now, &live, &s, Key::Slot, 800);
    let _ = drain_cmds(&mut app);
    assert_eq!(app.set.ftx_rs44_xit, -30);
    for step in [7i16, -7, 14, -14, 21, -21] {
        let next = (utc_ms(&app, &s) / 7_500 + 1) * 7_500 + 600;
        jump_utc(&app, &s, &mut now, next);
        tick_app(&mut app, &mut now, &live, &s, 0);
        let c = drain_cmds(&mut app);
        assert!(c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "step {step}: {c:?}");
        assert_eq!(app.set.ftx_rs44_xit, -30 + step, "trial {step}");
    }
    let next = (utc_ms(&app, &s) / 7_500 + 1) * 7_500 + 600;
    jump_utc(&app, &s, &mut now, next);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)), "{c:?}");
    assert_eq!(app.set.ftx_rs44_xit, -30, "no echo puts the original XIT back");
    assert_eq!(toast(&app).as_deref(), Some("No echo"));
}

#[test]
fn ground_ft4_long_abc_does_not_start_an_xit_scan() {
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 200);
    app.set.ftx_rs44_xit = -30;
    hold_app(&mut app, &mut now, &live, &s, Key::Slot, 800);
    assert_eq!(app.set.ftx_rs44_xit, -30);
    assert_ne!(toast(&app).as_deref(), Some("XIT scan"));
}

// ---- T1: FTX State + RS-44 PTT2 pulsed carrier ----

fn carrier_rf_mhz(tx: u32, audio: u16, tone: u8, start_chz: i16) -> i64 {
    i64::from(tx) * 10_000
        + i64::from(audio) * 1_000
        + i64::from(tone) * ferrite_core::ftx_ft4::FT4_STEP_MHZ as i64
        + i64::from(start_chz) * 10
}

fn carrier_stop() -> RadioCmd {
    RadioCmd::SatCarrier { audio_hz: 0, power: 0, on_ms: 0, tone: 0 }
}

/// One carrier window's (start_chz, tx, audio_hz, tone) from the command stream.
fn carrier_window_of(c: &[RadioCmd]) -> (i16, u32, u16, u8) {
    let mut dop = None;
    let mut tx = None;
    let mut car = None;
    for cmd in c {
        match cmd {
            RadioCmd::FtxDoppler { start_chz, rate_chz_s, accel_chz_s2 } => {
                assert_eq!((*rate_chz_s, *accel_chz_s2), (0, 0), "fixed frequency in the window");
                dop = Some(*start_chz);
            }
            RadioCmd::TxPlan { tx: f, confirmed, .. } => {
                assert!(!*confirmed);
                tx = Some(*f);
            }
            RadioCmd::SatCarrier { audio_hz, on_ms, tone, .. } if *on_ms != 0 => {
                car = Some((*audio_hz, *tone));
            }
            _ => {}
        }
    }
    let (audio, tone) = car.expect("a SatCarrier start in the window");
    (dop.expect("FtxDoppler"), tx.expect("TxPlan"), audio, tone)
}

/// A fresh satellite State screen with the carrier already started (first window sent and commands drained).
fn carrier_started() -> (crate::App, Sample, LiveAll, u32) {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let _ = drain_cmds(&mut app);
    (app, s, live, now)
}

fn assert_carrier_stopped(app: &mut crate::App, c: &[RadioCmd]) {
    assert!(c.contains(&carrier_stop()), "stop command sent: {c:?}");
    assert_eq!(toast(app).as_deref(), Some("Carrier OFF"));
}

/// R1/R2: State on RS-44, PTT2 held under 1 s never keys and says `No auto in State` on release.
#[test]
fn state_rs44_carrier_short_hold_never_keys() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    assert_ne!(toast(&app).as_deref(), Some("No auto in State"), "down alone does not toast");
    now += 500;
    app.tick(now, &live, &s);
    assert_ne!(toast(&app).as_deref(), Some("No auto in State"), "still held under 1 s does not toast");
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("No auto in State"), "the release toasts it");
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
    assert!(!app_scr(&app).tx);
    now += 1000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
}

/// R3/R4: holding 1 s sends a carrier window and says `Carrier ON`; release stops it at once with `Carrier OFF`.
#[test]
fn state_rs44_carrier_long_hold_starts_and_release_stops() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let c = drain_cmds(&mut app);
    let starts: Vec<_> = c.iter().filter(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)).collect();
    assert_eq!(starts.len(), 1, "{c:?}");
    assert!(c.contains(&RadioCmd::SatCarrier { audio_hz: 10, power: 0, on_ms: 750, tone: 3 }));
    assert!(app_scr(&app).tx, "the window shows TX");

    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"));
    let c = drain_cmds(&mut app);
    assert!(c.contains(&carrier_stop()), "{c:?}");
    assert!(!app_scr(&app).tx, "TX clears on release");
}

/// R6/I-1 + command sequence: each window is exactly FtxDoppler → TxPlan → SatCarrier (no FtxProto,
/// FtxTones, SatFtxTx or FtxTx), and the carrier RF equals the same-tx_hz FT4 frame's first written tone.
#[test]
fn state_rs44_carrier_window_sequence_and_frame_tone0_frequency() {
    use ferrite_core::ftx_qso::{TX_DELTA_MAX_HZ, TX_DELTA_MIN_HZ};
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    let rel: Vec<RadioCmd> = c
        .iter()
        .copied()
        .filter(|x| {
            matches!(
                x,
                RadioCmd::FtxDoppler { .. }
                    | RadioCmd::TxPlan { .. }
                    | RadioCmd::SatCarrier { .. }
                    | RadioCmd::FtxProto(_)
                    | RadioCmd::FtxTones { .. }
                    | RadioCmd::SatFtxTx { .. }
                    | RadioCmd::FtxTx { .. }
            )
        })
        .collect();
    assert_eq!(rel.len(), 3, "{rel:?}");
    assert!(matches!(rel[0], RadioCmd::FtxDoppler { .. }));
    assert!(matches!(rel[1], RadioCmd::TxPlan { .. }));
    assert!(matches!(rel[2], RadioCmd::SatCarrier { .. }));
    assert!(!rel.iter().any(|x| matches!(
        x,
        RadioCmd::FtxProto(_) | RadioCmd::FtxTones { .. } | RadioCmd::SatFtxTx { .. } | RadioCmd::FtxTx { .. }
    )));

    let (start_chz, tx, audio, tone) = carrier_window_of(&rel);
    assert_eq!((audio, tone), (10, 3));
    let tx_hz = app.set.ftx_tx_hz.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ);
    let sat = ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 record");
    let tp = ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let region = app.set.tx_region();
    let up = dop
        .uplink_plan_xit(
            &crate::ftx_sat::RS44_PROFILE,
            tp,
            utc_ms(&app, &s),
            dial,
            tx_hz,
            region,
            app.set.extend_tx,
            app.set.ftx_rs44_xit,
        )
        .expect("plan");
    assert_eq!(start_chz, up.doppler.start_chz - 1000);
    assert_eq!(tx, up.tx);
    assert!(rel.contains(&RadioCmd::TxPlan {
        tx: up.tx,
        region: txplan_region_index(region),
        extend: app.set.extend_tx,
        confirmed: false,
    }));

    // I-1: the carrier RF is the frame's first written tone (tone 0 → mirrored tone 3) with the same split.
    let frame_start_chz = up.doppler.start_chz - 1000;
    let frame_mhz = carrier_rf_mhz(up.tx, 10, crate::ftx_sat::mirror_tone(0), frame_start_chz);
    let carrier_mhz = carrier_rf_mhz(tx, audio, tone, start_chz);
    assert!(
        (frame_mhz - carrier_mhz).abs() <= 1,
        "I-1: frame {frame_mhz} mHz vs carrier {carrier_mhz} mHz"
    );
}

/// R5: tx_hz is snapshotted (clamped) at session start; changing the setting mid-session does not move it.
#[test]
fn state_rs44_carrier_snapshots_tx_hz_at_start() {
    use ferrite_core::ftx_qso::{TX_DELTA_MAX_HZ, TX_DELTA_MIN_HZ};
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set.ftx_tx_hz = 9_999;
    let want = 9_999u16.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let _ = drain_cmds(&mut app);
    app.set.ftx_tx_hz = 1_200;
    now += 750;
    app.tick(now, &live, &s); // window end
    now += 250;
    app.tick(now, &live, &s); // next window
    let c = drain_cmds(&mut app);
    let (start_chz, tx, _, _) = carrier_window_of(&c);
    let sat = ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 record");
    let tp = ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let up = dop
        .uplink_plan_xit(
            &crate::ftx_sat::RS44_PROFILE,
            tp,
            utc_ms(&app, &s),
            dial,
            want,
            app.set.tx_region(),
            app.set.extend_tx,
            app.set.ftx_rs44_xit,
        )
        .expect("plan");
    assert_eq!(start_chz, up.doppler.start_chz - 1000, "uses the clamped snapshot, not 1200");
    assert_eq!(tx, up.tx);
}

/// R7: each window re-plans SGP4 at its own start; two windows N seconds apart differ by the independent
/// SGP4 difference.
#[test]
fn state_rs44_carrier_replans_doppler_each_window() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    let c1 = drain_cmds(&mut app);
    let (s1, tx1, a1, t1) = carrier_window_of(&c1);
    let time1 = utc_ms(&app, &s);
    let f1 = carrier_rf_mhz(tx1, a1, t1, s1);
    assert!(app_scr(&app).tx);

    now += 750;
    app.tick(now, &live, &s);
    let between = drain_cmds(&mut app);
    assert!(!between.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{between:?}");
    assert!(!app_scr(&app).tx, "TX clears between windows");
    now += 250;
    app.tick(now, &live, &s);
    let c2 = drain_cmds(&mut app);
    let (s2, tx2, a2, t2) = carrier_window_of(&c2);
    let time2 = utc_ms(&app, &s);
    let f2 = carrier_rf_mhz(tx2, a2, t2, s2);
    assert_eq!(time2 - time1, 1000);
    assert!(app_scr(&app).tx, "TX shows again in the second window");

    let sat = ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 record");
    let tp = ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).expect("pair");
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).expect("dial");
    let dop = crate::ftx_sat::SatDoppler::from_sat(&sat, SAT_HERE).expect("SGP4");
    let tx_hz = app.set.ftx_tx_hz;
    let region = app.set.tx_region();
    let p1 = dop
        .uplink_plan_xit(&crate::ftx_sat::RS44_PROFILE, tp, time1, dial, tx_hz, region, app.set.extend_tx, app.set.ftx_rs44_xit)
        .expect("plan 1");
    let p2 = dop
        .uplink_plan_xit(&crate::ftx_sat::RS44_PROFILE, tp, time2, dial, tx_hz, region, app.set.extend_tx, app.set.ftx_rs44_xit)
        .expect("plan 2");
    let e1 = carrier_rf_mhz(p1.tx, 10, 3, p1.doppler.start_chz - 1000);
    let e2 = carrier_rf_mhz(p2.tx, 10, 3, p2.doppler.start_chz - 1000);
    assert_eq!(f1, e1, "window 1 matches its own SGP4 plan");
    assert_eq!(f2, e2, "window 2 matches its own SGP4 plan");
    assert_eq!(f2 - f1, e2 - e1, "the N-second uplink shift is the independent SGP4 shift");
    assert_ne!(e2, e1, "the satellite moved between the two windows");
}

/// R10: an in-flight frame refuses the carrier (no commands, no `Carrier ON`), and the frame stays in flight.
#[test]
fn state_rs44_carrier_refused_while_frame_in_flight() {
    use ferrite_core::keys::{PTT_A, PTT_B};
    let (mut app, s, live, mut now) = sat_tx_app();
    let p0 = ftx_ft4::slot_phase(utc_ms(&app, &s));
    let slot = p0.slot + 1;
    let target_ms = slot * ftx_ft4::FT4_SLOT_MS + 600;
    jump_utc(&app, &s, &mut now, target_ms);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    assert!(s.data().ftx().unwrap().in_flight(), "a frame is in flight");
    let _ = drain_cmds(&mut app);

    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_ne!(toast(&app).as_deref(), Some("Carrier ON"));
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
    assert!(s.data().ftx().unwrap().in_flight(), "the frame was not interrupted");
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// R10/R11: a pending-only CQ is cleared at start (CQ off too), and no frame commands are sent across a slot
/// boundary while the carrier is held.
#[test]
fn state_rs44_carrier_start_clears_cq_and_pending_and_blocks_slot_tx() {
    use ferrite_core::ftx_qso::{CqState, StrBuf, TxResponse};
    use ferrite_core::keys::{PTT_A, PTT_B};
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    let p = ftx_ft4::slot_phase(utc_ms(&app, &s));
    let late_ms = p.slot * ftx_ft4::FT4_SLOT_MS + 6_000;
    jump_utc(&app, &s, &mut now, late_ms);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now, &s);
    let list = s.data().ftx().unwrap();
    assert!(list.has_pending_or_target(), "CQ is queued for a later slot");
    assert_ne!(list.cq_state().0, CqState::Off);
    assert!(!list.in_flight(), "only pending, not on air");
    let _ = drain_cmds(&mut app);

    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000; // still inside the same slot (7.0 s)
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let _ = drain_cmds(&mut app);
    let list = s.data().ftx().unwrap();
    assert_eq!(list.cq_state().0, CqState::Off, "CQ stopped at carrier start");
    assert!(!list.has_pending_or_target(), "pending_tx cleared at carrier start");

    // A frame offered while the carrier runs is dropped by the guard.
    let resp = TxResponse {
        tx_odd: true,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    assert!(!s.data().ftx().unwrap().has_pending_or_target());

    // Cross the next slot boundary while still holding.
    let boundary = (utc_ms(&app, &s) / 7_500 + 1) * 7_500 + 100;
    jump_utc(&app, &s, &mut now, boundary);
    for _ in 0..6 {
        tick_app(&mut app, &mut now, &live, &s, 50);
    }
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::FtxProto(_)
                | RadioCmd::FtxTones { .. }
                | RadioCmd::SatFtxTx { .. }
                | RadioCmd::FtxTx { .. }
                | RadioCmd::SatUp(_)
                | RadioCmd::SatTone { .. }
        )),
        "no frame/auto transmit during the carrier: {c:?}"
    );
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// R12: any other key stops the running carrier before its own work.
#[test]
fn state_rs44_carrier_any_key_stops() {
    let (mut app, s, _live, now) = carrier_started();
    app.key_down(Key::Up, now, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
    assert!(!app_scr(&app).tx);
    app.key_up(Key::Up, now, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "release does not stop twice: {c:?}");
}

/// R12/leaving the FTX screen stops the carrier and clears the TX bit.
#[test]
fn state_rs44_carrier_leaving_screen_stops() {
    let (mut app, s, live, mut now) = carrier_started();
    app.go_home();
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&carrier_stop()), "{c:?}");
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"));
    assert!(!matches!(app.screen(), Screen::Ftx(_)));
}

/// R12: the knob in SAT stops the carrier before switching satellites; with one satellite it stays in SAT.
#[test]
fn state_rs44_carrier_band_change_stops() {
    let (mut app, s, _live, now) = carrier_started();
    assert!(ftx::is_sat(&app_scr(&app)));
    let band = app_scr(&app).band;
    let sub = app_scr(&app).sub;
    app.knob(1, now, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
    assert!(ftx::is_sat(&app_scr(&app)), "the knob no longer leaves SAT");
    assert_eq!((app_scr(&app).band, app_scr(&app).sub), (band, sub));
    assert!(!app_scr(&app).tx);
}

/// R12: ◀▶ sub-dial change stops the carrier first and then steps the sub-dial.
#[test]
fn state_rs44_carrier_sub_change_stops() {
    let (mut app, s, live, mut now) = carrier_started();
    let sub0 = app_scr(&app).sub;
    tap_app(&mut app, &mut now, &live, &s, Key::Right);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&carrier_stop()), "{c:?}");
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"));
    assert_ne!(app_scr(&app).sub, sub0, "sub-dial moved after the stop");
}

/// R12/cancel matrix: losing the satellite gate (no observer → `need place`) ends the session.
#[test]
fn state_rs44_carrier_gate_loss_stops() {
    let (mut app, s, live, mut now) = carrier_started();
    app.sat_clock(Some(crate::sat::SIM_T0), true, None);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
}

/// R12/cancel matrix: the settings page (`opt != 0`) ends the session.
#[test]
fn state_rs44_carrier_settings_page_stops() {
    let (mut app, s, live, mut now) = carrier_started();
    if let Screen::Ftx(f) = app.screen {
        app.screen = Screen::Ftx(Ftx { opt: 1, ..f });
    }
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
    assert!(!app_scr(&app).tx);
}

/// R12/cancel matrix: the quick menu, a remote key, lock All, Low Power Mode and an XIT scan each stop it.
#[test]
fn state_rs44_carrier_qmenu_remote_lock_lpm_scan_stop() {
    // Quick menu
    let (mut app, s, live, _now) = carrier_started();
    crate::screens::qmenu::open(&mut app);
    ftx::slot_tick(&mut app, &live, s.data());
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);

    // Remote key
    let (mut app, s, live, _now) = carrier_started();
    app.remote_in = true;
    ftx::slot_tick(&mut app, &live, s.data());
    app.remote_in = false;
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);

    // Lock All
    let (mut app, s, live, _now) = carrier_started();
    app.lock = Some(crate::settings::Lock::All);
    ftx::slot_tick(&mut app, &live, s.data());
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);

    // Low Power Mode
    let (mut app, s, live, mut now) = carrier_started();
    app.settings_mut().lpm = 1;
    now += 50;
    app.tick(now, &live, &s);
    assert!(app.low_power());
    let c = drain_cmds(&mut app);
    assert!(c.contains(&carrier_stop()), "{c:?}");

    // XIT scan active
    let (mut app, s, live, mut now) = carrier_started();
    s.data().ftx().unwrap().arm_scan_for_test();
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
}

/// R13/firmware refusal: a `refusals` count change ends the session with `Carrier OFF`; the held key does not
/// start it again.
#[test]
fn state_rs44_carrier_firmware_refusal_stops_without_restart() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, mut live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let _ = drain_cmds(&mut app);

    live.tx.refusals = 1;
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);

    for _ in 0..30 {
        now += 100;
        app.tick(now, &live, &s);
    }
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "no restart after a firmware refusal: {c:?}"
    );
    app.key_up(Key::Ptt(PTT_B), now, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "silent release: {c:?}");
}

/// R13/firmware protection: a Sat `miss` count change also ends the session without restarting it.
#[test]
fn state_rs44_carrier_miss_change_stops() {
    let (mut app, s, mut live, mut now) = carrier_started();
    if let ModeLive::Sat { miss, .. } = &mut live.mode {
        *miss += 1;
    }
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
}

/// R13: the App-side 0 8 1 TX timeout ends the session with `Carrier OFF` and never reopens it while held.
#[test]
fn state_rs44_carrier_session_timeout_stops_without_restart() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    app.settings_mut().tx_timeout = 1; // 30 s
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let _ = drain_cmds(&mut app);

    now += 30_000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);

    for _ in 0..20 {
        now += 100;
        app.tick(now, &live, &s);
    }
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "timeout does not reopen: {c:?}"
    );
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// R1 regression: Stateless on RS-44 keeps its four-step Auto cycle; holding PTT2 never starts a carrier.
#[test]
fn stateless_rs44_ptt_b_still_cycles_auto_not_carrier() {
    use ferrite_core::ftx_qso::AutoLevel;
    use ferrite_core::keys::PTT_B;
    use crate::settings::QsoMode;
    let (mut app, s, live, mut now) = sat_tx_app();
    ftx::set_qso_mode(&mut app, s.data(), QsoMode::Stateless);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    assert_eq!(s.data().ftx().unwrap().auto_level(), AutoLevel::Res);
    now += 1000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
    assert_eq!(s.data().ftx().unwrap().auto_level(), AutoLevel::Res, "no carrier path in Stateless");
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert_ne!(toast(&app).as_deref(), Some("Carrier ON"));
}

/// R9: a missing precondition (`Set callsign`) refuses once with its reason; fixing it while still held does not
/// retry, and release sends nothing.
#[test]
fn state_rs44_carrier_precondition_refuses_once_per_hold() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.set_callsign(b"");
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Set callsign"));
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
    assert!(!app_scr(&app).tx);

    app.set_callsign(b"BG7NZL");
    now += 1000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "no retry this hold: {c:?}");
    assert!(!app_scr(&app).tx);
    app.key_up(Key::Ptt(PTT_B), now, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "refused hold releases silently: {c:?}");
}

/// R9: a lost satellite gate refuses with its text (`need place`) once; restoring it while held does not retry.
#[test]
fn state_rs44_carrier_gate_refuses_once_per_hold() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.sat_clock(Some(crate::sat::SIM_T0), true, None);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("need place"));
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");

    app.sat_clock(Some(crate::sat::SIM_T0), true, Some(SAT_HERE));
    now += 1000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "no retry this hold: {c:?}");
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// R9: an active XIT scan refuses the carrier (`In progress`, no commands).
#[test]
fn state_rs44_carrier_refused_during_scan() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    s.data().ftx().unwrap().arm_scan_for_test();
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
    assert_ne!(toast(&app).as_deref(), Some("Carrier ON"));
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// R4: releasing between windows still stops at once and says `Carrier OFF`.
#[test]
fn state_rs44_carrier_release_between_windows_stops() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = carrier_started();
    now += 750;
    app.tick(now, &live, &s);
    assert!(!app_scr(&app).tx, "between windows");
    let _ = drain_cmds(&mut app);
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"));
    let c = drain_cmds(&mut app);
    assert!(c.contains(&carrier_stop()), "{c:?}");
}

/// R10: the in-flight gate uses `live.in_flight()`, not the view's display `tx` bit alone.
#[test]
fn state_rs44_carrier_starts_when_only_view_tx_is_set() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    if let Screen::Ftx(f) = app.screen {
        app.screen = Screen::Ftx(Ftx { tx: true, ..f });
    }
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)), "{c:?}");
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// R1: State on a ground item (not RS-44) keeps the old PTT2 behaviour even on a long hold: only `No auto in
/// State` at the press, never a carrier session.
#[test]
fn ground_state_ptt_b_long_hold_never_starts_carrier() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    if let Screen::Ftx(f) = app.screen {
        app.screen = Screen::Ftx(Ftx { ft4: true, sat: false, band: ftx::FT4_BAND_DEFAULT, sub: 0, ..f });
    }
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("No auto in State"));
    now += 1000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
    app.key_up(Key::Ptt(PTT_B), now, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");
}

/// Regression: `LiveAll.tx.refusals` and `ModeLive::Sat.miss` are cumulative firmware counters, so their
/// historical non-zero values must not cancel the 1 s hold; the session still starts and still snapshots them.
#[test]
fn state_rs44_carrier_hold_ignores_old_cumulative_counters() {
    use ferrite_core::keys::PTT_B;
    // Short hold: still says `No auto in State` on release, no SatCarrier.
    let (mut app, s, mut live, mut now) = sat_tx_app();
    live.tx.refusals = 3;
    if let ModeLive::Sat { miss, .. } = &mut live.mode {
        *miss = 2;
    }
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 500;
    app.tick(now, &live, &s);
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("No auto in State"));
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "{c:?}");

    // Long hold: starts with Carrier ON + a start command even with non-zero old counters.
    let (mut app, s, mut live, mut now) = sat_tx_app();
    live.tx.refusals = 3;
    if let ModeLive::Sat { miss, .. } = &mut live.mode {
        *miss = 2;
    }
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let c = drain_cmds(&mut app);
    assert!(
        c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "the hold was not killed by old counters: {c:?}"
    );
    // A counter change during the session still ends it (snapshot taken at start = 3 / 2).
    live.tx.refusals = 4;
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
}

// ---- Carrier hold, satellite link and repeat-down regressions ----

/// D1: an armed XIT scan pauses while PTT2 is held in the carrier Hold phase: no trial frame is launched at the
/// slot boundary (the scan stays armed and `in_flight` stays empty).
#[test]
fn state_rs44_carrier_hold_pauses_armed_xit_scan() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    // Land late in slot S (past FT4_MAX_START_MS) so the long Slot press arms the scan without launching yet.
    let (_slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 6000);
    hold_app(&mut app, &mut now, &live, &s, Key::Slot, 800);
    assert_eq!(toast(&app).as_deref(), Some("XIT scan"));
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)),
        "no trial launched before the boundary (late in slot): {c:?}"
    );
    let list = s.data().ftx().unwrap();
    assert!(list.scan_on(), "the XIT scan is armed");
    assert!(!list.in_flight(), "no trial in flight yet");

    // Hold PTT2 across the next slot boundary; 1 s of Hold has not elapsed yet at the boundary.
    app.key_down(Key::Ptt(PTT_B), now, &s);
    let next = boundary + 7500;
    while utc_ms(&app, &s) < next + 100 {
        now += 10;
        app.tick(now, &live, &s);
    }
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::FtxProto(_)
                | RadioCmd::FtxTones { .. }
                | RadioCmd::TxPlan { .. }
                | RadioCmd::SatFtxTx { .. }
        )),
        "no XIT trial frame during the carrier Hold: {c:?}"
    );
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "no carrier window was started (Hold): {c:?}"
    );
    let list = s.data().ftx().unwrap();
    assert!(!list.in_flight(), "the scan is paused in Hold, nothing in flight");
    assert!(list.scan_on(), "the armed scan stays armed while paused");
    assert_ne!(toast(&app).as_deref(), Some("Carrier ON"));
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// D2: a carrier ON window overlapping FT4's slot tail (`into_ms >= FT4_END_MS`) keeps the view `tx` set and
/// does not bump `s.seq` on every tick.
#[test]
fn state_rs44_carrier_on_in_ft4_tail_keeps_tx_and_seq() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 4300);
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    // Carrier starts 1000 ms later, at slot offset 5300; its ON window runs 5300..6050.
    for _ in 0..50 {
        now += 20;
        app.tick(now, &live, &s);
    }
    assert_eq!(utc_ms(&app, &s), boundary + 5300);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)), "{c:?}");
    assert!(app_scr(&app).tx, "TX shown at 5300 (before FT4_END_MS 5540)");
    let seq0 = app_scr(&app).seq;
    // 11 ticks in the tail-free part: 5320..5520.
    for _ in 0..11 {
        now += 20;
        app.tick(now, &live, &s);
    }
    assert_eq!(utc_ms(&app, &s), boundary + 5520);
    assert!(app_scr(&app).tx, "TX still shown at 5520");
    assert_eq!(app_scr(&app).seq, seq0, "seq unchanged before FT4_END_MS");
    // From 5540 to 6000 inclusive: 24 ticks overlapping FT4_END_MS, still in the ON window.
    let mut n = 0;
    while utc_ms(&app, &s) < boundary + 6000 {
        now += 20;
        app.tick(now, &live, &s);
        n += 1;
    }
    assert_eq!(n, 24);
    assert_eq!(app_scr(&app).seq, seq0, "seq unchanged in the FT4 tail while the carrier runs");
    assert!(app_scr(&app).tx, "view TX stays set in the FT4 tail while the carrier owns TX");
    let c = drain_cmds(&mut app);
    assert!(!c.contains(&carrier_stop()), "session still active in the ON window: {c:?}");
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// D3+D5: a 1 s Hold waits until the firmware reports `ModeLive::Sat` (no window before the link exists); once
/// the link is up the next tick starts a window, and the historical non-zero `miss` snapshotted at start does not
/// cancel the session.
#[test]
fn state_rs44_carrier_waits_for_sat_link_and_keeps_miss_snapshot() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, _, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    app.sat.here = None; // gate: need place until restored below
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_sat(&mut app);
    let mut live = LiveAll::default(); // firmware not in ModeLive::Sat yet
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    at_next_ft4_slot(&mut app, &s, &live, &mut now, 1000);

    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.sat.here = Some(SAT_HERE); // gate clears at 1 s, but the firmware link is still not in ModeLive::Sat
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "no carrier window before ModeLive::Sat: {c:?}"
    );
    assert_ne!(toast(&app).as_deref(), Some("Carrier ON"), "the Hold waits for the satellite link");
    assert!(s.data().ftx().unwrap().carrier_active(), "the Hold record is retained");

    // The firmware link comes up with a historical non-zero miss counter.
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 0, miss: 5, miss_why: SatTxMiss::None };
    now += 20;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"), "the retained Hold starts once the link is up");
    let c = drain_cmds(&mut app);
    assert!(
        c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "the carrier window starts on the next tick: {c:?}"
    );
    assert!(app_scr(&app).tx);

    // The historical miss=5 was snapshotted at start: the session is not cancelled while it stays 5.
    for _ in 0..10 {
        now += 20;
        app.tick(now, &live, &s);
        let c = drain_cmds(&mut app);
        assert!(!c.contains(&carrier_stop()), "historical miss does not cancel the session: {c:?}");
        assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    }
    assert!(app_scr(&app).tx, "the session is still in its ON window");
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// Accepted D6 behaviour: a pending protocol switch does not block carrier start mid-slot; the carrier runs on
/// the old protocol until the boundary, where apply_pending cancels it.
#[test]
fn state_rs44_carrier_pending_protocol_switch_starts_then_cancels_at_boundary() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 1000);
    let _ = drain_cmds(&mut app);
    // Queue a mode switch to FT8 exactly as the Mode row does, after priming the slot.
    let mut f = app_scr(&app);
    f.set_pending_full(f.mode, f.win, FtxOp::Ft8);
    if let Screen::Ftx(_cur) = app.screen {
        app.screen = Screen::Ftx(f);
    }
    app.set.ftx_proto = FtxProto::Ft8 as u8;
    app.set.ftx_prop = ferrite_core::ftx_qso::FtxProp::Terrestrial.byte();
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Ft8));
    assert!(app_scr(&app).ft4);

    app.key_down(Key::Ptt(PTT_B), now, &s);
    for _ in 0..50 {
        now += 20;
        app.tick(now, &live, &s);
    }
    assert_eq!(utc_ms(&app, &s), boundary + 2000);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let c = drain_cmds(&mut app);
    let start = c
        .iter()
        .position(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0))
        .expect("carrier starts despite pending protocol switch");
    assert!(app_scr(&app).ft4, "old protocol active until the boundary");
    assert!(app_scr(&app).pending_op().is_some(), "switch still pending mid-slot");

    let next = boundary + 7500;
    let mut at_boundary_stop = false;
    while utc_ms(&app, &s) < next + 100 {
        now += 20;
        app.tick(now, &live, &s);
        if utc_ms(&app, &s) == next {
            let c2 = drain_cmds(&mut app);
            at_boundary_stop = c2.contains(&carrier_stop());
        }
    }
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"));
    assert!(at_boundary_stop, "carrier stop emitted at the boundary tick: start idx {start}");
    assert!(!app_scr(&app).ft4, "protocol switch landed");
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// D4: a repeated PTT2 down without an up is the same press: it does not cancel the running session, sends no
/// stop, does not re-record Hold, and does not refresh the session timeout.
#[test]
fn state_rs44_carrier_duplicate_ptt2_down_is_ignored() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    app.settings_mut().tx_timeout = 1; // 30 s
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let session_ms = now;
    let _ = drain_cmds(&mut app);

    now += 50;
    app.key_down(Key::Ptt(PTT_B), now, &s); // duplicate down, no key_up
    let c = drain_cmds(&mut app);
    assert!(!c.contains(&carrier_stop()), "duplicate PTT2 down does not stop the session: {c:?}");
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"), "the session stays up");
    now += 20;
    app.tick(now, &live, &s);
    assert!(app_scr(&app).tx, "still inside the first ON window");
    let c = drain_cmds(&mut app);
    assert!(!c.contains(&carrier_stop()), "no stop after duplicate down: {c:?}");
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "no new window from a re-recorded Hold: {c:?}"
    );

    // 1 s after the duplicate down there is no fresh Hold start (the original session is not re-recorded).
    now = session_ms + 1050;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "duplicate down did not re-record Hold: {c:?}"
    );

    // The timeout still runs from the original start: at session_ms + 30 s the session stops.
    now = session_ms + 30_000;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// C1: once a session is cancelled while PTT2 is still held (here by a firmware refusal), a repeated down
/// without an up is the same press: it neither re-records the Hold nor restarts a carrier window or `Carrier ON`.
#[test]
fn state_rs44_carrier_repeat_down_after_cancel_does_not_rearm() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, mut live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let _ = drain_cmds(&mut app);

    live.tx.refusals = 1;
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
    assert!(!s.data().ftx().unwrap().carrier_active(), "session record cleared");
    assert!(app.keys.is_held(Key::Ptt(PTT_B)), "PTT2 is still physically held");

    // Repeated down while held: no Hold record, no commands, no restart.
    app.key_down(Key::Ptt(PTT_B), now, &s);
    assert!(!s.data().ftx().unwrap().carrier_active(), "repeated down did not re-record Hold");
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "repeated down sends no carrier command: {c:?}");

    for _ in 0..25 {
        now += 50;
        app.tick(now, &live, &s);
        let c = drain_cmds(&mut app);
        assert!(
            !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
            "no new carrier window while held after cancel: {c:?}"
        );
        assert_ne!(toast(&app).as_deref(), Some("Carrier ON"), "no Carrier ON after a cancelled session");
    }
    assert!(!s.data().ftx().unwrap().carrier_active(), "still no Hold after 1.25 s");
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// C1: after a genuine key-up, a fresh PTT2 press can start a new session again.
#[test]
fn state_rs44_carrier_fresh_press_after_cancel_restarts() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, mut live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    live.tx.refusals = 1;
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert!(!app.keys.is_held(Key::Ptt(PTT_B)), "released");

    now += 100;
    app.key_down(Key::Ptt(PTT_B), now, &s);
    assert!(s.data().ftx().unwrap().carrier_active(), "fresh press re-arms the Hold");
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let c = drain_cmds(&mut app);
    assert!(
        c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "a fresh press starts a new window: {c:?}"
    );
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// C2: at 1 s with the link not yet `ModeLive::Sat`, a failing gate refuses immediately with its reason and
/// drops the Hold; restoring the gate (and the link) during the same press does not start a late carrier.
#[test]
fn state_rs44_carrier_hold_gate_failure_refuses_without_waiting_for_link() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, mut live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    app.sat.here = None; // gate: need place
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    put_sat(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    let _ = drain_cmds(&mut app);
    at_next_ft4_slot(&mut app, &s, &live, &mut now, 1000);

    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("need place"), "the gate reason is shown at 1 s");
    assert!(!s.data().ftx().unwrap().carrier_active(), "Hold record cleared on refusal");
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "no carrier window with a failing gate: {c:?}"
    );
    assert!(!app_scr(&app).tx);

    // Restoring the gate and the firmware link while still held must not back-fill a carrier window.
    app.sat.here = Some(SAT_HERE);
    live.mode = ModeLive::Sat { rssi: -100, open: false, tx_done: 0, miss: 0, miss_why: SatTxMiss::None };
    now += 1000;
    app.tick(now, &live, &s);
    for _ in 0..25 {
        now += 50;
        app.tick(now, &live, &s);
    }
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)),
        "no late carrier after the gate recovers this press: {c:?}"
    );
    assert_ne!(toast(&app).as_deref(), Some("Carrier ON"));
    app.key_up(Key::Ptt(PTT_B), now, &s);
}

/// C3 (R11 / I-5): while PTT2 is still held after its session was cancelled, an automatic State reply is
/// blocked (no frame commands); after release the next due slot sends it normally.
#[test]
fn state_rs44_carrier_cancelled_while_held_blocks_auto_tx_until_release() {
    use crate::ftx_sat::SLOPE_UNKNOWN_Q8 as UNKNOWN;
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, mut now) = sat_tx_app();
    app.settings_mut().tx_timeout = 1; // 30 s

    // Land at the start of slot S and arm a State exchange (the reply is due in S+1, so nothing launches yet).
    let slot = utc_ms(&app, &s) / ftx_ft4::FT4_SLOT_MS + 1;
    sat_tick_utc(&mut app, &s, &live, &mut now, slot * ftx_ft4::FT4_SLOT_MS + 500);
    let _ = drain_cmds(&mut app);
    sat_feed_text(&mut app, &s, "BG7NZL K1ABC FN42", slot as u32, 0, 1200, UNKNOWN, UNKNOWN);
    click_heard(&mut app, &mut now, &s, &live, b"BG7NZL K1ABC FN42");
    assert!(s.data().ftx().unwrap().state_qso().is_some(), "the exchange is armed");
    assert!(!s.data().ftx().unwrap().in_flight(), "nothing launched yet");
    let _ = drain_cmds(&mut app);

    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"));
    let _ = drain_cmds(&mut app);

    // Firmware refusal cancels the session while the key is still physically held.
    let mut live = live;
    live.tx.refusals = 1;
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_carrier_stopped(&mut app, &c);
    assert!(!s.data().ftx().unwrap().carrier_active(), "session record cleared");
    assert!(app.keys.is_held(Key::Ptt(PTT_B)), "PTT2 still held");

    // A decoded peer message advances the armed exchange and triggers state_rx -> state_arm -> schedule_tx.
    sat_feed_text(&mut app, &s, "BG7NZL K1ABC R-12", slot as u32, 0, 1200, UNKNOWN, UNKNOWN);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::TxPlan { .. }
                | RadioCmd::SatFtxTx { .. }
                | RadioCmd::FtxTones { .. }
                | RadioCmd::FtxProto(_)
        )),
        "no automatic frame while PTT2 is still held: {c:?}"
    );
    assert!(!s.data().ftx().unwrap().in_flight(), "nothing launched");
    assert!(!app_scr(&app).tx);
    // No frame was queued either: advance to the reply's due slot S+1 while PTT2 is still held and check
    // nothing launches. (`has_pending_or_target()` is always true here because the State QSO is armed, so
    // the due-slot tick is what distinguishes a queued `pending_tx` from a dropped one.)
    sat_tick_utc(&mut app, &s, &live, &mut now, (slot + 1) * ftx_ft4::FT4_SLOT_MS + 100);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(
            x,
            RadioCmd::TxPlan { .. }
                | RadioCmd::SatFtxTx { .. }
                | RadioCmd::FtxTones { .. }
                | RadioCmd::FtxProto(_)
        )),
        "no automatic frame at the due slot while PTT2 is still held: {c:?}"
    );
    assert!(!s.data().ftx().unwrap().in_flight(), "nothing launched at the due slot");
    assert!(!app_scr(&app).tx);

    // Release and reach the next due slot for the armed reply: automatic TX resumes.
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert!(!app.keys.is_held(Key::Ptt(PTT_B)), "released");
    let _ = drain_cmds(&mut app);
    sat_tick_utc(&mut app, &s, &live, &mut now, (slot + 3) * ftx_ft4::FT4_SLOT_MS + 100);
    let c = drain_cmds(&mut app);
    assert!(
        c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0)),
        "automatic TX resumes after release: {c:?}"
    );
    assert!(app_scr(&app).tx && s.data().ftx().unwrap().in_flight(), "the reply frame launched");
    let _ = drain_cmds(&mut app);
}


// ---- FTX log write hooks (RX hit filter and TX state machine) ----

struct LogData<'a> {
    s: &'a Sample,
    jobs: core::cell::RefCell<Vec<[u8; ferrite_core::ftxlog::JOB]>>,
    lost: core::cell::Cell<u32>,
    refuse: core::cell::Cell<bool>,
}

impl<'a> LogData<'a> {
    fn new(s: &'a Sample) -> Self {
        Self {
            s,
            jobs: core::cell::RefCell::new(Vec::new()),
            lost: core::cell::Cell::new(0),
            refuse: core::cell::Cell::new(false),
        }
    }

    fn count(&self) -> usize {
        self.jobs.borrow().len()
    }

    fn logs(&self) -> Vec<ferrite_core::ftxlog::FtxLog> {
        self.jobs
            .borrow()
            .iter()
            .map(|j| ferrite_core::ftxlog::decode_job(j).expect("a 43-byte job"))
            .collect()
    }

    fn lost(&self) -> u32 {
        self.lost.get()
    }
}

impl crate::data::Data for LogData<'_> {
    fn ftx(&self) -> Option<&crate::ftx::FtxLive> {
        Some(&self.s.ftx)
    }
    fn ftx_log_submit(&self, job: [u8; ferrite_core::ftxlog::JOB]) -> bool {
        if self.refuse.get() {
            return false;
        }
        self.jobs.borrow_mut().push(job);
        true
    }
    fn ftx_log_lost_inc(&self) {
        self.lost.set(self.lost.get().wrapping_add(1));
    }
    fn ftx_log_lost(&self) -> u32 {
        self.lost.get()
    }
    fn request(&self, op: crate::data::Op) -> bool {
        <Sample as crate::data::Data>::request(self.s, op)
    }
}

impl crate::chan::ChannelStore for LogData<'_> {
    fn zones(&self) -> crate::chan::ZoneId {
        self.s.zones()
    }
    fn zone_name(&self, zone: crate::chan::ZoneId) -> Option<crate::chan::Name> {
        self.s.zone_name(zone)
    }
    fn zone_len(&self, zone: crate::chan::ZoneId) -> u16 {
        self.s.zone_len(zone)
    }
    fn zone_at(&self, zone: crate::chan::ZoneId, i: u16) -> Option<crate::chan::Channel> {
        self.s.zone_at(zone, i)
    }
    fn count(&self) -> u16 {
        self.s.count()
    }
    fn data(&self) -> &dyn crate::data::Data {
        self
    }
}

fn feed_log(app: &mut crate::App, data: &LogData<'_>, text: &str, slot: u32, hz: u16, snr: i8) {
    let p = ftx::pack_ftx(text).expect("encode");
    app.ftx_heard(data, &p, hz * 10, snr, 6, 0, slot);
}

#[test]
fn ftx_log_hit_matches_call_and_cq_case_insensitively() {
    assert!(ftx::ftx_log_hit(b"BG7NZL K1ABC FN42", b"BG7NZL"));
    assert!(ftx::ftx_log_hit(b"bg7nzl k1abc fn42", b"BG7NZL"), "call case-insensitive in text");
    assert!(ftx::ftx_log_hit(b"BG7NZL K1ABC FN42", b"bg7nzl"), "call case-insensitive in setting");
    assert!(ftx::ftx_log_hit(b"CQ K1ABC FN42", b"BG7NZL"));
    assert!(ftx::ftx_log_hit(b"CQ DX K1ABC FN42", b"BG7NZL"));
    assert!(ftx::ftx_log_hit(b"cq dx k1abc fn42", b"BG7NZL"), "lowercase CQ prefix");
    assert!(ftx::ftx_log_hit(b"CQ1ABC W2XYZ FN42", b"BG7NZL"), "a call starting with CQ still has the prefix");
    assert!(ftx::ftx_log_hit(b"BG7NZL K1ABC FN42", b"BG7NZL-9"), "-N base call");
    assert!(ftx::ftx_log_hit(b"BG7NZL-9 K1ABC FN42", b"BG7NZL-9"), "-N full call");
    assert!(ftx::ftx_log_hit(b"BG7NZL K1ABC FN42", b"BG7NZL/P"), "/x base call");
    assert!(ftx::ftx_log_hit(b"BG7NZL/P K1ABC FN42", b"BG7NZL/P"), "/x full call");
    assert!(!ftx::ftx_log_hit(b"K1ABC W2XYZ FN42", b"BG7NZL"), "other stations' QSO");
    assert!(!ftx::ftx_log_hit(b"BG7NZL K1ABC FN42", b""), "no callsign: no call class");
    assert!(!ftx::ftx_log_hit(b"K1ABC W2XYZ FN42", b""), "no callsign: no call class");
}

#[test]
fn rx_log_hook_logs_new_hits_once_and_not_duplicates() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    app.set_callsign(b"BG7NZL");
    let data = LogData::new(&s);
    let slot = 1_800_000_000u32 / 15;
    feed_log(&mut app, &data, "K1ABC W2XYZ -10", slot, 1500, -8);
    assert_eq!(data.count(), 0, "someone else's QSO neither hits nor logs");
    feed_log(&mut app, &data, "BG7NZL K1ABC -10", slot + 1, 1500, -8);
    assert_eq!(data.count(), 1, "my call in the text hits");
    feed_log(&mut app, &data, "CQ DX K1ABC FN42", slot + 2, 1500, -8);
    assert_eq!(data.count(), 2, "CQ DX is a CQ hit");
    feed_log(&mut app, &data, "CQ BG7NZL OL63", slot + 3, 1500, -8);
    assert_eq!(data.count(), 3, "CQ and my call together log one record");
    feed_log(&mut app, &data, "CQ BG7NZL OL63", slot + 4, 1500, -8);
    assert_eq!(data.count(), 4);

    // Same slot, same payload: a stronger duplicate or an ignored one never logs again.
    feed_log(&mut app, &data, "BG7NZL K1ABC FN42", slot + 5, 1500, -12);
    assert_eq!(data.count(), 5);
    feed_log(&mut app, &data, "BG7NZL K1ABC FN42", slot + 5, 1500, -4);
    assert_eq!(data.count(), 5, "Stronger duplicate does not log");
    feed_log(&mut app, &data, "BG7NZL K1ABC FN42", slot + 5, 1500, -15);
    assert_eq!(data.count(), 5, "Ignored duplicate does not log");

    // Same slot, same CQ-only text, repeated (stronger and weaker): one record.
    feed_log(&mut app, &data, "CQ K1ABC FN42", slot + 6, 1500, -12);
    assert_eq!(data.count(), 6);
    feed_log(&mut app, &data, "CQ K1ABC FN42", slot + 6, 1500, -4);
    assert_eq!(data.count(), 6, "Stronger duplicate CQ does not log");
    feed_log(&mut app, &data, "CQ K1ABC FN42", slot + 6, 1500, -15);
    assert_eq!(data.count(), 6, "Ignored duplicate CQ does not log");
}

#[test]
fn rx_log_hook_uses_setting_callsign_and_suffix_base() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    app.set_callsign(b"BG7NZL-9");
    let data = LogData::new(&s);
    let slot = 1_800_000_000u32 / 15;
    feed_log(&mut app, &data, "BG7NZL K1ABC FN42", slot, 1500, -8);
    assert_eq!(data.count(), 1, "-N setting matches through its base");

    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    app.set_callsign(b"BG7NZL/P");
    let data = LogData::new(&s);
    feed_log(&mut app, &data, "BG7NZL K1ABC FN42", slot, 1500, -8);
    assert_eq!(data.count(), 1, "/x setting matches through canonize_call");

    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    app.set_callsign(b"");
    let data = LogData::new(&s);
    feed_log(&mut app, &data, "BG7NZL K1ABC FN42", slot, 1500, -8);
    assert_eq!(data.count(), 0, "empty setting has no call hit");
    feed_log(&mut app, &data, "CQ K1ABC FN42", slot + 1, 1500, -8);
    assert_eq!(data.count(), 1, "CQ still hits with no callsign");
}

#[test]
fn rx_log_record_fields_match_rx_convention() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    app.set_callsign(b"BG7NZL");
    let data = LogData::new(&s);
    let slot = 1_800_000_000u32 / 15 + 3;
    feed_log(&mut app, &data, "BG7NZL K1ABC FN42", slot, 1500, -8);
    let log = data.logs()[0];
    assert_eq!(log.utc_slot, slot * 2, "FT8 maps its 15 s slot to the 7.5 s UTC slot");
    assert!(log.is_rx);
    assert_eq!(log.mode, ferrite_core::ftxlog::MODE_FT8);
    assert_eq!(log.freq, 14_074_000, "ground dial in Hz");
    assert_eq!(log.dt, i16::from(ftx::dt_tenths(6, 0)) * 100 + 500);
    assert_eq!(log.offset, 1500);
    assert_eq!(log.text.as_bytes(), b"BG7NZL K1ABC FN42");

    // FT4: raw 7.5 s slot, its dial and dt bias.
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    app.set_callsign(b"BG7NZL");
    put_ft4_band(&mut app, 7);
    let data = LogData::new(&s);
    let slot = 1_800_000_000u32 / 7_500 + 5;
    let rxfreq = ftx::rx_freq(&app_scr(&app)) * 10;
    feed_log(&mut app, &data, "CQ K1ABC FN42", slot, 1200, -8);
    let log = data.logs()[0];
    assert_eq!(log.utc_slot, slot, "FT4 keeps its 7.5 s slot");
    assert_eq!(log.mode, ferrite_core::ftxlog::MODE_FT4);
    assert_eq!(log.freq, rxfreq);
    assert_eq!(log.dt, i16::from(ftx::dt_tenths(6, -ftx::FT4_DT_BIAS_MS)) * 100 + 500);
    assert_eq!(log.offset, 1200);
    assert_eq!(log.text.as_bytes(), b"CQ K1ABC FN42");
}

#[test]
fn rx_log_queue_full_counts_one_lost_and_decoding_continues() {
    let (mut app, s, _live, _now) = ground_ftx_clocked(1_800_000_000);
    app.set_callsign(b"BG7NZL");
    let data = LogData::new(&s);
    data.refuse.set(true);
    let slot = 1_800_000_000u32 / 15;
    feed_log(&mut app, &data, "CQ K1ABC FN42", slot, 1500, -8);
    assert_eq!(data.lost(), 1, "refused submit counts one lost at once");
    assert_eq!(data.count(), 0);
    assert!(heard_index(s.data().ftx().unwrap(), b"CQ K1ABC FN42").is_some(), "the decoder still listed the row");

    feed_log(&mut app, &data, "K1ABC W2XYZ -10", slot + 1, 1500, -8);
    assert_eq!(data.lost(), 1, "a non-hit decode touches neither queue nor lost counter");
    assert!(heard_index(s.data().ftx().unwrap(), b"K1ABC W2XYZ -10").is_some());

    data.refuse.set(false);
    feed_log(&mut app, &data, "BG7NZL K1ABC R-12", slot + 2, 1500, -8);
    assert_eq!(data.lost(), 1);
    assert_eq!(data.count(), 1);
    let log = data.logs()[0];
    assert_eq!(log.text.as_bytes(), b"BG7NZL K1ABC R-12");
    assert!(heard_index(s.data().ftx().unwrap(), b"BG7NZL K1ABC R-12").is_some());
}

/// FR-10 / T8: a queued frame keeps only its target slot through a large UTC adjustment before launch. The
/// actual launch re-reads one fresh UTC snapshot; its elapsed, in-flight slot and TX log identity all come from
/// that snapshot, never the enqueue-time clock.
#[test]
fn queued_frame_launch_uses_fresh_utc_snapshot_after_large_adjustment() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    // Late in the current slot (past FT8's 5 s start window): queue a reply for a future slot; nothing launches.
    let slot = utc_ms(&app, &s) / 15_000;
    jump_utc(&app, &s, &mut now, slot * 15_000 + 6_000);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    let resp = |tx_odd| ferrite_core::ftx_qso::TxResponse {
        tx_odd,
        tx_msg: ferrite_core::ftx_qso::StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: ferrite_core::ftx_qso::StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: false,
    };
    ftx::schedule_tx(&mut app, s.data(), resp((slot & 1) != 0), false);
    let list = s.data().ftx().unwrap();
    assert!(!list.in_flight(), "nothing launched in the late window");
    assert!(list.has_pending_or_target(), "the reply is queued");
    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "enqueue sent no frame: {c:?}");

    // Huge UTC adjustment before the queued slot: its target is stale and it must not launch or mislog.
    let far_slot = slot + 3600;
    jump_utc(&app, &s, &mut now, far_slot * 15_000 + 2_000);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(no_ftx_frame(&c), "a stale queued frame did not launch at the adjusted clock: {c:?}");
    assert!(!list.in_flight(), "no frame in flight after the stale target was dropped");
    assert!(!list.has_pending_or_target(), "the stale pending target was dropped");

    // Queue again at the adjusted clock late in its slot, then adjust to its target slot with a different
    // elapsed: the launch takes the fresh snapshot's elapsed and slot consistently for command, flight and log.
    jump_utc(&app, &s, &mut now, far_slot * 15_000 + 6_000);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    let s_now = far_slot;
    ftx::schedule_tx(&mut app, s.data(), resp((s_now & 1) != 0), false);
    assert!(!list.in_flight() && list.has_pending_or_target(), "second frame queued");
    let target_slot = s_now + 2;
    jump_utc(&app, &s, &mut now, target_slot * 15_000 + 2_000);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    let elapsed = c.iter().find_map(|x| match x {
        RadioCmd::FtxTx { elapsed_ms, .. } => Some(*elapsed_ms),
        _ => None,
    });
    assert_eq!(elapsed, Some(2_000), "launch uses the fresh snapshot's elapsed: {c:?}");
    assert!(app_scr(&app).tx && list.in_flight(), "the due frame launched");
    let mut live = live;
    live.tx.keyed = true;
    let data = LogData::new(&s);
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "the keyed launch logs once");
    assert_eq!(data.logs()[0].utc_slot, target_slot as u32 * 2, "the log keeps the fresh launch slot, not the stale one");
}

/// Ground FT8 screen on 10 m at +1.2 s into a fresh slot, ready to launch a CQ immediately.
fn ground_tx_log_app() -> (crate::App, Sample, LiveAll, u32) {
    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // Stateless CQ launch
    app.set_callsign(b"BG7NZL");
    app.set.ftx_grid = crate::settings::Text(*b"OL63\0\0");
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll {
        mode: ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 },
        ..Default::default()
    };
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    tick_app(&mut app, &mut now, &live, &s, 50);
    app.sat_clock(Some(1_800_000_000), false, None);
    tick_app(&mut app, &mut now, &live, &s, 50);
    for _ in 0..4 {
        app.knob(1, now, &s);
        now += 50;
        tick_app(&mut app, &mut now, &live, &s, 0);
    }
    let cur = utc_ms(&app, &s);
    let target = (cur / 15_000 + 1) * 15_000 + 1_200;
    jump_utc(&app, &s, &mut now, target);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    (app, s, live, now)
}

fn launch_cq(app: &mut crate::App, data: &LogData<'_>, now: u32) {
    app.key_down(Key::Ptt(PTT_A), now, data);
    app.key_up(Key::Ptt(PTT_A), now + 40, data);
    let _ = drain_cmds(app);
}

#[test]
fn tx_log_waits_for_keyed_writes_one_record_and_finishes_cleanly() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    let launch_slot = (utc_ms(&app, &s) / 15_000) as u32;
    launch_cq(&mut app, &data, now);
    assert!(s.data().ftx().unwrap().in_flight(), "CQ frame launched");
    let mut live = live;

    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0, "not keyed yet: no record");
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "keyed frame logs once");
    assert_eq!(data.lost(), 0);
    let log = data.logs()[0];
    assert_eq!(log.utc_slot, launch_slot * 2, "the rebuilt slot matches the launch cur_slot");
    assert!(!log.is_rx);
    assert_eq!(log.mode, ferrite_core::ftxlog::MODE_FT8);
    assert_eq!(log.freq, 28_074_000);
    assert_eq!(log.dt, 500);
    assert_eq!(log.offset, 1500);
    assert_eq!(log.text.as_bytes(), b"CQ BG7NZL OL63");

    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "still one record on later rounds");

    live.mode = ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    now += 100;
    app.tick(now, &live, &data);
    assert!(!s.data().ftx().unwrap().in_flight(), "tx_done cleared the frame");
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1);
    assert_eq!(data.lost(), 0, "a submitted frame leaves cleanly");
}

#[test]
fn tx_log_cancel_after_submit_keeps_record_without_loss() {
    let (mut app, s, live, now) = ground_tx_log_app();
    let data = LogData::new(&s);
    launch_cq(&mut app, &data, now);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1);
    app.key_down(Key::Exit, now + 100, &data);
    app.key_up(Key::Exit, now + 140, &data);
    let _ = drain_cmds(&mut app);
    assert!(!s.data().ftx().unwrap().in_flight(), "cancelled frame left flight");
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "the already-written record stays");
    assert_eq!(data.lost(), 0, "a submitted frame is not counted lost");
}

#[test]
fn tx_log_radio_refusal_never_keyed_logs_nothing_and_counts_nothing() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    launch_cq(&mut app, &data, now);
    assert!(s.data().ftx().unwrap().in_flight());
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0);
    assert_eq!(data.lost(), 0);
    // The Radio refused: no tx_done; the next slot abandons the in-flight snapshot without keying.
    let cur = utc_ms(&app, &s);
    let target = (cur / 15_000 + 1) * 15_000 + 1_000;
    jump_utc(&app, &s, &mut now, target);
    app.tick(now, &live, &data);
    assert!(!s.data().ftx().unwrap().in_flight(), "slot pass abandoned the refused frame");
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0);
    assert_eq!(data.lost(), 0, "a frame that never keyed has no record and no loss");
}

#[test]
fn tx_log_queue_full_all_frame_counts_lost_once_at_frame_end() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    data.refuse.set(true);
    launch_cq(&mut app, &data, now);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0);
    assert_eq!(data.lost(), 0, "a refused submit is retried, not counted during the frame");

    live.mode = ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    now += 100;
    app.tick(now, &live, &data);
    assert!(!s.data().ftx().unwrap().in_flight());
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.lost(), 1, "the unsent record is counted once at frame end");
    assert_eq!(data.count(), 0);
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.lost(), 1, "no second loss on later rounds");
}

#[test]
fn tx_log_keyed_without_in_flight_does_not_log() {
    let (app, s, live, _now) = ground_tx_log_app();
    let data = LogData::new(&s);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0, "no FTX frame in flight: keyed carrier/voice is not logged");
    assert_eq!(data.lost(), 0);
}

#[test]
fn tx_log_next_launch_counts_previous_keyed_unsubmitted_once() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    data.refuse.set(true);
    launch_cq(&mut app, &data, now);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0);
    assert_eq!(data.lost(), 0);

    // Cancel clears `in_flight` before the UI hook sees the empty frame; the next launch must resolve it.
    app.key_down(Key::Exit, now + 100, &data);
    app.key_up(Key::Exit, now + 140, &data);
    let _ = drain_cmds(&mut app);
    assert!(!s.data().ftx().unwrap().in_flight());
    let cur = utc_ms(&app, &s);
    let target = (cur / 15_000 + 1) * 15_000 + 1_200;
    jump_utc(&app, &s, &mut now, target);
    app.tick(now, &live, &data);
    let _ = drain_cmds(&mut app);

    data.refuse.set(false);
    launch_cq(&mut app, &data, now);
    assert!(s.data().ftx().unwrap().in_flight());
    assert_eq!(data.lost(), 1, "the launch path counts the previous keyed-unsubmitted frame once");
    assert_eq!(data.count(), 0);
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "the new frame logs normally");
    assert_eq!(data.lost(), 1);
}

#[test]
fn tx_log_satellite_scan_frame_logs_after_keyed() {
    let (mut app, s, live, _now) = sat_ft4_at_offset(200);
    app.set.ftx_rs44_xit = -30;
    app.set.ftx_tx_hz = 1500;
    let data = LogData::new(&s);
    ftx::start_xit_scan(app_scr(&app), &mut app, &data);
    let _ = drain_cmds(&mut app);
    assert!(s.data().ftx().unwrap().scan_on());
    assert!(s.data().ftx().unwrap().in_flight(), "XIT trial launched");
    let mut live = live;

    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0, "not keyed yet");
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "a keyed scan frame is logged");
    let log = data.logs()[0];
    let slot = ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    assert_eq!(log.utc_slot, slot);
    assert!(!log.is_rx);
    assert_eq!(log.mode, ferrite_core::ftxlog::MODE_FT4);
    let dial = ftx::sat_dial(&app, &app_scr(&app)).expect("satellite dial");
    assert_eq!(log.freq, dial * 10);
    assert_eq!(log.dt, 500);
    assert_eq!(log.offset, 1500);
    assert_eq!(log.text.as_bytes(), b"BG7NZL TEST");
}

/// Put a non-FTX screen up and clear the back stack, so `ftx::view(app)` is `None`.
fn hide_ftx_screen(app: &mut crate::App) {
    app.screen = Screen::Home;
    app.back.fill(None);
    assert!(ftx::view(app).is_none(), "FTX screen is neither current nor on the back stack");
}

#[test]
fn tx_log_hidden_ftx_screen_still_writes_launch_captured_record() {
    let (mut app, s, live, now) = ground_tx_log_app();
    let data = LogData::new(&s);
    launch_cq(&mut app, &data, now);
    let slot = (utc_ms(&app, &s) / 15_000) as u32;
    hide_ftx_screen(&mut app);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "the keyed frame logs even with the FTX screen gone");
    assert_eq!(data.lost(), 0);
    let log = data.logs()[0];
    assert_eq!(log.utc_slot, slot * 2);
    assert!(!log.is_rx);
    assert_eq!(log.mode, ferrite_core::ftxlog::MODE_FT8);
    assert_eq!(log.freq, 28_074_000, "the launch-time ground dial was captured");
    assert_eq!(log.dt, 500);
    assert_eq!(log.offset, 1500);
    assert_eq!(log.text.as_bytes(), b"CQ BG7NZL OL63");
}

#[test]
fn tx_log_hidden_ftx_screen_keeps_captured_ft4_and_satellite_freq() {
    let (mut app, s, live, _now) = sat_ft4_at_offset(200);
    app.set.ftx_rs44_xit = -30;
    app.set.ftx_tx_hz = 1500;
    let data = LogData::new(&s);
    ftx::start_xit_scan(app_scr(&app), &mut app, &data);
    let _ = drain_cmds(&mut app);
    let dial = ftx::sat_dial(&app, &app_scr(&app)).expect("satellite dial");
    let slot = ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u32;
    hide_ftx_screen(&mut app);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1, "the keyed FT4 scan frame logs with the FTX screen gone");
    let log = data.logs()[0];
    assert_eq!(log.utc_slot, slot, "FT4 keeps its raw 7.5 s slot");
    assert_eq!(log.mode, ferrite_core::ftxlog::MODE_FT4, "the launch-time FT4 protocol was captured");
    assert_eq!(log.freq, dial * 10, "the launch-time satellite dial was captured");
    assert_eq!(log.text.as_bytes(), b"BG7NZL TEST");
}

#[test]
fn tx_log_captures_launch_slot_across_boundary_after_queue_full() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    data.refuse.set(true);
    launch_cq(&mut app, &data, now);
    let slot = (utc_ms(&app, &s) / 15_000) as u32;
    hide_ftx_screen(&mut app);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!((data.count(), data.lost()), (0, 0), "keyed but refused in the launch slot");

    // Advance the real clock (`app.now()`, not just the test's `now`) past the slot boundary.
    let cur = utc_ms(&app, &s);
    let target = (cur / 15_000 + 1) * 15_000 + 500;
    let before = app.now();
    jump_utc(&app, &s, &mut now, target);
    let n = app.now().wrapping_add(now.wrapping_sub(before));
    app.set_now(n);
    assert_eq!(utc_ms(&app, &s) / 15_000, u64::from(slot + 1), "clock crossed into the next slot");

    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0, "still refused in the next slot");
    data.refuse.set(false);
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1);
    assert_eq!(data.lost(), 0);
    let log = data.logs()[0];
    assert_eq!(log.utc_slot, slot * 2, "the record keeps the launch slot, not the next slot");
}

#[test]
fn tx_log_captures_launch_slot_across_boundary_ft4() {
    let (mut app, s, live, mut now) = ground_ft4_tx_app();
    ftx::set_qso_mode(&mut app, s.data(), crate::settings::QsoMode::Stateless);
    let cur = utc_ms(&app, &s);
    let slot = (cur / 7_500 + 1) & !1;
    let slot = if slot * 7_500 <= cur { slot + 2 } else { slot };
    let boundary = slot * 7_500;
    jump_utc(&app, &s, &mut now, boundary + 200);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let _ = drain_cmds(&mut app);
    let data = LogData::new(&s);
    data.refuse.set(true);
    launch_cq(&mut app, &data, now);
    assert!(s.data().ftx().unwrap().in_flight(), "FT4 CQ frame launched");
    assert_eq!(ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u64, slot, "launched in the planned 7.5 s slot");
    hide_ftx_screen(&mut app);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!((data.count(), data.lost()), (0, 0), "keyed but refused in the launch slot");

    // Advance the real clock past the next 7.5 s slot boundary.
    let cur = utc_ms(&app, &s);
    let next = (cur / 7_500 + 1) * 7_500 + 500;
    let before = app.now();
    jump_utc(&app, &s, &mut now, next);
    let n = app.now().wrapping_add(now.wrapping_sub(before));
    app.set_now(n);
    assert_eq!(
        ftx_ft4::slot_phase(utc_ms(&app, &s)).slot as u64,
        slot + 1,
        "clock crossed into the next 7.5 s slot"
    );

    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0, "still refused in the next slot");
    data.refuse.set(false);
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1);
    assert_eq!(data.lost(), 0);
    let log = data.logs()[0];
    assert_eq!(log.utc_slot, slot as u32, "FT4 keeps its raw launch slot, not the next one");
    assert_eq!(log.mode, ferrite_core::ftxlog::MODE_FT4);
}

#[test]
fn tx_log_hidden_ftx_screen_queue_full_counts_lost_once_at_frame_end() {
    let (mut app, s, live, now) = ground_tx_log_app();
    let data = LogData::new(&s);
    data.refuse.set(true);
    launch_cq(&mut app, &data, now);
    hide_ftx_screen(&mut app);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0);
    assert_eq!(data.lost(), 0, "a refused submit is retried without counting during the frame");
    // With no FTX screen visible, the slot tick does not process tx_done; end the frame at the clear point.
    assert!(s.data().ftx().unwrap().abandon_in_flight());
    assert!(!s.data().ftx().unwrap().in_flight());
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.lost(), 1, "the unsent keyed record is counted once at frame end");
    assert_eq!(data.count(), 0);
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.lost(), 1, "no second loss on later rounds");
}


/// Hold `k` for `ms` on a LogData store (a tick every 10 ms), then release and tick once.
fn hold_log(app: &mut crate::App, data: &LogData<'_>, live: &LiveAll, now: &mut u32, k: Key, ms: u32) {
    app.key_down(k, *now, data);
    let end = *now + ms;
    while *now < end {
        *now += 10;
        app.tick(*now, live, data);
    }
    app.key_up(k, *now, data);
    *now += 50;
    app.tick(*now, live, data);
}

#[test]
fn tx_log_stop_mode_unkeyed_frame_clears_without_record_or_loss() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    launch_cq(&mut app, &data, now);
    assert!(s.data().ftx().unwrap().in_flight(), "CQ frame launched");
    // Hold BACK: go_home -> reconcile_mode -> stop_mode(Mode::Ftx) sends FtxRx{0}, leaving in_flight in place.
    hold_log(&mut app, &data, &live, &mut now, Key::Exit, 800);
    assert!(matches!(app.screen(), Screen::Home), "FTX screen left");
    assert!(s.data().ftx().unwrap().in_flight(), "the mode stop does not clear in_flight");
    // A later voice PTT elsewhere sets global live.tx.keyed; this never-keyed frame must stay unlogged.
    let mut live = live;
    live.tx.keyed = true;
    for _ in 0..3 {
        ftx::tx_log_tick(&app, &live, &data);
    }
    assert_eq!(data.count(), 0);
    assert_eq!(data.lost(), 0, "a frame that never keyed is neither logged nor lost");
}

#[test]
fn tx_log_stop_mode_keyed_queue_full_counts_lost_once() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    data.refuse.set(true);
    launch_cq(&mut app, &data, now);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 0);
    assert_eq!(data.lost(), 0, "still retrying while the frame is in flight");
    hold_log(&mut app, &data, &live, &mut now, Key::Exit, 800);
    assert_eq!(data.lost(), 1, "stopping FTX mode gives KEYED one submit attempt, then one loss");
    for _ in 0..3 {
        ftx::tx_log_tick(&app, &live, &data);
    }
    assert_eq!(data.lost(), 1, "settled once");
    assert_eq!(data.count(), 0);
}

#[test]
fn tx_log_stop_mode_keyed_submitted_stays_clean() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    launch_cq(&mut app, &data, now);
    let mut live = live;
    live.tx.keyed = true;
    ftx::tx_log_tick(&app, &live, &data);
    assert_eq!(data.count(), 1);
    hold_log(&mut app, &data, &live, &mut now, Key::Exit, 800);
    assert_eq!(data.count(), 1);
    assert_eq!(data.lost(), 0, "a submitted frame is not counted lost on stop");
    for _ in 0..3 {
        ftx::tx_log_tick(&app, &live, &data);
    }
    assert_eq!(data.count(), 1);
    assert_eq!(data.lost(), 0);
}


// ---- PIN-11: FTX/RS-44 temporary transmit state stops behind the power-on PIN ----

fn pin_ftx_back(app: &mut crate::App) {
    app.back[0] = Some(Screen::Pin(crate::screens::pin::Pin::power_on()));
    assert!(app.pin_locked());
}

fn unpin_ftx_back(app: &mut crate::App) {
    app.back[0] = None;
    assert!(!app.pin_locked());
}

fn any_ftx_tx_start(c: &[RadioCmd]) -> bool {
    c.iter().any(|x| {
        matches!(
            x,
            RadioCmd::FtxTx { audio_hz, .. } if *audio_hz != 0
        ) || matches!(
            x,
            RadioCmd::SatFtxTx { audio_hz, .. } if *audio_hz != 0
        ) || matches!(x, RadioCmd::TxPlan { .. } | RadioCmd::FtxTones { .. } | RadioCmd::FtxProto(_))
    })
}

/// PIN-11: a ground frame in flight is cancelled once at the next slot tick, its view TX cleared, and it does not
/// resume on unlock.
#[test]
fn pin_stops_ground_in_flight_once_and_unlock_does_not_resume() {
    let (mut app, s, live, mut now) = ground_tx_log_app();
    let data = LogData::new(&s);
    launch_cq(&mut app, &data, now);
    let list = s.data().ftx().unwrap();
    assert!(app_scr(&app).tx && list.in_flight(), "ground CQ is on air");
    let _ = drain_cmds(&mut app);

    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_eq!(
        c.iter().filter(|x| matches!(x, RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 })).count(),
        1,
        "one FtxTx cancel, not repeated: {c:?}"
    );
    assert!(!any_ftx_tx_start(&c), "no start survives the PIN tick: {c:?}");
    assert!(!list.in_flight(), "in-flight cleared");
    assert!(!list.has_pending_or_target(), "CQ/exchange cleared");
    assert_eq!(list.cq_state().0, CqState::Off);
    assert!(!app_scr(&app).tx, "view TX cleared");

    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. } | RadioCmd::SatFtxTx { .. } | RadioCmd::TxPlan { .. })), "quiet while the PIN stays up: {c:?}");

    unpin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!any_ftx_tx_start(&c) && !c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. } | RadioCmd::SatFtxTx { .. })), "unlock does not resume the old CQ: {c:?}");
    assert!(!list.in_flight() && !list.has_pending_or_target() && !app_scr(&app).tx);
}

/// PIN-11: a ground frame only queued for a later slot, and a view TX bit with nothing in flight, are both
/// cleared by the PIN; no key-up command is emitted for a frame that never keyed.
#[test]
fn pin_stops_ground_pending_and_view_tx_without_resuming() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};

    let (mut app, s, live, mut now) = ground_tx_log_app();
    let cur = (utc_ms(&app, &s) / 15_000) as u32;
    let resp = TxResponse {
        tx_odd: (cur & 1) == 0, // opposite parity: queued for the next slot, not launched now
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, &s, resp, false);
    let list = s.data().ftx().unwrap();
    assert!(list.has_pending_or_target() && !list.in_flight() && !app_scr(&app).tx, "queued, not on air");
    let _ = drain_cmds(&mut app);

    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::FtxTx { .. })), "nothing keyed, no cancel command: {c:?}");
    assert!(!list.has_pending_or_target() && !list.in_flight(), "pending/target cleared");
    assert_eq!(list.cq_state().0, CqState::Off);

    // A bare view TX bit (no in-flight frame) is cleared and cancelled once.
    if let Screen::Ftx(f) = app.screen {
        app.screen = Screen::Ftx(Ftx { tx: true, ..f });
    }
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|x| matches!(x, RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 })), "view TX cancelled: {c:?}");
    assert!(!app_scr(&app).tx, "view TX cleared");

    unpin_ftx_back(&mut app);
    let target = (u64::from(cur) + 1) * 15_000 + 1_200;
    jump_utc(&app, &s, &mut now, target);
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!any_ftx_tx_start(&c), "the old pending frame does not launch after unlock: {c:?}");
    assert!(!list.has_pending_or_target() && !list.in_flight() && !app_scr(&app).tx);
}

/// PIN-11: a satellite frame in flight and a satellite pending frame are stopped by the existing leave order:
/// one SatFtxTx cancel, the downlink stopped, the owner released, and unlock does not resume either.
#[test]
fn pin_stops_sat_in_flight_and_pending_and_unlock_does_not_resume() {
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};

    let (mut app, s, live, mut now) = sat_rr73_in_flight();
    let list = s.data().ftx().unwrap();
    assert!(list.in_flight() && list.has_pending_or_target(), "RR73 in flight and exchange armed");
    let _ = drain_cmds(&mut app);
    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_eq!(
        c.iter().filter(|x| matches!(x, RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 })).count(),
        1,
        "one satellite cancel: {c:?}"
    );
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "downlink stopped: {c:?}");
    assert!(!any_ftx_tx_start(&c), "nothing new launched: {c:?}");
    assert!(!list.in_flight() && !list.has_pending_or_target(), "in-flight and armed state cleared");
    assert!(list.state_qso().is_none(), "QSO cleared");
    assert_eq!(list.sat_owner(), ftx::SAT_OWNER_NONE);
    assert!(!app_scr(&app).tx);
    unpin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!any_ftx_tx_start(&c), "unlock does not resume the old satellite frame: {c:?}");
    assert!(!list.in_flight() && !list.has_pending_or_target() && list.state_qso().is_none());

    // Pending only (nothing in flight yet): the PIN cancels the queued frame and stops the downlink too.
    let (mut app, s, live, mut now) = sat_tx_app();
    let p = ftx_ft4::slot_phase(utc_ms(&app, &s));
    let target = p.slot + 1;
    let resp = TxResponse {
        tx_odd: (target & 1) != 0,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    let list = s.data().ftx().unwrap();
    assert!(list.has_pending_or_target() && !list.in_flight(), "queued for the next slot");
    let _ = drain_cmds(&mut app);
    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 }), "pending satellite frame cancelled: {c:?}");
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert!(!list.has_pending_or_target() && !list.in_flight() && list.state_qso().is_none());
    assert_eq!(list.sat_owner(), ftx::SAT_OWNER_NONE);
    assert!(!app_scr(&app).tx);
    unpin_ftx_back(&mut app);
    let target_ms = u64::from(target) * ftx_ft4::FT4_SLOT_MS + 600;
    jump_utc(&app, &s, &mut now, target_ms);
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!any_ftx_tx_start(&c), "the old satellite pending frame does not launch after unlock: {c:?}");
    assert!(!list.has_pending_or_target() && !list.in_flight() && !app_scr(&app).tx);
}

/// PIN-11: an armed XIT scan with no pending/in-flight/target clears and restores its saved XIT; a launched XIT
/// trial is cancelled once, its scan cleared and XIT restored; neither resumes after unlock.
#[test]
fn pin_stops_armed_and_active_xit_scan_and_restores_xit() {
    // Armed, not yet launched.
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 6_000);
    app.set.ftx_rs44_xit = -30;
    hold_app(&mut app, &mut now, &live, &s, Key::Slot, 800);
    assert_eq!(toast(&app).as_deref(), Some("XIT scan"));
    let list = s.data().ftx().unwrap();
    assert!(list.scan_on() && !list.in_flight() && !list.has_pending_or_target(), "armed, nothing launched");
    let _ = drain_cmds(&mut app);
    app.set.ftx_rs44_xit = -13; // the trial's own setting differs from the origin to restore
    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!any_ftx_tx_start(&c), "armed scan launched nothing at the PIN: {c:?}");
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { .. })), "no key-up to cancel for an unlaunched scan: {c:?}");
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "downlink stopped: {c:?}");
    assert!(!list.scan_on(), "armed scan cleared");
    assert_eq!(app.set.ftx_rs44_xit, -30, "saved XIT restored");
    assert_eq!(list.sat_owner(), ftx::SAT_OWNER_NONE);
    unpin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!any_ftx_tx_start(&c) && !list.scan_on(), "armed scan does not come back after unlock: {c:?}");

    // Launched trial in flight.
    let (mut app, s, live, mut now) = sat_ft4_at_offset(200);
    app.set.ftx_rs44_xit = -30;
    app.set.ftx_tx_hz = 1_500;
    ftx::start_xit_scan(app_scr(&app), &mut app, &s);
    let _ = drain_cmds(&mut app);
    let list = s.data().ftx().unwrap();
    assert!(list.scan_on() && list.in_flight(), "XIT trial launched");
    app.set.ftx_rs44_xit = -23;
    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_eq!(
        c.iter().filter(|x| matches!(x, RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 })).count(),
        1,
        "one cancel for the launched trial: {c:?}"
    );
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert!(!any_ftx_tx_start(&c));
    assert!(!list.scan_on() && !list.in_flight(), "scan and trial cleared");
    assert_eq!(app.set.ftx_rs44_xit, -30, "saved XIT restored");
    assert_eq!(list.sat_owner(), ftx::SAT_OWNER_NONE);
    assert!(!app_scr(&app).tx);
    unpin_ftx_back(&mut app);
    let next = (utc_ms(&app, &s) / 7_500 + 1) * 7_500 + 600;
    jump_utc(&app, &s, &mut now, next);
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!any_ftx_tx_start(&c) && !list.scan_on() && !list.in_flight(), "no next trial after unlock: {c:?}");
}

/// PIN-11: the RS-44 PTT2 carrier stops in Hold, ON and OFF; PTT2 release still goes through its normal path
/// under the PIN (no stuck key, no late window) and unlock does not restart it.
#[test]
fn pin_stops_carrier_all_phases_and_ptt2_release_still_clears() {
    use ferrite_core::keys::PTT_B;

    // Hold: a key press not yet 1 s old, cancelled silently (no carrier command, no window).
    let (mut app, s, live, mut now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    assert!(s.data().ftx().unwrap().carrier_active(), "Hold recorded");
    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "Hold sends no carrier command: {c:?}");
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert!(!s.data().ftx().unwrap().carrier_active() && !app_scr(&app).tx);
    // Release while PIN is still up: the Ftx PTT path runs and clears cleanly, with nothing keyed.
    app.key_up(Key::Ptt(PTT_B), now + 50, &s);
    assert!(!app.keys.is_held(Key::Ptt(PTT_B)));
    assert!(!s.data().ftx().unwrap().carrier_active() && !app_scr(&app).tx);
    assert!(!drain_cmds(&mut app).iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)));

    // ON: one zero-window stop and Carrier OFF; PTT2 release under the PIN adds no second stop.
    let (mut app, s, live, mut now) = carrier_started();
    assert!(s.data().ftx().unwrap().carrier_active() && app_scr(&app).tx);
    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_eq!(
        c.iter().filter(|x| matches!(x, RadioCmd::SatCarrier { audio_hz: 0, power: 0, on_ms: 0, tone: 0 })).count(),
        1,
        "one carrier stop: {c:?}"
    );
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"));
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert!(!s.data().ftx().unwrap().carrier_active() && !app_scr(&app).tx);
    app.key_up(Key::Ptt(PTT_B), now + 50, &s);
    assert!(!drain_cmds(&mut app).iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. })), "release sends no extra stop");

    // OFF between windows: still cancelled once and stopped.
    let (mut app, s, live, mut now) = carrier_started();
    now += 750;
    app.tick(now, &live, &s);
    assert!(s.data().ftx().unwrap().carrier_active() && !app_scr(&app).tx, "between windows");
    let _ = drain_cmds(&mut app);
    pin_ftx_back(&mut app);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert_eq!(
        c.iter().filter(|x| matches!(x, RadioCmd::SatCarrier { audio_hz: 0, power: 0, on_ms: 0, tone: 0 })).count(),
        1,
        "one carrier stop from OFF: {c:?}"
    );
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"));
    assert!(!s.data().ftx().unwrap().carrier_active());
    app.key_up(Key::Ptt(PTT_B), now + 50, &s);
    // Unlock does not restart the carrier (either press state or a late window).
    unpin_ftx_back(&mut app);
    now += 500;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)), "no carrier window after unlock: {c:?}");
    assert!(!s.data().ftx().unwrap().carrier_active() && !app_scr(&app).tx);
}

/// PIN-11: PTT2 release while the PIN is up still reaches `carrier_ptt_up` (Hold says `No auto in State` and
/// clears), and its release key-up path stays allowed.
#[test]
fn pin_allows_ptt2_release_to_clear_hold() {
    use ferrite_core::keys::PTT_B;
    let (mut app, s, live, now) = sat_tx_app();
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    assert!(s.data().ftx().unwrap().carrier_active(), "Hold recorded");
    pin_ftx_back(&mut app);
    app.key_up(Key::Ptt(PTT_B), now + 200, &s);
    assert!(!app.keys.is_held(Key::Ptt(PTT_B)), "release delivered");
    assert_eq!(toast(&app).as_deref(), Some("No auto in State"));
    assert!(!s.data().ftx().unwrap().carrier_active(), "Hold cleared by the release path");
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatCarrier { .. } | RadioCmd::Transmit { on: true, .. })), "{c:?}");
    // The next tick stops the still-owned downlink and leaves no carrier/transmit behind.
    let now = now + 250;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "{c:?}");
    assert!(!s.data().ftx().unwrap().carrier_active() && !app_scr(&app).tx);
}


/// PIN-11 scope: normal unlocked `sat_release`/leave keep the baseline cancellation condition
/// (`in_flight || has_pending_or_target`, plus leave's never-sent case); a bare armed XIT scan is not expanded
/// into a cancel/restore there. Only the PIN's pin_stop clears it unconditionally.
#[test]
fn unlocked_sat_release_and_leave_keep_baseline_scan_scope() {
    // Direct sat_release (the change-band/Exit release path) with only an armed scan.
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 6_000);
    app.set.ftx_rs44_xit = -30;
    hold_app(&mut app, &mut now, &live, &s, Key::Slot, 800);
    let list = s.data().ftx().unwrap();
    assert!(list.scan_on() && !list.in_flight() && !list.has_pending_or_target(), "armed only");
    let _ = drain_cmds(&mut app);
    app.set.ftx_rs44_xit = -13;
    ftx::sat_release(&mut app, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { .. })), "no cancel under baseline condition: {c:?}");
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "downlink still stops: {c:?}");
    assert!(list.scan_on(), "baseline keeps the scan when nothing is pending/in flight");
    assert_eq!(app.set.ftx_rs44_xit, -13, "baseline does not restore XIT for a bare armed scan");
    assert_eq!(list.sat_owner(), ftx::SAT_OWNER_NONE);

    // Normal leave (screen gone -> sat_teardown) with only an armed scan: same baseline scope.
    let (mut app, s, live, mut now) = sat_tx_app();
    let (_slot, _boundary) = at_next_ft4_slot(&mut app, &s, &live, &mut now, 6_000);
    app.set.ftx_rs44_xit = -30;
    hold_app(&mut app, &mut now, &live, &s, Key::Slot, 800);
    let list = s.data().ftx().unwrap();
    assert!(list.scan_on() && !list.in_flight() && !list.has_pending_or_target(), "armed only");
    let _ = drain_cmds(&mut app);
    app.set.ftx_rs44_xit = -13;
    app.screen = Screen::Home;
    app.back.fill(None);
    now += 50;
    app.tick(now, &live, &s);
    let c = drain_cmds(&mut app);
    assert!(!c.iter().any(|x| matches!(x, RadioCmd::SatFtxTx { .. })), "no cancel under baseline leave condition: {c:?}");
    assert!(c.contains(&RadioCmd::SatZif(false)) && c.contains(&RadioCmd::SatRx(0)), "downlink stopped: {c:?}");
    assert!(list.scan_on(), "baseline leave does not widen to a bare armed scan");
    assert_eq!(app.set.ftx_rs44_xit, -13, "baseline leave does not restore XIT for a bare armed scan");
    assert_eq!(list.sat_owner(), ftx::SAT_OWNER_NONE);

    // Counter-check the baseline condition still cancels with a pending frame.
    let (mut app, s, _live, _now) = sat_tx_app();
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};
    let p = ftx_ft4::slot_phase(utc_ms(&app, &s));
    let target = p.slot + 1;
    let resp = TxResponse {
        tx_odd: (target & 1) != 0,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, s.data(), resp, false);
    assert!(s.data().ftx().unwrap().has_pending_or_target());
    let _ = drain_cmds(&mut app);
    ftx::sat_release(&mut app, &s);
    let c = drain_cmds(&mut app);
    assert!(c.contains(&RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 }), "pending still cancels: {c:?}");
    assert!(!s.data().ftx().unwrap().has_pending_or_target());
}

/// FTX ground screen with C the APRS slot (APRS mode): the FTX screen's early PTT return keeps PTT1 and PTT2 for
/// FTX, never the APRS slot's compose route (APRS-18, HF-23.2's exemption).
#[test]
fn ftx_ground_ptt_with_c_the_aprs_slot_stays_ftx() {
    use crate::aprs::APRS_SLOT;
    use ferrite_core::ftx_qso::AutoLevel;
    use ferrite_core::keys::PTT_B;

    let mut app = crate::App::new(crate::tests::set());
    app.radio.tx_built = true;
    app.set.ftx_qso_mode = 0; // Stateless: PTT2 cycles Auto
    while app.pop_cmd().is_some() {}
    app.set_aprs_select(2);
    app.active = APRS_SLOT;
    assert!(app.aprs_slot(app.active), "C is the APRS slot");
    app.sat_clock(Some(1_800_000_000), false, None);
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;
    app.open(Dest::Ftx);
    now += 50;
    app.tick(now, &live, &s);
    assert!(matches!(app.screen(), Screen::Ftx(_)), "{:?}", app.screen());
    let _ = drain_cmds(&mut app);

    // PTT1 reaches the FTX CQ key, not APRS compose: no callsign set, so FTX refuses it.
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 40, &s);
    assert!(matches!(app.screen(), Screen::Ftx(_)), "PTT1 left FTX for {:?}", app.screen());
    assert_eq!(toast(&app).as_deref(), Some("Set callsign"), "PTT1 reached FTX");

    // PTT2 cycles Auto on the ground screen.
    let before = s.data().ftx().unwrap().auto_level();
    app.key_down(Key::Ptt(PTT_B), now + 100, &s);
    app.key_up(Key::Ptt(PTT_B), now + 140, &s);
    assert!(matches!(app.screen(), Screen::Ftx(_)), "PTT2 left FTX for {:?}", app.screen());
    assert_ne!(s.data().ftx().unwrap().auto_level(), before, "PTT2 cycled Auto");
    assert_ne!(s.data().ftx().unwrap().auto_level(), AutoLevel::Off, "the first step is RES");
}

/// FTX satellite item with C the APRS slot (APRS mode): PTT1 keys the satellite FTX item, not APRS compose, and
/// PTT2 is still the RS-44 carrier key, not cut off by the APRS slot's route.
#[test]
fn ftx_sat_ptt_with_c_the_aprs_slot_stays_ftx() {
    use crate::aprs::APRS_SLOT;
    use ferrite_core::keys::PTT_B;

    // PTT1: FTX satellite CQ arm, never APRS Send Message.
    let (mut app, s, _live, now) = sat_tx_app();
    app.set_aprs_select(2);
    app.active = APRS_SLOT;
    assert!(app.aprs_slot(app.active), "C is the APRS slot");
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 40, &s);
    assert!(matches!(app.screen(), Screen::Ftx(_)), "PTT1 left FTX for {:?}", app.screen());
    let t = toast(&app).unwrap_or_default();
    assert!(t == "CQ EVEN" || t == "CQ ODD", "PTT1 reached the FTX item: {t}");

    // PTT2: the RS-44 pulsed carrier still starts and stops.
    let (mut app, s, live, mut now) = sat_tx_app();
    app.set_aprs_select(2);
    app.active = APRS_SLOT;
    assert!(app.aprs_slot(app.active), "C is the APRS slot");
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_B), now, &s);
    now += 1000;
    app.tick(now, &live, &s);
    assert!(matches!(app.screen(), Screen::Ftx(_)), "PTT2 left FTX for {:?}", app.screen());
    assert_eq!(toast(&app).as_deref(), Some("Carrier ON"), "PTT2 reached the carrier");
    let c = drain_cmds(&mut app);
    assert!(c.iter().any(|c| matches!(c, RadioCmd::SatCarrier { on_ms, .. } if *on_ms != 0)), "{c:?}");
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert_eq!(toast(&app).as_deref(), Some("Carrier OFF"), "PTT2 release reached the carrier");
}

/// A satellite pass page opened over the buried FTX satellite item is not FTX's PTT: the pass page still keys its
/// own uplink (so `ptt_view` must not claim overlaid screens).
#[test]
fn ptt_on_pass_over_buried_ftx_sat_item_stays_sat() {
    let (mut app, s, live, mut now) = sat_tx_app_slot_c(2);
    let _ = at_next_ft4_slot(&mut app, &s, &live, &mut now, 600);
    // Open the pass page over the item, the alarm-OK takeover shape.
    let p = {
        let mut d = Live::new(crate::sat::SimSats::new(crate::sat::sample()));
        d.tick(Some(crate::sat::SIM_T0), Some(Observer::new(SAT_HERE.0, SAT_HERE.1, SAT_HERE.2)), true, u32::MAX);
        (0..d.passes()).filter_map(|i| d.pass(i)).find(|p| p.sat == 1 && p.max_el > 30).expect("a high pass")
    };
    app.open(Dest::Satellites);
    assert!(app.back.iter().flatten().any(|x| matches!(x, Screen::Ftx(f) if ftx::is_sat(f))));
    app.sat.cur = Some(p);
    app.screen = Screen::Sat(crate::screens::sat::SatScr::pass_of(&p));
    let _ = drain_cmds(&mut app);
    app.key_down(Key::Ptt(PTT_A), now, &s);
    let c = drain_cmds(&mut app);
    assert!(matches!(app.screen(), Screen::Sat(_)), "PTT stayed on the pass, not the buried FTX item: {:?}", app.screen());
    assert_eq!(app.radio.keyed, Some(crate::sat::SAT_SLOT), "the pass page's uplink keyed: {c:?}");
    app.key_up(Key::Ptt(PTT_A), now + 40, &s);
}

/// FR-11/T10: `tx_timing_active` covers the precise transmit timing windows (live/app voice/data keyed,
/// FTX armed pending_tx, in-flight, RS-44 carrier and XIT scan) and not the long-lived `has_pending_or_target`
/// of an armed State QSO.
#[test]
fn tx_timing_active_covers_exact_transmit_windows() {
    use crate::gpsui::tx_timing_active;
    use ferrite_core::ftx_qso::{StrBuf, TxResponse};
    use ferrite_core::keys::PTT_B;

    let (mut app, s, live, _now) = sat_tx_app();
    assert!(!tx_timing_active(&app, &live, &s), "idle baseline");
    let mut keyed = live;
    keyed.tx.keyed = true;
    assert!(tx_timing_active(&app, &keyed, &s), "live.tx.keyed");
    app.radio.keyed = Some(0);
    assert!(tx_timing_active(&app, &live, &s), "voice keyed in App");
    app.radio.keyed = None;
    app.radio.data_keyed = true;
    assert!(tx_timing_active(&app, &live, &s), "data keyed in App");
    app.radio.data_keyed = false;
    assert!(!tx_timing_active(&app, &live, &s));

    // Armed pending_tx (queued for a later slot, nothing in flight yet).
    let (mut app, s, live, _now) = ground_tx_log_app();
    let cur = (utc_ms(&app, &s) / 15_000) as u32;
    let resp = TxResponse {
        tx_odd: (cur & 1) == 0,
        tx_msg: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        freq_hz: 1_500,
        tx_call: StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    ftx::schedule_tx(&mut app, &s, resp, false);
    let l = s.data().ftx().unwrap();
    assert!(l.has_pending_or_target() && !l.in_flight(), "armed for a later slot");
    assert!(tx_timing_active(&app, &live, &s), "armed pending_tx");
    let _ = l.cancel_all();
    assert!(!tx_timing_active(&app, &live, &s));

    // RS-44 XIT scan activity.
    let (app, s, live, _now) = sat_tx_app();
    s.data().ftx().unwrap().arm_scan_for_test();
    assert!(tx_timing_active(&app, &live, &s), "XIT scan active");
    let _ = s.data().ftx().unwrap().cancel_all();
    assert!(!tx_timing_active(&app, &live, &s));

    // RS-44 carrier record (Hold/ON/OFF session).
    let (mut app, s, live, now) = carrier_started();
    assert!(s.data().ftx().unwrap().carrier_active());
    assert!(tx_timing_active(&app, &live, &s), "carrier active");
    app.key_up(Key::Ptt(PTT_B), now, &s);
    assert!(!s.data().ftx().unwrap().carrier_active());
    assert!(!tx_timing_active(&app, &live, &s), "carrier stopped");

    // In-flight frame; after abandoning it the State exchange is still armed (has_pending_or_target true)
    // but there is no active transmit timing window.
    let (app, s, live, _now) = sat_rr73_in_flight();
    let l = s.data().ftx().unwrap();
    assert!(l.in_flight() && l.has_pending_or_target());
    assert!(tx_timing_active(&app, &live, &s), "in-flight frame");
    assert!(l.abandon_in_flight());
    assert!(l.has_pending_or_target(), "State QSO stays armed");
    assert!(!tx_timing_active(&app, &live, &s), "armed target alone is not a timing window");
}

#[test]
fn op_pack_round_trips_proto_prop_and_submode() {
    use ferrite_core::ftx_qso::FtxProp;
    for proto in [FtxProto::Ft8, FtxProto::Ft4] {
        for prop in [FtxProp::Terrestrial, FtxProp::Satellite] {
            for submode in [0u8, 1, 7, 31] {
                let op = ftx::pack_op(proto, prop, submode);
                assert_eq!(ftx::unpack_op(op), (proto, prop, submode));
            }
        }
    }
}

#[test]
fn sat_stateless_tx_commit_carries_absolute_frequencies_and_doppler_rx() {
    use ferrite_core::ftx_qso::FtxProp;
    let (rec0, tx0, rx0, off0) = sat_stateless_rreport(0, 0, false);
    assert_eq!(rec0.tx_freq_hz, tx0, "TX RF is round((plan.tx * 10000 + start_chz * 10) / 1000)");
    assert_eq!(rec0.tx_offset_hz, off0);
    assert_eq!(rec0.tx_offset_hz, 1_200, "the TX audio offset, not the 10 Hz accounting step");
    assert_eq!(rec0.rx_carrier_hz, rx0, "RX carrier is the tuned SatRx * 10");
    assert_eq!(rec0.rx_offset_hz, 1_200);
    assert_eq!(rec0.proto, FtxProto::Ft4);
    assert_eq!(rec0.prop, FtxProp::Satellite);
    assert_eq!(rec0.submode, 1);
    let sat = sat_record();
    let tp = crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE).unwrap();
    let dial = crate::ftx_sat::dial_down(&crate::ftx_sat::RS44_PROFILE, tp, 0).unwrap();
    assert_ne!(rx0, dial * 10, "the RX carrier includes the frame-start downlink Doppler");

    // Non-zero XIT (20 = 2 kHz) moves the TX absolute frequency.
    let (rec_xit, tx_xit, _rx_xit, _) = sat_stateless_rreport(20, 0, false);
    assert_eq!(rec_xit.tx_freq_hz, tx_xit);
    let delta = i64::from(rec_xit.tx_freq_hz) - i64::from(rec0.tx_freq_hz);
    assert!((delta - 2_000).abs() <= 10, "XIT 20 moves the TX RF by about 2 kHz: {delta}");
    // Fixed numeric values for this fixture (SIM_T0, sub 0): catches formula/rounding/direction drift.
    assert_eq!((tx0, tx_xit, rx0), (145_994_986, 145_996_986, 435_606_270));
}

#[test]
fn sat_stateless_commit_after_leaving_uses_the_flight_snapshot() {
    use ferrite_core::ftx_qso::FtxProp;
    let (stay, tx, rx, off) = sat_stateless_rreport(20, 0, false);
    let (left, tx_left, rx_left, off_left) = sat_stateless_rreport(20, 0, true);
    assert_eq!((tx_left, rx_left, off_left), (tx, rx, off));
    assert_eq!(left.tx_freq_hz, tx, "leaving the screen still writes flight.tx_rf_hz");
    assert_eq!(left.rx_carrier_hz, rx);
    assert_eq!(left.tx_offset_hz, off);
    assert_eq!(left.proto, FtxProto::Ft4);
    assert_eq!(left.prop, FtxProp::Satellite);
    assert_eq!(left.submode, 1);
    assert_eq!(left, stay, "the synthesized screen contributes none of the frame fields");
}

// ---- T5b: profile-driven satellite record/pair, live readback and boundary command order ----

const SECOND_PROFILE: crate::ftx_sat::SatProfile = crate::ftx_sat::SatProfile {
    name: "TEST-2",
    norad: 12_345,
    inverting: true,
    sum_10: 58_000_000,
    lo_off_10: -3_000,
    sub_count: 58,
    step_10: 100,
    up_band: (14_400_000, 14_800_000),
    down_band: (43_000_000, 44_000_000),
    down_default_10: 43_561_200,
};

fn empty_tps() -> [Transponder; 5] {
    [Transponder::default(); 5]
}

#[test]
fn transponder_and_record_follow_the_profile() {
    let standard = sat_tp(14_596_500, 43_564_000, Kind::Voice);
    let second_tp = sat_tp(14_400_000, 43_600_000, Kind::Voice);
    assert_eq!(standard.up + standard.down, crate::ftx_sat::RS44_PROFILE.sum_10);
    assert_eq!(second_tp.up + second_tp.down, SECOND_PROFILE.sum_10);
    assert_ne!(crate::ftx_sat::RS44_PROFILE.sum_10, SECOND_PROFILE.sum_10);

    let mut tps = empty_tps();
    tps[0] = standard;
    tps[1] = second_tp;
    let list = sat_with(tps, 2);
    let sat = *list.iter().find(|s| s.id == 44_909).expect("RS-44 in the sample");
    assert_eq!(crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE), Some(standard));
    assert_eq!(crate::ftx::transponder(&sat, &SECOND_PROFILE), Some(second_tp));

    let mut tps = empty_tps();
    tps[0] = standard;
    let only_standard = sat_with(tps, 1);
    let sat = *only_standard.iter().find(|s| s.id == 44_909).expect("RS-44 in the sample");
    assert_eq!(crate::ftx::transponder(&sat, &SECOND_PROFILE), None, "only its own sum is accepted");
    let mut tps = empty_tps();
    tps[0] = second_tp;
    let only_second = sat_with(tps, 1);
    let sat = *only_second.iter().find(|s| s.id == 44_909).expect("RS-44 in the sample");
    assert_eq!(crate::ftx::transponder(&sat, &crate::ftx_sat::RS44_PROFILE), None, "RS-44 ignores the other sum");

    // record() finds the satellite by profile.norad; the test profile stays out of the product table.
    let mut sats = crate::sat::sample();
    let mut second_sat = *sats.iter().find(|s| s.id == 44_909).expect("RS-44 in the sample");
    second_sat.id = SECOND_PROFILE.norad;
    second_sat.name = [0u8; 16];
    second_sat.name[..6].copy_from_slice(b"TEST-2");
    second_sat.tps = [second_tp, Transponder::default(), Transponder::default(), Transponder::default(), Transponder::default()];
    second_sat.ntp = 1;
    sats[0] = second_sat;
    let mut app = crate::App::new(crate::tests::set());
    sat_attach_sats(&mut app, sats);
    let rs44 = crate::ftx::record(&app, &crate::ftx_sat::RS44_PROFILE).expect("RS-44 by NORAD");
    assert_eq!(rs44.id, 44_909);
    assert_eq!(crate::ftx::transponder(&rs44, &crate::ftx_sat::RS44_PROFILE), Some(standard));
    let second = crate::ftx::record(&app, &SECOND_PROFILE).expect("test satellite by NORAD");
    assert_eq!(second.id, SECOND_PROFILE.norad);
    assert_eq!(second.name(), b"TEST-2");
    assert_eq!(crate::ftx::transponder(&second, &SECOND_PROFILE), Some(second_tp));
    assert_eq!(crate::ftx::SATS.len(), 1, "the test profile is not in SATS");
    assert_eq!(crate::ftx::sat_index_of(SECOND_PROFILE.norad), None);
}

#[test]
fn sat_entry_under_records_leaves_the_link_closed() {
    let (mut app, s, live, mut now) = ftx_app();
    attach_sat_sample(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 50);
    if let Screen::Ftx(f) = app.screen {
        app.screen = Screen::Ftx(Ftx { opt: 6, ..f });
    }
    tap_app(&mut app, &mut now, &live, &s, Key::Right); // FT8 -> FT4 pending
    tap_app(&mut app, &mut now, &live, &s, Key::Right); // FT4 -> SAT pending
    if let Screen::Ftx(f) = app.screen {
        app.screen = Screen::Ftx(Ftx { opt: 0, ..f });
    }
    assert_eq!(app_scr(&app).pending_op(), Some(FtxOp::Sat));
    app.open_screen(Screen::FtxRecords(crate::screens::ftx_rec::FtxRecords {
        cur: Cursor { sel: 0, top: 0 },
        detail: false,
    }));
    assert!(matches!(app.screen(), Screen::FtxRecords(_)));
    let cur = utc_ms(&app, &s);
    let b = (cur / 15_000 + 1) * 15_000;
    jump_utc(&app, &s, &mut now, b + 50);
    let _ = drain_cmds(&mut app);
    tick_app(&mut app, &mut now, &live, &s, 0);
    let c = drain_cmds(&mut app);
    assert!(
        !c.iter().any(|x| matches!(x, RadioCmd::SatZif(true) | RadioCmd::SatRx(_))),
        "Records covering FTX opens no link: {c:?}"
    );
    assert_eq!(s.data().ftx().unwrap().sat_owner(), ftx::SAT_OWNER_NONE);
    assert!(matches!(app.screen(), Screen::FtxRecords(_)), "Records stays up");
    let under = ftx::view(&app).expect("FTX under Records");
    assert_eq!(under.op(), FtxOp::Sat, "the pending SAT landed under Records");
}

#[test]
fn sat_readback_freq_is_the_live_dial() {
    let cases = [
        ("standard", 14_596_500u32, 43_564_000u32, 43_561_200u32, true),
        ("shifted", 14_593_500, 43_567_000, 43_564_000, false),
    ];
    for (name, up, down, want, same_as_table) in cases {
        let (mut app, s, live, mut now) = ftx_app();
        let mut tps = empty_tps();
        tps[0] = sat_tp(up, down, Kind::Voice);
        sat_attach_sats(&mut app, sat_with(tps, 1));
        tick_app(&mut app, &mut now, &live, &s, 50);
        put_sat(&mut app);
        tick_app(&mut app, &mut now, &live, &s, 50);
        let f = app_scr(&app);
        assert_eq!(ftx::sat_dial(&app, &f), Some(want), "{name}: live dial");
        assert_eq!(
            ftx::sat_dial(&app, &f) == Some(ftx::rx_freq(&f)),
            same_as_table,
            "{name}: table dial vs live dial"
        );
        let line = sat_readback_line(&app, &s, &live);
        let got = line.split("freq=\"").nth(1).and_then(|r| r.split('"').next()).expect("freq field in readback");
        let mut buf = Buf::<16>::new();
        crate::screens::lists::mhz_text(want, &mut buf);
        let want_text = std::string::String::from_utf8_lossy(buf.as_bytes()).into_owned();
        assert_eq!(got, want_text, "{name}: readback line {line}");
    }
}
