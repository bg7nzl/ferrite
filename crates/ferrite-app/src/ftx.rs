//! FT8 monitor, `ft8d`-aligned QSO engine, and pure-carrier Vernier TX (MENU 0 4 1).
//!
//! Decoded and transmitted lines, the 22-bit callsign hash ring, and the [`ferrite_core::ftx_qso::StatelessEngine`]
//! live in [`FtxLive`] beside the ACARS list (the store's `extra`), never in `App` and never in flash.
//! Persistent QSO records live in SPI flash (`FTX_QSO`) through [`crate::data::Data`] and [`Op::PutFtxQso`].

use core::cell::RefCell;
use ferrite_core::freq::{mhz, Freq10};
use ferrite_core::ftx_qso::{
    band_id, build_cq_msg, next_tx_slot, parse_grid4, parse_rx_text, submode_of_norad, AutoLevel, CqState, DecodedMsg,
    EngineOut, FtxProp, FtxQso, StatelessEngine, MsgMeta, MsgType, QsoCtx, TxResponse, CQ_MAX_REPEATS,
    TX_DELTA_MAX_HZ, TX_DELTA_MIN_HZ,
};
use ferrite_core::ftx_state::{log_record, Engine, Qso, Reply, RxResult};
use ferrite_core::ftx_ft4;
use ferrite_core::ftx_tx::{pack_tones, FT8_END_MS, FT8_MAX_START_MS, FT8_TONES};
use ferrite_core::keys::{Key, PTT_B};
use ferrite_core::lease::RENEW_MS;
use ferrite_core::msg::{FtxDspCfg, FtxMode, FtxProto, LiveAll, ModeLive, RadioCmd, SatTxMiss};
use ferrite_core::sat::{Sat, Transponder};
use ferrite_core::txplan;
use esftx::CallsignTable;

use crate::data::{Data, Op};
use crate::ftx_sat::{
    dial_down, mirror_tone, valid_pair, DopplerPlan, SatDoppler, SatProfile, SlopeProvenance,
    SlopeResidual, SubRing, NO_SLOT, RETUNE_LEAD_MS, RS44_PROFILE, RX_LEAD_MS, SLOPE_REF_SYMBOL, SLOPE_UNKNOWN_Q8,
    SUB_UNKNOWN, WINDOW_MARGIN_MS,
};
use crate::screens::activity::Mode;
use crate::screens::ftx::Ftx;
use crate::screens::lists::grid;
use crate::screens::Screen;
use crate::settings::QsoMode;
use crate::App;

/// Rows kept, oldest first (the screen shows 12 at once). The newest title is rewritten until a line lands under it.
pub const KEEP: usize = 16;
/// Characters kept per FT8 line (`<11-char> <11-char> R-15` is 28).
pub const TEXT_CAP: usize = 28;
/// Callsigns remembered for hash resolution (`CallsignTable<16>`).
const HASH_CAP: usize = 16;
/// Consecutive slot boundaries a State exchange may have a due frame refused before key-up (the TX plan says
/// no, PTT is held, the battery is cut) before the exchange is dropped. An unsendable QSO must not retry and
/// toast for ever.
const STATE_STARVE_SLOTS: u8 = 3;
/// PTT2 (PTT_B) on RS-44 in State: how long the press must stay down before the carrier session starts.
const CARRIER_HOLD_MS: u32 = 1_000;
/// Carrier duty cycle (bench-calibrated, FTX PTT2 carrier plan §9 bench item 1): keyed for `CARRIER_ON_MS`,
/// then off until `CARRIER_PERIOD_MS` after the window's start.
const CARRIER_ON_MS: u16 = 750;
const CARRIER_PERIOD_MS: u32 = 1_000;
/// One 10 Hz `Freq10` step carried in `SatCarrier.audio_hz`: `audio_hz == 0` is the stop command, so the
/// 10 Hz is added back into the audio field and taken out of `FtxDoppler.start_chz` (same split as the frame).
const CARRIER_AUDIO_HZ: u16 = 10;
/// The mirrored tone for written FT4 tone 0 on RS-44's inverting transponder (`mirror_tone(0)`).
const CARRIER_TONE: u8 = 3;
/// Carrier session phases: PTT2 held under 1 s, a keyed window, or the gap between windows.
const CARRIER_HOLD: u8 = 0;
const CARRIER_ON: u8 = 1;
const CARRIER_OFF: u8 = 2;
/// TX log hook states: these survive `in_flight` clears so a frame that keyed but never got its record written
/// is counted once when it leaves flight (or when the next frame launches over it).
const TX_LOG_NONE: u8 = 0;
const TX_LOG_LAUNCHED: u8 = 1;
const TX_LOG_KEYED: u8 = 2;
const TX_LOG_SUBMITTED: u8 = 3;
/// NRRW centres (Hz). Each window is about ±400 Hz; the 400 Hz step overlaps the next by half.
/// 500 Hz is the lowest centre esftx will tune (500 Hz from DC). The middle one is the default.
pub const WIDE_WINDOWS: [u16; 6] = [500, 800, 1_200, 1_600, 2_000, 2_400];
/// 1 200 Hz, the middle NRRW window.
pub const WIDE_DEFAULT: u8 = 2;

/// One preset dial in a protocol's band table: a ground frequency or a satellite item. Every `match` on this
/// type stays exhaustive (no `_` arm), so a new variant makes the compiler list every place to touch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FtxBand {
    Ground { freq: Freq10, label: &'static str },
    Sat(&'static SatProfile),
}

/// The table frequency for a satellite item: RS-44's standard pair at `sub = 0` (435.610 MHz). It is only a
/// stand-in for callers with no App/record (band filters, readback); the live dial is [`sat_dial`].
pub const SAT_BAND_FREQ: Freq10 = 43_561_000;

/// The FTX operating mode: FT8, FT4 or a satellite (whose air protocol is FT4). The screen state derives it
/// from `(ft4, sat)`; a pending switch carries it in `pending`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FtxOp {
    Ft8,
    Ft4,
    Sat,
}

impl FtxOp {
    /// The air protocol: SAT uses FT4.
    pub const fn proto(self) -> FtxProto {
        match self {
            FtxOp::Ft8 => FtxProto::Ft8,
            FtxOp::Ft4 | FtxOp::Sat => FtxProto::Ft4,
        }
    }

    /// The settings row's value and badge name.
    pub const fn name(self) -> &'static str {
        match self {
            FtxOp::Ft8 => "FT8",
            FtxOp::Ft4 => "FT4",
            FtxOp::Sat => "SAT",
        }
    }
}

impl FtxBand {
    pub const fn freq(self) -> Freq10 {
        match self {
            FtxBand::Ground { freq, .. } => freq,
            FtxBand::Sat(_) => SAT_BAND_FREQ,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            FtxBand::Ground { label, .. } => label,
            FtxBand::Sat(p) => p.name,
        }
    }
}

/// Standard FT8 dial frequencies (10 Hz units) and the band each one is known by. ◀▶ walks this table.
/// Nothing here reads or writes slot A.
pub const FT8_BANDS: [FtxBand; 19] = [
    FtxBand::Ground { freq: 184_000, label: "160m" },
    FtxBand::Ground { freq: 353_100, label: "80m" },
    FtxBand::Ground { freq: 357_300, label: "80m" },
    FtxBand::Ground { freq: 535_700, label: "60m" },
    FtxBand::Ground { freq: 704_100, label: "40m" },
    FtxBand::Ground { freq: 707_400, label: "40m" },
    FtxBand::Ground { freq: 1_013_600, label: "30m" },
    FtxBand::Ground { freq: 1_407_400, label: "20m" },
    FtxBand::Ground { freq: 1_810_000, label: "17m" },
    FtxBand::Ground { freq: 2_107_400, label: "15m" },
    FtxBand::Ground { freq: 2_491_500, label: "12m" },
    FtxBand::Ground { freq: 2_807_400, label: "10m" },
    FtxBand::Ground { freq: 5_031_300, label: "6m" },
    FtxBand::Ground { freq: 5_032_300, label: "6m" },
    FtxBand::Ground { freq: 14_417_400, label: "2m" },
    FtxBand::Ground { freq: 14_446_000, label: "2m" },
    FtxBand::Ground { freq: 22_217_400, label: "1.25m" },
    FtxBand::Ground { freq: 43_051_000, label: "70cm" },
    FtxBand::Ground { freq: 43_217_400, label: "70cm" },
];
/// Standard FT4 dial frequencies (10 Hz units) and their band labels.
pub const FT4_BANDS: [FtxBand; 10] = [
    FtxBand::Ground { freq: 357_500, label: "80m" },
    FtxBand::Ground { freq: 704_750, label: "40m" },
    FtxBand::Ground { freq: 1_014_000, label: "30m" },
    FtxBand::Ground { freq: 1_408_000, label: "20m" },
    FtxBand::Ground { freq: 1_810_400, label: "17m" },
    FtxBand::Ground { freq: 2_114_000, label: "15m" },
    FtxBand::Ground { freq: 2_491_900, label: "12m" },
    FtxBand::Ground { freq: 2_818_000, label: "10m" },
    FtxBand::Ground { freq: 5_031_800, label: "6m" },
    FtxBand::Ground { freq: 14_417_000, label: "2m" },
];
/// Satellites with a built-in profile, beside the per-protocol dial tables.
pub const SATS: [FtxBand; 1] = [FtxBand::Sat(&RS44_PROFILE)];
/// 20 m, 14.074 MHz: index 7 of [`FT8_BANDS`].
pub const BAND_DEFAULT: u8 = 7;
/// 20 m, 14.080 MHz: index 3 of [`FT4_BANDS`].
pub const FT4_BAND_DEFAULT: u8 = 3;
/// BK4829 Zero-IF starts here (10 Hz units). Below it the SI4732 sideband is already upright.
const ZIF_HZ: Freq10 = 2_400_000;
/// FT4's mixer centre. The receiver's default 1_500 Hz keeps its image out of the passband; usable audio is
/// about 167-2_833 Hz, so the app sets it explicitly rather than reusing FT8's windowed centres.
pub(crate) const FT4_CENTER_HZ: u16 = 1_500;
/// FT4's DT bias from the receiver (`start_hop` is the symbol-0 analysis window: one 24 ms hop plus the
/// anti-alias group delay). The app subtracts it before rounding to WSJT-X tenths.
pub(crate) const FT4_DT_BIAS_MS: i32 = 37;

const KIND_HEARD: u8 = 0;
const KIND_TITLE: u8 = 1;
const KIND_TX: u8 = 2;

const FLAG_ODD: u8 = 1 << 0;
const FLAG_TO_ME: u8 = 1 << 1;
const FLAG_CALL_WORKED: u8 = 1 << 2;
const FLAG_GRID_WORKED: u8 = 1 << 3;
const FLAG_HAS_GRID: u8 = 1 << 4;
/// A satellite-item decoded row: `Msg.sub` is its sub-dial attribution (`SUB_UNKNOWN` when unprovable).
const FLAG_SAT: u8 = 1 << 5;
const FLAG_UNSTRUCTURED: u8 = 1 << 6;

/// The ground preset dials `proto` walks. Each protocol has its own table, so an index means different
/// frequencies. Persistent settings and the band filters use only this ground layer.
pub fn bands(proto: FtxProto) -> &'static [FtxBand] {
    match proto {
        FtxProto::Ft8 => &FT8_BANDS,
        FtxProto::Ft4 => &FT4_BANDS,
    }
}

/// `proto`'s 20 m dial index.
pub fn default_index(proto: FtxProto) -> u8 {
    match proto {
        FtxProto::Ft8 => BAND_DEFAULT,
        FtxProto::Ft4 => FT4_BAND_DEFAULT,
    }
}

/// The preset dials `op` walks: FT8 and FT4 use their ground tables, SAT uses [`SATS`].
pub fn bands_of(op: FtxOp) -> &'static [FtxBand] {
    match op {
        FtxOp::Ft8 => &FT8_BANDS,
        FtxOp::Ft4 => &FT4_BANDS,
        FtxOp::Sat => &SATS,
    }
}

/// `op`'s default dial index: 20 m on the ground, the first satellite in SAT mode.
pub const fn default_index_of(op: FtxOp) -> u8 {
    match op {
        FtxOp::Ft8 => BAND_DEFAULT,
        FtxOp::Ft4 => FT4_BAND_DEFAULT,
        FtxOp::Sat => 0,
    }
}

/// The operating mode the saved settings target: a satellite record selects SAT, otherwise the air
/// protocol picks FT4 or FT8.
pub fn op_from_settings(proto: u8, prop: u8) -> FtxOp {
    if FtxProp::from_byte(prop) == FtxProp::Satellite {
        FtxOp::Sat
    } else if FtxProto::from_byte(proto) == FtxProto::Ft4 {
        FtxOp::Ft4
    } else {
        FtxOp::Ft8
    }
}

/// The DSP band token for the satellite at `index` in [`SATS`]: `0x80 | index`, outside FT8's and FT4's
/// ground indices (0..=18 and 0..=9), so each satellite resets the shared receiver when selected.
pub const fn sat_band_token(index: u8) -> u8 {
    0x80 | index
}

/// The index in [`SATS`] whose profile has `norad`, if any.
pub fn sat_index_of(norad: u32) -> Option<u8> {
    SATS.iter()
        .position(|b| matches!(b, FtxBand::Sat(p) if p.norad == norad))
        .and_then(|i| u8::try_from(i).ok())
}

/// The satellite profile at `index` in [`SATS`], falling back to the first entry.
pub fn sat_profile_at(index: u8) -> &'static SatProfile {
    match SATS.get(usize::from(index)).unwrap_or(&SATS[0]) {
        FtxBand::Sat(p) => p,
        FtxBand::Ground { .. } => &RS44_PROFILE,
    }
}

/// Resolve a saved NORAD id to its [`SATS`] index; an unknown id falls back to the first entry and is
/// written back into `norad`.
pub fn resolve_sat_index(norad: &mut u32) -> u8 {
    match sat_index_of(*norad) {
        Some(i) => i,
        None => {
            *norad = sat_profile_at(0).norad;
            0
        }
    }
}

/// The FT4 tag in [`crate::settings::Settings::ftx_band`], bit 7. Bits 0..6 hold `1 + band index`.
const BAND_FT4: u8 = 0x80;

/// The saved-band byte for `proto`'s `band` item, or 0 for the protocol's default.
pub fn encode_band(proto: FtxProto, band: u8) -> u8 {
    let tag = if proto == FtxProto::Ft4 { BAND_FT4 } else { 0 };
    tag | (band.saturating_add(1) & 0x7f)
}

/// The band item `saved` selects for `proto`: the saved one when its protocol tag and index are valid, else
/// the protocol's default. Never panics.
pub fn saved_band(proto: FtxProto, saved: u8) -> u8 {
    let tag = if proto == FtxProto::Ft4 { BAND_FT4 } else { 0 };
    let n = saved & 0x7f;
    if saved & BAND_FT4 == tag && n != 0 && usize::from(n - 1) < bands(proto).len() {
        n - 1
    } else {
        default_index(proto)
    }
}

/// Bring a damaged [`crate::settings::Settings::ftx_band`] byte back to 0 (no preference, the protocol's
/// default).
pub fn sanitize_band(saved: u8) -> u8 {
    let proto = if saved & BAND_FT4 != 0 { FtxProto::Ft4 } else { FtxProto::Ft8 };
    let n = saved & 0x7f;
    if n != 0 && usize::from(n - 1) < bands(proto).len() {
        saved
    } else {
        0
    }
}

/// Item `i` of `proto`'s ground table, or its default item when `i` is out of range (a stale index from the
/// other table). Never wraps to another frequency and never panics.
pub fn item(proto: FtxProto, i: u8) -> &'static FtxBand {
    let table = bands(proto);
    table.get(usize::from(i)).unwrap_or(&table[usize::from(default_index(proto))])
}

/// Item `i` of `op`'s table (ground table or [`SATS`]), or its default item when out of range.
pub fn item_of(op: FtxOp, i: u8) -> &'static FtxBand {
    match op {
        FtxOp::Ft8 => item(FtxProto::Ft8, i),
        FtxOp::Ft4 => item(FtxProto::Ft4, i),
        FtxOp::Sat => {
            if usize::from(i) < SATS.len() {
                &SATS[usize::from(i)]
            } else {
                &SATS[0]
            }
        }
    }
}

/// The dial frequency for `s`'s active mode and selected item. A satellite item adds its standard-pair
/// sub-dial offset to [`SAT_BAND_FREQ`]; callers with the App and record use [`sat_dial`] instead.
pub fn rx_freq(s: &Ftx) -> Freq10 {
    match *item_of(s.op(), s.band) {
        FtxBand::Ground { freq, .. } => freq,
        FtxBand::Sat(p) => SAT_BAND_FREQ.saturating_add(u32::from(s.sub) * u32::from(p.step_10)),
    }
}

/// The band label for `s`'s active mode and selected item.
pub fn band_label(s: &Ftx) -> &'static str {
    item_of(s.op(), s.band).label()
}

/// The satellite profile of `s`'s selected satellite item when the screen is in SAT mode.
pub fn sat_profile(s: &Ftx) -> Option<&'static SatProfile> {
    if !is_sat(s) {
        return None;
    }
    match *item_of(FtxOp::Sat, s.band) {
        FtxBand::Sat(p) => Some(p),
        FtxBand::Ground { .. } => None,
    }
}

/// Whether `s` is in SAT mode.
pub fn is_sat(s: &Ftx) -> bool {
    s.op() == FtxOp::Sat
}

/// Pack a frame's protocol/propagation/submode into [`InFlight::op`]: proto bit 0, prop bit 1,
/// submode bits 2..6.
pub(crate) fn pack_op(proto: FtxProto, prop: FtxProp, submode: u8) -> u8 {
    ((proto as u8) & 1) | ((prop.byte() & 1) << 1) | ((submode & 0x1F) << 2)
}

/// [`pack_op`] back.
pub(crate) fn unpack_op(op: u8) -> (FtxProto, FtxProp, u8) {
    (FtxProto::from_byte(op & 1), FtxProp::from_byte((op >> 1) & 1), (op >> 2) & 0x1F)
}

/// The protocol, propagation mode and submode of the screen `s` (the band table still decides whether it is
/// a satellite item until the mode-layer task).
fn screen_fields(s: &Ftx) -> (FtxProto, FtxProp, u8) {
    let proto = s.proto();
    let prop = if is_sat(s) { FtxProp::Satellite } else { FtxProp::Terrestrial };
    let submode = sat_profile(s).map_or(0, |p| submode_of_norad(p.norad));
    (proto, prop, submode)
}

/// [`screen_fields`] packed for [`InFlight::op`].
fn screen_op(s: &Ftx) -> u8 {
    let (proto, prop, submode) = screen_fields(s);
    pack_op(proto, prop, submode)
}

/// Keep `Inner.rx_carrier_hz` at the ground receiver's current dial (`FtxRx { freq } * 10`) when the screen
/// changed without a store handle at the `FtxRx` dispatch. Satellite items keep the `SatRx` carrier set by
/// `sat_send_tune` (it includes the frame-start downlink Doppler).
fn sync_ground_rx(live: &FtxLive, s: &Ftx) {
    if !is_sat(s) {
        let hz = rx_freq(s).saturating_mul(10);
        live.0.borrow_mut().rx_carrier_hz = hz;
    }
}

/// NRRW centres. Stream does not tune them; the list is still the reported default until `#` selects NRRW.
pub fn windows(mode: FtxMode) -> &'static [u16] {
    let _ = mode;
    &WIDE_WINDOWS
}

/// Middle window. Stream keeps it until `#` selects NRRW.
pub fn window_default(mode: FtxMode) -> u8 {
    let _ = mode;
    WIDE_DEFAULT
}

/// Window `i` of [`windows`], wrapping.
pub fn center_hz(mode: FtxMode, i: u8) -> u16 {
    let w = windows(mode);
    w[i as usize % w.len()]
}

/// Tone inversion for the decoder. Below 24 MHz the SI4732 selects USB or LSB itself; from 24 MHz up the
/// BK4829 zero-IF receiver flips the spectrum when LSB is picked.
pub fn invert(lsb: bool, freq: Freq10) -> bool {
    lsb && freq >= ZIF_HZ
}

/// One decoded FT8 line shown on the screen, with `ft8d` worked/to-me/odd flags for colouring and strikethrough.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    pub snr: i8,
    /// WSJT-X DT in tenths of a second (`0` = +0.5 s after the UTC slot, clamped to `-99..=99`).
    pub dt: i8,
    pub hz: u16,
    pub slot_id: u16,
    pub odd: bool,
    pub to_me: bool,
    pub call_worked: bool,
    pub grid_worked: bool,
    pub has_grid: bool,
    pub text: [u8; TEXT_CAP],
    pub len: u8,
}

/// One row of the FT8 list: a UTC slot title, a decoded FT8 message, or a transmitted frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Title([u8; TEXT_CAP], u8),
    Heard(Heard),
    Tx { hz: u16, text: [u8; TEXT_CAP], len: u8 },
}

impl Heard {
    pub fn text(&self) -> &[u8] {
        &self.text[..self.len as usize]
    }

    /// A CQ, including `CQ DX` and the other directed calls.
    pub fn is_cq(&self) -> bool {
        self.text().starts_with(b"CQ")
    }
}

#[derive(Clone, Copy)]
struct Msg {
    snr: i8,
    dt: i8,
    len: u8,
    hz: u16,
    /// The protocol's own slot number, for parity and the QSO engine.
    slot_id: u16,
    /// The 7.5 s UTC slot number, only for ordering titles and placing decodes. FT8 maps its 15 s slot to
    /// `2 * slot`; FT4 already uses the 7.5 s slot. Monotonic across a protocol switch.
    ord: u32,
    kind: u8,
    flags: u8,
    /// Sub-dial attribution for a satellite row (`SUB_UNKNOWN` when unprovable); 0 on ground rows. Fits this
    /// struct's padding, so the list stays 44 B per row.
    sub: u8,
    text: [u8; TEXT_CAP],
}

const _: () = assert!(core::mem::size_of::<Msg>() == 44);

/// Metadata carried with one decoded row: its sub attribution/satellite flag and whether the QSO engines may
/// consume it automatically.
#[derive(Clone, Copy)]
pub(crate) struct RowAttr {
    sub: u8,
    sat: bool,
    feed: bool,
    /// The dial frequency in 10 Hz units for the log record (0 for injected rows, which never log).
    freq: Freq10,
}

/// Result of one decoded-row insertion: whether a new row was appended, and whether an own satellite decode
/// was accepted (new row or stronger duplicate) so `heard` may record its residual.
pub(crate) struct PushOutcome {
    pub appended: bool,
    pub own_accepted: bool,
    state_rx: Option<MsgMeta>,
}

impl Msg {
    const EMPTY: Self = Self {
        snr: 0,
        dt: 0,
        len: 0,
        hz: 0,
        slot_id: 0,
        ord: 0,
        kind: KIND_HEARD,
        flags: 0,
        sub: 0,
        text: [0; TEXT_CAP],
    };

