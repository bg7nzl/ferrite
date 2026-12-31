//! Streaming FT4 receiver: 24 kHz audio in, CRC-checked 77-bit payloads out.
//!
//! Synthetic 4-FSK stations go through [`uftx::Ft4Receiver`] (DSP only) and then through
//! [`uftx::Ft4Decoder`] on the test thread, the same split the radio uses.

use std::cell::RefCell;
use std::sync::atomic::AtomicU8;
use std::sync::Mutex;

use uftx::ft4::{encode_tones, FT4_NN};
use uftx::wfdisp::{color_of, fold_rx, set_spectrum_hook, WF_COLS};
use uftx::{
    decode_message, encode_message, Ft4Decoder, Ft4Hit, Ft4Receiver, Ft4StreamCand, NoHash,
    STREAM_BYTES, WATERFALL_BYTES,
};

const FS: f64 = 24_000.0;
const CHUNK: usize = 192;
const SYMBOL: f64 = 0.048;
const SPACING: f64 = 20.833_333_333;
const CENTER_HZ: u16 = 1_500;

// Per-thread, not a process-wide `static Mutex`: the candidate callback is a plain `fn` pointer,
// so it cannot capture test state. A thread-local keeps `cargo test`'s parallel tests apart and
// works unchanged under nextest (one process per test).
thread_local! {
    static CANDS: RefCell<Vec<Ft4StreamCand>> = const { RefCell::new(Vec::new()) };
}

fn push_cand(cand: &Ft4StreamCand) -> bool {
    CANDS.with(|cands| cands.borrow_mut().push(*cand));
    true
}

fn clear_cands() {
    CANDS.with(|cands| cands.borrow_mut().clear());
}

fn take_cands() -> Vec<Ft4StreamCand> {
    CANDS.with(|cands| std::mem::take(&mut *cands.borrow_mut()))
}

fn feed_with_mode(
    pcm: &[i16],
    threshold: i16,
    slope_c_hz_s: i16,
    unknown_slope: bool,
) -> (Ft4Receiver, Vec<Ft4StreamCand>) {
    let mut rx = Ft4Receiver::new();
    rx.init_in_place();
    rx.set_center_hz(CENTER_HZ);
    rx.set_threshold(threshold);
    rx.set_initial_slope_c_hz_s(slope_c_hz_s);
    rx.set_unknown_slope(unknown_slope);
    clear_cands();
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_cand);
    }
    let cands = take_cands();
    (rx, cands)
}

fn feed_with_slope(pcm: &[i16], threshold: i16, slope_c_hz_s: i16) -> (Ft4Receiver, Vec<Ft4StreamCand>) {
    feed_with_mode(pcm, threshold, slope_c_hz_s, false)
}

fn feed(pcm: &[i16], threshold: i16) -> (Ft4Receiver, Vec<Ft4StreamCand>) {
    feed_with_slope(pcm, threshold, 0)
}

fn decode_with_mode(pcm: &[i16], slope_c_hz_s: i16, unknown_slope: bool) -> Vec<Ft4Hit> {
    let (mut rx, cands) = feed_with_mode(pcm, 82, slope_c_hz_s, unknown_slope);
    let mut decoder = Ft4Decoder::new();
    let seq = rx.seq();
    cands
        .iter()
        .filter_map(|cand| decoder.decode(cand, 20).filter(|hit| rx.remember_payload(seq, &hit.payload)))
        .collect()
}

fn decode_24k_with_slope(pcm: &[i16], slope_c_hz_s: i16) -> Vec<Ft4Hit> {
    decode_with_mode(pcm, slope_c_hz_s, false)
}

fn decode_24k(pcm: &[i16]) -> Vec<Ft4Hit> {
    decode_24k_with_slope(pcm, 0)
}

fn decode_one(pcm: &[i16]) -> Ft4Hit {
    let mut hits = decode_24k(pcm);
    assert!(hits.len() <= 1, "more than one hit: {hits:?}");
    hits.pop().expect("no decode")
}


#[test]
fn ft4_receiver_fits_the_decoder_slot() {
    let n = core::mem::size_of::<Ft4Receiver>();
    let stream = STREAM_BYTES;
    let waterfall = WATERFALL_BYTES;
    assert_eq!(n, uftx::FT4RX_BYTES);
    assert!(n <= stream.max(waterfall), "Ft4Receiver {n} B > max({stream}, {waterfall})");
    eprintln!("Ft4Receiver = {n} B; STREAM_BYTES = {stream} B; WATERFALL_BYTES = {waterfall} B");
}

/// PM-6: a candidate carries the `seq` of the applied DSP configuration at the moment its track
/// began, not whatever slot the UI is decoding in later.
#[test]
fn pre_f02_candidate_carries_dsp_capture_seq() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::new(text, 1_200.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
    let mut rx = Ft4Receiver::new();
    rx.init_in_place();
    rx.set_center_hz(CENTER_HZ);
    rx.set_threshold(82);
    rx.set_seq(7);
    clear_cands();
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_cand);
    }
    let first = take_cands();
    assert!(!first.is_empty(), "no candidates");
    let seqs: Vec<u8> = first.iter().map(|c| c.seq).collect();
    assert!(first.iter().all(|c| c.seq == 7), "candidates did not carry the applied capture seq: {seqs:?}");
    // The next capture's seq is applied after these candidates exist: it must not re-sign them.
    rx.set_seq(8);
    assert!(first.iter().all(|c| c.seq == 7), "a later applied seq re-signed queued candidates");
    // Decoding on the UI thread still uses each candidate's own seq, not the receiver's now.
    let mut decoder = Ft4Decoder::new();
    let hits = first.iter().filter_map(|cand| decoder.decode(cand, 20)).count();
    assert!(hits > 0, "the stamped candidates did not decode");
    assert!(first.iter().all(|c| c.seq == 7));
    // A fresh capture after the boundary carries the new seq.
    rx.reset_in_place();
    rx.set_seq(9);
    clear_cands();
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_cand);
    }
    let second = take_cands();
    assert!(!second.is_empty(), "no candidates in the second capture");
    assert!(second.iter().all(|c| c.seq == 9), "the second capture did not carry its own seq");
}

