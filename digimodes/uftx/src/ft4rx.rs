//! Streaming FT4 receiver core.
//!
//! `24_000 Hz` `i16` PCM is mixed to complex baseband at `24_000 / 9 = 2_666.67 Hz` by
//! [`udsp::mix::FrontEnd`], then a 128-sample Hann window (one 48 ms symbol) is zero-padded to a
//! 256-point complex FFT. That gives `10.4167 Hz` per bin, so the `20.8333 Hz` FT4 tone spacing is
//! exactly two bins. A hop is 64 samples (`24 ms`, half a symbol), so every symbol is covered by two
//! adjacent windows.
//!
//! # Acquisition and tracking
//!
//! A 13-row ring keeps the recent spectra. The first Costas block (symbols 1–4) opens tracks.
//! A half-bin sweep is spread across the next hop's samples. Besides high-contrast peaks, accept
//! weaker peaks when all four expected tones stand out above their respective row backgrounds.
//! For drifting signals, centre the starting bin using the flanks of those four Hann peaks.
//!
//! Each track carries a frequency slope in 1/256 bin per symbol (one bin/symbol is 217 Hz/s).
//! The reference is symbol 2. The configured slope predicts the satellite downlink, but a peer
//! with an uncompensated uplink can leave another ±20 Hz/s. While reading symbols 5–33 we use
//! the two still-empty LLR blocks for copies demodulated about 18 Hz/s either side of the
//! prediction. This needs no additional spectrum history or per-track allocation.
//!
//! Sync 2 (34–37) selects the closest copy and refines the slope for data block 2. Sync 3
//! (67–70) fine-tunes that line or restores the prediction and the original first block. Large
//! residual errors are erasures, not confident wrong bits. With zero slope, tracking is off
//! unless [`Ft4Receiver::set_unknown_slope`] is enabled. At symbol 99 all 174 bits are ready;
//! there is no need to wait for the fourth sync or move LDPC into the audio interrupt.
//!
//! # Window and strong neighbours
//!
//! One symbol is exactly one FT4 tone period, so a rectangular window makes the four tones
//! orthogonal and is the matched filter; it lifts the single-station 50% thresholds by about
//! 2 dB (fixed) to 3 dB (±20 Hz/s). Its sidelobes are 14–29 dB worse than Hann's, though, and
//! RS-44 is a shared linear transponder. A strong neighbour 2.5 tones away then buries the weak
//! station: measured with strong/weak `+20 dB` and a 5.5-tone tone-0 separation (52 Hz between the
//! nearest tones), a rectangular window decodes the weak station 0/8 against 8/8 with Hann. Both
//! mixed assignments were tried and still failed there: Hann capture + rectangular data (the leak
//! is in the data LLRs) and rectangular capture + Hann data (the leak buries the weak sync, and
//! dropping the gate / admission offset does not help). The receiver therefore keeps Hann for both
//! capture and data; the strong+weak tests in `tests/ft4.rs` pin that behaviour. Adaptive
//! per-track windows, a notch, or decode-strong-then-mute are the next step if the rectangular
//! gain is wanted.
//!
//! # Memory
//!
//! ```text
//! ring 3,328 + row means 13 + tracks 4,800 + fft 1,024 + mixer 2,072 + delay 128
//!   + prev hop 256 + tone windows 80 + seen 321 + header/padding 42 = 12,064
//! ```
//!
//! [`Ft4Receiver::init_in_place`] and [`Ft4Receiver::reset_in_place`] write through the reference;
//! assigning `*slot = Ft4Receiver::new()` would put a second ~12 KiB temporary on the stack
//! (ferrite#73). The receiver never runs LDPC: [`Ft4Receiver::push_24k_candidates`] hands the
//! normalised LLRs to the caller, and [`Ft4Decoder`] (or [`decode_ft4_cand`]) runs the shared
//! [`Ldpc`] on the UI thread. [`Ft4Decoder`] is just the 930-byte decoder; the per-slot payload
//! de-duplicator lives in [`Ft4Receiver`] (see [`Ft4Receiver::remember_payload`]) so the UI thread
//! does not need a second static outside the audio slot.
//!
//! # Anti-alias filter
//!
//! Decimating 24 kHz by 9 folds the band `2_666.67 ± 1_250 Hz` (`1_416.7 .. 3_916.7 Hz`) onto
//! the passband. The low-pass is a Hamming-windowed sinc with `L = 512` taps at a `1_333.3 Hz`
//! cutoff. Measured: passband ripple `0.029 dB`, and the worst point in the first alias band is
//! `−56.2 dB` at `1_521.7 Hz` (the 640-tap filter's worst was `−55.2 dB`). The cost is droop at
//! the edge: `−1.55 dB` at `1_300 Hz` against `−0.98 dB` for 640 taps. A 64-tap filter cannot do
//! this (its transition band is ~1.5 kHz). The filter is 64 input samples shorter, so its group
//! delay is 64 samples less; [`AA_DELAY`] delays the input by that much before mixing, which keeps
//! the decimated samples, and therefore the symbol windows, where the 640-tap filter put them
//! (without it the 50% points lose about 1 dB).

use crate::constants::LDPC_N;
use crate::ft4::{
    demap_u8_tones, FT4_COSTAS, FT4_LENGTH_SYNC, FT4_NN, FT4_NUM_SYNC, FT4_SYNC_OFFSET,
};
use crate::ldpc::Ldpc;

/// Complex FFT bins. `2_666.67 Hz / 256 = 10.4167 Hz`, and two bins are one FT4 tone.
pub const FT4_BINS: usize = 256;
/// Spectrum rows in the ring: eight hops of the first sync block plus the row being written, and
/// four rows of slack.
pub const FT4_ROWS: usize = 13;
/// Soft-decision tracks kept at once.
pub const FT4_TRACKS: usize = 25;

const HOP: usize = 64;
const FRAME: usize = 256;
const WIN: usize = 128;
const DECIM: usize = 9;
const DEFAULT_CENTER_HZ: u16 = 1_500;
const DEFAULT_THRESHOLD: i16 = 82;
/// 25th percentile rank of the 256-bin display row (the 64th smallest value).
const DISP_FLOOR_RANK: u8 = (FT4_BINS / 4) as u8;
/// The display rescale maps the estimated noise floor to this value (0.5 dB units).
const DISP_FLOOR_MARK: i16 = 24;
/// 75 dB in 0.5 dB units: the display floor may not sit further below the strongest bin.
const DISP_DYNAMIC_CAP: u8 = 150;
/// Display floor subtraction: `FLOOR_MARK + 8` (+4 dB), the same lift Stream uses.
const DISP_FLOOR_SUB: u8 = 32;
/// Minimum mean sync contrast (`score * 4 / sync_syms`, 0.5 dB units) for an unknown-slope
/// track to become a candidate. The wider blind search can fit noise more easily.
const EMIT_MEAN: i16 = 30;
/// One FT4 slot plus margin: `1_200 * 24 ms = 28.8 s`. Reset at the slot boundary; rows do not
/// grow the struct. The cap keeps `row as i16` (the track start) non-negative.
const ROW_LIMIT: u16 = 1_200;
/// One bin per symbol is `10.4167 Hz / 0.048 s = 217.0 Hz/s`, in tenths.
const HZ_S_PER_BIN_PER_SYMBOL_X10: i32 = 2_170;
/// The reference symbol of `Track::bin0` and `Track::sym0` for the slope formula.
///
/// A track's `slope_q8` is a straight line through the configured initial slope at this symbol, the
/// block-2 estimate (symbols 34–37) and the block-3 validation (symbol 70). Anyone comparing it with
/// an instantaneous rate taken at the frame start must carry the rate forward to this symbol.
pub const SLOPE_REF_SYMBOL: u8 = 2;
/// Block 2 symbol where the slope is estimated (the first symbol of the second sync block).
const SLOPE_ESTIMATE_SYMBOL: usize = 34;
/// Block 2's last symbol. The estimate runs only after this row has been stored, so all four rows
/// are real rather than stale ring entries.
const SLOPE_ESTIMATE_AT_SYMBOL: usize = SLOPE_ESTIMATE_SYMBOL + FT4_LENGTH_SYNC - 1;
/// Block 3 last symbol where the slope is fine-tuned or reverted.
const SLOPE_VALIDATE_SYMBOL: usize = 70;
/// Minimum improvement in weighted sync score before replacing the prediction.
const SLOPE_REFINE_MARGIN: i32 = 24;
/// Search half-width around the initial-slope prediction when an initial slope is configured.
const SLOPE_KNOWN_RANGE: i16 = 4;
/// Search half-width around `bin0` in unknown-slope mode (`init_q8 == 0`).
const SLOPE_UNKNOWN_RANGE: i16 = 8;
/// Step of the fine block-2 slope search, in `1/256` bin per symbol (one q8 is `0.85 Hz/s`).
/// A quarter bin at symbol 34: 33 trials here plus at most 14 at sync 3.
const SLOPE_FINE_STEP_Q8: i16 = 2;
/// The first symbol of sync 2 is 32 symbols from the reference.
const Q8_PER_BIN_AT_SYNC2: i16 = 256 / (SLOPE_ESTIMATE_SYMBOL as i16 - SLOPE_REF_SYMBOL as i16);
/// The three equal LLR blocks double as first-block hypotheses until sync 2.
const BLOCK_BITS: usize = LDPC_N / 3;
const _: () = assert!(BLOCK_BITS == 58 && LDPC_N == 3 * BLOCK_BITS);
/// ±17.8 Hz/s. The three lines divide the configured ±32 q8 search into thirds.
const SIDE_Q8: i16 = 21;
/// ±5.1 Hz/s around the block-2 line at sync 3.
const TRIM_Q8: i16 = 6;

/// Data block 1 is read on the nearest of the three lines. After the
/// estimate, any symbol whose position under the old and new slope differs by more than this many
/// `1/256` bins is an erasure: its LLR is wrong, so zero lets the LDPC checks recover it. `256`
/// q8 is one bin, half the 20.833 Hz tone spacing.
const SLOPE_ERASE_Q8: i32 = 256;
/// A block-2 move smaller than this (`8` q8 is `6.8 Hz/s`) is left in place when block 3 reverts
/// it: data block 2 was read within a fraction of a bin, so erasing it would cost more than the
/// residual error.
const SLOPE_REVERT_ERASE_Q8: i16 = 8;

/// Anti-alias low-pass taps. See the module notes for the measured response.
const AA_TAPS: usize = 512;
/// Input samples delayed before the mixer so the 512-tap filter keeps the group delay of the 640-tap
/// one it replaced (`(640 - 512) / 2`). Without it the decimated stream moves 64 input samples (a
/// sixteenth of a symbol) earlier, which costs about 1 dB at the 50% point and tips the erasure-based
/// ±20 Hz/s case. The delay is applied before mixing, so the decimated samples line up exactly.
const AA_DELAY: usize = 64;
static AA_LOWPASS: [i16; AA_TAPS] = udsp::mix::lowpass::<AA_TAPS>(1_333.333 / 24_000.0);

