//! T6: the bound satellite APRS activation predicate, Doppler receive/transmit frequencies, the 1 kHz
//! hysteresis and keyed deferral, the Sat path, nominal watch identity, display and F4/F6 boundaries.

use super::*;
use crate::aprs::{AprsCfg, SatState, APRS_SLOT, PATH_CUSTOM};
use crate::sat::DOWN_STEP;
use crate::screens::transmit::{data_key, tx_freq};
use crate::Screen;
use core::cell::Cell;
use ferrite_core::freq::Freq10;
use ferrite_core::msg::RadioCmd;
use ferrite_core::sat::data::{SatData, State};
use ferrite_core::sat::look::{Look, Observer};
use ferrite_core::sat::{Kind, Sat, Transponder};
use ferrite_core::slot::SlotReason;
use ferrite_core::txplan::Region;
use ferrite_ui::fb::FrameBuffer;

const UTC: u32 = 1_793_541_600;
const HERE: (i32, i32, i32) = (454_000_000, -757_000_000, 70);
const ISS_ID: u32 = 25_544;
const F: Freq10 = ferrite_core::freq::mhz(145) + 82_500;

struct Ctrl {
    ver: Cell<u32>,
    sat_ver: Cell<u32>,
    el: Cell<f32>,
    rate: Cell<f32>,
    none: Cell<bool>,
    sats: Cell<[Sat; 2]>,
    looks: Cell<u32>,
    sat_calls: Cell<u32>,
}

struct Stub {
    ctrl: &'static Ctrl,
}

fn sat_with(id: u32, name: &[u8], tps: &[Transponder]) -> Sat {
    let mut s = Sat { id, ntp: tps.len().min(5) as u8, ..Default::default() };
    s.name[..name.len().min(16)].copy_from_slice(&name[..name.len().min(16)]);
    for (i, t) in tps.iter().take(5).enumerate() {
        s.tps[i] = *t;
    }
    s
}

fn sat_list() -> [Sat; 2] {
    let tp = Transponder { up: F, down: F, kind: Kind::Aprs, ..Default::default() };
    [sat_with(ISS_ID, b"ISS", &[tp]), Sat::default()]
}

impl SatData for Stub {
    fn version(&self) -> u32 {
        self.ctrl.ver.get()
    }
    fn sat_version(&self) -> u32 {
        self.ctrl.sat_ver.get()
    }
    fn state(&self) -> State {
        State::Ready
    }
    fn sats(&self) -> u8 {
        self.ctrl.sats.get().len() as u8
    }
    fn sat(&self, i: u8) -> Option<Sat> {
        self.ctrl.sat_calls.set(self.ctrl.sat_calls.get() + 1);
        self.ctrl.sats.get().get(i as usize).copied()
    }
    fn passes(&self) -> u8 {
        0
    }
    fn pass(&self, _: u8) -> Option<ferrite_core::sat::pass::Pass> {
        None
    }
    fn look(&self, _: u8, _: u32) -> Option<Look> {
        self.ctrl.looks.set(self.ctrl.looks.get() + 1);
        (!self.ctrl.none.get()).then(|| Look { az: 0.0, el: self.ctrl.el.get(), range: 0.0, rate: self.ctrl.rate.get() })
    }
    fn tick(&mut self, _: Option<u32>, _: Option<Observer>, _: bool, _: u32) {}
    fn alarm(&self) -> Option<ferrite_core::sat::pass::Pass> {
        None
    }
    fn set_alarm(&mut self, _: Option<ferrite_core::sat::pass::Pass>) {}
    fn prefs(&self, _: u8) -> ferrite_core::sat::data::Prefs {
        Default::default()
    }
    fn set_prefs(&mut self, _: u8, _: ferrite_core::sat::data::Prefs) {}
}

fn setup_el_with(utc: Option<u32>, here: Option<(i32, i32, i32)>, el: f32, rate: f32, sats: [Sat; 2]) -> (T, &'static Ctrl) {
    let mut t = T::new();
    let ctrl: &'static Ctrl = std::boxed::Box::leak(std::boxed::Box::new(Ctrl {
        ver: Cell::new(0),
        sat_ver: Cell::new(0),
        el: Cell::new(el),
        rate: Cell::new(rate),
        none: Cell::new(false),
        sats: Cell::new(sats),
        looks: Cell::new(0),
        sat_calls: Cell::new(0),
    }));
    let d: &'static mut dyn SatData = std::boxed::Box::leak(std::boxed::Box::new(Stub { ctrl }));
    t.app.sat_attach(d);
    t.app.set_now(t.t);
    t.app.sat_clock(utc, true, here);
    t.wait(100);
    (t, ctrl)
}

fn setup_el(utc: Option<u32>, here: Option<(i32, i32, i32)>, el: f32, rate: f32) -> (T, &'static Ctrl) {
    setup_el_with(utc, here, el, rate, sat_list())
}

fn setup(utc: u32, el: f32, rate: f32) -> (T, &'static Ctrl) {
    setup_el(Some(utc), Some(HERE), el, rate)
}

fn set_clock(t: &mut T, utc: Option<u32>, here: Option<(i32, i32, i32)>) {
    t.app.set_now(t.t);
    t.app.sat_clock(utc, true, here);
}

fn bind(t: &mut T, id: u32, down: Freq10, up: Freq10) {
    let mut c = *t.app.aprs_cfg();
    c.sat_id = id;
    c.sat_down = down;
    c.sat_up = up;
    t.app.set_aprs(c);
    t.wait(100);
}

fn f70() -> Freq10 {
    ferrite_core::freq::mhz(437) + 55_000
}

fn aprs_tp(f: Freq10) -> Transponder {
    Transponder { up: f, down: f, kind: Kind::Aprs, ..Default::default() }
}

fn setup_aprs(utc: u32, el: f32, rate: f32) -> (T, &'static Ctrl) {
    let (mut t, ctrl) = setup(utc, el, rate);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    let _ = t.cmds();
    (t, ctrl)
}

/// Ticks until the real UTC second advances and that new-second tick has run.
fn next_sec(t: &mut T) {
    let s0 = t.app.utc_ms_now().map(|ms| ms / 1000);
    for _ in 0..20 {
        t.wait(100);
        if t.app.utc_ms_now().map(|ms| ms / 1000) != s0 {
            return;
        }
    }
    panic!("the UTC clock did not advance");
}

fn tuned_c(t: &mut T) -> Vec<RadioCmd> {
    t.cmds().into_iter().filter(|c| matches!(c, RadioCmd::TuneSlot { slot, .. } if *slot == APRS_SLOT)).collect()
}

