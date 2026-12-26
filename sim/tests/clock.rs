//! FR-5/FR-10 simulator clock ownership: Unset, manual and simulated GPS time all go through the App's one
//! UtcClock, and the status source/SAT hint reflect real ownership (never hard-coded `by_gps`).

use ferrite_app::screens::nav::Dest;
use ferrite_core::utc::ClockOwner;
use ferrite_sim::simcore::SimCore;

fn clock_boot() -> (SimCore, u32) {
    let mut sim = SimCore::new(1, false);
    let mut t = 0u32;
    while t < 3_200 {
        t += 20;
        sim.step(t);
    }
    (sim, t)
}

fn clock_wait(sim: &mut SimCore, t: &mut u32, ms: u32) {
    let end = *t + ms;
    while *t < end {
        *t += 20;
        sim.step(*t);
    }
}

fn clock_status_text(sim: &mut SimCore, t: &mut u32) -> String {
    sim.app_mut().open(Dest::Status);
    clock_wait(sim, t, 100);
    sim.screen_text()
}

#[test]
fn clock_unset_has_no_source_and_says_not_set() {
    let (mut sim, mut t) = clock_boot();
    clock_wait(&mut sim, &mut t, 20);
    assert_eq!(sim.app().clock_owner(), ClockOwner::Unset);
    assert_eq!(sim.app().clock_source(), 0);
    assert!(!sim.app().clock_snapshot().valid);
    assert_eq!(sim.device().clock_min, None, "the status bar has no guessed/fake clock");
    let text = clock_status_text(&mut sim, &mut t);
    assert!(text.contains("Clock") && text.contains("Not set"), "Status says the clock is not set:\n{text}");
}

#[test]
fn clock_manual_is_source_two_and_says_set_by_hand() {
    let (mut sim, mut t) = clock_boot();
    sim.set_clock(1_800_000_000);
    clock_wait(&mut sim, &mut t, 20);
    assert_eq!(sim.app().clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(sim.app().clock_source(), 2, "host/simulated PC clock is manual, not GPS");
    assert!(!sim.app().clock_is_gps());
    let secs = 1_800_000_000u32;
    let (min, _) = ferrite_app::gpsdata::local_clock(secs, sim.app().settings().tz);
    assert_eq!(sim.device().clock_min, Some(min));
    let text = clock_status_text(&mut sim, &mut t);
    assert!(text.contains("Clock") && text.contains("Set by hand"), "Status shows manual true ownership:\n{text}");
    let utc = sim.app().utc_ms_now().expect("a UTC clock");
    assert!(utc >= u64::from(secs) * 1000 && utc < u64::from(secs + 10) * 1000, "{utc}");
}

#[test]
fn clock_simulated_gps_is_source_one_and_says_from_gps() {
    let (mut sim, mut t) = clock_boot();
    assert!(!sim.app().clock_snapshot().valid);
    let sample = 1_800_000_000_123u64;
    assert!(sim.gps_time_sample(sample), "legal GPS RMC time sample accepted");
    clock_wait(&mut sim, &mut t, 20);
    assert_eq!(sim.app().clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(sim.app().clock_source(), 1);
    assert!(sim.app().clock_is_gps());
    let utc = sim.app().utc_ms_now().expect("a UTC clock");
    assert!((sample..sample + 100).contains(&utc), "sub-second ms kept: {utc}");
    let secs = 1_800_000_000u32;
    let (min, _) = ferrite_app::gpsdata::local_clock(secs, sim.app().settings().tz);
    assert_eq!(sim.device().clock_min, Some(min));
    let text = clock_status_text(&mut sim, &mut t);
    assert!(text.contains("Clock") && text.contains("From GPS"), "Status shows GPS ownership:\n{text}");
}

#[test]
fn clock_manual_then_new_gps_retakes_in_sim() {
    let (mut sim, mut t) = clock_boot();
    sim.set_clock(1_800_000_000);
    clock_wait(&mut sim, &mut t, 20);
    assert_eq!(sim.app().clock_source(), 2);
    // A legal GPS sample arriving after the manual event takes ownership (ManualOverride ends).
    let sample = 1_800_010_500_000u64;
    assert!(sim.gps_time_sample(sample));
    clock_wait(&mut sim, &mut t, 20);
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::GpsOwned, 1));
    // A fresh RMC protects a following manual set (source and clock stay GPS-owned).
    let before = sim.app().utc_ms_now();
    sim.set_clock(1_800_020_000);
    clock_wait(&mut sim, &mut t, 20);
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::GpsOwned, 1));
    assert!(sim.app().utc_ms_now().unwrap() >= before.unwrap(), "protected manual did not change the clock");
}

