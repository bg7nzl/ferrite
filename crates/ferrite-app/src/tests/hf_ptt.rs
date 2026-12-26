//! HF-6, HF-23, HF-24, APRS-18.1 with slot C active (Discord report, Ken, 0.9.11: with C, the APRS slot, active in HF
//! mode, APRS kept going and PTT B left HF mode; 0.9.12: locked, PTT opened Send Message; 0.9.14: the same on a
//! satellite's pass page).

use super::*;
use crate::aprs::APRS_SLOT;
use crate::screens::activity::Mode;
use crate::screens::nav::Dest;
use ferrite_core::keys::{PTT_A, PTT_ACTIVE, PTT_B};
use ferrite_core::txplan::{Refusal, Region};

/// HF mode with slot C active: C the APRS slot (APRS mode on) or, `aprs` false, a plain VFO.
fn hf_on_c(aprs: bool) -> T {
    let mut t = T::new();
    t.app.radio.tx_built = true;
    t.app.set_region(Some(Region::Us), false);
    if aprs {
        t.app.set_aprs_mode(true);
        t.wait(100);
    }
    t.tap(Key::Slot);
    t.tap(Key::Slot);
    assert_eq!(t.app.active(), APRS_SLOT);
    assert_eq!(t.app.aprs_slot(APRS_SLOT), aprs);
    t.open(Dest::HfMode);
    assert!(matches!(t.app.screen(), Screen::Hf(_)));
    t.cmds();
    t
}

fn refused(t: &T) -> Option<Refusal> {
    match t.app.screen() {
        Screen::TxRefused(r) => Some(r.why),
        _ => None,
    }
}

/// One press and release of PTT `k`, the screen while held and the Radio task's commands.
fn ptt(t: &mut T, k: u8) -> (Screen, Vec<RadioCmd>) {
    let s = store();
    t.app.key_down(Key::Ptt(k), t.t, &s);
    t.wait(200);
    let held = t.app.screen();
    t.app.key_up(Key::Ptt(k), t.t, &s);
    t.wait(200);
    (held, t.cmds())
}

/// HF-23, HF-24 (Discord report): in HF mode on an SI4732 frequency every PTT refuses "Receive only here" and BACK
/// returns to HF mode, whichever slot is active, C the APRS slot included: none goes home, keys a slot or opens
/// APRS compose.
#[test]
fn hf_23_every_ptt_stays_in_hf_mode_with_c_active() {
    for aprs in [true, false] {
        for k in [PTT_A, PTT_B, PTT_ACTIVE] {
            let mut t = hf_on_c(aprs);
            let (held, c) = ptt(&mut t, k);
            assert_eq!(refused(&t).or(match held {
                Screen::TxRefused(r) => Some(r.why),
                _ => None,
            }), Some(Refusal::ReceiveOnlyHere), "aprs {aprs}, PTT {k}: {held:?}");
            assert!(!c.iter().any(|c| matches!(c, RadioCmd::Transmit { on: true, .. })), "aprs {aprs}, PTT {k}: {c:?}");
            t.tap(Key::Exit);
            assert!(matches!(t.app.screen(), Screen::Hf(_)), "aprs {aprs}, PTT {k}: {:?}", t.app.screen());
        }
    }
}

/// HF-23 (Discord report): in HF mode on 10 m FM any PTT transmits on the HF frequency (slot 3), with C, A or B
/// active, never on slot B or C, and the release returns to HF mode.
#[test]
fn hf_23_every_ptt_keys_the_hf_frequency() {
    for active in [0u8, 1, 2] {
        for k in [PTT_A, PTT_B, PTT_ACTIVE] {
            let mut t = hf_on_c(true);
            if active != APRS_SLOT {
                t.app.active = active;
            }
            t.app.set.hf.freq = ferrite_core::freq::mhz(29) + 60_000;
            t.app.set.hf.mode = crate::screens::hf::FM;
            let (held, c) = ptt(&mut t, k);
            assert!(matches!(held, Screen::Transmit(_)), "active {active}, PTT {k}: {held:?}");
            assert!(c.contains(&RadioCmd::Transmit { slot: 3, on: true }), "active {active}, PTT {k}: {c:?}");
            assert!(!c.iter().any(|c| matches!(c, RadioCmd::Transmit { slot: 0..=2, on: true })), "active {active}, PTT {k}: {c:?}");
            assert!(matches!(t.app.screen(), Screen::Hf(_)), "active {active}, PTT {k}: {:?}", t.app.screen());
        }
    }
}