/// R3/F5: the single activation predicate: active in a pass at or above min_el; each degradation has its reason;
/// a failed look is `No APRS data`; the satellite screen makes it inactive without a degradation and
/// re-evaluates on exit.
#[test]
fn activation_degradation_and_look_none() {
    let (mut t, ctrl) = setup(UTC, 20.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert!(t.app.aprs_sat_active());
    assert_eq!(t.app.aprs_sat_state().reason_text(), "");
    // below min_el (10 by default) and outside the pass: inactive, no degradation
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert!(!t.app.aprs_sat_active());
    assert_eq!(t.app.aprs_sat_state().reason_text(), "");
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert!(t.app.aprs_sat_active(), "back over the threshold");
    // no clock
    set_clock(&mut t, None, Some(HERE));
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoTime);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No time");
    // no observer position
    set_clock(&mut t, Some(UTC + 10), None);
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoPosition);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No position");
    // satellite not in the table
    set_clock(&mut t, Some(UTC + 10), Some(HERE));
    bind(&mut t, 99_999, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoSatellite);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No satellite");
    // satellite there, snapshot no longer matches a qualified transponder
    bind(&mut t, ISS_ID, F + 5_000, F + 5_000);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoAprsData);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No APRS data");
    // F5: a look that returns None is No APRS data too
    bind(&mut t, ISS_ID, F, F);
    assert!(t.app.aprs_sat_active());
    ctrl.none.set(true);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoAprsData);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No APRS data");
    ctrl.none.set(false);
    next_sec(&mut t);
    assert!(t.app.aprs_sat_active());
    // satellite screen open: inactive, not a degradation; exiting re-evaluates and recovers
    t.app.screen = Screen::Sat(crate::screens::sat::SatScr::LIST);
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "");
    t.app.screen = Screen::Home;
    t.app.back = [None; crate::BACK_DEPTH];
    t.wait(100);
    assert!(t.app.aprs_sat_active(), "re-evaluated on exit");
    // the new path never enables SAT-14's sat_aprs() gate
    assert!(!t.app.sat_aprs());
}

/// Defect A: opening the satellite screen while active returns the radio's nominal APRS frequency once,
/// even if the pass/clock ends while the screen is open; closing then keeps that nominal. Opening while
/// inactive adds no `AprsFreq`.
#[test]
fn sat_screen_open_while_active_restores_nominal_aprsfreq() {
    let a = crate::aprs::region_freq(Some(Region::Us));
    for lose_clock in [false, true] {
        let (mut t, ctrl) = setup_aprs(UTC, 20.0, -6.0);
        t.app.set_aprs_freq(a).unwrap();
        let _ = t.cmds();
        bind(&mut t, ISS_ID, F, F);
        assert!(t.app.aprs_sat_active());
        let _ = t.cmds();
        t.app.screen = Screen::Sat(crate::screens::sat::SatScr::LIST);
        t.wait(100);
        let c = t.cmds();
        assert_eq!(c.iter().filter(|c| matches!(c, RadioCmd::AprsFreq(f) if *f == a)).count(), 1, "opening while active sends the nominal once: {c:?}");
        assert!(!t.app.sat_bind.sent_active);
        if lose_clock {
            set_clock(&mut t, None, Some(HERE));
        } else {
            ctrl.el.set(5.0);
        }
        t.wait(100);
        assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::AprsFreq(_))), "no repeated nominal while the screen stays open");
        t.app.screen = Screen::Home;
        t.app.back = [None; crate::BACK_DEPTH];
        t.wait(100);
        let c = t.cmds();
        assert!(!c.iter().any(|c| matches!(c, RadioCmd::AprsFreq(_))), "no satellite nominal after closing: {c:?}");
        assert!(c.contains(&RadioCmd::TuneSlot { slot: APRS_SLOT, freq: a }), "C aligned to the manual nominal: {c:?}");
        assert_eq!(t.app.sat_bind.sent, a);
    }
    // Opening/closing the satellite screen while inactive adds no AprsFreq.
    let (mut t, _ctrl) = setup_aprs(UTC, 5.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert!(!t.app.aprs_sat_active());
    let _ = t.cmds();
    t.app.screen = Screen::Sat(crate::screens::sat::SatScr::LIST);
    t.wait(100);
    t.app.screen = Screen::Home;
    t.app.back = [None; crate::BACK_DEPTH];
    t.wait(100);
    assert!(!t.cmds().iter().any(|c| matches!(c, RadioCmd::AprsFreq(_))), "inactive open/close: no AprsFreq");
}

/// R4/R7/defect 1: the effective frequency, C's display, tx_freq and the identity comparisons follow `sat_down`
/// while active and the manual/region APRS frequency outside a pass; the user's setting never changes.
#[test]
fn frequencies_identity_and_display() {
    let a = crate::aprs::region_freq(Some(Region::Us));
    let (mut t, ctrl) = setup_aprs(UTC, 20.0, -6.0);
    t.app.set_aprs_freq(a).unwrap();
    assert_eq!(t.app.aprs_freq(), a, "manual/region nominal");
    let _ = t.cmds();
    bind(&mut t, ISS_ID, F, F);
    let c = t.cmds();
    assert_eq!(c.iter().filter(|c| matches!(c, RadioCmd::AprsFreq(f) if *f == F)).count(), 1, "watch nominal follows sat_down on activation: {c:?}");
    t.app.set_watch(2); // A+B watched
    t.app.set_vfo(0, F); // A on the satellite downlink
    t.app.set_vfo(1, a); // B on the manual APRS frequency
    let _ = t.cmds();
    let l = Look { rate: -6.0, ..Default::default() };
    let down = (F as i32 + l.down_shift(F)) as Freq10;
    let up = (F as i32 + l.up_shift(F)) as Freq10;
    assert_ne!(down, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert_eq!(t.app.aprs_rx_freq(), down, "Doppler-corrected receive");
    assert_eq!(tx_freq(&t.app, APRS_SLOT), up, "Doppler-corrected transmit");
    assert_eq!(t.app.aprs_freq(), F, "effective frequency follows sat_down while active");
    assert_eq!(t.app.aprs_set_freq(), a, "user setting stays the manual frequency");
    assert_eq!(t.app.c_freq(), F);
    assert_eq!(t.app.tuned_freq(APRS_SLOT), F);
    assert_eq!(t.app.aprs_cfg().f5k, 0, "user setting (the region's) not rewritten during the pass");
    // identity comparisons follow sat_down while active: A on the satellite downlink defers, B on a does not
    assert!(t.app.defers_to_c(0), "A on sat_down defers");
    assert!(!t.app.defers_to_c(1), "B on the manual APRS frequency does not defer");
    assert!(t.app.aprs_voice_gate(0));
    assert!(!t.app.aprs_voice_gate(1));
    assert_eq!(t.app.aprs_shared(), Some(0));
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    let c = t.cmds();
    assert_eq!(c.iter().filter(|c| matches!(c, RadioCmd::AprsFreq(f) if *f == a)).count(), 1, "watch nominal returns to aprs_freq on exit: {c:?}");
    assert_eq!(t.app.aprs_rx_freq(), a);
    assert_eq!(tx_freq(&t.app, APRS_SLOT), a);
    assert_eq!(t.app.aprs_freq(), a, "effective frequency back to the setting");
    assert_eq!(t.app.c_freq(), a);
    assert_eq!(t.app.tuned_freq(APRS_SLOT), a);
    assert!(!t.app.defers_to_c(0), "A on sat_down no longer defers");
    assert!(t.app.defers_to_c(1), "B on aprs_freq defers now");
    assert!(!t.app.aprs_voice_gate(0));
    assert!(t.app.aprs_voice_gate(1));
    assert_eq!(t.app.aprs_shared(), Some(0));
    // while the satellite screen is open the binding does not touch the radio; closing re-evaluates and aligns
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let _ = t.cmds();
    t.app.screen = Screen::Sat(crate::screens::sat::SatScr::LIST);
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert!(tuned_c(&mut t).is_empty(), "satellite screen owns the radio");
    t.app.screen = Screen::Home;
    t.app.back = [None; crate::BACK_DEPTH];
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: t.app.aprs_rx_freq() }], "exit aligns");
    // header shows nominal + satellite name + degraded reason, never the Doppler frequency
    let mut b = Buf::<48>::new();
    crate::screens::aprs::list_header_right(&t.app, &mut b);
    assert_eq!(b.as_bytes(), b"ISS 145.825");
    ctrl.el.set(20.0);
    next_sec(&mut t);
    crate::screens::aprs::list_header_right(&t.app, &mut b);
    assert_eq!(b.as_bytes(), b"ISS 145.825");
    set_clock(&mut t, None, Some(HERE));
    t.wait(100);
    crate::screens::aprs::list_header_right(&t.app, &mut b);
    assert_eq!(b.as_bytes(), b"ISS 144.390 No time");
    // a live table lookup: removing the bound satellite shows the degraded word, not the stale name
    set_clock(&mut t, Some(UTC + 20), Some(HERE));
    let sats = ctrl.sats.get();
    ctrl.sats.set([Sat::default(), Sat::default()]);
    ctrl.sat_ver.set(1);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoSatellite);
    crate::screens::aprs::list_header_right(&t.app, &mut b);
    assert_eq!(b.as_bytes(), b"144.390 No satellite");
    ctrl.sats.set(sats);
    ctrl.sat_ver.set(2);
    next_sec(&mut t);
}

