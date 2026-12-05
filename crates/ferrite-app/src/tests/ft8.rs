//! FT8 pure receive (MENU 0 3 9): the fixed dial, the decoder switch, and the RAM list.

use super::{store, T};
use crate::chan::ChannelStore;
use std::vec::Vec;
use crate::ft8::{self, Ft8Live};
use crate::sample::Sample;
use crate::screens::activity::Mode;
use crate::screens::ft8::Ft8;
use crate::screens::nav::Dest;
use crate::screens::Screen;
use crate::uistate;
use ferrite_core::keys::Key;
use ferrite_core::msg::{Device, Ft8Mode, LiveAll, RadioCmd};
use ferrite_ui::fb::FrameBuffer;
use ferrite_ui::gfx::GREEN;
use ferrite_ui::text::Buf;
use uft8::encode_message;

fn scr(t: &T) -> Ft8 {
    match t.app.screen() {
        Screen::Ft8(s) => s,
        other => panic!("not FT8: {other:?}"),
    }
}

fn cfg(t: &T) -> ferrite_core::msg::Ft8DspCfg {
    t.app.ft8_dsp_cfg(&t.live, &store()).expect("FT8 decoder claimed")
}

/// MENU 0 3 9 opens on 14.074 MHz USB, streaming, and claims the decoder.
#[test]
fn menu_opens_on_20m_usb_stream() {
    let mut t = T::new();
    let slot = t.freq();
    for k in [Key::Menu, Key::Digit(0), Key::Digit(3), Key::Digit(9)] {
        t.tap(k);
    }
    assert!(matches!(t.app.screen(), Screen::Ft8(_)));
    assert_eq!(t.app.radio.mode, Mode::Ft8);
    let s = scr(&t);
    assert_eq!((s.band, s.lsb, s.mode, s.win), (ft8::BAND_DEFAULT, false, Ft8Mode::Wide, ft8::WIDE_DEFAULT));
    assert_eq!(ft8::band(s.band).0, 1_407_400);
    let c = cfg(&t);
    assert_eq!((c.mode, c.center_hz, c.invert), (Ft8Mode::Wide, 1_500, false));
    assert!(t.cmds().contains(&RadioCmd::Ft8Rx { freq: 1_407_400, lsb: false }));
    assert_eq!(t.freq(), slot, "slot A stays where it was");
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::TuneSlot { .. } | RadioCmd::Tune(_))));
}

/// OK on the Grid row opens the editor while FT8 receive stays up. The page is drawn
/// without a band buffer; that buffer overflowed the main stack on the radio.
#[test]
fn grid_editor_opens_while_ft8_runs() {
    let mut t = T::new();
    t.open(Dest::Ft8);
    t.hold(Key::Menu);
    assert!(matches!(t.app.screen(), Screen::Ft8(s) if s.opt == 1));
    t.tap(Key::Menu);
    assert!(matches!(t.app.screen(), Screen::Text(s) if s.to == crate::screens::text::TextFor::GridFt8));
    assert_eq!(t.app.radio.mode, Mode::Ft8);
    let mut fb = FrameBuffer::new();
    t.render(&mut fb);
    let ink = (24..280).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != ferrite_ui::gfx::BG).count();
    assert!(ink > 400, "grid editor drew, ink {ink}");
}

