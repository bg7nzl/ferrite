//! Quick mute (HOME-15): \* on home mutes or unmutes the active slot; the slot still receives.

use super::*;
use crate::persist::{Persist, Sink};

/// The App's commands of one kind: the quick mute masks sent.
fn mutes(t: &mut T) -> Vec<u8> {
    t.cmds().into_iter().filter_map(|c| if let RadioCmd::Mute(m) = c { Some(m) } else { None }).collect()
}

/// HOME-15, HOME-15.1: \* mutes the active slot, \* again turns off and a third \* on again; the mask goes to
/// the Radio task; the state word says Muted, or RX muted while it receives (its S-meter and squelch carry on); the
/// mute stays with its slot across SLOT, each slot its own.
#[test]
fn star_mutes_the_active_slot() {
    let mut t = T::new();
    t.app.set.backlight = 0;
    t.tap(Key::Star);
    assert_eq!(mutes(&mut t), [0b001]);
    assert_eq!(t.app.state(0, &t.live), ("Muted", ferrite_ui::gfx::AMBER));
    t.live.slots[0].squelch_open = true;
    t.live.slots[0].rssi = -80;
    t.wait(100);
    assert_eq!(t.app.state(0, &t.live).0, "RX muted", "still receives");
    t.tap(Key::Slot);
    assert_eq!(t.app.active(), 1);
    assert_eq!(t.app.state(0, &t.live).0, "RX muted", "A keeps its mute");
    assert_eq!(t.app.state(1, &t.live).0, "idle");
    t.tap(Key::Star);
    assert_eq!(mutes(&mut t), [0b011], "B muted too");
    t.tap(Key::Slot);
    t.tap(Key::Slot);
    t.tap(Key::Star);
    assert_eq!(mutes(&mut t), [0b010], "A off (no longer muted), B still muted");
    assert_eq!(t.app.state(0, &t.live).0, "Off");
    t.tap(Key::Star);
    assert_eq!(mutes(&mut t), [0b010], "A on again");
    assert_eq!(t.app.state(0, &t.live).0, "RX");
}

/// HOME-15: RAM only: nothing saved changes, and a new App (a power cycle) starts with nothing muted.
#[test]
fn mute_is_never_saved() {
    struct V(Vec<u8>);
    impl Sink for V {
        fn put(&mut self, b: &[u8]) {
            self.0.extend_from_slice(b);
        }
    }
    let mut t = T::new();
    let save = |t: &T| {
        let mut v = V(Vec::new());
        t.app.save_state(&mut v);
        t.app.settings().save(&mut v);
        v.0
    };
    let before = save(&t);
    t.tap(Key::Star);
    assert_eq!(save(&t), before);
    let t = T::new();
    assert_eq!(t.app.state(0, &t.live).0, "idle");
}

/// KEY-18, SCAN-11, HOME-17: \* on a scanning slot still skips the hit (no mute), and hold \* there does nothing
/// (no quick menu); off the scan, hold \* opens the quick menu, which mutes nothing either.
#[test]
fn star_keeps_skip_and_hold_star_is_the_quick_menu() {
    let mut t = T::new();
    t.live.slots[0].scanning = true;
    t.live.slots[0].squelch_open = true;
    t.wait(100);
    t.cmds();
    t.tap(Key::Star);
    let c = t.cmds();
    assert!(c.contains(&RadioCmd::ScanSkip { slot: 0 }), "{c:?}");
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::Mute(_))), "{c:?}");
    let rev = t.app.slot(0).cfg().reverse;
    t.hold(Key::Star);
    assert!(t.app.qmenu.is_none(), "no quick menu while scanning");
    assert_eq!(t.app.slot(0).cfg().reverse, rev, "and no reverse");
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::ScanSkip { .. })), "a hold skips nothing");
    t.live.slots[0].scanning = false;
    t.live.slots[0].squelch_open = false;
    t.wait(100);
    t.hold(Key::Star);
    assert!(t.app.qmenu.is_some(), "the quick menu");
    assert_eq!(t.app.slot(0).cfg().reverse, rev, "hold * alone doesn't toggle reverse any more");
    assert!(mutes(&mut t).is_empty());
}

