//! 77-bit standard type 1 packing against the Cartesian call/grid sweep, directed CQ and R GRID.

use uft8::{
    decode_fields, decode_message, demap_u8_tones, encode_message, encode_std, encode_tones, i3, Ldpc, MessageType,
};

#[test]
fn cartesian_standard_roundtrip() {
    let callsigns = [
        "YL3JG", "W1A", "W5AB", "W8ABC", "DE6ABC", "DE7AB", "DE9A", "3DA0X", "3DA0XYZ", "3XZ0AB", "3XZ0A",
    ];
    let tokens = ["CQ", "QRZ", "CQ_123", "CQ_000", "CQ_POTA", "CQ_SA", "CQ_O", "CQ_ASD"];
    let grids = [
        "KO26", "RR99", "AA00", "RR09", "AA01", "RRR", "RR73", "73", "R+10", "R+05", "R-12", "R-02", "+10", "+05", "-02",
        "-02", "",
    ];
    assert_eq!(callsigns.len(), 11);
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
    let payload = encode_std(to, de, extra).unwrap_or_else(|err| panic!("encode {to} {de} {extra}: {err}"));
    assert_eq!(i3(&payload), 1, "{to} {de} {extra}");
    let fields = decode_fields(&payload).unwrap_or_else(|err| panic!("decode {to} {de} {extra}: {err}"));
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
fn directional_cq_and_rogered_grid() {
    let spaced = encode_message("CQ DX R6WA LN32").unwrap();
    let underscored = encode_message("CQ_DX R6WA LN32").unwrap();
    let fields = encode_std("CQ DX", "R6WA", "LN32").unwrap();
    assert_eq!(spaced, underscored);
    assert_eq!(spaced, fields);
    assert_eq!(decode_message(&spaced).unwrap().as_str(), "CQ DX R6WA LN32");

    let pota = encode_message("CQ POTA K1ABC FN42").unwrap();
    assert_eq!(pota, encode_std("CQ_POTA", "K1ABC", "FN42").unwrap());
    assert_eq!(decode_message(&pota).unwrap().as_str(), "CQ POTA K1ABC FN42");

    let digits = encode_message("CQ 123 K1ABC FN42").unwrap();
    assert_eq!(digits, encode_message("CQ_123 K1ABC FN42").unwrap());
    assert_eq!(decode_message(&digits).unwrap().as_str(), "CQ 123 K1ABC FN42");

    let roger = encode_message("K1ABC W2XYZ R FN42").unwrap();
    assert_eq!(roger, encode_std("K1ABC", "W2XYZ", "R FN42").unwrap());
    assert_eq!((roger[7] >> 5) & 1, 1, "ir bit");
    let grid = (u16::from(roger[7] & 0x1F) << 10) | (u16::from(roger[8]) << 2) | u16::from(roger[9] >> 6);
    assert_eq!(grid, 10_342, "FN42");
    assert_eq!(decode_message(&roger).unwrap().as_str(), "K1ABC W2XYZ R FN42");

    let rr99 = encode_std("K1ABC", "W2XYZ", "RR99").unwrap();
    let grid99 = (u16::from(rr99[7] & 0x1F) << 10) | (u16::from(rr99[8]) << 2) | u16::from(rr99[9] >> 6);
    assert_eq!(grid99, 32_399);
    let rr73 = encode_std("K1ABC", "W2XYZ", "RR73").unwrap();
    let report = (u16::from(rr73[7] & 0x1F) << 10) | (u16::from(rr73[8]) << 2) | u16::from(rr73[9] >> 6);
    assert_eq!(report, 32_403);

    assert!(encode_std("K1ABC", "W2XYZ", "+100").is_err());
    assert!(encode_std("K1ABC", "W2XYZ", "-31").is_err());
    assert!(encode_std("K1ABC", "W2XYZ", "R+99").is_ok());
    assert!(encode_std("K1ABC", "W2XYZ", "-30").is_ok());
}

#[test]
fn portable_and_hashed_calls_are_rejected() {
    assert!(encode_std("K1ABC/P", "W2XYZ", "FN42").is_err());
    assert!(encode_std("K1ABC", "W2XYZ/R", "FN42").is_err());
    assert!(encode_message("CQ VP2E/G4ABC FN42").is_err());
    assert!(encode_message("<K1ABC> W2XYZ FN42").is_err());

    // A type 1 payload with the `/R` or `/P` marker bit set is not ours.
    let mut marked = encode_std("K1ABC", "W2XYZ", "FN42").unwrap();
    marked[3] |= 0x08;
    assert!(decode_message(&marked).is_err());

    // Type 2 (`i3 = 2`) is not a standard type 1 message either.
    let mut type2 = encode_std("K1ABC", "W2XYZ", "FN42").unwrap();
    type2[9] = (type2[9] & !0x38) | (2 << 3);
    assert!(decode_message(&type2).is_err());
}

#[test]
fn message_survives_tones_demap_and_ldpc() {
    let payload = encode_message("CQ DX BG7NZL OL63").unwrap();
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
    assert_eq!(decode_message(&got).unwrap().as_str(), "CQ DX BG7NZL OL63");
}