    fn heard(self) -> Heard {
        Heard {
            snr: self.snr,
            dt: self.dt,
            hz: self.hz,
            slot_id: self.slot_id,
            odd: self.flags & FLAG_ODD != 0,
            to_me: self.flags & FLAG_TO_ME != 0,
            call_worked: self.flags & FLAG_CALL_WORKED != 0,
            grid_worked: self.flags & FLAG_GRID_WORKED != 0,
            has_grid: self.flags & FLAG_HAS_GRID != 0,
            text: self.text,
            len: self.len,
        }
    }
}

/// The two QSO engines, one at a time. The enum takes its discriminant from a niche in [`StatelessEngine`]'s
/// `bool`s, so the `Stateless` variant is exactly `StatelessEngine` plus its four control bytes and the switch
/// adds no dispatch field; the hot paths `match` on it, never `dyn`.
// The largest engine is inlined on purpose: its `bool` niche holds the variant, so there is no extra
// discriminant byte and no boxing. Boxing would add indirection and eat phase 4's size budget.
#[allow(clippy::large_enum_variant)]
enum QsoEngine {
    /// `ft8d`-aligned per-reply engine plus its CQ/Auto control state.
    Stateless {
        engine: StatelessEngine,
        auto_level: AutoLevel,
        cq_state: CqState,
        cq_repeats: u8,
        cq_needs_rearm: bool,
    },
    /// One WSJT-X-style exchange at a time.
    State { engine: Engine },
}

impl QsoEngine {
    const fn stateless() -> Self {
        Self::Stateless {
            engine: StatelessEngine::new(),
            auto_level: AutoLevel::Off,
            cq_state: CqState::Off,
            cq_repeats: 0,
            cq_needs_rearm: false,
        }
    }

    const fn state() -> Self {
        Self::State { engine: Engine::new() }
    }

    fn mode(&self) -> QsoMode {
        match self {
            Self::Stateless { .. } => QsoMode::Stateless,
            Self::State { .. } => QsoMode::State,
        }
    }

    fn peer_grid(&self, call: &[u8]) -> Option<[u8; 4]> {
        match self {
            Self::Stateless { engine, .. } => engine.peer_grid(call),
            Self::State { .. } => None,
        }
    }

    fn auto_level(&self) -> AutoLevel {
        match self {
            Self::Stateless { auto_level, .. } => *auto_level,
            Self::State { .. } => AutoLevel::Off,
        }
    }

    fn cq_state(&self) -> (CqState, u8) {
        match self {
            Self::Stateless { cq_state, cq_repeats, .. } => (*cq_state, *cq_repeats),
            Self::State { engine } => {
                if engine.is_calling_cq() {
                    (if engine.cq_odd { CqState::Odd } else { CqState::Even }, engine.cq_left)
                } else {
                    (CqState::Off, 0)
                }
            }
        }
    }

    fn has_target(&self) -> bool {
        match self {
            Self::Stateless { engine, cq_state, .. } => engine.has_target || *cq_state != CqState::Off,
            Self::State { engine } => engine.qso.is_some() || engine.cq_left > 0,
        }
    }
}

#[derive(Clone, Copy)]
struct InFlight {
    resp: TxResponse,
    /// The slot low 16 bits the frame was launched in. A frame never outlives its slot (FT8 truncates at
    /// `FT8_END_MS`, FT4's latest late start still ends before its 7.5 s boundary), so a later slot means no
    /// `tx_done` can legitimately arrive for this frame.
    slot: u16,
    tx_hz: u16,
    start_elapsed_ms: u16,
    /// Satellite frame's downlink dial for its log record (`0` for a ground frame, which logs from the
    /// current item at completion as before).
    freq: Freq10,
    /// Actual transmitted carrier at the frame start, Hz (the QSO record's `tx_freq_hz`).
    tx_rf_hz: u32,
    /// That frame's packed `proto` (1) + `prop` (1) + `submode` (5), see [`pack_op`].
    op: u8,
    /// An XIT-search frame. Its completion must not advance a QSO or write a log.
    scan: bool,
}

/// One PTT2 pulsed-carrier hold/session on the RS-44 satellite item in State.
#[derive(Clone, Copy)]
struct Carrier {
    /// `app.now()` when PTT2 went down.
    down_ms: u32,
    /// `app.now()` when the session started (the session timeout runs from here).
    session_ms: u32,
    /// `app.now()` of the next phase transition (window end while `On`, next window start while `Off`).
    next_ms: u32,
    /// The audio/downlink offset snapshot at session start, fixed for the whole session.
    tx_hz: u16,
    /// The firmware's `ModeLive::Sat.miss` counter at session start (read only; never written here).
    miss_at: u8,
    /// The firmware's `live.tx.refusals` counter at session start.
    refusals_at: u8,
    /// [`CARRIER_HOLD`], [`CARRIER_ON`] or [`CARRIER_OFF`].
    phase: u8,
}

/// One RS-44 XIT search. Each trial writes [`Settings::ftx_rs44_xit`] and uses the normal uplink plan.
/// No decode puts that setting back to [`XitScan::origin`].
#[derive(Clone, Copy)]
struct XitScan {
    /// UTC slot of the trial now in flight. [`XIT_SCAN_NONE`] before the first launch.
    slot: u32,
    payload: [u8; 10],
    /// Audio frequency the echo should land on: the user's TX offset.
    tx_hz: u16,
    /// `ftx_rs44_xit` before the search. Restored when the search stops without an echo.
    origin: i16,
    /// Index of the next trial to send.
    next: u8,
}

/// Steps of 0.1 kHz (700 Hz) around the saved XIT. Centre first, then three each side.
const XIT_TRIAL_STEPS: [i16; 7] = [0, 7, -7, 14, -14, 21, -21];
const XIT_SCAN_NONE: u32 = u32::MAX;

struct Inner {
    hash: CallsignTable<HASH_CAP>,
    msg: [Msg; KEEP],
    /// FNV-1a tags of `msg`, for duplicate suppression within a slot.
    tag: [u32; KEEP],
    ver: u32,
    n: u8,

    engine: QsoEngine,
    pending_tx: Option<(u32, TxResponse)>,
    in_flight: Option<InFlight>,
    /// TX log hook state ([`TX_LOG_NONE`] .. [`TX_LOG_SUBMITTED`]); kept outside `in_flight` so a clear cannot
    /// hide a keyed frame that still needs its record or its lost count.
    tx_log: u8,
    /// Launch-time frequency and protocol for the TX log hook, captured so submitting never depends on the FTX
    /// screen still being visible.
    tx_log_freq: Freq10,
    tx_log_ft4: bool,
    /// The one log outlet: a completed exchange waits here until the store takes it. Built before the store
    /// call so nothing borrows `FtxLive` while `data.request` runs.
    pending_log: Option<FtxQso>,
    /// Audio offset the last launched frame carried (`0` before any frame). A completion received from the peer
    /// has no in-flight frame to read it from, but the log still needs the TX offset we used.
    last_tx_hz: u16,
    /// Actual transmitted carrier of the last launched frame, Hz (`0` before any frame). A completion received
    /// from the peer has no in-flight frame to read it from, but the log still needs the TX frequency we used
    /// (the uplink on a satellite contact).
    last_tx_rf_hz: u32,
    /// Receiver carrier actually tuned at the last `FtxRx`/`SatRx` (Hz; `0` before any tune).
    rx_carrier_hz: u32,
    last_tx_done: u8,
    tx_done_primed: bool,
    decided_slot: u32,
    /// A due State frame was refused before key-up since the last slot boundary.
    state_blocked: bool,
    /// Consecutive slot boundaries that had a refused State frame. At [`STATE_STARVE_SLOTS`] the exchange is
    /// dropped: it cannot key, so retrying would only repeat the refusal toast on every new decode.
    state_starved: u8,
    /// The satellite link's owner last tick (0 none, 1 the FTX satellite item).
    sat_owner: u8,
    /// The sub-dial last tuned by the FTX satellite item (`0..sub_count`), or [`SAT_SUB_NONE`] when none.
    sat_tuned_sub: u8,
    /// Which `ModeLive` variant fed `last_tx_done`: false `Ftx`, true `Sat`. Switching items re-primes the
    /// shared counter so a ground frame's completion is never read as a satellite frame's (or the reverse).
    tx_done_sat: bool,
    /// The last `ModeLive::Sat::miss` counter seen and whether it is primed.
    last_miss: u8,
    miss_primed: bool,
    /// The satellite item's capture-slot attribution ring.
    sub_ring: SubRing,
    /// The last own-signal slope residual recorded from a satellite row.
    residual: Option<SlopeResidual>,
    /// The slot the satellite downlink is already tuned for ([`NO_SLOT`] before either screen has asked
    /// once). Its frame start is the retune's; a later tick in the same slot does not tune again.
    retune_slot: u32,
    /// MODE-3: the App time the last `Lease` renewal was pushed for the downlink held by `retune_slot`.
    lease_at: u32,
    /// `LiveAll::lease_drops` last seen; the first sight only primes it (like `last_tx_done`).
    last_lease_drops: u8,
    lease_drops_primed: bool,
    /// `ModeLive::Sat` last seen: only a leave after the radio was seen in Sat counts as a drop.
    sat_live: bool,
    /// This tick saw the radio stop receiving the satellite (P1-4: a lease drop, or Sat left after it was
    /// seen): the retune cache was cleared and an in-flight frame is treated as not sent (P1-13).
    lost: bool,
    /// RS-44 hearing its own free-text echo to correct XIT. `None` when idle.
    xit_scan: Option<XitScan>,
    /// PTT2's pulsed carrier hold/session (`None` otherwise).
    carrier: Option<Carrier>,
}

/// Sentinel for [`Inner::sat_tuned_sub`]: no sub-dial tuned by the FTX satellite item.
pub(crate) const SAT_SUB_NONE: u8 = 0xFF;
/// Satellite link owner: not open.
pub(crate) const SAT_OWNER_NONE: u8 = 0;
/// Satellite link owner: the FTX screen's satellite band item.
pub(crate) const SAT_OWNER_NEW: u8 = 1;

/// Decodes, TX entries, callsign hash ring, and one QSO engine. RAM only (lives in `STORE_MEM`).
pub struct FtxLive(RefCell<Inner>);

// Stage-5 ceiling (1856): the ELF statics end net dropped 1064 B against bac2df3a when `Rs44Live` was removed.
const _: () = assert!(core::mem::size_of::<FtxLive>() <= 1856);

impl Default for FtxLive {
    fn default() -> Self {
        Self::new()
    }
}

impl FtxLive {
    pub const fn new() -> Self {
        Self(RefCell::new(Inner {
            hash: CallsignTable::new(),
            msg: [Msg::EMPTY; KEEP],
            tag: [0; KEEP],
            ver: 0,
            n: 0,
            engine: QsoEngine::state(),
            pending_tx: None,
            in_flight: None,
            tx_log: TX_LOG_NONE,
            tx_log_freq: 0,
            tx_log_ft4: false,
            pending_log: None,
            last_tx_hz: 0,
            last_tx_rf_hz: 0,
            rx_carrier_hz: 0,
            last_tx_done: 0,
            tx_done_primed: false,
            decided_slot: 0,
            state_blocked: false,
            state_starved: 0,
            sat_owner: SAT_OWNER_NONE,
            sat_tuned_sub: SAT_SUB_NONE,
            tx_done_sat: false,
            last_miss: 0,
            miss_primed: false,
            sub_ring: SubRing::new(),
            residual: None,
            retune_slot: NO_SLOT,
            lease_at: 0,
            last_lease_drops: 0,
            lease_drops_primed: false,
            sat_live: false,
            lost: false,
            xit_scan: None,
            carrier: None,
        }))
    }

    pub(crate) fn scan_on(&self) -> bool {
        self.0.borrow().xit_scan.is_some()
    }

    fn carrier(&self) -> Option<Carrier> {
        self.0.borrow().carrier
    }

    fn set_carrier(&self, c: Option<Carrier>) {
        self.0.borrow_mut().carrier = c;
    }

    fn take_carrier(&self) -> Option<Carrier> {
        self.0.borrow_mut().carrier.take()
    }

    /// A PTT2 carrier hold or session owns the transmitter (blocks every automatic/queued TX path).
    pub(crate) fn carrier_active(&self) -> bool {
        self.0.borrow().carrier.is_some()
    }

    #[cfg(test)]
    pub(crate) fn arm_scan_for_test(&self) {
        self.arm_xit_scan([0; 10], 1_500, 0);
    }

    fn xit_scan(&self) -> Option<XitScan> {
        self.0.borrow().xit_scan
    }

    fn clear_xit_scan(&self) -> Option<i16> {
        self.0.borrow_mut().xit_scan.take().map(|s| s.origin)
    }

    fn arm_xit_scan(&self, payload: [u8; 10], tx_hz: u16, origin: i16) {
        self.0.borrow_mut().xit_scan = Some(XitScan {
            slot: XIT_SCAN_NONE,
            payload,
            tx_hz,
            origin,
            next: 0,
        });
    }

    fn scan_payload(&self) -> Option<[u8; 10]> {
        self.0.borrow().xit_scan.map(|s| s.payload)
    }

    fn mark_scan_sent(&self, slot: u32, next: u8) {
        if let Some(scan) = self.0.borrow_mut().xit_scan.as_mut() {
            scan.slot = slot;
            scan.next = next;
        }
    }

    /// The slot the satellite downlink is tuned for (`None` before either screen has asked once).
    pub(crate) fn retune_slot(&self) -> Option<u32> {
        let s = self.0.borrow();
        (s.retune_slot != NO_SLOT).then_some(s.retune_slot)
    }

    pub(crate) fn set_retune_slot(&self, slot: u32) {
        self.0.borrow_mut().retune_slot = slot;
    }

    /// Forget the tuned slot, returning whether one was set (the screen closed, the lease dropped, or a
    /// screen took the link over).
    pub(crate) fn clear_retune_slot(&self) -> bool {
        let mut s = self.0.borrow_mut();
        let was = s.retune_slot != NO_SLOT;
        s.retune_slot = NO_SLOT;
        was
    }

    /// MODE-3: a `Lease` renewal is due for the downlink we still hold; mark it sent. `false` until
    /// [`RENEW_MS`] has passed since the last one. The caller pushes the command (there is no store here).
    pub(crate) fn lease_due(&self, now: u32) -> bool {
        let mut s = self.0.borrow_mut();
        if now.wrapping_sub(s.lease_at) < RENEW_MS {
            return false;
        }
        s.lease_at = now;
        true
    }

    /// P1-4/P1-13: the Radio stopped receiving the satellite this tick: its `lease_drops` counter moved, or
    /// `ModeLive` left Sat after it had been seen in it. Only a tuned downlink (`retune_slot`) or an
    /// in-flight frame can be lost, so reopening the screen is not mistaken for a drop. The caller clears the
    /// cache and this tick sends nothing; the two counters prime on their first sight, like `last_tx_done`.
    pub(crate) fn radio_lost(&self, live_all: &LiveAll) -> bool {
        let mut s = self.0.borrow_mut();
        let sat = matches!(live_all.mode, ModeLive::Sat { .. });
        let left = s.sat_live && !sat;
        s.sat_live = sat;
        let dropped = s.lease_drops_primed && live_all.lease_drops != s.last_lease_drops;
        s.lease_drops_primed = true;
        s.last_lease_drops = live_all.lease_drops;
        s.lost = (left || dropped) && (s.retune_slot != NO_SLOT || s.in_flight.is_some());
        s.lost
    }

    /// Whether this tick saw the receiving side stop (see [`Self::radio_lost`]).
    pub(crate) fn lost(&self) -> bool {
        self.0.borrow().lost
    }

    pub(crate) fn sat_owner(&self) -> u8 {
        self.0.borrow().sat_owner
    }

    pub(crate) fn set_sat_owner(&self, owner: u8) {
        self.0.borrow_mut().sat_owner = owner;
    }

    pub(crate) fn sat_tuned_sub(&self) -> u8 {
        self.0.borrow().sat_tuned_sub
    }

    pub(crate) fn set_sat_tuned_sub(&self, sub: u8) {
        self.0.borrow_mut().sat_tuned_sub = sub;
    }

    /// Attribute capture `slot` to `sub` from a tune sent at UTC `now_ms`.
    pub(crate) fn sat_attribute_tune(&self, slot: u64, sub: u8, now_ms: u64) {
        self.0.borrow_mut().sub_ring.attribute_tune(slot, sub, now_ms);
    }

    /// The sub-dial a capture slot was heard on, or [`SUB_UNKNOWN`] without an exact attribution.
    pub(crate) fn sat_sub_for_slot(&self, slot: u16) -> u8 {
        self.0.borrow().sub_ring.sub_for_slot(slot)
    }

    /// Clear the live capture attributions (leaving the item, a lost downlink, or a cleared list).
    pub(crate) fn sat_clear_ring(&self) {
        self.0.borrow_mut().sub_ring.clear();
    }

    /// Re-prime the `tx_done` and `miss` counters for a band item switch: the shared Radio counter must not be
    /// read as a completion for the item just arrived on.
    pub(crate) fn reset_tx_feedback(&self) {
        let mut s = self.0.borrow_mut();
        s.tx_done_primed = false;
        s.miss_primed = false;
    }

    /// The Radio's `ModeLive::Sat` missed-frame counter moved since last tick (first sight only primes it).
    pub(crate) fn sat_miss_changed(&self, miss: u8) -> bool {
        let mut s = self.0.borrow_mut();
        if !s.miss_primed {
            s.miss_primed = true;
            s.last_miss = miss;
            return false;
        }
        if miss == s.last_miss {
            return false;
        }
        s.last_miss = miss;
        true
    }

    /// Whether listed row `i` is a satellite-item decode (`Msg.flags` bit, not a sub-sentinel).
    pub(crate) fn row_sat(&self, i: u16) -> bool {
        let s = self.0.borrow();
        s.msg.get(i as usize).is_some_and(|m| m.kind == KIND_HEARD && m.flags & FLAG_SAT != 0)
    }

    /// Listed row `i`'s sub-dial attribution (`SUB_UNKNOWN` for a satellite row without a proven capture).
    pub(crate) fn row_sub(&self, i: u16) -> u8 {
        let s = self.0.borrow();
        s.msg.get(i as usize).map_or(0, |m| m.sub)
    }

    /// Test hook: the last recorded own-signal satellite slope residual.
    #[cfg(test)]
    pub(crate) fn residual(&self) -> Option<SlopeResidual> {
        self.0.borrow().residual
    }