/// One 105-symbol frame at +2.0 s. The frame start can move by ±1 s without changing the decode.
#[test]
fn ft4_dt_window_plus_minus_one_second() {
    let text = "CQ DX BG7NZL OL63";
    let nominal = 3.0;
    for dt in [-1.0_f64, 0.0, 1.0] {
        let start = nominal + dt;
        let station = Station::new(text, 1_200.0, start, 2_000.0);
        let pcm = synthesize(std::slice::from_ref(&station), None, start + 5.5);
        let hit = decode_one(&pcm);
        assert_eq!(text_of(&hit.payload), text, "DT {dt}");
        let expected_hop = (start / 0.024).round() as i32 + 2;
        assert!(
            (i32::from(hit.start_hop) - expected_hop).abs() <= 3,
            "DT {dt}: start_hop {} expected ~{expected_hop}",
            hit.start_hop
        );
        eprintln!("DT {dt}: start_hop {} dt_ms {} freq {}", hit.start_hop, hit.dt_ms(), hit.freq_hz_tenths);
    }
}

/// Tone 0 at +10.4 Hz (half the 20.833 Hz tone spacing) still decodes, and the reported audio
/// frequency follows it.
#[test]
fn ft4_half_tone_offset() {
    let text = "CQ DX BG7NZL OL63";
    let hz = 1_200.0 + SPACING / 2.0;
    let station = Station::new(text, hz, 2.016, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), Some(-8.0), 7.5);
    let hit = decode_one(&pcm);
    assert_eq!(text_of(&hit.payload), text);
    let expected = (hz * 10.0).round() as i32;
    assert!(
        (i32::from(hit.freq_hz_tenths) - expected).abs() <= 40,
        "freq {} expected {expected}",
        hit.freq_hz_tenths
    );
    eprintln!("half tone: freq {} (expected {expected}), snr {}", hit.freq_hz_tenths, hit.snr_db);
}

/// Pure noise must not produce a CRC-checked payload.
#[test]
fn ft4_noise_decodes_nothing() {
    let mut pcm = vec![0.0; (7.5 * FS) as usize];
    add_awgn(&mut pcm, 2_000.0, 0.0, 0xA11CE);
    let samples = pcm_i16(&pcm);
    let (_rx, cands) = feed(&samples, 82);
    let mut decoder = Ft4Decoder::new();
    let hits: Vec<_> = cands.iter().filter_map(|cand| decoder.decode(cand, 20)).collect();
    assert!(hits.is_empty(), "false decode: {hits:?}");
}

/// Noise-only slots keep the false-alarm bounds: at most 8 active tracks, 12 installs and 8
/// candidate hand-offs. Two seeds; each is asserted separately and the worst case is printed.
///
/// These numbers are seed-specific, **not hard bounds**: over 1000 slots across four families the
/// worst slot is 14 / 17 / 10 (see `ft4rx_false_alarm_statistics` and `ft4_eval`). The invariant
/// that must hold everywhere is zero CRC-valid false decodes.
fn false_track_bounds(seeds: &[u64]) {
    let mut worst_active = 0u8;
    let mut worst_admissions = 0u32;
    let mut worst_candidates = 0usize;
    for &seed in seeds {
        let mut pcm = vec![0.0; (7.5 * FS) as usize];
        add_awgn(&mut pcm, 2_000.0, 0.0, seed);
        let samples = pcm_i16(&pcm);
        let mut rx = Ft4Receiver::new();
        rx.init_in_place();
        rx.set_center_hz(CENTER_HZ);
        rx.set_threshold(82);
        clear_cands();
        let mut max_active = 0u8;
        for chunk in samples.chunks(CHUNK) {
            rx.push_24k_candidates(chunk, push_cand);
            max_active = max_active.max(rx.active_tracks());
        }
        let cands = take_cands();
        eprintln!(
            "noise seed {seed:#x}: max_active {max_active} admissions {} candidates {}",
            rx.admissions(),
            cands.len()
        );
        assert!(max_active <= 8, "seed {seed:#x} occupied {max_active} tracks");
        assert!(rx.admissions() <= 12, "seed {seed:#x} installed {} tracks", rx.admissions());
        assert!(cands.len() <= 8, "seed {seed:#x} handed off {} candidates", cands.len());
        worst_active = worst_active.max(max_active);
        worst_admissions = worst_admissions.max(rx.admissions());
        worst_candidates = worst_candidates.max(cands.len());
    }
    eprintln!(
        "noise worst: max_active {worst_active} admissions {worst_admissions} candidates {worst_candidates}"
    );
}

/// The 2a regression name; kept unchanged.
#[test]
fn ft4_false_tracks_bounded() {
    false_track_bounds(&[0xA11CE, 0x5EED]);
}

/// The review's named test, a different seed set so the two names are not duplicates.
#[test]
fn ft4rx_false_tracks_bounded() {
    false_track_bounds(&[0x1234, 0x5678]);
}

/// The 8 / 12 / 8 numbers are not hard bounds. Scan four seed families, print the worst slot of
/// each, and assert a data-supported envelope. The one hard invariant is zero CRC-valid false
/// decodes. `ft4_eval` runs the same scan over 1000 slots (Hann worst measured 14 / 17 / 10;
/// this 32-slot subset 8 / 12 / 6).
#[test]
fn ft4rx_false_alarm_statistics() {
    let families: [(u64, usize); 4] = [(0x0, 8), (0xA11CE, 8), (0x5EED, 8), (0x1234, 8)];
    let mut worst = [0usize; 3];
    let mut crc = 0usize;
    for (base, n) in families {
        for i in 0..n {
            let mut pcm = vec![0.0; (7.5 * FS) as usize];
            add_awgn(&mut pcm, 2_000.0, 0.0, base.wrapping_add(i as u64));
            let samples = pcm_i16(&pcm);
            let mut rx = Ft4Receiver::new();
            rx.init_in_place();
            rx.set_center_hz(CENTER_HZ);
            rx.set_threshold(82);
            clear_cands();
            let mut max_active = 0u8;
            for chunk in samples.chunks(CHUNK) {
                rx.push_24k_candidates(chunk, push_cand);
                max_active = max_active.max(rx.active_tracks());
            }
            let cands = take_cands();
            let mut decoder = Ft4Decoder::new();
            crc += cands.iter().filter(|cand| decoder.decode(cand, 20).is_some()).count();
            worst[0] = worst[0].max(usize::from(max_active));
            worst[1] = worst[1].max(rx.admissions() as usize);
            worst[2] = worst[2].max(cands.len());
        }
    }
    eprintln!(
        "noise families: worst max_active {} admissions {} candidates {}; {crc} CRC-valid false decodes",
        worst[0], worst[1], worst[2]
    );
    assert_eq!(crc, 0, "CRC-valid false decode in noise");
    assert!(worst[2] <= 8, "{} candidate hand-offs in one noise slot", worst[2]);
    assert!(worst[0] <= 12, "{} active tracks in one noise slot", worst[0]);
    assert!(worst[1] <= 16, "{} admissions in one noise slot", worst[1]);
}

