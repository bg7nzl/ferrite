//! APRS over the link and its events, against the sample store: what Ferrite Console's APRS section and events
//! see.

use super::*;
use crate::data::Data;
use crate::sample::Sample;
use ferrite_core::link::what;
use ferrite_core::keys::Key;
use std::vec::Vec;

struct Wire(Vec<u8>);

impl Sink for Wire {
    fn room(&self) -> usize {
        4096
    }
    fn put(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
}

/// A PC on a session.
struct Pc {
    app: App,
    st: Sample,
    link: Session,
    now: u32,
    seq: u8,
    dev: Device,
    live: LiveAll,
}

impl Pc {
    fn new(trusted: bool) -> Self {
        let mut app = App::new(crate::tests::set());
        while app.pop_cmd().is_some() {}
        let dev = Device { tx_built: true, ..Device::default() };
        Pc { app, st: Sample::new(), link: Session::new(trusted), now: 1000, seq: 0, dev, live: LiveAll::default() }
    }

    fn ask(&mut self, ty: u8, payload: &[u8]) -> (u8, Vec<u8>) {
        self.seq = self.seq.wrapping_add(1);
        let mut w = [0u8; MAX_WIRE];
        let n = wire::build(ty, self.seq, payload, &mut w).unwrap();
        for &c in &w[..n] {
            self.link.feed(c, self.now, if c == 0 { Some(0) } else { None });
        }
        let mut out = Wire(Vec::new());
        for _ in 0..4 {
            self.now += 10;
            self.link.poll(&mut self.app, &self.st, &self.dev, &self.live, self.now, &|| 0, &mut out);
            while let Some(wr) = self.app.pop_write() {
                self.st.apply(wr);
            }
            if !out.0.is_empty() {
                break;
            }
        }
        let k = out.0.len() - 1;
        let f = wire::parse(&mut out.0[..k]).unwrap();
        assert_eq!((f.ty, f.seq), (ty | wire::ANSWER, self.seq));
        (f.payload[0], f.payload[1..].to_vec())
    }

    /// Time passes (`ms`), the session pushing events: each event's payload (kind first).
    fn events(&mut self, ms: u32) -> Vec<Vec<u8>> {
        let mut out = Wire(Vec::new());
        let end = self.now + ms;
        while self.now < end {
            self.now += 50;
            self.link.events(&mut self.app, &self.st, &self.dev, &self.live, self.now, &mut out);
        }
        out.0
            .split(|&b| b == 0)
            .filter(|f| !f.is_empty())
            .map(|f| {
                let mut f = f.to_vec();
                let p = wire::parse(&mut f).unwrap();
                assert_eq!(p.ty, msg::EVENT);
                p.payload.to_vec()
            })
            .collect()
    }

    /// A second of the sample's APRS traffic (APRS mode on).
    fn aprs_second(&mut self) {
        self.now += 1000;
        self.st.aprs_tick(self.now / 1000, true, true, self.app.beacon_fix(self.st.fix()));
    }

    fn aprs_rec(&mut self) -> Vec<u8> {
        let (s, a) = self.ask(msg::READ, &[what::APRS, 0, 0, 0, 0, 200]);
        assert_eq!(s, 0);
        assert_eq!(u16::from_le_bytes([a[0], a[1]]) as usize, APRS_REC);
        a[2..].to_vec()
    }

