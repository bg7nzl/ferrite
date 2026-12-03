//! Waterfall receiver: slot size, companded dynamic range, and the same 2.5 kHz AWGN as `stream`.

use std::collections::BTreeSet;

use uft8::{
    decode_message, encode_message, NoHash, WaterfallHit, WaterfallMode, WaterfallReceiver, SLOT_BUDGET, WATERFALL_BYTES,
};

const FS: f64 = 24_000.0;
const SYMBOL: f64 = 0.16;

#[test]
fn receiver_fits_the_decoder_slot() {
    let n = WATERFALL_BYTES;
    eprintln!("WATERFALL_BYTES = {n}");
    assert_eq!(n, core::mem::size_of::<WaterfallReceiver>());
    assert!(n <= 13 * 1024, "WaterfallReceiver is {n} bytes, budget {}", 13 * 1024);
    assert_eq!(SLOT_BUDGET, 13 * 1024);
    assert!(n <= SLOT_BUDGET, "WaterfallReceiver is {n} bytes, budget {SLOT_BUDGET}");
}

#[test]
fn inverted_tones_decode() {
    let text = "CQ DX BG7NZL OL63";
    let mut station = Station::new(text, 1_200.0, 0.4, 2_000.0);
    for tone in &mut station.tones {
        *tone = 7 - *tone;
    }
    let clean = synthesize(std::slice::from_ref(&station), None, 14.5);
    let mut rx = WaterfallReceiver::new();
    rx.init_in_place();
    rx.set_mode(WaterfallMode::Wide);
    rx.set_center_hz(1_500);
    rx.set_invert_tones(true);
    rx.push_24k(&clean);
    let mut hits = Vec::new();
    rx.decode(|hit| hits.push(hit));
    assert_eq!(texts(&hits), BTreeSet::from([text.to_string()]), "inverted {hits:?}");
    assert_eq!(hits.len(), 1, "{hits:?}");
}

#[test]
fn noiseless_single_station() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::new(text, 1_200.0, 0.4, 2_000.0);
    let clean = synthesize(std::slice::from_ref(&station), None, 14.5);
    let hits = decode_mode(WaterfallMode::Wide, 1_500, &clean, false);
    assert_eq!(texts(&hits), BTreeSet::from([text.to_string()]), "noiseless {hits:?}");
    assert_eq!(hits.len(), 1, "noiseless duplicate: {hits:?}");
    assert!(freq_near(&hits[0], 1_200.0), "freq {}", hits[0].freq_hz_tenths);
    assert!(hits[0].snr_db > 0, "noiseless reported {} dB", hits[0].snr_db);
    eprintln!(
        "noiseless freq {}.{:01} Hz start {} score {} snr {}",
        hits[0].freq_hz_tenths / 10,
        hits[0].freq_hz_tenths % 10,
        hits[0].start_hop,
        hits[0].sync_score,
        hits[0].snr_db
    );
}

#[test]
fn push_12k_noiseless() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::new(text, 1_500.0, 0.4, 2_000.0);
    let clean = synthesize(std::slice::from_ref(&station), None, 14.5);
    let pcm12: Vec<i16> = clean.iter().step_by(2).copied().collect();
    let hits = decode_mode(WaterfallMode::Wide, 1_500, &pcm12, true);
    assert_eq!(texts(&hits), BTreeSet::from([text.to_string()]), "12 kHz {hits:?}");
    assert_eq!(hits.len(), 1, "12 kHz duplicate: {hits:?}");
    assert!(freq_near(&hits[0], 1_500.0), "12 kHz freq {}", hits[0].freq_hz_tenths);
}

#[test]
fn strong_and_weak_share_the_passband() {
    // +30 dB and −15 dB in the same 800 Hz window. The coarse compander must leave tone and
    // tone±1 on different nibbles, and muting the strong station must leave the weak one.
    let strong_amp = 8_000.0;
    let weak_amp = strong_amp * 10f64.powf((-15.0 - 30.0) / 20.0);
    let stations = [
        Station::new("CQ DX BG7NZL OL63", 1_250.0, 0.4, strong_amp),
        Station::new("K1ABC BG7NZL FN42", 1_650.0, 0.9, weak_amp),
    ];
    let pcm = synthesize(&stations, Some(30.0), 15.0);
    let hits = decode_mode(WaterfallMode::Wide, 1_500, &pcm, false);
    let got = texts(&hits);
    let want: BTreeSet<String> = stations.iter().map(|station| station.text.clone()).collect();
    assert_eq!(got, want, "strong+weak {hits:?}");
    assert_eq!(hits.len(), want.len(), "duplicate payloads: {hits:?}");
    let strong = hits.iter().find(|hit| text_of(&hit.payload) == "CQ DX BG7NZL OL63").expect("strong");
    let weak = hits.iter().find(|hit| text_of(&hit.payload) == "K1ABC BG7NZL FN42").expect("weak");
    assert!(freq_near(strong, 1_250.0), "strong freq {}", strong.freq_hz_tenths);
    assert!(freq_near(weak, 1_650.0), "weak freq {}", weak.freq_hz_tenths);
    assert!(strong.snr_db > weak.snr_db, "snr strong {} weak {}", strong.snr_db, weak.snr_db);
    eprintln!("+30 dB reported {} / −15 dB reported {}", strong.snr_db, weak.snr_db);
}