/// R5: the 1 kHz hysteresis, activation edge alignment, keyed/data-keyed deferral, and the TuneSlot shape.
#[test]
fn retune_hysteresis_force_and_deferral() {
    let (mut t, ctrl) = setup_aprs(UTC, 20.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let down6 = t.app.aprs_rx_freq();
    let _ = t.cmds();
    // a shift under DOWN_STEP (1 kHz) does not retune
    ctrl.rate.set(-5.0);
    let small = (F as i32 + Look { rate: -5.0, ..Default::default() }.down_shift(F)) as Freq10;
    assert!(small.abs_diff(down6) < DOWN_STEP, "{} vs {} (step {})", small, down6, DOWN_STEP);
    next_sec(&mut t);
    assert!(tuned_c(&mut t).is_empty(), "under the hysteresis: no TuneSlot");
    // a shift at or past DOWN_STEP retunes once, only slot C and the target frequency
    ctrl.rate.set(0.0);
    next_sec(&mut t);
    let c = tuned_c(&mut t);
    assert_eq!(c, [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }], "one TuneSlot for C at the target");
    // leaving the pass returns to nominal (active flips); entering returns to the uplink target
    let _ = t.cmds();
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }], "exit activation aligns nominal");
    let _ = t.cmds();
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }], "enter activation aligns once");
    // keyed deferral
    let _ = t.cmds();
    ctrl.rate.set(-6.0);
    let down6 = (F as i32 + Look { rate: -6.0, ..Default::default() }.down_shift(F)) as Freq10;
    t.app.radio.keyed = Some(0);
    next_sec(&mut t);
    assert!(tuned_c(&mut t).is_empty(), "keyed: deferred");
    t.app.radio.keyed = None;
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: down6 }], "aligned after the key-up");
    // data-keyed (APRS frame playing) deferral
    let _ = t.cmds();
    ctrl.rate.set(0.0);
    t.app.radio.data_keyed = true;
    next_sec(&mut t);
    assert!(tuned_c(&mut t).is_empty(), "data-keyed: deferred");
    t.app.radio.data_keyed = false;
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }], "aligned after the data key-up");
}

/// R5: suppression never swallows an activation flip: keyed, not the APRS slot, and APRS unavailable each
/// catch up once released, for both AOS and LOS.
#[test]
fn suppression_catches_up_activation_flips() {
    // keyed: AOS and LOS while keyed each align once on release
    let (mut t, ctrl) = setup_aprs(UTC, 5.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    let _ = t.cmds();
    t.app.radio.keyed = Some(0);
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert!(tuned_c(&mut t).is_empty(), "keyed: AOS deferred");
    t.app.radio.keyed = None;
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: t.app.aprs_rx_freq() }], "AOS aligned after key-up");
    t.app.radio.keyed = Some(0);
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert!(tuned_c(&mut t).is_empty(), "keyed: LOS deferred");
    t.app.radio.keyed = None;
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }], "LOS aligned after key-up");

    // not the APRS slot: APRS mode off while passing, aligned when it takes C again
    let (mut t, ctrl) = setup_aprs(UTC, 5.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    t.app.set_aprs_mode(false);
    let _ = t.cmds();
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert!(tuned_c(&mut t).is_empty(), "not the APRS slot: AOS deferred");
    t.app.set_aprs_mode(true);
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: t.app.aprs_rx_freq() }], "aligned when C is APRS again");
    t.app.set_aprs_mode(false);
    let _ = t.cmds();
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert!(tuned_c(&mut t).is_empty(), "not the APRS slot: LOS deferred");
    t.app.set_aprs_mode(true);
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }], "nominal aligned when C is APRS again");

    // APRS unavailable: AOS and LOS suppressed until the gate clears
    let (mut t, ctrl) = setup_aprs(UTC, 5.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    let _ = t.cmds();
    t.app.set_aprs_slot_reason(SlotReason::Ftx);
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert!(tuned_c(&mut t).is_empty(), "unavailable: AOS deferred");
    t.app.set_aprs_slot_reason(SlotReason::None);
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: t.app.aprs_rx_freq() }], "AOS aligned when available");
    t.app.set_aprs_slot_reason(SlotReason::Sstv);
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert!(tuned_c(&mut t).is_empty(), "unavailable: LOS deferred");
    t.app.set_aprs_slot_reason(SlotReason::None);
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }], "LOS aligned when available");
}

/// R5/I3: `sent` and `sent_active` are written only by the update and the full slot sync, and a full sync
/// records the Doppler frequency; steady ticks do not resend.
#[test]
fn sent_written_by_update_and_send_slot_only() {
    let (mut t, ctrl) = setup_aprs(UTC, 20.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    let down = t.app.aprs_rx_freq();
    assert_eq!(t.app.sat_bind.sent, down);
    assert!(t.app.sat_bind.sent_active);
    let _ = t.cmds();
    // steady ticks do not resend
    t.wait(100);
    assert!(tuned_c(&mut t).is_empty());
    // a full sync records the same cached Doppler target and emits no second TuneSlot from the update
    t.app.send_slot(APRS_SLOT);
    assert_eq!(t.app.sat_bind.sent, down);
    assert!(t.app.sat_bind.sent_active);
    let c = t.cmds();
    assert_eq!(c.iter().filter(|c| matches!(c, RadioCmd::TuneSlot { slot, .. } if *slot == APRS_SLOT)).count(), 1);
    let _ = t.cmds();
    // a small Doppler move under the hysteresis does not touch sent
    ctrl.rate.set(-5.0);
    next_sec(&mut t);
    assert_eq!(t.app.sat_bind.sent, down);
    assert!(tuned_c(&mut t).is_empty());
}

/// R5: `sat_min_el` changed up or down is re-judged within one second.
#[test]
fn sat_min_el_rejudged() {
    let (mut t, _ctrl) = setup_aprs(UTC, 12.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active, "12 deg is above the default 10");
    let _ = t.cmds();
    t.app.settings_mut().sat_min_el = 3; // 15 deg
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off, "raised min_el: below it now");
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: F }]);
    t.app.settings_mut().sat_min_el = 1; // 5 deg
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active, "lowered min_el: active again");
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: t.app.aprs_rx_freq() }]);
}

