//! Streaming FT8 receiver (architecture B).
//!
//! `24_000 Hz` `i16` PCM is resampled to `6_400 Hz`, Hann-windowed, and turned into a 400-bin
//! log-power spectrum (`6.25 Hz` per bin, `80 ms` hop, `160 ms` analysis window). A 13-row ring
//! keeps the seven Costas tones of the first sync block on a 2× time grid. Up to 25 tracks then
//! pull soft bits out of the live hop and run LDPC as soon as symbol 71 is in (`~11.5 s`).
//! Each track may sit on an integer bin or half a bin higher (`+3.125 Hz`) without extra RAM.
//!
//! # Memory
//!
//! The FFT workspace and the LDPC decoder share one 2,048-byte [`Scratch`] union. A hop fills
//! `scratch.fft[512..1024]`, the windowed 1,024-point frame is transformed, the spectrum row is
//! stored, and only then does `Ldpc::decode` reuse those bytes. The previous hop's unwindowed
//! samples live in `prev_half`; there is no second 512-sample buffer.
//!
//! ```text
//! ring 5,200 + tracks 4,600 + prev_half 1,024 + scratch 2,048
//!   + resampler 34 + dedup 251 + header 13 = 13,170
//! ```
//!
//! [`StreamReceiver::init_in_place`] and [`StreamReceiver::reset_in_place`] write through the
//! reference. Assigning `*slot = StreamReceiver::new()` would put a second 13 KiB temporary on
//! the stack (ferrite#73).

use core::mem::ManuallyDrop;

use crate::constants::COSTAS;
use crate::ldpc::{demap_u8_tones, Ldpc};

/// Spectrum bins. `6_400 Hz / 1024 = 6.25 Hz`, so bin `k` is `k * 6.25 Hz` and bin 399 is just under 2.5 kHz.
pub const BINS: usize = 400;
/// Display bins: 0–3000 Hz at 6.25 Hz. The decoder still uses only [`BINS`]; the extra 80 bins are
/// quantized for the waterfall display and never enter the Costas/LDPC search.
pub const DISPLAY_BINS: usize = 480;
/// Soft-decision tracks kept at once. 25 is the largest count whose `seen` list still fits the slot.
pub const TRACKS: usize = 25;
/// Spectrum rows in the ring: seven Costas symbols at two hops each, plus the row being written.
pub const ROWS: usize = 13;
/// Decoder-slot budget shared with the rest of Ferrite (`decoders::BUDGET`).
pub const SLOT_BUDGET: usize = 13 * 1024;

const HOP: usize = 512;
const FRAME: usize = 1024;
/// One slot plus margin. `400 * 80 ms = 32 s`. Reset at the slot boundary; rows do not grow the struct.
const ROW_LIMIT: u16 = 400;
const DEFAULT_THRESHOLD: i16 = 40;
const DEFAULT_SEARCH_UNTIL: u16 = 48;
const DEFAULT_MIN_BIN: u16 = 16;
const DEFAULT_ITERS: u8 = 20;
/// Costas symbols that must sit inside the capture before a track opens.
/// Three keeps a strong station whose first symbols started before the capture (DT about −1.2 s)
/// on the right symbol clock. Two symbols is a noise spike once the sum is scaled up to seven.
const MIN_SYNC_SYMS: u8 = 3;
/// Bins used for the per-hop noise floor (`200 Hz .. 2_500 Hz`).
const FLOOR_LO: usize = 32;
/// 25th percentile of the `368` passband bins. Fits in the `u8` histogram counters.
const FLOOR_RANK: u8 = ((BINS - FLOOR_LO) / 4) as u8;
/// `6.0206 / 256` in Q16. Turns `log2` Q8 into 0.5 dB units (`2` units = `1 dB` of power).
const LOG2_Q8_TO_HALF_DB: i64 = 1541;
/// Stored value of the estimated noise floor: `24 * 0.5 dB = 12 dB` of margin below it.
const FLOOR_MARK: i16 = 24;
/// `real_power` yields `power <= 2^33`, so this relative log lives in `0..=205`.
const REL_MAX: u8 = 205;
/// 75 dB, in 0.5 dB units. Caps how far below the strongest bin the floor may sit.
const DYNAMIC_CAP: u8 = 150;