/// Hann window over one symbol (128 complex samples), Q15, built at compile time.
static HANN: [i16; WIN] = hann_table();

const fn hann_table() -> [i16; WIN] {
    let mut table = [0i16; WIN];
    let mut n = 0;
    while n < WIN {
        let w = 0.5 * (1.0 - udsp::trig::ccos(2.0 * core::f64::consts::PI * n as f64 / WIN as f64));
        table[n] = (w * 32_767.0 + 0.5) as i16;
        n += 1;
    }
    table
}

/// First window sample is zero; the centre is full scale.
const _: () = assert!(HANN[0] == 0);

/// Number of first-block sync symbols that must be inside the capture to open a track.
const MIN_SYNC_SYMS: u8 = 2;
/// `MAX_SEARCH_POS = (FT4_BINS - 8) * 2`, the half-bin frequency grid.
const MAX_SEARCH_POS: usize = (FT4_BINS - 8) * 2;
const SEARCH_IDLE: u16 = u16::MAX;
const TRACK_PENDING_CAND: u8 = 2;

fn clamp_i16(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// Round `num / den` to the nearest integer, away from zero on a tie. `den` is positive.
fn div_round(num: i32, den: i32) -> i32 {
    if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    }
}

/// Convert a frequency slope in centihertz per second to `1/256` bin per symbol.
///
/// `6000 cHz/s` (60 Hz/s) gives `71`, about `0.277` bin/symbol.
fn slope_from_c_hz_s(slope_c_hz_s: i16) -> i16 {
    let num = i32::from(slope_c_hz_s) * 256;
    // `1 bin/symbol` is `217.0 Hz/s = 21_700 cHz/s`.
    div_round(num, HZ_S_PER_BIN_PER_SYMBOL_X10 * 10)
        .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// `slope_q8` / `init_q8` value meaning "no slope information" (an FT8 caller through the old
/// [`crate::ft4rx`] entry, or a deliberately unknown slope). A real slope is at most a few times
/// 256, so the sentinel cannot collide with a measured or configured value.
pub const SLOPE_UNKNOWN_Q8: i16 = i16::MIN;

/// Convert a frequency slope in `1/256` bin per symbol to centihertz per second.
///
/// One bin per symbol is `10.4167 Hz / 0.048 s = 217.0 Hz/s = 21_700 cHz/s`, so one q8 is
/// `21_700 / 256 = 84.765625 cHz/s`. The result is rounded to the nearest whole centihertz, away
/// from zero on a tie (the same [`div_round`] the forward conversion uses), so `71` (about
/// `60.2 Hz/s`) gives `6018 cHz/s` and `256` gives `21700 cHz/s`. Returns `i32` because a few
/// bins per symbol exceeds what an `i16` of centihertz per second can hold.
#[must_use]
pub fn slope_c_hz_s_from_q8(slope_q8: i16) -> i32 {
    div_round(i32::from(slope_q8) * HZ_S_PER_BIN_PER_SYMBOL_X10 * 10, 256)
}

/// `true` when `slope_q8` is an independent measurement rather than the configured prediction.
///
/// Block 2 keeps the configured `init_q8` when its best candidate does not beat the centre by
/// [`SLOPE_REFINE_MARGIN`], and block 3 can fine-tune it or revert to `init_q8`.
/// The emitted slope is therefore the configured prediction whenever `slope_q8 == init_q8`, and a
/// residual computed against it must not be recorded as a measurement. [`SLOPE_UNKNOWN_Q8`] is
/// never a measurement either.
fn slope_is_measured(slope_q8: i16, init_q8: i16) -> bool {
    slope_q8 != SLOPE_UNKNOWN_Q8 && slope_q8 != init_q8
}

/// Tone-0 position at `symbol` for a track, as an integer bin and a half-bin bit (`1` = `+0.5` bin).
///
/// `bin0` and `freq_sub` describe symbol `sym0`; `slope_q8` is in `1/256` bin per symbol. The
/// position is rounded to the nearest half-bin, so the error is at most `0.25` bin plus the slope
/// quantisation. The bin is clamped so `bin + 7 < FT4_BINS` even when `freq_sub == 1`.
fn slope_bin(bin0: u16, freq_sub: u8, sym0: u8, slope_q8: i16, symbol: usize) -> (usize, u8) {
    let base = i32::from(bin0) * 256 + i32::from(freq_sub & 1) * 128;
    let delta = symbol as i32 - i32::from(sym0);
    let pos = base + i32::from(slope_q8) * delta;
    // One half-bin is 128/256 bin; round to the nearest half-bin.
    let half = (pos + 64).div_euclid(128);
    let bin = half.div_euclid(2);
    let sub = half.rem_euclid(2) as u8;
    let max_bin = (FT4_BINS - 8) as i32;
    (bin.clamp(0, max_bin) as usize, sub)
}

/// `rel_power` yields `power <= 2^33`, so this relative log lives in `0..=205`. Two units are 1 dB.
fn level(power: u64) -> u8 {
    crate::stream::rel_power(power)
}

/// 25th percentile of the 256-bin display row histogram. Counters saturate at 255; the rank is 64,
/// so a saturated bucket still reaches it immediately.
fn display_raw_floor(hist: &[u8; 256]) -> u8 {
    let mut covered = 0u8;
    for (rel, &count) in hist.iter().enumerate() {
        covered = covered.saturating_add(count);
        if covered >= DISP_FLOOR_RANK {
            return rel as u8;
        }
    }
    0
}

fn hann(sample: i16, n: usize) -> i16 {
    ((i32::from(sample) * i32::from(HANN[n])) >> 15) as i16
}

#[inline(always)]
fn blend(a: u8, b: u8) -> u8 {
    let (a, b) = (u16::from(a), u16::from(b));
    ((a + b + 2 * a.min(b)) / 4) as u8
}

/// Four tone levels at `bin`, or half a bin higher when `sub` is 1.
fn tone_block_at(row: &[u8; FT4_BINS], bin: usize, sub: u8) -> [u8; 4] {
    let mut tones = [0u8; 4];
    for (tone, out) in tones.iter_mut().enumerate() {
        let index = bin + 2 * tone;
        *out = if sub == 0 { row[index] } else { blend(row[index], row[index + 1]) };
    }
    tones
}

fn strongest(tones: &[u8; 4]) -> u8 {
    tones[0].max(tones[1]).max(tones[2].max(tones[3]))
}

/// `row[expected] - mean(the other three)`, in the spectrum's 0.5 dB units.
fn contrast_of(tones: &[u8; 4], expected: usize) -> i16 {
    let mut sum = 0u32;
    for (index, &level) in tones.iter().enumerate() {
        if index != expected {
            sum += u32::from(level);
        }
    }
    i16::from(tones[expected]) - (sum / 3) as i16
}

/// The same as [`contrast_of`] from the four-tone [`sum`](tone_sum_cached) and the expected level:
/// `level - (sum - level) / 3`. Exact integer arithmetic, because `sum - level` is the sum of the
/// other three levels.
#[inline(always)]
fn contrast_from_sum(sum: u16, level: u8) -> i16 {
    let other = u32::from(sum) - u32::from(level);
    i16::from(level) - (other / 3) as i16
}

/// One tone level: the bin itself, or the half-bin blend of it and the next.
#[inline(always)]
fn tone_level(row: &[u8; FT4_BINS], index: usize, sub: u8) -> u8 {
    if sub == 0 {
        row[index]
    } else {
        blend(row[index], row[index + 1])
    }
}

/// Sum of the four tone levels at `bin, bin + 2, bin + 4, bin + 6`.
#[inline(always)]
fn tone_sum_direct(row: &[u8; FT4_BINS], bin: usize, sub: u8) -> u16 {
    let mut sum = 0u16;
    for tone in 0..4 {
        sum += u16::from(tone_level(row, bin + 2 * tone, sub));
    }
    sum
}

/// Sliding four-tone window sums for one ring row.
///
/// The search walks `bin` upwards, so the sum for the next bin of the same parity is the previous
/// one minus the level that left the window plus the level that entered: `w(b + 2) = w(b) - e(b) +
/// e(b + 8)`. Keeping one running sum per half-bin type and bin parity is the same integer sum a
/// 256-entry prefix would give, for 20 bytes instead of 512. Repeated tones and every intermediate
/// value are exact, so `contrast_from_sum` matches [`contrast_of`] bit for bit.
#[derive(Clone, Copy)]
struct ToneWindows {
    /// Absolute row the cached bins belong to; `i32::MIN` when unused.
    row: i32,
    /// The bin each sum is for, `[type][parity]`; `u16::MAX` when unset.
    bin: [[u16; 2]; 2],
    /// The cached four-tone sum at `bin`.
    sum: [[u16; 2]; 2],
}

impl ToneWindows {
    const EMPTY: Self = Self {
        row: i32::MIN,
        bin: [[u16::MAX; 2]; 2],
        sum: [[0; 2]; 2],
    };
}

/// Four-tone sum at `bin`, sliding [`ToneWindows`] from the last request for the same row.
#[inline(always)]
fn tone_sum_cached(
    cache: &mut ToneWindows,
    row_abs: i32,
    row: &[u8; FT4_BINS],
    bin: usize,
    sub: u8,
) -> u16 {
    if cache.row != row_abs {
        cache.row = row_abs;
        cache.bin = [[u16::MAX; 2]; 2];
    }
    let kind = usize::from(sub & 1);
    let parity = bin & 1;
    let stored = cache.bin[kind][parity];
    if stored == bin as u16 {
        return cache.sum[kind][parity];
    }
    // A prefix walk only moves forward on the same parity. Anything else (a new track's slope line,
    // a fresh sweep) recomputes the four levels directly.
    if stored == u16::MAX || usize::from(stored) > bin || !(bin - usize::from(stored)).is_multiple_of(2) {
        let sum = tone_sum_direct(row, bin, sub);
        cache.bin[kind][parity] = bin as u16;
        cache.sum[kind][parity] = sum;
        return sum;
    }
    let mut at = usize::from(stored);
    let mut sum = i32::from(cache.sum[kind][parity]);
    while at + 2 <= bin {
        sum += i32::from(tone_level(row, at + 8, sub)) - i32::from(tone_level(row, at, sub));
        at += 2;
    }
    let sum = sum as u16;
    cache.bin[kind][parity] = at as u16;
    cache.sum[kind][parity] = sum;
    sum
}

/// Data symbol index (0..87) for a frame symbol, or `None` for a sync or ramp symbol.
fn data_index(symbol: usize) -> Option<usize> {
    match symbol {
        5..=33 => Some(symbol - 5),
        38..=66 => Some(symbol - 9),
        71..=99 => Some(symbol - 13),
        _ => None,
    }
}

/// Later sync block `g` (1..=3) and its offset, when `symbol` sits in one.
fn later_sync(symbol: usize) -> Option<(usize, usize)> {
    let mut group = 1;
    while group < FT4_NUM_SYNC {
        let start = 1 + group * FT4_SYNC_OFFSET;
        if symbol >= start && symbol < start + FT4_LENGTH_SYNC {
            return Some((group, symbol - start));
        }
        group += 1;
    }
    None
}

fn visible_syms(start: i32) -> u8 {
    let mut visible = 0u8;
    let mut k = 1;
    while k <= 4 {
        if start + 2 * k >= 0 {
            visible += 1;
        }
        k += 1;
    }
    visible
}

/// `mean(|llr|) = 28`, the same integer scaling the FT8 paths use.
fn normalize_llr(llr: &mut [i8; LDPC_N]) {
    let mut sum = 0i32;
    for &value in llr.iter() {
        sum += i32::from(value.unsigned_abs());
    }
    let mean_abs = (sum / LDPC_N as i32).max(1);
    for value in llr.iter_mut() {
        *value = ((i32::from(*value) * 28) / mean_abs).clamp(-127, 127) as i8;
    }
}

/// Approximate SNR in a 2.5 kHz bandwidth from the Hann sync contrast:
/// `mean_contrast / 2 - 20`. The calibration was checked against a synthetic carrier (review,
/// 2026-12-07): a true 0 dB signal reports about `-6 dB` here, so this is a deliberately
/// conservative display estimate, not a measurement of the channel.
fn snr_from_contrast(score: i16, symbols: i16) -> i8 {
    if symbols <= 0 {
        return -26;
    }
    let average = i32::from(score) / i32::from(symbols);
    (average / 2 - 20).clamp(-128, 127) as i8
}

/// Tone-0 audio frequency in tenths of a hertz. `bin` is in the shifted row (128 = mixer centre),
/// `sub` is half a bin. One half-bin is `625/12` tenths.
fn freq_hz_tenths(center_hz: u16, bin: u16, freq_sub: u8) -> u16 {
    let steps = 2 * (i32::from(bin) - FT4_BINS as i32 / 2) + i32::from(freq_sub & 1);
    let offset = steps * 625;
    let rounded = offset + if offset >= 0 { 6 } else { -6 };
    let tenths = i32::from(center_hz) * 10 + rounded / 12;
    tenths.clamp(0, i32::from(u16::MAX)) as u16
}

const fn mix_step(hz: u16) -> u32 {
    (((hz as u64) << 32) / 24_000) as u32
}

/// One CRC-checked FT4 decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ft4Hit {
    /// 77-bit payload, MSB first. The low 3 bits of the last byte are 0.
    pub payload: [u8; 10],
    /// Tone-0 frequency in tenths of a hertz at the frame start (`1_200.0 Hz` is `12_000`). It
    /// does not follow the per-track slope.
    pub freq_hz_tenths: u16,
    /// Hop of channel symbol 0; one hop is 24 ms. Negative when the frame began before the capture.
    pub start_hop: i16,
    /// Summed sync contrast in 0.5 dB units.
    pub sync_score: i16,
    /// `(mean contrast) / 2 - 20`.
    pub snr_db: i8,
    /// The transmitted track's frequency slope at symbol 99, in `1/256` bin per symbol, referenced
    /// to [`SLOPE_REF_SYMBOL`]. This is the block-2 estimate after block 3's validation, so it may still
    /// equal [`Self::init_q8`]; see [`Self::slope_is_measured`].
    pub slope_q8: i16,
    /// The track's configured initial slope in `1/256` bin per symbol (its provenance). Compare it
    /// with [`Self::slope_q8`] before treating the slope as a measurement.
    pub init_q8: i16,
}

