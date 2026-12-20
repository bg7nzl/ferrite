//! FT4 transmit frame packing, 7.5 s slot phase, and uplink Doppler math.
//!
//! An FT4 frame is 105 four-tone symbols (`0..3`), `48 ms` (`48_000 µs`) per symbol, starting nominally `+0.500 s`
//! into a `7.5 s` UTC slot and ending at `+5.540 s`. A key-up up to `1.0 s` after that nominal start still sends all
//! 105 symbols from symbol 0; nothing is truncated. Later than that the slot is refused, so the latest frame ends at
//! `+6.540 s`.
//!
//! The tones are two bits each: 105 tones = 210 bits = 26.25 bytes, packed as four tones per byte into the low 27
//! bytes of the same 30-byte (`6 × 5`) buffer [`crate::msg::RadioCmd::FtxTones`] carries. Bytes 27..30 are zero.
//!
//! The per-symbol Doppler helper works in integer arithmetic: symbol times are exact microseconds, and the
//! start/rate/acceleration terms (centihertz) are evaluated in an `i128` intermediate and truncated to millihertz.

/// Symbols in one FT4 transmission.
pub const FT4_TONES: usize = 105;
/// Bytes reserved for the packed tones: six 5-byte [`crate::msg::RadioCmd::FtxTones`] chunks.
pub const FT4_PACKED_BYTES: usize = 30;
/// Chunks of 5 bytes sent over [`crate::msg::RadioCmd::FtxTones`].
pub const FT4_CHUNKS: usize = 6;
/// Length of one FT4 UTC slot in milliseconds (`7.5 s`); boundaries are multiples of it.
pub const FT4_SLOT_MS: u64 = 7_500;
/// Nominal TX start after the 7.5 s UTC slot boundary, milliseconds (`0.500 s`).
pub const FT4_NOM_START_MS: u16 = 500;
/// Nominal TX start in microseconds.
pub const FT4_NOM_START_US: u64 = 500_000;
/// Latest start after the slot boundary, milliseconds: nominal `+1.000 s` (`1.500 s`), still the whole frame.
pub const FT4_MAX_START_MS: u16 = FT4_NOM_START_MS + 1_000;
/// Latest start after the slot boundary in microseconds.
pub const FT4_MAX_START_US: u64 = FT4_NOM_START_US + 1_000_000;
/// One FT4 symbol period in microseconds (`48.000 ms`).
pub const FT4_SYM_US: u64 = 48_000;
/// Nominal end of symbol 104 from the 7.5 s UTC slot boundary, milliseconds (`5.540 s`).
pub const FT4_END_MS: u16 = 5_540;
/// Nominal end of symbol 104 in microseconds (`500_000 + 105 * 48_000`).
pub const FT4_END_US: u64 = FT4_NOM_START_US + (FT4_TONES as u64) * FT4_SYM_US;
/// Tone spacing in millihertz (`20.8333 Hz`; the protocol's `12_000 / 576` is `20.8333... Hz`).
pub const FT4_STEP_MHZ: u64 = 20_833;

const _: () = assert!(FT4_END_US == 5_540_000);
const _: () = assert!(FT4_MAX_START_US == 1_500_000);
const _: () = assert!(FT4_TONES.div_ceil(4) <= FT4_PACKED_BYTES);

/// Pack 105 two-bit tones into six 5-byte [`crate::msg::RadioCmd::FtxTones`] chunks (four tones per byte).
///
/// Tones `4n..4n+3` are the low to high two-bit fields of byte `n`; byte 26 carries tone 104 and bytes 27..30 are
/// zero. Chunk `c` is bytes `5c..5c+5`.
pub fn pack_tones(tones: &[u8; FT4_TONES]) -> [[u8; 5]; FT4_CHUNKS] {
    let mut raw = [0u8; FT4_PACKED_BYTES];
    let mut i = 0usize;
    while i < FT4_TONES {
        raw[i / 4] |= (tones[i] & 3) << ((i & 3) * 2);
        i += 1;
    }
    let mut out = [[0u8; 5]; FT4_CHUNKS];
    let mut c = 0usize;
    while c < FT4_CHUNKS {
        let mut k = 0usize;
        while k < 5 {
            out[c][k] = raw[c * 5 + k];
            k += 1;
        }
        c += 1;
    }
    out
}

