//! FTX transmit on the BK4829's sub-tone path: one fixed carrier, the tones as a sub-Hz offset from it.
//!
//! The method is from Matt, NQ6N: the CDCSS generator is fed an all-ones codeword, a constant +1 into the FM
//! modulator, and `REG_40`'s mantissa sets how far that constant pulls the carrier. The PLL stays where it was
//! keyed: a tone change is one register write, with no relock and no PA ramp. A frame whose tones do not fit
//! the mantissa is cut into carriers, and the PLL re-locks at the symbol boundary between them. [`m_at`] is
//! that write's value and [`plan`] the carriers, both plain arithmetic on the packed tones; the Radio task owns
//! the registers, the clock and the keying.
//!
//! The frequency trajectory is the one WSJT-X's FT4/FT8 protocols define: each symbol's rectangular pulse,
//! smoothed with a Gaussian and superposed over three symbols (`GFSK_PULSE_*` is that pulse, sampled every
//! 2 ms and scaled by 65535).

use crate::msg::{FtxEmit, FtxProto};

/// One update of the frequency trajectory, in microseconds.
pub const UPD_US: u64 = 2_000;
/// Updates per symbol: FT8's 160 ms and FT4's 48 ms at [`UPD_US`].
pub const fn upd_per_sym(proto: FtxProto) -> usize {
    match proto {
        FtxProto::Ft8 => 80,
        FtxProto::Ft4 => 24,
    }
}

/// `REG_40`'s frequency step per mantissa LSB with the all-ones CDCSS codeword at gain 64 and exponent 2 on a
/// wide channel, in 1e-4 Hz (`3612` = 0.3612 Hz). Narrow FM halves the deviation, so the key-up keys wide.
///
/// Measured by Matt, NQ6N, on his RT-950 Pro, and kept until ours is measured on the bench. It sets every
/// tone's spacing: a frame sent with a wrong one is off the channel.
pub const SLOPE_1E4: i64 = 3_612;
/// The mantissa's largest value (`REG_40`'s low byte).
pub const M_MAX: i64 = 255;
/// The share of [`M_MAX`] one carrier may use: the frame's span is predicted and kept inside the middle 90 %.
pub const WINDOW_PERCENT: i64 = 90;
/// Carriers one frame may be cut into ([`plan`] refuses a frame that needs more). RS-44's uplink drifts about
/// 20 Hz/s at 2 m, 100 Hz over an FT4 frame: five or six carriers.
pub const MAX_SLICES: usize = 8;

/// The mantissa window `(low, high)` a frame's tones are kept inside on one carrier.
pub const fn window() -> (i64, i64) {
    let margin = (M_MAX * (100 - WINDOW_PERCENT) + 199) / 200;
    (margin, M_MAX - margin)
}

/// The mantissa steps in `mhz` (millihertz) at `slope_1e4`, rounded to the nearest.
pub const fn lsb_from_mhz(mhz: i64, slope_1e4: i64) -> i64 {
    let n = mhz * 10;
    if n >= 0 {
        (n + slope_1e4 / 2) / slope_1e4
    } else {
        (n - slope_1e4 / 2) / slope_1e4
    }
}

/// The millihertz `lsb` mantissa steps amount to at `slope_1e4`.
pub const fn mhz_from_lsb(lsb: i64, slope_1e4: i64) -> i64 {
    lsb * slope_1e4 / 10
}