/// F1: a region change (the APRS frequency is the region's when 0 5 4 1 is not set) aligns on the next tick in
/// Off, degraded, Active and keyed states.
#[test]
fn region_change_aligns_all_states() {
    let uk = crate::aprs::region_freq(Some(Region::Uk));
    let jp = crate::aprs::region_freq(Some(Region::Japan));
    // Off (below min_el): C returns to the new region's nominal frequency
    let (mut t, _ctrl) = setup(UTC, 5.0, -6.0);
    t.app.set_aprs_mode(true);
    let _ = t.cmds();
    bind(&mut t, ISS_ID, F, F);
    let _ = t.cmds();
    t.app.set_region(Some(Region::Uk), false);
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: uk }], "Off aligns on the next tick");
    // degraded (No satellite): same alignment to the region's nominal
    let (mut t, _ctrl) = setup(UTC, 20.0, -6.0);
    t.app.set_aprs_mode(true);
    let _ = t.cmds();
    bind(&mut t, 99_999, F, F);
    let _ = t.cmds();
    t.app.set_region(Some(Region::Japan), false);
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoSatellite);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: jp }], "degraded aligns on the next tick");
    // Active: the satellite target does not depend on the region, so C stays on it
    let (mut t, _ctrl) = setup_aprs(UTC, 20.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    let down = t.app.aprs_rx_freq();
    let _ = t.cmds();
    t.app.set_region(Some(Region::Uk), false);
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert_eq!(t.app.aprs_rx_freq(), down);
    assert_eq!(t.app.sat_bind.sent, down);
    assert!(tuned_c(&mut t).iter().all(|c| matches!(c, RadioCmd::TuneSlot { freq, .. } if *freq == down)), "no nominal tune while active");
    // keyed: deferred until key-up, then aligned
    let (mut t, _ctrl) = setup(UTC, 5.0, -6.0);
    t.app.set_aprs_mode(true);
    let _ = t.cmds();
    bind(&mut t, ISS_ID, F, F);
    let _ = t.cmds();
    t.app.radio.keyed = Some(0);
    t.app.set_region(Some(Region::Uk), false);
    t.wait(100);
    assert!(tuned_c(&mut t).is_empty(), "keyed: region alignment deferred");
    t.app.radio.keyed = None;
    t.wait(100);
    assert_eq!(tuned_c(&mut t), [RadioCmd::TuneSlot { slot: APRS_SLOT, freq: uk }], "aligned after key-up");
}

/// R6: the Sat path helper and the normal path are built by the same entry constructor.
#[test]
fn path_helper_normal_and_sat() {
    let mut c = AprsCfg::DEFAULT;
    assert_eq!(&*c.path_for(false), &[b"WIDE1-1".as_slice(), b"WIDE2-1"]);
    assert_eq!(&*c.path_for(true), &[b"ARISS".as_slice()]);
    c.sat_path = PATH_CUSTOM;
    c.sat_custom[..7].copy_from_slice(b"WIDE2-2");
    assert_eq!(&*c.path_for(true), &[b"WIDE2-2".as_slice()]);
    assert_eq!(&*c.path_for(false), &[b"WIDE1-1".as_slice(), b"WIDE2-1"]);
    assert_eq!(c.sat_path, PATH_CUSTOM);
    let (t, _ctrl) = setup_el(None, None, 20.0, 0.0);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "");
    assert_eq!(t.app.aprs_freq(), t.app.c_freq());
}

