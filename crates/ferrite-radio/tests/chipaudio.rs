//! Audio out, transition by transition (decision 494; WATCH-3, SQL-9, SQL-18.10, HOME-15, BCR-24, SND-11, SND-13,
//! TX-46): on the chip owner simulator ([`ferrite_radio::chipsim`]: the firmware's own audio decision, the real chip
//! recipes, the sequencer's and path's plans), each transition the radio makes, then:
//!
//! - the audio out as the rules say (the simulator checks it after every tick: the slot heard has its chip receiving
//!   with the DAC on and REG_48 at stock's level, its REG_47 route open and the amp on; nothing heard, the routes
//!   muted and the amp on only for the broadcast), and what this transition should leave heard;
//! - no click: no REG_30 = 0 on a chip whose audio was open (the model's guard, SQL-18.10);
//! - its exact write sequence (every register write on both chips, pin, wait and speaker change, in order) against
//!   the checked-in golden in `tests/chipaudio/NAME.txt`: any change in order or values fails here. A change made on
//!   purpose is re-blessed with `FERRITE_BLESS=1 cargo nextest run -p ferrite-radio --test chipaudio`, and listed in
//!   its pull request.
//!
//! Then each past audio breakage that the simulator can model, as its own test (the `incident_` ones).

use ferrite_core::chipown::ChipMode;
use ferrite_radio::chipsim::{Ev, Excl, Key, Sim, AF_GAIN_RX, C};
use std::path::PathBuf;

const A: u8 = 0;
const B: u8 = 1;
const AWAY: u8 = 9;

fn bless() -> bool {
    std::env::var_os("FERRITE_BLESS").is_some_and(|v| v != "0")
}

fn ok(s: &mut Sim, evs: &[Ev]) {
    for &e in evs {
        if let Err(b) = s.step(e) {
            panic!("{e:?}: {b:?}\n  state: {}", s.state());
        }
    }
}

fn tick(s: &mut Sim, n: usize) {
    for _ in 0..n {
        ok(s, &[Ev::Tick]);
    }
}

fn tune(chip: u8, slot: u8, kind: u8) -> Ev {
    Ev::Tune { chip, slot: Some(slot), kind }
}

fn signal(slot: u8, open: bool) -> Ev {
    Ev::Signal { slot, open, toned: true }
}

/// A on chip 0 (VHF), B on chip 1 (UHF), settled, nothing heard.
fn two_slots() -> Sim {
    let mut s = Sim::new();
    ok(&mut s, &[tune(0, A, 0), tune(1, B, 0)]);
    s.settle().unwrap();
    s
}

/// [`two_slots`] with A heard.
fn a_heard() -> Sim {
    let mut s = two_slots();
    ok(&mut s, &[signal(A, true)]);
    tick(&mut s, 2);
    assert_eq!(s.heard.audio_chip, Some(0));
    s
}

/// The transition's write sequence against its golden.
fn golden(name: &str, s: &mut Sim, evs: &[Ev]) {
    s.record(true);
    ok(s, evs);
    let got = s.take_log().join("\n") + "\n";
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/chipaudio").join(format!("{name}.txt"));
    if bless() {
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("{name}: no golden (run with FERRITE_BLESS=1 to add it)"));
    if got != want {
        let (g, w): (Vec<_>, Vec<_>) = (got.lines().collect(), want.lines().collect());
        let at = g.iter().zip(&w).position(|(a, b)| a != b).unwrap_or(g.len().min(w.len()));
        panic!(
            "{name}: the write sequence changed at line {} (got {} lines, golden {}):\n  got:    {:?}\n  golden: {:?}\n(FERRITE_BLESS=1 re-blesses it, on purpose only)",
            at + 1,
            g.len(),
            w.len(),
            &g[at..g.len().min(at + 4)],
            &w[at..w.len().min(at + 4)]
        );
    }
}

/// The audio out holds now (the simulator's check, as after a tick), and chip `n` (or none) is the one heard.
fn heard(s: &Sim, n: Option<u8>) {
    if let Err(b) = s.check_audio() {
        panic!("{b:?}\n  state: {}", s.state());
    }
    assert_eq!(s.heard.audio_chip, n, "{}", s.state());
    if let Some(n) = n {
        let r = s.regs(n);
        assert!(r.mode() == ChipMode::Rx && r.dac() && r.route_open() && s.speaker && s.amp == [true; 2], "{}", s.state());
        assert_eq!(r.read(bk4829::reg::AF_GAIN), AF_GAIN_RX);
    }
}

