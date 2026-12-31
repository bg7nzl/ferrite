//! FR-5/FR-6/FR-9/FR-10: the App's one UtcClock service, GPS protection and manual override state table,
//! source ownership, and the local `0 6 6` manual entry on the same atomic event path.

use super::*;
use ferrite_core::utc::{ClockOwner, GpsTimeSample, ManualOutcome};

fn app() -> App {
    let mut a = App::new(crate::tests::set());
    while a.pop_cmd().is_some() {}
    a
}

fn gps(a: &mut App, utc_ms: u64, tick: u64) -> bool {
    a.gps_time_sample(GpsTimeSample { utc_ms, tick })
}

fn menu0(t: &mut T, path: &[u8]) {
    t.tap(Key::Menu);
    t.tap(Key::Digit(0));
    for &d in path {
        t.tap(Key::Digit(d));
    }
}

#[test]
fn fr5_state_table_sources_protection_and_retake() {
    const T0: u64 = 10_000;
    const UTC: u64 = 1_791_383_530_000;
    let mut a = app();
    // Unset: no time, source 0.
    let s = a.clock_snapshot();
    assert!(!s.valid && s.source == 0 && s.owner == ClockOwner::Unset && s.utc_ms.is_none());
    assert_eq!(a.clock_source(), 0);

    // Legal RMC -> GpsOwned, source 1 and an exact ms anchor.
    a.set_tick(T0);
    assert!(gps(&mut a, UTC + 900, T0));
    let s = a.clock_snapshot();
    assert!(s.valid && s.owner == ClockOwner::GpsOwned && s.source == 1 && s.utc_ms == Some(UTC + 900));
    assert_eq!(a.utc_at(T0 + 250), Some(UTC + 900 + 125));
    assert_eq!(s.gps_age_ms, Some(0));

    // Inside the 5 s window manual is rejected and changes nothing, including source and trim reset.
    a.set_tick(T0 + 4_999 * 2);
    let before = a.clock_snapshot();
    assert_eq!(a.manual_clock_at(UTC + 100_000, T0 + 4_999 * 2), ManualOutcome::GpsProtected);
    assert_eq!(a.clock_snapshot(), before, "protected manual is atomic no-op");
    assert_eq!(a.utc_at(T0 + 4_999 * 2), Some(UTC + 900 + 4_999));

    // At exactly 5 s the window is over: accepted into ManualOverride (source 2).
    a.set_tick(T0 + 5_000 * 2);
    let manual = UTC + 50_000;
    assert_eq!(a.manual_clock_at(manual, T0 + 5_000 * 2), ManualOutcome::Applied);
    assert_eq!(a.clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(a.clock_source(), 2);
    assert_eq!(a.utc_at(T0 + 5_000 * 2), Some(manual));
    assert_eq!(a.utc_at(T0 + 5_250 * 2), Some(manual + 250));

    // Retained GPS extrapolation/position never overwrites manual.
    assert_eq!(a.utc_at(T0 + 7_000 * 2), Some(manual + 2_000));

    // A late RMC received before the manual event cannot take back.
    assert!(!gps(&mut a, UTC + 6_000, T0 + 4_998 * 2));
    assert_eq!(a.clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(a.clock_source(), 2);

    // Same UTC duplicate (even re-sent after manual) is ignored and cannot take back.
    assert!(!gps(&mut a, UTC + 900, T0 + 6_000 * 2));
    assert_eq!(a.clock_owner(), ClockOwner::ManualOverride);

    // A new legal RMC received after the manual event takes over (explicit resync) and clears manual.
    assert!(gps(&mut a, manual + 3_000, T0 + 7_000 * 2));
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.clock_source(), 1);
    assert_eq!(a.utc_at(T0 + 7_000 * 2), Some(manual + 3_000));
    assert_eq!(a.clock_snapshot_at(T0 + 7_500 * 2).gps_age_ms, Some(500));
}

#[test]
fn clock_gps_off_manual_accepts_and_rmc_never_takes() {
    const T0: u64 = 10_000;
    const UTC: u64 = 1_791_383_530_000;
    let mut a = app();
    assert!(gps(&mut a, UTC, T0));
    a.settings_mut().clock_gps = false;
    let manual = UTC + 9_000;
    a.set_tick(T0 + 100);
    assert_eq!(a.manual_clock_at(manual, T0 + 100), ManualOutcome::Applied, "clock_gps off: no protection");
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::ManualOverride, 2));
    // New legal RMC while clock_gps off is ignored and does not overwrite manual.
    assert!(!gps(&mut a, UTC + 20_000, T0 + 1_000));
    assert_eq!(a.clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(a.utc_at(T0 + 1_000), Some(manual + 450));
    // Turning clock_gps back on: the next legal RMC takes over again.
    a.settings_mut().clock_gps = true;
    assert!(gps(&mut a, UTC + 30_000, T0 + 2_000));
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::GpsOwned, 1));
}