/// Symbol 100–103 is the fourth sync block and symbol 104 is the trailing ramp. All 174 data
/// bits are in at symbol 99, so the payload is out before either symbol has finished.
#[test]
fn ft4_early_ldpc_at_symbol_99() {
    let text = "CQ DX BG7NZL OL63";
    let start = 2.0;
    let station = Station::new(text, 1_200.0, start, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, start + 5.4);

    // Symbol 99 ends at start + 100 * 48 ms = 6.8 s. 6.75 s has not reached it; 6.85 s has.
    let before = (6.75 * FS) as usize;
    let after = (6.85 * FS) as usize;
    let (_rx, cands) = feed(&pcm[..before], 82);
    assert!(cands.is_empty(), "candidate before symbol 99: {}", cands.len());

    let (_rx, cands) = feed(&pcm[..after], 82);
    assert!(!cands.is_empty(), "no candidate after symbol 99");
    let mut decoder = Ft4Decoder::new();
    let hit = cands
        .iter()
        .find_map(|cand| decoder.decode(cand, 20))
        .unwrap_or_else(|| panic!("no early decode at 6.85 s"));
    assert_eq!(text_of(&hit.payload), text);
    eprintln!("early decode at 6.85 s (symbol 99), start_hop {}", hit.start_hop);
}

/// 24 kHz PCM in, CRC-14 + LDPC(174, 91) checked payload out, text through `message`.
#[test]
fn ft4_payload_roundtrip() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::new(text, 1_200.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
    let hit = decode_one(&pcm);
    assert_eq!(hit.payload, station.payload);
    assert_eq!(text_of(&hit.payload), text);
    assert!((i32::from(hit.freq_hz_tenths) - 12_000).abs() <= 40, "freq {}", hit.freq_hz_tenths);
    assert!(hit.snr_db > 0, "noiseless reported {} dB", hit.snr_db);
    eprintln!("roundtrip: freq {} snr {} score {}", hit.freq_hz_tenths, hit.snr_db, hit.sync_score);
}

/// Two copies of the same message in one slot collapse to one hit via the receiver's de-duplicator.
#[test]
fn ft4_duplicate_payloads_dedup() {
    let text = "CQ DX BG7NZL OL63";
    let stations = [
        Station::new(text, 1_000.0, 2.0, 2_000.0),
        Station::new(text, 2_000.0, 2.0, 2_000.0),
    ];
    let pcm = synthesize(&stations, None, 7.5);
    let hits = decode_24k(&pcm);
    assert_eq!(hits.len(), 1, "dedup: {hits:?}");
    assert_eq!(text_of(&hits[0].payload), text);
    eprintln!("dedup: one hit at {} tenths", hits[0].freq_hz_tenths);
}

/// A frame whose tone-0 drifts linearly by 30, 45 and 60 Hz/s still decodes. The configured
/// initial slope carries the first data block; block 2 then refines it.
#[test]
fn ft4rx_tracks_linear_chirp() {
    let text = "CQ DX BG7NZL OL63";
    for rate in [30.0_f64, 45.0, 60.0] {
        let station = Station::with_slope(text, 1_200.0, rate, 2.0, 2_000.0);
        let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
        // Deliberately 5 Hz/s high: block 2 has to refine the configured slope.
        let slope_c_hz_s = ((rate + 5.0) * 100.0).round() as i16;
        let hits = decode_24k_with_slope(&pcm, slope_c_hz_s);
        assert_eq!(hits.len(), 1, "{rate} Hz/s: {hits:?}");
        assert_eq!(text_of(&hits[0].payload), text, "{rate} Hz/s");
        // The hit reports the tone-0 at the frame start, not the drifted end (150..300 Hz away).
        assert!(
            (i32::from(hits[0].freq_hz_tenths) - 12_000).abs() <= 120,
            "{rate} Hz/s reported {} tenths",
            hits[0].freq_hz_tenths
        );
        eprintln!(
            "chirp {rate} Hz/s: freq {} start_hop {} snr {}",
            hits[0].freq_hz_tenths, hits[0].start_hop, hits[0].snr_db
        );
    }
}

/// Unknown-slope mode: no configured initial slope, block 2 searches ±8 bins from `bin0`. Data
/// block 1 is before the estimate, so the usable drift is smaller than with a configured slope.
/// 15 Hz/s is the measured sweet spot: fixed mode fails, from-zero block-2 estimation decodes.
#[test]
fn ft4rx_unknown_slope_decodes_drift() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::with_slope(text, 1_200.0, 15.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
    let fixed = decode_24k_with_slope(&pcm, 0);
    assert!(fixed.is_empty(), "fixed mode unexpectedly decoded a 15 Hz/s drift: {fixed:?}");
    let hits = decode_with_mode(&pcm, 0, true);
    assert_eq!(hits.len(), 1, "unknown-slope mode did not decode: {hits:?}");
    assert_eq!(text_of(&hits[0].payload), text);
    eprintln!(
        "unknown slope 15 Hz/s: freq {} start_hop {} snr {}",
        hits[0].freq_hz_tenths, hits[0].start_hop, hits[0].snr_db
    );
}

