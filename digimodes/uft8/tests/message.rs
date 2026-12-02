//! 77-bit message packing against the ft8_lib golden strings and the Cartesian call/grid sweep.

use uft8::{
    decode_fields, decode_message, demap_u8_tones, encode_free, encode_message, encode_nonstd, encode_std,
    encode_tones, hash22, i3, message_type, n3, CallHash, CallHashTable, HashBits, Ldpc, MessageType, NoHash,
};

const CQ_QRP: &str = "10100001101100000100010110110110001000111000100101000011101110101001100001100";
const CQ_EA8: &str = "00011100010000000000000011110001111100100001011000100100100001100110100001100";
const CQ_PD: &str = "01000100011100000000000000000000010010011111010101101001110101111011000001100";
const TNX_BOB: &str = "01100011111011011100111011100010101001001010111000000111111101010000000000000";

fn payload_bits(payload: &[u8; 10]) -> String {
    let mut out = String::with_capacity(77);
    for bit in 0..77 {
        let on = payload[bit / 8] & (0x80 >> (bit % 8)) != 0;
        out.push(if on { '1' } else { '0' });
    }
    out
}

fn payload_from_bits(bits: &str) -> [u8; 10] {
    assert_eq!(bits.len(), 77);
    let mut payload = [0u8; 10];
    for (bit, byte) in bits.bytes().enumerate() {
        if byte == b'1' {
            payload[bit / 8] |= 0x80 >> (bit % 8);
        }
    }
    payload
}

#[test]
fn golden_nonstandard_and_free_text_bits() {
    let mut hash = NoHash;
    let cases = [
        ("CQ SP9HGN/QRP", CQ_QRP, false),
        ("CQ EA8/DK5CR", CQ_EA8, false),
        ("CQ PD80LDN", CQ_PD, false),
    ];
    for (text, bits, _) in cases {
        let payload = encode_message(text, &mut hash).expect(text);
        assert_eq!(payload_bits(&payload), bits, "{text}");
        assert_eq!(i3(&payload), 4, "{text}");
        let decoded = decode_message(&payload_from_bits(bits), &mut hash).expect(text);
        assert_eq!(decoded.as_str(), text);
    }

    let free = encode_free("TNX BOB 73 GL").expect("free");
    assert_eq!(payload_bits(&free), TNX_BOB);
    assert_eq!(decode_message(&payload_from_bits(TNX_BOB), &mut hash).unwrap().as_str(), "TNX BOB 73 GL");
    // Four tokens are not a standard message, so the text entry point takes the same path.
    assert_eq!(encode_message("TNX BOB 73 GL", &mut hash).unwrap(), free);
    assert_eq!(encode_free("UFX KR0123").and_then(|p| decode_message(&p, &mut hash)).unwrap().as_str(), "UFX KR0123");
}

#[test]
fn hash22_matches_the_n12_embedded_in_the_golden_bits() {
    assert_eq!(hash22("SP9HGN/QRP").unwrap() >> 10, 0b1010_0001_1011);
    assert_eq!(hash22("EA8/DK5CR").unwrap() >> 10, 0b0001_1100_0100);
    assert_eq!(hash22("PD80LDN").unwrap() >> 10, 0b0100_0100_0111);
    assert_eq!(hash22("SP9HGN/QRP").unwrap() >> 10, 2587);
    assert_eq!(hash22("EA8/DK5CR").unwrap() >> 10, 452);
    assert_eq!(hash22("PD80LDN").unwrap() >> 10, 1095);
}

#[test]
fn cartesian_standard_roundtrip() {
    let callsigns = [
        "YL3JG", "W1A", "W1A/R", "W5AB", "W8ABC", "DE6ABC", "DE6ABC/R", "DE7AB", "DE9A", "3DA0X", "3DA0XYZ",
        "3DA0XYZ/R", "3XZ0AB", "3XZ0A",
    ];
    let tokens = ["CQ", "QRZ", "CQ_123", "CQ_000", "CQ_POTA", "CQ_SA", "CQ_O", "CQ_ASD"];
    let grids = [
        "KO26", "RR99", "AA00", "RR09", "AA01", "RRR", "RR73", "73", "R+10", "R+05", "R-12", "R-02", "+10", "+05", "-02",
        "-02", "",
    ];
    assert_eq!(callsigns.len(), 14);
    assert_eq!(tokens.len(), 8);
    assert_eq!(grids.len(), 17);

    for grid in grids {
        for to in callsigns {
            for de in callsigns {
                round_std(to, de, grid);
            }
        }
        for to in tokens {
            for de in callsigns {
                round_std(to, de, grid);
            }
        }
    }
}

