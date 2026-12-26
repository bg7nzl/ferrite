//! FTX log record, job payload and link codecs (`no_std`, no allocation).
//!
//! One flash record is 64 bytes, 63 to a 4 KB sector:

//! - 0..4 `seq` (filled by the store's `Ring::append`; not written here)
//! - 4..8 `utc_slot` (u32, little-endian)
//! - 8..10 magic (filled by `Ring::append`; not written here)
//! - 10 reserved, 0xFF
//! - 11 `flags`: bit 0 `is_rx` (1 received, 0 sent), other bits reserved 0
//! - 12 `mode`: 0 FT8, 1 FT4
//! - 13..17 `freq` (u32, dial frequency in Hz)
//! - 17..19 `dt` (i16, milliseconds)
//! - 19..21 `offset` (u16, audio offset in Hz)
//! - 21 `len` (payload length, at most [`TEXT_CAP`])
//! - 22..50 `payload` (text, 0xFF padded)
//! - 50..62 reserved, 0xFF (outside the CRC-covered body)
//! - 62..64 CRC-16 (filled by `Ring`; not written here)
//!
//! The 43-byte job payload is record bytes 4..8 followed by 11..50; the online link record is the
//! same fields with the payload trimmed to `len`. Encoding clamps the text length to [`TEXT_CAP`];
//! an invalid length never panics.

use crate::ftx_qso::StrBuf;

/// Flash record size.
pub const REC: usize = 64;
/// Records in a 4 KB sector (the last 64 B stay free for scratch footers).
pub const PER: usize = 63;
/// Where the CRC-covered body ends (`Ring`'s `body_end`); bytes 50..62 stay erased.
pub const BODY_END: usize = 50;
/// Maximum payload text length.
pub const TEXT_CAP: usize = 28;
/// One job payload: record bytes 4..8 and 11..50.
pub const JOB: usize = 43;

/// Fixed header of one online link record, before the payload.
pub const LINK_HEAD: usize = 15;
/// Largest online link record.
pub const LINK_MAX: usize = LINK_HEAD + TEXT_CAP;
/// Online link status record size.
pub const STATUS_LEN: usize = 8;

/// `flags` bit 0: received line (1) or sent line (0).
pub const FLAG_RX: u8 = 1 << 0;
/// `mode` values.
pub const MODE_FT8: u8 = 0;
pub const MODE_FT4: u8 = 1;

const BODY: usize = 11;
const BODY_LEN: usize = BODY_END - BODY;
const PAYLOAD_AT: usize = 22;
const FLAGS_AT: usize = 11;
const MODE_AT: usize = 12;
const FREQ_AT: usize = 13;
const DT_AT: usize = 17;
const OFFSET_AT: usize = 19;
const LEN_AT: usize = 21;

const _: () = assert!(PAYLOAD_AT + TEXT_CAP == BODY_END);
const _: () = assert!(JOB == 4 + BODY_LEN);
const _: () = assert!(LINK_MAX == JOB);

/// One FTX log row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FtxLog {
    pub utc_slot: u32,
    /// `flags` bit 0: 1 received, 0 sent.
    pub is_rx: bool,
    /// [`MODE_FT8`] or [`MODE_FT4`].
    pub mode: u8,
    /// Dial frequency in Hz.
    pub freq: u32,
    /// Milliseconds.
    pub dt: i16,
    /// Audio offset in Hz.
    pub offset: u16,
    pub text: StrBuf<TEXT_CAP>,
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn i16_at(b: &[u8], i: usize) -> i16 {
    i16::from_le_bytes([b[i], b[i + 1]])
}

fn from_parts(
    utc_slot: u32,
    flags: u8,
    mode: u8,
    freq: u32,
    dt: i16,
    offset: u16,
    len: u8,
    payload: &[u8],
) -> Option<FtxLog> {
    let n = len as usize;
    if n > TEXT_CAP || payload.len() < n || flags & !FLAG_RX != 0 {
        return None;
    }
    Some(FtxLog {
        utc_slot,
        is_rx: flags & FLAG_RX != 0,
        mode,
        freq,
        dt,
        offset,
        text: StrBuf::from_bytes(&payload[..n]),
    })
}

/// Pack the fields into the 43-byte job payload (record bytes 4..8 and 11..50).
pub fn encode_job(e: &FtxLog) -> [u8; JOB] {
    let mut j = [0xFFu8; JOB];
    j[0..4].copy_from_slice(&e.utc_slot.to_le_bytes());
    j[4] = u8::from(e.is_rx);
    j[5] = e.mode;
    j[6..10].copy_from_slice(&e.freq.to_le_bytes());
    j[10..12].copy_from_slice(&e.dt.to_le_bytes());
    j[12..14].copy_from_slice(&e.offset.to_le_bytes());
    let n = (e.text.len as usize).min(TEXT_CAP);
    j[14] = n as u8;
    j[15..15 + n].copy_from_slice(&e.text.b[..n]);
    j
}

