//! [`FlashStore`]: the channels, zones and range presets the UI reads ([`ChannelStore`], [`Data`]), kept at
//! fixed places in SPI flash; the settings and slots saved 2 s after the last change ([`FlashStore::autosave`])
//! and at power off ([`FlashStore::flush`]).
//!
//! Mount ([`FlashStore::mount_async`]): check the layout header (another layout's, or a move's migration mark:
//! left alone for Console, UPD-16; none, and none of Ferrite's records: formatted, a first boot, INST-6); finish a
//! rewrite a power cut stopped; count the zones, the channels, and each zone's
//! channels against the count its record holds ([`crate::members`]: no zone per channel is kept in RAM, decision
//! 333). No settings stored: a first boot (setup, BOOT-12), and the first save after setup seeds the region's
//! range presets.
//!
//! Writes: in the simulator and the tests they happen at once. On the radio ([`FlashStore::set_deferred`]) the
//! UI only queues them ([`Job`]) and the Storage task carries them out ([`FlashStore::next_job`],
//! [`FlashStore::run`]); erases wait on a timer there, so the UI never waits for the flash. A queued change
//! shows in the lists once it is written (well under a second); the slots hold their own copy meanwhile.
//!
//! The event log, the APRS messages, the APRS settings and quick messages, and the waypoints are kept here
//! too ([`crate::logs`]); the message being written stays in RAM. What other tasks keep in their RAM (APRS
//! heard, the beacon's state, the GPS fix and satellites, this scan's skips) come from
//! `extra`: nothing on the radio for now, the sample data in the simulator.

use crate::io::Flash;
use crate::logs::{self, Contacts, Ring, Waypoints};
use crate::rawring::RawRing;
use crate::members::{zkey, At, Members, ALL, DIRTY_WORDS, FREE, ZCACHE};
use crate::records::*;
use crate::settings::{self, FlashSource, MAX_PAYLOAD};
use crate::{block, scratch, Crc32, Nor, NorError, Result, SECTOR};
use ferrite_app::aprs::AprsCfg;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU8, Ordering::{Acquire, Release}};
#[cfg(not(feature = "std"))]
use core::sync::atomic::AtomicBool;
use ferrite_app::chan::{ChanWrite, Channel, ChannelStore, Name, ZoneId, MAX_CHANNELS, NO_ZONE};
use ferrite_app::data::*;
use ferrite_app::persist::{Persist, Sink, Source};
use ferrite_app::settings::Settings;
use ferrite_app::App;
use ferrite_core::freq::{mhz, Freq10};
use ferrite_core::ftxlog;
use ferrite_core::layout::{APRS, BEACON_LOG, CHANNELS, CONTACTS, EVENT_LOG, FONTS, FTX_LOG, FTX_QSO, HEARD, LAYOUT_HEADER, LAYOUT_MOVING, MAP, MESSAGES, MIGRATE_MARK, NAME_MARK, NAME_POOL, PAGER_NAMES, PRESETS, SATELLITES, SETTINGS, TRIMS, V2_HEADER, WAYPOINTS, ZONES};
use ferrite_core::link::map::{self, MapWrite};
use ferrite_core::txplan::Region;
use ferrite_ui::text::Buf;

/// The pager names' sector once the pager was removed: its first 16 bytes, written after the sector has been
/// erased. The four leading bytes are no capcode a name record could hold (21 bits at most), so names left from
/// before can never look like the mark.
const PURGED: [u8; 16] = *b"\xF0\xF1\xF2\xF3PAGERGONE\0\0\0";

/// The layout header (UPD-16): magic, layout version, 10 bytes the installer may fill (0xFF until then), CRC-32 of
/// the 16 bytes before. Bytes 6-9 hold the calibration sector's CRC-32 (CAL-7), programmed into the erased bytes on
/// the first boot that records it; the header's own CRC takes them as 0xFF, so recording it later keeps the
/// header valid (and headers written before it still are). Layout 2 kept the same header at [`V2_HEADER`].
pub const HEADER_MAGIC: u32 = 0x5452_5246; // "FRRT"
/// Where in the layout header the calibration's CRC is (CAL-7).
const CAL_CRC_AT: usize = 6;
/// CAL-20: the CRCs the owner accepted since, appended from here in the header's sector (erased after the header):
/// the last one written counts. Appended, never erased, so a power cut can't lose the header (a word cut short reads
/// as another CRC: transmit stays locked until accepted again). A format clears them with the header.
const CAL_ACCEPT_AT: u32 = 0x100;
const CAL_ACCEPT_END: u32 = SECTOR;
/// 3: decision 333's map ([`ferrite_core::layout`]). A chip with no Ferrite header and none of Ferrite's records is
/// formatted (a first install, INST-6); one with another layout's header, a migration mark, or records without a
/// header is left alone until Console finishes the update (UPD-16, decision 339).
pub use ferrite_core::layout::LAYOUT_VERSION;

/// The largest slots part [`FlashStore::restore`] reads (about 160 bytes now).
const STATE_MAX: usize = 512;

/// Saves wait this long after the last change (a turning knob doesn't wear the flash).
pub const SAVE_DELAY_MS: u32 = 2000;

/// PWR-26.14: the state is looked at for a change at most this often (its CRC is a pass over all the settings and
/// slots; the UI task calls [`FlashStore::autosave`] up to 50 times a second): a save then comes 2-2.5 s after the
/// last change.
pub const SAVE_CHECK_MS: u32 = 500;

/// The weather zone's first channel record (WX-1): channels 991-997 as shown, out of the way of your own numbering.
pub const WX_FIRST: u16 = 990;

/// Writes waiting for the Storage task: 8 (decision 287; 16 took 1 KB more for a 1,000-channel overwrite of 22 s
/// instead of 34 s).
const QUEUE: usize = 8;

/// What [`FlashStore::mount`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mounted {
    /// Header and settings in place.
    Ok,
    /// No settings stored: setup runs (a new or erased chip, formatted now).
    FirstBoot,
    /// The flash failed (or isn't mounted yet): nothing is stored this power-on.
    Failed,
    /// UPD-16 (decision 333): the chip holds another layout's data (the layout version found: 2 for layout 2's
    /// header at its old place). Nothing is read or written there until Ferrite Console has moved it to this
    /// layout over the link (LINK-59 – LINK-62); nothing is stored this power-on.
    Update(u16),
}

/// A queued channel write taken into another's rewrite (decision 227): its number, record (None: deleted) and the
/// zone key of the record it replaces ([`FREE`]: none).
type Merge = (u16, Option<[u8; CH_LEN]>, ZoneId);

/// A write for the Storage task (the radio), or done at once (the simulator).
#[derive(Clone, Copy)]
pub enum Job {
    Write(ChanWrite),
    Op(Op),
    /// The settings and slots in the save buffer: `len` bytes whose state CRC is `crc`; `seed` the region whose
    /// range presets a first boot gets.
    Save { crc: u32, len: u16, seed: Option<Region> },
    /// The pager was removed: erase its names' sector and leave the mark that says it is done ([`Self::load_settings`]).
    PagerNamesPurge,
    /// An event for the log ([`logs::event_job`]), stamped when it is written.
    Log([u8; logs::EVENT_JOB]),
    /// An APRS message: one for us (unread), or ours (pending).
    Msg { inbound: bool, peer: Buf<10>, text: Buf<67>, id: Buf<5>, to: Buf<10>, ago_s: u32 },
    /// Our message to `peer` with `text` moved on (tried again, acked, failed).
    MsgState { peer: Buf<10>, text: Buf<67>, state: MsgState },
    /// APRS-13.5 soft restart: our messages left Pending/Retrying (their tries were in the dropped APRS task's
    /// RAM) end as Failed, as at power-on, so they can be sent again.
    MsgCloseOpen,
    /// A heard station's row (APRS-4, [`logs::heard_job`]), stamped when it is written.
    Heard([u8; logs::HEARD_JOB]),
    /// Event (`log`) or message `seq` read.
    Read { log: bool, seq: u32 },
    /// Message `seq` deleted (APRS-46.1).
    MsgDelete { seq: u32 },
    Waypoint(Waypoint),
    DeleteWaypoint(Waypoint),
    /// LINK-55: the newest waypoint equal to the first replaced by the second, in its place.
    SetWaypoint(Waypoint, Waypoint),
    Contact(Contact),
    DeleteContact(Buf<10>),
    /// The APRS settings (kept in RAM since their last change) and the quick messages.
    AprsSave,
    /// CHAN-36: the zone records whose channel count changed get it written.
    Counts,
    /// LINK-60 (decision 333): a raw write of the data range, Console's.
    Data(DataWrite),
    /// LINK-62 (decision 339): queued before the first raw write of a power-on: the migration mark, then this
    /// layout's header, so the chip is never without either until the stamp; `from` the layout found.
    DataBegin(u16),
    /// SSTV-4: a write inside the picture slots (a header, Console's picture): the store's own job, no update.
    Pic(DataWrite),
    /// SSTV-4: a received row, from the store's row ring (`i`), to `addr`.
    PicRow { addr: u32, i: u8 },
    /// SSTV-4: a picture slot's 41 sectors erased, ready for the next picture.
    PicErase(u8),
    /// LINK-73: a step of the SSB patch's write over the link, in its own region (the store's own job, no update).
    Ssb(SsbWrite),
    /// APRS map v2 §10: a step of the tile map image's write, in its own region (the store's own job, no update).
    Map(MapWrite),
    /// CHANUTF: one chunk of the name pool (kind 0), the glyph pack (1) or the maintenance mark (2).
    NameChunk { kind: u8, idx: u16, slot: u8, len: u8 },
    /// One FTX log job payload ([`ftxlog::JOB`] bytes: record bytes 4..8 and 11..50).
    Ftx([u8; ftxlog::JOB]),
    /// One 64-bit beacon history record ([`ferrite_core::beaconlog`]).
    BeaconLog([u8; 8]),
}

// The satellite binding grew AprsCfg by 29 bytes; `Job::Op(Op)` holds it by value, so the queue's job grows
// from 132 to 160 bytes (8 queued jobs: +224 bytes of static RAM).
#[cfg(target_arch = "arm")]
const _: () = assert!(core::mem::size_of::<Job>() == 160);

/// SSTV-4: received rows waiting to be written (a row comes every 75 ms at the most, Robot 36's pairs).
const PIC_RING: usize = 4;
/// CHANUTF: queued name/font chunks (one frame of `WRITE_MANY` carries one 200-byte chunk).
const NAME_RING: usize = 4;

/// The APRS record: the settings (4), the quick messages (each a length, 0xFF for the factory text, and 67
/// bytes), then the settings added later (path, digipeater, beacon after voice with telemetry as its bit 1
/// (APRS-54) and the beacon text's rate as bits 2-3 (APRS-50.1), the SSID: [`APRS_MORE`]), then the custom path (0 5 4 3, zero-padded: [`APRS_PATH`]), then FX.25 on transmit (0 5 9 3, APRS-45:
/// [`APRS_FX25`]), the message sound, symbol, TX delay and level, then the comment and ambiguity
/// ([`APRS_COMMENT`]), then Mic-E ([`APRS_MIC_E`]), then auto reply ([`APRS_REPLY`]), then message retries
/// ([`APRS_RETRIES`]), then the satellite binding (0 5 4 4 - 0 5 4 6: [`APRS_SAT_ID`]). A record from before them
/// is shorter and reads them as their defaults.
const QUICK_LEN: usize = 68;
const APRS_MORE: usize = 4 + ferrite_app::words::QUICK * QUICK_LEN;
const APRS_PATH: usize = APRS_MORE + 4;
const APRS_FX25: usize = APRS_PATH + ferrite_app::aprs::CUSTOM_LEN;
const APRS_SOUND: usize = APRS_FX25 + 1;
/// APRS-47 - APRS-49: symbol, TX delay, TX level (an older record reads their defaults).
const APRS_SYMBOL: usize = APRS_SOUND + 1;
/// APRS-50, APRS-51: the comment (zero-padded) and the ambiguity (an older record reads none and exact).
const APRS_COMMENT: usize = APRS_SYMBOL + 3;
const APRS_AMBIG: usize = APRS_COMMENT + ferrite_app::aprs::COMMENT_LEN;
/// APRS-52: Mic-E (an older record reads Off).
const APRS_MIC_E: usize = APRS_AMBIG + 1;
/// APRS-57: auto reply: on and the delay, the pattern, the reply (an older record reads off, everyone, none).
const APRS_REPLY: usize = APRS_MIC_E + 1;
const APRS_REPLY_TO: usize = APRS_REPLY + 1;
const APRS_REPLY_TEXT: usize = APRS_REPLY_TO + ferrite_app::aprs::REPLY_TO_LEN;
const APRS_RETRIES: usize = APRS_REPLY_TEXT + ferrite_app::aprs::REPLY_TEXT_LEN;
/// APRS-13.6: message retries, 0-4 (a record without it: the default, 4).
const APRS_RETRIES_REC: usize = APRS_RETRIES + 1;
/// Satellite binding (0 5 4 4 - 0 5 4 6): NORAD id (u32 LE, 0 = Off), nominal down/up (u32 LE, 10 Hz), sat path
/// and the sat custom path (zero-padded). A record without it reads as Off, the default sat path and no custom.
const APRS_SAT_ID: usize = APRS_RETRIES_REC;
const APRS_SAT_DOWN: usize = APRS_SAT_ID + 4;
const APRS_SAT_UP: usize = APRS_SAT_DOWN + 4;
const APRS_SAT_PATH: usize = APRS_SAT_UP + 4;
const APRS_SAT_CUSTOM: usize = APRS_SAT_PATH + 1;
const APRS_PAYLOAD: usize = APRS_SAT_CUSTOM + ferrite_app::aprs::CUSTOM_LEN;
const APRS_COPIES: [u32; 2] = [APRS.start, APRS.start + SECTOR];
const _: () = assert!(APRS.end - APRS.start >= 2 * SECTOR);
/// APRS-32: the stored messages [`FlashStore::message_heard`] looks through, newest first.
pub const HEARD_CHECK: u16 = 16;
/// The store's clock starts here when nothing is stored and no clock is set: about UTC when Ferrite was written
/// (Sep 2026), so a GPS fix later moves it by a plausible amount rather than decades.
const TIME0: u32 = 1_790_000_000;

/// APRS-46.1: words of [`FlashStore::msgs_gone`]: a bit per message slot (the ring holds 16 sectors of 31).
const MSGS_GONE_WORDS: usize = ((MESSAGES.end - MESSAGES.start) / SECTOR * logs::PER).div_ceil(32) as usize;

/// APRS map v2 §10: the tile map image write under way, or the last one's error. `erased` counts the sectors
/// erased from `MAP.start` on the image's behalf (the header's sector first).
#[derive(Clone, Copy, Default)]
struct MapState {
    total_len: u32,
    #[allow(dead_code)] // carried with the write's record; the image's header holds it for the check on finish
    generation: u32,
    crc: u32,
    off: u32,
    erased: u32,
    state: u8,
    error: u8,
}

pub struct FlashStore<N: Nor, D: Data> {
    pub(crate) f: Flash<N>,
    /// The records not in flash yet (see the module comment).
    pub extra: D,
    pub(crate) zones: Cell<ZoneId>,
    /// Decision 333 ([`crate::members`]): the member lists of the slots' zones, the zones the slots are on,
    /// the channels in all and in no zone, zone counts not written yet (and which zones wait for theirs, since
    /// when), and where the last page through flash ended (all channels, and a zone).
    pub(crate) lists: RefCell<[Members; 3]>,
    pub(crate) slot_zones: Cell<[ZoneId; 3]>,
    pub(crate) count: Cell<u16>,
    pub(crate) loose: Cell<u16>,
    pub(crate) zcache: Cell<[(ZoneId, u16); ZCACHE]>,
    pub(crate) zcache_next: Cell<u8>,
    pub(crate) dirty: Cell<[u32; DIRTY_WORDS]>,
    /// CHAN-36.1: some channel may name a zone past the last one (left by a deleted zone, or found at mount), so a
    /// new zone's count needs a pass; false, a new zone holds none.
    pub(crate) orphans: Cell<bool>,
    pub(crate) counts_at: Cell<Option<u32>>,
    counts_queued: Cell<bool>,
    pub(crate) at_all: Cell<At>,
    pub(crate) at_zone: Cell<At>,
    /// Moves on with every channel record written ([`ChannelStore::chan_version`]: Local and a running channel
    /// scan look again), not with the logs' records.
    pub(crate) cver: Cell<u32>,
    /// Recent (CHAN-25): 10 channel numbers in RAM, not saved.
    recent: ferrite_app::chan::RecentList,
    ver: Cell<u32>,
    /// PWR-26.13: the zone names home's headers ask for every frame, each with the [`FlashStore::ver`] it was read
    /// at (every write moves that on): one per slot, so a header doesn't read the zone's record each time.
    znames: Cell<[(u32, ZoneId, Name); 3]>,
    /// LINK-71: each list sector's hash ([`crate::records::LIST_SECTORS`]), made again when the flash says a write
    /// touched it ([`crate::io::Flash::take_stale`]).
    pub(crate) hashes: RefCell<[u32; LIST_SECTORS]>,
    mounted: Cell<Mounted>,
    /// CAL-20: the owner asked to accept the calibration since the firmware last looked, and whether it was
    /// ([`FlashStore::take_cal_accepted`]).
    cal_accepted: Cell<Option<bool>>,
    /// The save timer: CRC of the state last saved, of the state last seen, and when that changed.
    saved: Cell<u32>,
    seen: Cell<u32>,
    changed_at: Cell<u32>,
    /// When the state was last looked at (PWR-26.14); None: at the next call.
    checked_at: Cell<Option<u32>>,
    /// Writes are queued for the Storage task (the radio) instead of done at once.
    deferred: Cell<bool>,
    /// LINK-60: a raw or picture write (or the raw writes' begin) failed on the chip and the link hasn't said so yet.
    write_err: Cell<bool>,
    /// LINK-61: a raw write was made this power-on (the begin queued before it, decision 339), and the begin is
    /// done: raw writes run only after it (one that failed is queued again before the next).
    raw: Cell<bool>,
    begun: Cell<bool>,
    /// HF-20: the SSB patch held and verified (by [`Store::ssb_check`] at boot, or by the install that wrote it);
    /// None from a link write's begin until its finish checks (LINK-73).
    ssb: Cell<Option<ferrite_core::ssb::Patch>>,
    /// APRS map v2 §10: the tile map image write under way (or its last error).
    map: Cell<MapState>,
    jobs: RefCell<[Option<Job>; QUEUE]>,
    /// SSTV-4: received rows for [`Job::PicRow`], and the next to fill.
    /// Host and simulator keep the ring here. The radio binds it to the decoder slot.
    #[cfg(feature = "std")]
    pic_rows: RefCell<[[u8; ferrite_core::sstv::ROW_LEN]; PIC_RING]>,
    #[cfg(not(feature = "std"))]
    pic_rows: Cell<*mut [[u8; ferrite_core::sstv::ROW_LEN]; PIC_RING]>,
    #[cfg(not(feature = "std"))]
    pic_open: AtomicBool,
    pic_hold: AtomicU8,
    pic_next: Cell<u8>,
    /// CHANUTF: the queued name-pool/font-pack/mark chunk bytes.
    name_chunks: RefCell<[[u8; ferrite_core::name::NAME_CHUNK]; NAME_RING]>,
    name_next: Cell<u8>,
    head: Cell<u8>,
    queued: Cell<u8>,
    running: Cell<bool>,
    /// The running job is a channel write (LINK-41.1: only those let a link's channel records queue behind them).
    running_write: Cell<bool>,
    /// The settings and slots being saved, and whether a save is under way (the UI leaves the buffer alone).
    save_buf: RefCell<[u8; MAX_PAYLOAD]>,
    saving: Cell<bool>,
    events: Ring<128, 31>,
    msgs: Ring<128, 31>,
    /// APRS-46.1: the message ring's deleted records, a bit per slot (seq % its capacity), kept from the
    /// records' marks at mount so the list skips them without reading flash.
    msgs_gone: Cell<[u32; MSGS_GONE_WORDS]>,
    /// APRS-13.8: the number of our newest message stored (or queued) with one: found at mount, advanced as each
    /// outgoing message is written, so an APRS soft restart continues the numbering without a scan.
    last_out: Cell<Option<u8>>,
    /// APRS-13.5 soft restart: the close-open-messages job could not be queued (the write queue was full); the
    /// next queueing pass (or autosave) puts it in before any later job, so new messages stay Pending.
    close_open_due: Cell<bool>,
    /// The heard list's rows (APRS-4).
    heard: Ring<128, 31>,
    /// The FTX log's rows (`FTX_LOG`: 48 sectors of 63 records of 64 B).
    ftx: Ring<64, 63>,
    /// APRS beacons sent with a real GPS fix (`BEACON_LOG`: 56 sectors of 8-byte records, one kept erased).
    beacon: RawRing<8, 512>,
    /// FTX log records lost since power-on.
    ftx_lost: Cell<u32>,
    wps: Waypoints,
    contacts: Contacts,
    /// The APRS settings, and when they last changed while not yet written (saved like the settings).
    aprs: Cell<AprsCfg>,
    aprs_changed: Cell<Option<u32>>,
    /// The message being written (APRS-7): RAM only, as it changes with every key.
    draft: Cell<Draft>,
    /// The store's latest derived UTC view (`App::utc_at(app.now_tick())`), kept by every UI pass.
    utc_ms: Cell<Option<u64>>,
    /// The monotonic 2000 Hz tick the derived UTC view was taken at (also gives this boot's uptime).
    view_tick: Cell<u64>,
    /// This power-on's own frame at uptime 0: seconds from the newest record stored at mount (INBOX-6.1).
    boot0: Cell<u32>,
    /// Relative scheduling only (autosave, member counts, satellite preferences): never a clock.
    pub(crate) now_ms: Cell<u32>,
    /// Satellite mode's records (SAT-2, [`crate::sats`]).
    pub(crate) sats: crate::sats::SatState,
    /// Persistent FT8 QSO log (`FTX_QSO`, 252 records of 64 B).
    ftx_qso: crate::ftx_qso::FtxQsoLog,
}