/// Store one 5-byte chunk into the Radio task's 30-byte packed tone buffer (ignored when `chunk >= 6`).
pub fn set_chunk(buf: &mut [u8; FT4_PACKED_BYTES], chunk: u8, packed: &[u8; 5]) {
    let c = chunk as usize;
    if c < FT4_CHUNKS {
        let at = c * 5;
        buf[at..at + 5].copy_from_slice(packed);
    }
}

/// Read tone `sym` (`0..105`) from the 30-byte packed buffer (`0` if out of range).
pub const fn unpack_tone(buf: &[u8; FT4_PACKED_BYTES], sym: usize) -> u8 {
    if sym >= FT4_TONES {
        return 0;
    }
    (buf[sym / 4] >> ((sym & 3) * 2)) & 3
}

/// When an FT4 frame starting after `elapsed_us` into the 7.5 s slot should begin, in microseconds from the slot
/// boundary, or `None` if this slot is too late.
///
/// Before the nominal `+0.500 s` the frame waits for it. Between `+0.500 s` and the latest `+1.500 s` it starts at
/// `elapsed_us` and still sends all 105 symbols from symbol 0; there is no truncation. At exactly `+1.500 s` it is
/// still accepted, so the latest frame ends at `+6.540 s`.
pub const fn frame_start_us(elapsed_us: u64) -> Option<u64> {
    if elapsed_us > FT4_MAX_START_US {
        return None;
    }
    Some(if elapsed_us > FT4_NOM_START_US { elapsed_us } else { FT4_NOM_START_US })
}

/// Where a UTC millisecond falls in the 7.5 s FT4 slot grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotPhase {
    /// Slot number since the epoch: `utc_ms / 7500`.
    pub slot: u64,
    /// Absolute UTC ms of the boundary at or before `utc_ms` (`utc_ms - utc_ms % 7500`).
    pub boundary_ms: u64,
    /// Absolute UTC ms of this slot's nominal frame start: [`SlotPhase::boundary_ms`] + `500`.
    pub frame_start_ms: u64,
    /// Milliseconds since the boundary, `0..7500` (`0` exactly on a boundary).
    pub elapsed_ms: u16,
    /// Milliseconds until the next boundary, `1..=7500` (`7500` exactly on a boundary).
    pub to_next_ms: u16,
}

/// The 7.5 s FT4 slot phase for `utc_ms`, at the caller's millisecond precision.
///
/// A boundary is any `utc_ms` with `utc_ms % 7500 == 0`; the frame starts `500 ms` later in that slot.
pub const fn slot_phase(utc_ms: u64) -> SlotPhase {
    let slot = utc_ms / FT4_SLOT_MS;
    let boundary_ms = slot * FT4_SLOT_MS;
    let elapsed_ms = (utc_ms - boundary_ms) as u16;
    SlotPhase {
        slot,
        boundary_ms,
        frame_start_ms: boundary_ms + FT4_NOM_START_MS as u64,
        elapsed_ms,
        to_next_ms: (FT4_SLOT_MS as u16) - elapsed_ms,
    }
}

/// Nominal start of symbol `sym` from the slot boundary, in microseconds (`500_000 + sym * 48_000`).
///
/// The symbol number is the frame's own absolute `0..105`, also for a late frame.
pub const fn symbol_time_us(slot_t0_us: u64, sym: usize) -> u64 {
    slot_t0_us + FT4_NOM_START_US + (sym as u64) * FT4_SYM_US
}