/// R6: the snapshot matches any qualified transponder of the bound satellite, not only the first.
#[test]
fn snapshot_matches_any_transponder() {
    let f2 = F + 5_000;
    let tps = [
        Transponder { up: F, down: F, kind: Kind::Aprs, ..Default::default() },
        Transponder { up: f2, down: f2, kind: Kind::Aprs, ..Default::default() },
    ];
    let sats = [sat_with(ISS_ID, b"ISS", &tps), Sat::default()];
    let (mut t, _ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_aprs_mode(true);
    bind(&mut t, ISS_ID, f2, f2);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let l = Look { rate: -6.0, ..Default::default() };
    assert_eq!(t.app.aprs_rx_freq(), (f2 as i32 + l.down_shift(f2)) as Freq10);
    assert_eq!(tx_freq(&t.app, APRS_SLOT), (f2 as i32 + l.up_shift(f2)) as Freq10);
}

/// A 70 cm simplex APRS transponder (ISS's current 437.550 MHz) binds, activates and gets the same Doppler
/// receive/transmit frequencies as a 2 m one; the 2 m binding is unchanged.
#[test]
fn seventy_cm_and_two_m_simplex_aprs_binding() {
    let f70 = ferrite_core::freq::mhz(437) + 55_000;
    let sats = [
        sat_with(ISS_ID, b"ISS", &[Transponder { up: f70, down: f70, kind: Kind::Aprs, ..Default::default() }]),
        sat_with(9_001, b"ISS 2M", &[Transponder { up: F, down: F, kind: Kind::Aprs, ..Default::default() }]),
    ];
    let (mut t, _ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    let _ = t.cmds();
    assert_eq!(t.app.set_aprs_sat_id(ISS_ID), Ok(()));
    t.wait(100);
    let c = t.app.aprs_cfg();
    assert_eq!((c.sat_id, c.sat_down, c.sat_up), (ISS_ID, f70, f70));
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let l = Look { rate: -6.0, ..Default::default() };
    let shift = l.down_shift(f70);
    assert_eq!(t.app.aprs_rx_freq(), (f70 as i32 + shift) as Freq10);
    assert_eq!(t.app.aprs_sat_tx_freq(), (f70 as i32 - shift) as Freq10);
    assert_eq!(tx_freq(&t.app, APRS_SLOT), (f70 as i32 + l.up_shift(f70)) as Freq10);
    // 2 m still binds and Doppler-corrects as before.
    assert_eq!(t.app.set_aprs_sat_id(9_001), Ok(()));
    t.wait(100);
    let c = t.app.aprs_cfg();
    assert_eq!((c.sat_id, c.sat_down, c.sat_up), (9_001, F, F));
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let shift = l.down_shift(F);
    assert_eq!(t.app.aprs_rx_freq(), (F as i32 + shift) as Freq10);
    assert_eq!(t.app.aprs_sat_tx_freq(), (F as i32 - shift) as Freq10);
}

/// APRS-21: aprs_shared() follows the chip the APRS slot is actually on, not chip 0: with a 70 cm satellite pass
/// active (437.550, chip 1) an A/B slot on UHF that listens shares it, a VHF-only A/B does not, and no other slot
/// listening is None.
#[test]
fn seventy_cm_aprs_shared_follows_the_aprs_chip() {
    let f70 = ferrite_core::freq::mhz(437) + 55_000;
    let sats = [sat_with(ISS_ID, b"ISS", &[Transponder { up: f70, down: f70, kind: Kind::Aprs, ..Default::default() }]), Sat::default()];
    let (mut t, _ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    let _ = t.cmds();
    assert_eq!(t.app.set_aprs_sat_id(ISS_ID), Ok(()));
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert_eq!(ferrite_core::freq::band(t.app.aprs_freq()), (ferrite_core::freq::Band::Uhf, 1), "437.550 on chip 1");
    // A on VHF and active, B on VHF watched: both listen on chip 0, not the APRS slot's chip
    t.app.set_vfo(0, F);
    t.app.set_vfo(1, 14_520_000);
    t.app.set_watch(1);
    let _ = t.cmds();
    assert_eq!(t.app.aprs_shared(), None, "A and B only on VHF: another chip");
    // A on UHF and active: shares chip 1
    t.app.set_vfo(0, 446_000_000);
    let _ = t.cmds();
    assert_eq!(t.app.aprs_shared(), Some(0), "A on UHF, active, shares chip 1");
    // B watched on UHF, A back on VHF: B shares chip 1
    t.app.set_vfo(1, 433_000_000);
    t.app.set_watch(2);
    t.app.set_vfo(0, F);
    let _ = t.cmds();
    assert_eq!(t.app.aprs_shared(), Some(1), "B on UHF, watched");
    // C active, A and B both on UHF but neither listened (watch off, C the active slot): no other slot listening
    t.app.set_vfo(0, 446_000_000);
    t.app.active = APRS_SLOT;
    t.app.set_watch(0);
    let _ = t.cmds();
    assert_eq!(t.app.aprs_shared(), None, "no other slot listening");
}

/// F2: the 0 5 4 1 knob steps the user's setting, never the satellite-derived frequency, during a pass.
#[test]
fn step_aprs_freq_during_pass_steps_the_setting() {
    let a = crate::aprs::region_freq(Some(Region::Us));
    let (mut t, _ctrl) = setup_aprs(UTC, 20.0, -6.0);
    t.app.set_aprs_freq(a).unwrap();
    let _ = t.cmds();
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let _ = t.cmds();
    t.app.step_aprs_freq(2);
    assert_eq!(t.app.aprs_set_freq(), a + 1_000, "steps from the manual setting");
    assert_eq!(t.app.aprs_cfg().f5k, ((a + 1_000) / 500) as u16);
    assert_eq!(t.app.aprs_freq(), F, "effective frequency is still the satellite downlink");
    t.app.step_aprs_freq(-2);
    assert_eq!(t.app.aprs_set_freq(), a);
    assert_eq!(t.app.aprs_cfg().f5k, 0);
    assert_eq!(t.app.aprs_freq(), F);
}

/// R4: tx/rx getters and redraw read the per-second look cache; look runs at most once per new second.
#[test]
fn look_cache_per_second() {
    let (mut t, ctrl) = setup_aprs(UTC, 20.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert!(t.app.aprs_sat_active());
    let n = ctrl.looks.get();
    let down = t.app.aprs_rx_freq();
    let up = tx_freq(&t.app, APRS_SLOT);
    let mut b = Buf::<48>::new();
    for _ in 0..5 {
        assert_eq!(t.app.aprs_rx_freq(), down);
        assert_eq!(tx_freq(&t.app, APRS_SLOT), up);
        crate::screens::aprs::list_header_right(&t.app, &mut b);
    }
    assert_eq!(ctrl.looks.get(), n, "same second: cached");
    let mut last = n;
    for _ in 0..3 {
        next_sec(&mut t);
        let k = ctrl.looks.get();
        assert!(k > last && k <= last + 1, "one look per new second: {last} -> {k}");
        last = k;
        let d = t.app.aprs_rx_freq();
        let u = tx_freq(&t.app, APRS_SLOT);
        crate::screens::aprs::list_header_right(&t.app, &mut b);
        let _ = t.app.aprs_rx_freq();
        assert_eq!(ctrl.looks.get(), k, "cached within the new second");
        assert_eq!(t.app.aprs_rx_freq(), d);
        assert_eq!(tx_freq(&t.app, APRS_SLOT), u);
    }
}

/// R3/R7/defect 2: a new satellite table version rescans the bound NORAD id and snapshot, using the
/// satellite-table version even while the satellite screen is closed and the prediction version is unchanged.
#[test]
fn version_change_rescans_table() {
    let (mut t, ctrl) = setup(UTC, 20.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let mut sats = ctrl.sats.get();
    sats[0] = sat_with(ISS_ID, b"ISS", &[Transponder { up: F, down: F, kind: Kind::Voice, ..Default::default() }]);
    ctrl.sats.set(sats);
    ctrl.sat_ver.set(1);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoAprsData, "table version change rescanned");
    assert_eq!(ctrl.ver.get(), 0, "app-facing version unchanged, screen closed");
    let mut sats = ctrl.sats.get();
    sats[0] = sat_list()[0];
    ctrl.sats.set(sats);
    ctrl.sat_ver.set(2);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert_eq!(ctrl.ver.get(), 0, "still only the satellite-table version moved");
}

/// R7: a long satellite name plus degradation reason is trimmed so the right header stays within the layout.
#[test]
fn header_is_trimmed() {
    let tp = Transponder { up: F, down: F, kind: Kind::Aprs, ..Default::default() };
    let sats = [sat_with(ISS_ID, b"VERY LONG SAT NAME", &[tp]), Sat::default()];
    let (mut t, _ctrl) = setup_el_with(None, Some(HERE), 20.0, -6.0, sats);
    t.app.set_aprs_freq(F).unwrap();
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoTime);
    let mut b = Buf::<64>::new();
    crate::screens::aprs::list_header_right(&t.app, &mut b);
    let bytes = b.as_bytes();
    assert!(bytes.len() <= 30, "fits the 30-glyph right header: {:?}", core::str::from_utf8(bytes));
    assert!(bytes.ends_with(b" 145.825 No time"), "{:?}", core::str::from_utf8(bytes));
}

/// F4/defect 3: the uplink and path use the activation and uplink snapshotted at framing, not the current
/// state or binding; the temporary snapshot is cleared on every data_key return path; KISS uses live values.
#[test]
fn f4_snapshot_activation_and_cleared() {
    let f2 = F + 5_000;
    let other = sat_with(9_001, b"OTHER", &[Transponder { up: f2, down: f2, kind: Kind::Aprs, ..Default::default() }]);
    let (mut t, ctrl) = setup_aprs(UTC, 20.0, -6.0);
    t.app.set_callsign(b"VE7XYZ");
    t.app.radio.tx_built = true;
    t.app.set_region(Some(Region::Us), false);
    let mut sats = ctrl.sats.get();
    sats[1] = other;
    ctrl.sats.set(sats);
    bind(&mut t, ISS_ID, F, F);
    let l = Look { rate: -6.0, ..Default::default() };
    let up_a = (F as i32 + l.up_shift(F)) as Freq10;
    let up_b = (f2 as i32 + l.up_shift(f2)) as Freq10;
    assert_ne!(up_a, up_b);
    let _ = t.cmds();
    // Frame framed while active on ISS; while it waits, the user binds OTHER instead.
    t.app.set_key_sat(Some(up_a));
    bind(&mut t, 9_001, f2, f2);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert_eq!(tx_freq(&t.app, APRS_SLOT), up_a, "snapshot uplink survives a binding change");
    assert!(data_key(&mut t.app, APRS_SLOT, 0, b"Beacon"));
    let c = t.cmds();
    assert!(c.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx, .. } if *tx == up_a)), "uplink from the snapshot, not the new binding: {c:?}");
    assert_eq!((t.app.key_sat, t.app.key_sat_up), (None, 0), "cleared on the success path");
    assert_eq!(tx_freq(&t.app, APRS_SLOT), up_b, "live binding is OTHER now");
    // Frame framed while inactive; then AOS before its key-up: nominal APRS frequency, not the live uplink.
    let _ = t.cmds();
    t.app.set_key_sat(None);
    assert_eq!(t.app.aprs_freq(), f2, "active: current effective is the satellite downlink");
    assert_eq!(tx_freq(&t.app, APRS_SLOT), t.app.aprs_set_freq(), "snapshot inactive: manual uplink despite Active");
    assert!(data_key(&mut t.app, APRS_SLOT, 0, b"Beacon"));
    let c = t.cmds();
    assert!(c.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx, .. } if *tx == t.app.aprs_set_freq())), "manual uplink from the snapshotted activation: {c:?}");
    assert_eq!((t.app.key_sat, t.app.key_sat_up), (None, 0));
    // KISS uses the live activation
    let _ = t.cmds();
    assert!(data_key(&mut t.app, APRS_SLOT, 0, b"KISS"));
    let c = t.cmds();
    assert!(c.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx, .. } if *tx == up_b)), "KISS live uplink: {c:?}");
    assert_eq!((t.app.key_sat, t.app.key_sat_up), (None, 0));
    // every early return path clears both fields too (here: APRS mode off refuses the APRS data key quietly)
    t.app.set_key_sat(Some(up_a));
    t.app.set_aprs_mode(false);
    assert!(!data_key(&mut t.app, APRS_SLOT, 0, b"Beacon"));
    assert_eq!((t.app.key_sat, t.app.key_sat_up), (None, 0), "cleared on the early return");
}

