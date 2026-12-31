//! # Records
//!
//! What the list screens read besides channels: the event log, APRS (heard, messages, the message being
//! written), GPS (fix, satellites, waypoints), the scan lists (range presets, this scan's
//! skips, zone options) and HF recent. Each comes from the task that owns it (the Storage task for
//! flash records, the APRS and GPS tasks for what lives in their RAM) and is read on demand, one record at a
//! time, newest first where that applies: the App never holds a copy (CHAN-9, APRS-4, INBOX-6). Changes go
//! back to the owner as requests ([`Op`]).
//!
//! The screens reach these through [`crate::chan::ChannelStore::data`]; a store without them returns
//! [`NoData`], and every list shows empty. [`crate::sample::Sample`] fills them for the simulator and tests.

pub use crate::aprs::AprsCfg;
use crate::chan::ZoneId;
use ferrite_core::freq::Freq10;
use ferrite_ui::text::Buf;

/// A position, degrees x 1e7 (CHAN-2, GPS-10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pos {
    pub lat: i32,
    pub lon: i32,
}

impl Pos {
    /// GPS-3.2: on the globe: latitude within ±90°, longitude within ±180° (degrees x 1e7). A position from a damaged
    /// store or over the link can be past either (ferrite#149: the grid square overflowed).
    pub fn on_globe(self) -> Pos {
        Pos { lat: self.lat.clamp(-900_000_000, 900_000_000), lon: self.lon.clamp(-1_800_000_000, 1_800_000_000) }
    }
}

/// Where an event came from (INBOX-9: the log counts and filters by source).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Src {
    Aprs,
    Pocsag,
    Same,
    Dsc,
    Ais,
    Dtmf,
    Selcall,
    /// Arriving at a waypoint (GPS-12): the waypoint's name, and "Arrived, N m" as the text.
    Gps,
    /// FTX decode timing diagnostics.
    Ftx,
}

impl Src {
    /// In the order the log stores them (a record's source byte): new sources go at the end.
    pub const ALL: [Src; 9] = [Src::Aprs, Src::Pocsag, Src::Same, Src::Dsc, Src::Ais, Src::Dtmf, Src::Selcall, Src::Gps, Src::Ftx];

    pub fn name(self) -> &'static str {
        ["APRS", "Pager", "SAME", "DSC", "AIS", "DTMF", "Selcall", "GPS", "FTX"][self as usize]
    }
}

/// One event log record (INBOX-6): time, source, frequency, type and payload, decoded. What the fields hold
/// depends on the source:
///
/// | Source | `id` | `x`, `y` | `name` | `text` |
/// | --- | --- | --- | --- | --- |
/// | APRS | | | from | the message |
/// | Pager | capcode | baud, function | | the message |
/// | SAME | | | | the header (`ZCZC-WXR-SVR-...`) |
/// | DSC | MMSI | category (0 routine, 1 safety, 2 urgency, 3 distress), | | nature or the call |
/// | AIS | MMSI | course (degrees), speed (0.1 kn) | vessel | |
/// | DTMF | | | | the sequence |
/// | Selcall | unit ID | | format | what it sent |
/// | FTX | | | timing kind | decode timing diagnostic |
/// An event's or message's `ago_s` when its time isn't known: stored before this power-on without a UTC clock,
/// or read before the clock is UTC again (INBOX-6.1). Shown as "earlier", never as a guessed date.
pub const AGO_UNKNOWN: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Event {
    pub src: Src,
    pub ago_s: u32,
    pub freq: Freq10,
    pub slot: u8,
    pub unread: bool,
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub pos: Option<Pos>,
    /// DEC-4.5: 0 for a whole event; [`PART_LONG`] on a long page's first record, whose text goes on in later
    /// records; 1 to 3 on those later records (part 1 holds characters 64 to 127, and so on), which no list shows.
    pub part: u8,
    pub name: Buf<20>,
    pub text: Buf<64>,
}

/// [`Event::part`]: a long page's first record, its text continued in later records (DEC-4.5).
pub const PART_LONG: u8 = 0x80;

impl Event {
    /// A long page's later record (DEC-4.5): never a row of its own, never unread.
    pub fn is_part(&self) -> bool {
        self.part & 3 != 0
    }
}

/// APRS symbols the heard list names (APRS-3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sym {
    Car,
    Home,
    Digi,
    Wx,
    Ht,
    IGate,
    Truck,
    Boat,
}

impl Sym {
    /// In discriminant order (`Sym::ALL[s as usize] == s`): the heard rows' byte (APRS-4).
    pub const ALL: [Sym; 8] = [Sym::Car, Sym::Home, Sym::Digi, Sym::Wx, Sym::Ht, Sym::IGate, Sym::Truck, Sym::Boat];