impl<N: Nor, D: Data> FlashStore<N, D> {
    /// The store on `nor`, not mounted yet ([`FlashStore::mount_async`]).
    pub fn new(nor: N, extra: D) -> Self {
        FlashStore {
            f: Flash::new(nor),
            extra,
            zones: Cell::new(0),
            lists: RefCell::new([Members::empty(FREE), Members::empty(FREE), Members::empty(FREE)]),
            slot_zones: Cell::new([FREE; 3]),
            count: Cell::new(0),
            loose: Cell::new(0),
            zcache: Cell::new([(FREE, 0); ZCACHE]),
            zcache_next: Cell::new(0),
            dirty: Cell::new([0; DIRTY_WORDS]),
            orphans: Cell::new(true), // until the mount's pass says
            counts_at: Cell::new(None),
            counts_queued: Cell::new(false),
            at_all: Cell::new(At::NONE),
            at_zone: Cell::new(At::NONE),
            cver: Cell::new(0),
            recent: ferrite_app::chan::RecentList::new(),
            ver: Cell::new(0),
            znames: Cell::new([(0, ZoneId::MAX, Name::new()); 3]),
            hashes: RefCell::new([HASH0; LIST_SECTORS]),
            mounted: Cell::new(Mounted::Failed),
            cal_accepted: Cell::new(None),
            saved: Cell::new(0),
            seen: Cell::new(0),
            changed_at: Cell::new(0),
            checked_at: Cell::new(None),
            deferred: Cell::new(false),
            write_err: Cell::new(false),
            raw: Cell::new(false),
            begun: Cell::new(false),
            ssb: Cell::new(None),
            map: Cell::new(MapState::default()),
            jobs: RefCell::new([None; QUEUE]),
            #[cfg(feature = "std")]
            pic_rows: RefCell::new([[0xFF; ferrite_core::sstv::ROW_LEN]; PIC_RING]),
            #[cfg(not(feature = "std"))]
            pic_rows: Cell::new(core::ptr::null_mut()),
            #[cfg(not(feature = "std"))]
            pic_open: AtomicBool::new(false),
            pic_hold: AtomicU8::new(0),
            pic_next: Cell::new(0),
            name_chunks: RefCell::new([[0; ferrite_core::name::NAME_CHUNK]; NAME_RING]),
            name_next: Cell::new(0),
            head: Cell::new(0),
            queued: Cell::new(0),
            running: Cell::new(false),
            running_write: Cell::new(false),
            save_buf: RefCell::new([0; MAX_PAYLOAD]),
            saving: Cell::new(false),
            events: Ring::new(EVENT_LOG.start, EVENT_LOG.end, logs::EVENT_END),
            msgs: Ring::new(MESSAGES.start, MESSAGES.end, logs::MSG_END),
            msgs_gone: Cell::new([0; MSGS_GONE_WORDS]),
            last_out: Cell::new(None),
            close_open_due: Cell::new(false),
            heard: Ring::new(HEARD.start, HEARD.end, logs::HEARD_END),
            ftx: Ring::new(FTX_LOG.start, FTX_LOG.end, ftxlog::BODY_END),
            beacon: RawRing::new(BEACON_LOG.start, BEACON_LOG.end),
            ftx_lost: Cell::new(0),
            wps: Waypoints::new(WAYPOINTS.start),
            contacts: Contacts::new(CONTACTS.start),
            aprs: Cell::new(AprsCfg::DEFAULT),
            aprs_changed: Cell::new(None),
            draft: Cell::new(Draft::default()),
            utc_ms: Cell::new(None),
            view_tick: Cell::new(0),
            boot0: Cell::new(TIME0),
            now_ms: Cell::new(0),
            sats: crate::sats::SatState::new(),
            ftx_qso: crate::ftx_qso::FtxQsoLog::new(),
        }
    }

    /// Mounts at once (the simulator, the tests).
    pub fn mount(nor: N, extra: D) -> Self {
        let s = Self::new(nor, extra);
        block(s.mount_async());
        s
    }

    /// Mounts the store (see the module comment). Never fails: a flash that doesn't answer gives an empty store
    /// that keeps nothing ([`Mounted::Failed`]).
    pub async fn mount_async(&self) {
        let m = self.mount_inner().await.unwrap_or(Mounted::Failed);
        self.mounted.set(m);
        self.bump(); // what was read before (nothing) is old: the lists and the zone names (PWR-26.13) look again
    }

    async fn mount_inner(&self) -> Result<Mounted> {
        // The header first (it is never rewritten through the scratch ring), so another layout's chip has nothing
        // at all done to it.
        match self.header()? {
            Header::Ok => {}
            // UPD-16: another layout's data, or a move not finished: left alone, nothing read or written (Console
            // moves it, from its copy)
            Header::Other(v) => return Ok(Mounted::Update(v)),
            // UPD-16 (decision 339): no header, but Ferrite's records are there: never formatted silently
            Header::None if self.records_found()? => return Ok(Mounted::Update(LAYOUT_MOVING)),
            Header::None => self.format().await?,
        }
        scratch::recover(&self.f).await?;
        // Decision 227: the scratch ring starts where the settings' save count says, a different place each
        // power-on (they are saved at every power-off).
        self.f.scratch_seed(settings::latest(&self.f)?.map_or(0, |c| c.count));
        {
            // In a block: the buffers aren't kept across the waits below (they would grow the UI task).
            let mut n = 0;
            let mut z = [0u8; ZONE_LEN];
            for k in 0..MAX_ZONES {
                self.f.raw_read(zone_addr(k), &mut z)?;
                if zone_decode(&z).is_some() {
                    n = k + 1;
                }
            }
            self.zones.set(n);
        }
        // Decision 333: the channels counted, each zone's count checked against its record (a wrong one is
        // written again once things are quiet); the slots' lists are built when the App names their zones.
        self.mount_counts()?;
        self.rehash(); // LINK-71: the zones' and presets' sectors (the channels' came with the counts)
        self.counts_at.set(self.first_dirty().map(|_| 0));
        *self.lists.borrow_mut() = [Members::empty(FREE), Members::empty(FREE), Members::empty(FREE)];
        self.slot_zones.set([FREE; 3]);
        self.events.mount(&self.f).await?;
        self.msgs.mount(&self.f).await?;
        // APRS-13.5: ours left open at power-off (their tries were in RAM) end as failed, so nothing stale goes out
        // at power-on; Send again (APRS-13.2) sends one on purpose.
        self.close_open_messages_async().await?;
        // APRS-46.1: which records were deleted; APRS-13.8: the newest number of ours, read in the same pass
        self.msgs_gone.set([0; MSGS_GONE_WORDS]);
        self.last_out.set(None);
        for i in 0..self.msgs.len() {
            if let (Some(seq), Some(b)) = (self.msgs.seq(i), self.msgs.read(&self.f, i)) {
                if logs::msg_deleted(&b) {
                    self.set_gone(seq, true);
                }
                if self.last_out.get().is_none() {
                    self.last_out.set(logs::msg_out_id(&b));
                }
            }
        }
        self.heard.mount(&self.f).await?;
        self.ftx.mount(&self.f).await?;
        // Layout 4's beacon region held the old terminal template part; its FVTP header means the region still
        // holds that part from a firmware before BEACON_LOG, so erase it before mounting the raw ring.
        let mut magic = [0u8; 4];
        if self.f.raw_read(BEACON_LOG.start, &mut magic).is_ok() && &magic == b"FVTP" {
            for s in BEACON_LOG.step_by(SECTOR as usize) {
                if !self.f.blank(s, SECTOR)? {
                    self.f.erase_blanked(s).await?;
                }
            }
        }
        self.beacon.mount(&self.f)?;
        self.ftx_qso.mount(&self.f).await?;
        self.wps.mount(&self.f).await?;
        self.sat_mount()?;
        self.contacts.0.mount(&self.f).await?;
        let t = [self.events.newest_time(&self.f), self.msgs.newest_time(&self.f), self.heard.newest_time(&self.f)].into_iter().flatten().max();
        self.boot0.set(t.map_or(TIME0, |t| t.saturating_add(1)).max(TIME0));
        if let Some(c) = settings::latest_of(&self.f, APRS_COPIES, APRS_PAYLOAD)? {
            let mut b = [0u8; 4];
            self.f.raw_read(c.at, &mut b)?;
            let mut cfg = AprsCfg { f5k: crate::u16_at(&b, 0), beacon: b[2], power: b[3].min(2), ..AprsCfg::DEFAULT };
            if c.len as usize > APRS_FX25 {
                let mut x = [0u8; 1];
                self.f.raw_read(c.at + APRS_FX25 as u32, &mut x)?;
                if ferrite_app::aprs::FX25_CHECKS.contains(&x[0]) {
                    cfg.fx25 = x[0];
                }
            }
            if c.len as usize > APRS_SOUND {
                let mut x = [0u8; 1];
                self.f.raw_read(c.at + APRS_SOUND as u32, &mut x)?;
                if (x[0] as usize) < ferrite_core::tonegen::CHIMES.len() {
                    cfg.sound = x[0];
                }
            }
            if c.len as usize >= APRS_PAYLOAD {
                // Satellite binding (0 5 4 4 - 0 5 4 6): out-of-range values read as defaults
                let mut x = [0u8; 4];
                self.f.raw_read(c.at + APRS_SAT_ID as u32, &mut x)?;
                let id = u32::from_le_bytes(x);
                self.f.raw_read(c.at + APRS_SAT_DOWN as u32, &mut x)?;
                let down = u32::from_le_bytes(x);
                self.f.raw_read(c.at + APRS_SAT_UP as u32, &mut x)?;
                let up = u32::from_le_bytes(x);
                let mut p = [0u8; 1];
                self.f.raw_read(c.at + APRS_SAT_PATH as u32, &mut p)?;
                let mut custom = [0u8; ferrite_app::aprs::CUSTOM_LEN];
                self.f.raw_read(c.at + APRS_SAT_CUSTOM as u32, &mut custom)?;
                let n = custom.iter().position(|&b| b == 0).unwrap_or(custom.len());
                let custom_ok = custom[n..].iter().all(|&b| b == 0) && (n == 0 || ferrite_app::aprs::path_ok(&custom[..n]));
                if custom_ok {
                    cfg.sat_custom[..n].copy_from_slice(&custom[..n]);
                }
                if (p[0] as usize) < ferrite_app::aprs::PATHS.len() && (p[0] != ferrite_app::aprs::PATH_CUSTOM || custom_ok && n > 0) {
                    cfg.sat_path = p[0];
                }
                if id != 0 && ferrite_core::sat::sat_band(down) && ferrite_core::sat::sat_band(up) && down == up {
                    (cfg.sat_id, cfg.sat_down, cfg.sat_up) = (id, down, up);
                }
            }
            if c.len as usize >= APRS_RETRIES_REC {
                // APRS-13.6: message retries, only in range
                let mut x = [0u8; 1];
                self.f.raw_read(c.at + APRS_RETRIES as u32, &mut x)?;
                if x[0] <= ferrite_app::aprs::RETRIES_DEFAULT {
                    cfg.retries = x[0];
                }
            }
            if c.len as usize >= APRS_RETRIES {
                // APRS-57: on (bit 0) and the delay (bits 4-5); the pattern and the reply only when printable
                let mut r = [0u8; APRS_RETRIES - APRS_REPLY];
                self.f.raw_read(c.at + APRS_REPLY as u32, &mut r)?;
                if r[0] & !0x31 == 0 {
                    cfg.reply = r[0];
                }
                let field = |t: &[u8], ok: &dyn Fn(u8) -> bool| -> Option<usize> {
                    let n = t.iter().position(|&b| b == 0).unwrap_or(t.len());
                    t[..n].iter().all(|&b| ok(b)).then_some(n)
                };
                let to = &r[1..1 + ferrite_app::aprs::REPLY_TO_LEN];
                if let Some(n) = field(to, &|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'*') {
                    cfg.reply_to = [0; ferrite_app::aprs::REPLY_TO_LEN];
                    cfg.reply_to[..n].copy_from_slice(&to[..n]);
                }
                let text = &r[1 + ferrite_app::aprs::REPLY_TO_LEN..];
                if let Some(n) = field(text, &|b| (b' '..=b'~').contains(&b)) {
                    cfg.reply_text[..n].copy_from_slice(&text[..n]);
                }
            }
            if c.len as usize >= APRS_REPLY {
                let mut x = [0u8; 1];
                self.f.raw_read(c.at + APRS_MIC_E as u32, &mut x)?;
                if (x[0] as usize) < ferrite_app::aprs::MIC_E_NAMES.len() {
                    cfg.mic_e = x[0];
                }
            }
            if c.len as usize >= APRS_MIC_E {
                let mut t = [0u8; ferrite_app::aprs::COMMENT_LEN + 1];
                self.f.raw_read(c.at + APRS_COMMENT as u32, &mut t)?;
                // printable text up to the first zero; anything else reads as none
                let n = t[..t.len() - 1].iter().position(|&b| b == 0).unwrap_or(t.len() - 1);
                if t[..n].iter().all(|&b| (b' '..=b'~').contains(&b)) {
                    cfg.comment[..n].copy_from_slice(&t[..n]);
                }
                cfg.ambiguity = if t[t.len() - 1] <= 4 { t[t.len() - 1] } else { 0 };
            }
            if c.len as usize >= APRS_COMMENT {
                let mut x = [0u8; 3];
                self.f.raw_read(c.at + APRS_SYMBOL as u32, &mut x)?;
                if (x[0] as usize) < ferrite_app::aprs::SYMBOLS.len() {
                    cfg.symbol = x[0];
                }
                if (ferrite_app::aprs::TXDELAY_MIN..=ferrite_app::aprs::TXDELAY_MAX).contains(&x[1]) {
                    cfg.txdelay = x[1];
                }
                if x[2] <= 2 {
                    cfg.tx_level = x[2];
                }
            }
            if c.len as usize >= APRS_FX25 {
                let mut t = [0u8; ferrite_app::aprs::CUSTOM_LEN];
                self.f.raw_read(c.at + APRS_PATH as u32, &mut t)?;
                // kept only if it still checks (APRS-26); anything else reads as none
                let n = t.iter().position(|&b| b == 0).unwrap_or(t.len());
                if ferrite_app::aprs::path_ok(&t[..n]) {
                    cfg.custom[..n].copy_from_slice(&t[..n]);
                }
            }
            if c.len as usize >= APRS_PATH {
                let mut m = [0u8; 4];
                self.f.raw_read(c.at + APRS_MORE as u32, &mut m)?;
                // APRS-26: custom keeps its value 3 from before APRSAT and ARISS (4, 5); kept only with a custom path set
                cfg.path = if cfg.path_ok(m[0]) { m[0] } else { cfg.path };
                cfg.digi = m[1] & 0x73;
                // APRS-54: the after-voice byte's bit 1 is telemetry, bits 2-3 the beacon text's rate (APRS-50.1; the
                // record's length unchanged); erased (0xFF) reads all three as their defaults
                (cfg.after_voice, cfg.telemetry, cfg.text_every) = if m[2] == 0xFF { (false, false, 0) } else { (m[2] & 1 != 0, m[2] & 2 != 0, m[2] >> 2 & 3) };
                // APRS-30: the spare byte; erased (0xFF, a record from before it) reads as the default
                cfg.ssid = if m[3] < 16 { m[3] } else { ferrite_app::aprs::SSID_DEFAULT };
            }
            self.aprs.set(cfg);
            self.extra.request(Op::AprsCfg(cfg)); // the APRS task's copy
        }
        Ok(if settings::latest(&self.f)?.is_none() { Mounted::FirstBoot } else { Mounted::Ok })
    }

    /// UPD-16: what the chip holds: this layout's header; another layout's (a Ferrite header at 0x000000 with
    /// another version, or layout 2's at [`V2_HEADER`]); or none (a blank chip, or stock's data: a first install).
    /// A migration mark (decision 339) comes first: a move Console began and hasn't stamped.
    fn header(&self) -> Result<Header> {
        if mark_at(&self.f)?.is_some() {
            return Ok(Header::Other(LAYOUT_MOVING));
        }
        Ok(match header_version(&self.f, LAYOUT_HEADER.start)? {
            Some(LAYOUT_VERSION) => Header::Ok,
            Some(v) => Header::Other(v),
            None => match header_version(&self.f, V2_HEADER.start)? {
                Some(v) => Header::Other(v),
                None => Header::None,
            },
        })
    }

