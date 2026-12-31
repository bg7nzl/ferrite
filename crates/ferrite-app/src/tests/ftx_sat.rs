//! The satellite link's pure layer: `SatProfile`, the unified USB lower-sideband dial math, the ported
//! SGP4 Doppler plan, F-06/F-07 checks and the `SubRing` attribution ring.

use crate::ftx_sat::*;
use crate::sat::SIM_T0;
use ferrite_core::freq::Freq10;
use ferrite_core::ftx_ft4::{self, FT4_STEP_MHZ};
use ferrite_core::sat::look::{Observer, Tracker, C_KM_S};
use ferrite_core::sat::{Kind, Sat, Transponder};
use ferrite_core::txplan::{Refusal, Region};

/// The sample's observer (Ottawa), as the App's satellite state keeps it.
const HERE: (i32, i32, i32) = (45_300_000, -75_600_000, 70);

fn tp(up: Freq10, down: Freq10) -> Transponder {
    Transponder { up, down, tone: 0, arm: 0, kind: Kind::Voice }
}

/// RS-44's recorded pair: 145.965 / 435.640 MHz.
fn standard_tp() -> Transponder {
    tp(14_596_500, 43_564_000)
}

fn rs44_sat() -> Sat {
    *crate::sat::sample().iter().find(|s| s.id == 44_909).expect("RS-44 in the sample")
}

/// The firmware's `offset_mhz` polynomial, for reconstructing what a plan really emits.
fn offset_mhz(d: &FtxDoppler, dt_us: i64) -> i64 {
    const US_PER_S: i128 = 1_000_000;
    let dt = i128::from(dt_us);
    let dt2 = dt * dt;
    let mhz = i128::from(d.start_chz) * 10
        + i128::from(d.rate_chz_s) * 10 * dt / US_PER_S
        + i128::from(d.accel_chz_s2) * 10 * dt2 / (2 * US_PER_S * US_PER_S);
    mhz as i64
}

fn plan_tone_mhz(plan: &UplinkPlan, dt_us: i64, tone: u8) -> i64 {
    i64::from(plan.tx) * 10_000 + i64::from(tone) * FT4_STEP_MHZ as i64 + offset_mhz(&plan.doppler, dt_us)
}

#[test]
fn profile_describes_rs44_without_a_nominal_pair() {
    assert_eq!(RS44_PROFILE.name, "RS-44");
    assert_eq!(RS44_PROFILE.norad, 44_909);
    assert_eq!(RS44_PROFILE.inverting as u8, 1);
    assert_eq!(RS44_PROFILE.sum_10, 58_160_500);
    assert_eq!(RS44_PROFILE.lo_off_10, -3_000);
    assert_eq!(RS44_PROFILE.sub_count, 58);
    assert_eq!(RS44_PROFILE.step_10, 100);
    assert_eq!(RS44_PROFILE.up_band, (14_400_000, 14_800_000));
    assert_eq!(RS44_PROFILE.down_band, (43_000_000, 44_000_000));
    assert_eq!(RS44_PROFILE.down_default_10, 43_561_200, "435.612 MHz");
    assert_eq!(
        dial_down(&RS44_PROFILE, standard_tp(), 0),
        Some(43_561_000),
        "the pair alone gives the sub-dial base: 435.610 MHz"
    );
}

#[test]
fn default_sub_lands_on_the_default_downlink() {
    let tp = standard_tp();
    assert_eq!(default_sub(&RS44_PROFILE, tp), Some(2));
    assert_eq!(dial_down(&RS44_PROFILE, tp, 2), Some(43_561_200));
}