// FR-2/FR-4 over the simulator's real Ports/Session stack: caps bit5, TIME_SYNC T2/T3 and TIME_SET.

fn ask_link(sim: &mut SimCore, t: &mut u32, ty: u8, seq: u8, payload: &[u8]) -> (u8, Vec<u8>) {
    use ferrite_core::link::{self as wire, MAX_WIRE};
    let mut w = [0u8; MAX_WIRE];
    let n = wire::build(ty, seq, payload, &mut w).unwrap();
    let mut bytes = vec![0u8];
    bytes.extend_from_slice(&w[..n]);
    sim.term_feed(&bytes);
    let mut out = Vec::new();
    for _ in 0..50 {
        *t += 20;
        sim.step(*t);
        out.extend(sim.term_take());
        if out.contains(&0) {
            break;
        }
    }
    let end = out.iter().position(|&b| b == 0).expect("an answer");
    let f = wire::parse(&mut out[..end]).expect("a good frame");
    assert_eq!((f.ty, f.seq), (ty | wire::ANSWER, seq));
    (f.payload[0], f.payload[1..].to_vec())
}

#[test]
fn sim_time_sync_reports_real_t2_t3_and_clock_state() {
    use ferrite_core::link::{msg, time::SyncAnswer, PROTOCOL};
    let (mut sim, mut t) = clock_boot();
    // HELLO advertises TIME_SYNC bit5.
    let (st, ans) = ask_link(&mut sim, &mut t, msg::HELLO, 1, &[PROTOCOL]);
    assert_eq!(st, 0);
    let v = 4 + ans[3] as usize; // build, then caps
    let caps = ans[v + 1];
    assert_ne!(caps & ferrite_core::link::caps::TIME_SYNC, 0, "caps {caps:#x}");
    // Unset clock: valid=false, zero UTC, real T2/T3 distinct.
    let t2 = sim.tick();
    let (st, ans) = ask_link(&mut sim, &mut t, msg::TIME_SYNC, 2, &[]);
    assert_eq!(st, 0);
    let a = SyncAnswer::decode(&ans).unwrap();
    assert_eq!(a.t2_tick, t2);
    assert_eq!(a.t3_tick, t2 + 40, "one 20 ms step later at the reply commit");
    assert!(!a.clock_valid && a.utc_t2_ms == 0 && a.utc_t3_ms == 0 && a.source == 0 && !a.protected);
    // Manual host clock: valid source 2 and UTC at both historical ticks from the same clock.
    sim.set_tick(100_000);
    sim.set_clock(1_800_000_000);
    let base = 1_800_000_000_000u64;
    sim.set_tick(100_400);
    let t2 = sim.tick();
    let (st, ans) = ask_link(&mut sim, &mut t, msg::TIME_SYNC, 3, &[]);
    assert_eq!(st, 0);
    let a = SyncAnswer::decode(&ans).unwrap();
    assert!(a.clock_valid && a.source == 2 && !a.protected);
    assert_eq!((a.t2_tick, a.t3_tick), (t2, t2 + 40));
    assert_eq!(a.utc_t2_ms, base + 200, "UTC at T2");
    assert_eq!(a.utc_t3_ms, base + 220, "UTC at T3");
    // Fresh GPS sample: source 1, protected with age at T2.
    sim.set_tick(200_000);
    let gps = base + 50_000_000;
    assert!(sim.gps_time_sample(gps));
    sim.set_tick(200_200);
    let (st, ans) = ask_link(&mut sim, &mut t, msg::TIME_SYNC, 4, &[]);
    assert_eq!(st, 0);
    let a = SyncAnswer::decode(&ans).unwrap();
    assert!(a.clock_valid && a.source == 1 && a.protected && a.gps_age_ms == Some(100));
    assert_eq!((a.utc_t2_ms, a.utc_t3_ms), (gps + 100, gps + 120));
}