    pub fn name(self) -> &'static str {
        ["Car", "Home", "Digi", "WX", "HT", "iGate", "Truck", "Boat"][self as usize]
    }
}

/// A heard APRS station (APRS-3 to APRS-5).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Station {
    pub call: Buf<10>,
    pub sym: Sym,
    pub pos: Option<Pos>,
    pub ago_s: u32,
    /// Digipeaters it came through, the used one marked with *; empty = direct.
    pub via: Buf<24>,
    /// Course in degrees and speed in km/h, when it reports them.
    pub course: Option<(u16, u16)>,
    pub alt_m: Option<i32>,
    pub times: u16,
    pub comment: Buf<40>,
    /// APRS-28: the newest message it was heard sending, to anyone, still in Traffic (APRS-59), and the clock
    /// minute it came; empty until the station screen fills it ([`crate::screens::aprs::last_message`]).
    pub msg: Buf<32>,
    pub msg_min: Option<u16>,
    /// APRS-28.1 (ferrite#184): who that message was addressed to.
    pub msg_to: Buf<10>,
    /// APRS-44: its last frame came as FX.25, with this many bytes corrected.
    pub fx25: Option<u8>,
    /// APRS-5.2: the radio its Mic-E device codes named, an index into `uaprs::parse::MIC_E_DEVICES`.
    pub device: Option<u8>,
    /// APRS-5.3: its Mic-E status ([`crate::aprs::mic_e_code`]; 0: not a Mic-E report).
    pub mic_e: u8,
}

/// A message's state (APRS-6, APRS-13, APRS-34).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MsgState {
    Unread,
    Read,
    Pending,
    Acked,
    /// Retrying, with the count so far.
    Retrying(u8),
    Failed,
    /// The recipient rejected it (APRS-34): ended at once, like an ack.
    Rejected,
    /// Stopped by its sender before an ack (APRS-13.1): no more tries.
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Message {
    pub inbound: bool,
    /// From (inbound) or to (sent).
    pub peer: Buf<10>,
    pub text: Buf<67>,
    pub ago_s: u32,
    pub state: MsgState,
    /// APRS-6.5: the addressee a message to us was sent to, as heard ("VE7GPL" or "VE7GPL-7"); empty when unknown
    /// (one stored before this was kept) and for ours (`peer` is where it went).
    pub to: Buf<10>,
}

/// APRS-6.4: a message to everyone (CQ, QST, ALL) heard lately: shown above the inbox for a while, RAM only.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Notice {
    pub from: Buf<10>,
    /// The addressee as sent (CQ, QST or ALL).
    pub to: Buf<9>,
    pub text: Buf<67>,
    pub ago_s: u32,
    pub unread: bool,
}

/// The beacon, as the APRS task has it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Beacon {
    /// One is due but needs the band relay in the other state (APRS-20): it waits for the active slot.
    pub waiting: bool,
    /// GPS-33.1: one is due and waits for a fresh fix: the GPS is kept awake for it (`gpsdata::demand`).
    pub fix_wait: bool,
    /// Seconds to the next timed beacon.
    pub next_s: Option<u32>,
    /// APRS-36: the digipeater last heard repeating one of our frames (empty: none since power-on).
    pub digi: Buf<10>,
}

/// APRS-53: one of our beacons on the Sent page: how long ago it went out, and the digipeaters heard repeating
/// it, first heard first (both empty: not heard back).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SentBeacon {
    pub ago_s: u32,
    pub by: [Buf<10>; 2],
}

/// The message being written: it lives with the APRS task's outgoing message (which holds it for retries),
/// so the App keeps no text buffer of its own.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Draft {
    pub to: Buf<9>,
    pub text: Buf<67>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WpSrc {
    Marked,
    Aprs,
    Link,
    /// Typed as a grid square (GPS-21).
    Grid,
}

/// A saved station (APRS-37): its callsign and SSID as compose takes them, and a name.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Contact {
    pub call: Buf<10>,
    pub name: Buf<12>,
}

/// A waypoint (GPS-10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Waypoint {
    pub name: Buf<16>,
    pub pos: Pos,
    pub src: WpSrc,
}

/// GPS-3.1 (LINK-72): a position from the phone: where, its altitude (None unknown) and accuracy in metres, and
/// how old it was when sent (s).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhonePos {
    pub pos: Pos,
    pub alt_m: Option<i16>,
    pub acc_m: u16,
    pub age_s: u16,
}

/// The latest fix (GPS-2): consumers see its age.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fix {
    pub pos: Pos,
    pub three_d: bool,
    pub alt_m: i32,
    pub speed_kmh: u16,
    pub heading: u16,
    pub hdop_x10: u16,
    pub used: u8,
    pub age_s: u16,
    /// UTC seconds of the day.
    pub utc_s: u32,
    /// GPS-3.1 (decision 388): the phone's position (LINK-72), not the radio's own: used here, never beaconed.
    pub phone: bool,
}

