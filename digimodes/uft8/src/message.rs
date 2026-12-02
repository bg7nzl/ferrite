//! 77-bit FT8 message text.
//!
//! Standard (type 1) and EU VHF `/P` (type 2), nonstandard (type 4), free text (type 0.0) and
//! telemetry (type 0.5) pack and unpack bit-for-bit with WSJT-X / ft8_lib. The other `i3`/`n3`
//! types are recognised and rejected.
//!
//! A few ft8_lib rough edges are tightened here:
//! - `"CQ DX R6WA LN32"` is the same message as `"CQ_DX R6WA LN32"`. Unpack always writes the space.
//! - `"R FN42"` is a rogered grid (`ir = 1` plus the 15-bit locator), which `unpackgrid` already emits.
//! - Angle brackets around a hashed call are stripped before the hash is computed, and a type 4
//!   message looks at the end of `call_de` itself when deciding which call is the 12-bit hash.
//!   ft8_lib indexes `call_de` with `call_to`'s length, so `<CALL2>` is missed whenever the two
//!   strings differ in length.
//! - Reports must be `+dd`/`-dd`/`R+dd`/`R-dd` with `dd` in −30..=+99, so `35 + dd` stays at least 5
//!   and never collides with the blank / `RRR` / `RR73` / `73` sentinels. `RR73` is that sentinel;
//!   `RR99` is still a grid (32399).

use core::fmt;
use core::ops::Deref;

use crate::hash::{hash22, CallHash, HashBits};

/// Longest text [`decode_message`] will build.
///
/// Two bracketed 11-character calls, a space, and a rogered grid is 13 + 1 + 13 + 1 + 6 = 34.
pub const MAX_MSG_LEN: usize = 38;

const NTOKENS: u32 = 2_063_592;
const MAX22: u32 = 4_194_304;
const MAXGRID4: u16 = 32_400;
/// Last `CQ nnn` code. `3 + 999`.
const CQ_NUM_MAX: u32 = 1_002;
/// Last `CQ` + four base-27 letters. `1003 + 27^4 - 1`.
const CQ_ALPHA_MAX: u32 = 532_443;

/// Why a message could not be packed or unpacked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageError {
    /// The first call (or CQ token) is not valid for this message type.
    CallTo,
    /// The second call is not valid for this message type.
    CallDe,
    /// `/R` and `/P` are both present. Types 1 and 2 carry only one of them.
    Suffix,
    /// The locator or report is not a form this layer packs, or the report is outside −30..=+99.
    Grid,
    /// The text is not free text, telemetry, or a supported structured message.
    Type,
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CallTo => "first callsign rejected",
            Self::CallDe => "second callsign rejected",
            Self::Suffix => "/R and /P mixed",
            Self::Grid => "grid or report rejected",
            Self::Type => "unsupported message type",
        })
    }
}

/// `i3.n3` message family. Types 1 and 2 share [`MessageType::Standard`]; read [`i3`] to tell
/// `/R` (1) from `/P` (2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageType {
    /// `i3 = 0`, `n3 = 0`. Up to 13 characters.
    FreeText,
    /// `i3 = 0`, `n3 = 1`. Not packed here.
    Dxpedition,
    /// `i3 = 0`, `n3 = 2`. Not packed here.
    EuVhf,
    /// `i3 = 0`, `n3 = 3` or `4`. Not packed here.
    ArrlFieldDay,
    /// `i3 = 0`, `n3 = 5`. 71 bits, shown as 18 hex characters.
    Telemetry,
    /// `i3 = 1` or `2`.
    Standard,
    /// `i3 = 3`. Not packed here.
    ArrlRtty,
    /// `i3 = 4`.
    NonstdCall,
    /// `i3 = 5`. Not packed here.
    Wwrof,
    /// Anything else.
    Unknown,
}

/// Fixed ASCII buffer. The bytes past [`TextBuf::len`] are zero and are not part of the text.
#[derive(Clone, Copy)]
pub struct TextBuf {
    bytes: [u8; MAX_MSG_LEN],
    len: u8,
}

impl TextBuf {
    /// Empty text.
    #[must_use]
    pub const fn new() -> Self {
        Self { bytes: [0; MAX_MSG_LEN], len: 0 }
    }

    /// Bytes currently stored.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// No characters stored.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The stored text. Only ASCII is ever written, so this is empty only when `len` is 0 or the
    /// bytes are somehow not UTF-8.
    #[must_use]
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len()]).unwrap_or_default()
    }

    /// The stored bytes, not including the unused tail.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len()]
    }

    fn push_byte(&mut self, byte: u8) {
        let index = self.len();
        assert!(index < MAX_MSG_LEN, "FT8 text longer than {MAX_MSG_LEN}");
        self.bytes[index] = byte;
        self.len += 1;
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push_byte(byte);
        }
    }

    fn push_str(&mut self, text: &str) {
        self.push_bytes(text.as_bytes());
    }
}