/// Unpack a 43-byte job payload. Rejects a length over [`TEXT_CAP`] or reserved flag bits.
pub fn decode_job(j: &[u8]) -> Option<FtxLog> {
    if j.len() != JOB {
        return None;
    }
    from_parts(
        u32_at(j, 0),
        j[4],
        j[5],
        u32_at(j, 6),
        i16_at(j, 10),
        u16_at(j, 12),
        j[14],
        &j[15..JOB],
    )
}

/// Write only the job fields into `r` (bytes 4..8 and 11..50). Bytes 0..4 (`seq`), 8..10 (magic),
/// 10 (reserved), 50..62 (reserved) and 62..64 (CRC) are left untouched.
pub fn write_job(r: &mut [u8; REC], j: &[u8; JOB]) {
    r[4..8].copy_from_slice(&j[..4]);
    r[BODY..BODY_END].copy_from_slice(&j[4..]);
}

/// Write the fields into `r`, leaving `seq`, magic, reserved bytes and CRC untouched.
pub fn write_record(r: &mut [u8; REC], e: &FtxLog) {
    write_job(r, &encode_job(e));
}

/// Build a fresh 64-byte flash record: reserved bytes are 0xFF and `seq` (0..4), magic (8..10) and
/// CRC (62..64) stay 0xFF for `Ring::append`.
pub fn encode_record(e: &FtxLog) -> [u8; REC] {
    let mut r = [0xFFu8; REC];
    write_record(&mut r, e);
    r
}

/// Decode the fields of a 64-byte flash record. Rejects a length over [`TEXT_CAP`], reserved flag
/// bits, or a slice that is not [`REC`] bytes.
pub fn decode_record(b: &[u8]) -> Option<FtxLog> {
    if b.len() != REC {
        return None;
    }
    from_parts(
        u32_at(b, 4),
        b[FLAGS_AT],
        b[MODE_AT],
        u32_at(b, FREQ_AT),
        i16_at(b, DT_AT),
        u16_at(b, OFFSET_AT),
        b[LEN_AT],
        &b[PAYLOAD_AT..BODY_END],
    )
}

/// Encode one online link record into `out`, returning its length (`LINK_HEAD + payload length`).
/// Returns None when `out` is too small.
pub fn encode_link(e: &FtxLog, out: &mut [u8]) -> Option<usize> {
    let n = LINK_HEAD + (e.text.len as usize).min(TEXT_CAP);
    let out = out.get_mut(..n)?;
    let j = encode_job(e);
    out[..LINK_HEAD].copy_from_slice(&j[..LINK_HEAD]);
    out[LINK_HEAD..].copy_from_slice(&j[LINK_HEAD..n]);
    Some(n)
}

/// Decode one online link record. Rejects a short buffer, trailing bytes, a length over
/// [`TEXT_CAP`], or reserved flag bits.
pub fn decode_link(b: &[u8]) -> Option<FtxLog> {
    if b.len() < LINK_HEAD {
        return None;
    }
    let len = b[14] as usize;
    if len > TEXT_CAP || b.len() != LINK_HEAD + len {
        return None;
    }
    from_parts(
        u32_at(b, 0),
        b[4],
        b[5],
        u32_at(b, 6),
        i16_at(b, 10),
        u16_at(b, 12),
        b[14],
        &b[LINK_HEAD..],
    )
}

/// Counts carried by the link status record: records held, lost, and the ring capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LinkStatus {
    pub held: u16,
    pub lost: u32,
    pub capacity: u16,
}

/// Encode the 8-byte link status record (little-endian: held, lost, capacity).
pub fn encode_status(s: &LinkStatus) -> [u8; STATUS_LEN] {
    let mut b = [0u8; STATUS_LEN];
    b[0..2].copy_from_slice(&s.held.to_le_bytes());
    b[2..6].copy_from_slice(&s.lost.to_le_bytes());
    b[6..8].copy_from_slice(&s.capacity.to_le_bytes());
    b
}

