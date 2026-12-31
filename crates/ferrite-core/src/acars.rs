//! ACARS (chapter 27b, on trial): the VHF air-ground messages' frame after its SOH, parsed into fixed fields
//! ([`parse`]), blocks of one message joined and the last few messages kept in RAM ([`Log`]), and what the common
//! labels mean ([`label`]). Pure logic, no heap; the radio's modem (the BK4829's FSK at 2400 bit/s, ferrite#192)
//! is not connected yet.
//!
//! A frame, as it comes after the bit sync, the two SYNs and SOH, each character 7-bit ASCII with odd parity:
//!
//! ```text
//! mode (1) | registration (7, dot-padded) | technical ack (1: NAK or a letter) | label (2) | block ID (1)
//! | STX, text | ETX (the last block) or ETB (more follow) | CRC (2, low byte first) | DEL
//! ```
//!
//! With no text, ETX (or ETB) comes straight after the block ID. A block ID that is a digit says the aircraft sent
//! it (a downlink); its text starts with the message number (4, `M01A`: the last letter is the block's place in
//! the message) and the flight (6, `AC0123`). A letter is a ground station's (an uplink), with neither.
//!
//! The check is CRC-16/KERMIT (polynomial 0x1021 reflected, so 0x8408 shifting right; initial 0; no final XOR)
//! over every byte from the mode to the ETX or ETB as received, parity bits included. [`tests`] builds a frame
//! with [`encode`] and checks it, and the standard check value of "123456789" (0x2189).

/// The control characters a frame uses.
pub const SOH: u8 = 0x01;
pub const STX: u8 = 0x02;
pub const ETX: u8 = 0x03;
pub const NAK: u8 = 0x15;
pub const SYN: u8 = 0x16;
pub const ETB: u8 = 0x17;
pub const DEL: u8 = 0x7F;

/// The most text one block carries (with the message number and flight on a downlink).
pub const TEXT_MAX: usize = 220;
/// Mode, registration, ack, label and block ID: the fixed part after SOH.
const HEAD: usize = 12;

/// CRC-16/KERMIT, bit at a time (a frame is under 250 bytes, a few a minute: no table in the image). Inlined: this
/// module is in the firmware's slow flash, and the DSP task's ACARS receiver checks each frame with it
/// (`acarsrx`, in interrupt context).
#[inline(always)]
pub fn crc16(data: &[u8]) -> u16 {
    let mut c = 0u16;
    for &b in data {
        c ^= b as u16;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x8408 } else { c >> 1 };
        }
    }
    c
}

/// The byte with bit 7 set so it has an odd number of ones (as sent).
pub const fn with_parity(c: u8) -> u8 {
    let c = c & 0x7F;
    if c.count_ones().is_multiple_of(2) { c | 0x80 } else { c }
}

/// Why bytes aren't a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than the fixed part, its end and the CRC.
    Short,
    /// After the block ID came neither STX nor ETX/ETB.
    NoStart,
    /// No ETX or ETB after the text.
    NoEnd,
    /// The CRC's two bytes are missing.
    NoCrc,
}

/// One block, parsed: every field fixed-size, the text with its parity bits taken off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub mode: u8,
    /// The aircraft's registration as sent, dot-padded on the left (`.C-FTJO`); [`Frame::reg`] trims it.
    pub reg_raw: [u8; 7],
    /// NAK (none) or the letter of the block acknowledged.
    pub ack: u8,
    /// Two characters; `_` and DEL is the general response, shown as `_d` ([`label_text`]).
    pub label: [u8; 2],
    pub block: u8,
    /// A downlink's message number (`M01A`) and flight (`AC0123`); zeros when the frame has none.
    pub msgno: [u8; 4],
    pub flight: [u8; 6],
    text: [u8; TEXT_MAX],
    len: u8,
    /// It ended with ETB: more blocks of the message follow.
    pub more: bool,
    pub crc_ok: bool,
    /// The CRC as received (two copies of one block heard have the same).
    pub crc: u16,
    /// Bytes from the mode to the end whose parity was even (wrong).
    pub parity: u8,
}

impl Frame {
    const EMPTY: Frame = Frame {
        mode: 0,
        reg_raw: [0; 7],
        ack: 0,
        label: [0; 2],
        block: 0,
        msgno: [0; 4],
        flight: [0; 6],
        text: [0; TEXT_MAX],
        len: 0,
        more: false,
        crc_ok: false,
        crc: 0,
        parity: 0,
    };

    /// From a ground station (block ID not a digit).
    pub fn up(&self) -> bool {
        !self.block.is_ascii_digit()
    }

    /// The free text (after a downlink's message number and flight).
    pub fn text(&self) -> &[u8] {
        &self.text[..self.len as usize]
    }

    pub fn reg(&self) -> &[u8] {
        trim_reg(&self.reg_raw)
    }
}

/// A registration without its leading dots (and any NUL padding).
pub fn trim_reg(r: &[u8]) -> &[u8] {
    let s = r.iter().position(|&c| c != b'.').unwrap_or(r.len());
    let e = r.iter().rposition(|&c| c != 0 && c != b'.').map_or(s, |e| e + 1);
    &r[s..e.max(s)]
}

/// A field as text: up to the first NUL.
pub fn field(f: &[u8]) -> &[u8] {
    &f[..f.iter().position(|&c| c == 0).unwrap_or(f.len())]
}

/// A label as shown: DEL as `d` (`_d`, the general response).
pub fn label_text(l: [u8; 2]) -> [u8; 2] {
    l.map(|c| if c == DEL { b'd' } else { c })
}

/// The bytes after SOH, up to and including the CRC (a DEL after it, or anything else, is ignored).
pub fn parse(b: &[u8]) -> Result<Frame, Error> {
    if b.len() < HEAD + 1 + 2 {
        return Err(Error::Short);
    }
    let c = |x: u8| x & 0x7F;
    let mut f = Frame::EMPTY;
    f.mode = c(b[0]);
    for (d, &s) in f.reg_raw.iter_mut().zip(&b[1..8]) {
        *d = c(s);
    }
    f.ack = c(b[8]);
    f.label = [c(b[9]), c(b[10])];
    f.block = c(b[11]);
    let (start, end) = match c(b[HEAD]) {
        STX => (HEAD + 1, (HEAD + 1..b.len()).find(|&i| matches!(c(b[i]), ETX | ETB)).ok_or(Error::NoEnd)?),
        ETX | ETB => (HEAD, HEAD),
        _ => return Err(Error::NoStart),
    };
    if b.len() < end + 3 {
        return Err(Error::NoCrc);
    }
    f.more = c(b[end]) == ETB;
    f.parity = b[..=end].iter().filter(|x| x.count_ones().is_multiple_of(2)).count().min(255) as u8;
    f.crc = u16::from_le_bytes([b[end + 1], b[end + 2]]);
    f.crc_ok = crc16(&b[..=end]) == f.crc;
    let mut t = &b[start..end];
    if !f.up() && start > HEAD {
        let n = t.len().min(4);
        for (d, &s) in f.msgno.iter_mut().zip(&t[..n]) {
            *d = c(s);
        }
        t = &t[n..];
        let n = t.len().min(6);
        for (d, &s) in f.flight.iter_mut().zip(&t[..n]) {
            *d = c(s);
        }
        t = &t[n..];
    }
    let n = t.len().min(TEXT_MAX);
    for (d, &s) in f.text.iter_mut().zip(&t[..n]) {
        *d = c(s);
    }
    f.len = n as u8;
    Ok(f)
}