/// ◀▶ walks the dial frequencies and wraps. Slot A is not retuned.
#[test]
fn arrows_walk_the_dial_and_wrap() {
    let mut t = T::new();
    t.open(Dest::Ft8);
    let slot = t.freq();
    let mut got = Vec::new();
    got.push(ft8::band(scr(&t).band).0);
    for _ in 0..ft8::BANDS.len() {
        t.tap(Key::Right);
        let f = ft8::band(scr(&t).band).0;
        got.push(f);
        assert!(!scr(&t).lsb, "a new band starts on USB");
        assert!(t.cmds().contains(&RadioCmd::Ft8Rx { freq: f, lsb: false }), "{f}");
    }
    let mut expect = ft8::BANDS.iter().map(|b| b.0).collect::<Vec<_>>();
    expect.rotate_left(ft8::BAND_DEFAULT as usize);
    expect.push(ft8::BANDS[ft8::BAND_DEFAULT as usize].0);
    assert_eq!(got, expect);
    t.tap(Key::Left);
    assert_eq!(ft8::band(scr(&t).band).0, 1_013_600, "◀ from 20 m is 30 m");
    for _ in 0..ft8::BANDS.len() {
        if ft8::band(scr(&t).band).0 == 184_000 {
            break;
        }
        t.tap(Key::Left);
    }
    assert_eq!(ft8::band(scr(&t).band).0, 184_000, "◀ reaches 160 m");
    t.tap(Key::Left);
    assert_eq!(ft8::band(scr(&t).band).0, 43_217_400, "◀ from 160 m wraps to 70 cm");
    let cmds = t.cmds();
    assert_eq!(t.freq(), slot);
    assert!(!cmds.iter().any(|c| matches!(c, RadioCmd::TuneSlot { .. } | RadioCmd::Tune(_))));
    assert!(cmds.contains(&RadioCmd::Ft8Rx { freq: 43_217_400, lsb: false }));
}

/// * cycles the three windows, and a long press flips the sideband. `#` is free now.
#[test]
fn star_windows_and_sideband() {
    let mut t = T::new();
    t.open(Dest::Ft8);
    assert_eq!(scr(&t).mode, Ft8Mode::Wide);
    assert_eq!(cfg(&t).center_hz, 1_500);
    let seq = cfg(&t).seq;
    t.tap(Key::Star);
    assert_eq!(cfg(&t).center_hz, 2_250);
    assert_ne!(cfg(&t).seq, seq, "moving the window resets the slot");
    t.tap(Key::Star);
    assert_eq!(cfg(&t).center_hz, 750);
    t.tap(Key::Star);
    assert_eq!(cfg(&t).center_hz, 1_500, "windows wrap");
    assert_eq!(ft8::window_range(0), (1_100, 1_900));
    assert_eq!(ft8::window_range(1), (1_850, 2_650));
    assert_eq!(ft8::window_range(2), (350, 1_150));
    t.tap(Key::Hash);
    assert_eq!(scr(&t).mode, Ft8Mode::Wide, "# no longer switches modes");
    // 20 m is below 24 MHz: LSB does not invert.
    t.hold(Key::Star);
    assert!(scr(&t).lsb);
    assert!(!cfg(&t).invert);
    assert!(t.cmds().contains(&RadioCmd::Ft8Rx { freq: 1_407_400, lsb: true }));
    t.hold(Key::Star);
    assert!(!scr(&t).lsb);
    // 12 m is Zero-IF: LSB inverts tones.
    for _ in 0..3 {
        t.tap(Key::Right);
    }
    assert_eq!(ft8::band(scr(&t).band).0, 2_491_500);
    assert!(!scr(&t).lsb, "the band step put USB back");
    t.hold(Key::Star);
    assert!(scr(&t).lsb);
    assert!(cfg(&t).invert);
    assert!(t.cmds().contains(&RadioCmd::Ft8Rx { freq: 2_491_500, lsb: true }));
}

