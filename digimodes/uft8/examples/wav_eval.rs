//! Host evaluation for the on-device FT8 receivers.
//!
//! Reads the 69 WebSDR recordings from `ft8_lib`'s test tree (never copied into this repo),
//! resamples them to 24 kHz, and compares `ft8_lib`, [`uft8::StreamReceiver`] and
//! [`uft8::WaterfallReceiver`] on the same ground truth. A second mode draws random off-grid
//! AWGN trials. Device sources are not modified; this file is a Cargo example (`std` allowed).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use uft8::{
    decode_message, encode_message, encode_tones, CallHashTable, NoHash, StreamReceiver, WaterfallMode,
    WaterfallReceiver, STREAM_BYTES, WATERFALL_BYTES,
};

const WAV_ROOT: &str = "/home/ubuntu/bt9000/ft8d/ft8_lib/test/wav";
const FT8_ROOT: &str = "/home/ubuntu/bt9000/ft8d/ft8_lib";
const REF_BIN: &str = "/tmp/ft8_lib_decode_ref";

const FS: f64 = 24_000.0;
const SYMBOL: f64 = 0.16;
const SLOT_SAMPLES: usize = 360_000;
const AWGN_TRIALS: u32 = 40;
const NOISE_SLOTS: u32 = 20;
const CARRIER_AMP: f64 = 500.0;
const CQ: &str = "CQ DX BG7NZL OL63";

const SNR_NAMES: [&str; 5] = [
    ">= 0 dB",
    "-10..=-1 dB",
    "-15..=-11 dB",
    "-18..=-16 dB",
    "<= -19 dB",
];
const DT_NAMES: [&str; 3] = ["< 0.0 s", "0.0..=1.5 s", "> 1.5 s"];
const OCC_NAMES: [&str; 3] = ["sparse < 15 msgs", "mid 15..=24 msgs", "crowded >= 25 msgs"];

fn main() {
    matcher_self_check();
    let (run_wav, run_awgn) = parse_args();
    println!("# uft8 host evaluation");
    println!("StreamReceiver {STREAM_BYTES} B, WaterfallReceiver {WATERFALL_BYTES} B");
    if run_wav {
        run_wav_suite();
    }
    if run_awgn {
        run_awgn_suite();
    }
}

fn parse_args() -> (bool, bool) {
    let mut wav = false;
    let mut awgn = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--wav-only" => wav = true,
            "--awgn-only" => awgn = true,
            "--help" | "-h" => {
                println!("usage: wav_eval [--wav-only | --awgn-only]");
                println!("default: 69 WebSDR recordings, then the off-grid AWGN curve");
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    (wav || !awgn, awgn || !wav)
}

// --- ground-truth text -------------------------------------------------------

fn normalize_message(raw: &str) -> String {
    let stripped = strip_ap(raw.trim());
    let mut out = String::with_capacity(stripped.len());
    let mut pending_space = false;
    for ch in stripped.chars() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    out
}

/// Drop a trailing WSJT-X a-priori marker (`? a1`, `? a2`, ...).
fn strip_ap(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut i = bytes.len();
    while i > 0 && bytes[i - 1].is_ascii_digit() {
        i -= 1;
    }
    if i == bytes.len() || i < 3 || bytes[i - 1] != b'a' {
        return raw;
    }
    let mut j = i - 1;
    if j == 0 || bytes[j - 1] != b' ' {
        return raw;
    }
    j -= 1;
    if j == 0 || bytes[j - 1] != b'?' {
        return raw;
    }
    j -= 1;
    if j > 0 && !bytes[j - 1].is_ascii_whitespace() {
        return raw;
    }
    raw[..j].trim_end()
}

fn is_hash_token(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() >= 3 && b[0] == b'<' && b[b.len() - 1] == b'>' && b[1..b.len() - 1].iter().all(|c| *c != b'<' && *c != b'>')
}

fn tokens_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    (a == "<...>" && is_hash_token(b)) || (b == "<...>" && is_hash_token(a))
}

fn messages_match(a: &str, b: &str) -> bool {
    let ta: Vec<&str> = a.split(' ').filter(|s| !s.is_empty()).collect();
    let tb: Vec<&str> = b.split(' ').filter(|s| !s.is_empty()).collect();
    ta.len() == tb.len() && ta.iter().zip(tb.iter()).all(|(x, y)| tokens_match(x, y))
}

fn matcher_self_check() {
    assert_eq!(normalize_message("  CQ   BG7NZL   OL63  "), "CQ BG7NZL OL63");
    assert_eq!(
        normalize_message("CQ IW9CTR JM77                      ? a1"),
        "CQ IW9CTR JM77"
    );
    assert!(messages_match("<...> YP4XMAS", "<DF6WZ> YP4XMAS"));
    assert!(!messages_match("<DF6WZ> YP4XMAS", "<W1AW> YP4XMAS"));
    assert!(messages_match("CQ BG7NZL OL63", "CQ BG7NZL OL63"));
    assert!(!messages_match("CQ BG7NZL OL63", "CQ BG7NZL OL64"));
    assert!(messages_match("<...>", "<K1ABC>"));
    assert!(!messages_match("<...>", "K1ABC"));
}

struct Msg<'a> {
    text: &'a str,
    freq: f64,
}

/// Exact token matches first, then `<...>` wildcards. Each side is used at most once.
/// Closest ground-truth frequency wins when several lines match.
fn assign(gts: &[Msg<'_>], decs: &[Msg<'_>]) -> (Vec<Option<usize>>, Vec<bool>) {
    let mut partner = vec![None; gts.len()];
    let mut used = vec![false; decs.len()];
    claim(&mut partner, &mut used, gts, decs, true);
    claim(&mut partner, &mut used, gts, decs, false);
    (partner, used)
}

fn claim(partner: &mut [Option<usize>], used: &mut [bool], gts: &[Msg<'_>], decs: &[Msg<'_>], exact: bool) {
    for (di, dec) in decs.iter().enumerate() {
        if used[di] {
            continue;
        }
        let mut found = None;
        let mut best_df = f64::MAX;
        for (gi, gt) in gts.iter().enumerate() {
            if partner[gi].is_some() {
                continue;
            }
            let ok = if exact {
                dec.text == gt.text
            } else {
                dec.text != gt.text && messages_match(dec.text, gt.text)
            };
            if !ok {
                continue;
            }
            let df = (gt.freq - dec.freq).abs();
            if df < best_df {
                best_df = df;
                found = Some(gi);
            }
        }
        if let Some(gi) = found {
            partner[gi] = Some(di);
            used[di] = true;
        }
    }
}

fn shadow_count(gts: &[GtLine]) -> u32 {
    let mut n = 0u32;
    for (i, later) in gts.iter().enumerate().skip(1) {
        let dup = gts[..i].iter().any(|earlier| earlier.freq == later.freq && messages_match(&earlier.text, &later.text));
        if dup {
            n += 1;
        }
    }
    n
}

// --- resampling --------------------------------------------------------------

struct Bank {
    /// 12 kHz -> 24 kHz, 2:1, cutoff 6 kHz.
    up2: Vec<Vec<f64>>,
    /// 6.4 kHz -> 24 kHz, 15:4, cutoff 3 kHz.
    up15: Vec<Vec<f64>>,
}