#[test]
fn three_stations_two_levels() {
    let plan = [
        ("CQ DX BG7NZL OL63", 1_150.0, 0.2),
        ("CQ BG7NZL OL63", 1_480.0, 0.8),
        ("K1ABC BG7NZL FN42", 1_800.0, 1.6),
    ];
    for snr in [6.0_f64, -10.0] {
        let amp = if snr > 0.0 { 2_000.0 } else { 1_000.0 };
        let stations: Vec<Station> = plan.iter().map(|(text, hz, start)| Station::new(text, *hz, *start, amp)).collect();
        let pcm = synthesize(&stations, Some(snr), 15.0);
        let hits = decode_mode(WaterfallMode::Wide, 1_500, &pcm, false);
        let got = texts(&hits);
        let want: BTreeSet<String> = stations.iter().map(|station| station.text.clone()).collect();
        assert_eq!(got, want, "SNR {snr} dB {hits:?}");
        assert_eq!(hits.len(), want.len(), "SNR {snr} duplicates: {hits:?}");
        for (text, hz, _) in plan {
            let hit = hits.iter().find(|hit| text_of(&hit.payload) == text).expect(text);
            assert!(freq_near(hit, hz), "{text} at {snr} dB freq {}", hit.freq_hz_tenths);
        }
        eprintln!("three stations at {snr} dB decoded");
    }
}

#[test]
fn weak_signal_sweep() {
    let levels = [-12.0_f64, -15.0, -17.0, -18.0, -19.0, -20.0];
    let wide = sweep(WaterfallMode::Wide, &levels);
    let zoom = sweep(WaterfallMode::Zoom2x, &levels);
    eprintln!("lowest Wide {wide:?} dB, lowest Zoom2x {zoom:?} dB (StreamReceiver reference −17 dB)");
    assert!(wide.is_some(), "Wide decoded nothing in {levels:?}");
    assert!(zoom.is_some(), "Zoom2x decoded nothing in {levels:?}");
    // Locked after the sweep. Both modes reach the streaming receiver's −17 dB; −18 did not decode.
    assert!(wide.unwrap() <= -17.0, "Wide only reached {wide:?} dB");
    assert!(zoom.unwrap() <= -17.0, "Zoom2x only reached {zoom:?} dB");
}

/// Halfway between two 6.25 Hz bins, and half a hop off the 80 ms grid.
/// Both modes sit on 1,503.125 Hz: Zoom on a native sub-bin, Wide by blending the two 6.25 Hz bins.
#[test]
fn weak_signal_half_bin_off_grid() {
    let levels = [-12.0_f64, -15.0, -17.0, -18.0, -19.0, -20.0];
    let wide = sweep_at(WaterfallMode::Wide, &levels, 1_503.125, 0.44);
    let zoom = sweep_at(WaterfallMode::Zoom2x, &levels, 1_503.125, 0.44);
    eprintln!("off-grid lowest Wide {wide:?} dB, lowest Zoom2x {zoom:?} dB");
    assert!(wide.is_some(), "Wide decoded nothing off-grid in {levels:?}");
    assert!(zoom.is_some(), "Zoom2x decoded nothing off-grid in {levels:?}");
    assert!(wide.unwrap() <= -17.0, "Wide off-grid only reached {wide:?} dB");
    assert!(zoom.unwrap() <= -17.0, "Zoom2x off-grid only reached {zoom:?} dB");
}

#[test]
fn strong_and_weak_stepped_matches_batch() {
    let strong_amp = 8_000.0;
    let weak_amp = strong_amp * 10f64.powf((-15.0 - 30.0) / 20.0);
    let stations = [
        Station::new("CQ DX BG7NZL OL63", 1_250.0, 0.4, strong_amp),
        Station::new("K1ABC BG7NZL FN42", 1_650.0, 0.9, weak_amp),
    ];
    let pcm = synthesize(&stations, Some(30.0), 15.0);
    let batch = decode_mode(WaterfallMode::Wide, 1_500, &pcm, false);

    let mut rx = WaterfallReceiver::new();
    rx.init_in_place();
    rx.set_mode(WaterfallMode::Wide);
    rx.set_center_hz(1_500);
    rx.push_24k(&pcm);
    let mut stepped = Vec::new();
    let mut steps = 0usize;
    rx.start_decode();
    while rx.decode_step(|hit| stepped.push(hit)) {
        steps += 1;
        assert!(steps < 500, "decode_step did not terminate");
    }
    assert!(steps > 60, "expected incremental steps, got {steps}");
    assert_eq!(stepped, batch);
}