/// HF-23.2 (Discord report): on a screen over HF mode (its recent list, the Status page) every PTT is still HF
/// mode's: it refuses "Receive only here" on the SI4732's frequency, never going home to key slot B (PTT B) or the
/// active slot, and HF mode stays on; BACK returns to the screen it was on.
#[test]
fn hf_23_2_ptt_over_hf_mode_stays_in_hf_mode() {
    for over in [Dest::Status, Dest::HfRecent] {
        for aprs in [true, false] {
            for k in [PTT_A, PTT_B, PTT_ACTIVE] {
                let mut t = hf_on_c(aprs);
                t.open(over);
                let here = t.app.screen();
                assert_eq!(t.app.radio.mode, Mode::Hf);
                let (held, c) = ptt(&mut t, k);
                let what = std::format!("{over:?}, aprs {aprs}, PTT {k}: {held:?} {c:?}");
                assert_eq!(refused(&t), Some(Refusal::ReceiveOnlyHere), "{what}");
                assert!(matches!(held, Screen::TxRefused(r) if r.slot == 3), "{what}");
                assert!(!c.iter().any(|c| matches!(c, RadioCmd::Transmit { on: true, .. } | RadioCmd::Hf { on: false, .. })), "{what}");
                assert_eq!(t.app.radio.mode, Mode::Hf, "{what}");
                t.tap(Key::Exit);
                assert_eq!(t.app.screen(), here, "{what}");
            }
        }
    }
}

/// HF-23.2 (Discord report): over HF mode on 10 m FM, PTT B keys HF mode's frequency (slot 3), not slot B, and
/// the release returns to the screen it was on, still in HF mode.
#[test]
fn hf_23_2_ptt_b_over_hf_mode_keys_the_hf_frequency() {
    let mut t = hf_on_c(true);
    t.app.set.hf.freq = ferrite_core::freq::mhz(29) + 60_000;
    t.app.set.hf.mode = crate::screens::hf::FM;
    t.open(Dest::Status);
    let (held, c) = ptt(&mut t, PTT_B);
    assert!(matches!(held, Screen::Transmit(_)), "{held:?}");
    assert!(c.contains(&RadioCmd::Transmit { slot: 3, on: true }), "{c:?}");
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::Transmit { slot: 0..=2, on: true } | RadioCmd::Hf { on: false, .. })), "{c:?}");
    assert!(matches!(t.app.screen(), Screen::Status(_)), "{:?}", t.app.screen());
    assert_eq!(t.app.radio.mode, Mode::Hf);
}

/// HF-6.1 (Discord report): with C the active APRS slot, HF mode pauses APRS: automatic transmissions (TX-51),
/// receive and its decoder, and the Status page says "Paused: HF mode"; BACK resumes them.
#[test]
fn hf_6_1_aprs_paused_with_c_active() {
    let mut t = hf_on_c(true);
    assert!(t.app.auto_tx_paused(), "TX-51: beacons and messages wait");
    assert!(!t.app.aprs_decoding(), "APRS receive and its decoder pause");
    t.open(Dest::Status);
    let s = store();
    let dev = ferrite_core::msg::Device::default();
    let mut l = crate::term::cmd::Line::new();
    let mut lines = std::string::String::new();
    let mut i = 0;
    while crate::uistate::line(&t.app, &s, &dev, &t.live, i, &mut l) && i < 200 {
        lines.push_str(&std::string::String::from_utf8_lossy(l.as_bytes()));
        lines.push('\n');
        i += 1;
    }
    assert!(lines.contains("Paused: HF mode"), "{lines}");
    t.tap(Key::Exit);
    t.tap(Key::Exit);
    t.wait(200);
    assert_ne!(t.app.radio.mode, Mode::Hf);
    assert!(!t.app.auto_tx_paused());
    assert!(t.app.aprs_decoding(), "out of HF mode: APRS receives again");
}

/// HF-6.1: the decoder runs for APRS mode, KISS or a channel flagged APRS, and stops in HF mode whichever
/// source holds it.
#[test]
fn aprs_decoding_is_the_sources_and_stops_in_hf_mode() {
    let mut t = T::new();
    t.app.radio.tx_built = true;
    t.app.set_region(Some(Region::Us), false);
    assert!(!t.app.aprs_decoding());
    // APRS mode: decoding, off in HF mode, on again back home.
    t.app.set_aprs_mode(true);
    t.wait(100);
    assert!(t.app.aprs_decoding());
    t.open(Dest::HfMode);
    assert!(!t.app.aprs_decoding());
    t.tap(Key::Exit);
    t.wait(200);
    assert!(!matches!(t.app.screen(), Screen::Hf(_)));
    assert!(t.app.aprs_decoding());
    t.app.set_aprs_mode(false);
    t.wait(100);
    assert!(!t.app.aprs_decoding());
    // KISS: decoding, off in HF mode.
    t.app.set.kiss_port = 1;
    t.wait(100);
    assert!(t.app.kiss_on());
    assert!(t.app.aprs_decoding());
    t.open(Dest::HfMode);
    assert!(!t.app.aprs_decoding());
    t.tap(Key::Exit);
    t.wait(200);
    assert!(t.app.aprs_decoding());
    t.app.set.kiss_port = 0;
    t.wait(100);
    assert!(!t.app.aprs_decoding());
    // A channel flagged APRS on the active slot: decoding without APRS mode, off in HF mode.
    let mut ch = crate::chan::channel(5, crate::chan::NO_ZONE, ferrite_core::freq::mhz(144) + 39_000, "APRS", crate::slot::DEFAULT_CFG);
    ch.flags |= crate::chan::FLAG_APRS;
    t.app.slots[0].ch = Some(ch);
    t.app.slots[0].vfo_mode = false;
    t.app.active = 0;
    assert!(t.app.aprs_decoding());
    t.open(Dest::HfMode);
    assert!(!t.app.aprs_decoding());
}

