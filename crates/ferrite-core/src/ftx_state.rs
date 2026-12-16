//! The FT8-min-v2 contact engine: one WSJT-X-style exchange at a time.
//!
//! Two ways in: PTT sends CQ until the first line addressed to us locks a call; a click starts
//! with TX2 (`DX MY GRID`). From then on the reply is a pure function of the other station's
//! latest `extra` field, so a station that does not advance gets the same sentence again. A
//! report we send carries our measurement of their last signal; the report we record as received
//! is theirs about us.

use crate::ftx_qso::{build_cq_msg, parse_grid4, FtxQso, LogMode, StrBuf, CALL_CAP, MSG_CAP, NO_RST};

/// Sentences a station may send in an exchange.
pub const RETRIES: u8 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// `CQ MY_CALL MY_GRID`.
    Cq,
    /// `THEIR_CALL MY_CALL MY_GRID`.
    Grid,
    /// `THEIR_CALL MY_CALL -08`: our measurement of them.
    Report(i8),
    /// `THEIR_CALL MY_CALL R-08`.
    RogerReport(i8),
    /// `THEIR_CALL MY_CALL RR73`.
    Rr73,
    /// `CALL MY_CALL 73`, once after the log.
    S73,
}

impl Reply {
    /// How far an exchange has come. A report about the same stage never restarts the retry count.
    pub const fn stage(self) -> u8 {
        match self {
            Reply::Cq => 0,
            Reply::Grid => 1,
            Reply::Report(_) => 2,
            Reply::RogerReport(_) => 3,
            Reply::Rr73 => 4,
            Reply::S73 => 5,
        }
    }

    /// The line to send: `to`, our call, then this stage's extra field.
    pub fn text(self, my_call: &[u8], my_grid: Option<[u8; 4]>, peer: &[u8]) -> StrBuf<MSG_CAP> {
        if self == Reply::Cq {
            return build_cq_msg(my_call, my_grid);
        }
        let mut out = StrBuf::EMPTY;
        out.push_bytes(peer);
        out.push_byte(b' ');
        out.push_bytes(my_call);
        let extra = |out: &mut StrBuf<MSG_CAP>, bytes: &[u8]| {
            out.push_byte(b' ');
            out.push_bytes(bytes);
        };
        match self {
            Reply::Cq => {}
            Reply::Grid => {
                if let Some(g) = my_grid {
                    extra(&mut out, &g);
                }
            }
            Reply::Report(db) => {
                out.push_byte(b' ');
                out.push_snr(db);
            }
            Reply::RogerReport(db) => {
                out.push_byte(b' ');
                out.push_byte(b'R');
                out.push_snr(db);
            }
            Reply::Rr73 => extra(&mut out, b"RR73"),
            Reply::S73 => extra(&mut out, b"73"),
        }
        out
    }
}

/// One decoded line the engine needs: the three fields, our SNR estimate and its slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    pub to: StrBuf<CALL_CAP>,
    pub de: StrBuf<CALL_CAP>,
    pub extra: StrBuf<8>,
    pub snr: i8,
    pub odd: bool,
    pub hz: u16,
}