#[test]
fn default_sub_picks_the_nearest_reachable_dial() {
    // Same sum (58_160_500) but the pair shifted +3 kHz: the base dial is 435.640 MHz, so the nearest
    // reachable dial to 435.612 MHz is sub 0, clamped inside 0..58.
    let shifted = tp(14_593_500, 43_567_000);
    assert!(valid_pair(&RS44_PROFILE, shifted));
    assert_eq!(default_sub(&RS44_PROFILE, shifted), Some(0));
    assert_eq!(dial_down(&RS44_PROFILE, shifted, 0), Some(43_564_000));

    // Off the 1 kHz grid but inside the range: 435.612 is 1.44 kHz above the base, so sub 14 lands at
    // 435.6116 MHz (40 Hz away) rather than sub 15 at 435.6126 MHz (60 Hz away).
    let off_grid = tp(14_597_740, 43_562_760);
    assert!(valid_pair(&RS44_PROFILE, off_grid));
    assert_eq!(default_sub(&RS44_PROFILE, off_grid), Some(14));
    assert_eq!(dial_down(&RS44_PROFILE, off_grid, 14), Some(43_561_160));
}

#[test]
fn default_sub_rejects_invalid_pairs_and_empty_sub_counts() {
    let reversed = tp(43_564_000, 14_596_500);
    assert_eq!(default_sub(&RS44_PROFILE, reversed), None);
    let wrong_sum = tp(14_596_500, 43_565_000);
    assert_eq!(default_sub(&RS44_PROFILE, wrong_sum), None);
    let out_of_band = tp(14_800_100, 43_360_400);
    assert_eq!(default_sub(&RS44_PROFILE, out_of_band), None);

    let no_subs = SatProfile { sub_count: 0, ..RS44_PROFILE };
    assert_eq!(default_sub(&no_subs, standard_tp()), None);
}

#[test]
fn submode_table_round_trips_rs44() {
    use ferrite_core::ftx_qso::{submode_name, submode_of_norad, Submode, SUBMODES};
    assert_eq!(SUBMODES.len(), 1);
    assert_eq!(SUBMODES[0], Submode { value: 1, name: "RS-44", norad: 44_909 });
    assert_eq!(submode_of_norad(44_909), 1);
    assert_eq!(submode_of_norad(1), 0);
    assert_eq!(submode_name(1), Some("RS-44"));
    assert_eq!(submode_name(0), None);
    assert_eq!(submode_name(2), None);
}

#[test]
fn dial_down_maps_the_58_sub_dials_and_rejects_out_of_range() {
    let tp = standard_tp();
    assert_eq!(dial_down(&RS44_PROFILE, tp, 0), Some(43_561_000), "435.610 MHz");
    assert_eq!(dial_down(&RS44_PROFILE, tp, 30), Some(43_564_000), "435.640 MHz");
    assert_eq!(dial_down(&RS44_PROFILE, tp, 57), Some(43_566_700), "435.667 MHz");
    assert_eq!(dial_down(&RS44_PROFILE, tp, 58), None);
    assert_eq!(dial_down(&RS44_PROFILE, tp, 255), None);
}

#[test]
fn f06_direction_is_enforced_and_rejects_a_reversed_pair() {
    let good = standard_tp();
    assert!(valid_pair(&RS44_PROFILE, good));

    // Reversed 70 cm uplink / 2 m downlink: same sum, fails the direction bands.
    let reversed = tp(43_564_000, 14_596_500);
    assert_eq!(reversed.up + reversed.down, RS44_PROFILE.sum_10, "the old sum check would accept it");
    assert!(!valid_pair(&RS44_PROFILE, reversed));
    assert_eq!(dial_down(&RS44_PROFILE, reversed, 30), None);

    // Same bands but the wrong sum cannot be an RS-44 transponder pair.
    let wrong_sum = tp(14_596_500, 43_565_000);
    assert!(!valid_pair(&RS44_PROFILE, wrong_sum));

    // One side outside its band fails even with the sum intact.
    let out_of_band = tp(14_800_100, 43_360_400);
    assert_eq!(out_of_band.up + out_of_band.down, RS44_PROFILE.sum_10);
    assert!(!valid_pair(&RS44_PROFILE, out_of_band));

    // Both the plan helper and the SGP4 entry refuse the reversed pair with the F-06 error.
    let zero = DopplerPlan::default();
    assert_eq!(
        uplink_from_plan(&RS44_PROFILE, reversed, 43_564_000, 1500, zero, Region::Us, false),
        Err(UplinkError::Pair)
    );
    let sat = rs44_sat();
    let d = SatDoppler::from_sat(&sat, HERE).expect("SGP4");
    let frame = u64::from(SIM_T0) * 1000 + 3_500;
    assert_eq!(
        d.uplink_plan(&RS44_PROFILE, reversed, frame, 43_564_000, 1500, Region::Us, false),
        Err(UplinkError::Pair)
    );
}

