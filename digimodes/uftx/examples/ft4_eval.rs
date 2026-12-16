//! Host evaluation for the streaming FT4 receiver: fixed frequency vs a linear chirp.
//!
//! A single synthetic station is fed through [`uftx::Ft4Receiver`] (DSP only) and the
//! candidates are decoded with [`uftx::Ft4Decoder`] on this thread, the same split as the radio.
//! The fixed run uses no initial slope; the chirp run uses 60 Hz/s with the matching configured
//! initial slope. Two more runs configure ±20 Hz/s away from the true slope (the RS-44 case where
//! the other station does not correct its uplink Doppler). Every SNR point averages [`SEEDS`]
//! independent noise draws.
//! Pure-noise slots report the CRC-valid false-alarm rate. Nothing here changes a threshold or a
//! gate; it only measures the receiver as built.

use std::sync::Mutex;

use uftx::ft4::{encode_tones, FT4_NN};
use uftx::{
    decode_message, encode_message, Ft4Decoder, Ft4Hit, Ft4Receiver, Ft4StreamCand, NoHash,
    STREAM_BYTES, WATERFALL_BYTES,
};

const FS: f64 = 24_000.0;
const CHUNK: usize = 192;
const SYMBOL: f64 = 0.048;
const SPACING: f64 = 20.833_333_333;
const CENTER_HZ: u16 = 1_500;
const AMP: f64 = 2_000.0;
const START: f64 = 2.0;
const CAPTURE: f64 = 7.5;
const THRESHOLD: i16 = 82;
const TEXT: &str = "CQ DX BG7NZL OL63";
const SEEDS: usize = 24;
const NOISE_SLOTS: usize = 48;
const SNRS: [f64; 9] = [-4.0, -5.0, -6.0, -7.0, -8.0, -9.0, -10.0, -11.0, -12.0];

static CANDS: Mutex<Vec<Ft4StreamCand>> = Mutex::new(Vec::new());

fn push_cand(cand: &Ft4StreamCand) -> bool {
    CANDS.lock().unwrap().push(*cand);
    true
}

struct Slot {
    hits: Vec<Ft4Hit>,
    candidates: usize,
    admissions: u32,
    max_active: u8,
}

fn decode_slot(pcm: &[i16], slope_c_hz_s: i16, unknown_slope: bool) -> Slot {
    let mut rx = Ft4Receiver::new();
    rx.init_in_place();
    rx.set_center_hz(CENTER_HZ);
    rx.set_threshold(THRESHOLD);
    rx.set_initial_slope_c_hz_s(slope_c_hz_s);
    rx.set_unknown_slope(unknown_slope);
    CANDS.lock().unwrap().clear();
    let mut max_active = 0u8;
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_cand);
        max_active = max_active.max(rx.active_tracks());
    }
    let cands = std::mem::take(&mut *CANDS.lock().unwrap());
    let mut decoder = Ft4Decoder::new();
    let seq = rx.seq();
    let hits = cands
        .iter()
        .filter_map(|cand| decoder.decode(cand, 20).filter(|hit| rx.remember_payload(seq, &hit.payload)))
        .collect();
    Slot { hits, candidates: cands.len(), admissions: rx.admissions(), max_active }
}

struct Station {
    hz: f64,
    slope_hz_s: f64,
    start: f64,
    amp: f64,
    tones: [u8; FT4_NN],
    phase: f64,
}

impl Station {
    fn new(slope_hz_s: f64) -> Self {
        let mut hash = NoHash;
        let payload = encode_message(TEXT, &mut hash).unwrap_or_else(|err| panic!("{TEXT}: {err}"));
        let mut tones = [0u8; FT4_NN];
        encode_tones(&payload, &mut tones);
        Self { hz: 1_200.0, slope_hz_s, start: START, amp: AMP, tones, phase: 0.0 }
    }
}