/// A real payload is unpacked into the list. 0 clears it. BACK releases the radio and the decoder.
#[test]
fn heard_lines_clear_and_back() {
    let mut app = crate::App::new(crate::tests::set(), crate::tests::alert());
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
    app.open(Dest::Ft8);
    t += 50;
    app.tick(t, &live, &s);
    app.sat_clock(Some(1_700_000_000), false, None);
    let payload = encode_message("CQ DX BG7NZL OL63").expect("encode");
    app.ft8_heard(&s, &payload, 14_820, 5, 13, 0);
    let row = match s.data().ft8().and_then(|l| l.at(1)) {
        Some(ft8::Item::Heard(h)) => h,
        other => panic!("the decode sits under the title, got {other:?}"),
    };
    assert_eq!((row.snr, row.dt, row.hz, row.text()), (5, 5, 1482, b"CQ DX BG7NZL OL63".as_slice()));
    assert!(row.is_cq());
    app.ft8_heard(&s, &payload, 14_820, -3, 0, 0);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(2), "the same payload in this slot is one line under the title");
    assert_eq!(s.data().ft8().and_then(|l| l.at(1)).map(|r| match r {
        ft8::Item::Heard(h) => h.snr,
        _ => i8::MIN,
    }), Some(5), "a weaker copy does not replace it");
    let mut fb = FrameBuffer::new();
    app.render(&mut fb, &live, &Device::default(), &s);
    // The decoded list now starts right under the 15 s bar (`y = 48..300`); there is no waterfall strip.
    let list_ink = (48..300).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != ferrite_ui::gfx::BG).count();
    assert!(list_ink > 200, "decoded rows render from y=48");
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
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(1), "clear drops the decode and puts the title back");
    assert!(matches!(s.data().ft8().and_then(|l| l.at(0)), Some(ft8::Item::Title(_, _))));
    tap(&mut app, &mut t, Key::Exit);
    assert_eq!(app.screen(), Screen::Home);
    assert_eq!(app.radio.mode, Mode::Off);
    assert!(app.ft8_dsp_cfg(&live, &s).is_none(), "BACK releases the decoder");
    let mut cmds = Vec::new();
    while let Some(c) = app.pop_cmd() {
        cmds.push(c);
    }
    assert!(cmds.contains(&RadioCmd::Ft8Rx { freq: 0, lsb: false }), "{cmds:?}");
    // The list type is the one the radio keeps, not a second buffer.
    let _ = Ft8Live::new();
}

/// PTT does not transmit. A keyed radio, or the crossband repeater, refuses to open.
#[test]
fn ptt_is_ignored_and_open_can_refuse() {
    let mut t = T::new();
    t.app.scan_mask = 1;
    t.open(Dest::Ft8);
    assert!(t.cmds().iter().any(|c| matches!(c, RadioCmd::Scan { slot: 0, on: false })), "a scan stops on the way in");
    let slot = t.freq();
    t.app.key_down(Key::PTT, t.t, &store());
    t.app.key_up(Key::PTT, t.t + 200, &store());
    assert!(matches!(t.app.screen(), Screen::Ft8(_)));
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::Transmit { on: true, .. } | RadioCmd::TxPlan { .. })));
    assert_eq!(t.freq(), slot);
    t.tap(Key::Exit);
    t.app.radio.keyed = Some(0);
    t.open(Dest::Ft8);
    assert_eq!(t.app.screen(), Screen::Home);
    t.app.radio.keyed = None;
    t.app.radio.mode = Mode::Xb;
    t.open(Dest::Ft8);
    assert_eq!(t.app.screen(), Screen::Home);
}

/// Crossing a UTC 15 s boundary bumps the decoder sequence.
#[test]
fn utc_slot_bumps_seq() {
    let mut t = T::new();
    t.open(Dest::Ft8);
    let seq = scr(&t).seq;
    t.wait(20_000);
    assert_ne!(scr(&t).seq, seq);
}

/// No status-bar clock: a decode is dropped and the decoder stays claimed. Once the clock is set, a boot
/// 15 s boundary does not move `seq`; the next UTC boundary does, and a payload is listed.
#[test]
fn no_clock_drops_lines_and_utc_owns_the_slot() {
    let mut app = crate::App::new(crate::tests::set(), crate::tests::alert());
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    app.open(Dest::Ft8);
    app.tick(1_050, &live, &s);
    let payload = encode_message("CQ DX BG7NZL OL63").expect("encode");
    app.ft8_heard(&s, &payload, 14_820, 5, 13, 0);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(0), "no clock: the line is dropped");
    assert!(app.ft8_dsp_cfg(&live, &s).is_some(), "the decoder still runs");

    // Second 14 is still boot slot 0, so this tick does not bump. Stamp UTC 1000 (10 s into its slot).
    app.tick(14_900, &live, &s);
    app.sat_clock(Some(1_000), false, None);
    app.tick(14_950, &live, &s);
    let seq = match app.screen() {
        Screen::Ft8(v) => v.seq,
        other => panic!("not FT8: {other:?}"),
    };
    assert!(matches!(s.data().ft8().and_then(|l| l.at(0)), Some(ft8::Item::Title(_, _))), "the clock puts up a title");
    app.ft8_heard(&s, &payload, 14_820, 5, 13, 0);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(2), "a clock lists the line under the title");

    // 15_100 ms crosses the boot boundary. UTC has only moved 200 ms, still second 1000.
    app.tick(15_100, &live, &s);
    let mid = match app.screen() {
        Screen::Ft8(v) => v.seq,
        other => panic!("not FT8: {other:?}"),
    };
    assert_eq!(mid, seq, "a boot 15 s boundary does not move the slot");

    // 5.1 s after the stamp is UTC second 1005, the next 15 s boundary.
    app.tick(20_000, &live, &s);
    let end = match app.screen() {
        Screen::Ft8(v) => v.seq,
        other => panic!("not FT8: {other:?}"),
    };
    assert_ne!(end, seq, "a UTC 15 s boundary bumps seq");
}