/// Relative `6.0206 * log2(power)` in 0.5 dB units, without the block-floating-point shift.
/// The shift is the same for every bin of a hop, so it cancels in `level - floor`.
pub(crate) fn rel_power(power: u64) -> u8 {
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

fn clamp_i16(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// Hann sample `w(n) = (1 - cos(2π n / 1024)) / 2`, from the shared quarter-wave table (`n * 4` steps of 4096).
fn apply_hann(sample: i16, n: usize) -> i16 {
    let (cos, _) = udsp::trig::cos_sin((n * 4) & 4095);
    let weight = (32_768 - cos) >> 1;
    ((i32::from(sample) * weight) >> 15) as i16
}

/// Eight tone levels at `bin`, or half a bin higher when `freq_sub` is 1.
///
/// A true half-bin tone splits the Hann main lobe across `row[i]` and `row[i + 1]`.
/// `(a + b + 2 * min(a, b)) / 4` returns that lobe (`a ≈ b ≈ P` → `P`) and pulls an
/// adjacent integer tone down to `(P + 3 * floor) / 4`, so the Gray bit between them
/// is no longer a tie.
fn tone_block_at(row: &[u8; BINS], bin: usize, freq_sub: u8) -> [u8; 8] {
    let mut tones = [0u8; 8];
    for tone in 0..8 {
        let index = bin + tone;
        tones[tone] = if freq_sub == 0 {
            row[index]
        } else {
            let a = u16::from(row[index]);
            let b = u16::from(row[index + 1]);
            ((a + b + 2 * a.min(b)) / 4) as u8
        };
    }
    tones
}

/// Negative when the Costas tone sits on a Hann skirt (`tones[tone] < tones[tone ± 1]`).
/// A real sync tone is the local peak, so the penalty is zero and the threshold is unchanged.
fn skirt_penalty(tones: &[u8; 8], tone: usize) -> i16 {
    let expected = i16::from(tones[tone]);
    let mut max_nb = 0i16;
    let mut saw = false;
    if tone > 0 {
        max_nb = i16::from(tones[tone - 1]);
        saw = true;
    }
    if tone < 7 {
        let right = i16::from(tones[tone + 1]);
        if !saw || right > max_nb {
            max_nb = right;
        }
        saw = true;
    }
    if !saw {
        return 0;
    }
    let delta = expected - max_nb;
    if delta < 0 { delta } else { 0 }
}

/// `row[bin + tone] - mean(the other seven tones)`, in the spectrum's 0.5 dB units.
fn contrast_of(tones: &[u8; 8], tone: usize) -> i16 {
    let mut sum = 0u32;
    for (index, &level) in tones.iter().enumerate() {
        if index != tone {
            sum += u32::from(level);
        }
    }
    i16::from(tones[tone]) - (sum / 7) as i16
}

fn data_index(symbol: usize) -> Option<usize> {
    match symbol {
        7..=35 => Some(symbol - 7),
        43..=71 => Some(symbol - 14),
        _ => None,
    }
}

fn later_costas(symbol: usize) -> bool {
    matches!(symbol, 36..=42 | 72..=78)
}

/// Average Costas contrast in 0.5 dB units, then the ft8_lib map `(signal - noise) / 2 - 26`.
fn snr_from_contrast(score: i16, symbols: i16) -> i8 {
    if symbols <= 0 {
        return -26;
    }
    let average = i32::from(score) / i32::from(symbols);
    (average / 2 - 26).clamp(-128, 127) as i8
}

/// `mean(|llr|) ≈ 28`, the same integer scaling the waterfall Min-Sum path uses.
fn normalize_llr(llr: &mut [i8; 174]) {
    let mut sum = 0i32;
    for &value in llr.iter() {
        sum += i32::from(value.unsigned_abs());
    }
    let mean_abs = (sum / 174).max(1);
    for value in llr.iter_mut() {
        *value = ((i32::from(*value) * 28) / mean_abs).clamp(-127, 127) as i8;
    }
}

// --- polyphase resampling ---------------------------------------------------
//
// `6_400 / 24_000 = 4 / 15` and `6_400 / 12_000 = 8 / 15`. Both filters live on the 96 kHz grid
// (24 kHz × 4, or 12 kHz × 8): a 64-tap Hamming-windowed sinc, cutoff ≈ 2_900 Hz. Each polyphase
// branch is normalised to DC gain 1 (sum `32_767`) so the branch selection does not amplitude-modulate.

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

/// `PHASES` branches of `TAPS` coefficients. `PHASES * TAPS` is the full 96 kHz impulse response.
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
        // Rounding leaves the branch a few LSBs off unity. The centre tap absorbs it.
        let fixed = out[phase][peak_at] as i32 + (32_767 - acc);
        out[phase][peak_at] = round_i16(fixed as f64);
        phase += 1;
    }
    out
}

/// 24 kHz → 6.4 kHz, four branches of 16 taps.
static POLY_TAPS: [[i16; 16]; 4] = poly_taps::<4, 16>();
/// 12 kHz → 6.4 kHz, eight branches of 8 taps (same 64-tap, 96 kHz prototype).
static POLY_TAPS_12: [[i16; 8]; 8] = poly_taps::<8, 8>();

const fn branch_sum_ok<const PHASES: usize, const TAPS: usize>(table: &[[i16; TAPS]; PHASES]) -> bool {
    let mut phase = 0;
    while phase < PHASES {
        let mut sum = 0i32;
        let mut tap = 0;
        while tap < TAPS {
            sum += table[phase][tap] as i32;
            tap += 1;
        }
        if sum != 32_767 {
            return false;
        }
        phase += 1;
    }
    true
}

const _: () = assert!(branch_sum_ok(&POLY_TAPS));
const _: () = assert!(branch_sum_ok(&POLY_TAPS_12));

/// Newest sample is `hist[newest]`. `taps[0]` multiplies it (causal branch, `h[phase + step * k]`).
fn dot_hist(hist: &[i16; 16], newest: usize, taps: &[i16]) -> i16 {
    let mut acc = 0i64;
    for (lag, &tap) in taps.iter().enumerate() {
        let index = (newest + 16 - lag) % 16;
        acc += i64::from(hist[index]) * i64::from(tap);
    }
    (acc >> 15).clamp(-32_768, 32_767) as i16
}

/// Output `n` sits on high-rate index `15 n`. Phase is that index mod the upsampling factor; the
/// matching input index mod 15 is the key below (see the comment on [`poly_taps`]).
fn phase_24(index: u8) -> Option<usize> {
    match index {
        0 => Some(0),
        3 => Some(3),
        7 => Some(2),
        11 => Some(1),
        _ => None,
    }
}

fn phase_12(index: u8) -> Option<usize> {
    match index {
        0 => Some(0),
        1 => Some(7),
        3 => Some(6),
        5 => Some(5),
        7 => Some(4),
        9 => Some(3),
        11 => Some(2),
        13 => Some(1),
        _ => None,
    }
}

/// `in_count` is the input index modulo 15, not a free-running sample count.
/// A `u16` wraps at 65_536 (`65536 % 15 == 1`), and both `65535` and `0` are phase-0, so every
/// wrap emitted an extra sample. At 24 kHz that is five phase slips per 15 s slot.
#[repr(C)]
pub(crate) struct Resampler {
    hist: [i16; 16],
    in_count: u8,
    pos: u8,
}

impl Resampler {
    pub(crate) const ZERO: Self = Self { hist: [0; 16], in_count: 0, pos: 0 };

