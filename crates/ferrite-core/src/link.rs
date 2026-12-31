//! The link protocol's wire format (manual chapter 29, LINK-1 – LINK-11; Appendix "Link protocol v1"): shared by
//! the radio, the simulators and the PC tools. Plain logic: framing, checksums, message and status numbers.
//!
//! On the wire a frame is its body COBS-encoded, then a 0x00 delimiter (0x00 never appears inside). The body is
//! `type, seq, payload..., crc16` with the CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF) of type, seq and
//! payload, little-endian. The PC sends requests (types 0x01-0x7F); the radio answers each one with type | 0x80,
//! the same seq, and a payload that starts with a [`Status`] byte: every frame is acknowledged (LINK-1).

/// The protocol version in `HELLO` and its answer (decision 385): 1, as Ferrite 0.9 will first release it. Until then
/// it changes without a new number and nothing older is kept: the radio and its apps go out together (0.8.5 reset
/// the old 3 to 1 and dropped the capability bits for what every radio has). A client refuses another number.
pub const PROTOCOL: u8 = 1;
/// The most payload in a frame (BLE chunks stay small: LINK-16).
pub const MAX_PAYLOAD: usize = 240;
/// The most body bytes: type, seq, payload, CRC.
pub const MAX_BODY: usize = MAX_PAYLOAD + 4;
/// The most bytes a frame takes on the wire: COBS adds one byte per 254, plus the delimiter.
pub const MAX_WIRE: usize = MAX_BODY + MAX_BODY / 254 + 2;
/// The build, as `HELLO` and `INFO` give it (LINK-35): what a bench tool checks before it keys (Dry TX on holds the
/// PA drive at 0) and before it uses a bench command such as `txtest` ([`build::BENCH`], decision 151).
pub mod build {
    /// Receive only: no transmit code (no `tx` feature).
    pub const RECEIVE: u8 = 0;
    /// Transmits (`--features tx`).
    pub const TX: u8 = 1;
    /// The retired tx-dry build (the PA drive held at 0 at build time; decision 193): no image sends it now, kept
    /// so the tools still name a radio that runs an older one.
    pub const TX_DRY: u8 = 2;
    /// A transmit build with Dry TX on (TX-48): the PA drive held at 0 until it is turned off on the radio, or (the
    /// `tx` build) the radio is powered off; the tx-bench build starts with it on (TX-48.1).
    pub const TX_DRY_ON: u8 = 3;

    /// Bit 7: the bench commands are in (the `bench` cargo feature: the bring-up and tx-bench builds; TERM-38). The
    /// low bits are the transmit kind above.
    pub const BENCH: u8 = 0x80;

    /// Bit 6: not an official release (SELF-5.1, decision 466: [`crate::OFFICIAL`] unset). Set rather than an
    /// "official" bit so a radio on an older release, which never sends it, still reads as official.
    pub const UNOFFICIAL: u8 = 0x40;

    /// The flag bits; what's left is the transmit kind.
    const FLAGS: u8 = BENCH | UNOFFICIAL;

    /// The byte for a build with or without transmit, Dry TX on or not (TX-48: counts only with transmit), with
    /// or without the bench commands.
    pub const fn of(tx: bool, dry_on: bool, bench: bool) -> u8 {
        let kind = match (tx, dry_on) {
            (true, true) => TX_DRY_ON,
            (true, false) => TX,
            (false, _) => RECEIVE,
        };
        kind | if bench { BENCH } else { 0 }
    }

    /// The byte as sent: [`UNOFFICIAL`] added unless `official` (SELF-5.1; the radio passes [`crate::OFFICIAL`]).
    pub const fn sent(b: u8, official: bool) -> u8 {
        if official { b } else { b | UNOFFICIAL }
    }

    /// Whether a build byte is an official release's (SELF-5.1).
    pub const fn official(b: u8) -> bool {
        b & UNOFFICIAL == 0
    }

    /// Whether the PA drive is held at 0 now: Dry TX on (TX-48), or an older radio's tx-dry build. What a bench
    /// tool needs before it keys.
    pub const fn dry(b: u8) -> bool {
        matches!(b & !FLAGS, TX_DRY | TX_DRY_ON)
    }

    /// Whether a build byte has the bench commands.
    pub const fn bench(b: u8) -> bool {
        b & BENCH != 0
    }

    /// Its transmit kind's name, as the tools print it (the bench and unofficial bits aside).
    pub const fn name(b: u8) -> &'static str {
        match b & !FLAGS {
            RECEIVE => "receive",
            TX => "tx",
            TX_DRY => "tx-dry",
            TX_DRY_ON => "tx+dry",
            _ => "unknown",
        }
    }
}

/// Answers carry the request's type with this bit set.
pub const ANSWER: u8 = 0x80;

/// Requests, PC to radio. The numbers are part of the published protocol: never reuse one.
pub mod msg {
    /// Start a session: protocol version, then the client's name. The answer's third byte says whether the session
    /// may go on (1) or must send `AUTH` first (0: the radio's PIN is set and this is Bluetooth, LINK-30).
    pub const HELLO: u8 = 0x01;
    /// Firmware version and what the radio holds.
    pub const INFO: u8 = 0x02;
    // 0x03 was TOKEN (approval tokens, dropped by decision 104): not reused.
    /// The radio's PIN as ASCII digits (4-6), on Bluetooth while one is set (LINK-30, LINK-31): Ok, `Refused`
    /// (wrong; it counts toward the radio's lockout, PIN-3), or `Busy` (locked out: wait).
    pub const AUTH: u8 = 0x04;
    /// Read part of a record: what, index, offset, length.
    pub const READ: u8 = 0x10;
    /// Write part of a record: what, index, offset, total length, bytes; applied when the last part arrives.
    pub const WRITE: u8 = 0x11;
    /// Delete a channel, zone or preset.
    pub const DELETE: u8 = 0x12;
    /// A write session of N records starts: the radio shows its progress (LINK-9).
    pub const BEGIN: u8 = 0x13;
    /// The write session ends.
    pub const END: u8 = 0x14;
    /// Which indexes hold a record (LINK-39): what; the answer is the index count (u16), then a bitmap, index i at
    /// bit `i % 8` of byte `i / 8`.
    pub const USED: u8 = 0x15;
    /// Whole records from an index on (LINK-40): what, first index (u16), count (u16). The answer is the next index
    /// to ask from (u16), then each record held, as many as fit: index (u16), length (u8), the record; empty
    /// indexes are skipped.
    pub const READ_MANY: u8 = 0x17;
    /// Several whole records in one frame (LINK-41): what, then each record as `READ_MANY` gives them (index,
    /// length, record). Applied in order, each as a `WRITE` of it would be; the answer's first byte after the
    /// status is how many were applied (a refusal is the next one's).
    pub const WRITE_MANY: u8 = 0x18;
    /// One request, its answers back to back (LINK-50, decision 285): the payload is another request's type
    /// (`READ_MANY`, `HEARD`, `MSGS`, `LOG_READ` or `UI`) and its payload. The radio answers with that request's
    /// answers in turn, each as its own frame, the first with this request's seq and each next one seq + 1 (so a
    /// frame lost on the way shows as a gap, and the PC asks again from the last it has): [`STREAM_MORE`] (| ANSWER) while more follow,
    /// `STREAM` (| ANSWER) for the last, each payload exactly the inner request's answer would be. Frames go only
    /// while the port has room, so the stream is flow-controlled by the link itself; any new request from the PC
    /// ends it. `bad argument` for another type.
    pub const STREAM: u8 = 0x19;
    /// A `STREAM` answer that more follow (radio to PC only, with [`super::ANSWER`]).
    pub const STREAM_MORE: u8 = 0x1A;
    /// The event log, newest first (LINK-42): before (u32: records with a lower sequence number; 0xFFFFFFFF from
    /// the newest), then optionally the most to send (u8, 0: as many as fit). The answer: the next sequence number
    /// (u32), the records held (u16), how many follow (u8), then each ([`LOG_FIXED`] bytes, the position if it
    /// has one, then the name and the text, each a length and the bytes).
    pub const LOG_READ: u8 = 0x40;
    /// A slot's working fields, read or changed as the keypad would (LINK-33): the slot (0-2), then optionally a
    /// [`super::slot`] mask and its fields in bit order. The answer is the slot as it is after.
    pub const SLOT: u8 = 0x16;
    /// Propose a faster cable rate (LINK-11).
    pub const BAUD: u8 = 0x20;
    /// Restart into the bootloader, for a firmware update (LINK-24): the cable, or a Bluetooth session that may go
    /// on (LINK-30); refused while transmitting. The answer goes out first, then the radio saves, goes quiet and
    /// resets.
    pub const REBOOT: u8 = 0x21;
    /// A terminal command line (LINK-34, chapter 37): run as the terminal's command line runs it. The answer is
    /// its output: a byte, 1 if more follows (ask with [`MORE`]), then text, lines ending in `\n`; or `invalid` and
    /// the terminal's refusal. A new `CMD` ends one still running.
    pub const CMD: u8 = 0x31;
    /// The running command's next output, as `CMD`'s answer; 1 with no text: the radio is still working on it, ask
    /// again shortly. Nothing running: 0 and no text.
    pub const MORE: u8 = 0x32;
    /// A key on the radio (LINK-19, LINK-20): the key, then what it does ([`super::key`]). The keypad and side keys
    /// by stock's key code with a press type (LINK-19), the knob ([`super::key::KNOB`]), or remote PTT
    /// ([`super::Ptt`], LINK-20); anything else answers `bad argument`.
    pub const KEY: u8 = 0x30;
    /// What the screen shows (LINK-19's readback, decision 150): as `CMD` `ui`, its text in lines (the screen, the
    /// status bar, the home cards or the list's rows, the hint bar, a toast), `MORE` for the rest. An optional
    /// byte: 0 the state, 1 the key names (`ui keys`).
    pub const UI: u8 = 0x33;
    /// The radio's state as one fixed record (LINK-67, decision 373): the radio, then each slot ([`super::state`]);
    /// no payload. Also pushed by `SUBSCRIBE`'s [`super::event::SUB_STATE`].
    pub const STATE: u8 = 0x34;
    /// Tunes a slot by command (LINK-68, decision 373): the slot, an op ([`super::tune`]) and its argument, through
    /// the keypad's paths and checks; answered as `SLOT`'s read, or `invalid` and the reason (nothing changed).
    pub const TUNE: u8 = 0x35;
    /// Sends a position beacon now (LINK-69), as the radio's Beacon now does (APRS-17.8, the same checks): no
    /// payload; `invalid` and the reason when it can't ("APRS and beacons off", "KISS on: the app sends", no
    /// callsign).
    pub const BEACON: u8 = 0x36;
    /// The phone's position (LINK-72, decision 388): latitude, longitude (i32 each, 1e-7 degree), altitude (i16,
    /// metres; 0x7FFF unknown), accuracy (u16, metres), age (u16, seconds when sent). The radio uses it while fresh
    /// when it has no fix of its own (GPS-3.1), for Nearby, distances and the map; never on air. 14 bytes, else
    /// `bad argument`; out of range `invalid`.
    pub const PHONE_POS: u8 = 0x37;
    /// Events this session wants pushed (LINK-46): a [`super::event`] mask (0 ends them), then optionally the
    /// state's least gap in 100 ms units and flags ([`super::event::RENEW`]). Answer: the mask and the retired Live
    /// View dictionary's version (kept at 1; the stream's UI sequence byte is no longer sent with the mask).
    pub const SUBSCRIBE: u8 = 0x50;
    /// Radio to PC only, unasked: a frame of this type (below 0x80: the radio sends no requests, so it is never an
    /// answer) with the session's own event counter as its seq, the payload an [`super::event`] kind and its bytes
    /// (LINK-46). Sent by the PC as a request: answered `unknown type` as any other.
    pub const EVENT: u8 = 0x51;
    /// The APRS heard list (LINK-44): from an index (u8); the count, then as many stations as fit. LINK-70: then
    /// optionally a maximum age (u16, minutes; 0 none): the count, the stations and the index are then those heard
    /// within it.
    pub const HEARD: u8 = 0x52;
    /// APRS messages, in and out, newest first (LINK-44): from an index (u16); the count (u16), then as many as fit.
    pub const MSGS: u8 = 0x53;
    /// Send an APRS message (LINK-45): to (length, text), the message (length, text); queued as the radio's
    /// compose queues it.
    pub const MSG_SEND: u8 = 0x54;
    /// Stop sending one of our APRS messages (LINK-49, APRS-13.1): to (length, text), the message (length, text);
    /// the newest of ours to that station with that text still being tried stops, kept as cancelled.
    pub const MSG_STOP: u8 = 0x55;
    /// Delete one APRS message (LINK-52, APRS-46.1): flags (1: one to us), the station (length, text: from, or
    /// to), the message (length, text); the newest that matches goes, as the radio's own Delete message.
    pub const MSG_DELETE: u8 = 0x59;
    /// Mark APRS messages read (LINK-52.1, INBOX-7.1): the station (length, text); every unread message to us from it
    /// (any case) is read, with its log entry, as opening it on the radio does; an empty station reads them all, as
    /// Mark all read does (APRS-46). The answer: how many were read (u8). A `MSGS` state event follows for each one
    /// subscribers watch (LINK-46).
    pub const MSG_READ: u8 = 0x5A;
    /// Receive audio to the PC (LINK-13.1, LINK-13.4): the cable only; payload one byte, 1 to listen (12 kHz µ-law,
    /// decision 330), 0 to stop
    /// (2 or 3: the bench's raw stream at 12 or 16 kHz, LINK-13.9).
    /// The answer carries the stream's rate (u16) and a block's samples (u16). Listening ends with the session
    /// (a `HELLO`, the session going quiet, a new connection): never on by itself (LINK-13.5).
    pub const AUDIO: u8 = 0x56;
    /// A block of receive audio, pushed unasked while listening ([`crate::rxaudio`]): seq (u16), the slot heard
    /// (0xFF none), flags (1: squelch open), then the µ-law codes, a byte a sample; with no codes, a keep-alive while nothing is heard. Never compressed (LINK-51), nor counted there.
    pub const AUDIO_DATA: u8 = 0x57;
    /// A block of the bench's raw receive audio (LINK-13.9, `AUDIO` 2 or 3 in a bench build; [`crate::rawaudio`]):
    /// seq (u16), the first sample's index (u32), the slot heard, flags, then 152 samples of 12 bits, two in three
    /// bytes. Pushed unasked, every block whatever the squelch; never compressed, as `AUDIO_DATA`.
    pub const AUDIO_RAW: u8 = 0x58;
    /// The way back to stock (BACKUP-7, LINK-4, LINK-8; [`crate::restore`]): the cable only. `START` stops the radio
    /// and hands the cable to the restore until it resets; erase, program and CRC requests follow, then `FINISH`.
    pub const STOCK_RESTORE: u8 = 0x60;
    /// LINK-59 (decision 333): the SPI flash's data range read raw, bytes or a CRC ([`super::data`]): Console's
    /// backup before an update moves data to another layout.
    pub const DATA_READ: u8 = 0x61;
    /// LINK-60: the data range written raw, a sector erased or bytes programmed, and the layout header stamped last
    /// ([`super::data`]): the cable only.
    pub const DATA_WRITE: u8 = 0x62;
    /// The radio's clock (LINK-65, GPS-23): with a payload, UTC seconds (u32) set it as 0 6 6 does by hand (GPS time
    /// takes over at the next fix while 0 6 6 says "from GPS"); empty, it is read. The answer either way: UTC seconds
    /// now (u32, 0 while the radio has no time), then its source (u8: 0 none, 1 GPS, 2 set by hand or the link).
    /// Only from
    pub const CLOCK: u8 = 0x63;
    /// The SI4732's SSB patch into a radio already on Ferrite (HF-18, LINK-8, LINK-73; [`super::ssb`]): Console takes
    /// it from the owner's stock .BTF and sends it in records; only the Storage task writes it, to its own region.
    pub const SSB_WRITE: u8 = 0x64;
    /// The tile map image's state (APRS map v2, §10; [`super::map`]): the 13-byte record `state, version, ntiles,
    /// generation, total_len, error`.
    pub const MAP_INFO: u8 = 0x65;
    /// The tile map image written through its own path (APRS map v2, §10; [`super::map`]): the cable only, never
    /// `DATA_WRITE`; only the Storage task writes the `MAP` region.
    pub const MAP_WRITE: u8 = 0x66;
    /// FR-2: a read-only four-timestamp clock measurement (empty payload; see [`super::time`]). The answer carries
    /// the receive tick T2, the commit tick T3 and the unified clock at each.
    pub const TIME_SYNC: u8 = 0x67;
    /// FR-4/FR-5/FR-6: a manual clock setting (see [`super::time`]); applied at the frame's receive tick T2
    /// through the same GPS protection / manual override state machine as `0 6 6`.
    pub const TIME_SET: u8 = 0x68;
}