    /// UPD-16 (decision 339): a chip with no header holds Ferrite's records all the same: a settings record (its
    /// magic and CRC-32) at layout 3's or layout 2's place, or a channel record (its version and CRC-16) in layout 3's
    /// first channel sector. A blank chip or stock's data (a first install, INST-6) has none of them.
    fn records_found(&self) -> Result<bool> {
        if settings::latest(&self.f)?.is_some() || settings::latest_of(&self.f, V2_SETTINGS, MAX_PAYLOAD)?.is_some() {
            return Ok(true);
        }
        let mut b = [0u8; CH_LEN];
        for k in 0..CH_PER_SECTOR {
            self.f.raw_read(CHANNELS.start + k * CH_LEN as u32, &mut b)?;
            if ch_valid(&b) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// CAL-7 (TX audit F8): the calibration sector (read only) against the CRC the layout header recorded; none
    /// recorded yet (the first boot of a build that records it, or after a format) records it now, into the
    /// header's erased bytes. Unknown when the store isn't mounted. Only the layout header is ever written here.
    pub async fn check_cal(&self) -> ferrite_core::txcal::CalCrc {
        use ferrite_core::txcal::CalCrc;
        if !matches!(self.mounted.get(), Mounted::Ok | Mounted::FirstBoot) {
            return CalCrc::Unknown;
        }
        let cal = ferrite_core::layout::CALIBRATION;
        let Ok(now) = self.f.crc(cal.start, cal.end - cal.start) else { return CalCrc::Unknown };
        let mut rec = [0u8; 4];
        if self.f.raw_read(LAYOUT_HEADER.start + CAL_CRC_AT as u32, &mut rec).is_err() {
            return CalCrc::Unknown;
        }
        if rec == [0xFF; 4] {
            return match self.f.program(LAYOUT_HEADER.start + CAL_CRC_AT as u32, &now.to_le_bytes()).await {
                Ok(()) => CalCrc::Recorded,
                Err(_) => CalCrc::Unknown,
            };
        }
        // CAL-20: the last CRC the owner accepted, over the one recorded at install
        let Ok((last, _)) = self.cal_accepted_list() else { return CalCrc::Unknown };
        if last.unwrap_or(u32::from_le_bytes(rec)) == now {
            CalCrc::Same
        } else {
            CalCrc::Changed
        }
    }

    /// CAL-20: the last accepted CRC, if any, and the next free slot's address (None: the list is full).
    fn cal_accepted_list(&self) -> Result<(Option<u32>, Option<u32>)> {
        let mut last = None;
        let mut buf = [0u8; 64];
        let mut a = LAYOUT_HEADER.start + CAL_ACCEPT_AT;
        while a < LAYOUT_HEADER.start + CAL_ACCEPT_END {
            self.f.raw_read(a, &mut buf)?;
            for (i, w) in buf.as_chunks::<4>().0.iter().enumerate() {
                let w = u32::from_le_bytes(*w);
                if w == u32::MAX {
                    return Ok((last, Some(a + i as u32 * 4)));
                }
                last = Some(w);
            }
            a += buf.len() as u32;
        }
        Ok((last, None))
    }

    /// CAL-20: the owner's "use the calibration as it is now" after CAL-7 locked transmit for a changed sector.
    /// Only a sector that passes every CAL-6 check is accepted (a corrupted one stays locked); its CRC is appended
    /// to the accepted list. False when it isn't accepted.
    pub async fn accept_cal(&self) -> bool {
        if !matches!(self.mounted.get(), Mounted::Ok | Mounted::FirstBoot) {
            return false;
        }
        let mut b = [0xFFu8; ferrite_core::txcal::READ_LEN];
        let ok = self.accept_checked(&mut b).await;
        self.cal_accepted.set(Some(ok));
        ok
    }

    async fn accept_checked(&self, b: &mut [u8; ferrite_core::txcal::READ_LEN]) -> bool {
        let cal = ferrite_core::layout::CALIBRATION;
        if self.f.raw_read(cal.start, b).is_err() || ferrite_core::txcal::TxCal::read(b).is_err() {
            return false;
        }
        let Ok(now) = self.f.crc(cal.start, cal.end - cal.start) else { return false };
        let Ok((_, Some(slot))) = self.cal_accepted_list() else { return false };
        self.f.program(slot, &now.to_le_bytes()).await.is_ok()
    }

    /// CAL-20: the owner's acceptance since the last call, and whether it went through (the firmware reads the
    /// calibration again, or says it is invalid).
    pub fn take_cal_accepted(&self) -> Option<bool> {
        self.cal_accepted.take()
    }

    /// A blank chip, or stock's data (a first install, INST-6): every area this firmware uses erased (blank ones
    /// skipped; never calibration, the SSB patch or the update area), then the header (a cut before it formats
    /// again next time). Stock's old codeplug, record and voice prompts are in the install's backup (decision 333).
    async fn format(&self) -> Result {
        for r in [LAYOUT_HEADER, MIGRATE_MARK, SETTINGS, TRIMS, PRESETS, SATELLITES, PAGER_NAMES, CHANNELS, ZONES, APRS, CONTACTS, HEARD, MESSAGES, WAYPOINTS, FTX_QSO, FTX_LOG, BEACON_LOG, EVENT_LOG, NAME_POOL, FONTS, NAME_MARK] {
            for s in r.step_by(SECTOR as usize) {
                if !self.f.blank(s, SECTOR)? {
                    self.f.erase(s).await?;
                }
            }
        }
        self.f.program(LAYOUT_HEADER.start, &header_bytes()).await
    }

    /// LINK-60, LINK-62: one raw write. The stamp programs only (decision 339): this layout's header must be in
    /// place already (the begin wrote it), and the migration mark is cleared, its bytes programmed to zero; each
    /// read back. A cut in it leaves the mark (a restart waits for Console) or the header and all the data (Ok).
    async fn data_job(&self, w: DataWrite) -> Result {
        match w {
            DataWrite::Erase(a) => self.f.erase(a).await,
            DataWrite::Program { addr, len, bytes } => self.f.program(addr, &bytes[..len as usize]).await,
            DataWrite::Stamp => {
                if header_version(&self.f, LAYOUT_HEADER.start)? != Some(LAYOUT_VERSION) {
                    return Err(NorError);
                }
                while let Some(at) = mark_at(&self.f)? {
                    self.f.program(at, &[0; MARK_LEN]).await?;
                    let mut b = [0xFFu8; MARK_LEN];
                    self.f.raw_read(at, &mut b)?;
                    if b != [0; MARK_LEN] {
                        return Err(NorError);
                    }
                }
                Ok(())
            }
        }
    }

    /// CHANUTF: one name-pool/font-pack/mark chunk. Index 0 erases the whole region first.
    async fn name_chunk_job(&self, kind: u8, idx: u16, slot: u8, len: u8) -> Result {
        let n = len as usize;
        if n > ferrite_core::name::NAME_CHUNK {
            return Err(NorError);
        }
        let mut buf = [0u8; ferrite_core::name::NAME_CHUNK];
        buf[..n].copy_from_slice(&self.name_chunks.borrow()[slot as usize % NAME_RING][..n]);
        let f = &self.f;
        match kind {
            0 | 1 => {
                let (start, end) = if kind == 0 {
                    (ferrite_core::layout::NAME_POOL.start, ferrite_core::layout::NAME_POOL.end)
                } else {
                    (ferrite_core::layout::FONTS.start, ferrite_core::layout::FONTS.end)
                };
                if idx == 0 {
                    for s in (start..end).step_by(SECTOR as usize) {
                        if !f.blank(s, SECTOR)? {
                            f.erase(s).await?;
                        }
                    }
                }
                let at = start + idx as u32 * ferrite_core::name::NAME_CHUNK as u32;
                if at + n as u32 > end {
                    return Err(NorError);
                }
                f.program(at, &buf[..n]).await
            }
            2 => {
                if idx != 0 || n != 16 {
                    return Err(NorError);
                }
                let s = ferrite_core::layout::CONFIG_FREE.start;
                // Clearing the mark is simply programming zeroes over it; setting it again needs the sector erased
                // (NOR cannot set bits back).
                if buf[..16].iter().any(|&b| b != 0) && !f.blank(s, SECTOR)? {
                    f.erase(s).await?;
                }
                f.program(ferrite_core::layout::NAME_MARK.start, &buf[..16]).await
            }
            _ => Err(NorError),
        }
    }

    /// LINK-73: one step of the SSB patch's write, the boot install's own steps (`ssb.rs`): the region erased, bytes
    /// programmed, the header written once they check. The patch counts as held again only after that.
    async fn ssb_job(&self, w: SsbWrite) -> Result {
        match w {
            SsbWrite::Begin => {
                self.ssb.set(None);
                crate::ssb::erase(&self.f).await
            }
            SsbWrite::Program { off, len, bytes } => crate::ssb::program(&self.f, off as u32, &bytes[..len as usize]).await,
            SsbWrite::Finish(p) => {
                let r = crate::ssb::seal(&self.f, p, ferrite_core::ssb::SOURCE_LINK).await;
                self.ssb.set(r.is_ok().then_some(p));
                r
            }
        }
    }

    /// APRS map v2 §10: one step of the tile map image's write, inside `MAP` only. `BEGIN` erases the header's
    /// sector first, so the old image is invalid from then on; `PROGRAM` erases sectors as it reaches them and
    /// programs the piece; `FINISH` reads the whole image back for its CRC before programming the header, then reads
    /// the header back; `ABORT` leaves it invalid. Any failure keeps its error for `MAP_INFO`.
    async fn map_job(&self, w: MapWrite) -> Result {
        let st = self.map.get();
        match w {
            MapWrite::Begin { version, total_len, generation, crc } => {
                if st.state == map::STATE_WRITING {
                    return Err(NorError);
                }
                let v = u16::from(version);
                if v != ferrite_core::tmap::image::VERSION
                    || total_len < ferrite_core::tmap::image::DIR_OFF
                    || total_len as usize > MAP.len()
                    || total_len % 4 != 0
                {
                    return self.map_fail(st, map::ERR_FLASH);
                }
                if self.f.erase(MAP.start).await.is_err() {
                    return self.map_fail(st, map::ERR_FLASH);
                }
                self.map.set(MapState {
                    total_len,
                    generation,
                    crc,
                    off: ferrite_core::tmap::image::HEADER_LEN,
                    erased: 1,
                    state: map::STATE_WRITING,
                    error: map::ERR_NONE,
                });
                Ok(())
            }
            MapWrite::Program { off, len, bytes } => {
                let n = len as usize;
                let end = off as u64 + len as u64;
                if st.state != map::STATE_WRITING
                    || off != st.off
                    || len == 0
                    || n > map::PROGRAM_MAX
                    || end > st.total_len as u64
                    || end > MAP.len() as u64
                {
                    return self.map_fail(st, map::ERR_FLASH);
                }
                let mut st = st;
                // Erase every sector the piece reaches that this write hasn't erased yet.
                let last = (end - 1) / SECTOR as u64;
                while st.erased as u64 <= last {
                    if self.f.erase(MAP.start + st.erased * SECTOR).await.is_err() {
                        return self.map_fail(st, map::ERR_FLASH);
                    }
                    st.erased += 1;
                }
                if self.f.program(MAP.start + off, &bytes[..n]).await.is_err() {
                    return self.map_fail(st, map::ERR_FLASH);
                }
                st.off = off + len as u32;
                self.map.set(st);
                Ok(())
            }
            MapWrite::Finish { header } => {
                if st.state != map::STATE_WRITING || st.off != st.total_len {
                    return self.map_fail(st, map::ERR_FLASH);
                }
                match ferrite_core::tmap::image::Header::parse(&header) {
                    Ok(h) if h.total_len == st.total_len => {}
                    _ => return self.map_fail(st, map::ERR_CRC),
                }
                // The whole image read back: the header's bytes first, then [64, total_len).
                let mut crc = ferrite_core::part::crc32(0, &header);
                let mut buf = [0u8; 512];
                let mut at = ferrite_core::tmap::image::HEADER_LEN;
                let mut chunks = 0u32;
                while at < st.total_len {
                    let k = (st.total_len - at).min(buf.len() as u32) as usize;
                    if self.f.raw_read(MAP.start + at, &mut buf[..k]).is_err() {
                        return self.map_fail(st, map::ERR_FLASH);
                    }
                    crc = ferrite_core::part::crc32(crc, &buf[..k]);
                    at += k as u32;
                    chunks += 1;
                    if chunks.is_multiple_of(8) {
                        N::pause().await;
                    }
                }
                if crc != st.crc {
                    let mut st = st;
                    (st.state, st.error) = (map::STATE_INVALID, map::ERR_CRC);
                    self.map.set(st);
                    return Err(NorError);
                }
                if self.f.program(MAP.start, &header).await.is_err() {
                    return self.map_fail(st, map::ERR_FLASH);
                }
                let mut back = [0u8; 64];
                if self.f.raw_read(MAP.start, &mut back).is_err() || back != header {
                    return self.map_fail(st, map::ERR_FLASH);
                }
                let mut st = st;
                (st.state, st.error) = (map::STATE_INVALID, map::ERR_NONE);
                self.map.set(st);
                Ok(())
            }
            MapWrite::Abort => {
                let mut st = st;
                (st.state, st.error) = (map::STATE_INVALID, map::ERR_ABORTED);
                self.map.set(st);
                Ok(())
            }
        }
    }

    /// APRS map v2 §10: remember a map write's failure and go idle.
    fn map_fail(&self, mut st: MapState, error: u8) -> Result {
        (st.state, st.error) = (map::STATE_INVALID, error);
        self.map.set(st);
        Err(NorError)
    }

    /// Decision 339: before the first raw write of a power-on, in this order (a cut anywhere leaves the old header,
    /// or the mark: the chip waits for Console, UPD-16): (1) the migration mark, unless one is there, in the next
    /// erased place (none left: its sector erased first; the old header is still whole then); (2) this layout's
    /// header at 0x000000, unless a good one is there (the sector erased first if anything else is); each read back.
    /// The writes that follow can then take anything, layout 2's header sector included, and the stamp only clears
    /// the mark.
    async fn data_begin(&self, from: u16) -> Result {
        if mark_at(&self.f)?.is_none() {
            let mut at = None;
            let mut b = [0u8; MARK_LEN];
            for a in MIGRATE_MARK.step_by(MARK_LEN) {
                self.f.raw_read(a, &mut b)?;
                if b == [0xFF; MARK_LEN] {
                    at = Some(a);
                    break;
                }
            }
            let at = match at {
                Some(a) => a,
                None => {
                    self.f.erase(MIGRATE_MARK.start).await?;
                    MIGRATE_MARK.start
                }
            };
            self.f.program(at, &mark_bytes(from)).await?;
            if mark_at(&self.f)?.is_none() {
                return Err(NorError);
            }
        }
        if header_version(&self.f, LAYOUT_HEADER.start)? != Some(LAYOUT_VERSION) {
            if !self.f.blank(LAYOUT_HEADER.start, SECTOR)? {
                self.f.erase(LAYOUT_HEADER.start).await?;
            }
            self.f.program(LAYOUT_HEADER.start, &header_bytes()).await?;
            if header_version(&self.f, LAYOUT_HEADER.start)? != Some(LAYOUT_VERSION) {
                return Err(NorError);
            }
        }
        Ok(())
    }

    /// CHAN-36: zone records wait for their channel count (the tests).
    pub fn counts_pending(&self) -> bool {
        self.first_dirty().is_some()
    }

    pub fn mounted(&self) -> Mounted {
        self.mounted.get()
    }

    /// No settings were stored: setup runs (BOOT-12).
    pub fn first_boot(&self) -> bool {
        self.mounted.get() == Mounted::FirstBoot
    }

    /// The flash and the extra records back (unmounting: the simulator's power cycle, the tests).
    pub fn into_parts(self) -> (N, D) {
        (self.f.into_inner(), self.extra)
    }

    /// Raw chip bytes for the SPI parts (decision 335: `ferrite_core::part`'s reader): false when the chip is in use
    /// at that moment or the read fails, never a panic.
    pub fn part_read(&self, addr: u32, buf: &mut [u8]) -> bool {
        self.f.try_read(addr, buf)
    }

    /// The flash itself, for the simulator's image and the tests.
    pub fn nor(&self) -> core::cell::RefMut<'_, N> {
        self.f.nor()
    }

    /// HF-20: the SSB patch in SPI flash, if its header parses and its bytes hash to the header's SHA-256.
    pub fn ssb_check(&self) -> Result<Option<ferrite_core::ssb::Patch>> {
        let r = crate::ssb::check(&self.f);
        self.ssb.set(*r.as_ref().unwrap_or(&None));
        r
    }

    /// HF-18: stores `patch` (with `p` from its bundle or link header) in SSB_PATCH, unless the same verified copy is
    /// already there (Ok(false)); a format never erases it (SAFE-9). Verified after writing; Err if it doesn't check.
    pub async fn ssb_install(&self, p: ferrite_core::ssb::Patch, patch: &[u8], source: u8) -> Result<bool> {
        if self.layout_found().is_some() {
            return Err(NorError); // UPD-16: another layout's data stays as it is (its SSB patch moves with Console)
        }
        let r = crate::ssb::install(&self.f, p, patch, source).await;
        self.ssb.set(r.is_ok().then_some(p));
        r
    }

    pub(crate) fn ok(&self) -> bool {
        matches!(self.mounted.get(), Mounted::Ok | Mounted::FirstBoot)
    }

    /// UPD-16: the layout version this chip's data is in when it isn't this firmware's (Console must finish the
    /// update), else None.
    pub fn layout_found(&self) -> Option<u16> {
        match self.mounted.get() {
            Mounted::Update(v) => Some(v),
            _ => None,
        }
    }

    fn bump(&self) {
        self.ver.set(self.ver.get().wrapping_add(1));
    }

    /// LINK-71: the list sectors written since their hash was made, hashed again from what they hold now (a
    /// sector's held records, each with its index). A read that fails leaves the sector to be made next time.
    pub(crate) fn rehash(&self) {
        let stale = self.f.take_stale();
        if stale == 0 {
            return;
        }
        let mut again = 0u128;
        for k in (0..LIST_SECTORS).filter(|&k| stale & 1 << k != 0) {
            match self.sector_hash_of(k) {
                Ok(h) => self.hashes.borrow_mut()[k] = h,
                Err(_) => again |= 1 << k,
            }
        }
        self.f.mark_stale(again);
    }

    fn sector_hash_of(&self, k: usize) -> Result<u32> {
        let mut h = HASH0;
        if k < CH_SECTORS {
            let mut b = [0u8; CH_LEN];
            for num in (k as u32 * CH_PER_SECTOR..(k as u32 + 1) * CH_PER_SECTOR).filter(|&n| n < MAX_CHANNELS as u32) {
                self.f.read(ch_addr(num as u16), &mut b)?;
                if ch_held(&b) {
                    h = hash_mix(h, num as u16, &b);
                }
            }
        } else if k < CH_SECTORS + ZONE_SECTORS {
            let mut r = [0u8; ZONE_LEN];
            let first = (k - CH_SECTORS) as u32 * ZONES_PER_SECTOR;
            for z in (first..first + ZONES_PER_SECTOR).filter(|&z| z < MAX_ZONES as u32) {
                self.f.read(zone_addr(z as ZoneId), &mut r)?;
                if zone_decode(&r).is_some() {
                    h = hash_mix(h, z as u16, &r);
                }
            }
        } else {
            let mut b = [0u8; PRESET_LEN];
            for i in 0..MAX_PRESETS {
                self.f.read(preset_addr(i), &mut b)?;
                if preset_decode(&b).is_some() {
                    h = hash_mix(h, i as u16, &b);
                }
            }
        }
        Ok(h)
    }

    // ---- the queue (the radio) ----

    /// Writes go to the queue for the Storage task from now on.
    pub fn set_deferred(&self, on: bool) {
        self.deferred.set(on);
    }

    fn enqueue(&self, j: Job) -> bool {
        let n = self.queued.get() as usize;
        if n == QUEUE {
            return false;
        }
        self.jobs.borrow_mut()[(self.head.get() as usize + n) % QUEUE] = Some(j);
        self.queued.set(n as u8 + 1);
        true
    }

    /// The soft-restart close-open job waiting for queue room goes ahead of any later write, so messages
    /// sent after the restart are appended after it and stay Pending.
    fn flush_close_open(&self) -> bool {
        if !self.close_open_due.get() {
            return true;
        }
        if !self.deferred.get() {
            self.close_open_due.set(false);
            return true;
        }
        if self.enqueue(Job::MsgCloseOpen) {
            self.close_open_due.set(false);
            true
        } else {
            false
        }
    }

    fn push(&self, j: Job) -> bool {
        self.flush_close_open() && self.enqueue(j)
    }

    /// The next queued write, for the Storage task.
    pub fn next_job(&self) -> Option<Job> {
        if self.queued.get() == 0 {
            return None;
        }
        let h = self.head.get() as usize;
        let j = self.jobs.borrow_mut()[h].take();
        self.head.set(((h + 1) % QUEUE) as u8);
        self.queued.set(self.queued.get() - 1);
        self.running.set(true); // taken: not idle until `run` has done it (decision 339)
        j
    }

    /// Writes are waiting.
    pub fn has_jobs(&self) -> bool {
        self.queued.get() > 0
    }

    /// LINK-61: a raw write was made this power-on (a restart waits longer for the store then: LINK-62).
    pub fn raw(&self) -> bool {
        self.raw.get()
    }

    /// Nothing queued and nothing being written (power off waits for this: PWR-17).
    pub fn idle(&self) -> bool {
        self.queued.get() == 0 && !self.running.get()
    }

    /// Carries out a write (the Storage task; at once in the simulator).
    pub async fn run(&self, job: Job) -> bool {
        // Decision 339: running (not idle) from the moment the job is taken until it is done, raw writes too, so a
        // `DATA_READ` and a restart wait for it (LINK-59, LINK-62)
        self.running.set(true);
        self.running_write.set(matches!(job, Job::Write(_)));
        let pic = matches!(job, Job::PicRow { .. });
        let ok = self.run_job(job).await;
        if pic {
            self.pic_hold.fetch_sub(1, Release);
        }
        self.running.set(false);
        ok
    }

    async fn run_job(&self, job: Job) -> bool {
        if let Job::Data(w) = job {
            // LINK-60: raw writes go whatever the layout (that is when Console needs them), not on a failed chip
            let ok = self.mounted.get() != Mounted::Failed && self.begun.get() && self.data_job(w).await.is_ok();
            self.write_err.set(self.write_err.get() || !ok);
            self.bump();
            return ok;
        }
        if let Job::DataBegin(from) = job {
            let ok = self.mounted.get() != Mounted::Failed && self.data_begin(from).await.is_ok();
            self.begun.set(ok);
            self.write_err.set(self.write_err.get() || !ok);
            self.bump();
            return ok;
        }
        if !self.ok() {
            self.saving.set(false);
            if matches!(job, Job::Ftx(_)) {
                self.ftx_log_lost_inc(); // rejected during an update or a chip failure
            }
            return false;
        }
        let ok = match job {
            Job::Write(w) => self.apply_async(w).await.is_ok(),
            Job::Op(op) => self.perform(op).await.is_ok(),
            Job::Save { crc, len, seed } => self.save_async(crc, len as usize, seed).await,
            Job::PagerNamesPurge => self.pager_purge_async().await,
            Job::Log(j) => {
                let c = self.clock();
                let (t, utc) = c.stamp(0);
                let mut r = logs::event_rec(&j, t, utc);
                self.events.append(&self.f, &mut r).await.is_ok()
            }
            Job::Msg { inbound, peer, text, id, to, ago_s } => {
                let c = self.clock();
                let (t, utc) = c.stamp(ago_s);
                let mut r = logs::msg_rec(inbound, &peer, &text, &id, &to, t, utc);
                match self.msgs.append(&self.f, &mut r).await {
                    Ok(seq) => {
                        self.set_gone(seq, false); // a slot a deleted one had
                        true
                    }
                    Err(_) => false,
                }
            }
            Job::MsgState { peer, text, state } => self.msg_state_async(peer, text, state).await.is_ok(),
            Job::MsgCloseOpen => self.close_open_messages_async().await.is_ok(),
            Job::Heard(j) => {
                let c = self.clock();
                let (t, utc) = c.stamp(0);
                let mut r = logs::heard_rec(&j, t, utc);
                match self.heard.append(&self.f, &mut r).await {
                    Ok(seq) => {
                        self.extra.row_stored(&logs::heard_call(&r), seq); // APRS-4.5: where its details are now
                        true
                    }
                    Err(_) => false,
                }
            }
            Job::Read { log, seq } => {
                let ring = if log { &self.events } else { &self.msgs };
                ring.mark(&self.f, seq, 10, 0).await.is_ok()
            }
            Job::MsgDelete { seq } => match self.msgs.by_seq(&self.f, seq) {
                Some(b) => {
                    let mut ok = true;
                    for (at, v) in logs::msg_delete_marks(&b) {
                        ok &= self.msgs.mark(&self.f, seq, at, v).await.is_ok();
                    }
                    ok
                }
                None => true, // the ring wrapped over it meanwhile
            },
            Job::Waypoint(w) => self.wps.add(&self.f, &w).await.unwrap_or(false),
            Job::DeleteWaypoint(w) => self.wps.delete(&self.f, &w).await.unwrap_or(false),
            Job::SetWaypoint(old, new) => self.wps.replace(&self.f, &old, &new).await.unwrap_or(false),
            Job::Contact(c) => self.contacts.put(&self.f, &c).await.unwrap_or(false),
            Job::DeleteContact(c) => self.contacts.delete(&self.f, c.as_bytes()).await.unwrap_or(false),
            Job::AprsSave => self.aprs_save(None).await.is_ok(),
            Job::Counts => self.write_counts().await.is_ok(),
            Job::Data(_) | Job::DataBegin(_) => false, // above
            Job::Pic(w) => {
                let ok = !matches!(w, DataWrite::Stamp) && self.data_job(w).await.is_ok();
                self.write_err.set(self.write_err.get() || !ok);
                ok
            }
            Job::PicRow { addr, i } => {
                let row = self.pic_row(i);
                self.f.program(addr, &row).await.is_ok()
            }
            Job::Ssb(w) => self.ssb_job(w).await.is_ok(),
            Job::Map(w) => self.map_job(w).await.is_ok(),
            Job::NameChunk { kind, idx, slot, len } => self.name_chunk_job(kind, idx, slot, len).await.is_ok(),
            Job::PicErase(slot) => {
                let mut ok = slot < ferrite_core::sstv::SLOTS;
                let a = ferrite_core::sstv::slot_addr(slot);
                let mut at = a;
                while ok && at < a + ferrite_core::sstv::SLOT_LEN {
                    ok = self.f.erase(at).await.is_ok();
                    at += SECTOR;
                }
                ok
            }
            Job::Ftx(j) => {
                let mut r = [0xFFu8; ftxlog::REC];
                ftxlog::write_job(&mut r, &j);
                if self.ftx.append(&self.f, &mut r).await.is_ok() {
                    true
                } else {
                    self.ftx_log_lost_inc();
                    false
                }
            }
            Job::BeaconLog(b) => self.beacon.append(&self.f, &b).await.is_ok(),
        };
        self.bump();
        ok
    }

    /// CHAN-36: the zone counts' write queued (once).
    fn queue_counts(&self) {
        if !self.counts_queued.get() && self.ok() {
            self.counts_queued.set(true);
            self.counts_at.set(None);
            if !self.submit(Job::Counts) {
                self.counts_queued.set(false);
                self.counts_at.set(Some(self.now_ms.get()));
            }
        }
    }

    fn submit(&self, j: Job) -> bool {
        if self.deferred.get() {
            self.push(j)
        } else {
            block(self.run(j))
        }
    }

    // ---- settings and slots ----

    /// The stored settings into `set` (left as they are when none are stored).
    pub fn load_settings(&self, set: &mut Settings) -> bool {
        if !self.ok() {
            return false;
        }
        // The pager is gone: its names' sector is erased once and then says so in its first bytes. Nothing else
        // marks it, so an erase the chip refused is simply tried again at the next start.
        if !self.pager_names_purged() {
            let _ = self.submit(Job::PagerNamesPurge);
        }
        self.with_record(&mut |r| {
            let mut n = 0u16;
            n.load(r);
            let mut sub = Limit { inner: r, left: n as u32 };
            set.mic_v2 = false; // VOX-15.1: a record from before 0.9.6 doesn't carry it
            set.load(&mut sub);
            sub.skip();
            set.mic_upgrade();
            set.ftx_upgrade();
            set.sanitize();
        })
    }

    /// Whether the pager names' sector already holds the purge's mark (its first 16 bytes).
    fn pager_names_purged(&self) -> bool {
        let mut b = [0u8; PURGED.len()];
        self.f.read(PAGER_NAMES.start, &mut b).is_ok() && b == PURGED
    }

    /// The stored slots into the App (after [`FlashStore::load_settings`] and `App::new`), and the save timer set
    /// to what is stored.
    pub fn restore(&self, app: &mut App) -> bool {
        // The slots' bytes are copied out first: restoring reads channels from this store.
        let mut buf = [0u8; STATE_MAX];
        let mut len = 0;
        let found = self.with_record(&mut |r| {
            let mut n = 0u16;
            n.load(r);
            let mut sub = Limit { inner: r, left: n as u32 };
            sub.skip();
            while len < STATE_MAX && r.take(&mut buf[len..len + 1]) {
                len += 1;
            }
        });
        if found {
            app.restore_state(&mut ferrite_app::persist::SliceSource(&buf[..len]), self);
        }
        // INBOX-3.1: the mail badge counts unread messages to us; the log keeps its own unread count.
        let mail = (0..self.messages()).filter(|&i| self.message(i).is_some_and(|m| m.inbound && m.state == MsgState::Unread)).count();
        app.set_inbox(mail as u16, (0..self.events.len()).filter(|&i| self.event(i).is_some_and(|e| e.unread)).count() as u16);
        self.mark_saved(app);
        found
    }

    fn with_record(&self, f: &mut dyn FnMut(&mut dyn Source)) -> bool {
        if !self.ok() {
            return false;
        }
        match settings::latest(&self.f) {
            Ok(Some(c)) => {
                f(&mut FlashSource { f: &self.f, at: c.at, end: c.at + c.len });
                true
            }
            _ => false,
        }
    }

    /// The save timer now agrees with the App: nothing to save.
    pub fn mark_saved(&self, app: &App) {
        let c = state_crc(app);
        self.saved.set(c);
        self.seen.set(c);
    }

    /// Call often (every UI loop): saves the settings and slots once they have stayed unchanged for
    /// [`SAVE_DELAY_MS`] since their last change. Returns true when it wrote (or queued the write).
    pub fn autosave(&self, now: u32, app: &App) -> bool {
        self.now_ms.set(now);
        self.flush_close_open();
        // CHAN-36: zone counts written once channel writes have been quiet for the save delay
        if self.counts_at.get().is_some_and(|t| now.wrapping_sub(t) >= SAVE_DELAY_MS) && !self.has_jobs() && !self.running.get() {
            self.queue_counts();
        }
        if self.aprs_changed.get().is_some_and(|t| now.wrapping_sub(t) >= SAVE_DELAY_MS) && self.ok() && self.submit(Job::AprsSave) {
            self.aprs_changed.set(None);
        }
        self.sat_prefs_due(Some(now));
        if self.checked_at.get().is_none_or(|t| now.wrapping_sub(t) >= SAVE_CHECK_MS) {
            self.checked_at.set(Some(now));
            let c = state_crc(app);
            if c != self.seen.get() {
                self.seen.set(c);
                self.changed_at.set(now);
            }
        }
        // HF-29: HF mode's VFOs and recent list are written on leaving it, never while tuning: nothing is
        // saved while its screen is open (power off still flushes).
        let in_hf = matches!(app.screen(), ferrite_app::screens::Screen::Hf(_));
        if !in_hf && self.seen.get() != self.saved.get() && now.wrapping_sub(self.changed_at.get()) >= SAVE_DELAY_MS {
            return self.save(app);
        }
        false
    }

    /// Saves now if anything changed since the last save (power off: PWR-17; empty battery: PWR-16).
    pub fn flush(&self, app: &App) -> bool {
        if self.counts_at.get().is_some() {
            self.queue_counts();
        }
        if self.aprs_changed.get().is_some() && self.ok() && self.submit(Job::AprsSave) {
            self.aprs_changed.set(None);
        }
        self.sat_prefs_due(None);
        let c = state_crc(app);
        self.seen.set(c);
        c != self.saved.get() && self.save(app)
    }

    /// PWR-17.1: the settings and slots as they are now aren't the last ones saved (a flush still has work: power-off
    /// and a restart wait while this holds, flushing again once a save already under way is done).
    pub fn unsaved(&self, app: &App) -> bool {
        self.ok() && state_crc(app) != self.saved.get()
    }

    /// Writes the settings and slots now (queues them on the radio). False while a save is still under way.
    pub fn save(&self, app: &App) -> bool {
        if !self.ok() || self.saving.get() {
            return false;
        }
        let len = {
            let mut buf = self.save_buf.borrow_mut();
            let mut sink = SliceSink { buf: &mut buf[..], len: 0, over: false };
            payload(app, &mut sink);
            if sink.over {
                return false;
            }
            sink.len
        };
        let set = app.settings();
        let seed = (self.first_boot() && set.setup_done).then(|| set.region().unwrap_or(Region::Other));
        self.saving.set(true);
        let ok = self.submit(Job::Save { crc: state_crc(app), len: len as u16, seed });
        if !ok {
            self.saving.set(false);
        }
        ok
    }

    // The save buffer's borrow is held across the flash writes on purpose: the only other borrow is
    // `FlashStore::save`'s, which returns before borrowing while `saving` is set (until this ends).
    #[allow(clippy::await_holding_refcell_ref)]
    async fn save_async(&self, crc: u32, len: usize, seed: Option<Region>) -> bool {
        // Straight from the save buffer, no second copy: the UI leaves it alone while `saving` is set
        // ([`FlashStore::save`] returns at once), so the borrow held across the writes is the only one.
        let ok = {
            let buf = self.save_buf.borrow();
            settings::save(&self.f, &buf[..len]).await.is_ok()
        };
        if ok {
            self.saved.set(crc);
            if let Some(r) = seed.filter(|_| self.first_boot()) {
                // After setup: the region's range presets, unless some are there already (the sample radio).
                if self.presets() == 0 {
                    for (k, p) in default_presets(r).enumerate() {
                        let _ = self.put_rec(preset_addr(k as u8), &preset_encode(&p)).await;
                    }
                }
                if r.has_weather() && self.count() == 0 {
                    let _ = self.seed_wx().await; // WX-1, at setup in the US and Canada
                }
                self.mounted.set(Mounted::Ok);
            }
        }
        self.saving.set(false);
        ok
    }

    /// Erases the pager names' sector and leaves [`PURGED`] at its start ([`Self::load_settings`]). False when the
    /// chip refused: the mark is not there, so the next start tries again.
    async fn pager_purge_async(&self) -> bool {
        for s in PAGER_NAMES.clone().step_by(SECTOR as usize) {
            if self.f.erase(s).await.is_err() {
                return false;
            }
        }
        self.f.program(PAGER_NAMES.start, &PURGED).await.is_ok()
    }

    // ---- reading ----

    pub(crate) fn read_ch(&self, num: u16) -> [u8; CH_LEN] {
        let mut b = [0xFFu8; CH_LEN];
        if num < MAX_CHANNELS && self.ok() {
            let _ = self.f.read(ch_addr(num), &mut b);
        }
        b
    }

    fn read_zone(&self, z: ZoneId) -> Option<(Name, ZoneCfg)> {
        if z >= MAX_ZONES || !self.ok() {
            return None;
        }
        let mut b = [0xFFu8; ZONE_LEN];
        self.f.read(zone_addr(z), &mut b).ok()?;
        zone_decode(&b)
    }

    fn read_preset(&self, k: u8) -> Option<RangePreset> {
        if !self.ok() {
            return None;
        }
        let mut b = [0xFFu8; 32];
        self.f.read(preset_addr(k), &mut b).ok()?;
        preset_decode(&b)
    }

    fn preset_slot(&self, i: u8) -> Option<u8> {
        (0..MAX_PRESETS).filter(|&k| self.read_preset(k).is_some()).nth(i as usize)
    }


    // ---- writing ----

    /// Writes a record (up to 64 bytes): programmed in place when its bytes are erased, else by rewriting its
    /// sector through the scratch sector.
    async fn put_rec(&self, addr: u32, rec: &[u8]) -> Result {
        if self.f.blank(addr, rec.len() as u32)? {
            return self.f.program_record(addr, rec).await;
        }
        self.splice(addr, Some(rec), rec.len() as u32).await
    }

    /// Erases `len` bytes of records.
    pub(crate) async fn clear(&self, addr: u32, len: u32) -> Result {
        if self.f.blank(addr, len)? {
            return Ok(());
        }
        self.splice(addr, None, len).await
    }

    pub(crate) async fn splice(&self, addr: u32, new: Option<&[u8]>, len: u32) -> Result {
        let sector = addr - addr % SECTOR;
        let off = addr - sector;
        // Decision 227: channel writes queued behind this one for the same sector go in the same rewrite.
        let mut more = [None; QUEUE];
        let n = if CHANNELS.contains(&sector) { self.take_merges(sector, &mut more)? } else { 0 };
        scratch::rewrite(&self.f, sector, &|o, piece| {
            for (i, b) in piece.iter_mut().enumerate() {
                let a = o + i as u32;
                if (off..off + len).contains(&a) {
                    *b = new.map_or(0xFF, |n| n[(a - off) as usize]);
                }
                for &(num, rec, _) in more[..n].iter().flatten() {
                    let at = ch_addr(num) - sector;
                    if (at..at + CH_LEN as u32).contains(&a) {
                        *b = rec.map_or(0xFF, |r: [u8; CH_LEN]| r[(a - at) as usize]);
                    }
                }
            }
        })
        .await?;
        for &(num, rec, old) in more[..n].iter().flatten() {
            self.note(num, old, rec.map_or(FREE, |r| key(&r)));
        }
        Ok(())
    }

    /// CHAN-35.1: the channels the queued writes add to `zone` less those they take out of it (a delete, a move to
    /// another zone), as their records stand on flash; `except`'s own write left out (the one asking).
    fn queued_net(&self, zone: ZoneId, except: u16) -> i32 {
        let (head, queued) = (self.head.get() as usize, self.queued.get() as usize);
        let jobs = self.jobs.borrow();
        let mut net = 0;
        for i in 0..queued {
            let (num, to) = match jobs[(head + i) % QUEUE] {
                Some(Job::Write(ChanWrite::Put { ch, from: None })) => (ch.num, ch.zone),
                Some(Job::Write(ChanWrite::Delete(num))) => (num, FREE),
                _ => continue,
            };
            if num == except || num >= MAX_CHANNELS {
                continue;
            }
            let was = self.key_of(num);
            if to == zone && was != zone {
                net += 1;
            } else if was == zone && to != zone {
                net -= 1;
            }
        }
        net
    }

    /// A range preset's header (`Op::Preset`) or a piece of its skip list (`Op::PresetSkips`, 12 at a time) written,
    /// with the ops for the same preset queued right behind it in the same sector rewrite (decision 227, as channel
    /// writes merge): a 48-frequency list from Console was 4 rewrites of the presets' sector, now 1 (black, Nov 19,
    /// 2026: 16 lists 12.9 s, 128 erases). The ops are read from the queue as the rewrite goes (only this task takes
    /// from the queue's head; new jobs join at its tail), then let go; only the header, worked out first (its CRC
    /// covers the skip count), is held meanwhile.
    async fn preset_rewrite(&self, first: Op) -> Result {
        let of = |op: &Op| match *op {
            Op::Preset(i, _) | Op::PresetSkips { preset: i, .. } => Some(i),
            _ => None,
        };
        let i = of(&first).ok_or(NorError)?;
        let k = self.preset_slot(i).ok_or(NorError)?;
        let head = self.head.get() as usize;
        let ops = |j: usize, jobs: &[Option<Job>; QUEUE]| match jobs[(head + j) % QUEUE] {
            Some(Job::Op(op)) if of(&op) == Some(i) => Some(op),
            _ => None,
        };
        // The run of ops for this preset behind it, and its header after them all
        let mut p = self.read_preset(k).ok_or(NorError)?;
        let mut m = 0;
        {
            let jobs = self.jobs.borrow();
            let mut step = |op: &Op| match *op {
                Op::Preset(_, q) => p = q,
                Op::PresetSkips { count, .. } => p.skips = count,
                _ => {}
            };
            step(&first);
            while m < self.queued.get() as usize {
                let Some(op) = ops(m, &jobs) else { break };
                step(&op);
                m += 1;
            }
        }
        let header = preset_encode(&p);
        let addr = preset_addr(k);
        let sector = addr - addr % SECTOR;
        let base = addr - sector;
        scratch::rewrite(&self.f, sector, &|o, piece| {
            let jobs = self.jobs.borrow();
            for (n, b) in piece.iter_mut().enumerate() {
                let a = o + n as u32;
                if !(base..base + PRESET_LEN as u32).contains(&a) {
                    continue;
                }
                let r = (a - base) as usize;
                if r < 32 {
                    *b = header[r];
                    continue;
                }
                let j = (r - 32) / 4;
                for op in core::iter::once(first).chain((0..m).filter_map(|x| ops(x, &jobs))) {
                    if let Op::PresetSkips { at, count, f, .. } = op {
                        if j >= at as usize && j < at as usize + f.len() && j < count as usize {
                            *b = f[j - at as usize].to_le_bytes()[(r - 32) % 4];
                        }
                    }
                }
            }
        })
        .await?;
        // The merged ops are done: let them go from the queue's head
        if m > 0 {
            let mut jobs = self.jobs.borrow_mut();
            for j in 0..m {
                jobs[(head + j) % QUEUE] = None;
            }
            drop(jobs);
            self.head.set(((head + m) % QUEUE) as u8);
            self.queued.set(self.queued.get() - m as u8);
        }
        Ok(())
    }

    /// Decision 227: takes the plain channel writes (a put that doesn't move a channel, or a delete) from the
    /// front of the queue that land in `sector`, as the records they would write, in queue order; it stops at the
    /// first job of another kind, so nothing is reordered past it. Writes to other sectors stay queued.
    fn take_merges(&self, sector: u32, out: &mut [Option<Merge>; QUEUE]) -> Result<usize> {
        let (head, queued) = (self.head.get() as usize, self.queued.get() as usize);
        let mut jobs = self.jobs.borrow_mut();
        let mut n = 0;
        let mut kept = [None; QUEUE];
        let mut k = 0;
        let mut i = 0;
        while i < queued {
            let job = jobs[(head + i) % QUEUE];
            let num = match job {
                Some(Job::Write(ChanWrite::Put { ch, from: None })) => ch.num,
                Some(Job::Write(ChanWrite::Delete(num) | ChanWrite::Pos { num, .. })) => num,
                _ => break,
            };
            if num < MAX_CHANNELS && ch_addr(num) - ch_addr(num) % SECTOR == sector {
                // the record as it stands: a merged one before it, or the flash's
                let cur = out[..n].iter().rev().flatten().find(|m| m.0 == num).map_or_else(|| self.raw_ch(num), |m| Ok(m.1.unwrap_or([0xFF; CH_LEN])))?;
                let old = key(&cur);
                // CHAN-35.1: a put that would take its zone past 256, counting the ones merged before it, isn't merged:
                // the run stops there, and it goes on its own (put_channel refuses it)
                if let Some(Job::Write(ChanWrite::Put { ch, .. })) = job {
                    let z = ch.zone;
                    if z != NO_ZONE && old != z {
                        let merged = out[..n].iter().flatten().filter(|m| m.2 != z && m.1.is_some_and(|r| key(&r) == z)).count() as i32
                            - out[..n].iter().flatten().filter(|m| m.2 == z && m.1.is_none_or(|r| key(&r) != z)).count() as i32;
                        if self.zone_len_of(z) as i32 + merged >= ferrite_app::chan::ZONE_CAP as i32 {
                            break;
                        }
                    }
                }
                let rec = match job {
                    Some(Job::Write(ChanWrite::Put { ch, .. })) => Some(ch_encode(&ch, &cur)),
                    // LINK-53: on the record as it stands after the writes merged before it; no channel: as it is
                    Some(Job::Write(ChanWrite::Pos { pos, .. })) => Some(pos_rec(&cur, pos).unwrap_or(cur)),
                    _ => None,
                };
                out[n] = Some((num, rec, old));
                n += 1;
            } else {
                kept[k] = job;
                k += 1;
            }
            i += 1;
        }
        // The rest, after the run looked at, stays in order behind the jobs kept.
        while i < queued {
            kept[k] = jobs[(head + i) % QUEUE];
            k += 1;
            i += 1;
        }
        if n > 0 {
            for (j, slot) in jobs.iter_mut().enumerate() {
                *slot = if j < k { kept[j] } else { None };
            }
            self.head.set(0);
            self.queued.set(k as u8);
        }
        Ok(n)
    }

    fn raw_ch(&self, num: u16) -> Result<[u8; CH_LEN]> {
        let mut b = [0xFFu8; CH_LEN];
        self.f.raw_read(ch_addr(num), &mut b)?;
        Ok(b)
    }

    /// A channel write from the app ([`App::pop_write`]).
    pub fn apply(&self, w: ChanWrite) -> bool {
        self.ok() && self.submit(Job::Write(w))
    }

    async fn apply_async(&self, w: ChanWrite) -> Result {
        match w {
            ChanWrite::Put { ch, from } => self.put_channel(ch, from).await,
            ChanWrite::PutPos { ch, pos } => self.put_channel_pos(ch, pos).await,
            ChanWrite::Pos { num, pos } => self.set_pos(num, pos).await,
            ChanWrite::Delete(n) => self.delete(n).await,
            ChanWrite::DeleteZone(z) => self.delete_zone(z).await,
            ChanWrite::EraseAll => self.erase_channels().await,
        }
    }

    async fn put_channel(&self, ch: Channel, from: Option<u16>) -> Result {
        if ch.num >= MAX_CHANNELS {
            return Err(NorError);
        }
        // What the UI doesn't model comes along from the record it replaces, or the one it moves from.
        let from = from.filter(|&f| f != ch.num && f < MAX_CHANNELS);
        // CHAN-35: never a 257th channel in a zone (a renumber within it adds none)
        if !self.room(ch.zone, ch.num) && from.is_none_or(|f| self.key_of(f) != ch.zone) {
            return Err(NorError);
        }
        let here = self.raw_ch(ch.num)?;
        let old = match from {
            Some(f) if !ch_valid(&here) => self.raw_ch(f)?,
            _ => here,
        };
        self.write_ch(ch.num, &ch_encode(&ch, &old)).await?;
        if let Some(f) = from {
            self.delete(f).await?;
        }
        Ok(())
    }

    /// A channel with its position set or cleared (CHAN-2; the terminal's `ch N pos=`).
    async fn put_channel_pos(&self, ch: Channel, pos: Option<Pos>) -> Result {
        if ch.num >= MAX_CHANNELS {
            return Err(NorError);
        }
        let rec = ch_encode(&ch, &self.raw_ch(ch.num)?);
        let rec = match pos {
            Some(p) => ch_with_position(&rec, p),
            None => ch_without_position(&rec),
        };
        self.write_ch(ch.num, &rec).await
    }

    /// LINK-53: the position of the channel stored at `num` set or cleared, its other fields as they are; none
    /// there, nothing.
    async fn set_pos(&self, num: u16, pos: Option<Pos>) -> Result {
        if num >= MAX_CHANNELS {
            return Err(NorError);
        }
        match pos_rec(&self.raw_ch(num)?, pos) {
            Some(rec) => self.write_ch(num, &rec).await,
            None => Ok(()),
        }
    }

    async fn write_ch(&self, num: u16, rec: &[u8; CH_LEN]) -> Result {
        let was = self.raw_ch(num)?;
        if *rec != was {
            self.put_rec(ch_addr(num), rec).await?;
        }
        self.note(num, key(&was), key(rec));
        Ok(())
    }

    async fn delete(&self, num: u16) -> Result {
        if num >= MAX_CHANNELS {
            return Err(NorError);
        }
        let was = key(&self.raw_ch(num)?);
        self.clear(ch_addr(num), CH_LEN as u32).await?;
        self.note(num, was, FREE);
        Ok(())
    }

    /// Writes a channel and sets its position (the simulator's sample).
    pub fn put_with_position(&self, ch: Channel, pos: Option<Pos>) -> bool {
        let ok = block(async {
            let here = self.raw_ch(ch.num)?;
            let mut rec = ch_encode(&ch, &here);
            if let Some(p) = pos {
                rec = ch_with_position(&rec, p);
            }
            self.write_ch(ch.num, &rec).await
        })
        .is_ok();
        self.bump();
        ok
    }

    async fn erase_channels(&self) -> Result {
        for s in CHANNELS.step_by(SECTOR as usize) {
            if !self.f.blank(s, SECTOR)? {
                self.f.erase_blanked(s).await?;
            }
        }
        self.channels_gone();
        // every zone record's count to 0, a sector at a time (not a rewrite per zone)
        for s in ZONES.step_by(SECTOR as usize) {
            if !self.f.blank(s, SECTOR)? {
                self.patch_counts(s, &|_| Some(0)).await?;
            }
        }
        self.dirty.set([0; DIRTY_WORDS]);
        Ok(())
    }

    /// No channel is stored any more (an erase, a reset): the totals, the counts in RAM and the lists follow.
    fn channels_gone(&self) {
        self.count.set(0);
        self.loose.set(0);
        self.zcache.set([(FREE, 0); ZCACHE]);
        self.at_all.set(At::NONE);
        self.at_zone.set(At::NONE);
        for l in self.lists.borrow_mut().iter_mut() {
            *l = Members::empty(l.zone);
        }
        self.bump();
        self.cver.set(self.cver.get().wrapping_add(1));
    }

    /// Rewrites the zone sector at `sector` once, giving each zone record in it the count `count_for` names (None:
    /// left as it is). Records are 32 bytes, so none crosses a rewrite's 256-byte piece.
    async fn patch_counts(&self, sector: u32, count_for: &dyn Fn(ZoneId) -> Option<u16>) -> Result {
        let first = ((sector - ZONES.start) / SECTOR * ZONES_PER_SECTOR) as ZoneId;
        scratch::rewrite(&self.f, sector, &|off, piece| {
            for r in (0..piece.len()).step_by(ZONE_LEN) {
                let k = (off + r as u32) / ZONE_LEN as u32;
                let Ok(rec) = <&mut [u8; ZONE_LEN]>::try_from(&mut piece[r..r + ZONE_LEN]) else { continue };
                if k >= ZONES_PER_SECTOR || zone_decode(rec).is_none() {
                    continue;
                }
                if let Some(n) = count_for(first + k as ZoneId) {
                    set_zone_count(rec, n);
                }
            }
        })
        .await
    }

    /// CHAN-36: the zones waiting for their count get it written, a sector at a time: up to [`ZCACHE`] of a
    /// sector's zones counted (those not counted in RAM by a pass), then one rewrite; a zone changed meanwhile
    /// stays marked for the next time.
    async fn write_counts(&self) -> Result {
        while let Some(z) = self.first_dirty() {
            let sector = zone_addr(z) - zone_addr(z) % SECTOR;
            let first = ((sector - ZONES.start) / SECTOR * ZONES_PER_SECTOR) as ZoneId;
            let last = (first + ZONES_PER_SECTOR as ZoneId).min(MAX_ZONES);
            // Up to ZCACHE of the sector's zones counted: from RAM or a list where known, the rest by one pass
            // between them (CHAN-36.1)
            let (mut took, mut pass, mut np) = (0, [FREE; ZCACHE], 0);
            for k in first..last {
                if self.dirty(k) && took < ZCACHE {
                    match self.known_len(k) {
                        Some(n) => self.cache_count(k, n),
                        None => {
                            pass[np] = k;
                            np += 1;
                        }
                    }
                    took += 1;
                }
            }
            if np > 0 {
                let counts = self.tally_many(&pass);
                for (k, n) in pass.iter().zip(counts).take(np) {
                    self.cache_count(*k, n);
                }
            }
            let snap = self.zcache.get();
            let pick = |k: ZoneId| if self.dirty(k) { snap.iter().find(|e| e.0 == k).map(|e| e.1) } else { None };
            if (first..last).all(|k| pick(k).is_none_or(|n| self.stored_count(k) == Some(n))) {
                // nothing to change in this sector (a count back where it was)
            } else {
                self.patch_counts(sector, &pick).await?;
            }
            for k in first..last {
                if let Some(n) = pick(k) {
                    // still the count written: done (one changed meanwhile stays marked)
                    if self.zcache.get().iter().any(|e| e.0 == k && e.1 == n) {
                        self.set_dirty(k, false);
                    }
                }
            }
        }
        self.counts_queued.set(false);
        Ok(())
    }

    /// The reset (BOOT-14, [`Op::Wipe`]): every record area erased but the settings (the App saves its defaults)
    /// and never the SSB patch or calibration; then a first boot again, so setup's save seeds presets and the WX
    /// zone as on a new radio.
    async fn wipe(&self) -> Result {
        self.zones.set(0);
        for r in [CHANNELS, ZONES, PRESETS, APRS, EVENT_LOG, TRIMS, WAYPOINTS, CONTACTS, HEARD, MESSAGES, SATELLITES, PAGER_NAMES, FTX_QSO, FTX_LOG, BEACON_LOG, NAME_POOL, FONTS, NAME_MARK] {
            for s in r.step_by(SECTOR as usize) {
                if !self.f.blank(s, SECTOR)? {
                    self.f.erase_blanked(s).await?;
                }
            }
        }
        self.events.forget();
        self.msgs.forget();
        self.msgs_gone.set([0; MSGS_GONE_WORDS]);
        self.heard.forget();
        self.ftx.forget();
        self.beacon.forget();
        self.ftx_qso.clear_index();
        self.wps.forget();
        self.contacts.0.forget();
        self.sats.held.set(0);
        self.sats.info.set(None);
        self.sats.prefs.set(None);
        self.sats.pending.set(None);
        self.aprs.set(AprsCfg::DEFAULT);
        self.aprs_changed.set(None);
        self.draft.set(Draft::default());
        self.channels_gone();
        self.dirty.set([0; DIRTY_WORDS]);
        self.mounted.set(Mounted::FirstBoot);
        Ok(())
    }

    /// WX-1: in the US and Canada, the seven weather channels (162.400-162.550 MHz, receive only, wide FM) as a
    /// "Weather" zone on channels 991-997 (records 990-996), out of the way of your own numbering (decision 73);
    /// a number already in use is left alone.
    async fn seed_wx(&self) -> Result {
        let z = self.zones.get();
        self.new_zone(b"Weather", &ZoneCfg { shown: true, dwell: 255, ..ZoneCfg::default() }).await?;
        let cfg = ferrite_app::slot::SlotCfg { mode: 0, narrow: false, step: ferrite_app::slot::BANDS[4].step, ..ferrite_app::slot::DEFAULT_CFG };
        for k in 0..7u16 {
            let num = WX_FIRST + k;
            if self.key_of(num) != FREE {
                continue;
            }
            let rec = {
                let mut c = ferrite_app::chan::channel(num, z, mhz(162) + 40_000 + k as Freq10 * 2_500, "", cfg);
                c.set_name(&[b'W', b'X', b'1' + k as u8]);
                c.flags |= ferrite_app::chan::FLAG_RX_ONLY;
                ch_encode(&c, &[0xFF; CH_LEN])
            };
            self.write_ch(num, &rec).await?;
        }
        Ok(())
    }

    /// CHAN-12: the zone's channels go to no zone (they stay in All); the last zone's record goes, an earlier
    /// one stays as an empty zone (zone numbers don't move).
    async fn delete_zone(&self, z: ZoneId) -> Result {
        for num in 0..MAX_CHANNELS {
            let Some(b) = self.member(z, num) else { continue };
            if let Some(mut c) = ch_decode(num, &b) {
                c.zone = NO_ZONE;
                self.write_ch(num, &ch_encode(&c, &b)).await?;
            }
        }
        if z + 1 == self.zones.get() {
            self.clear(zone_addr(z), ZONE_LEN as u32).await?;
            self.zones.set(z);
            self.set_dirty(z, false);
            self.orphans.set(true); // CHAN-36.1: its channels may still name it
        } else if let Some((name, cfg)) = self.read_zone(z) {
            self.write_zone(z, name.as_bytes(), &cfg).await?; // its count, 0 now
        }
        Ok(())
    }

    /// A zone record written with its channel count as it is now (CHAN-36), so it waits for no count write.
    async fn write_zone(&self, z: ZoneId, name: &[u8], cfg: &ZoneCfg) -> Result {
        // CHAN-36.1: a new zone holds no channel unless some channel names a zone past the last
        let n = if z < self.zones.get() {
            self.zone_len_of(z)
        } else if self.orphans.get() {
            self.tally(z)
        } else {
            0
        };
        self.put_rec(zone_addr(z), &zone_encode(name, cfg, n)).await?;
        if self.zcache.get().iter().any(|e| e.0 == z && e.1 == n) || !self.dirty(z) {
            self.set_dirty(z, false);
        }
        Ok(())
    }

    async fn new_zone(&self, name: &[u8], cfg: &ZoneCfg) -> Result {
        let z = self.zones.get();
        if z >= MAX_ZONES {
            return Err(NorError);
        }
        self.write_zone(z, name, cfg).await?;
        self.zones.set(z + 1);
        Ok(())
    }

    /// Adds a zone (the simulator's sample).
    pub fn add_zone(&self, name: &[u8], cfg: &ZoneCfg) -> bool {
        let ok = block(self.new_zone(name, cfg)).is_ok();
        self.bump();
        ok
    }

    async fn new_preset(&self, p: &RangePreset) -> Result {
        match (0..MAX_PRESETS).find(|&k| self.read_preset(k).is_none()) {
            Some(k) => self.put_rec(preset_addr(k), &preset_encode(p)).await,
            None => Err(NorError),
        }
    }

    /// Adds a range preset (the simulator's sample).
    pub fn add_preset(&self, p: &RangePreset) -> bool {
        let ok = block(self.new_preset(p)).is_ok();
        self.bump();
        ok
    }

    // ---- requests from the screens ----

    /// Whether `op` can go ahead now (None: not a store record, the extra records answer it).
    fn accepts(&self, op: &Op) -> Option<bool> {
        let exists = |n: u16| n < MAX_CHANNELS && ch_valid(&self.read_ch(n));
        Some(match *op {
            Op::DeleteChannel(n) | Op::Skip(n, _) | Op::Hide(n, _) => exists(n),
            Op::Move(n, z) => exists(n) && self.room(z, n), // CHAN-35
            Op::Renumber(n, to) => to < MAX_CHANNELS && !exists(to) && exists(n),
            Op::NewZone => self.zones.get() < MAX_ZONES,
            Op::DeleteZone(z) | Op::Zone(z, _) | Op::RenameZone(z, _) => z < self.zones.get(),
            Op::Preset(i, _) | Op::DeletePreset(i) | Op::PresetSkips { preset: i, .. } => self.preset_slot(i).is_some(),
            Op::NewPreset => self.presets() < MAX_PRESETS,
            // The next one is created: a zone up to the last, a preset while there is room.
            Op::PutZone(z, ..) => z < MAX_ZONES && z <= self.zones.get(),
            Op::PutPreset(i, _) => self.preset_slot(i).is_some() || (i == self.presets() && self.presets() < MAX_PRESETS),
            Op::Dtmf(i, _) | Op::DtmfName(i, _) => i < DTMF_MEMS,
            Op::AcarsOwn(_) => true,
            // FT8 QSO log: a finished or unfinished exchange. Not a satellite op; RadioData drops it.
            Op::PutFtxQso(_) | Op::ClearFtxQsos | Op::AppendFtxQso(_) => true,
            Op::Wipe | Op::ReadAll | Op::ClearLog | Op::MessagesReadAll | Op::MessagesReadFrom(_) | Op::ClearMessages | Op::ClearHeard | Op::AcceptCal | Op::ClearBeaconLog => true,
            Op::Quick(i, _) => (i as usize) < ferrite_app::words::QUICK,
            _ => return self.sat_accepts(op),
        })
    }

    async fn perform(&self, op: Op) -> Result {
        let edit = async |num: u16, f: &dyn Fn(&mut Channel)| -> Result {
            let b = self.raw_ch(num)?;
            let mut c = ch_decode(num, &b).ok_or(NorError)?;
            f(&mut c);
            self.write_ch(num, &ch_encode(&c, &b)).await
        };
        match op {
            Op::DeleteChannel(n) => self.delete(n).await,
            Op::Wipe => self.wipe().await,
            Op::AcceptCal => {
                if self.accept_cal().await { Ok(()) } else { Err(NorError) }
            }
            Op::Skip(n, on) => edit(n, &|c| c.flags = if on { c.flags | ferrite_app::chan::FLAG_SKIP } else { c.flags & !ferrite_app::chan::FLAG_SKIP }).await,
            Op::Hide(n, on) => edit(n, &|c| c.flags = if on { c.flags | ferrite_app::chan::FLAG_HIDDEN } else { c.flags & !ferrite_app::chan::FLAG_HIDDEN }).await,
            Op::Move(n, z) if !self.room(z, n) => Err(NorError),
            Op::Move(n, z) => edit(n, &|c| c.zone = z).await,
            Op::Renumber(n, to) => {
                if ch_valid(&self.raw_ch(to)?) {
                    return Err(NorError);
                }
                let mut c = ch_decode(n, &self.raw_ch(n)?).ok_or(NorError)?;
                c.num = to;
                self.put_channel(c, Some(n)).await
            }
            Op::NewZone => {
                let mut name = Buf::<16>::new();
                zone_name(&mut name, self.zones.get());
                self.new_zone(name.as_bytes(), &NEW_ZONE).await
            }
            Op::DeleteZone(z) => self.delete_zone(z).await,
            Op::Zone(z, cfg) => {
                let name = self.read_zone(z).map_or_else(Name::new, |x| x.0);
                self.write_zone(z, name.as_bytes(), &cfg).await
            }
            Op::RenameZone(z, name) => {
                let cfg = self.read_zone(z).map_or(NEW_ZONE, |x| x.1);
                self.write_zone(z, name.as_bytes(), &cfg).await
            }
            Op::Preset(..) => self.preset_rewrite(op).await,
            Op::NewPreset => {
                self.new_preset(&RangePreset { name: Buf::from(b"New range"), start: mhz(144), end: mhz(148), step: 10, mode: 0, narrow: true, skips: 0, resume: 0 })
                    .await
            }
            Op::DeletePreset(i) => match self.preset_slot(i) {
                Some(k) => self.clear(preset_addr(k), PRESET_LEN as u32).await,
                None => Err(NorError),
            },
            Op::PutZone(z, name, cfg) if z == self.zones.get() => self.new_zone(name.as_bytes(), &cfg).await,
            Op::PutZone(z, name, cfg) => self.write_zone(z, name.as_bytes(), &cfg).await,
            Op::PutPreset(i, p) => match self.preset_slot(i) {
                Some(k) => {
                    let skips = self.read_preset(k).map_or(0, |o| o.skips);
                    self.put_rec(preset_addr(k), &preset_encode(&RangePreset { skips, ..p })).await
                }
                None => self.new_preset(&RangePreset { skips: 0, ..p }).await,
            },
            // LINK-58: the skip list lives in the preset's own record, after its 32 bytes, so it stays with the preset
            // whatever its index becomes; the record is rewritten whole, once per op
            Op::PresetSkips { .. } => self.preset_rewrite(op).await,
            Op::Dtmf(i, Some(m)) => self.put_rec(dtmf_addr(i), &dtmf_encode(&m)).await,
            Op::Dtmf(i, None) => {
                self.clear(dtmf_addr(i), DTMF_LEN as u32).await?;
                self.clear(dtmf_name_addr(i), DTMF_NAME_LEN as u32).await
            }
            Op::DtmfName(i, n) if n.is_empty() => self.clear(dtmf_name_addr(i), DTMF_NAME_LEN as u32).await,
            Op::DtmfName(i, n) => self.put_rec(dtmf_name_addr(i), &dtmf_name_encode(n.as_bytes())).await,
            // ACARS-3.2: into the erased record by programming; a change rewrites the sector (one erase)
            Op::AcarsOwn(own) if own == [0; ferrite_app::acars::OWN] => self.clear(acars_own_addr(), ACARS_OWN_LEN as u32).await,
            Op::AcarsOwn(own) => self.put_rec(acars_own_addr(), &acars_own_encode(&own)).await,
            Op::ReadAll => {
                for i in 0..self.events.len() {
                    if let Some(seq) = self.events.seq(i) {
                        self.events.mark(&self.f, seq, 10, 0).await?;
                    }
                }
                Ok(())
            }
            Op::ClearLog => self.events.clear(&self.f).await,
            Op::ClearHeard => self.heard.clear(&self.f).await, // APRS-4: the stored rows too
            // APRS-46, INBOX-7.1: each unread message to us read, and its log entry (among the last 64) with it.
            Op::MessagesReadAll => {
                self.messages_read(None).await?;
                Ok(())
            }
            Op::MessagesReadFrom(from) => self.messages_read(Some(from.as_bytes())).await, // LINK-52.1
            Op::ClearMessages => {
                self.msgs_gone.set([0; MSGS_GONE_WORDS]);
                self.msgs.clear(&self.f).await
            }
            Op::Quick(i, t) => self.aprs_save(Some((i, t))).await,
            Op::PutSat(_) | Op::DeleteSat(_) | Op::ClearSats | Op::SatInfo(_) | Op::SatPrefs(..) => self.sat_perform(op).await,
            Op::PutFtxQso(q) => self.ftx_qso.upsert(&self.f, &q).await,
            Op::ClearFtxQsos => self.ftx_qso.wipe(&self.f).await,
            Op::AppendFtxQso(q) => self.ftx_qso.append(&self.f, &q).await,
            Op::ClearBeaconLog => {
                for s in BEACON_LOG.step_by(SECTOR as usize) {
                    if !self.f.blank(s, SECTOR)? {
                        self.f.erase_blanked(s).await?;
                    }
                }
                self.beacon.forget();
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl<N: Nor, D: Data> FlashStore<N, D> {
    // ---- the event log, messages, waypoints and APRS settings ([`crate::logs`]) ----

    /// FR-10/T7: whether the store's cached view has a UTC clock (`heard_rows` ages are real).
    pub fn utc_known(&self) -> bool {
        self.utc_ms.get().is_some()
    }

    /// FR-10/T7: derive the store's clock view from the App's one UTC clock at its current monotonic tick.
    /// Returns true on the first `None -> Some` UTC transition so callers can refresh restored heard ages.
    pub fn sync_clock(&self, app: &App) -> bool {
        let tick = app.now_tick();
        self.observe_clock(app.utc_at(tick), tick)
    }

    /// FR-10/T7: cache the latest derived UTC view (`None`: no clock yet) and the monotonic 2000 Hz tick it
    /// was taken at. This is only a view: the App's `UtcClock` remains the single UTC clock. Bumps the list
    /// version when UTC availability changes or when UTC jumps away from the tick-implied advance (a manual
    /// setting, a GPS correction), never per pass/ticks/seconds. Returns true on `None -> Some`.
    pub fn observe_clock(&self, utc_ms: Option<u64>, tick: u64) -> bool {
        let prev = self.utc_ms.get();
        let prev_tick = self.view_tick.get();
        let was = prev.is_some();
        let now = utc_ms.is_some();
        let dt_ms = tick.saturating_sub(prev_tick) / ferrite_core::utc::TICKS_PER_MS;
        let jumped = match (prev, utc_ms) {
            (Some(a), Some(b)) => {
                let expected = i128::from(a) + i128::from(dt_ms);
                (i128::from(b) - expected).abs() > 1_000
            }
            _ => false,
        };
        self.utc_ms.set(utc_ms);
        self.view_tick.set(tick);
        if was != now || jumped {
            self.bump();
        }
        !was && now
    }

    /// What records' ages and new stamps are reckoned from, at the latest view tick (INBOX-6.1). With UTC
    /// known, `now` is the derived UTC seconds and `utc` is true; otherwise both timestamps use this
    /// power-on's boot timeline `boot0 + u64 uptime` (no 49.7-day ms wrap), marked non-UTC.
    fn clock(&self) -> logs::Clock {
        let uptime_s = self.view_tick.get() / (ferrite_core::utc::TICKS_PER_MS * 1000);
        let boot_now = (u64::from(self.boot0.get()) + uptime_s) as u32;
        match self.utc_ms.get() {
            Some(ms) => logs::Clock { now: (ms / 1000) as u32, utc: true, boot_now },
            None => logs::Clock { now: boot_now, utc: false, boot_now },
        }
    }

    /// An event for the log (INBOX-6): a decoder's, an alert, a message. On the radio it is queued and stamped
    /// when written; at once (the simulator, the tests) its `ago_s` dates it back from now (the sample's).
    pub fn log(&self, e: &Event) -> bool {
        let j = logs::event_job(e);
        if !self.ok() {
            return false;
        }
        if self.deferred.get() {
            return self.submit(Job::Log(j));
        }
        let c = self.clock();
        let (t, utc) = c.stamp(e.ago_s);
        let mut r = logs::event_rec(&j, t, utc);
        let ok = block(self.events.append(&self.f, &mut r)).is_ok();
        self.bump();
        ok
    }

    /// APRS-4: a heard station's row, queued for the Storage task (which stamps it). When to write one is the
    /// APRS task's (`AprsLive`'s row rule).
    pub fn heard_row(&self, s: &Station) -> bool {
        self.ok() && self.submit(Job::Heard(logs::heard_job(s)))
    }

    /// APRS-4: the stored heard list at power-on: the newest row of each station, newest first, at most `max`
    /// stations, each with its age (INBOX-6.1: [`AGO_UNKNOWN`] when not real).
    pub fn heard_rows(&self, max: usize, f: &mut dyn FnMut(Station, u32)) {
        let mut seen = [0u32; 64];
        let mut n = 0;
        let c = self.clock();
        for i in 0..self.heard.len() {
            if n >= max.min(seen.len()) {
                break;
            }
            let (Some(b), Some(seq)) = (self.heard.read(&self.f, i), self.heard.seq(i)) else { continue };
            let s = logs::heard_decode(&b, self.heard.ago(&b, c));
            let key = s.call.as_bytes().iter().fold(0x811C_9DC5u32, |h, &x| (h ^ x as u32).wrapping_mul(0x0100_0193));
            if s.call.is_empty() || seen[..n].contains(&key) {
                continue;
            }
            seen[n] = key;
            n += 1;
            f(s, seq);
        }
    }

    /// The heard rows stored (the build report, tests).
    pub fn heard_stored(&self) -> u16 {
        self.heard.len()
    }

    /// Submits one FTX log job payload (`ftxlog::JOB` bytes) for writing: queued on the radio, written at once in
    /// the simulator and the tests. True when accepted (queued, or written at once); false when the queue is full,
    /// in which case nothing is counted (`ftx_log_lost_inc` is the caller's call). An append that fails when
    /// written at once is counted lost in [`FlashStore::run_job`], which is why true is returned there.
    pub fn ftx_log_submit(&self, job: [u8; ftxlog::JOB]) -> bool {
        if self.deferred.get() {
            self.push(Job::Ftx(job))
        } else {
            let _ = block(self.run(Job::Ftx(job)));
            true
        }
    }

    /// Appends one 64-bit beacon history record: queued on the radio, written at once in the simulator and the
    /// tests. False only when the queue is full.
    pub fn beacon_log_submit(&self, rec: u64) -> bool {
        let b = rec.to_le_bytes();
        if self.deferred.get() {
            self.push(Job::BeaconLog(b))
        } else {
            let ok = block(self.beacon.append(&self.f, &b)).is_ok();
            self.bump();
            ok
        }
    }

    /// Counts one FTX log record as lost (the queue refused it, or it never reached the store).
    pub fn ftx_log_lost_inc(&self) {
        self.ftx_lost.set(self.ftx_lost.get().wrapping_add(1));
    }

    /// FTX log records lost since power-on.
    pub fn ftx_log_lost(&self) -> u32 {
        self.ftx_lost.get()
    }

    /// An APRS message: for us (`inbound`, unread) or ours (pending, the APRS task tries it); `ago_s` dates it
    /// back from now (the simulator's sample).
    /// APRS-13.8: ours keeps the number the APRS task gives it next (it is saved just before the task takes it),
    /// in the same write: no write more per message.
    pub fn message_in(&self, inbound: bool, peer: &[u8], text: &[u8], ago_s: u32) -> bool {
        let mut id = Buf::new();
        let num = self.extra.next_msg_id().filter(|_| !inbound);
        if let Some(n) = num {
            if n >= 10 {
                id.push(&[b'0' + n / 10]);
            }
            id.push(&[b'0' + n % 10]);
        }
        let ok = self.ok() && self.submit(Job::Msg { inbound, peer: Buf::from(peer), text: Buf::from(text), id, to: Buf::new(), ago_s });
        // APRS-13.8: the number is used as soon as its message is accepted (written or queued), so an APRS soft
        // restart before a queued write runs still continues from it; a failed write leaves a gap, never a repeat.
        if ok {
            if let Some(n) = num {
                self.last_out.set(Some(n));
            }
        }
        ok
    }

    /// APRS-13.8: the number of our newest message that has one: as found at mount, or advanced by each outgoing
    /// message since (deleted ones count: their number was used). None: none stored.
    pub fn last_sent_id(&self) -> Option<u8> {
        self.last_out.get()
    }

    /// APRS-13.5: our messages left Pending/Retrying end as Failed, as at power-on. The APRS task's RAM queue is
    /// dropped on a soft restart, so a message it was trying would otherwise stay open with Resend refused. On
    /// the radio this queues a job for the Storage task; at once in the simulator and the tests.
    pub fn fail_open_messages(&self) -> bool {
        if !self.ok() {
            return false;
        }
        if !self.deferred.get() {
            self.close_open_due.set(false);
            return block(self.run(Job::MsgCloseOpen));
        }
        if self.close_open_due.get() {
            return false; // already waiting for queue room; autosave retries
        }
        if self.enqueue(Job::MsgCloseOpen) {
            true
        } else {
            self.close_open_due.set(true);
            false
        }
    }

    /// A message to us with its sender's message number `id` (empty: none), kept for APRS-32's check after a power
    /// cycle ([`FlashStore::message_heard`]).
    /// `to`: the addressee it was sent to, as heard (APRS-6.5).
    pub fn message_to_us(&self, peer: &[u8], text: &[u8], id: &[u8], to: &[u8]) -> bool {
        self.ok() && self.submit(Job::Msg { inbound: true, peer: Buf::from(peer), text: Buf::from(text), id: Buf::from(id), to: Buf::from(to), ago_s: 0 })
    }

    /// APRS-32: the message to us from `peer` numbered `id` with `text` is among the newest [`HEARD_CHECK`] stored
    /// (a sender's retry heard again after a power cycle, which the APRS task's RAM table has forgotten). False
    /// without a number: those are told apart in RAM only.
    pub fn message_heard(&self, peer: &[u8], id: &[u8], text: &[u8]) -> bool {
        let (peer, id, text) = (Buf::from(peer), Buf::from(id), Buf::from(text));
        !id.is_empty() && (0..self.msgs.len().min(HEARD_CHECK)).any(|i| self.msgs.read(&self.f, i).is_some_and(|b| logs::msg_same(&b, &peer, &id, &text)))
    }

    /// A waypoint (the simulator's sample; the link's `WAYPOINT` later, GPS-13).
    pub fn add_waypoint(&self, w: &Waypoint) -> bool {
        self.ok() && self.wps.len() < logs::WP_MAX && self.submit(Job::Waypoint(*w))
    }

    /// Our message to `peer` with `text` moved on (the APRS task: tried again, acked, failed).
    /// APRS-46.1: whether message slot `seq` was deleted.
    fn gone(&self, seq: u32) -> bool {
        let k = (seq % self.msgs.cap()) as usize;
        self.msgs_gone.get()[k / 32] & 1 << (k % 32) != 0
    }

    fn set_gone(&self, seq: u32, on: bool) {
        let k = (seq % self.msgs.cap()) as usize;
        let mut g = self.msgs_gone.get();
        if on {
            g[k / 32] |= 1 << (k % 32);
        } else {
            g[k / 32] &= !(1 << (k % 32));
        }
        self.msgs_gone.set(g);
    }

    /// APRS-46, LINK-52.1, INBOX-7.1: each unread message to us (from this station, any case, when given) read, and
    /// its log entry (among the last 64) with it.
    async fn messages_read(&self, from: Option<&[u8]>) -> Result {
        for i in 0..self.messages() {
            let Some(m) = self.message(i).filter(|m| m.inbound && m.state == MsgState::Unread && from.is_none_or(|f| m.peer.as_bytes().eq_ignore_ascii_case(f))) else { continue };
            if let Some(seq) = self.msg_seq(i) {
                self.msgs.mark(&self.f, seq, 10, 0).await?;
            }
            let entry = (0..self.events.len().min(64)).find(|&j| {
                self.event(j).is_some_and(|e| e.unread && e.src == Src::Aprs && e.name.as_bytes() == m.peer.as_bytes() && e.text.as_bytes() == m.text.as_bytes())
            });
            if let Some(seq) = entry.and_then(|j| self.events.seq(j)) {
                self.events.mark(&self.f, seq, 10, 0).await?;
            }
        }
        Ok(())
    }

    /// Message `i` as the list counts them (newest first, deleted ones skipped): its seq.
    fn msg_seq(&self, i: u16) -> Option<u32> {
        (0..self.msgs.len()).filter_map(|j| self.msgs.seq(j)).filter(|&s| !self.gone(s)).nth(i as usize)
    }

    pub fn message_state(&self, peer: &[u8], text: &[u8], state: MsgState) -> bool {
        self.ok() && self.submit(Job::MsgState { peer: Buf::from(peer), text: Buf::from(text), state })
    }

    async fn msg_state_async(&self, peer: Buf<10>, text: Buf<67>, state: MsgState) -> Result {
        let Some((at, v)) = logs::msg_state_byte(state) else { return Ok(()) };
        for i in 0..self.msgs.len() {
            if let (Some(seq), Some(b)) = (self.msgs.seq(i), self.msgs.read(&self.f, i)) {
                if logs::msg_open(&b, &peer, &text) {
                    return self.msgs.mark(&self.f, seq, at, v).await;
                }
            }
        }
        Ok(())
    }

    /// APRS-13.5: every message of ours still open (Pending/Retrying) marked Failed: boot mount and the APRS
    /// soft restart share this pass. One record's failure stops the pass, as at mount.
    async fn close_open_messages_async(&self) -> Result {
        let Some((at, v)) = logs::msg_state_byte(MsgState::Failed) else { return Ok(()) };
        for i in 0..self.msgs.len() {
            if let (Some(seq), Some(b)) = (self.msgs.seq(i), self.msgs.read(&self.f, i)) {
                if logs::msg_is_open(&b) {
                    self.msgs.mark(&self.f, seq, at, v).await?;
                }
            }
        }
        Ok(())
    }

    /// Writes the APRS record: the settings from RAM, the quick messages as stored, quick message `q` changed.
    async fn aprs_save(&self, q: Option<(u8, Option<Buf<67>>)>) -> Result {
        let mut p = [0xFFu8; APRS_PAYLOAD];
        let c = self.aprs.get();
        p[..2].copy_from_slice(&c.f5k.to_le_bytes());
        (p[2], p[3]) = (c.beacon, c.power);
        (p[APRS_MORE], p[APRS_MORE + 1], p[APRS_MORE + 2], p[APRS_MORE + 3]) = (c.path, c.digi, c.after_voice as u8 | (c.telemetry as u8) << 1 | (c.text_every & 3) << 2, c.ssid);
        p[APRS_PATH..APRS_FX25].copy_from_slice(&c.custom);
        p[APRS_FX25] = c.fx25;
        p[APRS_SOUND] = c.sound;
        (p[APRS_SYMBOL], p[APRS_SYMBOL + 1], p[APRS_SYMBOL + 2]) = (c.symbol, c.txdelay, c.tx_level);
        p[APRS_COMMENT..APRS_AMBIG].copy_from_slice(&c.comment);
        p[APRS_AMBIG] = c.ambiguity;
        p[APRS_MIC_E] = c.mic_e;
        p[APRS_REPLY] = c.reply;
        p[APRS_REPLY_TO..APRS_REPLY_TEXT].copy_from_slice(&c.reply_to);
        p[APRS_REPLY_TEXT..APRS_RETRIES].copy_from_slice(&c.reply_text);
        p[APRS_RETRIES] = c.retries;
        p[APRS_SAT_ID..APRS_SAT_DOWN].copy_from_slice(&c.sat_id.to_le_bytes());
        p[APRS_SAT_DOWN..APRS_SAT_UP].copy_from_slice(&c.sat_down.to_le_bytes());
        p[APRS_SAT_UP..APRS_SAT_PATH].copy_from_slice(&c.sat_up.to_le_bytes());
        p[APRS_SAT_PATH] = c.sat_path;
        p[APRS_SAT_CUSTOM..APRS_PAYLOAD].copy_from_slice(&c.sat_custom);
        for i in 0..ferrite_app::words::QUICK {
            let t = match q {
                Some((k, t)) if k as usize == i => t,
                _ => self.quick(i),
            };
            if let Some(t) = t {
                let o = 4 + i * QUICK_LEN;
                p[o] = t.len() as u8;
                p[o + 1..o + 1 + t.len()].copy_from_slice(t.as_bytes());
            }
        }
        settings::save_to(&self.f, APRS_COPIES, &p).await
    }

    /// The requests this store answers from its own records (None: the others, below).
    fn request_kept(&self, op: Op) -> Option<bool> {
        if !self.ok() {
            return None;
        }
        Some(match op {
            Op::Read(i) => match self.events.seq(i) {
                Some(seq) => self.submit(Job::Read { log: true, seq }),
                None => false,
            },
            // INBOX-7.1: an unread message from someone also marks its log entry read (the newest unread one with
            // its sender and text, among the last 64).
            Op::MessageRead(i) => match (self.msg_seq(i), self.message(i)) {
                (Some(seq), Some(m)) => {
                    if !self.submit(Job::Read { log: false, seq }) {
                        return Some(false);
                    }
                    let entry = (m.inbound && m.state == MsgState::Unread)
                        .then(|| {
                            (0..self.events.len().min(64)).find(|&j| {
                                self.event(j).is_some_and(|e| e.unread && e.src == Src::Aprs && e.name.as_bytes() == m.peer.as_bytes() && e.text.as_bytes() == m.text.as_bytes())
                            })
                        })
                        .flatten()
                        .and_then(|j| self.events.seq(j));
                    if let Some(seq) = entry {
                        self.submit(Job::Read { log: true, seq });
                    }
                    true
                }
                _ => false,
            },
            Op::Draft(d) => {
                self.draft.set(d);
                true
            }
            // APRS-13.1: ours being tried stops: the APRS task drops it, the record says cancelled.
            Op::StopMessage(i) => match self.message(i) {
                Some(m) if !m.inbound && matches!(m.state, MsgState::Pending | MsgState::Retrying(_)) => {
                    self.extra.request(Op::Unqueue(m.peer, m.text));
                    self.message_state(m.peer.as_bytes(), m.text.as_bytes(), MsgState::Cancelled)
                }
                _ => false,
            },
            // APRS-46.1: one message goes (ours still being tried stops first); the list skips it at once.
            Op::DeleteMessage(i) => match (self.msg_seq(i), self.message(i)) {
                (Some(seq), Some(m)) => {
                    if !m.inbound && matches!(m.state, MsgState::Pending | MsgState::Retrying(_)) {
                        self.extra.request(Op::Unqueue(m.peer, m.text));
                    }
                    if !self.submit(Job::MsgDelete { seq }) {
                        return Some(false);
                    }
                    self.set_gone(seq, true);
                    true
                }
                _ => false,
            },
            // APRS-13.2: ours that failed or was cancelled goes again as a new message (the old one stays as it ended).
            Op::ResendMessage(i) => match self.message(i) {
                Some(m) if !m.inbound && matches!(m.state, MsgState::Failed | MsgState::Cancelled) => {
                    let ok = self.extra.callsign().is_some_and(|c| ferrite_app::data::ax25_call_ok(c.as_bytes())) && self.extra.send_room();
                    ok && self.message_in(false, m.peer.as_bytes(), m.text.as_bytes(), 0) && self.extra.request(Op::Queue(m.peer, m.text))
                }
                _ => false,
            },
            Op::Send => {
                let d = self.draft.get();
                // APRS-8: a callsign to send as, someone to send to, something to say; APRS-13.3: room to try it
                // (checked before it is saved, so none is left pending for ever).
                let ok = self.extra.callsign().is_some_and(|c| ferrite_app::data::ax25_call_ok(c.as_bytes())) && !d.to.is_empty() && !d.text.is_empty() && self.extra.send_room(); // SETUP-13
                if ok && self.message_in(false, d.to.as_bytes(), d.text.as_bytes(), 0) {
                    // The APRS task tries it (the simulator's sends it from its own copy of the draft).
                    self.extra.request(Op::Draft(d));
                    self.extra.request(Op::Send);
                    self.draft.set(Draft::default());
                    true
                } else {
                    false
                }
            }
            Op::AprsCfg(c) => {
                if c != self.aprs.get() {
                    self.aprs.set(c);
                    self.aprs_changed.set(Some(self.now_ms.get()));
                }
                self.extra.request(op);
                true
            }
            // GPS-10: at a fix, never at the fixed position standing in for one (GPS-3).
            Op::MarkHere => match self.extra.fix().filter(|f| f.age_s != ferrite_app::gpsdata::FIXED_AGE) {
                Some(f) if self.wps.len() < logs::WP_MAX => {
                    let mut name = Buf::<16>::from(b"Marked ");
                    let n = self.wps.len() + 1;
                    for d in [n / 1000, n / 100 % 10, n / 10 % 10, n % 10].into_iter().skip_while(|&d| d == 0) {
                        name.push(&[b'0' + d as u8]);
                    }
                    self.submit(Job::Waypoint(Waypoint { name, pos: f.pos, src: WpSrc::Marked }))
                }
                _ => false,
            },
            Op::SaveStation(i) => match self.extra.station(i) {
                Some(Station { call, pos: Some(pos), .. }) if self.wps.len() < logs::WP_MAX => {
                    self.submit(Job::Waypoint(Waypoint { name: Buf::from(call.as_bytes()), pos, src: WpSrc::Aprs }))
                }
                _ => false,
            },
            Op::AddWaypoint(pos, name) => self.wps.len() < logs::WP_MAX && self.submit(Job::Waypoint(Waypoint { name, pos, src: WpSrc::Grid })),
            Op::DeleteWaypoint(i) => match self.wps.get(&self.f, i) {
                Some(w) => self.submit(Job::DeleteWaypoint(w)),
                None => false,
            },
            // LINK-55: in its place (one sector rewritten), or added as the newest (programmed only)
            Op::PutWaypoint(i, w) => match self.wps.get(&self.f, i) {
                Some(old) if old == w => true,
                Some(old) => self.submit(Job::SetWaypoint(old, w)),
                None => self.wps.len() < logs::WP_MAX && self.submit(Job::Waypoint(w)),
            },
            // APRS-37: a new callsign needs room; a saved one is renamed.
            Op::SaveContact(c) => (!self.contacts.0.full() || self.contacts.find(&self.f, c.call.as_bytes()).is_ok()) && self.submit(Job::Contact(c)),
            Op::DeleteContact(c) => self.contacts.find(&self.f, c.as_bytes()).is_ok() && self.submit(Job::DeleteContact(c)),
            _ => return None,
        })
    }
}

/// This layout's header as a format or a stamp writes it: magic, version, the installer's 10 bytes erased (the
/// calibration CRC among them, recorded later: CAL-7), CRC-32 of the 16 bytes before.
pub fn header_bytes() -> [u8; 20] {
    let mut h = [0xFFu8; 20];
    h[..4].copy_from_slice(&HEADER_MAGIC.to_le_bytes());
    h[4..6].copy_from_slice(&LAYOUT_VERSION.to_le_bytes());
    let mut c = Crc32::new();
    c.update(&h[..16]);
    h[16..20].copy_from_slice(&c.get().to_le_bytes());
    h
}

/// What [`FlashStore::header`] found.
enum Header {
    Ok,
    Other(u16),
    None,
}

/// The layout version a Ferrite header at `at` names (magic and CRC good), or None.
fn header_version<N: Nor>(f: &Flash<N>, at: u32) -> Result<Option<u16>> {
    let mut h = [0u8; 20];
    f.raw_read(at, &mut h)?;
    let mut c = Crc32::new();
    let mut body = [0u8; 16];
    body.copy_from_slice(&h[..16]);
    body[CAL_CRC_AT..CAL_CRC_AT + 4].fill(0xFF);
    c.update(&body);
    Ok((crate::u32_at(&h, 0) == HEADER_MAGIC && crate::u32_at(&h, 16) == c.get()).then(|| crate::u16_at(&h, 4)))
}

/// Layout 2's settings copies (UPD-16's check for Ferrite's records on a chip with no header).
const V2_SETTINGS: [u32; 2] = [0x02_D000, 0x02_E000];

/// The migration mark (decision 339, [`MIGRATE_MARK`]): magic "FRMV", the layout found (u16), this layout (u16),
/// 4 bytes erased, CRC-32 of the 12 bytes before. Cleared by programming all 16 to zero (the stamp).
pub const MARK_MAGIC: u32 = 0x564D_5246; // "FRMV"
pub const MARK_LEN: usize = 16;

/// A migration mark saying a move from layout `from` began.
pub fn mark_bytes(from: u16) -> [u8; MARK_LEN] {
    let mut m = [0xFFu8; MARK_LEN];
    m[..4].copy_from_slice(&MARK_MAGIC.to_le_bytes());
    m[4..6].copy_from_slice(&from.to_le_bytes());
    m[6..8].copy_from_slice(&LAYOUT_VERSION.to_le_bytes());
    let mut c = Crc32::new();
    c.update(&m[..12]);
    m[12..16].copy_from_slice(&c.get().to_le_bytes());
    m
}

/// Where a valid migration mark is (a move not stamped yet), if any. Read up to the first erased place.
fn mark_at<N: Nor>(f: &Flash<N>) -> Result<Option<u32>> {
    let mut m = [0u8; MARK_LEN];
    for a in MIGRATE_MARK.step_by(MARK_LEN) {
        f.raw_read(a, &mut m)?;
        if m == [0xFF; MARK_LEN] {
            break;
        }
        let mut c = Crc32::new();
        c.update(&m[..12]);
        if crate::u32_at(&m, 0) == MARK_MAGIC && crate::u32_at(&m, 12) == c.get() {
            return Ok(Some(a));
        }
    }
    Ok(None)
}

/// A channel record's zone key ([`crate::members`]): its zone, or [`FREE`] when it holds no channel.
fn key(b: &[u8; CH_LEN]) -> ZoneId {
    if ch_valid(b) { zkey(ch_zone(b)) } else { FREE }
}

/// The range presets a first boot gets after setup, by region (`0 1 4`'s default: 2 m, 70 cm, airband, marine,
/// plus what the region has: weather, GMRS/FRS, 1.25 m, PMR446). Steps index `slot::STEPS`, modes `slot::MODES`.
pub fn default_presets(r: Region) -> impl Iterator<Item = RangePreset> {
    use Region::*;
    let na = matches!(r, Us | Canada);
    let wide2m = matches!(r, Us | Canada | Australia | NewZealand | China);
    let wide70 = matches!(r, Us | Canada | Australia);
    let eu = matches!(r, Uk | Europe);
    // name, start, end (10 Hz), step, mode, narrow
    let all: [(bool, &str, Freq10, Freq10, u8, u8, bool); 9] = [
        (true, "2 m", mhz(144), if wide2m { mhz(148) } else { mhz(146) }, 10, 0, true),
        (true, "70 cm", if wide70 { mhz(420) } else { mhz(430) }, if wide70 { mhz(450) } else { mhz(440) }, 10, 0, true),
        (r == Us, "1.25 m", mhz(222), mhz(225), 6, 0, true),
        (true, "Airband", mhz(118), mhz(137), if eu { 8 } else { 11 }, 2, false),
        (true, "Marine", mhz(156), mhz(162) + 2_500, 11, 0, false),
        (na, "Weather", mhz(162) + 40_000, mhz(162) + 55_000, 11, 0, false),
        (na, "GMRS/FRS", mhz(462) + 55_000, mhz(467) + 72_500, 10, 0, true),
        (eu, "PMR446", mhz(446) + 625, mhz(446) + 19_375, 7, 0, true),
        (false, "", 0, 0, 0, 0, false),
    ];
    all.into_iter().filter(|p| p.0).map(|(_, n, start, end, step, mode, narrow)| RangePreset {
        name: Buf::from(n.as_bytes()),
        start,
        end,
        step,
        mode,
        narrow,
        skips: 0,
        resume: 0,
    })
}

/// The settings record's payload: the settings' length (2), the settings, the App's slots.
pub fn payload(app: &App, s: &mut dyn Sink) {
    let mut n = ferrite_app::persist::Count(0);
    app.settings().save(&mut n);
    (n.0 as u16).save(s);
    app.settings().save(s);
    app.save_state(s);
}

fn state_crc(app: &App) -> u32 {
    let mut c = Crc32::new();
    payload(app, &mut c);
    c.get()
}

/// Bytes into a slice; `over` when they didn't fit.
struct SliceSink<'a> {
    buf: &'a mut [u8],
    len: usize,
    over: bool,
}

impl Sink for SliceSink<'_> {
    fn put(&mut self, b: &[u8]) {
        if self.len + b.len() > self.buf.len() {
            self.over = true;
            return;
        }
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
    }
}

/// At most `left` bytes of `inner`.
struct Limit<'a> {
    inner: &'a mut dyn Source,
    left: u32,
}

impl Limit<'_> {
    /// Skips what is left.
    fn skip(&mut self) {
        let mut b = [0u8; 16];
        while self.left > 0 {
            let n = self.left.min(16) as usize;
            if !self.inner.take(&mut b[..n]) {
                return;
            }
            self.left -= n as u32;
        }
    }
}

impl Source for Limit<'_> {
    fn take(&mut self, out: &mut [u8]) -> bool {
        if out.len() as u32 > self.left || !self.inner.take(out) {
            return false;
        }
        self.left -= out.len() as u32;
        true
    }
}