impl Ft4Hit {
    /// The candidate's frequency, time, score and slope provenance with the decoded payload
    /// attached.
    #[must_use]
    pub fn from_cand(cand: &Ft4StreamCand, payload: [u8; 10]) -> Self {
        Self {
            payload,
            freq_hz_tenths: cand.freq_hz_tenths,
            start_hop: cand.start_hop,
            sync_score: cand.sync_score,
            snr_db: cand.snr_db,
            slope_q8: cand.slope_q8,
            init_q8: cand.init_q8,
        }
    }

    /// Time offset from the first hop fed, in milliseconds (`start_hop * 24`).
    #[must_use]
    pub fn dt_ms(&self) -> i32 {
        i32::from(self.start_hop) * 24
    }

    /// `true` when [`Self::slope_q8`] is an independent sync measurement. When it equals
    /// [`Self::init_q8`] the receiver kept or reverted to the configured prediction, so this is
    /// `false` and the value must not be used as a measured rate.
    #[must_use]
    pub fn slope_is_measured(&self) -> bool {
        slope_is_measured(self.slope_q8, self.init_q8)
    }
}

/// One track ready for LDPC: the 174 normalised soft bits and the hit metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ft4StreamCand {
    /// Normalised soft bits. A positive LLR favours bit 0.
    pub llr: [i8; LDPC_N],
    /// The capture's `seq`, the value of the applied DSP configuration when the track began.
    /// Set by the receiver at capture time; the UI must not replace it with its current slot.
    pub seq: u8,
    /// Tone-0 audio frequency in tenths of a hertz at the frame start.
    pub freq_hz_tenths: u16,
    /// Hop of channel symbol 0; one hop is 24 ms. Negative when the frame began before the capture.
    pub start_hop: i16,
    /// Summed sync contrast in 0.5 dB units.
    pub sync_score: i16,
    /// `(mean contrast) / 2 - 20`.
    pub snr_db: i8,
    /// The transmitting track's final frequency slope in `1/256` bin per symbol, referenced to
    /// [`SLOPE_REF_SYMBOL`]. This is the block-2 estimate after block 3's validation.
    pub slope_q8: i16,
    /// The track's configured initial slope in `1/256` bin per symbol. When it equals
    /// [`Self::slope_q8`] the emitted slope is the prediction, not an independent measurement.
    pub init_q8: i16,
}

impl Ft4StreamCand {
    /// `true` when [`Self::slope_q8`] is an independent sync measurement. When it equals
    /// [`Self::init_q8`] the receiver kept or reverted to the configured prediction, so this is
    /// `false` and the value must not be used as a measured rate.
    #[must_use]
    pub fn slope_is_measured(&self) -> bool {
        slope_is_measured(self.slope_q8, self.init_q8)
    }
}

/// CRC-checked payload for one candidate. Runs in thread mode, never from the audio interrupt:
/// [`Ft4Receiver::push_24k_candidates`] does not call this.
pub fn decode_ft4_cand(ldpc: &mut Ldpc, cand: &Ft4StreamCand, max_iters: u8) -> Option<[u8; 10]> {
    // FT4 XORs the payload before the CRC; LDPC hands back that scrambled form.
    ldpc.decode(&cand.llr, max_iters).map(|payload| crate::ft4::xor_payload(&payload))
}

/// Distinct payloads remembered in one capture by [`Ft4Receiver::remember_payload`].
pub const FT4_SEEN: usize = 32;

/// Thread-mode FT4 decoder: just the shared LDPC state.
///
/// Payload de-duplication lives in [`Ft4Receiver`], so the UI thread does not need a second static
/// beside the audio slot. The audio path never touches LDPC.
#[repr(C)]
pub struct Ft4Decoder {
    ldpc: Ldpc,
}

/// `size_of::<Ft4Decoder>()`.
pub const FT4_DECODER_BYTES: usize = core::mem::size_of::<Ft4Decoder>();

impl Ft4Decoder {
    /// Zero LDPC state.
    #[must_use]
    pub const fn new() -> Self {
        Self { ldpc: Ldpc::new() }
    }

    /// Clear the LDPC state. Call at a slot boundary if the same decoder is reused.
    pub fn reset_in_place(&mut self) {
        self.ldpc.reset_in_place();
    }

    /// LDPC + CRC for one candidate; `None` when it does not check.
    ///
    /// This does not de-duplicate. Register a decoded payload with
    /// [`Ft4Receiver::remember_payload`] before emitting it.
    pub fn decode(&mut self, cand: &Ft4StreamCand, max_iters: u8) -> Option<Ft4Hit> {
        let payload = decode_ft4_cand(&mut self.ldpc, cand, max_iters)?;
        Some(Ft4Hit::from_cand(cand, payload))
    }
}

impl Default for Ft4Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// 174 LLR bytes + bookkeeping. `sync_syms` is how many sync contrasts are inside `score`;
/// `freq_sub` is the half-bin bit (`0` = integer bin, `1` = +5.208 Hz) at `sym0`. `bin0`, `sym0`
/// and `slope_q8` (`1/256` bin per symbol) place every symbol; `init_q8` is the configured slope
/// kept for the block-3 fallback. `search_unknown` selects the from-zero block-2 search.
/// `25 * 192 = 4_800`.
#[repr(C)]
struct Track {
    llr: [i8; LDPC_N],
    /// Hop of channel symbol 0. Negative when that symbol began before the first hop fed.
    start: i16,
    /// Tone-0 integer bin at [`SLOPE_REF_SYMBOL`].
    bin0: u16,
    score: i16,
    active: u8,
    done: u8,
    sync_syms: u8,
    freq_sub: u8,
    /// Reference symbol for `bin0`.
    sym0: u8,
    /// Offset from init_q8 used to demodulate the selected first block. Fits in padding.
    first_delta: i8,
    /// Current frequency slope in `1/256` bin per symbol.
    slope_q8: i16,
    /// Configured initial slope in `1/256` bin per symbol.
    init_q8: i16,
    /// `1` when this track was opened in unknown-slope mode.
    search_unknown: u8,
    /// Block 2 moved this track more than [`SLOPE_REVERT_ERASE_Q8`] from the prediction.
    /// If sync 3 reverts it, erase the second block read on that rejected line.
    slope_changed: u8,
}

impl Track {
    /// Pick the nearest of the three lines. Preserve the prediction in block 3 on a
    /// switch, so a bad second sync cannot destroy both of the first two data blocks.
    fn select_first_block(&mut self) {
        let delta = self.slope_q8 - self.init_q8;
        self.slope_changed = u8::from(delta.abs() > SLOPE_REVERT_ERASE_Q8);
        if delta.abs() <= SIDE_Q8 / 2 {
            return;
        }
        if delta < 0 {
            self.llr.copy_within(..BLOCK_BITS, 2 * BLOCK_BITS);
            self.llr.copy_within(BLOCK_BITS..2 * BLOCK_BITS, 0);
        } else {
            let (first, rest) = self.llr.split_at_mut(BLOCK_BITS);
            first.swap_with_slice(&mut rest[BLOCK_BITS..]);
        }
        self.first_delta = (delta.signum() * SIDE_Q8) as i8;
    }