/// A satellite in view.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sat {
    pub prn: u8,
    /// Signal, dB-Hz.
    pub snr: u8,
    pub used: bool,
    /// GPS or BeiDou (the ATGM336H tracks both).
    pub beidou: bool,
    /// Elevation in degrees (0 horizon, 90 overhead) and azimuth in degrees from north, from GSV; for the sky
    /// plot (GPS-18).
    pub elev: u8,
    pub azim: u16,
}

/// A scan range preset (MENU 0 1 4; SCAN-4, SCAN-10).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct RangePreset {
    pub name: Buf<12>,
    pub start: Freq10,
    pub end: Freq10,
    /// Index into [`crate::slot::STEPS`].
    pub step: u8,
    /// Index into [`crate::slot::MODES`].
    pub mode: u8,
    pub narrow: bool,
    /// Frequencies never stopped on (up to 48).
    pub skips: u8,
    /// 0 Global (0 1 2's rule), 1-10 s, 11 carrier drop, 12 stop on hit (SCAN-5, SCAN-24).
    pub resume: u8,
}

impl RangePreset {
    /// VFO-20: the mode carries the bandwidth; FM with narrow from before reads as NFM.
    pub fn fold_bw(&mut self) {
        if self.mode == 0 && self.narrow {
            self.mode = 1;
        }
        self.narrow = crate::slot::mode_narrow(self.mode);
    }
}

/// A zone's own settings (CHAN-6).
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ZoneCfg {
    /// In the "scan all" set.
    pub scan_all: bool,
    /// Shown in ◀▶ on home (CHAN-11).
    pub shown: bool,
    pub by_distance: bool,
    /// 0 the radio's rule, 1-10 s, 11 carrier drop, 12 stop on hit (SCAN-5).
    pub resume: u8,
    /// Dwell before resuming, s; 255 the radio's.
    pub dwell: u8,
    /// Priority channels by number.
    pub pri: [Option<u16>; 2],
}


/// A DTMF memory (0 8 5 2, chapter 17): up to 16 symbols as nibbles, 0-9, A-D (10-13), * (14), # (15).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Dtmf {
    pub len: u8,
    pub d: [u8; 8],
}

/// The skipped frequencies one [`Op::PresetSkips`] carries (LINK-58): four make a whole list of 48.
pub const SKIP_CHUNK: usize = 12;

/// DTMF memories: 16 of up to 16 symbols (0 8 5 2).
pub const DTMF_MEMS: u8 = 16;
/// The DTMF symbols by nibble.
pub const DTMF_CHARS: &[u8; 16] = b"0123456789ABCD*#";

impl Dtmf {
    pub const MAX: u8 = 16;

    pub fn get(&self, i: u8) -> u8 {
        self.d[i as usize / 2] >> (4 * (i % 2)) & 15
    }

    /// Appends a symbol (a nibble); false when full.
    pub fn push(&mut self, n: u8) -> bool {
        if self.len >= Self::MAX {
            return false;
        }
        let i = self.len as usize;
        self.d[i / 2] = self.d[i / 2] & !(15 << (4 * (i % 2))) | (n & 15) << (4 * (i % 2));
        self.len += 1;
        true
    }

    pub fn pop(&mut self) {
        self.len = self.len.saturating_sub(1);
    }

    /// As text ("*79#").
    pub fn text(&self, b: &mut Buf<16>) {
        b.clear();
        for i in 0..self.len {
            b.push(&[DTMF_CHARS[self.get(i) as usize]]);
        }
    }

    /// From text: 0-9, A-D (either case), * and #; anything else refuses it.
    pub fn parse(s: &[u8]) -> Option<Dtmf> {
        let mut d = Dtmf::default();
        for c in s {
            let n = DTMF_CHARS.iter().position(|x| *x == c.to_ascii_uppercase())?;
            if !d.push(n as u8) {
                return None;
            }
        }
        Some(d)
    }
}