#[test]
fn wake_without_rmc_does_not_refresh_or_retake() {
    const T0: u64 = 10_000;
    const UTC: u64 = 1_791_383_530_000;
    let mut a = app();
    assert!(gps(&mut a, UTC, T0));
    assert_eq!(a.manual_clock_at(UTC + 100_000, T0 + 6_000 * 2), ManualOutcome::Applied);
    // Time passes while the module is waking/backing off with no legal RMC: age grows, Manual stays.
    a.set_tick(T0 + 60_000 * 2);
    let snap = a.clock_snapshot();
    assert_eq!(snap.owner, ClockOwner::ManualOverride);
    assert_eq!(snap.gps_age_ms, Some(60_000));
    assert!(!snap.protected, "outside the 5 s window");
    assert_eq!(snap.source, 2);
}

#[test]
fn local_0_6_6_uses_same_protection_and_applies_at_confirmation_without_house() {
    // Fresh GPS RMC protects 0 6 6: rejected, clock and source unchanged.
    let mut t = T::new();
    t.app.set_now(t.t);
    let tick = t.app.now_tick();
    let base_ms = 1_791_383_530_000;
    assert!(t.app.gps_time_sample(GpsTimeSample { utc_ms: base_ms, tick }));
    let before = t.app.utc_ms_now();
    let tz_zero = crate::settings::TIME_ZONES.iter().position(|&q| q == 0).unwrap() as u8;
    t.app.set.tz = tz_zero;
    menu0(&mut t, &[6, 6]);
    t.tap(Key::Menu);
    assert!(matches!(t.app.screen(), Screen::Text(_)));
    for c in b"202610081430" {
        t.tap(Key::Digit(c - b'0'));
    }
    t.tap(Key::Menu);
    assert!(matches!(t.app.screen(), Screen::Text(_)), "protected 0 6 6 is refused with a prompt");
    assert_eq!(t.app.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(t.app.clock_source(), 1);
    let after = t.app.utc_ms_now().unwrap();
    assert!(after >= before.unwrap(), "clock keeps running from GPS, not replaced");

    // Same local entry when the fresh RMC is 5+ seconds old: accepted into ManualOverride at the
    // confirmation tick, visible immediately (no housekeeping turn).
    let mut t = T::new();
    t.app.set_now(t.t);
    let old_tick = t.app.now_tick();
    assert!(t.app.gps_time_sample(GpsTimeSample { utc_ms: base_ms, tick: old_tick }));
    t.t += 6_000;
    t.app.set.tz = tz_zero;
    menu0(&mut t, &[6, 6]);
    t.tap(Key::Menu);
    for c in b"202610081430" {
        t.tap(Key::Digit(c - b'0'));
    }
    t.tap(Key::Menu);
    assert_eq!(t.app.clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(t.app.clock_source(), 2);
    let want = u64::from(ferrite_core::gps::unix_time(81_026, 143_000).unwrap()) * 1000;
    let got = t.app.utc_at(t.app.now_tick()).unwrap();
    assert!(got >= want && got < want + 5_000, "local time applied at the confirmation tick: {got} vs {want}");
    assert!(!matches!(t.app.screen(), Screen::Text(_)), "accepted input closes the editor");
}

#[test]
fn position_fix_good_and_gga_never_move_the_utc_clock() {
    use crate::gpsdata::GpsData;
    use ferrite_core::msg::GpsFix;
    let mut a = app();
    a.set_now(10_000);
    assert!(gps(&mut a, 1_791_383_530_900, 20_000));
    let before = a.clock_snapshot();
    // Position fix and `good` updates (including a fix with unix=0) carry no UTC; the clock keeps running from
    // its RMC anchor and its freshness is unchanged.
    let g = GpsData::new();
    g.set_fix(GpsFix { on: true, fix: 3, unix: 1_791_383_530, at_ms: 20_000, ..GpsFix::default() });
    g.set_fix(GpsFix { on: true, fix: 3, unix: 0, at_ms: 20_001, ..GpsFix::default() });
    g.tick(20_000);
    assert_eq!(a.clock_snapshot(), before, "position/good do not touch UtcClock");
    assert_eq!(a.clock_snapshot().gps_age_ms, Some(0));
    // Time passing grows age without any position/fix changing the anchor.
    a.set_now(10_250);
    assert_eq!(a.clock_snapshot().gps_age_ms, Some(250));
    assert_eq!(a.clock_snapshot().owner, ClockOwner::GpsOwned);
}

#[test]
fn set_now_extends_monotonically_across_u32_ms_wrap() {
    const UTC: u64 = 1_791_383_530_000;
    let mut a = app();
    // Start from a real u64 tick just before the 49.7-day u32 millisecond wrap.
    let pre_ms = u64::from(u32::MAX) - 5; // 2^32 - 6 ms
    a.set_tick(pre_ms * TICKS_PER_MS);
    assert_eq!(a.now(), pre_ms as u32);
    let tick = a.now_tick();
    assert!(gps(&mut a, UTC, tick));
    // The compatibility u32-ms setter crosses the wrap: 2^32 + 10 ms, not truncated to 10 ms.
    a.set_now(10);
    assert_eq!(a.now_tick() / TICKS_PER_MS, (1u64 << 32) + 10);
    assert_eq!(a.now(), 10);
    assert_eq!(a.utc_at(a.now_tick()), Some(UTC + 16), "anchor not pulled back by the u32 wrap");
    let snap = a.clock_snapshot();
    assert_eq!(snap.gps_age_ms, Some(16));
    assert!(snap.protected, "still inside the 5 s window across the wrap");
    let before = snap;
    assert_eq!(a.manual_clock_now(UTC + 999_000), ManualOutcome::GpsProtected);
    assert_eq!(a.clock_snapshot(), before, "u32 wrap must not fake a >5 s age");
    // Beyond the window after the wrap: accepted at the extended tick, UTC still monotonic/not truncated.
    let post_ms = (1u64 << 32) + 6_000;
    a.set_now(post_ms as u32);
    assert_eq!(a.now_tick() / TICKS_PER_MS, post_ms);
    assert_eq!(a.utc_at(a.now_tick()), Some(UTC + 6_006));
    assert_eq!(a.manual_clock_now(UTC + 100_000), ManualOutcome::Applied);
    assert_eq!(a.utc_at(a.now_tick()), Some(UTC + 100_000));
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::ManualOverride, 2));
}