impl<N: Nor, D: Data> FlashStore<N, D> {
    /// CHANUTF: queue one chunk (kind 0 name pool, 1 font pack, 2 mark) for the Storage task.
    fn queue_name_chunk(&self, kind: u8, idx: u16, rec: &[u8]) -> bool {
        if rec.len() > ferrite_core::name::NAME_CHUNK || !self.ok() {
            return false;
        }
        if self.deferred.get() && QUEUE - self.queued.get() as usize == 0 {
            return false;
        }
        let slot = self.name_next.get() as usize % NAME_RING;
        self.name_chunks.borrow_mut()[slot][..rec.len()].copy_from_slice(rec);
        self.name_next.set(((slot + 1) % NAME_RING) as u8);
        self.submit(Job::NameChunk { kind, idx, slot: slot as u8, len: rec.len() as u8 })
    }

    /// Radio only: the flash-row ring lives in the decoder slot. Call once, before any picture row.
    #[cfg(not(feature = "std"))]
    pub fn bind_pic_rows(&self, rows: *mut [[u8; ferrite_core::sstv::ROW_LEN]; PIC_RING]) {
        self.pic_rows.set(rows);
    }

    /// Radio only: the slot's `POOL_OTHER` arm currently holds the flash-row ring.
    #[cfg(not(feature = "std"))]
    pub fn set_pic_rows_open(&self, open: bool) {
        self.pic_open.store(open, Release);
    }