/// No REG_30 = 0 on chip `n` meanwhile (its DAC kept on: no click).
fn no_click(s: &Sim, n: u8, offs: u32) {
    assert_eq!(s.regs(n).dac_offs, offs, "chip {n}: REG_30 went to 0 with its audio open");
}

// ----- the receive side -----

/// SQL-18.10: a scan step (a new frequency on the slot heard): the light retune, the route left open, no click.
#[test]
fn scan_step() {
    let mut s = a_heard();
    let offs = s.regs(0).dac_offs;
    golden("scan_step", &mut s, &[tune(0, A, 0), Ev::Tick]);
    heard(&s, Some(0));
    no_click(&s, 0, offs);
}

/// SCAN-*: the scan stops on a carrier: the slot heard from that tick.
#[test]
fn scan_stop() {
    let mut s = two_slots();
    golden("scan_stop", &mut s, &[tune(0, A, 0), Ev::Tick, signal(A, true), Ev::Tick]);
    heard(&s, Some(0));
}

/// SQL-18.10 (decision 494): a channel or VFO switch on the slot heard to another set-up (AM): receive kept on, no
/// click, still heard.
#[test]
fn channel_switch_other_setup() {
    let mut s = a_heard();
    let offs = s.regs(0).dac_offs;
    golden("channel_switch_other_setup", &mut s, &[tune(0, A, 2), Ev::Tick]);
    heard(&s, Some(0));
    no_click(&s, 0, offs);
}

/// SQL-18.10: a retune to the same set-up with the audio closed: light, as before.
#[test]
fn retune_same_setup_closed() {
    let mut s = two_slots();
    golden("retune_same_setup_closed", &mut s, &[tune(0, A, 0), Ev::Tick]);
    heard(&s, None);
}

/// SQL-18.10: a retune to another set-up with the audio closed: the full order, as before (REG_30 through 0).
#[test]
fn retune_other_setup_closed() {
    let mut s = two_slots();
    let offs = s.regs(0).dac_offs;
    golden("retune_other_setup_closed", &mut s, &[tune(0, A, 1), Ev::Tick]);
    heard(&s, None);
    assert_eq!(s.regs(0).dac_offs, offs + 1);
}

/// WATCH-3: the watch hops: A goes quiet, B (the other chip) opens: B heard, A's route muted.
#[test]
fn watch_hop_other_chip() {
    let mut s = a_heard();
    golden("watch_hop_other_chip", &mut s, &[signal(A, false), signal(B, true), Ev::Tick]);
    heard(&s, Some(1));
    assert!(!s.regs(0).route_open());
}

/// WATCH-3: a hop on one chip, from A (heard) to C (open): C heard on chip 0, no click.
#[test]
fn watch_hop_same_chip() {
    let mut s = a_heard();
    let offs = s.regs(0).dac_offs;
    golden("watch_hop_same_chip", &mut s, &[signal(C, true), tune(0, C, 0), Ev::Tick]);
    heard(&s, Some(0));
    no_click(&s, 0, offs);
}

/// A band change: slot A moves from chip 0 to chip 1 (a UHF frequency), chip 0 sleeps: A heard on chip 1.
#[test]
fn band_change_chip_swap() {
    let mut s = a_heard();
    golden("band_change_chip_swap", &mut s, &[tune(1, A, 0), Ev::Tune { chip: 0, slot: None, kind: 0 }, Ev::Tick]);
    heard(&s, Some(1));
    assert_eq!(s.regs(0).mode(), ChipMode::Off);
}

/// SQL-9: monitor on the active slot opens it with no carrier; off again closes it.
#[test]
fn monitor_on_off() {
    let mut s = two_slots();
    golden("monitor_on_off", &mut s, &[Ev::Monitor(true), Ev::Tick]);
    heard(&s, Some(0));
    ok(&mut s, &[Ev::Monitor(false), Ev::Tick]);
    heard(&s, None);
}

/// TONE (CTCSS/DCS on receive): a carrier without the tone isn't heard; with it, heard; the tone gone, quiet.
#[test]
fn tone_squelch_open_close() {
    let mut s = two_slots();
    golden("tone_squelch_open_close", &mut s, &[Ev::Signal { slot: A, open: true, toned: false }, Ev::Tick]);
    heard(&s, None);
    ok(&mut s, &[Ev::Signal { slot: A, open: true, toned: true }, Ev::Tick]);
    heard(&s, Some(0));
    ok(&mut s, &[Ev::Signal { slot: A, open: true, toned: false }, Ev::Tick]);
    heard(&s, None);
}

