//! Stateless-core FT8 QSO engine (`no_std`, zero-allocation Rust port of `bg7nzl/ft8d` `src/qso.cpp`).
//!
//! `ft8d` is the single source of truth for reply generation, `OFF`/`RES`/`FULL`/`PRE` Auto levels,
//! `GRID_DIST_SNR` selection, 12-TX CQ budget, TX-text soft/hard backoff, single-target sticky retry
//! (`STICKY_RETRY_MAX = 5`), and `decide != commit` ledger/completion tracking.
//!
//! Static RAM adaptations for BT9000 (96 KB SRAM, no heap):
//! - `peers`: 16 MRU entries (same eviction priority as `ft8d`: never evicts in-progress QSOs).
//! - `blacklist`: 16 entries keyed by FNV-1a `u32` hash of uppercased TX text.
//! - `tx2_confirm` is omitted (matches `ft8d` default `TX2CONFIRM OFF`).
//! - `auto_mode` is fixed to `GRID_DIST_SNR` (the 6-stage cascade).
//!
//! Experimental. The settings row shows `Stateless (Exp)`. These are known gaps; leave them until
//! they are fixed on purpose:
//!
//! - A click clears Auto, CQ, the target and `pending_tx` before [`StatelessEngine::on_user_message`].
//!   An own echo or other line that produces no reply still leaves that state cleared, and the only
//!   toast is `Invalid message`.
//! - Manual sticky spends `sticky_count` when the retry is decided. A Radio miss abandons the frame
//!   and does not give the count back, so five misses can end the contact with nothing on the air.
//!   An App-side refusal does roll it back.
//! - PTT leaves CQ on across an automatic reply (`cq_needs_rearm`). The next slot-end with no sentence
//!   refills the 12 CQ budget and queues one CQ. ft8d does the same, and the other station's next line
//!   replaces that CQ before it transmits. On RS-44 the line often never reaches the decision (it is
//!   attributed to the transmit slot, or its sub-dial is unknown or not the current one), so the CQ
//!   goes out. A click does turn CQ off.
//! - Manual mode ignores a target's line when its slot parity is not the parity of the clicked row, and
//!   keeps repeating the previous sentence. Auto has no parity gate, so a slot-end that follows our own
//!   transmit can answer whoever was heard while we were transmitting and then key on the partner's slot.
//! - Auto treats a call worked on terrestrial 70 cm as worked on RS-44, and the other way around. Both
//!   dials share `band_id` 70, and a worked call skips a CQ (`order <= 2`).

use crate::freq::Freq10;
use crate::msg::FtxProto;

/// Maximum manual sticky retries before stopping.
pub const STICKY_RETRY_MAX: u8 = 5;
/// Unanswered CQ TX budget (`12 × 30 s = 6 min`).
pub const CQ_MAX_REPEATS: u8 = 12;
/// Auto initiate soft cap (always send before this count) and hard cap (stop at this count).
pub const AUTO_TX_TEXT_SOFT_MAX: u8 = 3;
pub const AUTO_TX_TEXT_HARD_MAX: u8 = 10;
/// Clamped SNR report range (matches `ft8d` `SNR_REPORT_MIN..=SNR_REPORT_MAX`).
pub const SNR_REPORT_MIN: i8 = -30;
pub const SNR_REPORT_MAX: i8 = 30;
/// Legal TX audio offset range, inclusive (matches `ft8d` `FT8D_TX_DELTA_MIN_HZ..=MAX_HZ`).
pub const TX_DELTA_MIN_HZ: u16 = 100;
pub const TX_DELTA_MAX_HZ: u16 = 2600;
/// Sentinel for an absent RST value in [`FtxQso`] (6-bit two's complement; `-31` = no RST).
pub const NO_RST: i8 = -31;

pub const PEERS_CAP: usize = 12;
pub const BLACKLIST_CAP: usize = 12;
pub const CALL_CAP: usize = 12;
/// How many QSO records the flash log holds (`FTX_QSO`: 4 sectors × 63).
pub const LOG_CAP: usize = 252;
/// One QSO as the link carries it (`what::FTX_QSO`): the same 64-byte layout as a flash record, with
/// the sequence/magic bytes (`0..6`) and CRC (`62..64`) erased (`0xFF`) and ignored on read.
pub const LINK_LEN: usize = 64;
/// FT8 settings as the link carries them (`what::FT8_CFG`): grid(6) + tx_hz(u16 LE) + hold_tx(u8) + power(u8) +
/// shape(u8).
pub const CFG_LINK_LEN: usize = 11;
/// [`CFG_LINK_LEN`] before the shaping byte. A record this long is still read, with FSK for the shaping.
pub const CFG_LINK_LEN_OLD: usize = 10;
pub const MSG_CAP: usize = 28;

/// Where an FTX contact takes place, as stored in the settings and QSO records: 0 terrestrial, 1 satellite.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FtxProp {
    Terrestrial = 0,
    Satellite = 1,
}

impl FtxProp {
    /// The stored byte as a propagation mode; anything but 1 is Terrestrial, the default, so a damaged value
    /// cannot change it.
    pub const fn from_byte(b: u8) -> Self {
        if b == 1 {
            Self::Satellite
        } else {
            Self::Terrestrial
        }
    }

    /// The stored byte.
    pub const fn byte(self) -> u8 {
        self as u8
    }
}

/// One satellite's 5-bit sub-form identity in QSO records.
///
/// The table is stable and append-only: add a new satellite at the tail, and never reuse or reorder an
/// existing `value` — otherwise historical records would be relabelled to a different satellite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submode {
    pub value: u8,
    pub name: &'static str,
    pub norad: u32,
}

/// Stable satellite identity table for the QSO record's 5-bit sub-form field. Append-only (see [`Submode`]).
pub const SUBMODES: &[Submode] = &[Submode { value: 1, name: "RS-44", norad: 44_909 }];

/// The 5-bit sub-form value for a satellite NORAD id, or 0 when the satellite is not in [`SUBMODES`].
pub fn submode_of_norad(norad: u32) -> u8 {
    SUBMODES.iter().find(|s| s.norad == norad).map_or(0, |s| s.value)
}

/// The satellite name for a 5-bit sub-form value; `None` for 0 (none) and values not in [`SUBMODES`].
pub fn submode_name(value: u8) -> Option<&'static str> {
    if value == 0 {
        return None;
    }
    SUBMODES.iter().find(|s| s.value == value).map(|s| s.name)
}

/// Fixed-capacity ASCII string (zero-padded).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StrBuf<const N: usize> {
    pub b: [u8; N],
    pub len: u8,
}

impl<const N: usize> StrBuf<N> {
    pub const EMPTY: Self = Self { b: [0; N], len: 0 };

    pub fn from_bytes(s: &[u8]) -> Self {
        let mut out = Self::EMPTY;
        let n = s.len().min(N);
        out.b[..n].copy_from_slice(&s[..n]);
        out.len = n as u8;
        out
    }

    pub fn from_upper(s: &[u8]) -> Self {
        let mut out = Self::EMPTY;
        let n = s.len().min(N);
        for (dst, &src) in out.b[..n].iter_mut().zip(&s[..n]) {
            *dst = src.to_ascii_uppercase();
        }
        out.len = n as u8;
        out
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.b[..self.len as usize]
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn push_byte(&mut self, c: u8) {
        if (self.len as usize) < N {
            self.b[self.len as usize] = c;
            self.len += 1;
        }
    }

    pub fn push_bytes(&mut self, s: &[u8]) {
        for &c in s {
            self.push_byte(c);
        }
    }

    pub fn push_snr(&mut self, snr: i8) {
        let s = clamp_snr(snr);
        self.push_byte(if s < 0 { b'-' } else { b'+' });
        let a = s.unsigned_abs();
        self.push_byte(b'0' + a / 10);
        self.push_byte(b'0' + a % 10);
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }
}

impl<const N: usize> Default for StrBuf<N> {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Decoded FT8 message classification (mirrors `ftx_msg_type_t`, ordered by QSO depth).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum MsgType {
    Cq = 0,
    Grid = 1,
    Report = 2,
    RReport = 3,
    RGrid = 4,
    Rr73 = 5,
    Msg73 = 6,
    Other = 7,
}

impl MsgType {
    /// Corresponding Tx1..Tx6 stage for this message type, if any.
    pub const fn stage(self) -> u8 {
        match self {
            MsgType::Cq => 1,
            MsgType::Grid => 2,
            MsgType::Report => 3,
            MsgType::RReport | MsgType::RGrid => 4,
            MsgType::Rr73 => 5,
            MsgType::Msg73 => 6,
            MsgType::Other => 0,
        }
    }
}

/// Auto QSO level (mirrors `ftx_qso_auto_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AutoLevel {
    #[default]
    Off = 0,
    Res = 1,
    Full = 2,
    Pre = 3,
}

impl AutoLevel {
    pub const fn next(self) -> Self {
        match self {
            AutoLevel::Off => AutoLevel::Res,
            AutoLevel::Res => AutoLevel::Full,
            AutoLevel::Full => AutoLevel::Pre,
            AutoLevel::Pre => AutoLevel::Off,
        }
    }

    pub const fn short(self) -> &'static str {
        match self {
            AutoLevel::Off => "OFF",
            AutoLevel::Res => "RES",
            AutoLevel::Full => "FULL",
            AutoLevel::Pre => "PRE",
        }
    }
}

/// CQ slot parity state (mirrors `ft8d_cq_state_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CqState {
    #[default]
    Off = 0,
    Even = 1,
    Odd = 2,
}

impl CqState {
    pub const fn odd(self) -> bool {
        matches!(self, CqState::Odd)
    }
}

/// Parsed metadata of one decoded FT8 line (mirrors `ftx_msg_meta_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsgMeta {
    pub kind: MsgType,
    pub call_de: StrBuf<CALL_CAP>,
    pub grid: [u8; 4],
    pub has_grid: bool,
    pub cq_mod: StrBuf<8>,
    pub local_snr: i8,
    pub remote_snr: i8,
    pub to_me: bool,
    pub freq_hz: u16,
}

impl MsgMeta {
    pub const EMPTY: Self = Self {
        kind: MsgType::Other,
        call_de: StrBuf::EMPTY,
        grid: [0; 4],
        has_grid: false,
        cq_mod: StrBuf::EMPTY,
        local_snr: 0,
        remote_snr: 0,
        to_me: false,
        freq_hz: 0,
    };

    pub fn grid_slice(&self) -> &[u8] {
        if self.has_grid { &self.grid } else { &[] }
    }
}

/// Input context for engine calls (mirrors `ftx_qso_context_t`).
#[derive(Clone, Copy, Debug)]
pub struct QsoCtx<'a> {
    pub local_call: &'a [u8],
    pub local_grid4: Option<[u8; 4]>,
    pub auto_level: AutoLevel,
    /// Current UTC wall clock in Unix seconds.
    pub now: u32,
    /// Start of the decoded RX slot in Unix seconds (0 if none).
    pub rx_slot_start: u32,
    /// Receiver carrier at the time of this exchange, in Hz.
    pub rx_carrier_hz: u32,
    /// TX audio offset last used for this exchange, in Hz (`0` before any frame).
    pub tx_offset_hz: u16,
    /// Protocol of this exchange (FT8 or FT4).
    pub proto: FtxProto,
    /// Propagation mode of this exchange.
    pub prop: FtxProp,
    /// Satellite sub-form value (`0` for ground or an unregistered satellite).
    pub submode: u8,
}

/// One decoded RX message fed into `on_decoded_messages` (mirrors `ftx_decoded_msg_t`).
#[derive(Clone, Copy, Debug)]
pub struct DecodedMsg<'a> {
    pub text: &'a [u8],
    pub snr: i8,
    pub freq_hz: u16,
    pub time_sec: i8,
    pub odd: bool,
    pub worked: bool,
    pub grid_worked: bool,
}

impl core::hash::Hash for FtxProto {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        core::hash::Hash::hash(&(*self as u8), state);
    }
}