/// `DATA_READ` and `DATA_WRITE` (LINK-59 – LINK-62, decision 333): their ops and limits. Both refuse calibration
/// (0x00F000-0x00FFFF) and the update area (0x300000 up) by construction ([`allowed`]); a write also stays inside
/// [`crate::layout::WRITABLE`], which is the same range.
pub mod data {
    use crate::layout::{CALIBRATION, DATA};

    /// `DATA_READ`: address (u32), length (u8, 1 to [`READ_MAX`]); the answer is the bytes.
    pub const READ: u8 = 0;
    /// `DATA_READ`: address (u32), length (u32, up to the data range's end); the answer is the CRC-32 (u32) of the
    /// bytes, as the layout header's (CRC-32/ISO-HDLC: reflected, poly 0xEDB88320, init and final XOR 0xFFFFFFFF).
    pub const CRC: u8 = 1;
    /// `DATA_WRITE`: the 4 KB sector at an address (u32, a multiple of 4096) erased.
    pub const ERASE: u8 = 0;
    /// `DATA_WRITE`: address (u32), then 1 to [`PROGRAM_MAX`] bytes programmed, all inside one 256-byte page, into
    /// erased bytes (NOR: a program only clears bits).
    pub const PROGRAM: u8 = 1;
    /// `DATA_WRITE`: layout version (u16, this firmware's): the layout header written (its sector erased first;
    /// magic, version, CRC), then the radio restarts and mounts it. The last write of an update (LINK-62).
    pub const STAMP: u8 = 2;
    /// `DATA_WRITE`: the part the installer writes next and how many (u8 each, 1 to 255, the first at most the
    /// second): nothing written, the Updating page shows "Part 2 of 4" (UPD-16.2).
    pub const PART: u8 = 3;
    /// The most bytes a `DATA_READ` answers.
    pub const READ_MAX: usize = 232;
    /// The most bytes one `PROGRAM` carries (a quarter page: an aligned chunk never crosses a page).
    pub const PROGRAM_MAX: usize = 64;
    pub const PAGE: u32 = 256;
    pub const SECTOR: u32 = 4096;

    /// Whether `len` bytes at `addr` may be read or written raw: inside the data range (below the update area),
    /// none of them calibration's.
    pub fn allowed(addr: u32, len: u32) -> bool {
        let end = addr as u64 + len as u64;
        len > 0 && end <= DATA.end as u64 && (end <= CALIBRATION.start as u64 || addr >= CALIBRATION.end)
    }
}

/// `SSB_WRITE` (HF-18, LINK-73, decision 457): the SSB patch sent over the link, in records, to the store's SSB region
/// (`layout::SSB_PATCH`); the same checks as the flasher's bundle at boot ([`crate::ssb`]).
pub mod ssb {
    /// Length (u32) and SHA-256 (32 bytes) of the patch to come. The answer's byte: 1 the same patch is stored and
    /// verified (nothing written, nothing more to send), 0 the region is erased for it.
    pub const BEGIN: u8 = 0;
    /// Offset in the patch (u16, a multiple of 8), then 8 to [`PROGRAM_MAX`] bytes: whole 8-byte records, each led
    /// by 0x15 or 0x16 (0x15 at offset 0), inside the length `BEGIN` gave.
    pub const PROGRAM: u8 = 1;
    /// Nothing: the store hashes what it holds and writes the header only if it matches `BEGIN`'s length and hash.
    pub const FINISH: u8 = 2;
    /// Nothing: `busy` while the store still has writes to make; else stored (u8: 0 none, 1 a verified patch), then
    /// its SHA-256 (32 bytes) when 1.
    pub const CHECK: u8 = 3;
    /// The most patch bytes one `PROGRAM` carries (the store's queue holds a raw write's 64 bytes per job).
    pub const PROGRAM_MAX: usize = 64;

    /// `BEGIN`'s payload.
    pub fn begin(len: u32, sha: &[u8; 32]) -> [u8; 37] {
        let mut b = [0u8; 37];
        b[0] = BEGIN;
        b[1..5].copy_from_slice(&len.to_le_bytes());
        b[5..].copy_from_slice(sha);
        b
    }

    /// `PROGRAM`'s payload for `bytes` at `off` into `out` (at least 3 + `bytes.len()` long): its length.
    pub fn program(off: u16, bytes: &[u8], out: &mut [u8]) -> usize {
        out[0] = PROGRAM;
        out[1..3].copy_from_slice(&off.to_le_bytes());
        out[3..3 + bytes.len()].copy_from_slice(bytes);
        3 + bytes.len()
    }

    /// A `PROGRAM`'s piece is whole records, each a patch download's (0x15 a block's first, 0x16 the rest), the
    /// patch's first a 0x15, and it ends within `len`.
    pub fn piece_ok(off: u32, bytes: &[u8], len: u32) -> bool {
        let n = bytes.len();
        off.is_multiple_of(8)
            && n.is_multiple_of(8)
            && (8..=PROGRAM_MAX).contains(&n)
            && off + n as u32 <= len
            && (off != 0 || bytes[0] == 0x15)
            && bytes.chunks(8).all(|r| r[0] == 0x15 || r[0] == 0x16)
    }
}

/// APRS map v2 §10: `MAP_WRITE`'s operations, its status and error codes, and the image status `MAP_INFO` gives.
pub mod map {
    use crate::tmap::image::{Header, Read, VERSION};

    /// Begin an image: version, total length, generation and the image's whole CRC-32.
    pub const BEGIN: u8 = 0;
    /// The next image bytes: offset, then 1 to [`PROGRAM_MAX`] bytes.
    pub const PROGRAM: u8 = 1;
    /// The 64-byte header, written only once the image hashes to what `BEGIN` gave.
    pub const FINISH: u8 = 2;
    /// Stop writing: the old header is already gone, so the image is invalid.
    pub const ABORT: u8 = 3;
    /// The most image bytes one `PROGRAM` carries (the store's queue holds a raw write's 64 bytes per job).
    pub const PROGRAM_MAX: usize = 64;

    /// `MAP_INFO`'s state: no valid image (erased or half written).
    pub const STATE_INVALID: u8 = 0;
    /// `MAP_INFO`'s state: a whole image whose header checks.
    pub const STATE_VALID: u8 = 1;
    /// `MAP_INFO`'s state: a map write is under way in the store.
    pub const STATE_WRITING: u8 = 2;
    /// `MAP_INFO`'s error: none.
    pub const ERR_NONE: u8 = 0;
    /// `MAP_INFO`'s error: a flash erase or program failed.
    pub const ERR_FLASH: u8 = 1;
    /// `MAP_INFO`'s error: the image read back didn't hash to the CRC `BEGIN` declared.
    pub const ERR_CRC: u8 = 2;
    /// `MAP_INFO`'s error: the write was aborted.
    pub const ERR_ABORTED: u8 = 3;