/// HOME-15: quick mute on the slot heard silences it (route muted, amp off); unmuted, heard again; off likewise.
#[test]
fn quick_mute_and_off() {
    let mut s = a_heard();
    golden("quick_mute_and_off", &mut s, &[Ev::Mute { slot: A, on: true }, Ev::Tick]);
    heard(&s, None);
    ok(&mut s, &[Ev::Mute { slot: A, on: false }, Ev::Tick]);
    heard(&s, Some(0));
    ok(&mut s, &[Ev::Off { slot: A, on: true }, Ev::Tick]);
    heard(&s, None);
}

/// BCR-7: the volume knob is analog, after the chips: no chip write, the audio as it was.
#[test]
fn volume_change() {
    let mut s = a_heard();
    let w = [s.regs(0).writes, s.regs(1).writes];
    golden("volume_change", &mut s, &[Ev::Volume(3), Ev::Volume(11)]);
    assert_eq!(w, [s.regs(0).writes, s.regs(1).writes]);
    heard(&s, Some(0));
}

/// PWR-*: Battery Save: asleep, nothing heard and the amp off; awake, the slot heard again.
#[test]
fn battery_save_sleep_wake() {
    let mut s = a_heard();
    golden("battery_save_sleep_wake", &mut s, &[Ev::Sleep, Ev::Tick]);
    assert!(!s.speaker && s.regs(0).mode() == ChipMode::Off);
    ok(&mut s, &[Ev::Wake]);
    tick(&mut s, 2);
    heard(&s, Some(0));
}

/// BCR-24: the broadcast beside: it plays with no slot heard; a slot heard takes the speaker at once; the broadcast
/// comes back after the slot's audio ends (2 s).
#[test]
fn broadcast_beside_a_slot() {
    let mut s = two_slots();
    golden("broadcast_beside_a_slot", &mut s, &[Ev::Bcast(true), Ev::Tick]);
    heard(&s, None);
    assert!(s.speaker, "the broadcast plays");
    ok(&mut s, &[signal(A, true), Ev::Tick]);
    heard(&s, Some(0));
    ok(&mut s, &[signal(A, false), Ev::Tick]);
    heard(&s, None);
    assert!(!s.speaker, "the broadcast waits out BCR-24's 2 s");
    tick(&mut s, 200);
    assert!(s.speaker, "and comes back");
}

// ----- beeps -----

/// SND-11, SND-11.1: a key beep with nothing heard: REG_47 muted on each tuned chip, the amp on and off around the
/// DAC's tone; nothing else written.
#[test]
fn beep_with_nothing_heard() {
    let mut s = two_slots();
    golden("beep_with_nothing_heard", &mut s, &[Ev::Beep(false), Ev::Tick]);
    heard(&s, None);
}

/// SND-13: a key beep over audio is skipped: nothing written, the audio carries on.
#[test]
fn key_beep_over_audio_skipped() {
    let mut s = a_heard();
    let w = [s.regs(0).writes, s.regs(1).writes];
    golden("key_beep_over_audio_skipped", &mut s, &[Ev::Beep(false)]);
    assert_eq!(w, [s.regs(0).writes, s.regs(1).writes]);
    heard(&s, Some(0));
}

/// SND-13: the alert tone over audio: the routes muted under it (the amp left on), the slot heard again the next
/// tick.
#[test]
fn alert_over_audio_and_back() {
    let mut s = a_heard();
    golden("alert_over_audio_and_back", &mut s, &[Ev::Beep(true)]);
    assert!(!s.regs(0).route_open() && s.speaker);
    ok(&mut s, &[Ev::Tick]);
    heard(&s, Some(0));
}

// ----- transmit -----

/// TX-46, TX-49.2: a PTT key-up with A heard: the speaker off, the chip keyed through the plan; at the unkey the
/// receive path back and A heard again after the retune.
#[test]
fn ptt_key_up_and_unkey() {
    let mut s = a_heard();
    golden("ptt_key_up_and_unkey", &mut s, &[Ev::KeyUp(Key::Ptt, 0), Ev::Tick, Ev::Unkey, Ev::Tick, Ev::Tick]);
    heard(&s, Some(0));
    assert!(!s.path_muted);
}