#[test]
fn sat_clock_source_hint_uses_true_ownership() {
    let mut a = app();
    a.set_tick(1_000);
    assert!(!a.clock_is_gps());
    assert!(gps(&mut a, 1_791_383_530_000, 1_000));
    assert!(a.clock_is_gps());
    // Simulated manual time stays Manual, never disguised as GPS.
    a.sat_clock(Some(1_800_000_000), false, None);
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::ManualOverride, 2));
    assert!(!a.clock_is_gps());
    // Simulated legal GPS sample is true GpsOwned.
    a.sat_clock(Some(1_800_000_060), true, None);
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::GpsOwned, 1));
    assert!(a.clock_is_gps());
    // Unset has no source and no approximate-time claim.
    a.sat_clock(None, false, None);
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::Unset, 0));
    assert!(!a.clock_is_gps());
    // SAT-5 pass-page hint follows ownership: manual/unset are approximate, GPS-owned isn't.
    assert!(crate::screens::sat::time_uncertain(&a));
    a.sat_clock(Some(1_800_000_000), false, None);
    assert!(crate::screens::sat::time_uncertain(&a), "manual time shows ±1 min");
    a.sat_clock(Some(1_800_000_060), true, None);
    assert!(!crate::screens::sat::time_uncertain(&a), "GPS-owned time is the precise source");
}

/// FR-5: a same-tick GPS sample wins over a manual event, and the shared local Clock apply uses the stored
/// event tick (never the current tick); a late old RMC received before that event cannot rewrite it.
#[test]
fn same_tick_gps_wins_and_local_apply_keeps_stored_event_tick() {
    const T0: u64 = 10_000;
    const UTC: u64 = 1_791_383_530_000;
    let mut a = app();
    a.set_tick(T0);
    assert!(gps(&mut a, UTC, T0));
    // Same tick: protection is checked after the equal-tick ordering gate, so GPS wins.
    assert_eq!(a.manual_clock_at(UTC + 100_000, T0), ManualOutcome::GpsProtected);
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::GpsOwned, 1));
    // Outside the 5 s window the manual event applies at its stored confirmation tick even when the App's
    // current tick has already moved on.
    let event_tick = T0 + 6_000 * 2;
    let target = UTC + 200_000;
    a.set_tick(T0 + 10_000 * 2);
    assert_eq!(crate::screens::text::apply_clock(&mut a, target, event_tick), ManualOutcome::Applied);
    assert_eq!(a.utc_at(event_tick), Some(target), "anchored at the original event tick");
    assert_eq!(a.utc_at(T0 + 10_000 * 2), Some(target + 4_000));
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::ManualOverride, 2));
    // A late old RMC received before the manual tick cannot patch it; a later new RMC takes over.
    assert!(!gps(&mut a, UTC + 50_000, event_tick - 2));
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::ManualOverride, 2));
    assert_eq!(a.utc_at(event_tick), Some(target));
    assert!(gps(&mut a, target + 5_000, event_tick + 2));
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::GpsOwned, 1));
}

fn clock_editor_with_digits(t: &mut T, text: &[u8]) {
    let tz_zero = crate::settings::TIME_ZONES.iter().position(|&q| q == 0).unwrap() as u8;
    t.app.set.tz = tz_zero;
    menu0(t, &[6, 6]);
    t.tap(Key::Menu);
    assert!(matches!(t.app.screen(), Screen::Text(_)));
    for &c in text {
        t.tap(Key::Digit(c - b'0'));
    }
}

fn clock_text_open(t: &T) -> bool {
    matches!(t.app.screen(), Screen::Text(text) if text.to == crate::screens::text::TextFor::Clock)
}

/// FR-5/KEY-14: locked MENU does not confirm the Clock editor; unlocking restores the normal confirmation.
#[test]
fn local_0_6_6_locked_menu_does_not_set() {
    let mut t = T::new();
    clock_editor_with_digits(&mut t, b"202610081430");
    t.app.lock_keys(false);
    t.tap(Key::Menu);
    assert_eq!(t.app.clock_owner(), ClockOwner::Unset, "locked MENU must not set the clock");
    assert!(clock_text_open(&t), "the editor stays open through the refused confirm");
    t.app.unlock();
    t.tap(Key::Menu);
    assert_eq!(t.app.clock_owner(), ClockOwner::ManualOverride);
    assert!(!clock_text_open(&t));
}