#[test]
fn mirror_tone_is_the_complement() {
    assert_eq!([mirror_tone(0), mirror_tone(1), mirror_tone(2), mirror_tone(3)], [3, 2, 1, 0]);
}

/// SM-4 / INV-1: the three zero-Doppler numerical single points, exact in the nominal math (to 1 mHz),
/// and the emitted plan within the cHz quantization.
#[test]
fn zero_doppler_three_single_points_land_at_1500_hz() {
    let tp = standard_tp();
    let zero = DopplerPlan::default();
    let sum_mhz = i64::from(RS44_PROFILE.sum_10) * 10_000;
    let step = FT4_STEP_MHZ as i64;
    let cases = [
        // sub, dial_down (Freq10), up_dial (Freq10), f_tx_nom (mHz), tone 3 (mHz), down tone 0 (mHz)
        (0u8, 43_561_000u32, 14_599_500u32, 145_993_437_501i64, 145_993_500_000i64, 435_611_500_000i64),
        (30, 43_564_000, 14_596_500, 145_963_437_501, 145_963_500_000, 435_641_500_000),
        (57, 43_566_700, 14_593_800, 145_936_437_501, 145_936_500_000, 435_668_500_000),
    ];
    for (sub, dial10, up_dial10, f_tx_nom, tone3_mhz, down_mhz) in cases {
        let dial = dial_down(&RS44_PROFILE, tp, sub).expect("sub in range");
        assert_eq!(dial, dial10, "sub {sub}: dial_down");
        let up = uplink_from_plan(&RS44_PROFILE, tp, dial, 1500, zero, Region::Us, false).expect("zero Doppler plan");
        assert_eq!(up.up_dial, up_dial10, "sub {sub}: up_dial");
        assert_eq!(up.f_tx_nom_mhz, f_tx_nom, "sub {sub}: mirrored tone 0 nominal");
        assert_eq!(up.f_tx_nom_mhz + 3 * step, tone3_mhz, "sub {sub}: mirrored tone 3 nominal");
        let down = sum_mhz - tone3_mhz;
        assert_eq!(down, down_mhz, "sub {sub}: transponder downlink");
        let dial_mhz = i64::from(dial) * 10_000;
        assert_eq!(down - dial_mhz, 1_500_000, "sub {sub}: exactly 1500.000 Hz above dial_down");

        // The real split emits within the cHz quantization of that exact point (carrier rounding <= 5 mHz).
        let emitted_tone3 = plan_tone_mhz(&up, 0, 3);
        let emitted_audio_mhz = sum_mhz - emitted_tone3 - dial_mhz;
        assert!(
            (emitted_audio_mhz - 1_500_000).abs() <= 5,
            "sub {sub}: emitted audio {emitted_audio_mhz} mHz is within 5 mHz of 1_500_000"
        );
        std::println!(
            "sub {sub}: dial_down={:.3} MHz up_dial={:.3} MHz f_tx_nom={} mHz tone3={} mHz down={} mHz audio_exact=1500.000000 Hz audio_emitted={:.6} Hz",
            dial as f64 / 100_000.0,
            up.up_dial as f64 / 100_000.0,
            up.f_tx_nom_mhz,
            tone3_mhz,
            down_mhz,
            emitted_audio_mhz as f64 / 1000.0
        );
    }
}