#[test]
fn sim_time_set_protection_and_application() {
    use ferrite_core::link::{msg, time::{self, SetAnswer, SetRequest}};
    use ferrite_core::utc::ClockOwner;
    let (mut sim, mut t) = clock_boot();
    // Fresh GPS at the current tick protects a manual setting: GpsLocked keeps the 8-byte age payload.
    let gps_tick = 300_000u64;
    sim.set_tick(gps_tick);
    let base = 1_800_000_000_000u64;
    assert!(sim.gps_time_sample(base));
    sim.set_tick(gps_tick + 200); // 100 ms later
    let target = 1_800_000_100_000u64;
    let req = SetRequest::Absolute(target).encode();
    let (st, ans) = ask_link(&mut sim, &mut t, msg::TIME_SET, 1, &req);
    assert_eq!(st, ferrite_core::link::Status::GpsLocked as u8);
    assert_eq!(time::decode_locked_age(&ans), Some(Some(100)));
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::GpsOwned, 1));

    // Outside the 5 s window manual setting applies at T2 and reports the applied UTC/source/age.
    sim.set_tick(gps_tick + 12_000); // 6 s old
    let (st, ans) = ask_link(&mut sim, &mut t, msg::TIME_SET, 2, &req);
    assert_eq!(st, 0);
    let a = SetAnswer::decode(&ans).unwrap();
    assert_eq!((a.utc_ms, a.source), (target, 2));
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::ManualOverride, 2));
    assert_eq!(sim.app().utc_at(gps_tick + 12_000), Some(target));
    // A following measurement reports the manual source and the applied anchor.
    sim.set_tick(gps_tick + 12_200);
    let (st, ans) = ask_link(&mut sim, &mut t, msg::TIME_SYNC, 3, &[]);
    assert_eq!(st, 0);
    let a = time::SyncAnswer::decode(&ans).unwrap();
    assert!(a.clock_valid && a.source == 2 && !a.protected);
    assert_eq!(a.utc_t2_ms, target + 100);
}

#[test]
fn sim_same_tick_gps_wins_and_late_old_sample_cannot_rewrite_manual() {
    let (mut sim, _t) = clock_boot();
    let base = 1_800_000_000_000u64;
    // A legal GPS sample at this tick protects a host manual event at the same tick (GPS priority).
    sim.set_tick(123_000);
    assert!(sim.gps_time_sample(base));
    sim.set_clock(1_800_100_000);
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::GpsOwned, 1));
    assert_eq!(sim.app().utc_at(123_000), Some(base));
    // Outside the 5 s window the host manual event applies at its own event tick.
    let manual_tick = 400_000u64;
    let manual_ms = 1_800_100_000_000u64;
    sim.set_tick(manual_tick);
    sim.set_clock(manual_ms / 1000);
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::ManualOverride, 2));
    assert_eq!(sim.app().utc_at(manual_tick), Some(manual_ms));
    // A late RMC received at an older tick cannot patch the applied manual event.
    sim.set_tick(manual_tick - 2);
    assert!(!sim.gps_time_sample(base + 500_000));
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::ManualOverride, 2));
    assert_eq!(sim.app().utc_at(manual_tick), Some(manual_ms));
    // A newer RMC received after the manual event takes over normally.
    sim.set_tick(manual_tick + 2);
    assert!(sim.gps_time_sample(manual_ms + 5_000));
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::GpsOwned, 1));
}

#[test]
fn sim_set_tick_and_step_keep_app_tick_utc_and_clock_aligned() {
    let (mut sim, mut t) = clock_boot();
    assert_eq!(sim.app().now_tick(), sim.tick(), "normal path");
    sim.step(t + 500);
    t += 500;
    assert_eq!(sim.app().now_tick(), sim.tick());
    // Multiple set_tick + step cycles: the App follows the real u64 tick, not the external now.
    let base_secs = 1_800_000_000u32;
    sim.set_tick(100_000);
    sim.set_clock(u64::from(base_secs));
    sim.step(t + 200); // external +200 ms, tick starts at 100_000 + 400
    t += 200;
    assert_eq!(sim.app().now_tick(), sim.tick());
    assert_eq!(sim.app().utc_ms_now(), sim.app().utc_at(sim.tick()));
    assert_eq!(sim.app().now_tick() & 1, 0);
    let utc = sim.app().utc_ms_now().unwrap();
    let (min, utc_flag) = ferrite_app::gpsdata::local_clock((utc / 1000) as u32, sim.app().settings().tz);
    assert_eq!((sim.device().clock_min, sim.device().utc), (Some(min), utc_flag));
    // T2/T3 remain the simulator's real tick.
    let (st, _) = ask_link(&mut sim, &mut t, ferrite_core::link::msg::HELLO, 7, &[ferrite_core::link::PROTOCOL]);
    assert_eq!(st, 0);
    let t2 = sim.tick();
    let (st, ans) = ask_link(&mut sim, &mut t, ferrite_core::link::msg::TIME_SYNC, 9, &[]);
    assert_eq!(st, 0);
    let a = ferrite_core::link::time::SyncAnswer::decode(&ans).unwrap();
    assert_eq!((a.t2_tick, a.t3_tick), (t2, t2 + 40));
    // Another offset and step.
    sim.set_tick(200_000);
    sim.step(t + 100);
    t += 100;
    assert_eq!(sim.app().now_tick(), sim.tick());
    assert_eq!(sim.app().utc_ms_now(), sim.app().utc_at(sim.tick()));
    // Odd ticks keep their low bit through step.
    sim.set_tick(300_001);
    sim.step(t);
    assert_eq!(sim.tick(), 300_001);
    assert_eq!(sim.app().now_tick(), sim.tick());
    assert_eq!(sim.app().now_tick() & 1, 1);
    sim.step(t + 20);
    t += 20;
    assert_eq!(sim.tick(), 300_041);
    assert_eq!(sim.app().now_tick(), sim.tick());
    // 49.7-day u32 millisecond wrap: the absolute u64 tick and UTC stay continuous.
    let pre_ms = u64::from(u32::MAX) - 10;
    sim.set_tick(pre_ms * 2 + 1);
    sim.set_clock(u64::from(base_secs + 600));
    let utc0 = sim.app().utc_ms_now().unwrap();
    assert_eq!(sim.app().now_tick(), sim.tick());
    sim.step(t + 20); // +20 ms: crosses the u32 wrap
    assert_eq!(sim.app().now_tick(), sim.tick());
    assert_eq!(sim.app().now_tick() & 1, 1);
    assert_eq!(sim.app().utc_ms_now(), sim.app().utc_at(sim.tick()));
    assert_eq!(sim.app().utc_ms_now().unwrap(), utc0 + 20);
    let utc = sim.app().utc_ms_now().unwrap();
    let (min, utc_flag) = ferrite_app::gpsdata::local_clock((utc / 1000) as u32, sim.app().settings().tz);
    assert_eq!((sim.device().clock_min, sim.device().utc), (Some(min), utc_flag));
}