    /// One 24 kHz input sample; returns a 6.4 kHz output on the four phases that produce one.
    pub(crate) fn push_24k(&mut self, sample: i16) -> Option<i16> {
        let newest = usize::from(self.pos);
        self.hist[newest] = sample;
        self.pos = ((newest + 1) % 16) as u8;
        let index = self.in_count;
        self.in_count = if index + 1 == 15 { 0 } else { index + 1 };
        let phase = phase_24(index)?;
        Some(dot_hist(&self.hist, newest, &POLY_TAPS[phase]))
    }
}

// --- spectrum quantiser -----------------------------------------------------

/// 25th percentile of `hist`. Counters saturate at 255; rank [`FLOOR_RANK`] is 92, so the stop
/// happens before a saturated bucket can hide a later one.
fn raw_floor(hist: &[u8; 216]) -> u8 {
    let mut covered = 0u8;
    for (rel, &count) in hist.iter().enumerate() {
        covered = covered.saturating_add(count);
        if covered >= FLOOR_RANK {
            return rel as u8;
        }
    }
    0
}

/// One `real_power` pass. `rel` is written straight into the row, the passband (`bin >= FLOOR_LO`)
/// fills an exact histogram, then the row is rescaled so the floor sits at [`FLOOR_MARK`].
/// The floor is not allowed more than [`DYNAMIC_CAP`] (75 dB) below the strongest passband bin:
/// a silent hop would otherwise map Hann sidelobes to large fake peaks.
fn quantize(fft: &[i16; FRAME], row: &mut [u8; BINS], disp: &mut [u8; DISPLAY_BINS]) {
    let mut hist = [0u8; 216];
    let mut max_rel = 0u8;
    udsp::fft::real_power(fft, HOP, 0, 1, DISPLAY_BINS, |bin, power| {
        let rel = rel_power(power);
        disp[bin] = rel;
        if bin < BINS {
            row[bin] = rel;
            if bin >= FLOOR_LO {
                max_rel = max_rel.max(rel);
                hist[usize::from(rel)] = hist[usize::from(rel)].saturating_add(1);
            }
        }
    });
    let floor = raw_floor(&hist).max(max_rel.saturating_sub(DYNAMIC_CAP));
    let floor = i16::from(floor);
    for level in row.iter_mut() {
        let scaled = i16::from(*level) - floor + FLOOR_MARK;
        *level = scaled.clamp(0, 255) as u8;
    }
    for level in disp.iter_mut() {
        let scaled = i16::from(*level) - floor + FLOOR_MARK;
        *level = scaled.clamp(0, 255) as u8;
    }
}

fn window_frame(prev: &mut [i16; HOP], fft: &mut [i16; FRAME]) {
    for i in 0..HOP {
        let old = prev[i];
        let current = fft[HOP + i];
        prev[i] = current;
        fft[i] = apply_hann(old, i);
        fft[HOP + i] = apply_hann(current, HOP + i);
    }
}

// --- tracks -----------------------------------------------------------------

/// 174 LLR bytes + bookkeeping. `sync_syms` is how many Costas contrasts are inside `score`
/// (7 after the first block, then one per symbol of the middle and final blocks) so a new
/// candidate can be compared with an older track on mean contrast. `freq_sub` reuses the old
/// pad byte: `0` is an integer bin, `1` is `+3.125 Hz`. `25 * 184 = 4_600`.
#[repr(C)]
struct Track {
    llr: [i8; 174],
    /// Hop of Costas symbol 0. Negative when that symbol began before the first hop fed.
    start: i16,
    bin: u16,
    score: i16,
    active: u8,
    done: u8,
    sync_syms: u8,
    freq_sub: u8,
}

impl Track {
    const EMPTY: Self = Self {
        llr: [0; 174],
        start: 0,
        bin: 0,
        score: 0,
        active: 0,
        done: 0,
        sync_syms: 0,
        freq_sub: 0,
    };
}

const _: () = assert!(core::mem::size_of::<Track>() == 184);
const _: () = assert!(core::mem::size_of::<[Track; TRACKS]>() == 4_600);

struct DecodeRequest {
    llr: [i8; 174],
    bin: u16,
    freq_sub: u8,
    start: i16,
    score: i16,
    symbols: i16,
}

/// One CRC-checked decode. `snr_db` is the approximate FT8 SNR in a 2.5 kHz bandwidth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamHit {
    /// 77-bit payload, MSB first. The low 3 bits of the last byte are 0.
    pub payload: [u8; 10],
    /// Base bin of tone 0. Integer frequency is `bin * 6.25 Hz`; [`Self::freq_sub`] adds half a bin.
    pub bin: u16,
    /// `0` = integer bin, `1` = `+3.125 Hz`.
    pub freq_sub: u8,
    /// Hop of Costas symbol 0, 80 ms each. Negative when the symbol began before the capture.
    pub start_row: i16,
    /// Sum of Costas contrasts in 0.5 dB units (first block, plus whichever later blocks had arrived).
    pub sync_score: i16,
    /// `(mean contrast) / 2 - 26`, matching ft8_lib's `(signal - noise) / 2 - 26`.
    pub snr_db: i8,
}

impl StreamHit {
    /// Tone-0 frequency in tenths of a hertz (`1_503.125 Hz` is `15_031`).
    #[must_use]
    pub fn freq_hz_tenths(&self) -> u16 {
        freq_hz_tenths(self.bin, self.freq_sub)
    }
}

/// Tone-0 frequency in tenths of a hertz (`1_503.125 Hz` is `15_031`).
fn freq_hz_tenths(bin: u16, freq_sub: u8) -> u16 {
    let steps = u32::from(bin) * 2 + u32::from(freq_sub & 1);
    let tenths = (steps * 125 + 2) / 4;
    tenths.min(u32::from(u16::MAX)) as u16
}

