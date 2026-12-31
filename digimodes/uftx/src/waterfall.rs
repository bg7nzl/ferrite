//! Batch FT8 receiver (architecture A).
//!
//! `24_000 Hz` real PCM is mixed to complex baseband with [`udsp::mix::FrontEnd`] (64 taps) and
//! decimated, then a 256-point complex FFT writes one 80 ms hop of a 4-bit log waterfall. At the
//! end of the slot a 21-symbol Costas search, soft-bit normalisation and the shared LDPC decoder
//! turn that waterfall into CRC-checked payloads.
//!
//! Sampling and decoding never run together, so the mixer, the FFT frame and the LDPC state share
//! one [`PhaseScratch`] union. The waterfall itself is `178 × 64` bytes (14.24 s at 80 ms, two
//! 4-bit bins per byte).
//!
//! # Modes
//!
//! - [`WaterfallMode::Wide`]: decimate by 15 to 1,600 Hz. Passband `center ± 400 Hz`, 6.25 Hz bins,
//!   tone stride 1. CQ / sub-band monitor.
//! - [`WaterfallMode::Zoom2x`]: the same 1,600 Hz frontend, then a 12-tap 2:1 baseband decimator to
//!   800 Hz. Passband `center ± 200 Hz`, 3.125 Hz sub-bins (128 real samples zero-padded to 256),
//!   tone stride 2. QSO target lock. A 64-tap low-pass at 24 kHz cannot reject the 600 Hz alias.
//!
//! Both modes keep two hops per symbol (2× time). [`WaterfallReceiver::init_in_place`] and
//! [`WaterfallReceiver::reset_in_place`] write through the reference. Assigning
//! `*slot = WaterfallReceiver::new()` would put a second 13 KiB temporary on the stack (ferrite#73).

use core::mem::ManuallyDrop;

use crate::constants::{COSTAS, FT8_NN, GRAY, LDPC_N};
use crate::encode::encode_tones;
use crate::ldpc::Ldpc;
use crate::stream::SLOT_BUDGET;

/// Complex-baseband bins kept from each 256-point FFT (`-64 .. +63` around `center_hz`).
pub const WF_BINS: usize = 128;
/// Hops stored. `178 × 80 ms = 14.24 s`, enough for every data symbol when `t_start` is 2.7 s.
pub const WF_HOPS: usize = 178;
/// Packed bytes of one hop: two 4-bit bins per byte.
const WF_PACK: usize = WF_BINS / 2;
/// Candidates retained, strongest sync first after the heap is sorted.
///
/// `CaptureScratch` is larger than `DecodeScratch` inside [`PhaseScratch`], so 96 slots
/// (288 bytes more than 48) do not grow [`WATERFALL_BYTES`].
const HEAP: usize = 96;
/// Distinct payloads emitted in one slot.
const SEEN: usize = 32;
/// LDPC check-node sweeps. Enough for a weak codeword, still bounded.
const DEFAULT_ITERS: u8 = 25;
/// Minimum averaged Costas contrast (`total_diff * 8 / count`, half-dB units).
const DEFAULT_MIN_SCORE: i16 = 24;
const DEFAULT_CENTER_HZ: u16 = 1_500;
const DEFAULT_STEP: u32 = (((DEFAULT_CENTER_HZ as u64) << 32) / 24_000) as u32;

const PHASE_CAPTURE: u8 = 0;
const PHASE_DECODE: u8 = 1;

/// `6.0206 / 256` in Q16. `log2` Q8 becomes 0.5 dB units (`2` units = `1 dB`).
const LOG2_Q8_TO_HALF_DB: i64 = 1541;
/// 70 dB, in 0.5 dB units. The floor is not allowed to sit further than this below the peak.
const DYNAMIC_CAP: u8 = 140;
/// 25th percentile of the 128 bins (sorted index 32).
const FLOOR_RANK: u16 = 32;
/// Half-dB added to the percentile floor before companding.
///
/// Rank 32 of complex-gaussian power sits about 5.4 dB under the mean. Eight half-dB
/// (4 dB) leaves the floor about 1.4 dB under that mean, so a faded symbol a couple of dB
/// above the noise still occupies a 1 dB compander step instead of being clamped to 0.
/// The 70 dB cap path does not use this lift: a noiseless hop is already pinned by the peak.
const FLOOR_LIFT: u8 = 8;

/// Wide sub-band monitor, or 2× frequency zoom on one QSO.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaterfallMode {
    /// 1,600 Hz complex baseband, 6.25 Hz bins, tone stride 1.
    Wide = 0,
    /// 800 Hz complex baseband (1,600 Hz frontend, then 2:1), 3.125 Hz sub-bins, tone stride 2.
    Zoom2x = 1,
}

/// One CRC-checked decode from a waterfall candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaterfallHit {
    /// 77-bit payload, MSB first. The low 3 bits of the last byte are 0.
    pub payload: [u8; 10],
    /// Tone-0 frequency in tenths of a hertz (`1_500.0 Hz` is `15_000`).
    pub freq_hz_tenths: u16,
    /// Hop of channel symbol 0. Negative when the frame starts before the capture.
    pub start_hop: i16,
    /// `total_diff * 8 / count` over the Costas neighbours that were inside the capture.
    pub sync_score: i16,
    /// Approximate FT8 SNR in 2.5 kHz, `(signal − noise) / 2 − 26`, after muting.
    pub snr_db: i8,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Candidate {
    score: i16,
    sym_offset: i16,
    bin: u8,
    /// Low bit: 80 ms half (`0` or `1`). High bit, Wide mode only: `freq_sub`
    /// (`1` = tone 0 is half a bin, `+3.125 Hz`, above `bin`). Zoom already steps by 3.125 Hz.
    time_sub: u8,
}

const _: () = assert!(core::mem::size_of::<Candidate>() == 6);

/// 12 kHz → 24 kHz, 8 taps at the output rate (4 per polyphase branch).
#[derive(Clone, Copy)]
#[repr(C)]
struct Up2 {
    hist: [i16; 4],
    pos: u8,
    _pad: [u8; 3],
}

impl Up2 {
    const ZERO: Self = Self { hist: [0; 4], pos: 0, _pad: [0; 3] };