/// Uplink Doppler offset for symbol `sym` of an FT4 frame, in millihertz (`0.001 Hz`).
///
/// `slot_t0_us` is the 7.5 s slot boundary and `frame_start_us` the frame's actual start, both absolute
/// microseconds; symbol `sym` is at its nominal grid time [`symbol_time_us`] and `dt_s = (t_sym - t_frame_start) /
/// 1_000_000`. `start_c_hz` is the residual at the frame start, `rate_c_hz_s` and `accel_c_hz_s2` the uplink rate
/// and acceleration, all in centihertz (`0.01 Hz`, `0.01 Hz/s`, `0.01 Hz/s²`). The coarse uplink Doppler (absolute
/// ±3.5 kHz) is [`crate::msg::RadioCmd::SatUp`]'s, not this.
///
/// Arithmetic is integer only: `dt` is exact to the microsecond, each term is truncated once to millihertz, so the
/// result is within `0.002 Hz` of the real-valued polynomial.
pub fn doppler_offset_mhz(
    sym: usize,
    slot_t0_us: u64,
    frame_start_us: u64,
    start_c_hz: i16,
    rate_c_hz_s: i16,
    accel_c_hz_s2: i16,
) -> i32 {
    let t_sym_us = symbol_time_us(slot_t0_us, sym) as i128;
    offset_mhz_at_dt_us(t_sym_us - frame_start_us as i128, start_c_hz, rate_c_hz_s, accel_c_hz_s2)
}

/// Transmit frequency for one FT4 symbol, in millihertz.
///
/// The tone step is added to `base_mhz` on its own; `offset_mhz` (the Doppler correction) is added after it, never
/// folded into [`FT4_STEP_MHZ`].
pub fn symbol_mhz(base_mhz: u64, tone: u8, offset_mhz: i32) -> u64 {
    let f = base_mhz as i64 + (tone & 3) as i64 * FT4_STEP_MHZ as i64 + offset_mhz as i64;
    if f <= 0 { 0 } else { f as u64 }
}

