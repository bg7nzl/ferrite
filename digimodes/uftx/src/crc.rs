//! CRC-14 as FT8 and FT4 use it.
//!
//! Polynomial [`CRC_POLY`] (`0x2757`) without the leading 1, width 14, initial value 0, no final XOR.
//! Bits are taken MSB first. [`crc14`] is the bit-at-a-time remainder of `ftx_compute_crc`: at each byte
//! boundary the whole next byte is mixed in, then only `num_bits` bits of that stream are shifted, so a
//! partial last byte's unused low bits still affect the remainder unless they are zero.

use crate::constants::{CRC_POLY, CRC_WIDTH, PAYLOAD_BITS};

/// 14-bit CRC of `num_bits` bits in `bits_msb` (MSB of `bits_msb[0]` first).
///
/// `bits_msb` must hold at least `num_bits.div_ceil(8)` bytes. Matches `ftx_compute_crc`.
pub fn crc14(bits_msb: &[u8], num_bits: usize) -> u16 {
    debug_assert!(bits_msb.len() >= num_bits.div_ceil(8));
    let top = 1u16 << (CRC_WIDTH - 1);
    let mut remainder = 0u16;
    let mut idx_byte = 0;
    for idx_bit in 0..num_bits {
        if idx_bit % 8 == 0 {
            remainder ^= u16::from(bits_msb[idx_byte]) << (CRC_WIDTH - 8);
            idx_byte += 1;
        }
        let mixed = if (remainder & top) != 0 { CRC_POLY } else { 0 };
        remainder = (remainder << 1) ^ mixed;
    }
    remainder & ((top << 1) - 1)
}

/// CRC-14 of a 77-bit payload, zero-extended to 82 bits.
///
/// The low 3 bits of `payload[9]` are not part of the 77-bit message; they are cleared here, so the
/// caller does not have to. The five extension bits are zeros.
pub fn crc14_payload(payload: &[u8; 10]) -> u16 {
    let mut extended = [0u8; 11];
    extended[..10].copy_from_slice(payload);
    extended[9] &= 0xF8;
    crc14(&extended, PAYLOAD_BITS + 5)
}

/// Write `payload` and its CRC-14 into `a91` (77 payload bits + 14 CRC bits, MSB first).
pub fn add_crc(payload: &[u8; 10], a91: &mut [u8; 12]) {
    a91[..10].copy_from_slice(payload);
    // 77 bits, then five zeros, so the CRC sees an 82-bit message.
    a91[9] &= 0xF8;
    a91[10] = 0;
    let checksum = crc14(a91, PAYLOAD_BITS + 5);
    a91[9] |= (checksum >> 11) as u8;
    a91[10] = (checksum >> 3) as u8;
    a91[11] = (checksum << 5) as u8;
}

/// CRC-14 stored in the last 14 bits of a 91-bit message.
pub fn extract_crc(a91: &[u8; 12]) -> u16 {
    (u16::from(a91[9] & 0x07) << 11) | (u16::from(a91[10]) << 3) | u16::from(a91[11] >> 5)
}