    fn push(&mut self, sample: i16) -> (i16, i16) {
        self.hist[usize::from(self.pos)] = sample;
        self.pos = (self.pos + 1) & 3;
        let mut at = 0i32;
        let mut gap = 0i32;
        for k in 0..4 {
            let idx = (usize::from(self.pos) + 3 - k) & 3;
            let s = i32::from(self.hist[idx]);
            at += s * i32::from(TAPS_UP2[0][k]);
            gap += s * i32::from(TAPS_UP2[1][k]);
        }
        (clamp_q15(at), clamp_q15(gap))
    }
}

fn clamp_q15(acc: i32) -> i16 {
    (acc >> 15).clamp(-32_768, 32_767) as i16
}

/// Taps of the 1,600 Hz → 800 Hz baseband decimator.
const BB_TAPS: usize = 12;

#[repr(C)]
struct CaptureScratch {
    fe: udsp::mix::FrontEnd<64>,
    prev_half: [[i16; 2]; 128],
    fft_buf: [i16; 512],
    /// 1,600 Hz complex delay line for the Zoom 2:1 decimator. 48 bytes.
    bb_hist: [[i16; 2]; BB_TAPS],
    up: Up2,
    /// Next write index in `bb_hist` (`0..12`).
    bb_pos: u8,
    /// Samples since the last Zoom output. An output is produced when this reaches 2.
    bb_phase: u8,
}

#[repr(C)]
struct DecodeScratch {
    ldpc: Ldpc,
    heap: [Candidate; HEAP],
    seen: [[u8; 10]; SEEN],
    step_off: i16,
    heap_len: u8,
    seen_len: u8,
    step_stage: u8,
    step_sub: u8,
    step_idx: u8,
}

/// Capture DSP and the decoder, one phase at a time.
///
/// `phase` on the receiver says which variant is live. Both arms are [`ManuallyDrop`]: neither
/// type has a destructor, and switching phases overwrites the bytes in place.
#[repr(C)]
union PhaseScratch {
    capture: ManuallyDrop<CaptureScratch>,
    decode: ManuallyDrop<DecodeScratch>,
}

/// End-of-slot FT8 receiver. Build it with [`WaterfallReceiver::new`] only into a `static` or a
/// deep host stack. On the radio, carve the slot out first and call [`WaterfallReceiver::init_in_place`].
#[repr(C)]
pub struct WaterfallReceiver {
    wf: [[u8; WF_PACK]; WF_HOPS],
    scratch: PhaseScratch,
    step: u32,
    center_hz: u16,
    hops: u16,
    min_score: i16,
    hop_fill: u8,
    mode: WaterfallMode,
    phase: u8,
    max_iters: u8,
    /// LSB / inverted spectrum: tone `t` is read from bin `7 - t`.
    invert: bool,
}

/// `size_of::<WaterfallReceiver>()`. Checked against [`SLOT_BUDGET`] at compile time.
pub const WATERFALL_BYTES: usize = core::mem::size_of::<WaterfallReceiver>();
const _: () = assert!(WATERFALL_BYTES <= SLOT_BUDGET);
const _: () = assert!(WF_HOPS * WF_PACK == 11_392);
const _: () = assert!(core::mem::size_of::<DecodeScratch>() <= core::mem::size_of::<CaptureScratch>());

// --- tables in flash (one copy; `static`, not `const`) ----------------------

/// Wide low-pass, cutoff 550 Hz at 24 kHz. Both modes use it (`decim = 15` → 1,600 Hz). Flat through
/// ±400 Hz; the 1,200 Hz alias is past the transition and down more than 40 dB.
static TAPS_WIDE: [i16; 64] = udsp::mix::lowpass::<64>(550.0 / 24_000.0);
/// Zoom baseband low-pass, cutoff 230 Hz at 1,600 Hz. Twelve taps put the 600 Hz alias (the image of
/// ±200 Hz after a 2:1 decimation) more than 40 dB down. A 64-tap filter at 24 kHz cannot.
static TAPS_ZOOM_BB: [i16; BB_TAPS] = udsp::mix::lowpass::<BB_TAPS>(230.0 / 1_600.0);

/// Lower edge of compander codes 1..=15, in 0.5 dB units above the hop floor.
///
/// Codes 1..=9 step by 1 dB (2 units), through 9 dB above the floor. That is where a −18..−20 dB
/// tone sits once the floor is a few dB under the noise mean. Upper edges are placed on the
/// measured Hann shoulders: a +6 dB tone (68 vs 56), a +30 dB tone (114 vs 102) and a noiseless
/// peak pinned 70 dB up (140 vs 128) each fall on opposite sides of a threshold. Nibble 15
/// reconstructs at 130 (≥ 114).
static COMPAND_THRESH: [u8; 15] = [2, 4, 6, 8, 10, 12, 14, 16, 18, 26, 40, 60, 76, 108, 130];

/// Reconstruction level of nibble 0..=15, same 0.5 dB units.
static UNCOMPAND: [i16; 16] = [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 26, 40, 60, 76, 108, 130];

/// Two polyphase branches of the 8-tap 2× interpolator. Each branch sums to 32,767 (DC gain 1).
static TAPS_UP2: [[i16; 4]; 2] = up2_branches();

const fn up2_branches() -> [[i16; 4]; 2] {
    let mut h = [0.0f64; 8];
    let mut sum = 0.0;
    let mid = 3.5;
    let fc = 0.25;
    let mut n = 0;
    while n < 8 {
        let x = n as f64 - mid;
        let s = if x == 0.0 {
            2.0 * fc
        } else {
            udsp::trig::csin(2.0 * core::f64::consts::PI * fc * x) / (core::f64::consts::PI * x)
        };
        let w = 0.54 - 0.46 * udsp::trig::ccos(2.0 * core::f64::consts::PI * n as f64 / 7.0);
        h[n] = s * w;
        sum += h[n];
        n += 1;
    }
    let mut n = 0;
    while n < 8 {
        h[n] /= sum;
        n += 1;
    }
    let mut out = [[0i16; 4]; 2];
    let mut phase = 0;
    while phase < 2 {
        let mut bsum = 0.0;
        let mut k = 0;
        while k < 4 {
            bsum += h[phase + k * 2];
            k += 1;
        }
        let mut acc = 0i32;
        let mut peak_k = 0usize;
        let mut peak_abs = 0i32;
        let mut k = 0;
        while k < 4 {
            let v = h[phase + k * 2] / bsum * 32_767.0;
            let r = if v >= 0.0 { (v + 0.5) as i32 } else { (v - 0.5) as i32 };
            let r = if r > 32_767 { 32_767 } else if r < -32_768 { -32_768 } else { r };
            out[phase][k] = r as i16;
            let mag = if r < 0 { -r } else { r };
            if mag >= peak_abs {
                peak_abs = mag;
                peak_k = k;
            }
            acc += r;
            k += 1;
        }
        let fixed = out[phase][peak_k] as i32 + (32_767 - acc);
        out[phase][peak_k] = if fixed > 32_767 {
            32_767
        } else if fixed < -32_768 {
            -32_768
        } else {
            fixed as i16
        };
        phase += 1;
    }
    out
}

