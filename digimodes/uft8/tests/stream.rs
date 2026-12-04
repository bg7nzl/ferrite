//! Streaming receiver: slot size, the original synthetic spectrum, and 24 kHz audio.

use std::collections::BTreeSet;

use uft8::{decode_message, encode_message, encode_tones, NoHash, StreamHit, StreamReceiver, BINS, COSTAS, GRAY, SLOT_BUDGET, STREAM_BYTES};

/// ft8-stream's published payload. The low 3 bits are already clear.
const PAYLOAD: [u8; 10] = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0xa8];

const FS: f64 = 24_000.0;
const CHUNK: usize = 192;
const SYMBOL: f64 = 0.16;

#[test]
fn receiver_fits_the_decoder_slot() {
    let n = core::mem::size_of::<StreamReceiver>();
    assert_eq!(n, STREAM_BYTES);
    assert!(n <= SLOT_BUDGET, "StreamReceiver is {n} bytes, budget {SLOT_BUDGET}");
    assert_eq!(SLOT_BUDGET, 13 * 1024);
    eprintln!("size_of::<StreamReceiver>() = {n}");
}

#[test]
fn synthetic_spectrum_decodes_once() {
    let mut tones = [0u8; 79];
    encode_tones(&PAYLOAD, &mut tones);

    let mut rx = StreamReceiver::new();
    rx.set_threshold(200);
    rx.set_search_until(20);
    rx.set_min_bin(0);
    rx.set_max_iters(20);

    let mut hits = Vec::new();
    for row_index in 0..180 {
        let mut row = [20u8; BINS];
        if (4..162).contains(&row_index) {
            let symbol = (row_index - 4) / 2;
            let tone = tones[symbol];
            row[100 + usize::from(tone)] = 100;
        }
        rx.feed_spectrum(&row, |hit| hits.push(hit));
    }

    assert_eq!(hits.len(), 1, "dedup should collapse adjacent hops: {hits:?}");
    assert_eq!(hits[0].payload, PAYLOAD);
    assert_eq!(hits[0].bin, 100);
    assert!((2..=8).contains(&hits[0].start_row), "start {}", hits[0].start_row);

    // A second slot must be allowed to emit the same payload again.
    rx.reset_in_place();
    let mut again = Vec::new();
    for row_index in 0..180 {
        let mut row = [20u8; BINS];
        if (4..162).contains(&row_index) {
            let symbol = (row_index - 4) / 2;
            row[100 + usize::from(tones[symbol])] = 100;
        }
        rx.feed_spectrum(&row, |hit| again.push(hit));
    }
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].payload, PAYLOAD);
}

/// Tone `t` on the air at `7 - t` is an LSB flip. It decodes only with `set_invert_tones(true)`.
#[test]
fn inverted_spectrum_decodes_when_tones_are_flipped() {
    let mut tones = [0u8; 79];
    encode_tones(&PAYLOAD, &mut tones);
    let mut flipped = tones;
    for tone in &mut flipped {
        *tone = 7 - *tone;
    }

    let decode = |rows: &[u8; 79], invert: bool| {
        let mut rx = StreamReceiver::new();
        rx.set_threshold(200);
        rx.set_search_until(20);
        rx.set_min_bin(0);
        rx.set_max_iters(20);
        rx.set_invert_tones(invert);
        let mut hits = Vec::new();
        for row_index in 0..180 {
            let mut row = [20u8; BINS];
            if (4..162).contains(&row_index) {
                let symbol = (row_index - 4) / 2;
                row[100 + usize::from(rows[symbol])] = 100;
            }
            rx.feed_spectrum(&row, |hit| hits.push(hit));
        }
        hits
    };

    let hits = decode(&flipped, true);
    assert_eq!(hits.len(), 1, "inverted: {hits:?}");
    assert_eq!(hits[0].payload, PAYLOAD);
    assert!(decode(&flipped, false).is_empty(), "upright receiver must reject the flipped tones");
    assert!(decode(&tones, true).is_empty(), "invert must reject a normal USB signal");
}

#[test]
fn inverted_audio_candidates_decode_outside_the_receiver() {
    static CANDS: std::sync::Mutex<Vec<uft8::Ft8StreamCand>> = std::sync::Mutex::new(Vec::new());
    fn push_cand(cand: &uft8::Ft8StreamCand) -> bool {
        CANDS.lock().unwrap().push(*cand);
        true
    }

    let text = "CQ DX BG7NZL OL63";
    let mut station = Station::new(text, 1_200.0, 0.4, 2_000.0);
    for tone in &mut station.tones {
        *tone = 7 - *tone;
    }
    let pcm = synthesize(std::slice::from_ref(&station), None, 13.5);
    let mut rx = StreamReceiver::new();
    rx.init_in_place();
    rx.set_invert_tones(true);
    CANDS.lock().unwrap().clear();
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_cand);
    }
    let cands = std::mem::take(&mut *CANDS.lock().unwrap());
    assert!(!cands.is_empty(), "no candidate");
    let mut ldpc = uft8::Ldpc::new();
    let payload = cands.iter().find_map(|cand| uft8::decode_stream_cand(&mut ldpc, cand, 20));
    let payload = payload.expect("ldpc");
    assert_eq!(text_of(&payload), text);
}