    const EMPTY: Self = Self {
        llr: [0; LDPC_N],
        start: 0,
        bin0: 0,
        score: 0,
        active: 0,
        done: 0,
        sync_syms: 0,
        freq_sub: 0,
        sym0: 0,
        first_delta: 0,
        slope_q8: 0,
        init_q8: 0,
        search_unknown: 0,
        slope_changed: 0,
    };
}

const _: () = assert!(core::mem::size_of::<Track>() == 192);
const _: () = assert!(core::mem::size_of::<[Track; FT4_TRACKS]>() == 4_800);

/// Streaming FT4 receiver. Build it with [`Ft4Receiver::new`] only into a `static` or a deep host
/// stack. On the radio, carve the slot out first and call [`Ft4Receiver::init_in_place`].
#[repr(C)]
pub struct Ft4Receiver {
    ring: [[u8; FT4_BINS]; FT4_ROWS],
    /// Mean log power per row, independent of the display gain and FFT scaling.
    noise: [u8; FT4_ROWS],
    tracks: [Track; FT4_TRACKS],
    /// 256 complex points: this hop's 64 samples in the upper quarter, the windowed frame below.
    fft: [i16; 2 * FRAME],
    fe: udsp::mix::FrontEnd<AA_TAPS>,
    /// Input FIFO that restores the 640-tap filter's group delay; see [`AA_DELAY`].
    delay: [i16; AA_DELAY],
    delay_pos: u8,
    prev_half: [[i16; 2]; HOP],
    /// Sliding four-tone sums for the four sync rows, used by the acquisition sweep.
    tone_windows: [ToneWindows; 4],
    step: u32,
    center_hz: u16,
    row: u16,
    hop_fill: u16,
    search_pos: u16,
    search_left: i16,
    search_center: i16,
    threshold: i16,
    /// Configured initial frequency slope for new tracks, in `1/256` bin per symbol.
    init_slope_q8: i16,
    /// From-zero block-2 search for tracks with no configured initial slope.
    unknown_slope: bool,
    /// The applied DSP configuration's `seq`, stamped into every candidate from this capture.
    seq: u8,
    admissions: u32,
    /// The capture `seq` the `seen` table belongs to. A candidate from another capture (one
    /// queued across a boundary) must neither read nor write this table.
    seen_seq: u8,
    /// Payloads already emitted in this capture (the UI thread registers them after LDPC).
    seen: [[u8; 10]; FT4_SEEN],
    seen_len: u8,
}

/// `size_of::<Ft4Receiver>()`. Checked against the larger of the two existing receiver slots.
pub const FT4RX_BYTES: usize = core::mem::size_of::<Ft4Receiver>();
const SLOT_LIMIT: usize = if crate::stream::STREAM_BYTES > crate::waterfall::WATERFALL_BYTES {
    crate::stream::STREAM_BYTES
} else {
    crate::waterfall::WATERFALL_BYTES
};
const _: () = assert!(FT4RX_BYTES <= SLOT_LIMIT);