const fn branches_unity() -> bool {
    let taps = up2_branches();
    let mut phase = 0;
    while phase < 2 {
        let mut sum = 0i32;
        let mut k = 0;
        while k < 4 {
            sum += taps[phase][k] as i32;
            k += 1;
        }
        if sum != 32_767 {
            return false;
        }
        phase += 1;
    }
    true
}

const _: () = assert!(branches_unity());

impl WaterfallReceiver {
    /// Wide mode, centre 1,500 Hz, 25 LDPC iterations, sync threshold 24.
    ///
    /// Fine as a `static` initialiser. Do not assign the returned value into an existing slot.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            wf: [[0; WF_PACK]; WF_HOPS],
            scratch: PhaseScratch {
                capture: ManuallyDrop::new(CaptureScratch {
                    fe: udsp::mix::FrontEnd::new(),
                    prev_half: [[0; 2]; 128],
                    fft_buf: [0; 512],
                    bb_hist: [[0; 2]; BB_TAPS],
                    up: Up2::ZERO,
                    bb_pos: 0,
                    bb_phase: 0,
                }),
            },
            step: DEFAULT_STEP,
            center_hz: DEFAULT_CENTER_HZ,
            hops: 0,
            min_score: DEFAULT_MIN_SCORE,
            hop_fill: 0,
            mode: WaterfallMode::Wide,
            phase: PHASE_CAPTURE,
            max_iters: DEFAULT_ITERS,
            invert: false,
        }
    }

    /// First use of slot memory. Writes every byte through `self`, then installs the defaults.
    pub fn init_in_place(&mut self) {
        // SAFETY: the slot is being established. All-zero is a valid receiver (Wide, capture phase,
        // `FrontEnd::new`). No destructor runs.
        unsafe {
            core::ptr::write_bytes((self as *mut Self).cast::<u8>(), 0, core::mem::size_of::<Self>());
        }
        self.step = DEFAULT_STEP;
        self.center_hz = DEFAULT_CENTER_HZ;
        self.min_score = DEFAULT_MIN_SCORE;
        self.mode = WaterfallMode::Wide;
        self.phase = PHASE_CAPTURE;
        self.max_iters = DEFAULT_ITERS;
    }

    /// Clears the waterfall, the hop and the capture DSP. Mode, centre, threshold and iteration
    /// cap stay as set. Writes through `self` (no 13 KiB temporary).
    pub fn reset_in_place(&mut self) {
        let mode = self.mode;
        let center_hz = self.center_hz;
        let step = self.step;
        let min_score = self.min_score;
        let max_iters = self.max_iters;
        let invert = self.invert;
        // SAFETY: same as `init_in_place`. The locals above are plain scalars, copied out first.
        unsafe {
            core::ptr::write_bytes((self as *mut Self).cast::<u8>(), 0, core::mem::size_of::<Self>());
        }
        self.mode = mode;
        self.invert = invert;
        self.center_hz = center_hz;
        self.step = step;
        self.min_score = min_score;
        self.max_iters = max_iters;
        self.phase = PHASE_CAPTURE;
    }

    /// `Wide` or `Zoom2x`. Takes effect on the next sample. Set it before [`Self::push_24k`].
    pub fn set_mode(&mut self, mode: WaterfallMode) {
        self.mode = mode;
    }

    /// Mixer centre, hertz. `step = (hz << 32) / 24_000`. Set it before feeding samples.
    pub fn set_center_hz(&mut self, hz: u16) {
        self.center_hz = hz;
        self.step = ((u64::from(hz) << 32) / 24_000) as u32;
    }

    /// Costas score required to enter the candidate heap.
    pub fn set_min_score(&mut self, score: i16) {
        self.min_score = score;
    }

    /// LDPC check-node sweeps. `25` is the default.
    pub fn set_max_iters(&mut self, iters: u8) {
        self.max_iters = iters;
    }

    /// `false` (default) is standard USB. `true` maps tone `t` to `7 - t` in Costas scoring and in the
    /// Gray soft bits.
    pub fn set_invert_tones(&mut self, invert: bool) {
        self.invert = invert;
    }

    /// Physical tone bin for a transmitted tone. Inverted audio puts tone `t` at `7 - t`.
    fn air_tone(&self, tone: usize) -> usize {
        if self.invert { 7 - tone } else { tone }
    }

    /// Hops stored since the last reset (`0..=178`).
    #[must_use]
    pub fn hops(&self) -> u16 {
        self.hops
    }

    /// `24_000 Hz` PCM. One DSP block is 192 samples; any length is fine.
    ///
    /// Once 178 hops are in, further samples are ignored. Calling this after [`Self::decode`]
    /// re-initialises the mixer (the decode phase had reused those bytes).
    pub fn push_24k(&mut self, samples: &[i16]) {
        self.ensure_capture();
        if self.hops >= WF_HOPS as u16 {
            return;
        }
        for &sample in samples {
            if self.hops >= WF_HOPS as u16 {
                return;
            }
            self.mix_sample(sample);
        }
    }

    /// `12_000 Hz` PCM, interpolated 1:2 onto the 24 kHz mixer.
    pub fn push_12k(&mut self, samples: &[i16]) {
        self.ensure_capture();
        for &sample in samples {
            if self.hops >= WF_HOPS as u16 {
                return;
            }
            let (at, gap) = self.upsample(sample);
            self.mix_sample(at);
            if self.hops >= WF_HOPS as u16 {
                return;
            }
            self.mix_sample(gap);
        }
    }

    /// Begin a stepped waterfall decode. Follow with [`Self::decode_step`] until it returns `false`.
    pub fn start_decode(&mut self) {
        self.enter_decode();
        // SAFETY: `enter_decode` just switched to and zeroed `DecodeScratch`.
        unsafe {
            (*self.scratch.decode).step_off = -9;
        }
    }

    /// Run one bounded unit of waterfall search or LDPC decode. Returns `true` while work remains.
    #[inline]
    pub fn decode_step(&mut self, mut emit: impl FnMut(WaterfallHit)) -> bool {
        self.decode_step_with(&mut emit)
    }

    /// Search the waterfall and emit each new CRC-checked payload.
    ///
    /// `emit` runs synchronously and must not call back into this receiver. Stronger sync scores
    /// are decoded first; a hit's 79 tones are replaced by their neighbours so a weaker station
    /// underneath can still decode.
    #[inline]
    pub fn decode(&mut self, mut emit: impl FnMut(WaterfallHit)) {
        self.start_decode();
        while self.decode_step_with(&mut emit) {}
    }

    fn decode_step_with(&mut self, emit: &mut dyn FnMut(WaterfallHit)) -> bool {
        if self.phase != PHASE_DECODE {
            self.start_decode();
        }
        // `-9` is about `DT = -2.1 s`. The upper end lets the last data symbols fall off the
        // 14.24 s capture; `soft_llr` writes erasures there, and Costas scoring still wants 12 tones.
        let max_off = (self.hops as i16) / 2 - 68;
        if max_off < -9 {
            unsafe { (*self.scratch.decode).step_stage = 4 };
            return false;
        }
        let (stage, sym_offset, time_sub, idx, len, seen_len) = unsafe {
            let dec = &*self.scratch.decode;
            (
                dec.step_stage,
                dec.step_off,
                dec.step_sub,
                usize::from(dec.step_idx),
                usize::from(dec.heap_len).min(HEAP),
                dec.seen_len,
            )
        };
        match stage {
            0 | 2 => {
                if sym_offset > max_off {
                    let _ = self.sort_heap();
                    unsafe {
                        let dec = &mut *self.scratch.decode;
                        dec.step_idx = 0;
                        dec.step_stage = stage + 1;
                    }
                    return true;
                }
                self.search_offset(sym_offset, time_sub);
                unsafe {
                    let dec = &mut *self.scratch.decode;
                    if time_sub == 0 {
                        dec.step_sub = 1;
                    } else {
                        dec.step_sub = 0;
                        dec.step_off = sym_offset + 1;
                    }
                }
                true
            }
            1 | 3 => {
                if idx >= len {
                    // Pass 1 mutes every station it emits. A second search on that waterfall pulls weak
                    // signals out from under the strong ones. `seen` stays, so a payload is not emitted twice.
                    if stage == 1 && seen_len > 0 {
                        unsafe {
                            let dec = &mut *self.scratch.decode;
                            dec.heap_len = 0;
                            dec.step_off = -9;
                            dec.step_sub = 0;
                            dec.step_idx = 0;
                            dec.step_stage = 2;
                        }
                        return true;
                    }
                    unsafe { (*self.scratch.decode).step_stage = 4 };
                    return false;
                }
                unsafe { (*self.scratch.decode).step_idx = (idx + 1) as u8 };
                self.decode_one(idx, emit);
                true
            }
            _ => false,
        }
    }

    fn ensure_capture(&mut self) {
        if self.phase == PHASE_CAPTURE {
            return;
        }
        self.phase = PHASE_CAPTURE;
        self.hop_fill = 0;
        // SAFETY: leaving the decode phase. `DecodeScratch` has no destructor (`Ldpc` is plain
        // arrays). All-zero bytes are `FrontEnd::new()` plus a zero delay line and FFT frame.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::addr_of_mut!(self.scratch).cast::<u8>(),
                0,
                core::mem::size_of::<PhaseScratch>(),
            );
        }
    }

    fn enter_decode(&mut self) {
        self.phase = PHASE_DECODE;
        // SAFETY: leaving capture. `FrontEnd` has no destructor. All-zero bytes are `Ldpc::new()`
        // and an empty heap.
        unsafe {
            core::ptr::write_bytes(
                core::ptr::addr_of_mut!(self.scratch).cast::<u8>(),
                0,
                core::mem::size_of::<PhaseScratch>(),
            );
        }
    }

    fn upsample(&mut self, sample: i16) -> (i16, i16) {
        // SAFETY: `ensure_capture` / `new` left the capture variant live, and `decode` is the only
        // path that switches away from it.
        unsafe { (*self.scratch.capture).up.push(sample) }
    }

    fn mix_sample(&mut self, sample: i16) {
        let step = self.step;
        let zoom = self.mode == WaterfallMode::Zoom2x;
        // SAFETY: capture variant is live (see `upsample`). Both modes share the 1,600 Hz frontend.
        let produced = unsafe { (*self.scratch.capture).fe.push(sample, &TAPS_WIDE, step, 15) };
        let Some((re, im)) = produced else { return };
        let pair = if zoom { self.decimate_zoom(re, im) } else { Some((re, im)) };
        if let Some((re, im)) = pair {
            self.store_baseband(re, im);
        }
    }

    /// 2:1 real low-pass on the 1,600 Hz complex baseband. One output every two inputs (800 Hz).
    fn decimate_zoom(&mut self, re: i16, im: i16) -> Option<(i16, i16)> {
        // SAFETY: capture variant. `bb_hist` is distinct from the frontend delay line.
        unsafe {
            let cap = &mut *self.scratch.capture;
            let pos = usize::from(cap.bb_pos);
            cap.bb_hist[pos] = [re, im];
            let next = if pos + 1 == BB_TAPS { 0 } else { pos + 1 };
            cap.bb_pos = next as u8;
            cap.bb_phase = cap.bb_phase.wrapping_add(1);
            if usize::from(cap.bb_phase) < 2 {
                return None;
            }
            cap.bb_phase = 0;
            // Same split as `FrontEnd::push`: `next` is the oldest sample, taps run oldest-first.
            let mut acc_re = 0i32;
            let mut acc_im = 0i32;
            let older = BB_TAPS - next;
            for k in 0..older {
                let s = cap.bb_hist[next + k];
                let tap = i32::from(TAPS_ZOOM_BB[k]);
                acc_re += i32::from(s[0]) * tap;
                acc_im += i32::from(s[1]) * tap;
            }
            for k in 0..next {
                let s = cap.bb_hist[k];
                let tap = i32::from(TAPS_ZOOM_BB[older + k]);
                acc_re += i32::from(s[0]) * tap;
                acc_im += i32::from(s[1]) * tap;
            }
            Some((clamp_q15(acc_re), clamp_q15(acc_im)))
        }
    }

    fn store_baseband(&mut self, re: i16, im: i16) {
        let half = self.half_len();
        let n = usize::from(self.hop_fill);
        // SAFETY: capture variant. The current hop occupies `fft_buf[256..]` and does not alias
        // `prev_half` or the mixer delay line.
        unsafe {
            let buf = &mut (*self.scratch.capture).fft_buf;
            buf[256 + 2 * n] = re;
            buf[256 + 2 * n + 1] = im;
        }
        if n + 1 < half {
            self.hop_fill = (n as u8) + 1;
            return;
        }
        self.hop_fill = 0;
        self.finish_hop();
    }

    fn finish_hop(&mut self) {
        if usize::from(self.hops) >= WF_HOPS {
            return;
        }
        let half = self.half_len();
        let win = half * 2;
        // SAFETY: capture variant. `prev_half` and `fft_buf` are distinct fields. The current hop's
        // unwindowed samples are copied out before the FFT overwrites the frame.
        unsafe {
            let cap = &mut *self.scratch.capture;
            let mut curr = [[0i16; 2]; 128];
            for n in 0..half {
                curr[n][0] = cap.fft_buf[256 + 2 * n];
                curr[n][1] = cap.fft_buf[256 + 2 * n + 1];
            }
            for n in 0..half {
                cap.fft_buf[2 * n] = hann(cap.prev_half[n][0], n, win);
                cap.fft_buf[2 * n + 1] = hann(cap.prev_half[n][1], n, win);
                cap.prev_half[n] = curr[n];
            }
            for n in 0..half {
                let pos = half + n;
                cap.fft_buf[2 * pos] = hann(curr[n][0], pos, win);
                cap.fft_buf[2 * pos + 1] = hann(curr[n][1], pos, win);
            }
            for i in (2 * win)..512 {
                cap.fft_buf[i] = 0;
            }
            let _shift = udsp::fft::cfft(&mut cap.fft_buf, 256);
        }
        self.quantize_hop();
        self.hops = self.hops.saturating_add(1);
    }

    fn quantize_hop(&mut self) {
        let mut rels = [0u8; WF_BINS];
        let mut max_rel = 0u8;
        // SAFETY: `finish_hop` just ran `cfft` on the capture frame. The shift is the same for every
        // bin, so it cancels when the hop floor is subtracted.
        unsafe {
            let fft = &(*self.scratch.capture).fft_buf;
            for b in 0..WF_BINS {
                let idx = (b + 192) & 255;
                let re = i64::from(fft[2 * idx]);
                let im = i64::from(fft[2 * idx + 1]);
                let power = (re * re + im * im) as u64;
                let rel = rel_power(power);
                rels[b] = rel;
                if rel > max_rel {
                    max_rel = rel;
                }
            }
        }
        let raw_floor = percentile25(&rels);
        let cap_floor = max_rel.saturating_sub(DYNAMIC_CAP);
        // A real noise floor (the cap is idle) sits ~5 dB under the mean. Lift it by 4 dB so the
        // compander zero stays just under the mean and a weak tone keeps a 1 dB step. A noiseless
        // hop is already pinned 70 dB down by the cap; lifting that would eat the peak.
        let floor = if raw_floor > cap_floor { raw_floor.saturating_add(FLOOR_LIFT) } else { cap_floor };
        let hop = usize::from(self.hops);
        let mut packed = [0u8; WF_PACK];
        for b in 0..WF_BINS {
            let above = rels[b].saturating_sub(floor);
            let nib = compand(above);
            if b.is_multiple_of(2) {
                packed[b / 2] = nib << 4;
            } else {
                packed[b / 2] |= nib;
            }
        }
        self.wf[hop] = packed;
        let (half_bw_mhz, step_mhz) = match self.mode {
            WaterfallMode::Wide => (400_000, 6_250),
            WaterfallMode::Zoom2x => (200_000, 3_125),
        };
        crate::wfdisp::emit_spectrum(&rels, floor, i32::from(self.center_hz) * 1_000 - half_bw_mhz, step_mhz);
    }

    #[inline(never)]
    fn search_offset(&mut self, sym_offset: i16, time_sub: u8) {
        let mut score = [0i16; WF_BINS * 2];
        if !self.search_scores(sym_offset, time_sub, &mut score) {
            return;
        }
        let steps = self.freq_steps();
        for pos in 0..steps {
            if score[pos] < self.min_score {
                continue;
            }
            let left = if pos == 0 { i16::MIN } else { score[pos - 1] };
            let right = if pos + 1 >= steps { i16::MIN } else { score[pos + 1] };
            if score[pos] > left && score[pos] >= right {
                let (bin, freq_sub) = self.pos_bin(pos);
                self.consider(Candidate {
                    score: score[pos],
                    sym_offset,
                    bin: bin as u8,
                    time_sub: time_sub | (freq_sub << 7),
                });
            }
        }
    }

    fn consider(&mut self, cand: Candidate) {
        // SAFETY: `decode_with` entered the decode phase before the search. `wide` is copied out
        // first so the heap borrow below does not alias `self`.
        let wide = self.mode == WaterfallMode::Wide;
        let dec = unsafe { &mut *self.scratch.decode };
        let len = usize::from(dec.heap_len).min(HEAP);
        // A loud station used to occupy a heap entry at every wrong `sym_offset`. Two survivors
        // per frequency cover the two 80 ms halves, or the true offset and one neighbour.
        // Collapsing the two halves first drops the half that actually decodes when its sync
        // score is the lower of the pair.
        let mut mates = 0usize;
        let mut worst_i = 0usize;
        let mut worst_score = i16::MAX;
        for i in 0..len {
            if !freq_close(wide, &cand, &dec.heap[i]) {
                continue;
            }
            mates += 1;
            if dec.heap[i].score < worst_score {
                worst_score = dec.heap[i].score;
                worst_i = i;
            }
        }
        if mates >= 2 {
            if cand.score > worst_score {
                dec.heap[worst_i] = cand;
            }
            return;
        }
        if len < HEAP {
            dec.heap[len] = cand;
            dec.heap_len = (len as u8) + 1;
            return;
        }
        let mut worst = 0usize;
        for i in 1..len {
            if dec.heap[i].score < dec.heap[worst].score {
                worst = i;
            }
        }
        if cand.score > dec.heap[worst].score {
            dec.heap[worst] = cand;
        }
    }

    fn decode_one(&mut self, index: usize, emit: &mut dyn FnMut(WaterfallHit)) {
        let iters = self.max_iters;
        // SAFETY: decode phase. `heap` is not aliased with `wf`. The candidate is copied out
        // before `Ldpc::decode` borrows the scratch.
        let cand = unsafe { (*self.scratch.decode).heap[index] };
        let llr = self.soft_llr(&cand);
        let found = unsafe { (*self.scratch.decode).ldpc.decode(&llr, iters) };
        let Some(payload) = found else {
            return;
        };
        if !self.remember(&payload) {
            return;
        }
        let mut tones = [0u8; FT8_NN];
        encode_tones(&payload, &mut tones);
        let snr_db = self.snr_and_mute(&cand, &tones);
        emit(WaterfallHit {
            payload,
            freq_hz_tenths: self.freq_tenths(cand.bin, cand.time_sub >> 7),
            start_hop: cand.sym_offset * 2 + i16::from(cand.time_sub & 1),
            sync_score: cand.score,
            snr_db,
        });
    }

    fn sort_heap(&mut self) -> usize {
        // SAFETY: decode phase, and `find_candidates` has finished writing the heap.
        let dec = unsafe { &mut *self.scratch.decode };
        let len = usize::from(dec.heap_len).min(HEAP);
        dec.heap[..len].sort_unstable_by_key(|cand| core::cmp::Reverse(cand.score));
        len
    }

    fn remember(&mut self, payload: &[u8; 10]) -> bool {
        // SAFETY: decode phase. `seen` does not alias `wf` or the candidate just copied out.
        let dec = unsafe { &mut *self.scratch.decode };
        let len = usize::from(dec.seen_len).min(SEEN);
        if dec.seen[..len].iter().any(|seen| seen == payload) {
            return false;
        }
        if len >= SEEN {
            return false;
        }
        dec.seen[len] = *payload;
        dec.seen_len = (len as u8) + 1;
        true
    }

    /// Costas contrast across every frequency step of one `(sym_offset, time_sub)`, or `false`
    /// when fewer than 12 sync symbols fall inside the capture.
    ///
    /// Unpacks each active hop row once (including Wide's half-bin blend) instead of re-unpacking
    /// nibbles per bin, keeping leaf loops in zero-wait flash on the radio.
    /// Frequency contrast is the worst neighbour, `2 * (expected - max(tone ± 1))`.
    #[inline(never)]
    fn search_scores(&self, sym_offset: i16, time_sub: u8, score: &mut [i16; WF_BINS * 2]) -> bool {
        let hops = self.hops as i16;
        let mut symbols = 0i32;
        for m in 0..3 {
            for k in 0..7 {
                let sym = (36 * m + k) as i16;
                let hop = (sym_offset + sym) * 2 + i16::from(time_sub);
                if hop >= 0 && hop < hops {
                    symbols += 1;
                }
            }
        }
        if symbols < 12 {
            return false;
        }
        let steps = self.freq_steps();
        score[..steps].fill(0);
        let mut diffs = 0i32;
        let mut cur = [0i16; WF_BINS * 2];
        let mut aux = [0i16; WF_BINS * 2];
        for m in 0..3 {
            for k in 0..7 {
                let sym = (36 * m + k) as i16;
                let hop = (sym_offset + sym) * 2 + i16::from(time_sub);
                if hop < 0 || hop >= hops {
                    continue;
                }
                let hop_u = hop as usize;
                self.unpack_hop(hop_u, &mut cur);
                let tone = usize::from(COSTAS[k]);
                let exp_off = 2 * self.air_tone(tone);
                let (l_off, r_off) = match (tone > 0, tone < 7) {
                    (true, true) => (2 * self.air_tone(tone - 1), 2 * self.air_tone(tone + 1)),
                    (true, false) => {
                        let l = 2 * self.air_tone(tone - 1);
                        (l, l)
                    }
                    (false, true) => {
                        let r = 2 * self.air_tone(tone + 1);
                        (r, r)
                    }
                    (false, false) => (0, 0),
                };
                let has_prev = k > 0 && hop >= 2;
                let has_next = k < 6 && hop + 2 < hops;
                diffs += 2 + i32::from(has_prev) + i32::from(has_next);
                for pos in 0..steps {
                    let expected = cur[pos + exp_off];
                    let neighbor = cur[pos + l_off].max(cur[pos + r_off]);
                    score[pos] += 2 * (expected - neighbor);
                }
                if has_prev {
                    self.unpack_hop(hop_u - 2, &mut aux);
                    for pos in 0..steps {
                        score[pos] += cur[pos + exp_off] - aux[pos + exp_off];
                    }
                }
                if has_next {
                    self.unpack_hop(hop_u + 2, &mut aux);
                    for pos in 0..steps {
                        score[pos] += cur[pos + exp_off] - aux[pos + exp_off];
                    }
                }
            }
        }
        if diffs <= 0 {
            return false;
        }
        for pos in 0..steps {
            let s = (i32::from(score[pos]) * 8) / diffs;
            score[pos] = s.clamp(i32::from(i16::MIN + 1), i32::from(i16::MAX)) as i16;
        }
        true
    }

    fn unpack_hop(&self, hop: usize, out: &mut [i16; WF_BINS * 2]) {
        let packed = &self.wf[hop];
        if self.mode == WaterfallMode::Wide {
            for b in 0..WF_PACK {
                let byte = packed[b];
                out[4 * b] = UNCOMPAND[usize::from(byte >> 4)];
                out[4 * b + 2] = UNCOMPAND[usize::from(byte & 0x0f)];
            }
            for b in 0..(WF_BINS - 1) {
                let a = out[2 * b];
                let c = out[2 * b + 2];
                let lo = a.min(c);
                out[2 * b + 1] = ((i32::from(a) + i32::from(c) + 2 * i32::from(lo)) / 4) as i16;
            }
        } else {
            for b in 0..WF_PACK {
                let byte = packed[b];
                out[2 * b] = UNCOMPAND[usize::from(byte >> 4)];
                out[2 * b + 1] = UNCOMPAND[usize::from(byte & 0x0f)];
            }
        }
    }

    fn soft_llr(&self, cand: &Candidate) -> [i8; LDPC_N] {
        let stride = self.stride();
        let freq_sub = cand.time_sub >> 7;
        let time_sub = cand.time_sub & 1;
        let hops = self.hops as i16;
        let mut raw = [0i16; LDPC_N];
        for k in 0..58 {
            let sym = k as i16 + if k < 29 { 7 } else { 14 };
            let hop = (cand.sym_offset + sym) * 2 + i16::from(time_sub);
            let at = 3 * k;
            if hop < 0 || hop >= hops {
                continue;
            }
            let mut levels = [0i16; 8];
            for tone in 0..8 {
                levels[tone] = self.tone_level(hop as usize, usize::from(cand.bin), self.air_tone(tone), stride, freq_sub);
            }
            soft_bits(&levels, &mut raw[at..at + 3]);
        }
        normalize_llr(&raw)
    }

    /// ft8_lib `ftx_get_snr_and_mute`: SNR from the tone against the quietest of the other seven,
    /// then the decoded tone bin is replaced by its neighbours.
    fn snr_and_mute(&mut self, cand: &Candidate, tones: &[u8; FT8_NN]) -> i8 {
        let stride = self.stride();
        let freq_sub = cand.time_sub >> 7;
        let time_sub = cand.time_sub & 1;
        let hops = self.hops as i16;
        let mut signal = 0i32;
        let mut noise = 0i32;
        let mut count = 0i32;
        for (sym, &tone) in tones.iter().enumerate() {
            let hop = (cand.sym_offset + sym as i16) * 2 + i16::from(time_sub);
            if hop < 0 || hop >= hops {
                continue;
            }
            let hop = hop as usize;
            let base = usize::from(cand.bin);
            let tone = usize::from(tone);
            let extra = if freq_sub == 1 && stride == 1 { 1 } else { 0 };
            if tone > 7 || base + 7 * stride + extra >= WF_BINS {
                continue;
            }
            let mut min_other = i16::MAX;
            let mut tone_level = 0i16;
            for s in 0..8 {
                let level = self.tone_level(hop, base, self.air_tone(s), stride, freq_sub);
                if s == tone {
                    tone_level = level;
                } else if level < min_other {
                    min_other = level;
                }
            }
            signal += i32::from(tone_level);
            noise += i32::from(min_other);
            count += 1;
            self.mute_tone(hop, base, self.air_tone(tone), stride, freq_sub);
        }
        if count == 0 {
            return -26;
        }
        ((signal - noise) / (2 * count) - 26).clamp(-128, 127) as i8
    }

    fn mute_tone(&mut self, hop: usize, base: usize, tone: usize, stride: usize, freq_sub: u8) {
        if freq_sub == 1 && stride == 1 {
            // The half-bin tone occupies `base + tone` and the bin above it.
            let replacement = if tone == 0 {
                self.nibble(hop, base + 2)
            } else if tone == 7 {
                self.nibble(hop, base + 6)
            } else {
                let left = i32::from(self.level(hop, base + tone - 1));
                let right = i32::from(self.level(hop, base + tone + 2));
                compand(clamp_u8((left + right) / 2))
            };
            self.set_nibble(hop, base + tone, replacement);
            self.set_nibble(hop, base + tone + 1, replacement);
            return;
        }
        let replacement = if tone == 0 {
            self.nibble(hop, base + stride)
        } else if tone == 7 {
            self.nibble(hop, base + 6 * stride)
        } else {
            let left = i32::from(self.level(hop, base + (tone - 1) * stride));
            let right = i32::from(self.level(hop, base + (tone + 1) * stride));
            compand(clamp_u8((left + right) / 2))
        };
        self.set_nibble(hop, base + tone * stride, replacement);
    }

    fn freq_tenths(&self, bin: u8, freq_sub: u8) -> u16 {
        let offset = i32::from(bin) - 64;
        // 6.25 Hz → 62.5 tenths (wide); 3.125 Hz → 31.25 tenths (zoom). Truncation is < 0.1 Hz.
        let mut delta = if self.mode == WaterfallMode::Zoom2x { offset * 125 / 4 } else { offset * 125 / 2 };
        if self.mode == WaterfallMode::Wide && freq_sub & 1 == 1 {
            delta += 31;
        }
        (i32::from(self.center_hz) * 10 + delta).clamp(0, i32::from(u16::MAX)) as u16
    }

    /// Half-dB level of one FT8 tone. Wide `freq_sub = 1` blends the two bins the lobe straddles.
    fn tone_level(&self, hop: usize, base: usize, tone: usize, stride: usize, freq_sub: u8) -> i16 {
        let bin = base + tone * stride;
        if freq_sub == 0 || stride != 1 {
            return self.level(hop, bin);
        }
        let a = self.level(hop, bin);
        let b = self.level(hop, bin + 1);
        let lo = a.min(b);
        ((i32::from(a) + i32::from(b) + 2 * i32::from(lo)) / 4) as i16
    }

    fn freq_steps(&self) -> usize {
        match self.mode {
            WaterfallMode::Wide => (WF_BINS - 8) * 2 + 1,
            WaterfallMode::Zoom2x => self.max_bin() + 1,
        }
    }

    fn pos_bin(&self, pos: usize) -> (usize, u8) {
        match self.mode {
            WaterfallMode::Wide => (pos / 2, (pos & 1) as u8),
            WaterfallMode::Zoom2x => (pos, 0),
        }
    }

    fn nibble(&self, hop: usize, bin: usize) -> u8 {
        if hop >= usize::from(self.hops) || bin >= WF_BINS {
            return 0;
        }
        let byte = self.wf[hop][bin / 2];
        if bin.is_multiple_of(2) { byte >> 4 } else { byte & 0x0f }
    }

    fn set_nibble(&mut self, hop: usize, bin: usize, nib: u8) {
        if hop >= WF_HOPS || bin >= WF_BINS {
            return;
        }
        let byte = &mut self.wf[hop][bin / 2];
        if bin.is_multiple_of(2) {
            *byte = (*byte & 0x0f) | (nib << 4);
        } else {
            *byte = (*byte & 0xf0) | (nib & 0x0f);
        }
    }

    fn level(&self, hop: usize, bin: usize) -> i16 {
        UNCOMPAND[usize::from(self.nibble(hop, bin))]
    }

    fn half_len(&self) -> usize {
        match self.mode {
            WaterfallMode::Wide => 128,
            WaterfallMode::Zoom2x => 64,
        }
    }

    fn stride(&self) -> usize {
        match self.mode {
            WaterfallMode::Wide => 1,
            WaterfallMode::Zoom2x => 2,
        }
    }

    fn max_bin(&self) -> usize {
        WF_BINS - 8 * self.stride()
    }
}