    fn aprs_write(&mut self, rec: &[u8]) -> (u8, Vec<u8>) {
        let mut p = std::vec![what::APRS, 0, 0, 0, 0];
        p.extend_from_slice(&(rec.len() as u16).to_le_bytes());
        p.extend_from_slice(rec);
        self.ask(msg::WRITE, &p)
    }
}

/// LINK-43: the APRS settings read and written as one record, each value checked as MENU 0 5's editors check it;
/// a refused record changes nothing; the region's frequency is kept as "the region's".
#[test]
fn aprs_settings_record() {
    let mut pc = Pc::new(true);
    let rec = pc.aprs_rec();
    let c = pc.app.aprs_cfg();
    assert_eq!(&rec[..8], &[0, 0, c.beacon, c.power, c.path, c.digi, 0, c.ssid]);
    let mut new = rec.clone();
    new[8..15].copy_from_slice(b"WIDE2-2");
    new[4] = crate::aprs::PATH_CUSTOM;
    (new[7], new[3], new[5]) = (9, 2, 0x31); // SSID 9, power high, digipeater on, 3 s
    assert_eq!(pc.aprs_write(&new).0, 0);
    let c = pc.app.aprs_cfg();
    assert_eq!((c.ssid, c.power, c.digi_on(), c.digi_wait_s(), c.custom_text(), c.path), (9, 2, true, 3, &b"WIDE2-2"[..], crate::aprs::PATH_CUSTOM));
    assert_eq!(pc.aprs_rec(), new);
    let fx = super::APRS_V1 - 1;
    // APRS-45: FX.25 on transmit, after the custom path (16 by default); a record without it keeps the radio's.
    assert_eq!(rec[fx], crate::aprs::FX25_DEFAULT);
    new[fx] = 64;
    assert_eq!(pc.aprs_write(&new).0, 0);
    assert_eq!(pc.app.aprs_cfg().fx25, 64);
    new[fx] = 32;
    assert_eq!(pc.aprs_write(&new[..fx]).0, 0);
    assert_eq!(pc.app.aprs_cfg().fx25, 64, "a short record keeps it");
    new[fx] = 64;
    // Protocol 4 (decision 347): every MENU 0 5 value is in the record, read and written.
    let v2 = super::APRS_V1;
    (new[v2], new[v2 + 1], new[v2 + 2], new[v2 + 3]) = (2, 3, 50, 1); // sound, symbol, TX delay, TX level
    new[v2 + 4..v2 + 4 + 9].copy_from_slice(b"Ferrite!!");
    let end = v2 + 4 + crate::aprs::COMMENT_LEN;
    (new[end], new[end + 1], new[end + 2]) = (2, 3, 1); // ambiguity, Mic-E, telemetry
    assert_eq!(pc.aprs_write(&new).0, 0);
    let c = pc.app.aprs_cfg();
    assert_eq!((c.sound, c.symbol, c.txdelay, c.tx_level, &c.comment[..9], c.ambiguity, c.mic_e, c.telemetry), (2, 3, 50, 1, &b"Ferrite!!"[..], 2, 3, true));
    assert_eq!(pc.aprs_rec(), new);
    let bad2: [(usize, u8); 7] = [(v2, 6), (v2 + 1, 10), (v2 + 2, 5), (v2 + 3, 3), (v2 + 4, 7), (end, 5), (end + 2, 2)];
    for (at, v) in bad2 {
        let mut b = new.clone();
        b[at] = v;
        assert_eq!(pc.aprs_write(&b).0, Status::Invalid as u8, "byte {at} = {v}");
        assert_eq!(pc.aprs_rec(), new, "unchanged after byte {at}");
    }
    let bad: [(usize, u8, &str); 7] = [(7, 16, "SSID"), (3, 3, "power"), (2, 40, "beacon"), (5, 0x61, "digipeater"), (8, b'w', "custom"), (4, 9, "path"), (fx, 20, "FX.25")];
    for (at, v, why) in bad {
        let mut b = new.clone();
        b[at] = v;
        let (s, text) = pc.aprs_write(&b);
        assert_eq!(s, Status::Invalid as u8, "{why}");
        assert!(core::str::from_utf8(&text).unwrap().contains(why) || why == "beacon" || why == "path", "{why}: {text:?}");
        assert_eq!(pc.aprs_rec(), new, "unchanged after {why}");
    }
    // 144.390 (the US region's) is kept as the region's; 300.005 MHz is past the range
    let mut b = new.clone();
    b[..2].copy_from_slice(&(14_439_000u32 / 500).to_le_bytes()[..2]);
    pc.app.set.region = 0; // US
    assert_eq!(pc.aprs_write(&b).0, 0);
    assert_eq!(pc.app.aprs_cfg().f5k, 0);
    b[..2].copy_from_slice(&(30_000_500u32 / 500).to_le_bytes()[..2]);
    assert_eq!(pc.aprs_write(&b).0, Status::Invalid as u8);
    assert_eq!(pc.aprs_write(&b[..20]).0, Status::BadArg as u8, "the whole record");
    // APRS-50.1 (0.8.5): the beacon text rate after auto reply; a record without it keeps the radio's
    let t = crate::link::APRS_TEXT_AT;
    let mut b = pc.aprs_rec();
    assert_eq!(b.len(), crate::link::APRS_REC);
    b[t] = 2; // every 4th
    assert_eq!(pc.aprs_write(&b).0, 0);
    assert_eq!(pc.app.aprs_cfg().text_every, 2);
    assert_eq!(pc.aprs_rec()[t], 2);
    assert_eq!(pc.aprs_write(&b[..t]).0, 0);
    assert_eq!(pc.app.aprs_cfg().text_every, 2, "a record without it keeps it");
    b[t] = 4;
    assert_eq!(pc.aprs_write(&b).0, Status::Invalid as u8, "text rate past every 8th");
    b[t] = 2;
    // APRS-13.6 (0.9.6): message retries, before the satellite binding; a record without it (0.9.5's Console) keeps them
    let r = crate::link::APRS_RETRIES_AT;
    assert_eq!((r, b.len()), (t + 1, crate::link::APRS_REC));
    assert_eq!(b[r], crate::aprs::RETRIES_DEFAULT, "four by default");
    b[r] = 0; // off: sent once
    assert_eq!(pc.aprs_write(&b).0, 0);
    assert_eq!((pc.app.aprs_cfg().retries, pc.app.aprs_cfg().tries()), (0, 1));
    assert_eq!(pc.aprs_rec()[r], 0);
    b[t] = 1;
    assert_eq!(pc.aprs_write(&b[..r]).0, 0, "0.9.5's record");
    assert_eq!((pc.app.aprs_cfg().text_every, pc.app.aprs_cfg().retries), (1, 0), "its text rate taken, the retries kept");
    b[r] = 5;
    assert_eq!(pc.aprs_write(&b).0, Status::Invalid as u8, "retries past 4");
}

/// LINK-43: the satellite binding at the record's end (0 5 4 4 - 0 5 4 6): read and written, old lengths read
/// the defaults (Off, 0/0, ARISS, no custom), bad values refused without changing anything, and Off clears the
/// frequency snapshot.
#[test]
fn aprs_record_carries_sat_binding() {
    let mut pc = Pc::new(true);
    let (id_at, down_at, up_at, path_at, custom_at) = (super::APRS_SAT_ID, super::APRS_SAT_DOWN, super::APRS_SAT_UP, super::APRS_SAT_PATH, super::APRS_SAT_CUSTOM);
    assert_eq!((id_at, down_at, up_at, path_at, custom_at, APRS_REC), (129, 133, 137, 141, 142, 158));
    assert_eq!(
        (crate::link::APRS_REC, crate::link::APRS_SAT_ID, crate::link::APRS_SAT_DOWN, crate::link::APRS_SAT_UP, crate::link::APRS_SAT_PATH, crate::link::APRS_SAT_CUSTOM),
        (158, 129, 133, 137, 141, 142)
    );
    let rec = pc.aprs_rec();
    assert_eq!(rec.len(), APRS_REC);
    assert_eq!(&rec[id_at..path_at], &[0u8; 12], "off, no snapshot");
    assert_eq!(rec[path_at], crate::aprs::PATH_SAT_DEFAULT, "ARISS by default");
    assert!(rec[custom_at..].iter().all(|&b| b == 0), "no sat custom path by default");
    // ISS (NORAD 25544) on 145.825 MHz (14_582_500 in 10 Hz), sat path custom
    let mut bound = rec.clone();
    bound[id_at..down_at].copy_from_slice(&25_544u32.to_le_bytes());
    bound[down_at..up_at].copy_from_slice(&14_582_500u32.to_le_bytes());
    bound[up_at..path_at].copy_from_slice(&14_582_500u32.to_le_bytes());
    bound[path_at] = crate::aprs::PATH_CUSTOM;
    bound[custom_at..custom_at + 7].copy_from_slice(b"WIDE2-2");
    assert_eq!(pc.aprs_write(&bound).0, 0);
    let c = pc.app.aprs_cfg();
    assert!(c.sat_bound());
    assert_eq!((c.sat_id, c.sat_down, c.sat_up, c.sat_path), (25_544, 14_582_500, 14_582_500, crate::aprs::PATH_CUSTOM));
    assert_eq!(&c.sat_custom[..7], b"WIDE2-2");
    assert_eq!(pc.aprs_rec(), bound, "read back as written");
    // Seven kinds of bad satellite fields are refused and change nothing.
    let mut cases: Vec<(Vec<u8>, &str)> = Vec::new();
    let mut b = bound.clone();
    b[path_at] = crate::aprs::PATHS.len() as u8;
    cases.push((b, "sat path"));
    let mut b = bound.clone();
    b[path_at] = crate::aprs::PATH_CUSTOM;
    b[custom_at..].fill(0);
    cases.push((b, "sat custom path"));
    let mut b = bound.clone();
    b[path_at] = crate::aprs::PATH_SAT_DEFAULT;
    b[custom_at..custom_at + 3].copy_from_slice(b"!!!");
    cases.push((b, "sat custom path"));
    let mut b = bound.clone();
    b[custom_at..custom_at + 7].copy_from_slice(b"WIDE2-2");
    b[custom_at + 8] = b'X';
    cases.push((b, "zero-padded"));
    let mut b = bound.clone();
    b[down_at..up_at].copy_from_slice(&14_300_000u32.to_le_bytes());
    b[up_at..path_at].copy_from_slice(&14_300_000u32.to_le_bytes());
    cases.push((b, "satellite frequency"));
    let mut b = bound.clone();
    b[down_at..up_at].copy_from_slice(&14_800_010u32.to_le_bytes());
    b[up_at..path_at].copy_from_slice(&14_800_010u32.to_le_bytes());
    cases.push((b, "satellite frequency"));
    let mut b = bound.clone();
    b[up_at..path_at].copy_from_slice(&14_582_000u32.to_le_bytes());
    cases.push((b, "must match"));
    for (b, why) in cases {
        let (s, text) = pc.aprs_write(&b);
        assert_eq!(s, Status::Invalid as u8, "{why}");
        assert!(core::str::from_utf8(&text).unwrap().contains(why), "{why}: {text:?}");
        assert_eq!(pc.aprs_rec(), bound, "unchanged after {why}");
    }
    // Off zeroes any stale snapshot, keeping the path settings.
    let mut off = bound.clone();
    off[id_at..down_at].fill(0);
    assert_eq!(pc.aprs_write(&off).0, 0);
    let c = pc.app.aprs_cfg();
    assert!(!c.sat_bound());
    assert_eq!((c.sat_id, c.sat_down, c.sat_up), (0, 0, 0), "snapshot cleared when Off");
    assert_eq!((c.sat_path, &c.sat_custom[..7]), (crate::aprs::PATH_CUSTOM, &b"WIDE2-2"[..]));
    let read = pc.aprs_rec();
    assert_eq!(&read[id_at..path_at], &[0u8; 12], "snapshot not kept");
    // Old lengths (0.9.6's 129 bytes and each record before it) read the satellite fields as defaults.
    let old = [super::APRS_RETRIES_REC, crate::link::APRS_RETRIES_AT, crate::link::APRS_TEXT_AT, crate::link::APRS_REPLY_AT, super::APRS_V1, super::APRS_V1 - 1];
    for len in old {
        assert_eq!(pc.aprs_write(&bound).0, 0, "bound before len {len}");
        assert_eq!(pc.aprs_write(&bound[..len]).0, 0, "old length {len}");
        let c = pc.app.aprs_cfg();
        assert_eq!((c.sat_id, c.sat_down, c.sat_up, c.sat_path), (0, 0, 0, crate::aprs::PATH_SAT_DEFAULT), "len {len}: binding defaults");
        assert!(c.sat_custom.iter().all(|&b| b == 0), "len {len}: no sat custom path");
        let read = pc.aprs_rec();
        assert_eq!(read.len(), APRS_REC);
        assert_eq!(&read[id_at..path_at], &[0u8; 12], "len {len}: off");
        assert_eq!(read[path_at], crate::aprs::PATH_SAT_DEFAULT, "len {len}: ARISS");
        assert!(read[custom_at..].iter().all(|&b| b == 0), "len {len}: no custom");
    }
}

/// LINK-43: a 70 cm simplex APRS binding (437.550 MHz) passes the record's checks and reads back as written.
#[test]
fn aprs_record_accepts_70_cm_satellite_binding() {
    let mut pc = Pc::new(true);
    let (id_at, down_at, up_at, path_at) = (super::APRS_SAT_ID, super::APRS_SAT_DOWN, super::APRS_SAT_UP, super::APRS_SAT_PATH);
    let mut rec = pc.aprs_rec();
    rec[id_at..down_at].copy_from_slice(&25_544u32.to_le_bytes());
    rec[down_at..up_at].copy_from_slice(&43_755_000u32.to_le_bytes());
    rec[up_at..path_at].copy_from_slice(&43_755_000u32.to_le_bytes());
    assert_eq!(pc.aprs_write(&rec).0, 0);
    let c = pc.app.aprs_cfg();
    assert!(c.sat_bound());
    assert_eq!((c.sat_id, c.sat_down, c.sat_up), (25_544, 43_755_000, 43_755_000));
    assert_eq!(pc.aprs_rec(), rec, "70 cm binding read back as written");
}

/// LINK-43: the satellite binding accepts both ends of the 70 cm and 2 m satellite bands (430.000000, 440.000000,
/// 144.000000, 148.000000 MHz) and refuses just past either end without changing the binding.
#[test]
fn aprs_record_satellite_binding_endpoints() {
    let mut pc = Pc::new(true);
    let (id_at, down_at, up_at, path_at) = (super::APRS_SAT_ID, super::APRS_SAT_DOWN, super::APRS_SAT_UP, super::APRS_SAT_PATH);
    let base = pc.aprs_rec();
    let tryrec = |pc: &mut Pc, f: u32| -> (u8, Vec<u8>) {
        let mut rec = base.clone();
        rec[id_at..down_at].copy_from_slice(&25_544u32.to_le_bytes());
        rec[down_at..up_at].copy_from_slice(&f.to_le_bytes());
        rec[up_at..path_at].copy_from_slice(&f.to_le_bytes());
        pc.aprs_write(&rec)
    };
    let cases = [
        (43_000_000u32, true),
        (44_000_000, true),
        (42_999_999, false),
        (44_000_001, false),
        (14_400_000, true),
        (14_800_000, true),
        (14_399_999, false),
        (14_800_001, false),
    ];
    let mut prev = 0u32;
    for (f, ok) in cases {
        let (s, text) = tryrec(&mut pc, f);
        let c = pc.app.aprs_cfg();
        if ok {
            assert_eq!(s, 0, "{f} accepted: {text:?}");
            assert_eq!((c.sat_id, c.sat_down, c.sat_up), (25_544, f, f), "{f} kept");
            prev = f;
        } else {
            assert_eq!(s, Status::Invalid as u8, "{f} refused");
            let why = core::str::from_utf8(&text).unwrap();
            assert!(why.contains("satellite frequency"), "{f}: {why:?}");
            assert_eq!((c.sat_id, c.sat_down, c.sat_up), (25_544, prev, prev), "{f} left the previous binding");
        }
    }
}

/// LINK-44: the heard list and the messages read in answers that hold whole records, from any index.
#[test]
fn heard_and_messages() {
    let mut pc = Pc::new(false);
    let (s, a) = pc.ask(msg::HEARD, &[0]);
    assert_eq!(s, 0);
    let n = a[0] as u16;
    assert_eq!(n, pc.st.stations());
    let first = pc.st.station(0).unwrap();
    assert_eq!(a[1] & 1, first.pos.is_some() as u8);
    assert_eq!(&a[3..3 + a[2] as usize], first.call.as_bytes());
    let (_, b) = pc.ask(msg::HEARD, &[1]);
    let second = pc.st.station(1).unwrap();
    assert_eq!(&b[3..3 + b[2] as usize], second.call.as_bytes());
    let (s, m) = pc.ask(msg::MSGS, &[0, 0]);
    assert_eq!(s, 0);
    assert_eq!(u16::from_le_bytes([m[0], m[1]]), pc.st.messages());
    let newest = pc.st.message(0).unwrap();
    assert_eq!(m[2], newest.inbound as u8);
    let peer = &m[10..10 + m[9] as usize];
    assert_eq!(peer, newest.peer.as_bytes());
    // past the end: the count, nothing more
    assert_eq!(pc.ask(msg::MSGS, &[200, 0]).1.len(), 2);
}

fn send_payload(to: &[u8], text: &[u8]) -> Vec<u8> {
    let mut p = std::vec![to.len() as u8];
    p.extend_from_slice(to);
    p.push(text.len() as u8);
    p.extend_from_slice(text);
    p
}

/// LINK-45: a message sent from the PC is queued as compose queues it (the radio's own draft kept), says whether
/// APRS mode will send it now; refused on a receive-only build, without a callsign, or with a bad address or
/// text.
#[test]
fn message_send() {
    let mut pc = Pc::new(false);
    let draft = Draft { to: Buf::from(b"VE7ABC"), text: Buf::from(b"half written") };
    pc.st.request(Op::Draft(draft));
    let n = pc.st.messages();
    let (s, a) = pc.ask(msg::MSG_SEND, &send_payload(b"ve3kpw-9", b"On my way"));
    assert_eq!(s, 0, "{a:?}");
    assert_eq!(a, [pc.app.aprs_on() as u8]);
    assert_eq!(pc.st.messages(), n + 1);
    let m = pc.st.message(0).unwrap();
    assert_eq!((m.inbound, m.peer.as_bytes(), m.text.as_bytes()), (false, &b"VE3KPW-9"[..], &b"On my way"[..]));
    assert!(pc.st.draft() == draft, "the radio's draft kept");
    for (to, text) in [(&b""[..], &b"hi"[..]), (b"VE3KPW-10X", b"hi"), (b"VE3 KPW", b"hi"), (b"VE3KPW", b""), (b"VE3KPW", b"a {1"), (b"VE3KPW", &[b'x'; 68][..])] {
        assert_eq!(pc.ask(msg::MSG_SEND, &send_payload(to, text)).0, Status::Invalid as u8, "{to:?} {text:?}");
    }
    assert_eq!(pc.ask(msg::MSG_SEND, &[3, b'A']).0, Status::BadArg as u8);
    pc.st.call.set(None);
    let (s, why) = pc.ask(msg::MSG_SEND, &send_payload(b"VE3KPW", b"hi"));
    assert_eq!((s, &why[..12]), (Status::Invalid as u8, &b"No callsign:"[..]));
    pc.dev.tx_built = false;
    let (s, why) = pc.ask(msg::MSG_SEND, &send_payload(b"VE3KPW", b"hi"));
    assert_eq!((s, &why[..12]), (Status::Invalid as u8, &b"receive-only"[..]));
    assert_eq!(pc.st.messages(), n + 1, "nothing more queued");
}

/// LINK-46: subscribed, the session is told of stations heard, messages in and their states as they happen,
/// nothing before them; unsubscribed or quiet for 10 s, nothing.
#[test]
fn aprs_events() {
    let mut pc = Pc::new(false);
    let (s, a) = pc.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD | ev::SUB_MSGS]);
    assert_eq!((s, a), (0, std::vec![ev::SUB_HEARD | ev::SUB_MSGS, DICT_VERSION]));
    assert!(pc.events(500).is_empty(), "nothing has happened yet");
    let (mut heard, mut ins, mut states) = (0, 0, 0);
    for _ in 0..45 {
        pc.aprs_second(); // the sample hears a station at 8 s, a message comes at 40 s
        // the PC keeps the session alive (any request does)
        pc.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD | ev::SUB_MSGS, 0, ev::RENEW]);
        for e in pc.events(300) {
            match e[0] {
                ev::HEARD => {
                    heard += 1;
                    let s = pc.st.station(0).unwrap();
                    assert_eq!(e[1] as u16, pc.st.stations());
                    assert_eq!(&e[4..4 + e[3] as usize], s.call.as_bytes());
                }
                ev::MSG => {
                    let m = pc.st.message(0).unwrap();
                    assert_eq!((e[3], &e[11..11 + e[10] as usize]), (m.inbound as u8, m.peer.as_bytes()));
                    ins += 1;
                }
                ev::MSG_STATE => states += 1,
                k => panic!("kind {k}"),
            }
        }
    }
    assert!(heard >= 1 && ins >= 1, "heard {heard}, messages {ins}, states {states}");
    // our own message, sent from the PC: a MSG event for it
    pc.ask(msg::MSG_SEND, &send_payload(b"VE3KPW", b"Test"));
    let e = pc.events(200);
    assert!(e.iter().any(|e| e[0] == ev::MSG && e[3] == 0), "{e:?}");
    // the PC goes quiet: events stop
    pc.now += ev::QUIET_MS;
    pc.aprs_second();
    pc.aprs_second();
    assert!(pc.events(2000).is_empty());
    assert_eq!(pc.ask(msg::SUBSCRIBE, &[0x40]).0, Status::BadArg as u8);
}