/// Defect 4: the heard screen header gate follows the binding id and the nominal APRS frequency in Off too.
#[test]
fn heard_header_gate_tracks_binding_and_frequency() {
    let (mut t, _ctrl) = setup_aprs(UTC, 5.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    let _ = t.cmds();
    let mut fb = FrameBuffer::new();
    t.app.screen = Screen::Aprs(crate::screens::aprs::Aprs { cur: crate::screens::lists::Cursor::default(), station: false, call: 0 });
    t.render(&mut fb);
    let steady = t.app.frames;
    t.render(&mut fb);
    assert_eq!(t.app.frames, steady, "steady heard screen");
    // change 0 5 4 1 while Off: the header text changes and the gate must redraw it
    t.app.set_aprs_freq(F + 5_000).unwrap();
    t.render(&mut fb);
    assert!(t.app.frames != steady, "redraw on nominal frequency change");
    let steady = t.app.frames;
    t.render(&mut fb);
    assert_eq!(t.app.frames, steady);
    // unbind while Off: the header loses the satellite name and the gate must redraw it
    t.app.set_aprs_sat_id(0).unwrap();
    t.wait(100);
    t.render(&mut fb);
    assert!(t.app.frames != steady, "redraw on binding change");
}

/// Defect 5: changing the current nominal frequency while APRS is unavailable still sends `AprsFreq` at once.
#[test]
fn nominal_change_sends_aprsfreq_while_unavailable() {
    let (mut t, _ctrl) = setup_aprs(UTC, 5.0, -6.0);
    let _ = t.cmds();
    t.app.set_aprs_slot_reason(SlotReason::Ftx);
    assert!(!t.app.aprs_available());
    let f = F + 5_000;
    t.app.set_aprs_freq(f).unwrap();
    let c = t.cmds();
    assert!(c.contains(&RadioCmd::AprsFreq(f)), "nominal sent directly while unavailable: {c:?}");
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::TuneSlot { slot, .. } if *slot == APRS_SLOT)), "no full sync while unavailable");
    t.app.set_aprs_slot_reason(SlotReason::None);
    t.wait(100);
    let c = t.cmds();
    assert!(c.iter().any(|c| matches!(c, RadioCmd::TuneSlot { slot, freq } if *slot == APRS_SLOT && *freq == f)), "aligned once available: {c:?}");
}

/// F6: the heard list header and the `0 5 4 4` / `0 5 4` menu rows redraw on activation-state, index and
/// table-version changes, while a steady screen does not redraw every tick.
#[test]
fn f6_redraw_gates_include_satellite_key() {
    let (mut t, ctrl) = setup_aprs(UTC, 20.0, -6.0);
    bind(&mut t, ISS_ID, F, F);
    let _ = t.cmds();
    let mut fb = FrameBuffer::new();
    // Heard list header
    t.app.screen = Screen::Aprs(crate::screens::aprs::Aprs { cur: crate::screens::lists::Cursor::default(), station: false, call: 0 });
    t.render(&mut fb);
    let steady = t.app.frames;
    t.render(&mut fb);
    t.wait(100);
    t.render(&mut fb);
    assert_eq!(t.app.frames, steady, "steady heard screen: no extra redraw");
    // state change Active -> Off (the header text is the same "ISS 145.825", the gate key changes)
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    t.render(&mut fb);
    assert!(t.app.frames != steady, "header redrew on the state change");
    let steady = t.app.frames;
    t.render(&mut fb);
    assert_eq!(t.app.frames, steady, "steady again");
    // table-version change with the same active state redraws too
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    t.render(&mut fb);
    let steady = t.app.frames;
    t.render(&mut fb);
    assert_eq!(t.app.frames, steady);
    ctrl.sat_ver.set(1);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    t.render(&mut fb);
    assert!(t.app.frames != steady, "header redrew on the table version change");
    // 0 5 group (row 0 5 4) and 0 5 4 list (row 0 5 4 4)
    for g in [
        crate::screens::groups::Group { g: 5, sub: 0, row: 0 },
        crate::screens::groups::Group { g: 5, sub: 4, row: 3 },
    ] {
        if !t.app.aprs_sat_active() {
            ctrl.el.set(20.0);
            next_sec(&mut t);
        }
        assert_eq!(t.app.aprs_sat_state(), SatState::Active);
        t.app.screen = Screen::Group(g);
        t.render(&mut fb);
        let steady = t.app.frames;
        t.render(&mut fb);
        assert_eq!(t.app.frames, steady, "steady menu screen");
        ctrl.el.set(5.0);
        next_sec(&mut t);
        assert_eq!(t.app.aprs_sat_state(), SatState::Off);
        t.render(&mut fb);
        assert!(t.app.frames != steady, "menu row redrew on the state change (g={} sub={})", g.g, g.sub);
    }
    assert_eq!(core::mem::size_of::<crate::aprs::SatBind>(), 32, "SatBind stays 32 B");
}