/// What [`encode`] sends.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fields<'a> {
    pub mode: u8,
    /// Up to 7 characters; dots fill the left.
    pub reg: &'a [u8],
    pub ack: u8,
    pub label: [u8; 2],
    pub block: u8,
    /// A downlink's message number and flight, sent first in the text when the text isn't empty.
    pub msgno: &'a [u8],
    pub flight: &'a [u8],
    pub text: &'a [u8],
    /// ETB instead of ETX.
    pub more: bool,
}

/// A frame's bytes after SOH, as sent (parity, CRC, DEL), into `out`; returns its length (0: `out` too short).
/// For the samples (the simulator, `acars feed`) and the tests.
pub fn encode(f: &Fields, out: &mut [u8]) -> usize {
    let body = f.msgno.len().min(4) + f.flight.len().min(6) + f.text.len();
    let has_text = body > 0;
    let need = HEAD + 1 + if has_text { body + 1 } else { 0 } + 3;
    if out.len() < need {
        return 0;
    }
    let mut n = 0;
    let mut put = |c: u8| {
        out[n] = with_parity(c);
        n += 1;
    };
    put(f.mode);
    let r = &f.reg[..f.reg.len().min(7)];
    for _ in r.len()..7 {
        put(b'.');
    }
    r.iter().for_each(|&c| put(c));
    put(f.ack);
    put(f.label[0]);
    put(f.label[1]);
    put(f.block);
    if has_text {
        put(STX);
        f.msgno[..f.msgno.len().min(4)].iter().chain(&f.flight[..f.flight.len().min(6)]).chain(f.text).for_each(|&c| put(c));
    }
    put(if f.more { ETB } else { ETX });
    let crc = crc16(&out[..n]);
    out[n..n + 2].copy_from_slice(&crc.to_le_bytes());
    out[n + 2] = DEL;
    n + 3
}

// ---- labels -------------------------------------------------------------------------------------------------------

/// What a label is: a tag for the list (up to 4 characters) and a short meaning. Written for Ferrite from the
/// labels commonly heard; airlines use many more of their own.
#[derive(Clone, Copy, Debug)]
pub struct Label {
    pub code: [u8; 2],
    pub tag: &'static str,
    pub meaning: &'static str,
}

const fn l(code: &[u8; 2], tag: &'static str, meaning: &'static str) -> Label {
    Label { code: *code, tag, meaning }
}

/// The labels Ferrite names, in code order for the binary search. A `const`: read only when a screen draws, so in
/// the slow flash with the other unnamed constants.
pub const LABELS: [Label; 33] = [
    l(b"10", "AIRL", "Airline: free text"),
    l(b"5U", "WX", "Weather request"),
    l(b"5Z", "AIRL", "Airline designated"),
    l(b"80", "OOOI", "OOOI/position"),
    l(b"A1", "ATC", "Oceanic clearance"),
    l(b"A3", "ATC", "Departure clearance"),
    l(b"A9", "ATIS", "ATIS report"),
    l(b"AA", "ATC", "FANS CPDLC"),
    l(b"B1", "ATC", "Oceanic clearance request"),
    l(b"B3", "ATC", "Departure clearance request"),
    l(b"B6", "ADS", "ADS-C report"),
    l(b"BA", "ATC", "FANS CPDLC"),
    l(b"C1", "PRT", "To the cockpit printer"),
    l(b"H1", "TEXT", "Message to/from crew"),
    l(b"MA", "MIAM", "MIAM data"),
    l(b"Q0", "TEST", "Link test"),
    l(b"Q1", "OOOI", "Departure/arrival report"),
    l(b"Q2", "ETA", "ETA report"),
    l(b"Q3", "TIME", "Clock update"),
    l(b"Q7", "DLAY", "Delay report"),
    l(b"QA", "OUT", "Out, with fuel"),
    l(b"QB", "OFF", "Off report"),
    l(b"QC", "ON", "On report"),
    l(b"QD", "IN", "In, with fuel"),
    l(b"QE", "OUT", "Out, with destination"),
    l(b"QF", "OFF", "Off, with destination"),
    l(b"QM", "IN", "Arrival information"),
    l(b"QN", "DIV", "Diversion report"),
    l(b"RA", "PRT", "To the cockpit printer"),
    l(b"SA", "LINK", "Media advisory"),
    l(b"SQ", "SQ", "Ground station squitter"),
    l(b"_j", "ACK", "No information"),
    l(b"_\x7f", "ACK", "General response"),
];

/// What a data report is (ACARS-4.3): a name, or an H1 sub-label Ferrite doesn't name ("data (#XXX)").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataKind {
    Named(&'static str),
    Sub([u8; 3]),
}

/// The labels whose text is always data for a machine: ADS-C, FANS CPDLC both ways, MIAM.
const DATA_LABELS: [[u8; 2]; 4] = [*b"B6", *b"AA", *b"BA", *b"MA"];

/// ACARS-4.3: a message that is data rather than words, by its label and its text's start: [`DATA_LABELS`], or an
/// H1 whose text starts with `#` and a three-character sub-label (after "- " as some aircraft send it): #DFB the
/// aircraft's data unit (ACMS reports), #CFB the maintenance computer, #M1B/#M2B the flight management computer.
pub fn data_kind(code: [u8; 2], text: &[u8]) -> Option<DataKind> {
    if DATA_LABELS.contains(&code) {
        return Some(DataKind::Named(label(code).meaning));
    }
    if code != *b"H1" {
        return None;
    }
    let t = text.strip_prefix(b"- ").unwrap_or(text);
    let sub: [u8; 3] = match t {
        [b'#', a, b, c, ..] if [a, b, c].iter().all(|x| x.is_ascii_alphanumeric()) => [*a, *b, *c],
        _ => return None,
    };
    Some(match &sub {
        b"DFB" => DataKind::Named("Aircraft data report"),
        b"CFB" => DataKind::Named("Fault report"),
        b"M1B" | b"M2B" => DataKind::Named("Flight computer message"),
        _ => DataKind::Sub(sub),
    })
}

/// A numbered label not in [`LABELS`] (airlines define their own).
const AIRLINE: Label = l(b"00", "AIRL", "Airline defined");
const UNKNOWN: Label = l(b"??", "MSG", "Unknown label");

/// What label `code` (as received, DEL and all) is.
pub fn label(code: [u8; 2]) -> Label {
    match LABELS.binary_search_by(|x| x.code.cmp(&code)) {
        Ok(i) => LABELS[i],
        Err(_) if code[0].is_ascii_digit() => AIRLINE,
        Err(_) => UNKNOWN,
    }
}

// ---- messages -----------------------------------------------------------------------------------------------------

/// A message kept: a block, or blocks joined. Its text is in the [`Log`]'s pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Msg {
    pub reg: [u8; 7],
    pub flight: [u8; 6],
    pub msgno: [u8; 4],
    pub label: [u8; 2],
    pub mode: u8,
    pub ack: u8,
    /// The first block's ID.
    pub block: u8,
    /// [`CRC_BAD`], [`UP`], [`CUT`], [`GAP`].
    pub flags: u8,
    /// Blocks joined (1 for a single block).
    pub blocks: u8,
    /// Characters with bad parity, all blocks.
    pub parity: u8,
    /// The frequency it came on (10 Hz units; ACARS-3.1: the slot's frequency is any).
    pub freq: crate::freq::Freq10,
    /// When it came (the caller's seconds; ages wrap); for a repeat, the last time.
    pub at_s: u32,
    /// Times heard again after the first ([`Log`]'s repeats: a message without text merged into its aircraft's
    /// newest row; 255 at most).
    pub repeats: u8,
    at: u16,
    len: u16,
}

/// The CRC failed: kept and shown, marked.
pub const CRC_BAD: u8 = 1;
/// From a ground station.
pub const UP: u8 = 2;
/// Text cut: joined blocks past [`JOIN_MAX`].
pub const CUT: u8 = 4;
/// Blocks missing: a block's letter skipped one, or the last block never came ([`JOIN_S`]).
pub const GAP: u8 = 8;
/// Data for a machine, not words (ACARS-4.3, [`data_kind`]): decided by the first block.
pub const DATA: u8 = 16;

