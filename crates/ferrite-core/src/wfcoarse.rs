//! Coarse 0–3000 Hz spectrum behind an NRRW decode window.
//!
//! 24 kHz PCM is resampled to 6.4 kHz, then one 128-point real FFT is taken per 80 ms hop:
//! 50 Hz per bin, 60 bins. Display only. The 20 ms analysis window is short on purpose.

/// Coarse bins across the strip: `6_400 / 128 = 50 Hz`, and `60 * 50 = 3000 Hz`.
pub const COARSE_BINS: usize = 60;
/// One coarse bin in millihertz.
pub const COARSE_STEP_MHZ: u32 = 50_000;

const FRAME: usize = 128;
/// 6.4 kHz samples to skip after a frame: 60 ms, so one frame per 80 ms hop.
const SKIP: u16 = 384;
const LOG2_Q8_TO_HALF_DB: i64 = 1541;
const REL_MAX: u8 = 205;

/// Display-only coarse spectrum. Lives in the DSP task, not in the decoder slot.
pub struct CoarseFft {
    res: Resampler,
    fft: [i16; FRAME],
    fill: u8,
    skip: u16,
}

impl CoarseFft {
    pub const fn new() -> Self {
        Self { res: Resampler::ZERO, fft: [0; FRAME], fill: 0, skip: 0 }
    }

    /// Feed 24 kHz samples. Returns one completed coarse frame at most per call.
    pub fn push_24k(&mut self, samples: &[i16]) -> Option<[u8; COARSE_BINS]> {
        let mut out = None;
        for &sample in samples {
            let Some(x) = self.res.push_24k(sample) else { continue };
            if self.skip != 0 {
                self.skip -= 1;
                continue;
            }
            self.fft[usize::from(self.fill)] = x;
            self.fill += 1;
            if usize::from(self.fill) == FRAME {
                self.fill = 0;
                self.skip = SKIP;
                out = Some(self.finish());
            }
        }
        out
    }

    /// Clear the frame and the resampler phase.
    pub fn reset(&mut self) {
        self.res = Resampler::ZERO;
        self.fft.fill(0);
        self.fill = 0;
        self.skip = 0;
    }

    #[inline(never)]
    fn finish(&mut self) -> [u8; COARSE_BINS] {
        for n in 0..FRAME {
            let (cos, _) = udsp::trig::cos_sin(n * (4096 / FRAME));
            let weight = (32_768 - cos) >> 1;
            self.fft[n] = ((i32::from(self.fft[n]) * weight) >> 15) as i16;
        }
        let _ = udsp::fft::cfft(&mut self.fft, FRAME / 2);
        let mut rel = [0u8; COARSE_BINS];
        let mut hist = [0u8; 216];
        udsp::fft::real_power(&self.fft, FRAME / 2, 0, 1, COARSE_BINS, |bin, power| {
            let r = rel_power(power);
            rel[bin] = r;
            hist[usize::from(r)] = hist[usize::from(r)].saturating_add(1);
        });
        let mut covered = 0u8;
        let mut floor = 0u8;
        for (level, &count) in hist.iter().enumerate() {
            covered = covered.saturating_add(count);
            if covered >= (COARSE_BINS / 4) as u8 {
                floor = level as u8;
                break;
            }
        }
        let mut out = [0u8; COARSE_BINS];
        for (dst, &r) in out.iter_mut().zip(rel.iter()) {
            *dst = r.saturating_sub(floor).min(252);
        }
        out
    }
}

fn rel_power(power: u64) -> u8 {
    if power == 0 {
        return 0;
    }
    let rel = (i64::from(udsp::log::log2_q8(power)) * LOG2_Q8_TO_HALF_DB) >> 16;
    if rel <= 0 {
        0
    } else if rel >= i64::from(REL_MAX) {
        REL_MAX
    } else {
        rel as u8
    }
}

struct Resampler {
    hist: [i16; 16],
    in_count: u8,
    pos: u8,
}

impl Resampler {
    const ZERO: Self = Self { hist: [0; 16], in_count: 0, pos: 0 };