/// Persistent QSO record (64 B in SPI flash and over the link).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FtxQso {
    pub start_time: u32,
    /// `0` = no end time yet (`end_delta` is the `0xFFF` sentinel on the wire).
    pub end_time: u32,
    pub my_call: StrBuf<CALL_CAP>,
    pub peer_call: StrBuf<CALL_CAP>,
    /// Last Tx1..Tx6 stage reached (`0` = empty, `1..=6` = Tx1..Tx6).
    pub stage: u8,
    /// `true` = confirmed/completed QSO (counts as `worked`); `false` = unfinished.
    pub complete: bool,
    pub rst_sent: i8,
    pub rst_rcvd: i8,
    pub my_grid: [u8; 4],
    pub peer_grid: [u8; 4],
    /// Actual transmitted carrier at the completed frame's start, Hz (`0` = no TX frame yet).
    pub tx_freq_hz: u32,
    /// Transmitted audio offset, Hz (`0` = none yet).
    pub tx_offset_hz: u16,
    /// Receiver carrier actually tuned when the record was written, Hz (`0` = none).
    pub rx_carrier_hz: u32,
    /// Heard audio offset of the peer's row, Hz (`0` = none yet).
    pub rx_offset_hz: u16,
    pub proto: FtxProto,
    pub prop: FtxProp,
    /// Stable 5-bit satellite sub-form value (`0` = ground or an unregistered satellite).
    pub submode: u8,
}

/// Bytes of the packed field area (`start` through `submode`), at offsets `6..54` of a record.
pub const FIELD_LEN: usize = 49;
/// Bytes in a flash or link QSO record.
pub const REC_LEN: usize = 64;
const FIELD_OFF: usize = 6;

fn put_bits(out: &mut [u8; FIELD_LEN], bit: usize, value: u32, width: usize) {
    for i in 0..width {
        let b = bit + i;
        let one = (value >> (width - 1 - i)) & 1 != 0;
        let byte = b / 8;
        let mask = 1u8 << (7 - (b % 8));
        if one {
            out[byte] |= mask;
        } else {
            out[byte] &= !mask;
        }
    }
}

fn get_bits(field: &[u8; FIELD_LEN], bit: usize, width: usize) -> u32 {
    let mut v = 0u32;
    for i in 0..width {
        let b = bit + i;
        let one = (field[b / 8] >> (7 - (b % 8))) & 1;
        v = (v << 1) | u32::from(one);
    }
    v
}

fn put_call(out: &mut [u8; FIELD_LEN], bit: usize, call: &StrBuf<CALL_CAP>) {
    for i in 0..CALL_CAP {
        let c = call.as_bytes().get(i).copied().unwrap_or(0);
        put_bits(out, bit + i * 8, u32::from(c), 8);
    }
}

fn call_ok(call: &[u8]) -> bool {
    !call.is_empty() && call.iter().all(|&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'/')
}

fn get_call(field: &[u8; FIELD_LEN], bit: usize) -> Option<StrBuf<CALL_CAP>> {
    let mut b = [0u8; CALL_CAP];
    for (i, dst) in b.iter_mut().enumerate() {
        *dst = get_bits(field, bit + i * 8, 8) as u8;
    }
    let n = b.iter().position(|&c| c == 0).unwrap_or(CALL_CAP);
    let ok = call_ok(&b[..n]) && b[n..].iter().all(|&c| c == 0);
    ok.then(|| StrBuf::from_bytes(&b[..n]))
}

/// Maidenhead grid to its 16-bit index; `[0; 4]` encodes as the empty sentinel `0xFFFF`.
fn grid_to_index(g: [u8; 4]) -> Option<u16> {
    if g == [0; 4] {
        return Some(0xFFFF);
    }
    let c0 = g[0].checked_sub(b'A').filter(|&v| v < 18)?;
    let c1 = g[1].checked_sub(b'A').filter(|&v| v < 18)?;
    let c2 = g[2].checked_sub(b'0').filter(|&v| v < 10)?;
    let c3 = g[3].checked_sub(b'0').filter(|&v| v < 10)?;
    let v = (u32::from(c0) * 18 + u32::from(c1)) * 100 + u32::from(c2) * 10 + u32::from(c3);
    Some(v as u16)
}

/// A 16-bit grid index back to its 4 characters; `0xFFFF` is `[0; 4]`, `32400..=0xFFFE` is invalid.
fn grid_from_index(v: u16) -> Option<[u8; 4]> {
    if v == 0xFFFF {
        return Some([0; 4]);
    }
    if v >= 32_400 {
        return None;
    }
    let v = u32::from(v);
    let c0 = (v / 100) / 18;
    let c1 = (v / 100) % 18;
    let c2 = (v / 10) % 10;
    let c3 = v % 10;
    Some([b'A' + c0 as u8, b'A' + c1 as u8, b'0' + c2 as u8, b'0' + c3 as u8])
}

fn rst_ok(v: i8) -> bool {
    v == NO_RST || (SNR_REPORT_MIN..=SNR_REPORT_MAX).contains(&v)
}

fn rst_to_bits(v: i8) -> u32 {
    u32::from(v as u8) & 0x3F
}

fn rst_from_bits(raw: u32) -> Option<i8> {
    let v = if raw & 0x20 != 0 { raw as i8 - 64 } else { raw as i8 };
    rst_ok(v).then_some(v)
}

fn offset_ok(v: u16) -> bool {
    v == 0 || (TX_DELTA_MIN_HZ..=TX_DELTA_MAX_HZ).contains(&v)
}

/// Clamp an RST to the stored range; [`NO_RST`] stays the sentinel.
pub const fn clamp_rst(v: i8) -> i8 {
    if v == NO_RST {
        NO_RST
    } else {
        clamp_snr(v)
    }
}

/// Clamp an RX audio offset to the stored range; `0` (none) stays `0`.
pub const fn clamp_offset_hz(v: u16) -> u16 {
    if v == 0 {
        0
    } else if v < TX_DELTA_MIN_HZ {
        TX_DELTA_MIN_HZ
    } else if v > TX_DELTA_MAX_HZ {
        TX_DELTA_MAX_HZ
    } else {
        v
    }
}

/// Whether [`FtxQso`] is one the record layout can store and [`decode_record`] accepts.
pub fn record_ok(q: &FtxQso) -> bool {
    q.start_time != 0
        && call_ok(q.my_call.as_bytes())
        && call_ok(q.peer_call.as_bytes())
        && q.stage <= 6
        && rst_ok(q.rst_sent)
        && rst_ok(q.rst_rcvd)
        && grid_to_index(q.my_grid).is_some()
        && grid_to_index(q.peer_grid).is_some()
        && offset_ok(q.tx_offset_hz)
        && offset_ok(q.rx_offset_hz)
        && (q.proto as u8) <= 1
        && q.prop.byte() <= 1
        && q.submode <= 31
        && !(q.prop == FtxProp::Terrestrial && q.submode != 0)
}

/// Encode one QSO into the 64-byte record layout (MSB-first bit packing in bytes `6..54`; every other
/// byte is `0xFF`). Flash adds the sequence/magic/CRC framing on top of this.
///
/// `None` when [`record_ok`] rejects a field: the record must read back as the same value.
pub fn encode_record(q: &FtxQso) -> Option<[u8; REC_LEN]> {
    if !record_ok(q) {
        return None;
    }
    let mut out = [0xFFu8; REC_LEN];
    let mut f = [0u8; FIELD_LEN];
    put_bits(&mut f, 0, q.start_time, 32);
    let end_delta = if q.end_time == 0 || q.end_time < q.start_time {
        0xFFF
    } else {
        (q.end_time - q.start_time).min(4094)
    };
    put_bits(&mut f, 32, end_delta, 12);
    put_call(&mut f, 44, &q.my_call);
    put_call(&mut f, 140, &q.peer_call);
    put_bits(&mut f, 236, u32::from(q.stage & 0x0F), 4);
    put_bits(&mut f, 240, u32::from(q.complete), 1);
    put_bits(&mut f, 241, rst_to_bits(q.rst_sent), 6);
    put_bits(&mut f, 247, rst_to_bits(q.rst_rcvd), 6);
    put_bits(&mut f, 253, u32::from(grid_to_index(q.my_grid)?), 16);
    put_bits(&mut f, 269, u32::from(grid_to_index(q.peer_grid)?), 16);
    put_bits(&mut f, 285, q.tx_freq_hz, 32);
    put_bits(&mut f, 317, u32::from(q.tx_offset_hz), 16);
    put_bits(&mut f, 333, q.rx_carrier_hz, 32);
    put_bits(&mut f, 365, u32::from(q.rx_offset_hz), 16);
    put_bits(&mut f, 381, u32::from(q.proto as u8), 3);
    put_bits(&mut f, 384, u32::from(q.prop.byte()), 3);
    put_bits(&mut f, 387, u32::from(q.submode & 0x1F), 5);
    out[FIELD_OFF..FIELD_OFF + FIELD_LEN].copy_from_slice(&f);
    Some(out)
}

/// Decode the field area (`6..54`) of a 64-byte record; bytes `0..6`, `54..64` are ignored. Any invalid
/// field value rejects the whole record.
pub fn decode_record(b: &[u8; REC_LEN]) -> Option<FtxQso> {
    let mut f = [0u8; FIELD_LEN];
    f.copy_from_slice(&b[FIELD_OFF..FIELD_OFF + FIELD_LEN]);
    let start = get_bits(&f, 0, 32);
    if start == 0 {
        return None;
    }
    let delta = get_bits(&f, 32, 12);
    let end_time = if delta == 0xFFF { 0 } else { start.saturating_add(delta) };
    let my_call = get_call(&f, 44)?;
    let peer_call = get_call(&f, 140)?;
    let stage = get_bits(&f, 236, 4) as u8;
    if stage > 6 {
        return None;
    }
    let complete = get_bits(&f, 240, 1) != 0;
    let rst_sent = rst_from_bits(get_bits(&f, 241, 6))?;
    let rst_rcvd = rst_from_bits(get_bits(&f, 247, 6))?;
    let my_grid = grid_from_index(get_bits(&f, 253, 16) as u16)?;
    let peer_grid = grid_from_index(get_bits(&f, 269, 16) as u16)?;
    let tx_freq_hz = get_bits(&f, 285, 32);
    let tx_offset_hz = get_bits(&f, 317, 16) as u16;
    let rx_carrier_hz = get_bits(&f, 333, 32);
    let rx_offset_hz = get_bits(&f, 365, 16) as u16;
    if !offset_ok(tx_offset_hz) || !offset_ok(rx_offset_hz) {
        return None;
    }
    let proto_b = get_bits(&f, 381, 3);
    if proto_b > 1 {
        return None;
    }
    let prop_b = get_bits(&f, 384, 3);
    if prop_b > 1 {
        return None;
    }
    let prop = FtxProp::from_byte(prop_b as u8);
    let submode = get_bits(&f, 387, 5) as u8;
    if prop == FtxProp::Terrestrial && submode != 0 {
        return None;
    }
    Some(FtxQso {
        start_time: start,
        end_time,
        my_call,
        peer_call,
        stage,
        complete,
        rst_sent,
        rst_rcvd,
        my_grid,
        peer_grid,
        tx_freq_hz,
        tx_offset_hz,
        rx_carrier_hz,
        rx_offset_hz,
        proto: FtxProto::from_byte(proto_b as u8),
        prop,
        submode,
    })
}

/// The link record (`LINK_LEN` bytes): the shared 64-byte field layout, with sequence/magic/CRC bytes
/// erased (`0xFF`) and not checked on read. `None` when a field is not one the log can store.
pub fn encode_link(q: &FtxQso) -> Option<[u8; LINK_LEN]> {
    encode_record(q)
}

/// [`encode_link`] back, or None when a field is not one the log can store.
pub fn decode_link(b: &[u8]) -> Option<FtxQso> {
    let arr: [u8; LINK_LEN] = b.try_into().ok()?;
    decode_record(&arr)
}

/// FT8 internal settings (Hold-OK menu on the radio: Grid, TX offset, Hold offset, Power, Modulation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FtxCfg {
    pub grid: StrBuf<6>,
    pub tx_hz: u16,
    pub hold_tx: bool,
    pub power: u8,
    /// How the tones reach the air: 0 FSK, 1 GFSK-1, 2 GFSK-2 ([`crate::msg::FtxEmit`]).
    pub shape: u8,
}

