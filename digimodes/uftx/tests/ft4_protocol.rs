//! FT4 protocol: frame sizes, the four sync blocks, ramp symbols, the pre-CRC payload XOR, the
//! Gray map, the 4-tone soft demapper, and the encoder.
//!
//! Golden tone vectors are from `ft8_lib` (MIT), `ft8/encode.c:127` (`ft4_encode`), built against
//! `ft8/constants.c` and `ft8/crc.c` at commit of this workspace's reference tree.

use uftx::ft4::{
    demap_log_tones, demap_u8_tones, encode_tones, xor_payload, FT4_COSTAS, FT4_GRAY, FT4_LENGTH_SYNC,
    FT4_ND, FT4_NN, FT4_NR, FT4_NUM_SYNC, FT4_SYNC_OFFSET, FT4_UNGRAY, FT4_XOR_SEQUENCE,
};
use uftx::{
    add_crc, crc14_payload, encode174, encode_payload_bits, extract_crc, LDPC_N,
};

/// The published 10-byte vector from `tests/protocol.rs`.
const PAYLOAD_A: [u8; 10] = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0xa8];
/// All-zero payload: the XOR must still produce a non-trivial frame.
const PAYLOAD_ZERO: [u8; 10] = [0; 10];
/// Payload with `0xFF` bytes.
const PAYLOAD_FF: [u8; 10] = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xf8];
/// An arbitrary fourth payload.
const PAYLOAD_B: [u8; 10] = [0xde, 0xad, 0xbe, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xa0];

/// `ft4_encode(PAYLOAD_A)`, 105 symbols.
const TONES_A: [u8; 105] = [
    0, 0, 1, 3, 2, 1, 1, 3, 0, 1, 3, 3, 3, 2, 1, 2, 2, 2, 0, 2, 0, 0, 3, 3, 3, 0, 2, 1, 3, 3, 3, 1,
    2, 3, 1, 0, 2, 3, 3, 1, 1, 3, 3, 2, 0, 3, 0, 0, 0, 3, 2, 1, 3, 1, 3, 1, 1, 3, 0, 2, 2, 0, 3, 1,
    2, 1, 3, 2, 3, 1, 0, 2, 1, 3, 2, 2, 1, 3, 1, 2, 2, 1, 2, 1, 1, 3, 1, 2, 0, 1, 3, 3, 3, 2, 2, 0,
    0, 1, 2, 0, 3, 2, 0, 1, 0,
];

/// `ft4_encode(PAYLOAD_ZERO)`.
const TONES_ZERO: [u8; 105] = [
    0, 0, 1, 3, 2, 1, 0, 3, 3, 1, 1, 2, 3, 3, 0, 3, 1, 3, 2, 1, 0, 3, 2, 0, 0, 3, 0, 3, 3, 1, 2, 3,
    1, 1, 1, 0, 2, 3, 1, 1, 1, 3, 2, 2, 3, 0, 3, 2, 3, 0, 3, 3, 1, 1, 0, 3, 0, 2, 0, 1, 2, 0, 3, 2,
    2, 0, 2, 2, 3, 1, 0, 1, 3, 3, 1, 3, 2, 2, 2, 3, 3, 3, 2, 1, 3, 0, 1, 1, 2, 1, 2, 0, 3, 2, 3, 1,
    2, 0, 2, 3, 3, 2, 0, 1, 0,
];

/// `ft4_encode(PAYLOAD_FF)`.
const TONES_FF: [u8; 105] = [
    0, 0, 1, 3, 2, 3, 2, 1, 1, 3, 3, 0, 1, 1, 2, 1, 3, 1, 0, 3, 2, 1, 0, 2, 2, 1, 2, 1, 1, 3, 0, 1,
    3, 3, 1, 0, 2, 3, 3, 3, 3, 1, 0, 0, 1, 2, 1, 1, 3, 2, 1, 2, 2, 1, 2, 1, 2, 1, 2, 0, 3, 3, 0, 0,
    0, 0, 1, 2, 3, 1, 0, 3, 0, 1, 1, 2, 2, 0, 1, 2, 1, 2, 1, 0, 1, 2, 2, 0, 1, 1, 1, 1, 1, 0, 3, 3,
    0, 1, 3, 2, 3, 2, 0, 1, 0,
];