/// Requests to the record's owner. `request` answers false when refused (no such record, queue full).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// CAL-20: use the calibration sector as it is now (CAL-7 locked transmit for a changed one): accepted only when
    /// it passes every CAL-6 check.
    AcceptCal,
    /// The event log: one event read, all read, everything gone.
    Read(u16),
    ReadAll,
    ClearLog,
    /// APRS-46: every message to us read (and its log entry, INBOX-7.1); every message gone, both ways.
    MessagesReadAll,
    /// LINK-52.1: every unread message to us from this station (any case) read, and its log entry (INBOX-7.1).
    MessagesReadFrom(Buf<10>),
    ClearMessages,
    /// Channels by number (CHAN-13: deleting happens only in the browser).
    DeleteChannel(u16),
    Skip(u16, bool),
    /// Hidden from the channel lists, or shown again (decision 63).
    Hide(u16, bool),
    Move(u16, crate::chan::ZoneId),
    Renumber(u16, u16),
    NewZone,
    /// CHAN-12: its channels go to no zone.
    DeleteZone(ZoneId),
    Zone(ZoneId, ZoneCfg),
    /// A zone's new name (from text entry).
    RenameZone(ZoneId, crate::chan::Name),
    Preset(u8, RangePreset),
    NewPreset,
    /// A zone written whole, created when it is the next one (the terminal's `zone` command and `load`, TERM-13).
    PutZone(ZoneId, crate::chan::Name, ZoneCfg),
    /// A range preset written whole, created when it is the next one (TERM-13); its skips are kept.
    PutPreset(u8, RangePreset),
    DeletePreset(u8),
    ClearSkips,
    Unskip(u16),
    /// A waypoint at the current fix (GPS-10, source "marked"), or from a heard station (source "APRS").
    MarkHere,
    SaveStation(u16),
    DeleteWaypoint(u16),
    Draft(Draft),
    /// Quick message i as the owner wrote it (TEXT-7); None puts the factory text back.
    Quick(u8, Option<Buf<67>>),
    /// Send the draft (APRS-7, APRS-8).
    Send,
    /// APRS-13.1: our message i (as `MessageRead` counts) stops being tried and is kept as cancelled.
    StopMessage(u16),
    /// APRS-46.1: message i (as `MessageRead` counts) deleted, either way; ours still being tried stops first.
    DeleteMessage(u16),
    /// APRS-13.2: our failed or cancelled message i is queued again, as a new message with five new tries.
    ResendMessage(u16),
    /// To the APRS task (the store's, after saving): our message to `to` with this text is tried (APRS-13), or
    /// tried no more (APRS-13.1).
    Queue(Buf<10>, Buf<67>),
    Unqueue(Buf<10>, Buf<67>),
    MessageRead(u16),
    BeaconNow,
    /// A voice transmission ended with beacon after voice on (APRS-27): a beacon when APRS-9's spacing allows.
    AfterVoice,
    ClearHeard,
    /// The reset (BOOT-14): everything the owner keeps goes (channels, zones, presets, DTMF memories, messages,
    /// the event log, waypoints, trims); never calibration or the SSB patch. A store with records starts over as
    /// on a first boot, so setup seeds it again.
    Wipe,
    /// The APRS settings changed (written back by the App: [`crate::App::aprs_cfg`]).
    AprsCfg(AprsCfg),
    /// DTMF memory i (0-15): set, or cleared with None (its name goes with it).
    Dtmf(u8, Option<Dtmf>),
    /// DTMF memory i's name, up to 10 characters (DTMF-12); empty clears it.
    DtmfName(u8, Buf<10>),
    /// ACARS-3.2: your own ACARS frequencies, the whole list (0 for none; each in [`crate::acars::OWN_RANGE`]).
    AcarsOwn([Freq10; crate::acars::OWN]),
    /// A waypoint typed as a grid square, at its centre, named with it (GPS-21).
    AddWaypoint(Pos, Buf<16>),
    /// From the link (LINK-58): range preset i's skipped frequencies `at`.. (up to [`SKIP_CHUNK`] of `f`, those
    /// below `count`), and the list's length set to `count` (0 clears it). A whole list goes as up to four of these.
    PresetSkips { preset: u8, at: u8, count: u8, f: [Freq10; SKIP_CHUNK] },
    /// From the link (LINK-55): waypoint i (newest first) replaced, or with i [`ferrite_core::link::ADD`] (any i
    /// past the last) added as the newest; refused when the store is full.
    PutWaypoint(u16, Waypoint),
    /// A contact added, or renamed by its callsign (APRS-37); refused when the book is full.
    SaveContact(Contact),
    DeleteContact(Buf<10>),
    /// Satellite mode (SAT-2, LINK-63): the record staged by [`Data::sat_stage`] into place i (0-31).
    PutSat(u8),
    /// Place i's satellite deleted.
    DeleteSat(u8),
    /// Every satellite deleted (their choices kept by catalogue number): one rewrite, so a whole list written
    /// after it only programs erased bytes.
    ClearSats,
    /// The satellites' info (SAT-18, SAT-21, LINK-64): the declination and where the list came from; None clears it.
    SatInfo(Option<ferrite_core::sat::wire::Info>),
    /// A satellite's choices kept by its catalogue number (the store's own, written 2 s after the last change).
    SatPrefs(u32, ferrite_core::sat::data::Prefs),
    /// FT8 QSO record upserted in persistent SPI flash (`FTX_QSO`).
    PutFtxQso(ferrite_core::ftx_qso::FtxQso),
    /// The FT8 QSO log erased. The records written after it, in order, are the log.
    ClearFtxQsos,
    /// One FT8 QSO appended, as given, without merging an older record.
    AppendFtxQso(ferrite_core::ftx_qso::FtxQso),
    /// The beacon history (`BEACON_LOG`) erased.
    ClearBeaconLog,
}