/// A fixed-frequency frame behaves as it did before the slope work: zero and a very small initial
/// slope both decode the same payload at the same time and frequency.
#[test]
fn ft4rx_no_chirp_regression() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::new(text, 1_200.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
    let zero = decode_24k_with_slope(&pcm, 0);
    let tiny = decode_24k_with_slope(&pcm, 100); // 1 Hz/s
    assert_eq!(zero.len(), 1, "zero slope: {zero:?}");
    assert_eq!(tiny.len(), 1, "tiny slope: {tiny:?}");
    assert_eq!(zero[0].payload, station.payload);
    assert_eq!(tiny[0].payload, station.payload);
    assert_eq!(zero[0].start_hop, tiny[0].start_hop);
    assert!(
        (i32::from(zero[0].freq_hz_tenths) - i32::from(tiny[0].freq_hz_tenths)).abs() <= 10,
        "freq moved {} vs {}",
        zero[0].freq_hz_tenths,
        tiny[0].freq_hz_tenths
    );
    assert!((i32::from(zero[0].freq_hz_tenths) - 12_000).abs() <= 40);
    eprintln!(
        "no chirp: freq {} start_hop {} snr {}",
        zero[0].freq_hz_tenths, zero[0].start_hop, zero[0].snr_db
    );
}

/// `slope_q8` is `1/256` bin per symbol; one bin per symbol is `217.0 Hz/s = 21_700 cHz/s`. The
/// helper rounds to the nearest whole centihertz, away from zero on a tie.
#[test]
fn ft4rx_q8_to_c_hz_s_is_integer_rounded() {
    use uftx::ft4rx::slope_c_hz_s_from_q8;
    assert_eq!(slope_c_hz_s_from_q8(0), 0);
    // 21_700 / 256 = 84.765625 -> 85.
    assert_eq!(slope_c_hz_s_from_q8(1), 85);
    assert_eq!(slope_c_hz_s_from_q8(-1), -85);
    // One whole bin per symbol.
    assert_eq!(slope_c_hz_s_from_q8(256), 21_700);
    assert_eq!(slope_c_hz_s_from_q8(-256), -21_700);
    // 71 * 21_700 / 256 = 6_018.36 -> 6_018, the 60 Hz/s configured slope.
    assert_eq!(slope_c_hz_s_from_q8(71), 6_018);
    assert_eq!(slope_c_hz_s_from_q8(-71), -6_018);
}

/// A signal whose drift already matches the configured initial slope keeps that slope: block 2
/// does not beat it by `SLOPE_REFINE_MARGIN`, so `slope_q8 == init_q8`. That is the configured
/// prediction, not an independent measurement, and the test pins the provenance flag.
#[test]
fn ft4rx_slope_equal_to_init_is_not_an_independent_measurement() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::with_slope(text, 1_200.0, 60.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
    let hits = decode_24k_with_slope(&pcm, 6_000); // exactly 60 Hz/s
    assert_eq!(hits.len(), 1, "{hits:?}");
    let hit = &hits[0];
    assert_eq!(hit.init_q8, 71, "configured 60 Hz/s is 71 q8");
    assert_eq!(hit.slope_q8, hit.init_q8, "an exact configured slope must stay put");
    assert!(
        !hit.slope_is_measured(),
        "slope_q8 == init_q8 must not be treated as an independent measurement"
    );
    eprintln!(
        "exact slope: slope_q8 {} init_q8 {} measured {}",
        hit.slope_q8,
        hit.init_q8,
        hit.slope_is_measured()
    );
}

/// An initial slope 20 Hz/s high is refined by block 2: `slope_q8 != init_q8`, so the emitted
/// slope is an independent measurement and the provenance flag says so.
#[test]
fn ft4rx_refined_slope_is_an_independent_measurement() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::with_slope(text, 1_200.0, 60.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
    let hits = decode_24k_with_slope(&pcm, 8_000); // 80 Hz/s, 20 Hz/s high
    assert_eq!(hits.len(), 1, "{hits:?}");
    let hit = &hits[0];
    assert_eq!(hit.init_q8, 94, "configured 80 Hz/s is 94 q8");
    assert_ne!(hit.slope_q8, hit.init_q8, "block 2 must move off the wrong initial slope");
    assert!(hit.slope_is_measured(), "a refined slope is an independent measurement");
    // The true 60 Hz/s is line 71, within a q8 of search quantisation.
    assert!((hit.slope_q8 - 71).abs() <= 1, "refined to {} q8", hit.slope_q8);
    eprintln!(
        "refined slope: slope_q8 {} init_q8 {} measured {}",
        hit.slope_q8,
        hit.init_q8,
        hit.slope_is_measured()
    );
}

/// 60 Hz/s with a matching initial slope: the lowest SNR at which at least half of eight noise
/// seeds decode. The measured crossing is printed; the gate is `<= -6 dB`.
#[test]
fn ft4rx_chirp_50_percent_threshold() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::with_slope(text, 1_200.0, 60.0, 2.0, 2_000.0);
    let seeds = [
        0xA11C_E001_u64,
        0xB22D_F002,
        0xC33E_1003,
        0xD44F_2004,
        0xE550_3005,
        0xF661_4006,
        0x0772_5007,
        0x1883_6008,
    ];
    let mut threshold = None;
    for snr in [-2.0_f64, -4.0, -6.0, -8.0, -10.0] {
        let mut ok = 0usize;
        for (index, &seed) in seeds.iter().enumerate() {
            let pcm = synthesize_seeded(
                std::slice::from_ref(&station),
                Some(snr),
                seed ^ index as u64,
                7.5,
            );
            let hits = decode_24k_with_slope(&pcm, 6_000);
            if hits.iter().any(|hit| text_of(&hit.payload) == text) {
                ok += 1;
            }
        }
        eprintln!("chirp 60 Hz/s SNR {snr}: {ok}/{}", seeds.len());
        if ok * 2 >= seeds.len() {
            threshold = Some(snr);
        }
    }
    let threshold = threshold.expect("no 50% decode point down to -10 dB");
    assert!(threshold <= -6.0, "chirp 50% threshold {threshold} dB is worse than -6 dB");
}