    /// A received SSTV row is queued or being written. The slot must not reuse that memory yet.
    pub fn pic_rows_busy(&self) -> bool {
        self.pic_hold.load(Acquire) != 0
    }

    fn pic_rows_ready(&self) -> bool {
        #[cfg(feature = "std")]
        {
            true
        }
        #[cfg(not(feature = "std"))]
        {
            self.pic_open.load(Acquire) && !self.pic_rows.get().is_null()
        }
    }

    fn pic_row(&self, i: u8) -> [u8; ferrite_core::sstv::ROW_LEN] {
        #[cfg(feature = "std")]
        {
            self.pic_rows.borrow()[i as usize % PIC_RING]
        }
        #[cfg(not(feature = "std"))]
        {
            // SAFETY: the radio binds this pointer to the slot ring, and `pic_rows_ready` is checked
            // before a row is queued. The storage task reads a row only while its job holds it.
            unsafe { (*self.pic_rows.get())[i as usize % PIC_RING] }
        }
    }

    fn pic_row_mut(&self, i: u8) -> &mut [u8; ferrite_core::sstv::ROW_LEN] {
        #[cfg(feature = "std")]
        {
            // SAFETY: the UI task is the only writer, and the storage task reads a slot only after
            // the matching `PicRow` job is queued. Host `submit` finishes that job before return.
            unsafe { &mut (*self.pic_rows.as_ptr())[i as usize % PIC_RING] }
        }
        #[cfg(not(feature = "std"))]
        {
            // SAFETY: same as `pic_row`. The UI task writes the next free ring slot.
            unsafe { &mut (*self.pic_rows.get())[i as usize % PIC_RING] }
        }
    }
}