    /// One `MAP_WRITE` request; `parse` checks its shape.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum MapWrite {
        Begin { version: u8, total_len: u32, generation: u32, crc: u32 },
        Program { off: u32, len: u8, bytes: [u8; PROGRAM_MAX] },
        Finish { header: [u8; 64] },
        Abort,
    }

    impl MapWrite {
        /// A request's payload: `BEGIN` `[op, version, total_len, generation, crc]`, `PROGRAM` `[op, off, 1..=64
        /// bytes]`, `FINISH` `[op, header 64 B]` or `ABORT` `[op]`, each number little-endian; None when the length
        /// or the op doesn't match. PROGRAM's unused bytes are 0xFF (erased flash).
        #[allow(clippy::result_unit_err)] // APRS map v2 §10: the shape check has no error payload
        pub fn parse(p: &[u8]) -> Result<MapWrite, ()> {
            match p {
                [BEGIN, version, l0, l1, l2, l3, g0, g1, g2, g3, c0, c1, c2, c3] => Ok(MapWrite::Begin {
                    version: *version,
                    total_len: u32::from_le_bytes([*l0, *l1, *l2, *l3]),
                    generation: u32::from_le_bytes([*g0, *g1, *g2, *g3]),
                    crc: u32::from_le_bytes([*c0, *c1, *c2, *c3]),
                }),
                [PROGRAM, o0, o1, o2, o3, bytes @ ..] if !bytes.is_empty() && bytes.len() <= PROGRAM_MAX => {
                    let mut b = [0xFFu8; PROGRAM_MAX];
                    b[..bytes.len()].copy_from_slice(bytes);
                    Ok(MapWrite::Program { off: u32::from_le_bytes([*o0, *o1, *o2, *o3]), len: bytes.len() as u8, bytes: b })
                }
                [FINISH, header @ ..] if header.len() == 64 => {
                    let mut h = [0u8; 64];
                    h.copy_from_slice(header);
                    Ok(MapWrite::Finish { header: h })
                }
                [ABORT] => Ok(MapWrite::Abort),
                _ => Err(()),
            }
        }
    }

    /// `MAP_INFO`'s answer: state, version, tile count (u16), generation (u32), image length (u32) and error; all
    /// little-endian. While a write runs it says so with no header fields; once idle, a header that loads fills
    /// them in and anything else is invalid with zeros.
    pub fn info(read: Read, writing: bool, error: u8) -> [u8; 13] {
        let mut b = [0u8; 13];
        b[1] = VERSION as u8;
        if writing {
            b[0] = STATE_WRITING;
        } else {
            match Header::load(read) {
                Ok(h) => {
                    b[0] = STATE_VALID;
                    b[2..4].copy_from_slice(&h.ntiles.to_le_bytes());
                    b[4..8].copy_from_slice(&h.generation.to_le_bytes());
                    b[8..12].copy_from_slice(&h.total_len.to_le_bytes());
                }
                Err(_) => b[0] = STATE_INVALID,
            }
        }
        b[12] = error;
        b
    }
}

/// `HELLO`'s capability byte, after the build (LINK-35.2): only what differs by build or by session (decision 385;
/// everything else in the protocol every radio has).
pub mod caps {
    /// This session's frames are compressed from the `HELLO` answer on (LINK-51): set only when the `HELLO` asked
    /// (bit 0 of its first reserved byte) and the radio's one compression block was free.
    pub const LZ: u8 = 1;
    /// `AUDIO` (LINK-13.4): receive audio over this port (the cable only).
    pub const AUDIO: u8 = 2;
    /// The line commands answer: `CMD` (LINK-34) and the terminal's command line. Without it (a user build,
    /// decision 347) `CMD` is refused and Console uses the records alone.
    pub const LINE_CMDS: u8 = 4;
    /// The radio reads v3 name pointers and the `NAME_POOL` / `FONT_PACK` / `NAME_MARK` records (CHANUTF).
    pub const CHAN_UTF8: u8 = 8;
    /// The radio takes `MAP_INFO` and `MAP_WRITE` (APRS map v2 §10): the tile map written through its own path.
    pub const MAP: u8 = 16;
    /// FR-2/FR-4: `TIME_SYNC` and `TIME_SET` are in.
    pub const TIME_SYNC: u8 = 32;
}

/// `SUBSCRIBE`'s mask and `EVENT`'s kinds (LINK-46, LINK-48).
pub mod event {
    /// Mask bits.
    pub const SUB_HEARD: u8 = 1;
    pub const SUB_MSGS: u8 = 2;
    /// Retired (LINK-47, LINK-48): the old Live View UI event stream. Kept for the wire layout; a `SUBSCRIBE` with
    /// this bit is refused with [`super::Status::UnknownType`].
    pub const SUB_UI: u8 = 4;
    /// New event log entries (LINK-57).
    pub const SUB_LOG: u8 = 8;
    /// The radio state (LINK-67): [`STATE`] events with the parts that changed.
    pub const SUB_STATE: u8 = 16;
    /// The channels, zones or range presets changed (LINK-71): [`LISTS`] events.
    pub const SUB_LISTS: u8 = 32;
    /// `SUBSCRIBE`'s flags bit: keep the subscription as it is (a keepalive); without it a new subscription starts
    /// over with the whole state.
    pub const RENEW: u8 = 1;
    /// Retired (LINK-19.5, LINK-48): the old Live View sent the screen as drawn, its `t` lines. Kept for the wire
    /// layout; ignored now.
    pub const TEXTS: u8 = 2;
    /// The retired Live View dictionary's version, the second byte of `SUBSCRIBE`'s answer: kept at 1 for older
    /// Consoles and the wire format (the stream itself is never sent).
    pub const DICT_VERSION: u8 = 1;
    /// Kinds: a station heard (the count, then the station as `HEARD` gives it).
    pub const HEARD: u8 = 1;
    /// A new message, in or out (the count, then the message as `MSGS` gives it).
    pub const MSG: u8 = 2;
    /// A message's state changed: acked, retrying, failed, read.
    pub const MSG_STATE: u8 = 3;
    /// Retired (LINK-47): the old Live View UI compact state or delta. Never sent now; kept for the wire layout.
    pub const UI: u8 = 4;
    /// A new event log entry (LINK-57): the record as `LOG_READ` gives it (its sequence number first).
    pub const LOG: u8 = 5;
    /// The radio state (LINK-67): a parts mask ([`super::state::PART_RADIO`], then a bit per slot from
    /// [`super::state::PART_SLOT`]), then those parts in that order, as `STATE`'s record lays them out. The first
    /// after a subscription has them all.
    pub const STATE: u8 = 6;
    /// LINK-71: the channels ([`super::what::CHANNEL`]), zones or range presets changed: what (u8), then the new lists
    /// generation (u32), as `HELLO` ends with it. Once writing has been quiet for [`LISTS_QUIET_MS`]: one for a
    /// `WRITE_MANY` of many records.
    pub const LISTS: u8 = 7;
    /// APRS soft restart finished (an APRS subscription only; empty payload): the heard list, messages and APRS
    /// settings may have been restored from flash and the Console should read them again. Older Consoles see an
    /// unknown kind, ignore it, and keep their event sequence in step.
    pub const APRS_RESET: u8 = 8;
    pub const LISTS_QUIET_MS: u32 = 500;
    /// The UI's least gap by default: Bluetooth 500 ms, the cable 200 ms; at least 100 ms.
    pub const UI_GAP_BT_MS: u32 = 500;
    pub const UI_GAP_CABLE_MS: u32 = 200;
    /// Events' bytes a second at most, and the most saved up: Bluetooth leaves room for the answers in its ~280
    /// (LINK-36).
    pub const RATE_BT: u32 = 200;
    /// Bluetooth at its unlocked 115200 (LINK-25.1): the module passes about 1.6 KB/s (research/ble-speed.md);
    /// the events take 1 KB/s of it, the rest for the answers. The screen as drawn (LINK-19.5) needs it.
    pub const RATE_BT_FAST: u32 = 1000;
    pub const RATE_CABLE: u32 = 4000;
    /// The cable while its session listens (LINK-13.6, decision 331): the audio's ~12.6 KB/s comes first, so the
    /// events (the Live View) take less of the ~23 KB/s 230400 carries, leaving room for the answers.
    pub const RATE_CABLE_LISTEN: u32 = 3000;
    pub const BURST: u32 = 300;

    /// Events' bytes a second on this port: the cable (`listening`: its session takes receive audio), or Bluetooth
    /// (`fast`: at its unlocked rate).
    pub const fn rate(cable: bool, fast: bool, listening: bool) -> u32 {
        match (cable, listening, fast) {
            (true, true, _) => RATE_CABLE_LISTEN,
            (true, false, _) => RATE_CABLE,
            (false, _, true) => RATE_BT_FAST,
            (false, _, false) => RATE_BT,
        }
    }
    /// Events stop when the session has sent nothing for this long ([`super::msg::SUBSCRIBE`] with
    /// [`RENEW`] keeps them going).
    pub const QUIET_MS: u32 = 10_000;
}

/// A `LOG_READ` record's fixed part (LINK-42): sequence number (u32), seconds ago (u32), source (u8), slot (u8),
/// flags (u8: [`LOG_UNREAD`], [`LOG_POS`], [`LOG_LONG`], [`LOG_PART`]), frequency (u32, 10 Hz), id (u32), x (u16),
/// y (u16).
pub const LOG_FIXED: usize = 23;
/// A `LOG_READ` record's flags: not yet read on the radio.
pub const LOG_UNREAD: u8 = 1;
/// The record has a position: latitude and longitude (i32 each, degrees x 1e7) follow the fixed part.
pub const LOG_POS: u8 = 2;
/// DEC-4.5: a long page's first record: its text goes on in later records (newer sequence numbers, the same
/// source and id, [`LOG_PART`]).
pub const LOG_LONG: u8 = 4;
/// DEC-4.5: a long page's later part, never a page of its own: its text follows the earlier parts'. Its number,
/// 1 to 3, is in bits 4-5 ([`LOG_PART_SHIFT`]).
pub const LOG_PART: u8 = 8;
/// Where a [`LOG_PART`] record's part number sits in the flags.
pub const LOG_PART_SHIFT: u8 = 4;

/// The radio state record (LINK-67, decision 373), all little-endian: the radio's part ([`RADIO_LEN`] bytes), then
/// one part per slot ([`SLOT_LEN`] bytes each, A to C).
///
/// The radio: version ([`VERSION`]), the active slot, [`flags`](TX) (u8), battery % (u8), battery mV (u16), GPS
/// (u8: 0 off, 1 searching, 2 fix), satellites (u8), latitude and longitude (i32 each, degrees x 1e7: the fix,
/// else the fixed position; [`NO_POS`] for both without one).
///
/// A slot: flags (u8: [`ON_CHANNEL`] ...), channel (u16, 0-based; [`NONE`] on its VFO), zone (u16; [`NONE`] on a
/// VFO, [`LOCAL`] for Local), frequency (u32, 10 Hz: what it receives now, a scan's step), mode (u8, the slot
/// modes: 0 FM, 1 NFM, 2 AM, 6 WFM), power (u8: 0 low, 1 mid, 2 high), signal (i16, dBm, while the squelch is
/// open; [`NO_SIGNAL`] else), name (16 bytes, 0-padded: the channel's, or the broadcast's RDS station name).
pub mod state {
    pub const VERSION: u8 = 1;
    pub const RADIO_LEN: usize = 16;
    pub const SLOT_LEN: usize = 29;
    pub const LEN: usize = RADIO_LEN + 3 * SLOT_LEN;
    pub const NAME_LEN: usize = 16;
    /// The event's parts mask: the radio's part, then slot A's (`PART_SLOT << 0`), B's, C's.
    pub const PART_RADIO: u8 = 1;
    pub const PART_SLOT: u8 = 2;
    pub const PART_ALL: u8 = 0x0F;
    /// The radio's flags: transmitting, Dry TX on (MENU 0 8 8 5), the keys locked, the battery low.
    pub const TX: u8 = 1;
    pub const DRY: u8 = 2;
    pub const LOCKED: u8 = 4;
    pub const BATTERY_LOW: u8 = 8;
    /// A slot's flags.
    pub const ON_CHANNEL: u8 = 1;
    pub const SCANNING: u8 = 2;
    pub const OPEN: u8 = 4;
    pub const TRANSMITTING: u8 = 8;
    pub const APRS: u8 = 16;
    pub const BROADCAST: u8 = 32;
    pub const MUTED: u8 = 64;
    pub const OFF: u8 = 128;
    pub const NONE: u16 = 0xFFFF;
    pub const LOCAL: u16 = 0xFFFE;
    pub const NO_POS: i32 = i32::MAX;
    pub const NO_SIGNAL: i16 = i16::MIN;
}