impl Ft4Receiver {
    /// Zero receiver, mixer centred on 1_500 Hz and the default sync threshold.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ring: [[0; FT4_BINS]; FT4_ROWS],
            noise: [0; FT4_ROWS],
            tracks: [Track::EMPTY; FT4_TRACKS],
            fft: [0; 2 * FRAME],
            fe: udsp::mix::FrontEnd::new(),
            delay: [0; AA_DELAY],
            delay_pos: 0,
            prev_half: [[0; 2]; HOP],
            tone_windows: [ToneWindows::EMPTY; 4],
            step: mix_step(DEFAULT_CENTER_HZ),
            center_hz: DEFAULT_CENTER_HZ,
            row: 0,
            hop_fill: 0,
            search_pos: SEARCH_IDLE,
            search_left: i16::MIN,
            search_center: i16::MIN,
            threshold: DEFAULT_THRESHOLD,
            init_slope_q8: 0,
            unknown_slope: false,
            seq: 0,
            admissions: 0,
            seen_seq: 0,
            seen: [[0; 10]; FT4_SEEN],
            seen_len: 0,
        }
    }

    /// First use of slot memory: zero every byte, then install the defaults.
    pub fn init_in_place(&mut self) {
        // SAFETY: the slot is being established. All-zero is a valid receiver (a zeroed
        // `FrontEnd`, an empty ring and no tracks). No field has a destructor.
        unsafe {
            core::ptr::write_bytes((self as *mut Self).cast::<u8>(), 0, core::mem::size_of::<Self>());
        }
        self.center_hz = DEFAULT_CENTER_HZ;
        self.step = mix_step(DEFAULT_CENTER_HZ);
        self.threshold = DEFAULT_THRESHOLD;
        self.init_slope_q8 = 0;
        self.unknown_slope = false;
        self.seq = 0;
        self.seen_seq = 0;
        self.tone_windows = [ToneWindows::EMPTY; 4];
        self.search_pos = SEARCH_IDLE;
        self.search_left = i16::MIN;
        self.search_center = i16::MIN;
    }

    /// Slot boundary. Clears the ring, tracks, hop, mixer, search and de-duplication list.
    /// Centre, threshold and the configured initial slope stay.
    pub fn reset_in_place(&mut self) {
        let center_hz = self.center_hz;
        let threshold = self.threshold;
        let init_slope_q8 = self.init_slope_q8;
        let unknown_slope = self.unknown_slope;
        let seq = self.seq;
        // SAFETY: same as `init_in_place`; the saved settings are plain scalars.
        unsafe {
            core::ptr::write_bytes((self as *mut Self).cast::<u8>(), 0, core::mem::size_of::<Self>());
        }
        self.center_hz = center_hz;
        self.step = mix_step(center_hz);
        self.threshold = threshold;
        self.init_slope_q8 = init_slope_q8;
        self.unknown_slope = unknown_slope;
        self.seq = seq;
        self.seen_seq = seq;
        self.tone_windows = [ToneWindows::EMPTY; 4];
        self.search_pos = SEARCH_IDLE;
        self.search_left = i16::MIN;
        self.search_center = i16::MIN;
    }

    /// Mixer centre, hertz. Covers `centre ± 1_333 Hz`; keep it at least ~1.25 kHz so the
    /// negative-frequency image of a real input stays in the anti-alias stopband. Takes effect on
    /// the next sample.
    pub fn set_center_hz(&mut self, hz: u16) {
        self.center_hz = hz;
        self.step = mix_step(hz);
    }

    /// Primary first-block sync contrast threshold (0.5 dB units, scaled to four
    /// symbols). Default 82. Also sets the background-relative rescue threshold.
    pub fn set_threshold(&mut self, threshold: i16) {
        self.threshold = threshold;
    }

    /// Initial frequency slope for new tracks, in centihertz per second. `0` (the default) is the
    /// fixed-frequency behaviour. `6000` (60 Hz/s) becomes a slope of `71` in `1/256` bin/symbol.
    pub fn set_initial_slope_c_hz_s(&mut self, slope_c_hz_s: i16) {
        self.init_slope_q8 = slope_from_c_hz_s(slope_c_hz_s);
    }

    /// Initial frequency slope for new tracks, already in `1/256` bin per symbol.
    pub fn set_initial_slope_q8(&mut self, slope_q8: i16) {
        self.init_slope_q8 = slope_q8;
    }

    /// Enable the from-zero slope search for tracks with no configured initial slope.
    ///
    /// Default `false`: `init_q8 == 0` means fixed frequency. With it on, block 2 searches
    /// ±8 bins around `bin0`; the first block still covers only the three initial lines.
    pub fn set_unknown_slope(&mut self, enable: bool) {
        self.unknown_slope = enable;
    }

    /// The capture's `seq`: the applied DSP configuration's value. Every candidate this
    /// receiver produces carries it, so a candidate queued across a slot boundary keeps the
    /// identity of the capture that produced it.
    pub fn set_seq(&mut self, seq: u8) {
        if self.seq != seq {
            self.seq = seq;
            self.seen_seq = seq;
            self.seen_len = 0;
        }
    }

    /// The capture's `seq` currently stamped into new candidates.
    #[must_use]
    pub fn seq(&self) -> u8 {
        self.seq
    }

    /// Register a decoded payload for the capture `seq` it came from. `true` when it is new in
    /// that capture, `false` when that capture already emitted it.
    ///
    /// A candidate from a different capture (one queued across a boundary) is accepted without
    /// touching this capture's table: its own table is gone, and the caller's capture-slot-keyed
    /// de-duplication decides. A mismatch must never consume the candidate or poison this table.
    pub fn remember_payload(&mut self, seq: u8, payload: &[u8; 10]) -> bool {
        if seq != self.seen_seq {
            return true;
        }
        let occupied = usize::from(self.seen_len).min(FT4_SEEN);
        if self.seen[..occupied].iter().any(|seen| seen == payload) {
            return false;
        }
        if occupied < FT4_SEEN {
            self.seen[occupied] = *payload;
            self.seen_len = (occupied + 1) as u8;
        }
        true
    }

    /// Latest raw `rel_power` row, or `None` before the first hop. Bin `128` is
    /// [`Self::center_hz`] and bins run low to high at `10.4167 Hz`; values are `0.5 dB` units.
    /// This is the decoder input (`self.ring`) and the source of the display copy.
    #[must_use]
    pub fn latest_spectrum(&self) -> Option<&[u8; FT4_BINS]> {
        if self.row == 0 {
            return None;
        }
        Some(&self.ring[usize::from(self.row - 1) % FT4_ROWS])
    }

    /// Emit a normalized display-only copy of the latest row to [`crate::wfdisp`] with FT4's
    /// `10.4167 Hz` bins. The raw row used for decoding is left untouched.
    pub fn emit_latest_spectrum(&self) {
        let Some(row) = self.latest_spectrum() else {
            return;
        };
        // Display-only copy: the raw `self.ring` stays untouched so Costas search, tracking, sync
        // scoring and LLR demodulation remain bit-for-bit identical.
        let mut bins = *row;
        let mut hist = [0u8; 256];
        let mut max_rel = 0u8;
        for &level in &bins {
            max_rel = max_rel.max(level);
            hist[usize::from(level)] = hist[usize::from(level)].saturating_add(1);
        }
        // 25th percentile, but never more than 75 dB below the strongest bin: a silent hop would
        // otherwise turn Hann sidelobes into fake bright peaks.
        let floor = display_raw_floor(&hist).max(max_rel.saturating_sub(DISP_DYNAMIC_CAP));
        for level in &mut bins {
            *level = (i16::from(*level) - i16::from(floor) + DISP_FLOOR_MARK).clamp(0, 255) as u8;
        }
        // Bin 0 is `center - 128 * 10.4167 Hz`; the waterfall hook uses millihertz.
        let start_mhz = i32::from(self.center_hz) * 1_000 - 128 * 10_417;
        // `floor_sub = FLOOR_MARK + 8` (+4 dB) aligns this strip with Stream's display floor.
        crate::wfdisp::emit_spectrum(&bins, DISP_FLOOR_SUB, start_mhz, 10_417);
    }

    /// Tracks currently holding a station (including one waiting for candidate queue room).
    #[must_use]
    pub fn active_tracks(&self) -> u8 {
        self.tracks.iter().filter(|track| track.active != 0).count() as u8
    }



    /// Tracks opened since [`Ft4Receiver::reset_in_place`]. Diagnostics for false-alarm tests.
    #[must_use]
    pub fn admissions(&self) -> u32 {
        self.admissions
    }

    /// `24_000 Hz` PCM. Ferrite's native rate; one DSP block is 192 samples, any length is fine.
    ///
    /// At symbol 99 (all 174 data bits in) each track is handed to `on_cand`, strongest sync
    /// first. Returning `false` leaves it pending until the caller has room. This never calls
    /// [`Ldpc::decode`]: decode with [`decode_ft4_cand`] or [`Ft4Decoder`] on the UI thread.
    pub fn push_24k_candidates(&mut self, samples: &[i16], on_cand: fn(&Ft4StreamCand) -> bool) {
        for &sample in samples {
            self.push_24k_sample(sample, on_cand);
        }
        self.flush_pending_cands(on_cand);
    }

    fn push_24k_sample(&mut self, sample: i16, on_cand: fn(&Ft4StreamCand) -> bool) {
        // Delay before mixing so the shorter filter keeps the 640-tap group delay ([`AA_DELAY`]).
        let at = usize::from(self.delay_pos);
        let delayed = self.delay[at];
        self.delay[at] = sample;
        self.delay_pos = if at + 1 == AA_DELAY { 0 } else { self.delay_pos + 1 };
        let Some((re, im)) = self.fe.push(delayed, &AA_LOWPASS, self.step, DECIM) else {
            return;
        };
        let fill = usize::from(self.hop_fill);
        self.fft[2 * (HOP + fill)] = re;
        self.fft[2 * (HOP + fill) + 1] = im;
        if fill + 1 < HOP {
            self.hop_fill = (fill as u16) + 1;
            self.step_search(8);
            return;
        }
        self.hop_fill = 0;
        self.finish_hop(on_cand);
    }

    fn finish_hop(&mut self, on_cand: fn(&Ft4StreamCand) -> bool) {
        // The search for the previous row is amortised over this hop's samples; this call only
        // flushes a partial sweep left by a short final block.
        self.step_search(MAX_SEARCH_POS + 1);
        if self.row >= ROW_LIMIT {
            return;
        }
        self.window_and_fft();
        self.store_spectrum();
        self.advance_tracks(on_cand);
    }

    fn window_and_fft(&mut self) {
        for n in 0..HOP {
            let re = self.fft[2 * (HOP + n)];
            let im = self.fft[2 * (HOP + n) + 1];
            self.fft[2 * n] = hann(self.prev_half[n][0], n);
            self.fft[2 * n + 1] = hann(self.prev_half[n][1], n);
            self.prev_half[n] = [re, im];
        }
        for n in 0..HOP {
            let pos = HOP + n;
            self.fft[2 * pos] = hann(self.prev_half[n][0], pos);
            self.fft[2 * pos + 1] = hann(self.prev_half[n][1], pos);
        }
        for sample in &mut self.fft[2 * WIN..] {
            *sample = 0;
        }
        let _shift = udsp::fft::cfft(&mut self.fft, FRAME);
    }

    fn store_spectrum(&mut self) {
        let row_index = usize::from(self.row) % FT4_ROWS;
        let row = &mut self.ring[row_index];
        let mut sum = 0u32;
        for (bin, out) in row.iter_mut().enumerate() {
            // Shift so row 128 is the mixer centre and the row runs low to high frequency.
            let source = (bin + FT4_BINS / 2) & (FT4_BINS - 1);
            let re = i64::from(self.fft[2 * source]);
            let im = i64::from(self.fft[2 * source + 1]);
            *out = level((re * re + im * im) as u64);
            sum += u32::from(*out);
        }
        self.noise[row_index] = (sum / FT4_BINS as u32) as u8;
    }

    fn advance_tracks(&mut self, on_cand: fn(&Ft4StreamCand) -> bool) {
        let now = usize::from(self.row);
        for index in 0..FT4_TRACKS {
            if let Some(mut llr) = self.follow_track(index, now) {
                normalize_llr(&mut llr);
                // Keep the normalised bits in the track until the queue accepts the candidate.
                self.tracks[index].llr = llr;
                self.tracks[index].done = TRACK_PENDING_CAND;
            }
        }
        self.flush_pending_cands(on_cand);

        let start = now as i32 - 8;
        if visible_syms(start) >= MIN_SYNC_SYMS {
            self.search_left = i16::MIN;
            self.search_center = self.sync_score(now, 0, 0);
            self.search_pos = 0;
        }
        self.row = self.row.saturating_add(1);
    }

    fn flush_pending_cands(&mut self, on_cand: fn(&Ft4StreamCand) -> bool) {
        loop {
            let mut best: Option<(usize, i32)> = None;
            for (index, track) in self.tracks.iter().enumerate() {
                if track.active == 0 || track.done != TRACK_PENDING_CAND {
                    continue;
                }
                let syms = i32::from(track.sync_syms.max(1));
                let mean = i32::from(track.score) * 4 / syms;
                if best.is_none_or(|(_, best_mean)| mean > best_mean) {
                    best = Some((index, mean));
                }
            }
            let Some((index, _)) = best else {
                return;
            };
            let cand = self.candidate(index);
            if on_cand(&cand) {
                self.tracks[index].done = 1;
                self.tracks[index].active = 0;
            } else {
                return;
            }
        }
    }

    /// The candidate a ready track hands to [`Self::flush_pending_cands`]: its normalised soft
    /// bits and metadata, including the track's emitted and configured slopes (provenance).
    fn candidate(&self, index: usize) -> Ft4StreamCand {
        let track = &self.tracks[index];
        Ft4StreamCand {
            llr: track.llr,
            seq: self.seq,
            freq_hz_tenths: freq_hz_tenths(self.center_hz, track.bin0, track.freq_sub),
            start_hop: track.start,
            sync_score: track.score,
            snr_db: snr_from_contrast(track.score, i16::from(track.sync_syms)),
            slope_q8: track.slope_q8,
            init_q8: track.init_q8,
        }
    }

    fn follow_track(&mut self, index: usize, now: usize) -> Option<[i8; LDPC_N]> {
        let track = &self.tracks[index];
        if track.active == 0 || track.done == TRACK_PENDING_CAND {
            return None;
        }
        let start = i32::from(track.start);
        let delta = now as i32 - start;
        if delta < 0 || delta % 2 != 0 {
            return None;
        }
        let symbol = (delta / 2) as usize;
        if symbol > FT4_NN - 1 {
            self.tracks[index].active = 0;
            return None;
        }
        let bin0 = track.bin0;
        let freq_sub = track.freq_sub;
        let sym0 = track.sym0;
        let slope_q8 = track.slope_q8;
        let (bin, sub) = slope_bin(bin0, freq_sub, sym0, slope_q8, symbol);
        let tones = tone_block_at(&self.ring[now % FT4_ROWS], bin, sub);

        if let Some(data) = data_index(symbol) {
            let mut llr = [0i8; 2];
            demap_u8_tones(&tones, &mut llr);
            let at = 2 * data;
            self.tracks[index].llr[at..at + 2].copy_from_slice(&llr);
            // Until symbol 38, blocks 2 and 3 are free. Read the same row on the two
            // side lines now: by sync 2 this row will have fallen out of the ring.
            if data < BLOCK_BITS / 2 && (slope_q8 != 0 || self.tracks[index].search_unknown != 0) {
                for (offset, delta) in [(BLOCK_BITS, -SIDE_Q8), (2 * BLOCK_BITS, SIDE_Q8)] {
                    let side = slope_q8.saturating_add(delta);
                    let (bin, sub) = slope_bin(bin0, freq_sub, sym0, side, symbol);
                    let levels = tone_block_at(&self.ring[now % FT4_ROWS], bin, sub);
                    demap_u8_tones(&levels, &mut llr);
                    self.tracks[index].llr[at + offset..at + offset + 2].copy_from_slice(&llr);
                }
            }
        }
        if let Some((group, offset)) = later_sync(symbol) {
            let contrast = i32::from(contrast_of(&tones, usize::from(FT4_COSTAS[group][offset])));
            let sum = i32::from(self.tracks[index].score) + contrast;
            self.tracks[index].score = clamp_i16(sum);
            self.tracks[index].sync_syms = self.tracks[index].sync_syms.saturating_add(1);
        }

        // Block 2 refines the slope only after its last row is stored; block 3 falls back to the
        // configured slope when it scores better. Both routines re-read the four rows and never
        // read a row newer than `now`.
        if symbol == SLOPE_ESTIMATE_AT_SYMBOL {
            self.estimate_slope(index);
            self.tracks[index].select_first_block();
        }
        if symbol == SLOPE_VALIDATE_SYMBOL {
            self.validate_slope(index);
            let track = &mut self.tracks[index];
            if track.first_delta != 0 && track.slope_q8.abs_diff(track.init_q8) <= SIDE_Q8 as u16 / 2 {
                // The initial line won after all. Restore it before symbol 71 reuses block 3.
                track.llr.copy_within(2 * BLOCK_BITS.., 0);
                track.first_delta = 0;
            }
        }

        if symbol == 99 {
            self.erase_invalid_block1(index);
        }
        // Keep blind-search noise tracks out of the LDPC queue.
        let suppressed = symbol == 99 && self.tracks[index].search_unknown != 0 && {
            let syms = i32::from(self.tracks[index].sync_syms.max(1));
            i32::from(self.tracks[index].score) * 4 / syms < i32::from(EMIT_MEAN)
        };
        let ready = symbol == 99 && self.tracks[index].done == 0 && !suppressed;
        let request = if ready { Some(self.tracks[index].llr) } else { None };
        if symbol >= FT4_NN - 1 {
            self.tracks[index].active = 0;
        }
        request
    }

    /// Only erase bits whose selected line was still too far from the final estimate.
    fn erase_invalid_block1(&mut self, index: usize) {
        let track = &mut self.tracks[index];
        if track.init_q8 == 0 && track.search_unknown == 0 {
            return;
        }
        if track.slope_q8 == track.init_q8 && track.slope_changed != 0 {
            track.llr[BLOCK_BITS..2 * BLOCK_BITS].fill(0);
        }
        let selected = i32::from(track.init_q8) + i32::from(track.first_delta);
        let shift = (i32::from(track.slope_q8) - selected).abs();
        if shift != 0 {
            for symbol in 5..=33 {
                if shift * (symbol - i32::from(track.sym0)) > SLOPE_ERASE_Q8 {
                    track.llr[2 * (symbol as usize - 5)..BLOCK_BITS].fill(0);
                    break;
                }
            }
        }
    }

    /// All lines use the same four rows, so the row background cancels. Emphasise the
    /// expected peak, penalise a louder competing tone and cap the contrast bonus at 9 dB:
    /// a deep null on an *unused* tone must not pull the slope away from the actual peaks.
    fn slope_score(&self, track: &Track, group: usize, slope: i16) -> i32 {
        let mut score = 0;
        for (offset, &expected) in FT4_COSTAS[group].iter().enumerate() {
            let symbol = 1 + group * FT4_SYNC_OFFSET + offset;
            let row = (i32::from(track.start) + 2 * symbol as i32) as usize;
            let (bin, sub) = slope_bin(track.bin0, track.freq_sub, track.sym0, slope, symbol);
            let tones = tone_block_at(&self.ring[row % FT4_ROWS], bin, sub);
            let level = i32::from(tones[usize::from(expected)]);
            let loss = i32::from(strongest(&tones)) - level;
            let contrast = i32::from(contrast_of(&tones, usize::from(expected)));
            score += 3 * level - 2 * loss + contrast.min(18);
        }
        score
    }

    /// Called at symbol 37, with the entire second sync in the ring. The baseline is
    /// 32 symbols, so 8 q8 steps move the first row by one FFT bin. Keep the coarse
    /// integer-bin search for unknown slopes, the fine grid for a configured slope.
    fn estimate_slope(&mut self, index: usize) {
        let track = &self.tracks[index];
        let initial = track.init_q8;
        let (range, step) = if initial != 0 {
            (SLOPE_KNOWN_RANGE * Q8_PER_BIN_AT_SYNC2, SLOPE_FINE_STEP_Q8)
        } else if track.search_unknown != 0 {
            (SLOPE_UNKNOWN_RANGE * Q8_PER_BIN_AT_SYNC2, Q8_PER_BIN_AT_SYNC2)
        } else {
            return;
        };
        let mut best_score = i32::MIN;
        let mut center_score = i32::MIN;
        let mut lo = initial;
        let mut hi = initial;
        let mut delta = -range;
        while delta <= range {
            let slope = initial.saturating_add(delta);
            let score = self.slope_score(track, 1, slope);
            if delta == 0 {
                center_score = score;
            }
            // Half-bin rounding creates plateaus. Never average across two disjoint peaks.
            if score > best_score {
                best_score = score;
                lo = slope;
                hi = slope;
            } else if score == best_score && slope == hi.saturating_add(step) {
                hi = slope;
            }
            delta += step;
        }
        if best_score >= center_score + SLOPE_REFINE_MARGIN {
            self.tracks[index].slope_q8 = div_round(i32::from(lo) + i32::from(hi), 2) as i16;
        }
    }

    /// Sync 3 has twice the baseline of sync 2. Search in increasing distance order so
    /// ties favour the current line. If sync 2 kept the prediction, require a margin to
    /// move it. Otherwise the prediction is still a fallback outside the local search.
    fn validate_slope(&mut self, index: usize) {
        let track = &self.tracks[index];
        let current = track.slope_q8;
        if track.init_q8 == 0 && track.search_unknown == 0 {
            return;
        }
        let mut best = current;
        let initial_score = self.slope_score(track, 2, track.init_q8);
        let mut score = if current == track.init_q8 {
            initial_score + SLOPE_REFINE_MARGIN
        } else {
            self.slope_score(track, 2, current)
        };
        for d in 1..=TRIM_Q8 {
            for delta in [-d, d] {
                let slope = current.saturating_add(delta);
                let candidate = self.slope_score(track, 2, slope);
                if candidate > score {
                    best = slope;
                    score = candidate;
                }
            }
        }
        if initial_score > score {
            best = track.init_q8;
        }
        self.tracks[index].slope_q8 = best;
    }

    fn sync_score(&mut self, now: usize, bin: usize, freq_sub: u8) -> i16 {
        let start = now as i32 - 8;
        let mut score = 0i32;
        for (offset, &expected) in FT4_COSTAS[0].iter().enumerate() {
            let row = start + 2 * (offset as i32 + 1);
            if row < 0 {
                continue;
            }
            let row_data = &self.ring[row as usize % FT4_ROWS];
            let sum = tone_sum_cached(&mut self.tone_windows[offset], row, row_data, bin, freq_sub);
            let level = tone_level(row_data, bin + 2 * usize::from(expected), freq_sub);
            score += i32::from(contrast_from_sum(sum, level));
        }
        clamp_i16(score)
    }

    /// Evaluates up to `steps` frequency positions on the half-bin grid, amortised across the
    /// next hop's samples instead of spiking one DSP block.
    fn step_search(&mut self, steps: usize) {
        if self.search_pos == SEARCH_IDLE {
            return;
        }
        let now = usize::from(self.row.saturating_sub(1));
        let start = now as i32 - 8;
        let visible = visible_syms(start);
        let mut pos = usize::from(self.search_pos);
        let mut left = self.search_left;
        let mut center = self.search_center;
        for _ in 0..steps {
            let right = if pos < MAX_SEARCH_POS {
                let (bin, sub) = split_pos(pos + 1);
                self.sync_score(now, bin, sub)
            } else {
                i16::MIN
            };
            let norm = i32::from(center) * 4 / i32::from(visible.max(1));
            // Only recheck local peaks with at least 4.25 dB mean contrast at defaults.
            if center > left && center >= right && norm >= i32::from(self.threshold) - 48 {
                let (bin, sub) = split_pos(pos);
                if norm >= i32::from(self.threshold)
                    || (visible == 4 && self.sync_excess(now, bin, sub) >= self.threshold.saturating_sub(10))
                {
                    let (bin, sub) = self.sync_center(now, pos);
                    self.admit(now as u16, start as i16, bin as u16, sub, center);
                }
            }
            left = center;
            center = right;
            if pos >= MAX_SEARCH_POS {
                self.search_pos = SEARCH_IDLE;
                return;
            }
            pos += 1;
        }
        self.search_pos = pos as u16;
        self.search_left = left;
        self.search_center = center;
    }

    /// Rescue a modest contrast peak only if all four Costas tones stand out. With the
    /// default threshold, 72 is required and three rows can contribute at most 69.
    /// Penalise other tones beating the expected one: a strong carrier is not four hops.
    fn sync_excess(&self, now: usize, bin: usize, sub: u8) -> i16 {
        let mut total = 0;
        for (i, &tone) in FT4_COSTAS[0].iter().enumerate() {
            let row = (now - 6 + 2 * i) % FT4_ROWS;
            let tones = tone_block_at(&self.ring[row], bin, sub);
            let peak = i16::from(tones[usize::from(tone)]);
            let loss = i16::from(strongest(&tones)) - peak;
            total += (peak - i16::from(self.noise[row])).min(23) - 3 * loss;
        }
        total
    }

    /// Re-centre a complete drifting sync on symbol 2. Near a Hann peak the difference
    /// between the two flanks changes by about 6 half-dB units/bin (≈40 q8/unit).
    /// Limit each vote to ±1.5 bins so a nearby station cannot dominate the fit.
    fn sync_center(&self, now: usize, pos: usize) -> (usize, u8) {
        // Below 1/16 bin/symbol the four tones drift less than a quarter bin.
        if self.init_slope_q8.unsigned_abs() < 16 || now < 6 {
            return split_pos(pos);
        }
        let base = pos as i32 * 128;
        let mut shift = 0;
        for (i, &tone) in FT4_COSTAS[0].iter().enumerate() {
            let row = &self.ring[(now - 6 + 2 * i) % FT4_ROWS];
            let delta = i as i32 + 1 - i32::from(SLOPE_REF_SYMBOL);
            let pred = base + i32::from(self.init_slope_q8) * delta;
            let center = (pred + 128) >> 8;
            let k = center + 2 * i32::from(tone);
            if k > 0 && k < FT4_BINS as i32 - 1 {
                let diff = i32::from(row[k as usize + 1]) - i32::from(row[k as usize - 1]);
                shift += (center * 256 - pred + diff * 40).clamp(-384, 384);
            }
        }
        // Average four corrections and round to the nearest half-bin (4 * 128 q8).
        let refined = ((base * 4 + shift + 256) >> 9).clamp(0, MAX_SEARCH_POS as i32);
        split_pos(refined as usize)
    }

    fn admit(&mut self, now: u16, start: i16, bin: u16, freq_sub: u8, score: i16) {
        let visible = i32::from(visible_syms(i32::from(start)).max(1));
        let norm = i32::from(score) * 4 / visible;
        if let Some(index) = self.strongest_same_freq(now, start, bin, freq_sub) {
            let syms = i32::from(self.tracks[index].sync_syms.max(1));
            let track_mean = i32::from(self.tracks[index].score) * 4 / syms;
            if norm > track_mean {
                self.install(index, start, bin, freq_sub, score);
            }
            return;
        }
        let Some(index) = self.pick_slot(now, norm.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16) else {
            return;
        };
        self.install(index, start, bin, freq_sub, score);
    }

    fn install(&mut self, index: usize, start: i16, bin: u16, freq_sub: u8, score: i16) {
        self.admissions = self.admissions.saturating_add(1);
        self.tracks[index] = Track {
            llr: [0; LDPC_N],
            start,
            bin0: bin,
            score,
            active: 1,
            done: 0,
            sync_syms: visible_syms(i32::from(start)),
            freq_sub,
            sym0: SLOPE_REF_SYMBOL,
            first_delta: 0,
            slope_q8: self.init_slope_q8,
            init_q8: self.init_slope_q8,
            search_unknown: u8::from(self.unknown_slope),
            slope_changed: 0,
        };
    }

    /// Strongest active track within ±1 half-bin and within a few rows of the same start.
    fn strongest_same_freq(&self, now: u16, start: i16, bin: u16, freq_sub: u8) -> Option<usize> {
        let pos = i32::from(bin) * 2 + i32::from(freq_sub);
        let mut best: Option<(usize, i32)> = None;
        for (index, track) in self.tracks.iter().enumerate() {
            let age = i32::from(now) - i32::from(track.start);
            if track.active == 0 || track.done != 0 || !(0..198).contains(&age) {
                continue;
            }
            // The later Costas blocks look like a fresh first block 66 rows on. Do not let that
            // phantom replace a track that is already following the true frame.
            if (i32::from(track.start) - i32::from(start)).abs() > 4 {
                continue;
            }
            let track_pos = i32::from(track.bin0) * 2 + i32::from(track.freq_sub);
            if pos.abs_diff(track_pos) > 1 {
                continue;
            }
            let syms = i32::from(track.sync_syms.max(1));
            let mean = i32::from(track.score) * 4 / syms;
            if best.is_none_or(|(_, best_mean)| mean > best_mean) {
                best = Some((index, mean));
            }
        }
        best.map(|(index, _)| index)
    }

    fn pick_slot(&mut self, now: u16, score: i16) -> Option<usize> {
        if let Some(index) = self.tracks.iter().position(|track| track.active == 0) {
            return Some(index);
        }
        self.weakest_evictable(now, score)
    }

    /// Lowest normalised sync contrast among tracks that are young enough to be replaced.
    fn weakest_evictable(&self, now: u16, score: i16) -> Option<usize> {
        let mut best: Option<(usize, i32)> = None;
        for (index, track) in self.tracks.iter().enumerate() {
            if track.active == 0 || track.done != 0 {
                continue;
            }
            let syms = i32::from(track.sync_syms.max(1));
            let track_mean = i32::from(track.score) * 4 / syms;
            let margin = evict_margin(i32::from(now) - i32::from(track.start));
            if i32::from(score) <= track_mean + margin {
                continue;
            }
            if best.is_none_or(|(_, mean)| track_mean < mean) {
                best = Some((index, track_mean));
            }
        }
        best.map(|(index, _)| index)
    }
}