/// The Gaussian-smoothed pulse of [`FtxEmit::Gfsk1`] (`b = 1.0`): `0.5 * (erf(c * b * (t + 0.5)) - erf(c * b *
/// (t - 0.5)))` with `c = pi * sqrt(2 / ln 2)` and `t = (i - 119.5) / 80`, three symbols at 80 samples each,
/// scaled by 65535.
static GFSK_PULSE_BT1: [u16; 240] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, //
    1, 2, 3, 4, 6, 9, 13, 19, 27, 37, 52, 71, //
    97, 131, 177, 235, 311, 407, 529, 682, 873, 1107, 1394, 1741, //
    2157, 2652, 3236, 3918, 4708, 5615, 6646, 7809, 9109, 10548, 12129, 13849, //
    15704, 17686, 19787, 21993, 24289, 26658, 29080, 31535, 34000, 36455, 38877, 41246, //
    43542, 45748, 47849, 49831, 51686, 53406, 54987, 56426, 57726, 58889, 59920, 60827, //
    61617, 62299, 62883, 63378, 63794, 64141, 64428, 64662, 64853, 65006, 65128, 65224, //
    65300, 65358, 65403, 65438, 65464, 65483, 65497, 65508, 65515, 65520, 65523, 65524, //
    65524, 65523, 65520, 65515, 65508, 65497, 65483, 65464, 65438, 65403, 65358, 65300, //
    65224, 65128, 65006, 64853, 64662, 64428, 64141, 63794, 63378, 62883, 62299, 61617, //
    60827, 59920, 58889, 57726, 56426, 54987, 53406, 51686, 49831, 47849, 45748, 43542, //
    41246, 38877, 36455, 34000, 31535, 29080, 26658, 24289, 21993, 19787, 17686, 15704, //
    13849, 12129, 10548, 9109, 7809, 6646, 5615, 4708, 3918, 3236, 2652, 2157, //
    1741, 1394, 1107, 873, 682, 529, 407, 311, 235, 177, 131, 97, //
    71, 52, 37, 27, 19, 13, 9, 6, 4, 3, 2, 1, //
    1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
];

/// The Gaussian-smoothed pulse of [`FtxEmit::Gfsk2`] (`b = 2.0`, WSJT-X's FT8), the same formula as
/// [`GFSK_PULSE_BT1`].
static GFSK_PULSE_BT2: [u16; 240] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 4, //
    8, 16, 31, 61, 113, 204, 356, 601, 984, 1559, 2394, 3564, //
    5146, 7211, 9811, 12972, 16680, 20878, 25466, 30305, 35230, 40069, 44657, 48855, //
    52563, 55724, 58324, 60389, 61971, 63141, 63976, 64551, 64934, 65179, 65331, 65422, //
    65474, 65504, 65519, 65527, 65531, 65533, 65534, 65535, 65535, 65535, 65535, 65535, //
    65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, //
    65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535, //
    65535, 65535, 65535, 65535, 65535, 65534, 65533, 65531, 65527, 65519, 65504, 65474, //
    65422, 65331, 65179, 64934, 64551, 63976, 63141, 61971, 60389, 58324, 55724, 52563, //
    48855, 44657, 40069, 35230, 30305, 25466, 20878, 16680, 12972, 9811, 7211, 5146, //
    3564, 2394, 1559, 984, 601, 356, 204, 113, 61, 31, 16, 8, //
    4, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
];

/// The pulse `x / upd` table steps into a symbol (`x` counts 1/`upd` of a step; the table has 80 steps a
/// symbol), interpolated between its two neighbours.
fn pulse_at(table: &[u16; 240], x: usize, upd: usize) -> u32 {
    let (q, frac) = (x / upd, x % upd);
    let a = table[q] as i32;
    if frac == 0 {
        return a as u32;
    }
    (a + (table[q + 1] as i32 - a) * frac as i32 / upd as i32) as u32
}