impl FtxCfg {
    pub const DEFAULT: Self = Self {
        grid: StrBuf::EMPTY,
        tx_hz: 1500,
        hold_tx: false,
        power: 0,
        shape: 0,
    };
}

/// Encode [`FtxCfg`] for `what::FT8_CFG` (`CFG_LINK_LEN` bytes, little-endian).
pub fn encode_cfg_link(c: &FtxCfg) -> [u8; CFG_LINK_LEN] {
    let mut b = [0u8; CFG_LINK_LEN];
    let g = c.grid.as_bytes();
    b[..g.len().min(6)].copy_from_slice(&g[..g.len().min(6)]);
    b[6..8].copy_from_slice(&c.tx_hz.to_le_bytes());
    b[8] = u8::from(c.hold_tx);
    b[9] = c.power;
    b[10] = c.shape;
    b
}

/// Decode and validate `what::FT8_CFG`, [`CFG_LINK_LEN`] bytes or the [`CFG_LINK_LEN_OLD`] of a record from
/// before the shaping byte (which reads as FSK). Returns the reason on invalid field values.
pub fn decode_cfg_link(b: &[u8]) -> Result<FtxCfg, &'static str> {
    if b.len() != CFG_LINK_LEN && b.len() != CFG_LINK_LEN_OLD {
        return Err("FTX settings: wrong record length");
    }
    let gn = b[..6].iter().position(|&c| c == 0).unwrap_or(6);
    if b[gn..6].iter().any(|&c| c != 0) {
        return Err("grid: 4 or 6 char locator (like OL63), or blank for Auto");
    }
    let grid = if gn == 0 {
        StrBuf::EMPTY
    } else if parse_grid4(&b[..gn]).is_some() {
        StrBuf::from_upper(&b[..gn])
    } else {
        return Err("grid: 4 or 6 char locator (like OL63), or blank for Auto");
    };
    let tx_hz = u16::from_le_bytes([b[6], b[7]]);
    if !(TX_DELTA_MIN_HZ..=TX_DELTA_MAX_HZ).contains(&tx_hz) {
        return Err("TX offset: 100-2600 Hz");
    }
    if b[8] > 1 {
        return Err("hold offset: 0 Off, 1 On");
    }
    if b[9] > 2 {
        return Err("power: 0 Low, 1 Mid, 2 High");
    }
    let shape = if b.len() == CFG_LINK_LEN { b[10] } else { 0 };
    if shape > 2 {
        return Err("modulation: 0 FSK, 1 GFSK-1, 2 GFSK-2");
    }
    Ok(FtxCfg { grid, tx_hz, hold_tx: b[8] != 0, power: b[9], shape })
}

impl FtxQso {
    /// The log key is stable across retries, even when the end time or dial changes.
    pub fn same_exchange(&self, other: &Self) -> bool {
        self.start_time == other.start_time
            && band_id(self.rx_carrier_hz / 10) == band_id(other.rx_carrier_hz / 10)
            && ieq(self.my_call.as_bytes(), other.my_call.as_bytes())
            && ieq(self.peer_call.as_bytes(), other.peer_call.as_bytes())
    }

    /// Merge a newer snapshot of this exchange, including one still waiting for flash.
    pub fn merged(&self, mut newer: Self) -> Self {
        newer.stage = newer.stage.max(self.stage);
        newer.complete |= self.complete;
        if newer.rst_sent == NO_RST {
            newer.rst_sent = self.rst_sent;
        }
        if newer.rst_rcvd == NO_RST {
            newer.rst_rcvd = self.rst_rcvd;
        }
        if newer.my_grid == [0; 4] {
            newer.my_grid = self.my_grid;
        }
        if newer.peer_grid == [0; 4] {
            newer.peer_grid = self.peer_grid;
        }
        if newer.tx_freq_hz == 0 {
            newer.tx_freq_hz = self.tx_freq_hz;
        }
        if newer.tx_offset_hz == 0 {
            newer.tx_offset_hz = self.tx_offset_hz;
        }
        if newer.rx_carrier_hz == 0 {
            newer.rx_carrier_hz = self.rx_carrier_hz;
        }
        if newer.rx_offset_hz == 0 {
            newer.rx_offset_hz = self.rx_offset_hz;
        }
        newer.end_time = newer.end_time.max(self.end_time);
        newer
    }

    pub const EMPTY: Self = Self {
        start_time: 0,
        end_time: 0,
        my_call: StrBuf::EMPTY,
        peer_call: StrBuf::EMPTY,
        stage: 0,
        complete: false,
        rst_sent: NO_RST,
        rst_rcvd: NO_RST,
        my_grid: [0; 4],
        peer_grid: [0; 4],
        tx_freq_hz: 0,
        tx_offset_hz: 0,
        rx_carrier_hz: 0,
        rx_offset_hz: 0,
        proto: FtxProto::Ft8,
        prop: FtxProp::Terrestrial,
        submode: 0,
    };
}

/// Scheduled TX payload produced by `decide` / `on_user_message` (mirrors `ftx_qso_response_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxResponse {
    pub tx_odd: bool,
    pub tx_msg: StrBuf<MSG_CAP>,
    pub freq_hz: u16,
    pub tx_call: StrBuf<CALL_CAP>,
    /// `compute_one` order (`0, 2, 3, 4, 5, 6`).
    pub tx_order: u8,
    pub tx_snr: i8,
    pub tx_initiate: bool,
    pub is_cq: bool,
}

impl TxResponse {
    pub const EMPTY: Self = Self {
        tx_odd: false,
        tx_msg: StrBuf::EMPTY,
        freq_hz: 0,
        tx_call: StrBuf::EMPTY,
        tx_order: 0,
        tx_snr: 0,
        tx_initiate: false,
        is_cq: false,
    };

    pub const fn stage(&self) -> u8 {
        if self.is_cq {
            1
        } else if self.tx_order == 0 {
            2
        } else {
            self.tx_order
        }
    }
}

/// Outcome of one engine step (`on_decoded_messages`, `on_user_message`, or `commit_tx`).
pub const MAX_EVENTS: usize = 4;

#[derive(Clone, Copy, Debug)]
pub struct EngineOut {
    pub tx: Option<TxResponse>,
    pub records: [FtxQso; MAX_EVENTS],
    pub record_len: u8,
}

impl EngineOut {
    pub const EMPTY: Self = Self { tx: None, records: [FtxQso::EMPTY; MAX_EVENTS], record_len: 0 };

    pub fn push_record(&mut self, r: FtxQso) {
        // Deduplicate same (peer_call, start_time) in the same batch: keep the latest update.
        for i in 0..self.record_len as usize {
            if ieq(self.records[i].peer_call.as_bytes(), r.peer_call.as_bytes())
                && self.records[i].start_time == r.start_time
            {
                self.records[i] = r;
                return;
            }
        }
        if (self.record_len as usize) < MAX_EVENTS {
            self.records[self.record_len as usize] = r;
            self.record_len += 1;
        }
    }

    pub fn records(&self) -> &[FtxQso] {
        &self.records[..self.record_len as usize]
    }
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    order: u8,
    call: StrBuf<CALL_CAP>,
    grid: [u8; 4],
    has_grid: bool,
    text: StrBuf<MSG_CAP>,
    snr: i8,
    freq_hz: u16,
    grid_worked: bool,
}

impl Candidate {
    const EMPTY: Self = Self {
        order: 0,
        call: StrBuf::EMPTY,
        grid: [0; 4],
        has_grid: false,
        text: StrBuf::EMPTY,
        snr: 0,
        freq_hz: 0,
        grid_worked: false,
    };
}

#[derive(Clone, Copy, Debug)]
struct PeerEntry {
    call: StrBuf<CALL_CAP>,
    grid: [u8; 4],
    rst_sent: i8,
    rst_rcvd: i8,
    qso_start: u32,
    last_rx_hz: u16,
    stage: u8,
    flags: u8,
}

const PEER_HAS_SENT: u8 = 1 << 0;
const PEER_HAS_RCVD: u8 = 1 << 1;
const PEER_CLOSED: u8 = 1 << 2;
const PEER_HAS_GRID: u8 = 1 << 3;

impl PeerEntry {
    const EMPTY: Self = Self {
        call: StrBuf::EMPTY,
        grid: [0; 4],
        rst_sent: NO_RST,
        rst_rcvd: NO_RST,
        qso_start: 0,
        last_rx_hz: 0,
        stage: 0,
        flags: 0,
    };

    const fn has_sent(&self) -> bool {
        self.flags & PEER_HAS_SENT != 0
    }
    const fn has_rcvd(&self) -> bool {
        self.flags & PEER_HAS_RCVD != 0
    }
    const fn closed(&self) -> bool {
        self.flags & PEER_CLOSED != 0
    }
    const fn has_grid(&self) -> bool {
        self.flags & PEER_HAS_GRID != 0
    }
    const fn reports_complete(&self) -> bool {
        self.has_sent() && self.has_rcvd()
    }

    fn begin_qso(&mut self, start_time: u32) {
        self.flags &= !(PEER_HAS_SENT | PEER_HAS_RCVD | PEER_CLOSED);
        self.rst_sent = NO_RST;
        self.rst_rcvd = NO_RST;
        self.qso_start = start_time;
        self.stage = 0;
    }

    fn close_qso(&mut self) {
        self.flags &= !(PEER_HAS_SENT | PEER_HAS_RCVD);
        self.flags |= PEER_CLOSED;
        self.rst_sent = NO_RST;
        self.rst_rcvd = NO_RST;
        self.qso_start = 0;
        self.stage = 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn to_record(
        self,
        ctx: &QsoCtx<'_>,
        end_time: u32,
        complete: bool,
        tx_freq_hz: u32,
        tx_offset_hz: u16,
        proto: FtxProto,
        prop: FtxProp,
        submode: u8,
    ) -> FtxQso {
        FtxQso {
            start_time: if self.qso_start != 0 { self.qso_start } else { end_time },
            end_time,
            my_call: StrBuf::from_upper(ctx.local_call),
            peer_call: self.call,
            stage: self.stage.clamp(1, 6),
            complete,
            // Over-the-air RST and RX offset can be outside the record's range; the stored value is
            // clamped so the record still reads back (and never truncates to a different number).
            rst_sent: if self.has_sent() { clamp_rst(self.rst_sent) } else { NO_RST },
            rst_rcvd: if self.has_rcvd() { clamp_rst(self.rst_rcvd) } else { NO_RST },
            my_grid: ctx.local_grid4.unwrap_or([0; 4]),
            peer_grid: if self.has_grid() { self.grid } else { [0; 4] },
            tx_freq_hz,
            tx_offset_hz,
            rx_carrier_hz: ctx.rx_carrier_hz,
            rx_offset_hz: clamp_offset_hz(self.last_rx_hz),
            proto,
            prop,
            submode,
        }
    }

    /// The RX path's snapshot: no TX frame is known here, so the TX absolute frequency is 0 and the
    /// offset is the App's last used one (merged with any earlier TX snapshot when stored).
    fn to_rx_record(self, ctx: &QsoCtx<'_>, end_time: u32, complete: bool) -> FtxQso {
        self.to_record(ctx, end_time, complete, 0, ctx.tx_offset_hz, ctx.proto, ctx.prop, ctx.submode)
    }
}

#[derive(Clone, Copy, Debug)]
struct BlacklistEntry {
    hash: u32,
    count: u8,
}

impl BlacklistEntry {
    const EMPTY: Self = Self { hash: 0, count: 0 };
}

/// Complete `ft8d` QSO engine state (fixed size, ~890 B, zero heap).
pub struct StatelessEngine {
    pub has_target: bool,
    pub target_odd: bool,
    pub target_call: StrBuf<CALL_CAP>,
    pub has_sticky: bool,
    pub sticky_count: u8,
    sticky_text: StrBuf<MSG_CAP>,
    sticky_snr: i8,
    sticky_freq: u16,

    last_call: StrBuf<CALL_CAP>,
    blacklist: [BlacklistEntry; BLACKLIST_CAP],
    blacklist_len: u8,
    blacklist_next: u8,

    peers: [PeerEntry; PEERS_CAP],
    peers_len: u8,