/// Gap 1: the decoder is only the LDPC state, and the receiver holds the de-duplication list.
#[test]
fn ft4_decoder_is_only_ldpc_and_receiver_dedups() {
    assert_eq!(core::mem::size_of::<Ft4Decoder>(), uftx::LDPC_BYTES);
    assert!(core::mem::size_of::<Ft4Decoder>() < 940);

    let payload = [0x12u8, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0xa8];
    let mut rx = Ft4Receiver::new();
    rx.init_in_place();
    let seq = rx.seq();
    assert!(rx.remember_payload(seq, &payload), "first registration");
    assert!(!rx.remember_payload(seq, &payload), "duplicate registration");
    // A candidate from another capture must not consume this capture's own copy.
    assert!(rx.remember_payload(seq.wrapping_add(1), &payload), "a mismatched capture is not consumed");
    rx.reset_in_place();
    assert!(rx.remember_payload(seq, &payload), "slot reset forgets payloads");
}

/// Gap 2: the latest 256-bin row is available for the waterfall strip.
#[test]
fn ft4_spectrum_row_is_available() {
    let station = Station::new("CQ DX BG7NZL OL63", 1_200.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), None, 2.2);
    let mut rx = Ft4Receiver::new();
    rx.init_in_place();
    rx.set_center_hz(CENTER_HZ);
    assert!(rx.latest_spectrum().is_none(), "row before the first hop");
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_cand);
    }
    let row = rx.latest_spectrum().expect("row after hops");
    assert_eq!(row.len(), 256);
    assert!(row.iter().any(|&level| level > 0), "row is all zero");
    rx.emit_latest_spectrum(); // must not panic without a host hook
    eprintln!(
        "spectrum: peak {} at bin {}",
        row.iter().copied().max().unwrap_or(0),
        row.iter().enumerate().max_by_key(|(_, level)| **level).map_or(0, |(bin, _)| bin)
    );
}

/// A noiseless receiver test needs a signal generator; this is the shared shape from `tests/stream.rs`.
#[derive(Clone)]
struct Station {
    /// Tone-0 frequency at the start of the frame.
    hz: f64,
    /// Linear drift in hertz per second (`0.0` is a fixed frequency).
    slope_hz_s: f64,
    start: f64,
    amp: f64,
    tones: [u8; FT4_NN],
    payload: [u8; 10],
    phase: f64,
}

impl Station {
    fn new(text: &str, hz: f64, start: f64, amp: f64) -> Self {
        Self::with_slope(text, hz, 0.0, start, amp)
    }

    fn with_slope(text: &str, hz: f64, slope_hz_s: f64, start: f64, amp: f64) -> Self {
        let mut hash = NoHash;
        let payload = encode_message(text, &mut hash).unwrap_or_else(|err| panic!("{text}: {err}"));
        let mut tones = [0u8; FT4_NN];
        encode_tones(&payload, &mut tones);
        Self { hz, slope_hz_s, start, amp, tones, payload, phase: 0.0 }
    }
}

fn synthesize(stations: &[Station], snr_db: Option<f64>, seconds: f64) -> Vec<i16> {
    let seed = snr_db.map_or(0, |snr| 0xF7A4_u64.wrapping_add(snr.to_bits()));
    synthesize_seeded(stations, snr_db, seed, seconds)
}

fn synthesize_seeded(stations: &[Station], snr_db: Option<f64>, seed: u64, seconds: f64) -> Vec<i16> {
    let mut stations = stations.to_vec();
    let n = (seconds * FS) as usize;
    let mut pcm = vec![0.0; n];
    for (i, sample) in pcm.iter_mut().enumerate() {
        let t = i as f64 / FS;
        let mut acc = 0.0;
        for station in &mut stations {
            let rel = t - station.start;
            if rel < 0.0 || rel >= FT4_NN as f64 * SYMBOL {
                continue;
            }
            let symbol = (rel / SYMBOL) as usize;
            let freq = station.hz + station.slope_hz_s * rel + f64::from(station.tones[symbol]) * SPACING;
            station.phase += 2.0 * std::f64::consts::PI * freq / FS;
            acc += station.amp * station.phase.sin();
        }
        *sample = acc;
    }
    if let Some(snr) = snr_db {
        add_awgn(&mut pcm, stations[0].amp, snr, seed);
    }
    pcm_i16(&pcm)
}

fn pcm_i16(pcm: &[f64]) -> Vec<i16> {
    pcm.iter().map(|sample| sample.round().clamp(-32_768.0, 32_767.0) as i16).collect()
}

fn add_awgn(pcm: &mut [f64], amp: f64, snr_db: f64, seed: u64) {
    const TAPS: usize = 63;
    const NOISE_HZ: f64 = 2_600.0;
    let mut state = seed | 1;
    let mut white = vec![0.0; pcm.len() + TAPS];
    for sample in &mut white {
        *sample = gauss(&mut state);
    }
    let h = lowpass(NOISE_HZ / FS, TAPS);
    let mut filtered = vec![0.0; pcm.len()];
    for (i, out) in filtered.iter_mut().enumerate() {
        let mut acc = 0.0;
        for (k, &coeff) in h.iter().enumerate() {
            acc += coeff * white[i + TAPS - 1 - k];
        }
        *out = acc;
    }
    let rms = (filtered.iter().map(|v| v * v).sum::<f64>() / filtered.len() as f64).sqrt();
    let signal_rms = amp / std::f64::consts::SQRT_2;
    let sigma = signal_rms * 10.0_f64.powf(-snr_db / 20.0) * (NOISE_HZ / 2_500.0).sqrt();
    let scale = sigma / rms;
    for (sample, noise) in pcm.iter_mut().zip(filtered) {
        *sample += noise * scale;
    }
}

fn lowpass(fc: f64, taps: usize) -> Vec<f64> {
    let mid = (taps - 1) as f64 / 2.0;
    let mut h = vec![0.0; taps];
    let mut sum = 0.0;
    for (n, coeff) in h.iter_mut().enumerate() {
        let x = n as f64 - mid;
        let sinc = if x == 0.0 {
            2.0 * fc
        } else {
            (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
        };
        let window = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * n as f64 / (taps - 1) as f64).cos();
        *coeff = sinc * window;
        sum += *coeff;
    }
    for coeff in &mut h {
        *coeff /= sum;
    }
    h
}