#[test]
fn sim_no_clock_satellite_prediction_uses_fixed_day_without_faking_source() {
    let (mut sim, mut t) = clock_boot();
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::Unset, 0));
    assert_eq!(sim.device().clock_min, None);
    sim.app_mut().open(Dest::Satellites);
    let mut ready = None;
    let mut last = String::new();
    for _ in 0..300 {
        t += 20;
        sim.step(t);
        while sim.app().sat_busy() {
            sim.app_mut().sat_work(&mut || true);
        }
        let rb = sim.readback();
        last = rb.lines().filter(|l| l.starts_with("sat ") || l.starts_with("screen ")).collect::<Vec<_>>().join(" | ");
        if rb.lines().any(|l| l.starts_with("sat ") && l.contains("state=\"ready\"")) {
            ready = Some(rb);
            break;
        }
    }
    let rb = ready.unwrap_or_else(|| panic!("satellite prediction ready from SIM_T0 with no real clock: {last}"));
    let sat = rb.lines().find(|l| l.starts_with("sat ")).unwrap();
    let passes: u32 = sat.split_whitespace().find_map(|p| p.strip_prefix("passes=")).and_then(|v| v.parse().ok()).unwrap_or(0);
    assert!(passes > 0, "fixed-day passes predicted: {sat}");
    // The clock is still genuinely unset: no fake GPS ownership, source or status-bar clock.
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::Unset, 0));
    assert!(!sim.app().clock_is_gps());
    assert_eq!(sim.device().clock_min, None);
    // Once the host sets a real (manual) clock the fallback is no longer used.
    sim.set_clock(1_800_000_000);
    let mut t2 = t;
    for _ in 0..5 {
        t2 += 20;
        sim.step(t2);
        while sim.app().sat_busy() {
            sim.app_mut().sat_work(&mut || true);
        }
    }
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::ManualOverride, 2));
    assert!(sim.device().clock_min.is_some());
}

#[test]
fn sim_rmc_gate_recaptures_old_2099_and_recover_clears_candidates_only() {
    const UTC: u64 = 1_800_000_000_000;
    const FUTURE: u64 = 4_070_908_800_000;
    let (mut sim, _t) = clock_boot();
    let t0 = 100_000u64;
    sim.set_tick(t0);
    assert!(sim.gps_time_sample(FUTURE), "Unset takes the first legal sample immediately");
    // One old 2026 sentence is a candidate only: the clock stays on 2099.
    sim.set_tick(t0 + 2_000);
    assert!(!sim.gps_time_sample(UTC));
    assert_eq!(sim.app().utc_at(t0 + 2_000), Some(FUTURE + 1_000));
    // wake/off/reset clears candidates only: clock and age unchanged; needs three fresh sentences.
    let before = sim.app().clock_snapshot();
    sim.gps_recover();
    assert_eq!(sim.app().clock_snapshot(), before);
    assert!(!sim.gps_time_sample(UTC)); // still at t0+2000 ticks; fresh candidate 1
    sim.set_tick(t0 + 4_000);
    assert!(!sim.gps_time_sample(UTC + 1_000)); // candidate 2
    assert_eq!(sim.app().utc_at(t0 + 4_000), Some(FUTURE + 2_000), "candidates never change anchor/age");
    sim.set_tick(t0 + 6_000);
    assert!(sim.gps_time_sample(UTC + 2_000)); // candidate 3: recapture
    assert_eq!(sim.app().utc_at(t0 + 6_000), Some(UTC + 2_000));
    assert_eq!(sim.app().clock_snapshot_at(t0 + 6_000).gps_age_ms, Some(0));
    assert_eq!((sim.app().clock_owner(), sim.app().clock_source()), (ClockOwner::GpsOwned, 1));
}