    rng: u32,
}

impl Default for StatelessEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl StatelessEngine {
    pub const fn new() -> Self {
        Self {
            has_target: false,
            target_odd: false,
            target_call: StrBuf::EMPTY,
            has_sticky: false,
            sticky_count: 0,
            sticky_text: StrBuf::EMPTY,
            sticky_snr: 0,
            sticky_freq: 0,
            last_call: StrBuf::EMPTY,
            blacklist: [BlacklistEntry::EMPTY; BLACKLIST_CAP],
            blacklist_len: 0,
            blacklist_next: 0,
            peers: [PeerEntry::EMPTY; PEERS_CAP],
            peers_len: 0,
            rng: 0x9E37_79B9,
        }
    }

    pub fn reset(&mut self) {
        let rng = self.rng;
        *self = Self::new();
        self.rng = rng;
    }

    /// Mirrors `ftx_qso_clear_decision_state`.
    pub fn clear_decision_state(&mut self) {
        self.has_target = false;
        self.target_call.clear();
        self.sticky_clear();
        self.last_call.clear();
        self.blacklist_len = 0;
        self.blacklist_next = 0;
    }

    pub fn sticky_clear(&mut self) {
        self.has_sticky = false;
        self.sticky_count = 0;
        self.sticky_text.clear();
    }

    fn sticky_store(&mut self, text: &[u8], snr: i8, freq_hz: u16) {
        self.has_sticky = true;
        self.sticky_count = 0;
        self.sticky_snr = snr;
        self.sticky_freq = freq_hz;
        self.sticky_text = StrBuf::from_bytes(text);
    }

    /// Last grid heard for `call` (mirrors `ftx_qso_peer_grid`). Read-only.
    pub fn peer_grid(&self, call: &[u8]) -> Option<[u8; 4]> {
        if call.is_empty() {
            return None;
        }
        for peer in self.peers.iter().take(self.peers_len as usize) {
            if ieq(peer.call.as_bytes(), call) && peer.has_grid() {
                return Some(peer.grid);
            }
        }
        None
    }

    /// Roll back `sticky_count` if a scheduled sticky retry failed to key/complete due to hardware refusal.
    pub fn rollback_sticky_try(&mut self) {
        if self.has_sticky && self.sticky_count > 0 {
            self.sticky_count -= 1;
        }
    }

    fn next_rand(&mut self) -> u32 {
        let mut x = if self.rng == 0 { 0x9E37_79B9 } else { self.rng };
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        x
    }

    fn peer_find_idx(&self, call: &[u8]) -> Option<usize> {
        if call.is_empty() {
            return None;
        }
        (0..self.peers_len as usize).find(|&i| ieq(self.peers[i].call.as_bytes(), call))
    }

    /// Mirrors `ft8d::peer_get`: MRU move-to-front; never evicts in-progress QSOs when idle slots exist.
    fn peer_get_idx(&mut self, call: &[u8]) -> usize {
        if let Some(i) = self.peer_find_idx(call) {
            if i > 0 {
                let found = self.peers[i];
                for j in (1..=i).rev() {
                    self.peers[j] = self.peers[j - 1];
                }
                self.peers[0] = found;
            }
            return 0;
        }

        let len = self.peers_len as usize;
        if len >= PEERS_CAP {
            let mut victim = None;
            for i in (0..len).rev() {
                let p = &self.peers[i];
                let in_progress = (p.has_sent() || p.has_rcvd()) && !p.closed();
                if !in_progress {
                    victim = Some(i);
                    break;
                }
            }
            if victim.is_none() {
                for i in (0..len).rev() {
                    if self.peers[i].closed() {
                        victim = Some(i);
                        break;
                    }
                }
            }
            let v = victim.unwrap_or(len - 1);
            for j in v..len - 1 {
                self.peers[j] = self.peers[j + 1];
            }
            self.peers_len -= 1;
        }

        let new_len = (self.peers_len as usize) + 1;
        for j in (1..new_len).rev() {
            self.peers[j] = self.peers[j - 1];
        }
        self.peers_len = new_len as u8;
        self.peers[0] = PeerEntry::EMPTY;
        self.peers[0].call = StrBuf::from_upper(call);
        0
    }

    fn blacklist_count(&self, text: &[u8]) -> u8 {
        let h = fnv1a_upper(text);
        for entry in self.blacklist.iter().take(self.blacklist_len as usize) {
            if entry.hash == h {
                return entry.count;
            }
        }
        0
    }

    fn blacklist_bump(&mut self, text: &[u8]) {
        let h = fnv1a_upper(text);
        for i in 0..self.blacklist_len as usize {
            if self.blacklist[i].hash == h {
                self.blacklist[i].count = self.blacklist[i].count.saturating_add(1);
                return;
            }
        }
        let idx = if (self.blacklist_len as usize) < BLACKLIST_CAP {
            let i = self.blacklist_len as usize;
            self.blacklist_len += 1;
            i
        } else {
            let i = self.blacklist_next as usize;
            self.blacklist_next = ((i + 1) % BLACKLIST_CAP) as u8;
            i
        };
        self.blacklist[idx] = BlacklistEntry { hash: h, count: 1 };
    }

    /// Mirrors `ft8d::auto_tx_text_allowed` using integer probability in `0..1000` (no `pow`/`f64`).
    fn auto_tx_text_allowed(&mut self, text: &[u8], order: u8) -> bool {
        let count = self.blacklist_count(text);
        if count < AUTO_TX_TEXT_SOFT_MAX {
            return true;
        }
        if count >= AUTO_TX_TEXT_HARD_MAX {
            return false;
        }
        let step = (count - AUTO_TX_TEXT_SOFT_MAX) as usize;
        // p0 * 0.9^step * 1000: CQ (order 2) starts at 700, tail-end (order 0) at 350.
        let mut p: u32 = if order == 2 { 700 } else { 350 };
        for _ in 0..step {
            p = (p * 9) / 10;
        }
        (self.next_rand() % 1000) < p
    }

    fn analyze_rx(&mut self, ctx: &QsoCtx<'_>, msgs: &[DecodedMsg<'_>], out: &mut EngineOut) {
        for m in msgs {
            if m.text.is_empty() {
                continue;
            }
            let meta = parse_rx_text(ctx.local_call, m.text, m.snr, m.freq_hz);
            if meta.call_de.is_empty() || ieq(meta.call_de.as_bytes(), ctx.local_call) {
                continue;
            }
            // Save precious 16-slot peer table from pure passers-by that carry neither `to_me` nor a grid.
            if !meta.to_me && !meta.has_grid && self.peer_find_idx(meta.call_de.as_bytes()).is_none() {
                continue;
            }

            let rx_time = if ctx.rx_slot_start > 0 && m.time_sec >= 0 && m.time_sec < 60 {
                ctx.rx_slot_start.saturating_add(m.time_sec as u32)
            } else {
                ctx.now
            };

            let idx = self.peer_get_idx(meta.call_de.as_bytes());
            if meta.kind == MsgType::Cq {
                self.peers[idx].begin_qso(rx_time);
            } else {
                self.peers[idx].flags &= !PEER_CLOSED;
            }
            if meta.has_grid {
                self.peers[idx].grid = meta.grid;
                self.peers[idx].flags |= PEER_HAS_GRID;
            }
            self.peers[idx].last_rx_hz = m.freq_hz;

            if !meta.to_me {
                continue;
            }

            let st = meta.kind.stage();
            if st > self.peers[idx].stage {
                self.peers[idx].stage = st;
            }

            let arm_rcvd = matches!(meta.kind, MsgType::Report | MsgType::RReport | MsgType::RGrid);
            if arm_rcvd {
                self.peers[idx].flags |= PEER_HAS_RCVD;
                if matches!(meta.kind, MsgType::Report | MsgType::RReport) {
                    self.peers[idx].rst_rcvd = meta.remote_snr;
                }
                if self.peers[idx].qso_start == 0 {
                    self.peers[idx].qso_start = rx_time;
                }
                if self.peers[idx].reports_complete() && !self.peers[idx].closed() {
                    let rec = self.peers[idx].to_rx_record(ctx, ctx.now, false);
                    out.push_record(rec);
                }
            }

            if matches!(meta.kind, MsgType::Msg73 | MsgType::Rr73) && self.peers[idx].reports_complete() {
                let rec = self.peers[idx].to_rx_record(ctx, ctx.now, true);
                self.peers[idx].close_qso();
                out.push_record(rec);
            }
        }
    }