/// FR-5/DISP-15: the key that wakes a dark screen is swallowed and does not confirm; its release clears
/// swallow so the next press works normally.
#[test]
fn local_0_6_6_dark_wake_menu_does_not_set_and_clears_swallow() {
    let mut t = T::new();
    t.app.set.backlight = 3; // 15 s
    clock_editor_with_digits(&mut t, b"202610081430");
    t.wait(16_000);
    assert!(t.app.dark());
    t.tap(Key::Menu); // wakes only
    assert!(!t.app.dark());
    assert_eq!(t.app.clock_owner(), ClockOwner::Unset, "waking MENU never confirms the clock");
    assert!(clock_text_open(&t), "editor kept through the waking key");
    t.tap(Key::Menu); // swallow cleared: normal confirm
    assert_eq!(t.app.clock_owner(), ClockOwner::ManualOverride);
    assert!(!clock_text_open(&t));
}

/// FR-5: with the firmware's deferred seam, a guarded confirmation records one pending confirm at the event
/// tick without applying old/current text or closing the editor until the firmware's gate takes it.
#[test]
fn local_0_6_6_deferred_seam_records_guarded_confirm_once() {
    let mut t = T::new();
    t.app.set_now(t.t);
    crate::screens::text::set_clock_confirm_deferred(&mut t.app, true);
    clock_editor_with_digits(&mut t, b"202610081430");
    t.tap(Key::Menu);
    assert_eq!(t.app.clock_owner(), ClockOwner::Unset, "not applied before the firmware gate");
    assert!(clock_text_open(&t), "editor stays open while waiting");
    assert!(crate::screens::text::clock_confirm_pending(&t.app));
    let local = crate::gpsdata::parse_clock(b"202610081430").unwrap();
    let utc = crate::gpsdata::local_to_utc(local, t.app.set.tz);
    assert_eq!(crate::screens::text::clock_confirm_utc(&t.app), Some(u64::from(utc) * 1000));
    assert!(crate::screens::text::take_clock_confirm(&mut t.app));
    assert!(!crate::screens::text::take_clock_confirm(&mut t.app), "taken once");
    // Firmware gate ready path applies at the recorded tick.
    let tick = t.app.now_tick();
    let _ = crate::screens::text::apply_clock(&mut t.app, u64::from(utc) * 1000, tick);
    assert_eq!(t.app.clock_owner(), ClockOwner::ManualOverride);
    assert!(!clock_text_open(&t));
}

#[test]
fn set_now_extends_odd_tick_and_preserves_parity_across_u32_wrap() {
    let mut a = app();
    a.set_tick(20_001); // 10_000.5 ms
    assert_eq!(a.now_tick(), 20_001);
    a.set_now(10_000); // same millisecond: the odd sub-ms bit stays
    assert_eq!(a.now_tick(), 20_001);
    a.set_now(10_250); // +250 ms: +500 ticks, still odd
    assert_eq!(a.now_tick(), 20_501);
    assert_eq!(a.now_tick() & 1, 1, "parity preserved");
    // Odd tick just before the 49.7-day u32 ms wrap; crossing keeps extending the real u64 tick.
    let pre_ms = u64::from(u32::MAX) - 6; // 2^32 - 7 ms
    a.set_tick(pre_ms * TICKS_PER_MS + 1);
    let tick = a.now_tick();
    a.set_now(10); // 17 ms forward over the wrap: +34 ticks
    assert_eq!(a.now_tick(), tick + 34);
    assert_eq!(a.now_tick() & 1, 1);
    assert_eq!(a.now_tick() / TICKS_PER_MS, (1u64 << 32) + 10);
}

#[test]
fn app_gps_time_gated_holds_candidate_state_outside_the_clock() {
    use ferrite_core::rmc::RmcGate;
    const UTC: u64 = 1_791_383_530_000;
    const FUTURE: u64 = 4_070_908_800_000;
    let mut a = app();
    let mut gate = RmcGate::new();
    let s = |utc_ms: u64, tick: u64| GpsTimeSample { utc_ms, tick };
    assert!(a.gps_time_gated(&mut gate, s(UTC, 10_000)));
    let before = a.clock_snapshot_at(14_000);
    // One abnormal future sentence: no clock change, the candidate lives in the gate.
    assert!(!a.gps_time_gated(&mut gate, s(FUTURE, 12_000)));
    assert_eq!(a.clock_snapshot_at(14_000), before);
    // Three consistent future sentences re-base through the same gated App entry.
    assert!(!a.gps_time_gated(&mut gate, s(FUTURE + 1_000, 14_000)));
    assert!(a.gps_time_gated(&mut gate, s(FUTURE + 2_000, 16_000)));
    assert_eq!(a.utc_at(16_000), Some(FUTURE + 2_000));
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::GpsOwned, 1));
}

// ---- Host tests for the firmware GpsUi manual gate state machine (`crate::gpsui::GpsUiGate`). ----

struct FakeGateHost {
    recover: bool,
    sample: Option<GpsTimeSample>,
}

impl FakeGateHost {
    fn new() -> Self {
        FakeGateHost { recover: false, sample: None }
    }
}