fn gauss(state: &mut u64) -> f64 {
    let u1 = ((xorshift(state) >> 11) as f64 / (1u64 << 53) as f64).clamp(1e-12, 1.0);
    let u2 = (xorshift(state) >> 11) as f64 / (1u64 << 53) as f64;
    (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}

fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn text_of(payload: &[u8; 10]) -> String {
    let mut hash = NoHash;
    decode_message(payload, &mut hash).unwrap_or_else(|err| panic!("{payload:?}: {err}")).as_str().to_string()
}

/// An initial slope 20 Hz/s away from the true 60 Hz/s, in either direction, is acquired by the
/// fine block-2 search and the mis-read part of data block 1 is erased. No noise.
#[test]
fn ft4rx_initial_slope_error_20_hz_s_noiseless() {    let text = "CQ DX BG7NZL OL63";
    let station = Station::with_slope(text, 1_200.0, 60.0, 2.0, 2_000.0);
    for err in [-20.0_f64, 20.0] {
        let pcm = synthesize(std::slice::from_ref(&station), None, 7.5);
        let slope_c_hz_s = ((60.0 + err) * 100.0).round() as i16;
        let hits = decode_24k_with_slope(&pcm, slope_c_hz_s);
        assert_eq!(hits.len(), 1, "init {slope_c_hz_s} cHz/s: {hits:?}");
        assert_eq!(text_of(&hits[0].payload), text, "init {slope_c_hz_s} cHz/s");
        eprintln!(
            "init error {err:+.0} Hz/s: freq {} start_hop {} snr {}",
            hits[0].freq_hz_tenths, hits[0].start_hop, hits[0].snr_db
        );
    }
}

/// The same ±20 Hz/s errors at −6 dB, 20 seeds each. The gate is half the seeds: this is a
/// regression bound, not a sensitivity claim (task 2c owns sensitivity).
#[test]
fn ft4rx_initial_slope_error_20_hz_s_noisy() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::with_slope(text, 1_200.0, 60.0, 2.0, 2_000.0);
    for err in [-20.0_f64, 20.0] {
        let slope_c_hz_s = ((60.0 + err) * 100.0).round() as i16;
        let mut ok = 0usize;
        let seeds = 20usize;
        for index in 0..seeds {
            let seed = 0x9E37_79B9_7F4A_7C15_u64
                .wrapping_mul(index as u64 + 1)
                .wrapping_add((-6.0_f64).to_bits())
                ^ 0x5DEE_CE66;
            let pcm = synthesize_seeded(std::slice::from_ref(&station), Some(-6.0), seed, 7.5);
            let hits = decode_24k_with_slope(&pcm, slope_c_hz_s);
            if hits.iter().any(|hit| text_of(&hit.payload) == text) {
                ok += 1;
            }
        }
        eprintln!("init error {err:+.0} Hz/s at -6 dB: {ok}/{seeds}");
        assert!(
            ok * 2 >= seeds,
            "init error {err:+.0} Hz/s at -6 dB decoded only {ok}/{seeds}"
        );
    }
}

/// Strong neighbour on a shared transponder. A weak station at 0 dB sits near a +20/+26 dB
/// station; the assertion covers the tone-0 separations where the Hann receiver is expected to
/// hold. At 4.0 tones the two 4-FSK spectra overlap (nearest tones 1 tone apart), where both the
/// Hann and rectangular windows fail, so that point is printed but not asserted.
///
/// Measured with the Hann receiver (8 seeds, this scenario): +20 dB gives 0/8, 8/8, 8/8, 8/8 for
/// 4.0 / 5.5 / 7.0 / 7.5 tones; +26 dB gives 0/8, 6/8, 8/8, 8/8. A rectangular or mixed window
/// drops the 5.5-tone case to 0/8 (see the module notes), which this test would catch.
#[test]
fn ft4rx_strong_neighbour_weak_station() {
    let weak_text = "CQ DX BG7NZL OL63";
    let strong_text = "CQ DX K1ABC FN42";
    let seeds = 8usize;
    // (strong/weak dB, tone-0 separation in tones, minimum weak decodes)
    let cases: [(f64, f64, usize); 6] = [
        (20.0, 5.5, 6),
        (20.0, 7.0, 6),
        (20.0, 7.5, 6),
        (26.0, 5.5, 4),
        (26.0, 7.0, 6),
        (26.0, 7.5, 6),
    ];
    for &(ratio, diff, need) in &cases {
        let mut ok = 0usize;
        for i in 0..seeds {
            let weak = Station::new(weak_text, 1_200.0, 2.0, 2_000.0);
            let strong = Station::new(
                strong_text,
                1_200.0 + diff * SPACING,
                2.0,
                2_000.0 * 10.0_f64.powf(ratio / 20.0),
            );
            let pcm = synthesize_seeded(&[weak, strong], Some(0.0), 0x9000 + i as u64, 7.5);
            let hits = decode_24k(&pcm);
            if hits.iter().any(|hit| text_of(&hit.payload) == weak_text) {
                ok += 1;
            }
        }
        eprintln!("strong/weak +{ratio:.0} dB, tone-0 diff {diff:.1} tones: weak {ok}/{seeds}");
        assert!(
            ok >= need,
            "+{ratio:.0} dB neighbour at {diff:.1} tones: weak decoded {ok}/{seeds}, need {need}"
        );
    }
    // 4.0 tones: the spectra overlap; recorded for the report, not a gate.
    for ratio in [20.0_f64, 26.0] {
        let mut ok = 0usize;
        for i in 0..seeds {
            let weak = Station::new(weak_text, 1_200.0, 2.0, 2_000.0);
            let strong = Station::new(
                strong_text,
                1_200.0 + 4.0 * SPACING,
                2.0,
                2_000.0 * 10.0_f64.powf(ratio / 20.0),
            );
            let pcm = synthesize_seeded(&[weak, strong], Some(0.0), 0x9000 + i as u64, 7.5);
            let hits = decode_24k(&pcm);
            if hits.iter().any(|hit| text_of(&hit.payload) == weak_text) {
                ok += 1;
            }
        }
        eprintln!("strong/weak +{ratio:.0} dB, tone-0 diff 4.0 tones (overlap): weak {ok}/{seeds}");
    }
}