/// `TUNE`'s ops (LINK-68, decision 373), each as the keypad does it on home with the slot active, then the slot
/// made active again only if it was.
pub mod tune {
    /// u16: the channel by number (0-based), as typing it on a channel slot (CHAN-21); an empty number or an HF
    /// channel is refused.
    pub const CHANNEL: u8 = 1;
    /// i8 (-100 to 100, not 0): ▲▼ that many times: the next channel in the zone, or the VFO by its step (the FM
    /// step on a broadcast VFO).
    pub const STEP: u8 = 2;
    /// i8 (-20 to 20, not 0): ◀▶ that many times: the next zone with a channel, or the VFO's next band.
    pub const GROUP: u8 = 3;
    /// u16: the zone's first channel (0-based zone; 0xFFFE Local), as picking it in the zone list.
    pub const ZONE: u8 = 4;
    /// u8: 1 starts a scan as SIDE2 does (the scan screen opens), 0 stops it.
    pub const SCAN: u8 = 5;
    /// u8: 0 on, 1 muted, 2 off: the slot's quick mute and off as \* sets them (HOME-15, HOME-15.1), on any slot.
    pub const QUIET: u8 = 6;
}

/// `SLOT`'s mask (LINK-33): which fields follow, in this order.
pub mod slot {
    /// The VFO's frequency, u32 in 10 Hz.
    pub const FREQ: u8 = 1;
    /// u8: 0 FM, 1 NFM, 2 AM.
    pub const MODE: u8 = 2;
    /// u8: 0 low, 1 mid, 2 high.
    pub const POWER: u8 = 4;
    /// u16, CHAN-3's tone word (the tone decoded).
    pub const RX_TONE: u8 = 8;
    /// u16 (the tone sent).
    pub const TX_TONE: u8 = 16;
    /// No bytes: to the slot's VFO (V/M), before the frequency.
    pub const VFO: u8 = 32;
    /// No bytes: make it the active slot (the SLOT key), after the rest.
    pub const ACTIVE: u8 = 64;
    /// i32 then u8, as the answer gives them: the signed shift in 10 Hz (0 simplex) and 0, or the split's TX
    /// frequency and 1 (MENU 5's paths; LINK-33).
    pub const OFFSET: u8 = 128;
    /// The answer's flags byte.
    pub const SPLIT: u8 = 1;
    pub const APRS: u8 = 2;
    pub const SCANNING: u8 = 4;
}

/// `KEY`'s payload: the key, its action, then the action's own bytes.
///
/// LINK-19: a keypad or side key is its stock key code (0-21: `keys::MAP`; PF1 0, PF2 1), then [`UP`], [`DOWN`],
/// [`SHORT`] or [`LONG`]; the knob is [`KNOB`], then the steps (i8, +1 a click clockwise, at most
/// [`KNOB_MAX`] either way). The PTT codes (24-26) are never keys here: transmit is remote PTT's alone (LINK-20).
pub mod key {
    /// A keypad key let go (as remote PTT's [`OFF`]).
    pub const UP: u8 = 0;
    /// A keypad key pressed and held, until [`UP`] (or 30 s: [`HOLD_MAX_MS`]).
    pub const DOWN: u8 = 1;
    /// Pressed and let go: a short press (KEY-3).
    pub const SHORT: u8 = 2;
    /// Held to the long press (KEY-3: 700 ms), then let go: the radio lets it go [`LONG_HOLD_MS`] after the
    /// answer, and answers `busy` to keys until then.
    pub const LONG: u8 = 3;
    /// How long a remote long press is held.
    pub const LONG_HOLD_MS: u32 = 750;
    /// A remote key held down longer than this is let go.
    pub const HOLD_MAX_MS: u32 = 30_000;
    /// The knob: then the steps, an i8.
    pub const KNOB: u8 = 0x81;
    /// The most knob steps in one `KEY`.
    pub const KNOB_MAX: i8 = 20;
    /// The last keypad code (stock's 0-21); 24 up are the PTTs, never keys here.
    pub const LAST_CODE: u8 = 21;
    /// Remote PTT (LINK-20). Actions [`ON`] (then the slot), [`ALIVE`], [`OFF`].
    pub const PTT: u8 = 0x80;
    /// Unkey: always `ok`, keyed or not, so a PC can send it whatever happened.
    pub const OFF: u8 = 0;
    /// Key up, with every transmit check a PTT press has; then a byte: the slot ([`ACTIVE`], or 0-2 for A-C).
    /// `ok` and the slot keyed, or `invalid` and the reason as text.
    pub const ON: u8 = 1;
    /// Keepalive: at least every [`KEEPALIVE_MS`] or the radio unkeys (no keepalive, no transmit). `ok` while
    /// keyed; `invalid` and why it ended once it has.
    pub const ALIVE: u8 = 2;
    /// The slot byte for "the active slot", as PTT A and the side connector key it (KEY-7).
    pub const ACTIVE: u8 = 0xFF;
    /// No keepalive for this long, and the radio unkeys (LINK-20).
    pub const KEEPALIVE_MS: u32 = 2000;
}

/// Remote PTT, as `KEY`'s payload carries it (LINK-20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ptt {
    /// Key up: the slot ([`key::ACTIVE`], or 0-2).
    On(u8),
    Alive,
    Off,
}

impl Ptt {
    /// The `KEY` payload; its length.
    pub fn encode(self, out: &mut [u8; 3]) -> usize {
        out[0] = key::PTT;
        match self {
            Ptt::On(slot) => {
                (out[1], out[2]) = (key::ON, slot);
                3
            }
            Ptt::Alive => {
                out[1] = key::ALIVE;
                2
            }
            Ptt::Off => {
                out[1] = key::OFF;
                2
            }
        }
    }

    /// A `KEY` payload: None if it isn't remote PTT, or is malformed (`ON` with no slot, or a slot past C).
    pub fn decode(p: &[u8]) -> Option<Ptt> {
        if p.first() != Some(&key::PTT) {
            return None;
        }
        match (p.get(1).copied()?, p.get(2).copied()) {
            (key::OFF, _) => Some(Ptt::Off),
            (key::ALIVE, _) => Some(Ptt::Alive),
            (key::ON, Some(s)) if s == key::ACTIVE || s < 3 => Some(Ptt::On(s)),
            _ => None,
        }
    }
}

/// What a `READ`, `WRITE` or `DELETE` is about.
pub mod what {
    /// The radio-wide settings, one record (index 0).
    pub const SETTINGS: u8 = 1;
    /// A channel by number, 0-999.
    pub const CHANNEL: u8 = 2;
    /// A zone by number.
    pub const ZONE: u8 = 3;
    /// A range preset by number.
    pub const PRESET: u8 = 4;
    /// The APRS settings, one record (index 0; LINK-43): MENU 0 5's that aren't in the settings record.
    pub const APRS: u8 = 5;
    /// An APRS contact, in callsign order (APRS-42): written by callsign whatever the index.
    pub const CONTACT: u8 = 6;
    /// A channel's position by channel number, 0-999 (LINK-53, decision 325): latitude and longitude (i32 each,
    /// little-endian, 1e-7 degree, north and east positive), 8 bytes. `READ_MANY` gives only the channels that have
    /// one; a `WRITE_MANY` record of length 0 clears it. Only from
    pub const POSITION: u8 = 7;
    /// A quick message, 0-8 (LINK-54, TEXT-7): flags (bit 0 [`super::QUICK_OWN`]: the owner's own text; clear: the
    /// factory text), then the text (0-67 bytes). Only from
    pub const QUICK: u8 = 8;
    /// A waypoint, newest first, 0-255 (LINK-55, GPS-10): name (16 bytes, 0-padded), latitude and longitude (i32
    /// each, 1e-7 degree), source (u8: 0 marked, 1 APRS, 2 link, 3 grid): [`super::WAYPOINT_LEN`] bytes. A
    /// `WRITE_MANY` record replaces the waypoint at its index, adds one at [`super::ADD`], deletes with length 0.
    pub const WAYPOINT: u8 = 9;
    /// A DTMF memory, 0-15 (LINK-56, DTMF-12): the symbols (length u8, then 1-16 of `0-9 A-D * #`), then the name
    /// (the rest, 0-10 bytes). Only the memories set are listed; a record of length 0 clears one.
    pub const DTMF: u8 = 10;
    /// A range preset's skipped frequencies (LINK-58, SCAN-10), by the preset's index (as [`PRESET`]): u32 each, 10 Hz,
    /// 0-48 of them. `READ_MANY` lists the presets that have any; a `WRITE_MANY` record replaces the list (length 0
    /// clears it). Only from
    pub const PRESET_SKIPS: u8 = 11;
    /// A satellite, 0-31 (LINK-63, SAT-2): the record of `ferrite_core::sat::wire` ([`super::SAT_LEN`] bytes: status,
    /// flags, transponders used, catalogue number, name, elements, five transponders). `READ_MANY` lists the ones
    /// held; a `WRITE_MANY` record replaces the satellite at its index (the per-satellite choices stay with its
    /// catalogue number), length 0 deletes it, and length 0 at [`super::ADD`] deletes them all (one rewrite of the
    /// region, so the whole list's writes after it only program erased bytes). A transponder outside 144-148 or
    /// 430-440 MHz is refused (`invalid`, SAT-13), but a receive-only one's downlink may be 64-630 or 756-1300 MHz
    /// (SAT-28).
    pub const SAT: u8 = 12;
    /// The satellites' info, index 0 (LINK-64, SAT-18, SAT-21): declination (i16, 0.1 degree, east positive, 0x7FFF
    /// none), 2 bytes 0, the satellite data's build time (u32, UTC seconds), when Console wrote it (u32), 4 bytes
    /// 0: [`super::SAT_INFO_LEN`] bytes.
    pub const SAT_INFO: u8 = 13;
    /// The radio's own state the settings record doesn't hold, index 0 (LINK-66, decision 347): Watch (0 1 1: 0-2),
    /// Battery Save (0 7 7 1: 0-3), the GPS fix (0 none, 2 2D, 3 3D; read only), the message sound (0 7 5 5: an
    /// index into `tonegen::CHIMES`), latitude and longitude (i32 each, 1e-7 degree, north and east positive; the
    /// fixed position when there is no fix and it is on, GPS-3), the fix's age in seconds (u16, 0xFFFF none):
    /// [`super::RADIO_LEN`] bytes. A write takes Watch and Battery Save, and the message sound when it is 4 bytes
    /// or more, each as the menu changes it; the fix and position are ignored.
    pub const RADIO: u8 = 14;
    /// LINK-71: the lists' sector hashes, read only (`READ_MANY`): index 0-63 the channel sectors (channels
    /// 63 × i to 63 × i + 62), 64-68 the zone sectors (127 each), 69 the range presets; each a u32 that changes when
    /// that sector's records do, the same across restarts. A phone re-reads only the sectors whose hash moved.
    pub const LIST_HASH: u8 = 15;
    /// How many [`LIST_HASH`] indexes there are.
    pub const LIST_SECTORS: u16 = 70;
    /// Your own ACARS frequencies (ACARS-3.2, LINK-74, decision 490), index 0, by `READ` and `WRITE`: 8 × u32 (10 Hz
    /// units, little-endian, 0 for none), [`super::ACARS_OWN_LEN`] bytes. A write takes each in the airband
    /// (118.000-137.000 MHz) or 0, and refuses the record (`invalid`, with the reason) otherwise.
    pub const ACARS_OWN: u8 = 16;
    /// An FT8 QSO, newest first (the radio's log). `READ_MANY` lists the ones held. `WRITE_MANY` at [`super::ADD`]
    /// with an empty record clears the log; a full record ([`super::FTX_QSO_LEN`]) appends one, oldest first when
    /// the whole log is written back. A clear and the appends in one session replace the log.
    pub const FTX_QSO: u8 = 18;
    /// FT8 internal settings (Grid, TX offset, Hold offset, Power), index 0, by `READ` and `WRITE`:
    /// [`super::FT8_CFG_LEN`] bytes, field order [`crate::ftx_qso::encode_cfg_link`].
    pub const FT8_CFG: u8 = 19;
    /// The channel-name pool (CHANUTF), by `WRITE_MANY`: chunk index (u16) and [`crate::name::NAME_CHUNK`] bytes
    /// at `NAME_POOL.start + index * NAME_CHUNK`. Index 0 erases the pool first.
    pub const NAME_POOL: u8 = 20;
    /// The user glyph pack (CHANUTF), by `WRITE_MANY`: chunks of the `FFP1` pack; index 0 erases `FONTS` first.
    pub const FONT_PACK: u8 = 21;
    /// The name-pool maintenance mark (CHANUTF), index 0, by `READ` and `WRITE`: the 16-byte `FNM1` record.
    pub const NAME_MARK: u8 = 22;
    /// The FTX log (`FTX_LOG`), newest first, read only. `READ_MANY` lists the records held (variable length,
    /// [`crate::ftxlog::LINK_HEAD`] to [`crate::ftxlog::LINK_MAX`] bytes, as `ferrite_core::ftxlog::encode_link`
    /// writes them); `READ` at index 0 gives the status: held (u16), lost (u32), capacity (u16), 8 bytes little-endian
    /// ([`crate::ftxlog::encode_status`]).
    pub const FTX_LOG: u8 = 23;
    /// The beacon history (`BEACON_LOG`), newest first, read with `READ_MANY`: 8-byte records (as
    /// `ferrite_core::beaconlog` packs them), index 0 newest. `READ` at index 0 gives the status: held (u16),
    /// capacity (u16), 4 bytes little-endian. `WRITE_MANY` with an empty record at [`super::ADD`] clears the log;
    /// any other write is refused.
    pub const BEACON_LOG: u8 = 24;
}