    /// Slot-end decision (mirrors `ftx_qso_on_decoded_messages`).
    pub fn on_decoded_messages(&mut self, ctx: &QsoCtx<'_>, msgs: &[DecodedMsg<'_>], rx_odd: bool) -> EngineOut {
        let mut out = EngineOut::EMPTY;
        if ctx.local_call.is_empty() {
            return out;
        }
        self.rng = self.rng.wrapping_add(ctx.now ^ ((msgs.len() as u32) << 16));
        self.analyze_rx(ctx, msgs, &mut out);

        if ctx.auto_level == AutoLevel::Off {
            self.manual_decide(ctx, msgs, rx_odd, &mut out);
        } else {
            self.auto_decide(ctx, msgs, rx_odd, &mut out);
        }
        out
    }

    /// User clicked/selected a decoded line (mirrors `ftx_qso_on_user_message`).
    pub fn on_user_message(
        &mut self,
        ctx: &QsoCtx<'_>,
        text: &[u8],
        snr: i8,
        freq_hz: u16,
        rx_odd: bool,
    ) -> EngineOut {
        let mut out = EngineOut::EMPTY;
        if ctx.local_call.is_empty() || text.is_empty() {
            return out;
        }
        let one = DecodedMsg { text, snr, freq_hz, time_sec: 0, odd: rx_odd, worked: false, grid_worked: true };
        self.analyze_rx(ctx, &[one], &mut out);

        let meta = parse_rx_text(ctx.local_call, text, snr, freq_hz);
        if meta.call_de.is_empty() || ieq(meta.call_de.as_bytes(), ctx.local_call) {
            return out;
        }

        let mut rewritten = StrBuf::<MSG_CAP>::EMPTY;
        let eval_text: &[u8] = if !meta.to_me
            && matches!(meta.kind, MsgType::Grid | MsgType::Report | MsgType::RReport | MsgType::RGrid)
        {
            rewritten.push_bytes(b"CQ ");
            rewritten.push_bytes(meta.call_de.as_bytes());
            rewritten.as_bytes()
        } else {
            text
        };

        self.has_target = true;
        self.target_odd = rx_odd;
        self.target_call = meta.call_de;
        self.sticky_clear();

        if let Some(cand) = compute_one(ctx, eval_text, snr, freq_hz) {
            if !matches!(meta.kind, MsgType::Rr73 | MsgType::Msg73) {
                self.sticky_store(eval_text, snr, freq_hz);
            }
            out.tx = Some(cand_to_response(&cand, !rx_odd));
        }
        out
    }

    fn manual_decide(&mut self, ctx: &QsoCtx<'_>, msgs: &[DecodedMsg<'_>], rx_odd: bool, out: &mut EngineOut) {
        // Experimental: a target line on the other parity is ignored here, including its sticky retry.
        if !self.has_target || rx_odd != self.target_odd {
            return;
        }

        let mut best: Option<(usize, MsgType)> = None;
        for (i, m) in msgs.iter().enumerate() {
            if m.text.is_empty() {
                continue;
            }
            let meta = parse_rx_text(ctx.local_call, m.text, m.snr, m.freq_hz);
            if meta.kind == MsgType::Other || !meta.to_me || !ieq(meta.call_de.as_bytes(), self.target_call.as_bytes()) {
                continue;
            }
            if best.is_none_or(|(_, bt)| meta.kind >= bt) {
                best = Some((i, meta.kind));
            }
        }

        if let Some((bi, bkind)) = best {
            if bkind == MsgType::Msg73 {
                self.sticky_clear();
                return;
            }
            let m = &msgs[bi];
            let Some(cand) = compute_one(ctx, m.text, m.snr, m.freq_hz) else { return };
            if bkind == MsgType::Rr73 {
                self.sticky_clear();
            } else {
                self.sticky_store(m.text, m.snr, m.freq_hz);
            }
            out.tx = Some(cand_to_response(&cand, !rx_odd));
            return;
        }

        if self.has_sticky && self.sticky_count < STICKY_RETRY_MAX {
            if let Some(cand) = compute_one(ctx, self.sticky_text.as_bytes(), self.sticky_snr, self.sticky_freq) {
                // Experimental: spent at decide time. A later Radio miss does not put it back.
                self.sticky_count += 1;
                out.tx = Some(cand_to_response(&cand, !rx_odd));
            }
        }
    }

    /// Mirrors `ft8d::auto_decide` with selector fixed to `GRID_DIST_SNR` (6-level cascade).
    ///
    /// Experimental: no parity gate. On RS-44 the previous slot can be the one we just transmitted in.
    /// `worked` uses `band_id` 70 for both that downlink and terrestrial 70 cm.
    fn auto_decide(&mut self, ctx: &QsoCtx<'_>, msgs: &[DecodedMsg<'_>], rx_odd: bool, out: &mut EngineOut) {
        let mut cands = [Candidate::EMPTY; 16];
        let mut n = 0usize;

        for m in msgs {
            if n >= cands.len() || m.text.is_empty() {
                continue;
            }
            let Some(mut cand) = compute_one(ctx, m.text, m.snr, m.freq_hz) else { continue };
            if ctx.auto_level == AutoLevel::Res && cand.order <= 2 {
                continue;
            }
            if ctx.auto_level == AutoLevel::Full && cand.order == 0 {
                continue;
            }
            if m.worked && cand.order <= 2 {
                continue;
            }
            if cand.order <= 2 && !self.auto_tx_text_allowed(cand.text.as_bytes(), cand.order) {
                continue;
            }
            cand.grid_worked = m.grid_worked;
            cands[n] = cand;
            n += 1;
        }
        if n == 0 {
            return;
        }

        // 1) Deepest QSO progress (highest order).
        let mut max_order = cands[0].order;
        for c in &cands[1..n] {
            if c.order > max_order {
                max_order = c.order;
            }
        }
        n = compact(&mut cands, n, |c| c.order == max_order);

        // 2) Stick to last successfully TX'd call if still in the pool.
        if !self.last_call.is_empty() {
            let last = self.last_call;
            let has_last = cands[..n].iter().any(|c| ieq(c.call.as_bytes(), last.as_bytes()));
            if has_last {
                n = compact(&mut cands, n, |c| ieq(c.call.as_bytes(), last.as_bytes()));
            }
        }

        // 3) Unworked grid first.
        let has_new_grid = cands[..n].iter().any(|c| !c.grid_worked);
        if has_new_grid {
            n = compact(&mut cands, n, |c| !c.grid_worked);
        }

        // 4) Farthest distance (using candidate grid or peer ledger grid).
        if let Some(my_g) = ctx.local_grid4 {
            let mut best_dist: Option<u32> = None;
            let mut dists = [None; 16];
            for i in 0..n {
                let g = if cands[i].has_grid {
                    Some(cands[i].grid)
                } else {
                    self.peer_grid(cands[i].call.as_bytes())
                };
                if let Some(pg) = g {
                    if let Some(d) = grid_dist_km(&my_g, &pg) {
                        dists[i] = Some(d);
                        best_dist = Some(best_dist.map_or(d, |b| b.max(d)));
                    }
                }
            }
            if let Some(bd) = best_dist {
                let mut m = 0usize;
                for i in 0..n {
                    if dists[i].is_some_and(|d| d.saturating_add(1) >= bd) {
                        cands[m] = cands[i];
                        m += 1;
                    }
                }
                n = m;
            }
        }

        // 5) Highest SNR.
        let mut best_snr = cands[0].snr;
        for c in &cands[1..n] {
            if c.snr > best_snr {
                best_snr = c.snr;
            }
        }
        n = compact(&mut cands, n, |c| c.snr == best_snr);

        // 6) Random tie-break.
        let pick = if n > 1 { (self.next_rand() as usize) % n } else { 0 };
        out.tx = Some(cand_to_response(&cands[pick], !rx_odd));
    }

    /// Commit a TX only after all 79 symbols finished over the air (mirrors `ftx_qso_commit_tx`).
    #[allow(clippy::too_many_arguments)]
    pub fn commit_tx(
        &mut self,
        ctx: &QsoCtx<'_>,
        scheduled: &TxResponse,
        tx_hz: u16,
        tx_rf_hz: u32,
        proto: FtxProto,
        prop: FtxProp,
        submode: u8,
        duration_s: u32,
    ) -> EngineOut {
        let mut out = EngineOut::EMPTY;
        if scheduled.is_cq || scheduled.tx_call.is_empty() || scheduled.tx_msg.is_empty() {
            return out;
        }
        let now = ctx.now;
        let tx_start = if duration_s > 0 && duration_s < 60 { now.saturating_sub(duration_s) } else { now };
        let idx = self.peer_get_idx(scheduled.tx_call.as_bytes());
        if scheduled.tx_initiate {
            self.peers[idx].begin_qso(tx_start);
            self.peers[idx].stage = 2;
        } else {
            self.peers[idx].flags &= !PEER_CLOSED;
            if self.peers[idx].qso_start == 0 {
                self.peers[idx].qso_start = tx_start;
            }
            let st = scheduled.stage();
            if st > self.peers[idx].stage {
                self.peers[idx].stage = st;
            }
        }
        if scheduled.tx_order == 3 || scheduled.tx_order == 4 {
            self.peers[idx].flags |= PEER_HAS_SENT;
            self.peers[idx].rst_sent = clamp_rst(scheduled.tx_snr);
            if self.peers[idx].reports_complete() && !self.peers[idx].closed() {
                let rec = self.peers[idx].to_record(ctx, now, false, tx_rf_hz, tx_hz, proto, prop, submode);
                out.push_record(rec);
            }
        }

        if scheduled.tx_initiate {
            self.blacklist_bump(scheduled.tx_msg.as_bytes());
        }
        self.last_call = scheduled.tx_call;

        if scheduled.tx_order == 5 && self.peers[idx].reports_complete() {
            let rec = self.peers[idx].to_record(ctx, now, true, tx_rf_hz, tx_hz, proto, prop, submode);
            self.peers[idx].close_qso();
            out.push_record(rec);
        }
        out
    }
}

fn compact<F: Fn(&Candidate) -> bool>(cands: &mut [Candidate; 16], n: usize, keep: F) -> usize {
    let mut m = 0usize;
    for i in 0..n {
        if keep(&cands[i]) {
            cands[m] = cands[i];
            m += 1;
        }
    }
    m
}

fn cand_to_response(cand: &Candidate, tx_odd: bool) -> TxResponse {
    TxResponse {
        tx_odd,
        tx_msg: cand.text,
        freq_hz: cand.freq_hz,
        tx_call: cand.call,
        tx_order: cand.order,
        tx_snr: cand.snr,
        tx_initiate: cand.order <= 2,
        is_cq: false,
    }
}

/// Pure stateless reply kernel (mirrors `ft8d::compute_one`, `PROC_NORMAL`).
fn compute_one(ctx: &QsoCtx<'_>, text: &[u8], snr: i8, freq_hz: u16) -> Option<Candidate> {
    if ctx.local_call.is_empty() || text.is_empty() || text.contains(&b'.') {
        return None;
    }
    let meta = parse_rx_text(ctx.local_call, text, snr, freq_hz);
    if meta.call_de.is_empty() || ieq(meta.call_de.as_bytes(), ctx.local_call) {
        return None;
    }

    let mut cand = Candidate {
        order: 0,
        call: meta.call_de,
        grid: meta.grid,
        has_grid: meta.has_grid,
        text: StrBuf::EMPTY,
        snr,
        freq_hz: meta.freq_hz,
        grid_worked: false,
    };

    let me = StrBuf::<CALL_CAP>::from_upper(ctx.local_call);

    if meta.kind == MsgType::Cq {
        cand.order = 2;
        build_reply(&mut cand.text, meta.call_de.as_bytes(), me.as_bytes(), ctx.local_grid4.as_ref().map(|g| &g[..]));
        return Some(cand);
    }

    if meta.to_me {
        match meta.kind {
            MsgType::Grid => {
                cand.order = 3;
                cand.text.push_bytes(meta.call_de.as_bytes());
                cand.text.push_byte(b' ');
                cand.text.push_bytes(me.as_bytes());
                cand.text.push_byte(b' ');
                cand.text.push_snr(snr);
                return Some(cand);
            }
            MsgType::Report => {
                cand.order = 4;
                cand.text.push_bytes(meta.call_de.as_bytes());
                cand.text.push_byte(b' ');
                cand.text.push_bytes(me.as_bytes());
                cand.text.push_bytes(b" R");
                cand.text.push_snr(snr);
                return Some(cand);
            }
            MsgType::RReport | MsgType::RGrid => {
                cand.order = 5;
                build_reply(&mut cand.text, meta.call_de.as_bytes(), me.as_bytes(), Some(b"RR73"));
                return Some(cand);
            }
            MsgType::Rr73 => {
                cand.order = 6;
                build_reply(&mut cand.text, meta.call_de.as_bytes(), me.as_bytes(), Some(b"73"));
                return Some(cand);
            }
            _ => return None,
        }
    }

    // Tail-end: RRR, RR73, and 73 from someone else's QSO (PRE).
    if matches!(meta.kind, MsgType::Rr73 | MsgType::Msg73) {
        cand.order = 0;
        build_reply(&mut cand.text, meta.call_de.as_bytes(), me.as_bytes(), ctx.local_grid4.as_ref().map(|g| &g[..]));
        return Some(cand);
    }

    None
}

fn build_reply(out: &mut StrBuf<MSG_CAP>, to: &[u8], de: &[u8], extra: Option<&[u8]>) {
    out.clear();
    out.push_bytes(to);
    out.push_byte(b' ');
    out.push_bytes(de);
    if let Some(e) = extra {
        if !e.is_empty() {
            out.push_byte(b' ');
            out.push_bytes(e);
        }
    }
}

/// Build `"CQ <CALL> <GRID4>"` or `"CQ <CALL>"` when no grid is available.
pub fn build_cq_msg(local_call: &[u8], grid4: Option<[u8; 4]>) -> StrBuf<MSG_CAP> {
    let mut out = StrBuf::EMPTY;
    if local_call.is_empty() {
        return out;
    }
    let me = StrBuf::<CALL_CAP>::from_upper(local_call);
    out.push_bytes(b"CQ ");
    out.push_bytes(me.as_bytes());
    if let Some(g) = grid4 {
        out.push_byte(b' ');
        out.push_bytes(&g);
    }
    out
}

/// Compute the target UTC 15 s slot number (mirrors `ft8d::next_tx_slot_number`).
/// If the current slot already has parity `tx_odd` and `elapsed_ms < max_start_ms`, returns `cur_slot`;
/// otherwise advances to the next slot with parity `tx_odd`.
pub const fn next_tx_slot(tx_odd: bool, cur_slot: u32, elapsed_ms: u32, max_start_ms: u32) -> u32 {
    if ((cur_slot & 1) != 0) == tx_odd && elapsed_ms < max_start_ms {
        return cur_slot;
    }
    let next = cur_slot.wrapping_add(1);
    if ((next & 1) != 0) == tx_odd { next } else { next.wrapping_add(1) }
}