/// LINK-47, LINK-48 retired: a SUBSCRIBE asking for the UI event stream (bit 4) is refused with UnknownType (2),
/// even alongside other bits or as a renew, and leaves the existing subscription unchanged; masks without it are
/// answered `[mask, 1]` as ever; unknown bits stay BadArg; no UI event is ever sent while the other events still are.
#[test]
fn live_view_events() {
    let mut pc = Pc::new(true);
    let all = ev::SUB_HEARD | ev::SUB_MSGS | ev::SUB_LOG | ev::SUB_STATE | ev::SUB_LISTS;
    let (s, a) = pc.ask(msg::SUBSCRIBE, &[all]);
    assert_eq!((s, a), (0, std::vec![all, DICT_VERSION]));
    // Old consoles ask for the UI event stream: UnknownType (2), with nothing else in the answer.
    let refused = [
        std::vec![ev::SUB_UI],
        std::vec![ev::SUB_UI | ev::SUB_HEARD | ev::SUB_MSGS | ev::SUB_LOG | ev::SUB_STATE],
        std::vec![ev::SUB_UI | all],
        std::vec![ev::SUB_UI, 5, ev::RENEW],
    ];
    for p in &refused {
        let (s, a) = pc.ask(msg::SUBSCRIBE, p);
        assert_eq!((s, a.as_slice()), (Status::UnknownType as u8, &[][..]), "{p:?}");
    }
    // Nothing about the earlier subscription changed: LOG and STATE still arrive, and no UI event is ever sent,
    // even after a key redraws the screen.
    pc.st.log_aprs();
    pc.app.key_down(Key::Down, pc.now, &pc.st);
    pc.app.key_up(Key::Down, pc.now + 50, &pc.st);
    let e = pc.events(500);
    assert!(e.iter().any(|e| e[0] == ev::LOG), "LOG still works: {e:?}");
    assert!(e.iter().any(|e| e[0] == ev::STATE), "STATE still works: {e:?}");
    assert!(e.iter().all(|e| e[0] != ev::UI), "no UI event is ever sent: {e:?}");
    // An unknown bit without bit 4 is still BadArg, and an empty payload too.
    assert_eq!(pc.ask(msg::SUBSCRIBE, &[0x40]).0, Status::BadArg as u8);
    assert_eq!(pc.ask(msg::SUBSCRIBE, &[]).0, Status::BadArg as u8);
}

