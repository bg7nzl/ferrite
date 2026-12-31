//! LDPC(174, 91) encoding and the FT8 tone frame.
//!
//! The frame is `S7 D29 S7 D29 S7`: three Costas blocks of 7 tones and two data blocks of 29 tones.
//! Each data tone carries three codeword bits, Gray-mapped. 58 × 3 = 174 bits.

use crate::constants::{COSTAS, FT8_LENGTH_SYNC, FT8_NN, FT8_SYNC_OFFSET, GENERATOR, GRAY, LDPC_K};
use crate::crc::add_crc;

/// MSB-first bit cursor over a packed buffer.
struct Bits<'a> {
    bytes: &'a [u8],
    index: usize,
    mask: u8,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, index: 0, mask: 0x80 }
    }

    fn next(&mut self) -> u8 {
        let bit = u8::from((self.bytes[self.index] & self.mask) != 0);
        self.mask >>= 1;
        if self.mask == 0 {
            self.mask = 0x80;
            self.index += 1;
        }
        bit
    }
}

/// Costas tone if `symbol` sits in one of the three sync blocks.
fn costas_at(symbol: usize) -> Option<u8> {
    let offset = FT8_SYNC_OFFSET;
    let group = if symbol < FT8_LENGTH_SYNC {
        symbol
    } else if (offset..offset + FT8_LENGTH_SYNC).contains(&symbol) {
        symbol - offset
    } else if (2 * offset..2 * offset + FT8_LENGTH_SYNC).contains(&symbol) {
        symbol - 2 * offset
    } else {
        return None;
    };
    Some(COSTAS[group])
}

/// Encode 91 systematic bits into a 174-bit codeword, both packed MSB first.
///
/// `a91` is 12 bytes (91 bits, the low 5 bits of the last byte unused and left zero by [`add_crc`]).
/// `codeword` is 22 bytes (174 bits, the low 2 bits of the last byte unused).
pub fn encode174(a91: &[u8; 12], codeword: &mut [u8; 22]) {
    codeword[..12].copy_from_slice(a91);
    codeword[12..].fill(0);

    // First parity bit sits just after the 91 message bits.
    let mut col_mask = 0x80u8 >> (LDPC_K % 8);
    let mut col_idx = LDPC_K.div_ceil(8) - 1;

    for row in &GENERATOR {
        let mut mixed = 0u8;
        for (message, &generator) in a91.iter().zip(row.iter()) {
            mixed ^= message & generator;
        }
        if mixed.count_ones() % 2 == 1 {
            codeword[col_idx] |= col_mask;
        }
        col_mask >>= 1;
        if col_mask == 0 {
            col_mask = 0x80;
            col_idx += 1;
        }
    }
    debug_assert!(col_idx < 22);
}

/// CRC-14 plus LDPC, unpacked to 174 bits (0 or 1), MSB of the codeword first.
pub fn encode_payload_bits(payload: &[u8; 10], bits: &mut [u8; 174]) {
    let mut a91 = [0u8; 12];
    add_crc(payload, &mut a91);
    let mut codeword = [0u8; 22];
    encode174(&a91, &mut codeword);
    let mut reader = Bits::new(&codeword);
    for bit in bits.iter_mut() {
        *bit = reader.next();
    }
}

const _: () = assert!(FT8_NN == 79);

/// 79 channel tones (0..7) for `payload`: `S7 D29 S7 D29 S7`.
pub fn encode_tones(payload: &[u8; 10], tones: &mut [u8; 79]) {
    let mut a91 = [0u8; 12];
    add_crc(payload, &mut a91);
    let mut codeword = [0u8; 22];
    encode174(&a91, &mut codeword);
    let mut reader = Bits::new(&codeword);
    let mut data_bits = 0usize;
    for symbol in 0..FT8_NN {
        if let Some(tone) = costas_at(symbol) {
            tones[symbol] = tone;
        } else {
            let value = (reader.next() << 2) | (reader.next() << 1) | reader.next();
            tones[symbol] = GRAY[usize::from(value)];
            data_bits += 3;
        }
    }
    debug_assert_eq!(data_bits, 174);
}