impl Op {
    /// LINK-71: the lists this request may change ([`crate::chan::LISTS_CHANNELS`] and the others); 0 for the logs,
    /// messages and other records.
    pub fn lists(&self) -> u8 {
        use crate::chan::{LISTS_CHANNELS as C, LISTS_PRESETS as P, LISTS_ZONES as Z};
        match self {
            Op::DeleteChannel(_) | Op::Skip(..) | Op::Hide(..) | Op::Move(..) | Op::Renumber(..) => C,
            Op::DeleteZone(_) => C | Z, // its channels go to no zone
            Op::NewZone | Op::Zone(..) | Op::RenameZone(..) | Op::PutZone(..) => Z,
            Op::Preset(..) | Op::NewPreset | Op::PutPreset(..) | Op::DeletePreset(_) | Op::PresetSkips { .. } => P,
            Op::Wipe => C | Z | P,
            _ => 0,
        }
    }
}

/// The records, read one at a time. Every method has a default (nothing there), so an owner that doesn't
/// exist yet costs nothing.
/// SETUP-13: the callsign APRS sends as fits an AX.25 address: 1-6 characters before the SSID (a longer one, kept
/// for CW ID, sends nothing, so beacons and messages are refused up front rather than queued and dropped).
pub fn ax25_call_ok(call: &[u8]) -> bool {
    (1..=crate::screens::transmit::AX25_CALL).contains(&call.split(|&c| c == b'-').next().map_or(0, <[u8]>::len))
}

/// LINK-60 (decision 333): a raw write of the SPI flash's data range, as `DATA_WRITE` asks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataWrite {
    /// The 4 KB sector at this address erased.
    Erase(u32),
    /// `len` bytes of `bytes` programmed at `addr` (one page, erased bytes).
    Program { addr: u32, len: u8, bytes: [u8; ferrite_core::link::data::PROGRAM_MAX] },
    /// The move finished (LINK-62, decision 339): this layout's header checked and the migration mark cleared; the
    /// radio restarts after.
    Stamp,
}

/// LINK-73 (`SSB_WRITE`, HF-18): one step of the SSB patch's write over the link, for the store's owner. The link
/// has checked the shape, the length and the hash; the store writes only its SSB region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SsbWrite {
    /// The region erased; the patch stored until now is gone (HF mode hides USB, LSB and CW meanwhile).
    Begin,
    /// `len` bytes of `bytes` at `off` in the patch.
    Program { off: u16, len: u8, bytes: [u8; ferrite_core::link::ssb::PROGRAM_MAX] },
    /// The header written, only if what the region holds is this patch (length, records, SHA-256).
    Finish(ferrite_core::ssb::Patch),
}

pub trait Data {
    /// Changes whenever anything here changes: lists redraw only when it or their own position moved.
    fn version(&self) -> u32 {
        0
    }

    /// ACARS (chapter 27b): the messages heard, in RAM (None: not kept here).
    fn acars(&self) -> Option<&crate::acars::AcarsLive> {
        None
    }