/// T7/FR-10: the simulator drives the same store view seam from the App's one UTC clock and real u64 tick
/// (Unset boot timeline, manual set, GPS retake run without any independent store offset).
#[test]
fn store_clock_view_follows_unset_manual_and_gps() {
    use ferrite_app::data::{Data, Event, Src};
    use ferrite_ui::text::Buf;
    let (mut sim, mut t) = clock_boot();
    let log = |sim: &SimCore, n: u32| {
        assert!(sim.store().log(&Event {
            part: 0,
            src: Src::Pocsag,
            ago_s: 0,
            freq: 0,
            slot: 0,
            unread: true,
            id: n,
            x: 0,
            y: 0,
            pos: None,
            name: Buf::new(),
            text: Buf::new(),
        }));
    };
    log(&sim, 1); // Unset: this boot's timeline
    sim.set_clock(1_800_000_000);
    log(&sim, 2); // manual UTC
    clock_wait(&mut sim, &mut t, 30_000);
    log(&sim, 3); // manual UTC + 30 s
    let gps_ms = 1_800_000_050_500;
    assert!(sim.gps_time_sample(gps_ms), "fresh GPS retakes manual");
    log(&sim, 4); // GPS UTC at 1_800_000_050
    clock_wait(&mut sim, &mut t, 10_000);
    let ages: Vec<u32> = (0..4).map(|i| sim.store().event(i).unwrap().ago_s).collect();
    assert_eq!(ages, [10, 30, 60, 40], "GPS/manual UTC ages and this boot's non-UTC age");
}

/// F1/INBOX-6.1: a manual UTC jump of exactly +24 h keeps the local minute (`clock_min`) unchanged, but
/// Log/Msgs detail ages must redraw at once (5 s -> 1 d) rather than wait for the next minute boundary.
#[test]
fn manual_day_jump_redraws_log_and_msgs_ages_with_same_clock_min() {
    use ferrite_app::chan::ChannelStore;
    use ferrite_app::data::{Data, Event, Src};
    use ferrite_app::screens::nav::Dest;
    use ferrite_ui::text::Buf;
    let ev = |ago_s: u32| Event {
        part: 0,
        src: Src::Pocsag,
        ago_s,
        freq: 0,
        slot: 0,
        unread: true,
        id: 1,
        x: 0,
        y: 0,
        pos: None,
        name: Buf::new(),
        text: Buf::from(b"hello"),
    };
    let base: u64 = 1_800_000_030; // away from a minute boundary

    let boot_clean = || {
        use ferrite_sim::simcore::Stored;
        let mut sim = SimCore::with_flash(1, false, Stored::Image(Vec::new()));
        let mut t = 0u32;
        while t < 3_200 {
            t += 20;
            sim.step(t);
        }
        (sim, t)
    };
    // Log detail.
    let (mut sim, mut t) = boot_clean();
    sim.set_clock(base);
    assert!(sim.store().log(&ev(5)));
    sim.app_mut().open(Dest::EventDetail);
    clock_wait(&mut sim, &mut t, 20);
    let before = sim.screen_text();
    let min = sim.device().clock_min;
    let v = sim.store().data().version();
    assert!(before.contains("5 s") && !before.contains("1 d"), "{before:?}");
    sim.set_clock(base + 86_400);
    assert_ne!(sim.store().data().version(), v, "the jump bumps the store list version");
    assert_eq!(sim.store().event(0).unwrap().ago_s, 5 + 86_400);
    clock_wait(&mut sim, &mut t, 20);
    let after = sim.screen_text();
    assert_eq!(sim.device().clock_min, min, "exact +24h leaves clock_min unchanged");
    assert!(after.contains("1 d") && !after.contains("5 s"), "the Log detail redrew: {after:?}");

    // Msgs detail.
    let (mut sim, mut t) = boot_clean();
    sim.set_clock(base);
    assert!(sim.store().message_in(true, b"VE3KPW-9", b"hi", 5));
    sim.app_mut().open(Dest::AprsMessage);
    clock_wait(&mut sim, &mut t, 20);
    let before = sim.screen_text();
    let min = sim.device().clock_min;
    let v = sim.store().data().version();
    assert!(before.contains("5 s") && !before.contains("1 d"), "{before:?}");
    sim.set_clock(base + 86_400);
    assert_ne!(sim.store().data().version(), v, "the jump bumps the store list version");
    assert_eq!(sim.store().message(0).unwrap().ago_s, 5 + 86_400);
    clock_wait(&mut sim, &mut t, 20);
    let after = sim.screen_text();
    assert_eq!(sim.device().clock_min, min, "exact +24h leaves clock_min unchanged");
    assert!(after.contains("1 d") && !after.contains("5 s"), "the Msgs detail redrew: {after:?}");
}