/// APRS-34, LINK-44: a rejected message reads as state 6, a value of its own (0-5 keep their meaning, so an
/// older reader shows it as an unknown state rather than another one).
#[test]
fn rejected_state_byte() {
    assert_eq!(state_byte(MsgState::Rejected), (6, 0));
    assert_eq!(state_byte(MsgState::Failed), (5, 0));
}

/// LINK-49, APRS-13.1: `MSG_STOP` stops one of ours still being tried, as the radio's Stop sending does: kept as
/// cancelled; `invalid` when none to that station with that text is being tried; `bad argument` when malformed.
#[test]
fn message_stop() {
    let mut pc = Pc::new(false);
    assert_eq!(pc.ask(msg::MSG_SEND, &send_payload(b"VE3KPW-9", b"On my way")).0, 0);
    let (s, a) = pc.ask(msg::MSG_STOP, &send_payload(b"ve3kpw-9", b"On my way"));
    assert_eq!(s, 0, "{a:?}");
    assert_eq!(pc.st.message(0).map(|m| m.state), Some(MsgState::Cancelled));
    let (s, why) = pc.ask(msg::MSG_STOP, &send_payload(b"VE3KPW-9", b"On my way"));
    assert_eq!((s, &why[..]), (Status::Invalid as u8, &b"not being sent"[..]));
    assert_eq!(pc.ask(msg::MSG_STOP, &[3, b'A']).0, Status::BadArg as u8);
}

/// LINK-52, APRS-46.1: `MSG_DELETE` deletes the newest message that way with that station and text, as the radio's
/// Delete message does; `invalid` when there is none; `bad argument` when malformed.
#[test]
fn message_delete() {
    let mut pc = Pc::new(false);
    let n = pc.st.messages();
    let del = |inbound: bool, call: &[u8], text: &[u8]| [&[inbound as u8][..], &send_payload(call, text)].concat();
    let (s, a) = pc.ask(msg::MSG_DELETE, &del(false, b"VE3KPW-9", b"On my way"));
    assert_eq!((s, &a[..]), (Status::Invalid as u8, &b"no such message"[..]), "that one is to us, not ours");
    let (s, a) = pc.ask(msg::MSG_DELETE, &del(true, b"ve3kpw-9", b"On my way"));
    assert_eq!(s, 0, "{a:?}");
    assert_eq!(pc.st.messages(), n - 1);
    assert!((0..pc.st.messages()).all(|i| pc.st.message(i).is_some_and(|m| m.text.as_bytes() != b"On my way")));
    assert_eq!(pc.ask(msg::MSG_DELETE, &del(true, b"VE3KPW-9", b"On my way")).0, Status::Invalid as u8, "gone");
    assert_eq!(pc.ask(msg::MSG_DELETE, &[1, 3, b'A']).0, Status::BadArg as u8);
}

/// LINK-52.1, INBOX-7.1: `MSG_READ` reads every unread message to us from that station (any case), as opening it on
/// the radio does, answered with how many; a state event follows for each (LINK-46); a station with none unread reads
/// none; an empty station reads them all, as Mark all read does (APRS-46); `bad argument` when malformed.
#[test]
fn message_read() {
    let mut pc = Pc::new(false);
    pc.app.inbox = 1;
    let unread = |pc: &Pc| (0..pc.st.messages()).filter(|&i| pc.st.message(i).is_some_and(|m| m.inbound && m.state == MsgState::Unread)).count();
    assert_eq!(unread(&pc), 1, "the sample's one from VE3KPW-9");
    assert_eq!(pc.ask(msg::SUBSCRIBE, &[ev::SUB_MSGS]).0, 0);
    assert_eq!(pc.ask(msg::MSG_READ, &send_payload(b"VA3RTX", b"")[..7]), (0, std::vec![0]), "none unread from it");
    assert_eq!(pc.ask(msg::MSG_READ, &[5, b'N', b'O', b'O', b'N', b'E']), (0, std::vec![0]), "no such station");
    assert_eq!(pc.ask(msg::MSG_READ, &[8, b'v', b'e', b'3', b'k', b'p', b'w', b'-', b'9']), (0, std::vec![1]));
    assert_eq!((unread(&pc), pc.app.inbox), (0, 0), "read, the envelope's count with it (INBOX-3.1)");
    let e = pc.events(300);
    assert!(e.iter().any(|e| e[0] == ev::MSG_STATE && e[3] == 1 && &e[11..11 + e[10] as usize] == b"VE3KPW-9"), "{e:?}");
    assert_eq!(pc.ask(msg::MSG_READ, &[8, b'V', b'E', b'3', b'K', b'P', b'W', b'-', b'9']), (0, std::vec![0]), "read already");
    // more come in (the sample's APRS task): an empty station reads them all
    for _ in 0..45 {
        pc.aprs_second();
        pc.ask(msg::SUBSCRIBE, &[ev::SUB_MSGS, 0, ev::RENEW]);
    }
    let n = unread(&pc);
    assert!(n >= 1, "a message came in");
    assert_eq!(pc.ask(msg::MSG_READ, &[0]), (0, std::vec![n as u8]));
    assert_eq!(unread(&pc), 0);
    assert_eq!(pc.ask(msg::MSG_READ, &[]).0, Status::BadArg as u8);
    assert_eq!(pc.ask(msg::MSG_READ, &[3, b'A']).0, Status::BadArg as u8);
    assert_eq!(pc.ask(msg::MSG_READ, &[10, b'V', b'E', b'3', b'K', b'P', b'W', b'-', b'1', b'0', b'0']).0, Status::BadArg as u8, "over 9");
    // LINK-30: on Bluetooth with the PIN lock on, refused before AUTH like every other request
    let mut bt = Pc::new(false);
    (bt.app.set.pin, bt.app.set.pin_len, bt.app.set.pin_mode) = (1234, 4, 1);
    assert_eq!(bt.ask(msg::MSG_READ, &[0]).0, Status::NotAuthorised as u8);
    assert_eq!(unread(&bt), 1, "nothing read");
}

/// LINK-57, INBOX-11: subscribed to the event log, the session is sent each event logged after the subscription, oldest
/// first, as `LOG_READ` gives it (its sequence number first, the next after the one before); none of the ones
/// before it; nothing without the bit.
#[test]
fn event_log_events() {
    let mut pc = Pc::new(true);
    let (s, a) = pc.ask(msg::SUBSCRIBE, &[ev::SUB_LOG]);
    assert_eq!((s, a[0]), (0, ev::SUB_LOG));
    assert!(pc.events(500).is_empty(), "the events logged before aren't sent");
    let top = pc.st.event_seq(0).unwrap() + 1;
    pc.st.log_aprs();
    pc.st.log_aprs();
    pc.st.log_aprs();
    let mut got = Vec::new();
    for _ in 0..4 {
        for e in pc.events(300) {
            assert_eq!(e[0], ev::LOG);
            let seq = u32::from_le_bytes(e[1..5].try_into().unwrap());
            assert_eq!(e[9], crate::data::Src::Aprs as u8, "the source");
            let (nl, at) = (e[1 + ferrite_core::link::LOG_FIXED] as usize, 2 + ferrite_core::link::LOG_FIXED);
            let tl = e[at + nl] as usize;
            got.push((seq, std::string::String::from_utf8(e[at + nl + 1..at + nl + 1 + tl].to_vec()).unwrap()));
        }
        pc.ask(msg::SUBSCRIBE, &[ev::SUB_LOG, 0, ev::RENEW]);
    }
    let want: Vec<(u32, std::string::String)> = (0..3).map(|k| (top + k, std::format!("APRS {k}"))).collect();
    assert_eq!(got, want, "oldest first, each once");
    // without the bit: nothing
    pc.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD]);
    pc.st.log_aprs();
    assert!(pc.events(500).is_empty());
}