    /// FT8 pure receive: decoded lines since power-on, in RAM (None: not kept here).
    fn ftx(&self) -> Option<&crate::ftx::FtxLive> {
        None
    }
    /// FT8MAP-2: the map's recent fields (None: not kept here).
    fn ftx_recent(&self) -> Option<&crate::ftx_recent::RecentFields> {
        None
    }
    /// FT8MAP-13: what the FT8 map last drew (None: not kept here).
    fn map_marks(&self) -> Option<&crate::screens::ftx_map::MapMarks> {
        None
    }
    /// The APRS map's one visit's state: snapshot, viewport and paged job (None: not kept here).
    fn aprs_map(&self) -> Option<&crate::screens::aprs_map::MapSession> {
        None
    }
    /// Persistent FT8 QSO records, newest first.
    fn ftx_qsos(&self) -> u16 {
        0
    }
    fn ftx_qso(&self, _i: u16) -> Option<ferrite_core::ftx_qso::FtxQso> {
        None
    }
    /// FT8MAP-17: a counter that moves only when the QSO log is cleared/reset, so the map can redraw a log
    /// cleared and refilled between two frames (the count alone cannot tell).
    fn ftx_qso_clear_gen(&self) -> u32 {
        0
    }
    /// FTX log records held in flash (`FTX_LOG`), newest first.
    fn ftx_logs(&self) -> u16 {
        0
    }
    /// FTX log record `i` (newest first), read from flash on demand.
    fn ftx_log(&self, _i: u16) -> Option<ferrite_core::ftxlog::FtxLog> {
        None
    }
    /// How many FTX log records the ring holds.
    fn ftx_log_capacity(&self) -> u16 {
        0
    }
    /// Submits one 43-byte FTX log job payload (`ferrite_core::ftxlog::JOB`): true when accepted for writing
    /// (queued, or written at once); false when the queue is full. Never counts a lost record itself.
    fn ftx_log_submit(&self, _job: [u8; ferrite_core::ftxlog::JOB]) -> bool {
        false
    }
    /// Counts one FTX log record as lost (the queue refused it, or the record never reached the store).
    fn ftx_log_lost_inc(&self) {}
    /// FTX log records lost since power-on.
    fn ftx_log_lost(&self) -> u32 {
        0
    }
    /// Beacon history records held in flash (`BEACON_LOG`), newest first.
    fn beacon_logs(&self) -> u16 {
        0
    }
    /// Beacon history record `i` (newest first), 64 bits as `ferrite_core::beaconlog` packs it.
    fn beacon_log(&self, _i: u16) -> Option<u64> {
        None
    }
    /// How many beacon history records the ring holds.
    fn beacon_log_capacity(&self) -> u16 {
        0
    }
    /// Python-style slice over the beacon history (oldest to newest), each 64-bit record to `each`; how many.
    fn beacon_log_slice(&self, _start: Option<i32>, _stop: Option<i32>, _step: i32, _each: &mut dyn FnMut(u64)) -> u32 {
        0
    }
    /// Six-tuple `(call_worked, grid_worked)` across completed (`complete`) FTX QSO records.
    fn ftx_worked(
        &self,
        my_call: &[u8],
        my_grid4: Option<[u8; 4]>,
        band: u8,
        peer_call: &[u8],
        peer_grid4: Option<[u8; 4]>,
    ) -> (bool, bool) {
        let (mut cw, mut gw) = (false, false);
        for i in 0..self.ftx_qsos() {
            if let Some(rec) = self.ftx_qso(i) {
                let (c, g) = ferrite_core::ftx_qso::record_worked_flags(&rec, my_call, my_grid4, band, peer_call, peer_grid4);
                cw |= c;
                gw |= g;
                if cw && (gw || peer_grid4.is_none()) {
                    break;
                }
            }
        }
        (cw, gw)
    }

    /// The GPS position data the screens read (None: this store has no GPS task). UTC time itself is the
    /// App's one `UtcClock` (`App::utc_at`); GpsData serves fix age/position/sky only.
    fn gps(&self) -> Option<&crate::gpsdata::GpsData> {
        None
    }

    /// The event log, newest first.
    fn events(&self) -> u16 {
        0
    }
    fn event(&self, _i: u16) -> Option<Event> {
        None
    }
    /// Event `i`'s sequence number (newest first, as [`Data::event`]): one more for each event ever logged, so the
    /// link's `LOG_READ` (LINK-42) can go on from where it was while new ones arrive. By default the count.
    fn event_seq(&self, i: u16) -> Option<u32> {
        (i < self.events()).then(|| (self.events() - 1 - i) as u32)
    }

    /// APRS heard, newest first; the station callsign and SSID this radio sends as (APRS-8: None = none set).
    fn stations(&self) -> u16 {
        0
    }
    fn station(&self, _i: u16) -> Option<Station> {
        None
    }
    /// Station `i` as RAM holds it, never read from the store (PWR-26.13): the heard list's own fields (call,
    /// symbol, position, age, count) whole, the details (path, course, comment) only where RAM keeps them. For what
    /// is drawn every frame: counts and ages.
    fn station_ram(&self, i: u16) -> Option<Station> {
        self.station(i)
    }
    /// APRS-4.5: station `i`'s stored row to fill what RAM doesn't hold: its seq and the fields to take
    /// ([`crate::aprs_live::DET_VIA`] and the others). None: RAM has it all.
    fn row_of(&self, _i: u16) -> Option<(u32, u8)> {
        None
    }
    /// APRS-4.5: the store wrote `call`'s heard row as `seq`.
    fn row_stored(&self, _call: &Buf<10>, _seq: u32) {}
    fn callsign(&self) -> Option<Buf<10>> {
        None
    }
    /// The APRS settings kept with the APRS store (0 5 6 1, 0 5 6 3, 0 5 4).
    fn aprs_cfg(&self) -> AprsCfg {
        AprsCfg::DEFAULT
    }
    /// The beacon's state, for the APRS card (APRS-17, APRS-20).
    fn beacon(&self) -> Beacon {
        Beacon::default()
    }
    /// APRS-59: the packets heard lately, every kind, in RAM (None: not kept here).
    fn traffic(&self) -> Option<&crate::aprs_traffic::Traffic> {
        None
    }
    /// APRS-53: our beacons since power-on (the last [`crate::aprs_live::SENT_MAX`], RAM only), newest first.
    fn beacons_sent(&self) -> u16 {
        0
    }
    fn beacon_sent(&self, _i: u16) -> Option<SentBeacon> {
        None
    }
    /// KISS frames since power-on (APRS-17's KISS card: "Sent 3 · Heard 14"): sent from the client, and heard
    /// (decoded and passed to it). RAM only.
    fn kiss_counts(&self) -> (u16, u16) {
        (0, 0)
    }
    /// APRS-59.10: APRS packets dropped as malformed since power-on, and the last one's reason. RAM only.
    fn aprs_malformed(&self) -> (u16, &'static str) {
        (0, "")
    }