/// A satellite record's length (LINK-63).
pub const SAT_LEN: usize = crate::sat::wire::REC_LEN;
/// The satellites' info record's length (LINK-64).
pub const SAT_INFO_LEN: usize = crate::sat::wire::INFO_LEN;
/// [`what::RADIO`]'s length.
pub const RADIO_LEN: usize = 14;
/// [`what::ACARS_OWN`]'s length.
pub const ACARS_OWN_LEN: usize = 32;
/// [`what::FTX_QSO`]'s length. The field order is [`crate::ftx_qso::encode_link`].
pub const FTX_QSO_LEN: usize = crate::ftx_qso::LINK_LEN;
/// [`what::FT8_CFG`]'s length. The field order is [`crate::ftx_qso::encode_cfg_link`].
pub const FT8_CFG_LEN: usize = crate::ftx_qso::CFG_LINK_LEN;
/// The most satellites (SAT-2).
pub const SATS_MAX: u16 = 32;

/// A range preset's skipped frequencies at most (SCAN-10, LINK-58).
pub const PRESET_SKIPS_MAX: usize = 48;

/// A quick message record's flags (LINK-54): the text is the owner's own (clear: the factory text).
pub const QUICK_OWN: u8 = 1;
/// A waypoint record's length (LINK-55).
pub const WAYPOINT_LEN: usize = 25;
/// `WRITE_MANY`'s index for a new waypoint (LINK-55): added as the newest.
pub const ADD: u16 = 0xFFFF;

/// The first byte of every answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    /// The frame didn't decode (COBS, length or CRC); the type and seq echo what was readable.
    BadFrame = 1,
    UnknownType = 2,
    /// The payload is too short, or a field is out of range.
    BadArg = 3,
    /// Never allowed over the link (calibration, the update area, TX limits: LINK-3, LINK-5).
    Refused = 4,
    /// The radio's PIN is set and this Bluetooth session hasn't sent the right one: `AUTH` first (LINK-30).
    NotAuthorised = 5,
    /// Not sent since decision 104 (it was "the radio is asking its owner"); kept so the number isn't reused.
    Pending = 6,
    /// The radio's store is busy: send the same request again shortly.
    Busy = 7,
    /// Nothing at that number.
    NotFound = 8,
    /// The record isn't valid (LINK-5): the reason follows as text.
    Invalid = 9,
    /// The owner pressed BACK on the progress screen (LINK-9): the session's writes are refused until `END`.
    Cancelled = 10,
    /// FR-5/FR-7: a manual clock setting was refused by the fresh GPS protection window; the payload is the
    /// current `gps_age_ms` (`u64` little-endian, [`time::GPS_AGE_NONE`] when none).
    GpsLocked = 11,
}

/// FR-2/FR-4/FR-5/§6: the shared wire layout of `TIME_SYNC` and `TIME_SET`. Both sides (the radio and the
/// Console core) encode and decode through here; all numbers are little-endian. The measurement request has an
/// empty payload. The fixed 43-byte answer is: `clock_valid` (u8, 0/1), `source` (u8: 0 none, 1 GPS, 2 manual),
/// `protected` (u8, 0/1), `gps_age_ms` (u64, the saturation sentinel), `t2_tick` (u64), `t3_tick` (u64),
/// `utc_t2_ms` (u64) and `utc_t3_ms` (u64). When `clock_valid` is false both UTC fields are 0.
///
/// `TIME_SET`'s payload is 9 bytes: `mode` (u8: 0 target UTC ms at T2, 1 signed millisecond correction to the
/// unified UTC at T2), then the value as u64 (mode 0) or i64 (mode 1). Its success payload is 17 bytes: the
/// applied UTC ms (u64), the real source (u8) and `gps_age_ms` (u64 sentinel). A `GpsLocked` refusal carries the
/// 8-byte `gps_age_ms` alone. Invalid flags, modes or lengths decode as `None` and are `BadArg`.
pub mod time {
    /// The `gps_age_ms` wire value when no fresh legal RMC has been seen.
    pub const GPS_AGE_NONE: u64 = u64::MAX;
    /// The largest real `gps_age_ms`; larger values saturate here.
    pub const GPS_AGE_MAX: u64 = u64::MAX - 1;
    /// FR-4/§6.3: accepted UTC target range (2020 to 2099), in milliseconds.
    pub const MIN_MS: u64 = 1_577_836_800_000;
    pub const MAX_MS: u64 = 4_102_444_800_000;
    pub const SYNC_ANS_LEN: usize = 43;
    pub const SET_REQ_LEN: usize = 9;
    pub const SET_ANS_LEN: usize = 17;
    /// `TIME_SET` modes.
    pub const ABSOLUTE: u8 = 0;
    pub const CORRECTION: u8 = 1;

    /// Whether `utc_ms` is a legal manual target (2020 through 2099).
    pub fn in_range(utc_ms: u64) -> bool {
        (MIN_MS..MAX_MS).contains(&utc_ms)
    }

    /// A `gps_age_ms` as the wire carries it: `None` as [`GPS_AGE_NONE`], larger ages saturated at
    /// [`GPS_AGE_MAX`].
    pub const fn age_to_wire(age: Option<u64>) -> u64 {
        match age {
            None => GPS_AGE_NONE,
            Some(v) => if v > GPS_AGE_MAX { GPS_AGE_MAX } else { v },
        }
    }

    /// The wire value back: [`GPS_AGE_NONE`] is `None`, anything else clamps at [`GPS_AGE_MAX`].
    pub const fn age_from_wire(raw: u64) -> Option<u64> {
        if raw == GPS_AGE_NONE {
            None
        } else if raw > GPS_AGE_MAX {
            Some(GPS_AGE_MAX)
        } else {
            Some(raw)
        }
    }

    /// One consistent `TIME_SYNC` answer.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SyncAnswer {
        pub clock_valid: bool,
        pub source: u8,
        pub protected: bool,
        pub gps_age_ms: Option<u64>,
        pub t2_tick: u64,
        pub t3_tick: u64,
        /// Unified UTC at T2 (0 and `clock_valid` false when the clock is unset).
        pub utc_t2_ms: u64,
        pub utc_t3_ms: u64,
    }

    impl SyncAnswer {
        pub fn encode(&self) -> [u8; SYNC_ANS_LEN] {
            let mut b = [0u8; SYNC_ANS_LEN];
            b[0] = self.clock_valid as u8;
            b[1] = self.source;
            b[2] = self.protected as u8;
            b[3..11].copy_from_slice(&age_to_wire(self.gps_age_ms).to_le_bytes());
            b[11..19].copy_from_slice(&self.t2_tick.to_le_bytes());
            b[19..27].copy_from_slice(&self.t3_tick.to_le_bytes());
            let (t2, t3) = if self.clock_valid { (self.utc_t2_ms, self.utc_t3_ms) } else { (0, 0) };
            b[27..35].copy_from_slice(&t2.to_le_bytes());
            b[35..43].copy_from_slice(&t3.to_le_bytes());
            b
        }

        /// Decodes an exact payload; malformed flags, source, length or a nonzero UTC with `clock_valid`
        /// false give `None`.
        pub fn decode(p: &[u8]) -> Option<Self> {
            if p.len() != SYNC_ANS_LEN || p[0] > 1 || p[1] > 2 || p[2] > 1 {
                return None;
            }
            let le8 = |at: usize| {
                let mut b = [0u8; 8];
                b.copy_from_slice(&p[at..at + 8]);
                u64::from_le_bytes(b)
            };
            let raw_age = le8(3);
            let t2_tick = le8(11);
            let t3_tick = le8(19);
            let utc_t2_ms = le8(27);
            let utc_t3_ms = le8(35);
            let clock_valid = p[0] == 1;
            if !clock_valid && (utc_t2_ms != 0 || utc_t3_ms != 0) {
                return None;
            }
            Some(SyncAnswer {
                clock_valid,
                source: p[1],
                protected: p[2] == 1,
                gps_age_ms: age_from_wire(raw_age),
                t2_tick,
                t3_tick,
                utc_t2_ms,
                utc_t3_ms,
            })
        }
    }

    /// A `TIME_SET` request: the absolute target UTC at T2, or a signed correction to the unified UTC at T2.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SetRequest {
        Absolute(u64),
        Correction(i64),
    }

    impl SetRequest {
        pub fn encode(&self) -> [u8; SET_REQ_LEN] {
            let mut b = [0u8; SET_REQ_LEN];
            match *self {
                SetRequest::Absolute(ms) => {
                    b[0] = ABSOLUTE;
                    b[1..].copy_from_slice(&ms.to_le_bytes());
                }
                SetRequest::Correction(ms) => {
                    b[0] = CORRECTION;
                    b[1..].copy_from_slice(&ms.to_le_bytes());
                }
            }
            b
        }

        pub fn decode(p: &[u8]) -> Option<Self> {
            let [mode, rest @ ..] = p else { return None };
            if rest.len() != 8 {
                return None;
            }
            let v = u64::from_le_bytes(rest.try_into().ok()?);
            match *mode {
                ABSOLUTE => Some(SetRequest::Absolute(v)),
                CORRECTION => Some(SetRequest::Correction(v as i64)),
                _ => None,
            }
        }
    }

    /// A successful `TIME_SET` answer: the applied UTC at T2, the source and the GPS age at T2.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SetAnswer {
        pub utc_ms: u64,
        pub source: u8,
        pub gps_age_ms: Option<u64>,
    }

    impl SetAnswer {
        pub fn encode(&self) -> [u8; SET_ANS_LEN] {
            let mut b = [0u8; SET_ANS_LEN];
            b[..8].copy_from_slice(&self.utc_ms.to_le_bytes());
            b[8] = self.source;
            b[9..].copy_from_slice(&age_to_wire(self.gps_age_ms).to_le_bytes());
            b
        }

        pub fn decode(p: &[u8]) -> Option<Self> {
            if p.len() != SET_ANS_LEN || p[8] > 2 {
                return None;
            }
            let mut ms = [0u8; 8];
            ms.copy_from_slice(&p[..8]);
            let mut age = [0u8; 8];
            age.copy_from_slice(&p[9..]);
            Some(SetAnswer { utc_ms: u64::from_le_bytes(ms), source: p[8], gps_age_ms: age_from_wire(u64::from_le_bytes(age)) })
        }
    }

    /// The `GpsLocked` refusal's payload: the `gps_age_ms` wire value.
    pub fn locked_age(age: Option<u64>) -> [u8; 8] {
        age_to_wire(age).to_le_bytes()
    }

    /// Decodes a `GpsLocked` refusal payload (the 8-byte `gps_age_ms`).
    pub fn decode_locked_age(p: &[u8]) -> Option<Option<u64>> {
        if p.len() != 8 {
            return None;
        }
        Some(age_from_wire(u64::from_le_bytes(p.try_into().ok()?)))
    }
}

/// CRC-16/CCITT-FALSE.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { crc << 1 ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

/// COBS-encodes `src` into `dst` (no delimiter); the length written, or None if `dst` is too short.
pub fn cobs_encode(src: &[u8], dst: &mut [u8]) -> Option<usize> {
    let (mut code_at, mut o, mut code) = (0usize, 1usize, 1u8);
    for &b in src {
        if b == 0 {
            *dst.get_mut(code_at)? = code;
            (code_at, code) = (o, 1);
            o += 1;
        } else {
            *dst.get_mut(o)? = b;
            o += 1;
            code += 1;
            if code == 0xFF {
                *dst.get_mut(code_at)? = code;
                (code_at, code) = (o, 1);
                o += 1;
            }
        }
    }
    *dst.get_mut(code_at)? = code;
    Some(o)
}