#[test]
fn downlink_lo_has_no_1500_hz_offset_and_rounds_to_10_hz() {
    let dial = 43_564_000; // 435.640 MHz
    let z = downlink_from_plan(dial, DopplerPlan::default()).unwrap();
    assert_eq!(z.sat_rx, dial, "zero Doppler is the dial itself, with no audio-centre shift");
    assert_eq!(z.freq_slope_c_hz_s, 0);

    let plan = DopplerPlan { f0: 12_345, rate: -5_600, accel: 900 };
    let d = downlink_from_plan(dial, plan).unwrap();
    assert_eq!(d.sat_rx, 43_564_012, "435.64012345 MHz rounds to 435.64012 MHz");
    assert_eq!(d.freq_slope_c_hz_s, -5_600);

    let neg = downlink_from_plan(dial, DopplerPlan { f0: -12_345, ..DopplerPlan::default() }).unwrap();
    assert_eq!(neg.sat_rx, 43_563_988, "435.63987655 MHz rounds to 435.63988 MHz");
}

/// RS44 XIT moves only the uplink. −3.0 kHz on the 435.612 dial with a 1500 Hz tone transmits at 145.9885 MHz,
/// 3 kHz below the untrimmed 145.9915 MHz, so an untrimmed sum hears it 3 kHz higher on the downlink.
#[test]
fn rs44_xit_lowers_the_uplink_and_leaves_the_downlink_dial() {
    let tp = standard_tp();
    let zero = DopplerPlan::default();
    let dial = dial_down(&RS44_PROFILE, tp, 2).expect("435.612 MHz");
    assert_eq!(dial, 43_561_200);
    let plain = uplink_from_plan(&RS44_PROFILE, tp, dial, 1500, zero, Region::Us, false).expect("no trim");
    let trimmed = uplink_from_plan_xit(&RS44_PROFILE, tp, dial, 1500, zero, Region::Us, false, -30).expect("−3.0 kHz");
    assert_eq!(plain.up_dial, 14_599_300, "145.993 MHz, the nominal LSB dial");
    assert_eq!(trimmed.up_dial, 14_599_000, "145.990 MHz");
    assert_eq!(i64::from(plain.up_dial) - i64::from(trimmed.up_dial), 300, "3 kHz is 300 Freq10");
    let step = FT4_STEP_MHZ as i64;
    let tone3 = trimmed.f_tx_nom_mhz + 3 * step;
    assert_eq!(tone3, 145_988_500_000, "the reported tone is 145.988500 MHz");
    let sum_mhz = i64::from(RS44_PROFILE.sum_10) * 10_000;
    assert_eq!(sum_mhz - tone3, 435_616_500_000, "the same tone lands 3 kHz higher on a nominal sum");
    let lo = downlink_from_plan(dial, zero).unwrap();
    assert_eq!(lo.sat_rx, dial, "the receive dial does not take the trim");
    let hi = uplink_from_plan_xit(&RS44_PROFILE, tp, dial, 1500, zero, Region::Us, false, 100).expect("+10.0 kHz");
    let lo_xit = uplink_from_plan_xit(&RS44_PROFILE, tp, dial, 1500, zero, Region::Us, false, -100).expect("−10.0 kHz");
    assert_eq!(i64::from(hi.up_dial) - i64::from(plain.up_dial), 1_000);
    assert_eq!(i64::from(plain.up_dial) - i64::from(lo_xit.up_dial), 1_000);
}

/// Pinned reference: fixed inputs and fixed expected outputs for the SGP4 planner (the values the old
/// `Rs44Doppler` produced at the same slots before that module was removed).
#[test]
fn sgp4_plan_matches_the_fixed_reference() {
    let sat = rs44_sat();
    let d = SatDoppler::from_sat(&sat, HERE).expect("SGP4");
    let nominal = 43_561_000;
    let expected = [
        (-371_217, -90, -2),
        (-371_921, -90, 0),
        (-372_564, -87, -1),
        (-373_232, -84, 0),
        (-373_837, -82, 0),
        (-374_467, -79, 0),
        (-375_034, -78, 1),
        (-375_627, -74, 0),
        (-376_157, -73, 1),
        (-376_712, -70, 0),
        (-377_206, -67, -1),
        (-377_724, -65, 0),
        (-378_182, -62, 0),
        (-378_663, -60, 0),
        (-379_084, -57, -1),
        (-379_529, -55, 0),
    ];
    for (k, &(f0, rate, accel)) in expected.iter().enumerate() {
        let t = u64::from(SIM_T0) * 1000 + k as u64 * 7_500 + 500;
        let a = d.plan(t, nominal).expect("plan");
        assert_eq!((a.f0, a.rate, a.accel), (f0, rate, accel), "k={k} t={t}");
    }
}