/// Parse one decoded FT8 text line into [`MsgMeta`] (mirrors `ftx_qso_parse_rx_text`).
pub fn parse_rx_text(local_call: &[u8], text: &[u8], snr: i8, freq_hz: u16) -> MsgMeta {
    let mut meta = MsgMeta::EMPTY;
    meta.local_snr = snr;
    meta.freq_hz = freq_hz;

    let mut raw: [&[u8]; 6] = [b""; 6];
    let mut n = split_ws(text, &mut raw);
    if n == 0 {
        return meta;
    }

    // DXpedition Fox multi-stream: "CALL1 RR73; CALL2 <FOX> -05"
    if n >= 5 && text.contains(&b';') {
        if !local_call.is_empty() && ieq(strip_angles(raw[0]), local_call) {
            let p = raw[1].strip_suffix(b";").unwrap_or(raw[1]);
            raw[1] = raw[3];
            raw[2] = p;
            n = 3;
        } else {
            raw[0] = raw[2];
            raw[1] = raw[3];
            raw[2] = raw[4];
            n = 3;
        }
    }

    let mut tok: [&[u8]; 6] = [b""; 6];
    for i in 0..n {
        tok[i] = strip_angles(raw[i]);
    }

    if ieq(tok[0], b"CQ") {
        meta.kind = MsgType::Cq;
        let call_pos = if n > 2 && is_cq_modifier(tok[1]) {
            meta.cq_mod = StrBuf::from_upper(tok[1]);
            2
        } else {
            1
        };
        if n <= call_pos {
            return meta;
        }
        meta.call_de = StrBuf::from_upper(tok[call_pos]);
        if n > call_pos + 1 {
            if let Some(g) = parse_grid4(tok[call_pos + 1]) {
                meta.grid = g;
                meta.has_grid = true;
            }
        }
        return meta;
    }

    if n < 3 {
        return meta;
    }

    let call_to = tok[0];
    let call_de = tok[1];
    let payload = tok[2];
    meta.call_de = StrBuf::from_upper(call_de);
    meta.to_me = !local_call.is_empty() && ieq(call_to, local_call);

    if ieq(payload, b"73") {
        meta.kind = MsgType::Msg73;
    } else if ieq(payload, b"RRR") || ieq(payload, b"RR73") {
        meta.kind = MsgType::Rr73;
    } else if payload.len() >= 2
        && payload[0].eq_ignore_ascii_case(&b'R')
        && (payload[1] == b'+' || payload[1] == b'-')
    {
        if let Some(v) = parse_snr(&payload[1..]) {
            meta.kind = MsgType::RReport;
            meta.remote_snr = v;
        }
    } else if !payload.is_empty() && (payload[0] == b'+' || payload[0] == b'-') {
        if let Some(v) = parse_snr(payload) {
            meta.kind = MsgType::Report;
            meta.remote_snr = v;
        }
    } else if ieq(payload, b"R") && n >= 4 {
        if let Some(g) = parse_grid4(tok[3]) {
            meta.kind = MsgType::RGrid;
            meta.grid = g;
            meta.has_grid = true;
        }
    } else if let Some(g) = parse_grid4(payload) {
        meta.kind = MsgType::Grid;
        meta.grid = g;
        meta.has_grid = true;
    }

    meta
}

/// Extract base callsign for worked-tuple matching (mirrors `util_canonize_callsign(call, true)`).
pub fn canonize_call(call: &[u8]) -> StrBuf<CALL_CAP> {
    let bare = strip_angles(call);
    let mut start = 0usize;
    while start < bare.len() {
        let rest = &bare[start..];
        let end = rest.iter().position(|&b| b == b'/').unwrap_or(rest.len());
        let seg = &rest[..end];
        if seg.len() >= 4 {
            let lim = seg.len().min(3);
            if seg[..lim].iter().any(|b| b.is_ascii_digit()) {
                return StrBuf::from_upper(seg);
            }
        }
        start += end + 1;
    }
    StrBuf::from_upper(bare)
}

/// Band bucket for 6-tuple worked matching. One bucket per amateur band in the protocol's band table
/// (`ftx::FT8_BANDS` / `ftx::FT4_BANDS`), so a second dial on the same band (7.041 and 7.074, 144.174
/// and 144.460) counts as one worked band.
pub const fn band_id(freq: Freq10) -> u8 {
    match freq {
        180_000..=200_000 => 160,
        350_000..=400_000 => 80,
        530_000..=540_000 => 60,
        700_000..=730_000 => 40,
        900_000..=1_100_000 => 30,
        1_300_000..=1_600_000 => 20,
        1_750_000..=1_900_000 => 17,
        2_050_000..=2_200_000 => 15,
        2_400_000..=2_600_000 => 12,
        2_700_000..=3_000_000 => 10,
        4_900_000..=5_500_000 => 6,
        14_000_000..=15_000_000 => 2,
        21_900_000..=22_500_000 => 125,
        // Experimental: RS-44's 435 MHz downlink and terrestrial 70 cm share this bucket.
        40_000_000..=45_000_000 => 70,
        _ => 0,
    }
}

/// Check whether `rec` satisfies `ft8d`'s `worked_pair` / `worked_grid` 6-tuple for `(my_call, my_grid4, band, peer_call, peer_grid4)`.
/// Only completed QSOs (`rec.complete`) count as worked (mirrors `DATABASE.md`).
pub fn record_worked_flags(
    rec: &FtxQso,
    my_call: &[u8],
    my_grid4: Option<[u8; 4]>,
    band: u8,
    peer_call: &[u8],
    peer_grid4: Option<[u8; 4]>,
) -> (bool, bool) {
    if !rec.complete || my_call.is_empty() || band_id(rec.rx_carrier_hz / 10) != band {
        return (false, false);
    }
    if !ieq(rec.my_call.as_bytes(), my_call) {
        return (false, false);
    }
    let rec_mg = (rec.my_grid != [0; 4]).then_some(rec.my_grid);
    if my_grid4 != rec_mg {
        return (false, false);
    }
    let rec_pg = (rec.peer_grid != [0; 4]).then_some(rec.peer_grid);

    let grid_worked = match (peer_grid4, rec_pg) {
        (Some(pg), Some(rg)) => ieq(&pg, &rg),
        _ => false,
    };

    let call_worked = if peer_call.is_empty() {
        false
    } else {
        let a = canonize_call(rec.peer_call.as_bytes());
        let b = canonize_call(peer_call);
        if !ieq(a.as_bytes(), b.as_bytes()) {
            false
        } else {
            match (peer_grid4, rec_pg) {
                (Some(pg), Some(rg)) => ieq(&pg, &rg),
                _ => true,
            }
        }
    };
    (call_worked, grid_worked)
}

/// Integer approximate distance in km between two 4-character Maidenhead grid centers (zero `f64`/`libm`).
pub fn grid_dist_km(a: &[u8; 4], b: &[u8; 4]) -> Option<u32> {
    let (lat1, lon1) = grid4_deg_tenths(a)?;
    let (lat2, lon2) = grid4_deg_tenths(b)?;
    let dlat = (lat2 - lat1).abs(); // tenths of a degree
    let mut dlon = (lon2 - lon1).abs();
    if dlon > 1800 {
        dlon = 3600 - dlon;
    }
    let mid_lat_deg = ((lat1 + lat2) / 20).unsigned_abs().min(90) as usize;
    // cos(lat) * 1024 approximation: cos(x) ≈ 1 - x^2/2 + x^4/24 using integer lookup at 5° steps.
    const COS1024: [u32; 19] = [
        1024, 1020, 1008, 989, 962, 928, 887, 839, 784, 724, 658, 587, 512, 433, 350, 265, 178, 89, 0,
    ];
    let idx = (mid_lat_deg / 5).min(18);
    let cos_q10 = COS1024[idx];
    // 1 tenth-degree ≈ 11.1195 km -> use 1112 / 100 km.
    let dy = (dlat as u64) * 1112 / 100;
    let dx = (dlon as u64) * (cos_q10 as u64) * 1112 / 102_400;
    Some(isqrt_u64(dx * dx + dy * dy) as u32)
}

fn grid4_deg_tenths(g: &[u8; 4]) -> Option<(i32, i32)> {
    let c0 = g[0].to_ascii_uppercase().checked_sub(b'A').filter(|&v| v < 18)? as i32;
    let c1 = g[1].to_ascii_uppercase().checked_sub(b'A').filter(|&v| v < 18)? as i32;
    let c2 = g[2].checked_sub(b'0').filter(|&v| v < 10)? as i32;
    let c3 = g[3].checked_sub(b'0').filter(|&v| v < 10)? as i32;
    let lon = -1800 + c0 * 200 + c2 * 20 + 10;
    let lat = -900 + c1 * 100 + c3 * 10 + 5;
    Some((lat, lon))
}

fn isqrt_u64(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = 1u64 << ((64 - n.leading_zeros()).div_ceil(2));
    loop {
        let y = (x + n / x) >> 1;
        if y >= x {
            return x;
        }
        x = y;
    }
}

pub const fn clamp_snr(snr: i8) -> i8 {
    if snr < SNR_REPORT_MIN {
        SNR_REPORT_MIN
    } else if snr > SNR_REPORT_MAX {
        SNR_REPORT_MAX
    } else {
        snr
    }
}

pub fn ieq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| x.eq_ignore_ascii_case(&y))
}

pub fn is_cq_modifier(tok: &[u8]) -> bool {
    if tok.len() == 3 && tok.iter().all(|b| b.is_ascii_digit()) {
        return true;
    }
    (1..=4).contains(&tok.len()) && tok.iter().all(|b| b.is_ascii_alphabetic())
}

/// Validates a 4-char or 6-char Maidenhead locator and returns its uppercased first 4 bytes.
/// Explicitly rejects `RR73` (matches `ft8d` / WSJT-X).
pub fn parse_grid4(tok: &[u8]) -> Option<[u8; 4]> {
    if tok.len() != 4 && tok.len() != 6 {
        return None;
    }
    if ieq(tok, b"RR73") {
        return None;
    }
    let a = tok[0].to_ascii_uppercase();
    let b = tok[1].to_ascii_uppercase();
    if !(b'A'..=b'R').contains(&a) || !(b'A'..=b'R').contains(&b) {
        return None;
    }
    if !tok[2].is_ascii_digit() || !tok[3].is_ascii_digit() {
        return None;
    }
    if tok.len() == 6 {
        let e = tok[4].to_ascii_uppercase();
        let f = tok[5].to_ascii_uppercase();
        if !(b'A'..=b'X').contains(&e) || !(b'A'..=b'X').contains(&f) {
            return None;
        }
    }
    Some([a, b, tok[2], tok[3]])
}

fn parse_snr(tok: &[u8]) -> Option<i8> {
    if tok.len() < 2 || tok.len() > 4 {
        return None;
    }
    let neg = match tok[0] {
        b'-' => true,
        b'+' => false,
        _ => return None,
    };
    let mut val: i32 = 0;
    for &b in &tok[1..] {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (b - b'0') as i32;
    }
    let signed = if neg { -val } else { val };
    (-99..=99).contains(&signed).then_some(signed as i8)
}