/// The shaped tone of update `step` (`0..tones * upd_per_sym`) in 1/65535 of a tone: symbol `step / upd`'s own
/// tone at the middle of its interval, half way to the previous and the next symbol's at its edges. A symbol
/// outside `first..=last` is not a neighbour, so a frame, and each carrier of a cut frame, starts and ends on
/// its own tones. [`FtxEmit::Fsk`] is the plain tone, unshaped.
pub fn gfsk_tone_q16(tones: &[u8; crate::ftx_tx::FT8_PACKED_BYTES], proto: FtxProto, step: usize, emit: FtxEmit, first: usize, last: usize) -> u32 {
    let upd = upd_per_sym(proto);
    let sym = (step / upd).clamp(first, last);
    if emit == FtxEmit::Fsk {
        return u32::from(proto.unpack_tone(tones, sym)) * 65_535;
    }
    let table = match emit {
        FtxEmit::Gfsk1 => &GFSK_PULSE_BT1,
        _ => &GFSK_PULSE_BT2,
    };
    let r = step % upd;
    let mut acc = 0u32;
    for d in [-1i32, 0, 1] {
        let k = (sym as i32 + d).clamp(first as i32, last as i32) as usize;
        // The previous symbol's pulse is the table's last third, this one's the middle, the next one's the first.
        let x = (1 - d) as usize * 80 * upd + r * 80;
        acc += u32::from(proto.unpack_tone(tones, k)) * pulse_at(table, x, upd);
    }
    acc
}

/// A frame's per-symbol uplink Doppler, as [`FtxProto::offset_mhz`] takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Doppler {
    /// The slot boundary the frame's symbols are timed from, in microseconds.
    pub slot_t0_us: u64,
    /// The residual at the frame start, in centihertz.
    pub start_chz: i16,
    /// The uplink rate, in centihertz per second.
    pub rate_chz_s: i16,
    /// The uplink acceleration, in centihertz per second squared.
    pub accel_chz_s2: i16,
}

impl Doppler {
    /// No Doppler: a frame on the ground dial.
    pub const NONE: Self = Doppler { slot_t0_us: 0, start_chz: 0, rate_chz_s: 0, accel_chz_s2: 0 };
}

/// Symbol `sym`'s frequency in millihertz: the frame's base, its tone and its Doppler.
pub fn sym_mhz(tones: &[u8; crate::ftx_tx::FT8_PACKED_BYTES], proto: FtxProto, sym: usize, base_mhz: u64, d: &Doppler) -> i64 {
    base_mhz as i64 + i64::from(proto.unpack_tone(tones, sym)) * proto.step_mhz() as i64 + i64::from(proto.offset_mhz(sym, d.slot_t0_us, d.start_chz, d.rate_chz_s, d.accel_chz_s2))
}

/// One carrier of a frame: the symbols sent on it and where its tones sit in the mantissa.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slice {
    /// The first symbol on this carrier.
    pub start: u8,
    /// One past its last.
    pub end: u8,
    /// The carrier (millihertz): the slice's span sits in the middle of [`window`].
    pub carrier_mhz: i64,
}

/// A frame's carriers, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub slices: [Slice; MAX_SLICES],
    pub len: usize,
}

/// Cut a frame starting at symbol `k0` into carriers whose tones each fit [`window`]: the span from the lowest
/// to the highest symbol frequency (Doppler included) is predicted, and the carrier set so that the span sits
/// in the middle of the window. A span too wide for one carrier is cut at a symbol boundary; the next carrier
/// starts there on its own first tone, a plain step from the one before. `None` when the frame needs more than
/// [`MAX_SLICES`] carriers.
pub fn plan(tones: &[u8; crate::ftx_tx::FT8_PACKED_BYTES], proto: FtxProto, k0: usize, base_mhz: u64, d: &Doppler, slope_1e4: i64) -> Option<Plan> {
    let n = proto.tones();
    let k0 = k0.min(n - 1);
    let (lo_m, hi_m) = window();
    let span_mhz = mhz_from_lsb(hi_m - lo_m, slope_1e4);
    let mut slices = [Slice { start: 0, end: 0, carrier_mhz: 0 }; MAX_SLICES];
    let mut len = 0usize;
    let mut start = k0;
    let mut lo = sym_mhz(tones, proto, k0, base_mhz, d);
    let mut hi = lo;
    for s in k0..n {
        let f = sym_mhz(tones, proto, s, base_mhz, d);
        let (nlo, nhi) = (lo.min(f), hi.max(f));
        if s > start && nhi - nlo > span_mhz {
            if len == MAX_SLICES {
                return None;
            }
            slices[len] = slice(start, s, lo, hi, slope_1e4);
            len += 1;
            start = s;
            (lo, hi) = (f, f);
        } else {
            (lo, hi) = (nlo, nhi);
        }
    }
    if len == MAX_SLICES {
        return None;
    }
    slices[len] = slice(start, n, lo, hi, slope_1e4);
    Some(Plan { slices, len: len + 1 })
}