fn round_std(to: &str, de: &str, extra: &str) {
    let mut hash = NoHash;
    let payload = encode_std(to, de, extra, &mut hash).unwrap_or_else(|err| panic!("encode {to} {de} {extra}: {err}"));
    assert_eq!(i3(&payload), 1, "{to} {de} {extra}");
    let fields = decode_fields(&payload, &mut hash).unwrap_or_else(|err| panic!("decode {to} {de} {extra}: {err}"));
    if let Some(rest) = to.strip_prefix("CQ_") {
        assert_eq!(fields.call_to.as_str(), format!("CQ {rest}"), "{to} {de} {extra}");
    } else {
        assert_eq!(fields.call_to.as_str(), to, "{to} {de} {extra}");
    }
    assert_eq!(fields.call_de.as_str(), de, "{to} {de} {extra}");
    assert_eq!(fields.extra.as_str(), extra, "{to} {de} {extra}");
    assert_eq!(fields.msg_type, MessageType::Standard);
}

#[test]
fn portable_suffix_is_type_2_and_mixed_suffix_is_rejected() {
    let mut hash = NoHash;
    for (to, de) in [("W1A/P", "DE6ABC"), ("YL3JG", "W8ABC/P"), ("W1A/P", "DE6ABC/P"), ("3DA0XYZ/P", "3XZ0AB")] {
        let payload = encode_std(to, de, "JO22", &mut hash).unwrap_or_else(|err| panic!("{to} {de}: {err}"));
        assert_eq!(i3(&payload), 2, "{to} {de}");
        let fields = decode_fields(&payload, &mut hash).unwrap();
        assert_eq!(fields.call_to.as_str(), to);
        assert_eq!(fields.call_de.as_str(), de);
        assert_eq!(fields.extra.as_str(), "JO22");
    }
    assert!(encode_std("W1A/R", "DE6ABC/P", "JO22", &mut hash).is_err());
    assert!(encode_std("W1A/P", "DE6ABC/R", "JO22", &mut hash).is_err());
}

#[test]
fn directional_cq_and_rogered_grid() {
    let mut hash = NoHash;
    let spaced = encode_message("CQ DX R6WA LN32", &mut hash).unwrap();
    let underscored = encode_message("CQ_DX R6WA LN32", &mut hash).unwrap();
    let fields = encode_std("CQ DX", "R6WA", "LN32", &mut hash).unwrap();
    assert_eq!(spaced, underscored);
    assert_eq!(spaced, fields);
    assert_eq!(decode_message(&spaced, &mut hash).unwrap().as_str(), "CQ DX R6WA LN32");

    let pota = encode_message("CQ POTA K1ABC FN42", &mut hash).unwrap();
    assert_eq!(pota, encode_std("CQ_POTA", "K1ABC", "FN42", &mut hash).unwrap());
    assert_eq!(decode_message(&pota, &mut hash).unwrap().as_str(), "CQ POTA K1ABC FN42");

    let digits = encode_message("CQ 123 K1ABC FN42", &mut hash).unwrap();
    assert_eq!(digits, encode_message("CQ_123 K1ABC FN42", &mut hash).unwrap());
    assert_eq!(decode_message(&digits, &mut hash).unwrap().as_str(), "CQ 123 K1ABC FN42");

    let roger = encode_message("K1ABC W2XYZ R FN42", &mut hash).unwrap();
    assert_eq!(roger, encode_std("K1ABC", "W2XYZ", "R FN42", &mut hash).unwrap());
    assert_eq!((roger[7] >> 5) & 1, 1, "ir bit");
    let grid = (u16::from(roger[7] & 0x1F) << 10) | (u16::from(roger[8]) << 2) | u16::from(roger[9] >> 6);
    assert_eq!(grid, 10_342, "FN42");
    assert_eq!(decode_message(&roger, &mut hash).unwrap().as_str(), "K1ABC W2XYZ R FN42");

    let rr99 = encode_std("K1ABC", "W2XYZ", "RR99", &mut hash).unwrap();
    let grid99 = (u16::from(rr99[7] & 0x1F) << 10) | (u16::from(rr99[8]) << 2) | u16::from(rr99[9] >> 6);
    assert_eq!(grid99, 32_399);
    let rr73 = encode_std("K1ABC", "W2XYZ", "RR73", &mut hash).unwrap();
    let report = (u16::from(rr73[7] & 0x1F) << 10) | (u16::from(rr73[8]) << 2) | u16::from(rr73[9] >> 6);
    assert_eq!(report, 32_403);

    assert!(encode_std("K1ABC", "W2XYZ", "+100", &mut hash).is_err());
    assert!(encode_std("K1ABC", "W2XYZ", "-31", &mut hash).is_err());
    assert!(encode_std("K1ABC", "W2XYZ", "R+99", &mut hash).is_ok());
    assert!(encode_std("K1ABC", "W2XYZ", "-30", &mut hash).is_ok());
}