/// TX-46: a beacon (a data key-up) on chip 1 with A heard on chip 0: A comes back after it.
#[test]
fn beacon_key_up_and_unkey() {
    let mut s = a_heard();
    golden("beacon_key_up_and_unkey", &mut s, &[Ev::KeyUp(Key::Beacon, 1), Ev::Tick, Ev::Unkey, Ev::Tick, Ev::Tick]);
    heard(&s, Some(0));
}

/// XB-*: the repeater: start, a pass relayed (key-up and unkey), stop; the slot heard again at home.
#[test]
fn crossband_start_pass_stop() {
    let mut s = a_heard();
    golden(
        "crossband_start_pass_stop",
        &mut s,
        &[Ev::Mode(Some(Excl::Crossband)), Ev::Tick, signal(AWAY, true), Ev::Tick, Ev::KeyUp(Key::Crossband, 1), Ev::Tick, Ev::Unkey, Ev::Tick, signal(AWAY, false), Ev::Tick, Ev::Mode(None), Ev::Tick, Ev::Tick],
    );
    heard(&s, Some(0));
}

// ----- the exclusive modes, in and out -----

fn mode_in_out(name: &str, m: Excl) {
    let mut s = a_heard();
    golden(name, &mut s, &[Ev::Mode(Some(m)), Ev::Tick, signal(AWAY, true), Ev::Tick, Ev::ModeStep, Ev::Tick, signal(AWAY, false), Ev::Tick, Ev::Mode(None), Ev::Tick, Ev::Tick]);
    heard(&s, Some(0));
}

/// HF-*: HF mode (chip 1 on 18-64 MHz) in and out: home's slot heard again after.
#[test]
fn mode_hf_in_out() {
    mode_in_out("mode_hf_in_out", Excl::Hf);
}

/// SAT-*: satellite mode in, the downlink heard and a Doppler step, out.
#[test]
fn mode_satellite_in_out() {
    mode_in_out("mode_satellite_in_out", Excl::Satellite);
}

/// ACARS-*: ACARS in and out.
#[test]
fn mode_acars_in_out() {
    mode_in_out("mode_acars_in_out", Excl::Acars);
}

/// SCOPE-*: the band scope in and out.
#[test]
fn mode_scope_in_out() {
    mode_in_out("mode_scope_in_out", Excl::Scope);
}

/// TSRCH-10: the counter in and out (muted throughout).
#[test]
fn mode_counter_in_out() {
    mode_in_out("mode_counter_in_out", Excl::Counter);
}

/// TSRCH-1: tone search in and out (muted throughout).
#[test]
fn mode_tone_search_in_out() {
    mode_in_out("mode_tone_search_in_out", Excl::ToneSearch);
}

/// XB-*: the repeater in and out with no pass.
#[test]
fn mode_crossband_in_out() {
    mode_in_out("mode_crossband_in_out", Excl::Crossband);
}

// ----- past audio breakages -----

/// console#51, ferrite#70 (0.9.4, 0.9.5): the broadcast clicked while the watch hopped or a scan stepped: every tune
/// took the full order (decision 433). Beside the broadcast, hops between two slots set up alike on one chip and scan
/// steps: no REG_30 = 0.
#[test]
fn incident_console_51_ferrite_70_broadcast_clicks_on_hops_and_scan_steps() {
    let mut s = two_slots();
    ok(&mut s, &[Ev::Bcast(true), Ev::Tick]);
    let offs = s.regs(0).dac_offs;
    for i in 0..10 {
        ok(&mut s, &[tune(0, if i % 2 == 0 { C } else { A }, 0), Ev::Tick, tune(0, A, 0), Ev::Tick]);
    }
    no_click(&s, 0, offs);
    assert!(s.speaker);
}

/// ferrite#179 (0.9.6): beside the broadcast, a watch turn between slots set up otherwise (AM airband and FM, a
/// sub-tone, NFM) clicked (decision 470, now SQL-18.10).
#[test]
fn incident_ferrite_179_set_up_otherwise_beside_broadcast() {
    for kind in [1u8, 2, 4] {
        let mut s = two_slots();
        ok(&mut s, &[Ev::Bcast(true), Ev::Tick]);
        let offs = s.regs(0).dac_offs;
        for _ in 0..5 {
            ok(&mut s, &[tune(0, C, kind), Ev::Tick, tune(0, A, 0), Ev::Tick]);
        }
        no_click(&s, 0, offs);
    }
}