impl<N: Nor, D: Data> ChannelStore for FlashStore<N, D> {
    fn queue_write(&self, w: ChanWrite) -> bool {
        self.apply(w)
    }
    fn recent(&self, r: u16) -> Option<u16> {
        self.recent.get(r)
    }

    fn used(&self, num: u16) {
        self.recent.touch(num);
    }

    fn tuned(&self, num: u16) {
        self.recent.tuned(num);
    }

    fn zones(&self) -> ZoneId {
        self.zones.get()
    }

    fn zone_name(&self, zone: ZoneId) -> Option<Name> {
        if zone >= self.zones.get() {
            return None;
        }
        // An earlier zone deleted (its record kept empty) or never named still exists by number.
        let read = || self.read_zone(zone).map_or_else(Name::new, |z| z.0);
        if !self.ok() {
            return Some(read());
        }
        // PWR-26.13: read again only after a write (any: the version moves on with each)
        let (v, mut c) = (self.ver.get(), self.znames.get());
        if let Some(e) = c.iter().find(|e| e.0 == v && e.1 == zone) {
            return Some(e.2);
        }
        let n = read();
        c.rotate_right(1);
        c[0] = (v, zone, n);
        self.znames.set(c);
        Some(n)
    }

    fn zone_len(&self, zone: ZoneId) -> u16 {
        if zone == ALL || zone == FREE {
            return 0;
        }
        self.zone_len_of(zone)
    }

