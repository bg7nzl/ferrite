//! CRC-14, the generator against the parity checks, the published 174-bit vector, tone framing,
//! soft demap, and the min-sum decoder (hard flips, noisy LLRs, and the cases it must refuse).

use uft8::{
    add_crc, crc14, crc14_payload, demap_log_tones, demap_u8_tones, encode174, encode_payload_bits,
    encode_tones, extract_crc, CHECKS, COSTAS, CRC_POLY, FT8_LENGTH_SYNC, FT8_ND, FT8_NN, FT8_SYNC_OFFSET,
    GRAY, LDPC_BYTES, LDPC_K, LDPC_M, LDPC_N, UNGRAY, Ldpc,
};

/// ft8-stream's published vector. The low 3 bits of the last byte are already clear.
const PAYLOAD: [u8; 10] = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0xa8];

/// Codeword bits `encode_payload_bits` must reproduce, MSB of the codeword first.
const BITS: [u8; 174] = [
    0, 0, 0, 1, 0, 0, 1, 0, 0, 0, 1, 1, 0, 1, 0, 0, 0, 1, 0, 1, 0, 1, 1, 0, 0, 1, 1, 1, 1, 0, 0, 0, 1, 0, 0, 1,
    1, 0, 1, 0, 1, 0, 1, 1, 1, 1, 0, 0, 1, 1, 0, 1, 1, 1, 1, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0,
    1, 0, 1, 0, 1, 1, 1, 0, 1, 0, 0, 1, 1, 1, 1, 1, 0, 0, 1, 0, 1, 1, 0, 1, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
    1, 0, 0, 0, 0, 1, 0, 1, 1, 0, 1, 1, 0, 0, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 0, 1, 1, 1, 0, 0, 0, 0, 1, 1,
    1, 0, 0, 0, 1, 0, 1, 1, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 1, 0, 1, 1, 1, 0, 1, 0, 0, 1, 0,
];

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

fn checks_hold(bits: &[u8; 174]) -> bool {
    CHECKS.iter().all(|row| {
        let mut parity = 0u8;
        for &index in row {
            if index == 0 {
                break;
            }
            parity ^= bits[usize::from(index) - 1];
        }
        parity == 0
    })
}

fn hard_llr(bits: &[u8; 174], magnitude: i8, flips: &[usize]) -> [i8; 174] {
    let mut llr = [0i8; 174];
    for (index, &bit) in bits.iter().enumerate() {
        let mut value = if bit == 0 { magnitude } else { -magnitude };
        if flips.contains(&index) {
            value = -value;
        }
        llr[index] = value;
    }
    llr
}

fn xorshift(state: &mut u32) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state
}

#[test]
fn frame_and_code_sizes() {
    assert_eq!(FT8_NN, 79);
    assert_eq!(FT8_ND, 58);
    assert_eq!(FT8_LENGTH_SYNC, 7);
    assert_eq!(FT8_SYNC_OFFSET, 36);
    assert_eq!(LDPC_N, 174);
    assert_eq!(LDPC_K, 91);
    assert_eq!(LDPC_M, 83);
    assert_eq!(CRC_POLY, 0x2757);
    assert_eq!(LDPC_BYTES, 930);
    assert_eq!(COSTAS, [3, 1, 4, 0, 6, 5, 2]);
    assert_eq!(GRAY, [0, 1, 3, 2, 5, 6, 4, 7]);
    for value in 0..8 {
        assert_eq!(UNGRAY[usize::from(GRAY[value])], value as u8);
        assert_eq!(GRAY[usize::from(UNGRAY[value])], value as u8);
    }
}

#[test]
fn every_check_has_column_weight_three() {
    let mut weight = [0u8; 174];
    for row in &CHECKS {
        let mut ended = false;
        let mut degree = 0u8;
        for &index in row {
            if index == 0 {
                ended = true;
                continue;
            }
            assert!(!ended, "a 0 must be trailing padding");
            assert!((1..=174).contains(&index));
            weight[usize::from(index) - 1] += 1;
            degree += 1;
        }
        assert!((6..=7).contains(&degree));
    }
    assert!(weight.iter().all(|&column| column == 3));
}

#[test]
fn crc14_matches_the_byte_wise_reference() {
    assert_eq!(crc14(&[0x80], 1), 10_071);
    assert_eq!(crc14(&[0x80], 8), 12_158);
    assert_eq!(crc14(&[0x12, 0x34], 16), 3355);
    assert_eq!(crc14(&[0xff], 3), 1035);
    // 18 bits: the third byte is mixed in whole, then only its top two bits are shifted.
    assert_eq!(crc14(&[0x00, 0x00, 0x1f], 18), 7936);
    assert_eq!(crc14_payload(&PAYLOAD), 13_561);

    let mut dirty = PAYLOAD;
    dirty[9] |= 0x07;
    assert_eq!(crc14_payload(&dirty), 13_561);
    let mut raw = [0u8; 11];
    raw[..10].copy_from_slice(&dirty);
    assert_eq!(crc14(&raw, 82), 4731);
}