#[test]
fn doppler_closed_loop_approaching_and_receding() {
    let sat = rs44_sat();
    let d = SatDoppler::from_sat(&sat, HERE).expect("SGP4");
    let tracker = Tracker::new(&sat.el, Observer::new(HERE.0, HERE.1, HERE.2)).expect("tracker");
    let tp = standard_tp();
    let dial = dial_down(&RS44_PROFILE, tp, 30).expect("sub 30");
    let sum_mhz = i64::from(RS44_PROFILE.sum_10) * 10_000;
    let target_down_mhz = i64::from(dial) * 10_000 + 1_500 * 1_000;

    let mut receding = None;
    let mut approaching = None;
    let mut t = u64::from(SIM_T0) * 1000;
    for _ in 0..12_000 {
        let frame = ftx_ft4::slot_phase(t).frame_start_ms;
        if let Some(p) = d.plan(frame, dial) {
            if p.f0 < -10_000 && receding.is_none() {
                receding = Some(frame);
            }
            if p.f0 > 10_000 && approaching.is_none() {
                approaching = Some(frame);
            }
        }
        if receding.is_some() && approaching.is_some() {
            break;
        }
        t += ftx_ft4::FT4_SLOT_MS;
    }
    let receding = receding.expect("a receding frame in a day");
    let approaching = approaching.expect("an approaching frame in a day");

    for (name, frame) in [("receding", receding), ("approaching", approaching)] {
        let up = d
            .uplink_plan(&RS44_PROFILE, tp, frame, dial, 1500, Region::Us, false)
            .unwrap_or_else(|e| panic!("{name}: plan refused: {e:?}"));
        let plan_up = d.plan_mhz(frame, up.f_tx_nom_mhz).expect("uplink Doppler");
        if name == "receding" {
            assert!(plan_up.f0 < 0, "receding Doppler is negative: {}", plan_up.f0);
        } else {
            assert!(plan_up.f0 > 0, "approaching Doppler is positive: {}", plan_up.f0);
        }

        let l = tracker.look_ms(frame).expect("look");
        let rate = l.rate as f64;
        let c = C_KM_S as f64;
        let ideal_up_mhz = -(up.f_tx_nom_mhz as f64) * rate / c;
        let emitted_tone0 = plan_tone_mhz(&up, 0, 0);
        let target_tone0 = up.f_tx_nom_mhz as f64 - ideal_up_mhz;
        let carrier_err = (emitted_tone0 as f64 - target_tone0).abs();
        assert!(carrier_err <= 10.5, "{name}: uplink carrier error {carrier_err} mHz exceeds 1 cHz quantization");

        // Closed loop through the inverting transponder: original tone 0 is sent as mirrored tone 3, the
        // satellite receives it with the uplink Doppler and retransmits `sum - up`. The ground receiver's
        // downlink Doppler tracking removes the same range rate on the 70 cm side.
        let emitted_tone3 = plan_tone_mhz(&up, 0, 3);
        let up_at_sat = emitted_tone3 as f64 + ideal_up_mhz;
        let down_transmitted = sum_mhz as f64 - up_at_sat;
        let ideal_down_mhz = -down_transmitted * rate / c;
        let down_received = down_transmitted + ideal_down_mhz;
        let down_after_tracking = down_received - ideal_down_mhz;
        let loop_err = (down_after_tracking - target_down_mhz as f64).abs();
        assert!(loop_err <= 10.5, "{name}: closed-loop error {loop_err} mHz exceeds 1 cHz quantization");

        std::println!(
            "{name}: frame={frame} plan_up.f0={} cHz emitted_tone0={} mHz ideal_emit={:.2} mHz carrier_err={carrier_err:.3} mHz loop_audio_err={loop_err:.3} mHz",
            plan_up.f0,
            emitted_tone0,
            target_tone0
        );
    }
}