    /// APRS messages, newest first, inbox and sent together.
    fn messages(&self) -> u16 {
        0
    }
    fn message(&self, _i: u16) -> Option<Message> {
        None
    }
    /// APRS-6.4: the messages to everyone shown above the inbox, newest first (RAM).
    fn notices(&self) -> u16 {
        0
    }
    fn notice(&self, _i: u16) -> Option<Notice> {
        None
    }
    /// The `i`th notice read; whether it was unread.
    fn notice_read(&self, _i: u16) -> bool {
        false
    }
    fn draft(&self) -> Draft {
        Draft::default()
    }
    /// APRS-13.3: the APRS task has room for one more of our messages (it tries four at once).
    fn send_room(&self) -> bool {
        true
    }
    /// APRS-13.8: the number the APRS task gives our next message, kept with it in the store; None: no APRS task.
    fn next_msg_id(&self) -> Option<u8> {
        None
    }
    /// Quick message i as the owner wrote it (TEXT-7), kept with the APRS store; None: the factory text.
    fn quick(&self, _i: usize) -> Option<Buf<67>> {
        None
    }

    /// The contacts in callsign order (APRS-37), and the one with a callsign.
    fn contacts(&self) -> u16 {
        0
    }
    fn contact(&self, _i: u16) -> Option<Contact> {
        None
    }
    fn contact_of(&self, call: &[u8]) -> Option<Contact> {
        (0..self.contacts()).filter_map(|i| self.contact(i)).find(|c| c.call.as_bytes() == call)
    }

    fn waypoints(&self) -> u16 {
        0
    }
    fn waypoint(&self, _i: u16) -> Option<Waypoint> {
        None
    }

    /// The latest fix (None with GPS off or no fix yet) and the satellites in view.
    fn fix(&self) -> Option<Fix> {
        None
    }
    /// GPS-3.1 (LINK-72): the phone's position, as the link's `POSITION` gives it: used while fresh when the radio
    /// has no fix of its own (never beaconed). A store without GPS data ignores it.
    fn phone_position(&self, _p: PhonePos) {}
    fn sats(&self) -> u8 {
        0
    }
    fn sat(&self, _i: u8) -> Option<Sat> {
        None
    }

    fn presets(&self) -> u8 {
        0
    }
    fn preset(&self, _i: u8) -> Option<RangePreset> {
        None
    }
    /// This scan's nuisance skips (SCAN-11), in the Radio task's RAM.
    fn skips(&self) -> u16 {
        0
    }
    fn skip(&self, _i: u16) -> Option<Freq10> {
        None
    }
    fn zone_cfg(&self, _zone: ZoneId) -> ZoneCfg {
        ZoneCfg { shown: true, ..ZoneCfg::default() }
    }

    /// Range preset `i`'s skipped frequency `j` (SCAN-10), below its `skips`.
    fn preset_skip(&self, _i: u8, _j: u8) -> Option<Freq10> {
        None
    }

    /// DTMF memory i (0-15), None when empty.
    fn dtmf(&self, _i: u8) -> Option<Dtmf> {
        None
    }
    /// DTMF memory i's name (DTMF-12), empty when it has none.
    fn dtmf_name(&self, _i: u8) -> Buf<10> {
        Buf::new()
    }
    /// ACARS-3.2: your own ACARS frequencies (0 for none), read from flash when asked: no RAM while unused.
    fn acars_own(&self) -> [Freq10; crate::acars::OWN] {
        [0; crate::acars::OWN]
    }