/// Screens that override `View::ptt` and call `nav::transmit`: over HF mode they must keep HF-23.2's HF
/// semantics (refuse as HF-24, never leave HF, never key a slot or APRS compose).
#[derive(Clone, Copy, Debug)]
enum Over {
    Confirm,
    About,
    PinSet,
    PinChange,
    PinUnlock,
    Link,
    Sstv,
    Xb,
}

fn open_hf_overlay(t: &mut T, o: Over) -> Screen {
    match o {
        Over::Confirm => t.open(Dest::Confirm),
        Over::About => t.open(Dest::About),
        Over::PinSet => {
            t.app.push_back();
            t.app.screen = Screen::Pin(crate::screens::pin::Pin::set(1));
            t.wait(10);
        }
        Over::PinChange => {
            t.app.set.pin_len = 4;
            t.app.push_back();
            t.app.screen = Screen::Pin(crate::screens::pin::Pin::change(&t.app));
            t.wait(10);
        }
        Over::PinUnlock => {
            t.app.push_back();
            t.app.screen = Screen::Pin(crate::screens::pin::Pin::unlock());
            t.wait(10);
        }
        Over::Link => t.open(Dest::LinkStatus),
        Over::Sstv => t.open(Dest::Sstv),
        Over::Xb => t.open(Dest::Crossband),
    }
    let _ = t.cmds();
    t.app.screen()
}

const OVERLAYS: [Over; 8] = [
    Over::Confirm,
    Over::About,
    Over::PinSet,
    Over::PinChange,
    Over::PinUnlock,
    Over::Link,
    Over::Sstv,
    Over::Xb,
];

/// HF-23.2: every screen over HF mode that calls `nav::transmit` refuses on the SI4732 frequency with HF's own
/// slot (3), active A and C (APRS slot) and PTT A/B alike; no HF off command, BACK to the overlay then HF.
#[test]
fn hf_23_2_all_ptt_overlays_stay_in_hf_mode() {
    for o in OVERLAYS {
        for (active, aprs) in [(0u8, false), (APRS_SLOT, true)] {
            for k in [PTT_A, PTT_B] {
                let mut t = hf_on_c(aprs);
                t.app.active = active;
                let here = open_hf_overlay(&mut t, o);
                assert_eq!(t.app.radio.mode, Mode::Hf, "{o:?} over HF");
                let (held, c) = ptt(&mut t, k);
                let what = std::format!("{o:?}, active {active}, PTT {k}: held {held:?}, cmds {c:?}");
                assert_eq!(refused(&t), Some(Refusal::ReceiveOnlyHere), "{what}");
                assert!(matches!(held, Screen::TxRefused(r) if r.slot == 3), "{what}");
                assert!(matches!(t.app.screen(), Screen::TxRefused(r) if r.slot == 3), "{what}");
                assert!(
                    !c.iter().any(|c| matches!(c, RadioCmd::Hf { on: false, .. } | RadioCmd::Transmit { on: true, .. })),
                    "{what}"
                );
                assert_eq!(t.app.radio.mode, Mode::Hf, "{what}");
                t.tap(Key::Exit);
                assert_eq!(t.app.screen(), here, "{what}");
                t.tap(Key::Exit);
                assert!(matches!(t.app.screen(), Screen::Hf(_)), "{what}: {:?}", t.app.screen());
            }
        }
    }
}

/// HF-23.2: the same overlays on 10 m FM key HF's slot 3 (never slot A, B or C), the release returns to the
/// overlay and HF stays on; BACK then returns to HF mode.
#[test]
fn hf_23_2_all_ptt_overlays_key_hf_on_10m_fm() {
    for o in OVERLAYS {
        for (active, aprs) in [(0u8, false), (APRS_SLOT, true)] {
            for k in [PTT_A, PTT_B] {
                let mut t = hf_on_c(aprs);
                t.app.active = active;
                t.app.set.hf.freq = ferrite_core::freq::mhz(29) + 60_000;
                t.app.set.hf.mode = crate::screens::hf::FM;
                let here = open_hf_overlay(&mut t, o);
                let (held, c) = ptt(&mut t, k);
                let what = std::format!("{o:?}, active {active}, PTT {k}: held {held:?}, cmds {c:?}");
                assert!(matches!(held, Screen::Transmit(_)), "{what}");
                assert!(c.contains(&RadioCmd::Transmit { slot: 3, on: true }), "{what}");
                assert!(
                    !c.iter().any(|c| matches!(
                        c,
                        RadioCmd::Transmit { slot: 0..=2, on: true } | RadioCmd::Hf { on: false, .. }
                    )),
                    "{what}"
                );
                assert_eq!(t.app.screen(), here, "{what}");
                assert_eq!(t.app.radio.mode, Mode::Hf, "{what}");
                t.tap(Key::Exit);
                assert!(matches!(t.app.screen(), Screen::Hf(_)), "{what}: {:?}", t.app.screen());
            }
        }
    }
}