impl crate::gpsui::GpsUiHost for FakeGateHost {
    fn recover(&mut self) -> bool {
        core::mem::take(&mut self.recover)
    }
    fn sample(&mut self) -> Option<GpsTimeSample> {
        self.sample.take()
    }
}

/// FR-5/FR-9: a sample already signalled is consumed before the manual decision, so a fresh same-or-earlier
/// sample still protects the manual setting (GPS wins at equal tick).
#[test]
fn gps_gate_consumes_signalled_sample_before_manual_protection() {
    use crate::gpsui::GpsUiGate;
    use ferrite_core::utc::{ClockOwner, ManualOutcome};

    let utc = 1_791_383_530_000u64;
    let manual_tick = 20_000u64;
    let sample_tick = manual_tick - 200; // 100 ms earlier, fresh
    let target = utc + 900_000;

    // Link path: the Signal holds a legal sample at or before the frame's receive tick.
    let mut a = app();
    a.set_tick(manual_tick);
    let mut host = FakeGateHost::new();
    host.sample = Some(GpsTimeSample { utc_ms: utc, tick: sample_tick });
    let mut gate = GpsUiGate::new();
    gate.before_manual(&mut a, &mut host, manual_tick);
    assert!(host.sample.is_none(), "the hook consumed the signalled sample");
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.utc_at(manual_tick), Some(utc + 100));
    assert_eq!(a.manual_clock_at(target, manual_tick), ManualOutcome::GpsProtected, "fresh GPS protects");
    assert_eq!((a.clock_owner(), a.clock_source()), (ClockOwner::GpsOwned, 1));

    // Local path: same protection at an equal tick.
    let mut b = app();
    b.set_tick(manual_tick);
    let mut h2 = FakeGateHost::new();
    h2.sample = Some(GpsTimeSample { utc_ms: utc, tick: manual_tick });
    let mut g2 = GpsUiGate::new();
    g2.before_manual(&mut b, &mut h2, manual_tick);
    assert!(h2.sample.is_none(), "the hook consumed the signalled sample");
    assert_eq!(b.manual_clock_at(target, manual_tick), ManualOutcome::GpsProtected, "equal tick: GPS wins");
    assert_eq!(b.utc_at(manual_tick), Some(utc));
}

/// FR-5/FR-9: a sample whose `$` tick is after the manual event is held in the GpsUi pending_sample, never
/// applied across the manual decision; it is applied on the next pass after the manual event.
#[test]
fn gps_gate_later_sample_does_not_cross_manual_event() {
    use crate::gpsui::GpsUiGate;
    use ferrite_core::utc::{ClockOwner, ManualOutcome};

    let manual_tick = 20_000u64;
    let later_tick = manual_tick + 200;
    let utc_before = 1_791_383_530_000u64;
    let utc_after = utc_before + 5_000;
    let manual = 1_793_700_000_000u64;

    // Link path: later sample stored; manual applies; next pass applies the later sample after it.
    let mut a = app();
    a.set_tick(manual_tick);
    let mut host = FakeGateHost::new();
    host.sample = Some(GpsTimeSample { utc_ms: utc_after, tick: later_tick });
    let mut gate = GpsUiGate::new();
    gate.before_manual(&mut a, &mut host, manual_tick);
    assert_eq!(a.clock_owner(), ClockOwner::Unset, "later sample must not apply before manual");
    assert_eq!(a.manual_clock_at(manual, manual_tick), ManualOutcome::Applied, "manual not protected by later sample");
    assert_eq!(a.utc_at(manual_tick), Some(manual));
    gate.pass(&mut a, &mut host, &LiveAll::default(), &crate::data::NoData);
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.utc_at(later_tick), Some(utc_after), "sample anchored at its own later tick");
    assert_eq!(a.utc_at(manual_tick), Some(utc_after - 100), "later GPS anchor extrapolates back 50 ms");

    // Late old sample after manual: clock rejects it (no post-hoc patching), manual stays.
    let mut h_old = FakeGateHost::new();
    h_old.sample = Some(GpsTimeSample { utc_ms: utc_before, tick: manual_tick - 100 });
    gate.pass(&mut a, &mut h_old, &LiveAll::default(), &crate::data::NoData);
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.utc_at(later_tick), Some(utc_after), "old sample did not patch the clock");

    // Local path: the same later sample is held and does not protect the immediate manual apply.
    let mut b = app();
    b.set_tick(manual_tick);
    let mut h2 = FakeGateHost::new();
    h2.sample = Some(GpsTimeSample { utc_ms: utc_after, tick: later_tick });
    let mut g2 = GpsUiGate::new();
    g2.before_manual(&mut b, &mut h2, manual_tick);
    assert_eq!(b.clock_owner(), ClockOwner::Unset);
    assert_eq!(b.manual_clock_at(manual, manual_tick), ManualOutcome::Applied);
    g2.pass(&mut b, &mut h2, &LiveAll::default(), &crate::data::NoData);
    assert_eq!(b.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(b.utc_at(later_tick), Some(utc_after));
}

// ---- FR-11/T10: production GpsUiGate wiring (real companion, tx safety, owner reset) ----