/// One track ready for LDPC, copied out of the interrupt. Symbols `0..71` hold all 58 data symbols.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ft8StreamCand {
    /// Normalised soft bits. A positive LLR favours bit 0.
    pub llr: [i8; 174],
    /// Tone-0 frequency in tenths of a hertz.
    pub freq_hz_tenths: u16,
    /// Hop of Costas symbol 0, 80 ms each. Negative when the symbol began before the capture.
    pub start_row: i16,
    /// Sum of Costas contrasts in 0.5 dB units.
    pub sync_score: i16,
    /// `(mean contrast) / 2 - 26`.
    pub snr_db: i8,
}

/// CRC-checked payload for one candidate. Runs in thread mode (`.slow_text` on the radio), never from the
/// audio interrupt: [`StreamReceiver::push_24k_candidates`] does not call this.
pub fn decode_stream_cand(ldpc: &mut Ldpc, cand: &Ft8StreamCand, max_iters: u8) -> Option<[u8; 10]> {
    ldpc.decode(&cand.llr, max_iters)
}

const SEARCH_IDLE: u16 = u16::MAX;
const MAX_SEARCH_POS: usize = (BINS - 8) * 2;
const TRACK_PENDING_CAND: u8 = 2;

/// What a finished hop reports. The candidate arm never reads [`Scratch::ldpc`].
///
/// Candidates use a function pointer, not `dyn FnMut`: a trait-object vtable is an unnamed
/// constant and would sit in slow flash, which the audio interrupt must not read. Returning
/// `false` leaves the candidate pending in its track until the queue has room.
enum Out<'a> {
    Hit(&'a mut dyn FnMut(StreamHit)),
    Cand(fn(&Ft8StreamCand) -> bool),
}

/// FFT frame and LDPC state, one at a time.
///
/// `fft` is `[i16; 1024]` in natural sample order. [`udsp::fft::cfft`] reads it as 512 interleaved
/// `(re, im)` pairs, and for a real frame packed `z[k] = x[2k] + i x[2k+1]` that *is* sample order:
/// flat index `n` is time sample `x[n]`. After the spectrum row is stored the bytes are free, and
/// [`Ldpc::decode`] writes every belief and every check message before reading them.
#[repr(C)]
union Scratch {
    fft: [i16; FRAME],
    ldpc: ManuallyDrop<Ldpc>,
}

const _: () = assert!(core::mem::size_of::<Scratch>() == 2_048);
const _: () = assert!(core::mem::align_of::<Scratch>() == 2);

/// Streaming FT8 receiver. Build it with [`StreamReceiver::new`] only into a `static` or a deep host
/// stack. On the radio, carve the slot out first and call [`StreamReceiver::init_in_place`].
#[repr(C)]
pub struct StreamReceiver {
    ring: [[u8; BINS]; ROWS],
    tracks: [Track; TRACKS],
    prev_half: [i16; HOP],
    scratch: Scratch,
    resample: Resampler,
    seen: [[u8; 10]; TRACKS],
    seen_len: u8,
    max_iters: u8,
    threshold: i16,
    search_until: u16,
    min_bin: u16,
    row: u16,
    hop_fill: u16,
    search_pos: u16,
    search_left: i16,
    search_center: i16,
    /// LSB / inverted spectrum: tone `t` is read from bin `7 - t`.
    invert: bool,
    _pad: u8,
}

/// `size_of::<StreamReceiver>()`. Checked against [`SLOT_BUDGET`] at compile time.
pub const STREAM_BYTES: usize = core::mem::size_of::<StreamReceiver>();
const _: () = assert!(STREAM_BYTES <= SLOT_BUDGET);

