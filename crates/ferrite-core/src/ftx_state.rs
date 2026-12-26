//! State keeps one QSO. Only a received sentence selects the reply and triggers logging.
//! At the end of a silent peer slot we may repeat the memorized reply; TX never advances it.

use crate::ftx_qso::{
    build_cq_msg, clamp_offset_hz, clamp_rst, FtxProp, FtxQso, MsgMeta, MsgType, StrBuf, CALL_CAP,
    CQ_MAX_REPEATS, MSG_CAP, NO_RST,
};
use crate::msg::FtxProto;

/// Extra sends after the first reply. A received TX5 allows just one extra 73.
pub const RETRIES: u8 = 5;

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
    /// `CALL MY_CALL 73`, in response to TX5.
    S73,
}

impl Reply {
    /// Outgoing order for the App, not the received TX number.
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
    /// Our report, kept for the log.
    pub rst_sent: i8,
    pub rx_hz: u16,
    pub start: u32,
    /// At least one TX4/5/6 has been logged, possibly without both reports.
    pub logged: bool,
    /// The log already includes all known exchange fields.
    log_taken: bool,
}

pub struct Engine {
    pub qso: Option<Qso>,
    /// CQ repeats left (`0`: not calling CQ).
    pub cq_left: u8,
    pub cq_odd: bool,
}

/// A processed RX may yield one log, even when TX6 has already cleared the live QSO.
#[derive(Debug, PartialEq, Eq)]
pub enum RxResult {
    Ignored,
    OwnSignal,
    Invalid,
    Processed(Option<Qso>),
}

fn compute_tx(received: MsgType, snr: i8) -> Option<Reply> {
    match received {
        MsgType::Cq => Some(Reply::Grid),
        MsgType::Grid => Some(Reply::Report(snr)),
        MsgType::Report => Some(Reply::RogerReport(snr)),
        MsgType::RReport | MsgType::RGrid => Some(Reply::Rr73),
        MsgType::Rr73 => Some(Reply::S73),
        MsgType::Msg73 | MsgType::Other => None,
    }
}

impl Engine {
    pub const fn new() -> Self {
        Engine { qso: None, cq_left: 0, cq_odd: false }
    }

    pub fn on_cq(&mut self, odd: bool) {
        self.qso = None;
        self.cq_left = CQ_MAX_REPEATS;
        self.cq_odd = odd;
    }

    /// A click can select any station. Otherwise only a call to us can answer CQ or
    /// continue the locked exchange, and the latter must be on the peer's parity.
    pub fn process_rx(&mut self, my_call: &[u8], rx: &MsgMeta, odd: bool, now: u32, click: bool) -> RxResult {
        if rx.call_de.is_empty() || rx.kind == MsgType::Other {
            return RxResult::Invalid;
        }
        if rx.call_de.as_bytes().eq_ignore_ascii_case(my_call) {
            return RxResult::OwnSignal;
        }
        if !click {
            if !rx.to_me {
                return RxResult::Ignored;
            }
            match &self.qso {
                Some(q) if q.call != rx.call_de || q.odd == odd => return RxResult::Ignored,
                None if self.cq_left == 0 => return RxResult::Ignored,
                _ => {}
            }
        }

        self.cq_left = 0;
        if self.qso.is_some_and(|q| q.call != rx.call_de) {
            self.qso = None;
        }
        let q = self.qso.get_or_insert(Qso {
            call: rx.call_de,
            grid: [0; 4],
            reply: Reply::Grid,
            odd: !odd,
            tx_left: 0,
            snr: rx.local_snr,
            rst_rcvd: NO_RST,
            rst_sent: NO_RST,
            rx_hz: rx.freq_hz,
            start: now,
            logged: false,
            log_taken: false,
        });

        // A click on their exchange with somebody else is a CQ, not a report about us.
        let received = if rx.to_me { rx.kind } else { MsgType::Cq };
        q.snr = rx.local_snr;
        q.rx_hz = rx.freq_hz;
        // Once logged, only fill gaps. A retry with different SNR must not rewrite
        // the original reports, or erase a NOR sector just to move the end time.
        if rx.has_grid && (!q.logged || q.grid == [0; 4]) {
            q.grid = rx.grid;
            q.log_taken = false;
        }
        if matches!(received, MsgType::Report | MsgType::RReport) && (!q.logged || q.rst_rcvd == NO_RST) {
            q.rst_rcvd = rx.remote_snr;
            q.log_taken = false;
        }
        let log = if received.stage() >= 4 && !q.log_taken {
            q.logged = true;
            q.log_taken = true;
            Some(*q)
        } else {
            None
        };
        // The peer may have moved on without us. Log the contact now, but
        // repeat the exact previous sentence to ask for the missing report.
        if q.rst_rcvd == NO_RST && q.tx_left > 0
            && matches!((q.reply, received), (Reply::Grid, MsgType::Rr73) | (Reply::Report(_), MsgType::Msg73))
        {
            q.tx_left -= 1;
            return RxResult::Processed(log);
        }
        if let Some(reply) = compute_tx(received, q.snr) {
            if matches!(reply, Reply::Report(_) | Reply::RogerReport(_)) && (!q.logged || q.rst_sent == NO_RST) {
                q.rst_sent = q.snr;
                q.log_taken = false;
            }
            q.reply = reply;
            q.tx_left = if received == MsgType::Rr73 { 1 } else { RETRIES };
        } else {
            self.qso = None; // TX6 with no outstanding retry: no reply.
        }
        RxResult::Processed(log)
    }

