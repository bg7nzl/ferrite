//! The other decoders the radio runs on what it hears, fuzzed in the normal tests (ferrite-fuzzkit): DSC (bits
//! through the framer, symbols through the message reader, audio) and SSTV (audio). Seeds come from the decoders'
//! own encoders and, when present, the test data's recordings (`dsc/`, found by `testdata_dir`'s rule). Invariant:
//! no panic, nothing slower than the limit, results inside their buffers.

use ferrite_core::decoders::{Claim, DecoderPool, Found, RATE_HZ};
use ferrite_core::msg::DecoderKind;
use ferrite_fuzzkit::{bytes_to_samples, mutate, read_wav, samples_to_bytes, testdata, Fuzz, Rng};
use std::sync::OnceLock;

/// A recording at 24 kHz (linear interpolation: enough to give the decoders their kind of signal).
fn resample(s: &[i16], rate: u32) -> Vec<i16> {
    if rate == RATE_HZ || s.is_empty() {
        return s.to_vec();
    }
    let n = (s.len() as u64 * RATE_HZ as u64 / rate as u64) as usize;
    (0..n)
        .map(|i| {
            let x = i as f64 * rate as f64 / RATE_HZ as f64;
            let k = x as usize;
            let f = x - k as f64;
            let a = s[k.min(s.len() - 1)] as f64;
            let b = s[(k + 1).min(s.len() - 1)] as f64;
            (a + (b - a) * f) as i16
        })
        .collect()
}

/// Up to `max` samples of each recording in `dir` (24 kHz, as bytes), from where the signal starts.
fn recordings(dir: &str, max: usize) -> Vec<Vec<u8>> {
    let Some(td) = testdata() else { return vec![] };
    let mut files: Vec<_> = std::fs::read_dir(td.join(dir)).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "wav")).collect();
    files.sort();
    files
        .iter()
        .filter_map(|p| read_wav(p))
        .map(|(s, rate)| {
            let s = resample(&s, rate);
            let start = s.iter().position(|x| x.unsigned_abs() > 2000).unwrap_or(0).saturating_sub(2400);
            samples_to_bytes(&s[start..(start + max).min(s.len())])
        })
        .collect()
}

/// A DSC call's bits as sent: dot pattern, phasing, DX and RX copies (as udsc's unit tests build them).
fn dsc_bits(call: &[u8]) -> Vec<u8> {
    let ph = [125u8, 111, 125, 110, 125, 109, 125, 108, 125, 107, 125, 106, 125, 105, 125, 104];
    let mut seq: Vec<u8> = ph[..12].to_vec();
    seq.extend([call[0], ph[13], call[1], ph[15], call[2]]);
    for i in 0..call.len() - 3 {
        seq.push(call[i]);
        seq.push(call[i + 3]);
    }
    seq.push(call[call.len() - 3]);
    let mut b: Vec<u8> = (0..40u8).map(|i| i.is_multiple_of(2) as u8).collect();
    for v in seq {
        let w = udsc::framer::encode(v);
        b.extend((0..10).rev().map(|k| ((w >> k) & 1) as u8));
    }
    b.extend([0u8; 40]);
    b
}

/// DSC calls' symbols: from testdata's vectors when present, else a few built here. ECC and closing EOS added.
fn dsc_calls() -> &'static Vec<Vec<u8>> {
    static C: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    C.get_or_init(|| {
        let mut calls: Vec<Vec<u8>> = vec![
            vec![120, 120, 36, 61, 23, 45, 0, 100, 23, 50, 12, 34, 0, 100, 126, 90, 0, 72, 117],
            vec![116, 116, 108, 23, 50, 12, 34, 0, 118, 126, 126, 126, 126, 126, 126, 126, 127],
            vec![112, 112, 23, 50, 12, 34, 0, 101, 49, 12, 34, 56, 78, 12, 0, 109, 126, 127],
        ];
        if let Some(td) = testdata() {
            // "symbols": [ ... ] lists, read without a JSON parser
            let j = std::fs::read_to_string(td.join("dsc/vectors.json")).unwrap_or_default();
            for part in j.split("\"symbols\"").skip(1) {
                let Some(body) = part.split('[').nth(1).and_then(|b| b.split(']').next()) else { continue };
                let v: Vec<u8> = body.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                if v.len() > 4 {
                    calls.push(v);
                }
            }
        }
        calls
            .into_iter()
            .map(|c| {
                if c.len() > 4 && c[c.len() - 2] == c[c.len() - 1] {
                    c // already whole (the vectors: ECC and EOS repeats in)
                } else {
                    let n = c.len();
                    let ecc = c[2..].iter().fold(c[0], |x, &v| x ^ v);
                    let mut w = c.clone();
                    w.extend([ecc, c[n - 1], c[n - 1]]);
                    w
                }
            })
            .collect()
    })
}

