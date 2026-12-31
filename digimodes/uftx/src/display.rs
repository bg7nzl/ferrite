//! Coarse full-band spectrum for the FT8 waterfall's decode-window background.
//!
//! `24_000 Hz` PCM is resampled to `6_400 Hz`, then one `128`-point real FFT is taken per `80 ms`
//! hop: `50 Hz` per bin, 60 bins for `0–3000 Hz`. The result is display-only; it never enters the
//! Costas or LDPC paths. The `20 ms` analysis window is deliberately short so the per-hop work stays
//! tiny (the background is allowed to be noisy).

use crate::stream::{rel_power, Resampler};

/// Coarse bins across display: `6_400 / 128 = 50 Hz`, and `60 * 50 = 3000 Hz`.
pub const COARSE_BINS: usize = 60;
/// One coarse bin in millihertz.
pub const COARSE_STEP_MHZ: u32 = 50_000;
/// Samples in one real FFT frame (`6_400 Hz` × `20 ms`).
const FRAME: usize = 128;
/// 6.4 kHz samples to skip after a frame: `60 ms`, so one frame per `80 ms` hop.
const SKIP: u16 = 384;

/// Display-only coarse spectrum.
#[repr(C)]
pub struct CoarseFft {
    res: Resampler,
    fft: [i16; FRAME],
    fill: u8,
    skip: u16,
}

impl CoarseFft {
    #[must_use]
    pub const fn new() -> Self {
        Self { res: Resampler::ZERO, fft: [0; FRAME], fill: 0, skip: 0 }
    }

    /// Feed `24 kHz` samples. Returns one completed coarse frame at most per call (a `128`-point
    /// frame is `20 ms`; the resampler is advanced for every input sample either way).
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
        // 25th percentile of the 60 coarse bins.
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

        for (hz, want) in [(1_500, 30), (2_500, 50), (2_950, 59)] {
            f.reset();
            tone_into(hz, 0, &mut pcm);
            let mut bins = None;
            for chunk in pcm.chunks(192) {
                if let Some(b) = f.push_24k(chunk) {
                    bins = Some(b);
                }
            }
            let bins = bins.expect("one frame after reset");
            let peak = (0..COARSE_BINS).max_by_key(|&i| bins[i]).unwrap();
            assert!((want - 1..=want + 1).contains(&peak), "{hz} Hz -> bin {peak}, want {want}");
        }
    }

    #[test]
    fn one_frame_per_80ms_hop() {
        let mut f = CoarseFft::new();
        let total = 24_000 / 4; // 250 ms
        let mut frames = 0;
        let mut at = 0;
        while at < total {
            let n = (total - at).min(192);
            let mut pcm = [0i16; 192];
            tone_into(1_500, at, &mut pcm[..n]);
            if f.push_24k(&pcm[..n]).is_some() {
                frames += 1;
            }
            at += n;
        }
        assert!((2..=3).contains(&frames), "frames {frames} in 250 ms");
    }
}