fn design_phases(fs_up: f64, cutoff_hz: f64, taps: usize, phases_n: usize) -> Vec<Vec<f64>> {
    assert!(taps.is_multiple_of(phases_n), "tap length must be a multiple of the upsample factor");
    let fc = cutoff_hz / fs_up;
    let mid = (taps - 1) as f64 / 2.0;
    let mut h = vec![0.0; taps];
    for (n, coef) in h.iter_mut().enumerate() {
        let x = n as f64 - mid;
        let sinc = if x.abs() < 1e-15 {
            2.0 * fc
        } else {
            (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
        };
        let window = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * n as f64 / (taps - 1) as f64).cos();
        *coef = sinc * window;
    }
    let per = taps / phases_n;
    let mut phases = vec![vec![0.0; per]; phases_n];
    for (k, coef) in h.iter().copied().enumerate() {
        phases[k % phases_n][k / phases_n] = coef;
    }
    // Each branch sums to 1 so a constant input stays a constant (no imaging of the DC gain).
    for phase in &mut phases {
        let sum: f64 = phase.iter().sum();
        assert!(sum.abs() > 1e-9, "polyphase branch has no DC");
        for coef in phase {
            *coef /= sum;
        }
    }
    phases
}

fn apply_poly(phases: &[Vec<f64>], up: usize, down: usize, input: &[i16]) -> Vec<i16> {
    assert!(up > 0 && down > 0, "ratio");
    assert!(
        input.len().saturating_mul(up).is_multiple_of(down),
        "input length {} is not a multiple of {down}/{up}",
        input.len()
    );
    let out_len = input.len() * up / down;
    let hist_len = phases[0].len();
    let mut hist = vec![0.0; hist_len];
    let mut pos = 0usize;
    let mut out = Vec::with_capacity(out_len);
    let mut n = 0usize;
    for (i, &sample) in input.iter().enumerate() {
        hist[pos] = f64::from(sample);
        pos += 1;
        if pos == hist_len {
            pos = 0;
        }
        while n < out_len && (n * down) / up == i {
            let phase = (n * down) % up;
            let mut acc = 0.0;
            for (j, &coef) in phases[phase].iter().enumerate() {
                let idx = (pos + hist_len - 1 - j) % hist_len;
                acc += coef * hist[idx];
            }
            out.push(quantize(acc));
            n += 1;
        }
    }
    assert_eq!(out.len(), out_len, "polyphase stopped early");
    out
}

fn quantize(x: f64) -> i16 {
    let r = x.round();
    if r >= 32_767.0 {
        32_767
    } else if r <= -32_768.0 {
        -32_768
    } else {
        r as i16
    }
}

fn bank() -> Bank {
    Bank {
        up2: design_phases(24_000.0, 6_000.0, 128, 2),
        up15: design_phases(96_000.0, 3_000.0, 960, 15),
    }
}

fn to_24k(bank: &Bank, pcm: &[i16], rate: u32) -> Vec<i16> {
    match rate {
        12_000 => apply_poly(&bank.up2, 2, 1, pcm),
        6_400 => apply_poly(&bank.up15, 15, 4, pcm),
        other => panic!("unsupported sample rate {other}"),
    }
}

fn resampler_self_check(bank: &Bank) {
    check_dc(&bank.up2, 2, 1, "12 kHz -> 24 kHz");
    check_dc(&bank.up15, 15, 4, "6.4 kHz -> 24 kHz");
    check_sine(&bank.up2, 2, 1, 12_000, "12 kHz -> 24 kHz");
    check_sine(&bank.up15, 15, 4, 6_400, "6.4 kHz -> 24 kHz");
    println!("resampler: 12 kHz->24 kHz (2:1, 128-tap, cutoff 6 kHz) and 6.4 kHz->24 kHz (15:4, 960-tap, cutoff 3 kHz) DC and 1.5 kHz sine within 3%");
}

fn check_dc(phases: &[Vec<f64>], up: usize, down: usize, label: &str) {
    let input = vec![10_000i16; 4_000];
    let out = apply_poly(phases, up, down, &input);
    let skip = (phases[0].len() * up).min(out.len() / 2);
    let tail = &out[skip..];
    let mean = tail.iter().map(|s| f64::from(*s)).sum::<f64>() / tail.len() as f64;
    let min = tail.iter().copied().min().unwrap_or(0);
    let max = tail.iter().copied().max().unwrap_or(0);
    assert!(
        (mean - 10_000.0).abs() < 30.0 && (i32::from(min) - 10_000).abs() < 80 && (i32::from(max) - 10_000).abs() < 80,
        "{label} DC mean {mean:.2} min {min} max {max}"
    );
}

fn check_sine(phases: &[Vec<f64>], up: usize, down: usize, rate: usize, label: &str) {
    let n = rate; // one second, and a multiple of `down` for both 12 kHz and 6.4 kHz
    assert!(n.is_multiple_of(down), "{label} sine length");
    let input = tone(rate, 1_500.0, 8_000.0, n);
    let out = apply_poly(phases, up, down, &input);
    let in_rms = rms(&input[n / 4..3 * n / 4]);
    let a = out.len() / 4;
    let b = 3 * out.len() / 4;
    let out_rms = rms(&out[a..b]);
    let ratio = out_rms / in_rms;
    assert!((0.97..=1.03).contains(&ratio), "{label} 1.5 kHz RMS ratio {ratio:.4}");
}

fn tone(rate: usize, hz: f64, amp: f64, n: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let y = amp * (2.0 * std::f64::consts::PI * hz * i as f64 / rate as f64).sin();
        out.push(quantize(y));
    }
    out
}

fn rms(x: &[i16]) -> f64 {
    let mut acc = 0.0;
    for &s in x {
        let v = f64::from(s);
        acc += v * v;
    }
    (acc / x.len() as f64).sqrt()
}

// --- files -------------------------------------------------------------------

struct Job {
    wav: PathBuf,
    txt: PathBuf,
    group: String,
    number: u32,
    name: String,
}

fn collect_jobs(root: &Path) -> Vec<Job> {
    let mut jobs = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let rd = std::fs::read_dir(&dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display()));
        for ent in rd {
            let path = ent.unwrap_or_else(|err| panic!("{err}")).path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "wav") {
                jobs.push(Job::from_wav(path));
            }
        }
    }
    jobs.sort_by(|a, b| a.group.cmp(&b.group).then(a.number.cmp(&b.number)).then(a.wav.cmp(&b.wav)));
    jobs
}

impl Job {
    fn from_wav(wav: PathBuf) -> Self {
        let stem = wav.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let group = if wav.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()) == Some("20m_busy") {
            "20m_busy".to_string()
        } else if stem.starts_with("191111_") {
            "191111".to_string()
        } else if stem.starts_with("websdr_") {
            "websdr".to_string()
        } else {
            "other".to_string()
        };
        let number = file_number(&stem);
        let txt = wav.with_extension("txt");
        assert!(txt.is_file(), "missing {}", txt.display());
        let name = wav.strip_prefix(WAV_ROOT).unwrap_or(&wav).display().to_string();
        Self { wav, txt, group, number, name }
    }
}