/// HOME-15, PIN-5: muting changes nothing stored, so channel-only mode allows it.
#[test]
fn mute_in_channel_only_mode() {
    let mut t = T::new();
    t.app.set.chan_only = true;
    t.tap(Key::Star);
    assert_eq!(mutes(&mut t), [0b001]);
}


/// PIN-11 (ferrite#604): only the blocking power-on PIN locks the radio, whether it is the screen up or under
/// one opened over it; an unlock/set/off PIN purpose is not the power-on lock.
#[test]
fn pin_lock_is_the_blocking_pin_on_screen_or_in_back() {
    let mut t = T::new();
    assert!(!t.app.pin_locked());
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.power_on(true);
    assert!(matches!(t.app.screen(), Screen::Pin(_)) && t.app.pin_locked());
    t.app.open(Dest::EventLog);
    assert!(matches!(t.app.screen(), Screen::Log(_)));
    assert!(t.app.pin_locked(), "the power-on PIN under a screen opened over it still locks");
    let mut u = T::new();
    u.app.screen = Screen::Home;
    u.app.back[0] = Some(Screen::Pin(crate::screens::pin::Pin::unlock()));
    assert!(!u.app.pin_locked(), "a non-blocking PIN in BACK is not the power-on lock");
    for pin in [crate::screens::pin::Pin::set(1), crate::screens::pin::Pin::off(), crate::screens::pin::Pin::leave()] {
        u.app.screen = Screen::Pin(pin);
        assert!(!u.app.pin_locked());
    }
}

/// PIN-11 (ferrite#604): at dequeue behind the PIN every transmit start is dropped, while every stop and every
/// other command passes (including zero-audio FTX, zero-window carrier, TxCut and Crossband(None)).
#[test]
fn pin_dequeue_drops_tx_starts_and_keeps_stops() {
    let mut t = T::new();
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.power_on(true);
    assert!(t.app.pin_locked());
    let xb = t.app.set.xb;
    let blocked = [
        RadioCmd::Transmit { slot: 0, on: true },
        RadioCmd::TransmitData { slot: 2, power: 1, on: true },
        RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 1, power: 0 },
        RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 1, power: 0 },
        RadioCmd::SatCarrier { audio_hz: 1, power: 0, on_ms: 100, tone: 0 },
        RadioCmd::Crossband(Some(xb)),
        RadioCmd::DtmfSend { len: 3 },
        RadioCmd::ToneBurst { on: true },
        RadioCmd::Dtmf { key: b'5', on: true },
        RadioCmd::Chime { sound: 3, level: 11 },
    ];
    let allowed = [
        RadioCmd::Transmit { slot: 0, on: false },
        RadioCmd::TxCut { slot: 0 },
        RadioCmd::TransmitData { slot: 2, power: 0, on: false },
        RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 },
        RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 },
        RadioCmd::SatCarrier { audio_hz: 0, power: 0, on_ms: 100, tone: 0 },
        RadioCmd::SatCarrier { audio_hz: 1, power: 0, on_ms: 0, tone: 0 },
        RadioCmd::Crossband(None),
        RadioCmd::ToneBurst { on: false },
        RadioCmd::Dtmf { key: b'5', on: false },
        RadioCmd::Beep { hz: 440, ms: 80 },
        RadioCmd::Beep { hz: crate::ALERT_HZ, ms: crate::ALERT_MS },
        RadioCmd::TxPlan { tx: 146_520_000, region: 0, extend: false, confirmed: false },
    ];
    for c in blocked.iter().chain(allowed.iter()) {
        assert_eq!(t.app.pin_blocks_cmd(c), blocked.contains(c), "{c:?}");
        t.app.out.push(*c);
    }
    let got: Vec<RadioCmd> = std::iter::from_fn(|| t.app.pop_cmd()).collect();
    assert_eq!(got, allowed.to_vec());
}