#[test]
fn candidate_queue_backpressure_keeps_simultaneous_stations() {
    static QUEUE: std::sync::Mutex<Vec<uft8::Ft8StreamCand>> = std::sync::Mutex::new(Vec::new());
    fn push_depth_two(cand: &uft8::Ft8StreamCand) -> bool {
        let mut q = QUEUE.lock().unwrap();
        if q.len() >= 2 {
            return false;
        }
        q.push(*cand);
        true
    }

    // Six stations all starting at t = 0.48 s reach symbol 71 on the exact same hop, while the
    // channel between DSP and UI holds at most 2 candidates at once.
    let stations = [
        Station::new("CQ BG7NZL OL63", 400.0, 0.48, 800.0),
        Station::new("K1ABC W1AW FN42", 750.0, 0.48, 1_000.0),
        Station::new("JA1XYZ W6ABC PM95", 1_100.0, 0.48, 1_200.0),
        Station::new("CQ DX BG7NZL OL63", 1_450.0, 0.48, 2_500.0),
        Station::new("VK2DEF ZL1GHI QF56", 1_800.0, 0.48, 1_500.0),
        Station::new("DL1AAA F5BBB JN48", 2_150.0, 0.48, 1_800.0),
    ];
    let pcm = synthesize(&stations, Some(10.0), 14.0);
    let mut rx = StreamReceiver::new();
    rx.init_in_place();
    QUEUE.lock().unwrap().clear();

    let mut ldpc = uft8::Ldpc::new();
    let mut got = BTreeSet::new();
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k_candidates(chunk, push_depth_two);
        let drained = std::mem::take(&mut *QUEUE.lock().unwrap());
        for cand in &drained {
            if let Some(payload) = uft8::decode_stream_cand(&mut ldpc, cand, 20) {
                got.insert(text_of(&payload));
            }
        }
    }
    let want: BTreeSet<String> = stations.iter().map(|s| s.text.clone()).collect();
    assert_eq!(got, want, "depth-2 queue dropped simultaneous stations: got {got:?}");
}

#[test]
fn push_24k_decodes_cq_dx() {
    let text = "CQ DX BG7NZL OL63";
    let station = Station::new(text, 1_200.0, 0.4, 2_000.0);
    // Noiseless: the 75 dB floor cap keeps Hann sidelobes from filling the track pool.
    let clean = synthesize(std::slice::from_ref(&station), None, 14.0);
    let hits = decode_24k(&clean);
    assert_eq!(texts(&hits), BTreeSet::from([text.to_string()]), "noiseless {hits:?}");
    assert_eq!(hits.len(), 1, "noiseless duplicate: {hits:?}");
    assert!((hits[0].bin as i32 - 192).abs() <= 1, "noiseless bin {}", hits[0].bin);
    assert!(hits[0].snr_db > 0, "noiseless reported {} dB", hits[0].snr_db);

    let pcm = synthesize(std::slice::from_ref(&station), Some(12.0), 14.0);
    let hits = decode_24k(&pcm);
    assert_eq!(texts(&hits), BTreeSet::from([text.to_string()]), "+12 dB {hits:?}");
    assert_eq!(hits.len(), 1, "duplicate emission: {hits:?}");
    assert!((hits[0].bin as i32 - 192).abs() <= 1, "bin {}", hits[0].bin);
    assert!(hits[0].snr_db > 0, "strong tone reported {} dB", hits[0].snr_db);
}

#[test]
fn push_24k_three_stations_no_duplicates() {
    // Starts at 0.3 s, 0.8 s and 1.2 s: the later two arrive after early-slot noise has locked tracks.
    let stations = [
        Station::new("CQ DX BG7NZL OL63", 600.0, 0.3, 2_000.0),
        Station::new("CQ BG7NZL OL63", 1_350.0, 0.8, 2_000.0),
        Station::new("K1ABC BG7NZL FN42", 2_100.0, 1.2, 2_000.0),
    ];
    let pcm = synthesize(&stations, Some(6.0), 15.0);
    let hits = decode_24k(&pcm);
    let got = texts(&hits);
    let want: BTreeSet<String> = stations.iter().map(|station| station.text.clone()).collect();
    assert_eq!(got, want, "{hits:?}");
    assert_eq!(hits.len(), want.len(), "duplicate payloads: {hits:?}");
    for hit in &hits {
        let text = text_of(&hit.payload);
        let bin = match text.as_str() {
            "CQ DX BG7NZL OL63" => 96,
            "CQ BG7NZL OL63" => 216,
            "K1ABC BG7NZL FN42" => 336,
            other => panic!("unexpected {other}"),
        };
        assert!((hit.bin as i32 - bin).abs() <= 1, "{text} bin {}", hit.bin);
    }
}