/// Automatic transmissions pause while FT8 is open, and band/sideband keys in Low Power Mode do not start FT8 behind `reconcile_mode`.
#[test]
fn auto_tx_paused_and_lpm_does_not_leak_rx_cmd() {
    let mut t = T::new();
    assert!(!t.app.auto_tx_paused());
    t.open(Dest::Ft8);
    assert_eq!(t.app.auto_tx_pause(), Some("FT8"));
    t.app.set.lpm = 1; // Always Low Power Mode
    t.wait(100);
    assert_eq!(t.app.radio.mode, Mode::Off);
    let _ = t.cmds();
    t.tap(Key::Right);
    t.hold(Key::Star);
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::Ft8Rx { freq, .. } if *freq != 0)), "LPM must not emit Ft8Rx");
}

/// A title is the UTC second, the band and RX. While it is the last row, the next write replaces it.
/// A decoded line keeps it, and the next write is a new row underneath.
#[test]
fn titles_replace_until_a_line_then_append() {
    let mut app = crate::App::new(crate::tests::set(), crate::tests::alert());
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
    let text = |i: u16| -> std::string::String {
        match s.data().ft8().and_then(|l| l.at(i)) {
            Some(ft8::Item::Title(buf, n)) => std::string::String::from_utf8_lossy(&buf[..n as usize]).into_owned(),
            Some(ft8::Item::Heard(h)) => std::string::String::from_utf8_lossy(h.text()).into_owned(),
            Some(ft8::Item::Tx { text, len, .. }) => std::string::String::from_utf8_lossy(&text[..len as usize]).into_owned(),
            None => std::string::String::new(),
        }
    };
    app.open(Dest::Ft8);
    t += 50;
    app.tick(t, &live, &s);
    app.sat_clock(Some(1_700_000_000), false, None);
    t += 50;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(1));
    assert_eq!(text(0), "22:13:20 20m RX");
    let ver = s.data().ft8().map(|l| l.version()).unwrap();
    t += 200;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(1), "the same slot does not write the title again");
    assert_eq!(s.data().ft8().map(|l| l.version()), Some(ver));
    tap(&mut app, &mut t, Key::Hash);
    assert_eq!(s.data().ft8().map(|l| l.version()), Some(ver), "mode is not a title write");
    assert_eq!(text(0), "22:13:20 20m RX");

    app.sat_clock(Some(1_700_000_010), false, None);
    t += 50;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(1), "an empty title is replaced at the next slot");
    assert_eq!(text(0), "22:13:30 20m RX");

    tap(&mut app, &mut t, Key::Right);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(1), "a band change with nothing under the title rewrites it");
    assert_eq!(text(0), "22:13:30 17m RX");

    let payload = encode_message("CQ DX BG7NZL OL63").expect("encode");
    app.ft8_heard(&s, &payload, 14_820, 5, 13, 0);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(2));
    assert!(matches!(s.data().ft8().and_then(|l| l.at(1)), Some(ft8::Item::Heard(_))));

    tap(&mut app, &mut t, Key::Right);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(3), "a band change after a decode appends");
    assert_eq!(text(0), "22:13:30 17m RX");
    assert_eq!(text(2), "22:13:30 15m RX");

    app.sat_clock(Some(1_700_000_025), false, None);
    t += 50;
    app.tick(t, &live, &s);
    assert_eq!(s.data().ft8().map(|l| l.len()), Some(3), "the newest row is still a title, so the boundary rewrites it");
    assert_eq!(text(2), "22:13:45 15m RX");
}