/// PIN-11 (ferrite#604): a transmit start queued before the PIN came up is never handed out behind it, nor after
/// the PIN goes (it was dropped at dequeue, not kept to fire later).
#[test]
fn pin_drops_a_queued_start_that_waited_for_it() {
    let mut t = T::new();
    t.app.out.push(RadioCmd::Transmit { slot: 0, on: true });
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.power_on(true);
    assert!(t.app.pin_locked());
    assert_eq!(t.app.pop_cmd(), None, "the queued key-up never leaves behind the PIN");
    t.app.screen = Screen::Home;
    assert_eq!(t.app.pop_cmd(), None, "nor after it");
}

/// PIN-11 (ferrite#604): the generic start checks map the PIN to Locked at ptt_refusal: PTT, DTMF, APRS/KISS,
/// SSTV and remote key-ups neither key nor fake a key-up.
#[test]
fn pin_refuses_all_generic_starts_without_faking_keyed() {
    use crate::remote::BY_CABLE;
    use crate::screens::transmit::{data_key, dial, ptt_refusal, sstv_key};
    use ferrite_core::keys::PTT_A;
    use ferrite_core::txplan::{Refusal, Region};
    let mut t = T::new();
    t.app.radio.tx_built = true;
    t.app.set_region(Some(Region::Us), false);
    t.app.set_callsign(b"VE7GPL");
    t.app.set_aprs_mode(true);
    let s = store();
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.power_on(true);
    assert_eq!(ptt_refusal(&t.app, 0), Some(Refusal::Locked));
    // A person's PTT over a screen opened over the PIN goes through the generic checks: refused Locked, never keyed.
    t.app.open(Dest::EventLog);
    assert!(t.app.pin_locked());
    let _ = t.cmds();
    t.app.key_down(Key::Ptt(PTT_A), t.t, &s);
    assert_eq!(t.app.radio.keyed, None, "no fake key-up");
    assert!(matches!(t.app.screen(), Screen::TxRefused(r) if r.why == Refusal::Locked), "{:?}", t.app.screen());
    t.app.key_up(Key::Ptt(PTT_A), t.t + 100, &s);
    let c = t.cmds();
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::Transmit { on: true, .. } | RadioCmd::TransmitData { on: true, .. } | RadioCmd::TxPlan { .. })), "{c:?}");
    // The other generic starters.
    assert!(!dial(&mut t.app, 0, &[1, 2, 3]), "DTMF refused");
    assert!(!data_key(&mut t.app, crate::aprs::APRS_SLOT, 0, b"Beacon"), "APRS refused");
    assert!(!data_key(&mut t.app, 0, 0, b"KISS"), "KISS refused");
    assert!(!sstv_key(&mut t.app, 0, 0), "SSTV refused");
    assert!(!t.app.radio.data_keyed, "no fake data key-up");
    assert_eq!(t.app.remote_key(0, BY_CABLE, t.t, &s), Err("transmit locked"));
    assert!(!t.app.remote_keyed() && t.app.radio.keyed.is_none());
    let c = t.cmds();
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::Transmit { on: true, .. } | RadioCmd::TransmitData { on: true, .. } | RadioCmd::TxPlan { .. } | RadioCmd::DtmfSend { .. })), "{c:?}");
}

/// PIN-11 (ferrite#604): a generic voice key-up already held when the PIN comes up is unkeyed by the tick, before
/// VOX or a screen can schedule; a remote KEY off still unkeys behind the PIN.
#[test]
fn pin_tick_unkeys_keyed_voice_and_remote_off_still_unkeys() {
    use crate::remote::{BY_CABLE, RemoteEnd};
    use ferrite_core::keys::PTT_A;
    use ferrite_core::txplan::Region;
    let mut t = T::new();
    t.app.radio.tx_built = true;
    t.app.set_region(Some(Region::Us), false);
    let s = store();
    t.app.key_down(Key::Ptt(PTT_A), t.t, &s);
    assert_eq!(t.app.radio.keyed, Some(0));
    let _ = t.cmds();
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.power_on(true);
    assert!(t.app.pin_locked() && t.app.radio.keyed == Some(0), "power_on alone doesn't unkey");
    t.wait(100);
    assert_eq!(t.app.radio.keyed, None, "the tick unkeys behind the PIN");
    let c = t.cmds();
    assert!(c.contains(&RadioCmd::Transmit { slot: 0, on: false }), "{c:?}");
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::Transmit { on: true, .. })), "{c:?}");

    let mut r = T::new();
    r.app.radio.tx_built = true;
    r.app.set_region(Some(Region::Us), false);
    let s = store();
    let now = r.t;
    assert_eq!(r.app.remote_key(0, BY_CABLE, now, &s), Ok(0));
    assert!(r.app.remote_keyed() && r.app.radio.keyed == Some(0));
    let _ = r.cmds();
    (r.app.set.pin, r.app.set.pin_len, r.app.set.pin_mode) = (1234, 4, 1);
    r.app.power_on(true);
    assert!(r.app.pin_locked());
    r.app.remote_unkey(RemoteEnd::Off, now + 50, &s);
    assert!(!r.app.remote_keyed());
    assert_eq!(r.app.radio.keyed, None);
    let c = r.cmds();
    assert!(c.contains(&RadioCmd::Transmit { slot: 0, on: false }), "KEY off's stop is not filtered: {c:?}");
}