#[test]
fn pure_noise_decodes_nothing() {
    let mut pcm = vec![0.0; (15.0 * FS) as usize];
    add_awgn(&mut pcm, 2_000.0, 0.0, 0xA11CE);
    let samples = pcm_i16(&pcm);
    let hits = decode_mode(WaterfallMode::Wide, 1_500, &samples, false);
    assert!(hits.is_empty(), "false decode: {hits:?}");
    let zoom = decode_mode(WaterfallMode::Zoom2x, 1_500, &samples, false);
    assert!(zoom.is_empty(), "zoom false decode: {zoom:?}");
}

fn sweep(mode: WaterfallMode, levels: &[f64]) -> Option<f64> {
    sweep_at(mode, levels, 1_500.0, 0.4)
}

fn sweep_at(mode: WaterfallMode, levels: &[f64], hz: f64, start: f64) -> Option<f64> {
    let mut lowest = None;
    for &snr in levels {
        let stations = [Station::new("CQ DX BG7NZL OL63", hz, start, 1_000.0)];
        let pcm = synthesize(&stations, Some(snr), 14.5);
        let hits = decode_mode(mode, 1_500, &pcm, false);
        let ok = hits.len() == 1 && text_of(&hits[0].payload) == "CQ DX BG7NZL OL63";
        if ok {
            let expect = (hz * 10.0).round() as i32;
            // Off-grid (1,503.125 Hz) must land on the half-bin, not the neighbouring 6.25 Hz bin.
            let tol = if (hz - hz.round()).abs() > 0.01 { 20 } else { 150 };
            let got = i32::from(hits[0].freq_hz_tenths);
            assert!((got - expect).abs() <= tol, "{mode:?} {snr} dB at {hz} Hz freq {got}, want {expect} ± {tol}");
            eprintln!(
                "{mode:?} {hz} Hz t={start} {snr} dB reported {} dB (sync {})",
                hits[0].snr_db, hits[0].sync_score
            );
            lowest = Some(snr);
        } else {
            eprintln!("{mode:?} {hz} Hz t={start} {snr} dB missed ({hits:?})");
        }
    }
    lowest
}

#[derive(Clone)]
struct Station {
    text: String,
    hz: f64,
    start: f64,
    amp: f64,
    tones: [u8; 79],
    phase: f64,
}

impl Station {
    fn new(text: &str, hz: f64, start: f64, amp: f64) -> Self {
        let mut hash = NoHash;
        let payload = encode_message(text, &mut hash).unwrap_or_else(|err| panic!("{text}: {err}"));
        let mut tones = [0u8; 79];
        uft8::encode_tones(&payload, &mut tones);
        Self { text: text.to_string(), hz, start, amp, tones, phase: 0.0 }
    }
}

fn synthesize(stations: &[Station], snr_db: Option<f64>, seconds: f64) -> Vec<i16> {
    let mut stations = stations.to_vec();
    let n = (seconds * FS) as usize;
    let mut pcm = vec![0.0; n];
    for (i, sample) in pcm.iter_mut().enumerate() {
        let t = i as f64 / FS;
        let mut acc = 0.0;
        for station in &mut stations {
            let rel = t - station.start;
            if rel < 0.0 || rel >= 79.0 * SYMBOL {
                continue;
            }
            let symbol = (rel / SYMBOL) as usize;
            let freq = station.hz + f64::from(station.tones[symbol]) * 6.25;
            station.phase += 2.0 * std::f64::consts::PI * freq / FS;
            acc += station.amp * station.phase.sin();
        }
        *sample = acc;
    }
    if let Some(snr) = snr_db {
        // SNR is for one carrier (`stations[0].amp`) inside 2_500 Hz. The noise is gaussian and then
        // low-passed to ~2_600 Hz so energy above the resampler's Nyquist does not alias into the hop.
        add_awgn(&mut pcm, stations[0].amp, snr, 0xC0FFEE_u64.wrapping_add(snr.to_bits()));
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

fn decode_mode(mode: WaterfallMode, center: u16, pcm: &[i16], rate_12k: bool) -> Vec<WaterfallHit> {
    let mut rx = WaterfallReceiver::new();
    rx.init_in_place();
    rx.set_mode(mode);
    rx.set_center_hz(center);
    if rate_12k {
        rx.push_12k(pcm);
    } else {
        rx.push_24k(pcm);
    }
    let mut hits = Vec::new();
    rx.decode(|hit| hits.push(hit));
    hits
}

fn freq_near(hit: &WaterfallHit, hz: f64) -> bool {
    let tenths = (hz * 10.0).round() as i32;
    (i32::from(hit.freq_hz_tenths) - tenths).abs() <= 150
}

fn texts(hits: &[WaterfallHit]) -> BTreeSet<String> {
    hits.iter().map(|hit| text_of(&hit.payload)).collect()
}

fn text_of(payload: &[u8; 10]) -> String {
    let mut hash = NoHash;
    decode_message(payload, &mut hash).unwrap_or_else(|err| panic!("{payload:?}: {err}")).as_str().to_string()
}