/// `ft4_encode(PAYLOAD_B)`.
const TONES_B: [u8; 105] = [
    0, 0, 1, 3, 2, 3, 1, 1, 0, 2, 2, 0, 2, 0, 2, 1, 2, 1, 1, 3, 2, 3, 2, 0, 1, 3, 3, 3, 1, 0, 2, 2,
    0, 0, 1, 0, 2, 3, 2, 0, 3, 0, 2, 1, 2, 3, 0, 2, 0, 3, 2, 3, 3, 2, 2, 2, 2, 2, 3, 0, 0, 1, 1, 1,
    2, 3, 1, 2, 3, 1, 0, 1, 1, 0, 2, 2, 2, 2, 2, 2, 0, 0, 1, 3, 3, 1, 0, 3, 2, 0, 1, 1, 1, 1, 2, 3,
    1, 1, 3, 2, 3, 2, 0, 1, 0,
];

/// Ramp symbol at either end, or inside one of the four sync blocks.
fn is_sync(symbol: usize) -> bool {
    if symbol == 0 || symbol == FT4_NN - 1 {
        return true;
    }
    (0..FT4_NUM_SYNC).any(|group| {
        let start = 1 + group * FT4_SYNC_OFFSET;
        (start..start + FT4_LENGTH_SYNC).contains(&symbol)
    })
}

fn unpack(codeword: &[u8; 22]) -> [u8; 174] {
    let mut bits = [0u8; 174];
    let mut mask = 0x80u8;
    let mut byte = 0usize;
    for bit in &mut bits {
        *bit = u8::from(codeword[byte] & mask != 0);
        mask >>= 1;
        if mask == 0 {
            mask = 0x80;
            byte += 1;
        }
    }
    bits
}

#[test]
fn frame_and_code_sizes() {
    assert_eq!(FT4_NN, 105);
    assert_eq!(FT4_ND, 87);
    assert_eq!(FT4_NR, 2);
    assert_eq!(FT4_LENGTH_SYNC, 4);
    assert_eq!(FT4_NUM_SYNC, 4);
    assert_eq!(FT4_SYNC_OFFSET, 33);
    assert_eq!(FT4_ND * 2, LDPC_N);
    assert_eq!(FT4_COSTAS, [[0, 1, 3, 2], [1, 0, 2, 3], [2, 3, 1, 0], [3, 2, 0, 1]]);
    assert_eq!(FT4_GRAY, [0, 1, 3, 2]);
    assert_eq!(
        FT4_XOR_SEQUENCE,
        [0x4a, 0x5e, 0x89, 0xb4, 0xb0, 0x8a, 0x79, 0x55, 0xbe, 0x28]
    );
    for value in 0..4 {
        assert_eq!(FT4_UNGRAY[usize::from(FT4_GRAY[value])], value as u8);
        assert_eq!(FT4_GRAY[usize::from(FT4_UNGRAY[value])], value as u8);
    }
}

#[test]
fn golden_vectors_match_ft8_lib() {
    let vectors: [(&[u8; 10], &[u8; 105]); 4] =
        [(&PAYLOAD_A, &TONES_A), (&PAYLOAD_ZERO, &TONES_ZERO), (&PAYLOAD_FF, &TONES_FF), (&PAYLOAD_B, &TONES_B)];
    for (payload, expected) in vectors {
        let mut tones = [0u8; FT4_NN];
        encode_tones(payload, &mut tones);
        for symbol in 0..FT4_NN {
            assert_eq!(tones[symbol], expected[symbol], "payload {payload:02x?}, symbol {symbol}");
        }
    }
}