/// COBS-decodes `buf` in place (no delimiter); the decoded length, or None if it is malformed.
pub fn cobs_decode(buf: &mut [u8]) -> Option<usize> {
    let (mut i, mut o) = (0usize, 0usize);
    while i < buf.len() {
        let code = buf[i] as usize;
        if code == 0 || i + code > buf.len() {
            return None;
        }
        for k in 1..code {
            buf[o] = buf[i + k];
            o += 1;
        }
        i += code;
        if code < 0xFF && i < buf.len() {
            buf[o] = 0;
            o += 1;
        }
    }
    Some(o)
}

/// A decoded body: type, seq and payload, the CRC checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub ty: u8,
    pub seq: u8,
    pub payload: &'a [u8],
}

/// Why a body didn't decode, with what could be read of it for the `BadFrame` answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameError {
    pub ty: u8,
    pub seq: u8,
}

/// A frame's type, sequence and payload length read without decoding it in place (FR-5: identify a manual
/// clock request before the destructive COBS parse). [`peek`] also checks the COBS shape, length bounds and
/// CRC; a bad frame returns None so it is answered by [`parse`] as `BadFrame` on the normal path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peek {
    pub ty: u8,
    pub seq: u8,
    pub payload_len: usize,
}

fn crc16_step(mut crc: u16, b: u8) -> u16 {
    crc ^= (b as u16) << 8;
    for _ in 0..8 {
        crc = if crc & 0x8000 != 0 { crc << 1 ^ 0x1021 } else { crc << 1 };
    }
    crc
}

/// Read the head, decoded length and CRC check of `wire` (one COBS frame, no delimiter) without modifying it.
pub fn peek(wire: &[u8]) -> Option<Peek> {
    let (mut i, mut o) = (0usize, 0usize);
    let (mut ty, mut seq) = (0u8, 0u8);
    let mut crc = 0xFFFFu16;
    let mut hold = [0u8; 2];
    let mut held = 0usize;
    macro_rules! take {
        ($b:expr) => {{
            let b: u8 = $b;
            if o == 0 {
                ty = b;
            } else if o == 1 {
                seq = b;
            }
            if held < 2 {
                hold[held] = b;
                held += 1;
            } else {
                crc = crc16_step(crc, hold[0]);
                hold[0] = hold[1];
                hold[1] = b;
            }
            o += 1;
        }};
    }
    while i < wire.len() {
        let code = wire[i] as usize;
        if code == 0 || i + code > wire.len() {
            return None;
        }
        for k in 1..code {
            take!(wire[i + k]);
        }
        i += code;
        if code < 0xFF && i < wire.len() {
            take!(0u8);
        }
    }
    if !(4..=MAX_BODY).contains(&o) {
        return None;
    }
    if crc != u16::from_le_bytes(hold) {
        return None;
    }
    Some(Peek { ty, seq, payload_len: o - 4 })
}

/// The frame in `wire` (one frame's bytes, COBS-encoded, no delimiter), decoded in place.
pub fn parse(wire: &mut [u8]) -> Result<Frame<'_>, FrameError> {
    let echo = FrameError { ty: 0, seq: 0 };
    let n = cobs_decode(wire).ok_or(echo)?;
    let body = &wire[..n];
    let echo = FrameError { ty: body.first().copied().unwrap_or(0), seq: body.get(1).copied().unwrap_or(0) };
    if !(4..=MAX_BODY).contains(&n) {
        return Err(echo);
    }
    let crc = u16::from_le_bytes([body[n - 2], body[n - 1]]);
    if crc16(&body[..n - 2]) != crc {
        return Err(echo);
    }
    Ok(Frame { ty: body[0], seq: body[1], payload: &wire[2..n - 2] })
}

/// A frame on the wire into `out` (COBS and the 0x00 delimiter); the length, or None if it doesn't fit or the
/// payload is too long.
pub fn build(ty: u8, seq: u8, payload: &[u8], out: &mut [u8]) -> Option<usize> {
    if payload.len() > MAX_PAYLOAD {
        return None;
    }
    let mut body = [0u8; MAX_BODY];
    body[0] = ty;
    body[1] = seq;
    body[2..2 + payload.len()].copy_from_slice(payload);
    let n = 2 + payload.len();
    let crc = crc16(&body[..n]);
    body[n..n + 2].copy_from_slice(&crc.to_le_bytes());
    let k = cobs_encode(&body[..n + 2], out)?;
    *out.get_mut(k)? = 0;
    Some(k + 1)
}

/// Bluetooth's UART rate (LINK-25, decision 152): the BT513 module's resting rate, 9600 8N1. Stock V0.27 sends its
/// KISS(BLE) frames to the module at 9600 (0x08016EEC: USART1 restarted at 0x2580 through 0x08023F68, the frame
/// written, then back to 115200); stock's own 115200 is for its CPS
/// programming (most likely the vendor's app sets the module to 115200 first: its FF31 handshake carries a rate byte).
pub const BT_BAUD: u32 = 9_600;

/// TERM-13.1 (issue #236): put into a port's received bytes where some were lost (its receive ring was full, or
/// the UART overran), on the cable and Bluetooth: a terminal's `load` refuses the line it lands in, so a line with
/// a hole in it is never applied. CAN, which a terminal sending text doesn't send; a link frame or a KISS frame
/// that lost bytes was broken already, and its CRC (the link's) or the receiver refuses it.
pub const LOST: u8 = 0x18;

/// Bluetooth's fast rate (LINK-25.1, decision 285): the module's UART after the per-connection speed unlock (FF31,
/// selector 02), which a host writes once the radio has agreed to `BAUD` 115200 on Bluetooth. The module keeps it
/// across BLE connections and loses it when powered off (bench, Oct 24, 2026: `docs/research/ble-speed.md`).
pub const BT_FAST: u32 = 115_200;

/// The rates `BAUD` takes on Bluetooth (LINK-15.1): the module's resting rate and the unlocked one.
pub const BT_RATES: [u32; 2] = [BT_BAUD, BT_FAST];

/// LINK-25.2: the other Bluetooth rate, after a framing error says the module talks it (the radio restarted without
/// the module losing power, or a module powered off and on behind the radio's back, or an unlock that didn't take).
pub const fn bt_other_rate(rate: u32) -> u32 {
    if rate == BT_FAST { BT_BAUD } else { BT_FAST }
}

/// Bluetooth transmit pacing (LINK-36, decision 156): bursts of `burst` bytes to the BT513, each followed by
/// `gap_ms` quiet, counted from the burst's last byte handed to USART1. The module forwards what USART1 gives it as
/// 20-byte BLE notifications, one or so per connection event (7.5-50 ms), so 9600 baud sent back to back (960 B/s)
/// fills its buffer and it drops bytes: a 224-byte readback chunk arrived as 6 bytes (Oct 14, 2026). Stock never
/// paces (its USART1 writers poll TDBE byte after byte), but sends only short KISS frames that way. `burst` 0: no
/// pacing. The cable is never paced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BtPace {
    pub burst: u8,
    pub gap_ms: u16,
}

impl BtPace {
    /// One notification's worth, then a 50 ms gap: about 280 B/s at 9600 (a burst is on the wire 21 ms). The BT513
    /// sends what piled up only after its UART has been quiet for between 30 and 40 ms, and then only the last
    /// notification's worth: 30 ms lost every UI readback on the bench, 40 ms lost none (LINK-36).
    pub const DEFAULT: BtPace = BtPace { burst: 20, gap_ms: 50 };
    /// At [`BT_FAST`] (LINK-36.1): 160-byte bursts, 100 ms apart (about 1.6 KB/s). The module takes bursts of about
    /// 160 bytes at 115200 but passes on only about 1.6 KB/s on average to a Mac (6-8 notifications every ~30 ms
    /// interval, some intervals missed), and still forwards only after its UART has been quiet: 160 B every 50 ms
    /// lost about 1 reply in 3, and a steady trickle of 20-byte pieces at 1.6 KB/s lost 7 of 10; 80 B / 50 ms and
    /// 160 B / 100 ms passed 10 of 10 (bench, Oct 24, 2026).
    pub const FAST: BtPace = BtPace { burst: 160, gap_ms: 100 };
    /// The longest gap `bt pace` takes.
    pub const MAX_GAP_MS: u16 = 1_000;

    /// From `bt pace B G`: B 0 (no pacing) to 255 bytes, G 0 to [`Self::MAX_GAP_MS`]; None outside.
    pub fn new(burst: u32, gap_ms: u32) -> Option<BtPace> {
        (burst <= 255 && gap_ms <= Self::MAX_GAP_MS as u32).then_some(BtPace { burst: burst as u8, gap_ms: gap_ms as u16 })
    }

    /// Packed for one atomic word (the Link task reads it each turn).
    pub const fn pack(self) -> u32 {
        (self.burst as u32) << 16 | self.gap_ms as u32
    }

    pub const fn unpack(w: u32) -> BtPace {
        BtPace { burst: (w >> 16) as u8, gap_ms: w as u16 }
    }

    /// Bytes a second it lets through at `baud` (8N1: 10 bits a byte), rounded down.
    pub fn bytes_per_s(self, baud: u32) -> u32 {
        if baud == 0 {
            return 0;
        }
        if self.burst == 0 {
            return baud / 10;
        }
        let byte_us = 10_000_000 / baud;
        let period_us = self.burst as u32 * byte_us + self.gap_ms as u32 * 1_000;
        (self.burst as u64 * 1_000_000 / period_us as u64) as u32
    }
}

impl Default for BtPace {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// LINK-36's state: what is left of the burst, and when the next one may start (the last byte's time plus the gap).
/// A burst cut short by an empty ring is topped up again only after a full gap, so short replies sent close together
/// never add up to more than one burst at the module.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BtPacer {
    left: u8,
    next_ms: u64,
}

impl BtPacer {
    /// How many bytes may go at `now_ms` (`usize::MAX` without pacing).
    pub fn allow(&mut self, pace: BtPace, now_ms: u64) -> usize {
        if pace.burst == 0 {
            return usize::MAX;
        }
        if now_ms >= self.next_ms {
            self.left = pace.burst;
        }
        self.left.min(pace.burst) as usize
    }

    /// `n` bytes went at `now_ms` (n at most what [`Self::allow`] gave).
    pub fn sent(&mut self, pace: BtPace, n: usize, now_ms: u64) {
        if pace.burst == 0 || n == 0 {
            return;
        }
        self.left = self.left.saturating_sub(n.min(255) as u8);
        self.next_ms = now_ms + pace.gap_ms as u64;
    }
}

/// Cable rates `BAUD` may ask for (LINK-11); the radio takes one only if its UART reaches it within 2 %.
pub const RATES: [u32; 4] = [115_200, 230_400, 460_800, 921_600];

#[cfg(test)]
mod tests {
    use super::*;

    /// LINK-59, LINK-60 (decision 333): raw data reads and writes reach the whole data range but calibration, and
    /// never the update area; no range wraps.
    #[test]
    fn raw_data_ranges() {
        use super::data::allowed;
        assert!(allowed(0, 4096) && allowed(0xE000, 0x1000) && allowed(0x1_0000, 232) && allowed(0x2F_F000, 4096));
        assert!(!allowed(0xF000, 1) && !allowed(0xEFFF, 2) && !allowed(0xFFFF, 1) && !allowed(0xE000, 0x2000));
        assert!(!allowed(0x30_0000, 1) && !allowed(0x2F_FFFF, 2) && !allowed(u32::MAX, 2) && !allowed(0, 0));
        assert!(allowed(0, 0xF000) && allowed(0x1_0000, 0x2F_0000), "a CRC over each side of calibration");
    }

