//! Scaled min-sum LDPC(174, 91) decoder and the Gray soft demapper.
//!
//! **LLR sign.** A positive log-likelihood favours bit 0. A negative log-likelihood favours bit 1.
//! Zero is decided as bit 0. This is the FT8 convention (`log P(bit = 0) / P(bit = 1)`).
//!
//! Check-node messages use the normalised min-sum rule with scale 3/4, rounded with the integer
//! form `((magnitude * 3 + 2) / 4)`, then saturated to 127. Beliefs are saturated to ±4095 so the
//! `i16` state cannot run away. A codeword is accepted only when every parity check holds, the 77-bit
//! payload is not all zeros, and its CRC-14 matches the 14 bits stored beside it.

use crate::constants::{CHECKS, GRAY, LDPC_K, LDPC_M, LDPC_N, PAYLOAD_BITS};
use crate::crc::crc14_payload;

/// Decoder working state: beliefs and the seven check-to-variable slots of each check.
///
/// `repr(C)` keeps the layout obvious (beliefs, then messages, then one tail byte of alignment).
/// Do not build a second value on a small stack: use [`Ldpc::new`] in a `static`, or
/// [`Ldpc::reset_in_place`] on memory you already own.
#[repr(C)]
pub struct Ldpc {
    posterior: [i16; LDPC_N],
    messages: [[i8; 7]; LDPC_M],
}

/// `size_of::<Ldpc>()`, including the tail alignment byte.
pub const LDPC_BYTES: usize = core::mem::size_of::<Ldpc>();
const _: () = assert!(LDPC_BYTES <= 936);

impl Ldpc {
    /// Zero beliefs and messages. Suitable for a `static` initialiser.
    pub const fn new() -> Self {
        Self { posterior: [0; LDPC_N], messages: [[0; 7]; LDPC_M] }
    }

    /// Zero the state through the reference, with no second 930-byte temporary.
    pub fn reset_in_place(&mut self) {
        self.posterior.fill(0);
        for row in &mut self.messages {
            row.fill(0);
        }
    }

    /// Decode `llr` in at most `max_iters` check-node updates.
    ///
    /// Returns the 77-bit payload packed MSB first into 10 bytes (the low 3 bits of the last byte
    /// are 0). `None` if no iteration produces a codeword whose CRC matches, or the payload is all
    /// zeros (a codeword the CRC does not reject on its own, since the CRC of zeros is zero).
    #[must_use]
    pub fn decode(&mut self, llr: &[i8; LDPC_N], max_iters: u8) -> Option<[u8; 10]> {
        self.decode_counted(llr, max_iters).map(|(payload, _)| payload)
    }

    /// [`Ldpc::decode`], plus how many check-node updates ran before the accepted codeword.
    ///
    /// Zero means the channel LLRs already formed a valid codeword.
    #[must_use]
    pub fn decode_counted(&mut self, llr: &[i8; LDPC_N], max_iters: u8) -> Option<([u8; 10], u8)> {
        for row in &mut self.messages {
            row.fill(0);
        }
        for (belief, &value) in self.posterior.iter_mut().zip(llr.iter()) {
            *belief = i16::from(value);
        }
        for iteration in 0..=max_iters {
            if self.parity_ok() {
                if let Some(payload) = self.accepted_payload() {
                    return Some((payload, iteration));
                }
            }
            if iteration == max_iters {
                break;
            }
            self.min_sum_round();
        }
        None
    }

    /// Every check row XORs to 0 under the hard decision (negative belief = bit 1).
    fn parity_ok(&self) -> bool {
        CHECKS.iter().all(|row| {
            let mut parity = false;
            for &index in row {
                if index == 0 {
                    break;
                }
                parity ^= self.posterior[usize::from(index) - 1] < 0;
            }
            !parity
        })
    }

    fn accepted_payload(&self) -> Option<[u8; 10]> {
        let mut packed = [0u8; 10];
        for bit in 0..PAYLOAD_BITS {
            if self.posterior[bit] < 0 {
                packed[bit / 8] |= 0x80 >> (bit % 8);
            }
        }
        let mut received = 0u16;
        for bit in PAYLOAD_BITS..LDPC_K {
            received = (received << 1) | u16::from(self.posterior[bit] < 0);
        }
        if packed.iter().all(|&byte| byte == 0) || crc14_payload(&packed) != received {
            None
        } else {
            Some(packed)
        }
    }

    /// One full sweep of check nodes. Later rows see beliefs this sweep has already updated.
    fn min_sum_round(&mut self) {
        for (row_index, row) in CHECKS.iter().enumerate() {
            let mut extrinsic = [0i32; 7];
            let mut sign = false;
            let mut min1: u32 = 32_767;
            let mut min2: u32 = 32_767;
            let mut min_at = 0usize;
            let mut degree = 0usize;
            for (edge, &index) in row.iter().enumerate() {
                if index == 0 {
                    break;
                }
                let belief = i32::from(self.posterior[usize::from(index) - 1])
                    - i32::from(self.messages[row_index][edge]);
                extrinsic[edge] = belief;
                sign ^= belief < 0;
                let magnitude = belief.unsigned_abs();
                if magnitude < min1 {
                    min2 = min1;
                    min1 = magnitude;
                    min_at = edge;
                } else if magnitude < min2 {
                    min2 = magnitude;
                }
                degree = edge + 1;
            }
            for edge in 0..degree {
                let magnitude = if edge == min_at { min2 } else { min1 };
                // 0.75, rounded, and a message has to fit in i8.
                let scaled = ((magnitude as i32 * 3 + 2) / 4).min(127);
                let message = if sign ^ (extrinsic[edge] < 0) { -scaled } else { scaled };
                self.messages[row_index][edge] = message as i8;
                let updated = (extrinsic[edge] + message).clamp(-4095, 4095);
                self.posterior[usize::from(row[edge]) - 1] = updated as i16;
            }
        }
    }
}

/// Max-log soft bits for one 8-FSK symbol.
///
/// `tone_levels[tone]` is the tone's level (larger means more likely), already in tone order 0..7,
/// not Gray order. For each of the three Gray bits, MSB first,
/// `LLR = max{level of tones with that bit 0} − max{level of tones with that bit 1}`,
/// clamped to −127..=127. Positive favours bit 0.
pub fn demap_log_tones(tone_levels: &[i16; 8], out_llr: &mut [i8; 3]) {
    for bit in 0..3 {
        let mut max_zero = i16::MIN;
        let mut max_one = i16::MIN;
        for value in 0..8 {
            let level = tone_levels[usize::from(GRAY[value])];
            if (value >> (2 - bit)) & 1 == 0 {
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
pub fn demap_u8_tones(tone_levels: &[u8; 8], out_llr: &mut [i8; 3]) {
    let levels = core::array::from_fn(|tone| i16::from(tone_levels[tone]));
    demap_log_tones(&levels, out_llr);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_state_is_930_bytes() {
        assert_eq!(LDPC_BYTES, 930);
        assert_eq!(core::mem::align_of::<Ldpc>(), 2);
    }

    #[test]
    fn reset_zeroes_both_arrays() {
        let mut ldpc = Ldpc::new();
        let mut llr = [0i8; LDPC_N];
        llr[0] = -30;
        llr[10] = 40;
        llr[80] = -15;
        let _ = ldpc.decode(&llr, 3);
        assert!(ldpc.posterior.iter().any(|&value| value != 0));
        ldpc.reset_in_place();
        assert!(ldpc.posterior.iter().all(|&value| value == 0));
        assert!(ldpc.messages.iter().all(|row| row.iter().all(|&message| message == 0)));
    }
}