#[test]
fn push_24k_weak_signals() {
    // 2.5 kHz reference, noise band-limited to ~2.6 kHz. One default receiver for every level.
    // −18 dB does not decode at this threshold (tried 36 and 40); −17 dB does.
    for snr in [-12.0_f64, -15.0, -16.0, -17.0] {
        let hits = decode_weak(snr);
        assert_eq!(hits.len(), 1, "SNR {snr} dB: {hits:?}");
        assert_eq!(text_of(&hits[0].payload), "CQ DX BG7NZL OL63");
        assert!((hits[0].bin as i32 - 192).abs() <= 1, "SNR {snr} bin {}", hits[0].bin);
        eprintln!("weak {snr} dB reported {} dB (sync {})", hits[0].snr_db, hits[0].sync_score);
    }
}

#[test]
fn push_24k_half_bin() {
    // 1,503.125 Hz is halfway between bins 240 and 241. The track stores that as bin 240, freq_sub 1.
    let text = "CQ DX BG7NZL OL63";
    for snr in [None, Some(-12.0)] {
        let station = Station::new(text, 1_503.125, 0.4, 1_000.0);
        let pcm = synthesize(std::slice::from_ref(&station), snr, 14.0);
        let hits = decode_24k(&pcm);
        assert_eq!(hits.len(), 1, "SNR {snr:?}: {hits:?}");
        assert_eq!(text_of(&hits[0].payload), text);
        let tenths = i32::from(hits[0].freq_hz_tenths());
        assert!((tenths - 15_031).abs() <= 20, "SNR {snr:?} freq tenths {tenths} bin {} sub {}", hits[0].bin, hits[0].freq_sub);
    }
}

#[test]
fn early_dt_decodes_strong_stations() {
    // Capture opens at the UTC slot. DT 0 is the nominal +0.5 s audio start.
    // A non-negative start used to ignore a Costas that began before hop 0, so DT ≤ −0.7 s
    // decoded nothing: one strong station, or a whole crowded slot together.
    for dt in [-1.2_f64, -0.7, 0.0, 2.0] {
        let station = Station::new("CQ DX BG7NZL OL63", 1_200.0, 0.5 + dt, 2_000.0);
        let hits = decode_24k(&synthesize(std::slice::from_ref(&station), None, 17.0));
        assert_eq!(hits.len(), 1, "DT {dt}: {hits:?}");
        assert_eq!(text_of(&hits[0].payload), "CQ DX BG7NZL OL63");
    }
    let plan = [
        ("CQ DX BG7NZL OL63", 400.0),
        ("CQ BG7NZL OL63", 700.0),
        ("K1ABC W1AW FN42", 1000.0),
        ("JA1XYZ W6ABC PM95", 1300.0),
        ("VK2DEF ZL1GHI QF56", 1600.0),
        ("DL1AAA F5BBB JN48", 1900.0),
        ("K1ABC BG7NZL FN42", 2100.0),
        ("W1AW K1ABC FN42", 2350.0),
    ];
    let stations: Vec<Station> = plan.iter().map(|(text, hz)| Station::new(text, *hz, 0.5 - 1.2, 2_000.0)).collect();
    let got = texts(&decode_24k(&synthesize(&stations, None, 17.0)));
    let want: BTreeSet<String> = plan.iter().map(|(text, _)| (*text).to_string()).collect();
    assert_eq!(got, want);
}

#[test]
fn pure_noise_decodes_nothing() {
    let mut pcm = vec![0.0; (15.0 * FS) as usize];
    add_awgn(&mut pcm, 2_000.0, 0.0, 0xA11CE);
    let samples = pcm_i16(&pcm);
    let hits = decode_24k(&samples);
    assert!(hits.is_empty(), "false decode: {hits:?}");
}

fn decode_weak(snr_db: f64) -> Vec<StreamHit> {
    let stations = [Station::new("CQ DX BG7NZL OL63", 1_200.0, 0.4, 1_000.0)];
    let pcm = synthesize(&stations, Some(snr_db), 14.0);
    decode_24k(&pcm)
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
        encode_tones(&payload, &mut tones);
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

fn decode_24k(pcm: &[i16]) -> Vec<StreamHit> {
    let mut rx = StreamReceiver::new();
    rx.init_in_place();
    let mut hits = Vec::new();
    for chunk in pcm.chunks(CHUNK) {
        rx.push_24k(chunk, |hit| hits.push(hit));
    }
    hits
}

fn texts(hits: &[StreamHit]) -> BTreeSet<String> {
    hits.iter().map(|hit| text_of(&hit.payload)).collect()
}

fn text_of(payload: &[u8; 10]) -> String {
    let mut hash = NoHash;
    decode_message(payload, &mut hash).unwrap_or_else(|err| panic!("{payload:?}: {err}")).as_str().to_string()
}

#[test]
fn gray_and_costas_are_the_shared_tables() {
    assert_eq!(COSTAS, [3, 1, 4, 0, 6, 5, 2]);
    assert_eq!(GRAY, [0, 1, 3, 2, 5, 6, 4, 7]);
}