fn mutated(r: &mut Rng, corpus: &[Vec<u8>], max: usize) -> Vec<u8> {
    if corpus.is_empty() || r.one_in(8) {
        let n = r.len(max.min(4096));
        return r.bytes(n);
    }
    let mut d = r.pick(corpus).clone();
    mutate(r, &mut d, max, corpus);
    d
}

/// Audio through a decoder slot in the DSP task's blocks; every result inside its bounds.
fn through(claim: Claim, kind: DecoderKind, audio: &[u8]) {
    let d = DecoderPool::new();
    d.set(claim, kind);
    let s = bytes_to_samples(audio);
    for block in s.chunks(96) {
        d.push(
            block,
            |f| match f {
                Found::Frame(f) => assert!(f.len() <= uafsk::hdlc::MAX_FRAME),
                Found::Call(c) => {
                    assert!(c.symbols.len() <= udsc::framer::MAX_SYMBOLS);
                    let _ = udsc::message::Message::parse(c.symbols);
                }
                Found::SstvLine(y, _) => assert!(y < 512),
                _ => {}
            },
            |_| {},
        );
        let _ = d.busy();
    }
}

#[test]
fn fuzz_dsc_framer() {
    let corpus: Vec<Vec<u8>> = dsc_calls().iter().map(|c| dsc_bits(c)).collect();
    Fuzz::new("dsc_framer", 0xD5C1, 20_000).run(
        |r| mutated(r, &corpus, 4096),
        |bits| {
            let mut f = udsc::framer::Framer::new();
            for &b in bits {
                if let Some(c) = f.push(b & 1 != 0) {
                    assert!(c.symbols.len() <= udsc::framer::MAX_SYMBOLS);
                    let _ = udsc::message::Message::parse(c.symbols);
                }
            }
        },
    );
}

#[test]
fn fuzz_dsc_message() {
    let corpus = dsc_calls();
    Fuzz::new("dsc_message", 0xD5C2, 200_000).run(
        |r| {
            let mut d = mutated(r, corpus, 64);
            if r.one_in(3) {
                d.iter_mut().for_each(|s| *s %= 128); // symbols are 0 to 127
            }
            d
        },
        |s| {
            if let Some(m) = udsc::message::Message::parse(s) {
                let _ = format!("{m:?}");
            }
        },
    );
}

#[test]
fn fuzz_dsc_audio() {
    let corpus = recordings("dsc", 48_000);
    if corpus.is_empty() {
        eprintln!("fuzz_dsc_audio: no dsc recordings in the test data, random audio only");
    }
    Fuzz::new("dsc_audio", 0xD5C3, 300).slow_ms(5_000).run(|r| mutated(r, &corpus, 120_000), |a| through(Claim::None, DecoderKind::Dsc, a));
}

#[test]
fn fuzz_sstv_audio() {
    struct Card;
    impl usstv::Picture for Card {
        fn rgb(&mut self, x: usize, y: usize) -> (u8, u8, u8) {
            ((x * 3) as u8, (y * 5) as u8, (x ^ y) as u8)
        }
    }
    // each mode's VIS and its first lines (a whole picture is a minute or two of audio)
    let corpus: Vec<Vec<u8>> = usstv::mode::MODES
        .iter()
        .map(|m| {
            let mut e = usstv::Encoder::new(m, RATE_HZ, 12000);
            let mut s = Vec::new();
            while s.len() < 60_000 {
                let Some(x) = e.next(&mut Card) else { break };
                s.push(x);
            }
            samples_to_bytes(&s)
        })
        .collect();
    Fuzz::new("sstv_audio", 0x557F, 150).slow_ms(5_000).run(|r| mutated(r, &corpus, 160_000), |a| through(Claim::Sstv, DecoderKind::Off, a));
}

// ---- Liveness and bounds (ferrite#73: a freeze after traffic): each decoder that has eaten garbage is back to idle,
// within a stated bound, for the next good signal; nothing it holds grows past its buffer.