impl Default for TextBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for TextBuf {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for TextBuf {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for TextBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for TextBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for TextBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for TextBuf {}

impl PartialEq<str> for TextBuf {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for TextBuf {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// The three text fields of a structured message, or the whole free-text / telemetry string in
/// `call_to` with the other two empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedFields {
    /// First call, `CQ` token, free text, or telemetry hex.
    pub call_to: TextBuf,
    /// Second call. Empty for free text and telemetry.
    pub call_de: TextBuf,
    /// Locator, report, `RRR` / `RR73` / `73`, or empty.
    pub extra: TextBuf,
    /// Which family `payload` belongs to.
    pub msg_type: MessageType,
}

/// `i3`, message bits 74..=76.
#[must_use]
pub fn i3(payload: &[u8; 10]) -> u8 {
    (payload[9] >> 3) & 0x07
}

/// `n3`, message bits 71..=73.
#[must_use]
pub fn n3(payload: &[u8; 10]) -> u8 {
    ((payload[8] << 2) & 0x04) | ((payload[9] >> 6) & 0x03)
}

/// Message family of a 77-bit payload.
#[must_use]
pub fn message_type(payload: &[u8; 10]) -> MessageType {
    match i3(payload) {
        0 => match n3(payload) {
            0 => MessageType::FreeText,
            1 => MessageType::Dxpedition,
            2 => MessageType::EuVhf,
            3 | 4 => MessageType::ArrlFieldDay,
            5 => MessageType::Telemetry,
            _ => MessageType::Unknown,
        },
        1 | 2 => MessageType::Standard,
        3 => MessageType::ArrlRtty,
        4 => MessageType::NonstdCall,
        5 => MessageType::Wwrof,
        _ => MessageType::Unknown,
    }
}

/// Pack `text` into 77 bits.
///
/// Standard, then nonstandard, then 18 hex digits of telemetry, then free text. `"CQ DX K1ABC FN42"`
/// is packed as the single token `CQ_DX`. A word with no digit and no `/`, and without `<>`, is not
/// a callsign, so `"HELLO WORLD"` and `"UFX KR0123"` stay free text.
pub fn encode_message(text: &str, hash: &mut impl CallHash) -> Result<[u8; 10], MessageError> {
    encode_message_dyn(text, hash)
}

fn encode_message_dyn(text: &str, hash: &mut dyn CallHash) -> Result<[u8; 10], MessageError> {
    if let Some(fields) = split_fields(text) {
        if let Ok(payload) = encode_std_dyn(fields.to(), fields.de(), fields.extra(), hash) {
            return Ok(payload);
        }
        if let Ok(payload) = encode_nonstd_dyn(fields.to(), fields.de(), fields.extra(), hash) {
            return Ok(payload);
        }
    }
    if let Some(payload) = encode_telemetry_hex(text) {
        return Ok(payload);
    }
    encode_free(text)
}

/// Pack a type 1 or type 2 message.
///
/// `call_to` may be `DE`, `QRZ`, `CQ`, `CQ_nnn` / `CQ nnn`, `CQ_AAAA` / `CQ AAAA`, a standard
/// call (optional `/R` or `/P`), or a nonstandard call. An unbracketed nonstandard call must
/// contain a digit or `/`; `<>` marks a hashed call explicitly. Brackets are stripped before the
/// hash is taken. `extra` is a locator, `"R "` + locator, a report, `RRR`, `RR73`, `73`, or empty.
pub fn encode_std(
    call_to: &str,
    call_de: &str,
    extra: &str,
    hash: &mut impl CallHash,
) -> Result<[u8; 10], MessageError> {
    encode_std_dyn(call_to, call_de, extra, hash)
}

fn encode_std_dyn(
    call_to: &str,
    call_de: &str,
    extra: &str,
    hash: &mut dyn CallHash,
) -> Result<[u8; 10], MessageError> {
    let to = strip_brackets(call_to);
    let de = strip_brackets(call_de);
    let mut ipa = 0u8;
    let mut ipb = 0u8;
    // The raw token is passed so `<>` still counts as an explicit hash request.
    let n28a = pack28(call_to, hash, &mut ipa, true).ok_or(MessageError::CallTo)?;
    let icq = is_cq(to);
    let n28b = pack28(call_de, hash, &mut ipb, !icq).ok_or(MessageError::CallDe)?;

    let mut i3_bits = 1u8;
    if to.ends_with("/P") || de.ends_with("/P") {
        if to.ends_with("/R") || de.ends_with("/R") {
            return Err(MessageError::Suffix);
        }
        i3_bits = 2;
    }
    if icq && nonstandard_slash(de) {
        return Err(MessageError::CallDe);
    }

    let grid = packgrid(extra)?;
    let mut n29a = (n28a << 1) | u32::from(ipa);
    let n29b = (n28b << 1) | u32::from(ipb);
    if to.ends_with("/R") {
        n29a |= 1;
    } else if to.ends_with("/P") {
        n29a |= 1;
        i3_bits = 2;
    }
    Ok(pack_standard(n29a, n29b, grid, i3_bits))
}

/// Pack a type 4 message: one 58-bit call and one 12-bit hash.
///
/// Brackets on `call_de` select it as the hashed call (`iflip = 1`). The check is the end of
/// `call_de`, not `call_de[len(call_to) - 1]`. Brackets are removed before `hash22` and before
/// the base-38 field is packed. Type 4's `icq` bit is only bare `"CQ"`: `"CQ_DX"` and `"CQ DX"`
/// are rejected. An unbracketed call with neither a digit nor `/` is rejected too.
pub fn encode_nonstd(
    call_to: &str,
    call_de: &str,
    extra: &str,
    hash: &mut impl CallHash,
) -> Result<[u8; 10], MessageError> {
    encode_nonstd_dyn(call_to, call_de, extra, hash)
}

fn encode_nonstd_dyn(
    call_to: &str,
    call_de: &str,
    extra: &str,
    hash: &mut dyn CallHash,
) -> Result<[u8; 10], MessageError> {
    if call_to.starts_with("CQ_") || call_to.starts_with("CQ ") {
        return Err(MessageError::CallTo);
    }
    let icq = call_to == "CQ";
    // The base-call test sees the raw text, so `<K1ABC>` is not "already a standard call".
    if (icq || pack_basecall(call_to, call_to.len()).is_none()) && pack_basecall(call_de, call_de.len()).is_some() {
        return Err(MessageError::CallDe);
    }

    let to_body = strip_brackets(call_to);
    let de_body = strip_brackets(call_de);
    if !icq && !nonstd_call_ok(call_to) {
        return Err(MessageError::CallTo);
    }
    if !nonstd_call_ok(call_de) {
        return Err(MessageError::CallDe);
    }

    let (iflip, call12, call58) = if icq {
        (0u8, de_body, de_body)
    } else if is_bracketed(call_de) {
        (1u8, de_body, to_body)
    } else {
        (0u8, to_body, de_body)
    };

    let n12 = match save_n12(call12, hash) {
        Some(n12) => n12,
        None if icq => 0,
        None => return Err(MessageError::CallTo),
    };
    let n58 = pack58(call58, hash).ok_or(MessageError::CallDe)?;
    let nrpt = if icq {
        0
    } else {
        match extra {
            "RRR" => 1,
            "RR73" => 2,
            "73" => 3,
            _ => 0,
        }
    };
    Ok(pack_nonstd(n12, n58, iflip, nrpt, u8::from(icq)))
}

/// Pack up to 13 characters of free text (`i3 = 0`, `n3 = 0`). Shorter text is padded with spaces.
pub fn encode_free(text: &str) -> Result<[u8; 10], MessageError> {
    if text.len() > 13 {
        return Err(MessageError::Type);
    }
    let bytes = text.as_bytes();
    let mut wide = [0u8; 9];
    for index in 0..13 {
        let ch = if index < bytes.len() { bytes[index] } else { b' ' };
        let code = nchar(ch, Alphabet::Full).ok_or(MessageError::Type)?;
        let mut rem = u16::from(code);
        for slot in wide.iter_mut().rev() {
            rem += u16::from(*slot) * 42;
            *slot = rem as u8;
            rem >>= 8;
        }
    }
    let mut payload = shift_telemetry(&wide);
    // Telemetry shift sets n3 = 5. Free text is n3 = 0.
    payload[8] &= 0xFE;
    payload[9] &= 0x07;
    Ok(payload)
}

/// Pack 9 bytes (72 bits, the top bit is shifted out) as telemetry, `i3 = 0`, `n3 = 5`.
#[must_use]
pub fn encode_telemetry(data: &[u8; 9]) -> [u8; 10] {
    let mut payload = shift_telemetry(data);
    payload[8] = (payload[8] & 0xFE) | 0x01;
    payload[9] &= 0x07;
    payload[9] |= 0x40;
    payload
}

/// Unpack `payload` into one line of text.
pub fn decode_message(payload: &[u8; 10], hash: &mut impl CallHash) -> Result<TextBuf, MessageError> {
    decode_message_dyn(payload, hash)
}

fn decode_message_dyn(payload: &[u8; 10], hash: &mut dyn CallHash) -> Result<TextBuf, MessageError> {
    let fields = decode_fields_dyn(payload, hash)?;
    Ok(join_fields(&fields.call_to, &fields.call_de, &fields.extra))
}

/// Unpack `payload` into call / locator fields.
///
/// Free text and telemetry land in [`DecodedFields::call_to`]. Hashed calls that are in `hash`
/// come back as `<CALL>`; the others come back as `<...>`. Standard and plain calls are written
/// into `hash` so a later hashed copy of the same call can be resolved.
pub fn decode_fields(payload: &[u8; 10], hash: &mut impl CallHash) -> Result<DecodedFields, MessageError> {
    decode_fields_dyn(payload, hash)
}

fn decode_fields_dyn(payload: &[u8; 10], hash: &mut dyn CallHash) -> Result<DecodedFields, MessageError> {
    let kind = message_type(payload);
    let mut fields = DecodedFields {
        call_to: TextBuf::new(),
        call_de: TextBuf::new(),
        extra: TextBuf::new(),
        msg_type: kind,
    };
    match kind {
        MessageType::Standard => decode_std(payload, hash, &mut fields)?,
        MessageType::NonstdCall => decode_nonstd(payload, hash, &mut fields)?,
        MessageType::FreeText => fields.call_to = decode_free(payload),
        MessageType::Telemetry => fields.call_to = decode_telemetry_hex(payload),
        _ => return Err(MessageError::Type),
    }
    Ok(fields)
}

fn join_fields(call_to: &TextBuf, call_de: &TextBuf, extra: &TextBuf) -> TextBuf {
    let mut out = TextBuf::new();
    out.push_str(call_to.as_str());
    if !call_de.is_empty() {
        if !out.is_empty() {
            out.push_byte(b' ');
        }
        out.push_str(call_de.as_str());
        if !extra.is_empty() {
            out.push_byte(b' ');
            out.push_str(extra.as_str());
        }
    }
    out
}

fn decode_std(payload: &[u8; 10], hash: &mut dyn CallHash, fields: &mut DecodedFields) -> Result<(), MessageError> {
    let (n29a, n29b, ir, grid, i3_bits) = read_standard(payload);
    fields.call_to = unpack28(n29a >> 1, (n29a & 1) as u8, i3_bits, hash).ok_or(MessageError::CallTo)?;
    fields.call_de = unpack28(n29b >> 1, (n29b & 1) as u8, i3_bits, hash).ok_or(MessageError::CallDe)?;
    unpackgrid(grid, ir, &mut fields.extra);
    Ok(())
}

fn decode_nonstd(payload: &[u8; 10], hash: &mut dyn CallHash, fields: &mut DecodedFields) -> Result<(), MessageError> {
    let (n12, n58, iflip, nrpt, icq) = read_nonstd(payload);
    let plain = unpack58(n58);
    if plain.len() >= 3 {
        let _ = save_call(plain.as_str(), hash);
    }
    let mut hashed = TextBuf::new();
    write_lookup(&mut hashed, hash, HashBits::Bits12, u32::from(n12));
    if icq == 0 {
        if iflip == 0 {
            fields.call_to = hashed;
            fields.call_de = plain;
        } else {
            fields.call_to = plain;
            fields.call_de = hashed;
        }
        match nrpt {
            1 => fields.extra.push_str("RRR"),
            2 => fields.extra.push_str("RR73"),
            3 => fields.extra.push_str("73"),
            _ => {}
        }
    } else {
        fields.call_to.push_str("CQ");
        fields.call_de = plain;
    }
    Ok(())
}

fn decode_free(payload: &[u8; 10]) -> TextBuf {
    let mut wide = unshift_telemetry(payload);
    let mut chars = [0u8; 13];
    for index in (0..13).rev() {
        let mut rem = 0u16;
        for slot in &mut wide {
            rem = (rem << 8) | u16::from(*slot);
            *slot = (rem / 42) as u8;
            rem %= 42;
        }
        chars[index] = charn(u32::from(rem), Alphabet::Full);
    }
    let mut out = TextBuf::new();
    out.push_bytes(trim_spaces(&chars));
    out
}

fn decode_telemetry_hex(payload: &[u8; 10]) -> TextBuf {
    let wide = unshift_telemetry(payload);
    let mut out = TextBuf::new();
    for byte in wide {
        out.push_byte(hex_digit(byte >> 4));
        out.push_byte(hex_digit(byte & 0x0F));
    }
    out
}

fn read_standard(payload: &[u8; 10]) -> (u32, u32, u8, u16, u8) {
    let n29a = (u32::from(payload[0]) << 21)
        | (u32::from(payload[1]) << 13)
        | (u32::from(payload[2]) << 5)
        | u32::from(payload[3] >> 3);
    let n29b = (u32::from(payload[3] & 0x07) << 26)
        | (u32::from(payload[4]) << 18)
        | (u32::from(payload[5]) << 10)
        | (u32::from(payload[6]) << 2)
        | u32::from(payload[7] >> 6);
    let ir = (payload[7] & 0x20) >> 5;
    let grid = (u16::from(payload[7] & 0x1F) << 10) | (u16::from(payload[8]) << 2) | u16::from(payload[9] >> 6);
    (n29a, n29b, ir, grid, i3(payload))
}

fn read_nonstd(payload: &[u8; 10]) -> (u16, u64, u8, u8, u8) {
    let n12 = (u16::from(payload[0]) << 4) | u16::from(payload[1] >> 4);
    let n58 = (u64::from(payload[1] & 0x0F) << 54)
        | (u64::from(payload[2]) << 46)
        | (u64::from(payload[3]) << 38)
        | (u64::from(payload[4]) << 30)
        | (u64::from(payload[5]) << 22)
        | (u64::from(payload[6]) << 14)
        | (u64::from(payload[7]) << 6)
        | u64::from(payload[8] >> 2);
    let iflip = (payload[8] >> 1) & 0x01;
    let nrpt = ((payload[8] & 0x01) << 1) | (payload[9] >> 7);
    let icq = (payload[9] >> 6) & 0x01;
    (n12, n58, iflip, nrpt, icq)
}

fn pack_standard(n29a: u32, n29b: u32, grid: u16, i3_bits: u8) -> [u8; 10] {
    let mut payload = [0u8; 10];
    payload[0] = (n29a >> 21) as u8;
    payload[1] = (n29a >> 13) as u8;
    payload[2] = (n29a >> 5) as u8;
    payload[3] = ((n29a << 3) as u8) | ((n29b >> 26) as u8);
    payload[4] = (n29b >> 18) as u8;
    payload[5] = (n29b >> 10) as u8;
    payload[6] = (n29b >> 2) as u8;
    payload[7] = ((n29b << 6) as u8) | ((u32::from(grid) >> 10) as u8);
    payload[8] = (u32::from(grid) >> 2) as u8;
    payload[9] = ((u32::from(grid) << 6) as u8) | (i3_bits << 3);
    payload
}

fn pack_nonstd(n12: u16, n58: u64, iflip: u8, nrpt: u8, icq: u8) -> [u8; 10] {
    let mut payload = [0u8; 10];
    payload[0] = (n12 >> 4) as u8;
    payload[1] = ((u32::from(n12) << 4) as u8) | ((n58 >> 54) as u8);
    payload[2] = (n58 >> 46) as u8;
    payload[3] = (n58 >> 38) as u8;
    payload[4] = (n58 >> 30) as u8;
    payload[5] = (n58 >> 22) as u8;
    payload[6] = (n58 >> 14) as u8;
    payload[7] = (n58 >> 6) as u8;
    payload[8] = ((n58 << 2) as u8) | (iflip << 1) | (nrpt >> 1);
    // `nrpt` is two bits. Bit 1 already went into `payload[8]`; bit 0 is the top bit of the last byte.
    payload[9] = ((nrpt & 0x01) << 7) | (icq << 6) | (4 << 3);
    payload
}

/// Left-shift a big-endian 9-byte value by one bit into the front of a 10-byte payload.
fn shift_telemetry(data: &[u8; 9]) -> [u8; 10] {
    let mut payload = [0u8; 10];
    let mut carry = 0u8;
    for index in (0..9).rev() {
        payload[index] = (data[index] << 1) | (carry >> 7);
        carry = data[index] & 0x80;
    }
    payload
}

fn unshift_telemetry(payload: &[u8; 10]) -> [u8; 9] {
    let mut data = [0u8; 9];
    let mut carry = 0u8;
    for index in 0..9 {
        data[index] = (carry << 7) | (payload[index] >> 1);
        carry = payload[index] & 0x01;
    }
    data
}

fn encode_telemetry_hex(text: &str) -> Option<[u8; 10]> {
    let bytes = text.as_bytes();
    if bytes.len() != 18 {
        return None;
    }
    let mut data = [0u8; 9];
    for index in 0..9 {
        let hi = hex_val(bytes[index * 2])?;
        let lo = hex_val(bytes[index * 2 + 1])?;
        data[index] = (hi << 4) | lo;
    }
    Some(encode_telemetry(&data))
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

fn hex_digit(nibble: u8) -> u8 {
    if nibble < 10 { b'0' + nibble } else { b'A' + (nibble - 10) }
}

fn is_cq(call: &str) -> bool {
    call == "CQ" || call.starts_with("CQ_") || call.starts_with("CQ ")
}

fn is_bracketed(call: &str) -> bool {
    let bytes = call.as_bytes();
    bytes.len() >= 2 && bytes[0] == b'<' && bytes[bytes.len() - 1] == b'>'
}

fn strip_brackets(call: &str) -> &str {
    if is_bracketed(call) { &call[1..call.len() - 1] } else { call }
}

/// A digit or a stroke. WSJT-X will not hash a plain word that has neither.
fn has_digit_or_slash(call: &str) -> bool {
    call.bytes().any(|c| c.is_ascii_digit() || c == b'/')
}

/// Type 4 / 22-bit hash candidate. `<>` is an explicit hash; otherwise the body needs a digit or `/`.
fn nonstd_call_ok(raw: &str) -> bool {
    let body = strip_brackets(raw);
    (3..=11).contains(&body.len()) && (is_bracketed(raw) || has_digit_or_slash(body))
}

/// `true` when `call` carries a slash that is not the `/R` or `/P` suffix. CQ cannot pair that
/// with a type 1 hash; it has to be a type 4 message.
fn nonstandard_slash(call: &str) -> bool {
    match call.find('/') {
        Some(pos) if pos >= 2 => {
            let rest = &call[pos..];
            rest != "/P" && rest != "/R"
        }
        _ => false,
    }
}

fn save_call(call: &str, hash: &mut dyn CallHash) -> Option<u32> {
    let n22 = hash22(call)?;
    hash.save(call, n22);
    Some(n22)
}

fn save_n12(call: &str, hash: &mut dyn CallHash) -> Option<u16> {
    save_call(call, hash).map(|n22| (n22 >> 10) as u16)
}

fn pack28(call: &str, hash: &mut dyn CallHash, ip: &mut u8, allow_hash: bool) -> Option<u32> {
    let explicit = is_bracketed(call);
    let call = strip_brackets(call);
    *ip = 0;
    if call == "DE" {
        return Some(0);
    }
    if call == "QRZ" {
        return Some(1);
    }
    if call == "CQ" {
        return Some(2);
    }
    if let Some(rest) = call.strip_prefix("CQ_").or_else(|| call.strip_prefix("CQ ")) {
        return pack_cq_rest(rest);
    }

    let mut length = call.len();
    if call.ends_with("/P") || call.ends_with("/R") {
        *ip = 1;
        length -= 2;
    }
    if let Some(n28) = pack_basecall(call, length) {
        save_call(call, hash)?;
        return Some(NTOKENS + MAX22 + n28);
    }
    // Plain words (`HELLO`) are not callsigns. A digit, `/`, or explicit `<>` is required.
    if allow_hash && (3..=11).contains(&call.len()) && (explicit || has_digit_or_slash(call)) {
        let n22 = save_call(call, hash)?;
        *ip = 0;
        return Some(NTOKENS + n22);
    }
    None
}

fn pack_cq_rest(rest: &str) -> Option<u32> {
    let bytes = rest.as_bytes();
    if bytes.len() == 3 && bytes.iter().all(u8::is_ascii_digit) {
        let n = u32::from(bytes[0] - b'0') * 100 + u32::from(bytes[1] - b'0') * 10 + u32::from(bytes[2] - b'0');
        return Some(n + 3);
    }
    if (1..=4).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_uppercase) {
        let mut nlet = 0u32;
        for &ch in bytes {
            nlet = nlet * 27 + u32::from(nchar(ch, Alphabet::Letters)?);
        }
        return Some(nlet + 1_003);
    }
    None
}

fn pack_basecall(call: &str, length: usize) -> Option<u32> {
    if length <= 2 || length > call.len() {
        return None;
    }
    let bytes = call.as_bytes();
    let mut c6 = [b' '; 6];
    if (5..=7).contains(&length) && call.starts_with("3DA0") {
        c6[0] = b'3';
        c6[1] = b'D';
        c6[2] = b'0';
        let n = length - 4;
        c6[3..3 + n].copy_from_slice(&bytes[4..4 + n]);
    } else if (3..=7).contains(&length) && bytes[0] == b'3' && bytes[1] == b'X' && bytes[2].is_ascii_alphabetic() {
        c6[0] = b'Q';
        let n = length - 2;
        c6[1..1 + n].copy_from_slice(&bytes[2..2 + n]);
    } else if length <= 6 && bytes[2].is_ascii_digit() {
        c6[..length].copy_from_slice(&bytes[..length]);
    } else if length <= 5 && bytes[1].is_ascii_digit() {
        c6[1..1 + length].copy_from_slice(&bytes[..length]);
    }

    let i0 = nchar(c6[0], Alphabet::AlphanumSpace)?;
    let i1 = nchar(c6[1], Alphabet::Alphanum)?;
    let i2 = nchar(c6[2], Alphabet::Numeric)?;
    let i3n = nchar(c6[3], Alphabet::Letters)?;
    let i4 = nchar(c6[4], Alphabet::Letters)?;
    let i5 = nchar(c6[5], Alphabet::Letters)?;
    let mut n = u32::from(i0);
    n = n * 36 + u32::from(i1);
    n = n * 10 + u32::from(i2);
    n = n * 27 + u32::from(i3n);
    n = n * 27 + u32::from(i4);
    n = n * 27 + u32::from(i5);
    Some(n)
}

fn unpack28(n28: u32, ip: u8, i3_bits: u8, hash: &mut dyn CallHash) -> Option<TextBuf> {
    if n28 < NTOKENS {
        return unpack_token(n28);
    }
    let n28 = n28 - NTOKENS;
    if n28 < MAX22 {
        let mut out = TextBuf::new();
        write_lookup(&mut out, hash, HashBits::Bits22, n28);
        return Some(out);
    }

    let mut n = n28 - MAX22;
    let mut raw = [0u8; 6];
    raw[5] = charn(n % 27, Alphabet::Letters);
    n /= 27;
    raw[4] = charn(n % 27, Alphabet::Letters);
    n /= 27;
    raw[3] = charn(n % 27, Alphabet::Letters);
    n /= 27;
    raw[2] = charn(n % 10, Alphabet::Numeric);
    n /= 10;
    raw[1] = charn(n % 36, Alphabet::Alphanum);
    n /= 36;
    raw[0] = charn(n % 37, Alphabet::AlphanumSpace);

    let mut out = TextBuf::new();
    if raw[0] == b'3' && raw[1] == b'D' && raw[2] == b'0' && raw[3] != b' ' {
        out.push_str("3DA0");
        out.push_bytes(trim_spaces(&raw[3..]));
    } else if raw[0] == b'Q' && raw[1].is_ascii_alphabetic() {
        out.push_str("3X");
        out.push_bytes(trim_spaces(&raw[1..]));
    } else {
        out.push_bytes(trim_spaces(&raw));
    }
    if out.len() < 3 {
        return None;
    }
    if ip != 0 {
        match i3_bits {
            1 => out.push_str("/R"),
            2 => out.push_str("/P"),
            _ => return None,
        }
    }
    save_call(out.as_str(), hash)?;
    Some(out)
}

fn unpack_token(n28: u32) -> Option<TextBuf> {
    let mut out = TextBuf::new();
    if n28 <= 2 {
        out.push_str(match n28 {
            0 => "DE",
            1 => "QRZ",
            _ => "CQ",
        });
        return Some(out);
    }
    if n28 <= CQ_NUM_MAX {
        out.push_str("CQ ");
        push_uint(&mut out, n28 - 3, 3);
        return Some(out);
    }
    if n28 <= CQ_ALPHA_MAX {
        let mut n = n28 - 1_003;
        let mut letters = [0u8; 4];
        for slot in letters.iter_mut().rev() {
            *slot = charn(u32::from((n % 27) as u16), Alphabet::Letters);
            n /= 27;
        }
        let trimmed = trim_spaces(&letters);
        out.push_str("CQ");
        if !trimmed.is_empty() {
            out.push_byte(b' ');
            out.push_bytes(trimmed);
        }
        return Some(out);
    }
    None
}

fn write_lookup(out: &mut TextBuf, hash: &dyn CallHash, bits: HashBits, value: u32) {
    let mut buf = [0u8; 11];
    match hash.lookup(bits, value, &mut buf) {
        Some(len) => {
            out.push_byte(b'<');
            out.push_bytes(&buf[..len]);
            out.push_byte(b'>');
        }
        None => out.push_str("<...>"),
    }
}

fn pack58(call: &str, hash: &mut dyn CallHash) -> Option<u64> {
    let call = strip_brackets(call);
    let mut n58 = 0u64;
    let mut bare = [0u8; 11];
    let mut len = 0usize;
    for &ch in call.as_bytes() {
        if ch == b'<' || ch == b'>' || len == 11 {
            break;
        }
        let code = nchar(ch, Alphabet::Slash)?;
        bare[len] = ch;
        len += 1;
        n58 = n58.wrapping_mul(38) + u64::from(code);
    }
    if len > 0 {
        let bare = core::str::from_utf8(&bare[..len]).ok()?;
        save_call(bare, hash)?;
    }
    Some(n58)
}

fn unpack58(mut n58: u64) -> TextBuf {
    let mut raw = [0u8; 11];
    for slot in raw.iter_mut().rev() {
        *slot = charn((n58 % 38) as u32, Alphabet::Slash);
        n58 /= 38;
    }
    let mut out = TextBuf::new();
    out.push_bytes(trim_spaces(&raw));
    out
}

fn packgrid(grid: &str) -> Result<u16, MessageError> {
    if grid.is_empty() {
        return Ok(MAXGRID4 + 1);
    }
    // These three are checked before the locator grammar. `RR99` is a real grid (32399);
    // `RR73` is not, it is the report sentinel `MAXGRID4 + 3`.
    if grid == "RRR" {
        return Ok(MAXGRID4 + 2);
    }
    if grid == "RR73" {
        return Ok(MAXGRID4 + 3);
    }
    if grid == "73" {
        return Ok(MAXGRID4 + 4);
    }
    if let Some(locator) = grid.strip_prefix("R ") {
        if is_grid4(locator) {
            return Ok(grid4_value(locator) | 0x8000);
        }
    }
    if is_grid4(grid) {
        return Ok(grid4_value(grid));
    }
    pack_report(grid).ok_or(MessageError::Grid)
}

fn unpackgrid(grid: u16, ir: u8, out: &mut TextBuf) {
    if grid <= MAXGRID4 {
        if ir > 0 {
            out.push_str("R ");
        }
        let mut n = u32::from(grid);
        let d1 = (n % 10) as u8;
        n /= 10;
        let d0 = (n % 10) as u8;
        n /= 10;
        let c1 = (n % 18) as u8;
        n /= 18;
        let c0 = (n % 18) as u8;
        out.push_byte(b'A' + c0);
        out.push_byte(b'A' + c1);
        out.push_byte(b'0' + d0);
        out.push_byte(b'0' + d1);
        return;
    }
    let irpt = i32::from(grid - MAXGRID4);
    match irpt {
        1 => {}
        2 => out.push_str("RRR"),
        3 => out.push_str("RR73"),
        4 => out.push_str("73"),
        _ => {
            if ir > 0 {
                out.push_byte(b'R');
            }
            push_report(out, irpt - 35);
        }
    }
}

fn is_grid4(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 4
        && (b'A'..=b'R').contains(&bytes[0])
        && (b'A'..=b'R').contains(&bytes[1])
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit()
}

fn grid4_value(grid: &str) -> u16 {
    let bytes = grid.as_bytes();
    let mut value = u16::from(bytes[0] - b'A');
    value = value * 18 + u16::from(bytes[1] - b'A');
    value = value * 10 + u16::from(bytes[2] - b'0');
    value = value * 10 + u16::from(bytes[3] - b'0');
    value
}

/// `+dd` / `-dd` / `R+dd` / `R-dd`, two digits, `dd` in −30..=+99.
fn pack_report(grid: &str) -> Option<u16> {
    let (roger, rest) = match grid.strip_prefix('R') {
        Some(rest) => (true, rest),
        None => (false, grid),
    };
    let (negative, digits) = if let Some(digits) = rest.strip_prefix('+') {
        (false, digits)
    } else {
        let digits = rest.strip_prefix('-')?;
        (true, digits)
    };
    let bytes = digits.as_bytes();
    if bytes.len() != 2 || !bytes[0].is_ascii_digit() || !bytes[1].is_ascii_digit() {
        return None;
    }
    let magnitude = i32::from(bytes[0] - b'0') * 10 + i32::from(bytes[1] - b'0');
    let dd = if negative { -magnitude } else { magnitude };
    if !(-30..=99).contains(&dd) {
        return None;
    }
    let irpt = u16::try_from(35 + dd).ok()?;
    let mut packed = MAXGRID4 + irpt;
    if roger {
        packed |= 0x8000;
    }
    Some(packed)
}

fn push_report(out: &mut TextBuf, dd: i32) {
    if dd < 0 {
        out.push_byte(b'-');
        push_uint(out, (-dd) as u32, 2);
    } else {
        out.push_byte(b'+');
        push_uint(out, dd as u32, 2);
    }
}

fn push_uint(out: &mut TextBuf, value: u32, width: usize) {
    let mut digits = [0u8; 10];
    let mut n = 0usize;
    let mut rest = value;
    if rest == 0 {
        digits[0] = b'0';
        n = 1;
    } else {
        while rest > 0 {
            digits[n] = b'0' + (rest % 10) as u8;
            n += 1;
            rest /= 10;
        }
    }
    let width = width.max(n);
    for _ in n..width {
        out.push_byte(b'0');
    }
    for index in (0..n).rev() {
        out.push_byte(digits[index]);
    }
}

fn trim_spaces(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|&c| c != b' ').unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|&c| c != b' ').map_or(start, |index| index + 1);
    &bytes[start..end]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Alphabet {
    /// ` 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ+-./?`
    Full,
    /// ` 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/`
    Slash,
    /// ` 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ`
    AlphanumSpace,
    /// ` ABCDEFGHIJKLMNOPQRSTUVWXYZ`
    Letters,
    /// `0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ`
    Alphanum,
    /// `0123456789`
    Numeric,
}

fn nchar(c: u8, table: Alphabet) -> Option<u8> {
    let mut n = 0u8;
    if table != Alphabet::Alphanum && table != Alphabet::Numeric {
        if c == b' ' {
            return Some(0);
        }
        n += 1;
    }
    if table != Alphabet::Letters {
        if c.is_ascii_digit() {
            return Some(n + (c - b'0'));
        }
        n += 10;
    }
    if table != Alphabet::Numeric && c.is_ascii_uppercase() {
        return Some(n + (c - b'A'));
    }
    if table != Alphabet::Numeric {
        n += 26;
    }
    match table {
        Alphabet::Full => match c {
            b'+' => Some(n),
            b'-' => Some(n + 1),
            b'.' => Some(n + 2),
            b'/' => Some(n + 3),
            b'?' => Some(n + 4),
            _ => None,
        },
        Alphabet::Slash if c == b'/' => Some(n),
        _ => None,
    }
}

fn charn(mut c: u32, table: Alphabet) -> u8 {
    if table != Alphabet::Alphanum && table != Alphabet::Numeric {
        if c == 0 {
            return b' ';
        }
        c -= 1;
    }
    if table != Alphabet::Letters {
        if c < 10 {
            return b'0' + c as u8;
        }
        c -= 10;
    }
    if table != Alphabet::Numeric {
        if c < 26 {
            return b'A' + c as u8;
        }
        c -= 26;
    }
    match table {
        Alphabet::Full if c < 5 => b"+-./?"[c as usize],
        Alphabet::Slash if c == 0 => b'/',
        _ => b'_',
    }
}

struct Token {
    buf: [u8; 20],
    len: u8,
}

impl Token {
    const fn new() -> Self {
        Self { buf: [0; 20], len: 0 }
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..usize::from(self.len)]).unwrap_or_default()
    }