impl Msg {
    fn of(f: &Frame, freq: crate::freq::Freq10, now_s: u32) -> Msg {
        let flags = if f.crc_ok { 0 } else { CRC_BAD } | if f.up() { UP } else { 0 } | if data_kind(f.label, f.text()).is_some() { DATA } else { 0 };
        Msg {
            reg: f.reg_raw,
            flight: f.flight,
            msgno: f.msgno,
            label: f.label,
            mode: f.mode,
            ack: f.ack,
            block: f.block,
            flags,
            blocks: 1,
            parity: f.parity,
            freq,
            at_s: now_s,
            repeats: 0,
            at: 0,
            len: 0,
        }
    }

    pub fn up(&self) -> bool {
        self.flags & UP != 0
    }

    pub fn crc_ok(&self) -> bool {
        self.flags & CRC_BAD == 0
    }

    pub fn reg(&self) -> &[u8] {
        trim_reg(&self.reg)
    }

    /// Whether it has text (joined blocks' text counts).
    pub fn has_text(&self) -> bool {
        self.len > 0
    }

    /// Its text's length (joined blocks).
    pub fn text_len(&self) -> u16 {
        self.len
    }

    /// Data for a machine (ACARS-4.3): not counted as text by the list's * (ACARS-4.2).
    pub fn is_data(&self) -> bool {
        self.flags & DATA != 0
    }

    /// The flight, trimmed (empty: none).
    pub fn flight(&self) -> &[u8] {
        field(&self.flight).trim_ascii()
    }

    /// The airline's two-letter code from the flight (IATA: letters or a digit with a letter), if it has one.
    pub fn airline(&self) -> Option<[u8; 2]> {
        let f = self.flight();
        let ok = f.len() >= 3 && f[..2].iter().all(|c| c.is_ascii_alphanumeric()) && !f[..2].iter().all(u8::is_ascii_digit);
        ok.then(|| [f[0], f[1]])
    }

    /// Same message, another block: same aircraft, and the same message number (but its block letter) on a
    /// downlink, the same label and mode on an uplink.
    fn joins(&self, n: &Msg) -> bool {
        self.reg == n.reg
            && self.up() == n.up()
            && if self.up() { (self.label, self.mode) == (n.label, n.mode) } else { self.msgno[..3] == n.msgno[..3] && self.flight == n.flight }
    }
}

/// Joined text kept for one message: eight blocks; more is cut ([`CUT`]) (ACARS-2.4).
pub const JOIN_MAX: usize = 8 * TEXT_MAX;
/// Messages being joined at once.
pub const PARTS: usize = 2;
/// A message whose next block hasn't come in this long is kept as it is, marked [`GAP`].
pub const JOIN_S: u32 = 30;
/// A block heard again (the same CRC) within this long is the same block resent: kept once.
pub const DUP_S: u32 = 60;
/// The CRCs remembered for that.
const RECENT: usize = 8;

/// A message being joined: its text so far is in the pool already (`m.at`, `m.len`), any text kept since after it
/// (ACARS-2.4).
#[derive(Clone, Copy)]
struct Part {
    m: Msg,
    /// The last block's time, and the block letter expected next (a downlink's message number's last character).
    last_s: u32,
    next: u8,
    used: bool,
}

/// The last `N` messages, newest first, their text in a `POOL`-byte ring (a message whose text is written over goes
/// with it), and the messages being joined, their text in the same ring.
pub struct Log<const N: usize, const POOL: usize> {
    msgs: [Msg; N],
    head: u8,
    count: u8,
    pool: [u8; POOL],
    wr: u16,
    parts: [Part; PARTS],
    /// The last [`RECENT`] CRCs and when they came ([`DUP_S`]).
    recent: [(u16, u32); RECENT],
    recent_at: u8,
    /// Moves on with every change (the screens draw again).
    pub version: u32,
    /// Frames since power-on, those with a bad CRC, and copies dropped (ACARS-2.3, ACARS-2.6).
    pub frames: u16,
    pub bad: u16,
    pub dups: u16,
}

impl<const N: usize, const POOL: usize> Default for Log<N, POOL> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize, const POOL: usize> Log<N, POOL> {
    const PART0: Part = Part { m: Msg { reg: [0; 7], flight: [0; 6], msgno: [0; 4], label: [0; 2], mode: 0, ack: 0, block: 0, flags: 0, blocks: 0, parity: 0, freq: 0, at_s: 0, repeats: 0, at: 0, len: 0 }, last_s: 0, next: 0, used: false };

    pub const fn new() -> Self {
        assert!(N <= 255 && POOL <= u16::MAX as usize && POOL >= JOIN_MAX);
        Log {
            msgs: [Self::PART0.m; N],
            head: 0,
            count: 0,
            pool: [0; POOL],
            wr: 0,
            parts: [Self::PART0; PARTS],
            recent: [(0, 0); RECENT],
            recent_at: 0,
            version: 0,
            frames: 0,
            bad: 0,
            dups: 0,
        }
    }