/// DEC-5: the DSC framer finds a good call after any bits, within a bound: a false lock (or a call cut short)
/// holds it at most 2 x (MAX_SYMBOLS + 8) words (960 bits, 8 s at 1200 baud), so the call comes after that many
/// bits of dot pattern. The call's symbols come out as they do with no garbage before.
#[test]
fn fuzz_dsc_recovers() {
    let corpus: Vec<Vec<u8>> = dsc_calls().iter().map(|c| dsc_bits(c)).collect();
    let calls = dsc_calls();
    Fuzz::new("dsc_recovers", 0xD5C4, 3_000).run(
        |r| {
            let mut v = vec![r.byte()];
            v.extend(mutated(r, &corpus, 4096));
            v
        },
        |d| {
            let Some((&pick, g)) = d.split_first() else { return };
            let call = &calls[pick as usize % calls.len()];
            let bits = dsc_bits(call);
            let clean: Vec<Vec<u8>> = {
                let mut f = udsc::framer::Framer::new();
                bits.iter().filter_map(|&b| f.push(b != 0).map(|c| c.symbols.to_vec())).collect()
            };
            let mut f = udsc::framer::Framer::new();
            for &b in g {
                if let Some(c) = f.push(b & 1 != 0) {
                    assert!(c.symbols.len() <= udsc::framer::MAX_SYMBOLS);
                }
            }
            let mut got = Vec::new();
            let dots = (0..2 * (udsc::framer::MAX_SYMBOLS + 8) * 10).map(|i| i % 2 == 0);
            for b in dots.chain(bits.iter().map(|&b| b != 0)) {
                if let Some(c) = f.push(b) {
                    got.push(c.symbols.to_vec());
                }
            }
            for c in &clean {
                assert!(got.contains(c), "a good DSC call lost after garbage");
            }
        },
    );
}

/// TSRCH-3: tone search finds a tone from two agreeing reads with the carrier, whatever it read before (noise,
/// carrier flapping, other tones): no state keeps a new tone out.
#[test]
fn fuzz_tone_search_recovers() {
    use ferrite_core::tonesearch::Search;
    Fuzz::new("tone_search_recovers", 0x7053, 20_000).run(
        |r| {
            let n = r.len(64);
            r.bytes(n * 3)
        },
        |d| {
            let mut s = Search::new();
            let mut tone = 0u16;
            for e in d.as_chunks::<3>().0 {
                let w = u16::from_le_bytes([e[1], e[2]]);
                let word = (e[0] & 1 != 0).then_some(w);
                let _ = s.step(e[0] & 2 != 0, word);
                let _ = s.average(e[0] & 4 != 0, word);
                tone = w | 1; // never 0
            }
            s.step(true, Some(tone));
            s.step(true, Some(tone));
            assert_eq!(s.found, tone, "tone search stuck on an old reading");
        },
    );
}

/// GPS-2, GPS-18: the firmware's NMEA reader (ferrite_core::gps, the GPS task's; drivers/nmea is the older
/// crate) on any bytes: sentences cut short, overlong, no `$`, bad checksums, odd fields, binary. Its tables stay in
/// bounds, and the next good GGA and RMC still give the fix: no state outlives a `$`.
#[test]
fn fuzz_gps_recovers() {
    use ferrite_core::gps::Nmea;
    const LINES: [&str; 6] = [
        "GNGGA,183412.00,4900.60000,N,12305.40000,W,1,09,0.9,12.3,M,-17.0,M,,",
        "GNRMC,183413.50,A,4900.60000,N,12305.40000,W,23.4,271.5,290926,,,A",
        "GPGSV,3,1,12,01,40,083,46,02,17,308,41,12,07,344,39,14,22,228,45",
        "BDGSV,1,1,04,01,45,120,33,03,50,200,,06,10,330,18,08,60,010,40",
        "GNGSA,A,3,01,02,12,14,,,,,,,,,1.5,0.9,1.2,1",
        "GPRMC,183414.00,V,,,,,,,290926,,,N",
    ];
    let line = |body: &str| {
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        format!("${body}*{sum:02X}\r\n").into_bytes()
    };
    let corpus: Vec<Vec<u8>> = vec![LINES.iter().flat_map(|l| line(l)).collect()];
    let good: Vec<u8> = [LINES[0], LINES[1]].iter().flat_map(|l| line(l)).collect();
    Fuzz::new("gps_recovers", 0x6950, 20_000).run(
        |r| mutated(r, &corpus, 2000),
        |d| {
            let mut n = Nmea::new();
            for &c in d {
                n.feed(c);
                assert!(n.nsat as usize <= n.sat.len());
            }
            let _ = (n.fix(1000), n.sky());
            let before = n.sentences;
            for &c in &good {
                n.feed(c);
            }
            assert_eq!(n.sentences.wrapping_sub(before), 2, "a good sentence lost after garbage");
            assert!(n.has_fix() && n.lat_e7 == 490_100_000 && n.lon_e7 == -1_230_900_000, "no fix from good sentences after garbage");
        },
    );
}