    fn write(&mut self, bytes: &[u8]) {
        self.buf[..bytes.len()].copy_from_slice(bytes);
        self.len = bytes.len() as u8;
    }

    fn set_call(&mut self, text: &str) -> bool {
        let n = text.len();
        if n == 0 || n > 13 {
            return false;
        }
        self.write(text.as_bytes());
        true
    }

    fn set_extra(&mut self, text: &str) -> bool {
        if text.len() > 19 {
            return false;
        }
        self.write(text.as_bytes());
        true
    }

    fn set_cq(&mut self, modifier: &str) -> bool {
        let n = 3 + modifier.len();
        if n > self.buf.len() {
            return false;
        }
        self.buf[0] = b'C';
        self.buf[1] = b'Q';
        self.buf[2] = b'_';
        self.buf[3..n].copy_from_slice(modifier.as_bytes());
        self.len = n as u8;
        true
    }

    fn set_roger_grid(&mut self, locator: &str) -> bool {
        if locator.len() != 4 {
            return false;
        }
        self.buf[0] = b'R';
        self.buf[1] = b' ';
        self.buf[2..6].copy_from_slice(locator.as_bytes());
        self.len = 6;
        true
    }
}

struct Fields {
    to: Token,
    de: Token,
    extra: Token,
}

impl Fields {
    fn to(&self) -> &str {
        self.to.as_str()
    }
    fn de(&self) -> &str {
        self.de.as_str()
    }
    fn extra(&self) -> &str {
        self.extra.as_str()
    }
}