fn round_div(n: i128, d: i128) -> i128 {
    let half = d / 2;
    if n >= 0 { (n + half) / d } else { -((-n + half) / d) }
}

/// The production GpsUiGate companion drives the App's one UtcClock: frequency trim actually changes the
/// future `utc_at` slope and holdover, and phase slew actually changes the output rate without jumping at rx.
#[test]
fn gps_gate_trim_drives_real_utc_slope_phase_and_holdover() {
    use crate::gpsui::GpsUiGate;
    let live = LiveAll::default();
    let data = crate::data::NoData;
    let t0 = 10_000u64;
    let base = 1_800_000_000_000u64;
    let mut a = app();
    let mut host = FakeGateHost::new();
    let mut gate = GpsUiGate::new();
    let (mut utc, mut acc) = (base, 0i128);
    let mut tick = t0;
    for _ in 1..=300u64 {
        utc += 1_000;
        acc += 2_000_000 + 2 * 20; // +20 ppm oscillator: 2000 ticks/s runs fast
        tick = t0 + round_div(acc, 1_000) as u64;
        host.sample = Some(GpsTimeSample { utc_ms: utc, tick });
        gate.pass(&mut a, &mut host, &live, &data);
    }
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    let at = |a: &App, t: u64| a.utc_at(t).expect("UTC clock");
    let delta = at(&a, tick + 200_000) - at(&a, tick);
    assert!(
        (99_990..99_999).contains(&delta),
        "trimmed output over 100 s holdover must be slower than 1:1 (+20 ppm): {delta}"
    );
    let delta2 = at(&a, tick + 400_000) - at(&a, tick);
    assert!(
        (199_980..199_998).contains(&delta2),
        "holdover keeps the estimated slope: {delta2}"
    );
    assert_ne!(gate.discipline().residuals(), (0, 0), "companion filter ran on the one UtcClock");
    assert_eq!(a.utc_ms_now(), a.utc_at(a.now_tick()), "the same App UtcClock is the only output");

    // Phase: a +500 ms sample does not jump utc_at(rx); bounded slew changes the subsequent output rate.
    let mut a2 = app();
    let mut h2 = FakeGateHost::new();
    let mut g2 = GpsUiGate::new();
    h2.sample = Some(GpsTimeSample { utc_ms: base, tick: t0 });
    g2.pass(&mut a2, &mut h2, &live, &data);
    let t2 = t0 + 2_000;
    let before = a2.utc_at(t2).unwrap();
    h2.sample = Some(GpsTimeSample { utc_ms: base + 1_500, tick: t2 });
    g2.pass(&mut a2, &mut h2, &live, &data);
    assert_eq!(a2.utc_at(t2), Some(before), "phase sample must not jump the output at rx");
    let slew_delta = a2.utc_at(t2 + 2_000).unwrap() - before;
    assert!(
        (1_001..=1_002).contains(&slew_delta),
        "bounded phase slew must change the output slope while catching up: {slew_delta}"
    );
}

/// Normal GpsOwned samples during a transmit-sensitive window still update residuals/P/age, but the actual
/// output trajectory (slope) is unchanged.
#[test]
fn gps_gate_sensitive_normal_sample_updates_age_not_output() {
    use crate::gpsui::GpsUiGate;
    let live = LiveAll::default();
    let mut keyed = LiveAll::default();
    keyed.tx.keyed = true;
    let data = crate::data::NoData;
    let t0 = 10_000u64;
    let base = 1_800_000_000_000u64;
    let mut a = app();
    let mut host = FakeGateHost::new();
    let mut gate = GpsUiGate::new();
    let (mut utc, mut acc) = (base, 0i128);
    let mut tick;
    for _ in 1..=120u64 {
        utc += 1_000;
        acc += 2_000_000 + 2 * 20;
        tick = t0 + round_div(acc, 1_000) as u64;
        host.sample = Some(GpsTimeSample { utc_ms: utc, tick });
        gate.pass(&mut a, &mut host, &live, &data);
    }
    // One more normal sample arrives while keyed: trajectory at its rx and 100 s later must stay put.
    utc += 1_000;
    acc += 2_000_000 + 2 * 20;
    tick = t0 + round_div(acc, 1_000) as u64;
    let old_at = a.utc_at(tick).unwrap();
    let old_future = a.utc_at(tick + 200_000).unwrap();
    let unc = gate.discipline().uncertainty();
    let res = gate.discipline().residuals();
    host.sample = Some(GpsTimeSample { utc_ms: utc, tick });
    gate.pass(&mut a, &mut host, &keyed, &data);
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.utc_at(tick), Some(old_at), "anchor value at rx unchanged");
    assert_eq!(a.utc_at(tick + 200_000), Some(old_future), "output trajectory/slope unchanged while keyed");
    assert_eq!(a.clock_snapshot_at(tick).gps_age_ms, Some(0), "age refreshed");
    assert_ne!(gate.discipline().uncertainty(), unc, "uncertainty updated");
    assert_ne!(gate.discipline().residuals(), res, "residuals updated");
}

