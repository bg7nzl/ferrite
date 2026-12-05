//! FT8 transmit frame packing and 15 s slot truncation math.
//!
//! An FT8 frame is 79 tones (`0..7`), nominal start `+0.500 s` into a 15 s UTC slot, `160 ms` (`160_000 µs`) per
//! symbol, ending at `+13.140 s`. A key-up inside `0..5.000 s` either waits for `+0.500 s` (`< 0.500 s`) or skips
//! already-elapsed symbols so the remaining tail still ends at `+13.140 s`.

/// Symbols in one FT8 transmission.
pub const FT8_TONES: usize = 79;
/// Bytes needed to pack 79 three-bit tones (`8` tones per `3` bytes × `10` groups = `30` bytes = `6 × 5`).
pub const FT8_PACKED_BYTES: usize = 30;
/// Chunks of 5 bytes sent over [`crate::msg::RadioCmd::Ft8Tones`].
pub const FT8_CHUNKS: usize = 6;
/// Nominal TX start after the 15 s UTC slot boundary, milliseconds (`0.500 s`).
pub const FT8_NOM_START_MS: u16 = 500;
/// Nominal TX start in microseconds.
pub const FT8_NOM_START_US: u64 = 500_000;
/// Latest elapsed slot time at which a truncated FT8 transmission may still begin, milliseconds (`5.000 s`).
pub const FT8_MAX_START_MS: u16 = 5_000;
/// Latest elapsed slot time in microseconds.
pub const FT8_MAX_START_US: u64 = 5_000_000;
/// One FT8 symbol period in microseconds (`160.000 ms`).
pub const FT8_SYM_US: u64 = 160_000;
/// Nominal end of symbol 78 from the 15 s UTC slot boundary, milliseconds (`13.140 s`).
pub const FT8_END_MS: u16 = 13_140;
/// Nominal end of symbol 78 in microseconds (`500_000 + 79 * 160_000`).
pub const FT8_END_US: u64 = FT8_NOM_START_US + (FT8_TONES as u64) * FT8_SYM_US;
/// Tone spacing in millihertz (`6.250 Hz`).
pub const FT8_STEP_MHZ: u64 = 6_250;
/// Fixed audio offset for the minimal TX PoC, Hz.
pub const FT8_AUDIO_HZ: u16 = 1_500;
/// Fixed message for the minimal TX PoC.
pub const FT8_POC_TEXT: &str = "CQ BG7NZL OL63";

/// Pack 79 tones (`0..7`) into six 5-byte [`crate::msg::RadioCmd::Ft8Tones`] chunks (8 tones per 24-bit group).
pub fn pack_tones(tones: &[u8; FT8_TONES]) -> [[u8; 5]; FT8_CHUNKS] {
    let mut raw = [0u8; FT8_PACKED_BYTES];
    let mut g = 0usize;
    while g < 10 {
        let base = g * 8;
        let mut w = 0u32;
        let mut j = 0usize;
        while j < 8 {
            let idx = base + j;
            if idx < FT8_TONES {
                w |= ((tones[idx] & 7) as u32) << (j * 3);
            }
            j += 1;
        }
        raw[g * 3] = w as u8;
        raw[g * 3 + 1] = (w >> 8) as u8;
        raw[g * 3 + 2] = (w >> 16) as u8;
        g += 1;
    }
    let mut out = [[0u8; 5]; FT8_CHUNKS];
    let mut c = 0usize;
    while c < FT8_CHUNKS {
        let mut k = 0usize;
        while k < 5 {
            out[c][k] = raw[c * 5 + k];
            k += 1;
        }
        c += 1;
    }
    out
}

/// Store one 5-byte chunk into the Radio task's 30-byte packed tone buffer.
pub fn set_chunk(buf: &mut [u8; FT8_PACKED_BYTES], chunk: u8, packed: &[u8; 5]) {
    let c = chunk as usize;
    if c < FT8_CHUNKS {
        let at = c * 5;
        buf[at..at + 5].copy_from_slice(packed);
    }
}

/// Read tone `sym` (`0..79`) from the 30-byte packed buffer (`0` if out of range).
pub const fn unpack_tone(buf: &[u8; FT8_PACKED_BYTES], sym: usize) -> u8 {
    if sym >= FT8_TONES {
        return 0;
    }
    let g = (sym / 8) * 3;
    let shift = (sym & 7) * 3;
    let w = (buf[g] as u32) | ((buf[g + 1] as u32) << 8) | ((buf[g + 2] as u32) << 16);
    ((w >> shift) & 7) as u8
}

/// Initial symbol `(k0, next_edge_us)` for a transmission starting `elapsed_us` into the 15 s slot.
///
/// `next_edge_us` is relative to `slot_t0_us`: symbol `k0 + 1` starts at `slot_t0_us + next_edge_us`, keeping
/// symbol 78's end pinned to `slot_t0_us + 13_140_000` (`13.14 s`). Returns `None` if past the 5.0 s start window.
pub const fn start_symbol(elapsed_us: u64) -> Option<(u8, u64)> {
    if elapsed_us >= FT8_MAX_START_US {
        return None;
    }
    let k0 = if elapsed_us <= FT8_NOM_START_US {
        0usize
    } else {
        ((elapsed_us - FT8_NOM_START_US) / FT8_SYM_US) as usize
    };
    if k0 >= FT8_TONES {
        return None;
    }
    let next_edge_us = FT8_NOM_START_US + (k0 as u64 + 1) * FT8_SYM_US;
    Some((k0 as u8, next_edge_us))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_unpack_roundtrip_79_tones() {
        let mut tones = [0u8; FT8_TONES];
        for (i, t) in tones.iter_mut().enumerate() {
            *t = ((i * 5 + 3) % 8) as u8;
        }
        let chunks = pack_tones(&tones);
        let mut buf = [0u8; FT8_PACKED_BYTES];
        for (i, c) in chunks.iter().enumerate() {
            set_chunk(&mut buf, i as u8, c);
        }
        for (i, &want) in tones.iter().enumerate() {
            assert_eq!(unpack_tone(&buf, i), want, "sym {i}");
        }
        assert_eq!(unpack_tone(&buf, FT8_TONES), 0);
    }

    #[test]
    fn truncation_aligns_tail_to_13_14s() {
        assert_eq!(start_symbol(0), Some((0, 660_000)));
        assert_eq!(start_symbol(500_000), Some((0, 660_000)));
        assert_eq!(start_symbol(659_999), Some((0, 660_000)));
        assert_eq!(start_symbol(660_000), Some((1, 820_000)));
        // 2.15 s into slot -> 1.65 s past +0.5 s -> symbol 10 (1.60..1.76 s), next edge at 0.5 + 1.76 = 2.26 s.
        let (k0, next_us) = start_symbol(2_150_000).unwrap();
        assert_eq!((k0, next_us), (10, 2_260_000));
        let remaining_after_k0 = (FT8_TONES - 1 - k0 as usize) as u64;
        assert_eq!(next_us + remaining_after_k0 * FT8_SYM_US, FT8_END_US);
        // 4.999 s into slot -> symbol 28, still accepted; 5.000 s -> refused.
        let (klast, next_last) = start_symbol(4_999_000).unwrap();
        assert_eq!(klast, 28);
        assert_eq!(next_last + (FT8_TONES - 1 - klast as usize) as u64 * FT8_SYM_US, FT8_END_US);
        assert_eq!(start_symbol(5_000_000), None);
    }
}