/// PIN-11, MODE-1, MODE-2: behind the PIN no mode is wanted; the existing crossband cleanup also runs and clears
/// xb_on, so unlocking does not start the repeater again.
#[test]
fn pin_wants_no_mode_and_stops_crossband_without_restoring_it() {
    use crate::screens::activity::Mode;
    use crate::screens::nav::Dest;
    use ferrite_core::txplan::Region;
    let mut t = T::new();
    t.app.radio.tx_built = true;
    t.app.set_region(Some(Region::Us), false);
    t.app.set_callsign(b"VA3ABC");
    t.app.open(Dest::Crossband);
    t.tap(Key::Hash);
    assert_eq!(t.app.radio.mode, Mode::Xb);
    assert!(t.app.radio.xb_on);
    let _ = t.cmds();
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.screen = Screen::Pin(crate::screens::pin::Pin::power_on());
    assert!(t.app.pin_locked());
    assert_eq!(t.app.wanted_mode(), Mode::Off, "no mode wanted behind the PIN");
    t.wait(100);
    assert_eq!(t.app.radio.mode, Mode::Off);
    assert!(!t.app.radio.xb_on, "PIN clears the repeater state");
    let c = t.cmds();
    assert!(c.contains(&RadioCmd::Crossband(None)), "{c:?}");
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::Crossband(Some(_)))), "{c:?}");
    for d in [1, 2, 3, 4] {
        t.tap(Key::Digit(d));
    }
    t.tap(Key::Menu);
    t.wait(100);
    assert!(!t.app.pin_locked());
    assert!(!t.app.radio.xb_on);
    assert_ne!(t.app.radio.mode, Mode::Xb);
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::Crossband(Some(_)))), "unlock does not restore the repeater");
}

/// PIN-11 (ferrite#604): while the power-on PIN is up every slot is muted and APRS sends nothing, beacons and
/// APRS mode on or not; the right PIN gives the speaker and APRS back.
#[test]
fn power_on_pin_mutes_and_holds_aprs() {
    use crate::aprs_live::Sending;
    let mut t = T::new();
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.set.aprs_mode = true;
    t.app.power_on(true);
    assert!(matches!(t.app.screen(), Screen::Pin(_)) && t.app.pin_locked());
    t.wait(100);
    assert_eq!(mutes(&mut t).last(), Some(&0b111), "every slot muted behind the PIN");
    assert_eq!(t.app.aprs_sending(), Sending::Nothing);
    for d in [1, 2, 3, 4] {
        t.tap(Key::Digit(d));
    }
    t.tap(Key::Menu);
    t.wait(100);
    assert!(!t.app.pin_locked());
    assert_eq!(mutes(&mut t).last(), Some(&0), "unmuted once unlocked");
    assert_eq!(t.app.aprs_sending(), Sending::All);
}