#[test]
fn telemetry_hex_roundtrip() {
    let mut hash = NoHash;
    let text = "0123456789ABCDEF01";
    let payload = encode_message(text, &mut hash).unwrap();
    assert_eq!(message_type(&payload), MessageType::Telemetry);
    assert_eq!(n3(&payload), 5);
    assert_eq!(i3(&payload), 0);
    assert_eq!(decode_message(&payload, &mut hash).unwrap().as_str(), text);

    // 18 hex digits are 72 bits; the telemetry field keeps 71, so the leading nibble is 0..=7.
    let again = encode_message("7f0123456789abcdef", &mut hash).unwrap();
    assert_eq!(decode_message(&again, &mut hash).unwrap().as_str(), "7F0123456789ABCDEF");
}

#[test]
fn hashed_call_roundtrip_and_missing_hash() {
    let mut table = CallHashTable::<16>::new();
    let text = "EA8/G5LSI R2RFE RR73";
    let payload = encode_message(text, &mut table).unwrap();
    assert_eq!(decode_message(&payload, &mut table).unwrap().as_str(), "<EA8/G5LSI> R2RFE RR73");
    assert_eq!(decode_message(&payload, &mut NoHash).unwrap().as_str(), "<...> R2RFE RR73");

    let bracketed = encode_message("<EA8/G5LSI> R2RFE RR73", &mut table).unwrap();
    assert_eq!(bracketed, payload, "brackets are stripped before the 22-bit hash");

    let both = encode_message("EA8/G5LSI SP9HGN/QRP +10", &mut table).unwrap();
    assert_eq!(decode_message(&both, &mut table).unwrap().as_str(), "<EA8/G5LSI> <SP9HGN/QRP> +10");
    assert_eq!(decode_message(&both, &mut NoHash).unwrap().as_str(), "<...> <...> +10");

    let portable = encode_message("R2RFE/P EA8/G5LSI R+12", &mut table).unwrap();
    assert_eq!(i3(&portable), 2);
    assert_eq!(decode_message(&portable, &mut table).unwrap().as_str(), "R2RFE/P <EA8/G5LSI> R+12");
}

#[test]
fn type4_iflip_uses_call_de_and_strips_brackets() {
    let mut table = CallHashTable::<16>::new();
    // call_de is longer than call_to, so ft8_lib's `call_de[len(call_to) - 1]` misses the `>`.
    let payload = encode_nonstd("K1ABC", "<EA8/G5LSI>", "RRR", &mut table).unwrap();
    assert_eq!(i3(&payload), 4);
    assert_eq!(decode_message(&payload, &mut table).unwrap().as_str(), "K1ABC <EA8/G5LSI> RRR");
    assert_eq!(decode_message(&payload, &mut NoHash).unwrap().as_str(), "K1ABC <...> RRR");

    let other = encode_nonstd("<EA8/G5LSI>", "SP9HGN/QRP", "RR73", &mut table).unwrap();
    assert_eq!(decode_message(&other, &mut table).unwrap().as_str(), "<EA8/G5LSI> SP9HGN/QRP RR73");

    let swapped = encode_nonstd("EA8/G5LSI", "<SP9HGN/QRP>", "73", &mut table).unwrap();
    assert_eq!(decode_message(&swapped, &mut table).unwrap().as_str(), "EA8/G5LSI <SP9HGN/QRP> 73");
}