/// DT is tenths of a second from the nominal start, 0.5 s after the slot, with a sign and one decimal.
#[test]
fn dt_is_tenths_from_the_nominal_half_second() {
    assert_eq!(ft8::dt_tenths(0, 0), -5, "the slot boundary is -0.5 s");
    assert_eq!(ft8::dt_tenths(6, 0), 0, "0.48 s rounds to +0.0");
    assert_eq!(ft8::dt_tenths(13, 0), 5, "1.04 s rounds to +0.5");
    assert_eq!(ft8::dt_tenths(-4, 0), -8, "-0.32 s rounds to -0.8");
    assert_eq!(ft8::dt_tenths(2, 320), ft8::dt_tenths(6, 0), "a late reset does not move the same signal");
    let mut b = [0u8; 4];
    ft8::dt_text(5, &mut b);
    assert_eq!(&b, b"+0.5");
    ft8::dt_text(-12, &mut b);
    assert_eq!(&b, b"-1.2");
    ft8::dt_text(0, &mut b);
    assert_eq!(&b, b"+0.0");
}

/// The list really is not inside the App, `Ft8` stays <= 16 B, and `Ft8Live` (with the QSO engine) stays <= 2 KB.
#[test]
fn the_list_is_not_in_the_app() {
    let n = core::mem::size_of::<crate::App>();
    assert!(n <= 2456, "App is {n} bytes");
    assert!(core::mem::size_of::<Ft8>() <= 16, "the screen state is {} bytes", core::mem::size_of::<Ft8>());
    assert!(core::mem::size_of::<Ft8Live>() <= 2048, "Ft8Live is {} bytes", core::mem::size_of::<Ft8Live>());
    let _ = Buf::<4>::new();
}