#[test]
fn add_crc_packs_the_known_checksum() {
    let mut a91 = [0u8; 12];
    add_crc(&PAYLOAD, &mut a91);
    assert_eq!(
        a91,
        [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0xae, 0x9f, 0x20]
    );
    assert_eq!(extract_crc(&a91), 13_561);

    let mut dirty = PAYLOAD;
    dirty[9] |= 0x07;
    let mut again = [0xff; 12];
    add_crc(&dirty, &mut again);
    assert_eq!(again, a91);
}

#[test]
fn generator_is_orthogonal_to_every_check() {
    for bit in 0..91 {
        let mut a91 = [0u8; 12];
        a91[bit / 8] = 0x80 >> (bit % 8);
        let mut codeword = [0u8; 22];
        encode174(&a91, &mut codeword);
        let bits = unpack(&codeword);
        assert_eq!(bits[bit], 1, "systematic bit {bit}");
        assert!(checks_hold(&bits), "basis bit {bit} failed a parity check");
    }

    let mut state = 0x6d2b_79f5u32;
    for n in 0..48 {
        let mut a91 = [0u8; 12];
        for byte in &mut a91 {
            *byte = (xorshift(&mut state) >> 24) as u8;
        }
        a91[11] &= 0xe0;
        let mut codeword = [0u8; 22];
        encode174(&a91, &mut codeword);
        let mut bits = unpack(&codeword);
        assert!(checks_hold(&bits), "random message {n}");
        bits[n % 174] ^= 1;
        assert!(!checks_hold(&bits), "a single flipped bit must fail a check");
    }

    let mut zero = [0u8; 22];
    encode174(&[0; 12], &mut zero);
    assert_eq!(zero, [0; 22]);
    assert!(checks_hold(&unpack(&zero)));
}

#[test]
fn known_payload_matches_the_published_codeword() {
    let mut bits = [0u8; 174];
    encode_payload_bits(&PAYLOAD, &mut bits);
    assert_eq!(bits, BITS);

    let mut a91 = [0u8; 12];
    add_crc(&PAYLOAD, &mut a91);
    let mut codeword = [0u8; 22];
    encode174(&a91, &mut codeword);
    assert_eq!(unpack(&codeword), BITS);
    assert!(checks_hold(&BITS));
}

#[test]
fn tones_are_sync_data_sync_data_sync() {
    let mut tones = [0u8; 79];
    encode_tones(&PAYLOAD, &mut tones);

    let mut bit = 0usize;
    for symbol in 0..79 {
        let sync = symbol < 7 || (36..43).contains(&symbol) || (72..79).contains(&symbol);
        if sync {
            assert_eq!(tones[symbol], COSTAS[symbol % 36]);
        } else {
            let value = (BITS[bit] << 2) | (BITS[bit + 1] << 1) | BITS[bit + 2];
            assert_eq!(tones[symbol], GRAY[usize::from(value)]);
            bit += 3;
        }
    }
    assert_eq!(bit, 174);

    let mut dirty = PAYLOAD;
    dirty[9] |= 0x05;
    let mut again = [0u8; 79];
    encode_tones(&dirty, &mut again);
    assert_eq!(again, tones);
}

#[test]
fn demap_follows_the_gray_bit() {
    let mut levels = [5i16; 8];
    levels[0] = 40;
    let mut llr = [0i8; 3];
    demap_log_tones(&levels, &mut llr);
    assert_eq!(llr, [35, 35, 35]);

    levels = [5i16; 8];
    levels[7] = 40;
    demap_log_tones(&levels, &mut llr);
    assert_eq!(llr, [-35, -35, -35]);

    // Tone 4 is Gray value 6 (0b110): MSB and middle bit are 1, LSB is 0.
    levels = [5i16; 8];
    levels[4] = 40;
    demap_log_tones(&levels, &mut llr);
    assert_eq!(llr, [-35, -35, 35]);
    assert_eq!(UNGRAY[4], 6);

    let mut flat = [20u8; 8];
    demap_u8_tones(&flat, &mut llr);
    assert_eq!(llr, [0, 0, 0]);
    flat[0] = 200;
    demap_u8_tones(&flat, &mut llr);
    assert_eq!(llr, [127, 127, 127]);
}