impl Default for Ft4Receiver {
    fn default() -> Self {
        Self::new()
    }
}

fn split_pos(pos: usize) -> (usize, u8) {
    (pos / 2, (pos & 1) as u8)
}

fn evict_margin(age: i32) -> i32 {
    // The first sync block ends at age 8; the second sync block starts at 68.
    if age <= 9 {
        0
    } else if age < 68 {
        10
    } else {
        24
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ft4rx_slope_q8_accumulates_under_half_bin() {
        // ±120 Hz/s in steps that hit many quantisation fractions. A symbol period is 48 ms, so
        // `1 bin/symbol` is 217.0 Hz/s and a q8 step is 21700/256 = 84.77 cHz/s.
        let mut rate = -12_000i16;
        while rate <= 12_000 {
            let slope_q8 = slope_from_c_hz_s(rate);
            let mut delta = 0i32;
            while delta < FT4_NN as i32 {
                let symbol = (i32::from(SLOPE_REF_SYMBOL) + delta) as usize;
                let (bin, sub) = slope_bin(128, 0, SLOPE_REF_SYMBOL, slope_q8, symbol);
                let got_q8 = (bin as i32 - 128) * 256 + i32::from(sub) * 128;
                // Exact position in q8 units is rate * 256 * delta / 21_700.
                let lhs = i64::from(got_q8) * 21_700;
                let rhs = i64::from(rate) * 256 * i64::from(delta);
                assert!(
                    (lhs - rhs).abs() <= 128 * 21_700,
                    "rate {rate} cHz/s, delta {delta}: off by more than half a bin"
                );
                delta += 1;
            }
            rate += 7;
        }
    }

    #[test]
    fn ft4rx_slope_conversion_is_bin_per_symbol() {
        assert_eq!(slope_from_c_hz_s(0), 0);
        assert_eq!(slope_from_c_hz_s(6_000), 71); // 60 Hz/s
        assert_eq!(slope_from_c_hz_s(-6_000), -71);
        assert_eq!(slope_from_c_hz_s(4_500), 53); // 45 Hz/s
    }

    #[test]
    fn ft4rx_row_limit_stops_before_the_i16_start_wraps() {
        let mut rx = Ft4Receiver::new();
        rx.row = ROW_LIMIT;
        rx.finish_hop(|_| true);
        assert_eq!(rx.row, ROW_LIMIT);
        assert!(rx.row < i16::MAX as u16);
    }

    /// Paint one sync symbol on the ring: the four FT4 tones at `slope_q8`, with the expected
    /// Costas tone high and the other three low.
    fn paint_sync(
        rx: &mut Ft4Receiver,
        start: i32,
        symbol: usize,
        bin0: u16,
        sym0: u8,
        slope_q8: i16,
        expected: u8,
    ) {
        let row = (start + 2 * symbol as i32) as usize;
        let (bin, sub) = slope_bin(bin0, 0, sym0, slope_q8, symbol);
        let row = &mut rx.ring[row % FT4_ROWS];
        row.fill(10);
        for tone in 0..4 {
            let index = bin + 2 * tone;
            let level = if tone == usize::from(expected) { 200 } else { 10 };
            row[index] = level;
            if sub == 1 {
                row[index + 1] = level;
            }
        }
    }

    fn slope_track(bin0: u16, init_q8: i16, current_q8: i16, unknown: u8) -> Track {
        let mut track = Track::EMPTY;
        track.start = 0;
        track.bin0 = bin0;
        track.sym0 = SLOPE_REF_SYMBOL;
        track.slope_q8 = current_q8;
        track.init_q8 = init_q8;
        track.search_unknown = unknown;
        track.active = 1;
        track
    }

    /// The emitted candidate carries the track's final slope and its configured initial slope, so a
    /// caller can tell an independent sync measurement from the configured prediction. A slope
    /// equal to the initial one (including the unknown sentinel) is not a measurement.
    #[test]
    fn ft4rx_candidate_carries_the_track_slope_provenance() {
        let mut rx = Ft4Receiver::new();
        // Block 2 moved a configured 71 off to 83: an independent measurement.
        rx.tracks[0] = slope_track(100, 71, 83, 0);
        let cand = rx.candidate(0);
        assert_eq!((cand.slope_q8, cand.init_q8), (83, 71));
        assert!(cand.slope_is_measured(), "a refined slope is a measurement");

        // Block 2 kept (or block 3 reverted to) the configured 71.
        rx.tracks[0] = slope_track(100, 71, 71, 0);
        let cand = rx.candidate(0);
        assert_eq!((cand.slope_q8, cand.init_q8), (71, 71));
        assert!(!cand.slope_is_measured(), "slope_q8 == init_q8 is the prediction, not a measurement");

        // The old FT8 entry uses the unknown sentinel for both slopes.
        rx.tracks[0] = slope_track(100, SLOPE_UNKNOWN_Q8, SLOPE_UNKNOWN_Q8, 0);
        let cand = rx.candidate(0);
        assert!(!cand.slope_is_measured(), "the unknown sentinel is not a measurement");
    }

    #[test]
    fn ft4rx_estimate_slope_waits_for_block2_rows_and_refines() {
        let mut rx = Ft4Receiver::new();
        rx.tracks[0] = slope_track(100, 71, 71, 0);
        // True slope 80 (q8) is a small refinement of the configured 71.
        for (offset, &expected) in FT4_COSTAS[1].iter().enumerate() {
            paint_sync(&mut rx, 0, SLOPE_ESTIMATE_SYMBOL + offset, 100, SLOPE_REF_SYMBOL, 80, expected);
        }
        // Symbol 34 is too early: rows 35..37 are not in the ring yet.
        let _ = rx.follow_track(0, 2 * SLOPE_ESTIMATE_SYMBOL);
        assert_eq!(rx.tracks[0].slope_q8, 71, "estimated before block 2 was complete");
        // Symbol 37 has all four rows; the estimate must move off the initial slope.
        let _ = rx.follow_track(0, 2 * SLOPE_ESTIMATE_AT_SYMBOL);
        assert_eq!(rx.tracks[0].slope_q8, 80, "block-2 estimate did not refine the slope");
    }

    #[test]
    fn ft4rx_estimate_slope_acquires_a_twenty_hz_s_error() {
        let mut rx = Ft4Receiver::new();
        // Configured 95 q8 (~80 Hz/s), true 71 q8 (~60 Hz/s): the ±20 Hz/s RS-44 residual.
        rx.tracks[0] = slope_track(100, 95, 95, 0);
        for (offset, &expected) in FT4_COSTAS[1].iter().enumerate() {
            paint_sync(&mut rx, 0, SLOPE_ESTIMATE_SYMBOL + offset, 100, SLOPE_REF_SYMBOL, 71, expected);
        }
        let _ = rx.follow_track(0, 2 * SLOPE_ESTIMATE_AT_SYMBOL);
        let got = rx.tracks[0].slope_q8;
        assert!((got - 71).abs() <= 1, "block-2 estimate landed at {got}, not 71");
    }

    #[test]
    fn ft4rx_erases_only_the_misread_part_of_block1() {
        let mut rx = Ft4Receiver::new();
        // Configured 95 q8, refined 71 q8. Shift 24 q8 per symbol; the one-bin limit is passed
        // from symbol 13 on, so data symbols 8..28 of block 1 (LLR 16..57) are erased.
        rx.tracks[0] = slope_track(100, 95, 71, 0);
        rx.tracks[0].llr.fill(7);
        rx.erase_invalid_block1(0);
        assert!(rx.tracks[0].llr[..16].iter().all(|&v| v == 7), "early block 1 erased");
        assert!(rx.tracks[0].llr[16..58].iter().all(|&v| v == 0), "late block 1 kept");
        assert!(rx.tracks[0].llr[58..].iter().all(|&v| v == 7), "block 2/3 touched");

        // No correction, or the zero-slope path: nothing is erased.
        for (init, slope) in [(95, 95), (0, 0)] {
            rx.tracks[0] = slope_track(100, init, slope, 0);
            rx.tracks[0].llr.fill(7);
            rx.erase_invalid_block1(0);
            assert!(rx.tracks[0].llr.iter().all(|&v| v == 7), "erased without a correction");
        }

        // Block 3 reverted a block-2 change: block 2 was read on the rejected line.
        rx.tracks[0] = slope_track(100, 95, 95, 0);
        rx.tracks[0].slope_changed = 1;
        rx.tracks[0].llr.fill(7);
        rx.erase_invalid_block1(0);
        assert!(rx.tracks[0].llr[..58].iter().all(|&v| v == 7), "block 1 erased on revert");
        assert!(rx.tracks[0].llr[58..116].iter().all(|&v| v == 0), "rejected block 2 kept");
        assert!(rx.tracks[0].llr[116..].iter().all(|&v| v == 7), "block 3 erased on revert");
    }

    #[test]
    fn ft4rx_default_threshold_is_82() {
        assert_eq!(DEFAULT_THRESHOLD, 82);
        let rx = Ft4Receiver::new();
        assert_eq!(rx.threshold, DEFAULT_THRESHOLD);
        let mut rx = Ft4Receiver::new();
        rx.init_in_place();
        assert_eq!(rx.threshold, DEFAULT_THRESHOLD);
        rx.set_threshold(100);
        rx.reset_in_place();
        assert_eq!(rx.threshold, 100, "reset must keep the configured threshold");
    }

    #[test]
    fn ft4rx_unknown_mode_erases_its_misread_block1() {
        let mut rx = Ft4Receiver::new();
        // Unknown-slope track: block 1 was read at the fixed bin (`init_q8 == 0`) and block 2
        // moved it to 20 q8. The one-bin limit is passed from symbol 15, so data symbols 10..28
        // of block 1 (LLR 20..57) are erased.
        rx.tracks[0] = slope_track(100, 0, 20, 1);
        rx.tracks[0].llr.fill(7);
        rx.erase_invalid_block1(0);
        assert!(rx.tracks[0].llr[..20].iter().all(|&v| v == 7), "early block 1 erased");
        assert!(rx.tracks[0].llr[20..58].iter().all(|&v| v == 0), "late block 1 kept");
        assert!(rx.tracks[0].llr[58..].iter().all(|&v| v == 7), "block 2/3 touched");

        // No slope move, or the fixed-frequency mode: nothing is erased.
        for (slope, unknown) in [(0, 1), (20, 0)] {
            rx.tracks[0] = slope_track(100, 0, slope, unknown);
            rx.tracks[0].llr.fill(7);
            rx.erase_invalid_block1(0);
            assert!(rx.tracks[0].llr.iter().all(|&v| v == 7), "erased without a move");
        }
    }

    #[test]
    fn ft4rx_unknown_mode_gates_low_mean_candidates_at_symbol_99() {
        let mut rx = Ft4Receiver::new();
        // 60 * 4 / 12 = 20, below the gate.
        rx.tracks[0] = slope_track(100, 0, 0, 1);
        rx.tracks[0].start = 0;
        rx.tracks[0].score = 60;
        rx.tracks[0].sync_syms = 12;
        assert!(rx.follow_track(0, 198).is_none(), "weak unknown track emitted");
        assert_eq!(rx.tracks[0].done, 0);

        // The same contrast on a fixed-frequency or configured-slope track is not gated.
        rx.tracks[0] = slope_track(100, 0, 0, 0);
        rx.tracks[0].start = 0;
        rx.tracks[0].score = 60;
        rx.tracks[0].sync_syms = 12;
        assert!(rx.follow_track(0, 198).is_some(), "fixed track gated");

        // 90 * 4 / 12 = 30, exactly the gate.
        rx.tracks[0] = slope_track(100, 0, 0, 1);
        rx.tracks[0].start = 0;
        rx.tracks[0].score = 90;
        rx.tracks[0].sync_syms = 12;
        assert!(rx.follow_track(0, 198).is_some(), "strong unknown track gated");
    }

    #[test]
    fn ft4rx_validate_slope_reverts_to_the_initial_slope() {
        let mut rx = Ft4Receiver::new();
        rx.tracks[0] = slope_track(100, 71, 120, 0);
        for (offset, &expected) in FT4_COSTAS[2].iter().enumerate() {
            paint_sync(&mut rx, 0, SLOPE_VALIDATE_SYMBOL - 3 + offset, 100, SLOPE_REF_SYMBOL, 71, expected);
        }
        let _ = rx.follow_track(0, 2 * SLOPE_VALIDATE_SYMBOL);
        assert_eq!(rx.tracks[0].slope_q8, 71, "block 3 did not revert the bad slope");
    }

    fn xorshift(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    /// The sliding four-tone sums and `contrast_from_sum` agree with the direct tone block and
    /// `contrast_of` for every bin, half-bin, tone and a new row. This pins the arithmetic the
    /// prefix (running-sum) search replaced.
    #[test]
    fn ft4rx_tone_windows_match_direct_contrast() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut rx = Ft4Receiver::new();
        for trial in 0..24i32 {
            let ri = (trial as usize) % FT4_ROWS;
            for value in rx.ring[ri].iter_mut() {
                *value = (xorshift(&mut state) % 206) as u8;
            }
            let row = rx.ring[ri];
            let row_abs = trial * 7_919;
            for bin in 0..=FT4_BINS - 8 {
                for sub in 0..2u8 {
                    let tones = tone_block_at(&row, bin, sub);
                    let sum = tone_sum_cached(&mut rx.tone_windows[0], row_abs, &row, bin, sub);
                    assert_eq!(sum, tone_sum_direct(&row, bin, sub), "bin {bin} sub {sub}");
                    for expected in 0..4usize {
                        let level = tone_level(&row, bin + 2 * expected, sub);
                        assert_eq!(
                            contrast_from_sum(sum, level),
                            contrast_of(&tones, expected),
                            "row {trial} bin {bin} sub {sub} tone {expected}"
                        );
                    }
                }
            }
        }
    }

    /// Direct `sync_score` used as the reference for the sliding-window version.
    fn sync_score_direct(rx: &Ft4Receiver, now: usize, bin: usize, sub: u8) -> i16 {
        let start = now as i32 - 8;
        let mut score = 0i32;
        for (offset, &expected) in FT4_COSTAS[0].iter().enumerate() {
            let row = start + 2 * (offset as i32 + 1);
            if row < 0 {
                continue;
            }
            let tones = tone_block_at(&rx.ring[row as usize % FT4_ROWS], bin, sub);
            score += i32::from(contrast_of(&tones, usize::from(expected)));
        }
        clamp_i16(score)
    }

    /// A whole search sweep, in the order `step_search` visits positions, matches the direct
    /// scorer. This exercises the per-row cache across the four sync rows and half-bin types.
    #[test]
    fn ft4rx_sync_score_matches_direct_sweep() {
        let mut state = 0x0fed_cba9_8765_4321u64;
        let mut rx = Ft4Receiver::new();
        for row in rx.ring.iter_mut() {
            for value in row.iter_mut() {
                *value = (xorshift(&mut state) % 206) as u8;
            }
        }
        for now in 8..40usize {
            assert_eq!(rx.sync_score(now, 0, 0), sync_score_direct(&rx, now, 0, 0));
            for pos in 0..MAX_SEARCH_POS {
                let (bin, sub) = split_pos(pos + 1);
                assert_eq!(
                    rx.sync_score(now, bin, sub),
                    sync_score_direct(&rx, now, bin, sub),
                    "now {now} pos {}",
                    pos + 1
                );
            }
        }
    }

    // 24 kHz real PCM, continuous phase, with independent symbol timing and fractional bin offsets.
    // Gaussian-like noise at 24 kHz: S/N in 2500 Hz = A²/(2 sigma²) * 12000/2500.
    fn noisy_frame(seed: u64, snr: f64, error: i16, fade: bool) -> bool {
        extern crate std;
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut random = || (xorshift(&mut state) >> 32) as f64 / 4_294_967_296.0;
        let mut payload = [0; 10];
        for b in &mut payload {
            *b = (random() * 256.0) as u8;
        }
        payload[9] &= 0xf8;
        let mut tones = [0; FT4_NN];
        crate::ft4::encode_tones(&payload, &mut tones);
        let sign = if seed & 1 == 0 { -1 } else { 1 };
        let rate = 55 * sign;
        let mut rx = Ft4Receiver::new();
        rx.set_initial_slope_c_hz_s((rate + sign * error) * 100);
        let base = 550.0 + random() * 1800.0;
        let start = 12_000 + (random() * 1152.0) as usize;
        let mut phase = random() * core::f64::consts::TAU;
        let amplitude = 2000.0 * (2.0 * 2500.0 / 12000.0 * 10f64.powf(snr / 10.0)).sqrt();
        let mut samples = [0i16; 192];
        for block in 0..720 {
            for (i, sample) in samples.iter_mut().enumerate() {
                let n = block * 192 + i;
                let t = n.saturating_sub(start);
                let mut voltage = (random() + random() + random() + random() - 2.0) * 3464.1;
                if n >= start && t / 1152 < FT4_NN {
                    let sym = t / 1152;
                    let hz = base + f64::from(tones[sym]) * (125.0 / 6.0)
                        + f64::from(rate) * t as f64 / 24_000.0;
                    phase += core::f64::consts::TAU * hz / 24_000.0;
                    let gain = if fade && sym <= 4 { 0.5 } else { 1.0 };
                    voltage += gain * amplitude * phase.sin();
                }
                *sample = voltage as i16;
            }
            rx.push_24k_candidates(&samples, |_| false);
        }
        // Refusing the callback keeps the candidates pending so we can check every CRC.
        let mut found = false;
        for (i, tr) in rx.tracks.iter().enumerate() {
            if tr.done == TRACK_PENDING_CAND {
                if let Some(hit) = Ft4Decoder::new().decode(&rx.candidate(i), 25) {
                    assert_eq!(hit.payload, payload);
                    found = true;
                }
            }
        }
        found
    }

    #[test]
    fn ft4rx_noisy_satellite_with_doppler_error_and_faded_sync() {
        extern crate std;
        // True drift ±55 Hz/s. Error is relative to its magnitude. Reuse the same payloads,
        // time offsets, frequencies and noise samples across all five cases.
        for (snr, error, fade, minimum) in [
            (-10.0, 0, false, 30),
            (-8.0, 20, false, 34),
            (-8.0, -20, false, 34),
            (-5.0, 0, true, 26),
            (-12.0, 0, false, 9),
        ] {
            let hits = (101..=140).filter(|&seed| noisy_frame(seed, snr, error, fade)).count();
            std::println!("{snr} dB, drift error {error} Hz/s, faded sync {fade}: {hits}/40");
            assert!(hits >= minimum, "only {hits}/40 at {snr} dB, error {error}, fade {fade}");
        }
    }

    #[test]
    fn ft4rx_revert_restores_first_block_before_third_block_overwrites_it() {
        for (init, delta, unknown) in [(71, 24, 0), (71, -24, 0), (0, -24, 1)] {
            let mut rx = Ft4Receiver::new();
            let track = &mut rx.tracks[0];
            *track = slope_track(100, init, init + delta, unknown);
            track.llr[..BLOCK_BITS].fill(7);
            track.llr[BLOCK_BITS..2 * BLOCK_BITS].fill(-11);
            track.llr[2 * BLOCK_BITS..].fill(11);
            track.select_first_block();
            assert_eq!(track.llr[..BLOCK_BITS], [11 * delta.signum() as i8; BLOCK_BITS]);
            track.llr[BLOCK_BITS..2 * BLOCK_BITS].fill(42);
            for (i, &expected) in FT4_COSTAS[2].iter().enumerate() {
                paint_sync(&mut rx, 0, 67 + i, 100, SLOPE_REF_SYMBOL, init, expected);
            }
            let _ = rx.follow_track(0, 2 * SLOPE_VALIDATE_SYMBOL);
            rx.tracks[0].llr[2 * BLOCK_BITS..].fill(3);
            rx.erase_invalid_block1(0);
            assert_eq!(rx.tracks[0].llr[..BLOCK_BITS], [7; BLOCK_BITS]);
            assert_eq!(rx.tracks[0].llr[BLOCK_BITS..2 * BLOCK_BITS], [0; BLOCK_BITS]);
            assert_eq!(rx.tracks[0].llr[2 * BLOCK_BITS..], [3; BLOCK_BITS]);
        }
    }
}
