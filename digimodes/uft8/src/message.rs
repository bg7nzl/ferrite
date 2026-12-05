//! 77-bit FT8 message text, standard type 1 only.
//!
//! `CQ`, `CQ DX` and the other directed CQ tokens, plain calls, grids, reports, `R GRID` and the
//! `RRR` / `RR73` / `73` sentinels pack and unpack bit-for-bit with WSJT-X / ft8_lib. Every other
//! `i3`/`n3` family is recognised and rejected; `/R`, `/P` and hashed calls are not encodable.
//!
//! - `"CQ DX R6WA LN32"` is the same message as `"CQ_DX R6WA LN32"`. Unpack always writes the space.
//! - `"R FN42"` is a rogered grid (`ir = 1` plus the 15-bit locator), which `unpackgrid` already emits.
//! - Reports must be `+dd`/`-dd`/`R+dd`/`R-dd` with `dd` in −30..=+99, so `35 + dd` stays at least 5
//!   and never collides with the blank / `RRR` / `RR73` / `73` sentinels. `RR73` is that sentinel;
//!   `RR99` is still a grid (32399).

use core::fmt;
use core::ops::Deref;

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
    /// The locator or report is not a form this layer packs, or the report is outside −30..=+99.
    Grid,
    /// The text is not a supported standard message.
    Type,
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CallTo => "first callsign rejected",
            Self::CallDe => "second callsign rejected",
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
    /// `i3 = 1`.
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
        1 => MessageType::Standard,
        3 => MessageType::ArrlRtty,
        4 => MessageType::NonstdCall,
        5 => MessageType::Wwrof,
        _ => MessageType::Unknown,
    }
}

/// Pack `text` into 77 bits of a standard type 1 message.
///
/// `"CQ DX K1ABC FN42"` is packed as the single token `CQ_DX`. Anything that is not a standard
/// call / CQ token / locator / report / sentinel is rejected.
pub fn encode_message(text: &str) -> Result<[u8; 10], MessageError> {
    encode_message_dyn(text)
}

fn encode_message_dyn(text: &str) -> Result<[u8; 10], MessageError> {
    if let Some(fields) = split_fields(text) {
        if let Ok(payload) = encode_std_dyn(fields.to(), fields.de(), fields.extra()) {
            return Ok(payload);
        }
    }
    Err(MessageError::Type)
}

/// Pack a standard type 1 message.
///
/// `call_to` may be `DE`, `QRZ`, `CQ`, `CQ_nnn` / `CQ nnn`, `CQ_AAAA` / `CQ AAAA`, or a standard
/// call. `extra` is a locator, `"R "` + locator, a report, `RRR`, `RR73`, `73`, or empty. `/R`,
/// `/P`, hashed and nonstandard calls are rejected.
pub fn encode_std(call_to: &str, call_de: &str, extra: &str) -> Result<[u8; 10], MessageError> {
    encode_std_dyn(call_to, call_de, extra)
}

fn encode_std_dyn(call_to: &str, call_de: &str, extra: &str) -> Result<[u8; 10], MessageError> {
    let n28a = pack28(call_to).ok_or(MessageError::CallTo)?;
    let n28b = pack28(call_de).ok_or(MessageError::CallDe)?;
    let grid = packgrid(extra)?;
    Ok(pack_standard(n28a << 1, n28b << 1, grid))
}

/// Unpack `payload` into one line of text.
pub fn decode_message(payload: &[u8; 10]) -> Result<TextBuf, MessageError> {
    decode_message_dyn(payload)
}

fn decode_message_dyn(payload: &[u8; 10]) -> Result<TextBuf, MessageError> {
    let fields = decode_fields_dyn(payload)?;
    Ok(join_fields(&fields.call_to, &fields.call_de, &fields.extra))
}

/// Unpack `payload` into call / locator fields.
pub fn decode_fields(payload: &[u8; 10]) -> Result<DecodedFields, MessageError> {
    decode_fields_dyn(payload)
}

fn decode_fields_dyn(payload: &[u8; 10]) -> Result<DecodedFields, MessageError> {
    let kind = message_type(payload);
    let mut fields = DecodedFields {
        call_to: TextBuf::new(),
        call_de: TextBuf::new(),
        extra: TextBuf::new(),
        msg_type: kind,
    };
    match kind {
        MessageType::Standard => decode_std(payload, &mut fields)?,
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

fn decode_std(payload: &[u8; 10], fields: &mut DecodedFields) -> Result<(), MessageError> {
    let (n29a, n29b, ir, grid) = read_standard(payload);
    // The low bit of each 29-bit call field is the `/R` or `/P` suffix marker. This build only
    // speaks plain standard calls, so a marked message is not ours to decode.
    if n29a & 1 != 0 || n29b & 1 != 0 {
        return Err(MessageError::Type);
    }
    fields.call_to = unpack28(n29a >> 1).ok_or(MessageError::CallTo)?;
    fields.call_de = unpack28(n29b >> 1).ok_or(MessageError::CallDe)?;
    unpackgrid(grid, ir, &mut fields.extra);
    Ok(())
}

fn read_standard(payload: &[u8; 10]) -> (u32, u32, u8, u16) {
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
    (n29a, n29b, ir, grid)
}

fn pack_standard(n29a: u32, n29b: u32, grid: u16) -> [u8; 10] {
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
    payload[9] = ((u32::from(grid) << 6) as u8) | (1 << 3);
    payload
}

fn pack28(call: &str) -> Option<u32> {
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
    let n28 = pack_basecall(call, call.len())?;
    Some(NTOKENS + MAX22 + n28)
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

fn unpack28(n28: u32) -> Option<TextBuf> {
    if n28 < NTOKENS {
        return unpack_token(n28);
    }
    let n28 = n28 - NTOKENS;
    if n28 < MAX22 {
        // A 22-bit hashed call: this build only speaks standard type 1.
        return None;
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
    None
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
    let _ = c;
    b'_'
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