/// LINK-13.6 (decision 331): while the cable's session listens, its events (here the event log and the radio state
/// changing as the radio works) stay within `RATE_CABLE_LISTEN`, so the audio keeps its share of the cable.
#[test]
fn listening_slows_the_events() {
    let bytes = |listen: bool| {
        let mut pc = Pc::new(true);
        if listen {
            assert_eq!(pc.ask(msg::AUDIO, &[1]).0, 0);
        }
        let mask = ev::SUB_LOG | ev::SUB_STATE;
        assert_eq!(pc.ask(msg::SUBSCRIBE, &[mask, 1]).0, 0);
        let mut out = Wire(Vec::new());
        let start = pc.now;
        for i in 0..60u32 {
            if i % 20 == 19 {
                pc.ask(msg::SUBSCRIBE, &[mask, 1, ev::RENEW]); // the PC keeps it going
            }
            pc.live.slots[0].squelch_open = true;
            pc.live.slots[0].rssi = if i % 2 == 0 { -93 } else { -80 }; // slot A's part changes every 100 ms
            for _ in 0..10 {
                pc.now += 10;
                pc.st.log_aprs(); // one more event log entry each poll
                pc.link.events(&mut pc.app, &pc.st, &pc.dev, &pc.live, pc.now, &mut out);
            }
        }
        (out.0.len() as u32, pc.now - start)
    };
    let (quiet, ms) = bytes(true);
    assert!(quiet <= ev::RATE_CABLE_LISTEN * ms / 1000 + ev::BURST + MAX_WIRE as u32, "{quiet} B in {ms} ms while listening");
    let (busy, _) = bytes(false);
    assert!(busy > quiet, "without audio the events take more: {busy} against {quiet}");
}

/// LINK-43, APRS-57: auto reply at the record's end (0.8.2): read and written; a bad pattern, reply or delay is
/// refused and changes nothing; an empty pattern reads as everyone; the record before it keeps the radio's.
#[test]
fn aprs_record_carries_auto_reply() {
    let mut pc = Pc::new(true);
    let at = super::APRS_REPLY_AT;
    let mut rec = pc.aprs_rec();
    assert_eq!((rec[at], &rec[at + 1..at + 2]), (0, &b"*"[..]), "off, everyone");
    rec[at] = 0x21; // on, 1 min
    rec[at + 1..at + 1 + crate::aprs::REPLY_TO_LEN].copy_from_slice(b"VE7*\0\0\0\0\0");
    let text = at + 1 + crate::aprs::REPLY_TO_LEN;
    rec[text..text + 4].copy_from_slice(b"Away");
    assert_eq!(pc.aprs_write(&rec).0, 0);
    let c = pc.app.aprs_cfg();
    assert!(c.reply_on() && c.reply_delay_s() == 60 && c.reply_to_text() == b"VE7*" && c.reply_text() == b"Away");
    assert_eq!(pc.aprs_rec(), rec, "read back as written");
    for (i, v, why) in [(at, 0x41u8, "delay"), (at + 1, b'v', "lower case"), (at + 1, b'/', "a slash"), (text, 0x07, "a control character")] {
        let mut bad = rec.clone();
        bad[i] = v;
        let (s, a) = pc.aprs_write(&bad);
        assert_ne!(s, 0, "{why} refused");
        assert!(core::str::from_utf8(&a).unwrap().contains("auto reply"), "{why}: says what");
        assert!(pc.app.aprs_cfg().reply_text() == b"Away", "{why}: nothing changed");
    }
    let mut empty = rec.clone();
    empty[at + 1..at + 1 + crate::aprs::REPLY_TO_LEN].fill(0);
    assert_eq!(pc.aprs_write(&empty).0, 0);
    assert_eq!(pc.app.aprs_cfg().reply_to_text(), b"*", "an empty pattern is everyone");
    // the record before auto reply (Console 0.8.1) keeps the radio's
    assert_eq!(pc.aprs_write(&rec[..at]).0, 0);
    assert!(pc.app.aprs_cfg().reply_on() && pc.app.aprs_cfg().reply_text() == b"Away");
}

/// LINK-67.1: subscribed to the radio state, the session gets the whole record once, then only the parts that
/// changed (a slot's squelch opening: that slot's part alone), at most every gap; nothing while nothing changes.
#[test]
fn radio_state_events() {
    use ferrite_core::link::state as m;
    let mut pc = Pc::new(true);
    assert_eq!(pc.ask(msg::SUBSCRIBE, &[ev::SUB_STATE, 2]).0, 0);
    let e = pc.events(300);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!((e[0][0], e[0][1], e[0].len()), (ev::STATE, m::PART_ALL, 2 + m::LEN));
    let (_, rec) = pc.ask(msg::STATE, &[]);
    assert_eq!(&e[0][2..], &rec[..]);
    pc.ask(msg::SUBSCRIBE, &[ev::SUB_STATE, 2, ev::RENEW]);
    assert!(pc.events(1000).is_empty(), "nothing changed");
    // slot B hears a signal: B's part alone, with the signal
    (pc.live.slots[1].squelch_open, pc.live.slots[1].rssi) = (true, -93);
    pc.ask(msg::SUBSCRIBE, &[ev::SUB_STATE, 2, ev::RENEW]);
    let e = pc.events(300);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!((e[0][1], e[0].len()), (m::PART_SLOT << 1, 2 + m::SLOT_LEN));
    assert_eq!(e[0][2] & m::OPEN, m::OPEN);
    assert_eq!(i16::from_le_bytes([e[0][13], e[0][14]]), -93);
}

/// LINK-71: `HELLO` ends with the lists generation; subscribed to the lists, a burst of channel writes is
/// one event once writing has been quiet for 500 ms (what 2, the generation `HELLO` then gives), a zone renamed
/// another (what 3); a write that changes no list (a message) says nothing.
#[test]
fn lists_generation_and_events() {
    use crate::chan::{channel, ChanWrite, NO_ZONE};
    use ferrite_core::link::PROTOCOL;
    use crate::data::Op;
    let mut pc = Pc::new(false);
    let gen_of = |a: &[u8]| {
        let n = a.len();
        u32::from_le_bytes([a[n - 4], a[n - 3], a[n - 2], a[n - 1]])
    };
    let (_, h) = pc.ask(msg::HELLO, &[PROTOCOL]);
    let g0 = gen_of(&h);
    assert_eq!(pc.ask(msg::SUBSCRIBE, &[ev::SUB_LISTS]).0, 0);
    assert!(pc.events(1000).is_empty(), "nothing stored: nothing to say");
    for n in 0..20u16 {
        pc.st.apply(ChanWrite::Put { ch: channel(500 + n, NO_ZONE, 14_600_000 + n as u32 * 1250, "Ch", crate::slot::DEFAULT_CFG), from: None });
    }
    let e = pc.events(200);
    assert!(e.is_empty(), "not before the writing has been quiet 500 ms: {e:?}");
    let e = pc.events(600);
    assert_eq!(e.len(), 1, "one event for the burst: {e:?}");
    assert_eq!(e[0][..2], [ev::LISTS, what::CHANNEL]);
    let g1 = u32::from_le_bytes([e[0][2], e[0][3], e[0][4], e[0][5]]);
    assert_ne!(g1, g0);
    assert!(pc.st.request(Op::RenameZone(0, crate::chan::Name::from(b"Renamed".as_slice()))));
    let e = pc.events(1000);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!(e[0][1], what::ZONE);
    let g2 = u32::from_le_bytes([e[0][2], e[0][3], e[0][4], e[0][5]]);
    assert_ne!(g2, g1);
    pc.ask(msg::MSG_SEND, &send_payload(b"VE3KPW", b"Test"));
    assert!(!pc.events(1000).iter().any(|e| e[0] == ev::LISTS), "a message isn't a list");
    let (_, h) = pc.ask(msg::HELLO, &[PROTOCOL]);
    assert_eq!(gen_of(&h), g2, "HELLO gives the generation the last event did");
}

/// LINK-72: `PHONE_POS` takes 14 bytes (latitude, longitude, altitude, accuracy, age); a short one is a bad argument,
/// a latitude past 90 degrees invalid. (What the radio does with it: gpsdata's GPS-3.1 test.)
#[test]
fn phone_position_message() {
    let mut pc = Pc::new(false);
    let mut p = std::vec::Vec::new();
    p.extend_from_slice(&491_000_000i32.to_le_bytes());
    p.extend_from_slice(&(-1_231_000_000i32).to_le_bytes());
    p.extend_from_slice(&0x7FFFi16.to_le_bytes());
    p.extend_from_slice(&8u16.to_le_bytes());
    p.extend_from_slice(&5u16.to_le_bytes());
    assert_eq!(pc.ask(msg::PHONE_POS, &p).0, 0);
    assert_eq!(pc.ask(msg::PHONE_POS, &p[..13]).0, Status::BadArg as u8);
    p[..4].copy_from_slice(&910_000_000i32.to_le_bytes());
    assert_eq!(pc.ask(msg::PHONE_POS, &p).0, Status::Invalid as u8);
}