/// F2: confirming the local `0 6 6` clock editor through SimCore key input updates the store's derived view
/// immediately, so direct store reads before the next step match the App (as the firmware's UI task does).
#[test]
fn key_clock_confirm_updates_store_before_step() {
    use ferrite_app::data::{Data, Event, Src};
    use ferrite_app::screens::nav::Dest;
    use ferrite_app::screens::text::TextFor;
    use ferrite_core::keys::Key;
    use ferrite_ui::text::Buf;
    let (mut sim, mut t) = clock_boot();
    let base: u64 = 1_790_000_030;
    sim.set_clock(base);
    assert!(sim.store().log(&Event {
        part: 0,
        src: Src::Pocsag,
        ago_s: 5,
        freq: 0,
        slot: 0,
        unread: true,
        id: 1,
        x: 0,
        y: 0,
        pos: None,
        name: Buf::new(),
        text: Buf::from(b"hello"),
    }));
    clock_wait(&mut sim, &mut t, 20);
    let before = sim.store().event(0).unwrap().ago_s;
    assert_eq!(before, 5);

    sim.app_mut().open(Dest::Text(TextFor::Clock));
    for b in b"202612231200" {
        let k = Key::Digit(b - b'0');
        sim.key(k, true);
        sim.key(k, false);
    }
    sim.key(Key::Menu, true);
    sim.key(Key::Menu, false);
    let utc_after = sim.app().utc_ms_now().expect("clock set");
    assert_eq!(utc_after, 1_798_027_200_000, "menu confirmed the typed 2026-12-23 12:00 UTC");
    let expected_age = (utc_after / 1000 - (base - 5)) as u32;
    let store_age = sim.store().event(0).unwrap().ago_s;
    assert_eq!(store_age, expected_age, "store age matches the App before any step");
    // The next step keeps the same view.
    clock_wait(&mut sim, &mut t, 20);
    assert_eq!(sim.store().event(0).unwrap().ago_s, expected_age);
}

// ---- FR-11/T10: simulator's shared companion, real trim output, tx safety and recovery ----

fn disc_round_div(n: i128, d: i128) -> i128 {
    let half = d / 2;
    if n >= 0 { (n + half) / d } else { -((-n + half) / d) }
}

#[test]
fn sim_gps_discipline_trim_drives_real_utc_slope_phase_and_holdover() {
    let (mut sim, _t) = clock_boot();
    let t0 = 100_000u64;
    let base = 1_800_000_000_000u64;
    sim.set_tick(t0);
    let (mut utc, mut acc) = (base, 0i128);
    let mut tick = t0;
    for _ in 1..=300u64 {
        utc += 1_000;
        acc += 2_000_000 + 2 * 20; // +20 ppm local tick rate
        tick = t0 + disc_round_div(acc, 1_000) as u64;
        sim.set_tick(tick);
        assert!(sim.gps_time_sample(utc), "sim GPS sample accepted");
    }
    let at = |sim: &SimCore, t: u64| sim.app().utc_at(t).expect("UTC clock");
    let delta = at(&sim, tick + 200_000) - at(&sim, tick);
    assert!(
        (99_990..99_999).contains(&delta),
        "sim holdover uses the trimmed slope (+20 ppm slower than 1:1): {delta}"
    );
    let delta2 = at(&sim, tick + 400_000) - at(&sim, tick);
    assert!((199_980..199_998).contains(&delta2), "sim holdover keeps the slope: {delta2}");

    // Manual reset outside protection, then a +500 ms sample slews output without jumping at rx.
    let manual_secs = 1_800_000_100u64;
    let manual_ms = manual_secs * 1000;
    let mt = tick + 20_000; // 10 s after the last accepted RMC: outside 5 s protection
    sim.set_tick(mt);
    sim.set_clock(manual_secs);
    assert_eq!(sim.app().clock_owner(), ClockOwner::ManualOverride);
    let s1 = mt + 2_000;
    sim.set_tick(s1);
    assert!(sim.gps_time_sample(manual_ms + 1_000));
    let rx2 = mt + 4_000;
    let before = sim.app().utc_at(rx2).unwrap();
    sim.set_tick(rx2);
    assert!(sim.gps_time_sample(manual_ms + 2_500)); // +500 ms error within gate tolerance
    assert_eq!(sim.app().utc_at(rx2), Some(before), "phase sample must not jump at rx");
    let slew = sim.app().utc_at(rx2 + 2_000).unwrap() - before;
    assert!((1_001..=1_002).contains(&slew), "sim phase slew changes output rate: {slew}");
}