fn is_cq_modifier(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() == 3 && bytes.iter().all(u8::is_ascii_digit) {
        return true;
    }
    (1..=4).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_uppercase)
}

/// Split `text` into the three structured fields, accounting for every token.
///
/// `"CQ DX K1ABC FN42"` becomes `CQ_DX`, `K1ABC`, `FN42`. `"K1ABC W2XYZ R FN42"` keeps
/// `"R FN42"` as one field. Anything left over (a fourth word that is not one of those) is not a
/// structured message.
fn split_fields(text: &str) -> Option<Fields> {
    let mut tok = [""; 6];
    let mut n = 0usize;
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        if trimmed.is_empty() {
            break;
        }
        if n == tok.len() {
            return None;
        }
        let end = trimmed.find(' ').unwrap_or(trimmed.len());
        let word = &trimmed[..end];
        if word.len() > 19 {
            return None;
        }
        tok[n] = word;
        n += 1;
        rest = &trimmed[end..];
    }
    if n == 0 {
        return None;
    }

    let mut roger = false;
    if n >= 2 && tok[n - 2] == "R" && is_grid4(tok[n - 1]) {
        roger = true;
        n -= 2;
    }
    let locator = if roger { tok[n + 1] } else { "" };

    if n >= 3 && tok[0] == "CQ" && is_cq_modifier(tok[1]) {
        if n > 4 || (n == 4 && roger) {
            return None;
        }
        let mut fields = Fields { to: Token::new(), de: Token::new(), extra: Token::new() };
        if !fields.to.set_cq(tok[1]) || !fields.de.set_call(tok[2]) {
            return None;
        }
        if roger {
            if !fields.extra.set_roger_grid(locator) {
                return None;
            }
        } else if n == 4 && !fields.extra.set_extra(tok[3]) {
            return None;
        }
        return Some(fields);
    }

    if roger {
        if n != 2 {
            return None;
        }
        let mut fields = Fields { to: Token::new(), de: Token::new(), extra: Token::new() };
        if !fields.to.set_call(tok[0]) || !fields.de.set_call(tok[1]) || !fields.extra.set_roger_grid(locator) {
            return None;
        }
        return Some(fields);
    }

    if !(2..=3).contains(&n) {
        return None;
    }
    let mut fields = Fields { to: Token::new(), de: Token::new(), extra: Token::new() };
    if !fields.to.set_call(tok[0]) || !fields.de.set_call(tok[1]) {
        return None;
    }
    if n == 3 && !fields.extra.set_extra(tok[2]) {
        return None;
    }
    Some(fields)
}