/// The C card shows the frequency APRS is on: the Doppler-corrected downlink while it listens, the uplink while a
/// data key-up is in progress, and the setting outside a pass.
#[test]
fn card_shows_the_live_frequency() {
    let a = crate::aprs::region_freq(Some(Region::Us));
    let (mut t, _ctrl) = setup_aprs(UTC, 20.0, -6.0);
    t.app.set_aprs_freq(a).unwrap();
    let _ = t.cmds();
    assert_eq!(t.app.aprs_live_freq(), a, "outside a pass the card shows the setting");
    bind(&mut t, ISS_ID, F, F);
    let _ = t.cmds();
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let l = Look { rate: -6.0, ..Default::default() };
    let down = (F as i32 + l.down_shift(F)) as Freq10;
    let up = (F as i32 + l.up_shift(F)) as Freq10;
    assert_ne!(down, F);
    assert_ne!(up, F);
    assert_eq!(t.app.aprs_live_freq(), down, "listening: the Doppler-corrected downlink");
    t.app.radio.data_keyed = true;
    assert_eq!(t.app.aprs_live_freq(), up, "a data key-up: the uplink");
    t.app.radio.data_keyed = false;
    assert_eq!(t.app.aprs_live_freq(), down, "back to listening");
}

/// F4 on 70 cm: a frame framed while the 70 cm satellite is active keys with the snapshot uplink (not the live
/// binding), clears both snapshot fields, and without a snapshot keys with the live 70 cm uplink.
#[test]
fn seventy_cm_f4_snapshot_keying() {
    let f70 = f70();
    let sats = [sat_with(ISS_ID, b"ISS", &[aprs_tp(f70)]), Sat::default()];
    let (mut t, _ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    t.app.set_callsign(b"BG7NZL");
    t.app.radio.tx_built = true;
    assert_eq!(t.app.set_aprs_sat_id(ISS_ID), Ok(()));
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let _ = t.cmds();
    let up_b = (f70 as i32 - 12_345) as Freq10;
    assert_ne!(up_b, t.app.aprs_sat_tx_freq());
    t.app.set_key_sat(Some(up_b));
    assert!(data_key(&mut t.app, APRS_SLOT, 0, b"Beacon"));
    let c = t.cmds();
    assert!(c.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx, .. } if *tx == up_b)), "70 cm snapshot uplink into TxPlan: {c:?}");
    assert_eq!((t.app.key_sat, t.app.key_sat_up), (None, 0), "cleared on the success path");
    t.app.radio.data_keyed = false;
    assert!(data_key(&mut t.app, APRS_SLOT, 0, b"Beacon"));
    let c = t.cmds();
    assert!(c.iter().any(|c| matches!(c, RadioCmd::TxPlan { tx, .. } if *tx == t.app.aprs_sat_tx_freq())), "live 70 cm uplink into TxPlan: {c:?}");
    assert_eq!((t.app.key_sat, t.app.key_sat_up), (None, 0));
}

/// R6 on 70 cm: the Sat path (ARISS by default) is what an active 70 cm pass sends; inactive sends the normal path.
#[test]
fn seventy_cm_sat_path_reaches_emitted_frame() {
    use crate::aprs_live::{AprsLive, Sending, FRAME_MAX};
    use uaprs::ax25::Frame;
    let f70 = f70();
    let sats = [sat_with(ISS_ID, b"ISS", &[aprs_tp(f70)]), Sat::default()];
    let (mut t, _ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    assert_eq!(t.app.set_aprs_sat_id(ISS_ID), Ok(()));
    t.wait(100);
    assert!(t.app.aprs_sat_active());
    let cfg = *t.app.aprs_cfg();
    assert_eq!(&*cfg.path_for(true), &[b"ARISS".as_slice()]);
    let fix = crate::data::Fix {
        pos: crate::data::Pos { lat: 454_252_000, lon: -756_901_000 },
        three_d: false,
        alt_m: 0,
        speed_kmh: 0,
        heading: 0,
        hdop_x10: 10,
        used: 8,
        age_s: 0,
        utc_s: 0,
        phone: false,
    };
    let mut out = [0u8; FRAME_MAX];
    let a = AprsLive::new();
    a.beacon_now();
    let tick = a.tick_path(1, Sending::All, true, b"BG7NZL", Some(fix), &cfg, t.app.aprs_sat_active(), &mut out);
    let frame = Frame::parse(&out[..tick.len]).unwrap();
    assert_eq!(frame.digis().len(), 1, "70 cm active frame carries one digipeater");
    assert_eq!(frame.digis()[0].call(), b"ARISS", "70 cm active frame carries the Sat path");
    let mut out2 = [0u8; FRAME_MAX];
    let a2 = AprsLive::new();
    a2.beacon_now();
    let tick2 = a2.tick_path(1, Sending::All, true, b"BG7NZL", Some(fix), &cfg, false, &mut out2);
    let frame2 = Frame::parse(&out2[..tick2.len]).unwrap();
    assert_eq!(frame2.digis().len(), 2);
    assert_eq!((frame2.digis()[0].call(), frame2.digis()[1].call()), (&b"WIDE1"[..], &b"WIDE2"[..]), "inactive frame carries the normal path");
}

/// R3 on 70 cm: every degradation state and its reason text, and recovery back to Active.
#[test]
fn seventy_cm_degradation_and_reason_text() {
    let f70 = f70();
    let sats = [sat_with(ISS_ID, b"ISS", &[aprs_tp(f70)]), Sat::default()];
    let (mut t, ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    bind(&mut t, ISS_ID, f70, f70);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    // Off: below the elevation threshold, no degradation
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "");
    ctrl.el.set(20.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    // NoTime
    set_clock(&mut t, None, Some(HERE));
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoTime);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No time");
    // NoPosition
    set_clock(&mut t, Some(UTC + 10), None);
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoPosition);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No position");
    // NoSatellite
    set_clock(&mut t, Some(UTC + 10), Some(HERE));
    bind(&mut t, 99_999, f70, f70);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoSatellite);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No satellite");
    // NoAprsData: the snapshot no longer matches a qualified 70 cm transponder
    bind(&mut t, ISS_ID, f70 + 5_000, f70 + 5_000);
    assert_eq!(t.app.aprs_sat_state(), SatState::NoAprsData);
    assert_eq!(t.app.aprs_sat_state().reason_text(), "No APRS data");
    bind(&mut t, ISS_ID, f70, f70);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
}