/// PIN-11 (ferrite#604): the PIN mute is the Radio task's mask only (self.mute is untouched); unlocking restores
/// the quick mutes and radio-monitor-off mask that were in force.
#[test]
fn pin_mute_restores_quick_mute_and_monitor_off() {
    use crate::aprs_live::Sending;
    use crate::screens::activity::Mode;
    use ferrite_core::freq::mhz;
    use ferrite_core::txplan::Region;
    let mut t = T::new();
    t.app.set_region(Some(Region::Us), false);
    // Slot B plays broadcast FM; radio monitor off mutes A and C while it plays (BCR-4).
    t.app.set_vfo(1, mhz(99) + 10_000);
    t.wait(100);
    assert_eq!(t.app.bcast_slot(), Some(1));
    assert_eq!(t.app.radio.mode, Mode::Fm);
    assert!(t.app.radio.fm_on);
    t.app.set.fm_monitor = false;
    t.app.mute = 0b001;
    let before = t.app.radio_mute();
    assert_eq!(before, 0b101, "A's quick mute and monitor off mutes A+C");
    let _ = t.cmds();
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.set.aprs_mode = true;
    t.app.power_on(true);
    assert!(t.app.pin_locked());
    assert_eq!(t.app.radio_mute(), 0b111);
    assert_eq!(t.app.mute, 0b001, "the PIN mask doesn't write self.mute");
    t.wait(100);
    assert_eq!(mutes(&mut t).last(), Some(&0b111));
    assert_eq!(t.app.aprs_sending(), Sending::Nothing);
    for d in [1, 2, 3, 4] {
        t.tap(Key::Digit(d));
    }
    t.tap(Key::Menu);
    t.wait(100);
    assert!(!t.app.pin_locked());
    assert_eq!(t.app.mute, 0b001, "quick mute kept");
    assert_eq!(t.app.radio_mute(), before, "quick mute and monitor off mask restored");
    assert_eq!(mutes(&mut t).last(), Some(&before));
    assert_eq!(t.app.aprs_sending(), Sending::All);
}

/// PIN-11: while the power-on PIN is up the APRS message Chime is dropped at dequeue while the visual toast,
/// inbox and log counts stay; key Beeps still pass, and unlocking brings the Chime back.
#[test]
fn pin_message_chime_is_dropped_beeps_pass_and_counts_stay() {
    use ferrite_core::tonegen::CHIME_DEFAULT;
    let mut t = T::new();
    (t.app.set.pin, t.app.set.pin_len, t.app.set.pin_mode) = (1234, 4, 1);
    t.app.set.key_beep = true;
    t.app.power_on(true);
    assert!(t.app.pin_locked());
    let (inbox, log) = (t.app.inbox, t.app.log_unread);
    let _ = t.cmds();
    t.app.notify_message(b"K1ABC", b"hello from APRS");
    assert!(t.app.toast.is_some(), "the visual toast is kept");
    assert_eq!(t.app.inbox, inbox + 1, "the inbox count is kept");
    assert_eq!(t.app.log_unread, log + 1, "the log count is kept");
    let c = t.cmds();
    assert!(
        !c.iter().any(|c| matches!(c, RadioCmd::Chime { .. })),
        "no APRS Chime behind the PIN: {c:?}"
    );

    // A key press's Beep still passes while locked, and typing the PIN unlocks and restores the Chime.
    t.tap(Key::Digit(1));
    let c = t.cmds();
    assert!(
        c.iter().any(|c| matches!(c, RadioCmd::Beep { hz, .. } if *hz == crate::KEY_BEEP_HZ)),
        "the key Beep still passes behind the PIN: {c:?}"
    );
    for d in [2, 3, 4] {
        t.tap(Key::Digit(d));
    }
    let _ = t.cmds();
    t.tap(Key::Menu);
    t.wait(100);
    assert!(!t.app.pin_locked());
    let _ = t.cmds();
    let (inbox, log) = (t.app.inbox, t.app.log_unread);
    t.app.notify_message(b"K1ABC", b"hello again");
    assert_eq!(t.app.inbox, inbox + 1);
    assert_eq!(t.app.log_unread, log + 1);
    let c = t.cmds();
    assert!(
        c.iter().any(|c| matches!(c, RadioCmd::Chime { sound, .. } if *sound == CHIME_DEFAULT)),
        "the Chime is back after unlock: {c:?}"
    );

}