    pub fn len(&self) -> u16 {
        self.0.borrow().n as u16
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn version(&self) -> u32 {
        self.0.borrow().ver
    }

    pub fn auto_level(&self) -> AutoLevel {
        self.0.borrow().engine.auto_level()
    }

    pub fn cq_state(&self) -> (CqState, u8) {
        self.0.borrow().engine.cq_state()
    }

    /// The active QSO strategy (the enum variant), which the slot tick keeps on `app.set.ftx_qso_mode`.
    pub fn mode(&self) -> QsoMode {
        self.0.borrow().engine.mode()
    }

    /// Whether a launched frame still waits for its `tx_done`.
    pub(crate) fn in_flight(&self) -> bool {
        self.0.borrow().in_flight.is_some()
    }

    /// Record the receiver carrier a `FtxRx`/`SatRx` command just tuned (Hz).
    pub(crate) fn set_rx_carrier_hz(&self, hz: u32) {
        self.0.borrow_mut().rx_carrier_hz = hz;
    }

    /// Settle the TX log state when the app stops FTX mode while a frame may still be in flight: `LAUNCHED`
    /// (never keyed) drops silently, `KEYED` gets one submit attempt (success `SUBMITTED`, failure one lost),
    /// and `SUBMITTED`/`NONE` settle to `NONE`.
    pub fn finish_tx_log(&self, app: &App, data: &dyn Data) {
        let (state, flight, freq, ft4) = {
            let s = self.0.borrow();
            (s.tx_log, s.in_flight, s.tx_log_freq, s.tx_log_ft4)
        };
        if state == TX_LOG_KEYED {
            if let Some(flight) = flight {
                let entry = tx_log_entry(app, data, &flight, freq, ft4);
                if data.ftx_log_submit(ferrite_core::ftxlog::encode_job(&entry)) {
                    self.0.borrow_mut().tx_log = TX_LOG_SUBMITTED;
                } else {
                    data.ftx_log_lost_inc();
                    self.0.borrow_mut().tx_log = TX_LOG_NONE;
                }
            } else {
                data.ftx_log_lost_inc();
                self.0.borrow_mut().tx_log = TX_LOG_NONE;
            }
        } else {
            self.0.borrow_mut().tx_log = TX_LOG_NONE;
        }
    }

    /// A new frame is launched: if the previous one stopped after keying without its record written, count it
    /// lost once before this frame takes over the state and its launch-time frequency/protocol.
    fn tx_log_launched(&self, data: &dyn Data, freq: Freq10, ft4: bool) {
        let lost = self.0.borrow().tx_log == TX_LOG_KEYED;
        if lost {
            data.ftx_log_lost_inc();
        }
        let mut s = self.0.borrow_mut();
        s.tx_log = TX_LOG_LAUNCHED;
        s.tx_log_freq = freq;
        s.tx_log_ft4 = ft4;
    }

    /// Test hook: the State exchange as it stands.
    #[cfg(test)]
    pub(crate) fn state_qso(&self) -> Option<Qso> {
        match &self.0.borrow().engine {
            QsoEngine::State { engine } => engine.qso,
            QsoEngine::Stateless { .. } => None,
        }
    }

    pub fn has_pending_or_target(&self) -> bool {
        let s = self.0.borrow();
        s.pending_tx.is_some() || s.engine.has_target()
    }

    /// FR-11/T10: precise transmit timing activity for GPS trim safety. Covers an armed/queued FTX frame
    /// (`pending_tx`), a launched/in-flight frame (`in_flight`, keyed once `live.tx.keyed` reports it), and an
    /// RS-44 carrier or XIT scan schedule. Deliberately not `has_pending_or_target`, which stays true for an
    /// armed State QSO long before any transmission.
    pub fn tx_timing_active(&self) -> bool {
        let s = self.0.borrow();
        s.pending_tx.is_some() || s.in_flight.is_some() || s.carrier.is_some() || s.xit_scan.is_some()
    }

    /// Test hook: how many consecutive slot boundaries a State frame has been refused for.
    #[cfg(test)]
    pub(crate) fn state_starved(&self) -> u8 {
        self.0.borrow().state_starved
    }

    /// A due State frame was refused before key-up: remember it for the slot boundary's starvation count.
    fn note_refused_launch(&self) {
        let mut s = self.0.borrow_mut();
        if matches!(s.engine, QsoEngine::State { .. }) {
            s.state_blocked = true;
        }
    }

    /// A State frame keyed: the exchange is healthy again.
    fn note_launched(&self) {
        let mut s = self.0.borrow_mut();
        if matches!(s.engine, QsoEngine::State { .. }) {
            s.state_blocked = false;
            s.state_starved = 0;
        }
    }

    /// Slot boundary for State: count a slot whose due frame never keyed. `true` when the exchange has starved
    /// for [`STATE_STARVE_SLOTS`] slots and must be dropped.
    fn state_slot_starved(&self) -> bool {
        let mut s = self.0.borrow_mut();
        if !matches!(s.engine, QsoEngine::State { .. }) {
            return false;
        }
        if s.state_blocked {
            s.state_blocked = false;
            s.state_starved = s.state_starved.saturating_add(1);
        }
        s.state_starved >= STATE_STARVE_SLOTS
    }

    /// Drop a starved State exchange so later decodes neither re-arm it nor repeat its refusal toast.
    fn stop_starved_state(&self) {
        let mut s = self.0.borrow_mut();
        if let QsoEngine::State { engine } = &mut s.engine {
            engine.stop();
        }
        s.pending_tx = None;
        s.state_blocked = false;
        s.state_starved = 0;
        s.ver = s.ver.wrapping_add(1);
    }

    /// An accepted decode or click has already queued (or launched) the first reply.
    /// Only an unanswered peer slot spends a repeat. CQ has its own TX counter.
    fn state_slot_end(&self, rx_odd: bool) -> bool {
        let mut s = self.0.borrow_mut();
        if s.pending_tx.is_some() || s.in_flight.is_some() {
            return false;
        }
        let QsoEngine::State { engine } = &mut s.engine else { return false };
        engine.is_calling_cq() || engine.on_slot_end(rx_odd)
    }

    /// Short status label for the top bar when armed/waiting (`"→K1ABC"` or `"CQ E12"`).
    pub fn arm_badge(&self, out: &mut ferrite_ui::text::Buf<16>) -> bool {
        out.clear();
        let s = self.0.borrow();
        if let Some((_, ref resp)) = s.pending_tx {
            if resp.is_cq {
                out.push(if resp.tx_odd { b"CQ O" } else { b"CQ E" });
                let (_, repeats) = s.engine.cq_state();
                let _ = ufmt::uwrite!(out, "{}", repeats);
                return true;
            }
            if !resp.tx_call.is_empty() {
                out.push(b">");
                out.push(resp.tx_call.as_bytes());
                return true;
            }
        }
        match &s.engine {
            QsoEngine::Stateless { engine, cq_state, cq_repeats, .. } => {
                if engine.has_target && !engine.target_call.is_empty() {
                    out.push(b">");
                    out.push(engine.target_call.as_bytes());
                    return true;
                }
                if *cq_state != CqState::Off {
                    out.push(if *cq_state == CqState::Odd { b"CQ O" } else { b"CQ E" });
                    let _ = ufmt::uwrite!(out, "{}", cq_repeats);
                    return true;
                }
            }
            QsoEngine::State { engine } => {
                if let Some(q) = &engine.qso {
                    if !q.call.is_empty() {
                        out.push(b">");
                        out.push(q.call.as_bytes());
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn at(&self, i: u16) -> Option<Item> {
        let s = self.0.borrow();
        if i >= s.n as u16 {
            return None;
        }
        let m = s.msg[i as usize];
        Some(match m.kind {
            KIND_TITLE => Item::Title(m.text, m.len),
            KIND_TX => Item::Tx { hz: m.hz, text: m.text, len: m.len },
            _ => Item::Heard(m.heard()),
        })
    }

    fn ends_with_title(&self) -> bool {
        let s = self.0.borrow();
        s.n > 0 && s.msg[s.n as usize - 1].kind == KIND_TITLE
    }

    /// `hh:mm:ssE`, the band, and `RX` or `TX`. The last row is already a title: rewrite it. Otherwise add one.
    ///
    /// Titles are always appended/rewritten at the bottom, so their `ord` must never go backwards: `push_line`
    /// finds "the first newer title" by `ord` and relies on the list being non-decreasing. A protocol switch at
    /// a slot boundary can compute a smaller `ord` than the previous title's, so clamp it to the largest existing
    /// title's `ord`. The newest title stays last; only its ordering key is held at the previous maximum.
    fn put_title(&self, sec: u32, label: &[u8], tx: bool, slot_id: u16, ord: u32, odd: bool) {
        let mut text = [0u8; TEXT_CAP];
        let len = format_title(sec, label, tx, &mut text);
        let odd_flag = if odd { FLAG_ODD } else { 0 };
        let mut s = self.0.borrow_mut();
        let requested_ord = ord;
        let max_ord = (0..s.n as usize)
            .filter(|&i| s.msg[i].kind == KIND_TITLE)
            .map(|i| s.msg[i].ord)
            .max()
            .unwrap_or(0);
        let ord = ord.max(max_ord);
        if s.n > 0 && s.msg[s.n as usize - 1].kind == KIND_TITLE {
            let i = s.n as usize - 1;
            s.msg[i].text = text;
            s.msg[i].len = len;
            s.msg[i].ord = ord;
            s.msg[i].flags = odd_flag;
            s.msg[i].sub = 0;
            s.ver = s.ver.wrapping_add(1);
            return;
        }
        let n = s.n as usize;
        // A stream decode arrives before the slot boundary, so its rows may already be at the tail.
        // Place the new slot's RX title ahead of them instead of below them. Same-slot retitles
        // (band edits, TX) still append at the bottom.
        let at = if requested_ord > max_ord && !tx {
            (0..n).find(|&i| s.msg[i].kind == KIND_HEARD && s.msg[i].ord == requested_ord).unwrap_or(n)
        } else {
            n
        };
        insert_line(
            &mut s,
            at,
            Msg { snr: 0, dt: 0, len, hz: 0, slot_id, ord, kind: KIND_TITLE, flags: odd_flag, sub: 0, text },
            0,
        );
    }

    fn put_tx(&self, hz: u16, slot_id: u16, line: &[u8]) {
        let mut text = [0u8; TEXT_CAP];
        let n = line.len().min(TEXT_CAP);
        text[..n].copy_from_slice(&line[..n]);
        let mut s = self.0.borrow_mut();
        let at = s.n as usize;
        insert_line(
            &mut s,
            at,
            Msg { snr: 0, dt: 0, len: n as u8, hz, slot_id, ord: 0, kind: KIND_TX, flags: 0, sub: 0, text },
            0,
        );
    }

    /// Drop the list. The callsign hash stays, so a later hashed call can still be resolved.
    pub fn clear(&self) {
        let mut s = self.0.borrow_mut();
        s.msg = [Msg::EMPTY; KEEP];
        s.tag = [0; KEEP];
        s.sub_ring.clear();
        s.residual = None;
        s.n = 0;
        s.ver = s.ver.wrapping_add(1);
    }

    /// Stop CQ, clear engine decision state, and drop any pending/in-flight TX (band change / Exit). A completed
    /// exchange already waiting for the store is kept. `Some` is the XIT to put back when a search was running.
    /// The carrier record is not cleared here: its stop command and state belong to `carrier_cancel` /
    /// `carrier_tick`, so a caller that misses them still has the next tick send the stop.
    pub fn cancel_all(&self) -> Option<i16> {
        let mut s = self.0.borrow_mut();
        let origin = s.xit_scan.take().map(|x| x.origin);
        s.pending_tx = None;
        s.in_flight = None;
        s.last_tx_hz = 0;
        s.last_tx_rf_hz = 0;
        match &mut s.engine {
            QsoEngine::Stateless { engine, cq_state, cq_repeats, cq_needs_rearm, .. } => {
                *cq_state = CqState::Off;
                *cq_repeats = 0;
                *cq_needs_rearm = false;
                engine.clear_decision_state();
            }
            QsoEngine::State { engine } => engine.stop(),
        }
        s.state_blocked = false;
        s.state_starved = 0;
        s.ver = s.ver.wrapping_add(1);
        origin
    }

    /// A frame the Radio reports as never sent (miss or lost downlink): forget its in-flight snapshot without
    /// completing the exchange or writing a log. Phase 4's satellite path calls this; the shape stays as is.
    pub fn abandon_in_flight(&self) -> bool {
        let mut s = self.0.borrow_mut();
        if s.in_flight.take().is_none() {
            return false;
        }
        s.ver = s.ver.wrapping_add(1);
        true
    }

    /// Switch strategies: constructing the other variant is the whole reset. The list, hash ring, decoded rows
    /// and the flash log stay; a pending/in-flight TX does not (it belongs to the old exchange).
    fn set_mode(&self, mode: QsoMode) -> Option<i16> {
        let mut s = self.0.borrow_mut();
        let origin = s.xit_scan.take().map(|x| x.origin);
        s.engine = match mode {
            QsoMode::Stateless => QsoEngine::stateless(),
            QsoMode::State => QsoEngine::state(),
        };
        s.pending_tx = None;
        s.in_flight = None;
        s.last_tx_hz = 0;
        s.last_tx_rf_hz = 0;
        s.decided_slot = 0;
        s.state_blocked = false;
        s.state_starved = 0;
        s.ver = s.ver.wrapping_add(1);
        origin
    }

    /// Unpack `payload` and keep the line, unless this slot already has that payload.
    pub fn push(&self, payload: &[u8; 10], freq_hz_tenths: u16, snr_db: i8, start_hop: i16, origin_ms: u16) {
        let attr = RowAttr { sub: 0, sat: false, feed: true, freq: 0 };
        self.push_with_meta(payload, freq_hz_tenths, snr_db, start_hop, origin_ms, 0, 0, b"", None, 0, FtxProto::Ft8, None, attr, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_with_meta(
        &self,
        payload: &[u8; 10],
        freq_hz_tenths: u16,
        snr_db: i8,
        start_hop: i16,
        origin_ms: u16,
        slot_id: u16,
        ord: u32,
        my_call: &[u8],
        my_grid4: Option<[u8; 4]>,
        band: u8,
        proto: FtxProto,
        data: Option<&dyn Data>,
        attr: RowAttr,
        dt_override: Option<i32>,
    ) -> PushOutcome {
        let mut s = self.0.borrow_mut();
        let (bytes, len) = match decode_payload(payload, &mut s.hash) {
            Some(t) if !t.as_str().is_empty() => {
                let text = t.as_str().as_bytes();
                let mut bytes = [0u8; TEXT_CAP];
                let n = text.len().min(TEXT_CAP);
                bytes[..n].copy_from_slice(&text[..n]);
                (bytes, n as u8)
            }
            _ => return PushOutcome { appended: false, own_accepted: false, state_rx: None },
        };
        let hz = freq_hz_tenths / 10;
        let meta = parse_rx_text(my_call, &bytes[..len as usize], snr_db, hz);
        let peer_grid = if meta.has_grid {
            Some(meta.grid)
        } else {
            s.peer_grid(meta.call_de.as_bytes())
        };
        let (cw, gw) = match data {
            Some(d) if !meta.call_de.is_empty() && !my_call.is_empty() => {
                d.ftx_worked(my_call, my_grid4, band, meta.call_de.as_bytes(), peer_grid)
            }
            _ => (false, false),
        };
        let mut flags = if (slot_id & 1) != 0 { FLAG_ODD } else { 0 };
        if meta.to_me {
            flags |= FLAG_TO_ME;
        }
        if cw {
            flags |= FLAG_CALL_WORKED;
        }
        if gw {
            flags |= FLAG_GRID_WORKED;
        }
        if peer_grid.is_some() {
            flags |= FLAG_HAS_GRID;
        }
        if attr.sat {
            flags |= FLAG_SAT;
        }
        // In the 77-bit payload, i3 (just above the three padding bits) is zero for
        // free text and telemetry. A line such as "TNX FER 73" is not a TX6.
        if payload[9] & 0x38 == 0 {
            flags |= FLAG_UNSTRUCTURED;
        }
        let own_sat = attr.sat && !my_call.is_empty() && meta.call_de.as_bytes().eq_ignore_ascii_case(my_call);
        // FT8MAP-2, FT8MAP-3: a CQ, tx1 or RGrid with a 4-character grid and a real peer goes to the map at
        // once, not at a slot boundary. Hashed calls (the raw text has `<>`) and our own callsign are skipped.
        if let Some(d) = data {
            if meta.has_grid && matches!(meta.kind, MsgType::Cq | MsgType::Grid | MsgType::RGrid) {
                let raw = &bytes[..len as usize];
                let hashed = raw.iter().any(|&b| b == b'<' || b == b'>');
                let own = !my_call.is_empty() && meta.call_de.as_bytes().eq_ignore_ascii_case(my_call);
                // The ring takes 4-character grids only (FT8MAP-3): a 6-character locator is a different square.
                let four = raw.split(|&b| b == b' ').any(|w| w.len() == 4 && w.eq_ignore_ascii_case(&meta.grid));
                if !hashed && !own && !meta.call_de.is_empty() && four {
                    if let Some(r) = d.ftx_recent() {
                        r.note(meta.grid, band);
                    }
                }
            }
        }
        let dt = if let Some(ms) = dt_override {
            dt_from_ms(ms)
        } else {
            match proto {
                FtxProto::Ft8 => dt_tenths(i32::from(start_hop), i32::from(origin_ms)),
                // Injected FT4 rows still use the old hop count. Live decodes pass `dt_override`.
                FtxProto::Ft4 => dt_tenths(i32::from(start_hop), i32::from(origin_ms) - FT4_DT_BIAS_MS),
            }
        };
        let pushed = push_line(
            &mut s,
            payload_tag(payload),
            hz,
            snr_db,
            dt,
            slot_id,
            ord,
            flags,
            attr.sub,
            bytes,
            len,
        );
        let appended = pushed == LinePush::Appended;
        if appended {
            if let Some(d) = data {
                let text = &bytes[..len as usize];
                if ftx_log_hit(text, my_call) {
                    let entry = ferrite_core::ftxlog::FtxLog {
                        utc_slot: ord,
                        is_rx: true,
                        mode: match proto {
                            FtxProto::Ft8 => ferrite_core::ftxlog::MODE_FT8,
                            FtxProto::Ft4 => ferrite_core::ftxlog::MODE_FT4,
                        },
                        freq: attr.freq.saturating_mul(10),
                        dt: i16::from(dt) * 100 + 500,
                        offset: hz,
                        text: ferrite_core::ftx_qso::StrBuf::from_bytes(text),
                    };
                    if !d.ftx_log_submit(ferrite_core::ftxlog::encode_job(&entry)) {
                        d.ftx_log_lost_inc();
                    }
                }
            }
        }
        // A stronger duplicate or an unproven sub-dial is display-only.
        PushOutcome {
            appended,
            own_accepted: own_sat && pushed != LinePush::Ignored,
            state_rx: (appended && attr.feed && flags & FLAG_UNSTRUCTURED == 0).then_some(meta),
        }
    }

    /// Re-evaluate `call_worked` / `grid_worked` flags on visible rows (called after a QSO completes).
    pub(crate) fn refresh_worked(&self, my_call: &[u8], my_grid4: Option<[u8; 4]>, band: u8, data: &dyn Data) {
        if my_call.is_empty() {
            return;
        }
        let mut s = self.0.borrow_mut();
        let n = s.n as usize;
        for i in 0..n {
            if s.msg[i].kind != KIND_HEARD {
                continue;
            }
            let m = s.msg[i];
            let meta = parse_rx_text(my_call, &m.text[..m.len as usize], m.snr, m.hz);
            if meta.call_de.is_empty() {
                continue;
            }
            let peer_grid = if meta.has_grid {
                Some(meta.grid)
            } else {
                s.peer_grid(meta.call_de.as_bytes())
            };
            let (cw, gw) = data.ftx_worked(my_call, my_grid4, band, meta.call_de.as_bytes(), peer_grid);
            let mut flags = m.flags & !(FLAG_CALL_WORKED | FLAG_GRID_WORKED | FLAG_HAS_GRID);
            if cw {
                flags |= FLAG_CALL_WORKED;
            }
            if gw {
                flags |= FLAG_GRID_WORKED;
            }
            if peer_grid.is_some() {
                flags |= FLAG_HAS_GRID;
            }
            if flags != s.msg[i].flags {
                s.msg[i].flags = flags;
                s.ver = s.ver.wrapping_add(1);
            }
        }
    }
}

impl Inner {
    fn peer_grid(&self, call: &[u8]) -> Option<[u8; 4]> {
        self.engine.peer_grid(call)
    }
}

fn payload_tag(payload: &[u8; 10]) -> u32 {
    let mut h = 0x811c_9dc5u32;
    for &b in payload {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// How `push_line` took a row: appended as a new row, replaced a weaker duplicate in place, or ignored.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LinePush {
    Appended,
    Stronger,
    Ignored,
}

#[allow(clippy::too_many_arguments)]
fn push_line(
    s: &mut Inner,
    tag: u32,
    hz: u16,
    snr: i8,
    dt: i8,
    slot_id: u16,
    ord: u32,
    flags: u8,
    sub: u8,
    text: [u8; TEXT_CAP],
    len: u8,
) -> LinePush {
    let n = s.n as usize;
    if let Some(at) = (0..n).find(|&i| {
        s.msg[i].kind == KIND_HEARD && s.msg[i].slot_id == slot_id && s.tag[i] == tag
    }) {
        if snr > s.msg[at].snr {
            s.msg[at].snr = snr;
            s.msg[at].dt = dt;
            s.msg[at].flags = flags;
            s.ver = s.ver.wrapping_add(1);
            return LinePush::Stronger;
        }
        return LinePush::Ignored;
    }
    // A late decode belongs before the first title of a newer slot, but only while its own title is still
    // listed. With no old title (the ring rolled over it, or `put_title` clamped a mid-slot protocol switch's
    // `ord` so no title carries this decode's smaller key), append at the bottom: it lands under the newest
    // title, never above an older row. `ord` is the 7.5 s UTC slot for both protocols, and `put_title` keeps
    // titles non-decreasing by `ord`, so "first title with a larger ord" is really "the next newer title".
    let has_old_title = (0..n)
        .any(|i| s.msg[i].kind == KIND_TITLE && s.msg[i].ord == ord);
    let at = if has_old_title {
        (0..n)
            .find(|&i| s.msg[i].kind == KIND_TITLE && s.msg[i].ord > ord)
            .unwrap_or(n)
    } else {
        n
    };
    insert_line(s, at, Msg { snr, dt, len, hz, slot_id, ord, kind: KIND_HEARD, flags, sub, text }, tag);
    LinePush::Appended
}

/// WSJT-X DT in tenths of a second. `0` is 0.5 s after the UTC slot. `start_hop` is symbol 0 in 80 ms hops
/// from the capture, and `origin_ms` is where that capture's hop 0 sits in the slot. Rounded to the nearest tenth.
pub fn dt_tenths(start_hop: i32, origin_ms: i32) -> i8 {
    let ms = origin_ms + start_hop.saturating_mul(80) - 500;
    let tenths = if ms >= 0 { (ms + 50) / 100 } else { -((50 - ms) / 100) };
    tenths.clamp(-99, 99) as i8
}

/// `+0.5`, `-1.2`, `+0.0`. Four bytes, sign and one decimal place.
pub fn dt_text(tenths: i8, out: &mut [u8; 4]) {
    let t = tenths.clamp(-99, 99);
    let a = t.unsigned_abs();
    out[0] = if t < 0 { b'-' } else { b'+' };
    out[1] = b'0' + a / 10;
    out[2] = b'.';
    out[3] = b'0' + a % 10;
}

/// Insert `row` at `at`. A full list drops the oldest row first.
fn insert_line(s: &mut Inner, mut at: usize, row: Msg, tag: u32) {
    if s.n as usize == KEEP {
        for i in 1..KEEP {
            s.msg[i - 1] = s.msg[i];
            s.tag[i - 1] = s.tag[i];
        }
        s.n -= 1;
        at = at.saturating_sub(1).min(s.n as usize);
    }
    let n = s.n as usize;
    if at < n {
        for i in (at..n).rev() {
            s.msg[i + 1] = s.msg[i];
            s.tag[i + 1] = s.tag[i];
        }
    }
    s.msg[at] = row;
    s.tag[at] = tag;
    s.n += 1;
    s.ver = s.ver.wrapping_add(1);
}

/// `hh:mm:ss 20m RX` (or `TX`) at UTC `sec`.
fn format_title(sec: u32, label: &[u8], tx: bool, text: &mut [u8; TEXT_CAP]) -> u8 {
    let tod = sec % 86_400;
    let mut n = 0;
    put2(text, &mut n, tod / 3_600);
    text[n] = b':';
    n += 1;
    put2(text, &mut n, (tod % 3_600) / 60);
    text[n] = b':';
    n += 1;
    put2(text, &mut n, tod % 60);
    text[n] = b' ';
    n += 1;
    text[n..n + label.len()].copy_from_slice(label);
    n += label.len();
    text[n] = b' ';
    n += 1;
    text[n] = if tx { b'T' } else { b'R' };
    text[n + 1] = b'X';
    (n + 2) as u8
}

fn put2(text: &mut [u8], n: &mut usize, v: u32) {
    text[*n] = b'0' + (v / 10) as u8;
    text[*n + 1] = b'0' + (v % 10) as u8;
    *n += 2;
}

/// Effective 4-char Maidenhead grid: manual `ftx_grid` -> GPS/fix position -> global fixed position -> None.
pub fn effective_grid4(app: &App, data: &dyn Data) -> Option<[u8; 4]> {
    if !app.set.ftx_grid.is_empty() {
        if let Some(g) = parse_grid4(app.set.ftx_grid.as_bytes()) {
            return Some(g);
        }
    }
    let pos = data
        .gps()
        .and_then(|g| g.position())
        .or_else(|| data.fix().map(|f| f.pos))
        .or_else(|| app.set.fixed_on.then_some(app.set.fixed));
    pos.map(|p| {
        let g6 = grid(p);
        [g6[0], g6[1], g6[2], g6[3]]
    })
}

/// Encode a structured FT4/FT8 message. Refuses free text. A compound call without brackets
/// is retried with brackets, which is how a type-4 hash is requested.
pub fn encode_structured(text: &str, hash: &mut CallsignTable<HASH_CAP>) -> Option<[u8; 10]> {
    pack_ftx_remember(text, hash)
}

/// Pack `text` for tests and the transmitter. Remembers plaintext calls when a table is passed.
pub fn pack_ftx(text: &str) -> Option<[u8; 10]> {
    pack_words(text).map(|p| p.to_bytes())
}

fn pack_ftx_remember(text: &str, hash: &mut CallsignTable<HASH_CAP>) -> Option<[u8; 10]> {
    let payload = pack_words(text)?;
    for word in text.split_ascii_whitespace() {
        let bare = word.trim_matches(|c| c == '<' || c == '>');
        hash.remember(bare);
    }
    Some(payload.to_bytes())
}

fn write_ft8_tones(payload: &[u8; 10], tones: &mut [u8; FT8_TONES]) -> Option<()> {
    let packed = esftx::Payload::from_bytes(*payload)?;
    tones.copy_from_slice(&packed.ft8_tones());
    Some(())
}

fn write_ft4_tones(payload: &[u8; 10], tones: &mut [u8; ftx_ft4::FT4_TONES]) -> Option<()> {
    let packed = esftx::Payload::from_bytes(*payload)?;
    tones.copy_from_slice(&packed.ft4_tones());
    Some(())
}

fn decode_payload(payload: &[u8; 10], hash: &mut CallsignTable<HASH_CAP>) -> Option<esftx::Message> {
    esftx::Payload::from_bytes(*payload)?.message_with(hash)
}

fn dt_from_ms(ms: i32) -> i8 {
    let tenths = if ms >= 0 { (ms + 50) / 100 } else { -((50 - ms) / 100) };
    tenths.clamp(-99, 99) as i8
}

fn pack_words(text: &str) -> Option<esftx::Payload> {
    if let Ok(p) = esftx::Payload::pack(text) {
        return Some(p);
    }
    let mut buf = [0u8; 48];
    let alt = bracket_compounds(text, &mut buf)?;
    esftx::Payload::pack(alt).ok()
}

/// Wrap an unbracketed compound call (`PJ4/K1ABC`, not `/R` or `/P`) in `<...>`.
fn bracket_compounds<'a>(text: &str, buf: &'a mut [u8; 48]) -> Option<&'a str> {
    let mut n = 0usize;
    let mut any = false;
    for (i, word) in text.split_ascii_whitespace().enumerate() {
        if i > 0 {
            if n >= buf.len() {
                return None;
            }
            buf[n] = b' ';
            n += 1;
        }
        let compound = word.contains('/') && !word.ends_with("/R") && !word.ends_with("/P") && !word.starts_with('<');
        any |= compound;
        if compound {
            if n + word.len() + 2 > buf.len() {
                return None;
            }
            buf[n] = b'<';
            n += 1;
            buf[n..n + word.len()].copy_from_slice(word.as_bytes());
            n += word.len();
            buf[n] = b'>';
            n += 1;
            continue;
        }
        if n + word.len() > buf.len() {
            return None;
        }
        buf[n..n + word.len()].copy_from_slice(word.as_bytes());
        n += word.len();
    }
    any.then(|| core::str::from_utf8(&buf[..n]).ok()).flatten()
}

/// Validate that the configured local callsign is present and encodable as a structured FT8 callsign.
pub(crate) fn check_tx_preconditions(app: &mut App, s: Ftx, data: &dyn Data) -> bool {
    if data.ftx().is_some_and(|l| l.carrier_active()) || carrier_held(app, data) {
        return false;
    }
    check_tx_preconditions_inner(app, s, data)
}

fn check_tx_preconditions_inner(app: &mut App, s: Ftx, data: &dyn Data) -> bool {
    if let Some(profile) = sat_profile(&s) {
        if let Some(gate) = sat_gate_for(app, profile) {
            app.show_toast(b"FTX", gate.as_bytes(), false);
            return false;
        }
    }
    if !app.radio.tx_built {
        app.show_toast(b"FTX", b"Receive-only build", false);
        return false;
    }
    if app.utc_ms_now().is_none() {
        app.show_toast(b"FTX", b"Waiting for clock", false);
        return false;
    }
    if app.set.callsign.is_empty() {
        app.show_toast(b"FTX", b"Set callsign", false);
        return false;
    }
    let freq = rx_freq(&s);
    if freq < mhz(18) {
        app.show_toast(b"FTX", b"Receive only here", false);
        return false;
    }
    if app.radio.batt_cut {
        app.show_toast(b"FTX", b"Low battery", false);
        return false;
    }
    if app.radio.keyed.is_some() || app.radio.data_keyed || app.aprs_aborting() {
        app.show_toast(b"FTX", b"Busy", false);
        return false;
    }
    // Check that local callsign encodes structurally as CQ <CALL> [<GRID4>].
    let cq = build_cq_msg(app.set.callsign.as_bytes(), effective_grid4(app, data));
    let mut probe = CallsignTable::<HASH_CAP>::new();
    if encode_structured(cq.as_str(), &mut probe).is_none() {
        app.show_toast(b"FTX", b"Bad FT8 call", false);
        return false;
    }
    true
}

/// Derive a protocol slot and its elapsed milliseconds from one UTC snapshot.
fn slot_at(utc_ms: u64, ft4: bool) -> (u32, u32) {
    if ft4 {
        let p = ftx_ft4::slot_phase(utc_ms);
        (p.slot as u32, u32::from(p.elapsed_ms))
    } else {
        let sec = (utc_ms / 1000) as u32;
        (sec / 15, (sec % 15) * 1000 + (utc_ms % 1000) as u32)
    }
}

/// The FT8 screen up now, or the one BACK returns to.
pub fn view(app: &App) -> Option<Ftx> {
    if let Screen::Ftx(s) = app.screen {
        return Some(s);
    }
    app.back.iter().flatten().find_map(|s| match s {
        Screen::Ftx(f) => Some(*f),
        _ => None,
    })
}

/// The FTX screen PTT belongs to: the current FTX screen. Any other screen over it (Satellites, Compose, ...)
/// is not the owner.
pub(crate) fn ptt_view(app: &App) -> Option<Ftx> {
    let ftx = view(app)?;
    matches!(app.screen, Screen::Ftx(_)).then_some(ftx)
}

fn write_view(app: &mut App, s: Ftx) {
    if let Screen::Ftx(_) = app.screen {
        app.screen = Screen::Ftx(s);
        return;
    }
    for slot in &mut app.back {
        if let Some(Screen::Ftx(_)) = slot {
            *slot = Some(Screen::Ftx(s));
            return;
        }
    }
}

/// A refused write can still gain a missing report. Never displace a different exchange.
fn queue_log(live: &FtxLive, rec: FtxQso) -> bool {
    let mut s = live.0.borrow_mut();
    s.pending_log = Some(match s.pending_log {
        Some(old) if old.same_exchange(&rec) => old.merged(rec),
        Some(_) => return false,
        None => rec,
    });
    true
}

/// Write the pending record until the store takes it, then refresh the worked flags. The `FtxLive` borrow is
/// dropped before `data.request`: a store whose `request` read `ftx()` would otherwise panic on a second borrow.
fn drain_log(app: &App, data: &dyn Data, live: &FtxLive) {
    let mut completed = false;
    loop {
        let rec = live.0.borrow_mut().pending_log.take();
        let Some(rec) = rec else { break };
        if !data.request(Op::PutFtxQso(rec)) {
            let mut s = live.0.borrow_mut();
            if s.pending_log.is_none() {
                s.pending_log = Some(rec);
            }
            break;
        }
        if rec.complete {
            completed = true;
            if let Some(m) = data.map_marks() {
                m.qso_changed(); // FT8MAP-17: the map redraws its red dots
            }
        }
    }
    if completed {
        if let Some(s) = view(app) {
            let freq = log_freq(app, &s);
            live.refresh_worked(app.set.callsign.as_bytes(), effective_grid4(app, data), band_id(freq), data);
        }
    }
}

/// Queue an engine's records through the one outlet, writing each before the next so a normally-accepting store
/// keeps all of them; only a refused write can leave the single slot full.
fn drain_records(app: &App, data: &dyn Data, live: &FtxLive, out: &EngineOut) {
    for r in out.records() {
        let _ = queue_log(live, *r);
        drain_log(app, data, live);
    }
    drain_log(app, data, live);
}

/// State's armed sentence as the shared TX shape. `freq_hz` is the peer's RX audio offset, and the reply's own
/// parity decides the slot.
fn state_response(q: &Qso, my_call: &[u8], my_grid: Option<[u8; 4]>) -> TxResponse {
    TxResponse {
        tx_odd: q.odd,
        tx_msg: q.reply.text(my_call, my_grid, q.call.as_bytes()),
        freq_hz: q.rx_hz,
        tx_call: q.call,
        tx_order: q.reply.stage(),
        tx_snr: q.snr,
        tx_initiate: false,
        is_cq: q.reply == Reply::Cq,
    }
}

/// Forget an in-flight frame whose launch slot is over: it can never produce the `tx_done` that would clear
/// it (the firmware truncates FT8 at `FT8_END_MS`, and FT4's latest late start still ends inside its 7.5 s
/// slot). The forward-only wrap check ignores a clock that stepped backwards.
fn abandon_slot_passed(live: &FtxLive, slot: u32) {
    let launch = live.0.borrow().in_flight.as_ref().map(|f| f.slot);
    let Some(launch) = launch else { return };
    let delta = (slot as u16).wrapping_sub(launch);
    if delta != 0 && delta < 0x8000 {
        live.abandon_in_flight();
    }
}

/// Schedule (or clear) State's next sentence through the same [`schedule_tx`] the Stateless path uses. An
/// exchange sends its armed reply; a CQ (`Engine::on_cq`) sends `CQ MY_CALL MY_GRID` on its parity slot,
/// bounded by `CQ_MAX_REPEATS`.
fn state_arm(app: &mut App, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    if live.scan_on() || live.carrier_active() || carrier_held(app, data) {
        return;
    }
    let (qso, cq_odd) = match &live.0.borrow().engine {
        QsoEngine::State { engine } => {
            (engine.qso, if engine.is_calling_cq() { Some(engine.cq_odd) } else { None })
        }
        QsoEngine::Stateless { .. } => return,
    };
    if let Some(q) = qso {
        let resp = state_response(&q, app.set.callsign.as_bytes(), effective_grid4(app, data));
        schedule_tx(app, data, resp, false);
    } else if let Some(odd) = cq_odd {
        let cq_msg = build_cq_msg(app.set.callsign.as_bytes(), effective_grid4(app, data));
        if cq_msg.is_empty() {
            live.0.borrow_mut().pending_tx = None;
            return;
        }
        let resp = TxResponse {
            tx_odd: odd,
            tx_msg: cq_msg,
            freq_hz: app.set.ftx_tx_hz,
            tx_call: ferrite_core::ftx_qso::StrBuf::EMPTY,
            tx_order: 1,
            tx_snr: 0,
            tx_initiate: true,
            is_cq: true,
        };
        schedule_tx(app, data, resp, false);
    } else {
        // The exchange ended (or never started): nothing to send. A frame already on air keeps its own snapshot.
        live.0.borrow_mut().pending_tx = None;
    }
}

/// The latest start still inside the slot's window: FT8's 5 s, or FT4's firmware limit minus the old screen's
/// [`WINDOW_MARGIN_MS`], so a key-up the App counts at `+1.490 s` cannot reach the Radio at
/// `+1.500 s` and be dropped while the App already believed it was on air.
fn max_start_ms(ft4: bool) -> u32 {
    if ft4 {
        u32::from(ftx_ft4::FT4_MAX_START_MS) - WINDOW_MARGIN_MS
    } else {
        u32::from(FT8_MAX_START_MS)
    }
}

/// Schedule `resp` for the soonest slot of parity `resp.tx_odd` (mirrors `ft8d::schedule_tx`).
/// If it fits in the current slot (`< 5.0 s`), launches immediately; otherwise stores in `pending_tx`.
pub(crate) fn schedule_tx(app: &mut App, data: &dyn Data, resp: TxResponse, was_sticky_retry: bool) {
    let Some(s) = view(app) else { return };
    let Some(live) = data.ftx() else { return };
    if live.carrier_active() || carrier_held(app, data) {
        return;
    }
    if resp.tx_msg.is_empty() {
        return;
    }
    // Hold offset = Off: follow peer RX audio Hz for non-CQ replies (matches `ft8d` `slot_loop.c:170`).
    if !app.set.ftx_hold_tx && !resp.is_cq && resp.freq_hz > 0 {
        app.set.ftx_tx_hz = resp.freq_hz.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ);
    }
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    let (cur_slot, elapsed_ms) = slot_at(utc_ms, s.ft4);
    let max_start = max_start_ms(s.ft4);
    let target_slot = next_tx_slot(resp.tx_odd, cur_slot, elapsed_ms, max_start);

    {
        let mut inner = live.0.borrow_mut();
        if !resp.is_cq {
            // Experimental: a reply does not turn CQ off. The next quiet slot-end refills and queues one.
            if let QsoEngine::Stateless { cq_state, cq_needs_rearm, .. } = &mut inner.engine {
                if *cq_state != CqState::Off {
                    *cq_needs_rearm = true;
                }
            }
        }
        inner.pending_tx = Some((target_slot, resp));
        inner.ver = inner.ver.wrapping_add(1);
    }

    if target_slot == cur_slot && !s.tx {
        let _ = launch_pending_now(app, data, was_sticky_retry);
    }
}

#[inline(never)]
fn launch_pending_now(app: &mut App, data: &dyn Data, was_sticky_retry: bool) -> bool {
    let Some(s) = view(app) else { return false };
    let Some(live) = data.ftx() else { return false };
    if live.scan_on() || live.carrier_active() || carrier_held(app, data) {
        return false;
    }
    if s.tx {
        return false;
    }
    // A frame's `tx_done` may arrive a tick or two after its slot ended; never launch a second frame over the
    // one still in flight (its snapshot is what that `tx_done` must see).
    if live.0.borrow().in_flight.is_some() {
        return false;
    }
    // One fresh snapshot for the actual launch: the queued target slot and the launch's slot, elapsed, start
    // and log identity all come from this single read (never from the enqueue-time clock or a later one).
    let utc_now = app.utc_ms_now();
    let utc_ms = utc_now.unwrap_or(0);
    let (cur_slot, elapsed_ms) = slot_at(utc_ms, s.ft4);
    // Nothing is due in this slot: a frame queued for a later slot is not an attempt, so the guards below (and
    // the starvation count) only see a frame that was really due now.
    let due = live.0.borrow().pending_tx.is_some_and(|(slot, _)| slot == cur_slot);
    if !due {
        return false;
    }
    let proto = if s.ft4 { FtxProto::Ft4 } else { FtxProto::Ft8 };
    let late = match proto {
        FtxProto::Ft8 => elapsed_ms >= u32::from(FT8_MAX_START_MS),
        // FT4 sends the whole frame however late it starts, but only inside its margin-shortened start window.
        FtxProto::Ft4 => elapsed_ms >= max_start_ms(true),
    };
    if late {
        if proto == FtxProto::Ft4 {
            app.show_toast(b"FTX", b"Too late", false);
            live.0.borrow_mut().pending_tx = None;
        }
        return false;
    }
    if app.radio.keyed.is_some() || app.radio.data_keyed || app.aprs_aborting() || app.radio.batt_cut || !app.radio.tx_built {
        live.note_refused_launch();
        return false;
    }
    if utc_now.is_none() || app.set.callsign.is_empty() {
        live.note_refused_launch();
        return false;
    }
    if let Some(profile) = sat_profile(&s) {
        if sat_gate_for(app, profile).is_some() {
            live.note_refused_launch();
            return false;
        }
    }
    let freq = rx_freq(&s);
    if freq < mhz(18) {
        live.note_refused_launch();
        return false;
    }
    let resp = {
        let inner = live.0.borrow();
        match inner.pending_tx {
            Some((slot, r)) if slot == cur_slot => r,
            _ => return false,
        }
    };
    let audio_hz = app.set.ftx_tx_hz.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ);
    if is_sat(&s) {
        return launch_sat_plan(app, data, live, s, cur_slot, elapsed_ms, utc_ms, resp, audio_hz, was_sticky_retry, false);
    }
    let tx_f = freq + u32::from(audio_hz) / 10;
    if let Err(r) = txplan::check(tx_f, app.set.tx_region(), app.set.extend_tx) {
        app.show_toast(b"FTX", crate::screens::transmit::short(r).as_bytes(), false);
        live.0.borrow_mut().pending_tx = None;
        live.note_refused_launch();
        if was_sticky_retry {
            let mut inner = live.0.borrow_mut();
            if let QsoEngine::Stateless { engine, .. } = &mut inner.engine {
                engine.rollback_sticky_try();
            }
        }
        return false;
    }
    let payload = {
        let mut inner = live.0.borrow_mut();
        encode_structured(resp.tx_msg.as_str(), &mut inner.hash)
    };
    let Some(payload) = payload else {
        app.show_toast(b"FTX", b"Bad FT8 call", false);
        live.0.borrow_mut().pending_tx = None;
        live.note_refused_launch();
        return false;
    };

    // The Radio keeps the protocol, the modulation and Doppler only for the frame they were sent before; send
    // all three on every key-up (plain FT8 sends 0, 0 and all zeros) so a refused FT4 frame cannot leak into
    // the next one.
    app.out.push(RadioCmd::FtxProto(proto as u8));
    app.out.push(RadioCmd::FtxEmit(app.set.ftx_shape.min(2)));
    app.out.push(RadioCmd::FtxDoppler { start_chz: 0, rate_chz_s: 0, accel_chz_s2: 0 });
    match proto {
        FtxProto::Ft8 => {
            let mut tones = [0u8; FT8_TONES];
            if write_ft8_tones(&payload, &mut tones).is_none() {
                app.show_toast(b"FTX", b"Bad FT8 call", false);
                live.0.borrow_mut().pending_tx = None;
                live.note_refused_launch();
                return false;
            }
            let chunks = pack_tones(&tones);
            for (i, c) in chunks.iter().enumerate() {
                app.out.push(RadioCmd::FtxTones { chunk: i as u8, packed: *c });
            }
        }
        FtxProto::Ft4 => {
            let mut tones = [0u8; ftx_ft4::FT4_TONES];
            if write_ft4_tones(&payload, &mut tones).is_none() {
                app.show_toast(b"FTX", b"Bad FT8 call", false);
                live.0.borrow_mut().pending_tx = None;
                live.note_refused_launch();
                return false;
            }
            let chunks = ftx_ft4::pack_tones(&tones);
            for (i, c) in chunks.iter().enumerate() {
                app.out.push(RadioCmd::FtxTones { chunk: i as u8, packed: *c });
            }
        }
    }
    let region = txplan::Region::ALL.iter().position(|&r| r == app.set.tx_region()).unwrap_or(0) as u8;
    app.out.push(RadioCmd::TxPlan { tx: tx_f, region, extend: app.set.extend_tx, confirmed: false });
    app.out.push(RadioCmd::FtxTx { elapsed_ms: elapsed_ms as u16, audio_hz, power: app.set.ftx_power.min(2) });
    app.radio.lease_at = app.now();
    app.finish_ftx_tx_log(data);
    live.tx_log_launched(data, log_freq(app, &s), s.ft4);

    {
        let mut inner = live.0.borrow_mut();
        inner.pending_tx = None;
        inner.in_flight = Some(InFlight {
            resp,
            slot: cur_slot as u16,
            tx_hz: audio_hz,
            start_elapsed_ms: elapsed_ms as u16,
            freq: 0,
            // Ground: dial * 10 + the untruncated audio offset; FtxDoppler is all zeros.
            tx_rf_hz: freq * 10 + u32::from(audio_hz),
            op: screen_op(&s),
            scan: false,
        });
        inner.last_tx_hz = audio_hz;
        inner.last_tx_rf_hz = freq * 10 + u32::from(audio_hz);
        inner.ver = inner.ver.wrapping_add(1);
    }
    // A State frame really keyed: the exchange is not starved any more.
    live.note_launched();

    write_view(app, Ftx { tx: true, seq: s.seq.wrapping_add(1), ..s });
    record_tx_at(app, data, audio_hz, cur_slot as u16, resp.tx_msg.as_bytes(), utc_ms);
    true
}

/// Forget a due satellite frame the launch path refused and count the refusal against a State exchange,
/// mirroring the ground path's `txplan::check` / encoder refusals.
fn sat_launch_refused(live: &FtxLive, was_sticky_retry: bool) {
    live.0.borrow_mut().pending_tx = None;
    live.note_refused_launch();
    if was_sticky_retry {
        let mut inner = live.0.borrow_mut();
        if let QsoEngine::Stateless { engine, .. } = &mut inner.engine {
            engine.rollback_sticky_try();
        }
    }
}

/// Plan and push one satellite FT4 frame: the inverting transponder's mirrored tones, the uplink Doppler split
/// into `TxPlan.tx` plus `FtxDoppler`, and `SatFtxTx` (full duplex), never the ground half-duplex `FtxTx`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn launch_sat_plan(
    app: &mut App,
    data: &dyn Data,
    live: &FtxLive,
    s: Ftx,
    cur_slot: u32,
    elapsed_ms: u32,
    utc_ms: u64,
    mut resp: TxResponse,
    tx_hz: u16,
    was_sticky_retry: bool,
    scan: bool,
) -> bool {
    let Some(profile) = sat_profile(&s) else { return false };
    let Some(tp) = sat_pair(app, profile) else {
        if !scan {
            sat_launch_refused(live, was_sticky_retry);
        }
        return false;
    };
    let Some(dial) = dial_down(profile, tp, s.sub) else {
        if !scan {
            sat_launch_refused(live, was_sticky_retry);
        }
        return false;
    };
    let Some(dop) = sat_doppler(app, profile) else {
        if !scan {
            sat_launch_refused(live, was_sticky_retry);
        }
        return false;
    };
    let actual_start = u64::from(cur_slot) * ftx_ft4::FT4_SLOT_MS
        + u64::from(elapsed_ms.max(u32::from(ftx_ft4::FT4_NOM_START_MS)));
    let region = app.set.tx_region();
    let plan = match dop.uplink_plan_xit(
        profile, tp, actual_start, dial, tx_hz, region, app.set.extend_tx, app.set.ftx_rs44_xit,
    ) {
        Ok(p) => p,
        Err(e) => {
            if let crate::ftx_sat::UplinkError::Band(r) = e {
                app.show_toast(b"FTX", crate::screens::transmit::short(r).as_bytes(), false);
            }
            if !scan {
                sat_launch_refused(live, was_sticky_retry);
            }
            return false;
        }
    };
    let payload = if scan {
        let Some(payload) = live.scan_payload() else { return false };
        payload
    } else {
        let payload = {
            let mut inner = live.0.borrow_mut();
            encode_structured(resp.tx_msg.as_str(), &mut inner.hash)
        };
        let Some(payload) = payload else {
            app.show_toast(b"FTX", b"Bad FT8 call", false);
            sat_launch_refused(live, was_sticky_retry);
            return false;
        };
        payload
    };
    let mut tones = [0u8; ftx_ft4::FT4_TONES];
    if write_ft4_tones(&payload, &mut tones).is_none() {
        if !scan {
            sat_launch_refused(live, was_sticky_retry);
        }
        return false;
    }
    for tone in &mut tones {
        *tone = mirror_tone(*tone);
    }
    let chunks = ftx_ft4::pack_tones(&tones);
    // `plan.tx` is the coarse mirrored-tone-0 carrier and `plan.doppler` its residual. The firmware treats
    // `SatFtxTx.audio_hz == 0` as cancel, so carry one Freq10 step (10 Hz) in the audio field and subtract
    // the same 10 Hz (1000 cHz) from the residual: `tx*10000 + audio*1000 + start_chz*10` (mHz) is unchanged.
    const AUDIO_STEP_HZ: u16 = 10;
    let start_chz = plan.doppler.start_chz - 1000;
    // Frame-start carrier in Hz, rounded to 1 Hz: `plan.tx` (10 Hz) + the residual (cHz), with the 10 Hz
    // accounting step in `SatFtxTx.audio_hz` cancelling `-1000` cHz. Known limits: this does not include the
    // firmware's `cal.tx_word` or per-symbol tone stepping, and in-frame Doppler drift is not recorded.
    let tx_rf_hz = {
        let num = i64::from(plan.tx) * 10_000 + i64::from(plan.doppler.start_chz) * 10;
        let hz = if num >= 0 { (num + 500) / 1000 } else { (num - 500) / 1000 };
        hz as u32
    };
    let op = screen_op(&s);
    app.out.push(RadioCmd::FtxProto(FtxProto::Ft4 as u8));
    app.out.push(RadioCmd::FtxEmit(app.set.ftx_shape.min(2)));
    app.out.push(RadioCmd::FtxDoppler {
        start_chz,
        rate_chz_s: plan.doppler.rate_chz_s,
        accel_chz_s2: plan.doppler.accel_chz_s2,
    });
    for (i, c) in chunks.iter().enumerate() {
        app.out.push(RadioCmd::FtxTones { chunk: i as u8, packed: *c });
    }
    let region_idx = txplan::Region::ALL.iter().position(|&r| r == region).unwrap_or(0) as u8;
    app.out.push(RadioCmd::TxPlan {
        tx: plan.tx,
        region: region_idx,
        extend: app.set.extend_tx,
        confirmed: false,
    });
    app.out.push(RadioCmd::SatFtxTx {
        elapsed_ms: elapsed_ms as u16,
        audio_hz: AUDIO_STEP_HZ,
        power: app.set.ftx_power.min(2),
    });
    if scan {
        if let Some(m) = esftx::Payload::from_bytes(payload).and_then(|p| p.message()) {
            resp.tx_msg = ferrite_core::ftx_qso::StrBuf::from_bytes(m.as_str().as_bytes());
        }
    }
    app.finish_ftx_tx_log(data);
    live.tx_log_launched(data, dial, s.ft4);

    {
        let mut inner = live.0.borrow_mut();
        inner.pending_tx = None;
        inner.in_flight = Some(InFlight {
            resp,
            slot: cur_slot as u16,
            tx_hz,
            start_elapsed_ms: elapsed_ms as u16,
            freq: dial,
            tx_rf_hz,
            op,
            scan,
        });
        inner.last_tx_hz = tx_hz;
        inner.last_tx_rf_hz = tx_rf_hz;
        inner.ver = inner.ver.wrapping_add(1);
    }
    if !scan {
        live.note_launched();
    }
    write_view(app, Ftx { tx: true, seq: s.seq.wrapping_add(1), ..s });
    if scan {
        let mut shown = [0u8; 16];
        let n = esftx::Payload::from_bytes(payload)
            .and_then(|p| p.message())
            .map(|m| {
                let b = m.as_str().as_bytes();
                let n = b.len().min(shown.len());
                shown[..n].copy_from_slice(&b[..n]);
                n
            })
            .unwrap_or(0);
        record_tx_at(app, data, tx_hz, cur_slot as u16, &shown[..n], utc_ms);
    } else {
        record_tx_at(app, data, tx_hz, cur_slot as u16, resp.tx_msg.as_bytes(), utc_ms);
    }
    true
}

/// `CALL TEST` for the XIT search: the station callsign, at most 8 characters, then ` TEST`.
pub(crate) fn xit_scan_text(call: &[u8], out: &mut [u8; 13]) -> Option<usize> {
    let n = call.len().min(8);
    if n == 0 {
        return None;
    }
    for (i, &b) in call[..n].iter().enumerate() {
        out[i] = b.to_ascii_uppercase();
    }
    out[n] = b' ';
    out[n + 1..n + 5].copy_from_slice(b"TEST");
    Some(n + 5)
}

/// Saved XIT plus this trial, shifted by how far the echo sat from `aim_hz`, rounded to 0.1 kHz.
/// Positive means the echo was high, so the uplink must rise (which lowers the downlink audio).
pub(crate) fn xit_steps_from_echo(saved_steps: i16, trial_hz: i16, heard_hz: u16, aim_hz: u16) -> i16 {
    let hz = i32::from(saved_steps) * 100 + i32::from(trial_hz) + i32::from(heard_hz) - i32::from(aim_hz);
    let steps = if hz >= 0 { (hz + 50) / 100 } else { (hz - 50) / 100 };
    steps.clamp(-100, 100) as i16
}

fn write_xit_toast(steps: i16, buf: &mut [u8; 12]) -> usize {
    buf[0] = b'X';
    buf[1] = b'I';
    buf[2] = b'T';
    buf[3] = b' ';
    buf[4] = if steps < 0 { b'-' } else { b'+' };
    let a = steps.unsigned_abs();
    let whole = a / 10;
    let mut n = 5;
    if whole >= 10 {
        buf[n] = b'0' + (whole / 10) as u8;
        n += 1;
    }
    buf[n] = b'0' + (whole % 10) as u8;
    n += 1;
    buf[n] = b'.';
    n += 1;
    buf[n] = b'0' + (a % 10) as u8;
    n + 1
}

/// Long A/B/C on the RS-44 decoded list. One free-text frame per 7.5 s slot, walking the uplink around the
/// saved XIT, until that frame comes back or seven trials are done.
pub(crate) fn start_xit_scan(s: Ftx, app: &mut App, data: &dyn Data) {
    if s.opt != 0 || s.view != 0 || !is_sat(&s) {
        return;
    }
    let Some(live) = data.ftx() else { return };
    if live.scan_on() || s.tx || live.in_flight() || live.carrier_active() || carrier_held(app, data) {
        app.show_toast(b"FTX", b"In progress", false);
        return;
    }
    if !check_tx_preconditions(app, s, data) {
        return;
    }
    let mut raw = [0u8; 13];
    let Some(n) = xit_scan_text(app.set.callsign.as_bytes(), &mut raw) else {
        app.show_toast(b"FTX", b"Bad FT8 call", false);
        return;
    };
    let text = core::str::from_utf8(&raw[..n]).unwrap_or("");
    let Ok(packed) = esftx::Payload::free_text(text) else {
        app.show_toast(b"FTX", b"Bad FT8 call", false);
        return;
    };
    let _ = live.cancel_all();
    let origin = app.set.ftx_rs44_xit;
    live.arm_xit_scan(packed.to_bytes(), app.set.ftx_tx_hz, origin);
    app.show_toast(b"FTX", b"XIT scan", false);
    xit_scan_tick(app, data, s);
}

/// Send the next XIT trial when the previous slot has ended without our echo, or the search has just armed.
fn xit_scan_tick(app: &mut App, data: &dyn Data, s: Ftx) {
    let Some(live) = data.ftx() else { return };
    if live.carrier_active() || carrier_held(app, data) {
        return;
    }
    if !live.scan_on() {
        return;
    }
    if !is_sat(&s) {
        restore_xit(app, live.clear_xit_scan());
        return;
    }
    if live.in_flight() {
        return;
    }
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    let p = ftx_ft4::slot_phase(utc_ms);
    let (slot, elapsed_ms) = (p.slot as u32, u32::from(p.elapsed_ms));
    let Some(scan) = live.xit_scan() else { return };
    if scan.slot == slot {
        return;
    }
    if scan.slot != XIT_SCAN_NONE && slot > scan.slot && scan.next as usize >= XIT_TRIAL_STEPS.len() {
        restore_xit(app, live.clear_xit_scan());
        app.show_toast(b"FTX", b"No echo", false);
        return;
    }
    if scan.next as usize >= XIT_TRIAL_STEPS.len() || elapsed_ms >= max_start_ms(true) {
        return;
    }
    let trial = XIT_TRIAL_STEPS[scan.next as usize];
    app.set.ftx_rs44_xit = scan.origin.saturating_add(trial).clamp(-100, 100);
    let ok = launch_sat_plan(
        app,
        data,
        live,
        s,
        slot,
        elapsed_ms,
        utc_ms,
        TxResponse::EMPTY,
        scan.tx_hz,
        false,
        true,
    );
    if ok {
        live.mark_scan_sent(slot, scan.next + 1);
    } else {
        restore_xit(app, live.clear_xit_scan());
    }
}

pub(crate) fn restore_xit(app: &mut App, origin: Option<i16>) {
    if let Some(x) = origin {
        app.set.ftx_rs44_xit = x;
    }
}

/// Our free-text echo on the slot we just transmitted. One decode writes XIT and ends the search.
fn accept_xit_echo(app: &mut App, data: &dyn Data, payload: &[u8; 10], freq_hz_tenths: u16, slot: u32) {
    let Some(live) = data.ftx() else { return };
    let Some(scan) = live.xit_scan() else { return };
    if scan.slot != slot || scan.payload != *payload {
        return;
    }
    let steps = xit_steps_from_echo(app.set.ftx_rs44_xit, 0, freq_hz_tenths / 10, scan.tx_hz);
    app.set.ftx_rs44_xit = steps;
    live.clear_xit_scan();
    let mut body = [0u8; 12];
    let n = write_xit_toast(steps, &mut body);
    app.show_toast(b"FTX", &body[..n], false);
}

/// `PTT1` (`PTT_A`): toggle CQ Even/Odd according to the pressed slot's parity (mirrors `ctrl.c:159` + `slot_loop.c:945`).
pub(crate) fn on_ptt_a(s: Ftx, app: &mut App, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    if live.scan_on() {
        app.show_toast(b"FTX", b"In progress", false);
        return;
    }
    // State's PTT1 is its CQ toggle: the engine's own CQ arm on the pressed slot's parity, the same 12-send
    // budget (`on_cq`) and the same auto-takeover a call addressed to us triggers. The receive-only/clock/
    // callsign refusals still come first, so a band that cannot transmit says why.
    if live.mode() == QsoMode::State {
        if live.cq_state().0 != CqState::Off {
            {
                let mut inner = live.0.borrow_mut();
                if let QsoEngine::State { engine } = &mut inner.engine {
                    engine.cq_left = 0;
                }
                if inner.pending_tx.is_some_and(|(_, r)| r.is_cq) {
                    inner.pending_tx = None;
                }
                inner.ver = inner.ver.wrapping_add(1);
            }
            app.show_toast(b"FTX", b"CQ OFF", false);
            return;
        }
        if !check_tx_preconditions(app, s, data) {
            return;
        }
        let utc_ms = app.utc_ms_now().unwrap_or(0);
        let (cur_slot, _) = slot_at(utc_ms, s.ft4);
        let cur_odd = (cur_slot & 1) != 0;
        {
            let mut inner = live.0.borrow_mut();
            if let QsoEngine::State { engine } = &mut inner.engine {
                engine.on_cq(cur_odd);
            }
            inner.last_tx_hz = 0;
            inner.last_tx_rf_hz = 0;
            inner.pending_tx = None;
            // A CQ starts a fresh transmit attempt: its own budget, not the previous exchange's starvation.
            inner.state_blocked = false;
            inner.state_starved = 0;
            inner.ver = inner.ver.wrapping_add(1);
        }
        state_arm(app, data);
        app.show_toast(b"FTX", if cur_odd { b"CQ ODD" } else { b"CQ EVEN" }, false);
        return;
    }
    let cur_cq = live.cq_state().0;
    if cur_cq != CqState::Off {
        {
            let mut inner = live.0.borrow_mut();
            if let QsoEngine::Stateless { cq_state, cq_repeats, cq_needs_rearm, .. } = &mut inner.engine {
                *cq_state = CqState::Off;
                *cq_repeats = 0;
                *cq_needs_rearm = false;
            }
            if inner.pending_tx.is_some_and(|(_, r)| r.is_cq) {
                inner.pending_tx = None;
            }
            inner.ver = inner.ver.wrapping_add(1);
        }
        app.show_toast(b"FTX", b"CQ OFF", false);
        return;
    }
    if !check_tx_preconditions(app, s, data) {
        return;
    }
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    let (cur_slot, _) = slot_at(utc_ms, s.ft4);
    let cur_odd = (cur_slot & 1) != 0;
    let cq_msg = build_cq_msg(app.set.callsign.as_bytes(), effective_grid4(app, data));
    if cq_msg.is_empty() {
        return;
    }
    {
        let mut inner = live.0.borrow_mut();
        if let QsoEngine::Stateless { engine, auto_level, cq_state, cq_repeats, cq_needs_rearm } = &mut inner.engine {
            *cq_state = if cur_odd { CqState::Odd } else { CqState::Even };
            *auto_level = AutoLevel::Res;
            *cq_repeats = CQ_MAX_REPEATS;
            *cq_needs_rearm = false;
            engine.clear_decision_state();
        }
        inner.pending_tx = None;
        inner.ver = inner.ver.wrapping_add(1);
    }
    let resp = TxResponse {
        tx_odd: cur_odd,
        tx_msg: cq_msg,
        freq_hz: app.set.ftx_tx_hz,
        tx_call: ferrite_core::ftx_qso::StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    schedule_tx(app, data, resp, false);
    app.show_toast(b"FTX", if cur_odd { b"CQ ODD (RES)" } else { b"CQ EVEN (RES)" }, false);
}

/// `PTT2` (`PTT_B`): cycle Auto level `OFF -> RES -> FULL -> PRE -> OFF` (mirrors `ctrl.c:178` `qso_setting_changed`).
pub(crate) fn on_ptt_b(app: &mut App, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    if live.mode() == QsoMode::State {
        app.show_toast(b"FTX", b"No auto in State", false);
        return;
    }
    let next = {
        let mut inner = live.0.borrow_mut();
        let next = match &mut inner.engine {
            QsoEngine::Stateless { engine, auto_level, cq_state, cq_repeats, cq_needs_rearm } => {
                let next = auto_level.next();
                *auto_level = next;
                *cq_state = CqState::Off;
                *cq_repeats = 0;
                *cq_needs_rearm = false;
                engine.clear_decision_state();
                next
            }
            QsoEngine::State { .. } => return,
        };
        inner.pending_tx = None;
        inner.ver = inner.ver.wrapping_add(1);
        next
    };
    let mut msg = ferrite_ui::text::Buf::<16>::new();
    msg.push(b"Auto: ");
    msg.push(next.short().as_bytes());
    app.show_toast(b"FTX", msg.as_bytes(), false);
}

/// Whether PTT2 (`PTT_B`) takes the satellite pulsed-carrier path on this screen: State mode in SAT.
pub(crate) fn carrier_eligible(s: &Ftx, data: &dyn Data) -> bool {
    is_sat(s) && data.ftx().is_some_and(|l| l.mode() == QsoMode::State)
}

/// PTT2 is still physically held on the FTX screen's RS-44 item in State, whether or not a carrier record
/// survives: a cancelled session leaves the key held and must keep blocking automatic/queued TX until release
/// (R11 / I-5).
fn carrier_held(app: &App, data: &dyn Data) -> bool {
    app.keys.is_held(Key::Ptt(PTT_B)) && ptt_view(app).is_some_and(|s| carrier_eligible(&s, data))
}

/// PTT2 down on RS-44 in State: record the hold start; the 1 s check and carrier start happen in `slot_tick`.
pub(crate) fn carrier_ptt_down(app: &mut App, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    live.set_carrier(Some(Carrier {
        down_ms: app.now(),
        session_ms: 0,
        next_ms: 0,
        tx_hz: 0,
        miss_at: 0,
        refusals_at: 0,
        phase: CARRIER_HOLD,
    }));
}

/// PTT2 up on RS-44 in State: a short hold says `No auto in State`; a running session stops at once.
pub(crate) fn carrier_ptt_up(app: &mut App, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    let Some(c) = live.take_carrier() else { return };
    if c.phase == CARRIER_HOLD {
        app.show_toast(b"FTX", b"No auto in State", false);
        return;
    }
    carrier_end_active(app);
}

/// Any other key cancels a carrier hold/session before the key's own work: a hold clears silently, a running
/// session sends the stop command and says `Carrier OFF`. Returns whether a carrier record was present.
pub(crate) fn carrier_cancel(app: &mut App, data: &dyn Data) -> bool {
    let Some(live) = data.ftx() else { return false };
    let Some(c) = live.take_carrier() else { return false };
    if c.phase != CARRIER_HOLD {
        carrier_end_active(app);
    }
    true
}

fn clear_view_tx(app: &mut App) {
    if let Some(s) = view(app) {
        if s.tx {
            write_view(app, Ftx { tx: false, ..s });
        }
    }
}

fn carrier_show(app: &mut App, on: bool) {
    if let Some(s) = view(app) {
        if s.tx != on {
            write_view(app, Ftx { tx: on, ..s });
        }
    }
}

fn carrier_end_active(app: &mut App) {
    app.out.push(RadioCmd::SatCarrier { audio_hz: 0, power: 0, on_ms: 0, tone: 0 });
    clear_view_tx(app);
    app.show_toast(b"FTX", b"Carrier OFF", false);
}

/// Plan and push one carrier window at the current UTC: the same `uplink_plan_xit` as a frame at `tx_hz`, with
/// the frame's `audio_hz = 10` / `start_chz - 1000` split and mirrored tone 0 (`CARRIER_TONE = 3`), fixed for
/// the window (`rate = accel = 0`). On failure the caller ends the session with the existing refusal text.
fn carrier_window(app: &mut App, s: Ftx, tx_hz: u16) -> Result<(), Option<&'static str>> {
    let profile = sat_profile(&s).ok_or(None)?;
    let tp = sat_pair(app, profile).ok_or(Some("no usable pair"))?;
    let dial = dial_down(profile, tp, s.sub).ok_or(Some("no usable pair"))?;
    let dop = sat_doppler(app, profile).ok_or(Some("need place"))?;
    let t_burst = app.utc_ms_now().unwrap_or(0);
    let region = app.set.tx_region();
    let plan = match dop.uplink_plan_xit(
        profile, tp, t_burst, dial, tx_hz, region, app.set.extend_tx, app.set.ftx_rs44_xit,
    ) {
        Ok(p) => p,
        Err(e) => {
            return Err(match e {
                crate::ftx_sat::UplinkError::Band(r) => Some(crate::screens::transmit::short(r)),
                crate::ftx_sat::UplinkError::Pair => Some("no usable pair"),
                _ => None,
            });
        }
    };
    let start_chz = plan
        .doppler
        .start_chz
        .checked_sub(1000)
        .ok_or(Some(crate::screens::transmit::short(ferrite_core::txplan::Refusal::OutOfBand)))?;
    let region_idx = txplan::Region::ALL.iter().position(|&r| r == region).unwrap_or(0) as u8;
    app.out.push(RadioCmd::FtxDoppler { start_chz, rate_chz_s: 0, accel_chz_s2: 0 });
    app.out.push(RadioCmd::TxPlan {
        tx: plan.tx,
        region: region_idx,
        extend: app.set.extend_tx,
        confirmed: false,
    });
    app.out.push(RadioCmd::SatCarrier {
        audio_hz: CARRIER_AUDIO_HZ,
        power: app.set.ftx_power.min(2),
        on_ms: CARRIER_ON_MS,
        tone: CARRIER_TONE,
    });
    Ok(())
}

/// The 1 s hold is up: run the one-shot start guards (a refusal ends this hold, never retried), snapshot
/// `tx_hz`, stop CQ and clear `pending_tx`, then send the first window and toast `Carrier ON`.
fn carrier_start(app: &mut App, live: &FtxLive, s: Ftx, live_all: &LiveAll, data: &dyn Data, c: Carrier) {
    if live.scan_on() || live.in_flight() {
        live.set_carrier(None);
        app.show_toast(b"FTX", b"In progress", false);
        return;
    }
    let Some(profile) = sat_profile(&s) else {
        live.set_carrier(None);
        return;
    };
    if let Some(gate) = sat_gate_for(app, profile) {
        live.set_carrier(None);
        app.show_toast(b"FTX", gate.as_bytes(), false);
        return;
    }
    if !check_tx_preconditions_inner(app, s, data) {
        live.set_carrier(None);
        return;
    }
    let tx_hz = app.set.ftx_tx_hz.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ);
    if let Err(msg) = carrier_window(app, s, tx_hz) {
        live.set_carrier(None);
        if let Some(m) = msg {
            app.show_toast(b"FTX", m.as_bytes(), false);
        }
        return;
    }
    {
        let mut inner = live.0.borrow_mut();
        if let QsoEngine::State { engine } = &mut inner.engine {
            engine.cq_left = 0;
        }
        inner.pending_tx = None;
        inner.ver = inner.ver.wrapping_add(1);
    }
    let miss_at = match live_all.mode {
        ModeLive::Sat { miss, .. } => miss,
        _ => 0,
    };
    live.set_carrier(Some(Carrier {
        down_ms: c.down_ms,
        session_ms: app.now(),
        next_ms: app.now().wrapping_add(u32::from(CARRIER_ON_MS)),
        tx_hz,
        miss_at,
        refusals_at: live_all.tx.refusals,
        phase: CARRIER_ON,
    }));
    carrier_show(app, true);
    app.show_toast(b"FTX", b"Carrier ON", false);
}

/// Every tick (before `slot_tick`'s early return): advance the carrier windows, or cancel the hold/session when
/// the screen, item, gate, QSO mode, settings page, quick menu, remote, lock, Low Power Mode, XIT scan, in-flight
/// frame, firmware refusal/miss count or TX timeout takes it away.
fn carrier_tick(app: &mut App, live_all: &LiveAll, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    let Some(c) = live.carrier() else { return };
    let screen = ptt_view(app);
    let Some(s) = screen else {
        carrier_cancel(app, data);
        return;
    };
    let Some(profile) = sat_profile(&s) else {
        carrier_cancel(app, data);
        return;
    };
    let env_blocked = s.opt != 0
        || app.qmenu.is_some()
        || app.remote_in
        || app.lock_mode() == Some(crate::settings::Lock::All)
        || live.mode() != QsoMode::State
        || QsoMode::from_byte(app.set.ftx_qso_mode) != QsoMode::State;
    let session_blocked = c.phase != CARRIER_HOLD
        && (app.low_power() || live.scan_on() || live.in_flight() || sat_gate_for(app, profile).is_some());
    if env_blocked || session_blocked {
        carrier_cancel(app, data);
        return;
    }
    let sat_miss = match live_all.mode {
        ModeLive::Sat { miss, .. } => Some(miss),
        _ => None,
    };
    // Both are cumulative firmware counters: only compare them once the session has snapshotted them
    // (`carrier_start`); in `Hold` an old refusal/miss from an earlier transmission must not kill the hold.
    if c.phase != CARRIER_HOLD {
        if live_all.tx.refusals != c.refusals_at || sat_miss.is_some_and(|m| m != c.miss_at) {
            carrier_cancel(app, data);
            return;
        }
        let timeout_ms = app.settings().tx_timeout_s().saturating_mul(1000);
        if crate::after(app.now(), c.session_ms.wrapping_add(timeout_ms)) {
            carrier_cancel(app, data);
            return;
        }
    }
    match c.phase {
        CARRIER_HOLD => {
            if !crate::after(app.now(), c.down_ms.wrapping_add(CARRIER_HOLD_MS)) {
                return;
            }
            if !matches!(live_all.mode, ModeLive::Sat { .. }) {
                // R9: when the link has not come up and a gate is still failing, refuse now with the gate's
                // reason and drop the Hold (nothing retries during this press). A clear gate keeps waiting
                // for the firmware's `ModeLive::Sat`, which can lag the link setup by a tick or two.
                if let Some(gate) = sat_gate_for(app, profile) {
                    live.set_carrier(None);
                    app.show_toast(b"FTX", gate.as_bytes(), false);
                }
                return;
            }
            carrier_start(app, live, s, live_all, data, c);
        }
        CARRIER_ON => {
            if crate::after(app.now(), c.next_ms) {
                let mut next = c;
                next.phase = CARRIER_OFF;
                next.next_ms = c.next_ms.wrapping_add(CARRIER_PERIOD_MS - u32::from(CARRIER_ON_MS));
                live.set_carrier(Some(next));
                carrier_show(app, false);
            } else {
                carrier_show(app, true);
            }
        }
        CARRIER_OFF => {
            if crate::after(app.now(), c.next_ms) {
                match carrier_window(app, s, c.tx_hz) {
                    Ok(()) => {
                        let mut next = c;
                        next.phase = CARRIER_ON;
                        next.next_ms = c.next_ms.wrapping_add(u32::from(CARRIER_ON_MS));
                        live.set_carrier(Some(next));
                        carrier_show(app, true);
                    }
                    Err(msg) => {
                        live.take_carrier();
                        app.out.push(RadioCmd::SatCarrier { audio_hz: 0, power: 0, on_ms: 0, tone: 0 });
                        clear_view_tx(app);
                        if let Some(m) = msg {
                            app.show_toast(b"FTX", m.as_bytes(), false);
                        } else {
                            app.show_toast(b"FTX", b"Carrier OFF", false);
                        }
                    }
                }
            } else {
                carrier_show(app, false);
            }
        }
        _ => {}
    }
}

/// Clicks and live RX share one decision and one log path, including a closing TX6.
fn state_rx(app: &mut App, data: &dyn Data, s: Ftx, rx: &MsgMeta, odd: bool, click: bool) {
    let Some(live) = data.ftx() else { return };
    sync_ground_rx(live, &s);
    let now = app.utc_ms_now().map_or(0, |ms| (ms / 1000) as u32);
    let (log, tx_hz, tx_rf_hz, rx_carrier_hz) = {
        let mut inner = live.0.borrow_mut();
        let QsoEngine::State { engine } = &mut inner.engine else { return };
        let new_call = click && engine.qso.is_none_or(|q| q.call != rx.call_de);
        let log = match engine.process_rx(app.set.callsign.as_bytes(), rx, odd, now, click) {
            RxResult::Processed(log) => log,
            RxResult::OwnSignal if click => {
                app.show_toast(b"FTX", b"Own signal", false);
                return;
            }
            RxResult::Invalid if click => {
                app.show_toast(b"FTX", b"Invalid message", false);
                return;
            }
            _ => return,
        };
        if new_call {
            inner.last_tx_hz = 0;
            inner.last_tx_rf_hz = 0;
        }
        if click {
            inner.state_blocked = false;
            inner.state_starved = 0;
        }
        inner.pending_tx = None;
        inner.ver = inner.ver.wrapping_add(1);
        (log, inner.last_tx_hz, inner.last_tx_rf_hz, inner.rx_carrier_hz)
    };
    if click {
        write_view(app, s);
    }
    if let Some(q) = log {
        // A click on TX4 can log before the first launch. Use the planned offset then.
        let tx_hz = if tx_hz != 0 {
            tx_hz
        } else if app.set.ftx_hold_tx {
            app.set.ftx_tx_hz
        } else {
            q.rx_hz.clamp(TX_DELTA_MIN_HZ, TX_DELTA_MAX_HZ)
        };
        let (proto, prop, submode) = screen_fields(&s);
        let rec = log_record(
            &q, app.set.callsign.as_bytes(), effective_grid4(app, data).unwrap_or([0; 4]),
            now, rx_carrier_hz, tx_rf_hz, tx_hz, proto, prop, submode,
        );
        queue_log(live, rec);
        drain_log(app, data, live);
    }
    state_arm(app, data);
}

/// Short OK selects a decoded row for the current engine.
pub(crate) fn on_click_row(s: Ftx, app: &mut App, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    let Some(Item::Heard(h)) = live.at(s.cur.sel) else {
        return;
    };
    if live.mode() == QsoMode::State && live.0.borrow().msg[s.cur.sel as usize].flags & FLAG_UNSTRUCTURED != 0 {
        app.show_toast(b"FTX", b"Invalid message", false);
        return;
    }
    let row_sat = live.row_sat(s.cur.sel);
    let row_sub = live.row_sub(s.cur.sel);
    let cur_sat = is_sat(&s);
    // The row and the current item must agree; a satellite row's sub-dial must be proven and valid.
    if row_sat != cur_sat || (row_sat && row_sub == SUB_UNKNOWN) {
        app.show_toast(b"FTX", b"Freq unknown", false);
        return;
    }
    let mut s = s;
    if row_sat {
        let Some(profile) = sat_profile(&s) else {
            app.show_toast(b"FTX", b"Freq unknown", false);
            return;
        };
        if row_sub >= profile.sub_count {
            app.show_toast(b"FTX", b"Freq unknown", false);
            return;
        }
        // Clicking a valid row locks its sub-dial as the current one (the reply goes out there).
        if row_sub != s.sub {
            s.sub = row_sub;
            if live.mode() == QsoMode::Stateless {
                write_view(app, s);
            }
        }
    }
    if !check_tx_preconditions(app, s, data) {
        return;
    }
    let sec = app.utc_ms_now().map_or(0, |ms| (ms / 1000) as u32);
    match live.mode() {
        QsoMode::Stateless => {
            let slot_len_ms = if s.ft4 { ftx_ft4::FT4_SLOT_MS as u32 } else { 15_000 };
            sync_ground_rx(live, &s);
            let (rx_carrier_hz, last_tx_hz) = {
                let inner = live.0.borrow();
                (inner.rx_carrier_hz, inner.last_tx_hz)
            };
            let (proto, prop, submode) = screen_fields(&s);
            let ctx = QsoCtx {
                local_call: app.set.callsign.as_bytes(),
                local_grid4: effective_grid4(app, data),
                auto_level: AutoLevel::Off,
                now: sec,
                rx_slot_start: u32::from(h.slot_id) * slot_len_ms / 1000,
                rx_carrier_hz,
                tx_offset_hz: last_tx_hz,
                proto,
                prop,
                submode,
            };
            let out = {
                let mut inner = live.0.borrow_mut();
                if let QsoEngine::Stateless { engine, auto_level, cq_state, cq_repeats, cq_needs_rearm } =
                    &mut inner.engine
                {
                    // Experimental: cleared before the line is known to be a reply. An own echo still lands here.
                    *auto_level = AutoLevel::Off;
                    *cq_state = CqState::Off;
                    *cq_repeats = 0;
                    *cq_needs_rearm = false;
                    engine.clear_decision_state();
                }
                inner.pending_tx = None;
                inner.ver = inner.ver.wrapping_add(1);
                match &mut inner.engine {
                    QsoEngine::Stateless { engine, .. } => {
                        engine.on_user_message(&ctx, h.text(), h.snr, h.hz, h.odd)
                    }
                    QsoEngine::State { .. } => EngineOut::EMPTY,
                }
            };
            drain_records(app, data, live, &out);
            if let Some(resp) = out.tx {
                schedule_tx(app, data, resp, false);
            } else {
                app.show_toast(b"FTX", b"Invalid message", false);
            }
        }
        QsoMode::State => {
            let rx = parse_rx_text(app.set.callsign.as_bytes(), h.text(), h.snr, h.hz);
            state_rx(app, data, s, &rx, h.odd, true);
        }
    }
}

fn maybe_schedule_cq(app: &mut App, data: &dyn Data, cur_slot: u32, elapsed_ms: u32) {
    let Some(live) = data.ftx() else { return };
    if live.scan_on() || live.carrier_active() || carrier_held(app, data) {
        return;
    }
    let want_odd = {
        let mut inner = live.0.borrow_mut();
        if inner.pending_tx.is_some() {
            return;
        }
        let QsoEngine::Stateless { cq_state, cq_repeats, cq_needs_rearm, .. } = &mut inner.engine else {
            return;
        };
        if *cq_state == CqState::Off {
            return;
        }
        if *cq_needs_rearm {
            // Experimental: ft8d refills here too. On RS-44 the reply that should replace this CQ is often absent.
            *cq_repeats = CQ_MAX_REPEATS;
            *cq_needs_rearm = false;
        }
        if *cq_repeats == 0 {
            return;
        }
        cq_state.odd()
    };
    let cq_msg = build_cq_msg(app.set.callsign.as_bytes(), effective_grid4(app, data));
    if cq_msg.is_empty() {
        return;
    }
    let max_start = max_start_ms(view(app).is_some_and(|s| s.ft4));
    let target_slot = next_tx_slot(want_odd, cur_slot, elapsed_ms, max_start);
    let resp = TxResponse {
        tx_odd: want_odd,
        tx_msg: cq_msg,
        freq_hz: app.set.ftx_tx_hz,
        tx_call: ferrite_core::ftx_qso::StrBuf::EMPTY,
        tx_order: 1,
        tx_snr: 0,
        tx_initiate: true,
        is_cq: true,
    };
    live.0.borrow_mut().pending_tx = Some((target_slot, resp));
}

#[inline(never)]
fn handle_tx_done(app: &mut App, live_all: &LiveAll, data: &dyn Data, s: Ftx, now_sec: u32) {
    let sat = is_sat(&s);
    // Both Radio modes report the same shared `ftx_tx_done` counter: read only the variant that matches the
    // band item up now, and (re)prime when that variant changes so one item's frame completion never lands on
    // the other's in-flight snapshot.
    let tx_done = if sat {
        match live_all.mode {
            ModeLive::Sat { tx_done, .. } => tx_done,
            _ => return,
        }
    } else {
        match live_all.mode {
            ModeLive::Ftx { tx_done, .. } => tx_done,
            _ => return,
        }
    };
    let Some(live) = data.ftx() else { return };
    sync_ground_rx(live, &s);
    let (finished, rx_carrier_hz) = {
        let mut inner = live.0.borrow_mut();
        if !inner.tx_done_primed || inner.tx_done_sat != sat {
            inner.last_tx_done = tx_done;
            inner.tx_done_primed = true;
            inner.tx_done_sat = sat;
            return;
        }
        if tx_done == inner.last_tx_done {
            return;
        }
        inner.last_tx_done = tx_done;
        (inner.in_flight.take(), inner.rx_carrier_hz)
    };
    let Some(flight) = finished else { return };
    // An XIT-search frame is not a QSO sentence. Drop it here; the search decides the next trial.
    if flight.scan {
        return;
    }
    // State logs and chooses its reply on RX. Only a still-active CQ counts completed frames.
    if live.mode() == QsoMode::State {
        if !flight.resp.is_cq {
            return;
        }
        let exhausted = {
            let mut inner = live.0.borrow_mut();
            let QsoEngine::State { engine } = &mut inner.engine else { return };
            if !engine.is_calling_cq() {
                return;
            }
            engine.cq_left -= 1;
            let done = engine.cq_left == 0;
            inner.ver = inner.ver.wrapping_add(1);
            done
        };
        if exhausted {
            app.show_toast(b"FTX", b"CQ OFF", false);
        } else {
            state_arm(app, data);
        }
        return;
    }
    let freq = if flight.freq != 0 { flight.freq } else { rx_freq(&s) };
    let rx_carrier_hz = if rx_carrier_hz != 0 { rx_carrier_hz } else { freq.saturating_mul(10) };
    if flight.resp.is_cq {
        let off = {
            let mut inner = live.0.borrow_mut();
            let QsoEngine::Stateless { cq_state, cq_repeats, .. } = &mut inner.engine else {
                return;
            };
            if *cq_state != CqState::Off {
                *cq_repeats = cq_repeats.saturating_sub(1);
                if *cq_repeats == 0 {
                    *cq_state = CqState::Off;
                    inner.ver = inner.ver.wrapping_add(1);
                    true
                } else {
                    inner.ver = inner.ver.wrapping_add(1);
                    false
                }
            } else {
                false
            }
        };
        if off {
            app.show_toast(b"FTX", b"CQ OFF", false);
        }
        return;
    }

    let end_ms = if s.ft4 { ftx_ft4::FT4_END_MS } else { FT8_END_MS };
    let dur_ms = u32::from(end_ms).saturating_sub(u32::from(flight.start_elapsed_ms));
    let dur_s = (dur_ms + 500) / 1000;
    let (proto, prop, submode) = unpack_op(flight.op);
    let ctx = QsoCtx {
        local_call: app.set.callsign.as_bytes(),
        local_grid4: effective_grid4(app, data),
        auto_level: live.auto_level(),
        now: now_sec,
        rx_slot_start: 0,
        rx_carrier_hz,
        tx_offset_hz: flight.tx_hz,
        proto,
        prop,
        submode,
    };
    let out = {
        let mut inner = live.0.borrow_mut();
        match &mut inner.engine {
            QsoEngine::Stateless { engine, .. } => {
                engine.commit_tx(&ctx, &flight.resp, flight.tx_hz, flight.tx_rf_hz, proto, prop, submode, dur_s)
            }
            QsoEngine::State { .. } => EngineOut::EMPTY,
        }
    };
    drain_records(app, data, live, &out);

    // If our follow-up `73` (order 6) finished after a completed RX RRR/RR73, bump that record to stage 6.
    if flight.resp.tx_order == 6 {
        if let Some(mut r) = data.ftx_qso(0) {
            if r.complete && ferrite_core::ftx_qso::ieq(r.peer_call.as_bytes(), flight.resp.tx_call.as_bytes()) {
                r.stage = 6;
                r.end_time = now_sec;
                r.tx_freq_hz = flight.tx_rf_hz;
                r.tx_offset_hz = flight.tx_hz;
                data.request(Op::PutFtxQso(r));
            }
        }
    }
}

/// State repeats only if no reply was queued. Stateless decides from the previous slot's rows.
#[inline(never)]
fn run_slot_end_decide(app: &mut App, data: &dyn Data, s: Ftx, prev_slot: u32, cur_slot: u32, now_sec: u32, elapsed_ms: u32) {
    let Some(live) = data.ftx() else { return };
    if live.scan_on() || live.carrier_active() || carrier_held(app, data) {
        return;
    }
    if live.mode() == QsoMode::State {
        if live.state_slot_end(prev_slot & 1 != 0) {
            state_arm(app, data);
        }
        return;
    }
    if app.utc_ms_now().is_none() || app.set.callsign.is_empty() {
        return;
    }
    let sat = is_sat(&s);
    if let Some(profile) = sat_profile(&s) {
        if sat_gate_for(app, profile).is_some() {
            return;
        }
    }
    let freq = log_freq(app, &s);
    if freq < mhz(18) || !app.radio.tx_built {
        return;
    }
    // Snapshot decoded rows from `prev_slot` on the stack so we don't hold the RefCell borrow across Data calls.
    let mut snap = [Msg::EMPTY; KEEP];
    let mut n_snap = 0usize;
    let (auto_level, had_sticky) = {
        let mut inner = live.0.borrow_mut();
        if inner.decided_slot == cur_slot {
            return;
        }
        inner.decided_slot = cur_slot;
        let want_id = prev_slot as u16;
        for m in &inner.msg[..inner.n as usize] {
            if m.kind == KIND_HEARD && m.slot_id == want_id {
                snap[n_snap] = *m;
                n_snap += 1;
            }
        }
        match &inner.engine {
            QsoEngine::Stateless { auto_level, engine, .. } => (*auto_level, engine.has_sticky),
            QsoEngine::State { .. } => (AutoLevel::Off, false),
        }
    };

    let mut dmsgs = [DecodedMsg { text: b"", snr: 0, freq_hz: 0, time_sec: 0, odd: false, worked: false, grid_worked: false }; KEEP];
    let mut n_msgs = 0usize;
    for m in &snap[..n_snap] {
        let sat_row = m.flags & FLAG_SAT != 0;
        // On a satellite item only an attributed row of the current sub-dial is auto-replied; on a ground item
        // satellite rows never are. Unknown attribution rows never reach `compute_one`.
        let eligible = if sat { sat_row && m.sub != SUB_UNKNOWN && m.sub == s.sub } else { !sat_row };
        if !eligible {
            continue;
        }
        dmsgs[n_msgs] = DecodedMsg {
            text: &m.text[..m.len as usize],
            snr: m.snr,
            freq_hz: m.hz,
            time_sec: (i32::from(m.dt) / 10).clamp(0, 14) as i8,
            odd: m.flags & FLAG_ODD != 0,
            worked: m.flags & FLAG_CALL_WORKED != 0,
            grid_worked: m.flags & FLAG_GRID_WORKED != 0,
        };
        n_msgs += 1;
    }

    let slot_len_ms = if s.ft4 { ftx_ft4::FT4_SLOT_MS as u32 } else { 15_000 };
    sync_ground_rx(live, &s);
    let (rx_carrier_hz, last_tx_hz) = {
        let inner = live.0.borrow();
        (inner.rx_carrier_hz, inner.last_tx_hz)
    };
    let (proto, prop, submode) = screen_fields(&s);
    let ctx = QsoCtx {
        local_call: app.set.callsign.as_bytes(),
        local_grid4: effective_grid4(app, data),
        auto_level,
        now: now_sec,
        rx_slot_start: (u64::from(prev_slot) * u64::from(slot_len_ms) / 1000) as u32,
        rx_carrier_hz,
        tx_offset_hz: last_tx_hz,
        proto,
        prop,
        submode,
    };
    let rx_odd = (prev_slot & 1) != 0;
    let out = {
        let mut inner = live.0.borrow_mut();
        match &mut inner.engine {
            QsoEngine::Stateless { engine, .. } => engine.on_decoded_messages(&ctx, &dmsgs[..n_msgs], rx_odd),
            QsoEngine::State { .. } => EngineOut::EMPTY,
        }
    };
    drain_records(app, data, live, &out);

    if let Some(resp) = out.tx {
        let is_retry = auto_level == AutoLevel::Off && had_sticky && n_msgs == 0;
        schedule_tx(app, data, resp, is_retry);
    } else {
        maybe_schedule_cq(app, data, cur_slot, elapsed_ms);
    }
}

/// PIN-11: stop every FTX transmit path and temporary QSO/CQ/XIT/carrier state behind the power-on PIN. The
/// slot tick returns right after this before any carrier window, launch, slot-end decision or link retune, so
/// this tick cannot schedule anything new; nothing resumes on unlock.
fn pin_stop(app: &mut App, live_all: &LiveAll, data: &dyn Data) {
    let Some(l) = data.ftx() else { return };
    let (owner, retune, sub, sat_flight, ground_flight, carrier) = {
        let s = l.0.borrow();
        let flight = s.in_flight;
        (
            s.sat_owner,
            s.retune_slot,
            s.sat_tuned_sub,
            flight.is_some_and(|f| f.scan || f.freq != 0),
            flight.is_some_and(|f| !f.scan && f.freq == 0),
            s.carrier.is_some(),
        )
    };
    let view_s = view(app);
    let sat_view = view_s.is_some_and(|s| is_sat(&s));
    let sat = owner == SAT_OWNER_NEW
        || retune != NO_SLOT
        || sub != SAT_SUB_NONE
        || l.scan_on()
        || carrier
        || sat_flight
        || sat_view && (l.has_pending_or_target() || view_s.is_some_and(|s| s.tx));
    if sat {
        // The existing leave order: carrier stop, a same-tick tx_done/log first, the SatFtxTx cancel,
        // cancel_all and XIT restore, then the downlink stop. sat_teardown also clears pending/in-flight/scan.
        sat_teardown(app, live_all, data);
        l.set_sat_owner(SAT_OWNER_NONE);
        // Baseline sat_leave_finish only cancels in-flight/pending/target frames: a bare armed XIT scan has
        // none of those, so the PIN clears it unconditionally here rather than widening unlocked teardown.
        if l.scan_on() {
            restore_xit(app, l.cancel_all());
        }
    } else {
        let view_tx = view_s.is_some_and(|s| s.tx);
        let pending = l.has_pending_or_target();
        if ground_flight || view_tx {
            app.out.push(RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
        }
        if ground_flight || pending || view_tx {
            restore_xit(app, l.cancel_all());
            drain_log(app, data, l);
        }
    }
    // A stopped frame's view TX mark never survives the PIN, whether the screen is current or under BACK.
    if let Some(s) = view(app) {
        if s.tx {
            write_view(app, Ftx { tx: false, ..s });
            bump_seq(app);
        }
    }
}

/// A UTC slot boundary crossed: commit finished TX, bump `seq`, run `ft8d` slot-end decision, and launch due TX.
/// FT8 uses its 15 s slot; FT4 uses its 7.5 s slot (`ftx_ft4::slot_phase`).
pub fn slot_tick(app: &mut App, live_all: &LiveAll, data: &dyn Data) {
    if app.pin_locked() {
        pin_stop(app, live_all, data);
        return;
    }
    // The PTT2 carrier runs and cancels here every tick, before the early return below: leaving the screen must
    // still stop it and clear its state.
    carrier_tick(app, live_all, data);
    // RS-44's downlink is tuned here (the item is `Mode::Off` and sends no `SatRx` of its own): every 7.5 s
    // slot before its boundary, and off once when the item closes. The decoder is the shared FT4 one, separate.
    // The decode path (`heard`) feeds the engine; the tick only drives the link: the frame's turn, the Radio's
    // `tx_done`, and the exchange's log. The pass alarm and the APRS pages replace the item and leave.
    let (owner, left_ftx) = sat_owner_sync(app, live_all, data);
    if owner == SAT_OWNER_NEW {
        sat_link_tick(app, live_all, data);
    }
    let sview = view(app);
    // The QSO mode's P-1 analogue: an outside writer changes `ftx_qso_mode` without the screen's entry, so the
    // active engine would diverge for good. Converge through the same `set_qso_mode` the settings row uses, but
    // never while a frame is on the air or in flight: its snapshot belongs to the old exchange. An armed but
    // unsendable exchange is not a reason to keep the stale mode; the whole point is to let the setting land,
    // and `set_qso_mode` drops that exchange. Once the two agree no call is made, so it is synthesized once.
    if let Some(live) = data.ftx() {
        // Retry a log the store refused on an earlier tick. A leave torn down this tick already drained it.
        if !left_ftx {
            drain_log(app, data, live);
        }
        let want = QsoMode::from_byte(app.set.ftx_qso_mode);
        let on_air = sview.is_some_and(|s| s.tx);
        if live.mode() != want && !on_air && live.0.borrow().in_flight.is_none() {
            set_qso_mode(app, data, want);
        }
    }
    let Some(mut s) = sview else { return };
    // P-1: an outside writer (the Console's `SETTINGS` record) changes the saved mode without queueing a
    // pending switch, so the screen would diverge from it for good. Converge the active mode on the setting
    // at the next slot boundary: synthesize the pending once, and only when none is queued (a user's pending
    // mode/window/op wins; after `apply_pending` lands it the screen and the setting agree, so nothing is
    // queued again and no extra command is sent).
    let target = op_from_settings(app.set.ftx_proto, app.set.ftx_prop);
    if s.pending == 0 && s.op() != target {
        s.set_pending_full(s.effective_mode(), s.effective_win(), target);
        if target != FtxOp::Sat {
            app.set.ftx_band = encode_band(target.proto(), default_index(target.proto()));
        }
    }
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    let sec = (utc_ms / 1000) as u32;
    let (slot, into_ms) = slot_at(utc_ms, s.ft4);
    let proto = if s.ft4 { FtxProto::Ft4 } else { FtxProto::Ft8 };

    // 1) Process hardware TX completion before slot-boundary cleanup.
    handle_tx_done(app, live_all, data, s, sec);

    // A missed frame cannot block the next launch. State retries only at peer-slot end.
    if let Some(live) = data.ftx() {
        abandon_slot_passed(live, slot);
    }

    let started = !s.primed;
    let boundary = s.primed && s.slot != slot;
    let mut switched = false;
    let mut entered_sat = false;
    let mut left_sat = false;
    if boundary {
        s.tx = false;
        s.seq = s.seq.wrapping_add(1);
        // A pending mode/window/op takes effect at the start of the new slot, with the bumped seq.
        let before = s.op();
        crate::screens::ftx::apply_pending(&mut s);
        if s.op() != before {
            switched = true;
            entered_sat = s.op() == FtxOp::Sat;
            left_sat = before == FtxOp::Sat;
            carrier_cancel(app, data);
            if entered_sat {
                let idx = resolve_sat_index(&mut app.set.ftx_sat_name);
                s.band = idx;
                let profile = sat_profile_at(idx);
                s.sub = default_sub_for(app, profile);
                // Only the current FTX screen owns the link; a screen over it (Records, ...) leaves the
                // owner unset until the FTX screen is current again.
                if matches!(app.screen, Screen::Ftx(_)) {
                    if let Some(live) = data.ftx() {
                        live.sat_clear_ring();
                        live.set_sat_owner(SAT_OWNER_NEW);
                    }
                }
            } else {
                app.set.ftx_band = encode_band(s.proto(), s.band); // the new ground mode's default dial item
            }
            // A QSO cannot cross modes; drop its scheduling, then resync the slot number to the new grid.
            if let Some(live) = data.ftx() {
                restore_xit(app, live.cancel_all());
                live.reset_tx_feedback();
            }
            s.slot = if s.ft4 { ftx_ft4::slot_phase(utc_ms).slot as u32 } else { sec / 15 };
        } else {
            s.slot = slot;
        }
    } else {
        let end_ms = if proto == FtxProto::Ft4 { ftx_ft4::FT4_END_MS } else { FT8_END_MS };
        if s.tx
            && app.utc_ms_now().is_some()
            && into_ms >= u32::from(end_ms)
            && !data.ftx().is_some_and(|l| l.carrier_active())
        {
            s.tx = false;
            s.seq = s.seq.wrapping_add(1);
        }
        s.slot = slot;
    }
    s.primed = true;
    write_view(app, s);
    if switched {
        if left_sat {
            sat_release(app, data); // SatZif(false) + SatRx(0) before the ground FtxRx
        }
        // The switch reset the dial to the new table's default: retune the receiver to it (SAT sends none).
        crate::screens::ftx::send_rx_with(app, data);
    }
    // B-1b: a State exchange whose frame never keys (a TX-plan refusal, a held PTT, low battery) must not retry
    // for ever. A due frame refused since the last boundary counts one starved slot; after
    // [`STATE_STARVE_SLOTS`] the exchange is dropped, so later decodes neither re-arm it nor repeat the toast.
    if boundary && !switched {
        if let Some(live) = data.ftx() {
            if live.state_slot_starved() {
                live.stop_starved_state();
                app.show_toast(b"FTX", b"QSO abandoned", false);
            }
        }
    }
    if started || boundary || data.ftx().is_some_and(|live| live.is_empty()) {
        retitle(app, data);
    }

    // 2) Let the active engine handle the just-finished RX slot.
    if app.utc_ms_now().is_some() && !s.tx && !switched {
        // Drop any stale pending TX whose target slot has already passed.
        if let Some(live) = data.ftx() {
            let mut inner = live.0.borrow_mut();
            if inner.pending_tx.is_some_and(|(ts, _)| ts < slot) {
                inner.pending_tx = None;
            }
        }
        if boundary && slot > 0 {
            run_slot_end_decide(app, data, s, slot - 1, slot, sec, into_ms);
        }
        // 3) Launch any pending TX scheduled for this slot while still inside the protocol's start window.
        let _ = launch_pending_now(app, data, false);
        xit_scan_tick(app, data, s);
    }
    if entered_sat && sat_owner_now(app) == SAT_OWNER_NEW {
        // Stop the ground FTX mode before opening the satellite link: the satellite item is `Mode::Off`, so
        // `reconcile_mode` right after this tick would otherwise send `FtxRx { freq: 0 }` after `SatZif(true)`/
        // `SatRx` and the firmware would stop the link again.
        app.stop_ground_ftx();
        // Open the satellite link in the same boundary tick the mode becomes SAT.
        sat_link_tick(app, live_all, data);
    }
    sat_link_after(app, live_all, data);
}

/// Write the `RX` title for the band on screen, at this UTC second. Nothing is written without a status-bar clock.
pub(crate) fn retitle(app: &mut App, data: &dyn Data) {
    retitle_as(app, data, false);
}

fn retitle_as(app: &mut App, data: &dyn Data, tx: bool) {
    retitle_at(app, data, tx, app.utc_ms_now());
}

fn retitle_at(app: &mut App, data: &dyn Data, tx: bool, utc_ms: Option<u64>) {
    let Some(utc_ms) = utc_ms else { return };
    let Some(screen) = view(app) else { return };
    let Some(live) = data.ftx() else { return };
    let sec = (utc_ms / 1000) as u32;
    let (slot_id, ord, odd) = if screen.ft4 {
        let p = ftx_ft4::slot_phase(utc_ms);
        (p.slot as u16, p.slot as u32, (p.slot & 1) != 0)
    } else {
        let slot = sec / 15;
        (slot as u16, slot.saturating_mul(2), (slot & 1) != 0)
    };
    let before = live.len();
    let overwrite = live.ends_with_title();
    // A satellite item's title names its live USB lower-sideband dial (`435.610`), not the profile name.
    let sat_label = if sat_profile(&screen).is_some() {
        let Some(freq) = sat_dial(app, &screen) else { return };
        Some(crate::slot::mhz3(freq))
    } else {
        None
    };
    let label: &[u8] = match &sat_label {
        Some(b) => b.as_bytes(),
        None => band_label(&screen).as_bytes(),
    };
    live.put_title(sec, label, tx, slot_id, ord, odd);
    if !overwrite {
        follow(app, before, live.len());
    }
}

/// Mark the current slot's title as `TX` and append `TX <hz> <msg>` underneath it.
#[cfg(test)]
pub(crate) fn record_tx(app: &mut App, data: &dyn Data, hz: u16, slot_id: u16, msg: &[u8]) {
    let utc_ms = app.utc_ms_now();
    retitle_at(app, data, true, utc_ms);
    record_tx_row(app, data, hz, slot_id, msg);
}

fn record_tx_at(app: &mut App, data: &dyn Data, hz: u16, slot_id: u16, msg: &[u8], utc_ms: u64) {
    retitle_at(app, data, true, Some(utc_ms));
    record_tx_row(app, data, hz, slot_id, msg);
}

fn record_tx_row(app: &mut App, data: &dyn Data, hz: u16, slot_id: u16, msg: &[u8]) {
    let Some(live) = data.ftx() else { return };
    let before = live.len();
    live.put_tx(hz, slot_id, msg);
    follow(app, before, live.len());
}

/// The highlight stays on its row. One that is already on the last row follows a row added below it. Only while
/// the FTX screen is current.
fn follow(app: &mut App, before: u16, after: u16) {
    if !matches!(app.screen, Screen::Ftx(_)) {
        return;
    }
    let Some(mut s) = view(app) else { return };
    let dropped = before == KEEP as u16 && after == before;
    let at_tail = before == 0 || s.cur.sel.saturating_add(1) >= before;
    if dropped {
        s.cur.sel = s.cur.sel.saturating_sub(1);
        s.cur.top = s.cur.top.saturating_sub(1);
    }
    if at_tail && after > 0 {
        s.cur.sel = after - 1;
    } else if s.cur.sel >= after {
        s.cur.sel = after.saturating_sub(1);
    }
    const PAGE: u16 = 12;
    if after == 0 {
        s.cur.sel = 0;
        s.cur.top = 0;
    } else if s.cur.sel < s.cur.top {
        s.cur.top = s.cur.sel;
    } else if s.cur.top + PAGE <= s.cur.sel {
        s.cur.top = s.cur.sel + 1 - PAGE;
    }
    write_view(app, s);
}

/// The UTC slot and DT (`ms` from the nominal +0.5 s) of an `esftx` candidate from a continuous
/// receiver whose first sample sat at `capture_slot` / `origin_ms`. `start_ms` is relative to
/// that first sample, so later slots advance by whole periods.
///
/// The fold is centred on half a period, so the window covers DT `[-period/2 - 500, period/2 - 500)`
/// (-4.25..+3.25 s for FT4, -8.0..+7.0 s for FT8). A frame's time from the nominal start is
/// `dt = abs - 500`, and folding `abs` into `[0, period)` wraps a frame starting before the boundary
/// (negative `abs`) into the previous slot with a huge positive DT. A 1 s fold only reached
/// DT -1.5 s: with the clock 2 s behind, every FT8 frame sat 12.7..13.4 s into the previous slot's
/// tail, so the list showed +9.9 s (clamped) and rows arrived one slot after their label (their
/// titles overwritten or merged).
#[must_use]
pub fn es_slot_dt(capture_slot: u32, origin_ms: i32, start_ms: i32, ft4: bool) -> (u32, i32) {
    let period: i64 = if ft4 { 7_500 } else { 15_000 };
    let fold = period / 2;
    let abs = i64::from(origin_ms) + i64::from(start_ms);
    let shifted = abs + fold;
    let slot = u32::try_from(i64::from(capture_slot).saturating_add(shifted.div_euclid(period))).unwrap_or(capture_slot);
    let dt_ms = (shifted.rem_euclid(period) - fold - 500) as i32;
    (slot, dt_ms)
}

/// `seq` moves on (mode, band, sideband, clear, or a slot boundary), restarting the decoder.
pub fn bump_seq(app: &mut App) {
    let Some(mut s) = view(app) else { return };
    s.seq = s.seq.wrapping_add(1);
    write_view(app, s);
}

/// T3-01: the one way the FTX QSO mode changes (the settings page's `QSO mode` row and the slot tick's
/// outside-write convergence both call only this). The setting is written at once and takes effect
/// immediately: a frame on the air is cut, as Exit cuts one, because a QSO cannot cross modes; the other engine
/// variant is constructed from scratch, which resets all of its decision state. The decoded list and the flash
/// log are kept.
pub fn set_qso_mode(app: &mut App, data: &dyn Data, mode: QsoMode) {
    carrier_cancel(app, data);
    app.set.ftx_qso_mode = mode as u8;
    if let Some(s) = view(app) {
        if s.tx {
            if is_sat(&s) {
                app.out.push(RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
            } else {
                app.out.push(RadioCmd::FtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
            }
            write_view(app, Ftx { tx: false, ..s });
            bump_seq(app);
        }
    }
    if let Some(live) = data.ftx() {
        restore_xit(app, live.set_mode(mode));
    }
}

impl App {
    /// What the DSP task should install. `None` once the screen has left or while transmitting: the claim is released.
    pub fn ftx_dsp_cfg(&self, live: &LiveAll, store: &impl crate::chan::ChannelStore) -> Option<FtxDspCfg> {
        dsp_cfg(self, live, store.data())
    }

    /// A payload the decoder just finished. Unpacked into the RAM list under its capture slot's title.
    ///
    /// FT8 has no frequency-slope track, so the slope provenance is the unknown sentinel. FT4 hits
    /// that carry a slope go through [`Self::ftx_heard_ft4`].
    pub fn ftx_heard(
        &mut self,
        store: &impl crate::chan::ChannelStore,
        payload: &[u8; 10],
        freq_hz_tenths: u16,
        snr_db: i8,
        start_hop: i16,
        origin_ms: u16,
        capture_slot: u32,
    ) {
        self.ftx_heard_ft4(
            store, payload, freq_hz_tenths, snr_db, start_hop, origin_ms, capture_slot, SLOPE_UNKNOWN_Q8,
            SLOPE_UNKNOWN_Q8,
        );
    }

    /// An FT4 payload with the received track's slope provenance: `slope_q8` is the final
    /// `1/256` bin per symbol the track transmitted on (referenced to
    /// [`uftx::ft4rx::SLOPE_REF_SYMBOL`]) and `init_q8` is the slope it was configured with. The two
    /// are equal when the slope is the configured prediction rather than an independent
    /// measurement; see [`uftx::Ft4Hit::slope_is_measured`].
    pub fn ftx_heard_ft4(
        &mut self,
        store: &impl crate::chan::ChannelStore,
        payload: &[u8; 10],
        freq_hz_tenths: u16,
        snr_db: i8,
        start_hop: i16,
        origin_ms: u16,
        capture_slot: u32,
        slope_q8: i16,
        init_q8: i16,
    ) {
        heard(
            self,
            store.data(),
            payload,
            freq_hz_tenths,
            snr_db,
            start_hop,
            origin_ms,
            capture_slot,
            slope_q8,
            init_q8,
            None,
            None,
        )
    }

    /// A decode from `esftx`. `start_ms` is the frame start relative to the first sample of the
    /// capture named by `capture_slot` / `origin_ms`. `measured` is `(Hz/s, ms from frame start)`.
    pub fn ftx_heard_es(
        &mut self,
        store: &impl crate::chan::ChannelStore,
        payload: &[u8; 10],
        freq_hz_tenths: u16,
        snr_db: i8,
        start_ms: i32,
        origin_ms: i32,
        capture_slot: u32,
        ft4: bool,
        measured: Option<(f32, u16)>,
    ) {
        let (slot, dt_ms) = es_slot_dt(capture_slot, origin_ms, start_ms, ft4);
        heard(
            self,
            store.data(),
            payload,
            freq_hz_tenths,
            snr_db,
            0,
            0,
            slot,
            SLOPE_UNKNOWN_Q8,
            SLOPE_UNKNOWN_Q8,
            Some(dt_ms),
            measured,
        );
    }
}

/// The satellite record the App holds for `profile`, if any.
pub(crate) fn record(app: &App, profile: &SatProfile) -> Option<Sat> {
    let d = app.sat_data();
    (0..d.sats()).find_map(|i| d.sat(i).filter(|s| s.id == profile.norad))
}

/// The profile's one transponder entry: the first used entry whose two sides are both set and sum to
/// `profile.sum_10`.
///
/// Both frequencies are taken from this same entry. An old or beacon-only record (145.935 / 435.605) fails the sum
/// and is refused rather than tuned.
pub(crate) fn transponder(s: &Sat, profile: &SatProfile) -> Option<Transponder> {
    (0..s.ntp)
        .filter_map(|i| s.tp(i))
        .find(|t| t.up != 0 && t.down != 0 && t.up.checked_add(t.down) == Some(profile.sum_10))
        .copied()
}

/// What RS-44 is waiting for before it can tune and decode: `0` with both a UTC time and an observer, `1`
/// without the time, `2` without the position. With neither, the time is named (it comes first). Without a UTC
/// clock nothing may be planned or tuned.
pub(crate) fn wait(app: &App) -> u8 {
    if app.utc_ms_now().is_none() {
        1
    } else if app.sat.here.is_none() {
        2
    } else {
        0
    }
}

/// The slot the FT4 receiver's config belongs to: the same slot the DSP's lead names (`utc + RX_LEAD_MS`),
/// so the configured slope changes once, before the boundary, and stays put through the frame.
pub fn rx_slot(app: &App) -> u64 {
    ftx_ft4::slot_phase(app.utc_ms_now().unwrap_or(0) + RX_LEAD_MS).slot
}

/// The profile's usable transponder pair for the App's RS-44 record, after F-06 (direction bands and sum).
fn sat_pair(app: &App, profile: &SatProfile) -> Option<Transponder> {
    let sat = record(app, profile)?;
    sat_pair_of(&sat, profile)
}

fn sat_pair_of(sat: &Sat, profile: &SatProfile) -> Option<Transponder> {
    let tp = transponder(sat, profile)?;
    valid_pair(profile, tp).then_some(tp)
}

/// The satellite's default sub-dial: `default_sub(profile, tp)` with a valid transponder pair, else the
/// standard pair's second 1 kHz step (`2`, 435.612 MHz for RS-44).
pub(crate) fn default_sub_for(app: &App, profile: &SatProfile) -> u8 {
    match sat_pair(app, profile) {
        Some(tp) => crate::ftx_sat::default_sub(profile, tp).unwrap_or(0),
        None => 2,
    }
}

/// The dial a row/exchange is logged at: the actual `dial_down` on a satellite item (the live sub-dial),
/// otherwise the ordinary ground `rx_freq` unchanged.
fn log_freq(app: &App, s: &Ftx) -> Freq10 {
    if let Some(profile) = sat_profile(s) {
        if let Some(tp) = sat_pair(app, profile) {
            if let Some(dial) = dial_down(profile, tp, s.sub) {
                return dial;
            }
        }
    }
    rx_freq(s)
}

/// The FT4 own-signal slope estimator's base block: symbols 34..=37
/// (`SLOPE_ESTIMATE_SYMBOL..=SLOPE_ESTIMATE_AT_SYMBOL`) against the block-1 reference symbol.
fn sat_rate_at_ref(plan: crate::ftx_sat::DopplerPlan, ref_symbol: u8) -> i32 {
    const SYMBOL_MS: i64 = 48;
    let quarter_symbols = i64::from(ref_symbol) * 2 + 1 + 34 + 37;
    let dt_ms = quarter_symbols * SYMBOL_MS / 4;
    let carried = i64::from(plan.accel) * dt_ms;
    let carried = if carried >= 0 { (carried + 500) / 1000 } else { (carried - 500) / 1000 };
    (i64::from(plan.rate) + carried).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// The downlink rate prediction for an own-signal residual on `capture_slot` (the nominal transponder
/// downlink, planned for residual checks).
fn sat_plan(app: &App, s: &Ftx, capture_slot: u32) -> Option<DopplerPlan> {
    let profile = sat_profile(s)?;
    let tp = sat_pair(app, profile)?;
    let dop = sat_doppler(app, profile)?;
    dop.plan(frame_start_ms(u64::from(capture_slot)), tp.down)
}

fn sat_residual_pred(app: &App, s: &Ftx, capture_slot: u32) -> Option<i32> {
    let profile = sat_profile(s)?;
    let tp = sat_pair(app, profile)?;
    let dop = sat_doppler(app, profile)?;
    let plan = dop.plan(frame_start_ms(u64::from(capture_slot)), tp.down)?;
    Some(sat_rate_at_ref(plan, SLOPE_REF_SYMBOL))
}

fn sat_miss_text(why: SatTxMiss) -> &'static str {
    match why {
        SatTxMiss::Late => "late",
        SatTxMiss::Busy => "busy",
        SatTxMiss::None | SatTxMiss::NotSent => "not sent",
        SatTxMiss::Refused(r) => crate::screens::transmit::short(r),
    }
}

/// Why a satellite item cannot tune or claim the decoder, as its status text. The root problem comes first:
/// record, then pair, then time/place (P1-7 / F10 / D53); Low Power Mode refuses first.
fn sat_gate_for(app: &App, profile: &SatProfile) -> Option<&'static str> {
    sat_ready(app, profile).err()
}

/// The profile's record when the item's gates are clear, else the root gate text. Reads `record(app, profile)`
/// once so the gate, pair and Doppler plan share one record (P-1).
fn sat_ready(app: &App, profile: &SatProfile) -> Result<Sat, &'static str> {
    if app.low_power() {
        return Err("Low Power Mode");
    }
    let Some(sat) = record(app, profile) else { return Err("no data") };
    let Some(tp) = transponder(&sat, profile) else { return Err("no usable pair") };
    if !valid_pair(profile, tp) {
        return Err("no usable pair");
    }
    match wait(app) {
        1 => Err("need time"),
        2 => Err("need place"),
        _ => Ok(sat),
    }
}

/// The FTX satellite item's gate text for its status line.
pub(crate) fn sat_gate(app: &App, s: &Ftx) -> Option<&'static str> {
    sat_gate_for(app, sat_profile(s)?)
}

/// The live USB lower-sideband downlink dial for `s`'s satellite item: `dial_down(profile, tp, sub)`. `None`
/// while any gate is active, so no frequency is claimed for a downlink nothing is listening to.
pub fn sat_dial(app: &App, s: &Ftx) -> Option<Freq10> {
    let profile = sat_profile(s)?;
    let sat = sat_ready(app, profile).ok()?;
    let tp = sat_pair_of(&sat, profile)?;
    dial_down(profile, tp, s.sub)
}

fn sat_doppler_from(app: &App, sat: &Sat) -> Option<SatDoppler> {
    let (lat, lon, alt) = app.sat.here?;
    SatDoppler::from_sat(sat, (lat, lon, alt))
}

fn sat_doppler(app: &App, profile: &SatProfile) -> Option<SatDoppler> {
    let sat = record(app, profile)?;
    sat_doppler_from(app, &sat)
}

fn frame_start_ms(slot: u64) -> u64 {
    slot * ftx_ft4::FT4_SLOT_MS + u64::from(ftx_ft4::FT4_NOM_START_MS)
}

fn slope_i16(rate: i32) -> i16 {
    i16::try_from(rate).unwrap_or(if rate < 0 { i16::MIN } else { i16::MAX })
}

/// The FTX satellite item's DSP configuration: STRM or NRRW, band token `0x80 | satellite index` (so it
/// never collides with FT8's 0..18 or FT4's 0..9 and differs per satellite, making the firmware reset the
/// shared receiver when switching between ground and satellite or between satellites), the configured
/// initial slope from `downlink_lo` at the next capture slot (0 if SGP4 cannot plan: the receiver's
/// fixed-frequency path).
fn sat_dsp_cfg(app: &App, s: &Ftx) -> Option<FtxDspCfg> {
    let profile = sat_profile(s)?;
    let band = sat_band_token(sat_index_of(profile.norad).unwrap_or(0));
    let sat = sat_ready(app, profile).ok()?;
    let tp = sat_pair_of(&sat, profile)?;
    let dial = dial_down(profile, tp, s.sub)?;
    let slot = rx_slot(app);
    let slope = sat_doppler_from(app, &sat)
        .and_then(|d| d.downlink_lo(frame_start_ms(slot), dial))
        .map_or(0, |lo| slope_i16(lo.freq_slope_c_hz_s));
    let mode = s.mode;
    let center = if mode == FtxMode::Narrow { center_hz(mode, s.win) } else { FT4_CENTER_HZ };
    Some(FtxDspCfg {
        mode,
        band,
        center_hz: center,
        invert: false,
        seq: s.seq,
        proto: FtxProto::Ft4,
        freq_slope_c_hz_s: slope,
    })
}

/// Whether the FTX satellite item currently wants the shared decoder slot (the same `sat_dsp_cfg` the FTX
/// task's `dsp_cfg` uses: a usable pair, clock and place, not in Low Power Mode). Used by the APRS gate so a
/// satellite FTX screen invalidates APRS availability in the same pass.
pub(crate) fn sat_dsp_wanted(app: &App) -> bool {
    sat_item_view(app).is_some_and(|s| sat_dsp_cfg(app, &s).is_some())
}

/// The ground FTX item that currently claims the shared decoder slot, if any: FTX mode actually running, the FTX
/// screen up or under the screen up, and not transmitting. Shared by [`dsp_cfg`] and [`ftx_dsp_wanted`] so the
/// APRS gate and the task's decoder config cannot drift apart.
fn ground_dsp_item(app: &App) -> Option<Ftx> {
    if sat_item_view(app).is_some() {
        return None;
    }
    // FTX mode runs normally once the radio is in FTX. While a data key-up (APRS sending) holds the mode back
    // (`wanted_mode` is Off), the open ground FTX screen is still the APRS abort target, so the safe exit can
    // switch straight to FTX. Low Power Mode, PIN look and keyed states do not claim the slot this way.
    let held_by_data_key = app.radio.data_keyed
        && app.radio.keyed.is_none()
        && !app.low_power()
        && !app.pin_locked()
        && app.screen_mode() == Some(Mode::Ftx);
    if app.radio.mode != Mode::Ftx && !held_by_data_key {
        return None;
    }
    view(app).filter(|s| !s.tx)
}

/// Whether the FTX item currently wants the shared decoder slot: the same source as [`dsp_cfg`]
/// (`sat_dsp_wanted` for the satellite item, [`ground_dsp_item`] for ground). Used by the APRS gate so an FTX
/// screen that claims no slot (Low Power Mode, or its decoder released while transmitting) does not make APRS
/// conservatively unavailable.
pub(crate) fn ftx_dsp_wanted(app: &App) -> bool {
    if sat_item_view(app).is_some() {
        return sat_dsp_wanted(app);
    }
    ground_dsp_item(app).is_some()
}

/// The FTX screen's satellite item while it is the current screen. Any other screen pushed over it (Satellites,
/// Records, ...) is not the owner.
fn sat_item_view(app: &App) -> Option<Ftx> {
    if let Screen::Ftx(s) = app.screen {
        return is_sat(&s).then_some(s);
    }
    None
}

/// The one owner of the satellite link: the FTX screen's satellite item when it is the current screen.
fn sat_owner_now(app: &App) -> u8 {
    if sat_item_view(app).is_some() {
        SAT_OWNER_NEW
    } else {
        SAT_OWNER_NONE
    }
}

/// Whether the satellite link is open: the FTX satellite item. The one predicate GPS
/// Auto (`gpsdata`), the slot tick and teardown share, so the link never leaves the tuned state stale after the
/// item closes.
pub(crate) fn sat_link_open(app: &App) -> bool {
    sat_owner_now(app) != SAT_OWNER_NONE
}

/// The open satellite link's profile name, for the automatic-transmission pause reason.
pub(crate) fn sat_link_name(app: &App) -> Option<&'static str> {
    sat_item_view(app).and_then(|s| sat_profile(&s)).map(|p| p.name)
}

/// A frame the Radio counted as never sent (lost downlink or a changed miss) beats a same-tick `tx_done`:
/// forget the in-flight snapshot without completing the exchange or writing a log.
fn abandon_never_sent_ftx(live_all: &LiveAll, live: &FtxLive) -> bool {
    if live.lost() {
        live.abandon_in_flight();
        return true;
    }
    if let ModeLive::Sat { miss, .. } = live_all.mode {
        if live.sat_miss_changed(miss) {
            live.abandon_in_flight();
            return true;
        }
    }
    false
}

/// Leave-order processing shared by every teardown path: a lost downlink or Radio miss abandons the frame
/// first; else a `tx_done` that moved this tick completes it through `handle_tx_done` (keeping its
/// `tx_done_primed`/`tx_done_sat` re-prime semantics); then `drain_log`; only last emit the cancel, `cancel_all`
/// and re-prime the feedback counters.
fn sat_leave_finish(app: &mut App, live_all: &LiveAll, data: &dyn Data, l: &FtxLive, s: Ftx) {
    // The leave path has no `sat_link_tick` in front of it, so a lease drop or Sat-left that arrived on this
    // tick has not been seen yet: compute it here once.
    if !l.lost() {
        l.radio_lost(live_all);
    }
    let had_frame = l.0.borrow().in_flight.is_some();
    let stopped = abandon_never_sent_ftx(live_all, l);
    if !stopped {
        let sec = app.utc_ms_now().map_or(0, |ms| (ms / 1000) as u32);
        handle_tx_done(app, live_all, data, s, sec);
    }
    drain_log(app, data, l);
    let cancel = l.0.borrow().in_flight.is_some() || l.has_pending_or_target() || (stopped && had_frame);
    if cancel {
        app.out.push(RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
        restore_xit(app, l.cancel_all());
    }
    l.reset_tx_feedback();
}

/// The minimum satellite FTX view needed by `handle_tx_done` when the screen has already gone (BACK, long
/// Exit, Low Power Mode, a pushed page, or a mode switch): a synthesized SAT-mode screen (`sat`, `ft4`, first
/// satellite), and a satellite frame's log frequency comes from its own snapshot (`InFlight.freq`).
fn sat_leave_view(l: &FtxLive) -> Ftx {
    let mut s = Ftx::new(FtxOp::Sat);
    let sub = l.sat_tuned_sub();
    if sub != SAT_SUB_NONE {
        s.sub = sub;
    }
    s
}

/// Stop the FTX satellite item's link: `SatZif(false)` + `SatRx(0)` (the Radio clears its zero-IF mark and
/// restores the chips' stock IF/AFC) and drop the tuned sub/slot. With the pass page (`Screen::Sat`) in front
/// its own `SatRx` must survive, so only `SatZif(false)` goes out there.
fn sat_stop_link(app: &mut App, l: &FtxLive) {
    l.clear_retune_slot();
    l.set_sat_tuned_sub(SAT_SUB_NONE);
    l.sat_clear_ring();
    app.out.push(RadioCmd::SatZif(false));
    if !matches!(app.screen, Screen::Sat(_)) {
        app.out.push(RadioCmd::SatRx(0));
    }
}

/// Stop the FTX satellite item's downlink and cancel any armed/in-flight satellite frame. The frame feedback
/// is handled in the leave order before the cancel, so a frame that just finished logs even though the user is
/// leaving on this tick.
fn sat_teardown(app: &mut App, live_all: &LiveAll, data: &dyn Data) {
    carrier_cancel(app, data);
    if let Some(l) = data.ftx() {
        let s = sat_leave_view(l);
        sat_leave_finish(app, live_all, data, l, s);
        sat_stop_link(app, l);
    } else {
        app.out.push(RadioCmd::SatZif(false));
        if !matches!(app.screen, Screen::Sat(_)) {
            app.out.push(RadioCmd::SatRx(0));
        }
    }
}

/// Release the FTX satellite item's link at once when the screen leaves it (a band turn, a protocol switch
/// absorbed by a turn, or Exit). The key handlers have no `LiveAll`, so this stops the link and cancels any
/// armed/in-flight frame now. A no-op when this screen does not own the link.
pub(crate) fn sat_release(app: &mut App, data: &dyn Data) {
    carrier_cancel(app, data);
    let Some(l) = data.ftx() else { return };
    if l.sat_owner() != SAT_OWNER_NEW {
        return;
    }
    let in_flight = l.0.borrow().in_flight.is_some();
    let armed = l.has_pending_or_target();
    l.reset_tx_feedback();
    if in_flight || armed {
        app.out.push(RadioCmd::SatFtxTx { elapsed_ms: 0, audio_hz: 0, power: 0 });
        restore_xit(app, l.cancel_all());
    }
    sat_stop_link(app, l);
    l.set_sat_owner(SAT_OWNER_NONE);
}

/// One tune of the FTX satellite downlink: `SatZif(true)` then `SatRx` for `t_ms` and the live `dial`.
fn sat_send_tune(
    app: &mut App,
    l: &FtxLive,
    profile: &SatProfile,
    dial: Freq10,
    sub: u8,
    slot: u32,
    t_ms: u64,
    now_ms: u64,
) -> bool {
    let Some(d) = sat_doppler(app, profile) else { return false };
    let Some(lo) = d.downlink_lo(t_ms, dial) else { return false };
    app.out.push(RadioCmd::SatZif(true));
    app.out.push(RadioCmd::SatRx(lo.sat_rx));
    l.set_rx_carrier_hz(lo.sat_rx.saturating_mul(10));
    l.set_retune_slot(slot);
    l.set_sat_tuned_sub(sub);
    l.sat_attribute_tune(u64::from(slot), sub, now_ms);
    true
}

/// One tick of the FTX satellite item's link: tune the downlink for the next 7.5 s slot at the frame's start
/// Doppler (unified `dial_down` + `downlink_lo`), renew the lease while tuned, and follow a `◀▶` sub-dial
/// change with one feedback retune. A lease drop / Sat-left clears the cached slots so the next tick tunes
/// again; a gate sends nothing.
fn sat_link_tick(app: &mut App, live_all: &LiveAll, data: &dyn Data) {
    let Some(l) = data.ftx() else { return };
    let Some(s) = view(app) else { return };
    let Some(profile) = sat_profile(&s) else { return };
    if l.radio_lost(live_all) {
        l.clear_retune_slot();
        l.set_sat_tuned_sub(SAT_SUB_NONE);
        l.sat_clear_ring();
        if l.abandon_in_flight() {
            app.show_toast(b"FTX", b"Frame not sent: RX off", false);
        }
        l.0.borrow_mut().pending_tx = None;
        return;
    }
    // Miss wins over a same-tick tx_done: a frame the Radio counted as not sent never completed the exchange.
    if let ModeLive::Sat { miss, miss_why, .. } = live_all.mode {
        if l.sat_miss_changed(miss) {
            let had = l.abandon_in_flight();
            if had || l.mode() == QsoMode::Stateless {
                l.0.borrow_mut().pending_tx = None;
            }
            if had {
                let mut body = ferrite_ui::text::Buf::<28>::new();
                let _ = ufmt::uwrite!(body, "Not sent: {}", sat_miss_text(miss_why));
                app.show_toast(b"FTX", body.as_bytes(), false);
            }
            return;
        }
    }
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    let sec = (utc_ms / 1000) as u32;
    handle_tx_done(app, live_all, data, s, sec);
    drain_log(app, data, l);
    let Ok(sat) = sat_ready(app, profile) else {
        // F-09: a frame already on air keeps the lease renewed until it finishes; the gate text (need place)
        // stays the status line's own message, never masked by an armed badge.
        let in_flight = l.0.borrow().in_flight.is_some();
        if in_flight && l.lease_due(app.now()) {
            app.out.push(RadioCmd::Lease);
        }
        return;
    };
    let Some(tp) = sat_pair_of(&sat, profile) else { return };
    let Some(dial) = dial_down(profile, tp, s.sub) else { return };
    if l.retune_slot().is_some() && l.lease_due(app.now()) {
        app.out.push(RadioCmd::Lease);
    }
    let now_ms = utc_ms;
    let current = now_ms / ftx_ft4::FT4_SLOT_MS;
    let tuned = l.sat_tuned_sub();
    let tuned_here = tuned != SAT_SUB_NONE && tuned < profile.sub_count && tuned == s.sub;
    if let Some(slot) = l.retune_slot().filter(|&slot| u64::from(slot) >= current) {
        if !tuned_here {
            // A sub-dial turn since the last tune: one feedback retune (at the frame start if it has not
            // begun, else now), so the new sub-dial is heard at once; the boundary still tunes the next frame.
            let slot = rx_slot(app);
            let t_ms = if now_ms < frame_start_ms(slot) { frame_start_ms(slot) } else { now_ms };
            sat_send_tune(app, l, profile, dial, s.sub, slot as u32, t_ms, now_ms);
            return;
        }
        let target = current + 1;
        let boundary = target * ftx_ft4::FT4_SLOT_MS;
        if now_ms < boundary.saturating_sub(RETUNE_LEAD_MS) || u64::from(slot) == target {
            return;
        }
        sat_send_tune(app, l, profile, dial, s.sub, target as u32, frame_start_ms(target), now_ms);
        return;
    }
    let slot = rx_slot(app);
    sat_send_tune(app, l, profile, dial, s.sub, slot as u32, frame_start_ms(slot), now_ms);
}
/// Reconcile the satellite link owner at the start of a tick: teardown when the item closes, then run the new
/// owner. Keeping the previous owner in `FtxLive` gives one teardown/setup order per tick.
fn sat_owner_sync(app: &mut App, live_all: &LiveAll, data: &dyn Data) -> (u8, bool) {
    let prev = data.ftx().map_or(SAT_OWNER_NONE, |l| l.sat_owner());
    let want = sat_owner_now(app);
    let mut left_ftx = false;
    if prev != want {
        if prev == SAT_OWNER_NEW {
            sat_teardown(app, live_all, data);
            left_ftx = true;
        }
        if let Some(l) = data.ftx() {
            l.set_sat_owner(want);
        }
    }
    (want, left_ftx)
}

/// After the FTX slot processing: if a protocol switch reset the band to ground in this same tick, release
/// the satellite link now rather than a tick later.
fn sat_link_after(app: &mut App, live_all: &LiveAll, data: &dyn Data) {
    let Some(l) = data.ftx() else { return };
    if l.sat_owner() == SAT_OWNER_NEW && !sat_link_open(app) {
        sat_teardown(app, live_all, data);
        l.set_sat_owner(SAT_OWNER_NONE);
    }
}

fn dsp_cfg(app: &App, live: &LiveAll, data: &dyn Data) -> Option<FtxDspCfg> {
    // The FTX satellite item is `Mode::Off` (no FtxRx), so its branch must sit before the mode early return.
    // RS-44 fixes FT4: one receiver, explicit mixer centre, no slope and no tone inversion (standard USB
    // downlink). It claims the shared decoder slot even though it runs no Radio task mode (so no radio command
    // is sent). With no usable transponder pair, or in Low Power Mode (PWR-24.4: the decoders are off), there is
    // nothing to decode and the slot stays free. It keeps claiming the shared FT4 decoder while transmitting, as
    // the full-duplex downlink keeps receiving.
    if let Some(s) = sat_item_view(app) {
        return sat_dsp_cfg(app, &s);
    }
    let _ = (live.mode, data.ftx().map(|l| l.version()));
    let s = ground_dsp_item(app)?;
    let freq = rx_freq(&s);
    let proto = if s.ft4 { FtxProto::Ft4 } else { FtxProto::Ft8 };
    let center = if s.mode == FtxMode::Narrow {
        center_hz(s.mode, s.win)
    } else if s.ft4 {
        FT4_CENTER_HZ
    } else {
        center_hz(s.mode, s.win)
    };
    Some(FtxDspCfg { mode: s.mode, band: s.band, center_hz: center, invert: invert(false, freq), seq: s.seq, proto, freq_slope_c_hz_s: 0 })
}

/// Case-insensitive substring test (`needle` empty never matches).
fn contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

/// Strip a `-N` suffix only when the part after the last hyphen is all digits, returning the base callsign.
fn base_call(call: &[u8]) -> &[u8] {
    if let Some(at) = call.iter().rposition(|&b| b == b'-') {
        let suffix = &call[at + 1..];
        if at > 0 && !suffix.is_empty() && suffix.iter().all(u8::is_ascii_digit) {
            return &call[..at];
        }
    }
    call
}

/// V6: a received line is logged when it mentions my callsign (case-insensitive substring, with the base callsign
/// after `/x` or `-N` too) or starts with `CQ` (case-insensitive).
pub(crate) fn ftx_log_hit(text: &[u8], my_call: &[u8]) -> bool {
    if text.len() >= 2
        && text[0].eq_ignore_ascii_case(&b'C')
        && text[1].eq_ignore_ascii_case(&b'Q')
    {
        return true;
    }
    if my_call.is_empty() {
        return false;
    }
    if contains_ignore_case(text, my_call) {
        return true;
    }
    let canon = ferrite_core::ftx_qso::canonize_call(my_call);
    let base = base_call(canon.as_bytes());
    !base.is_empty() && contains_ignore_case(text, base)
}

/// Settle a ground FTX frame's TX log when `Mode::Ftx` is no longer running. A satellite frame runs under
/// `Mode::Off` (its `InFlight.freq` is the satellite dial, non-zero), so it is never mistaken for a stopped
/// ground frame; the ground frame's `InFlight.freq` is always 0.
pub(crate) fn finish_stopped_tx_log(app: &App, data: &dyn Data) {
    let Some(live) = data.ftx() else { return };
    {
        let s = live.0.borrow();
        if s.tx_log == TX_LOG_NONE || s.in_flight.is_some_and(|f| f.freq != 0) {
            return;
        }
    }
    live.finish_tx_log(app, data);
}

/// Build one TX log record from the launch-time frequency/protocol and the in-flight frame's snapshot. The launch
/// slot is rebuilt from `InFlight.slot` (its low 16 bits) and the current slot, so a retry after a slot boundary
/// still records the slot the frame was launched in.
fn tx_log_entry(app: &App, _data: &dyn Data, flight: &InFlight, freq: Freq10, ft4: bool) -> ferrite_core::ftxlog::FtxLog {
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    let cur = if ft4 {
        ftx_ft4::slot_phase(utc_ms).slot as u32
    } else {
        (utc_ms / 1000) as u32 / 15
    };
    let launch_slot = cur.wrapping_sub(cur.wrapping_sub(u32::from(flight.slot)) & 0xFFFF);
    let utc_slot = if ft4 { launch_slot } else { launch_slot.saturating_mul(2) };
    ferrite_core::ftxlog::FtxLog {
        utc_slot,
        is_rx: false,
        mode: if ft4 { ferrite_core::ftxlog::MODE_FT4 } else { ferrite_core::ftxlog::MODE_FT8 },
        freq: freq.saturating_mul(10),
        dt: 500,
        offset: flight.tx_hz,
        text: flight.resp.tx_msg,
    }
}

/// TX side of the FTX log hook, called every UI loop round (never gated by `slot_tick`). A frame counts as sent
/// only once `live.tx.keyed` is seen while it is in flight; the job is submitted then and retried each round
/// until accepted. If the frame leaves flight after keying without a submitted record, one lost record is
/// counted. A following launch resolves that case the same way before it takes over the state.
#[inline(never)]
pub fn tx_log_tick(app: &App, live: &LiveAll, data: &dyn Data) {
    app.finish_ftx_tx_log(data);
    let Some(ftx) = data.ftx() else { return };
    let (state, flight, freq, ft4) = {
        let s = ftx.0.borrow();
        (s.tx_log, s.in_flight, s.tx_log_freq, s.tx_log_ft4)
    };
    let Some(flight) = flight else {
        if state != TX_LOG_NONE {
            let lost = state == TX_LOG_KEYED;
            ftx.0.borrow_mut().tx_log = TX_LOG_NONE;
            if lost {
                data.ftx_log_lost_inc();
            }
        }
        return;
    };
    if state == TX_LOG_NONE || state == TX_LOG_SUBMITTED {
        return;
    }
    if state == TX_LOG_LAUNCHED {
        if !live.tx.keyed {
            return;
        }
        ftx.0.borrow_mut().tx_log = TX_LOG_KEYED;
    }
    let entry = tx_log_entry(app, data, &flight, freq, ft4);
    if data.ftx_log_submit(ferrite_core::ftxlog::encode_job(&entry)) {
        ftx.0.borrow_mut().tx_log = TX_LOG_SUBMITTED;
    }
}

fn heard(
    app: &mut App,
    data: &dyn Data,
    payload: &[u8; 10],
    freq_hz_tenths: u16,
    snr_db: i8,
    start_hop: i16,
    origin_ms: u16,
    capture_slot: u32,
    slope_q8: i16,
    init_q8: i16,
    dt_override: Option<i32>,
    measured: Option<(f32, u16)>,
) {
    // The decoder keeps running on the boot clock. Nothing is listed until the status bar has a time.
    if app.utc_ms_now().is_none() {
        return;
    }
    // FT4 satellite frames go to the FTX list, never into the FT8 monitor's.
    let Some(s) = view(app) else { return };
    let sat = is_sat(&s);
    if sat && sat_item_view(app).is_none() {
        return;
    }
    // Ground half-duplex receives nothing while its own frame is on air; the satellite item is full duplex
    // and keeps decoding/listing through the whole uplink frame.
    if !sat && s.tx {
        return;
    }
    if sat {
        accept_xit_echo(app, data, payload, freq_hz_tenths, capture_slot);
    }
    let Some(live) = data.ftx() else { return };
    if live.is_empty() {
        retitle(app, data);
    }
    let freq = log_freq(app, &s);
    let attr = if sat {
        let sub = live.sat_sub_for_slot(capture_slot as u16);
        RowAttr { sub, sat: true, feed: sub != SUB_UNKNOWN && sub == s.sub, freq }
    } else {
        RowAttr { sub: 0, sat: false, feed: true, freq }
    };
    let before = live.len();
    let ord = if s.ft4 { capture_slot } else { capture_slot.saturating_mul(2) };
    let outcome = live.push_with_meta(
        payload,
        freq_hz_tenths,
        snr_db,
        start_hop,
        origin_ms,
        capture_slot as u16,
        ord,
        app.set.callsign.as_bytes(),
        effective_grid4(app, data),
        band_id(freq),
        if s.ft4 { FtxProto::Ft4 } else { FtxProto::Ft8 },
        Some(data),
        attr,
        dt_override,
    );
    if outcome.appended {
        follow(app, before, live.len());
    }
    // An own-signal satellite row records its slope residual from the FT4 receiver's provenance: the
    // prediction at the row's reference symbol versus the measured rate (a prediction fallback stays a
    // fallback, never a zero residual). Only an accepted own row (new or stronger duplicate) computes it, so
    // other stations' rows skip SGP4 and a weaker duplicate never overwrites the stored residual (P-2).
    if outcome.own_accepted {
        if let Some((hz_s, ref_ms)) = measured {
            if let Some(dt_ms) = dt_override {
                if let Some(plan) = sat_plan(app, &s, capture_slot) {
                    let t_s = (f64::from(dt_ms) + f64::from(ref_ms)) / 1000.0;
                    let pred = f64::from(plan.rate) + f64::from(plan.accel) * t_s;
                    let measured_c = (f64::from(hz_s) * 100.0) + if hz_s >= 0.0 { 0.5 } else { -0.5 };
                    let predicted_c = pred + if pred >= 0.0 { 0.5 } else { -0.5 };
                    live.0.borrow_mut().residual = Some(SlopeResidual {
                        predicted_c_hz_s: predicted_c as i32,
                        measured_c_hz_s: Some(measured_c as i32),
                    });
                }
            }
        } else if let Some(pred) = sat_residual_pred(app, &s, capture_slot) {
            let prov = SlopeProvenance {
                slope_q8,
                init_q8,
                ref_symbol: SLOPE_REF_SYMBOL,
                own: true,
                slot_id: capture_slot as u16,
                odd: (capture_slot & 1) != 0,
            };
            let measured_c_hz_s = prov.measured_c_hz_s();
            live.0.borrow_mut().residual = Some(SlopeResidual { predicted_c_hz_s: pred, measured_c_hz_s });
        }
    }
    if let Some(rx) = outcome.state_rx {
        state_rx(app, data, s, &rx, capture_slot & 1 != 0, false);
    }
}

/// Patch download progress (0-100%) while the SI4732 SSB patch loads on <24 MHz bands; `None` once loaded.
pub(crate) fn patch_pct(live: &LiveAll) -> Option<u8> {
    match live.mode {
        ModeLive::Ftx { loading, .. } if loading <= 100 => Some(loading),
        _ => None,
    }
}

/// Receiver signal level (dBm) reported by the Radio task in FT8 mode.
pub(crate) fn rssi(live: &LiveAll) -> Option<i16> {
    match live.mode {
        ModeLive::Ftx { rssi, .. } if rssi > -127 => Some(rssi),
        _ => None,
    }
}

/// Whether the Radio task is currently armed or transmitting an FT8 frame.
pub(crate) fn tx_live(live: &LiveAll) -> bool {
    matches!(live.mode, ModeLive::Ftx { tx: true, .. })
}