#[test]
fn call_hash_table_is_242_bytes_and_drops_the_oldest() {
    assert_eq!(core::mem::size_of::<CallHashTable<16>>(), 242);
    assert!(core::mem::align_of::<CallHashTable<16>>() <= 4);

    const TABLE: CallHashTable<16> = CallHashTable::new();
    assert_eq!(core::mem::size_of_val(&TABLE), 242);

    let mut table = CallHashTable::<16>::new();
    let mut storage = [[0u8; 3]; 17];
    for (i, slot) in storage.iter_mut().enumerate() {
        *slot = [b'A', b'0' + (i as u8 / 10), b'0' + (i as u8 % 10)];
        let name = core::str::from_utf8(slot).unwrap();
        table.save(name, i as u32);
    }
    let mut out = [0u8; 11];
    assert!(table.lookup(HashBits::Bits22, 0, &mut out).is_none(), "oldest call was overwritten");
    assert_eq!(table.lookup(HashBits::Bits22, 1, &mut out), Some(3));
    assert_eq!(&out[..3], b"A01");
    assert_eq!(table.lookup(HashBits::Bits22, 16, &mut out), Some(3));
    assert_eq!(&out[..3], b"A16");

    table.save("A01", 1);
    assert_eq!(table.lookup(HashBits::Bits22, 1, &mut out), Some(3));
    table.reset_in_place();
    assert!(table.lookup(HashBits::Bits22, 1, &mut out).is_none());
    assert!(table.lookup(HashBits::Bits22, 16, &mut out).is_none());
}

#[test]
fn message_survives_tones_demap_and_ldpc() {
    let mut hash = CallHashTable::<16>::new();
    let payload = encode_message("CQ DX BG7NZL OL63", &mut hash).unwrap();
    let mut tones = [0u8; 79];
    encode_tones(&payload, &mut tones);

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

    let got = Ldpc::new().decode(&llr, 10).expect("codeword");
    let mut packed = payload;
    packed[9] &= 0xF8;
    let mut decoded = got;
    decoded[9] &= 0xF8;
    assert_eq!(decoded, packed);
    assert_eq!(decode_message(&got, &mut hash).unwrap().as_str(), "CQ DX BG7NZL OL63");
}

#[test]
fn plain_words_stay_free_text_and_real_calls_stay_structured() {
    let mut hash = NoHash;
    for text in ["UFX KR0123", "TNX FER QSO", "TU 73 GL", "HELLO WORLD"] {
        let payload = encode_message(text, &mut hash).unwrap_or_else(|err| panic!("{text}: {err}"));
        assert_eq!(message_type(&payload), MessageType::FreeText, "{text}");
        assert_eq!(i3(&payload), 0, "{text}");
        assert_eq!(n3(&payload), 0, "{text}");
        assert_eq!(decode_message(&payload, &mut hash).unwrap().as_str(), text);
        assert_eq!(payload, encode_free(text).unwrap(), "{text}");
    }

    let mut table = CallHashTable::<16>::new();
    let standard = encode_message("EA8/G5LSI R2RFE RR73", &mut table).unwrap();
    assert_eq!(message_type(&standard), MessageType::Standard);
    assert_eq!(i3(&standard), 1);
    assert_eq!(decode_message(&standard, &mut table).unwrap().as_str(), "<EA8/G5LSI> R2RFE RR73");

    for text in ["CQ PD80LDN", "CQ SP9HGN/QRP"] {
        let payload = encode_message(text, &mut table).unwrap();
        assert_eq!(message_type(&payload), MessageType::NonstdCall, "{text}");
        assert_eq!(i3(&payload), 4, "{text}");
        assert_eq!(decode_message(&payload, &mut table).unwrap().as_str(), text);
    }

    let custom = encode_message("<CUSTOM> K1ABC 73", &mut table).unwrap();
    assert_eq!(message_type(&custom), MessageType::Standard);
    assert_eq!(i3(&custom), 1);
    assert_eq!(decode_message(&custom, &mut table).unwrap().as_str(), "<CUSTOM> K1ABC 73");
    assert!(encode_nonstd("CQ_DX", "K1ABC", "FN42", &mut table).is_err());
    assert!(encode_nonstd("CQ DX", "K1ABC", "FN42", &mut table).is_err());
}

#[test]
fn free_text_keeps_the_full_alphabet_and_trims_padding() {
    let mut hash = NoHash;
    let text = "+-./? 09 AZ";
    let payload = encode_free(text).unwrap();
    assert_eq!(message_type(&payload), MessageType::FreeText);
    assert_eq!(n3(&payload), 0);
    assert_eq!(decode_message(&payload, &mut hash).unwrap().as_str(), text);
    assert_eq!(decode_message(&encode_free("HI").unwrap(), &mut hash).unwrap().as_str(), "HI");
    assert!(encode_free("THIS TEXT IS TOO LONG").is_err());
}