// --- display rescale -------------------------------------------------------

#[derive(Clone, Debug)]
struct SpectrumCapture {
    bins: Vec<u8>,
    floor_sub: u8,
    start_mhz: i32,
    step_mhz: u32,
}

// The hook is a plain `fn`, so captures live in a thread-local like `CANDS`. A global lock
// serialises the tests that install the hook, so they cannot clear each other's hook.
thread_local! {
    static SPECTRUM: RefCell<Option<SpectrumCapture>> = const { RefCell::new(None) };
}

static HOOK_LOCK: Mutex<()> = Mutex::new(());

fn hook_guard() -> std::sync::MutexGuard<'static, ()> {
    HOOK_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn capture_spectrum(bins: &[u8], floor_sub: u8, start_mhz: i32, step_mhz: u32) {
    SPECTRUM.with(|slot| {
        *slot.borrow_mut() =
            Some(SpectrumCapture { bins: bins.to_vec(), floor_sub, start_mhz, step_mhz });
    });
}

fn take_capture() -> SpectrumCapture {
    SPECTRUM.with(|slot| slot.borrow_mut().take()).expect("spectrum hook did not fire")
}

fn feed_row(pcm: &[i16]) -> Ft4Receiver {
    let mut rx = Ft4Receiver::new();
    rx.init_in_place();
    rx.set_center_hz(CENTER_HZ);
    clear_cands();
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_cand);
    }
    rx
}

/// Simulate the display fold for the bins the receiver just emitted: column, level, colour.
fn display_pixels(cap: &SpectrumCapture) -> Vec<(usize, u8, u16)> {
    let hold: [AtomicU8; WF_COLS] = std::array::from_fn(|_| AtomicU8::new(0));
    fold_rx(&hold, &cap.bins, cap.floor_sub, cap.start_mhz, cap.step_mhz);
    let mut pixels = Vec::new();
    for (col, cell) in hold.iter().enumerate() {
        let value = cell.load(std::sync::atomic::Ordering::Relaxed);
        if value != 0 {
            pixels.push((col, value, color_of(value)));
        }
    }
    pixels
}

fn sorted_row(row: &[u8; 256]) -> ([u8; 256], u8) {
    let mut sorted = *row;
    sorted.sort_unstable();
    // 25th percentile: the 64th smallest value (index 63).
    (sorted, sorted[63])
}

/// The display copy is rescaled, while `self.ring` (the decoder input) stays byte-identical.
/// `floor_sub` is 32 where the old path emitted 0.
#[test]
fn ft4_display_rescale_keeps_decoder_ring_and_uses_stream_floor() {
    let _hook = hook_guard();
    let station = Station::new("CQ DX BG7NZL OL63", 1_200.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), Some(0.0), 2.2);
    let rx = feed_row(&pcm);
    let raw = *rx.latest_spectrum().expect("row after hops");
    let (_, raw_floor) = sorted_row(&raw);
    let max_rel = *raw.iter().max().unwrap();

    set_spectrum_hook(Some(capture_spectrum));
    rx.emit_latest_spectrum();
    set_spectrum_hook(None);
    let cap = take_capture();
    let after = *rx.latest_spectrum().expect("row after emit");

    assert_eq!(raw, after, "emit must not mutate the decoder's ring");
    assert_eq!(cap.bins.len(), 256);
    assert_eq!(cap.floor_sub, 32, "old implementation emitted floor_sub = 0");
    assert_eq!(cap.start_mhz, i32::from(CENTER_HZ) * 1_000 - 128 * 10_417);
    assert_eq!(cap.step_mhz, 10_417);
    assert_ne!(cap.bins.as_slice(), raw.as_slice(), "display bins must be rescaled");

    let floor = raw_floor.max(max_rel.saturating_sub(150));
    let expected: Vec<u8> = raw
        .iter()
        .map(|&level| (i16::from(level) - i16::from(floor) + 24).clamp(0, 255) as u8)
        .collect();
    assert_eq!(cap.bins, expected, "display copy must use the 25% floor + 75 dB cap");

    if max_rel.saturating_sub(150) < raw_floor {
        let mut scaled = cap.bins.clone();
        scaled.sort_unstable();
        assert_eq!(scaled[63], 24, "uncapped 25% quantile must land on FLOOR_MARK");
    }
    eprintln!(
        "display rescale: raw floor {raw_floor}, max {max_rel}, computed floor {floor}, \
         floor_sub {}, start {} mHz, step {} mHz",
        cap.floor_sub, cap.start_mhz, cap.step_mhz
    );
}