/// The carrier for a span `(lo, hi)` in millihertz: half the mantissa range below the span's centre, which
/// puts that centre in the middle of the window.
fn slice(start: usize, end: usize, lo: i64, hi: i64, slope_1e4: i64) -> Slice {
    Slice { start: start as u8, end: end as u8, carrier_mhz: (lo + hi) / 2 - mhz_from_lsb(M_MAX, slope_1e4) / 2 }
}

/// The `REG_40` mantissa for update `step` of `slice`: its symbol's shaped tone and `extra_mhz` (the symbol's
/// Doppler) above the frame's base frequency, in steps of `slope_1e4` from the slice's carrier. Clamped to
/// `0..=255`, which [`plan`] keeps a slice's tones from reaching.
pub fn m_at(
    emit: FtxEmit,
    tones: &[u8; crate::ftx_tx::FT8_PACKED_BYTES],
    proto: FtxProto,
    step: usize,
    base_mhz: u64,
    slice: &Slice,
    extra_mhz: i32,
    slope_1e4: i64,
) -> u8 {
    let (first, last) = (slice.start as usize, (slice.end as usize).saturating_sub(1));
    let q16 = u64::from(gfsk_tone_q16(tones, proto, step, emit, first, last));
    let hz_mhz = base_mhz as i64 - slice.carrier_mhz + ((q16 * proto.step_mhz()) >> 16) as i64 + i64::from(extra_mhz);
    lsb_from_mhz(hz_mhz, slope_1e4).clamp(0, M_MAX) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ftx_ft4::FT4_TONES;
    use crate::ftx_tx::{FT8_PACKED_BYTES, FT8_TONES};

    const BASE: u64 = 14_074_000_000 + 1_500_000; // 14.074 MHz + 1500 Hz, in millihertz

    /// The error function, Abramowitz & Stegun 7.1.26 (absolute error below 1.5e-7).
    fn erf(x: f64) -> f64 {
        let t = 1.0 / (1.0 + 0.3275911 * x.abs());
        let y = 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * (-x * x).exp();
        if x < 0.0 {
            -y
        } else {
            y
        }
    }

    fn pulse(b: f64, i: usize) -> f64 {
        let c = core::f64::consts::PI * (2.0 / 2.0f64.ln()).sqrt();
        let t = (i as f64 - 119.5) / 80.0;
        0.5 * (erf(c * b * (t + 0.5)) - erf(c * b * (t - 0.5)))
    }

    /// The packed tone buffer of a frame whose symbol `i` carries `tone(i)`.
    fn packed(proto: FtxProto, tone: impl Fn(usize) -> u8) -> [u8; FT8_PACKED_BYTES] {
        let mut buf = [0u8; FT8_PACKED_BYTES];
        match proto {
            FtxProto::Ft8 => {
                let mut t = [0u8; FT8_TONES];
                for (i, v) in t.iter_mut().enumerate() {
                    *v = tone(i);
                }
                for (i, c) in crate::ftx_tx::pack_tones(&t).iter().enumerate() {
                    crate::ftx_tx::set_chunk(&mut buf, i as u8, c);
                }
            }
            FtxProto::Ft4 => {
                let mut t = [0u8; FT4_TONES];
                for (i, v) in t.iter_mut().enumerate() {
                    *v = tone(i);
                }
                for (i, c) in crate::ftx_ft4::pack_tones(&t).iter().enumerate() {
                    crate::ftx_ft4::set_chunk(&mut buf, i as u8, c);
                }
            }
        }
        buf
    }

    /// The whole frame on one carrier at `carrier_mhz`.
    fn whole(proto: FtxProto, carrier_mhz: i64) -> Slice {
        Slice { start: 0, end: proto.tones() as u8, carrier_mhz }
    }

    #[test]
    fn pulse_tables_are_the_formula() {
        for (table, b) in [(&GFSK_PULSE_BT1, 1.0), (&GFSK_PULSE_BT2, 2.0)] {
            for (i, &v) in table.iter().enumerate() {
                let want = pulse(b, i) * 65_535.0;
                assert!((f64::from(v) - want).abs() <= 1.0, "b {b} sample {i}: {v} vs {want}");
                assert_eq!(v, table[239 - i], "b {b} sample {i}: symmetric about the centre");
            }
            // Each update's three weights (the three symbols' pulses) add up to one tone.
            for r in 0..80 {
                let sum = i32::from(table[r]) + i32::from(table[r + 80]) + i32::from(table[r + 160]);
                assert!((65_535 - sum).abs() <= 1, "b {b} update {r}: {sum}");
            }
        }
        // b = 2 is the sharper pulse (WSJT-X's FT8): its 10..90 % rise is half as long as b = 1's, 28 samples
        // (0.35 of a symbol) against 14 (0.175).
        let rise = |t: &[u16; 240]| {
            let ten = (0..120).find(|&i| t[i] >= 6_554).unwrap();
            let ninety = (0..120).find(|&i| t[i] >= 58_982).unwrap();
            ninety - ten
        };
        assert_eq!((rise(&GFSK_PULSE_BT1), rise(&GFSK_PULSE_BT2)), (28, 14));
    }

    #[test]
    fn shaped_tone_is_the_symbol_at_its_centre() {
        let tones = packed(FtxProto::Ft8, |i| (i % 8) as u8);
        let all = (0, FT8_TONES - 1);
        for (emit, table) in [(FtxEmit::Gfsk1, &GFSK_PULSE_BT1), (FtxEmit::Gfsk2, &GFSK_PULSE_BT2)] {
            // A constant frame stays on its tone, to within the table's rounding.
            let flat = packed(FtxProto::Ft8, |_| 5);
            for step in 0..FT8_TONES * 80 {
                let q = gfsk_tone_q16(&flat, FtxProto::Ft8, step, emit, all.0, all.1) as i64;
                assert!((q - 5 * 65_535).abs() <= 8, "{emit:?} step {step}: {q}");
            }
            // The frame starts and ends on its own tones: no neighbour before the first or after the last.
            assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft8, 0, emit, all.0, all.1), 0);
            assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft8, FT8_TONES * 80 - 1, emit, all.0, all.1), 6 * 65_535);
            // In the middle of a symbol the tone itself holds the pulse's peak, the neighbours what is left.
            for s in 1..FT8_TONES - 1 {
                let q = gfsk_tone_q16(&tones, FtxProto::Ft8, s * 80 + 40, emit, all.0, all.1) as i64;
                let (prev, own, next) = (((s - 1) % 8) as i64, (s % 8) as i64, ((s + 1) % 8) as i64);
                let want = prev * i64::from(table[200]) + own * i64::from(table[120]) + next * i64::from(table[40]);
                assert_eq!(q, want, "{emit:?} symbol {s}");
                assert!(own * 65_000 <= q && q <= own * 65_535 + 7 * 600, "{emit:?} symbol {s}: {q}");
            }
            // A carrier's slice is a frame of its own: its first and last symbols have no neighbour.
            assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft8, 10 * 80, emit, 10, 20), 2 * 65_535);
            assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft8, 21 * 80 - 1, emit, 10, 20), 4 * 65_535);
            assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft8, 15 * 80 + 40, emit, 10, 20), 7 * i64::from(table[120]) as u32 + 6 * i64::from(table[200]) as u32 + 0);
        }
        // Plain FSK is the symbol's own tone all the way through.
        for s in 0..FT8_TONES {
            for r in [0, 39, 79] {
                assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft8, s * 80 + r, FtxEmit::Fsk, all.0, all.1), ((s % 8) * 65_535) as u32);
            }
        }
    }

    #[test]
    fn ft4_reads_the_same_pulse_at_24_updates() {
        // FT4's 48 ms symbol is 24 updates: the same trajectory, sampled every 80/24 of a table step.
        let tones = packed(FtxProto::Ft4, |i| (i % 4) as u8);
        let all = (0, FT4_TONES - 1);
        let flat = packed(FtxProto::Ft4, |_| 3);
        for step in 0..FT4_TONES * 24 {
            let q = gfsk_tone_q16(&flat, FtxProto::Ft4, step, FtxEmit::Gfsk1, all.0, all.1) as i64;
            assert!((q - 3 * 65_535).abs() <= 8, "step {step}: {q}");
        }
        assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft4, 0, FtxEmit::Gfsk1, all.0, all.1), 0);
        assert_eq!(gfsk_tone_q16(&tones, FtxProto::Ft4, FT4_TONES * 24 - 1, FtxEmit::Gfsk1, all.0, all.1), 0, "symbol 104 is tone 0");
        // Half way through symbol 5 (tone 1, between 0 and 2) is the 40th of the 80 table steps, as FT8's is.
        let q = gfsk_tone_q16(&tones, FtxProto::Ft4, 5 * 24 + 12, FtxEmit::Gfsk1, all.0, all.1) as i64;
        let at = |i: usize| i64::from(GFSK_PULSE_BT1[i + 80]) + 2 * i64::from(GFSK_PULSE_BT1[i]);
        assert_eq!(q, at(40));
        // Between table steps it interpolates: a quarter of the way through symbol 5 is step 20 of 80, and the
        // update before it (16.67) two thirds of the way from 16 to 17, to within the three weights' rounding.
        let q = gfsk_tone_q16(&tones, FtxProto::Ft4, 5 * 24 + 6, FtxEmit::Gfsk1, all.0, all.1) as i64;
        assert_eq!(q, at(20), "step 20 of 80 is an exact table step");
        let q = gfsk_tone_q16(&tones, FtxProto::Ft4, 5 * 24 + 5, FtxEmit::Gfsk1, all.0, all.1) as i64;
        let two_thirds = (at(16) + at(17) * 2) / 3;
        assert!((q - two_thirds).abs() <= 8, "{q} vs {two_thirds}");
    }

    #[test]
    fn mantissa_follows_the_tone_and_the_doppler() {
        let tones = packed(FtxProto::Ft8, |i| (i % 8) as u8);
        // 6.25 Hz is 17.3 steps: tone 7 lands 121 above tone 0, on a carrier at the base frequency.
        let m = |step: usize, extra: i32| m_at(FtxEmit::Gfsk2, &tones, FtxProto::Ft8, step, BASE, &whole(FtxProto::Ft8, BASE as i64), extra, SLOPE_1E4);
        assert_eq!(m(0, 0), 0);
        assert_eq!(m(FT8_TONES * 80 - 1, 0), 104, "the last symbol's tone");
        let top = (0..FT8_TONES * 80).map(|step| m(step, 0)).max().unwrap();
        assert_eq!(top, 121);
        for step in 0..FT8_TONES * 80 {
            assert!(m(step, 0) <= 121, "step {step}");
        }
        // 10 Hz of Doppler is 27.7 steps, added to the shaped tone.
        assert_eq!(m(0, 10_000), 28);
        assert_eq!(m(0, -10_000), 0, "clamped at the bottom");
        // The limits hold whatever is asked for.
        let low = whole(FtxProto::Ft8, BASE as i64 + 100_000);
        assert_eq!(m_at(FtxEmit::Fsk, &tones, FtxProto::Ft8, 0, BASE, &low, 0, SLOPE_1E4), 0);
        assert_eq!(m_at(FtxEmit::Fsk, &tones, FtxProto::Ft8, 7 * 80, BASE, &low, 0, SLOPE_1E4), 0);
        let high = whole(FtxProto::Ft8, BASE as i64 - 100_000);
        assert_eq!(m_at(FtxEmit::Fsk, &tones, FtxProto::Ft8, 0, BASE, &high, 0, SLOPE_1E4), 255);
        assert_eq!(lsb_from_mhz(3_612, SLOPE_1E4), 10);
        assert_eq!(lsb_from_mhz(-3_612, SLOPE_1E4), -10);
        assert_eq!(lsb_from_mhz(180, SLOPE_1E4), 0, "rounds to the nearest");
        assert_eq!(lsb_from_mhz(181, SLOPE_1E4), 1);
        assert_eq!(mhz_from_lsb(255, SLOPE_1E4), 92_106);
    }

    #[test]
    fn one_carrier_holds_a_whole_frame() {
        assert_eq!(window(), (13, 242));
        let (lo, hi) = window();
        // FT8: 43.75 Hz of tones, 121 steps of the 229 the window holds.
        let tones = packed(FtxProto::Ft8, |i| (i % 8) as u8);
        let p = plan(&tones, FtxProto::Ft8, 0, BASE, &Doppler::NONE, SLOPE_1E4).unwrap();
        assert_eq!(p.len, 1);
        let s = p.slices[0];
        assert_eq!((s.start, s.end), (0, FT8_TONES as u8));
        // The span's centre (21.875 Hz up) sits half the mantissa range (46.053 Hz) above the carrier.
        assert_eq!(s.carrier_mhz, BASE as i64 + 21_875 - 46_053);
        assert_eq!(lsb_from_mhz(BASE as i64 - s.carrier_mhz, SLOPE_1E4), 67, "tone 0");
        for emit in [FtxEmit::Gfsk1, FtxEmit::Gfsk2] {
            for step in 0..FT8_TONES * 80 {
                let m = i64::from(m_at(emit, &tones, FtxProto::Ft8, step, BASE, &s, 0, SLOPE_1E4));
                assert!((lo..=hi).contains(&m), "{emit:?} step {step}: {m}");
            }
        }
        // FT4: 62.5 Hz of tones, 173 steps, still one carrier.
        let tones = packed(FtxProto::Ft4, |i| (i % 4) as u8);
        let p = plan(&tones, FtxProto::Ft4, 0, BASE, &Doppler::NONE, SLOPE_1E4).unwrap();
        assert_eq!(p.len, 1);
        let s = p.slices[0];
        assert_eq!(s.carrier_mhz, BASE as i64 + 31_249 - 46_053);
        assert_eq!(lsb_from_mhz(BASE as i64 - s.carrier_mhz, SLOPE_1E4), 41, "tone 0");
        for emit in [FtxEmit::Gfsk1, FtxEmit::Gfsk2] {
            for step in 0..FT4_TONES * 24 {
                let m = i64::from(m_at(emit, &tones, FtxProto::Ft4, step, BASE, &s, 0, SLOPE_1E4));
                assert!((lo..=hi).contains(&m), "{emit:?} step {step}: {m}");
            }
        }
        // A late frame starts at its first symbol still to send, on the tones that are left: these five are all
        // tone 0, so the carrier sits half the mantissa range below the base.
        let late = packed(FtxProto::Ft4, |i| if i < 100 { 3 } else { 0 });
        let p = plan(&late, FtxProto::Ft4, 100, BASE, &Doppler::NONE, SLOPE_1E4).unwrap();
        assert_eq!((p.slices[0].start, p.slices[0].end), (100, FT4_TONES as u8));
        assert_eq!(p.slices[0].carrier_mhz, BASE as i64 - 46_053);
    }

    #[test]
    fn a_span_too_wide_is_cut_at_symbol_boundaries() {
        let (lo, hi) = window();
        // Half the step: the window holds 34.4 Hz, so a frame that climbs the tones and comes back down (one
        // tone at a time, 43.75 Hz in all) needs six carriers.
        let slope = 1_500;
        let tones = packed(FtxProto::Ft8, |i| {
            let k = (i / 2) % 14;
            if k < 8 {
                k as u8
            } else {
                (14 - k) as u8
            }
        });
        let p = plan(&tones, FtxProto::Ft8, 0, BASE, &Doppler::NONE, slope).unwrap();
        assert_eq!(p.len, 6, "{p:?}");
        assert_eq!(p.slices[0].start, 0);
        assert_eq!(p.slices[p.len - 1].end, FT8_TONES as u8);
        for (i, s) in p.slices[..p.len].iter().enumerate() {
            if i > 0 {
                assert_eq!(s.start, p.slices[i - 1].end, "the carriers meet at a symbol boundary");
            }
            assert!(s.end > s.start);
            // Every update of every symbol on the carrier is inside the window, the pulse's ends included.
            for step in s.start as usize * 80..s.end as usize * 80 {
                let m = i64::from(m_at(FtxEmit::Gfsk1, &tones, FtxProto::Ft8, step, BASE, s, 0, slope));
                assert!((lo..=hi).contains(&m), "carrier {i} step {step}: {m}");
            }
        }
        // A frame that would need more carriers than there are is refused (a twelfth of the step: the window
        // holds two tones).
        assert!(plan(&tones, FtxProto::Ft8, 0, BASE, &Doppler::NONE, 300).is_none());
    }

    #[test]
    fn doppler_is_part_of_the_span() {
        // 2 Hz/s over FT4's 5 s is 10 Hz, inside the window on its own; 20 Hz/s is 100 Hz, and the carriers move
        // with it.
        let tones = packed(FtxProto::Ft4, |i| (i % 4) as u8);
        let d = |rate: i16| Doppler { slot_t0_us: 1_000_000_000, start_chz: 0, rate_chz_s: rate, accel_chz_s2: 0 };
        let quiet = plan(&tones, FtxProto::Ft4, 0, BASE, &d(200), SLOPE_1E4).unwrap();
        assert_eq!(quiet.len, 1);
        let fast = plan(&tones, FtxProto::Ft4, 0, BASE, &d(2_000), SLOPE_1E4).unwrap();
        assert_eq!(fast.len, 5, "{fast:?}");
        // The first carrier holds the start of the frame, where the Doppler is still small, and the last one
        // the end, 100 Hz up.
        let f0 = sym_mhz(&tones, FtxProto::Ft4, 0, BASE, &d(2_000));
        let last = sym_mhz(&tones, FtxProto::Ft4, FT4_TONES - 1, BASE, &d(2_000));
        assert!((fast.slices[0].carrier_mhz - f0).abs() < 60_000, "{fast:?}");
        assert!((fast.slices[fast.len - 1].carrier_mhz - last).abs() < 60_000, "{fast:?}");
        assert!(last - f0 > 99_000, "{last}");
        let (lo, hi) = window();
        for (i, s) in fast.slices[..fast.len].iter().enumerate() {
            for step in s.start as usize * 24..s.end as usize * 24 {
                let sym = step / 24;
                let m = i64::from(m_at(FtxEmit::Gfsk1, &tones, FtxProto::Ft4, step, BASE, s, proto_doppler(&d(2_000), sym), SLOPE_1E4));
                assert!((lo..=hi).contains(&m), "carrier {i} step {step}: {m}");
            }
        }
    }

    /// Symbol `sym`'s Doppler in millihertz, as [`m_at`] takes it.
    fn proto_doppler(d: &Doppler, sym: usize) -> i32 {
        FtxProto::Ft4.offset_mhz(sym, d.slot_t0_us, d.start_chz, d.rate_chz_s, d.accel_chz_s2)
    }
}