// ---- T4: the Link APRS gate, allowed records/settings while unavailable, and the restore event ----

use core::cell::{Cell, RefCell};
use crate::data::{Draft, Message, MsgState, Op};
use ferrite_core::slot::SlotReason;

/// A store whose APRS runtime proxies are traps: with the APRS arm unavailable no handler may read them or write
/// the draft/send queue/beacon, while message records, settings and the phone position still work.
struct GateStore {
    s: Sample,
    msgs: RefCell<Vec<Message>>,
    call: Cell<Option<Buf<10>>>,
    draft: Cell<Draft>,
    cfg: Cell<AprsCfg>,
    phone: Cell<u32>,
    live_reads: Cell<u32>,
    draft_reads: Cell<u32>,
    msg_reads: Cell<u32>,
    fix_reads: Cell<u32>,
    draft_reqs: Cell<u32>,
    send_reqs: Cell<u32>,
    beacon_reqs: Cell<u32>,
    live_reqs: Cell<u32>,
    unqueues: Cell<u32>,
    version: Cell<u32>,
}

impl GateStore {
    fn new() -> Self {
        let msg = |inbound: bool, peer: &[u8], text: &[u8], state| Message {
            inbound,
            peer: Buf::from(peer),
            text: Buf::from(text),
            ago_s: 5,
            state,
            to: Buf::new(),
        };
        GateStore {
            s: Sample::new(),
            msgs: RefCell::new(std::vec![msg(false, b"VE3XYZ", b"Out", MsgState::Pending), msg(true, b"VE3KPW-9", b"Hi", MsgState::Unread)]),
            call: Cell::new(Some(Buf::from(&b"VE3ABC"[..]))),
            draft: Cell::new(Draft { to: Buf::from(&b"VE3OLD"[..]), text: Buf::from(&b"old draft"[..]) }),
            cfg: Cell::new(AprsCfg::DEFAULT),
            phone: Cell::new(0),
            live_reads: Cell::new(0),
            draft_reads: Cell::new(0),
            msg_reads: Cell::new(0),
            fix_reads: Cell::new(0),
            draft_reqs: Cell::new(0),
            send_reqs: Cell::new(0),
            beacon_reqs: Cell::new(0),
            live_reqs: Cell::new(0),
            unqueues: Cell::new(0),
            version: Cell::new(1),
        }
    }

    fn clear_counts(&self) {
        for c in [&self.live_reads, &self.draft_reads, &self.msg_reads, &self.fix_reads, &self.draft_reqs, &self.send_reqs, &self.beacon_reqs, &self.live_reqs, &self.unqueues] {
            c.set(0);
        }
    }

    fn bump(&self) {
        self.version.set(self.version.get().wrapping_add(1));
    }
}

impl crate::chan::ChannelStore for GateStore {
    fn zones(&self) -> crate::chan::ZoneId {
        self.s.zones()
    }
    fn zone_name(&self, z: crate::chan::ZoneId) -> Option<crate::chan::Name> {
        self.s.zone_name(z)
    }
    fn zone_len(&self, z: crate::chan::ZoneId) -> u16 {
        self.s.zone_len(z)
    }
    fn zone_at(&self, z: crate::chan::ZoneId, i: u16) -> Option<crate::chan::Channel> {
        self.s.zone_at(z, i)
    }
    fn count(&self) -> u16 {
        self.s.count()
    }
    fn queue_write(&self, w: crate::chan::ChanWrite) -> bool {
        self.s.queue_write(w)
    }
    fn lists_versions(&self) -> [u32; 3] {
        self.s.lists_versions()
    }
    fn data(&self) -> &dyn Data {
        self
    }
}

impl Data for GateStore {
    fn version(&self) -> u32 {
        self.version.get()
    }
    fn stations(&self) -> u16 {
        self.live_reads.set(self.live_reads.get() + 1);
        0
    }
    fn station(&self, _i: u16) -> Option<Station> {
        self.live_reads.set(self.live_reads.get() + 1);
        None
    }
    fn station_ram(&self, _i: u16) -> Option<Station> {
        self.live_reads.set(self.live_reads.get() + 1);
        None
    }
    fn row_of(&self, _i: u16) -> Option<(u32, u8)> {
        self.live_reads.set(self.live_reads.get() + 1);
        None
    }
    fn row_stored(&self, _call: &Buf<10>, _seq: u32) {
        self.live_reads.set(self.live_reads.get() + 1);
    }
    fn callsign(&self) -> Option<Buf<10>> {
        self.call.get()
    }
    fn aprs_cfg(&self) -> AprsCfg {
        self.cfg.get()
    }
    fn beacon(&self) -> crate::data::Beacon {
        self.live_reads.set(self.live_reads.get() + 1);
        crate::data::Beacon::default()
    }
    fn traffic(&self) -> Option<&crate::aprs_traffic::Traffic> {
        self.live_reads.set(self.live_reads.get() + 1);
        None
    }
    fn beacons_sent(&self) -> u16 {
        self.live_reads.set(self.live_reads.get() + 1);
        0
    }
    fn beacon_sent(&self, _i: u16) -> Option<crate::data::SentBeacon> {
        self.live_reads.set(self.live_reads.get() + 1);
        None
    }
    fn kiss_counts(&self) -> (u16, u16) {
        self.live_reads.set(self.live_reads.get() + 1);
        (0, 0)
    }
    fn aprs_malformed(&self) -> (u16, &'static str) {
        self.live_reads.set(self.live_reads.get() + 1);
        (0, "")
    }
    fn messages(&self) -> u16 {
        self.msg_reads.set(self.msg_reads.get() + 1);
        self.msgs.borrow().len() as u16
    }
    fn message(&self, i: u16) -> Option<Message> {
        self.msg_reads.set(self.msg_reads.get() + 1);
        self.msgs.borrow().get(i as usize).copied()
    }
    fn notices(&self) -> u16 {
        self.live_reads.set(self.live_reads.get() + 1);
        0
    }
    fn notice(&self, _i: u16) -> Option<crate::data::Notice> {
        self.live_reads.set(self.live_reads.get() + 1);
        None
    }
    fn notice_read(&self, _i: u16) -> bool {
        self.live_reads.set(self.live_reads.get() + 1);
        false
    }
    fn draft(&self) -> Draft {
        self.draft_reads.set(self.draft_reads.get() + 1);
        self.draft.get()
    }
    fn send_room(&self) -> bool {
        self.live_reads.set(self.live_reads.get() + 1);
        false
    }
    fn next_msg_id(&self) -> Option<u8> {
        self.live_reads.set(self.live_reads.get() + 1);
        None
    }
    fn fix(&self) -> Option<crate::data::Fix> {
        self.fix_reads.set(self.fix_reads.get() + 1);
        None
    }
    fn phone_position(&self, _p: crate::data::PhonePos) {
        self.phone.set(self.phone.get() + 1);
    }
    fn request(&self, op: Op) -> bool {
        match op {
            Op::Draft(d) => {
                self.draft_reqs.set(self.draft_reqs.get() + 1);
                self.draft.set(d);
                true
            }
            Op::Send => {
                self.send_reqs.set(self.send_reqs.get() + 1);
                false
            }
            Op::BeaconNow => {
                self.beacon_reqs.set(self.beacon_reqs.get() + 1);
                false
            }
            Op::Queue(..) | Op::AfterVoice | Op::ClearHeard | Op::ClearMessages | Op::ResendMessage(_) => {
                self.live_reqs.set(self.live_reqs.get() + 1);
                false
            }
            Op::Unqueue(..) => {
                self.unqueues.set(self.unqueues.get() + 1);
                true // safe no-op: no live APRS state to touch
            }
            Op::StopMessage(i) => match self.msgs.borrow_mut().get_mut(i as usize) {
                Some(m) if !m.inbound && matches!(m.state, MsgState::Pending | MsgState::Retrying(_)) => {
                    m.state = MsgState::Cancelled;
                    true
                }
                _ => false,
            },
            Op::DeleteMessage(i) => {
                let mut ms = self.msgs.borrow_mut();
                (i as usize) < ms.len() && { ms.remove(i as usize); true }
            }
            Op::MessageRead(i) => match self.msgs.borrow_mut().get_mut(i as usize) {
                Some(m) if m.inbound => {
                    m.state = MsgState::Read;
                    true
                }
                _ => false,
            },
            Op::MessagesReadFrom(from) => {
                for m in self.msgs.borrow_mut().iter_mut() {
                    if m.inbound && m.state == MsgState::Unread && m.peer.as_bytes().eq_ignore_ascii_case(from.as_bytes()) {
                        m.state = MsgState::Read;
                    }
                }
                true
            }
            Op::MessagesReadAll => {
                for m in self.msgs.borrow_mut().iter_mut() {
                    if m.inbound && m.state == MsgState::Unread {
                        m.state = MsgState::Read;
                    }
                }
                true
            }
            Op::AprsCfg(c) => {
                self.cfg.set(c);
                true
            }
            _ => false,
        }
    }
}

