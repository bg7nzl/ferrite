//! FT4 protocol layer: the 105-symbol frame, its four sync blocks, Gray mapping, the pre-CRC XOR,
//! the 4-tone soft demapper, and the encoder.
//!
//! The frame is `R S4 D29 S4 D29 S4 D29 S4 R`: two ramp symbols and four different 4-tone sync
//! blocks around three data blocks of 29 symbols. Each data tone carries two codeword bits,
//! Gray-mapped. 87 × 2 = 174 bits.
//!
//! FT4 XORs the 77-bit payload with [`FT4_XOR_SEQUENCE`] *before* the CRC-14 and the LDPC(174, 91)
//! parity are computed, so a long run of zero payload bits does not turn into a long run of tone 0.
//! The receiver XORs once more after LDPC decoding. Those two steps are otherwise the FT8 code
//! ([`crate::crc`], [`crate::encode`]).

use crate::constants::LDPC_N;
use crate::encode::encode_payload_bits;

/// Channel symbols in one FT4 frame, ramp and sync included.
pub const FT4_NN: usize = 105;
/// Data symbols (three blocks of 29).
pub const FT4_ND: usize = 87;
/// Ramp symbols: one at each end of the frame.
pub const FT4_NR: usize = 2;
/// Tones in one sync block.
pub const FT4_LENGTH_SYNC: usize = 4;
/// Number of sync blocks.
pub const FT4_NUM_SYNC: usize = 4;
/// Distance from one sync block to the next.
pub const FT4_SYNC_OFFSET: usize = 33;

/// The four sync blocks, sent in order at symbols 1, 34, 67 and 100.
pub static FT4_COSTAS: [[u8; FT4_LENGTH_SYNC]; FT4_NUM_SYNC] =
    [[0, 1, 3, 2], [1, 0, 2, 3], [2, 3, 1, 0], [3, 2, 0, 1]];

/// Gray map: a 2-bit value (0..3) to the tone that is sent (0..3).
pub static FT4_GRAY: [u8; 4] = FT4_GRAY_TONES;
/// Inverse of [`FT4_GRAY`]: a received tone (0..3) back to the 2-bit value.
pub static FT4_UNGRAY: [u8; 4] = FT4_UNGRAY_TONES;

/// The same bytes as [`FT4_GRAY`].
const FT4_GRAY_TONES: [u8; 4] = [0, 1, 3, 2];
/// The same bytes as [`FT4_UNGRAY`].
const FT4_UNGRAY_TONES: [u8; 4] = [0, 1, 3, 2];

/// Payload mask applied before the CRC. The low three bits of the last byte are zero, so they
/// stay outside the 77-bit message.
pub static FT4_XOR_SEQUENCE: [u8; 10] =
    [0x4a, 0x5e, 0x89, 0xb4, 0xb0, 0x8a, 0x79, 0x55, 0xbe, 0x28];

const fn gray_round_trips() -> bool {
    let mut value = 0;
    while value < 4 {
        if FT4_UNGRAY_TONES[FT4_GRAY_TONES[value] as usize] != value as u8 {
            return false;
        }
        if FT4_GRAY_TONES[FT4_UNGRAY_TONES[value] as usize] != value as u8 {
            return false;
        }
        value += 1;
    }
    true
}

const _: () = assert!(gray_round_trips());
const _: () = assert!(FT4_NN == FT4_NR + FT4_NUM_SYNC * FT4_LENGTH_SYNC + FT4_ND);
const _: () = assert!(FT4_ND * 2 == LDPC_N);
const _: () = assert!(FT4_COSTAS.len() == FT4_NUM_SYNC);
const _: () = assert!(1 + (FT4_NUM_SYNC - 1) * FT4_SYNC_OFFSET + FT4_LENGTH_SYNC == FT4_NN - 1);

/// Ramp tone (0) at either end, a sync tone inside one of the four blocks, else `None`.
fn sync_at(symbol: usize) -> Option<u8> {
    if symbol == 0 || symbol + 1 == FT4_NN {
        return Some(0);
    }
    for group in 0..FT4_NUM_SYNC {
        let start = 1 + group * FT4_SYNC_OFFSET;
        if (start..start + FT4_LENGTH_SYNC).contains(&symbol) {
            return Some(FT4_COSTAS[group][symbol - start]);
        }
    }
    None
}

/// XOR a 77-bit payload with [`FT4_XOR_SEQUENCE`], byte by byte, MSB first.
///
/// This is what FT4 assembles before [`crate::crc::add_crc`]; the receiver applies it again to the
/// decoded payload.
pub fn xor_payload(payload: &[u8; 10]) -> [u8; 10] {
    let mut scrambled = [0u8; 10];
    for (out, (byte, mask)) in
        scrambled.iter_mut().zip(payload.iter().zip(FT4_XOR_SEQUENCE.iter()))
    {
        *out = byte ^ mask;
    }
    scrambled
}

/// 105 channel tones (0..3) for `payload`: `R S4 D29 S4 D29 S4 D29 S4 R`.
///
/// The payload is XORed before the CRC and LDPC steps. The ramp symbols are tone 0.
pub fn encode_tones(payload: &[u8; 10], tones: &mut [u8; FT4_NN]) {
    let mut bits = [0u8; LDPC_N];
    encode_payload_bits(&xor_payload(payload), &mut bits);

    let mut data_bits = 0usize;
    for (symbol, tone) in tones.iter_mut().enumerate() {
        if let Some(sync) = sync_at(symbol) {
            *tone = sync;
        } else {
            let value = (bits[data_bits] << 1) | bits[data_bits + 1];
            *tone = FT4_GRAY[usize::from(value)];
            data_bits += 2;
        }
    }
    debug_assert_eq!(data_bits, LDPC_N);
}

/// Max-log soft bits for one 4-FSK symbol.
///
/// `tone_levels[tone]` is the tone's level (larger means more likely), already in tone order 0..3,
/// not Gray order. For each of the two Gray bits, MSB first,
/// `LLR = max{level of tones with that bit 0} − max{level of tones with that bit 1}`,
/// clamped to −127..=127. Positive favours bit 0.
pub fn demap_log_tones(tone_levels: &[i16; 4], out_llr: &mut [i8; 2]) {
    for bit in 0..2 {
        let mut max_zero = i16::MIN;
        let mut max_one = i16::MIN;
        for value in 0..4 {
            let level = tone_levels[usize::from(FT4_GRAY[value])];
            if (value >> (1 - bit)) & 1 == 0 {
                max_zero = max_zero.max(level);
            } else {
                max_one = max_one.max(level);
            }
        }
        let llr = i32::from(max_zero) - i32::from(max_one);
        out_llr[bit] = llr.clamp(-127, 127) as i8;
    }
}

/// [`demap_log_tones`] for unsigned tone levels (a spectrum row, a waterfall bin group).
pub fn demap_u8_tones(tone_levels: &[u8; 4], out_llr: &mut [i8; 2]) {
    let levels = core::array::from_fn(|tone| i16::from(tone_levels[tone]));
    demap_log_tones(&levels, out_llr);
}