/// ±1 step on the 3.125 Hz grid. Wide packs that step as `2 * bin + freq_sub`.
fn freq_close(wide: bool, a: &Candidate, b: &Candidate) -> bool {
    let delta = if wide {
        let pa = i16::from(a.bin) * 2 + i16::from(a.time_sub >> 7);
        let pb = i16::from(b.bin) * 2 + i16::from(b.time_sub >> 7);
        pa.abs_diff(pb)
    } else {
        u16::from(a.bin.abs_diff(b.bin))
    };
    delta <= 1
}

fn rel_power(power: u64) -> u8 {
    let rel = (i64::from(udsp::log::log2_q8(power)) * LOG2_Q8_TO_HALF_DB) >> 16;
    if rel <= 0 {
        0
    } else if rel >= 255 {
        255
    } else {
        rel as u8
    }
}

fn percentile25(rels: &[u8; WF_BINS]) -> u8 {
    let mut hist = [0u8; 256];
    for &rel in rels {
        hist[usize::from(rel)] = hist[usize::from(rel)].saturating_add(1);
    }
    let mut acc = 0u16;
    for (level, &count) in hist.iter().enumerate() {
        acc += u16::from(count);
        if acc > FLOOR_RANK {
            return level as u8;
        }
    }
    0
}

fn compand(above: u8) -> u8 {
    let mut code = 0u8;
    for (i, &thresh) in COMPAND_THRESH.iter().enumerate() {
        if above >= thresh {
            code = (i + 1) as u8;
        } else {
            break;
        }
    }
    code
}