struct GatePc {
    app: App,
    st: GateStore,
    link: Session,
    now: u32,
    seq: u8,
    dev: Device,
    live: LiveAll,
}

impl GatePc {
    fn new() -> Self {
        let mut app = App::new(crate::tests::set());
        while app.pop_cmd().is_some() {}
        GatePc { app, st: GateStore::new(), link: Session::new(true), now: 1000, seq: 0, dev: Device { tx_built: true, ..Device::default() }, live: LiveAll::default() }
    }

    fn ask(&mut self, ty: u8, payload: &[u8]) -> (u8, Vec<u8>) {
        self.seq = self.seq.wrapping_add(1);
        let mut w = [0u8; MAX_WIRE];
        let n = wire::build(ty, self.seq, payload, &mut w).unwrap();
        for &c in &w[..n] {
            self.link.feed(c, self.now, if c == 0 { Some(0) } else { None });
        }
        let mut out = Wire(Vec::new());
        for _ in 0..4 {
            self.now += 10;
            self.link.poll(&mut self.app, &self.st, &self.dev, &self.live, self.now, &|| 0, &mut out);
            if !out.0.is_empty() {
                break;
            }
        }
        let k = out.0.len() - 1;
        let f = wire::parse(&mut out.0[..k]).unwrap();
        assert_eq!((f.ty, f.seq), (ty | wire::ANSWER, self.seq));
        (f.payload[0], f.payload[1..].to_vec())
    }

    /// Events with their sequence numbers: `(seq, payload)`.
    fn events_seq(&mut self, ms: u32) -> Vec<(u8, Vec<u8>)> {
        let mut out = Wire(Vec::new());
        let end = self.now + ms;
        while self.now < end {
            self.now += 50;
            self.link.events(&mut self.app, &self.st, &self.dev, &self.live, self.now, &mut out);
        }
        out.0
            .split(|&b| b == 0)
            .filter(|f| !f.is_empty())
            .map(|f| {
                let mut f = f.to_vec();
                let p = wire::parse(&mut f).unwrap();
                assert_eq!(p.ty, msg::EVENT);
                (p.seq, p.payload.to_vec())
            })
            .collect()
    }
}

#[test]
fn aprs_unavailable_rejects_live_commands_without_side_effects() {
    for reason in [
        SlotReason::Ftx,
        SlotReason::Sstv,
        SlotReason::Acars,
        SlotReason::Dsc,
        SlotReason::Switching,
        SlotReason::Aborting,
        SlotReason::Restoring,
        SlotReason::AbortFailed,
    ] {
        let mut pc = GatePc::new();
        pc.app.set_aprs_slot_reason(reason);
        let why = crate::text::load(crate::aprs::unavailable_text(reason).unwrap());
        assert!(why.as_bytes().starts_with(b"APRS unavailable: "), "{reason:?}: {}", why.as_str());
        let before = pc.st.msgs.borrow().to_vec();
        let draft = pc.st.draft.get();
        // MSG_SEND: refused before validation/draft/store/queue, with the reason text.
        let (s, a) = pc.ask(msg::MSG_SEND, &send_payload(b"VE3KPW-9", b"Hi"));
        assert_eq!((s, a.as_slice()), (Status::Invalid as u8, why.as_bytes()), "{reason:?}");
        assert!(pc.st.msgs.borrow().as_slice() == before.as_slice(), "{reason:?}: no message queued");
        assert!(pc.st.draft.get() == draft, "{reason:?}: draft untouched");
        assert_eq!((pc.st.draft_reqs.get(), pc.st.send_reqs.get()), (0, 0), "{reason:?}");
        assert_eq!((pc.st.draft_reads.get(), pc.st.live_reads.get()), (0, 0), "{reason:?}: no store/APRS reads");
        assert!(!pc.app.toast_up(), "{reason:?}: no toast on a refused link send");
        assert!(pc.app.pop_cmd().is_none(), "{reason:?}: no radio command");
        // BEACON: refused before asking the APRS task; no beacon, no fix read, no toast.
        let (s, a) = pc.ask(msg::BEACON, &[]);
        assert_eq!((s, a.as_slice()), (Status::Invalid as u8, why.as_bytes()), "{reason:?}");
        assert_eq!((pc.st.beacon_reqs.get(), pc.st.fix_reads.get(), pc.st.live_reads.get()), (0, 0, 0), "{reason:?}");
        assert!(!pc.app.toast_up(), "{reason:?}: no toast from BEACON");
        assert!(pc.app.pop_cmd().is_none(), "{reason:?}: no radio command");
        // HEARD: refused without reading the heard list/details.
        let (s, a) = pc.ask(msg::HEARD, &[0]);
        assert_eq!((s, a.as_slice()), (Status::Invalid as u8, why.as_bytes()), "{reason:?}");
        assert_eq!(pc.st.live_reads.get(), 0, "{reason:?}: HEARD must not read AprsLive");
        assert_eq!((pc.st.draft_reqs.get(), pc.st.send_reqs.get(), pc.st.beacon_reqs.get(), pc.st.live_reqs.get()), (0, 0, 0, 0));
    }
}

#[test]
fn aprs_unavailable_allows_messages_settings_and_phone_pos() {
    use ferrite_core::link::what;
    let mut pc = GatePc::new();
    pc.app.set_aprs_mode(true);
    while pc.app.pop_cmd().is_some() {}
    pc.app.aprs_tick(&pc.st);
    while pc.app.pop_cmd().is_some() {}
    pc.app.set_aprs_slot_reason(SlotReason::Ftx);
    pc.st.clear_counts();

    // Message records and read/stop/delete still work, without touching APRS runtime state.
    let (s, a) = pc.ask(msg::MSGS, &[0, 0]);
    assert_eq!(s, 0);
    assert_eq!(u16::from_le_bytes([a[0], a[1]]), 2);
    assert_eq!(pc.st.live_reads.get(), 0);
    let (s, a) = pc.ask(msg::MSG_READ, &[8, b'V', b'E', b'3', b'K', b'P', b'W', b'-', b'9']);
    assert_eq!((s, a.as_slice()), (0, [1].as_slice()));
    assert_eq!(pc.st.msgs.borrow()[1].state, MsgState::Read);
    let (s, _) = pc.ask(msg::MSG_STOP, &send_payload(b"VE3XYZ", b"Out"));
    assert_eq!(s, 0);
    assert_eq!(pc.st.msgs.borrow()[0].state, MsgState::Cancelled);
    let mut del = std::vec![1u8];
    del.extend_from_slice(&send_payload(b"VE3KPW-9", b"Hi"));
    let (s, _) = pc.ask(msg::MSG_DELETE, &del);
    assert_eq!(s, 0);
    assert_eq!(pc.st.msgs.borrow().len(), 1);
    assert_eq!((pc.st.live_reads.get(), pc.st.live_reqs.get(), pc.st.unqueues.get()), (0, 0, 0), "message records never touch AprsLive");

    // APRS settings READ/WRITE keep working; while unavailable the slot C retune is deferred, not sent.
    let (s, rec) = pc.ask(msg::READ, &[what::APRS, 0, 0, 0, 0, 200]);
    assert_eq!(s, 0);
    let total = u16::from_le_bytes([rec[0], rec[1]]) as usize;
    assert_eq!(total, APRS_REC);
    let mut nr = rec[2..].to_vec();
    nr[7] = 9; // SSID
    nr[3] = 2; // power
    let mut wp = std::vec![what::APRS, 0, 0, 0, 0];
    wp.extend_from_slice(&(nr.len() as u16).to_le_bytes());
    wp.extend_from_slice(&nr);
    let (s, _) = pc.ask(msg::WRITE, &wp);
    assert_eq!(s, 0, "APRS config write succeeds while FTX owns the slot");
    assert_eq!((pc.app.aprs_cfg().ssid, pc.app.aprs_cfg().power), (9, 2));
    assert!(pc.app.pop_cmd().is_none(), "no RadioCmd retune while unavailable");
    pc.app.aprs_tick(&pc.st);
    assert_eq!(pc.st.cfg.get(), *pc.app.aprs_cfg(), "the config is still written back");
    assert!(pc.app.pop_cmd().is_none(), "retune still deferred");
    // Once APRS is available again the deferred retune is applied.
    pc.app.set_aprs_slot_reason(SlotReason::None);
    pc.app.aprs_tick(&pc.st);
    let mut tuned = false;
    while let Some(c) = pc.app.pop_cmd() {
        if matches!(c, crate::RadioCmd::TuneSlot { slot, .. } if slot == crate::aprs::APRS_SLOT) {
            tuned = true;
        }
    }
    assert!(tuned, "the deferred slot C retune is applied when APRS is available");
    assert_eq!((pc.st.live_reads.get(), pc.st.draft_reads.get()), (0, 0));

    // PHONE_POS writes the phone position, not the APRS runtime state.
    pc.st.clear_counts();
    let mut pp = std::vec::Vec::new();
    pp.extend_from_slice(&491_000_000i32.to_le_bytes());
    pp.extend_from_slice(&(-1_231_000_000i32).to_le_bytes());
    pp.extend_from_slice(&0x7FFFi16.to_le_bytes());
    pp.extend_from_slice(&8u16.to_le_bytes());
    pp.extend_from_slice(&5u16.to_le_bytes());
    assert_eq!(pc.ask(msg::PHONE_POS, &pp).0, 0);
    assert_eq!((pc.st.phone.get(), pc.st.live_reads.get()), (1, 0));
}