fn strip_angles(s: &[u8]) -> &[u8] {
    if s.len() >= 2 && s[0] == b'<' && s[s.len() - 1] == b'>' {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn split_ws<'a>(mut s: &'a [u8], out: &mut [&'a [u8]; 6]) -> usize {
    let mut n = 0usize;
    while !s.is_empty() && n < out.len() {
        while !s.is_empty() && s[0] == b' ' {
            s = &s[1..];
        }
        if s.is_empty() {
            break;
        }
        let end = s.iter().position(|&b| b == b' ').unwrap_or(s.len());
        out[n] = &s[..end];
        n += 1;
        s = &s[end..];
    }
    n
}

fn fnv1a_upper(s: &[u8]) -> u32 {
    let mut h = 0x811C_9DC5u32;
    for &b in s {
        h ^= b.to_ascii_uppercase() as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(now: u32, auto_level: AutoLevel) -> QsoCtx<'static> {
        QsoCtx {
            local_call: b"BG7NZL",
            local_grid4: Some(*b"OL63"),
            auto_level,
            now,
            rx_slot_start: now.saturating_sub(15),
            rx_carrier_hz: 28_074_000,
            tx_offset_hz: 0,
            proto: FtxProto::Ft8,
            prop: FtxProp::Terrestrial,
            submode: 0,
        }
    }

    fn msg<'a>(text: &'a [u8], snr: i8, freq_hz: u16, odd: bool) -> DecodedMsg<'a> {
        DecodedMsg { text, snr, freq_hz, time_sec: 1, odd, worked: false, grid_worked: false }
    }

    #[test]
    fn parse_and_replies_match_ft8d() {
        let mut eng = StatelessEngine::new();
        let c = ctx(1000, AutoLevel::Pre);

        let m = parse_rx_text(b"BG7NZL", b"CQ JA1ABC PM95", -10, 1200);
        assert_eq!(m.kind, MsgType::Cq);
        assert_eq!(m.call_de.as_str(), "JA1ABC");
        assert_eq!(m.grid_slice(), b"PM95");

        let m = parse_rx_text(b"BG7NZL", b"BG7NZL JA1ABC R-08", -5, 1200);
        assert_eq!(m.kind, MsgType::RReport);
        assert!(m.to_me);
        assert_eq!(m.remote_snr, -8);

        let m = parse_rx_text(b"BG7NZL", b"BG7NZL JA1ABC RRR", 0, 1200);
        assert_eq!(m.kind, MsgType::Rr73);

        let out = eng.on_decoded_messages(&c, &[msg(b"CQ JA1ABC PM95", -12, 1234, false)], false);
        let tx = out.tx.expect("CQ => TX");
        assert_eq!(tx.tx_msg.as_str(), "JA1ABC BG7NZL OL63");
        assert!(tx.tx_odd);
        assert!(tx.tx_initiate);
    }

    #[test]
    fn full_qso_rr73_tx_completes_only_on_commit() {
        let mut eng = StatelessEngine::new();
        let c0 = ctx(2000, AutoLevel::Pre);

        let out1 = eng.on_decoded_messages(&c0, &[msg(b"BG7NZL K1ABC -12", -8, 1500, false)], false);
        let tx1 = out1.tx.expect("report => R-report");
        assert_eq!(tx1.tx_msg.as_str(), "K1ABC BG7NZL R-08");
        assert_eq!(out1.records().len(), 0, "decide must not emit ledger before commit");

        let cm1 = eng.commit_tx(&c0, &tx1, 1500, 28_074_000, FtxProto::Ft8, FtxProp::Terrestrial, 0, 13);
        assert_eq!(cm1.records().len(), 1);
        assert!(!cm1.records()[0].complete, "both reports exchanged => unfinished upsert");
        assert_eq!(cm1.records()[0].rst_sent, -8);
        assert_eq!(cm1.records()[0].rst_rcvd, -12);

        let c1 = ctx(2015, AutoLevel::Pre);
        let out2 = eng.on_decoded_messages(&c1, &[msg(b"BG7NZL K1ABC R+05", -6, 1500, true)], true);
        let tx2 = out2.tx.expect("R-report => RR73");
        assert_eq!(tx2.tx_msg.as_str(), "K1ABC BG7NZL RR73");
        assert_eq!(out2.records().len(), 1);
        assert!(!out2.records()[0].complete, "still unfinished before RR73 TX commit");
        // The RX path's snapshot has no TX frame, and merging it keeps the earlier TX snapshot's values.
        assert_eq!(out2.records()[0].tx_freq_hz, 0, "RX snapshot has TX frequency 0");
        assert_eq!(out2.records()[0].tx_offset_hz, 0, "RX snapshot uses the context's last TX offset");
        let merged = cm1.records()[0].merged(out2.records()[0]);
        assert_eq!((merged.tx_freq_hz, merged.tx_offset_hz), (28_074_000, 1500));
        assert_eq!((merged.rx_carrier_hz, merged.rx_offset_hz), (28_074_000, 1500));

        let cm2 = eng.commit_tx(&c1, &tx2, 1500, 28_074_000, FtxProto::Ft8, FtxProp::Terrestrial, 0, 13);
        assert_eq!(cm2.records().len(), 1);
        let rec = cm2.records()[0];
        assert!(rec.complete, "RR73 commit completes QSO");
        assert_eq!(rec.peer_call.as_str(), "K1ABC");
        assert_eq!(rec.rst_sent, -8);
        assert_eq!(rec.rst_rcvd, 5);
        assert_eq!(rec.stage, 5);
    }

    #[test]
    fn rx_rrr_completes_when_reports_present() {
        let mut eng = StatelessEngine::new();
        let c0 = ctx(3000, AutoLevel::Res);
        let out1 = eng.on_decoded_messages(&c0, &[msg(b"BG7NZL W1AW -10", -5, 1400, false)], false);
        let tx1 = out1.tx.unwrap();
        assert_eq!(tx1.tx_order, 4);
        eng.commit_tx(&c0, &tx1, 1500, 28_074_000, FtxProto::Ft8, FtxProp::Terrestrial, 0, 13);

        let c1 = ctx(3030, AutoLevel::Res);
        let out2 = eng.on_decoded_messages(&c1, &[msg(b"BG7NZL W1AW RRR", 0, 1400, false)], false);
        assert_eq!(out2.tx.unwrap().tx_msg.as_str(), "W1AW BG7NZL 73");
        assert_eq!(out2.records().len(), 1);
        assert!(out2.records()[0].complete);
        assert_eq!(out2.records()[0].stage, 5);
    }

    #[test]
    fn new_cq_clears_old_reports() {
        let mut eng = StatelessEngine::new();
        let c0 = ctx(8000, AutoLevel::Pre);
        let tx1 = eng.on_decoded_messages(&c0, &[msg(b"BG7NZL K1OLD -10", -5, 1450, false)], false).tx.unwrap();
        eng.commit_tx(&c0, &tx1, 1500, 28_074_000, FtxProto::Ft8, FtxProp::Terrestrial, 0, 13);

        let c1 = ctx(8015, AutoLevel::Pre);
        let _cq_tx = eng.on_decoded_messages(&c1, &[msg(b"CQ K1OLD FN42", -3, 1450, true)], true).tx.unwrap();

        let c2 = ctx(8030, AutoLevel::Pre);
        let out = eng.on_decoded_messages(&c2, &[msg(b"BG7NZL K1OLD RRR", 0, 1450, false)], false);
        assert_eq!(out.records().len(), 0, "CQ RX cleared old reports so RRR cannot fake-complete");
    }

    #[test]
    fn manual_click_rewrites_mid_qso_and_sticky_retries_five_times() {
        let mut eng = StatelessEngine::new();
        let c0 = ctx(4000, AutoLevel::Off);
        // Click someone else's mid-QSO report -> rewritten to CQ <call> -> Tx2.
        let out0 = eng.on_user_message(&c0, b"W1AW JA1XYZ -05", -9, 1320, true);
        let tx0 = out0.tx.expect("rewritten mid-QSO => Tx2");
        assert_eq!(tx0.tx_msg.as_str(), "JA1XYZ BG7NZL OL63");
        assert!(!tx0.tx_odd);

        for i in 0..STICKY_RETRY_MAX {
            let c = ctx(4030 + u32::from(i) * 30, AutoLevel::Off);
            let out = eng.on_decoded_messages(&c, &[], true);
            assert!(out.tx.is_some(), "retry {i} should fire");
        }
        let c_over = ctx(4200, AutoLevel::Off);
        assert!(eng.on_decoded_messages(&c_over, &[], true).tx.is_none(), "stops after 5 sticky retries");
    }

    #[test]
    fn grid_dist_snr_picks_unworked_grid_then_farthest() {
        let mut eng = StatelessEngine::new();
        let c = ctx(5000, AutoLevel::Full);
        let mut m1 = msg(b"CQ NEAR1 OL64", 10, 1200, false); // ~110 km, high SNR
        let mut m2 = msg(b"CQ FAR1 FN42", -15, 1400, false); // ~13,000 km, low SNR
        let mut m3 = msg(b"CQ WORKED PM95", 5, 1600, false);
        m3.grid_worked = true;
        m1.grid_worked = false;
        m2.grid_worked = false;

        let out = eng.on_decoded_messages(&c, &[m1, m2, m3], false);
        assert_eq!(out.tx.unwrap().tx_call.as_str(), "FAR1");
    }

    #[test]
    fn next_tx_slot_handles_before_and_after_5s() {
        // Even slot 100, want even: <5s stays 100, >=5s jumps to 102.
        assert_eq!(next_tx_slot(false, 100, 4_999, 5_000), 100);
        assert_eq!(next_tx_slot(false, 100, 5_000, 5_000), 102);
        // Even slot 100, want odd: always 101.
        assert_eq!(next_tx_slot(true, 100, 1_000, 5_000), 101);
        assert_eq!(next_tx_slot(true, 100, 9_000, 5_000), 101);
    }

    #[test]
    fn complete_polarity_counts_only_confirmed_in_worked() {
        let mut rec = FtxQso::EMPTY;
        rec.my_call = StrBuf::from_bytes(b"BG7NZL");
        rec.peer_call = StrBuf::from_bytes(b"K1ABC/P");
        rec.my_grid = *b"OL63";
        rec.peer_grid = *b"FN42";
        rec.rx_carrier_hz = 28_074_000;
        rec.complete = false;
        assert!(!FtxQso::EMPTY.complete);
        assert_eq!(record_worked_flags(&rec, b"BG7NZL", Some(*b"OL63"), 10, b"K1ABC", Some(*b"FN42")), (false, false));
        rec.complete = true;
        assert_eq!(record_worked_flags(&rec, b"BG7NZL", Some(*b"OL63"), 10, b"K1ABC", Some(*b"FN42")), (true, true));
        assert_eq!(record_worked_flags(&rec, b"BG7NZL", Some(*b"OL63"), 10, b"K1ABC", Some(*b"PM95")), (false, false));
        assert_eq!(record_worked_flags(&rec, b"BG7NZL", Some(*b"OL63"), 10, b"W2XYZ", Some(*b"FN42")), (false, true));
    }

    fn filled_record() -> FtxQso {
        FtxQso {
            start_time: 1_800_000_000,
            end_time: 1_800_000_045,
            my_call: StrBuf::from_bytes(b"BG7NZL"),
            peer_call: StrBuf::from_bytes(b"K1ABC"),
            stage: 5,
            complete: true,
            rst_sent: -8,
            rst_rcvd: -12,
            my_grid: *b"OL63",
            peer_grid: *b"FN42",
            tx_freq_hz: 145_991_500,
            tx_offset_hz: 1500,
            rx_carrier_hz: 435_640_120,
            rx_offset_hz: 1200,
            proto: FtxProto::Ft4,
            prop: FtxProp::Satellite,
            submode: 1,
        }
    }

    #[test]
    fn record_bytes_are_pinned_msb_first_with_0xff_elsewhere() {
        let q = filled_record();
        let want: [u8; 64] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x6B, 0x49, 0xD2, 0x00, 0x02, 0xD4, 0x24, 0x73, 0x74, 0xE5,
            0xA4, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0xB3, 0x14, 0x14, 0x24, 0x30, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x05, 0xF1, 0xA3, 0x37, 0xD9, 0x43, 0x30, 0x45, 0x9D, 0x3A, 0x60, 0x2E, 0xE0,
            0xCF, 0xBA, 0xB9, 0xC0, 0x25, 0x81, 0x21, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ];
        let got = encode_record(&q).expect("valid record");
        assert_eq!(got, want);
        assert_eq!(encode_link(&q), Some(want));
        assert_eq!(decode_record(&got), Some(q));
        assert_eq!(decode_link(&got), Some(q));
        // Only 6..54 is read: sequence/magic and CRC bytes are ignored.
        let mut noisy = got;
        noisy[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        noisy[55..].copy_from_slice(&[7; 9]);
        assert_eq!(decode_record(&noisy), Some(q));
    }

    #[test]
    fn record_field_boundaries_and_sentinels_round_trip() {
        let base = filled_record();
        let rt = |q: FtxQso| decode_record(&encode_record(&q)?);
        // end_delta: 0, 4094, 4095 sentinel (no end), saturation, and end before start.
        for (end, want_end) in [(base.start_time, base.start_time), (base.start_time + 4094, base.start_time + 4094), (0, 0)] {
            let mut q = base;
            q.end_time = end;
            assert_eq!(rt(q).unwrap().end_time, want_end);
        }
        let mut q = base;
        q.end_time = base.start_time + 9_999;
        assert_eq!(rt(q).unwrap().end_time, base.start_time + 4094);
        q.end_time = base.start_time - 1;
        assert_eq!(rt(q).unwrap().end_time, 0);
        // calls: max 12 chars, 1 char, slash/digits.
        q = base;
        q.my_call = StrBuf::from_bytes(b"AB1CD/EF2GHI");
        q.peer_call = StrBuf::from_bytes(b"K");
        let got = rt(q).unwrap();
        assert_eq!(got.my_call.as_bytes(), b"AB1CD/EF2GHI");
        assert_eq!(got.peer_call.as_bytes(), b"K");
        // stage 0..=6, complete both polarities.
        for stage in 0..=6u8 {
            q = base;
            q.stage = stage;
            assert_eq!(rt(q).unwrap().stage, stage);
        }
        for complete in [false, true] {
            q = base;
            q.complete = complete;
            assert_eq!(rt(q).unwrap().complete, complete);
        }
        // RST boundaries and the -31 sentinel.
        for v in [-30i8, 0, 30, NO_RST] {
            q = base;
            q.rst_sent = v;
            q.rst_rcvd = v;
            let got = rt(q).unwrap();
            assert_eq!((got.rst_sent, got.rst_rcvd), (v, v));
        }
        // Grid boundaries and the empty sentinel.
        for g in [*b"AA00", *b"RR99", *b"OL63"] {
            q = base;
            q.my_grid = g;
            assert_eq!(rt(q).unwrap().my_grid, g);
        }
        q = base;
        q.my_grid = [0; 4];
        q.peer_grid = [0; 4];
        let got = rt(q).unwrap();
        assert_eq!((got.my_grid, got.peer_grid), ([0; 4], [0; 4]));
        // Frequency/offset boundaries and zero sentinels.
        for v in [0u32, 1, u32::MAX] {
            q = base;
            q.tx_freq_hz = v;
            q.rx_carrier_hz = v;
            let got = rt(q).unwrap();
            assert_eq!((got.tx_freq_hz, got.rx_carrier_hz), (v, v));
        }
        for v in [0u16, TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ] {
            q = base;
            q.tx_offset_hz = v;
            q.rx_offset_hz = v;
            let got = rt(q).unwrap();
            assert_eq!((got.tx_offset_hz, got.rx_offset_hz), (v, v));
        }
        // Protocol and propagation modes.
        for p in [FtxProto::Ft8, FtxProto::Ft4] {
            q = base;
            q.proto = p;
            q.prop = FtxProp::Terrestrial;
            q.submode = 0;
            let got = rt(q).unwrap();
            assert_eq!((got.proto, got.prop, got.submode), (p, FtxProp::Terrestrial, 0));
        }
        // Satellite submode 0 (unregistered), 1 (RS-44), 31, and a value missing from the table.
        for s in [0u8, 1, 7, 31] {
            q = base;
            q.prop = FtxProp::Satellite;
            q.submode = s;
            let got = rt(q).unwrap();
            assert_eq!((got.prop, got.submode), (FtxProp::Satellite, s));
        }
        assert_eq!(submode_name(7), None, "a non-zero value missing from the table reads as unknown");
    }

    #[test]
    fn submode_lookup_round_trips_through_a_record() {
        assert_eq!(submode_of_norad(44_909), 1, "RS-44");
        assert_eq!(submode_of_norad(1), 0, "an unregistered NORAD writes 0");
        let mut q = filled_record();
        q.prop = FtxProp::Satellite;
        q.submode = submode_of_norad(44_909);
        let got = decode_record(&encode_record(&q).unwrap()).unwrap();
        assert_eq!(got.submode, 1);
        assert_eq!(submode_name(got.submode), Some("RS-44"));
        q.submode = submode_of_norad(1);
        assert_eq!(decode_record(&encode_record(&q).unwrap()).unwrap().submode, 0);
        q.submode = 9;
        let mystery = decode_record(&encode_record(&q).unwrap()).unwrap();
        assert_eq!(mystery.submode, 9);
        assert_eq!(submode_name(mystery.submode), None, "unknown satellite identity");
    }

    #[test]
    fn record_rejects_each_invalid_field() {
        let base = filled_record();
        let bad = |q: FtxQso| encode_record(&q).is_none();
        let mut q = base;
        q.start_time = 0;
        assert!(bad(q), "start 0");
        q = base;
        q.stage = 7;
        assert!(bad(q), "stage 7");
        q.stage = 15;
        assert!(bad(q), "stage 15");
        q = base;
        q.rst_sent = -32;
        assert!(bad(q), "rst sent -32");
        q = base;
        q.rst_rcvd = 31;
        assert!(bad(q), "rst rcvd 31");
        q = base;
        q.my_call = StrBuf::EMPTY;
        assert!(bad(q), "empty my_call");
        q = base;
        q.peer_call = StrBuf::from_bytes(b"k1abc");
        assert!(bad(q), "lowercase peer_call");
        q = base;
        q.peer_call = StrBuf::from_bytes(b"K1-ABC");
        assert!(bad(q), "illegal call character");
        q = base;
        q.tx_offset_hz = 99;
        assert!(bad(q), "tx offset below 100");
        q = base;
        q.tx_offset_hz = 2601;
        assert!(bad(q), "tx offset above 2600");
        q = base;
        q.rx_offset_hz = 99;
        assert!(bad(q), "rx offset below 100");
        q = base;
        q.rx_offset_hz = 2601;
        assert!(bad(q), "rx offset above 2600");
        q = base;
        q.my_grid = *b"AS00"; // second field letter past R
        assert!(bad(q), "bad grid character");
        q = base;
        q.prop = FtxProp::Terrestrial;
        q.submode = 1;
        assert!(bad(q), "ground with a submode");
        // Grid codes 32400..=0xFFFE reject; 0xFFFF stays the empty sentinel.
        let mut raw = encode_record(&base).unwrap();
        let mut f = [0u8; FIELD_LEN];
        f.copy_from_slice(&raw[FIELD_OFF..FIELD_OFF + FIELD_LEN]);
        put_bits(&mut f, 253, 32_400, 16);
        raw[FIELD_OFF..FIELD_OFF + FIELD_LEN].copy_from_slice(&f);
        assert!(decode_record(&raw).is_none(), "grid index 32400");
        put_bits(&mut f, 253, 0xFFFE, 16);
        raw[FIELD_OFF..FIELD_OFF + FIELD_LEN].copy_from_slice(&f);
        assert!(decode_record(&raw).is_none(), "grid index 0xFFFE");
        // Reserved protocol and propagation values (2..=7) reject.
        for (bit, val) in [(381usize, 2u32), (381, 7), (384, 2), (384, 7)] {
            let mut raw = encode_record(&base).unwrap();
            let mut f = [0u8; FIELD_LEN];
            f.copy_from_slice(&raw[FIELD_OFF..FIELD_OFF + FIELD_LEN]);
            put_bits(&mut f, bit, val, 3);
            raw[FIELD_OFF..FIELD_OFF + FIELD_LEN].copy_from_slice(&f);
            assert!(decode_record(&raw).is_none(), "reserved field at bit {bit} = {val}");
        }
    }

    #[test]
    fn legacy_53_byte_link_record_is_rejected() {
        let q = filled_record();
        let b = encode_link(&q).unwrap();
        assert_eq!(b.len(), 64);
        assert!(decode_link(&b[..53]).is_none(), "the old 53-byte link record is refused");
        assert!(decode_link(&b[..52]).is_none(), "the older 52-byte link record is refused");
        assert!(decode_link(&b[..63]).is_none(), "a truncated record is refused");
    }

    #[test]
    fn merged_keeps_older_nonzero_tx_rx_fields_and_ors_complete() {
        let mut old = filled_record();
        old.complete = false;
        old.tx_freq_hz = 145_991_500;
        old.tx_offset_hz = 1500;
        old.rx_carrier_hz = 435_640_120;
        old.rx_offset_hz = 1200;
        old.end_time = old.start_time + 30;
        let mut newer = old;
        newer.complete = true;
        newer.tx_freq_hz = 0;
        newer.tx_offset_hz = 0;
        newer.rx_carrier_hz = 0;
        newer.rx_offset_hz = 0;
        newer.stage = 6;
        newer.end_time = old.start_time + 60;
        let m = old.merged(newer);
        assert!(m.complete);
        assert_eq!((m.tx_freq_hz, m.tx_offset_hz), (145_991_500, 1500));
        assert_eq!((m.rx_carrier_hz, m.rx_offset_hz), (435_640_120, 1200));
        assert_eq!((m.stage, m.end_time), (6, old.start_time + 60));
        let mut older_complete = old;
        older_complete.complete = true;
        let mut newer_unfinished = old;
        newer_unfinished.complete = false;
        assert!(older_complete.merged(newer_unfinished).complete, "completion is sticky");
    }

    #[test]
    fn merged_never_moves_a_newer_nonzero_field_back() {
        let old = filled_record();
        let mut newer = old;
        newer.tx_freq_hz = 145_991_600;
        newer.tx_offset_hz = 1300;
        newer.rx_carrier_hz = 435_640_130;
        newer.rx_offset_hz = 1400;
        let m = old.merged(newer);
        assert_eq!((m.tx_freq_hz, m.tx_offset_hz), (145_991_600, 1300));
        assert_eq!((m.rx_carrier_hz, m.rx_offset_hz), (435_640_130, 1400));
    }

    #[test]
    fn clamp_helpers_keep_out_of_range_rst_and_offset_readable() {
        for (raw, want) in [(35i8, 30i8), (31, 30), (-99, -30), (NO_RST, NO_RST), (-30, -30), (30, 30)] {
            assert_eq!(clamp_rst(raw), want, "rst {raw}");
        }
        for (raw, want) in [(2700u16, 2600u16), (0, 0), (50, 100), (99, 100), (100, 100), (2600, 2600), (u16::MAX, 2600)] {
            assert_eq!(clamp_offset_hz(raw), want, "offset {raw}");
        }
        for (raw, want) in [(35i8, 30i8), (31, 30), (-99, -30), (NO_RST, NO_RST)] {
            let mut q = filled_record();
            q.rst_rcvd = clamp_rst(raw);
            assert_eq!(q.rst_rcvd, want, "rst_rcvd {raw}");
            let bytes = encode_record(&q).expect("clamped record encodes");
            assert_eq!(decode_record(&bytes).expect("record reads back").rst_rcvd, want);
        }
        for (raw, want) in [(2700u16, 2600u16), (0, 0), (50, 100)] {
            let mut q = filled_record();
            q.rx_offset_hz = clamp_offset_hz(raw);
            assert_eq!(q.rx_offset_hz, want, "rx offset {raw}");
            let bytes = encode_record(&q).expect("clamped record encodes");
            assert_eq!(decode_record(&bytes).expect("record reads back").rx_offset_hz, want);
        }
    }

    #[test]
    fn record_ok_and_encode_record_reject_invalid_records() {
        let base = filled_record();
        let reject = |name: &str, q: FtxQso| {
            assert!(!record_ok(&q), "{name}: record_ok");
            assert!(encode_record(&q).is_none(), "{name}: encode_record");
        };
        let mut q = base;
        q.peer_call = StrBuf::from_bytes(b"...");
        reject("peer call with dots", q);
        q = base;
        q.my_call = StrBuf::EMPTY;
        reject("empty my_call", q);
        q = base;
        q.peer_call = StrBuf::EMPTY;
        reject("empty peer_call", q);
        q = base;
        q.start_time = 0;
        reject("start_time 0", q);
        q = base;
        q.stage = 7;
        reject("stage 7", q);
        q = base;
        q.rst_sent = -32;
        reject("rst_sent -32", q);
        q = base;
        q.rst_rcvd = 31;
        reject("rst_rcvd 31", q);
        for grid in [*b"AS00", *b"A100", *b"OL6 ", *b"ol63"] {
            q = base;
            q.peer_grid = grid;
            reject("bad peer grid", q);
        }
        for offset in [1u16, 99, 2601] {
            q = base;
            q.tx_offset_hz = offset;
            reject("tx offset", q);
            q = base;
            q.rx_offset_hz = offset;
            reject("rx offset", q);
        }
        // FtxProto/FtxProp are two-variant enums: no out-of-range value can be put in a valid FtxQso
        // without UB, so the reserved protocol/propagation bytes are checked through the record layout.
        for (bit, val) in [(381usize, 2u32), (381, 7), (384, 2), (384, 7)] {
            let mut raw = encode_record(&base).expect("valid");
            let mut f = [0u8; FIELD_LEN];
            f.copy_from_slice(&raw[FIELD_OFF..FIELD_OFF + FIELD_LEN]);
            put_bits(&mut f, bit, val, 3);
            raw[FIELD_OFF..FIELD_OFF + FIELD_LEN].copy_from_slice(&f);
            assert!(decode_record(&raw).is_none(), "reserved field at bit {bit} = {val}");
        }
        q = base;
        q.prop = FtxProp::Terrestrial;
        q.submode = 1;
        reject("ground with submode", q);
    }
}