fn synthesize(station: &Station, snr_db: Option<f64>, seed: u64) -> Vec<i16> {
    let mut station = Station {
        hz: station.hz,
        slope_hz_s: station.slope_hz_s,
        start: station.start,
        amp: station.amp,
        tones: station.tones,
        phase: 0.0,
    };
    let n = (CAPTURE * FS) as usize;
    let mut pcm = vec![0.0; n];
    for (i, sample) in pcm.iter_mut().enumerate() {
        let t = i as f64 / FS;
        let rel = t - station.start;
        if rel < 0.0 || rel >= FT4_NN as f64 * SYMBOL {
            continue;
        }
        let symbol = (rel / SYMBOL) as usize;
        let freq = station.hz + station.slope_hz_s * rel + f64::from(station.tones[symbol]) * SPACING;
        station.phase += 2.0 * std::f64::consts::PI * freq / FS;
        *sample = station.amp * station.phase.sin();
    }
    if let Some(snr) = snr_db {
        add_awgn(&mut pcm, station.amp, snr, seed);
    }
    pcm_i16(&pcm)
}

fn noise_slot(seed: u64) -> Vec<i16> {
    let mut pcm = vec![0.0; (CAPTURE * FS) as usize];
    add_awgn(&mut pcm, AMP, 0.0, seed);
    pcm_i16(&pcm)
}

/// `None` for a CRC-valid payload that `message` cannot unpack (counted as spurious, not fatal).
fn text_of(payload: &[u8; 10]) -> Option<String> {
    let mut hash = NoHash;
    decode_message(payload, &mut hash).ok().map(|buf| buf.as_str().to_string())
}

fn ratio(hit: u32, n: u32) -> String {
    if n == 0 {
        "0/0".to_string()
    } else {
        format!("{hit}/{n} ({:.0}%)", 100.0 * f64::from(hit) / f64::from(n))
    }
}

/// Lowest tested SNR at which at least half of `SEEDS` decoded. `None` when even the best SNR
/// does not reach 50%.
fn half_point(rows: &[(f64, usize)]) -> Option<f64> {
    let mut crossing = None;
    for &(snr, ok) in rows {
        if ok * 2 >= SEEDS {
            crossing = Some(snr);
        }
    }
    crossing
}

fn run_mode(name: &str, station: &Station, slope_c_hz_s: i16, unknown_slope: bool) -> Vec<(f64, usize)> {
    let mut rows = Vec::new();
    for &snr in &SNRS {
        let mut ok = 0usize;
        let mut spurious = 0usize;
        let mut candidates = 0usize;
        for seed_index in 0..SEEDS {
            let seed = 0x9E37_79B9_7F4A_7C15u64
                .wrapping_mul(seed_index as u64 + 1)
                .wrapping_add(snr.to_bits())
                ^ 0x5DEE_CE66;
            let pcm = synthesize(station, Some(snr), seed);
            let slot = decode_slot(&pcm, slope_c_hz_s, unknown_slope);
            candidates += slot.candidates;
            // A CRC-valid payload that `message` cannot unpack is spurious, not a panic.
            let texts: Vec<Option<String>> = slot.hits.iter().map(|hit| text_of(&hit.payload)).collect();
            if texts.iter().any(|text| text.as_deref() == Some(TEXT)) {
                ok += 1;
            }
            spurious += texts.iter().filter(|text| text.as_deref() != Some(TEXT)).count();
        }
        rows.push((snr, ok));
        println!(
            "| {name} | {snr:.0} | {} | {spurious} | {:.1} |",
            ratio(ok as u32, SEEDS as u32),
            candidates as f64 / SEEDS as f64,
        );
    }
    rows
}

fn print_half_point(name: &str, rows: &[(f64, usize)]) {
    match half_point(rows) {
        Some(snr) => println!("{name} 50% threshold: {snr:.0} dB"),
        None => println!("{name} 50% threshold: above {:.0} dB", SNRS[0]),
    }
}