/// Decode the 8-byte link status record; rejects any other length.
pub fn decode_status(b: &[u8]) -> Option<LinkStatus> {
    if b.len() != STATUS_LEN {
        return None;
    }
    Some(LinkStatus { held: u16_at(b, 0), lost: u32_at(b, 2), capacity: u16_at(b, 6) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> FtxLog {
        FtxLog {
            utc_slot: 0x1234_5678,
            is_rx: true,
            mode: MODE_FT4,
            freq: 14_074_000,
            dt: -350,
            offset: 1500,
            text: StrBuf::from_bytes(b"CQ BG7NZL OL63"),
        }
    }

    fn fit_text(len: usize) -> StrBuf<TEXT_CAP> {
        let mut b = [0u8; TEXT_CAP];
        for (i, x) in b.iter_mut().enumerate() {
            *x = b'A' + (i % 26) as u8;
        }
        StrBuf::from_bytes(&b[..len])
    }

    /// V8: the 43-byte job payload spliced into a record is byte-for-byte the same as fields
    /// written directly at their record offsets.
    #[test]
    fn job_record_matches_direct_layout() {
        let e = sample();
        let job = encode_job(&e);
        assert_eq!(job.len(), 43);
        let mut via_job = [0xFFu8; REC];
        write_job(&mut via_job, &job);

        let t = e.text.as_bytes();
        let mut direct = [0xFFu8; REC];
        direct[4..8].copy_from_slice(&e.utc_slot.to_le_bytes());
        direct[10] = 0xFF;
        direct[11] = u8::from(e.is_rx);
        direct[12] = e.mode;
        direct[13..17].copy_from_slice(&e.freq.to_le_bytes());
        direct[17..19].copy_from_slice(&e.dt.to_le_bytes());
        direct[19..21].copy_from_slice(&e.offset.to_le_bytes());
        direct[21] = t.len() as u8;
        direct[22..22 + t.len()].copy_from_slice(t);

        assert_eq!(via_job, direct);
        assert_eq!(encode_record(&e), direct);
        assert_eq!(job[..4], direct[4..8]);
        assert_eq!(job[4..], direct[11..50]);
        assert!(direct[22 + t.len()..50].iter().all(|&x| x == 0xFF));
        assert_eq!(decode_job(&job), Some(e));
        assert_eq!(decode_record(&direct), Some(e));
    }

    #[test]
    fn job_record_link_and_status_round_trip() {
        for is_rx in [false, true] {
            let mut e = sample();
            e.is_rx = is_rx;

            assert_eq!(decode_job(&encode_job(&e)), Some(e));
            assert_eq!(decode_record(&encode_record(&e)), Some(e));

            let mut buf = [0u8; LINK_MAX];
            let n = encode_link(&e, &mut buf).expect("fits");
            assert_eq!(n, LINK_HEAD + e.text.len as usize);
            assert_eq!(&buf[..LINK_HEAD], &encode_job(&e)[..LINK_HEAD]);
            assert_eq!(&buf[LINK_HEAD..n], e.text.as_bytes());
            assert_eq!(decode_link(&buf[..n]), Some(e));
        }

        let s = LinkStatus { held: 12, lost: 0xDEAD_BEEF, capacity: 63 * 384 };
        let b = encode_status(&s);
        assert_eq!(b.len(), 8);
        assert_eq!(decode_status(&b), Some(s));
        assert_eq!(decode_status(&b[..7]), None);
        assert_eq!(decode_status(&[0u8; 9]), None);
    }

    #[test]
    fn flags_bit0_and_negative_dt_round_trip() {
        for is_rx in [false, true] {
            let mut e = sample();
            e.is_rx = is_rx;
            e.mode = MODE_FT8;
            e.dt = -1234;

            let r = encode_record(&e);
            assert_eq!(r[11], u8::from(is_rx));
            assert_eq!(i16::from_le_bytes([r[17], r[18]]), -1234);
            assert_eq!(decode_record(&r), Some(e));

            let j = encode_job(&e);
            assert_eq!(j[4], u8::from(is_rx));
            assert_eq!(i16::from_le_bytes([j[10], j[11]]), -1234);
            assert_eq!(decode_job(&j), Some(e));

            let mut buf = [0u8; LINK_MAX];
            let n = encode_link(&e, &mut buf).expect("fits");
            assert_eq!(buf[4], u8::from(is_rx));
            assert_eq!(decode_link(&buf[..n]), Some(e));
        }

        let e = FtxLog {
            utc_slot: 1,
            is_rx: false,
            mode: MODE_FT8,
            freq: 7_074_000,
            dt: -1,
            offset: 0,
            text: StrBuf::EMPTY,
        };
        assert_eq!(decode_record(&encode_record(&e)), Some(e));

        let mut r = encode_record(&e);
        r[FLAGS_AT] |= 0x02;
        assert_eq!(decode_record(&r), None, "reserved flag bit rejected");

        let mut j = encode_job(&e);
        j[4] |= 0x02;
        assert_eq!(decode_job(&j), None, "reserved flag bit rejected in job");

        let mut buf = [0u8; LINK_MAX];
        let n = encode_link(&e, &mut buf).expect("fits");
        buf[4] |= 0x02;
        assert_eq!(decode_link(&buf[..n]), None, "reserved flag bit rejected on link");
    }

    #[test]
    fn illegal_text_length_is_clamped() {
        for len in [29u8, 255] {
            let e = FtxLog {
                utc_slot: 7,
                is_rx: true,
                mode: MODE_FT8,
                freq: 7_074_000,
                dt: 0,
                offset: 1200,
                text: StrBuf { b: [b'A'; TEXT_CAP], len },
            };

            let j = encode_job(&e);
            assert_eq!(j[14], TEXT_CAP as u8, "job len clamped for {len}");
            let from_job = decode_job(&j).expect("job decodes");
            assert_eq!(from_job.text.len as usize, TEXT_CAP);
            assert_eq!(from_job.text.b, [b'A'; TEXT_CAP]);

            let r = encode_record(&e);
            assert_eq!(r[LEN_AT], TEXT_CAP as u8, "record len clamped for {len}");
            let from_rec = decode_record(&r).expect("record decodes");
            assert_eq!(from_rec.text.len as usize, TEXT_CAP);
            assert_eq!(from_rec.text.b, [b'A'; TEXT_CAP]);

            let mut buf = [0u8; LINK_MAX];
            let n = encode_link(&e, &mut buf).expect("link fits clamped payload");
            assert_eq!(n, LINK_HEAD + TEXT_CAP, "link length clamped for {len}");
            assert_eq!(buf[14], TEXT_CAP as u8, "link len clamped for {len}");
            let from_link = decode_link(&buf[..n]).expect("link decodes");
            assert_eq!(from_link.text.len as usize, TEXT_CAP);
            assert_eq!(from_link.text.b, [b'A'; TEXT_CAP]);
        }
    }

    #[test]
    fn payload_length_bounds() {
        for len in [0, TEXT_CAP] {
            let e = FtxLog { text: fit_text(len), ..sample() };
            assert_eq!(decode_job(&encode_job(&e)), Some(e));
            assert_eq!(decode_record(&encode_record(&e)), Some(e));
            let mut buf = [0u8; LINK_MAX];
            let n = encode_link(&e, &mut buf).expect("fits");
            assert_eq!(n, LINK_HEAD + len);
            assert_eq!(decode_link(&buf[..n]), Some(e));
        }

        let e = FtxLog { text: fit_text(TEXT_CAP), ..sample() };
        let mut r = encode_record(&e);
        r[LEN_AT] = 29;
        assert_eq!(decode_record(&r), None, "len 29 rejected in a record");

        let mut j = encode_job(&e);
        j[14] = 29;
        assert_eq!(decode_job(&j), None, "len 29 rejected in a job");

        let mut lb = [0u8; LINK_HEAD + 29];
        lb[14] = 29;
        assert_eq!(decode_link(&lb), None, "len 29 rejected on the link");

        assert_eq!(decode_job(&j[..JOB - 1]), None);
        assert_eq!(decode_record(&r[..REC - 1]), None);
        assert_eq!(decode_record(&[0u8; REC + 1]), None);
    }

    #[test]
    fn link_short_buffers_are_rejected() {
        let e = sample();
        let mut buf = [0u8; LINK_MAX];
        let n = encode_link(&e, &mut buf).expect("fits");
        for cut in 0..n {
            assert_eq!(decode_link(&buf[..cut]), None, "cut at {cut}");
        }
        assert_eq!(decode_link(&buf[..n + 1]), None, "trailing byte rejected");
        assert_eq!(encode_link(&e, &mut buf[..n - 1]), None, "output too small");

        let mut lie = buf;
        lie[14] = e.text.len + 1;
        assert_eq!(decode_link(&lie[..n]), None, "header claims more payload than present");
    }

    #[test]
    fn write_record_keeps_reserved_and_store_bytes() {
        let e = sample();
        let mut r = [0xFFu8; REC];
        r[0..4].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]); // seq
        r[8..10].copy_from_slice(&[0xAA, 0x55]); // magic
        r[62..64].copy_from_slice(&[0x66, 0x77]); // CRC
        let before = r;

        write_record(&mut r, &e);

        assert_eq!(&r[0..4], &before[0..4], "seq untouched");
        assert_eq!(&r[8..10], &before[8..10], "magic untouched");
        assert_eq!(r[10], 0xFF, "reserved byte 10 stays 0xFF");
        assert!(r[50..62].iter().all(|&x| x == 0xFF), "reserved 50..62 stays 0xFF");
        assert_eq!(&r[62..64], &before[62..64], "CRC untouched");

        let mut via_job = before;
        write_job(&mut via_job, &encode_job(&e));
        assert_eq!(via_job, r);
    }
}