fn clamp_u8(value: i32) -> u8 {
    if value <= 0 {
        0
    } else if value >= 255 {
        255
    } else {
        value as u8
    }
}

/// Hann sample, `0.5 * (1 - cos(2π n / win))`, from the shared quarter-wave table.
fn hann(sample: i16, n: usize, win: usize) -> i16 {
    let (cos, _) = udsp::trig::cos_sin(n * (4096 / win));
    let weight = (32_768 - cos) >> 1;
    ((i32::from(sample) * weight) >> 15) as i16
}

/// Three Gray soft bits, still in half-dB counts. Not clamped to `i8` (normalisation does that).
fn soft_bits(levels: &[i16; 8], out: &mut [i16]) {
    for bit in 0..3 {
        let mut max_zero = i16::MIN;
        let mut max_one = i16::MIN;
        for value in 0..8 {
            let level = levels[usize::from(GRAY[value])];
            if (value >> (2 - bit)) & 1 == 0 {
                if level > max_zero {
                    max_zero = level;
                }
            } else if level > max_one {
                max_one = level;
            }
        }
        out[bit] = (i32::from(max_zero) - i32::from(max_one)).clamp(-32_767, 32_767) as i16;
    }
}

/// `mean(|raw|) = 28` after scaling. Integer stand-in for `sqrt(24 / var)` on this min-sum decoder.
fn normalize_llr(raw: &[i16; LDPC_N]) -> [i8; LDPC_N] {
    let mut sum = 0i32;
    for &value in raw {
        sum += value.unsigned_abs() as i32;
    }
    let mean_abs = (sum / LDPC_N as i32).max(1);
    let mut llr = [0i8; LDPC_N];
    for (i, &value) in raw.iter().enumerate() {
        llr[i] = ((i32::from(value) * 28) / mean_abs).clamp(-127, 127) as i8;
    }
    llr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compander_keeps_a_strong_tone_off_nibble_15() {
        assert_eq!(compand(0), 0);
        assert_eq!(compand(1), 0);
        assert_eq!(compand(2), 1);
        assert_eq!(compand(130), 15);
        assert_eq!(compand(255), 15);
        assert!(UNCOMPAND[15] >= 114);
        // Measured shoulders, half-dB above the floor: noiseless 140/128, +30 dB 114/102, +6 dB 68/56.
        assert_ne!(compand(140), compand(128));
        assert_ne!(compand(114), compand(102));
        assert_ne!(compand(68), compand(56));
        assert_eq!(compand(140), 15);
        assert_eq!(compand(128), 14);
        for code in 0..10 {
            assert_eq!(compand((code * 2) as u8), code as u8, "code {code}");
            assert_eq!(UNCOMPAND[code], (code * 2) as i16);
        }
    }

    #[test]
    fn floor_is_sorted_index_32() {
        let mut rels = [0u8; WF_BINS];
        for (i, rel) in rels.iter_mut().enumerate() {
            *rel = i as u8;
        }
        assert_eq!(percentile25(&rels), 32);
        rels = [0u8; WF_BINS];
        assert_eq!(percentile25(&rels), 0);
    }

    #[test]
    fn painted_costas_decodes_once() {
        let payload = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0xa8];
        let mut tones = [0u8; FT8_NN];
        encode_tones(&payload, &mut tones);
        let mut rx = WaterfallReceiver::new();
        rx.hops = 170;
        rx.min_score = 10;
        let base = 20usize;
        for (sym, &tone) in tones.iter().enumerate() {
            let hop = 4 + sym * 2;
            rx.set_nibble(hop, base + usize::from(tone), 15);
        }
        let mut got: Option<WaterfallHit> = None;
        let mut extra = 0u32;
        rx.decode(|hit| {
            if got.is_none() {
                got = Some(hit);
            } else {
                extra += 1;
            }
        });
        let hit = got.expect("painted frame");
        assert_eq!(hit.payload, payload);
        assert_eq!(extra, 0, "duplicate {}", extra);
        assert_eq!(hit.freq_hz_tenths, 12_250, "freq {}", hit.freq_hz_tenths);
        assert_eq!(hit.start_hop, 4, "start {}", hit.start_hop);
        assert!(hit.sync_score > 0, "score {}", hit.sync_score);
    }

    #[test]
    fn up2_constant_is_unity_after_warmup() {
        let mut up = Up2::ZERO;
        let mut last = 0i16;
        for i in 0..24 {
            let (at, gap) = up.push(10_000);
            if i > 8 {
                assert!((at - 10_000).abs() < 30, "at {at}");
                assert!((gap - 10_000).abs() < 30, "gap {gap}");
            }
            last = at;
        }
        assert!(last > 9_000);
    }
}