impl StreamReceiver {
    /// Zero receiver with the default search (`threshold` 40, first-symbol row ≤ 48, bins from 100 Hz,
    /// 20 LDPC iterations). Fine as a `static` initialiser. Do not assign the returned value into an
    /// existing slot: that copies 13 KiB through the stack.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ring: [[0; BINS]; ROWS],
            tracks: [Track::EMPTY; TRACKS],
            prev_half: [0; HOP],
            scratch: Scratch { fft: [0; FRAME] },
            resample: Resampler::ZERO,
            seen: [[0; 10]; TRACKS],
            seen_len: 0,
            max_iters: DEFAULT_ITERS,
            threshold: DEFAULT_THRESHOLD,
            search_until: DEFAULT_SEARCH_UNTIL,
            min_bin: DEFAULT_MIN_BIN,
            row: 0,
            hop_fill: 0,
            search_pos: SEARCH_IDLE,
            search_left: i16::MIN,
            search_center: i16::MIN,
            invert: false,
            _pad: 0,
        }
    }

    /// First use of slot memory: defaults, then a full clear. Writes every byte through `self`.
    pub fn init_in_place(&mut self) {
        self.threshold = DEFAULT_THRESHOLD;
        self.search_until = DEFAULT_SEARCH_UNTIL;
        self.min_bin = DEFAULT_MIN_BIN;
        self.max_iters = DEFAULT_ITERS;
        self.invert = false;
        self.reset_in_place();
    }

    /// Slot boundary. Clears the ring, the tracks, the hop, the resampler phase and the dedup list.
    /// The threshold, the search window, the minimum bin and the iteration cap stay as set.
    pub fn reset_in_place(&mut self) {
        for row in &mut self.ring {
            row.fill(0);
        }
        for track in &mut self.tracks {
            *track = Track::EMPTY;
        }
        self.prev_half.fill(0);
        // SAFETY: `Scratch::fft` is a plain `[i16; 1024]`. Filling it defines the shared bytes.
        // `Ldpc` is not live across this call, and it has no destructor (`ManuallyDrop`).
        unsafe { self.scratch.fft.fill(0) };
        self.resample = Resampler::ZERO;
        for payload in &mut self.seen {
            payload.fill(0);
        }
        self.seen_len = 0;
        self.row = 0;
        self.hop_fill = 0;
        self.search_pos = SEARCH_IDLE;
        self.search_left = i16::MIN;
        self.search_center = i16::MIN;
    }

    /// Minimum summed Costas contrast (seven tones, 0.5 dB units) required to open a track.
    pub fn set_threshold(&mut self, threshold: i16) {
        self.threshold = threshold;
    }

    /// Latest hop at which Costas symbol 0 may start. Earlier hops, including ones before the
    /// capture (`start < 0`), are searched as well.
    pub fn set_search_until(&mut self, row: u16) {
        self.search_until = row;
    }

    /// Lowest base bin to search. Clamped to `0..=BINS - 8`. Default `16` (100 Hz).
    pub fn set_min_bin(&mut self, min_bin: u16) {
        let max = (BINS - 8) as u16;
        self.min_bin = if min_bin > max { max } else { min_bin };
    }

    /// LDPC check-node sweeps. `20` is the default. `0` accepts only a codeword already present in the LLRs.
    pub fn set_max_iters(&mut self, iters: u8) {
        self.max_iters = iters;
    }

    /// `false` (default) is standard USB: tones `0..7` sit low to high. `true` maps tone `t` to `7 - t`
    /// in Costas scoring and in the Gray soft bits (lower sideband, or a swapped I/Q pair).
    pub fn set_invert_tones(&mut self, invert: bool) {
        self.invert = invert;
    }

    /// Ferrite's native rate. `192` samples is one 8 ms DSP block; any length is fine.
    ///
    /// `emit` runs synchronously when a payload checks, and must not call back into this receiver.
    #[inline]
    pub fn push_24k(&mut self, samples: &[i16], mut emit: impl FnMut(StreamHit)) {
        self.feed_24k(samples, &mut emit);
    }

    /// Same resampler, FFT, Costas search and track step as [`Self::push_24k`], but at symbol 71 the 174
    /// normalised LLRs are handed to `on_cand` (strongest sync first) and freed once accepted. Does not touch
    /// [`Scratch`]'s LDPC state: the interrupt stays bounded, and a thread-mode task decodes with [`decode_stream_cand`].
    ///
    /// Symbols `0..71` already hold all 58 data symbols, so symbol 78 is not waited for.
    #[inline]
    pub fn push_24k_candidates(&mut self, samples: &[i16], on_cand: fn(&Ft8StreamCand) -> bool) {
        self.pump_24k(samples, &mut Out::Cand(on_cand));
        self.flush_pending_cands(on_cand);
    }

    /// `12_000 Hz` PCM, resampled 8:15 onto the same 6.4 kHz grid.
    #[inline]
    pub fn push_12k(&mut self, samples: &[i16], mut emit: impl FnMut(StreamHit)) {
        self.feed_12k(samples, &mut emit);
    }

    /// `6_400 Hz` PCM already on the FFT grid. Bypasses the resampler.
    #[inline]
    pub fn push_6400(&mut self, samples: &[i16], mut emit: impl FnMut(StreamHit)) {
        self.feed_6400(samples, &mut emit);
    }

    /// One 400-bin log-power row, same contract as the original `ft8-stream` feed.
    /// The scale is 0.5 dB units with the noise floor near [`FLOOR_MARK`].
    #[inline]
    pub fn feed_spectrum(&mut self, spectrum: &[u8; BINS], mut emit: impl FnMut(StreamHit)) {
        self.ingest_row(spectrum, &mut emit);
    }

    fn feed_24k(&mut self, samples: &[i16], emit: &mut dyn FnMut(StreamHit)) {
        self.pump_24k(samples, &mut Out::Hit(emit));
    }

    fn pump_24k(&mut self, samples: &[i16], emit: &mut Out) {
        for &sample in samples {
            self.push_24k_sample(sample, emit);
        }
    }

    fn feed_12k(&mut self, samples: &[i16], emit: &mut dyn FnMut(StreamHit)) {
        let mut out = Out::Hit(emit);
        for &sample in samples {
            self.push_12k_sample(sample, &mut out);
        }
    }

    fn feed_6400(&mut self, samples: &[i16], emit: &mut dyn FnMut(StreamHit)) {
        let mut out = Out::Hit(emit);
        for &sample in samples {
            self.push_6400_sample(sample, &mut out);
        }
    }

    fn push_24k_sample(&mut self, sample: i16, emit: &mut Out) {
        if let Some(output) = self.resample.push_24k(sample) {
            self.push_6400_sample(output, emit);
        }
    }

    fn push_12k_sample(&mut self, sample: i16, emit: &mut Out) {
        let newest = self.stash(sample);
        let index = self.take_phase();
        let Some(phase) = phase_12(index) else {
            return;
        };
        let output = dot_hist(&self.resample.hist, newest, &POLY_TAPS_12[phase]);
        self.push_6400_sample(output, emit);
    }

    /// Input phase `0..14`. The next sample after `14` is `0`, so `65536` never appears and the
    /// `4:15` / `8:15` grids do not slip.
    fn take_phase(&mut self) -> u8 {
        let index = self.resample.in_count;
        self.resample.in_count = if index + 1 == 15 { 0 } else { index + 1 };
        index
    }

    fn stash(&mut self, sample: i16) -> usize {
        let newest = usize::from(self.resample.pos);
        self.resample.hist[newest] = sample;
        self.resample.pos = ((newest + 1) % 16) as u8;
        newest
    }

    fn push_6400_sample(&mut self, sample: i16, emit: &mut Out) {
        let fill = usize::from(self.hop_fill);
        // SAFETY: between hops only the upper 512 samples are an accumulator. `Ldpc::decode`
        // has already finished (it runs at the end of the previous hop, before the next sample).
        unsafe { self.scratch.fft[HOP + fill] = sample };
        if fill + 1 < HOP {
            self.hop_fill = (fill as u16) + 1;
            self.step_search(2);
            return;
        }
        self.hop_fill = 0;
        self.finish_hop(emit);
    }

    fn finish_hop(&mut self, emit: &mut Out) {
        self.step_search(MAX_SEARCH_POS + 1);
        if self.row >= ROW_LIMIT {
            return;
        }
        self.window_current_hop();
        // SAFETY: the frame is the fft view, fully written by `window_current_hop`.
        // The returned shift is constant across the hop and cancels when the row is normalised.
        let _shift = udsp::fft::cfft(unsafe { &mut self.scratch.fft }, HOP);
        self.store_spectrum();
        self.advance_tracks(emit);
    }

    fn window_current_hop(&mut self) {
        // SAFETY: `prev_half` and `scratch.fft` do not overlap. The upper half of `fft` holds this
        // hop's unwindowed samples; `prev_half` holds the previous hop, still unwindowed.
        let prev = self.prev_half.as_mut_ptr();
        let fft = unsafe { self.scratch.fft.as_mut_ptr() };
        unsafe { window_frame(&mut *prev.cast::<[i16; HOP]>(), &mut *fft.cast::<[i16; FRAME]>()) };
    }

    fn store_spectrum(&mut self) {
        let row_index = usize::from(self.row) % ROWS;
        // SAFETY: reads the finished FFT and writes `ring[row]`. Those regions do not alias.
        // The floor estimate uses a 216-bin histogram on the stack, not a second spectrum buffer.
        let fft = unsafe { self.scratch.fft.as_ptr() };
        let row = self.ring.as_mut_ptr();
        let mut disp = [0u8; DISPLAY_BINS];
        unsafe { quantize(&*fft.cast::<[i16; FRAME]>(), &mut *row.add(row_index), &mut disp) };
        // `FLOOR_MARK + 8` (+4 dB) aligns Stream's display floor with Waterfall's `FLOOR_LIFT = 8`.
        crate::wfdisp::emit_spectrum(&disp, FLOOR_MARK as u8 + 8, 0, 6_250);
    }

    fn ingest_row(&mut self, spectrum: &[u8; BINS], emit: &mut dyn FnMut(StreamHit)) {
        self.step_search(MAX_SEARCH_POS + 1);
        if self.row >= ROW_LIMIT {
            return;
        }
        self.ring[usize::from(self.row) % ROWS].copy_from_slice(spectrum);
        self.advance_tracks(&mut Out::Hit(emit));
    }

    fn advance_tracks(&mut self, emit: &mut Out) {
        let now = usize::from(self.row);
        for index in 0..TRACKS {
            if let Some(mut request) = self.follow_track(index, now) {
                normalize_llr(&mut request.llr);
                match emit {
                    Out::Hit(found) => {
                        let iters = self.max_iters;
                        // SAFETY: the spectrum row is already in `ring`. `Ldpc::decode` writes `posterior`
                        // and `messages` in full before any read, so a stale FFT pattern in the union is irrelevant.
                        // The two views are never borrowed together: `follow_track` has returned.
                        let decoded = unsafe { &mut self.scratch.ldpc }.decode(&request.llr, iters);
                        if let Some(payload) = decoded {
                            self.take_decode(index, &request, payload, found);
                        }
                    }
                    Out::Cand(_) => {
                        // Symbol 71 already has every data symbol. Hold the normalised LLRs in the track
                        // until `flush_pending_cands` hands them to the queue, and do not touch `scratch.ldpc`.
                        self.tracks[index].llr = request.llr;
                        self.tracks[index].done = TRACK_PENDING_CAND;
                    }
                }
            }
        }
        if let Out::Cand(on_cand) = emit {
            self.flush_pending_cands(*on_cand);
        }
        let start = now as i32 - 12;
        if visible_syms(start) >= MIN_SYNC_SYMS && start <= i32::from(self.search_until) {
            let min_pos = usize::from(self.min_bin).min(BINS - 8) * 2;
            let (bin0, sub0) = split_pos(min_pos);
            self.search_left = i16::MIN;
            self.search_center = self.sync_score(now, bin0, sub0);
            self.search_pos = min_pos as u16;
        }
        self.row = self.row.saturating_add(1);
    }

    fn flush_pending_cands(&mut self, on_cand: fn(&Ft8StreamCand) -> bool) {
        loop {
            let mut best: Option<(usize, i32)> = None;
            for (index, track) in self.tracks.iter().enumerate() {
                if track.active == 0 || track.done != TRACK_PENDING_CAND {
                    continue;
                }
                let syms = i32::from(track.sync_syms.max(1));
                let mean = i32::from(track.score) * 7 / syms;
                if best.is_none_or(|(_, best_mean)| mean > best_mean) {
                    best = Some((index, mean));
                }
            }
            let Some((index, _)) = best else {
                return;
            };
            let cand = {
                let t = &self.tracks[index];
                Ft8StreamCand {
                    llr: t.llr,
                    freq_hz_tenths: freq_hz_tenths(t.bin, t.freq_sub),
                    start_row: t.start,
                    sync_score: t.score,
                    snr_db: snr_from_contrast(t.score, i16::from(t.sync_syms)),
                }
            };
            if on_cand(&cand) {
                self.tracks[index].done = 1;
                self.tracks[index].active = 0;
            } else {
                return;
            }
        }
    }

    fn follow_track(&mut self, index: usize, now: usize) -> Option<DecodeRequest> {
        if self.tracks[index].active == 0 || self.tracks[index].done == TRACK_PENDING_CAND {
            return None;
        }
        let start = i32::from(self.tracks[index].start);
        let delta = now as i32 - start;
        if delta < 0 || delta % 2 != 0 {
            return None;
        }
        let symbol = (delta / 2) as usize;
        let row = start + delta;
        let bin = usize::from(self.tracks[index].bin);
        let freq_sub = self.tracks[index].freq_sub;
        // A hop before the capture is an erasure: the soft bits stay 0 and this Costas symbol
        // does not move the score. The symbol index is still the true one, so later hops line up.
        if row >= 0 {
            let mut tones = tone_block_at(&self.ring[row as usize % ROWS], bin, freq_sub);
            if self.invert {
                tones.reverse();
            }
            if let Some(data) = data_index(symbol) {
                let mut llr = [0i8; 3];
                demap_u8_tones(&tones, &mut llr);
                let at = 3 * data;
                self.tracks[index].llr[at..at + 3].copy_from_slice(&llr);
            }
            if later_costas(symbol) {
                let added = i32::from(contrast_of(&tones, usize::from(COSTAS[symbol % 36])));
                let sum = i32::from(self.tracks[index].score) + added;
                self.tracks[index].score = clamp_i16(sum);
                self.tracks[index].sync_syms = self.tracks[index].sync_syms.saturating_add(1);
            }
        }
        let ready = symbol == 71 || (symbol == 78 && self.tracks[index].done == 0);
        let request = if ready {
            Some(DecodeRequest {
                llr: self.tracks[index].llr,
                bin: self.tracks[index].bin,
                freq_sub,
                start: self.tracks[index].start,
                score: self.tracks[index].score,
                symbols: i16::from(self.tracks[index].sync_syms),
            })
        } else {
            None
        };
        if symbol >= 78 {
            self.tracks[index].active = 0;
        }
        request
    }

    fn take_decode(&mut self, index: usize, request: &DecodeRequest, payload: [u8; 10], emit: &mut dyn FnMut(StreamHit)) {
        // The codeword is already out. Keeping the track until symbol 78 only blocked the slot
        // for another 0.56 s (symbols 72..=78).
        self.tracks[index].done = 1;
        self.tracks[index].active = 0;
        if !self.remember(&payload) {
            return;
        }
        emit(StreamHit {
            payload,
            bin: request.bin,
            freq_sub: request.freq_sub,
            start_row: request.start,
            sync_score: request.score,
            snr_db: snr_from_contrast(request.score, request.symbols),
        });
    }

    /// `true` when `payload` was not emitted earlier in this slot.
    fn remember(&mut self, payload: &[u8; 10]) -> bool {
        let occupied = usize::from(self.seen_len).min(TRACKS);
        if self.seen[..occupied].iter().any(|seen| seen == payload) {
            return false;
        }
        if occupied < TRACKS {
            self.seen[occupied] = *payload;
            self.seen_len = (occupied + 1) as u8;
        }
        true
    }

    fn sync_score(&self, now: usize, bin: usize, freq_sub: u8) -> i16 {
        let start = now as i32 - 12;
        let mut score = 0i32;
        for (offset, &tone) in COSTAS.iter().enumerate() {
            let row = start + 2 * offset as i32;
            if row < 0 {
                continue;
            }
            let mut tones = tone_block_at(&self.ring[row as usize % ROWS], bin, freq_sub);
            if self.invert {
                tones.reverse();
            }
            let contrast = i32::from(contrast_of(&tones, usize::from(tone)));
            score += contrast + i32::from(skirt_penalty(&tones, usize::from(tone)));
        }
        clamp_i16(score)
    }

    /// Evaluates up to `steps` positions on the half-bin grid (`2 * bin + freq_sub`), amortising
    /// the 7-row Costas search across the 512 samples of the next hop instead of spiking one 8 ms block.
    fn step_search(&mut self, steps: usize) {
        if self.search_pos == SEARCH_IDLE {
            return;
        }
        let now = usize::from(self.row.saturating_sub(1));
        let start = now as i32 - 12;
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
            // `center` is the sum over the symbols that were inside the capture. Scale it back to
            // a 7-symbol block so a clipped Costas still meets the same per-symbol threshold.
            let norm = i32::from(center) * 7 / i32::from(visible.max(1));
            if visible >= MIN_SYNC_SYMS && norm >= i32::from(self.threshold) && center > left && center >= right {
                let (bin, sub) = split_pos(pos);
                self.admit(now as u16, start as i16, bin as u16, sub, center);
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

    fn admit(&mut self, now: u16, start: i16, bin: u16, freq_sub: u8, score: i16) {
        // One station, one track, until the middle Costas block. An earlier hop often crosses
        // `threshold` when one or two data tones land on `COSTAS`, and that phantom used to keep
        // its own slot because only `start` within one row was merged.
        // `score` is the raw sum. Tracks are ranked on the 7-symbol equivalent, so a 4-symbol
        // fragment does not lose to a full block of the same per-symbol contrast.
        let visible = i32::from(visible_syms(i32::from(start)).max(1));
        let norm = i32::from(score) * 7 / visible;
        if let Some(index) = self.strongest_same_freq(now, bin, freq_sub) {
            let syms = i32::from(self.tracks[index].sync_syms.max(1));
            let track_mean = i32::from(self.tracks[index].score) * 7 / syms;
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
        self.tracks[index] = Track {
            llr: [0; 174],
            start,
            bin,
            score,
            active: 1,
            done: 0,
            sync_syms: visible_syms(i32::from(start)),
            freq_sub,
        };
    }

    /// Strongest active track within ±1 half-bin that has not reached the middle Costas block.
    fn strongest_same_freq(&self, now: u16, bin: u16, freq_sub: u8) -> Option<usize> {
        let pos = i32::from(bin) * 2 + i32::from(freq_sub);
        let mut best: Option<(usize, i32)> = None;
        for (index, track) in self.tracks.iter().enumerate() {
            let age = i32::from(now) - i32::from(track.start);
            // Scalar compare, not `Range::contains`: that range would sit in slow flash on the DSP path.
            #[allow(clippy::manual_range_contains)]
            if track.active == 0 || track.done != 0 || age < 0 || age >= 72 {
                continue;
            }
            let track_pos = i32::from(track.bin) * 2 + i32::from(track.freq_sub);
            if pos.abs_diff(track_pos) > 1 {
                continue;
            }
            let syms = i32::from(track.sync_syms.max(1));
            let mean = i32::from(track.score) * 7 / syms;
            if best.is_none_or(|(_, best_mean)| mean > best_mean) {
                best = Some((index, mean));
            }
        }
        best.map(|(index, _)| index)
    }

    fn pick_slot(&self, now: u16, score: i16) -> Option<usize> {
        if let Some(index) = self.tracks.iter().position(|track| track.active == 0) {
            return Some(index);
        }
        self.weakest_evictable(now, score)
    }

    /// Lowest normalised sync contrast among active tracks, young and locked together.
    ///
    /// `track_mean` is the track's contrast scaled back to a 7-symbol Costas block. A candidate
    /// replaces that track when `score > track_mean + margin`. Margin is 0 while the track is
    /// still inside its first block, 10 once it is only carrying that block through the data
    /// symbols, and 24 after the middle Costas block has started to confirm it. One young track
    /// must not freeze every older noise track.
    fn weakest_evictable(&self, now: u16, score: i16) -> Option<usize> {
        let mut best: Option<(usize, i32)> = None;
        for (index, track) in self.tracks.iter().enumerate() {
            if track.active == 0 || track.done != 0 {
                continue;
            }
            let syms = i32::from(track.sync_syms.max(1));
            let track_mean = i32::from(track.score) * 7 / syms;
            let margin = evict_margin(i32::from(now) - i32::from(track.start), track.sync_syms);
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

fn split_pos(pos: usize) -> (usize, u8) {
    (pos / 2, (pos & 1) as u8)
}

fn visible_syms(start: i32) -> u8 {
    let mut n = 0u8;
    for k in 0..7 {
        if start + 2 * k >= 0 {
            n += 1;
        }
    }
    n
}

fn evict_margin(age: i32, _sync_syms: u8) -> i32 {
    // Age is in hops from symbol 0. The middle Costas block starts at hop 72. A partial first
    // block has `sync_syms < 7`, so the margin follows age rather than that count.
    if age <= 13 {
        0
    } else if age < 72 {
        10
    } else {
        24
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn osc(n: u32, step: u32) -> i16 {
        let (_cos, sin) = udsp::trig::cos_sin((n.wrapping_mul(step) & 4095) as usize);
        // Full scale clamps the Hann main lobe, so the centre and ±1 bin all read 255.
        (sin >> 6) as i16
    }

    fn peak(rx: &StreamReceiver) -> (usize, u8) {
        assert!(rx.row > 0, "no hop completed");
        let row = &rx.ring[(usize::from(rx.row) - 1) % ROWS];
        let mut best_bin = 0;
        let mut best = 0u8;
        for (bin, &level) in row.iter().enumerate() {
            if level > best {
                best = level;
                best_bin = bin;
            }
        }
        (best_bin, best)
    }

    #[test]
    fn polyphase_branches_sum_to_unity() {
        assert!(branch_sum_ok(&POLY_TAPS));
        assert!(branch_sum_ok(&POLY_TAPS_12));
    }

    #[test]
    fn init_installs_defaults_and_reset_keeps_them() {
        let mut rx = StreamReceiver::new();
        rx.set_threshold(200);
        rx.set_search_until(10);
        rx.set_min_bin(40);
        rx.set_max_iters(5);
        rx.init_in_place();
        assert_eq!(rx.threshold, DEFAULT_THRESHOLD);
        assert_eq!(rx.search_until, DEFAULT_SEARCH_UNTIL);
        assert_eq!(rx.min_bin, DEFAULT_MIN_BIN);
        assert_eq!(rx.max_iters, DEFAULT_ITERS);
        rx.set_threshold(180);
        rx.reset_in_place();
        assert_eq!(rx.threshold, 180);
        assert_eq!(rx.row, 0);
        assert_eq!(rx.hop_fill, 0);
        assert_eq!(rx.seen_len, 0);
    }

    #[test]
    fn sine_lands_on_its_bin_at_every_input_rate() {
        // 1_500 Hz is an integer step of the 4_096-point table at 24 kHz, 12 kHz and, via the
        // resampler, 6.25 Hz bin 240. 1_200 Hz is exact at 6_400 Hz (step 768 → bin 192).
        let mut rx = StreamReceiver::new();
        let mut n = 0u32;
        let mut buf = [0i16; 192];
        while n < 12_000 {
            for sample in &mut buf {
                *sample = osc(n, 256);
                n += 1;
            }
            rx.push_24k(&buf, |_| {});
        }
        let (bin, level) = peak(&rx);
        assert_eq!(bin, 240, "24 kHz peak {bin} level {level}");
        assert!(level > 60, "24 kHz peak level {level}");

        rx.init_in_place();
        for n0 in (0..6_144u32).step_by(192) {
            for (k, sample) in buf.iter_mut().enumerate() {
                *sample = osc(n0 + k as u32, 512);
            }
            rx.push_12k(&buf, |_| {});
        }
        let (bin, level) = peak(&rx);
        assert_eq!(bin, 240, "12 kHz peak {bin} level {level}");
        assert!(level > 60, "12 kHz peak level {level}");

        rx.init_in_place();
        for n0 in (0..3_072u32).step_by(192) {
            for (k, sample) in buf.iter_mut().enumerate() {
                *sample = osc(n0 + k as u32, 768);
            }
            rx.push_6400(&buf, |_| {});
        }
        let (bin, level) = peak(&rx);
        assert_eq!(bin, 192, "6.4 kHz peak {bin} level {level}");
        assert!(level > 60, "6.4 kHz peak level {level}");
    }

    #[test]
    fn phase_counter_stays_on_the_bin_past_one_u16() {
        // 70_080 = 365 * 192 > 65_536. The old `u16` index wrapped five times per slot and slipped phase.
        let mut rx = StreamReceiver::new();
        let mut buf = [0i16; 192];
        for n0 in (0..70_080u32).step_by(192) {
            for (k, sample) in buf.iter_mut().enumerate() {
                *sample = osc(n0 + k as u32, 256);
            }
            rx.push_24k(&buf, |_| {});
        }
        assert!(rx.resample.in_count < 15);
        let (bin, level) = peak(&rx);
        assert_eq!(bin, 240, "wrapped peak {bin} level {level}");
        assert!(level > 60, "wrapped peak level {level}");
    }
}