    pub fn len(&self) -> u16 {
        self.count as u16
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Message `i`, 0 the newest, and its text (line feeds kept, other control characters stored as spaces).
    pub fn get(&self, i: u16) -> Option<(Msg, &[u8])> {
        if i >= self.count as u16 {
            return None;
        }
        let m = self.msgs[(self.head as usize + N - 1 - i as usize) % N];
        Some((m, &self.pool[m.at as usize..(m.at + m.len) as usize]))
    }

    pub fn clear(&mut self) {
        let v = self.version;
        *self = Self::new();
        self.version = v.wrapping_add(1);
    }

    /// A frame heard at `now_s` on frequency `freq`: kept, joined to the message it continues, or dropped as a copy.
    pub fn push(&mut self, f: &Frame, freq: crate::freq::Freq10, now_s: u32) {
        self.tick(now_s);
        self.frames = self.frames.saturating_add(1);
        if !f.crc_ok {
            self.bad = self.bad.saturating_add(1);
        } else if self.recent.iter().any(|&(c, t)| c == f.crc && t != 0 && now_s.wrapping_sub(t).wrapping_add(1) <= DUP_S) {
            // (`t` is the second it came with its low bit set, so up to 1 s late: a copy in the same even second
            // read as 2^32 - 1 seconds old, and was kept twice)
            self.dups = self.dups.saturating_add(1);
            return;
        } else {
            self.recent[self.recent_at as usize % RECENT] = (f.crc, now_s | 1);
            self.recent_at = self.recent_at.wrapping_add(1);
        }
        let m = Msg::of(f, freq, now_s);
        // a block with a bad CRC stands alone: its fields can't be trusted to join it
        if f.crc_ok {
            if let Some(k) = self.parts.iter().position(|p| p.used && p.m.joins(&m)) {
                let p = &mut self.parts[k];
                if !p.m.up() && m.msgno[3] != p.next {
                    p.m.flags |= GAP;
                }
                p.m.blocks = p.m.blocks.saturating_add(1);
                p.m.parity = p.m.parity.saturating_add(m.parity);
                (p.last_s, p.next) = (now_s, m.msgno[3].wrapping_add(1));
                let n = f.text().len().min(JOIN_MAX - p.m.len as usize);
                if n < f.text().len() {
                    p.m.flags |= CUT;
                }
                self.append(k, &f.text()[..n]);
                if !f.more {
                    self.finish(k);
                }
                return;
            }
            if f.more {
                let k = match self.parts.iter().position(|p| !p.used) {
                    Some(k) => k,
                    None => {
                        let k = if self.parts[0].last_s.wrapping_sub(self.parts[1].last_s) as i32 <= 0 { 0 } else { 1 };
                        self.parts[k].m.flags |= GAP;
                        self.finish(k);
                        k
                    }
                };
                let at = self.room(f.text().len(), PARTS);
                self.store(at, f.text());
                let m = Msg { at: at as u16, len: f.text().len() as u16, ..m };
                self.parts[k] = Part { m, last_s: now_s, next: m.msgno[3].wrapping_add(1), used: true };
                return;
            }
        }
        self.keep(m, f.text());
    }

    /// Time passes: a message whose next block is overdue is kept as it is ([`JOIN_S`]).
    pub fn tick(&mut self, now_s: u32) {
        for k in 0..PARTS {
            if self.parts[k].used && now_s.wrapping_sub(self.parts[k].last_s) >= JOIN_S {
                self.parts[k].m.flags |= GAP;
                self.finish(k);
            }
        }
    }

    /// A joined message done: listed, its text where it already is in the pool.
    fn finish(&mut self, k: usize) {
        self.parts[k].used = false;
        self.put(self.parts[k].m);
    }

    /// A block's text `t` added to message `k` being joined (ACARS-2.4), in place, with no second buffer: written at
    /// the write point and turned down to the end of the message's text, the text kept since moving up past it.
    /// When the pool's end comes first (or the ring went round since), the message's text moves to the write point
    /// (or the pool's start) with the block after it.
    fn append(&mut self, k: usize, t: &[u8]) {
        let n = t.len();
        if n == 0 {
            return;
        }
        let (at, len) = (self.parts[k].m.at as usize, self.parts[k].m.len as usize);
        let (end, wr) = (at + len, self.wr as usize);
        if wr >= end && wr + n <= POOL {
            // (the message is still there, so the ring hasn't come round to it: all from its end to the write point
            // was written since)
            self.room(n, k);
            self.store(wr, t);
            self.pool[end..wr + n].rotate_right(n);
            let moved = |m: &mut Msg| {
                if (end..wr).contains(&(m.at as usize)) {
                    m.at += n as u16;
                }
            };
            self.msgs.iter_mut().for_each(moved);
            for (j, p) in self.parts.iter_mut().enumerate() {
                if j != k && p.used {
                    moved(&mut p.m);
                }
            }
        } else {
            let a = self.room(len + n, k);
            self.pool.copy_within(at..end, a);
            self.store(a + len, t);
            self.parts[k].m.at = a as u16;
        }
        self.parts[k].m.len += n as u16;
    }

    /// Text into the pool at `at`: line feeds kept, other control characters (and bytes past `~`) as spaces, so a
    /// screen shows it as it is.
    fn store(&mut self, at: usize, t: &[u8]) {
        for (d, &c) in self.pool[at..at + t.len()].iter_mut().zip(t) {
            *d = if c == b'\n' || (0x20..0x7F).contains(&c) { c } else { b' ' };
        }
    }

    fn keep(&mut self, m: Msg, text: &[u8]) {
        if text.is_empty() && self.repeat(&m) {
            return;
        }
        if self.copy(&m, text) {
            return;
        }
        let at = self.room(text.len(), PARTS);
        self.store(at, text);
        self.put(Msg { at: at as u16, len: text.len() as u16, ..m });
    }

    /// A message without text, its CRC good, that repeats its aircraft's newest row (the same direction, label and
    /// flight, no text either: link tests, acks, general responses): that row counts it, takes its time and moves to
    /// the front. False: kept as a row of its own.
    fn repeat(&mut self, m: &Msg) -> bool {
        if !m.crc_ok() {
            return false;
        }
        let at = |i: usize| (self.head as usize + N - 1 - i) % N;
        let Some(i) = (0..self.count as usize).find(|&i| self.msgs[at(i)].reg == m.reg) else { return false };
        let o = self.msgs[at(i)];
        if o.len > 0 || !o.crc_ok() || (o.up(), o.label, o.flight) != (m.up(), m.label, m.flight) {
            return false;
        }
        for k in (1..=i).rev() {
            self.msgs[at(k)] = self.msgs[at(k - 1)];
        }
        let repeats = o.repeats.saturating_add(1);
        self.msgs[at(0)] = Msg { repeats, at: o.at, len: 0, ..*m };
        self.version = self.version.wrapping_add(1);
        true
    }

    /// ACARS-2.6 (ferrite#853): a downlink block of which a copy is listed, one of the two with a bad CRC (the same
    /// aircraft, label and message number, a single block, within [`DUP_S`]): one row, the better copy's (a good CRC,
    /// else fewer characters with parity wrong), in the listed row's place. True: taken care of.
    fn copy(&mut self, m: &Msg, text: &[u8]) -> bool {
        if m.up() || m.msgno == [0; 4] {
            return false; // (an uplink has no message number to tell its blocks apart)
        }
        let find = |l: &Self| {
            (0..(l.count as usize).min(RECENT)).map(|i| l.row(i)).find(|&k| {
                let o = &l.msgs[k];
                (o.reg, o.msgno, o.label, o.up(), o.blocks) == (m.reg, m.msgno, m.label, false, 1)
                    && (!o.crc_ok() || !m.crc_ok())
                    && m.at_s.wrapping_sub(o.at_s) < DUP_S
            })
        };
        let Some(k) = find(self) else { return false };
        self.dups = self.dups.saturating_add(1);
        let o = self.msgs[k];
        let better = if m.crc_ok() != o.crc_ok() { m.crc_ok() } else { m.parity < o.parity };
        if better {
            let at = self.room(text.len(), PARTS);
            self.store(at, text);
            let new = Msg { at: at as u16, len: text.len() as u16, ..*m };
            // (the room taken may have dropped the old row, the oldest's text written over: then a row of its own)
            match find(self) {
                Some(k) => {
                    self.msgs[k] = new;
                    self.version = self.version.wrapping_add(1);
                }
                None => self.put(new),
            }
        }
        true
    }

    /// Row `i`'s index in `msgs`, 0 the newest.
    fn row(&self, i: usize) -> usize {
        (self.head as usize + N - 1 - i) % N
    }

    /// Where `len` bytes of text go in the pool: at the write point, or at its start when they don't fit before the
    /// end; the messages whose text that covers are dropped (the oldest, as the pool is written in turn), and so is
    /// a message being joined whose text it covers (but `skip`, the one being moved there).
    fn room(&mut self, len: usize, skip: usize) -> usize {
        let mut a = self.wr as usize;
        if a + len > POOL {
            a = 0;
        }
        let b = a + len;
        if len > 0 {
            let over = |m: &Msg| m.len > 0 && (m.at as usize) < b && a < (m.at + m.len) as usize;
            let mut drop = 0;
            for k in 0..self.count as usize {
                if over(&self.msgs[(self.head as usize + N - self.count as usize + k) % N]) {
                    drop = k + 1;
                }
            }
            self.count -= drop as u8;
            for (j, p) in self.parts.iter_mut().enumerate() {
                if j != skip && p.used && over(&p.m) {
                    p.used = false;
                }
            }
        }
        self.wr = b as u16;
        a
    }

    fn put(&mut self, m: Msg) {
        self.msgs[self.head as usize] = m;
        self.head = ((self.head as usize + 1) % N) as u8;
        self.count = (self.count + 1).min(N as u8);
        self.version = self.version.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn frame(f: &Fields) -> Vec<u8> {
        let mut b = [0u8; 400];
        let n = encode(f, &mut b);
        assert!(n > 0);
        b[..n].to_vec()
    }

    const DOWN: Fields = Fields {
        mode: b'2',
        reg: b"C-FIUA",
        ack: NAK,
        label: *b"H1",
        block: b'3',
        msgno: b"M01A",
        flight: b"AC0115",
        text: b"POSN49123W123158,0712,350,CYVR,KSFO",
        more: false,
    };

    /// ACARS-2.2: the CRC variant: CRC-16/KERMIT's check value, and a built frame's CRC sits low byte first after ETX.
    #[test]
    fn crc_is_kermit() {
        assert_eq!(crc16(b"123456789"), 0x2189);
        let b = frame(&DOWN);
        let end = b.iter().position(|&c| c & 0x7F == ETX).unwrap();
        assert_eq!(u16::from_le_bytes([b[end + 1], b[end + 2]]), crc16(&b[..=end]));
        // KERMIT is reflected with no final XOR: the CRC over the frame and its CRC is 0
        assert_eq!(crc16(&b[..end + 3]), 0);
        assert_eq!(b[end + 3], DEL);
    }

    /// ACARS-2.2: every character sent with odd parity.
    #[test]
    fn every_byte_has_odd_parity() {
        for c in 0..128u8 {
            assert_eq!(with_parity(c).count_ones() % 2, 1);
            assert_eq!(with_parity(c) & 0x7F, c);
        }
        let b = frame(&DOWN);
        let end = b.len() - 3;
        assert!(b[..end].iter().all(|c| c.count_ones() % 2 == 1));
    }

    /// ACARS-2.1, ACARS-2.5: a downlink's fields, its message number and flight.
    #[test]
    fn parses_a_downlink() {
        let f = parse(&frame(&DOWN)).unwrap();
        assert!(f.crc_ok && !f.up() && !f.more);
        assert_eq!((f.mode, f.reg(), &f.reg_raw, f.ack), (b'2', &b"C-FIUA"[..], b".C-FIUA", NAK));
        assert_eq!((&f.label, f.block, &f.msgno, &f.flight), (b"H1", b'3', b"M01A", b"AC0115"));
        assert_eq!(f.text(), b"POSN49123W123158,0712,350,CYVR,KSFO");
        assert_eq!(f.parity, 0);
    }

    /// ACARS-2.5: an uplink (a letter block ID) has no message number or flight.
    #[test]
    fn parses_an_uplink() {
        let up = Fields { block: b'A', msgno: b"", flight: b"", label: *b"RA", text: b"METAR CYVR 240700Z", ack: b'2', ..DOWN };
        let f = parse(&frame(&up)).unwrap();
        assert!(f.crc_ok && f.up());
        assert_eq!((f.msgno, f.flight, f.ack), ([0; 4], [0; 6], b'2'));
        assert_eq!(f.text(), b"METAR CYVR 240700Z");
    }

    /// ACARS-2.1: no text, ETX straight after the block ID.
    #[test]
    fn no_text_has_etx_after_the_block_id() {
        let q0 = Fields { label: *b"Q0", msgno: b"", flight: b"", text: b"", ..DOWN };
        let b = frame(&q0);
        assert_eq!(b[HEAD] & 0x7F, ETX);
        let f = parse(&b).unwrap();
        assert!(f.crc_ok && f.text().is_empty() && f.msgno == [0; 4]);
        assert_eq!(label(f.label).meaning, "Link test");
    }

    /// ACARS-10: `_` and DEL is the general response, shown `_d`.
    #[test]
    fn general_response_label_is_shown_as_underscore_d() {
        let f = parse(&frame(&Fields { label: [b'_', DEL], text: b"", ..DOWN })).unwrap();
        assert_eq!(label_text(f.label), *b"_d");
        assert_eq!(label(f.label).meaning, "General response");
    }

    /// ACARS-2.5: a downlink too short for its number and flight keeps what came.
    #[test]
    fn short_downlink_text_fills_what_it_has() {
        let f = parse(&frame(&Fields { msgno: b"M02", flight: b"", text: b"", ..DOWN })).unwrap();
        assert_eq!((&f.msgno, f.flight, f.text()), (b"M02\0", [0; 6], &b""[..]));
    }

    /// ACARS-2.2: a bad CRC or parity is counted; the frame is still read.
    #[test]
    fn a_bad_crc_or_parity_is_counted_not_refused() {
        let mut b = frame(&DOWN);
        b[20] ^= 0x01; // one bit: parity and CRC both fail
        let f = parse(&b).unwrap();
        assert!(!f.crc_ok);
        assert_eq!(f.parity, 1);
        let mut b = frame(&DOWN);
        let end = b.len() - 3;
        b[end + 1] ^= 0xFF; // the CRC itself
        let f = parse(&b).unwrap();
        assert!(!f.crc_ok && f.parity == 0);
    }

    /// ACARS-2.1: bytes without a frame's shape are refused.
    #[test]
    fn broken_frames_are_errors() {
        let b = frame(&DOWN);
        assert_eq!(parse(&b[..5]), Err(Error::Short));
        let mut x = b.clone();
        x[HEAD] = with_parity(b'X');
        assert_eq!(parse(&x), Err(Error::NoStart));
        let end = b.len() - 4; // the ETX
        assert_eq!(parse(&b[..end]), Err(Error::NoEnd));
        assert_eq!(parse(&b[..end + 2]), Err(Error::NoCrc));
        assert!(parse(&b[..end + 3]).is_ok(), "the DEL is optional");
    }

    /// ACARS-2.1: a block's text is at most 220 characters.
    #[test]
    fn text_past_220_is_cut() {
        let long = [b'X'; 300];
        let f = parse(&frame(&Fields { msgno: b"", flight: b"", block: b'B', text: &long, ..DOWN })).unwrap();
        assert!(f.crc_ok);
        assert_eq!(f.text().len(), TEXT_MAX);
    }

    /// ACARS-10: the label table, sorted for its search; other numbered labels are airlines'.
    #[test]
    fn labels_are_sorted_and_found() {
        assert!(LABELS.windows(2).all(|w| w[0].code < w[1].code));
        assert!(LABELS.iter().all(|l| !l.tag.is_empty() && l.tag.len() <= 4 && l.meaning.len() <= 28));
        assert_eq!(label(*b"H1").meaning, "Message to/from crew");
        assert_eq!(label(*b"5Z").tag, "AIRL");
        assert_eq!(label(*b"47").meaning, "Airline defined");
        assert_eq!(label(*b"ZZ").meaning, "Unknown label");
    }

    /// ACARS-4, ACARS-6: the registration without its dots; the airline code from the flight.
    #[test]
    fn registrations_and_airlines() {
        assert_eq!(trim_reg(b"..N1234"), b"N1234");
        assert_eq!(trim_reg(b"......."), b"");
        let m = Msg { flight: *b"AC0115", ..Msg::default() };
        assert_eq!(m.airline(), Some(*b"AC"));
        assert_eq!(Msg { flight: *b"2L0412", ..m }.airline(), Some(*b"2L"));
        assert_eq!(Msg { flight: *b"123456", ..m }.airline(), None);
        assert_eq!(Msg { flight: [0; 6], ..m }.airline(), None);
    }

    type L = Log<8, 2400>;

    fn push<const K: usize, const P: usize>(l: &mut Log<K, P>, f: &Fields, now: u32) {
        l.push(&parse(&frame(f)).unwrap(), 0, now);
    }

    /// ACARS-8: the log, newest first.
    #[test]
    fn log_keeps_newest_first() {
        let mut l = L::new();
        push(&mut l, &DOWN, 10);
        push(&mut l, &Fields { reg: b"C-GWSZ", text: b"SECOND", ..DOWN }, 11);
        assert_eq!(l.len(), 2);
        let (m, t) = l.get(0).unwrap();
        assert_eq!((m.reg(), t, m.at_s), (&b"C-GWSZ"[..], &b"SECOND"[..], 11));
        assert_eq!(l.get(1).unwrap().1, DOWN.text);
        assert!(l.get(2).is_none());
    }

    /// ACARS-4.3: data reports: H1 with a #-sub-label (named or not, after "- " too), and ADS-C, CPDLC and MIAM
    /// whatever their text; a plain H1 is words. The flag is set as the message is kept. The two #DFB texts are
    /// ACMS reports the black radio heard near Vancouver (Nov 25, 2026); the others are made up in their shape.
    #[test]
    fn data_reports_are_known_by_label_and_sub_label() {
        use DataKind::*;
        assert_eq!(data_kind(*b"H1", b"#DFB50101C-FKWJB737-800261125WS1057KLASCYVR0710WJX79B"), Some(Named("Aircraft data report")));
        assert_eq!(data_kind(*b"H1", b"#DFBTRP 222416  48.6463 -122.2918 150 141.9 337   3352 0.03003"), Some(Named("Aircraft data report")));
        assert_eq!(data_kind(*b"H1", b"- #CFBFLR/FR2611251922"), Some(Named("Fault report")));
        assert_eq!(data_kind(*b"H1", b"#M2BPOSN49123W123158"), Some(Named("Flight computer message")));
        assert_eq!(data_kind(*b"H1", b"#T1B018CE0000006002349C5"), Some(Sub(*b"T1B")));
        assert_eq!(data_kind(*b"H1", b"REQ WX UPDATE CYYZ"), None);
        assert_eq!(data_kind(*b"H1", b"# 12"), None);
        assert_eq!(data_kind(*b"B6", b"/YVRDLYA.ADS.C-FIUA07EE"), Some(Named("ADS-C report")));
        for c in [*b"AA", *b"BA", *b"MA"] {
            assert!(data_kind(c, b"").is_some());
        }
        let mut l = L::new();
        push(&mut l, &Fields { text: b"#DFB018CE0000006002349C500000100007F", ..DOWN }, 10);
        push(&mut l, &Fields { msgno: b"M02A", ..DOWN }, 11);
        assert!(!l.get(0).unwrap().0.is_data() && l.get(1).unwrap().0.is_data());
        assert_eq!(l.get(1).unwrap().0.text_len(), 36);
    }

    /// ACARS-4.1: a message without text that repeats its aircraft's newest row (the same label, direction and
    /// flight, no text) is counted on that row, which moves to the front; anything else is a row of its own.
    #[test]
    fn repeats_without_text_merge_into_the_aircrafts_newest_row() {
        let mut l = L::new();
        let q0 = |block: u8| Fields { label: *b"Q0", block, msgno: b"", flight: b"", text: b"", ..DOWN };
        push(&mut l, &q0(b'1'), 10);
        push(&mut l, &Fields { reg: b"C-GWSZ", text: b"OTHER", ..DOWN }, 11);
        push(&mut l, &q0(b'2'), 12);
        push(&mut l, &q0(b'3'), 13);
        assert_eq!(l.len(), 2);
        let (m, t) = l.get(0).unwrap();
        assert_eq!((m.reg(), &m.label, m.repeats, m.at_s, t.len(), m.block), (&b"C-FIUA"[..], b"Q0", 2, 13, 0, b'3'));
        assert_eq!(l.get(1).unwrap().0.reg(), b"C-GWSZ");
        // the aircraft's newest row has text: a row of its own (and the next Q0 a new row too)
        push(&mut l, &Fields { text: b"POS", msgno: b"M05A", ..DOWN }, 14);
        push(&mut l, &q0(b'4'), 15);
        assert_eq!((l.len(), l.get(0).unwrap().0.repeats), (4, 0));
        // another label, or a bad CRC: not a repeat
        push(&mut l, &Fields { label: *b"_d", ..q0(b'5') }, 16);
        assert_eq!(l.len(), 5);
        let mut b = frame(&q0(b'6'));
        let n = b.len();
        b[n - 3] ^= 0x5A;
        l.push(&parse(&b).unwrap(), 0, 17);
        assert_eq!(l.len(), 6);
        assert!(!l.get(0).unwrap().0.crc_ok());
    }

    /// ACARS-2.3: a block heard again within 60 s is kept once; long after, it is a new message.
    #[test]
    fn a_resent_block_is_kept_once() {
        let mut l = L::new();
        push(&mut l, &DOWN, 10);
        push(&mut l, &DOWN, 20);
        assert_eq!((l.len(), l.dups), (1, 1));
        push(&mut l, &DOWN, 10 + DUP_S + 1);
        assert_eq!(l.len(), 2, "long after, it's a new message");
        // a copy in the same second as the first, an even one (its stamp is kept with the low bit set, a second
        // ahead): a copy too, not 2^32 - 1 seconds old (found by fuzz_acars_clock)
        let mut l = L::new();
        push(&mut l, &DOWN, 20);
        push(&mut l, &DOWN, 20);
        assert_eq!((l.len(), l.dups), (1, 1));
    }

    /// ACARS-2.4: a downlink's blocks joined by message number, another message between them.
    #[test]
    fn blocks_join_by_message_number() {
        let mut l = L::new();
        let a = Fields { msgno: b"M05A", text: b"FIRST BLOCK ", more: true, ..DOWN };
        let b = Fields { msgno: b"M05B", block: b'4', text: b"SECOND", more: false, ..DOWN };
        push(&mut l, &a, 10);
        assert_eq!(l.len(), 0, "waiting for the rest");
        // another aircraft's message in between
        push(&mut l, &Fields { reg: b"N37502", flight: b"UA0947", ..DOWN }, 11);
        push(&mut l, &b, 12);
        assert_eq!(l.len(), 2);
        let (m, t) = l.get(0).unwrap();
        assert_eq!((t, m.blocks, m.flags, m.block, &m.msgno), (&b"FIRST BLOCK SECOND"[..], 2, 0, b'3', b"M05A"));
    }

    /// ACARS-2.4: a skipped block letter, or a last block that never came, marks it.
    #[test]
    fn a_missing_block_is_marked() {
        let mut l = L::new();
        push(&mut l, &Fields { msgno: b"M05A", text: b"ONE", more: true, ..DOWN }, 10);
        push(&mut l, &Fields { msgno: b"M05C", text: b"THREE", ..DOWN }, 11);
        let (m, t) = l.get(0).unwrap();
        assert_eq!((t, m.flags & GAP), (&b"ONETHREE"[..], GAP));
        // and one whose last block never comes is kept after JOIN_S
        push(&mut l, &Fields { msgno: b"M06A", text: b"ALONE", more: true, ..DOWN }, 20);
        l.tick(20 + JOIN_S - 1);
        assert_eq!(l.len(), 1);
        l.tick(20 + JOIN_S);
        let (m, t) = l.get(0).unwrap();
        assert_eq!((t, m.flags & GAP), (&b"ALONE"[..], GAP));
    }

    /// Block `j` (0 for A) of a test message `id`: its own text, `len` characters, so a join's text can be checked.
    fn block_text(id: u32, j: usize, len: usize) -> Vec<u8> {
        let mut t = std::format!("{id:04}{j}").into_bytes();
        t.resize(len.max(t.len()), b'a' + ((id as usize * 7 + j) % 26) as u8);
        t.truncate(len);
        t
    }

    /// Message `id`'s blocks `texts` from aircraft `reg`, one a second from `at`; `between(l, j, now)` after each
    /// block but the last (other traffic).
    fn blocks(l: &mut L, reg: &[u8], texts: &[Vec<u8>], at: u32, between: &mut dyn FnMut(&mut L, usize, u32)) {
        for (j, t) in texts.iter().enumerate() {
            let no = [b'M', b'0', b'9', b'A' + j as u8];
            let more = j + 1 < texts.len();
            push(l, &Fields { reg, msgno: &no, text: t, more, ..DOWN }, at + 2 * j as u32);
            if more {
                between(l, j, at + 2 * j as u32 + 1);
            }
        }
    }

    /// ACARS-2.4: six and eight blocks joined whole, other aircraft's messages between every two blocks (each kept,
    /// its text whole: the joined text moves them up as it grows).
    #[test]
    fn six_and_eight_blocks_join_whole() {
        for n in [6usize, 8] {
            let mut l = L::new();
            let texts: Vec<Vec<u8>> = (0..n).map(|j| block_text(n as u32, j, TEXT_MAX)).collect();
            let mut other = |l: &mut L, j: usize, now: u32| {
                let r = [b'N', b'1', b'0', b'0' + j as u8];
                push(l, &Fields { reg: &r, text: &block_text(100 + j as u32, 0, 40 + j), ..DOWN }, now);
            };
            blocks(&mut l, b"C-FIUA", &texts, 10, &mut other);
            assert_eq!(l.len(), n as u16, "the {} others and the joined message", n - 1);
            let (m, t) = l.get(0).unwrap();
            assert_eq!((t, m.blocks, m.flags, m.block), (&texts.concat()[..], n as u8, 0, DOWN.block));
            assert_eq!(t.len(), n * TEXT_MAX);
            for i in 1..n as u16 {
                let j = n - 1 - i as usize;
                assert_eq!(l.get(i).unwrap().1, block_text(100 + j as u32, 0, 40 + j), "other {j}");
            }
        }
    }

    /// ACARS-2.4: joined text past eight blocks (1760 characters) is cut and marked.
    #[test]
    fn joined_text_past_join_max_is_cut() {
        assert_eq!(JOIN_MAX, 1760);
        let mut l = L::new();
        let texts: Vec<Vec<u8>> = (0..9).map(|j| block_text(9, j, 210)).collect();
        blocks(&mut l, b"C-FIUA", &texts, 10, &mut |_, _, _| {});
        let (m, t) = l.get(0).unwrap();
        assert_eq!((t, m.blocks, m.flags & (CUT | GAP)), (&texts.concat()[..JOIN_MAX], 9, CUT));
    }

    /// ACARS-2.4: a block missed in the middle of a long message: the rest joined, marked.
    #[test]
    fn a_long_message_missing_a_block_is_marked() {
        let mut l = L::new();
        let texts: Vec<Vec<u8>> = (0..7).map(|j| block_text(7, j, 150)).collect();
        for (j, t) in texts.iter().enumerate().filter(|&(j, _)| j != 3) {
            let no = [b'M', b'0', b'9', b'A' + j as u8];
            push(&mut l, &Fields { msgno: &no, text: t, more: j < 6, ..DOWN }, 10 + j as u32);
        }
        let (m, t) = l.get(0).unwrap();
        let want: Vec<u8> = texts.iter().enumerate().filter(|&(j, _)| j != 3).flat_map(|(_, t)| t.clone()).collect();
        assert_eq!((t, m.blocks, m.flags & (GAP | CUT)), (&want[..], 6, GAP));
    }

    /// ACARS-2.4: two long messages joined at once, their blocks in turn, with the pool's end reached on the way
    /// (the text moves to the pool's start): both whole, and the message kept between them too.
    #[test]
    fn two_long_joins_at_once_round_the_pool() {
        let mut l = L::new();
        // fill most of the pool first, so the joins reach its end
        for k in 0..7u32 {
            let r = [b'N', b'2', b'0', b'0' + k as u8];
            push(&mut l, &Fields { reg: &r, text: &block_text(200 + k, 0, 200), ..DOWN }, 1 + k);
        }
        let a: Vec<Vec<u8>> = (0..5).map(|j| block_text(1, j, 180)).collect();
        let b: Vec<Vec<u8>> = (0..5).map(|j| block_text(2, j, 120)).collect();
        for j in 0..5 {
            let no = [b'M', b'0', b'9', b'A' + j as u8];
            push(&mut l, &Fields { reg: b"C-AAAA", msgno: &no, text: &a[j], more: j < 4, ..DOWN }, 20 + 3 * j as u32);
            push(&mut l, &Fields { reg: b"C-BBBB", msgno: &no, text: &b[j], more: j < 4, ..DOWN }, 21 + 3 * j as u32);
            if j == 2 {
                push(&mut l, &Fields { reg: b"N300", text: b"BETWEEN", ..DOWN }, 22 + 3 * j as u32);
            }
        }
        let (m, t) = l.get(0).unwrap();
        assert_eq!((m.reg(), t, m.flags), (&b"C-BBBB"[..], &b.concat()[..], 0));
        let (m, t) = l.get(1).unwrap();
        assert_eq!((m.reg(), t, m.flags), (&b"C-AAAA"[..], &a.concat()[..], 0));
        assert_eq!(l.get(2).unwrap().1, b"BETWEEN");
    }

    /// ACARS-2.1: text kept as a screen shows it: line feeds kept, other control characters as spaces.
    #[test]
    fn control_characters_are_kept_as_spaces() {
        let mut l = L::new();
        push(&mut l, &Fields { text: b"ONE\r\nTWO\tX", ..DOWN }, 10);
        assert_eq!(l.get(0).unwrap().1, b"ONE \nTWO X");
    }

    /// ACARS-2.4 (a property test): messages of one to nine blocks, two joined at once, in turn with single
    /// messages, the clock now and then past JOIN_S: every message listed reads back exactly the blocks it says it
    /// joined (from its first block's letter), cut at JOIN_MAX, whatever the pool dropped or moved.
    #[test]
    fn long_joins_any_order_read_back_whole() {
        let mut seed = 0x0ACA_5EED_1234_5678u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        type Big = Log<16, 2400>;
        let mut l = Big::new();
        // (id, blocks in all, the next block)
        let mut open: Vec<(u32, usize, usize)> = Vec::new();
        let mut lens: std::collections::HashMap<(u32, usize), usize> = Default::default();
        // messages with a block taken for a copy (another frame's CRC the same within DUP_S): not checked
        let mut copied = std::collections::HashSet::new();
        let (mut id, mut now, mut seen) = (0u32, 100u32, [0u32; 2]);
        let reg = |id: u32| std::format!("C{id:05}").into_bytes();
        for _ in 0..20_000 {
            now += if next() % 50 == 0 { JOIN_S } else { 1 };
            let r = next() % 3;
            if r == 0 || open.is_empty() && r == 1 {
                id += 1;
                let len = next() as usize % (TEXT_MAX + 1);
                lens.insert((id, 0), len);
                l.push(&parse(&frame(&Fields { reg: &reg(id), msgno: b"M01A", text: &block_text(id, 0, len), ..DOWN })).unwrap(), 0, now);
            } else if r == 1 || open.len() == 2 {
                let k = next() as usize % open.len();
                let (id, all, j) = open[k];
                let len = if next() % 3 == 0 { 1 + next() as usize % TEXT_MAX } else { TEXT_MAX - next() as usize % 30 };
                lens.insert((id, j), len);
                let no = [b'M', b'0', b'9', b'A' + j as u8];
                let f = Fields { reg: &reg(id), msgno: &no, text: &block_text(id, j, len), more: j + 1 < all, ..DOWN };
                let dups = l.dups;
                l.push(&parse(&frame(&f)).unwrap(), 0, now);
                if l.dups != dups {
                    copied.insert(id);
                }
                if j + 1 == all {
                    open.remove(k);
                } else {
                    open[k].2 += 1;
                }
            } else {
                id += 1;
                let all = 2 + next() as usize % 8;
                let len = if next() % 3 == 0 { 1 + next() as usize % TEXT_MAX } else { TEXT_MAX - next() as usize % 30 };
                lens.insert((id, 0), len);
                let f = Fields { reg: &reg(id), msgno: b"M09A", text: &block_text(id, 0, len), more: true, ..DOWN };
                let dups = l.dups;
                l.push(&parse(&frame(&f)).unwrap(), 0, now);
                if l.dups != dups {
                    copied.insert(id);
                }
                open.push((id, all, 1));
            }
            for i in 0..l.len() {
                let (m, t) = l.get(i).unwrap();
                let id: u32 = std::str::from_utf8(&m.reg()[1..]).unwrap().parse().unwrap();
                if copied.contains(&id) {
                    continue;
                }
                let first = m.msgno[3].saturating_sub(b'A') as usize;
                let want: Vec<u8> = (first..first + m.blocks as usize).flat_map(|j| block_text(id, j, lens[&(id, j)])).collect();
                let cut = want.len() > JOIN_MAX;
                assert_eq!(t, &want[..want.len().min(JOIN_MAX)], "message {id}, {} blocks from {first}", m.blocks);
                assert_eq!(m.flags & CUT != 0, cut);
            }
            if let Some((m, _)) = l.get(0) {
                seen[0] += (m.blocks >= 6) as u32;
                seen[1] += (m.flags & CUT != 0) as u32;
            }
        }
        assert!(seen[0] > 100 && seen[1] > 10, "long joins and cuts seen: {seen:?}");
    }

    /// ACARS-2.2: a block with a bad CRC is kept alone, never joined.
    #[test]
    fn a_bad_block_stands_alone() {
        let mut l = L::new();
        let mut b = frame(&Fields { more: true, ..DOWN });
        b[30] ^= 1;
        l.push(&parse(&b).unwrap(), 0, 10);
        let (m, _) = l.get(0).unwrap();
        assert!(!m.crc_ok());
        assert_eq!((l.bad, l.frames), (1, 1));
    }

    /// ACARS-2.6 (ferrite#853): copies of one block with bad CRCs (a burst whose front ends read it differently)
    /// make one row, the better copy's: a good CRC over a bad one whichever came first, else fewer characters with
    /// parity wrong. Another message number, an uplink or a copy after 60 s is a row of its own.
    #[test]
    fn bad_copies_make_one_row() {
        let damaged = |f: &Fields, bits: &[usize]| {
            let mut b = frame(f);
            for &i in bits {
                b[i] ^= 1;
            }
            parse(&b).unwrap()
        };
        let good = parse(&frame(&DOWN)).unwrap();
        let (p1, p3) = (damaged(&DOWN, &[30]), damaged(&DOWN, &[30, 31, 32]));
        assert!(!p1.crc_ok && p1.parity == 1 && p3.parity == 3);
        // bad, then good: the good one in its place
        let mut l = L::new();
        l.push(&p3, 0, 10);
        l.push(&good, 0, 11);
        assert_eq!((l.len(), l.dups), (1, 1));
        assert!(l.get(0).unwrap().0.crc_ok());
        assert_eq!(l.get(0).unwrap().1, DOWN.text);
        // good, then bad: kept as it was
        l.push(&p1, 0, 12);
        assert_eq!((l.len(), l.dups), (1, 2));
        assert!(l.get(0).unwrap().0.crc_ok());
        // bad copies: the one with fewer parity errors, whichever came first
        for (a, b) in [(&p3, &p1), (&p1, &p3)] {
            let mut l = L::new();
            l.push(a, 0, 10);
            l.push(b, 0, 11);
            assert_eq!(l.len(), 1);
            assert_eq!(l.get(0).unwrap().0.parity, 1);
        }
        // not copies: another message number, after 60 s, an uplink
        let mut l = L::new();
        l.push(&p1, 0, 10);
        l.push(&damaged(&Fields { msgno: b"M02A", ..DOWN }, &[30]), 0, 11);
        l.push(&p3, 0, 10 + DUP_S);
        assert_eq!(l.len(), 3);
        let up = Fields { block: b'A', msgno: b"", flight: b"", label: *b"C1", text: b"UPLINK", ..DOWN };
        let mut l = L::new();
        l.push(&damaged(&up, &[20]), 0, 10);
        l.push(&damaged(&up, &[20, 21, 22]), 0, 11);
        assert_eq!(l.len(), 2);
    }

    /// ACARS-2.4: an uplink's blocks joined by aircraft, label and mode.
    #[test]
    fn uplinks_join_by_label() {
        let mut l = L::new();
        let up = Fields { block: b'A', msgno: b"", flight: b"", label: *b"C1", text: b"PART ONE ", more: true, ..DOWN };
        push(&mut l, &up, 10);
        push(&mut l, &Fields { block: b'B', text: b"PART TWO", more: false, ..up }, 11);
        let (m, t) = l.get(0).unwrap();
        assert!(m.up());
        assert_eq!((t, m.blocks), (&b"PART ONE PART TWO"[..], 2));
    }

    /// ACARS-2.4: two messages joined at once; a third finishes the older.
    #[test]
    fn three_joins_at_once_finish_the_oldest() {
        let mut l = L::new();
        for (k, r) in [&b"C-AAAA"[..], b"C-BBBB", b"C-CCCC"].into_iter().enumerate() {
            push(&mut l, &Fields { reg: r, msgno: b"M01A", text: b"X", more: true, ..DOWN }, 10 + k as u32);
        }
        let (m, _) = l.get(0).unwrap();
        assert_eq!((m.reg(), m.flags & GAP), (&b"C-AAAA"[..], GAP));
    }

    /// ACARS-8: the text pool drops the oldest messages first; 16 messages at most.
    #[test]
    fn the_pool_drops_the_oldest_text() {
        let mut l = Log::<16, 2048>::new();
        let t = [b'Z'; 200];
        for k in 0..12u32 {
            let r = [b'C', b'-', b'F', b'A', b'A', b'A' + k as u8];
            push(&mut l, &Fields { reg: &r, text: &t, ..DOWN }, 100 + k * 100);
        }
        // 2048 bytes hold ten 200-byte texts; every one kept reads back whole
        assert_eq!(l.len(), 10);
        for i in 0..l.len() {
            let (m, tx) = l.get(i).unwrap();
            assert_eq!(tx, &t[..]);
            assert_eq!(m.reg[6], b'A' + 11 - i as u8);
        }
        // and N caps it with short texts
        for k in 0..20u32 {
            l.push(&parse(&frame(&Fields { text: b"", reg: &[b'N', b'0' + (k % 10) as u8, b'0' + (k / 10) as u8], ..DOWN })).unwrap(), 0, 5000 + k * 100);
        }
        assert_eq!(l.len(), 16);
    }

    /// ACARS-8: clearing (`acars clear`) empties the log and redraws.
    #[test]
    fn clear_moves_the_version() {
        let mut l = L::new();
        push(&mut l, &DOWN, 1);
        let v = l.version;
        l.clear();
        assert!(l.is_empty() && l.version != v);
    }

    /// ACARS-2.1: any bytes (a property test): never a panic, and what parses stays inside its fields.
    #[test]
    fn any_bytes_never_panic() {
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let base = frame(&Fields { more: true, ..DOWN });
        let mut l = L::new();
        for i in 0..20_000u32 {
            let mut b: Vec<u8> = if i % 2 == 0 { base.clone() } else { (0..next() % 300).map(|_| next() as u8).collect() };
            for _ in 0..next() % 4 {
                if !b.is_empty() {
                    let k = next() as usize % b.len();
                    b[k] = next() as u8;
                }
            }
            b.truncate(next() as usize % 320);
            if let Ok(f) = parse(&b) {
                assert!(f.text().len() <= TEXT_MAX);
                l.push(&f, 0, i / 3);
            }
        }
        for i in 0..l.len() {
            assert!(l.get(i).unwrap().1.len() <= JOIN_MAX);
        }
    }
}