#[test]
fn tones_demap_and_decode_round_trip() {
    let mut tones = [0u8; 79];
    encode_tones(&PAYLOAD, &mut tones);
    let mut llr = [0i8; 174];
    let mut bit = 0usize;
    for (symbol, &tone) in tones.iter().enumerate() {
        if symbol < 7 || (36..43).contains(&symbol) || (72..79).contains(&symbol) {
            continue;
        }
        let mut spectrum = [12u8; 8];
        spectrum[usize::from(tone)] = 200;
        let mut soft = [0i8; 3];
        demap_u8_tones(&spectrum, &mut soft);
        llr[bit..bit + 3].copy_from_slice(&soft);
        bit += 3;
    }
    assert_eq!(bit, 174);
    let mut ldpc = Ldpc::new();
    assert_eq!(ldpc.decode_counted(&llr, 10), Some((PAYLOAD, 0)));
}

#[test]
fn corrects_four_eight_and_twelve_hard_flips() {
    let mut bits = [0u8; 174];
    encode_payload_bits(&PAYLOAD, &mut bits);
    // Positions checked against the same scaled min-sum: iteration counts are part of the lock.
    let cases: &[(&[usize], u8)] = &[
        (&[3, 57, 112, 150], 1),
        (&[16, 30, 34, 65, 115, 120, 126, 145], 1),
        (&[0, 7, 24, 53, 68, 97, 99, 110, 114, 124, 155, 166], 3),
    ];
    let mut ldpc = Ldpc::new();
    for (flips, iterations) in cases {
        let llr = hard_llr(&bits, 50, flips);
        assert_eq!(ldpc.decode_counted(&llr, 20), Some((PAYLOAD, *iterations)));
        ldpc.reset_in_place();
    }
    // A clean codeword is accepted before any check-node update; four flips are not.
    let clean = hard_llr(&bits, 50, &[]);
    assert_eq!(ldpc.decode_counted(&clean, 0), Some((PAYLOAD, 0)));
    let flipped = hard_llr(&bits, 50, &[3, 57, 112, 150]);
    assert_eq!(ldpc.decode(&flipped, 0), None);
}

#[test]
fn corrects_soft_llrs_with_a_few_weak_sign_errors() {
    let mut bits = [0u8; 174];
    encode_payload_bits(&PAYLOAD, &mut bits);
    let mut llr = [0i8; 174];
    for (index, &bit) in bits.iter().enumerate() {
        let magnitude = 12 + (index * 5) % 20;
        let wobble = (index * 3) % 5;
        let mut strength = (magnitude - wobble) as i16;
        let mut favours_one = bit == 1;
        if matches!(index, 4 | 40 | 90 | 130) {
            favours_one = !favours_one;
            strength = (strength / 3).max(1);
        }
        llr[index] = i8::try_from(if favours_one { -strength } else { strength }).expect("soft bit fits");
    }
    assert_eq!(Ldpc::new().decode(&llr, 20), Some(PAYLOAD));
}

#[test]
fn refuses_zeros_a_bad_crc_and_garbage() {
    assert_eq!(Ldpc::new().decode(&[0; 174], 8), None);

    let mut a91 = [0u8; 12];
    add_crc(&PAYLOAD, &mut a91);
    a91[10] ^= 0x5a;
    let mut codeword = [0u8; 22];
    encode174(&a91, &mut codeword);
    let bits = unpack(&codeword);
    assert!(checks_hold(&bits), "a wrong CRC is still an LDPC codeword");
    assert_eq!(Ldpc::new().decode(&hard_llr(&bits, 80, &[]), 8), None);

    let mut garbage = [0i8; 174];
    for (index, slot) in garbage.iter_mut().enumerate() {
        *slot = i8::try_from(((index * 53) % 161) as i16 - 80).expect("garbage llr fits");
    }
    assert_eq!(Ldpc::new().decode(&garbage, 20), None);
}

#[test]
fn random_payloads_survive_the_tone_round_trip() {
    let mut state = 0x00d1_5ea5u32;
    for _ in 0..24 {
        let mut payload = [0u8; 10];
        for byte in &mut payload {
            *byte = (xorshift(&mut state) >> 24) as u8;
        }
        payload[9] &= 0xf8;
        if payload.iter().all(|&byte| byte == 0) {
            payload[0] = 0x01;
        }

        let mut tones = [0u8; 79];
        encode_tones(&payload, &mut tones);
        let mut llr = [0i8; 174];
        let mut bit = 0usize;
        for (symbol, &tone) in tones.iter().enumerate() {
            if symbol < 7 || (36..43).contains(&symbol) || (72..79).contains(&symbol) {
                continue;
            }
            let mut spectrum = [4u8; 8];
            spectrum[usize::from(tone)] = 180;
            let mut soft = [0i8; 3];
            demap_u8_tones(&spectrum, &mut soft);
            llr[bit..bit + 3].copy_from_slice(&soft);
            bit += 3;
        }
        assert_eq!(Ldpc::new().decode(&llr, 5), Some(payload));
    }
}