/// F-07: the highest mirrored tone (tone 3) at 146.000 MHz is refused in a region whose 2 m band stops
/// there, though tone 0 and the coarse `TxPlan.tx` are still below the edge; US allows it.
#[test]
fn f07_rejects_the_top_tone_edge_and_region_matters() {
    // tp.up + 30 kHz = 146.0001 MHz at sub 0 (dial_down = 435.6049 MHz).
    let tp = tp(14_597_010, 43_563_490);
    assert!(valid_pair(&RS44_PROFILE, tp));
    let dial = dial_down(&RS44_PROFILE, tp, 0).expect("sub 0");
    let zero = DopplerPlan::default();
    let uk = uplink_from_plan(&RS44_PROFILE, tp, dial, 99, zero, Region::Uk, false);
    assert_eq!(uk, Err(UplinkError::Band(Refusal::OutOfBand)), "tone 3 crosses 146.000 MHz");

    // The frame's actual edges: tone 0 below 146 MHz, tone 3 past 146.000 MHz.
    let us = uplink_from_plan(&RS44_PROFILE, tp, dial, 99, zero, Region::Us, false)
        .expect("US 2 m extends past 146 MHz");
    let tone0 = plan_tone_mhz(&us, 0, 0);
    let tone3 = plan_tone_mhz(&us, 0, 3);
    assert!(tone0 < 146_000_000_000, "tone 0 is inside: {tone0}");
    assert!(tone3 >= 146_000_000_000, "tone 3 crosses: {tone3}");
    assert!(us.tx < 14_600_000, "the coarse dial itself is still inside");
}

/// F-07: the lowest tone (tone 0) below the 144.000 MHz 2 m lower edge is refused.
#[test]
fn f07_rejects_the_bottom_tone_edge() {
    let tp = tp(14_400_000, 43_760_500);
    assert!(valid_pair(&RS44_PROFILE, tp));
    let dial = dial_down(&RS44_PROFILE, tp, 28).expect("sub 28");
    let zero = DopplerPlan::default();
    let got = uplink_from_plan(&RS44_PROFILE, tp, dial, 1_990, zero, Region::Us, false);
    assert_eq!(got, Err(UplinkError::Band(Refusal::OutOfBand)), "tone 0 is below 144.000 MHz");
}

/// F-07: the Doppler end extreme is checked across the 5.04 s frame, not just the frame start.
#[test]
fn f07_checks_the_doppler_frame_end() {
    let tp = tp(14_597_010, 43_563_490);
    let dial = dial_down(&RS44_PROFILE, tp, 0).expect("sub 0");
    // Frame-start tone 3 = 145.9991 MHz; -200 Hz/s physical rate raises the transmitter by 1.008 kHz by
    // the 5.04 s frame end, crossing 146.000 MHz.
    let plan = DopplerPlan { f0: 0, rate: -20_000, accel: 0 };
    let us = uplink_from_plan(&RS44_PROFILE, tp, dial, 1_000, plan, Region::Us, false)
        .expect("US allows the end extreme");
    let end_us = (ftx_ft4::FT4_TONES as i64) * (ftx_ft4::FT4_SYM_US as i64);
    let start = plan_tone_mhz(&us, 0, 3);
    let end = plan_tone_mhz(&us, end_us, 3);
    assert!(start < 146_000_000_000, "start inside: {start}");
    assert!(end > 146_000_000_000, "end crosses: {end}");
    assert_eq!(
        uplink_from_plan(&RS44_PROFILE, tp, dial, 1_000, plan, Region::Uk, false),
        Err(UplinkError::Band(Refusal::OutOfBand)),
        "the UK 146.000 MHz top edge sees the frame end"
    );
}