fn main() {
    println!("# uftx FT4 streaming evaluation");
    println!(
        "Ft4Receiver {} B; STREAM_BYTES {STREAM_BYTES} B; WATERFALL_BYTES {WATERFALL_BYTES} B",
        core::mem::size_of::<Ft4Receiver>()
    );
    println!(
        "one station, tone-0 at 1_200.0 Hz, frame start {START:.1} s, capture {CAPTURE:.1} s, {SEEDS} seeds per SNR, threshold {THRESHOLD}"
    );

    let fixed = Station::new(0.0);
    let chirp = Station::new(60.0);
    let unknown = Station::new(15.0);

    println!();
    println!("| mode | SNR dB | decoded | spurious CRC-valid | candidates / slot |");
    println!("|---|---:|---:|---:|---:|");
    let fixed_rows = run_mode("fixed", &fixed, 0, false);
    let chirp_rows = run_mode("chirp 60 Hz/s", &chirp, 6_000, false);
    let unknown_rows = run_mode("unknown 15 Hz/s", &unknown, 0, true);
    // The RS-44 residual case: the configured slope is 20 Hz/s away from the true 60 Hz/s. The
    // block-2 estimate acquires it and data block 1 loses only the mis-read tail as erasures.
    let residual_high = run_mode("chirp 60, init +20 Hz/s", &chirp, 8_000, false);
    let residual_low = run_mode("chirp 60, init -20 Hz/s", &chirp, 4_000, false);

    println!();
    print_half_point("fixed", &fixed_rows);
    print_half_point("chirp 60 Hz/s", &chirp_rows);
    print_half_point("unknown 15 Hz/s", &unknown_rows);
    print_half_point("chirp 60, init +20 Hz/s", &residual_high);
    print_half_point("chirp 60, init -20 Hz/s", &residual_low);

    let mut false_hits = 0usize;
    let mut candidates = 0usize;
    let mut admissions = 0u32;
    let mut max_active = 0u8;
    let mut max_candidates = 0usize;
    let mut max_admissions = 0u32;
    for slot_index in 0..NOISE_SLOTS {
        let seed = 0xA11CE_u64 + slot_index as u64;
        let slot = decode_slot(&noise_slot(seed), 0, false);
        false_hits += slot.hits.len();
        candidates += slot.candidates;
        admissions += slot.admissions;
        max_active = max_active.max(slot.max_active);
        max_candidates = max_candidates.max(slot.candidates);
        max_admissions = max_admissions.max(slot.admissions);
    }
    println!();
    println!(
        "pure noise: {NOISE_SLOTS} seeds (0xA11CE + i, the 2a review family), {false_hits} CRC-valid false decodes"
    );
    println!(
        "  per slot: candidates avg {:.1}, max {max_candidates}; admissions avg {:.1}, max {max_admissions}; max_active {max_active}",
        candidates as f64 / NOISE_SLOTS as f64,
        f64::from(admissions) / NOISE_SLOTS as f64,
    );

    // The 8 / 12 / 8 numbers above are seed-specific, not hard bounds. Scan several seed families
    // and print the whole distribution so the report can state what the receiver actually does.
    println!();
    println!("| noise family | slots | worst active/adm/cand | over 8/12/8 | CRC-valid |");
    println!("|---|---:|---:|---:|---:|");
    let families: [(u64, usize); 4] = [(0x0, 250), (0xA11CE, 250), (0x5EED, 250), (0x1234, 250)];
    let mut all_false = 0usize;
    for (base, n) in families {
        let mut false_hits = 0usize;
        let mut over = [0usize; 3];
        let mut worst = [0u32; 3];
        for i in 0..n {
            let slot = decode_slot(&noise_slot(base.wrapping_add(i as u64)), 0, false);
            false_hits += slot.hits.len();
            worst[0] = worst[0].max(u32::from(slot.max_active));
            worst[1] = worst[1].max(slot.admissions);
            worst[2] = worst[2].max(slot.candidates as u32);
            over[0] += usize::from(slot.max_active > 8);
            over[1] += usize::from(slot.admissions > 12);
            over[2] += usize::from(slot.candidates > 8);
        }
        all_false += false_hits;
        println!(
            "| {base:#x} + i | {n} | {}/{}/{} | {}/{}/{} | {false_hits} |",
            worst[0], worst[1], worst[2], over[0], over[1], over[2]
        );
    }
    println!("all families: {all_false} CRC-valid false decodes over 1000 slots");
}

fn pcm_i16(pcm: &[f64]) -> Vec<i16> {
    pcm.iter()
        .map(|sample| sample.round().clamp(-32_768.0, 32_767.0) as i16)
        .collect()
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