    /// Called only when no fresh reply is scheduled. Zero leaves the QSO listening.
    pub fn on_slot_end(&mut self, rx_odd: bool) -> bool {
        let Some(q) = &mut self.qso else { return false };
        if q.odd == rx_odd || q.tx_left == 0 {
            return false;
        }
        q.tx_left -= 1;
        true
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
#[allow(clippy::too_many_arguments)]
pub fn log_record(
    q: &Qso,
    my_call: &[u8],
    my_grid: [u8; 4],
    end_time: u32,
    rx_carrier_hz: u32,
    tx_freq_hz: u32,
    tx_offset_hz: u16,
    proto: FtxProto,
    prop: FtxProp,
    submode: u8,
) -> FtxQso {
    FtxQso {
        start_time: q.start,
        end_time,
        my_call: StrBuf::from_upper(my_call),
        peer_call: q.call,
        stage: 6,
        complete: true,
        // Over-the-air RST and RX offset can be outside the record's range; clamp to what the layout
        // stores so the record reads back instead of being refused or silently changed.
        rst_sent: clamp_rst(q.rst_sent),
        rst_rcvd: clamp_rst(q.rst_rcvd),
        my_grid,
        peer_grid: q.grid,
        tx_freq_hz,
        tx_offset_hz,
        rx_carrier_hz,
        rx_offset_hz: clamp_offset_hz(q.rx_hz),
        proto,
        prop,
        submode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ftx_qso::{decode_record, encode_record, parse_rx_text, NO_RST};
    use crate::msg::FtxProto;
    use RxResult::*;

    const ME: &[u8] = b"BG7NZL";

    fn rx(e: &mut Engine, text: &str, odd: bool, click: bool) -> RxResult {
        let m = parse_rx_text(ME, text.as_bytes(), -8, 1_320);
        e.process_rx(ME, &m, odd, 100, click)
    }

    #[test]
    fn cq_then_tx4_logs_on_rx_and_only_replies_rr73() {
        let mut e = Engine::new();
        assert_eq!(rx(&mut e, "BG7NZL K1ABC FN42", false, false), Ignored);
        e.on_cq(true);
        assert_eq!(rx(&mut e, "CQ DL1ABC JO62", false, false), Ignored);
        assert_eq!(rx(&mut e, "BG7NZL K1ABC FN42", false, false), Processed(None));
        assert_eq!(e.cq_left, 0);
        assert_eq!(e.qso.unwrap().reply, Reply::Report(-8));
        let Processed(Some(log)) = rx(&mut e, "BG7NZL K1ABC R-12", false, false) else { panic!() };
        assert_eq!((log.grid, log.rst_sent, log.rst_rcvd), (*b"FN42", -8, -12));
        for _ in 0..2 {
            assert_eq!(e.qso.unwrap().reply, Reply::Rr73);
            assert_eq!(e.qso.unwrap().tx_left, 5);
            assert!(!e.on_slot_end(true));
            assert!(e.on_slot_end(false));
            assert_eq!(e.qso.unwrap().tx_left, 4);
            assert_eq!(rx(&mut e, "BG7NZL K1ABC R+02", false, false), Processed(None));
        }
        assert_eq!(rx(&mut e, "BG7NZL K1ABC 73", false, false), Processed(None));
        assert!(e.qso.is_none());
    }

    #[test]
    fn click_then_tx5_allows_one_extra_73_and_keeps_listening() {
        for last in ["BG7NZL K1ABC RRR", "BG7NZL K1ABC RR73"] {
            let mut e = Engine::new();
            assert_eq!(rx(&mut e, "CQ K1ABC FN42", true, true), Processed(None));
            assert_eq!(e.qso.unwrap().reply, Reply::Grid);
            assert_eq!(rx(&mut e, "BG7NZL K1ABC -14", true, false), Processed(None));
            assert_eq!(e.qso.unwrap().reply, Reply::RogerReport(-8));
            assert!(matches!(rx(&mut e, last, true, false), Processed(Some(_))));
            assert_eq!(e.qso.unwrap().reply, Reply::S73);
            assert!(e.on_slot_end(true));
            assert!(!e.on_slot_end(true));
            assert_eq!(e.qso.unwrap().tx_left, 0);
            assert_eq!(rx(&mut e, last, true, false), Processed(None));
            assert_eq!(e.qso.unwrap().tx_left, 1);
        }
    }

    #[test]
    fn missing_tx3_logs_now_and_fills_both_reports_on_tx5_or_tx6() {
        for close in ["BG7NZL K1ABC RR73", "BG7NZL K1ABC 73"] {
            let mut e = Engine::new();
            rx(&mut e, "CQ K1ABC FN42", true, true);
            let Processed(Some(first)) = rx(&mut e, "BG7NZL K1ABC RRR", true, false) else { panic!() };
            assert_eq!((first.rst_sent, first.rst_rcvd), (NO_RST, NO_RST));
            let q = e.qso.unwrap();
            assert_eq!((q.reply, q.tx_left), (Reply::Grid, RETRIES - 1));

            assert_eq!(rx(&mut e, "BG7NZL K1ABC +00", true, false), Processed(None));
            assert_eq!(e.qso.unwrap().reply, Reply::RogerReport(-8));
            let Processed(Some(filled)) = rx(&mut e, close, true, false) else { panic!() };
            assert_eq!((filled.start, filled.rst_sent, filled.rst_rcvd), (first.start, -8, 0));
            assert_eq!(e.qso.map(|q| q.reply), (close == "BG7NZL K1ABC RR73").then_some(Reply::S73));
        }
    }

    #[test]
    fn missing_tx4_repeats_the_original_number_and_late_tx4_fills_only_rcvd() {
        let mut e = Engine::new();
        e.on_cq(true);
        rx(&mut e, "BG7NZL K1ABC FN42", false, false);
        let early = parse_rx_text(ME, b"BG7NZL K1ABC 73", -17, 1_320);
        let Processed(Some(first)) = e.process_rx(ME, &early, false, 115, false) else { panic!() };
        assert_eq!((first.rst_sent, first.rst_rcvd), (-8, NO_RST));
        let q = e.qso.unwrap();
        assert_eq!((q.reply, q.tx_left), (Reply::Report(-8), RETRIES - 1));
        let Processed(Some(filled)) = rx(&mut e, "BG7NZL K1ABC R-12", false, false) else { panic!() };
        assert_eq!((filled.start, filled.rst_sent, filled.rst_rcvd), (first.start, -8, -12));
        assert_eq!(e.qso.unwrap().reply, Reply::Rr73);
        assert_eq!(rx(&mut e, "BG7NZL K1ABC R-04", false, false), Processed(None));
        assert_eq!(e.qso.unwrap().rst_rcvd, -12);
        assert_eq!(rx(&mut e, "BG7NZL K1ABC 73", false, false), Processed(None));
        assert!(e.qso.is_none());
    }

    #[test]
    fn skipped_reports_and_silence_share_one_bounded_retry_budget() {
        for (start, early, repeat, after) in [
            ("CQ K1ABC FN42", "BG7NZL K1ABC RR73", Reply::Grid, Some(Reply::S73)),
            ("BG7NZL K1ABC FN42", "BG7NZL K1ABC 73", Reply::Report(-8), None),
        ] {
            let mut e = Engine::new();
            rx(&mut e, start, true, true);
            assert!(e.on_slot_end(true));
            for n in 1..RETRIES {
                let Processed(log) = rx(&mut e, early, true, false) else { panic!() };
                assert_eq!(log.is_some(), n == 1);
                let q = e.qso.unwrap();
                assert_eq!((q.reply, q.tx_left), (repeat, RETRIES - n - 1));
            }
            assert!(!e.on_slot_end(true));
            assert_eq!(rx(&mut e, early, true, false), Processed(None));
            assert_eq!(e.qso.map(|q| q.reply), after);
        }
    }

    #[test]
    fn clicks_preserve_same_peer_and_treat_third_party_as_cq() {
        let mut e = Engine::new();
        e.on_cq(false);
        assert_eq!(rx(&mut e, "W1AW K1ABC RR73", true, true), Processed(None));
        assert_eq!(e.cq_left, 0);
        assert_eq!(e.qso.unwrap().reply, Reply::Grid);
        assert_eq!(rx(&mut e, "BG7NZL K1ABC JO62", true, true), Processed(None));
        assert_eq!(rx(&mut e, "BG7NZL K1ABC -10", true, true), Processed(None));
        assert_eq!(e.qso.unwrap().reply, Reply::RogerReport(-8));
        let m = parse_rx_text(ME, b"BG7NZL K1ABC RR73", -9, 1_200);
        let Processed(Some(q)) = e.process_rx(ME, &m, false, 200, true) else { panic!() };
        assert_eq!((q.start, q.odd, q.grid, q.rst_rcvd), (100, false, *b"JO62", -10));
        assert_eq!(rx(&mut e, "BG7NZL K1ABC RR73", true, true), Processed(None));
        assert_eq!(rx(&mut e, "W1AW DL1ABC R-06", false, true), Processed(None));
        let q = e.qso.unwrap();
        assert!(q.odd && !q.logged);
        assert_eq!((q.reply, q.rst_rcvd, q.rst_sent, q.grid), (Reply::Grid, NO_RST, NO_RST, [0; 4]));
    }

    #[test]
    fn invalid_clicks_and_unrelated_decodes_leave_the_exchange_untouched() {
        let mut e = Engine::new();
        e.on_cq(false);
        assert_eq!(rx(&mut e, "CQ BG7NZL OL63", false, true), OwnSignal);
        assert_eq!(rx(&mut e, "TNX FER QSO", false, true), Invalid);
        assert!(e.is_calling_cq());
        rx(&mut e, "CQ K1ABC FN42", true, true);
        let before = e.qso;
        assert_eq!(rx(&mut e, "BG7NZL K1ABC R-10", false, false), Ignored);
        assert_eq!(rx(&mut e, "W1AW K1ABC 73", true, false), Ignored);
        assert_eq!(rx(&mut e, "BG7NZL W1AW -10", true, false), Ignored);
        assert_eq!(rx(&mut e, "K1ABC BG7NZL -10", true, true), OwnSignal);
        assert_eq!(rx(&mut e, "TNX FER QSO", true, true), Invalid);
        assert_eq!(e.qso, before);
    }

    #[test]
    fn five_extra_replies_then_resume_and_log_first_tx6_before_clear() {
        let mut e = Engine::new();
        rx(&mut e, "CQ K1ABC FN42", false, true);
        for _ in 0..5 {
            assert!(e.on_slot_end(false));
        }
        assert!(!e.on_slot_end(false));
        assert_eq!(rx(&mut e, "BG7NZL K1ABC -11", false, false), Processed(None));
        assert_eq!(e.qso.unwrap().tx_left, 5);
        let Processed(Some(q)) = rx(&mut e, "BG7NZL K1ABC 73", false, false) else { panic!() };
        assert_eq!(q.rst_rcvd, -11);
        assert!(e.qso.is_none());
        assert_eq!(rx(&mut e, "BG7NZL K1ABC 73", false, false), Ignored);
    }

    #[test]
    fn log_record_clamps_out_of_range_rst_and_rx_offset() {
        let qso = |rst_sent: i8, rst_rcvd: i8, rx_hz: u16| Qso {
            call: StrBuf::from_bytes(b"K1ABC"),
            grid: *b"FN42",
            reply: Reply::Rr73,
            odd: false,
            tx_left: 0,
            snr: -8,
            rst_rcvd,
            rst_sent,
            rx_hz,
            start: 1_800_000_000,
            logged: true,
            log_taken: true,
        };
        for (raw, want) in [(35i8, 30i8), (31, 30), (-99, -30), (NO_RST, NO_RST)] {
            let q = qso(raw, raw, 1200);
            let rec = log_record(&q, ME, *b"OL63", q.start + 45, 435_640_120, 0, 1500, FtxProto::Ft4, FtxProp::Satellite, 1);
            assert_eq!((rec.rst_sent, rec.rst_rcvd), (want, want), "log_record rst {raw}");
            let bytes = encode_record(&rec).expect("clamped record encodes");
            let back = decode_record(&bytes).expect("record reads back");
            assert_eq!((back.rst_sent, back.rst_rcvd), (want, want), "decode rst {raw}");
        }
        for (raw, want) in [(2700u16, 2600u16), (0, 0), (50, 100)] {
            let q = qso(-8, -12, raw);
            let rec = log_record(&q, ME, *b"OL63", q.start + 45, 435_640_120, 0, 1500, FtxProto::Ft4, FtxProp::Satellite, 1);
            assert_eq!(rec.rx_offset_hz, want, "log_record rx offset {raw}");
            let bytes = encode_record(&rec).expect("clamped record encodes");
            assert_eq!(decode_record(&bytes).expect("record reads back").rx_offset_hz, want, "decode rx offset {raw}");
        }
    }
}