    /// Satellite mode's records (SAT-2): which of the 32 places hold a satellite, a bit each.
    fn sat_places(&self) -> u32 {
        0
    }
    /// The satellite in place `i` (0-31).
    fn sat_rec(&self, _i: u8) -> Option<ferrite_core::sat::Sat> {
        None
    }
    /// The satellites' info (SAT-18, SAT-21), None when none is kept.
    fn sat_info(&self) -> Option<ferrite_core::sat::wire::Info> {
        None
    }
    /// Moves on whenever a satellite record or the info changes (prediction starts again, SAT-6).
    fn sat_version(&self) -> u32 {
        0
    }
    /// The choices kept for the satellite with this catalogue number (SAT-8, SAT-11, SAT-22).
    fn sat_prefs(&self, _id: u32) -> Option<ferrite_core::sat::data::Prefs> {
        None
    }
    /// Satellite choices changed (the pass page's keys, the options page): kept now, written a little later.
    fn sat_prefs_set(&self, _id: u32, _p: ferrite_core::sat::data::Prefs) {}
    /// Stages a satellite record for [`Op::PutSat`] (one at a time: false while one waits to be written).
    fn sat_stage(&self, _s: &ferrite_core::sat::Sat) -> bool {
        false
    }

    /// A change, to the record's owner.
    fn request(&self, _op: Op) -> bool {
        false
    }

    /// Writes are still queued or running (the Storage task): what the store answers may not include them yet.
    /// The terminal's `load` waits for this before each line (TERM-13).
    fn busy(&self) -> bool {
        false
    }

    /// LINK-59 (decision 333): `buf.len()` bytes of the SPI flash at `addr`, raw (false: no flash here, the RAM
    /// stores, or it failed). The link has checked the range.
    fn data_read(&self, _addr: u32, _buf: &mut [u8]) -> bool {
        false
    }

    /// LINK-59: the CRC-32 of `len` bytes at `addr`.
    fn data_crc(&self, _addr: u32, _len: u32) -> Option<u32> {
        None
    }

    /// LINK-60: a raw write queued for the store's owner (false: no room, or no flash here). The link has checked
    /// the range and the shape.
    fn data_write(&self, _w: DataWrite) -> bool {
        false
    }

    /// LINK-60: the flash failed a write the link asked for: the chip failed, or a raw or picture write didn't take
    /// since this was last asked (it is told once, then cleared, so a write sent again can go).
    fn write_failed(&self) -> bool {
        false
    }

    /// HF-20: the SSB patch the store holds, verified (at boot, or by the write that stored it); None while a link
    /// write is under way, or with no flash here.
    fn ssb(&self) -> Option<ferrite_core::ssb::Patch> {
        None
    }

    /// LINK-73: an `SSB_WRITE` step queued for the store's owner (false: no room, no flash here, or the chip's data
    /// waits for an update, UPD-16).
    fn ssb_write(&self, _w: SsbWrite) -> bool {
        false
    }

    /// APRS map v2 §10: one `MAP_WRITE` step queued for the store's owner (false: no room, no flash here, the chip's
    /// data waits for an update, or a raw write runs). Only the store writes the `MAP` region, never as an update.
    fn map_write(&self, _w: ferrite_core::link::map::MapWrite) -> bool {
        false
    }

    /// APRS map v2 §10: the store is writing the map image now.
    fn map_writing(&self) -> bool {
        false
    }

    /// APRS map v2 §10: the last map write's error ([`ferrite_core::link::map::ERR_NONE`] when none).
    fn map_error(&self) -> u8 {
        0
    }

    /// SSTV-4: an erase or program inside the picture slots, queued as the store's own write (no update, unlike
    /// [`Data::data_write`]; false: no room, or no flash here).
    fn picture_write(&self, _w: DataWrite) -> bool {
        false
    }

    /// SSTV-4: a received row (`ferrite_core::sstv::ROW_LEN` bytes) to be written at `addr` (false: the rows
    /// waiting are full, or no flash here).
    fn picture_row(&self, _addr: u32, _row: &[u8]) -> bool {
        false
    }

    /// SSTV-4: a picture slot erased for the next picture (41 sectors, about 2 s).
    fn picture_erase(&self, _slot: u8) -> bool {
        false
    }

    /// UPD-16 (decision 333): the layout the chip's data is in when it isn't this firmware's, or the radio is
    /// being written raw (LINK-61): then nothing is read or written by the store until a restart; 0 otherwise.
    fn layout_found(&self) -> u16 {
        0
    }

    /// How many more writes the store's queue takes now (LINK-41.1: a `WRITE_MANY` frame goes to it whole).
    fn write_room(&self) -> usize {
        if self.busy() { 0 } else { 8 }
    }
}

/// Nothing stored.
pub struct NoData;

impl Data for NoData {}