    fn zone_room(&self, zone: ZoneId, num: u16) -> bool {
        // CHAN-35.1: the channel writes still queued count, into the zone and out of it, so a bulk write is refused
        // at the link (Console told why) rather than dropped later or the zone overfilled (a review of Nov 20, 2026)
        zone == NO_ZONE || self.key_of(num) == zone || self.zone_len_of(zone) as i32 + self.queued_net(zone, num) < ferrite_app::chan::ZONE_CAP as i32
    }

    fn slot_zones(&self, zones: [ZoneId; 3]) {
        self.set_slot_zones(zones);
    }

    fn zone_at(&self, zone: ZoneId, i: u16) -> Option<Channel> {
        if zone == ALL || zone == FREE {
            return None;
        }
        let (num, b) = self.nth(zone, i)?;
        ch_decode(num, &b)
    }

    fn count(&self) -> u16 {
        self.count.get()
    }

    fn by_num(&self, num: u16) -> Option<(Channel, u16)> {
        let c = ch_decode(num, &self.read_ch(num))?;
        Some((c, self.rank(zkey(c.zone), num)))
    }

    fn free_num(&self, from: u16) -> Option<u16> {
        (0..MAX_CHANNELS).map(|k| (from + k) % MAX_CHANNELS).find(|&n| self.key_of(n) == FREE)
    }

    fn zone_of(&self, n: u16) -> Option<ZoneId> {
        Some(self.key_of(n)).filter(|&z| z != FREE)
    }

    fn get(&self, num: u16) -> Option<Channel> {
        if num >= MAX_CHANNELS || self.peek_empty(num) {
            return None;
        }
        ch_decode(num, &self.read_ch(num))
    }

    fn by_number(&self, i: u16) -> Option<Channel> {
        let (num, b) = self.nth(ALL, i)?;
        ch_decode(num, &b)
    }

    fn position(&self, num: u16) -> Option<Pos> {
        ch_position(&self.read_ch(num))
    }

    fn name_valid(&self, r: &ferrite_core::name::NameRef) -> bool {
        self.ok() && crate::names::record_valid(&self.f, r)
    }

    fn name_glyph(&self, r: &ferrite_core::name::NameRef, i: u16, out: &mut ferrite_core::name::GlyphRef) -> bool {
        if !self.ok() {
            return false;
        }
        match crate::names::record_glyph(&self.f, r, i) {
            Some(g) => {
                *out = g;
                true
            }
            None => false,
        }
    }

    fn glyph(&self, id: u16, size: u8, out: &mut ferrite_core::name::GlyphBuf) -> bool {
        self.ok() && crate::names::glyph(&self.f, id, size, out)
    }

    fn name_pool_write(&self, idx: u16, rec: &[u8]) -> bool {
        self.queue_name_chunk(0, idx, rec)
    }

    fn font_pack_write(&self, idx: u16, rec: &[u8]) -> bool {
        self.queue_name_chunk(1, idx, rec)
    }

    fn name_mark_write(&self, rec: &[u8]) -> bool {
        self.queue_name_chunk(2, 0, rec)
    }

    fn name_chunk_read(&self, kind: u8, idx: u16, out: &mut [u8]) -> bool {
        if !self.ok() {
            return false;
        }
        let range = match kind {
            0 => NAME_POOL,
            1 => FONTS,
            _ => return false,
        };
        let at = range.start + idx as u32 * ferrite_core::name::NAME_CHUNK as u32;
        at.checked_add(out.len() as u32).is_some_and(|end| end <= range.end) && self.f.raw_read(at, out).is_ok()
    }

    fn name_mark_read(&self, out: &mut [u8; 16]) -> bool {
        self.ok() && self.f.raw_read(NAME_MARK.start, out).is_ok()
    }

    fn chan_version(&self) -> u32 {
        self.cver.get()
    }

    fn lists_versions(&self) -> [u32; 3] {
        self.rehash();
        let h = self.hashes.borrow();
        let fold = |r: core::ops::Range<usize>| h[r].iter().fold(HASH0, |a, &x| hash_mix(a, 0, &x.to_le_bytes()));
        [fold(0..CH_SECTORS), fold(CH_SECTORS..CH_SECTORS + ZONE_SECTORS), fold(CH_SECTORS + ZONE_SECTORS..LIST_SECTORS)]
    }

    fn sector_hash(&self, i: u16) -> Option<u32> {
        self.rehash();
        self.hashes.borrow().get(i as usize).copied()
    }

    fn located(&self, num: u16) -> Option<(Channel, Pos)> {
        if num >= MAX_CHANNELS || self.peek_empty(num) {
            return None;
        }
        let r = self.read_ch(num);
        Some((ch_decode(num, &r)?, ch_position(&r)?))
    }

    fn channel_pos(&self, num: u16) -> Option<(Channel, Option<Pos>)> {
        if num >= MAX_CHANNELS || self.peek_empty(num) {
            return None;
        }
        let r = self.read_ch(num);
        Some((ch_decode(num, &r)?, ch_position(&r)))
    }

    fn known_zone_len(&self, zone: ZoneId) -> Option<u16> {
        self.known_len(zone)
    }

    fn data(&self) -> &dyn Data {
        self
    }
}

impl<N: Nor, D: Data> Data for FlashStore<N, D> {
    fn version(&self) -> u32 {
        self.ver.get().wrapping_add(self.extra.version())
    }
    fn events(&self) -> u16 {
        self.events.len()
    }
    fn event(&self, i: u16) -> Option<Event> {
        self.events.read(&self.f, i).map(|b| logs::event_decode(&b, self.events.ago(&b, self.clock())))
    }
    fn event_seq(&self, i: u16) -> Option<u32> {
        self.events.seq(i)
    }
    fn acars(&self) -> Option<&ferrite_app::acars::AcarsLive> {
        self.extra.acars()
    }
    fn ftx(&self) -> Option<&ferrite_app::ftx::FtxLive> {
        self.extra.ftx()
    }
    fn ftx_recent(&self) -> Option<&ferrite_app::ftx_recent::RecentFields> {
        self.extra.ftx_recent()
    }
    fn map_marks(&self) -> Option<&ferrite_app::screens::ftx_map::MapMarks> {
        self.extra.map_marks()
    }
    fn aprs_map(&self) -> Option<&ferrite_app::screens::aprs_map::MapSession> {
        self.extra.aprs_map()
    }
    fn ftx_qsos(&self) -> u16 {
        self.ftx_qso.len()
    }
    fn ftx_qso(&self, i: u16) -> Option<ferrite_core::ftx_qso::FtxQso> {
        self.ftx_qso.read(&self.f, i)
    }
    fn ftx_qso_clear_gen(&self) -> u32 {
        self.ftx_qso.clear_gen()
    }
    fn ftx_logs(&self) -> u16 {
        self.ftx.len()
    }
    fn ftx_log(&self, i: u16) -> Option<ferrite_core::ftxlog::FtxLog> {
        self.ftx.read(&self.f, i).and_then(|b| ferrite_core::ftxlog::decode_record(&b))
    }
    fn ftx_log_capacity(&self) -> u16 {
        self.ftx.cap() as u16
    }
    fn ftx_log_submit(&self, job: [u8; ferrite_core::ftxlog::JOB]) -> bool {
        FlashStore::ftx_log_submit(self, job)
    }
    fn ftx_log_lost_inc(&self) {
        FlashStore::ftx_log_lost_inc(self);
    }
    fn ftx_log_lost(&self) -> u32 {
        FlashStore::ftx_log_lost(self)
    }
    fn beacon_logs(&self) -> u16 {
        self.beacon.len() as u16
    }
    fn beacon_log(&self, i: u16) -> Option<u64> {
        self.beacon.read(&self.f, i as u32).map(u64::from_le_bytes)
    }
    fn beacon_log_capacity(&self) -> u16 {
        self.beacon.cap() as u16
    }
    fn beacon_log_slice(&self, start: Option<i32>, stop: Option<i32>, step: i32, each: &mut dyn FnMut(u64)) -> u32 {
        self.beacon.slice(&self.f, start, stop, step, |b| each(u64::from_le_bytes(b)))
    }
    fn ftx_worked(
        &self,
        my_call: &[u8],
        my_grid4: Option<[u8; 4]>,
        band: u8,
        peer_call: &[u8],
        peer_grid4: Option<[u8; 4]>,
    ) -> (bool, bool) {
        self.ftx_qso.worked(&self.f, my_call, my_grid4, band, peer_call, peer_grid4)
    }
    fn gps(&self) -> Option<&ferrite_app::gpsdata::GpsData> {
        self.extra.gps()
    }
    fn stations(&self) -> u16 {
        self.extra.stations()
    }
    /// APRS-4.5: the heard list keeps its stations' details in RAM only for the most recent; the rest come from
    /// each station's last stored row (a 128-byte read).
    fn station(&self, i: u16) -> Option<Station> {
        let mut s = self.extra.station(i)?;
        let Some((seq, missing)) = self.extra.row_of(i) else { return Some(s) };
        let Some(b) = self.heard.by_seq(&self.f, seq) else { return Some(s) };
        let r = logs::heard_decode(&b, 0);
        if r.call != s.call {
            return Some(s);
        }
        use ferrite_app::aprs_live::{DET_COMMENT, DET_COURSE, DET_FX25, DET_VIA};
        if missing & DET_VIA != 0 {
            s.via = r.via;
        }
        if missing & DET_COURSE != 0 {
            (s.course, s.alt_m, s.device, s.mic_e) = (r.course, r.alt_m, r.device, r.mic_e);
        }
        if missing & DET_COMMENT != 0 {
            s.comment = r.comment;
        }
        if missing & DET_FX25 != 0 {
            s.fx25 = r.fx25;
        }
        Some(s)
    }
    fn station_ram(&self, i: u16) -> Option<Station> {
        self.extra.station(i) // PWR-26.13: without the stored row's 128-byte read
    }
    fn callsign(&self) -> Option<Buf<10>> {
        self.extra.callsign()
    }
    fn aprs_cfg(&self) -> AprsCfg {
        self.aprs.get()
    }
    fn beacon(&self) -> Beacon {
        self.extra.beacon()
    }
    fn traffic(&self) -> Option<&ferrite_app::aprs_traffic::Traffic> {
        self.extra.traffic()
    }
    fn beacons_sent(&self) -> u16 {
        self.extra.beacons_sent()
    }
    fn beacon_sent(&self, i: u16) -> Option<ferrite_app::data::SentBeacon> {
        self.extra.beacon_sent(i)
    }
    /// APRS-17.2: the KISS card's counts (RAM, kept by the APRS task's [`RadioData`](ferrite_app::radio_data::RadioData)).
    fn kiss_counts(&self) -> (u16, u16) {
        self.extra.kiss_counts()
    }
    fn aprs_malformed(&self) -> (u16, &'static str) {
        self.extra.aprs_malformed()
    }
    fn messages(&self) -> u16 {
        (0..self.msgs.len()).filter(|&i| self.msgs.seq(i).is_some_and(|s| !self.gone(s))).count() as u16
    }
    fn message(&self, i: u16) -> Option<Message> {
        self.msgs.by_seq(&self.f, self.msg_seq(i)?).map(|b| logs::msg_decode(&b, self.msgs.ago(&b, self.clock())))
    }
    fn draft(&self) -> Draft {
        self.draft.get()
    }
    fn send_room(&self) -> bool {
        self.extra.send_room()
    }
    fn notices(&self) -> u16 {
        self.extra.notices()
    }
    fn notice(&self, i: u16) -> Option<ferrite_app::data::Notice> {
        self.extra.notice(i)
    }
    fn notice_read(&self, i: u16) -> bool {
        self.extra.notice_read(i)
    }
    fn quick(&self, i: usize) -> Option<Buf<67>> {
        if i >= ferrite_app::words::QUICK || !self.ok() {
            return None;
        }
        let c = settings::latest_of(&self.f, APRS_COPIES, APRS_PAYLOAD).ok()??;
        let mut b = [0u8; QUICK_LEN];
        self.f.read(c.at + 4 + (i * QUICK_LEN) as u32, &mut b).ok()?;
        (b[0] != 0xFF).then(|| Buf::from(&b[1..1 + (b[0] as usize).min(67)]))
    }
    fn contacts(&self) -> u16 {
        self.contacts.0.len()
    }
    fn contact(&self, i: u16) -> Option<Contact> {
        self.contacts.get(&self.f, i)
    }
    fn contact_of(&self, call: &[u8]) -> Option<Contact> {
        self.contacts.get(&self.f, self.contacts.find(&self.f, call).ok()?)
    }
    fn waypoints(&self) -> u16 {
        self.wps.len()
    }
    fn waypoint(&self, i: u16) -> Option<Waypoint> {
        self.wps.get(&self.f, i)
    }
    fn fix(&self) -> Option<Fix> {
        self.extra.fix()
    }
    fn phone_position(&self, p: ferrite_app::data::PhonePos) {
        self.extra.phone_position(p);
    }
    fn sats(&self) -> u8 {
        self.extra.sats()
    }
    fn sat(&self, i: u8) -> Option<Sat> {
        self.extra.sat(i)
    }
    fn presets(&self) -> u8 {
        (0..MAX_PRESETS).filter(|&k| self.read_preset(k).is_some()).count() as u8
    }
    fn preset(&self, i: u8) -> Option<RangePreset> {
        self.read_preset(self.preset_slot(i)?)
    }
    fn preset_skip(&self, i: u8, j: u8) -> Option<Freq10> {
        let k = self.preset_slot(i)?;
        if j >= self.read_preset(k)?.skips || j as usize >= ferrite_core::link::PRESET_SKIPS_MAX {
            return None;
        }
        let mut b = [0u8; 4];
        self.f.read(preset_addr(k) + 32 + 4 * j as u32, &mut b).ok()?;
        Some(u32::from_le_bytes(b))
    }
    fn skips(&self) -> u16 {
        self.extra.skips()
    }
    fn skip(&self, i: u16) -> Option<Freq10> {
        self.extra.skip(i)
    }
    fn zone_cfg(&self, zone: ZoneId) -> ZoneCfg {
        self.read_zone(zone).map(|z| z.1).unwrap_or(NEW_ZONE)
    }
    fn dtmf(&self, i: u8) -> Option<Dtmf> {
        if !self.ok() || i >= DTMF_MEMS {
            return None;
        }
        let mut b = [0xFFu8; DTMF_LEN];
        self.f.read(dtmf_addr(i), &mut b).ok()?;
        dtmf_decode(&b)
    }
    fn acars_own(&self) -> [Freq10; ferrite_app::acars::OWN] {
        let mut b = [0xFFu8; ACARS_OWN_LEN];
        if !self.ok() || self.f.read(acars_own_addr(), &mut b).is_err() {
            return [0; ferrite_app::acars::OWN];
        }
        acars_own_decode(&b)
    }
    fn dtmf_name(&self, i: u8) -> Buf<10> {
        let mut b = [0xFFu8; DTMF_NAME_LEN];
        if !self.ok() || i >= DTMF_MEMS || self.f.read(dtmf_name_addr(i), &mut b).is_err() {
            return Buf::new();
        }
        dtmf_name_decode(&b).unwrap_or_default()
    }

    /// LINK-41.1: room for a link's channel records only while everything queued or running is a channel write (a
    /// zone being created, say, must be stored before a channel that names it is checked).
    fn write_room(&self) -> usize {
        let (head, n) = (self.head.get() as usize, self.queued.get() as usize);
        let jobs = self.jobs.borrow();
        let others = (0..n).any(|i| !matches!(jobs[(head + i) % QUEUE], Some(Job::Write(_))));
        if !self.ok() || others || self.running.get() && !self.running_write.get() { 0 } else { QUEUE - n }
    }

    fn busy(&self) -> bool {
        !self.idle()
    }

    fn data_read(&self, addr: u32, buf: &mut [u8]) -> bool {
        self.mounted.get() != Mounted::Failed && self.f.read(addr, buf).is_ok()
    }

    fn data_crc(&self, addr: u32, len: u32) -> Option<u32> {
        (self.mounted.get() != Mounted::Failed).then(|| self.f.crc(addr, len).ok()).flatten()
    }

    /// LINK-61: the first raw write stops the store's own (it would write over what Console writes): nothing is
    /// read or written by the store until the radio restarts, the screen saying so as for another layout. Decision
    /// 339: the begin (the migration mark, then this layout's header) is queued ahead of it; the stamp only once
    /// everything before it is written (false: `busy`, Console sends it again).
    fn data_write(&self, w: DataWrite) -> bool {
        if self.mounted.get() == Mounted::Failed || w == DataWrite::Stamp && !self.idle() {
            return false;
        }
        if !self.raw.get() || !self.begun.get() && self.idle() {
            if QUEUE - (self.queued.get() as usize) < 2 {
                return false;
            }
            let from = match self.mounted.get() {
                Mounted::Update(v) if !self.raw.get() => v,
                Mounted::Update(_) => LAYOUT_MOVING,
                _ => LAYOUT_VERSION,
            };
            self.raw.set(true);
            self.mounted.set(Mounted::Update(LAYOUT_MOVING));
            if !self.submit(Job::DataBegin(from)) {
                return false; // the mark or the header didn't write: nothing more goes (at once: the simulator)
            }
        }
        self.submit(Job::Data(w))
    }

    /// A failed write is told once (then cleared, so a write sent again can go); a failed chip every time.
    fn write_failed(&self) -> bool {
        self.mounted.get() == Mounted::Failed || self.write_err.replace(false)
    }

    fn picture_write(&self, w: DataWrite) -> bool {
        self.mounted.get() != Mounted::Failed && !self.raw.get() && self.submit(Job::Pic(w))
    }

    fn ssb(&self) -> Option<ferrite_core::ssb::Patch> {
        self.ssb.get()
    }

    /// LINK-73: not on a failed chip, nor while the chip's data waits for an update or a raw write runs (UPD-16,
    /// LINK-61). The begin drops the held patch at once, so HF mode hides USB, LSB and CW before the erase starts.
    fn ssb_write(&self, w: SsbWrite) -> bool {
        if !self.ok() || self.raw.get() {
            return false;
        }
        if w == SsbWrite::Begin {
            self.ssb.set(None);
        }
        self.submit(Job::Ssb(w))
    }

    /// APRS map v2 §10: not on a failed chip, nor while the chip's data waits for an update or a raw write runs
    /// (UPD-16, LINK-61). The store's queue runs the steps in order, as one write.
    fn map_write(&self, w: MapWrite) -> bool {
        if !self.ok() || self.raw.get() {
            return false;
        }
        self.submit(Job::Map(w))
    }

    fn map_writing(&self) -> bool {
        self.map.get().state == map::STATE_WRITING
    }

    fn map_error(&self) -> u8 {
        self.map.get().error
    }

    fn picture_row(&self, addr: u32, row: &[u8]) -> bool {
        if self.mounted.get() == Mounted::Failed || self.raw.get() || row.len() != ferrite_core::sstv::ROW_LEN {
            return false;
        }
        // a ring slot no queued row still needs: at most PIC_RING rows wait
        let waiting = self.jobs.borrow().iter().filter(|j| matches!(j, Some(Job::PicRow { .. }))).count();
        if waiting >= PIC_RING {
            return false;
        }
        if !self.pic_rows_ready() {
            return false;
        }
        // Hold before the ring write so DSP cannot reuse `pic_rows` under the copy.
        self.pic_hold.fetch_add(1, Release);
        if !self.pic_rows_ready() {
            self.pic_hold.fetch_sub(1, Release);
            return false;
        }
        let i = self.pic_next.get();
        self.pic_row_mut(i).copy_from_slice(row);
        self.pic_next.set((i + 1) % PIC_RING as u8);
        if self.submit(Job::PicRow { addr, i }) {
            true
        } else {
            self.pic_hold.fetch_sub(1, Release);
            false
        }
    }

    fn picture_erase(&self, slot: u8) -> bool {
        self.mounted.get() != Mounted::Failed && !self.raw.get() && self.submit(Job::PicErase(slot))
    }

    fn layout_found(&self) -> u16 {
        self.layout_found().unwrap_or(0)
    }

    fn sat_places(&self) -> u32 {
        if self.ok() { self.sats.held.get() } else { 0 }
    }
    fn sat_rec(&self, i: u8) -> Option<ferrite_core::sat::Sat> {
        self.sat_rec_at(i)
    }
    fn sat_info(&self) -> Option<ferrite_core::sat::wire::Info> {
        self.sats.info.get()
    }
    fn sat_version(&self) -> u32 {
        self.sats.ver.get()
    }
    fn sat_prefs(&self, id: u32) -> Option<ferrite_core::sat::data::Prefs> {
        self.sat_prefs_get(id)
    }
    fn sat_prefs_set(&self, id: u32, p: ferrite_core::sat::data::Prefs) {
        self.sat_prefs_later(id, p)
    }
    fn sat_stage(&self, s: &ferrite_core::sat::Sat) -> bool {
        self.sat_stage_rec(s)
    }

    fn request(&self, op: Op) -> bool {
        if matches!(op, Op::Wipe | Op::ClearHeard | Op::ClearMessages) {
            self.extra.request(op); // its records go too (the heard list in RAM; messages tried no more, APRS-46)
        }
        if let Some(ok) = self.request_kept(op) {
            if ok {
                self.bump();
            }
            return ok;
        }
        match self.accepts(&op) {
            Some(ok) => {
                let done = self.ok() && ok && self.submit(Job::Op(op));
                if !done && matches!(op, Op::PutSat(_)) {
                    self.sats.staged.set(false); // refused: the next record may stage
                }
                done
            }
            None => self.extra.request(op),
        }
    }
}