fn file_number(stem: &str) -> u32 {
    let rest = if let Some(rest) = stem.strip_prefix("websdr_test") {
        rest
    } else if let Some(rest) = stem.strip_prefix("test_") {
        rest
    } else if let Some((_, rest)) = stem.split_once('_') {
        rest
    } else {
        stem
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

struct GtLine {
    snr: i32,
    dt: f64,
    freq: i32,
    text: String,
    ref_hz: Option<f64>,
}

fn parse_gt(path: &Path) -> Vec<GtLine> {
    let raw = std::fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let mut lines = Vec::new();
    for (n, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        lines.push(parse_gt_line(line).unwrap_or_else(|| panic!("{}:{}: {line}", path.display(), n + 1)));
    }
    lines
}

fn parse_gt_line(line: &str) -> Option<GtLine> {
    let (meta, msg) = line.split_once('~')?;
    let mut parts = meta.split_whitespace();
    let _time = parts.next()?;
    let snr = parts.next()?.parse().ok()?;
    let dt = parts.next()?.parse().ok()?;
    let freq = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(GtLine { snr, dt, freq, text: normalize_message(msg), ref_hz: None })
}

fn read_wav(path: &Path) -> (u32, Vec<i16>) {
    let bytes = std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    assert!(bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE", "{}", path.display());
    let mut off = 12usize;
    let mut rate = None;
    let mut pcm = None;
    while off + 8 <= bytes.len() {
        let id = &bytes[off..off + 4];
        let sz = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().expect("size")) as usize;
        let body = off + 8;
        let end = body + sz;
        assert!(end <= bytes.len(), "truncated {}", path.display());
        if id == b"fmt " {
            assert!(sz >= 16, "short fmt");
            let audio_format = u16::from_le_bytes(bytes[body..body + 2].try_into().expect("fmt"));
            let channels = u16::from_le_bytes(bytes[body + 2..body + 4].try_into().expect("ch"));
            let sample_rate = u32::from_le_bytes(bytes[body + 4..body + 8].try_into().expect("rate"));
            let bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().expect("bits"));
            assert_eq!(audio_format, 1, "not PCM {}", path.display());
            assert_eq!(channels, 1, "not mono {}", path.display());
            assert_eq!(bits, 16, "not 16-bit {}", path.display());
            rate = Some(sample_rate);
        } else if id == b"data" {
            let (chunks, _) = bytes[body..end].as_chunks::<2>();
            let mut samples = Vec::with_capacity(chunks.len());
            for chunk in chunks {
                samples.push(i16::from_le_bytes(*chunk));
            }
            pcm = Some(samples);
        }
        off = end + (sz & 1);
    }
    let rate = rate.unwrap_or_else(|| panic!("no fmt {}", path.display()));
    let pcm = pcm.unwrap_or_else(|| panic!("no data {}", path.display()));
    (rate, pcm)
}

// --- C reference -------------------------------------------------------------

struct RefHit {
    freq: f64,
    text: String,
}

fn ensure_reference() -> PathBuf {
    let bin = PathBuf::from(REF_BIN);
    if bin.is_file() {
        return bin;
    }
    let root = Path::new(FT8_ROOT);
    let build = Path::new("/tmp/ft8_lib_build");
    std::fs::create_dir_all(build).expect("tmp");
    let src = std::fs::read_to_string(root.join("demo/decode_ft8.c")).expect("decode_ft8.c");
    let old = "printf(\"%02d%02d%02d %5.0f %4.1f %4.0f ~  %s\\n\",";
    let new = "printf(\"%02d%02d%02d %5.0f %4.1f %8.2f ~  %s\\n\",";
    let patched = src.replacen(old, new, 1);
    assert_ne!(patched, src, "freq printf site not found in decode_ft8.c");
    let patched_path = build.join("decode_ft8.c");
    std::fs::write(&patched_path, patched).expect("write patched decode_ft8.c");
    let mut cmd = Command::new("gcc");
    cmd.current_dir("/tmp")
        .arg("-O3")
        .arg("-std=gnu11")
        .arg(format!("-I{FT8_ROOT}"))
        .arg(&patched_path);
    for rel in [
        "ft8/ldpc.c",
        "ft8/message.c",
        "ft8/text.c",
        "ft8/crc.c",
        "ft8/decode.c",
        "ft8/encode.c",
        "ft8/hashtable.c",
        "ft8/constants.c",
        "fft/kiss_fft.c",
        "fft/kiss_fftr.c",
        "common/monitor.c",
        "common/wave.c",
        "common/audio.c",
    ] {
        cmd.arg(root.join(rel));
    }
    cmd.arg("-lm").arg("-o").arg(&bin);
    let out = cmd.output().unwrap_or_else(|err| panic!("gcc: {err}"));
    if !out.status.success() {
        panic!("gcc failed\n{}", String::from_utf8_lossy(&out.stderr));
    }
    bin
}

fn run_reference(bin: &Path, wav: &Path) -> Vec<RefHit> {
    let out = Command::new(bin).arg(wav).output().unwrap_or_else(|err| panic!("ft8_lib: {err}"));
    if !out.status.success() {
        panic!(
            "ft8_lib {} failed ({})\n{}",
            wav.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    parse_reference(&out.stdout)
}

fn parse_reference(stdout: &[u8]) -> Vec<RefHit> {
    let text = String::from_utf8_lossy(stdout);
    let mut hits = Vec::new();
    for line in text.lines() {
        let Some((meta, msg)) = line.split_once('~') else {
            continue;
        };
        let mut parts = meta.split_whitespace();
        let Some(_time) = parts.next() else { continue };
        let Ok(_snr) = parts.next().unwrap_or("").parse::<f64>() else { continue };
        let Ok(_dt) = parts.next().unwrap_or("").parse::<f64>() else { continue };
        let Ok(freq) = parts.next().unwrap_or("").parse::<f64>() else { continue };
        if parts.next().is_some() {
            continue;
        }
        hits.push(RefHit { freq, text: normalize_message(msg) });
    }
    hits
}

// --- receivers ---------------------------------------------------------------

struct Hit {
    payload: [u8; 10],
    freq_hz: f64,
    text: String,
}

fn label(hits: &mut [Hit], hash: &mut CallHashTable<64>) {
    for hit in hits {
        hit.text = match decode_message(&hit.payload, hash) {
            Ok(buf) => normalize_message(buf.as_str()),
            Err(_) => "ERR".to_string(),
        };
    }
}

fn dedup(hits: Vec<Hit>) -> Vec<Hit> {
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        if out.iter().any(|prev: &Hit| prev.payload == hit.payload) {
            continue;
        }
        out.push(hit);
    }
    out
}

fn run_stream(rx: &mut StreamReceiver, pcm: &[i16]) -> (Vec<Hit>, u128) {
    rx.reset_in_place();
    let mut hits = Vec::new();
    let t0 = cpu_ns();
    rx.push_24k(pcm, |hit| {
        hits.push(Hit {
            payload: hit.payload,
            freq_hz: f64::from(hit.freq_hz_tenths()) / 10.0,
            text: String::new(),
        });
    });
    let elapsed = cpu_ns().saturating_sub(t0);
    (dedup(hits), elapsed)
}

fn hit_from_wf(hit: uft8::WaterfallHit) -> Hit {
    Hit { payload: hit.payload, freq_hz: f64::from(hit.freq_hz_tenths) / 10.0, text: String::new() }
}

fn run_window(rx: &mut WaterfallReceiver, pcm: &[i16], mode: WaterfallMode, center: u16) -> (Vec<Hit>, u128) {
    rx.set_mode(mode);
    rx.set_center_hz(center);
    rx.reset_in_place();
    let t0 = cpu_ns();
    rx.push_24k(pcm);
    let mut hits = Vec::new();
    rx.decode(|hit| hits.push(hit_from_wf(hit)));
    (dedup(hits), cpu_ns().saturating_sub(t0))
}

fn run_triple(rx: &mut WaterfallReceiver, pcm: &[i16]) -> (Vec<Hit>, u128) {
    rx.set_mode(WaterfallMode::Wide);
    let mut hits = Vec::new();
    let t0 = cpu_ns();
    for center in [750u16, 1_450, 2_150] {
        rx.set_center_hz(center);
        rx.reset_in_place();
        rx.push_24k(pcm);
        rx.decode(|hit| hits.push(hit_from_wf(hit)));
    }
    let elapsed = cpu_ns().saturating_sub(t0);
    (dedup(hits), elapsed)
}

fn plain_text(payload: &[u8; 10]) -> String {
    let mut hash = NoHash;
    match decode_message(payload, &mut hash) {
        Ok(buf) => normalize_message(buf.as_str()),
        Err(_) => "ERR".to_string(),
    }
}

// --- population / forensics --------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Acc {
    hit: u32,
    n: u32,
}

impl Acc {
    fn add(&mut self, hit: bool) {
        self.n += 1;
        if hit {
            self.hit += 1;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Pop {
    all: u32,
    stream: u32,
    wide: u32,
    zoom: u32,
    triple: u32,
    busy: u32,
    busy_stream: u32,
    busy_wide: u32,
    busy_zoom: u32,
    busy_triple: u32,
}

fn bump(pop: &mut Pop, freq: i32, busy: bool) {
    pop.all += 1;
    let s = in_stream(freq);
    let w = in_wide(freq);
    let z = in_zoom(freq);
    let t = in_triple(freq);
    if s {
        pop.stream += 1;
    }
    if w {
        pop.wide += 1;
    }
    if z {
        pop.zoom += 1;
    }
    if t {
        pop.triple += 1;
    }
    if busy {
        pop.busy += 1;
        if s {
            pop.busy_stream += 1;
        }
        if w {
            pop.busy_wide += 1;
        }
        if z {
            pop.busy_zoom += 1;
        }
        if t {
            pop.busy_triple += 1;
        }
    }
}

fn bump_all(pop: &mut Pop, gts: &[GtLine], busy: bool) {
    for gt in gts {
        bump(pop, gt.freq, busy);
    }
}

fn bump_hits(pop: &mut Pop, gts: &[GtLine], partner: &[Option<usize>], busy: bool) {
    for (i, gt) in gts.iter().enumerate() {
        if partner[i].is_some() {
            bump(pop, gt.freq, busy);
        }
    }
}

fn in_stream(freq: i32) -> bool {
    (100..=2_450).contains(&freq)
}

fn in_wide(freq: i32) -> bool {
    (1_110..=1_845).contains(&freq)
}

fn in_zoom(freq: i32) -> bool {
    (1_305..=1_645).contains(&freq)
}

/// Tone-0 frequencies whose eight tones sit 10 Hz inside one of the three wide windows.
fn in_triple(freq: i32) -> bool {
    (360..=2_496).contains(&freq)
}

fn spec_offset(freq: f64) -> f64 {
    let rem = freq.rem_euclid(6.25);
    (rem - 3.125).abs()
}

fn folded_offset(freq: f64) -> f64 {
    let rem = freq.rem_euclid(6.25);
    rem.min(6.25 - rem)
}

fn snr_index(snr: i32) -> usize {
    if snr >= 0 {
        0
    } else if (-10..=-1).contains(&snr) {
        1
    } else if (-15..=-11).contains(&snr) {
        2
    } else if (-18..=-16).contains(&snr) {
        3
    } else {
        4
    }
}

fn dt_index(dt: f64) -> usize {
    if dt < 0.0 {
        0
    } else if dt <= 1.5 {
        1
    } else {
        2
    }
}

fn occ_index(n: usize) -> usize {
    if n < 15 {
        0
    } else if n >= 25 {
        2
    } else {
        1
    }
}

#[derive(Clone, Copy, Default)]
struct Side {
    spec_on: Acc,
    spec_mid: Acc,
    fold_on: Acc,
    fold_mid: Acc,
    snr: [Acc; 5],
    dt: [Acc; 3],
    occ: [Acc; 3],
    occ_busy_crowd: Acc,
    occ_other_crowd: Acc,
    frac_spec_on: Acc,
    frac_spec_mid: Acc,
    frac_fold_on: Acc,
    frac_fold_mid: Acc,
    cross: [[Acc; 2]; 5],
}

fn observe(side: &mut Side, gt: &GtLine, hit: bool, messages: usize, busy_dir: bool) {
    let f = f64::from(gt.freq);
    if spec_offset(f) <= 1.5 {
        side.spec_on.add(hit);
    } else {
        side.spec_mid.add(hit);
    }
    let fold_on = folded_offset(f) <= 1.5;
    if fold_on {
        side.fold_on.add(hit);
    } else {
        side.fold_mid.add(hit);
    }
    let snr_i = snr_index(gt.snr);
    side.snr[snr_i].add(hit);
    side.dt[dt_index(gt.dt)].add(hit);
    let occ_i = occ_index(messages);
    side.occ[occ_i].add(hit);
    if occ_i == 2 {
        if busy_dir {
            side.occ_busy_crowd.add(hit);
        } else {
            side.occ_other_crowd.add(hit);
        }
    }
    let fold_col = if fold_on { 0 } else { 1 };
    side.cross[snr_i][fold_col].add(hit);
    if let Some(hz) = gt.ref_hz {
        if spec_offset(hz) <= 1.5 {
            side.frac_spec_on.add(hit);
        } else {
            side.frac_spec_mid.add(hit);
        }
        if folded_offset(hz) <= 1.5 {
            side.frac_fold_on.add(hit);
        } else {
            side.frac_fold_mid.add(hit);
        }
    }
}

fn observe_band(side: &mut Side, gts: &[GtLine], partner: &[Option<usize>], band: impl Fn(i32) -> bool, busy_dir: bool) {
    let n = gts.len();
    for (i, gt) in gts.iter().enumerate() {
        if band(gt.freq) {
            observe(side, gt, partner[i].is_some(), n, busy_dir);
        }
    }
}

#[derive(Default)]
struct Method {
    hits: Pop,
    extra: u32,
    extra_ref: u32,
    cpu_ns: u128,
    wall_ns: u128,
}

fn count_extras(hits: &[Hit], used: &[bool], ref_texts: &[String]) -> (u32, u32) {
    let mut extra = 0u32;
    let mut also = 0u32;
    for (i, hit) in hits.iter().enumerate() {
        if used[i] {
            continue;
        }
        extra += 1;
        if ref_texts.iter().any(|text| messages_match(&hit.text, text)) {
            also += 1;
        }
    }
    (extra, also)
}

// --- WAV suite ---------------------------------------------------------------

#[derive(Default)]
struct GroupRow {
    files: u32,
    n: u32,
    ref_h: u32,
    stream_h: u32,
    wide_h: u32,
    triple_h: u32,
    zoom_h: u32,
    stream_band_n: u32,
    stream_band_h: u32,
    wide_band_n: u32,
    wide_band_h: u32,
}

fn run_wav_suite() {
    let bin = ensure_reference();
    let jobs = collect_jobs(Path::new(WAV_ROOT));
    assert_eq!(jobs.len(), 69, "expected 69 wav files, found {}", jobs.len());
    let gt_lines: usize = jobs.iter().map(|job| parse_gt(&job.txt).len()).sum();
    assert_eq!(gt_lines, 1_414, "expected 1414 ground-truth lines, parsed {gt_lines}");
    let filters = bank();
    resampler_self_check(&filters);

    let mut stream_rx = StreamReceiver::new();
    stream_rx.init_in_place();
    let mut wf = WaterfallReceiver::new();
    wf.init_in_place();
    let mut hash = CallHashTable::<64>::new();
    let mut group_name = String::new();

    let mut denom = Pop::default();
    let mut reference = Method::default();
    let mut stream = Method::default();
    let mut wide = Method::default();
    let mut triple = Method::default();
    let mut zoom = Method::default();
    let mut side_stream = Side::default();
    let mut side_wide = Side::default();
    let mut side_zoom = Side::default();
    let mut groups: BTreeMap<String, GroupRow> = BTreeMap::new();
    let mut shadows = 0u32;
    let mut n12 = 0u32;
    let mut n64 = 0u32;
    let wall = Instant::now();

    for (index, job) in jobs.iter().enumerate() {
        if job.group != group_name {
            hash.reset_in_place();
            group_name.clone_from(&job.group);
        }
        let (rate, pcm_in) = read_wav(&job.wav);
        if rate == 12_000 {
            n12 += 1;
        } else if rate == 6_400 {
            n64 += 1;
        }
        assert_eq!(pcm_in.len(), rate as usize * 15, "{} duration", job.name);
        let pcm = to_24k(&filters, &pcm_in, rate);
        assert_eq!(pcm.len(), SLOT_SAMPLES, "{} resampled length {}", job.name, pcm.len());
        let mut gts = parse_gt(&job.txt);
        let busy = job.group == "20m_busy";
        shadows += shadow_count(&gts);
        bump_all(&mut denom, &gts, busy);

        let t_ref = Instant::now();
        let ref_hits = run_reference(&bin, &job.wav);
        reference.wall_ns += t_ref.elapsed().as_nanos();
        let ref_msgs: Vec<Msg<'_>> = ref_hits.iter().map(|hit| Msg { text: &hit.text, freq: hit.freq }).collect();
        let gt_msgs: Vec<Msg<'_>> = gts.iter().map(|gt| Msg { text: &gt.text, freq: f64::from(gt.freq) }).collect();
        let (ref_partner, ref_used) = assign(&gt_msgs, &ref_msgs);
        for (gi, partner) in ref_partner.iter().enumerate() {
            if let Some(di) = partner {
                gts[gi].ref_hz = Some(ref_hits[*di].freq);
            }
        }
        let ref_texts: Vec<String> = ref_hits.iter().map(|hit| hit.text.clone()).collect();
        reference.extra += ref_used.iter().filter(|used| !**used).count() as u32;
        bump_hits(&mut reference.hits, &gts, &ref_partner, busy);

        let (mut stream_hits, cpu) = run_stream(&mut stream_rx, &pcm);
        stream.cpu_ns += cpu;
        label(&mut stream_hits, &mut hash);
        let (stream_partner, stream_used) = partners(&gts, &stream_hits);
        let (extra, also) = count_extras(&stream_hits, &stream_used, &ref_texts);
        stream.extra += extra;
        stream.extra_ref += also;
        bump_hits(&mut stream.hits, &gts, &stream_partner, busy);
        observe_band(&mut side_stream, &gts, &stream_partner, in_stream, busy);

        let (mut wide_hits, cpu) = run_window(&mut wf, &pcm, WaterfallMode::Wide, 1_500);
        wide.cpu_ns += cpu;
        label(&mut wide_hits, &mut hash);
        let (wide_partner, wide_used) = partners(&gts, &wide_hits);
        let (extra, also) = count_extras(&wide_hits, &wide_used, &ref_texts);
        wide.extra += extra;
        wide.extra_ref += also;
        bump_hits(&mut wide.hits, &gts, &wide_partner, busy);
        observe_band(&mut side_wide, &gts, &wide_partner, in_wide, busy);

        let (mut triple_hits, cpu) = run_triple(&mut wf, &pcm);
        triple.cpu_ns += cpu;
        label(&mut triple_hits, &mut hash);
        let (triple_partner, triple_used) = partners(&gts, &triple_hits);
        let (extra, also) = count_extras(&triple_hits, &triple_used, &ref_texts);
        triple.extra += extra;
        triple.extra_ref += also;
        bump_hits(&mut triple.hits, &gts, &triple_partner, busy);

        let (mut zoom_hits, cpu) = run_window(&mut wf, &pcm, WaterfallMode::Zoom2x, 1_500);
        zoom.cpu_ns += cpu;
        label(&mut zoom_hits, &mut hash);
        let (zoom_partner, zoom_used) = partners(&gts, &zoom_hits);
        let (extra, also) = count_extras(&zoom_hits, &zoom_used, &ref_texts);
        zoom.extra += extra;
        zoom.extra_ref += also;
        bump_hits(&mut zoom.hits, &gts, &zoom_partner, busy);
        observe_band(&mut side_zoom, &gts, &zoom_partner, in_zoom, busy);

        let row = groups.entry(job.group.clone()).or_default();
        row.files += 1;
        row.n += gts.len() as u32;
        row.ref_h += reference_file_hits(&ref_partner);
        row.stream_h += reference_file_hits(&stream_partner);
        row.wide_h += reference_file_hits(&wide_partner);
        row.triple_h += reference_file_hits(&triple_partner);
        row.zoom_h += reference_file_hits(&zoom_partner);
        for (i, gt) in gts.iter().enumerate() {
            if in_stream(gt.freq) {
                row.stream_band_n += 1;
                if stream_partner[i].is_some() {
                    row.stream_band_h += 1;
                }
            }
            if in_wide(gt.freq) {
                row.wide_band_n += 1;
                if wide_partner[i].is_some() {
                    row.wide_band_h += 1;
                }
            }
        }
        eprintln!(
            "[{}/69] {} gt {} ref {} stream {}/{} wide {} triple {} zoom {}",
            index + 1,
            job.name,
            gts.len(),
            reference_file_hits(&ref_partner),
            reference_file_hits(&stream_partner),
            gts.iter().filter(|gt| in_stream(gt.freq)).count(),
            reference_file_hits(&wide_partner),
            reference_file_hits(&triple_partner),
            reference_file_hits(&zoom_partner),
        );
    }

    print_wav_report(
        &denom,
        &reference,
        &stream,
        &wide,
        &triple,
        &zoom,
        &side_stream,
        &side_wide,
        &side_zoom,
        &groups,
        shadows,
        n12,
        n64,
        wall.elapsed().as_secs_f64(),
        gt_lines as u32,
    );
}

fn partners(gts: &[GtLine], hits: &[Hit]) -> (Vec<Option<usize>>, Vec<bool>) {
    let gt_msgs: Vec<Msg<'_>> = gts.iter().map(|gt| Msg { text: &gt.text, freq: f64::from(gt.freq) }).collect();
    let dec_msgs: Vec<Msg<'_>> = hits.iter().map(|hit| Msg { text: &hit.text, freq: hit.freq_hz }).collect();
    assign(&gt_msgs, &dec_msgs)
}

fn reference_file_hits(partner: &[Option<usize>]) -> u32 {
    partner.iter().filter(|p| p.is_some()).count() as u32
}


fn print_wav_report(
    denom: &Pop,
    reference: &Method,
    stream: &Method,
    wide: &Method,
    triple: &Method,
    zoom: &Method,
    side_stream: &Side,
    side_wide: &Side,
    side_zoom: &Side,
    groups: &BTreeMap<String, GroupRow>,
    shadows: u32,
    n12: u32,
    n64: u32,
    wall_s: f64,
    gt_n: u32,
) {
    println!();
    println!("## 69 WebSDR recordings");
    println!("files: {n12} at 12 kHz, {n64} at 6.4 kHz, all 15.0 s mono s16, resampled to 24 kHz");
    println!("ground truth: {gt_n} lines. same-frequency wildcard duplicates (one physical signal listed twice): {shadows}");
    println!("ft8_lib searches 200..3000 Hz (`f_min`/`f_max` in decode_ft8). Its `freq_hz` is printed at 0.01 Hz (format only; the decoder's `freq_osr = 2` grid is 3.125 Hz).");
    println!("hash table: `CallHashTable<64>` persists across files in one directory/prefix (191111, 20m_busy, websdr) and resets between them.");
    println!("total wav-suite wall time: {wall_s:.1} s");
    println!();
    println!("### Recall");
    println!("| method | overall | 100..=2450 Hz | 1110..=1845 Hz | 1305..=1645 Hz | 360..=2496 Hz | 20m_busy |");
    println!("|---|---:|---:|---:|---:|---:|---:|");
    for (name, method) in [
        ("ft8_lib", reference),
        ("StreamReceiver", stream),
        ("Waterfall Wide 1500", wide),
        ("Waterfall Wide x3", triple),
        ("Waterfall Zoom2x 1500", zoom),
    ] {
        println!(
            "| {name} | {} | {} | {} | {} | {} | {} |",
            ratio(method.hits.all, denom.all),
            ratio(method.hits.stream, denom.stream),
            ratio(method.hits.wide, denom.wide),
            ratio(method.hits.zoom, denom.zoom),
            ratio(method.hits.triple, denom.triple),
            ratio(method.hits.busy, denom.busy),
        );
    }
    println!();
    println!("Primary bands: Stream is 100..=2450 Hz (8 tones stay under 2_500 Hz). Wide 1_500 Hz keeps every tone inside 1_100..1_900 Hz for tone-0 in 1_110..=1_845 Hz. Zoom2x keeps every tone inside 1_300..1_700 Hz for tone-0 in 1_305..=1_645 Hz. Wide x3 centres `[750, 1450, 2150]` cover tone-0 in 360..=2496 Hz.");
    println!();
    println!("### 20m_busy (test_01..test_38), including the in-band slice");
    println!("| method | all 20m_busy | ∩ 100..=2450 | ∩ 1110..=1845 | ∩ 1305..=1645 | ∩ 360..=2496 |");
    println!("|---|---:|---:|---:|---:|---:|");
    for (name, method) in [
        ("ft8_lib", reference),
        ("StreamReceiver", stream),
        ("Waterfall Wide 1500", wide),
        ("Waterfall Wide x3", triple),
        ("Waterfall Zoom2x 1500", zoom),
    ] {
        println!(
            "| {name} | {} | {} | {} | {} | {} |",
            ratio(method.hits.busy, denom.busy),
            ratio(method.hits.busy_stream, denom.busy_stream),
            ratio(method.hits.busy_wide, denom.busy_wide),
            ratio(method.hits.busy_zoom, denom.busy_zoom),
            ratio(method.hits.busy_triple, denom.busy_triple),
        );
    }
    println!();
    println!("### Extra CRC-valid decodes (matched no ground-truth line in that file)");
    println!("| method | extra | also decoded by ft8_lib | unmatched by both |");
    println!("|---|---:|---:|---:|");
    println!(
        "| ft8_lib | {} | — | {} |",
        reference.extra, reference.extra
    );
    for (name, method) in [
        ("StreamReceiver", stream),
        ("Waterfall Wide 1500", wide),
        ("Waterfall Wide x3", triple),
        ("Waterfall Zoom2x 1500", zoom),
    ] {
        let unmatched = method.extra.saturating_sub(method.extra_ref);
        println!("| {name} | {} | {} | {unmatched} |", method.extra, method.extra_ref);
    }
    println!();
    println!("### Host time per 15 s slot");
    println!("| method | total | per slot |");
    println!("|---|---:|---:|");
    println!(
        "| ft8_lib (wall, subprocess) | {} | {} |",
        fmt_total(reference.wall_ns),
        per_slot(reference.wall_ns, 69)
    );
    for (name, method) in [
        ("StreamReceiver (CPU)", stream),
        ("Waterfall Wide 1500 (CPU)", wide),
        ("Waterfall Wide x3, sum of 3 passes (CPU)", triple),
        ("Waterfall Zoom2x 1500 (CPU)", zoom),
    ] {
        println!("| {name} | {} | {} |", fmt_total(method.cpu_ns), per_slot(method.cpu_ns, 69));
    }
    println!();
    println!("### By directory / prefix");
    println!("| group | files | GT | ft8_lib | stream | wide | wide x3 | zoom | stream in 100..=2450 | wide in 1110..=1845 |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for (name, row) in groups {
        println!(
            "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            row.files,
            row.n,
            ratio(row.ref_h, row.n),
            ratio(row.stream_h, row.n),
            ratio(row.wide_h, row.n),
            ratio(row.triple_h, row.n),
            ratio(row.zoom_h, row.n),
            ratio(row.stream_band_h, row.stream_band_n),
            ratio(row.wide_band_h, row.wide_band_n),
        );
    }
    println!();
    print_forensics("StreamReceiver", "GT freq in 100..=2450 Hz", side_stream);
    print_forensics("Waterfall Wide 1500", "GT freq in 1110..=1845 Hz", side_wide);
    print_forensics("Waterfall Zoom2x 1500", "GT freq in 1305..=1645 Hz", side_zoom);
}

fn print_forensics(name: &str, population: &str, side: &Side) {
    println!("### Failure modes: {name}");
    println!("{population}.");
    println!();
    println!("Sub-bin formula `|(f % 6.25) - 3.125|`. A value of 0 is halfway between FFT bin centres (1_503.125 Hz in the waterfall tests). A value of 3.125 is an FFT bin centre (`k * 6.25 Hz`). The requested labels are kept, and the physical distance to the nearest bin centre is the next table.");
    println!();
    println!("| bucket | range | recall |");
    println!("|---|---|---:|");
    println!("| spec on-bin | 0..=1.5 Hz (near halfway) | {} |", ratio(side.spec_on.hit, side.spec_on.n));
    println!("| spec mid-bin | >1.5..=3.125 Hz (near bin centre) | {} |", ratio(side.spec_mid.hit, side.spec_mid.n));
    println!();
    println!("| bucket | distance to nearest 6.25 Hz centre | recall |");
    println!("|---|---|---:|");
    println!("| on-bin | 0..=1.5 Hz | {} |", ratio(side.fold_on.hit, side.fold_on.n));
    println!("| mid-bin | >1.5..=3.125 Hz | {} |", ratio(side.fold_mid.hit, side.fold_mid.n));
    println!();
    println!("Fractional `ft8_lib` frequency, only the lines `ft8_lib` itself decoded (3.125 Hz grid):");
    println!();
    println!("| bucket | recall of this receiver |");
    println!("|---|---:|");
    println!("| spec 0..=1.5 (halfway) | {} |", ratio(side.frac_spec_on.hit, side.frac_spec_on.n));
    println!("| spec >1.5 (bin centre) | {} |", ratio(side.frac_spec_mid.hit, side.frac_spec_mid.n));
    println!("| folded on-bin 0..=1.5 | {} |", ratio(side.frac_fold_on.hit, side.frac_fold_on.n));
    println!("| folded mid-bin >1.5 | {} |", ratio(side.frac_fold_mid.hit, side.frac_fold_mid.n));
    println!();
    println!("| SNR | recall |");
    println!("|---|---:|");
    for (name, acc) in SNR_NAMES.iter().zip(side.snr.iter()) {
        println!("| {name} | {} |", ratio(acc.hit, acc.n));
    }
    println!();
    println!("| DT | recall |");
    println!("|---|---:|");
    for (name, acc) in DT_NAMES.iter().zip(side.dt.iter()) {
        println!("| {name} | {} |", ratio(acc.hit, acc.n));
    }
    println!();
    println!("| slot occupancy | recall |");
    println!("|---|---:|");
    for (name, acc) in OCC_NAMES.iter().zip(side.occ.iter()) {
        println!("| {name} | {} |", ratio(acc.hit, acc.n));
    }
    println!("| crowded >= 25 and in 20m_busy | {} |", ratio(side.occ_busy_crowd.hit, side.occ_busy_crowd.n));
    println!("| crowded >= 25 outside 20m_busy | {} |", ratio(side.occ_other_crowd.hit, side.occ_other_crowd.n));
    println!();
    println!("| SNR \\ folded offset | on-bin 0..=1.5 | mid-bin >1.5 |");
    println!("|---|---:|---:|");
    for (name, row) in SNR_NAMES.iter().zip(side.cross.iter()) {
        println!("| {name} | {} | {} |", ratio(row[0].hit, row[0].n), ratio(row[1].hit, row[1].n));
    }
    println!();
}

fn ratio(hit: u32, n: u32) -> String {
    if n == 0 {
        "0/0".to_string()
    } else {
        format!("{hit}/{n} ({:.1}%)", 100.0 * f64::from(hit) / f64::from(n))
    }
}

fn per_slot(ns: u128, slots: u32) -> String {
    if slots == 0 {
        return "-".to_string();
    }
    let us = ns / u128::from(slots) / 1_000;
    format!("{us} us ({:.2} ms)", us as f64 / 1_000.0)
}

fn fmt_total(ns: u128) -> String {
    format!("{:.2} s", ns as f64 / 1e9)
}

// --- AWGN --------------------------------------------------------------------

fn run_awgn_suite() {
    let tones = cq_tones();
    let taps = lowpass(2_600.0 / FS, 63);
    let mut stream_rx = StreamReceiver::new();
    stream_rx.init_in_place();
    let mut wf = WaterfallReceiver::new();
    wf.init_in_place();

    let clean = synthesize(&tones, 1_500.0, 0.5, None, 1, &taps, &mut 0);
    let (s, w, z) = decode_three(&mut stream_rx, &mut wf, &clean);
    println!();
    println!("## Off-grid AWGN");
    println!(
        "noiseless gate at 1_500.0 Hz, t0 0.50 s: stream {} wide {} zoom {}",
        s.iter().filter(|t| *t == CQ).count(),
        w.iter().filter(|t| *t == CQ).count(),
        z.iter().filter(|t| *t == CQ).count()
    );
    if !s.contains(&CQ.to_string()) || !w.contains(&CQ.to_string()) || !z.contains(&CQ.to_string()) {
        println!("noiseless texts stream {s:?}");
        println!("noiseless texts wide {w:?}");
        println!("noiseless texts zoom {z:?}");
    }

    let mut fmin = f64::MAX;
    let mut fmax = f64::MIN;
    let mut tmin = f64::MAX;
    let mut tmax = f64::MIN;
    let mut octiles = [false; 8];
    for trial in 0..AWGN_TRIALS {
        let (f0, t0) = trial_geometry(trial);
        fmin = fmin.min(f0);
        fmax = fmax.max(f0);
        tmin = tmin.min(t0);
        tmax = tmax.max(t0);
        let rem = f0.rem_euclid(6.25);
        let bin = (rem / 6.25 * 8.0) as usize;
        octiles[bin.min(7)] = true;
    }
    let covered = octiles.iter().filter(|c| **c).count();
    println!(
        "geometry: {AWGN_TRIALS} trials, f0 uniform in [1360, 1590) Hz (drew [{fmin:.2}, {fmax:.2}], {covered}/8 phase octiles of 6.25 Hz), t0 uniform in [0.25, 1.05) s (drew [{tmin:.3}, {tmax:.3}]). Same (f0, t0) at every SNR; noise redrawn per SNR. Carrier amplitude {CARRIER_AMP}, SNR in 2_500 Hz, noise low-passed to 2_600 Hz (same definition as the crate tests)."
    );

    let snrs = [-10, -12, -14, -15, -16, -17, -18, -19, -20, -21];
    println!();
    println!("| SNR dB | StreamReceiver | Wide 1500 | Zoom2x 1500 | spurious hits | clipped samples |");
    println!("|---:|---:|---:|---:|---:|---:|");
    let curve_started = Instant::now();
    for (snr_i, &snr) in snrs.iter().enumerate() {
        let mut ok_s = 0u32;
        let mut ok_w = 0u32;
        let mut ok_z = 0u32;
        let mut spurious = 0u32;
        let mut clips = 0u32;
        for trial in 0..AWGN_TRIALS {
            let (f0, t0) = trial_geometry(trial);
            let pcm = synthesize(&tones, f0, t0, Some(snr as f64), noise_seed(snr_i as u32, trial), &taps, &mut clips);
            let (s, w, z) = decode_three(&mut stream_rx, &mut wf, &pcm);
            if s.iter().any(|t| t == CQ) {
                ok_s += 1;
            }
            if w.iter().any(|t| t == CQ) {
                ok_w += 1;
            }
            if z.iter().any(|t| t == CQ) {
                ok_z += 1;
            }
            spurious += s.iter().filter(|t| *t != CQ).count() as u32;
            spurious += w.iter().filter(|t| *t != CQ).count() as u32;
            spurious += z.iter().filter(|t| *t != CQ).count() as u32;
        }
        println!(
            "| {snr} | {} | {} | {} | {spurious} | {clips} |",
            ratio(ok_s, AWGN_TRIALS),
            ratio(ok_w, AWGN_TRIALS),
            ratio(ok_z, AWGN_TRIALS),
        );
        eprintln!("awgn {snr} dB done: stream {ok_s}/40 wide {ok_w}/40 zoom {ok_z}/40");
    }
    println!();
    println!("AWGN curve wall time: {:.1} s", curve_started.elapsed().as_secs_f64());

    let mut fp_s = 0u32;
    let mut fp_w = 0u32;
    let mut fp_z = 0u32;
    let mut examples = Vec::new();
    let noise_started = Instant::now();
    for slot in 0..NOISE_SLOTS {
        let mut clips = 0u32;
        let pcm = synthesize(&tones, 0.0, 100.0, Some(0.0), 0xA11C_E000 ^ u64::from(slot), &taps, &mut clips);
        // t0 = 100 s places the carrier outside the slot, so this is the noise floor alone at 0 dB
        // relative to a 500-count carrier. `synthesize` still adds that shaped noise.
        let _ = clips;
        let (s, w, z) = decode_three(&mut stream_rx, &mut wf, &pcm);
        fp_s += s.len() as u32;
        fp_w += w.len() as u32;
        fp_z += z.len() as u32;
        for (who, texts) in [("stream", &s), ("wide", &w), ("zoom", &z)] {
            for text in texts {
                if examples.len() < 12 {
                    examples.push(format!("slot {slot} {who}: {text}"));
                }
            }
        }
    }
    println!();
    println!("### Pure noise, {NOISE_SLOTS} x 15 s = {} s", NOISE_SLOTS * 15);
    println!("| receiver | false positives |");
    println!("|---|---:|");
    println!("| StreamReceiver | {fp_s} |");
    println!("| Waterfall Wide 1500 | {fp_w} |");
    println!("| Waterfall Zoom2x 1500 | {fp_z} |");
    println!("| total | {} |", fp_s + fp_w + fp_z);
    if !examples.is_empty() {
        println!();
        println!("false-positive texts (first {}):", examples.len());
        for line in &examples {
            println!("- {line}");
        }
    }
    println!("noise-only wall time: {:.1} s", noise_started.elapsed().as_secs_f64());
}

fn decode_three(stream_rx: &mut StreamReceiver, wf: &mut WaterfallReceiver, pcm: &[i16]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (hits, _) = run_stream(stream_rx, pcm);
    let s = hits.iter().map(|hit| plain_text(&hit.payload)).collect();
    let (hits, _) = run_window(wf, pcm, WaterfallMode::Wide, 1_500);
    let w = hits.iter().map(|hit| plain_text(&hit.payload)).collect();
    let (hits, _) = run_window(wf, pcm, WaterfallMode::Zoom2x, 1_500);
    let z = hits.iter().map(|hit| plain_text(&hit.payload)).collect();
    (s, w, z)
}

fn cq_tones() -> [u8; 79] {
    let mut hash = NoHash;
    let payload = encode_message(CQ, &mut hash).unwrap_or_else(|err| panic!("encode {CQ}: {err}"));
    let mut tones = [0u8; 79];
    encode_tones(&payload, &mut tones);
    tones
}

fn trial_geometry(trial: u32) -> (f64, f64) {
    let mut state = 0xD1CE_5EED ^ u64::from(trial).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if state == 0 {
        state = 1;
    }
    let f0 = 1_360.0 + 230.0 * unit(&mut state);
    let t0 = 0.25 + 0.80 * unit(&mut state);
    (f0, t0)
}

fn noise_seed(snr_i: u32, trial: u32) -> u64 {
    let s = 0xC0FF_EE11 ^ u64::from(snr_i).wrapping_mul(0x1_0000_0001) ^ u64::from(trial).wrapping_mul(0x9E37_79B9);
    if s == 0 {
        1
    } else {
        s
    }
}

fn synthesize(tones: &[u8; 79], f0: f64, t0: f64, snr_db: Option<f64>, seed: u64, taps: &[f64], clips: &mut u32) -> Vec<i16> {
    let mut pcm = vec![0.0; SLOT_SAMPLES];
    if t0 < 20.0 {
        let mut phase = 0.0;
        for (i, sample) in pcm.iter_mut().enumerate() {
            let t = i as f64 / FS;
            let rel = t - t0;
            if rel < 0.0 || rel >= 79.0 * SYMBOL {
                continue;
            }
            let symbol = (rel / SYMBOL) as usize;
            let freq = f0 + f64::from(tones[symbol]) * 6.25;
            phase += 2.0 * std::f64::consts::PI * freq / FS;
            *sample = CARRIER_AMP * phase.sin();
        }
    }
    if let Some(snr) = snr_db {
        add_awgn(&mut pcm, CARRIER_AMP, snr, seed, taps);
    }
    let mut out = Vec::with_capacity(pcm.len());
    for sample in pcm {
        let r = sample.round();
        if r >= 32_767.0 {
            *clips += 1;
            out.push(32_767);
        } else if r <= -32_768.0 {
            *clips += 1;
            out.push(-32_768);
        } else {
            out.push(r as i16);
        }
    }
    out
}

fn add_awgn(pcm: &mut [f64], amp: f64, snr_db: f64, seed: u64, taps: &[f64]) {
    let mut state = seed | 1;
    let mut white = vec![0.0; pcm.len() + taps.len()];
    for sample in &mut white {
        *sample = gauss(&mut state);
    }
    let mut filtered = vec![0.0; pcm.len()];
    for (i, out) in filtered.iter_mut().enumerate() {
        let mut acc = 0.0;
        for (k, &coef) in taps.iter().enumerate() {
            acc += coef * white[i + taps.len() - 1 - k];
        }
        *out = acc;
    }
    let rms = (filtered.iter().map(|v| v * v).sum::<f64>() / filtered.len() as f64).sqrt();
    let signal_rms = amp / std::f64::consts::SQRT_2;
    let sigma = signal_rms * 10.0_f64.powf(-snr_db / 20.0) * (2_600.0_f64 / 2_500.0).sqrt();
    let scale = sigma / rms;
    for (sample, noise) in pcm.iter_mut().zip(filtered) {
        *sample += noise * scale;
    }
}

fn lowpass(fc: f64, taps: usize) -> Vec<f64> {
    let mid = (taps - 1) as f64 / 2.0;
    let mut h = vec![0.0; taps];
    let mut sum = 0.0;
    for (n, coef) in h.iter_mut().enumerate() {
        let x = n as f64 - mid;
        let sinc = if x == 0.0 {
            2.0 * fc
        } else {
            (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
        };
        let window = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * n as f64 / (taps - 1) as f64).cos();
        *coef = sinc * window;
        sum += *coef;
    }
    for coef in &mut h {
        *coef /= sum;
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

fn unit(state: &mut u64) -> f64 {
    (xorshift(state) >> 11) as f64 / (1u64 << 53) as f64
}

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
}

fn cpu_ns() -> u128 {
    const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    let rc = unsafe { clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime");
    (ts.tv_sec as u128) * 1_000_000_000 + (ts.tv_nsec as u128)
}