/// The Doppler polynomial at `dt_us` microseconds from the frame start, in millihertz.
fn offset_mhz_at_dt_us(dt_us: i128, start_c_hz: i16, rate_c_hz_s: i16, accel_c_hz_s2: i16) -> i32 {
    const US_PER_S: i128 = 1_000_000;
    let dt2 = dt_us * dt_us;
    let mhz = i128::from(start_c_hz) * 10
        + i128::from(rate_c_hz_s) * 10 * dt_us / US_PER_S
        + i128::from(accel_c_hz_s2) * 10 * dt2 / (2 * US_PER_S * US_PER_S);
    mhz as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_unpack_roundtrip_105_tones() {
        let mut tones = [0u8; FT4_TONES];
        for (i, t) in tones.iter_mut().enumerate() {
            *t = ((i * 3 + 1) & 3) as u8;
        }
        let chunks = pack_tones(&tones);
        let mut buf = [0u8; FT4_PACKED_BYTES];
        for (i, c) in chunks.iter().enumerate() {
            set_chunk(&mut buf, i as u8, c);
        }
        for (i, &want) in tones.iter().enumerate() {
            assert_eq!(unpack_tone(&buf, i), want, "sym {i}");
        }
        // Four tones per byte, four bytes to a chunk; byte 26 holds tone 104, bytes 27..30 are padding.
        assert_eq!(buf[26], tones[104]);
        assert_eq!(&buf[27..], &[0, 0, 0], "padding zero");
        assert_eq!(&chunks[5][2..], &[0, 0, 0], "chunk 5 padding");
        assert_eq!(unpack_tone(&buf, FT4_TONES), 0);
    }

    #[test]
    fn ft4_start_window_no_truncation() {
        // Relative to the nominal start: 0, +0.5 s and +1.0 s all send the whole frame.
        assert_eq!(frame_start_us(0), Some(FT4_NOM_START_US));
        assert_eq!(frame_start_us(FT4_NOM_START_US), Some(FT4_NOM_START_US));
        assert_eq!(frame_start_us(1_000_000), Some(1_000_000));
        assert_eq!(frame_start_us(FT4_MAX_START_US), Some(FT4_MAX_START_US));
        // +1.5 s after the nominal start (2.0 s into the slot) is too late for this slot.
        assert_eq!(frame_start_us(FT4_MAX_START_US + 1), None);
        assert_eq!(frame_start_us(2_000_000), None);
        // The latest accepted frame still starts at symbol 0 and ends at +6.540 s.
        let start = frame_start_us(FT4_MAX_START_US).unwrap();
        assert_eq!(start + (FT4_TONES as u64) * FT4_SYM_US, 6_540_000);
        assert_eq!(FT4_TONES, 105);
    }

    #[test]
    fn ft4_slot_phase_7p5s() {
        let b = slot_phase(0);
        assert_eq!((b.slot, b.boundary_ms, b.frame_start_ms), (0, 0, 500));
        assert_eq!((b.elapsed_ms, b.to_next_ms), (0, 7500), "a boundary");
        let before = slot_phase(7_499);
        assert_eq!((before.slot, before.elapsed_ms, before.to_next_ms), (0, 7_499, 1));
        assert_eq!(before.frame_start_ms, 500);
        let next = slot_phase(7_500);
        assert_eq!((next.slot, next.boundary_ms, next.frame_start_ms), (1, 7_500, 8_000));
        assert_eq!((next.elapsed_ms, next.to_next_ms), (0, 7500), "7500 ms is a boundary");
        // Millisecond phase inside a later slot, and the frame-start offset from the boundary.
        let p = slot_phase(1_234 * 7_500 + 1_234);
        assert_eq!((p.slot, p.boundary_ms, p.elapsed_ms), (1_234, 1_234 * 7_500, 1_234));
        assert_eq!(p.frame_start_ms - p.boundary_ms, FT4_NOM_START_MS as u64);
        // At +499 ms the frame is still 1 ms away; at +500 ms it has started.
        let just_before = slot_phase(p.boundary_ms + 499);
        assert_eq!(just_before.frame_start_ms - just_before.boundary_ms, 500);
        assert_eq!(just_before.frame_start_ms - (just_before.boundary_ms + 499), 1);
        let at_start = slot_phase(p.boundary_ms + 500);
        assert_eq!(at_start.frame_start_ms, at_start.boundary_ms + 500);
    }

    #[test]
    fn ft4_non_doppler_rate_zero() {
        for sym in 0..FT4_TONES {
            for frame_start in [FT4_NOM_START_US, FT4_MAX_START_US] {
                assert_eq!(doppler_offset_mhz(sym, 0, frame_start, 0, 0, 0), 0, "sym {sym}");
            }
        }
    }

    #[test]
    fn ft4_step_residual_within_50_mhz() {
        // Compare tone * FT4_STEP_MHZ with 20.8333 Hz in tenths of a millihertz.
        const EXACT_TENTH_MHZ: i64 = 208_333;
        let mut worst = 0i64;
        for tone in 0..4u64 {
            let used = tone as i64 * FT4_STEP_MHZ as i64 * 10;
            let residual = (tone as i64 * EXACT_TENTH_MHZ - used).abs();
            worst = worst.max(residual);
        }
        // 0.05 Hz = 500 tenths of a millihertz.
        assert!(worst <= 500, "worst {worst} (0.1 mHz units)");
        assert_eq!(worst, 9, "0.9 mHz = 0.0009 Hz");
    }

    #[test]
    fn ft4_symbol_time_and_doppler_rate() {
        // Symbol 0 starts at +0.5 s, symbol 104 at +5.492 s, from the slot boundary.
        assert_eq!(symbol_time_us(0, 0), 500_000);
        assert_eq!(symbol_time_us(0, 104), 5_492_000);
        // A 1 Hz/s uplink drift over one 48 ms symbol is 48 mHz.
        assert_eq!(doppler_offset_mhz(1, 0, FT4_NOM_START_US, 0, 100, 0), 48);
        // 1 Hz/s^2 for 0.5 s is 0.125 Hz.
        assert_eq!(doppler_offset_mhz(0, 0, 0, 0, 0, 100), 125);
        // The tone step and the Doppler offset are separate: 3 * 20.8333 Hz + 1 Hz.
        assert_eq!(symbol_mhz(146_520_000, 3, 1_000), 146_520_000 + 3 * FT4_STEP_MHZ + 1_000);
    }

    #[test]
    fn ft4_doppler_quadratic_5s() {
        // Second-order term at the 5.04 s frame end, if acceleration alone is ignored.
        assert_eq!(offset_mhz_at_dt_us(5_040_000, 0, 0, 50), 6_350, "0.5 Hz/s^2 -> 6.35 Hz");
        assert_eq!(offset_mhz_at_dt_us(5_040_000, 0, 0, 100), 12_700, "1 Hz/s^2 -> 12.7 Hz");
    }
}