    fn push_24k(&mut self, sample: i16) -> Option<i16> {
        let newest = usize::from(self.pos);
        self.hist[newest] = sample;
        self.pos = ((newest + 1) % 16) as u8;
        let index = self.in_count;
        self.in_count = if index + 1 == 15 { 0 } else { index + 1 };
        let phase = phase_24(index)?;
        Some(dot_hist(&self.hist, newest, &POLY_TAPS[phase]))
    }
}

fn phase_24(index: u8) -> Option<usize> {
    match index {
        0 => Some(0),
        3 => Some(3),
        7 => Some(2),
        11 => Some(1),
        _ => None,
    }
}

fn dot_hist(hist: &[i16; 16], newest: usize, taps: &[i16]) -> i16 {
    let mut acc = 0i64;
    for (lag, &tap) in taps.iter().enumerate() {
        let index = (newest + 16 - lag) % 16;
        acc += i64::from(hist[index]) * i64::from(tap);
    }
    (acc >> 15).clamp(-32_768, 32_767) as i16
}

/// Named so the DSP interrupt reads the taps from zero-wait flash.
static POLY_TAPS: [[i16; 16]; 4] = poly_taps::<4, 16>();

const fn round_i16(value: f64) -> i16 {
    let value = if value >= 0.0 { value + 0.5 } else { value - 0.5 };
    if value >= 32_767.0 {
        32_767
    } else if value <= -32_768.0 {
        -32_768
    } else {
        value as i16
    }
}

const fn poly_taps<const PHASES: usize, const TAPS: usize>() -> [[i16; TAPS]; PHASES] {
    let total = PHASES * TAPS;
    let fc = 2_900.0 / 96_000.0;
    let mid = (total - 1) as f64 / 2.0;
    let mut coeff = [[0.0f64; TAPS]; PHASES];
    let mut sum = [0.0f64; PHASES];
    let mut tap = 0;
    while tap < TAPS {
        let mut phase = 0;
        while phase < PHASES {
            let n = tap * PHASES + phase;
            let x = n as f64 - mid;
            let sinc = if x == 0.0 {
                2.0 * fc
            } else {
                let pix = core::f64::consts::PI * x;
                udsp::trig::csin(2.0 * fc * pix) / pix
            };
            let window = 0.54 - 0.46 * udsp::trig::ccos(2.0 * core::f64::consts::PI * n as f64 / (total - 1) as f64);
            let value = sinc * window;
            coeff[phase][tap] = value;
            sum[phase] += value;
            phase += 1;
        }
        tap += 1;
    }
    let mut out = [[0i16; TAPS]; PHASES];
    let mut phase = 0;
    while phase < PHASES {
        let mut tap = 0;
        let mut acc = 0i32;
        let mut peak_at = 0;
        let mut peak_abs = 0i32;
        while tap < TAPS {
            let rounded = round_i16(coeff[phase][tap] / sum[phase] * 32_767.0);
            out[phase][tap] = rounded;
            let magnitude = if rounded < 0 { -(rounded as i32) } else { rounded as i32 };
            if magnitude > peak_abs {
                peak_abs = magnitude;
                peak_at = tap;
            }
            acc += rounded as i32;
            tap += 1;
        }
        let fixed = out[phase][peak_at] as i32 + (32_767 - acc);
        out[phase][peak_at] = round_i16(fixed as f64);
        phase += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_into(hz: u32, start: usize, out: &mut [i16]) {
        for (i, dst) in out.iter_mut().enumerate() {
            let phase = 2.0 * core::f64::consts::PI * f64::from(hz) * (start + i) as f64 / 24_000.0;
            *dst = (10_000.0 * phase.sin()) as i16;
        }
    }

    #[test]
    fn a_1khz_tone_lands_in_bin_20() {
        let mut f = CoarseFft::new();
        let mut pcm = [0i16; 480];
        tone_into(1_000, 0, &mut pcm);
        let mut bins = None;
        for chunk in pcm.chunks(192) {
            if let Some(b) = f.push_24k(chunk) {
                bins = Some(b);
            }
        }
        let bins = bins.expect("one 20 ms frame");
        let peak = (0..COARSE_BINS).max_by_key(|&i| bins[i]).unwrap();
        assert!((19..=21).contains(&peak), "peak bin {peak}");
    }
}