/// R5 on 70 cm: a Doppler step while `aprs_available()` is false is deferred (no TuneSlot/AprsFreq), and once
/// the gate clears the next tick sends the aligned TuneSlot.
#[test]
fn seventy_cm_available_gate_defers_alignment() {
    let f70 = f70();
    let sats = [sat_with(ISS_ID, b"ISS", &[aprs_tp(f70)]), Sat::default()];
    let (mut t, ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    bind(&mut t, ISS_ID, f70, f70);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    let _ = t.cmds();
    let before = t.app.aprs_rx_freq();
    t.app.set_aprs_slot_reason(SlotReason::Ftx);
    assert!(!t.app.aprs_available());
    ctrl.rate.set(6.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active, "state still evaluated while unavailable");
    let after = t.app.aprs_rx_freq();
    assert!(after.abs_diff(before) >= DOWN_STEP, "Doppler moved past the step: {before} -> {after}");
    let c = t.cmds();
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::TuneSlot { slot, .. } if *slot == APRS_SLOT)), "no TuneSlot while unavailable: {c:?}");
    assert!(!c.iter().any(|c| matches!(c, RadioCmd::AprsFreq(_))), "no AprsFreq churn while unavailable: {c:?}");
    t.app.set_aprs_slot_reason(SlotReason::None);
    t.wait(100);
    let c = t.cmds();
    let want = t.app.aprs_rx_freq();
    assert!(c.iter().any(|c| matches!(c, RadioCmd::TuneSlot { slot, freq } if *slot == APRS_SLOT && *freq == want)), "aligned once available: {c:?}");
    assert_eq!(want, after);
}

/// APRS-21 on 70 cm: a 70 cm binding that is inactive (below the threshold) or unbound falls back to the manual
/// 2 m floor (chip 0), so `aprs_shared()` follows A on chip 0.
#[test]
fn seventy_cm_inactive_or_unbound_shared_follows_manual_two_m() {
    let f70 = f70();
    let sats = [sat_with(ISS_ID, b"ISS", &[aprs_tp(f70)]), Sat::default()];
    let (mut t, ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    bind(&mut t, ISS_ID, f70, f70);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    ctrl.el.set(5.0);
    next_sec(&mut t);
    assert_eq!(t.app.aprs_sat_state(), SatState::Off);
    let _ = t.cmds();
    t.app.set_vfo(0, ferrite_core::freq::mhz(146) + 520_000); // A on chip 0
    t.app.set_vfo(1, f70); // B on chip 1
    t.app.active = 0;
    t.app.set_watch(1); // A+B watched
    let _ = t.cmds();
    assert_eq!(t.app.aprs_freq(), F, "inactive: manual APRS on 2 m (chip 0)");
    assert_eq!(t.app.aprs_shared(), Some(0), "inactive: shared follows manual 2 m chip 0 (A)");
    t.app.set_aprs_sat_id(0).unwrap();
    t.wait(100);
    assert_eq!(t.app.aprs_freq(), F, "unbound: manual APRS on 2 m");
    assert_eq!(t.app.aprs_shared(), Some(0), "unbound: shared follows manual 2 m chip 0 (A)");
}

/// P1 regression: on chip 1 an HF watched slot (needs_relay=true) is cancelled by Watch and must not be reported
/// as sharing the UHF APRS slot (needs_relay=false).
#[test]
fn seventy_cm_aprs_shared_excludes_relay_mismatched_hf_slot() {
    use ferrite_core::freq::{band, needs_relay, Band};
    let f70 = f70();
    let sats = [sat_with(ISS_ID, b"ISS", &[aprs_tp(f70)]), Sat::default()];
    let (mut t, _ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    assert_eq!(t.app.set_aprs_sat_id(ISS_ID), Ok(()));
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    assert_eq!(band(f70), (Band::Uhf, 1));
    let f_hf = ferrite_core::freq::mhz(50) + 100_000;
    assert_eq!(band(f_hf), (Band::Hf, 1), "same chip 1");
    assert_ne!(needs_relay(f70), needs_relay(f_hf), "relay state differs");
    t.app.set_vfo(0, f_hf);
    t.app.set_vfo(1, F);
    t.app.active = APRS_SLOT;
    t.app.set_watch(1); // A+B watched
    let _ = t.cmds();
    assert_eq!(t.app.watch_mask() & 1, 1);
    assert_eq!(t.app.aprs_shared(), None, "Watch cancels the relay-mismatched HF slot: it is not sharing");
    assert_eq!(t.app.aprs_priority(), None);
    // What the Watch does with this set: the mixed relay set is cancelled, dropping A from the turns.
    use ferrite_core::watch::{Cfg, Watch};
    let mut w = Watch::new();
    let cfg = Cfg { set: 0b101, active: 2, freq: [f_hf, F, f70], prio: 0b100, aprs: 0b100, ..Cfg::default() };
    let o = w.tick(0, &cfg, [false, false], false);
    assert!(o.cancelled, "Watch cancels the mixed relay set");
    assert_eq!(o.dropped, 0b001, "A dropped from the turns");
}

/// APRS-21 / LINK-19 on 70 cm: `priority=`/`shared=` in the uistate readback follow the UHF APRS slot on chip 1,
/// and disappear when no A/B slot listens there.
#[test]
fn seventy_cm_uistate_priority_and_shared() {
    use crate::sample::Sample;
    use ferrite_core::msg::{Device, LiveAll};
    let f70 = f70();
    let sats = [sat_with(ISS_ID, b"ISS", &[aprs_tp(f70)]), Sat::default()];
    let (mut t, _ctrl) = setup_el_with(Some(UTC), Some(HERE), 20.0, -6.0, sats);
    t.app.set_region(Some(Region::Us), false);
    t.app.set_aprs_freq(F).unwrap();
    t.app.set_aprs_mode(true);
    assert_eq!(t.app.set_aprs_sat_id(ISS_ID), Ok(()));
    t.wait(100);
    assert_eq!(t.app.aprs_sat_state(), SatState::Active);
    t.app.set_vfo(0, ferrite_core::freq::mhz(446)); // A active on chip 1
    t.app.set_vfo(1, F); // B on chip 0
    let _ = t.cmds();
    let st = Sample::new();
    while let Some(w) = t.app.pop_write() {
        st.apply(w);
    }
    let dev = Device::default();
    let live = LiveAll::default();
    let mut l = crate::term::cmd::Line::new();
    let read = |app: &App, st: &Sample, l: &mut crate::term::cmd::Line| -> std::vec::Vec<std::string::String> {
        let mut found = std::vec::Vec::new();
        for i in 0..400u16 {
            if !crate::uistate::line(app, st, &dev, &live, i, l) {
                break;
            }
            let s = std::string::String::from_utf8_lossy(l.as_bytes()).into_owned();
            if s.contains("aprs_card") || s.contains("shared=") || s.contains("priority=") {
                found.push(s);
            }
        }
        found
    };
    let found = read(&t.app, &st, &mut l);
    let card = found.iter().find(|l| l.starts_with("aprs_card")).expect("aprs_card line");
    assert!(card.contains("priority=\"APRS first\""), "priority in card line: {card}");
    assert!(found.iter().any(|l| l.contains("shared=1")), "shared=1 in the slot line: {found:?}");
    // A back on VHF (chip 0): no A/B slot listens on chip 1, so no shared=/priority=
    t.app.set_vfo(0, ferrite_core::freq::mhz(145) + 520_000);
    let _ = t.cmds();
    let found = read(&t.app, &st, &mut l);
    assert!(!found.iter().any(|l| l.contains("shared=")), "no shared= when another chip: {found:?}");
    assert!(!found.iter().any(|l| l.contains("priority=")), "no priority= when another chip: {found:?}");
}