/// The old absolute row folded every in-band column to the brightest LUT entry. The rescaled row
/// keeps several brightness levels, with the noise floor dark and the signal still bright.
#[test]
fn ft4_display_row_no_longer_saturates_to_the_brightest_color() {
    let _hook = hook_guard();
    let station = Station::new("CQ DX BG7NZL OL63", 1_200.0, 2.0, 2_000.0);
    let pcm = synthesize(std::slice::from_ref(&station), Some(-10.0), 2.2);
    let rx = feed_row(&pcm);
    let raw = *rx.latest_spectrum().expect("row after hops");
    let (_, raw_floor) = sorted_row(&raw);
    let max_rel = *raw.iter().max().unwrap();
    eprintln!(
        "brightness fixture: raw 25% floor {raw_floor}, max {max_rel}, min {}, \
         dynamic range {} half-dB",
        raw.iter().min().unwrap(),
        max_rel.saturating_sub(raw_floor)
    );
    assert!(raw_floor > 87, "fixture must reproduce the old all-bright floor, got {raw_floor}");

    // Old path: the absolute row with floor_sub = 0.
    let old_cap = SpectrumCapture {
        bins: raw.to_vec(),
        floor_sub: 0,
        start_mhz: i32::from(CENTER_HZ) * 1_000 - 128 * 10_417,
        step_mhz: 10_417,
    };
    let old_pixels = display_pixels(&old_cap);
    let old_distinct: std::collections::BTreeSet<u16> =
        old_pixels.iter().map(|&(_, _, color)| color).collect();
    let bright = color_of(252);
    assert!(
        old_pixels.iter().filter(|&&(_, _, color)| color == bright).count() * 4
            >= old_pixels.len() * 3,
        "old absolute row should be mostly brightest, colors {old_distinct:?}"
    );

    set_spectrum_hook(Some(capture_spectrum));
    rx.emit_latest_spectrum();
    set_spectrum_hook(None);
    let cap = take_capture();
    let pixels = display_pixels(&cap);
    let distinct: std::collections::BTreeSet<u16> =
        pixels.iter().map(|&(_, _, color)| color).collect();
    let mut scaled = cap.bins.clone();
    scaled.sort_unstable();
    let floor_color = color_of(scaled[63]);
    let peak = pixels.iter().max_by_key(|&&(_, value, _)| value).unwrap();
    let floor_value = pixels.iter().map(|&(_, value, _)| value).min().unwrap();

    eprintln!(
        "brightness fixture: old colors {}, new colors {}, floor level {floor_value} \
         ({floor_color:#06x}), peak level {} ({:#06x})",
        old_distinct.len(),
        distinct.len(),
        peak.1,
        peak.2
    );
    assert!(distinct.len() >= 3, "expected several brightness levels, got {distinct:?}");
    assert!(
        scaled[63] <= 24,
        "the rescaled 25% quantile must stay at or below FLOOR_MARK, got {}",
        scaled[63]
    );
    assert_ne!(floor_color, bright, "noise floor must no longer be the brightest color");
    assert!(peak.1 > floor_value + 8, "signal must stay visibly brighter than the floor");
    assert!(
        pixels.iter().filter(|&&(_, value, _)| value == floor_value).count() * 4 >= pixels.len(),
        "at least a quarter of the in-band columns should sit on the dark floor"
    );
}

/// Extreme dynamic range: a steady tone on an exact FFT bin leaves most bins at zero, so the 25%
/// floor is more than 75 dB under the strongest bin and the cap must raise it. Quiet leakage is
/// forced to the dark floor instead of a fake bright peak.
#[test]
fn ft4_display_floor_caps_extreme_dynamic_range() {
    let _hook = hook_guard();
    // `14 * SPACING` is 28 bins of `10.4167 Hz` (14 FT4 tone intervals), so the tone sits on an
    // exact FFT bin and the quiet bins stay at zero.
    let tone_hz = f64::from(CENTER_HZ) + 14.0 * SPACING;
    let pcm: Vec<i16> = (0..12_000)
        .map(|i| {
            (30_000.0 * (2.0 * std::f64::consts::PI * tone_hz * i as f64 / FS).sin()).round() as i16
        })
        .collect();
    let rx = feed_row(&pcm);
    let raw = *rx.latest_spectrum().expect("row after hops");
    let (_, raw_floor) = sorted_row(&raw);
    let max_rel = *raw.iter().max().unwrap();
    eprintln!("cap fixture: raw 25% floor {raw_floor}, max {max_rel}, cap {}", max_rel.saturating_sub(150));
    assert!(
        raw_floor < max_rel.saturating_sub(150),
        "fixture must have more than 75 dB of dynamic range, floor {raw_floor}, max {max_rel}"
    );

    set_spectrum_hook(Some(capture_spectrum));
    rx.emit_latest_spectrum();
    set_spectrum_hook(None);
    let cap = take_capture();
    let floor = max_rel.saturating_sub(150);
    let expected: Vec<u8> = raw
        .iter()
        .map(|&level| (i16::from(level) - i16::from(floor) + 24).clamp(0, 255) as u8)
        .collect();
    assert_eq!(cap.bins, expected, "cap must be max_rel - 150, not the raw 25% floor");

    let hold: [AtomicU8; WF_COLS] = std::array::from_fn(|_| AtomicU8::new(0));
    fold_rx(&hold, &cap.bins, cap.floor_sub, cap.start_mhz, cap.step_mhz);
    let start = cap.start_mhz;
    let step = cap.step_mhz as i32;
    // Columns can receive two bins; keep the per-column raw peak so a quiet bin next to a bright
    // one does not make the peak-hold assertion wrong.
    let mut col_max = [0u8; WF_COLS];
    for (bin, &level) in raw.iter().enumerate() {
        let hz = start + bin as i32 * step;
        if (0..3_000_000).contains(&hz) {
            let col = (hz / 12_500) as usize;
            col_max[col] = col_max[col].max(level);
        }
    }
    let mut quiet_bins = 0usize;
    let mut uncapped_visible = 0usize;
    let mut dark_columns = 0usize;
    for (bin, &level) in raw.iter().enumerate() {
        if level <= floor {
            let hz = start + bin as i32 * step;
            if (0..3_000_000).contains(&hz) {
                let col = (hz / 12_500) as usize;
                if col_max[col] <= floor {
                    dark_columns += 1;
                    assert_eq!(
                        hold[col].load(std::sync::atomic::Ordering::Relaxed),
                        1,
                        "bin {bin} at {level} must fold to the dark floor"
                    );
                }
            }
            if level > raw_floor {
                quiet_bins += 1;
                let uncapped = (i16::from(level) - i16::from(raw_floor) + 24)
                    .clamp(0, 255)
                    .saturating_sub(32)
                    .clamp(1, 252);
                if uncapped > 1 {
                    uncapped_visible += 1;
                }
            }
        }
    }
    assert!(quiet_bins > 0, "fixture must have quiet bins between the 25% floor and the cap");
    assert!(uncapped_visible > 0, "uncapped floor would have lifted quiet bins into view");
    assert!(dark_columns > 0, "fixture must have fully dark columns below the cap");
    eprintln!(
        "cap fixture: {quiet_bins} quiet bins forced dark, {uncapped_visible} would show, \
         {dark_columns} dark columns"
    );
}