#[test]
fn frame_has_ramps_sync_blocks_and_gray_data() {
    let mut tones = [0u8; FT4_NN];
    encode_tones(&PAYLOAD_A, &mut tones);

    assert_eq!(tones[0], 0, "leading ramp");
    assert_eq!(tones[FT4_NN - 1], 0, "trailing ramp");
    for (group, costas) in FT4_COSTAS.iter().enumerate() {
        let start = 1 + group * FT4_SYNC_OFFSET;
        for offset in 0..FT4_LENGTH_SYNC {
            assert_eq!(
                tones[start + offset], costas[offset],
                "sync block {group}, symbol {}",
                start + offset
            );
        }
    }

    let mut bits = [0u8; LDPC_N];
    encode_payload_bits(&xor_payload(&PAYLOAD_A), &mut bits);
    let mut data_bits = 0usize;
    let mut data_symbols = 0usize;
    for (symbol, &tone) in tones.iter().enumerate() {
        if is_sync(symbol) {
            continue;
        }
        data_symbols += 1;
        let value = (bits[data_bits] << 1) | bits[data_bits + 1];
        assert_eq!(tone, FT4_GRAY[usize::from(value)], "data symbol {symbol}");
        data_bits += 2;
    }
    assert_eq!(data_symbols, FT4_ND);
    assert_eq!(data_bits, LDPC_N);
}

#[test]
fn payload_xor_precedes_the_crc() {
    let xored = xor_payload(&PAYLOAD_A);
    assert_eq!(xored, [0x58, 0x6a, 0xdf, 0xcc, 0x2a, 0x36, 0xa7, 0xa5, 0xac, 0x80]);

    let mut a91 = [0u8; 12];
    add_crc(&xored, &mut a91);
    assert_eq!(extract_crc(&a91), crc14_payload(&xored));
    assert_ne!(crc14_payload(&xored), crc14_payload(&PAYLOAD_A));

    // A CRC taken on the un-XORed payload would produce a different codeword.
    let mut plain_a91 = [0u8; 12];
    add_crc(&PAYLOAD_A, &mut plain_a91);
    assert_ne!(extract_crc(&plain_a91), extract_crc(&a91));

    let mut codeword = [0u8; 22];
    encode174(&a91, &mut codeword);
    let mut expected = [0u8; LDPC_N];
    encode_payload_bits(&xored, &mut expected);
    assert_eq!(unpack(&codeword), expected);
}

#[test]
fn demap_recovers_codeword_bits() {
    let mut tones = [0u8; FT4_NN];
    encode_tones(&PAYLOAD_A, &mut tones);
    let mut bits = [0u8; LDPC_N];
    encode_payload_bits(&xor_payload(&PAYLOAD_A), &mut bits);

    let mut llr = [0i8; LDPC_N];
    let mut bit = 0usize;
    for (symbol, &tone) in tones.iter().enumerate() {
        if is_sync(symbol) {
            continue;
        }
        let mut spectrum = [10u8; 4];
        spectrum[usize::from(tone)] = 200;
        let mut soft = [0i8; 2];
        demap_u8_tones(&spectrum, &mut soft);
        llr[bit..bit + 2].copy_from_slice(&soft);
        bit += 2;
    }
    assert_eq!(bit, LDPC_N);
    for index in 0..LDPC_N {
        let hard = u8::from(llr[index] < 0);
        assert_eq!(hard, bits[index], "codeword bit {index}");
    }
}

#[test]
fn demap_positive_llr_favours_bit_zero() {
    // Tone order is physical; each tone maps through FT4_GRAY to a 2-bit value, MSB first.
    let cases: [(usize, [i8; 2]); 4] =
        [(0, [127, 127]), (1, [127, -127]), (2, [-127, -127]), (3, [-127, 127])];
    let mut llr = [0i8; 2];
    for (tone, expected) in cases {
        let mut levels = [0i16; 4];
        levels[tone] = 200;
        demap_log_tones(&levels, &mut llr);
        assert_eq!(llr, expected, "tone {tone}");
    }

    let flat = [20u8; 4];
    demap_u8_tones(&flat, &mut llr);
    assert_eq!(llr, [0, 0]);
}