#[test]
fn subscribe_unavailable_is_empty_and_restore_sends_reset_event() {
    let mut pc = GatePc::new();
    pc.app.set_aprs_slot_reason(SlotReason::Restoring);
    // Established and renewed while unavailable: the initial APRS snapshot reads nothing.
    let (s, a) = pc.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD | ev::SUB_MSGS, 1]);
    assert_eq!((s, a), (0, std::vec![ev::SUB_HEARD | ev::SUB_MSGS, DICT_VERSION]));
    assert_eq!((pc.st.live_reads.get(), pc.st.msg_reads.get(), pc.st.draft_reads.get()), (0, 0, 0));
    let (s, _) = pc.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD | ev::SUB_MSGS, 1, ev::RENEW]);
    assert_eq!(s, 0);
    pc.st.bump(); // store changes while unavailable
    assert!(pc.events_seq(500).is_empty(), "no APRS event while unavailable");
    assert_eq!((pc.st.live_reads.get(), pc.st.msg_reads.get()), (0, 0), "events never read the APRS runtime while unavailable");

    // Leave then restore (the firmware sequence): reset signatures, publish restored, send APRS_RESET.
    pc.link.reset_aprs_events();
    pc.link.aprs_restored();
    pc.app.set_aprs_slot_reason(SlotReason::None);
    pc.link.reset_aprs_events(); // restore_aprs clears the old signatures
    pc.link.aprs_restored();
    let evs = pc.events_seq(500);
    assert!(!evs.is_empty(), "{evs:?}");
    assert_eq!(evs[0].1, std::vec![ev::APRS_RESET], "the explicit restore event comes first");
    for w in evs.windows(2) {
        assert_eq!(w[1].0, w[0].0.wrapping_add(1), "event sequence numbers stay consecutive: {evs:?}");
    }
    assert_eq!(evs.iter().filter(|e| e.1[0] == ev::APRS_RESET).count(), 1, "one reset event");

    // A session without an APRS mask gets no reset event; restore does not invent events for it.
    let mut other = GatePc::new();
    assert_eq!(other.ask(msg::SUBSCRIBE, &[ev::SUB_LOG]).0, 0);
    other.link.reset_aprs_events();
    other.link.aprs_restored();
    other.app.set_aprs_slot_reason(SlotReason::None);
    assert!(other.events_seq(500).is_empty(), "only APRS subscriptions get APRS_RESET");

    // An APRS-restored flag while still unavailable is dropped, not emitted when unavailable.
    let mut late = GatePc::new();
    assert_eq!(late.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD]).0, 0);
    late.app.set_aprs_slot_reason(SlotReason::Restoring);
    late.link.reset_aprs_events();
    late.link.aprs_restored();
    assert!(late.events_seq(500).is_empty());
    late.app.set_aprs_slot_reason(SlotReason::None);
    assert!(late.events_seq(500).is_empty(), "a reset flag cleared while unavailable is not sent later");
}

#[test]
fn stream_heard_midway_unavailable_is_refused() {
    use crate::link::Stream;
    let mut pc = Pc::new(true);
    // Start a HEARD stream while available; the sample has more stations than one frame holds.
    let mut w = [0u8; MAX_WIRE];
    let n = wire::build(msg::STREAM, 5, &[msg::HEARD], &mut w).unwrap();
    for &c in &w[..n] {
        pc.link.feed(c, pc.now, if c == 0 { Some(0) } else { None });
    }
    let mut out = Wire(Vec::new());
    pc.now += 10;
    pc.link.poll(&mut pc.app, &pc.st, &pc.dev, &pc.live, pc.now, &|| 0, &mut out);
    let k = out.0.len() - 1;
    let f = wire::parse(&mut out.0[..k]).unwrap();
    assert_eq!(f.ty, msg::STREAM_MORE | wire::ANSWER, "the first HEARD stream frame has more to come");
    assert!(matches!(pc.link.stream, Some(Stream { ty: msg::HEARD, .. })));
    // The slot becomes another owner's mid-stream: the continuation is refused with the reason and ends the stream.
    pc.app.set_aprs_slot_reason(SlotReason::Ftx);
    let mut out = Wire(Vec::new());
    pc.now += 10;
    pc.link.poll(&mut pc.app, &pc.st, &pc.dev, &pc.live, pc.now, &|| 0, &mut out);
    let k = out.0.iter().position(|&b| b == 0).expect("one final stream frame");
    let f = wire::parse(&mut out.0[..k]).unwrap();
    assert_eq!(f.ty, msg::STREAM | wire::ANSWER, "no more frames after the refusal");
    assert_eq!(f.payload[0], Status::Invalid as u8);
    assert_eq!(&f.payload[1..], crate::text::load(crate::aprs::unavailable_text(SlotReason::Ftx).unwrap()).as_bytes());
    assert!(pc.link.stream.is_none(), "the stream ended");
    // No continuation frame is produced afterwards either.
    let mut out = Wire(Vec::new());
    pc.link.poll(&mut pc.app, &pc.st, &pc.dev, &pc.live, pc.now + 10, &|| 0, &mut out);
    assert!(out.0.is_empty());
}

/// T4 blocker 2: an abort that resolves back to the same APRS arm (no soft restart) must still notify an APRS
/// subscription so a Console that subscribed while unavailable (empty snapshot) reads again, with consecutive seq.
#[test]
fn abort_resume_notifies_aprs_subscription_without_soft_restart() {
    let mut pc = GatePc::new();
    pc.app.set_aprs_slot_reason(SlotReason::Aborting);
    assert_eq!(pc.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD | ev::SUB_MSGS, 1]).0, 0);
    assert_eq!((pc.st.live_reads.get(), pc.st.msg_reads.get()), (0, 0), "unavailable snapshot reads nothing");
    assert!(pc.events_seq(300).is_empty(), "no event while aborting");
    // Same-epoch abort resume: reset signatures + notify, no leave_aprs_arm/restore_aprs.
    pc.app.set_aprs_slot_reason(SlotReason::None);
    pc.link.reset_aprs_events();
    pc.link.aprs_restored();
    let evs = pc.events_seq(500);
    assert!(!evs.is_empty(), "{evs:?}");
    assert_eq!(evs[0].1, std::vec![ev::APRS_RESET], "resume sends the explicit reset event");
    assert_eq!(evs.iter().filter(|e| e.1[0] == ev::APRS_RESET).count(), 1);
    for w in evs.windows(2) {
        assert_eq!(w[1].0, w[0].0.wrapping_add(1), "seq stays consecutive: {evs:?}");
    }
}

/// T6/B1: a same-epoch resume after the target is withdrawn (Aborting, or AbortFailed with no non-APRS owner
/// taking the arm) follows the UI resume path: signatures reset and subscribers get APRS_RESET, so a Console
/// that subscribed while unavailable reads again, with consecutive seq.
#[test]
fn abort_resume_after_target_withdrawn_or_failed_notifies_subscription() {
    for reason in [SlotReason::Aborting, SlotReason::AbortFailed] {
        let mut pc = GatePc::new();
        pc.app.set_aprs_slot_reason(reason);
        assert_eq!(pc.ask(msg::SUBSCRIBE, &[ev::SUB_HEARD, 1]).0, 0);
        assert_eq!(pc.st.live_reads.get(), 0, "{reason:?}: unavailable snapshot reads nothing");
        assert!(pc.events_seq(300).is_empty(), "{reason:?}: no event while unavailable");
        pc.app.set_aprs_slot_reason(SlotReason::None);
        pc.link.reset_aprs_events();
        pc.link.aprs_restored();
        let evs = pc.events_seq(500);
        assert_eq!(evs.first().map(|e| e.1.clone()), Some(std::vec![ev::APRS_RESET]), "{reason:?}: resume sends reset");
        assert_eq!(evs.iter().filter(|e| e.1[0] == ev::APRS_RESET).count(), 1, "{reason:?}: one reset");
        for w in evs.windows(2) {
            assert_eq!(w[1].0, w[0].0.wrapping_add(1), "{reason:?}: seq contiguous");
        }
    }
}