/// PTT1 (`PTT_A`) requires configured callsign, arms CQ on the current slot parity (launches inside
/// `0..5.0 s`, schedules the next same-parity slot when `>= 5.0 s`), rewrites the title to `TX`, pauses
/// DSP until `13.14 s`, and a second press turns CQ off.
#[test]
fn ptt1_tx_poc_window_title_row_and_recovery() {
    use ferrite_core::ft8tx::{set_chunk, unpack_tone, FT8_AUDIO_HZ, FT8_PACKED_BYTES, FT8_TONES};
    use ferrite_core::keys::PTT_A;

    let mut app = crate::App::new(crate::tests::set(), crate::tests::alert());
    app.radio.tx_built = true;
    while app.pop_cmd().is_some() {}
    let s = Sample::new();
    let live = LiveAll::default();
    let mut now = 1_000u32;

    app.open(Dest::Ft8);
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
    app.set.ft8_grid = crate::settings::Text(*b"OL63\0\0");
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 50, &s);
    assert_eq!(app.toast.map(|x| std::string::String::from_utf8_lossy(x.body.as_bytes()).into_owned()).as_deref(), Some("Receive only here"));

    // Five steps right from 20 m: 17 m, 15 m, 12 m, 10 m, then 50.313 MHz.
    for _ in 0..5 {
        app.key_down(Key::Right, now, &s);
        now += 50;
        app.key_up(Key::Right, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }
    while app.pop_cmd().is_some() {}

    let drain_tx_cmds = |app: &mut crate::App| -> bool {
        let mut any = false;
        while let Some(c) = app.pop_cmd() {
            if matches!(c, RadioCmd::Ft8Tx { .. } | RadioCmd::Ft8Tones { .. } | RadioCmd::TxPlan { .. }) {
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
    assert!(s.data().ft8().unwrap().is_calling_cq());

    // Pressing PTT1 again turns CQ OFF.
    app.key_down(Key::Ptt(PTT_A), now + 100, &s);
    app.key_up(Key::Ptt(PTT_A), now + 150, &s);
    assert!(!s.data().ft8().unwrap().is_calling_cq());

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
        if let RadioCmd::Ft8Tones { chunk, packed: p } = c {
            set_chunk(&mut packed, *chunk, p);
            tone_chunks += 1;
        }
    }
    assert_eq!(tone_chunks, 6);
    let want_payload = encode_message("CQ BG7NZL OL63").unwrap();
    let mut want_tones = [0u8; FT8_TONES];
    uft8::encode_tones(&want_payload, &mut want_tones);
    for (i, &wt) in want_tones.iter().enumerate() {
        assert_eq!(unpack_tone(&packed, i), wt, "tone {i}");
    }
    assert!(cmds.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx: 5_031_450, confirmed: false, .. })));
    assert!(cmds.contains(&RadioCmd::Ft8Tx { elapsed_ms: 1_200, audio_hz: FT8_AUDIO_HZ, power: 0 }));

    // DSP claim is paused during TX; list has rewritten title to TX and added TX 1500 CQ BG7NZL OL63.
    assert!(app.ft8_dsp_cfg(&live, &s).is_none());
    let ft8_list = s.data().ft8().unwrap();
    match ft8_list.at(ft8_list.len() - 2) {
        Some(ft8::Item::Title(buf, n)) => {
            let t = std::string::String::from_utf8_lossy(&buf[..n as usize]);
            assert!(t.ends_with(" 6m TX"), "got title {t}");
        }
        other => panic!("expected TX title, got {other:?}"),
    }
    match ft8_list.at(ft8_list.len() - 1) {
        Some(ft8::Item::Tx { hz, text, len }) => {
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
    assert!(app.ft8_dsp_cfg(&live, &s).is_some(), "DSP RX resumed after 13.14s");

    // Next 15 s boundary appends a new RX title below the TX line.
    now = 2_000 + 30_100;
    app.tick(now, &live, &s);
    match ft8_list.at(ft8_list.len() - 1) {
        Some(ft8::Item::Title(buf, n)) => {
            let t = std::string::String::from_utf8_lossy(&buf[..n as usize]);
            assert!(t.ends_with(" 6m RX"), "next slot restored RX title, got {t}");
        }
        other => panic!("expected new RX title, got {other:?}"),
    }

    // Cancel CQ, start another TX and pressing BACK cancels TX without leaving the FT8 screen.
    ft8_list.cancel_all();
    while app.pop_cmd().is_some() {}
    app.key_down(Key::Ptt(PTT_A), now, &s);
    app.key_up(Key::Ptt(PTT_A), now + 40, &s);
    while app.pop_cmd().is_some() {}
    app.key_down(Key::Exit, now + 100, &s);
    app.key_up(Key::Exit, now + 150, &s);
    assert!(matches!(app.screen(), Screen::Ft8(v) if !v.tx), "BACK cancelled TX and kept FT8 screen");
    let mut cancel_cmds = Vec::new();
    while let Some(c) = app.pop_cmd() {
        cancel_cmds.push(c);
    }
    assert!(cancel_cmds.contains(&RadioCmd::Ft8Tx { elapsed_ms: 0, audio_hz: 0, power: 0 }));
}

/// Long OK opens the 5-row FT8 settings page (Grid / TX offset / Hold offset / Power / Records),
/// short OK selects a heard row for a sticky QSO, and `tx_done` commits the QSO to persistent Records.
#[test]
fn settings_click_qso_commit_and_records_screen() {
    let mut app = crate::App::new(crate::tests::set(), crate::tests::alert());
    app.radio.tx_built = true;
    app.set_callsign(b"BG7NZL");
    app.set.ft8_grid = crate::settings::Text(*b"OL63\0\0");
    let s = Sample::new();
    let mut live = LiveAll::default();
    let mut now = 1_000u32;

    app.open(Dest::Ft8);
    app.sat_clock(Some(1_800_000_000), false, None);
    now += 100;
    app.tick(now, &live, &s);
    // Move to 10m (index 6: 28.074 MHz).
    for _ in 0..4 {
        app.key_down(Key::Right, now, &s);
        now += 50;
        app.key_up(Key::Right, now, &s);
        now += 50;
        app.tick(now, &live, &s);
    }

    // Prime `tx_done` counter.
    live.mode = ferrite_core::msg::ModeLive::Ft8 { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 0 };
    app.tick(now, &live, &s);

    // Long OK opens FT8 settings page (`opt == 1`).
    app.key_down(Key::Menu, now, &s);
    now += 700;
    app.tick(now, &live, &s);
    app.key_up(Key::Menu, now, &s);
    assert!(matches!(app.screen(), Screen::Ft8(v) if v.opt == 1), "Long OK opens settings");

    // Step down to TX offset (row 2) and bump +50 Hz -> 1550 Hz.
    app.key_down(Key::Down, now + 50, &s);
    app.key_up(Key::Down, now + 100, &s);
    app.key_down(Key::Right, now + 150, &s);
    app.key_up(Key::Right, now + 200, &s);
    assert_eq!(app.set.ft8_tx_hz, 1550);

    // Step down to Hold offset (row 3) and toggle On -> Off (back to Off so reply follows peer Hz).
    app.key_down(Key::Down, now + 250, &s);
    app.key_up(Key::Down, now + 300, &s);
    app.key_down(Key::Menu, now + 350, &s);
    app.key_up(Key::Menu, now + 400, &s);
    assert!(app.set.ft8_hold_tx);
    app.key_down(Key::Menu, now + 450, &s);
    app.key_up(Key::Menu, now + 500, &s);
    assert!(!app.set.ft8_hold_tx);

    // Step down to Power (row 4): Right moves Low -> Mid, # returns to Low.
    app.key_down(Key::Down, now + 510, &s);
    app.key_up(Key::Down, now + 520, &s);
    assert_eq!(app.set.ft8_power, 0);
    app.key_down(Key::Right, now + 530, &s);
    app.key_up(Key::Right, now + 540, &s);
    assert_eq!(app.set.ft8_power, 1, "Power steps Low to Mid");
    app.key_down(Key::Hash, now + 545, &s);
    app.key_up(Key::Hash, now + 548, &s);
    assert_eq!(app.set.ft8_power, 0, "# resets Power to Low");

    // Exit settings back to live monitor.
    app.key_down(Key::Exit, now + 550, &s);
    app.key_up(Key::Exit, now + 600, &s);
    assert!(matches!(app.screen(), Screen::Ft8(v) if v.opt == 0));

    // Receive `BG7NZL K1ABC -12` at 1320 Hz in even slot 0, then click OK on it in odd slot 1.
    let p_rep = encode_message("BG7NZL K1ABC -12").unwrap();
    app.ft8_heard(&s, &p_rep, 13_200, -8, 6, 0);
    // Advance into odd slot 1 (+15.5 s from the stamp: 500 ms into the odd slot).
    now = 1_000 + 15_500;
    app.tick(now, &live, &s);
    // Highlight the heard row (second-to-last, above the new odd slot title).
    app.key_down(Key::Up, now + 20, &s);
    app.key_up(Key::Up, now + 40, &s);
    // Click OK -> TX2 `K1ABC BG7NZL OL63`, following the peer's 1320 Hz (Hold Off), sent in the odd slot.
    app.key_down(Key::Menu, now + 60, &s);
    app.key_up(Key::Menu, now + 80, &s);
    assert_eq!(app.set.ft8_tx_hz, 1320, "Hold Off follows peer audio Hz");
    assert!(matches!(app.screen(), Screen::Ft8(v) if v.tx));
    let ft8_list = s.data().ft8().unwrap();
    match ft8_list.at(ft8_list.len() - 1) {
        Some(ft8::Item::Tx { hz, text, len }) => {
            assert_eq!(hz, 1_320);
            assert_eq!(&text[..len as usize], b"K1ABC BG7NZL OL63");
        }
        other => panic!("expected TX2 grid line, got {other:?}"),
    }

    // Hardware finishes 79 symbols (`tx_done: 0 -> 1`). Nothing is logged yet: they have not replied.
    now += 13_200;
    live.mode = ferrite_core::msg::ModeLive::Ft8 { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 1 };
    app.tick(now, &live, &s);
    assert_eq!(s.data().ft8_qsos(), 0);

    // Even slot 2: they send us a report (`BG7NZL K1ABC -10`).
    now = 1_000 + 30_500;
    app.tick(now, &live, &s);
    let p_report = encode_message("BG7NZL K1ABC -10").unwrap();
    app.ft8_heard(&s, &p_report, 13_200, -8, 6, 0);

    // Odd slot 3: we answer with `K1ABC BG7NZL R-08`.
    now = 1_000 + 45_500;
    app.tick(now, &live, &s);
    assert!(matches!(app.screen(), Screen::Ft8(v) if v.tx));
    match ft8_list.at(ft8_list.len() - 1) {
        Some(ft8::Item::Tx { hz, text, len }) => {
            assert_eq!(hz, 1_320);
            assert_eq!(&text[..len as usize], b"K1ABC BG7NZL R-08");
        }
        other => panic!("expected R-08 line, got {other:?}"),
    }
    now += 13_200;
    live.mode = ferrite_core::msg::ModeLive::Ft8 { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 2 };
    app.tick(now, &live, &s);
    assert_eq!(s.data().ft8_qsos(), 0);

    // Even slot 4: they roger our report (`BG7NZL K1ABC R-05`).
    now = 1_000 + 60_500;
    app.tick(now, &live, &s);
    let p_rr = encode_message("BG7NZL K1ABC R-05").unwrap();
    app.ft8_heard(&s, &p_rr, 13_200, -6, 6, 0);

    // Odd slot 5: we send `RR73`.
    now = 1_000 + 75_500;
    app.tick(now, &live, &s);
    assert!(matches!(app.screen(), Screen::Ft8(v) if v.tx));
    match ft8_list.at(ft8_list.len() - 1) {
        Some(ft8::Item::Tx { hz, text, len }) => {
            assert_eq!(hz, 1_320);
            assert_eq!(&text[..len as usize], b"K1ABC BG7NZL RR73");
        }
        other => panic!("expected RR73 line, got {other:?}"),
    }

    // Our RR73 finishes on air: the QSO is logged, then one courtesy 73 follows.
    now += 13_200;
    live.mode = ferrite_core::msg::ModeLive::Ft8 { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 3 };
    app.tick(now, &live, &s);
    assert_eq!(s.data().ft8_qsos(), 1);
    let q_done = s.data().ft8_qso(0).unwrap();
    assert!(!q_done.doubtful);
    assert_eq!(q_done.peer_call.as_str(), "K1ABC");
    assert_eq!(q_done.rst_sent, -8);
    assert_eq!(q_done.rst_rcvd, -5);
    assert_eq!(q_done.stage, 6);

    // Even slot 6 schedules the courtesy 73; odd slot 7 sends it.
    now = 1_000 + 90_500;
    app.tick(now, &live, &s);
    now = 1_000 + 105_500;
    app.tick(now, &live, &s);
    match ft8_list.at(ft8_list.len() - 1) {
        Some(ft8::Item::Tx { text, len, .. }) => assert_eq!(&text[..len as usize], b"K1ABC BG7NZL 73"),
        other => panic!("expected final 73 line, got {other:?}"),
    }
    now += 13_200;
    live.mode = ferrite_core::msg::ModeLive::Ft8 { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done: 4 };
    app.tick(now, &live, &s);
    assert_eq!(s.data().ft8_qsos(), 1, "the final 73 does not duplicate the record");

    // Open settings -> row 5 Records -> list & detail view. A key after the long quiet spell wakes the screen.
    app.key_down(Key::Up, now + 5, &s);
    app.key_up(Key::Up, now + 20, &s);
    now += 100;
    app.key_down(Key::Menu, now + 50, &s);
    now += 750;
    app.tick(now, &live, &s);
    app.key_up(Key::Menu, now, &s);
    assert!(matches!(app.screen(), Screen::Ft8(v) if v.opt == 1), "long OK opens settings");
    app.key_down(Key::Digit(5), now + 50, &s);
    app.key_up(Key::Digit(5), now + 80, &s);
    assert!(matches!(app.screen(), Screen::Ft8(v) if v.opt == 5), "5 selects Records");
    app.key_down(Key::Menu, now + 100, &s);
    app.key_up(Key::Menu, now + 130, &s);
    assert!(matches!(app.screen(), Screen::Ft8Records(r) if !r.detail));
    app.key_down(Key::Menu, now + 160, &s);
    app.key_up(Key::Menu, now + 190, &s);
    assert!(matches!(app.screen(), Screen::Ft8Records(r) if r.detail));
}