    /// LINK-13.6 (decision 331): while the cable's session listens its events slow down, so the audio, the events
    /// and a margin for the answers fit the ~23 KB/s 230400 carries; Bluetooth's rates are as they were.
    #[test]
    fn listening_cable_leaves_the_audio_room() {
        assert_eq!(event::rate(true, false, false), event::RATE_CABLE);
        assert_eq!(event::rate(true, true, true), event::RATE_CABLE_LISTEN);
        assert_eq!(event::rate(false, true, true), event::RATE_BT_FAST);
        assert_eq!(event::rate(false, false, true), event::RATE_BT);
        // a 16 ms block's whole frame on the wire, 62.5 a second
        let mut w = [0u8; MAX_WIRE];
        let k = crate::rxaudio::frame(0, 0, 0, Some(&[0x55; crate::rxaudio::BLOCK]), &mut w).unwrap();
        let audio = k as u32 * crate::rxaudio::RATE_HZ / crate::rxaudio::BLOCK as u32;
        let line = 230_400 / 10;
        assert!(audio + event::RATE_CABLE_LISTEN + 5_000 <= line, "audio {audio} B/s");
    }

    /// LINK-36: bursts of B bytes, then G ms of quiet from the last byte; a short burst is topped up only after a
    /// full gap; B 0 is unpaced; `bt pace`'s limits; the rate it allows at 9600.
    #[test]
    fn bt_pace_bursts_and_gaps() {
        assert_eq!((BtPace::DEFAULT.burst, BtPace::DEFAULT.gap_ms), (20, 50));
        let p = BtPace::new(20, 30).unwrap();
        let mut s = BtPacer::default();
        assert_eq!(s.allow(p, 0), 20);
        s.sent(p, 12, 0);
        assert_eq!(s.allow(p, 1), 8, "the rest of the burst");
        s.sent(p, 8, 9);
        assert_eq!(s.allow(p, 10), 0, "the gap");
        assert_eq!(s.allow(p, 38), 0, "still 1 ms short");
        assert_eq!(s.allow(p, 39), 20, "30 ms after the last byte");
        // A short reply, then another soon after: the second only tops up the same burst.
        let mut s = BtPacer::default();
        let n = s.allow(p, 100).min(6);
        s.sent(p, n, 100);
        assert_eq!(s.allow(p, 110), 14);
        assert_eq!(s.allow(p, 130), 20, "a full gap since: a fresh burst");
        // Unpaced.
        let off = BtPace::new(0, 0).unwrap();
        let mut s = BtPacer::default();
        assert_eq!(s.allow(off, 0), usize::MAX);
        s.sent(off, 500, 0);
        assert_eq!(s.allow(off, 0), usize::MAX);
        // Limits and packing.
        assert_eq!(BtPace::new(256, 30), None);
        assert_eq!(BtPace::new(20, 1_001), None);
        let q = BtPace::new(255, 1_000).unwrap();
        assert_eq!(BtPace::unpack(q.pack()), q);
        assert_eq!(BtPace::unpack(p.pack()), p);
        // Rates at 9600: 960 B/s unpaced, about 282 B/s by default, 393 with a 30 ms gap, about 650 with 10 ms.
        assert_eq!(off.bytes_per_s(BT_BAUD), 960);
        assert_eq!(BtPace::DEFAULT.bytes_per_s(BT_BAUD), 282);
        assert_eq!(p.bytes_per_s(BT_BAUD), 393);
        assert_eq!(BtPace::new(20, 10).unwrap().bytes_per_s(BT_BAUD), 648);
    }

    /// LINK-36.1: the fast rate's bursts and gaps and the rate they allow; LINK-25.2's other rate; LINK-15.1's rates.
    #[test]
    fn bt_fast_rate() {
        let p = BtPace::FAST;
        assert_eq!((p.burst, p.gap_ms), (160, 100));
        let mut s = BtPacer::default();
        assert_eq!(s.allow(p, 0), 160, "an answer after a quiet spell: a whole burst at once");
        s.sent(p, 160, 14);
        assert_eq!(s.allow(p, 100), 0, "the gap");
        assert_eq!(s.allow(p, 114), 160);
        assert_eq!(p.bytes_per_s(BT_FAST), 1_406, "about 1.6 KB/s less the bursts' own 14 ms");
        assert_eq!((bt_other_rate(BT_BAUD), bt_other_rate(BT_FAST)), (BT_FAST, BT_BAUD));
        assert!(BT_RATES.contains(&BT_FAST) && BT_RATES.contains(&BT_BAUD));
    }

    /// LINK-35, TX-48: the build byte's transmit kind, Dry TX and bench bit, and the names the tools print.
    #[test]
    fn build_byte() {
        assert_eq!(build::of(false, true, false), build::RECEIVE, "Dry TX counts only with transmit");
        assert_eq!(build::of(true, false, false), build::TX);
        assert_eq!(build::of(true, true, true), build::TX_DRY_ON | build::BENCH);
        for (b, dry) in [(build::TX_DRY_ON | build::BENCH, true), (build::TX_DRY, true), (build::TX, false), (build::RECEIVE | build::BENCH, false)] {
            assert_eq!(build::dry(b), dry, "{b:#x}");
        }
        assert!(build::bench(build::of(false, false, true)) && !build::bench(build::TX_DRY_ON));
        let names = [build::RECEIVE, build::TX | build::BENCH, build::TX_DRY, build::TX_DRY_ON, 7].map(build::name);
        assert_eq!(names, ["receive", "tx", "tx-dry", "tx+dry", "unknown"]);
    }

    /// SELF-5.1, LINK-35: bit 6 marks a build that isn't an official release; the kind, Dry TX and bench bit read
    /// the same with it, and a byte without it (every older release's) reads as official.
    #[test]
    fn build_byte_unofficial() {
        let b = build::sent(build::of(true, true, true), false);
        assert_eq!(build::sent(build::TX, true), build::TX);
        assert_eq!(b, build::TX_DRY_ON | build::BENCH | build::UNOFFICIAL);
        assert!(!build::official(b) && build::official(build::TX) && build::official(build::TX_DRY_ON | build::BENCH));
        assert_eq!((build::name(b), build::dry(b), build::bench(b)), ("tx+dry", true, true));
        assert_eq!(build::name(build::TX | build::UNOFFICIAL), "tx");
        assert!(!build::dry(build::TX | build::UNOFFICIAL));
    }

    /// COBS into too short a buffer fails wherever it writes; a zero code, or one past the end, doesn't decode;
    /// frames too short or not COBS are refused with what could be read.
    #[test]
    fn short_buffers_and_bad_frames() {
        assert_eq!(cobs_encode(&[0], &mut []), None);
        assert_eq!(cobs_encode(&[1], &mut [0; 1]), None);
        assert_eq!(cobs_encode(&[], &mut []), None);
        assert_eq!(cobs_encode(&[7; 254], &mut [0; 255]), None, "the code after a full run");
        assert_eq!(cobs_encode(&[7; 254], &mut [0; 256]), Some(256));
        assert_eq!(cobs_decode(&mut [0, 1]), None);
        assert_eq!(cobs_decode(&mut [5, 1]), None);
        assert_eq!(parse(&mut [5, 1]).unwrap_err(), FrameError { ty: 0, seq: 0 });
        let mut short = [0u8; 8];
        let n = cobs_encode(&[9, 3, 1], &mut short).unwrap();
        assert_eq!(parse(&mut short[..n]).unwrap_err(), FrameError { ty: 9, seq: 3 }, "3 bytes: no room for a CRC");
        assert_eq!(build(1, 0, &[1, 2], &mut [0; 3]), None, "no room for the frame");
        assert_eq!(build(1, 0, &[1, 2], &mut [0; 7]), None, "no room for the delimiter");
        assert_eq!(build(1, 0, &[1, 2], &mut [0; 8]), Some(8));
    }

    #[test]
    fn bt_pace_default_and_no_rate() {
        assert_eq!(BtPace::default(), BtPace::DEFAULT);
        assert_eq!(BtPace::DEFAULT.bytes_per_s(0), 0);
    }

    #[test]
    fn crc_check_value() {
        assert_eq!(crc16(b"123456789"), 0x29B1, "CRC-16/CCITT-FALSE's check value");
    }

    #[test]
    fn cobs_round_trips() {
        let cases: [&[u8]; 6] = [&[], &[0], &[0, 0], &[1, 2, 3], &[0x11, 0, 0x22, 0, 0], &[7; 600]];
        for src in cases {
            let mut enc = [0u8; 700];
            let n = cobs_encode(src, &mut enc).unwrap();
            assert!(!enc[..n].contains(&0), "no zero inside: {src:?}");
            let k = cobs_decode(&mut enc[..n]).unwrap();
            assert_eq!(&enc[..k], src);
        }
    }

    #[test]
    fn long_runs_without_zero() {
        let src = [0x55u8; 254];
        let mut enc = [0u8; 300];
        let n = cobs_encode(&src, &mut enc).unwrap();
        assert_eq!(n, 256);
        assert_eq!(cobs_decode(&mut enc[..n]).unwrap(), 254);
    }

    #[test]
    fn frames_round_trip_and_reject_damage() {
        let mut wire = [0u8; MAX_WIRE];
        let n = build(msg::READ, 7, &[2, 11, 0, 0, 0, 64], &mut wire).unwrap();
        assert_eq!(wire[n - 1], 0, "delimited");
        let mut w = wire;
        let f = parse(&mut w[..n - 1]).unwrap();
        assert_eq!((f.ty, f.seq, f.payload), (msg::READ, 7, &[2u8, 11, 0, 0, 0, 64][..]));
        let mut bad = wire;
        bad[3] ^= 0x40;
        let e = parse(&mut bad[..n - 1]).unwrap_err();
        assert_eq!((e.ty, e.seq), (msg::READ, 7), "the damage is past the type and seq");
        assert!(build(1, 0, &[0; MAX_PAYLOAD + 1], &mut wire).is_none());
        let n = build(1, 0, &[0; MAX_PAYLOAD], &mut wire).unwrap();
        assert!(n <= MAX_WIRE);
    }

    #[test]
    fn peek_reads_type_seq_payload_len_without_mutating() {
        let mut wire = [0u8; MAX_WIRE];
        for (ty, seq, payload) in [
            (msg::TIME_SET, 7u8, &[1u8, 0, 0, 0, 0][..]),
            (msg::CLOCK, 9u8, &[0u8; 4][..]),
            (msg::CLOCK, 10u8, &[][..]),
            (msg::TIME_SYNC, 11u8, &[0u8; 0][..]),
        ] {
            let n = build(ty, seq, payload, &mut wire).unwrap();
            let before = wire;
            let p = peek(&wire[..n - 1]).unwrap();
            assert_eq!((p.ty, p.seq, p.payload_len), (ty, seq, payload.len()));
            assert_eq!(wire, before, "peek is non-destructive");
            let mut copy = wire;
            let f = parse(&mut copy[..n - 1]).unwrap();
            assert_eq!((f.ty, f.seq, f.payload.len()), (ty, seq, payload.len()));
        }
        // Malformed COBS or out-of-range decoded length: no peek; parse still answers BadFrame.
        assert!(peek(&[]).is_none());
        assert!(peek(&[0]).is_none());
        assert!(peek(&[5, 1, 2]).is_none());
        let n = build(msg::CLOCK, 1, &[], &mut wire).unwrap();
        assert!(peek(&wire[..n - 1]).is_some());
        // Payload with an embedded zero round-trips through peek: decoded time/set payload bytes are counted.
        let payload = [1u8, 0, 0, 0, 0, 0];
        let n = build(msg::TIME_SET, 3, &payload, &mut wire).unwrap();
        let p = peek(&wire[..n - 1]).unwrap();
        assert_eq!((p.ty, p.seq, p.payload_len), (msg::TIME_SET, 3, payload.len()));
        // A bad CRC is refused without mutating, so the gate is never asked about a bad frame.
        let mut bad = wire;
        bad[2] ^= 0x40;
        assert!(peek(&bad[..n - 1]).is_none());
        let mut cp = bad;
        assert!(parse(&mut cp[..n - 1]).is_err());
    }