#[test]
fn sim_gps_discipline_tx_safety_and_recovery_at_original_rx() {
    let (mut sim, mut t) = clock_boot();
    let t0 = 200_000u64;
    let base = 1_800_000_000_000u64;
    sim.set_tick(t0);

    // Unset first sample while keyed: hard rebase deferred, clock stays Unset across a step.
    sim.radio_mut().live.tx.keyed = true;
    let s = base + 1_234;
    assert!(!sim.gps_time_sample(s), "Unset hard rebase deferred while keyed");
    assert_eq!(sim.app().clock_owner(), ClockOwner::Unset);
    assert_eq!(sim.app().utc_at(t0), None);
    t += 20;
    sim.step(t);
    assert_eq!(sim.app().clock_owner(), ClockOwner::Unset, "still deferred while keyed");
    // Safety returns: applied once at the original sample tick.
    sim.radio_mut().live.tx.keyed = false;
    t += 20;
    sim.step(t);
    assert_eq!(sim.app().clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(sim.app().utc_at(t0), Some(s), "original rx tick kept across the deferral");
    assert_eq!(sim.app().clock_snapshot_at(t0).gps_age_ms, Some(0));
    assert!(sim.app().utc_at(sim.tick() + 2_000).is_some(), "clock continues after one-shot rebase");

    // Manual takeover deferred while keyed; Manual 1:1 stays until safety, then retakes at original rx.
    let (mut sim, mut t) = clock_boot();
    let mt = 100_000u64;
    sim.set_tick(mt);
    sim.set_clock(1_800_000_000);
    let manual_ms = 1_800_000_000_000u64;
    sim.radio_mut().live.tx.keyed = true;
    let rx = mt + 200;
    let sample = manual_ms + 5_000;
    sim.set_tick(rx);
    assert!(!sim.gps_time_sample(sample), "Manual retake deferred while keyed");
    assert_eq!(sim.app().clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(sim.app().utc_at(rx), Some(manual_ms + 100), "manual stays 1:1");
    sim.radio_mut().live.tx.keyed = false;
    t += 20;
    sim.step(t);
    assert_eq!(sim.app().clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(sim.app().utc_at(rx), Some(sample), "Manual retake at original rx");

    // Normal GpsOwned sample while keyed updates age/P but not the output trajectory.
    let (mut sim, _t) = clock_boot();
    let t0 = 50_000u64;
    sim.set_tick(t0);
    let (mut utc, mut acc) = (base, 0i128);
    let mut tick;
    for _ in 1..=120u64 {
        utc += 1_000;
        acc += 2_000_000 + 2 * 20;
        tick = t0 + disc_round_div(acc, 1_000) as u64;
        sim.set_tick(tick);
        assert!(sim.gps_time_sample(utc));
    }
    utc += 1_000;
    acc += 2_000_000 + 2 * 20;
    tick = t0 + disc_round_div(acc, 1_000) as u64;
    let old_at = sim.app().utc_at(tick).unwrap();
    let old_future = sim.app().utc_at(tick + 200_000).unwrap();
    sim.set_tick(tick);
    sim.radio_mut().live.tx.keyed = true;
    assert!(sim.gps_time_sample(utc), "normal sample accepted while keyed");
    assert_eq!(sim.app().utc_at(tick), Some(old_at));
    assert_eq!(sim.app().utc_at(tick + 200_000), Some(old_future), "slope unchanged while keyed");
    assert_eq!(sim.app().clock_snapshot_at(tick).gps_age_ms, Some(0), "age still refreshed");

    // Abnormal recapture deferred while keyed, applied at the third sample's original rx with trim reset.
    let (mut sim, mut t) = clock_boot();
    let t0 = 300_000u64;
    sim.set_tick(t0);
    for k in 0..5u64 {
        sim.set_tick(t0 + k * 2_000);
        assert!(sim.gps_time_sample(base + k * 1_000));
    }
    let third_tick = t0 + 7 * 2_000;
    let snap_before = sim.app().clock_snapshot_at(third_tick);
    sim.radio_mut().live.tx.keyed = true;
    let mut third_utc = 0u64;
    for k in 0..3u64 {
        let tick = t0 + (5 + k) * 2_000;
        third_utc = base + (5 + k) * 1_000 + 100_000;
        sim.set_tick(tick);
        assert!(!sim.gps_time_sample(third_utc), "recapture deferred k={k}");
    }
    assert_eq!(sim.app().clock_snapshot_at(third_tick), snap_before, "clock unchanged while deferred");
    sim.radio_mut().live.tx.keyed = false;
    t += 20;
    sim.step(t);
    assert_eq!(sim.app().clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(sim.app().utc_at(third_tick), Some(third_utc), "recapture at original rx");
    assert_eq!(sim.app().clock_snapshot_at(third_tick).gps_age_ms, Some(0));
    assert_eq!(sim.app().utc_at(third_tick + 2_000), Some(third_utc + 1_000), "recapture resets trim to 1:1");
}

/// The simulator shares the precise tx_timing_active rule: a real FTX State CQ armed in `pending_tx`
/// (queued for a later slot, nothing on air) defers the GPS hard rebase, and clearing it applies the
/// original sample once safety returns.
#[test]
fn sim_gps_discipline_ftx_armed_pending_defers_and_recovers() {
    use ferrite_app::data::Data;
    use ferrite_app::gpsui::tx_timing_active;
    use ferrite_app::screens::nav::Dest;
    use ferrite_app::settings::Text;
    use ferrite_core::keys::{Key, PTT_A};

    let mut sim = SimCore::new(1, false);
    let mut t = 0u32;
    while t < 3000 {
        t += 20;
        sim.step(t);
    }
    sim.set_clock(1_800_000_000);
    sim.app_mut().settings_mut().set_callsign(b"BG7NZL");
    sim.app_mut().settings_mut().ftx_grid = Text(*b"OL63\0\0");
    sim.app_mut().settings_mut().ftx_qso_mode = 1; // State
    sim.app_mut().settings_mut().ftx_proto = 0; // FT8
    sim.app_mut().settings_mut().ftx_band = ferrite_app::ftx::encode_band(ferrite_core::msg::FtxProto::Ft8, 11); // 10 m
    sim.app_mut().open(Dest::Ftx);
    t += 100;
    sim.step(t);
    // Wait for 6 s into a 15 s slot: State CQ scheduled for the next same-parity slot stays pending_tx.
    loop {
        let utc = sim.app().utc_ms_now().expect("a clock");
        let in_slot = (utc % 15_000) as u32;
        if (6_000..=6_500).contains(&in_slot) {
            break;
        }
        t += 20;
        sim.step(t);
    }
    sim.log_cmds(true);
    sim.cmds.clear();
    sim.key(Key::Ptt(PTT_A), true);
    t += 20;
    sim.step(t);
    sim.key(Key::Ptt(PTT_A), false);
    t += 20;
    sim.step(t);
    let armed = Data::ftx(sim.store()).expect("FTX data").has_pending_or_target();
    let launched = sim.cmds.iter().any(|c| matches!(c, ferrite_core::msg::RadioCmd::FtxTx { audio_hz, .. } if *audio_hz != 0));
    assert!(armed && !launched, "State CQ armed in pending_tx for a later slot");
    assert!(tx_timing_active(sim.app(), &sim.radio().live, sim.store()), "armed pending_tx is a timing window");

    // A legal GPS sample after the manual event is deferred while the CQ remains armed.
    let rx = sim.tick() + 200;
    let sample = sim.app().utc_at(rx).unwrap() + 5_000;
    sim.set_tick(rx);
    assert!(!sim.gps_time_sample(sample), "hard rebase deferred while FTX is armed");
    assert_eq!(sim.app().clock_owner(), ClockOwner::ManualOverride);
    assert_eq!(sim.app().utc_at(rx), Some(sample - 5_000), "manual clock stays while deferred");

    let l = Data::ftx(sim.store()).expect("FTX data");
    let _ = l.cancel_all();
    assert!(!tx_timing_active(sim.app(), &sim.radio().live, sim.store()), "cancelled armed CQ");
    t += 20;
    sim.step(t);
    assert_eq!(sim.app().clock_owner(), ClockOwner::GpsOwned);
    assert_eq!(sim.app().utc_at(rx), Some(sample), "deferred sample applied at its original rx");
}