/// ferrite#79, #92: clicking in satellite mode with monitor: each Doppler retune took the full order (decision 433;
/// SAT-8.2). Downlink heard, Doppler steps: no REG_30 = 0.
#[test]
fn incident_ferrite_79_92_satellite_doppler_steps() {
    let mut s = a_heard();
    ok(&mut s, &[Ev::Mode(Some(Excl::Satellite)), Ev::Tick, signal(AWAY, true), Ev::Tick]);
    heard(&s, Some(0));
    let offs = s.regs(0).dac_offs;
    for _ in 0..10 {
        ok(&mut s, &[Ev::ModeStep, Ev::Tick]);
    }
    no_click(&s, 0, offs);
    heard(&s, Some(0));
}

/// Decision 494: the click with no broadcast: a slot heard, a turn to a slot set up otherwise on its chip.
#[test]
fn incident_decision_494_set_up_otherwise_with_a_slot_heard() {
    let mut s = a_heard();
    let offs = s.regs(0).dac_offs;
    ok(&mut s, &[signal(C, true), tune(0, C, 2), Ev::Tick]);
    no_click(&s, 0, offs);
    heard(&s, Some(0));
}

/// Decision 102 (Oct 12, 2026): receive audio distorted, REG_48 left at the start-up value: every receive set-up
/// writes stock's level. After a key-up, a mode and Battery Save, the slot heard has REG_48 at stock's.
#[test]
fn incident_decision_102_reg48_at_stocks_level() {
    let mut s = a_heard();
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 0), Ev::Unkey, Ev::Tick, Ev::Tick, Ev::Mode(Some(Excl::Scope)), Ev::Tick, Ev::Mode(None), Ev::Tick, Ev::Tick, Ev::Sleep, Ev::Tick, Ev::Wake, Ev::Tick, Ev::Tick]);
    heard(&s, Some(0));
}

/// Decision 123 (SND-13): a key beep over audio cut it and sounded rough: skipped now.
#[test]
fn incident_decision_123_no_key_beep_over_audio() {
    let mut s = a_heard();
    let r47 = s.regs(0).read(bk4829::reg::AF_OUT);
    ok(&mut s, &[Ev::Beep(false)]);
    assert_eq!(s.regs(0).read(bk4829::reg::AF_OUT), r47);
    assert!(s.speaker);
}

/// ferrite#129: a monitor latched on a slot that isn't active left the active slot deaf (SQL-14.1: making another
/// slot active lets the monitor go).
#[test]
fn incident_ferrite_129_monitor_on_another_slot() {
    let mut s = two_slots();
    ok(&mut s, &[Ev::Active(B), Ev::Monitor(true), Ev::Tick, Ev::Active(A), signal(A, true), Ev::Tick]);
    heard(&s, Some(0));
    assert_eq!(s.monitor, 0);
}

/// The receive path unmuted after a key-up's safe state (bring-up, Oct 2026: no audio after the first key-ups):
/// after the unkey's plan the path's mute is off and the slot heard again.
#[test]
fn incident_path_unmuted_after_the_unkey() {
    let mut s = a_heard();
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 0)]);
    assert!(s.path_muted, "the key-up's plan mutes the receive path");
    ok(&mut s, &[Ev::Unkey]);
    assert!(!s.path_muted, "the unkey's plan unmutes it");
    tick(&mut s, 2);
    heard(&s, Some(0));
}

/// ferrite#130: HF mode went silent after a key-up until a retune (HF-23.1). HF on chip 1 heard, a key-up there, the
/// unkey: heard again.
#[test]
fn incident_ferrite_130_hf_after_a_key_up() {
    let mut s = two_slots();
    ok(&mut s, &[Ev::Mode(Some(Excl::Hf)), Ev::Tick, signal(AWAY, true), Ev::Tick]);
    heard(&s, Some(1));
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 1), Ev::Tick, Ev::Unkey, Ev::Tick, Ev::Tick]);
    heard(&s, Some(1));
}

/// Decision 494, found building it: the APRS slot's chip kept receiving through a key-up on the other chip took the
/// full order after the unkey (`tuned` reset), with its audio open.
#[test]
fn incident_kept_chip_after_the_other_chips_key_up() {
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Aprs(true), tune(0, C, 0), tune(1, B, 0), signal(C, true)]);
    tick(&mut s, 4);
    heard(&s, Some(0));
    let offs = s.regs(0).dac_offs;
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 1), Ev::Unkey, Ev::Tick, Ev::Tick]);
    no_click(&s, 0, offs);
    heard(&s, Some(0));
}