    /// LINK-73: `SSB_WRITE`'s payloads as Appendix G lays them out; a piece is whole patch records inside the length.
    #[test]
    fn ssb_write_payloads() {
        let b = ssb::begin(15_832, &[7; 32]);
        assert_eq!((b[0], &b[1..5], b[5], b.len()), (ssb::BEGIN, &15_832u32.to_le_bytes()[..], 7, 37));
        let rec = [0x16, 1, 2, 3, 4, 5, 6, 7];
        let mut out = [0u8; 3 + ssb::PROGRAM_MAX];
        assert_eq!(ssb::program(0x0140, &rec, &mut out), 11);
        assert_eq!(&out[..11], &[ssb::PROGRAM, 0x40, 0x01, 0x16, 1, 2, 3, 4, 5, 6, 7]);
        let mut first = rec;
        first[0] = 0x15;
        assert!(ssb::piece_ok(0, &first, 800));
        assert!(!ssb::piece_ok(0, &rec, 800), "the patch starts with a 0x15");
        assert!(ssb::piece_ok(8, &rec, 800));
        assert!(!ssb::piece_ok(4, &rec, 800), "whole records");
        assert!(!ssb::piece_ok(8, &rec[..4], 800));
        assert!(!ssb::piece_ok(800, &rec, 800), "past the length");
        assert!(!ssb::piece_ok(8, &[0x17; 8], 800), "not a download record");
        assert!(!ssb::piece_ok(8, &[0x16; 72], 800), "at most 64 bytes");
        assert!(ssb::piece_ok(8, &[0x16; 64], 800));
    }

    /// APRS map v2 §10: `MAP_WRITE`'s payloads parse at their exact shapes, and the job's enum stays small enough
    /// not to grow the store's job.
    #[test]
    fn map_write_payloads() {
        use super::map::*;
        assert!(core::mem::size_of::<MapWrite>() <= 100);
        let mut begin = [0u8; 14];
        begin[0] = BEGIN;
        begin[1] = 1;
        begin[2..6].copy_from_slice(&8192u32.to_le_bytes());
        begin[6..10].copy_from_slice(&7u32.to_le_bytes());
        begin[10..14].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert_eq!(MapWrite::parse(&begin), Ok(MapWrite::Begin { version: 1, total_len: 8192, generation: 7, crc: 0x1234_5678 }));
        for p in [&begin[..13][..], &[][..], &[9][..]] {
            assert_eq!(MapWrite::parse(p), Err(()), "{p:?}");
        }
        let mut prog = [0x5Au8; 5 + PROGRAM_MAX];
        prog[0] = PROGRAM;
        prog[1..5].copy_from_slice(&64u32.to_le_bytes());
        prog[5] = 0x77;
        match MapWrite::parse(&prog[..6]).unwrap() {
            MapWrite::Program { off, len, bytes } => {
                assert_eq!((off, len, bytes[0]), (64, 1, 0x77));
                assert_eq!(&bytes[1..], &[0xFF; PROGRAM_MAX - 1][..], "the unused bytes are erased flash");
            }
            _ => panic!("not a PROGRAM"),
        }
        assert!(MapWrite::parse(&prog).is_ok(), "64 bytes");
        assert_eq!(MapWrite::parse(&prog[..5]), Err(()), "no bytes");
        let mut big = [0u8; 5 + PROGRAM_MAX + 1];
        big[0] = PROGRAM;
        assert_eq!(MapWrite::parse(&big), Err(()), "past 64 bytes");
        let mut fin = [0u8; 65];
        fin[0] = FINISH;
        fin[1] = 0x42;
        match MapWrite::parse(&fin).unwrap() {
            MapWrite::Finish { header } => assert_eq!((header[0], header[63]), (0x42, 0)),
            _ => panic!("not a FINISH"),
        }
        assert_eq!(MapWrite::parse(&fin[..64]), Err(()), "a header is 64 bytes");
        assert_eq!(MapWrite::parse(&[ABORT]), Ok(MapWrite::Abort));
        assert_eq!(MapWrite::parse(&[ABORT, 0]), Err(()));
    }

    /// APRS map v2 §10: `MAP_INFO` reports a valid image's header fields once idle, the writer's state while a write
    /// runs, and invalid with zeros when there is no image; the format version always comes with it.
    #[test]
    fn map_info_answers_status() {
        use super::map::*;
        use crate::layout::MAP;
        use crate::part::crc32;
        use crate::tmap::image::{DIR_OFF, MAGIC, TILE_LEN, VERSION};
        let mut h = [0u8; 64];
        h[..4].copy_from_slice(&MAGIC);
        h[4..6].copy_from_slice(&VERSION.to_le_bytes());
        h[6..8].copy_from_slice(&64u16.to_le_bytes());
        h[8..12].copy_from_slice(&8192u32.to_le_bytes());
        h[12..16].copy_from_slice(&7u32.to_le_bytes());
        h[16..18].copy_from_slice(&2u16.to_le_bytes());
        h[18..20].copy_from_slice(&1u16.to_le_bytes());
        h[20..24].copy_from_slice(&DIR_OFF.to_le_bytes());
        h[24..28].copy_from_slice(&(2 * TILE_LEN).to_le_bytes());
        h[28..32].copy_from_slice(&0xABCD_1234u32.to_le_bytes());
        h[32..36].copy_from_slice(&8192u32.to_le_bytes());
        let hcrc = crc32(0, &h[..60]);
        h[60..64].copy_from_slice(&hcrc.to_le_bytes());
        let mut read = |addr: u32, b: &mut [u8]| {
            if addr != MAP.start || b.len() > 64 {
                b.fill(0xFF);
                return true;
            }
            b.copy_from_slice(&h[..b.len()]);
            true
        };
        let a = info(&mut read, false, ERR_NONE);
        assert_eq!(a[0], STATE_VALID);
        assert_eq!(a[1], VERSION as u8);
        assert_eq!(a[1], 2, "MAP_INFO names format version 2");
        assert_eq!(u16::from_le_bytes([a[2], a[3]]), 2);
        assert_eq!(u32::from_le_bytes([a[4], a[5], a[6], a[7]]), 7);
        assert_eq!(u32::from_le_bytes([a[8], a[9], a[10], a[11]]), 8192);
        assert_eq!(a[12], ERR_NONE);
        let a = info(&mut read, true, ERR_FLASH);
        assert_eq!((a[0], a[2], a[3], a[12]), (STATE_WRITING, 0, 0, ERR_FLASH), "writing: no header fields");
        let mut none = |_: u32, b: &mut [u8]| {
            b.fill(0xFF);
            true
        };
        let a = info(&mut none, false, ERR_ABORTED);
        assert_eq!((a[0], a[1], &a[2..12], a[12]), (STATE_INVALID, VERSION as u8, &[0u8; 10][..], ERR_ABORTED));
    }

    /// LINK-20.1: remote PTT's `KEY` payloads encode and decode, framed too; malformed ones don't decode.
    #[test]
    fn remote_ptt_payloads() {
        for p in [Ptt::On(key::ACTIVE), Ptt::On(0), Ptt::On(1), Ptt::On(2), Ptt::Alive, Ptt::Off] {
            let mut b = [0u8; 3];
            let n = p.encode(&mut b);
            assert_eq!(Ptt::decode(&b[..n]), Some(p));
            let mut wire = [0u8; MAX_WIRE];
            let k = build(msg::KEY, 3, &b[..n], &mut wire).unwrap();
            let f = parse(&mut wire[..k - 1]).unwrap();
            assert_eq!((f.ty, Ptt::decode(f.payload)), (msg::KEY, Some(p)));
        }
        assert_eq!(Ptt::On(1).encode(&mut [0; 3]), 3);
        let mut b = [0u8; 3];
        Ptt::On(key::ACTIVE).encode(&mut b);
        assert_eq!(b, [0x80, 1, 0xFF], "the bytes Appendix G gives");
        for bad in [&[][..], &[0x80], &[0x80, 1], &[0x80, 1, 3], &[0x80, 7], &[0x10, 1, 0]] {
            assert_eq!(Ptt::decode(bad), None, "{bad:?}");
        }
    }

    /// FR-2/§6.2: `TIME_SYNC`'s fixed 43-byte answer round-trips every field; invalid lengths/flags fail;
    /// invalid clocks encode UTC as zero; the age sentinel and saturation are distinct.
    #[test]
    fn time_sync_answer_round_trips_and_rejects_bad_shapes() {
        use super::time::*;
        let a = SyncAnswer {
            clock_valid: true,
            source: 1,
            protected: true,
            gps_age_ms: Some(1_234),
            t2_tick: 0x0102_0304_0506_0708,
            t3_tick: 0x1112_1314_1516_1718,
            utc_t2_ms: 1_793_542_123_456,
            utc_t3_ms: 1_793_542_123_789,
        };
        let b = a.encode();
        assert_eq!(b.len(), SYNC_ANS_LEN);
        assert_eq!(&b[..3], &[1, 1, 1]);
        assert_eq!(u64::from_le_bytes(b[3..11].try_into().unwrap()), 1_234);
        assert_eq!(SyncAnswer::decode(&b), Some(a));
        let none = SyncAnswer { clock_valid: false, source: 0, protected: false, gps_age_ms: None, utc_t2_ms: 0, utc_t3_ms: 0, ..a };
        let b = none.encode();
        assert_eq!(&b[27..43], &[0u8; 16], "invalid clock sends zero UTC at both ticks");
        assert_eq!(u64::from_le_bytes(b[3..11].try_into().unwrap()), GPS_AGE_NONE);
        assert_eq!(SyncAnswer::decode(&b), Some(none));
        let mut long = [0u8; SYNC_ANS_LEN + 1];
        long[..SYNC_ANS_LEN].copy_from_slice(&b);
        assert_eq!(SyncAnswer::decode(&b[..42]), None, "short");
        assert_eq!(SyncAnswer::decode(&long), None, "long");
        for (i, v) in [(0usize, 2u8), (1, 3), (2, 2)] {
            let mut bad = b;
            bad[i] = v;
            assert_eq!(SyncAnswer::decode(&bad), None);
        }
        let mut bad = b;
        bad[27] = 1;
        assert_eq!(SyncAnswer::decode(&bad), None, "invalid clock with nonzero UTC");
        assert_eq!(age_to_wire(None), GPS_AGE_NONE);
        assert_eq!(age_to_wire(Some(u64::MAX)), GPS_AGE_MAX, "overflow saturates, not None");
        assert_eq!(age_from_wire(GPS_AGE_NONE), None);
        assert_eq!(age_from_wire(GPS_AGE_MAX), Some(GPS_AGE_MAX));
        assert_eq!(SyncAnswer::decode(&a.encode()).unwrap().gps_age_ms, Some(1_234));
        assert_eq!(SyncAnswer::decode(&none.encode()).unwrap().gps_age_ms, None);
    }

    /// FR-4/§6.3: `TIME_SET` requests (absolute/correction), answers and locked-age payloads round-trip; bad
    /// modes/lengths and out-of-range targets are rejected; `GpsLocked` is 11.
    #[test]
    fn time_set_and_locked_payloads() {
        use super::time::*;
        assert_eq!((msg::TIME_SYNC, msg::TIME_SET, caps::TIME_SYNC, Status::GpsLocked as u8), (0x67, 0x68, 32, 11));
        for req in [SetRequest::Absolute(1_793_542_123_456), SetRequest::Correction(-123_456), SetRequest::Correction(0)] {
            let b = req.encode();
            assert_eq!(b.len(), SET_REQ_LEN);
            assert_eq!(SetRequest::decode(&b), Some(req));
            assert_eq!(SetRequest::decode(&b[..8]), None);
        }
        assert_eq!(SetRequest::Correction(-5).encode()[..], [1, 0xFB, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(SetRequest::decode(&[2, 0, 0, 0, 0, 0, 0, 0, 0]), None, "bad mode");
        let ans = SetAnswer { utc_ms: 1_793_542_123_456, source: 2, gps_age_ms: Some(6_001) };
        let b = ans.encode();
        assert_eq!(b.len(), SET_ANS_LEN);
        assert_eq!(SetAnswer::decode(&b), Some(ans));
        assert_eq!(SetAnswer::decode(&b[..16]), None);
        let mut bad = b;
        bad[8] = 3;
        assert_eq!(SetAnswer::decode(&bad), None);
        assert_eq!(locked_age(Some(4_999)), 4_999u64.to_le_bytes());
        assert_eq!(decode_locked_age(&locked_age(Some(4_999))), Some(Some(4_999)));
        assert_eq!(decode_locked_age(&locked_age(None)), Some(None));
        assert_eq!(decode_locked_age(&[0; 7]), None);
        assert!(in_range(MIN_MS) && in_range(MAX_MS - 1));
        assert!(!in_range(0) && !in_range(MIN_MS - 1) && !in_range(MAX_MS));
    }
}