/// "Zone 7" for zone number 6.
fn zone_name(b: &mut Buf<16>, z: ZoneId) {
    b.set(b"Zone ");
    let n = z as u32 + 1;
    if n >= 100 {
        b.push(&[b'0' + (n / 100) as u8]);
    }
    if n >= 10 {
        b.push(&[b'0' + (n / 10 % 10) as u8]);
    }
    b.push(&[b'0' + (n % 10) as u8]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimFlash;

    type Store = FlashStore<SimFlash, NoData>;

    /// BEACON_LOG: a submitted 64-bit record lands in the raw ring; a wipe erases it and forgets the ring.
    #[test]
    fn beacon_log_submit_and_wipe() {
        let s = Store::mount(SimFlash::new(), NoData);
        let rec = ferrite_core::beaconlog::encode(ferrite_core::beaconlog::EPOCH_S * 1000 + 5000, 231_290_000, 1_133_200_000).unwrap();
        assert!(s.beacon_log_submit(rec));
        assert_eq!(s.beacon.len(), 1);
        assert_eq!(u64::from_le_bytes(s.beacon.read(&s.f, 0).unwrap()), rec);
        block(s.wipe()).unwrap();
        assert_eq!(s.beacon.len(), 0);
        assert!(s.beacon_log_submit(rec));
        assert_eq!(s.beacon.len(), 1);
    }

    /// BEACON_LOG clear op: erases the sectors and forgets the ring; appends go on from the start and read back.
    #[test]
    fn beacon_log_clear_op() {
        let s = Store::mount(SimFlash::new(), NoData);
        let rec = |slot: u64| ferrite_core::beaconlog::encode(ferrite_core::beaconlog::EPOCH_S * 1000 + slot * 5000, 231_290_000, 1_133_200_000).unwrap();
        for k in 1..=3 {
            assert!(s.beacon_log_submit(rec(k)));
        }
        assert_eq!(s.beacon_logs(), 3);
        assert!(!s.f.blank(BEACON_LOG.start, SECTOR).unwrap());
        block(s.perform(Op::ClearBeaconLog)).unwrap();
        assert_eq!(s.beacon_logs(), 0);
        assert!(s.f.blank(BEACON_LOG.start, SECTOR).unwrap());
        assert!(s.beacon_log_submit(rec(4)));
        assert_eq!(s.beacon_logs(), 1);
        assert_eq!(s.beacon_log(0), Some(rec(4)));
    }

    /// The old terminal template part in the beacon region (before BEACON_LOG) is erased on mount, not read as
    /// beacon records; the ring then starts empty and takes new records.
    #[test]
    fn beacon_log_erases_the_old_terminal_template() {
        let mut sf = SimFlash::new();
        let at = SimFlash::place(BEACON_LOG.start).unwrap();
        sf.mem[at..at + 4].copy_from_slice(b"FVTP");
        sf.mem[at + SECTOR as usize..at + SECTOR as usize + 4].copy_from_slice(b"FVTP");
        let s = Store::mount(sf, NoData);
        assert_eq!(s.beacon_logs(), 0);
        assert!(s.f.blank(BEACON_LOG.start, SECTOR).unwrap());
        let rec = ferrite_core::beaconlog::encode(ferrite_core::beaconlog::EPOCH_S * 1000 + 5000, 231_290_000, 1_133_200_000).unwrap();
        assert!(s.beacon_log_submit(rec));
        assert_eq!(s.beacon_log(0), Some(rec));
    }

    /// CHANUTF: a name-pool record written as a chunk reads back through its pointer; the mark hides it and
    /// clearing the mark restores it.
    #[test]
    fn name_pool_and_mark_read_back() {
        let s = Store::mount(SimFlash::new(), NoData);
        let mut rec = vec![0u8; 24];
        rec[0..4].copy_from_slice(b"NAR1");
        rec[4] = 1;
        rec[6..8].copy_from_slice(&24u16.to_le_bytes());
        rec[8..10].copy_from_slice(&1u16.to_le_bytes());
        rec[10..12].copy_from_slice(&1u16.to_le_bytes());
        rec[12..14].copy_from_slice(&0xFFFFu16.to_le_bytes());
        rec[16..22].copy_from_slice(&[7, 0, 26, 22, 12, 0]);
        rec[22] = b'A';
        let crc = ferrite_core::link::crc16(&rec);
        rec[12..14].copy_from_slice(&crc.to_le_bytes());
        let mut chunk = vec![0u8; 32];
        chunk[0..4].copy_from_slice(b"FNP1");
        chunk[4] = 1;
        chunk[5] = 32;
        let cap = (ferrite_core::layout::NAME_POOL.end - ferrite_core::layout::NAME_POOL.start) as u32;
        chunk[8..12].copy_from_slice(&cap.to_le_bytes());
        let hc = ferrite_core::link::crc16(&chunk[..28]);
        chunk[28..30].copy_from_slice(&hc.to_le_bytes());
        chunk.extend_from_slice(&rec);
        assert!(s.name_pool_write(0, &chunk));
        let r = ferrite_core::name::NameRef { off: 32, raw_len: 1, glyphs: 1, flags: 0, crc };
        assert!(s.name_valid(&r));
        let mut g = ferrite_core::name::GlyphRef::default();
        assert!(s.name_glyph(&r, 0, &mut g));
        assert_eq!(g.id, 7);
        // READ_MANY of the pool reads the same chunk back.
        let mut read = [0u8; 32];
        assert!(s.name_chunk_read(0, 0, &mut read));
        assert_eq!(read[..32], chunk[..32]);
        assert!(!s.name_chunk_read(0, 1000, &mut read), "past the pool");
        // A bad CRC or a pointer into erased pool gives no name.
        let mut bad = r;
        bad.crc ^= 1;
        assert!(!s.name_valid(&bad));
        let gone = ferrite_core::name::NameRef { off: 0x10_0000, ..r };
        assert!(!s.name_valid(&gone));
        // The glyph pack: one FFP1 glyph with 26 px 2×1 mask; the other sizes are absent and draw `?`.
        let mut pack = vec![0u8; 65];
        pack[0..4].copy_from_slice(b"FFP1");
        pack[4] = 1;
        pack[6..8].copy_from_slice(&1u16.to_le_bytes());
        pack[8..12].copy_from_slice(&32u32.to_le_bytes());
        pack[12..16].copy_from_slice(&64u32.to_le_bytes());
        pack[16..20].copy_from_slice(&1u32.to_le_bytes());
        pack[32..34].copy_from_slice(&7u16.to_le_bytes());
        pack[35] = 2;
        pack[36] = 1;
        pack[64] = 0x41; // two pixels of 15
        let pc = ferrite_core::link::crc16(&pack[..28]);
        pack[28..30].copy_from_slice(&pc.to_le_bytes());
        assert!(s.font_pack_write(0, &pack));
        let mut gb = ferrite_core::name::GlyphBuf::new();
        assert!(s.glyph(7, ferrite_core::name::SIZE_26, &mut gb));
        assert_eq!((gb.w, gb.h, gb.len, gb.bits[0]), (2, 1, 1, 0x41));
        assert!(!s.glyph(8, ferrite_core::name::SIZE_26, &mut gb), "missing glyph");
        assert!(!s.glyph(7, ferrite_core::name::SIZE_22, &mut gb), "no 22 px mask");
        let mut chunk_out = [0u8; 65];
        assert!(s.name_chunk_read(1, 0, &mut chunk_out));
        assert_eq!(chunk_out, pack[..65]);
        // The mark, as `READ` of what 22 gives it: bytes set, then zeroed.
        let mut mark = [0u8; 16];
        mark[0..4].copy_from_slice(b"FNM1");
        mark[4] = 1;
        let mc = ferrite_core::link::crc16(&mark[..14]);
        mark[14..16].copy_from_slice(&mc.to_le_bytes());
        assert!(s.name_mark_write(&mark));
        assert!(!s.name_valid(&r), "the mark hides pooled names");
        let mut seen = [0u8; 16];
        assert!(s.name_mark_read(&mut seen));
        assert_eq!(seen, mark);
        assert!(s.name_mark_write(&[0u8; 16]));
        assert!(s.name_valid(&r), "clearing the mark brings them back");
        assert!(s.name_mark_read(&mut seen));
        assert_eq!(seen, [0u8; 16]);

        // CHANUTF-13: erasing just the channels keeps the pool, glyph pack and mark; a full wipe clears them.
        s.apply(ChanWrite::EraseAll);
        assert!(s.name_valid(&r), "EraseAll leaves the name pool in place");
        assert!(s.glyph(7, ferrite_core::name::SIZE_26, &mut gb), "and the glyph pack");
        assert!(s.request(Op::Wipe));
        assert!(!s.name_valid(&r), "wipe erases the pool");
        assert!(s.name_mark_read(&mut seen));
        assert_eq!(seen, [0xFFu8; 16], "wipe erases the mark");
        let mut after = [0u8; 65];
        assert!(s.name_chunk_read(1, 0, &mut after));
        assert!(after.iter().all(|&b| b == 0xFF), "wipe erases the glyph pack");
    }

    /// A completed FT8 QSO must land in the flash log the Records page reads. `accepts` used to skip
    /// `Op::PutFtxQso`, so the radio handed it to `RadioData`, which refused it, and the page stayed empty.
    #[test]
    fn ftx_qso_request_reaches_flash() {
        use ferrite_core::ftx_qso::{FtxQso, StrBuf};
        let s = FlashStore::mount(SimFlash::new(), ferrite_app::radio_data::RadioData::default());
        s.set_deferred(true); // the radio queues; the Storage task writes
        let q = FtxQso {
            start_time: 1_700_000_000,
            end_time: 1_700_000_045,
            my_call: StrBuf::from_bytes(b"BG7NZL"),
            peer_call: StrBuf::from_bytes(b"K1ABC"),
            stage: 5,
            complete: true,
            rst_sent: -8,
            rst_rcvd: -12,
            my_grid: *b"OL63",
            peer_grid: *b"FN42",
            tx_freq_hz: 14_074_000 + 1_500,
            tx_offset_hz: 1500,
            rx_carrier_hz: 14_074_000,
            rx_offset_hz: 1420,
            proto: ferrite_core::msg::FtxProto::Ft8,
            prop: ferrite_core::ftx_qso::FtxProp::Terrestrial,
            submode: 0,
        };
        assert!(s.request(Op::PutFtxQso(q)), "store must queue the QSO");
        let j = s.next_job().expect("queued write");
        assert!(block(s.run(j)));
        assert!(s.next_job().is_none());
        assert_eq!(Data::ftx_qsos(&s), 1);
        let got = Data::ftx_qso(&s, 0).unwrap();
        assert_eq!(got.peer_call.as_bytes(), b"K1ABC");
        assert!(got.complete);
        assert_eq!(got.stage, 5);
    }

    /// APRS-17.2: the KISS card's counts reach the screens through the store (they stayed 0 on the radio while the
    /// store didn't pass them on: fix-batch, black, Oct 22).
    #[test]
    fn kiss_counts_pass_through() {
        let s = FlashStore::mount(SimFlash::new(), ferrite_app::radio_data::RadioData::default());
        s.extra.kiss_sent();
        s.extra.kiss_heard();
        s.extra.kiss_heard();
        assert_eq!(Data::kiss_counts(&s), (1, 2));
    }

    /// Every APRS setting set to something other than its default.
    fn full_cfg() -> AprsCfg {
        let mut comment = [0u8; ferrite_app::aprs::COMMENT_LEN];
        comment[..7].copy_from_slice(b"On foot");
        let mut custom = [0u8; ferrite_app::aprs::CUSTOM_LEN];
        custom[..7].copy_from_slice(b"WIDE2-2");
        let mut sat_custom = [0u8; ferrite_app::aprs::CUSTOM_LEN];
        sat_custom[..6].copy_from_slice(b"APRSAT");
        AprsCfg { f5k: 28_878, beacon: 3, power: 1, path: ferrite_app::aprs::PATH_CUSTOM, digi: 0x23, after_voice: true, custom, ssid: 9, fx25: 32, sound: 3, symbol: 4, txdelay: 45, tx_level: 2, comment, ambiguity: 3, mic_e: 5, telemetry: true, text_every: 2, reply: 0x21, reply_to: *b"VE7*\0\0\0\0\0", reply_text: reply_text(), retries: 1, sat_id: 25_544, sat_down: 14_582_500, sat_up: 14_582_500, sat_path: ferrite_app::aprs::PATH_CUSTOM, sat_custom }
    }

    fn reply_text() -> [u8; ferrite_app::aprs::REPLY_TEXT_LEN] {
        let mut t = [0u8; ferrite_app::aprs::REPLY_TEXT_LEN];
        t[..14].copy_from_slice(b"Away, back 5pm");
        t
    }

    /// The APRS record's payload as it is stored for `cfg`.
    fn aprs_payload(cfg: AprsCfg) -> Vec<u8> {
        let s = Store::mount(SimFlash::new(), NoData);
        assert!(s.request(Op::AprsCfg(cfg)));
        assert!(block(s.run(Job::AprsSave)));
        let c = settings::latest_of(&s.f, APRS_COPIES, APRS_PAYLOAD).unwrap().unwrap();
        let mut p = vec![0u8; c.len as usize];
        s.f.raw_read(c.at, &mut p).unwrap();
        p
    }

    /// The APRS settings a mount reads from a record holding `p`.
    fn mounted_with(p: &[u8]) -> AprsCfg {
        let s = Store::mount(SimFlash::new(), NoData);
        block(settings::save_to(&s.f, APRS_COPIES, p)).unwrap();
        Store::mount(s.into_parts().0, NoData).aprs_cfg()
    }

    /// A record from before each later setting (shorter) reads those as their defaults and the rest as stored:
    /// the path, digipeater, beacon after voice and SSID (APRS-26, APRS-30), the custom path, FX.25 (APRS-45), the
    /// sound, the symbol, TX delay and level (APRS-47), the comment and ambiguity (APRS-51), Mic-E (APRS-52).
    #[test]
    fn an_older_aprs_record_reads_later_settings_as_defaults() {
        let full = full_cfg();
        let p = aprs_payload(full);
        assert_eq!(p.len(), APRS_PAYLOAD);
        assert!(mounted_with(&p) == full, "a whole record reads back");
        let d = AprsCfg::DEFAULT;
        for len in [APRS_MORE, APRS_PATH, APRS_FX25, APRS_SOUND, APRS_SYMBOL, APRS_COMMENT, APRS_MIC_E, APRS_REPLY, APRS_RETRIES, APRS_RETRIES_REC] {
            let c = mounted_with(&p[..len]);
            let pick = |kept: bool, f: &dyn Fn(&AprsCfg) -> u32| if kept { f(&full) } else { f(&d) };
            assert_eq!((c.f5k, c.beacon, c.power), (full.f5k, full.beacon, full.power), "{len}: the first settings");
            assert_eq!(c.ssid as u32, pick(len >= APRS_PATH, &|x| x.ssid as u32), "{len}: SSID");
            assert_eq!(c.digi as u32, pick(len >= APRS_PATH, &|x| x.digi as u32), "{len}: digipeater");
            assert_eq!(c.after_voice as u32, pick(len >= APRS_PATH, &|x| x.after_voice as u32), "{len}: after voice");
            assert_eq!(c.custom == full.custom, len >= APRS_FX25, "{len}: custom path");
            // custom (3) is chosen only once the custom path itself is stored
            assert_eq!(c.path as u32, pick(len >= APRS_FX25, &|x| x.path as u32), "{len}: path");
            assert_eq!(c.fx25 as u32, pick(len > APRS_FX25, &|x| x.fx25 as u32), "{len}: FX.25");
            assert_eq!(c.sound as u32, pick(len > APRS_SOUND, &|x| x.sound as u32), "{len}: sound");
            let sym = len >= APRS_COMMENT;
            assert_eq!((c.symbol as u32, c.txdelay as u32, c.tx_level as u32), (pick(sym, &|x| x.symbol as u32), pick(sym, &|x| x.txdelay as u32), pick(sym, &|x| x.tx_level as u32)), "{len}: symbol");
            assert_eq!((c.comment == full.comment, c.ambiguity as u32), (len >= APRS_MIC_E, pick(len >= APRS_MIC_E, &|x| x.ambiguity as u32)), "{len}: comment");
            assert_eq!(c.mic_e as u32, pick(len >= APRS_REPLY, &|x| x.mic_e as u32), "{len}: Mic-E");
            let reply = if len >= APRS_RETRIES { (full.reply, full.reply_to, full.reply_text) } else { (d.reply, d.reply_to, d.reply_text) };
            assert!((c.reply, c.reply_to, c.reply_text) == reply, "{len}: auto reply (APRS-57)");
            assert_eq!(c.retries as u32, pick(len >= APRS_RETRIES_REC, &|x| x.retries as u32), "{len}: message retries (APRS-13.6)");
            assert_eq!((c.sat_id, c.sat_down, c.sat_up, c.sat_path), (d.sat_id, d.sat_down, d.sat_up, d.sat_path), "{len}: satellite binding defaults");
            assert!(c.sat_custom == d.sat_custom, "{len}: satellite custom path default");
        }
    }

    /// A 70 cm simplex APRS binding (437.550 MHz) is kept when the record is read back from flash.
    #[test]
    fn a_70_cm_satellite_binding_reads_back() {
        let mut cfg = full_cfg();
        cfg.sat_down = 43_755_000;
        cfg.sat_up = 43_755_000;
        let p = aprs_payload(cfg);
        assert!(mounted_with(&p) == cfg, "70 cm satellite binding reads back");
    }

    /// A record whose later bytes are out of range (a damaged record, or a value a newer build added) reads each of
    /// them as its default; the power is held to High, the digipeater to its own bits, the custom path kept only if
    /// it still checks (APRS-26), the SSID 0-15 (APRS-30), the ambiguity 0-4 (APRS-51), and a comment only when it
    /// is printable.
    #[test]
    fn a_damaged_aprs_record_reads_defaults() {
        let mut p = aprs_payload(full_cfg());
        p[3] = 9; // power
        p[APRS_MORE..APRS_MORE + 4].copy_from_slice(&[9, 0xFF, 2, 16]); // path, digi, after voice, SSID
        p[APRS_PATH..APRS_PATH + 3].copy_from_slice(b"!!!");
        p[APRS_FX25] = 17;
        p[APRS_SOUND] = 200;
        p[APRS_SYMBOL..APRS_SYMBOL + 3].copy_from_slice(&[200, ferrite_app::aprs::TXDELAY_MAX + 1, 3]);
        p[APRS_COMMENT] = 0x01;
        p[APRS_AMBIG] = 5;
        p[APRS_MIC_E] = 200;
        p[APRS_RETRIES] = 9; // APRS-13.6: 0-4 only
        p[APRS_SAT_ID..APRS_SAT_ID + 4].copy_from_slice(&1234u32.to_le_bytes());
        p[APRS_SAT_DOWN..APRS_SAT_DOWN + 4].copy_from_slice(&10u32.to_le_bytes()); // out of satellite bands
        p[APRS_SAT_UP..APRS_SAT_UP + 4].copy_from_slice(&20u32.to_le_bytes()); // and unequal
        p[APRS_SAT_PATH] = 200;
        p[APRS_SAT_CUSTOM..APRS_SAT_CUSTOM + 3].copy_from_slice(b"!!!");
        let c = mounted_with(&p);
        let d = AprsCfg::DEFAULT;
        assert_eq!((c.f5k, c.beacon, c.power), (28_878, 3, 2));
        assert_eq!((c.path, c.digi, c.after_voice, c.ssid), (d.path, 0x73, false, ferrite_app::aprs::SSID_DEFAULT));
        assert!(c.custom == d.custom && c.comment == d.comment);
        assert_eq!((c.fx25, c.sound, c.symbol, c.txdelay, c.tx_level, c.ambiguity, c.mic_e), (d.fx25, d.sound, d.symbol, d.txdelay, d.tx_level, 0, d.mic_e));
        assert_eq!(c.retries, d.retries, "message retries out of range: the default");
        assert_eq!((c.sat_id, c.sat_down, c.sat_up, c.sat_path), (d.sat_id, d.sat_down, d.sat_up, d.sat_path), "satellite binding out of range: the defaults");
        assert!(c.sat_custom == d.sat_custom, "satellite custom path out of range: none");
    }

    /// Zone names count from 1: "Zone 1", "Zone 10", "Zone 100", "Zone 512".
    #[test]
    fn new_zone_names() {
        let mut b = Buf::<16>::new();
        for (z, want) in [(0u16, &b"Zone 1"[..]), (9, b"Zone 10"), (99, b"Zone 100"), (511, b"Zone 512")] {
            zone_name(&mut b, z);
            assert_eq!(b.as_bytes(), want);
        }
    }

    /// Decision 542: China's default presets follow New Zealand's 2 m span (144-148, narrow/NFM) and keep
    /// 70 cm at 430-440; wide 70 cm and the European and North American presets are unchanged.
    #[test]
    fn china_default_presets() {
        let presets: Vec<RangePreset> = default_presets(Region::China).collect();
        let find = |name: &[u8]| presets.iter().find(|p| p.name.as_bytes() == name).copied().unwrap_or_else(|| panic!("no preset {}", String::from_utf8_lossy(name)));
        let two = find(b"2 m");
        assert_eq!((two.start, two.end), (mhz(144), mhz(148)));
        assert!(two.narrow, "2 m stays narrow in the tuple");
        let mut two_nfm = two;
        two_nfm.fold_bw();
        assert_eq!((two_nfm.mode, two_nfm.narrow), (1, true), "FM + narrow reads as NFM");
        let seventy = find(b"70 cm");
        assert_eq!((seventy.start, seventy.end), (mhz(430), mhz(440)));
        assert!(seventy.narrow);
        let mut seventy_nfm = seventy;
        seventy_nfm.fold_bw();
        assert_eq!((seventy_nfm.mode, seventy_nfm.narrow), (1, true));
        assert!(!presets.iter().any(|p| p.name.as_bytes() == b"PMR446"));

        for r in [Region::Us, Region::Canada, Region::Australia] {
            let p: Vec<RangePreset> = default_presets(r).collect();
            let seventy = p.iter().find(|p| p.name.as_bytes() == b"70 cm").unwrap();
            assert_eq!((seventy.start, seventy.end), (mhz(420), mhz(450)), "{r:?}");
        }
        let nz: Vec<RangePreset> = default_presets(Region::NewZealand).collect();
        let nz70 = nz.iter().find(|p| p.name.as_bytes() == b"70 cm").unwrap();
        assert_eq!((nz70.start, nz70.end), (mhz(430), mhz(440)));
        let eu: Vec<RangePreset> = default_presets(Region::Europe).collect();
        let eu2 = eu.iter().find(|p| p.name.as_bytes() == b"2 m").unwrap();
        assert_eq!((eu2.start, eu2.end), (mhz(144), mhz(146)));
        assert!(eu.iter().any(|p| p.name.as_bytes() == b"PMR446"));
    }

    /// Settings that outgrow the save buffer are refused whole rather than written in part.
    #[test]
    fn a_payload_too_big_is_refused() {
        let mut buf = [0u8; 4];
        let mut s = SliceSink { buf: &mut buf, len: 0, over: false };
        s.put(b"abc");
        s.put(b"de");
        assert!(s.over && s.len == 3);
        assert_eq!(&buf[..3], b"abc");
    }
}