/// Unset, Manual takeover and recapture hard rebases are deferred while transmit timing is active, apply at
/// the original sample rx once safety returns, and an accepted new manual clears an old pending rebase.
#[test]
fn gps_gate_defers_hard_rebase_during_tx_and_applies_once_at_original_rx() {
    use crate::gpsui::GpsUiGate;
    use ferrite_core::discipline::GpsDiscipline;
    let safe = LiveAll::default();
    let mut keyed = LiveAll::default();
    keyed.tx.keyed = true;
    let data = crate::data::NoData;
    const T0: u64 = 10_000;
    const UTC0: u64 = 1_800_000_000_000;

    // Unset first sample deferred, then applied once at its original rx.
    let mut a = app();
    let mut h = FakeGateHost::new();
    let mut g = GpsUiGate::new();
    let s1 = GpsTimeSample { utc_ms: UTC0 + 1_000, tick: T0 + 2_000 };
    h.sample = Some(s1);
    g.pass(&mut a, &mut h, &keyed, &data);
    assert_eq!(a.clock_owner(), ClockOwner::Unset);
    assert_eq!(a.utc_at(s1.tick), None);
    assert_eq!(g.discipline().pending_rebase(), Some(s1));
    g.pass(&mut a, &mut h, &safe, &data);
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.utc_at(s1.tick), Some(s1.utc_ms), "hard rebase applied at original rx");
    assert_eq!(a.clock_snapshot_at(s1.tick + 200).gps_age_ms, Some(100));
    assert!(g.discipline().pending_rebase().is_none());
    let snap = a.clock_snapshot_at(s1.tick + 400);
    g.pass(&mut a, &mut h, &safe, &data);
    assert_eq!(a.clock_snapshot_at(s1.tick + 400), snap, "deferred rebase applied only once");

    // ManualOverride GPS retake deferred; Manual 1:1 stays until safety, then retakes at original rx.
    let mut a = app();
    let mut h = FakeGateHost::new();
    let mut g = GpsUiGate::new();
    let manual_tick = T0 + 10_000;
    let manual_utc = UTC0 + 500_000;
    assert_eq!(a.manual_clock_at(manual_utc, manual_tick), ManualOutcome::Applied);
    g.reconcile(&mut a);
    let s2 = GpsTimeSample { utc_ms: UTC0 + 600_000, tick: manual_tick + 2_000 };
    h.sample = Some(s2);
    g.pass(&mut a, &mut h, &keyed, &data);
    assert_eq!(a.clock_owner(), ClockOwner::ManualOverride, "retake deferred while keyed");
    assert_eq!(a.utc_at(s2.tick), Some(manual_utc + 1_000), "manual stays 1:1");
    assert_eq!(g.discipline().pending_rebase(), Some(s2));
    g.pass(&mut a, &mut h, &safe, &data);
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.utc_at(s2.tick), Some(s2.utc_ms), "retake at original rx");
    assert_eq!(g.discipline(), &GpsDiscipline::new(), "retake resets trim/filter");

    // Abnormal recapture deferred until safety and reset on application.
    let mut a = app();
    let mut h = FakeGateHost::new();
    let mut g = GpsUiGate::new();
    for k in 0..5u64 {
        let s = GpsTimeSample { utc_ms: UTC0 + k * 1_000, tick: T0 + k * 2_000 };
        h.sample = Some(s);
        g.pass(&mut a, &mut h, &safe, &data);
    }
    let clock_before = a.clock;
    let mut third = None;
    for k in 0..3u64 {
        let tick = T0 + (5 + k) * 2_000;
        let s = GpsTimeSample { utc_ms: UTC0 + (5 + k) * 1_000 + 100_000, tick };
        h.sample = Some(s);
        g.pass(&mut a, &mut h, &keyed, &data);
        if k < 2 {
            assert_eq!(a.clock, clock_before, "clock unchanged while recapture deferred {k}");
        } else {
            third = Some(s);
        }
    }
    let third = third.unwrap();
    assert_eq!(a.clock, clock_before);
    assert_eq!(g.discipline().pending_rebase(), Some(third));
    g.pass(&mut a, &mut h, &safe, &data);
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(a.utc_at(third.tick), Some(third.utc_ms), "recapture applied at original rx");
    assert_eq!(g.discipline(), &GpsDiscipline::new(), "recapture resets trim/filter");

    // Accepted new manual clears an old deferred rebase and cannot be overwritten when safety returns.
    let mut a = app();
    let mut h = FakeGateHost::new();
    let mut g = GpsUiGate::new();
    let old = GpsTimeSample { utc_ms: UTC0 + 1_000, tick: T0 + 2_000 };
    h.sample = Some(old);
    g.pass(&mut a, &mut h, &keyed, &data);
    assert_eq!(g.discipline().pending_rebase(), Some(old));
    let mt = T0 + 4_000;
    let mu = UTC0 + 900_000;
    assert_eq!(a.manual_clock_at(mu, mt), ManualOutcome::Applied);
    g.reconcile(&mut a);
    assert!(g.discipline().pending_rebase().is_none(), "accepted manual clears pending rebase");
    assert_eq!(a.clock_owner(), ClockOwner::ManualOverride);
    g.pass(&mut a, &mut h, &safe, &data);
    assert_eq!(a.clock_owner(), ClockOwner::ManualOverride, "old deferred GPS cannot take over");
    assert_eq!(a.utc_at(mt), Some(mu));
}