#[test]
fn sub_ring_keeps_three_drops_oldest_and_denies_fallback() {
    let mut r = SubRing::new();
    assert!(r.entries().is_empty());
    assert_eq!(r.get(7), None);
    assert_eq!(r.sub_for_slot(7), SUB_UNKNOWN);

    r.set(100, 0);
    r.set(101, 1);
    r.set(102, 2);
    assert_eq!(r.entries(), &[(100, 0), (101, 1), (102, 2)]);

    r.set(101, 9); // replace in place, no eviction
    assert_eq!(r.entries(), &[(100, 0), (101, 9), (102, 2)]);
    assert_eq!(r.sub_for_slot(101), 9);

    r.set(103, 3); // full: drops the oldest
    assert_eq!(r.entries(), &[(101, 9), (102, 2), (103, 3)]);
    assert_eq!(r.get(100), None);
    assert_eq!(r.sub_for_slot(100), SUB_UNKNOWN);

    r.set(104, SUB_UNKNOWN);
    assert_eq!(r.get(104), Some(SUB_UNKNOWN), "present but mixed/unknown");
    assert_eq!(r.sub_for_slot(104), SUB_UNKNOWN);

    r.clear();
    assert!(r.entries().is_empty());
    assert_eq!(r.get(104), None);
}

#[test]
fn sub_ring_attribute_tune_window_and_mixed_capture() {
    let mut r = SubRing::new();
    let slot = 20_000u64;
    let start = slot * ftx_ft4::FT4_SLOT_MS + u64::from(ftx_ft4::FT4_NOM_START_MS);

    r.attribute_tune(slot, 5, start - 1);
    assert_eq!(r.sub_for_slot(slot as u16), 5, "before the start registers the tune");
    r.attribute_tune(slot, 7, start - 500);
    assert_eq!(r.sub_for_slot(slot as u16), 7, "before the start replaces it");
    r.attribute_tune(slot, 7, start);
    assert_eq!(r.sub_for_slot(slot as u16), 7, "same sub inside the capture keeps it");
    r.attribute_tune(slot, 8, start + 1);
    assert_eq!(r.get(slot as u16), Some(SUB_UNKNOWN), "a mid-capture change is mixed");
    r.attribute_tune(slot, 8, start + 100);
    assert_eq!(r.sub_for_slot(slot as u16), SUB_UNKNOWN, "mixed stays mixed");
    r.attribute_tune(slot, 12, start + FT4_CAPTURE_WINDOW_MS);
    assert_eq!(r.sub_for_slot(slot as u16), SUB_UNKNOWN, "at the end never rewrites");

    // A late open inside the capture window attributes an unowned slot with its first capture tune.
    let late = slot + 1;
    let late_start = late * ftx_ft4::FT4_SLOT_MS + u64::from(ftx_ft4::FT4_NOM_START_MS);
    r.attribute_tune(late, 12, late_start + 1_500);
    assert_eq!(r.sub_for_slot(late as u16), 12);

    // After the capture window an unowned slot is not claimed.
    let after = slot + 2;
    let after_start = after * ftx_ft4::FT4_SLOT_MS + u64::from(ftx_ft4::FT4_NOM_START_MS);
    r.attribute_tune(after, 4, after_start + FT4_CAPTURE_WINDOW_MS);
    assert_eq!(r.get(after as u16), None, "past the window: no claim");
}

#[test]
fn sub_ring_keys_on_the_low_16_slot_bits() {
    let mut r = SubRing::new();
    let slot = 65_536u64 + 42;
    let start = slot * ftx_ft4::FT4_SLOT_MS + u64::from(ftx_ft4::FT4_NOM_START_MS);
    r.attribute_tune(slot, 17, start - 1);
    assert_eq!(r.get(42), Some(17));
    assert_eq!(r.sub_for_slot(42), 17);
}

/// Every satellite in the FTX satellite table has a row in the record's stable sub-form table: one without
/// it would log every QSO with sub-form 0, and an export would never carry its name.
#[test]
fn every_satellite_has_a_record_sub_form() {
    use crate::ftx::{FtxBand, SATS};
    use ferrite_core::ftx_qso::{submode_name, submode_of_norad};
    assert!(!SATS.is_empty(), "the table holds at least RS-44");
    for (i, item) in SATS.iter().enumerate() {
        let FtxBand::Sat(profile) = item else {
            panic!("the satellite table holds satellites only");
        };
        let value = submode_of_norad(profile.norad);
        assert_ne!(value, 0, "satellite {i} ({}) has no SUBMODES row", profile.name);
        assert_eq!(submode_name(value), Some(profile.name), "the table's name matches the profile");
    }
}