impl Heard {
    /// Split a decoded line into the engine's three fields. `CQ [modifier] CALL [GRID]` keeps the
    /// modifier out of `de`; every other line is `TO DE EXTRA`, with a multi-word `R GRID` joined.
    pub fn from_text(text: &[u8], snr: i8, odd: bool, hz: u16) -> Option<Self> {
        let mut w: [&[u8]; 6] = [b"" as &[u8]; 6];
        let n = split_ws(text, &mut w);
        if n == 0 {
            return None;
        }
        if w[0].eq_ignore_ascii_case(b"CQ") {
            let pos = if n > 2 && crate::ftx_qso::is_cq_modifier(w[1]) { 2 } else { 1 };
            if n <= pos {
                return None;
            }
            let extra = if n > pos + 1 { StrBuf::from_bytes(w[pos + 1]) } else { StrBuf::EMPTY };
            return Some(Heard {
                to: StrBuf::from_bytes(b"CQ"),
                de: StrBuf::from_upper(w[pos]),
                extra,
                snr,
                odd,
                hz,
            });
        }
        if n < 3 {
            return None;
        }
        let mut extra = StrBuf::<8>::EMPTY;
        for (i, word) in w[2..n].iter().copied().enumerate() {
            if i > 0 {
                extra.push_byte(b' ');
            }
            extra.push_bytes(word);
        }
        Some(Heard {
            to: StrBuf::from_bytes(w[0]),
            de: StrBuf::from_upper(w[1]),
            extra,
            snr,
            odd,
            hz,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Qso {
    pub call: StrBuf<CALL_CAP>,
    pub grid: [u8; 4],
    pub reply: Reply,
    /// Slot parity for our next transmission.
    pub odd: bool,
    pub tx_left: u8,
    /// Our latest SNR estimate of them; the value a report we send carries.
    pub snr: i8,
    /// The report they sent us, kept for the log.
    pub rst_rcvd: i8,
    /// The report last sent to them, kept for the log.
    pub rst_sent: i8,
    pub rx_hz: u16,
    pub start: u32,
    pub logged: bool,
    log_taken: bool,
}

pub struct Engine {
    pub qso: Option<Qso>,
    /// CQ repeats left (`0`: not calling CQ).
    pub cq_left: u8,
    pub cq_odd: bool,
}

enum Next {
    Send(Reply),
    /// The other side said 73: the exchange is over.
    Done,
    /// Not an exchange step: keep resending the current sentence.
    Hold,
}

fn same_call(a: &StrBuf<CALL_CAP>, b: &[u8]) -> bool {
    a.as_bytes().eq_ignore_ascii_case(b)
}

fn split_ws<'a>(mut s: &'a [u8], out: &mut [&'a [u8]; 6]) -> usize {
    let mut n = 0;
    while !s.is_empty() {
        while s.first() == Some(&b' ') {
            s = &s[1..];
        }
        if s.is_empty() {
            break;
        }
        let end = s.iter().position(|&c| c == b' ').unwrap_or(s.len());
        if n < out.len() {
            out[n] = &s[..end];
            n += 1;
        }
        s = &s[end..];
    }
    n
}

fn is_empty(s: &StrBuf<8>) -> bool {
    s.len == 0
}

fn eq(s: &StrBuf<8>, b: &[u8]) -> bool {
    s.as_bytes().eq_ignore_ascii_case(b)
}

/// `-08` / `+05` / `R-08`: whether their extra is a report and whether it is rogered.
fn report_of(extra: &StrBuf<8>) -> Option<(bool, i8)> {
    let s = extra.as_bytes();
    let (roger, rest) = match s.first() {
        Some(b'R') | Some(b'r') => (true, &s[1..]),
        _ => (false, s),
    };
    if rest.len() != 3 {
        return None;
    }
    let (neg, digits) = match rest[0] {
        b'+' => (false, &rest[1..]),
        b'-' => (true, &rest[1..]),
        _ => return None,
    };
    if !digits[0].is_ascii_digit() || !digits[1].is_ascii_digit() {
        return None;
    }
    let magnitude = i16::from(digits[0] - b'0') * 10 + i16::from(digits[1] - b'0');
    let value = if neg { -magnitude } else { magnitude };
    if !(-30..=99).contains(&value) {
        return None;
    }
    Some((roger, value as i8))
}

fn grid_of(extra: &StrBuf<8>) -> Option<[u8; 4]> {
    let s = extra.as_bytes();
    let g = if s.len() > 2 && (s[0] == b'R' || s[0] == b'r') && s[1] == b' ' { &s[2..] } else { s };
    parse_grid4(g)
}

fn is_grid(extra: &StrBuf<8>) -> bool {
    grid_of(extra).is_some()
}

/// The next sentence, from their `extra` and our measurement of them.
fn next_reply(extra: &StrBuf<8>, snr: i8) -> Next {
    if eq(extra, b"73") {
        return Next::Done;
    }
    if eq(extra, b"RRR") || eq(extra, b"RR73") {
        return Next::Send(Reply::S73);
    }
    if let Some((roger, _)) = report_of(extra) {
        return Next::Send(if roger { Reply::Rr73 } else { Reply::RogerReport(snr) });
    }
    if is_empty(extra) || is_grid(extra) {
        return Next::Send(Reply::Report(snr));
    }
    Next::Hold
}

impl Engine {
    pub const fn new() -> Self {
        Engine { qso: None, cq_left: 0, cq_odd: false }
    }

    /// PTT: call CQ on this slot's parity until a station answers.
    pub fn on_cq(&mut self, odd: bool) {
        self.qso = None;
        self.cq_left = RETRIES;
        self.cq_odd = odd;
    }

    /// A click: always start at TX2 (`DX MY GRID`), replying on the other slot.
    pub fn on_click(&mut self, h: &Heard, now: u32) {
        self.cq_left = 0;
        self.qso = Some(Qso {
            call: h.de,
            grid: grid_of(&h.extra).unwrap_or([0; 4]),
            reply: Reply::Grid,
            odd: !h.odd,
            tx_left: RETRIES,
            snr: h.snr,
            rst_rcvd: report_of(&h.extra).map_or(NO_RST, |(_, db)| db),
            rst_sent: NO_RST,
            rx_hz: h.hz,
            start: now,
            logged: false,
            log_taken: false,
        });
    }

    /// One decoded line. CQ mode locks the first call addressed to us; a QSO advances on the
    /// target's next line addressed to us, and holds (resend) on anything else.
    pub fn on_decoded(&mut self, my_call: &[u8], h: &Heard, now: u32) {
        if let Some(q) = &mut self.qso {
            if !same_call(&h.de, q.call.as_bytes()) || !same_call(&h.to, my_call) {
                return;
            }
            q.snr = h.snr;
            q.rx_hz = h.hz;
            if let Some((_, db)) = report_of(&h.extra) {
                q.rst_rcvd = db;
            }
            match next_reply(&h.extra, h.snr) {
                Next::Send(r) => {
                    if let Reply::Report(db) | Reply::RogerReport(db) = r {
                        q.rst_sent = db;
                    }
                    if r == Reply::S73 {
                        // RRR / RR73: log now, then the one courtesy 73.
                        q.logged = true;
                        q.reply = r;
                        q.tx_left = 1;
                    } else if r.stage() > q.reply.stage() {
                        // The other station moved on: a fresh message gets a fresh budget.
                        q.reply = r;
                        q.tx_left = RETRIES;
                    } else if matches!(r, Reply::Report(_) | Reply::RogerReport(_)) {
                        // Same stage: refresh our measurement, but keep the retry budget so a
                        // station that just repeats gets a bounded number of resends.
                        q.reply = r;
                    }
                }
                Next::Hold => {}
                Next::Done => {
                    self.qso = None;
                }
            }
            return;
        }
        // CQ mode: the first line addressed to us locks that call.
        if self.cq_left == 0 || !same_call(&h.to, my_call) || same_call(&h.de, my_call) {
            return;
        }
        let reply = match next_reply(&h.extra, h.snr) {
            Next::Send(Reply::Report(snr)) => Reply::Report(snr),
            Next::Send(Reply::RogerReport(snr)) => Reply::RogerReport(snr),
            Next::Send(reply) => reply,
            Next::Hold => return,
            Next::Done => return,
        };
        self.cq_left = 0;
        let rst_rcvd = report_of(&h.extra).map_or(NO_RST, |(_, db)| db);
        let rst_sent = match reply {
            Reply::Report(snr) | Reply::RogerReport(snr) => snr,
            _ => NO_RST,
        };
        let logged = reply == Reply::S73;
        self.qso = Some(Qso {
            call: h.de,
            grid: grid_of(&h.extra).unwrap_or([0; 4]),
            reply,
            odd: !h.odd,
            tx_left: if logged { 1 } else { RETRIES },
            snr: h.snr,
            rst_rcvd,
            rst_sent,
            rx_hz: h.hz,
            start: now,
            logged,
            log_taken: false,
        });
    }

    /// The sentence to send now, and the parity to send it on.
    pub fn armed(&self) -> Option<(Reply, bool)> {
        if let Some(q) = &self.qso {
            return Some((q.reply, q.odd));
        }
        (self.cq_left > 0).then_some((Reply::Cq, self.cq_odd))
    }

    /// Our transmission of `armed()` finished.
    pub fn tx_done(&mut self, _now: u32) {
        if let Some(q) = &mut self.qso {
            // Our RR73 going out ends the reports exchanged: log, then one last 73.
            if q.reply == Reply::Rr73 && !q.logged {
                q.logged = true;
                q.reply = Reply::S73;
                q.tx_left = 1;
                return;
            }
            if q.reply == Reply::S73 {
                self.qso = None;
                return;
            }
            q.tx_left = q.tx_left.saturating_sub(1);
            if q.tx_left == 0 {
                self.qso = None;
            }
        } else if self.cq_left > 0 {
            self.cq_left -= 1;
        }
    }

    /// The finished exchange, once, for the log. The caller fills in its own call/grid/dial.
    pub fn take_log(&mut self) -> Option<Qso> {
        let q = self.qso.as_mut()?;
        if !q.logged || q.log_taken {
            return None;
        }
        q.log_taken = true;
        Some(*q)
    }

    pub fn stop(&mut self) {
        self.qso = None;
        self.cq_left = 0;
    }

    pub fn is_calling_cq(&self) -> bool {
        self.qso.is_none() && self.cq_left > 0
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

/// Build an [`FtxQso`] from the engine's record plus what only the radio knows.
pub fn log_record(
    q: &Qso,
    my_call: &[u8],
    my_grid: [u8; 4],
    end_time: u32,
    freq: crate::freq::Freq10,
    tx_hz: u16,
    mode: LogMode,
) -> FtxQso {
    FtxQso {
        start_time: q.start,
        end_time,
        my_call: StrBuf::from_bytes(my_call),
        peer_call: q.call,
        stage: 6,
        doubtful: false,
        rst_sent: q.rst_sent,
        rst_rcvd: q.rst_rcvd,
        my_grid,
        peer_grid: q.grid,
        freq,
        tx_hz,
        rx_hz: q.rx_hz,
        mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb<const N: usize>(s: &str) -> StrBuf<N> {
        StrBuf::from_bytes(s.as_bytes())
    }

    fn heard(to: &str, de: &str, extra: &str, snr: i8, odd: bool) -> Heard {
        Heard { to: sb(to), de: sb(de), extra: sb(extra), snr, odd, hz: 1_500 }
    }

    const ME: &[u8] = b"BG7NZL";

    #[test]
    fn click_sends_grid_then_follows_wsjtx() {
        let mut e = Engine::new();
        e.on_click(&heard("CQ", "DL1ABC", "JO62", -8, false), 100);
        assert_eq!(e.armed(), Some((Reply::Grid, true)));

        // They send a report about us: we roger it with our measurement of them.
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "-14", -8, false), 200);
        assert_eq!(e.armed(), Some((Reply::RogerReport(-8), true)));
        assert_eq!(e.qso.unwrap().rst_rcvd, -14);

        // They roger our report: RR73.
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "R+05", -7, false), 300);
        assert_eq!(e.armed(), Some((Reply::Rr73, true)));

        // Our RR73 out: log, then one 73.
        e.tx_done(400);
        assert!(e.take_log().is_some());
        assert_eq!(e.armed(), Some((Reply::S73, true)));
        e.tx_done(500);
        assert!(e.armed().is_none());
    }

    #[test]
    fn receiving_rrr_logs_and_sends_one_73() {
        let mut e = Engine::new();
        e.on_click(&heard("CQ", "DL1ABC", "JO62", -8, false), 100);
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "-14", -8, false), 200);
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "RR73", -8, false), 300);
        assert!(e.take_log().is_some());
        assert_eq!(e.armed(), Some((Reply::S73, true)));
        e.tx_done(400);
        assert!(e.armed().is_none());
    }

    #[test]
    fn no_progress_resends_the_same_sentence() {
        let mut e = Engine::new();
        e.on_click(&heard("CQ", "DL1ABC", "JO62", -8, false), 100);
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "-14", -8, false), 200);
        for _ in 0..3 {
            e.tx_done(300);
            assert_eq!(e.armed(), Some((Reply::RogerReport(-8), true)));
        }
        // The same report again: still the same reply.
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "-14", -9, false), 400);
        assert_eq!(e.armed(), Some((Reply::RogerReport(-9), true)));
    }

    #[test]
    fn cq_locks_the_first_reply_addressed_to_us() {
        let mut e = Engine::new();
        e.on_cq(false);
        assert_eq!(e.armed(), Some((Reply::Cq, false)));
        // A CQ not addressed to us does not lock anything.
        e.on_decoded(ME, &heard("CQ", "W1AW", "FN42", -5, true), 100);
        assert!(e.qso.is_none());
        // The first answer with our call locks it.
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "JO62", -8, true), 200);
        assert_eq!(e.qso.unwrap().call.as_bytes(), b"DL1ABC");
        assert_eq!(e.armed(), Some((Reply::Report(-8), false)));
    }

    #[test]
    fn click_always_starts_with_grid() {
        let mut e = Engine::new();
        // Even a clicked report row starts at TX2.
        e.on_click(&heard("CQ", "W1AW", "FN42", -5, false), 100);
        assert_eq!(e.armed(), Some((Reply::Grid, true)));
        assert_eq!(e.qso.unwrap().grid, *b"FN42");
    }

    #[test]
    fn twelve_retries_then_gives_up() {
        let mut e = Engine::new();
        e.on_click(&heard("CQ", "DL1ABC", "JO62", -8, false), 100);
        for _ in 0..RETRIES {
            assert!(e.armed().is_some());
            e.tx_done(200);
        }
        assert!(e.armed().is_none());
    }

    #[test]
    fn receiving_73_ends_the_exchange() {
        let mut e = Engine::new();
        e.on_click(&heard("CQ", "DL1ABC", "JO62", -8, false), 100);
        e.on_decoded(ME, &heard("BG7NZL", "DL1ABC", "73", -8, false), 200);
        assert!(e.qso.is_none());
        assert!(e.armed().is_none());
    }

    #[test]
    fn wrong_station_or_wrong_direction_is_ignored() {
        let mut e = Engine::new();
        e.on_click(&heard("CQ", "DL1ABC", "JO62", -8, false), 100);
        e.on_decoded(ME, &heard("BG7NZL", "W1AW", "R+05", -8, false), 200);
        assert_eq!(e.armed(), Some((Reply::Grid, true)));
        e.on_decoded(ME, &heard("CQ", "DL1ABC", "R+05", -8, false), 300);
        assert_eq!(e.armed(), Some((Reply::Grid, true)));
    }
}