/// `clock_gps = off` clears a pending hard rebase and its deferred application cannot take over; after
/// re-enabling, a fresh sample follows the normal rules.
#[test]
fn gps_gate_clock_gps_off_clears_pending_rebase() {
    use crate::gpsui::GpsUiGate;
    let mut keyed = LiveAll::default();
    keyed.tx.keyed = true;
    let safe = LiveAll::default();
    let data = crate::data::NoData;
    let mut a = app();
    let mut h = FakeGateHost::new();
    let mut g = GpsUiGate::new();
    let s = GpsTimeSample { utc_ms: 1_800_000_001_000, tick: 12_000 };
    h.sample = Some(s);
    g.pass(&mut a, &mut h, &keyed, &data);
    assert_eq!(a.clock_owner(), ClockOwner::Unset);
    assert_eq!(g.discipline().pending_rebase(), Some(s));
    a.settings_mut().clock_gps = false;
    g.pass(&mut a, &mut h, &keyed, &data);
    assert!(g.discipline().pending_rebase().is_none(), "clock_gps off clears pending hard rebase");
    assert_eq!(a.clock_owner(), ClockOwner::Unset);
    assert!(!a.clock_snapshot().valid);
    a.settings_mut().clock_gps = true;
    g.pass(&mut a, &mut h, &safe, &data);
    assert_eq!(a.clock_owner(), ClockOwner::Unset, "old pending cannot take over after re-enable");
    assert!(g.discipline().pending_rebase().is_none());
    h.sample = Some(s);
    g.pass(&mut a, &mut h, &safe, &data);
    assert_eq!(a.clock_owner(), ClockOwner::GpsOwned, "a fresh sample uses normal rules");
    assert_eq!(a.utc_at(s.tick), Some(s.utc_ms));
}

/// Local `0 6 6` through the production gate resets trim on acceptance; protected and stale manual events
/// leave both the UtcClock and the companion bit-for-bit unchanged.
#[test]
fn gps_gate_local_confirm_and_ignored_manual_reset_matrix() {
    use crate::gpsui::GpsUiGate;
    use crate::screens::text;
    use ferrite_core::discipline::GpsDiscipline;
    let live = LiveAll::default();
    let data = crate::data::NoData;
    let t0 = 10_000u64;
    let base = 1_800_000_000_000u64;
    let mut t = T::new();
    let mut host = FakeGateHost::new();
    let mut gate = GpsUiGate::new();
    let (mut utc, mut acc) = (base, 0i128);
    let mut last_tick = t0;
    for _ in 1..=120u64 {
        utc += 1_000;
        acc += 2_000_000 + 2 * 20;
        last_tick = t0 + round_div(acc, 1_000) as u64;
        host.sample = Some(GpsTimeSample { utc_ms: utc, tick: last_tick });
        gate.pass(&mut t.app, &mut host, &live, &data);
    }
    assert_eq!(t.app.clock_owner(), ClockOwner::GpsOwned);
    assert_ne!(*gate.discipline(), GpsDiscipline::new(), "trim converged before the manual matrix");

    // Protected old manual (same atomic entry as old CLOCK) and a stale event: bitwise unchanged.
    let clock_before = t.app.clock;
    let disc_before = *gate.discipline();
    assert_eq!(t.app.manual_clock_at(utc + 77_000, last_tick + 2_000), ManualOutcome::GpsProtected);
    gate.reconcile(&mut t.app);
    assert_eq!(t.app.clock, clock_before, "protected manual leaves UtcClock bitwise unchanged");
    assert_eq!(*gate.discipline(), disc_before, "protected manual leaves companion bitwise unchanged");
    assert_eq!(t.app.manual_clock_at(utc + 88_000, last_tick - 2), ManualOutcome::Stale);
    gate.reconcile(&mut t.app);
    assert_eq!(t.app.clock, clock_before, "stale manual leaves UtcClock bitwise unchanged");
    assert_eq!(*gate.discipline(), disc_before, "stale manual leaves companion bitwise unchanged");

    // Accepted local 0 6 6 through the deferred gate resets the trim companion and invalidates trim output.
    let local = crate::gpsdata::parse_clock(b"202610081430").unwrap();
    let tz_zero = crate::settings::TIME_ZONES.iter().position(|&q| q == 0).unwrap() as u8;
    t.app.set.tz = tz_zero;
    let want = u64::from(crate::gpsdata::local_to_utc(local, tz_zero)) * 1000;
    t.t = (last_tick / 2) as u32 + 6_000; // confirmation >5 s after the last GPS sample
    text::set_clock_confirm_deferred(&mut t.app, true);
    clock_editor_with_digits(&mut t, b"202610081430");
    t.tap(Key::Menu);
    assert!(text::clock_confirm_pending(&t.app));
    let confirm_tick = t.app.now_tick();
    assert!(gate.take_clock_confirm(&mut t.app, &mut host));
    assert_eq!(t.app.clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(*gate.discipline(), GpsDiscipline::new(), "accepted local manual resets trim");
    assert_eq!(t.app.utc_at(confirm_tick), Some(want));
    assert_eq!(t.app.utc_at(confirm_tick + 2_000), Some(want + 1_000), "manual output is 1:1");
}
