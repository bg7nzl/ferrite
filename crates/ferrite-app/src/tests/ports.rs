//! The two remote ports (roadmap 3d): the terminal and the link on Bluetooth, the cable's priority for the
//! terminal, one link session owned by the cable or Bluetooth (single-link: cable first, Bluetooth when the
//! cable's link is idle), KISS beside them, and the PIN Bluetooth gives (TERM-25, LINK-7, LINK-30).
#![cfg_attr(not(feature = "line-cmds"), allow(unused))] // helpers for the tests gated on the line commands

use crate::link;
use crate::chan::ChannelStore;
use ferrite_core::link::what;
use crate::ports::{Port, Ports, To, BT_IDLE_MS};
use crate::sample::Sample;
use crate::term::Sink;
use crate::{App, Screen};
use ferrite_core::link::{self as wire, msg, Status, MAX_WIRE};
use ferrite_core::msg::{Device, LiveAll};
use std::vec::Vec;

#[derive(Default)]
struct Out(Vec<u8>);

impl Sink for Out {
    fn room(&self) -> usize {
        8192
    }
    fn put(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
}

/// A link frame as a PC sends it: leading sync `0x00`, the coded frame and its delimiter.
fn frame(ty: u8, seq: u8, payload: &[u8]) -> Vec<u8> {
    let mut w = [0u8; MAX_WIRE];
    let n = wire::build(ty, seq, payload, &mut w).unwrap();
    let mut f = std::vec![0u8];
    f.extend_from_slice(&w[..n]);
    f
}

struct Rig {
    app: App,
    st: Sample,
    p: Ports,
    now: u32,
    /// FM-2: the real monotonic u64 tick at the poll seam; a `0x00` fed now takes it as T2.
    tick: u64,
    cable: Out,
    bt: Out,
}

impl Rig {
    fn new() -> Self {
        let mut app = App::new(crate::tests::set());
        while app.pop_cmd().is_some() {}
        app.set.bt = true;
        Rig { app, st: Sample::new(), p: Ports::new(), now: 1000, tick: 10_000, cable: Out::default(), bt: Out::default() }
    }

    /// Bytes from a port, each routed and fed; then a few polls. What each byte was routed to.
    fn send(&mut self, port: Port, bytes: &[u8]) -> Vec<To> {
        let mut to = Vec::new();
        for &b in bytes {
            let t = self.p.route(&self.app, port, b, self.now);
            to.push(t);
            let frame_t2 = if b == 0 { Some(self.tick) } else { None };
            self.p.feed(&mut self.app, &self.st, &Default::default(), &Default::default(), t, b, self.now, frame_t2);
            while let Some(w) = self.app.pop_write() {
                self.st.apply(w);
            }
            self.poll();
        }
        for _ in 0..3 {
            self.poll();
        }
        to
    }

    fn poll(&mut self) {
        self.now = self.now.wrapping_add(10); // the firmware's count wraps (fuzz_ports_recover starts anywhere in it)
        self.tick = self.tick.wrapping_add(20);
        let tick = self.tick;
        self.p.poll(&mut self.app, &self.st, &Device::default(), &LiveAll::default(), self.now, &|| tick, &mut self.cable, &mut self.bt);
        while let Some(w) = self.app.pop_write() {
            self.st.apply(w);
        }
    }

    /// One link request from `port`: its answer's status.
    fn ask(&mut self, port: Port, ty: u8, payload: &[u8]) -> u8 {
        self.ask_full(port, ty, payload).0
    }

    /// One link request from `port`: its answer's status and the rest of the payload; nothing reaches the other port.
    fn ask_full(&mut self, port: Port, ty: u8, payload: &[u8]) -> (u8, Vec<u8>) {
        let before = if port == Port::Bt { self.cable.0.len() } else { self.bt.0.len() };
        let mut w = [0u8; MAX_WIRE];
        let n = wire::build(ty, 1, payload, &mut w).unwrap();
        let mut f = std::vec![0u8];
        f.extend_from_slice(&w[..n]);
        self.send(port, &f);
        let out = if port == Port::Bt { &mut self.bt } else { &mut self.cable };
        let mut a = core::mem::take(&mut out.0);
        assert_eq!(a.last(), Some(&0), "one delimited answer");
        let k = a.len() - 1;
        let p = wire::parse(&mut a[..k]).unwrap().payload.to_vec();
        let after = if port == Port::Bt { self.cable.0.len() } else { self.bt.0.len() };
        assert_eq!(before, after, "the answer went to the asking port only");
        (p[0], p[1..].to_vec())
    }
}

/// TERM-25: the terminal opens on Bluetooth with Enter and draws there, not on the cable; with no PIN lock it
/// reads and writes at once, with no prompt on the radio (LINK-7, decision 104).
#[cfg(feature = "line-cmds")]
#[test]
fn bluetooth_terminal_without_pin() {
    let mut r = Rig::new();
    r.send(Port::Bt, b"\r");
    assert_eq!(r.p.owner(), Port::Bt);
    assert!(r.p.term.on());
    assert!(!r.bt.0.is_empty() && r.cable.0.is_empty(), "drawn on Bluetooth only");
    r.send(Port::Bt, b":home 3\r");
    assert_eq!(r.app.set.home_ch, Some(2), "written, no approval");
    assert!(!matches!(r.app.screen(), Screen::Link(_)), "no prompt on the radio");
    assert!(crate::term::cmd::writes(b"home 3") && !crate::term::cmd::writes(b"get 0 9 2 1") && !crate::term::cmd::writes(b"ch 12"));
    assert!(crate::term::cmd::writes(b"bk 0 30 0") && crate::term::cmd::writes(b"ch 12 \"X\" 146.52"));
}

/// LINK-30, LINK-31: with the PIN lock on, a Bluetooth terminal asks for the radio's PIN before anything else
/// (shown as *, nothing else read); wrong ones count toward the radio's own wait (PIN-3); the cable never asks.
#[cfg(feature = "line-cmds")]
#[test]
fn bluetooth_terminal_asks_for_the_pin() {
    let mut r = Rig::new();
    (r.app.set.pin, r.app.set.pin_len, r.app.set.pin_mode) = (2468, 4, 1);
    r.send(Port::Bt, b"\r");
    assert!(r.p.term.on());
    let shown = std::string::String::from_utf8_lossy(&r.bt.0).into_owned();
    assert!(shown.contains("PIN"), "the prompt: {shown}");
    let home = r.app.set.home_ch;
    r.send(Port::Bt, b":home 3\r");
    assert_eq!(r.app.set.home_ch, home, "nothing runs before the PIN");
    assert_eq!(r.app.set.pin_misses, 1, "only its digit was read, as a wrong PIN");
    r.send(Port::Bt, b"1111\r");
    assert_eq!(r.app.set.pin_misses, 2, "a wrong PIN counts on the radio");
    r.bt.0.clear();
    r.send(Port::Bt, b"2468\r");
    assert_eq!(r.app.set.pin_misses, 0);
    r.send(Port::Bt, b":home 3\r");
    assert_eq!(r.app.set.home_ch, Some(2), "runs after the PIN");
    // the cable takes over: never asked
    let mut c = Rig::new();
    (c.app.set.pin, c.app.set.pin_len, c.app.set.pin_mode) = (2468, 4, 1);
    c.send(Port::Cable, b"\r");
    c.send(Port::Cable, b":home 3\r");
    assert_eq!(c.app.set.home_ch, Some(2), "the cable is trusted");
}

/// The cable always takes the terminal (physical access, LINK-7); while it has it, Bluetooth's terminal bytes are
/// dropped, and Bluetooth gets it back once the cable's terminal has closed (LINK-28).
#[test]
fn the_cable_wins() {
    let mut r = Rig::new();
    r.send(Port::Bt, b"\r");
    assert_eq!(r.p.owner(), Port::Bt);
    r.send(Port::Cable, b"\r");
    assert_eq!(r.p.owner(), Port::Cable, "the cable took it");
    assert!(r.p.term.on() && !r.cable.0.is_empty());
    let to = r.send(Port::Bt, b"x");
    assert_eq!(to, [To::Drop]);
    assert_eq!(r.p.owner(), Port::Cable);
    r.send(Port::Cable, &[0x03]); // Ctrl-C closes the cable's terminal
    r.poll();
    assert!(!r.p.term.on());
    r.send(Port::Bt, b"\r");
    assert_eq!(r.p.owner(), Port::Bt, "free again: Bluetooth takes it");
}

/// KISS-6: with 0 5 8 on Bluetooth, Bluetooth's bytes are KISS while the cable keeps its terminal; on Cable,
/// the cable's are.
#[test]
fn kiss_beside_the_terminal() {
    let mut r = Rig::new();
    r.app.set.kiss_port = 2;
    r.send(Port::Cable, b"\r");
    assert!(r.p.term.on());
    assert_eq!(r.send(Port::Bt, &[0xC0, 0x00, 0x82]), [To::Kiss; 3]);
    assert!(r.p.term.on() && r.p.owner() == Port::Cable, "the cable's terminal stays");
    r.app.set.kiss_port = 1;
    assert_eq!(r.send(Port::Cable, &[0xC0]), [To::Kiss]);
}

/// KISS-5, KISS-6, KISS-7, KISS-11 (the 0.9.9 report "KISS TX over Bluetooth"): a client's frame over Bluetooth
/// arrives as the BLE bridges write it, 20 bytes at a time with gaps, an escape split across two writes, a
/// TXDELAY command ahead and a frame for port 1 after; with a PIN lock on, which KISS never asks for. Every byte
/// reaches the KISS TNC and the frame to key is the client's AX.25 bytes exactly, as over the cable.
#[test]
fn kiss_over_bluetooth_in_ble_writes() {
    use crate::aprs_live::{kiss_frame, uaprs::kiss};
    // APRS-ish UI frame: dest, source, one digi, control, PID, and information with both bytes KISS escapes
    let mut ax = Vec::new();
    for (call, ssid, last) in [(&b"APRS  "[..], 0u8, false), (b"VE7XYZ", 9, false), (b"WIDE1 ", 1, true)] {
        ax.extend(call.iter().map(|c| c << 1));
        ax.push(0x60 | ssid << 1 | last as u8);
    }
    ax.extend([0x03, 0xF0]);
    ax.extend(b">KISS over BLE ");
    ax.extend([0xC0, 0xDB, 0xC0]);
    ax.extend(b" end");
    let mut wire = Vec::new();
    kiss::encode(0, &[30], |b| wire.push(b)); // a frame for port 0 with command 0 is data: build TXDELAY by hand
    wire[1] = 0x01; // type byte: port 0, command 1 (TXDELAY 300 ms)
    kiss::encode(0, &ax, |b| wire.push(b));
    kiss::encode(1, &ax, |b| wire.push(b)); // port 1: not ours (KISS-11)
    let esc = wire.iter().position(|&b| b == kiss::FESC).unwrap();
    for cable in [false, true] {
        let mut r = Rig::new();
        (r.app.set.pin, r.app.set.pin_len, r.app.set.pin_mode) = (1234, 4, 1); // KISS-7: never asked
        r.app.set.bt = true;
        r.app.set.kiss_port = if cable { 1 } else { 2 };
        let port = if cable { Port::Cable } else { Port::Bt };
        let (mut dec, mut params) = (kiss::Decoder::<330>::new(), kiss::Params { tx_delay: 50, ..Default::default() });
        let mut frames = Vec::new();
        // BLE writes of 20 bytes, one ending on the FESC so its escaped byte comes in the next write
        let mut cuts: Vec<usize> = (20..wire.len()).step_by(20).collect();
        cuts.push(esc + 1);
        cuts.sort();
        let mut at = 0;
        for end in cuts.into_iter().chain([wire.len()]) {
            let chunk = &wire[at..end.max(at)];
            at = at.max(end);
            for (b, to) in chunk.iter().zip(r.send(port, chunk)) {
                assert_eq!(to, To::Kiss, "cable {cable}: every byte is KISS's");
                if let Some(d) = dec.push(*b).and_then(|f| kiss_frame(&f, &mut params).map(<[u8]>::to_vec)) {
                    frames.push(d);
                }
            }
            r.now += 30; // the module's flush gap
        }
        assert_eq!(frames, [ax.clone()], "cable {cable}: one frame to key, byte for byte");
        assert_eq!(params.tx_delay, 30, "the client's TXDELAY");
        let back = if cable { &r.cable.0 } else { &r.bt.0 };
        assert!(back.is_empty(), "cable {cable}: nothing written back into the client's KISS stream: {back:?}");
    }
}

/// LINK-29: a Bluetooth connection quiet for BT_IDLE_MS is over: its terminal closes, its PIN ends, the cable has
/// the terminal again, and turning Bluetooth off ends it at once; LINK-15.1: Bluetooth's `BAUD` takes only the
/// module's two rates, 9600 (LINK-25) and the unlocked 115200, and never moves the cable.
#[test]
fn bluetooth_goes_quiet() {
    let mut r = Rig::new();
    assert_eq!(crate::ports::BT_BAUD, 9_600, "the module's resting rate (LINK-25)");
    for rate in ferrite_core::link::RATES.into_iter().filter(|&x| x != 115_200) {
        assert_eq!(r.ask(Port::Bt, msg::BAUD, &rate.to_le_bytes()), Status::Refused as u8, "{rate}: not a module rate");
    }
    assert_eq!(r.ask(Port::Bt, msg::BAUD, &115_200u32.to_le_bytes()), 0, "the unlocked rate");
    assert_eq!((r.p.take_bt_baud(), r.p.take_baud()), (Some(115_200), None), "Bluetooth's alone");
    assert_eq!(r.ask(Port::Bt, msg::BAUD, &9_600u32.to_le_bytes()), 0, "back to the resting rate");
    assert_eq!(r.p.take_bt_baud(), Some(9_600));
    let h = r.p.bt_hellos();
    assert_eq!(r.ask(Port::Bt, msg::HELLO, &[2, 0, 0, 0, 0, 0, 0, 0, 0]), 0);
    assert_eq!(r.p.bt_hellos(), h.wrapping_add(1), "the proof a new rate holds");
    (r.app.set.pin, r.app.set.pin_len, r.app.set.pin_mode) = (2468, 4, 1);
    assert_eq!(r.ask(Port::Bt, msg::AUTH, b"2468"), 0);
    assert_eq!(r.ask(Port::Bt, msg::INFO, &[]), 0, "past the PIN");
    r.send(Port::Bt, b"\r");
    assert!(r.p.bt_connected(&r.app, r.now));
    r.now += BT_IDLE_MS;
    r.poll();
    assert_eq!(r.p.owner(), Port::Cable);
    assert!(!r.p.term.on() && !r.p.bt_connected(&r.app, r.now));
    assert_eq!(r.ask(Port::Bt, msg::INFO, &[]), Status::NotAuthorised as u8, "a new connection gives the PIN again");
    (r.app.set.pin, r.app.set.pin_len, r.app.set.pin_mode) = (0, 0, 0);
    // Bluetooth off ends it at once
    r.send(Port::Bt, b"\r");
    r.app.set.bt = false;
    r.poll();
    assert_eq!(r.p.owner(), Port::Cable);
}

/// LINK-14: Bluetooth is off by default.
#[test]
fn bluetooth_off_by_default() {
    let set = core::hint::black_box(crate::settings::Settings::DEFAULT);
    assert!(!set.bt, "Bluetooth off by default");
}

/// One link session shared by both ports: the cable has it, and any cable Link byte takes it back from Bluetooth,
/// starting the session over (its PIN, subscription and write session end). Bluetooth's Link bytes are dropped
/// while the cable's link is active; once the cable's link has gone quiet past `link::ACTIVE_MS`, Bluetooth takes
/// the session at a frame boundary.
#[cfg(feature = "line-cmds")]
#[test]
fn cable_preempts_bluetooth_session() {
    let mut r = Rig::new();
    let hello = [ferrite_core::link::PROTOCOL];
    (r.app.set.pin, r.app.set.pin_len, r.app.set.pin_mode) = (2468, 4, 1);
    // The cable has never used its link: Bluetooth takes the session at the first frame boundary.
    assert_eq!(r.ask(Port::Bt, msg::HELLO, &hello), 0);
    assert_eq!(r.ask(Port::Bt, msg::AUTH, b"2468"), 0, "Bluetooth's PIN");
    assert_eq!(r.ask(Port::Bt, msg::SUBSCRIBE, &[ferrite_core::link::event::SUB_LOG, 5]), 0);
    assert_eq!(r.ask(Port::Bt, msg::BEGIN, &4u16.to_le_bytes()), 0);
    assert_eq!(r.p.progress(), Some(0));
    // A cable HELLO preempts: the session starts over as the cable's and the old write session ends.
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &hello), 0);
    assert_eq!(r.p.progress(), None, "the old write session ended with the port switch");
    assert!(!matches!(r.app.screen(), Screen::Link(_)), "its progress screen closed");
    // While the cable's link is active, Bluetooth's frames are dropped: no answer, no terminal, no session change.
    let to = r.send(Port::Bt, &frame(msg::INFO, 7, &[]));
    assert!(to.iter().all(|&t| t == To::Drop), "dropped: {to:?}");
    assert!(r.bt.0.is_empty(), "no answer on Bluetooth");
    assert_eq!(r.p.owner(), Port::Cable, "the terminal stays the cable's");
    assert!(!r.p.term.on(), "Bluetooth Link bytes do not open the terminal");
    assert_eq!(r.ask(Port::Cable, msg::INFO, &[]), 0, "the cable's session is usable at once");
    // Once the cable's link is quiet past ACTIVE_MS, Bluetooth takes over again and starts at the PIN anew.
    r.now += crate::link::ACTIVE_MS + 10;
    r.poll();
    let (s, a) = r.ask_full(Port::Bt, msg::HELLO, &hello);
    assert_eq!(s, 0);
    assert_eq!(a[2], 0, "PIN lock: AUTH first again (the old PIN ended with the session)");
}

/// While the cable's link is active, Bluetooth's Link bytes are dropped even if a Bluetooth terminal is open:
/// they neither move the terminal nor pollute it.
#[test]
fn bluetooth_link_bytes_do_not_touch_its_terminal() {
    let mut r = Rig::new();
    let hello = [ferrite_core::link::PROTOCOL];
    r.send(Port::Bt, b"\r");
    assert_eq!(r.p.owner(), Port::Bt);
    assert!(r.p.term.on());
    r.bt.0.clear();
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &hello), 0);
    assert_eq!(r.p.owner(), Port::Bt, "the cable's link leaves the Bluetooth terminal");
    assert!(r.p.term.on());
    r.bt.0.clear();
    let to = r.send(Port::Bt, &frame(msg::INFO, 9, &[]));
    assert!(to.iter().all(|&t| t == To::Drop), "dropped: {to:?}");
    assert_eq!(r.p.owner(), Port::Bt);
    assert!(r.p.term.on() && r.bt.0.is_empty(), "nothing reached the terminal");
}

/// Bluetooth takes the session only at a frame boundary: after the cable's link has gone quiet, a lone non-zero
/// Link byte is dropped (not fed as the start of a new session), and the next frame's leading 0x00 hands over.
#[test]
fn bluetooth_takes_over_only_at_a_frame_boundary() {
    let mut r = Rig::new();
    let hello = [ferrite_core::link::PROTOCOL];
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &hello), 0);
    // While the cable is still active, Bluetooth's leading 0x00 is dropped but marks Bluetooth's link activity.
    r.now += 1_000;
    assert_eq!(r.send(Port::Bt, &[0x00]), [To::Drop]);
    // Let the cable's link expire while Bluetooth's later activity is still inside ACTIVE_MS.
    r.now = r.now.wrapping_add(9_000);
    r.poll();
    let to = r.send(Port::Bt, &[0x41]);
    assert_eq!(to, [To::Drop], "not a frame boundary: no takeover");
    assert!(!r.p.term.on() && r.p.owner() == Port::Cable, "not a terminal byte either");
    let to = r.send(Port::Bt, &frame(msg::INFO, 3, &[]));
    assert!(to.iter().all(|&t| t == To::Link), "the leading 0x00 handed the session over: {to:?}");
    assert!(!r.bt.0.is_empty(), "answered on Bluetooth after the handover");
}

/// One link session: a write session belongs to the port that holds the link; the other port's frames are
/// dropped while it does (no second session to answer `busy`), and a handover after the cable's link is quiet
/// starts the session over.
#[test]
fn link_write_session_resets_when_bluetooth_takes_over() {
    let mut r = Rig::new();
    let hello = [ferrite_core::link::PROTOCOL];
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &hello), 0);
    assert_eq!(r.ask(Port::Cable, msg::BEGIN, &1u16.to_le_bytes()), 0);
    assert_eq!(r.p.progress(), Some(0));
    let to = r.send(Port::Bt, &frame(msg::BEGIN, 1, &1u16.to_le_bytes()));
    assert!(to.iter().all(|&t| t == To::Drop), "dropped while the cable's session holds the link: {to:?}");
    assert_eq!(r.p.progress(), Some(0), "the cable's session is untouched");
    r.now += crate::link::ACTIVE_MS + 10;
    r.poll();
    assert_eq!(r.p.progress(), None, "the old write session ended");
    assert_eq!(r.ask(Port::Bt, msg::BEGIN, &1u16.to_le_bytes()), 0, "Bluetooth's own write session");
    assert_eq!(r.p.progress(), Some(0));
}

/// LINK-20.5, LINK-20.6: the shared session keys remotely. While the cable holds the link, Bluetooth's KEY frames
/// are dropped (neither key nor keepalive counts); a handover ends the old port's remote transmission as the
/// session closes (LINK-20.5), and KEY off on the port that owns the session unkeys.
#[test]
fn one_remote_keyer() {
    use ferrite_core::link::{key, Ptt};
    let mut r = Rig::new();
    r.app.radio.tx_built = true;
    r.app.set_region(Some(ferrite_core::txplan::Region::Us), false);
    while r.app.pop_cmd().is_some() {}
    let ptt = |p: Ptt| {
        let mut b = [0u8; 3];
        let n = p.encode(&mut b);
        b[..n].to_vec()
    };
    assert_eq!(r.ask(Port::Cable, msg::KEY, &ptt(Ptt::On(key::ACTIVE))), 0);
    assert!(r.app.remote_keyed());
    // Bluetooth's KEY frames are dropped while the cable's link is active: neither a second keyer nor an unkey.
    let to = r.send(Port::Bt, &frame(msg::KEY, 1, &ptt(Ptt::On(key::ACTIVE))));
    assert!(to.iter().all(|&t| t == To::Drop));
    let to = r.send(Port::Bt, &frame(msg::KEY, 2, &ptt(Ptt::Alive)));
    assert!(to.iter().all(|&t| t == To::Drop));
    assert!(r.app.remote_keyed(), "Bluetooth's dropped frames didn't touch the keyer");
    assert_eq!(r.ask(Port::Cable, msg::KEY, &ptt(Ptt::Alive)), 0, "the keyer's own keepalive");
    // Bluetooth's connection ending alone changes nothing (the session is still the cable's).
    r.app.set.bt = false;
    r.poll();
    r.app.set.bt = true;
    assert!(r.app.remote_keyed(), "not Bluetooth's to end");
    // Keepalives are the session's: Bluetooth's dropped ones don't hold it past 2 s.
    for _ in 0..25 {
        r.now += 100;
        let to = r.send(Port::Bt, &frame(msg::KEY, 3, &ptt(Ptt::Alive)));
        assert!(to.iter().all(|&t| t == To::Drop));
        r.app.tick(r.now, &LiveAll::default(), &r.st);
    }
    assert!(!r.app.remote_keyed(), "the keyer's keepalives stopped: unkeyed");
    // A new cable key; when Bluetooth takes the session over at a frame boundary, the old port's transmission ends.
    assert_eq!(r.ask(Port::Cable, msg::KEY, &ptt(Ptt::On(key::ACTIVE))), 0);
    r.now += crate::link::ACTIVE_MS + 10;
    r.poll();
    assert_eq!(r.ask(Port::Bt, msg::KEY, &ptt(Ptt::Off)), 0, "Bluetooth's session takes over and stops it");
    assert!(!r.app.remote_keyed(), "the cable's transmission ended with the handover");
    // Bluetooth can key and unkey on its own session.
    assert_eq!(r.ask(Port::Bt, msg::KEY, &ptt(Ptt::On(key::ACTIVE))), 0);
    assert!(r.app.remote_keyed());
    assert_eq!(r.ask(Port::Bt, msg::KEY, &ptt(Ptt::Off)), 0);
    assert!(!r.app.remote_keyed(), "stopping is always allowed");
}

/// PWR-26.2: the link is live (the MCU at the build's speed) for 5 s after a terminal byte on the cable or from a
/// connected Bluetooth device, and for link::ACTIVE_MS after a link frame; never without either.
#[test]
fn live_for_the_clock() {
    let mut r = Rig::new();
    assert!(!r.p.live(&r.app, r.now), "nothing yet");
    r.send(Port::Cable, b"\x1b");
    assert!(r.p.live(&r.app, r.now), "a cable byte");
    r.now += 5_000;
    assert!(!r.p.live(&r.app, r.now), "5 s later");
    r.send(Port::Bt, b"\r");
    assert!(r.p.live(&r.app, r.now), "a Bluetooth byte");
    r.app.set.bt = false;
    assert!(!r.p.live(&r.app, r.now), "Bluetooth off");
    r.app.set.bt = true;
    r.now += 6_000;
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &[]), Status::Ok as u8);
    r.now += 6_000;
    assert!(r.p.live(&r.app, r.now), "a link frame 6 s ago: the session still active");
    r.now += crate::link::ACTIVE_MS;
    assert!(!r.p.live(&r.app, r.now), "the session over");
}

/// A PC's side of LINK-51: its windows and counts, its requests coded, the radio's frames decoded.
#[cfg(feature = "lz")]
struct Pc {
    up: ferrite_core::linkz::LzEnc<{ ferrite_core::linkz::UP }>,
    down: ferrite_core::linkz::LzDec<{ ferrite_core::linkz::DOWN }>,
    up_n: u8,
    down_n: u8,
}

#[cfg(feature = "lz")]
impl Pc {
    fn new() -> Self {
        Pc { up: ferrite_core::linkz::LzEnc::new(), down: ferrite_core::linkz::LzDec::new(), up_n: 0, down_n: 0 }
    }

    /// A request's wire bytes (coded when shorter).
    fn request(&mut self, ty: u8, seq: u8, payload: &[u8]) -> Vec<u8> {
        let mut c = [0u8; 300];
        let k = self.up.encode(payload, &mut c[2..]);
        (c[0], c[1]) = (ty, self.up_n);
        self.up_n = self.up_n.wrapping_add(1);
        let mut w = [0u8; MAX_WIRE];
        let n = match k.filter(|&k| k + 2 < payload.len()) {
            Some(k) => wire::build(link::z::Z, seq, &c[..k + 2], &mut w).unwrap(),
            None => wire::build(ty, seq, payload, &mut w).unwrap(),
        };
        let mut f = std::vec![0u8];
        f.extend_from_slice(&w[..n]);
        f
    }

    /// The radio's frames in `bytes`: (type, payload) each, decoded; None for a count that doesn't match.
    fn frames(&mut self, bytes: &mut [u8]) -> Vec<Option<(u8, Vec<u8>, bool)>> {
        let mut out = Vec::new();
        for raw in bytes.split_mut(|&b| b == 0).filter(|f| !f.is_empty()) {
            let f = wire::parse(raw).unwrap();
            if f.ty & 0x7F == link::z::Z {
                let mut b = [0u8; 300];
                let ok = f.payload[1] == self.down_n;
                let k = self.down.decode(&f.payload[2..], &mut b).unwrap();
                self.down_n = self.down_n.wrapping_add(1);
                out.push(ok.then(|| (f.payload[0], b[..k].to_vec(), true)));
            } else {
                self.down.seen(f.payload);
                self.down_n = self.down_n.wrapping_add(1);
                out.push(Some((f.ty, f.payload.to_vec(), false)));
            }
        }
        out
    }
}

/// LINK-51: a `HELLO` asking for compression gets it while the one block is free (the caps byte says so), and from
/// its answer on the session's frames go coded both ways when shorter, each window and count in step (plain frames
/// too); a frame with the wrong count is dropped, and a new `HELLO` starts both ends over. A handover to the other
/// port releases and resets the block. LINK-41.2: a `WRITE_MANY` record of length 0 deletes the channel.
#[cfg(feature = "lz")]
#[test]
/// (The caps byte is the seventh from last: the two layout bytes, LINK-62, and the lists generation, LINK-71, end the
/// answer.)
fn compression_first_come_first_served() {
    use ferrite_core::link::caps;
    let mut r = Rig::new();
    let mut hello = std::vec![wire::PROTOCOL, 1, 0, 0, 0, 0, 0, 0, 0];
    hello.extend_from_slice(b"test");
    let (s, a) = r.ask_full(Port::Cable, msg::HELLO, &hello);
    assert_eq!(s, 0);
    assert!(a.iter().rev().nth(6).is_some_and(|c| c & caps::LZ != 0), "granted: {a:?}");
    // the cable's session, compressed
    let mut pc = Pc::new();
    let mut got = Vec::new();
    for k in 0..4u8 {
        let req = pc.request(msg::UI, 10 + k, &[0]);
        r.send(Port::Cable, &req);
        let mut out = core::mem::take(&mut r.cable.0);
        got.extend(pc.frames(&mut out));
    }
    assert!(got.iter().all(|g| g.is_some()), "every count in step");
    assert!(got.iter().flatten().any(|g| g.2), "some answers coded");
    let plain: Vec<_> = got.iter().flatten().map(|g| g.1.clone()).collect();
    assert!(plain.windows(2).all(|w| w[0] == w[1]), "the same readback each time, decoded");
    // a coded request: channels written and deleted in one WRITE_MANY each
    let base = r.st.free_num(700).unwrap();
    let mut body = std::vec![what::CHANNEL];
    for k in 0..4u16 {
        let rec = crate::link::tests::chan_rec(base + k, 43_500_000, b"ZIP");
        body.extend_from_slice(&(base + k).to_le_bytes());
        body.push(rec.len() as u8);
        body.extend_from_slice(&rec);
    }
    let req = pc.request(msg::WRITE_MANY, 20, &body);
    assert_eq!(wire::parse(&mut req[1..req.len() - 1].to_vec()).unwrap().ty, link::z::Z, "the write went coded");
    r.send(Port::Cable, &req);
    let mut out = core::mem::take(&mut r.cable.0);
    let a = pc.frames(&mut out);
    assert_eq!(a[0].as_ref().map(|g| (g.0, g.1.clone())), Some((msg::WRITE_MANY | wire::ANSWER, std::vec![0, 4])));
    assert!(r.st.get(base + 3).is_some());
    let mut del = std::vec![what::CHANNEL];
    for k in 0..4u16 {
        del.extend_from_slice(&(base + k).to_le_bytes());
        del.push(0);
    }
    r.send(Port::Cable, &pc.request(msg::WRITE_MANY, 21, &del));
    let mut out = core::mem::take(&mut r.cable.0);
    assert!(pc.frames(&mut out)[0].as_ref().is_some_and(|g| g.1 == [0, 4]));
    assert!((0..4).all(|k| r.st.get(base + k).is_none()), "LINK-41.2: deleted in one request");
    // a frame lost on the way: the next coded one's count doesn't match and it is dropped (no answer); plain frames
    // carry no count, so the next coded frame is where it shows
    pc.up_n = pc.up_n.wrapping_add(1);
    let req = pc.request(msg::WRITE_MANY, 22, &body);
    assert_eq!(wire::parse(&mut req[1..req.len() - 1].to_vec()).unwrap().ty, link::z::Z);
    r.send(Port::Cable, &req);
    assert!(r.cable.0.is_empty(), "dropped");
    // a new HELLO starts both over
    let (s, a) = r.ask_full(Port::Cable, msg::HELLO, &hello);
    assert!(s == 0 && a.iter().rev().nth(6).is_some_and(|c| c & caps::LZ != 0));
    let mut pc = Pc::new();
    r.send(Port::Cable, &pc.request(msg::INFO, 23, &[]));
    let mut out = core::mem::take(&mut r.cable.0);
    assert!(pc.frames(&mut out)[0].is_some(), "in step again");
    // A HELLO not asking ends the cable's compression and gives the block back.
    hello[1] = 0;
    let (_, a) = r.ask_full(Port::Cable, msg::HELLO, &hello);
    assert!(a.iter().rev().nth(6).is_some_and(|c| c & caps::LZ == 0));
    r.poll();
    // Once the cable's link is quiet past ACTIVE_MS, Bluetooth takes over and gets the block fresh.
    r.now += crate::link::ACTIVE_MS + 10;
    r.poll();
    hello[1] = 1;
    let (s, b) = r.ask_full(Port::Bt, msg::HELLO, &hello);
    assert!(s == 0 && b.iter().rev().nth(6).is_some_and(|c| c & caps::LZ != 0), "Bluetooth gets it now: {b:?}");
    let mut btpc = Pc::new();
    let mut got = Vec::new();
    for k in 0..2u8 {
        let req = btpc.request(msg::UI, 40 + k, &[0]);
        r.send(Port::Bt, &req);
        let mut out = core::mem::take(&mut r.bt.0);
        got.extend(btpc.frames(&mut out));
    }
    assert!(got.iter().all(|g| g.is_some()), "every count in step after the handover");
    assert!(got.iter().flatten().any(|g| g.2), "Bluetooth compresses on the fresh block");
    // A cable HELLO preempts: the block is released/reset and granted to the cable's fresh session.
    let (s, a) = r.ask_full(Port::Cable, msg::HELLO, &hello);
    assert!(s == 0 && a.iter().rev().nth(6).is_some_and(|c| c & caps::LZ != 0), "the cable takes the block back: {a:?}");
    let mut cablepc = Pc::new();
    r.send(Port::Cable, &cablepc.request(msg::UI, 50, &[0]));
    let mut out = core::mem::take(&mut r.cable.0);
    let got = cablepc.frames(&mut out);
    assert!(got.iter().all(|g| g.is_some()), "in step again after preemption: {got:?}");
}

/// LINK-51 builds without compression (`lz` off): a `HELLO` asking for it never gets `caps::LZ` or enters
/// compression, a `Z` frame is just an unknown type, and TIME_SYNC, TIME_SET, the old CLOCK setting and ordinary
/// reads and writes all answer plain.
#[cfg(not(feature = "lz"))]
#[test]
fn no_lz_keeps_link_plain_and_time_and_records_working() {
    use ferrite_core::link::caps;
    use ferrite_core::link::time::{self, SetAnswer, SetRequest};
    let mut r = Rig::new();
    // A HELLO asking for compression (bit 0 of the first reserved byte) is not granted.
    let mut hello = std::vec![wire::PROTOCOL, 1, 0, 0, 0, 0, 0, 0, 0];
    hello.extend_from_slice(b"test");
    let (s, a) = r.ask_full(Port::Cable, msg::HELLO, &hello);
    assert_eq!(s, 0);
    assert!(a.iter().rev().nth(6).is_some_and(|c| c & caps::LZ == 0), "not granted: {a:?}");
    assert!(!r.p.link.lz, "the session stays plain");

    // A Z frame is an unknown type: the session stays plain and answers it as such.
    let (s, _) = r.ask_full(Port::Cable, link::z::Z, &[msg::INFO, 0]);
    assert_eq!(s, Status::UnknownType as u8);
    assert!(!r.p.link.lz);

    // FR-2: TIME_SYNC answers the historical ticks plainly.
    let (s, ans) = r.ask_full(Port::Cable, msg::TIME_SYNC, &[]);
    assert_eq!(s, 0);
    let a = time::SyncAnswer::decode(&ans).unwrap();
    assert!(!a.clock_valid && a.t2_tick < a.t3_tick);

    // FR-4: TIME_SET applies the manual time.
    let target = 1_793_700_000_123u64;
    let req = SetRequest::Absolute(target).encode();
    let (s, ans) = r.ask_full(Port::Cable, msg::TIME_SET, &req);
    assert_eq!(s, 0);
    assert_eq!(time::SetAnswer::decode(&ans).unwrap(), SetAnswer { utc_ms: target, source: 2, gps_age_ms: None });
    assert_eq!((r.app.clock_owner(), r.app.clock_source()), (ferrite_core::utc::ClockOwner::ManualOverride, 2));

    // LINK-65: the old 4-byte CLOCK setting reads back the real state and still sets the time.
    let old = 1_793_800_000u32;
    let (s, ans) = r.ask_full(Port::Cable, msg::CLOCK, &old.to_le_bytes());
    assert_eq!(s, 0);
    assert_eq!(ans.len(), 5);
    assert_eq!(u32::from_le_bytes([ans[0], ans[1], ans[2], ans[3]]), old);
    assert_eq!(ans[4], 2, "manual source");

    // Ordinary reads and writes stay plain and answer.
    let (s, rec) = r.ask_full(Port::Cable, msg::READ, &[what::SETTINGS, 0, 0, 0, 0, 200]);
    assert_eq!(s, 0);
    assert!(rec.len() >= 2 && rec.len() <= crate::link::RECORD_MAX);
    let base = r.st.free_num(700).unwrap();
    let rec = crate::link::tests::chan_rec(base, 43_500_000, b"PLAIN");
    let mut body = std::vec![what::CHANNEL];
    body.extend_from_slice(&base.to_le_bytes());
    body.push(rec.len() as u8);
    body.extend_from_slice(&rec);
    let (s, rest) = r.ask_full(Port::Cable, msg::WRITE_MANY, &body);
    assert_eq!((s, rest.as_slice()), (0, &[1u8][..]));
    assert!(r.st.get(base).is_some());
    let (s, _) = r.ask_full(Port::Cable, msg::READ_MANY, &[what::CHANNEL, (base & 0xff) as u8, (base >> 8) as u8, 1, 0]);
    assert_eq!(s, 0);

    // Once the cable's link is quiet, Bluetooth takes over and its HELLO asking compression is not granted either.
    r.now += link::ACTIVE_MS + 10;
    r.poll();
    let (_, b) = r.ask_full(Port::Bt, msg::HELLO, &hello);
    assert!(b.iter().rev().nth(6).is_some_and(|c| c & caps::LZ == 0), "not granted on Bluetooth");
    assert!(!r.p.link.lz);
}

/// LINK-13.4, LINK-13.5: receive audio to the PC: the cable only, never on by itself; while the cable's session
/// listens, a block goes out with the slot heard while a squelch is open, else a keep-alive each second; a new
/// `HELLO`, the session going quiet, or a handover to Bluetooth stops it.
#[test]
fn receive_audio_cable_only_and_opt_in() {
    use ferrite_core::rxaudio::{self, Block, NO_SLOT, SQ_OPEN};
    let mut r = Rig::new();
    // Bluetooth cannot carry receive audio (its session refuses it).
    assert_eq!(r.ask(Port::Bt, msg::HELLO, &[wire::PROTOCOL, 0]), 0);
    assert_eq!(r.p.audio_wanted(r.now), 0, "Bluetooth's session does not listen");
    assert_eq!(r.ask(Port::Bt, msg::AUDIO, &[1]), Status::Refused as u8, "Bluetooth can't carry it");
    // The cable takes the link; audio is the cable's, off until asked.
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &[wire::PROTOCOL, 0]), 0);
    assert_eq!(r.p.audio_wanted(r.now), 0, "off until asked");
    let (s, rest) = r.ask_full(Port::Cable, msg::AUDIO, &[1]);
    assert_eq!((s, rest), (0, std::vec![0xE0, 0x2E, 192, 0]), "12000 Hz, 192 samples a block (decision 330)");
    assert_eq!(r.p.audio_wanted(r.now), 1);
    let blk: Block = core::array::from_fn(|i| i as u8);
    let frames = |o: &mut Out| -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        for raw in core::mem::take(&mut o.0).split(|&b| b == 0).filter(|f| !f.is_empty()) {
            let mut raw = raw.to_vec();
            let f = wire::parse(&mut raw).unwrap();
            assert_eq!(f.ty, msg::AUDIO_DATA);
            v.push(f.payload.to_vec());
        }
        v
    };
    let mut live = LiveAll::default();
    r.p.audio(&blk, &live, r.now + 2000, &mut r.cable); // nothing heard: a keep-alive (the last went long ago)
    r.p.audio(&blk, &live, r.now + 2100, &mut r.cable); // and not again within the second
    let k = frames(&mut r.cable);
    assert_eq!(k.len(), 1);
    assert_eq!(rxaudio::get(&k[0]).map(|(_, slot, fl, codes)| (slot, fl, codes.len())), Some((NO_SLOT, 0, 0)));
    live.slots[1].squelch_open = true;
    r.p.audio(&blk, &live, r.now + 2132, &mut r.cable);
    let b = frames(&mut r.cable);
    let (seq, slot, fl, codes) = rxaudio::get(&b[0]).unwrap();
    assert_eq!((seq, slot, fl, codes), (1, 1, SQ_OPEN, &blk[..]), "the block, slot B heard");
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &[wire::PROTOCOL, 0]), 0);
    assert_eq!(r.p.audio_wanted(r.now), 0, "a HELLO ends it");
    assert_eq!(r.ask(Port::Cable, msg::AUDIO, &[1]), 0);
    assert_eq!(r.p.audio_wanted(r.now + link::ACTIVE_MS + 10), 0, "a quiet session ends it");
    // Audio ends when Bluetooth takes the session over: it belongs to the cable's session only.
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &[wire::PROTOCOL, 0]), 0);
    assert_eq!(r.ask(Port::Cable, msg::AUDIO, &[1]), 0);
    assert!(r.p.listening());
    r.now += link::ACTIVE_MS + 10;
    r.poll();
    assert_eq!(r.ask(Port::Bt, msg::HELLO, &[wire::PROTOCOL, 0]), 0);
    assert!(!r.p.listening() && r.p.audio_wanted(r.now) == 0, "audio is the cable's only");
}

/// LINK-13.9: the raw stream (`AUDIO` 2, 12 kHz; 3, 16 kHz) is a bench build's only: a user build refuses it and
/// keeps not listening; a bench build answers its rate and block and listens in that mode, which the µ-law path
/// ([`Ports::audio`]) leaves to the DSP task.
#[test]
fn raw_audio_bench_only() {
    use ferrite_core::rawaudio::{BLOCK, MODE_12K, MODE_16K};
    let mut r = Rig::new();
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &[wire::PROTOCOL, 0]), 0);
    for (m, hz) in [(MODE_12K, 12_000u16), (MODE_16K, 16_000)] {
        let (s, rest) = r.ask_full(Port::Cable, msg::AUDIO, &[m]);
        if cfg!(feature = "bench") {
            let mut want = hz.to_le_bytes().to_vec();
            want.extend_from_slice(&(BLOCK as u16).to_le_bytes());
            assert_eq!((s, rest), (0, want));
            assert_eq!(r.p.audio_wanted(r.now), m);
            r.p.audio(&[0; ferrite_core::rxaudio::BLOCK], &LiveAll::default(), r.now + 2000, &mut r.cable);
            assert!(r.cable.0.is_empty(), "no µ-law keep-alive in a raw mode");
        } else {
            assert_eq!(s, Status::Refused as u8);
            assert_eq!(r.p.audio_wanted(r.now), 0);
        }
    }
    assert_eq!(r.ask(Port::Cable, msg::AUDIO, &[4]), Status::BadArg as u8);
}

impl Rig {
    /// One link request from `port`: the answer's status and the rest, from among whatever else the port sent
    /// meanwhile (events, a terminal's redraw).
    fn ask_any(&mut self, port: Port, ty: u8, payload: &[u8]) -> (u8, Vec<u8>) {
        let mut w = [0u8; MAX_WIRE];
        let n = wire::build(ty, 9, payload, &mut w).unwrap();
        let mut f = std::vec![0u8];
        f.extend_from_slice(&w[..n]);
        self.send(port, &f);
        let out = if port == Port::Bt { &mut self.bt } else { &mut self.cable };
        let all = core::mem::take(&mut out.0);
        for raw in all.split(|&b| b == 0).filter(|f| !f.is_empty()) {
            let mut raw = raw.to_vec();
            if let Ok(f) = wire::parse(&mut raw) {
                if f.ty == ty | wire::ANSWER {
                    return (f.payload[0], f.payload[1..].to_vec());
                }
            }
        }
        panic!("no answer to {ty} on {port:?}: {:?}", &all[all.len().saturating_sub(60)..]);
    }
}

/// LINK-13.4: a block with no room in the cable's ring is dropped and counted; `listening` says the cable's
/// session asked.
#[test]
fn receive_audio_without_room_is_counted() {
    struct Full;
    impl Sink for Full {
        fn room(&self) -> usize {
            0
        }
        fn put(&mut self, _: &[u8]) {
            panic!("no room: nothing put");
        }
    }
    let mut r = Rig::new();
    assert!(!r.p.listening());
    assert_eq!(r.ask(Port::Cable, msg::AUDIO, &[1]), 0);
    assert!(r.p.listening());
    let mut live = LiveAll::default();
    live.slots[0].squelch_open = true;
    let blk = [0u8; ferrite_core::rxaudio::BLOCK];
    assert_eq!(r.p.audio_noroom(), 0);
    r.p.audio(&blk, &live, r.now, &mut Full);
    r.p.audio(&blk, &live, r.now + 32, &mut Full);
    assert_eq!(r.p.audio_noroom(), 2);
}

/// TERM-21, LINK-34: one debug request in flight at a time, from the terminal or either session's `CMD`; its
/// answer goes back to whoever asked.
#[cfg(feature = "line-cmds")]
#[test]
fn debug_requests_one_at_a_time() {
    use ferrite_core::msg::{DebugAns, DebugReq, GGA_MAX};
    let gga = || {
        let mut data = [0u8; GGA_MAX];
        let g = b"$GPGGA,1,4525.2950,N,07541.8600,W,1,09,0.9,71.2,M,-34.0,M,,*00";
        data[..g.len()].copy_from_slice(g);
        DebugAns::Gga { data, n: g.len() as u8, age_s: 4 }
    };
    let mut r = Rig::new();
    r.send(Port::Cable, b"\r\r:gps\r");
    assert_eq!(r.p.debug_req(), Some(DebugReq::Gga), "the terminal's");
    assert_eq!(r.p.debug_req(), None, "one in flight");
    r.cable.0.clear();
    r.p.debug_answer(gga());
    for _ in 0..4 {
        r.poll();
    }
    assert!(std::string::String::from_utf8_lossy(&r.cable.0).contains("GGA, 4 s ago"), "to the terminal");
    r.p.debug_answer(gga()); // nobody asking: dropped
    r.send(Port::Cable, b"\r\x03"); // the terminal closes
    assert_eq!(r.ask_any(Port::Bt, msg::CMD, b"gps").0, 0);
    assert_eq!(r.p.debug_req(), Some(DebugReq::Gga), "Bluetooth's session's");
    r.p.debug_answer(gga());
    let (_, a) = r.ask_any(Port::Bt, msg::MORE, &[]);
    assert!(std::string::String::from_utf8_lossy(&a).contains("GGA, 4 s ago"));
    r.now += 3000;
    r.cable.0.clear(); // the closed terminal's last words
    assert_eq!(r.ask_any(Port::Cable, msg::CMD, b"gps").0, 0);
    assert_eq!(r.p.debug_req(), Some(DebugReq::Gga), "the cable's session's");
}

/// LINK-24, BACKUP-7, LINK-9, LINK-15.1: what the ports hand the caller: a reboot asked on the session (once), the
/// cable's HELLOs, a write session's progress.
#[test]
fn reboot_hellos_and_progress() {
    let mut r = Rig::new();
    assert!(!r.p.take_reboot());
    assert_eq!(r.ask(Port::Bt, msg::REBOOT, &[]), 0);
    assert!(r.p.take_reboot());
    assert!(!r.p.take_reboot(), "once");
    assert_eq!(r.p.take_restore(), None);
    let h = r.p.hellos();
    let hb = r.p.bt_hellos();
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &[wire::PROTOCOL, 0]), 0);
    assert_eq!(r.p.hellos(), h + 1);
    assert_eq!(r.p.bt_hellos(), hb, "the cable's HELLO is not Bluetooth's");
    assert_eq!(r.p.progress(), None);
    assert_eq!(r.ask(Port::Cable, msg::BEGIN, &4u16.to_le_bytes()), 0);
    assert_eq!(r.p.progress(), Some(0));
}

/// LINK-11, LINK-25.1: the cable's `BAUD` stays within the rate its UART reaches; Bluetooth's fast flag and its
/// module rates apply when Bluetooth owns the session; the cable's own `max_baud` comes back with the cable.
#[test]
fn cable_baud_within_the_uart() {
    let mut r = Rig::new();
    r.p.set_cable_max_baud(230_400);
    r.p.set_bt_fast(true);
    assert!(!r.p.link.fast, "the cable's session is not Bluetooth's fast rate");
    assert_eq!(r.ask(Port::Cable, msg::BAUD, &460_800u32.to_le_bytes()), Status::Refused as u8);
    assert_eq!(r.ask(Port::Cable, msg::BAUD, &230_400u32.to_le_bytes()), 0);
    assert_eq!((r.p.take_bt_baud(), r.p.take_baud()), (None, Some(230_400)), "the cable's rate only");
    // Bluetooth takes over after the cable's link is quiet: its fast flag and module-rate rules apply.
    r.now += crate::link::ACTIVE_MS + 10;
    r.poll();
    assert_eq!(r.ask(Port::Bt, msg::BAUD, &230_400u32.to_le_bytes()), Status::Refused as u8, "module rates only");
    assert!(r.p.link.fast, "Bluetooth's unlocked rate applied on takeover");
    assert_eq!(r.ask(Port::Bt, msg::BAUD, &115_200u32.to_le_bytes()), 0);
    assert_eq!((r.p.take_baud(), r.p.take_bt_baud()), (None, Some(115_200)), "Bluetooth's rate only");
    // The cable preempts with its own max_baud back and plain.
    assert_eq!(r.ask(Port::Cable, msg::BAUD, &230_400u32.to_le_bytes()), 0);
    assert!(!r.p.link.fast, "the cable session is plain again");
    assert_eq!(r.p.take_baud(), Some(230_400));
}

/// LINK-11, LINK-15.1: `HELLO` counts and agreed rates are per port; a handover never carries one port's count to
/// the other, and Bluetooth going quiet hands the session back to the cable with its rates cleared.
#[test]
fn hellos_and_baud_are_per_port() {
    let hello = [wire::PROTOCOL];
    let mut r = Rig::new();
    let (h, hb) = (r.p.hellos(), r.p.bt_hellos());
    assert_eq!(r.ask(Port::Bt, msg::HELLO, &hello), 0);
    assert_eq!(r.ask(Port::Bt, msg::BAUD, &9_600u32.to_le_bytes()), 0);
    assert_eq!((r.p.hellos(), r.p.bt_hellos()), (h, hb + 1), "Bluetooth's HELLO is Bluetooth's");
    assert_eq!((r.p.take_baud(), r.p.take_bt_baud()), (None, Some(9_600)), "Bluetooth's BAUD is Bluetooth's");
    assert_eq!(r.ask(Port::Cable, msg::HELLO, &hello), 0);
    assert_eq!((r.p.hellos(), r.p.bt_hellos()), (h + 1, hb + 1), "the cable's HELLO is the cable's");
    assert_eq!(r.ask(Port::Cable, msg::BAUD, &115_200u32.to_le_bytes()), 0);
    assert_eq!((r.p.take_bt_baud(), r.p.take_baud()), (None, Some(115_200)));
    // Hand back to Bluetooth; a rate agreed but not taken ends with the session.
    r.now += crate::link::ACTIVE_MS + 10;
    r.poll();
    assert_eq!(r.ask(Port::Bt, msg::HELLO, &hello), 0);
    assert_eq!((r.p.hellos(), r.p.bt_hellos()), (h + 1, hb + 2));
    assert_eq!(r.ask(Port::Bt, msg::BAUD, &9_600u32.to_le_bytes()), 0);
    r.now += BT_IDLE_MS;
    r.poll();
    assert_eq!((r.p.take_baud(), r.p.take_bt_baud()), (None, None), "the old Bluetooth rate is gone");
}

/// TERM-4, TERM-13: a whole frame waiting for its answer holds its port (and only its port) until a poll answers.
#[test]
fn a_waiting_frame_holds_its_port() {
    let mut r = Rig::new();
    assert!(r.p.ready() && !r.p.busy());
    let mut w = [0u8; MAX_WIRE];
    let n = wire::build(msg::INFO, 1, &[], &mut w).unwrap();
    for &b in [&[0u8][..], &w[..n]].concat().iter() {
        let t = r.p.route(&r.app, Port::Bt, b, r.now);
        let frame_t2 = if b == 0 { Some(r.tick) } else { None };
        r.p.feed(&mut r.app, &r.st, &Default::default(), &Default::default(), t, b, r.now, frame_t2);
    }
    assert!(!r.p.ready_for(Port::Bt));
    assert!(r.p.ready_for(Port::Cable));
    assert!(!r.p.ready() && r.p.busy());
    r.poll();
    assert!(r.p.ready_for(Port::Bt) && r.p.ready());
}

/// TERM-2, KISS-6: KISS on the cable (0 5 8 on Cable; 0 9 2 3 has no KISS since decision 386): every cable byte is
/// KISS's, none the terminal's.
#[test]
fn cable_port_kiss_drops_to_kiss() {
    let mut r = Rig::new();
    r.app.set.kiss_port = 1;
    assert_eq!(r.send(Port::Cable, b"\r:"), [To::Kiss; 2]);
    assert!(!r.p.term.on());
}

/// LINK-47, LINK-48 retired: a SUBSCRIBE asking for the UI event stream is refused with UnknownType (2) on either
/// port, while plain subscriptions (no bit 4) are accepted and answered `[mask, 1]` as ever; a refused renew leaves
/// the subscription alone.
#[test]
fn ui_event_subscriptions_are_refused() {
    use ferrite_core::link::event as ev;
    let mut r = Rig::new();
    assert_eq!(r.ask_any(Port::Cable, msg::SUBSCRIBE, &[ev::SUB_UI, 5]).0, Status::UnknownType as u8);
    assert_eq!(r.ask_any(Port::Cable, msg::SUBSCRIBE, &[ev::SUB_UI | ev::SUB_LOG, 5]).0, Status::UnknownType as u8);
    // Bluetooth's turn once the cable's link is quiet.
    r.now += link::ACTIVE_MS + 10;
    r.poll();
    assert_eq!(r.ask_any(Port::Bt, msg::SUBSCRIBE, &[ev::SUB_UI, 5]).0, Status::UnknownType as u8);
    assert_eq!(r.ask_any(Port::Bt, msg::SUBSCRIBE, &[ev::SUB_UI | ev::SUB_LOG, 5]).0, Status::UnknownType as u8);
    for _ in 0..5 {
        r.poll();
    }
    let (s, a) = r.ask_any(Port::Bt, msg::SUBSCRIBE, &[ev::SUB_LOG, 5]);
    assert_eq!((s, a), (0, std::vec![ev::SUB_LOG, ev::DICT_VERSION]));
    let (s, a) = r.ask_any(Port::Bt, msg::SUBSCRIBE, &[ev::SUB_UI | ev::SUB_LOG, 5, ev::RENEW]);
    assert_eq!((s, a), (Status::UnknownType as u8, std::vec![]));
    let (s, a) = r.ask_any(Port::Bt, msg::SUBSCRIBE, &[ev::SUB_LOG, 5, ev::RENEW]);
    assert_eq!((s, a), (0, std::vec![ev::SUB_LOG, ev::DICT_VERSION]), "the refused renew left the subscription alone");
    // The cable preempts and its plain subscriptions still answer.
    let (s, a) = r.ask_any(Port::Cable, msg::SUBSCRIBE, &[ev::SUB_STATE | ev::SUB_LISTS, 5]);
    assert_eq!((s, a), (0, std::vec![ev::SUB_STATE | ev::SUB_LISTS, ev::DICT_VERSION]));
}

/// LINK-28, LINK-29, TERM-2, KISS-6 (ferrite#73: nothing on a port may leave it stuck): any bytes on both ports
/// (line noise, link frames whole, cut or damaged, terminal keys) with the clock jumping (late turns, hours, the
/// millisecond count's wrap). Afterwards, once Bluetooth has been quiet for BT_IDLE_MS: a HELLO is answered on
/// each port (its session starts over: no half frame, terminal, compression block or debug request in flight
/// keeps it out).
#[test]
fn fuzz_ports_recover() {
    use ferrite_fuzzkit::{Fuzz, Rng};
    let hello = |seq: u8| {
        let mut w = [0u8; MAX_WIRE];
        let n = wire::build(msg::HELLO, seq, &[ferrite_core::link::PROTOCOL], &mut w).unwrap();
        let mut f = std::vec![0u8];
        f.extend_from_slice(&w[..n]);
        f.push(0);
        f
    };
    // A byte as the firmware's UI task hands it over: only while the port takes one (a whole frame or line waits for
    // its turn, TERM-4); the turns it waits are bounded, or the port is stuck.
    fn put(r: &mut Rig, port: Port, b: u8) {
        let mut turns = 0;
        while !r.p.ready_for(port) {
            r.poll();
            turns += 1;
            assert!(turns < 50, "{port:?} takes no byte after 50 turns: stuck");
        }
        let t = r.p.route(&r.app, port, b, r.now);
        let frame_t2 = if b == 0 { Some(r.tick) } else { None };
        r.p.feed(&mut r.app, &r.st, &Device::default(), &LiveAll::default(), t, b, r.now, frame_t2);
        while let Some(w) = r.app.pop_write() {
            r.st.apply(w);
        }
    }
    let answered = |out: &mut Vec<u8>, seq: u8| out.split_mut(|&b| b == 0).any(|f| wire::parse(f).is_ok_and(|a| a.seq == seq && a.payload.first() == Some(&0)));
    Fuzz::new("ports_recover", 0x9047, 1_500).slow_ms(5_000).run(
        |r: &mut Rng| {
            let mut v = Vec::new();
            for _ in 0..r.range(1, 30) {
                v.push(r.byte()); // what: the port, a clock step or a poll
                let chunk: Vec<u8> = match r.below(5) {
                    0 => {
                        let n = r.len(64);
                        r.bytes(n)
                    }
                    1 => {
                        let mut f = hello(r.byte());
                        if r.one_in(2) {
                            let cut = r.range(1, f.len());
                            f.truncate(cut);
                        }
                        f
                    }
                    2 => {
                        let mut w = [0u8; MAX_WIRE];
                        let n = r.len(40);
                        let p = r.bytes(n);
                        let n = wire::build(r.byte(), r.byte(), &p, &mut w).unwrap_or(0);
                        let mut f = std::vec![0u8];
                        f.extend_from_slice(&w[..n]);
                        if r.one_in(3) && n > 2 {
                            let i = r.range(1, n);
                            f[i] ^= r.byte() | 1;
                        }
                        f
                    }
                    3 => r.pick(&[&b"\r"[..], b"\x1b", b":", b"\x1b[A", b"+++", b"\xc0\x00\x01\xc0"]).to_vec(),
                    _ => r.bytes(4),
                };
                v.push(chunk.len() as u8);
                v.extend(chunk);
            }
            v
        },
        |d| {
            let mut r = Rig::new();
            r.now = d.first().map_or(1000, |&b| (b as u32).wrapping_mul(16_843_009)); // anywhere in the count
            let mut rest = d;
            while let [what, n, tail @ ..] = rest {
                let n = (*n as usize).min(tail.len());
                let (chunk, more) = tail.split_at(n);
                rest = more;
                match what & 3 {
                    0 | 1 => {
                        let port = if what & 1 == 0 { Port::Cable } else { Port::Bt };
                        for &b in chunk {
                            put(&mut r, port, b);
                        }
                    }
                    2 => {
                        let v = u32::from_le_bytes([chunk.first().copied().unwrap_or(0), chunk.get(1).copied().unwrap_or(0), 0, 0]);
                        r.now = r.now.wrapping_add(match what >> 6 {
                            0 => v % 1000,
                            1 => v * 1000,
                            2 => v.wrapping_mul(65_537),
                            _ => BT_IDLE_MS,
                        });
                    }
                    _ => {
                        if let Some(_q) = r.p.debug_req() {
                            // the firmware's answer may never come (the asker gives up): sometimes none
                        }
                        r.poll();
                    }
                }
                while r.app.pop_cmd().is_some() {}
            }
            // quiet: Bluetooth's connection ends, every session's frame, terminal or block times out
            r.now = r.now.wrapping_add(BT_IDLE_MS + 1000);
            r.poll();
            r.app.set.cable_port = 0;
            r.app.set.bt = true;
            for (port, seq) in [(Port::Cable, 0xA5u8), (Port::Bt, 0x5A)] {
                if port == Port::Bt {
                    // One shared session: the cable's link has to go quiet before Bluetooth may take it.
                    r.now = r.now.wrapping_add(crate::link::ACTIVE_MS + 1000);
                    r.poll();
                }
                r.cable.0.clear();
                r.bt.0.clear();
                for &b in &hello(seq) {
                    put(&mut r, port, b);
                }
                for _ in 0..3 {
                    r.poll();
                }
                let out = if port == Port::Cable { &mut r.cable.0 } else { &mut r.bt.0 };
                let dbg = ferrite_fuzzkit::hex(out);
                assert!(answered(out, seq), "{port:?}: HELLO not answered after the noise: {dbg} term {} owner {:?}", r.p.term.on(), r.p.owner());
            }
        },
    );
}

/// KISS-6.2 (decision 517): a port KISS has is binary, as one a link session holds: the link task sends no
/// XON/XOFF into it. Only KISS's own port: the other one is a terminal's until a session takes it.
#[test]
fn kiss_port_is_binary() {
    let r = Rig::new();
    r.app.set.bt = true;
    assert!(!r.p.binary(&r.app, Port::Cable, r.now) && !r.p.binary(&r.app, Port::Bt, r.now), "terminals");
    r.app.set.kiss_port = 1;
    assert!(r.p.binary(&r.app, Port::Cable, r.now) && !r.p.binary(&r.app, Port::Bt, r.now), "KISS on the cable");
    r.app.set.kiss_port = 2;
    assert!(!r.p.binary(&r.app, Port::Cable, r.now) && r.p.binary(&r.app, Port::Bt, r.now), "KISS on Bluetooth");
}

/// FR-2: each port's `TIME_SYNC` frame keeps its own receive tick T2 and the same commit tick T3 from the poll
/// seam. With one shared session the cable's frame goes first; Bluetooth's frame while the cable is active is
/// dropped, and its own frame after the cable's link is quiet gets its own T2.
#[test]
fn dual_ports_keep_independent_frame_t2() {
    use ferrite_core::link::time::SyncAnswer;
    let mut r = Rig::new();
    r.app.set_tick(10_000);
    assert_eq!(r.app.manual_clock_at(1_793_700_000_000, 10_000), ferrite_core::utc::ManualOutcome::Applied);
    let build = |seq: u8| {
        let mut w = [0u8; MAX_WIRE];
        let n = wire::build(msg::TIME_SYNC, seq, &[], &mut w).unwrap();
        let mut v = std::vec![0u8]; // the leading sync 0 claims the auto port
        v.extend_from_slice(&w[..n]);
        v
    };
    let cable = build(1);
    let bt = build(2);
    // Cable: sync marker 19_000, frame delimiter T2 20_000. Bluetooth: 29_000 / 30_000.
    let feed = |r: &mut Rig, port: Port, bytes: &[u8], t2: u64| -> Vec<To> {
        let mut to = Vec::new();
        for (i, &b) in bytes.iter().enumerate() {
            let t = r.p.route(&r.app, port, b, r.now);
            to.push(t);
            let marker = if b == 0 { Some(if i == 0 { t2 - 1_000 } else { t2 }) } else { None };
            r.p.feed(&mut r.app, &r.st, &Device::default(), &LiveAll::default(), t, b, r.now, marker);
        }
        to
    };
    let to = feed(&mut r, Port::Cable, &cable, 20_000);
    assert!(to.iter().all(|&t| t == To::Link), "the cable's frame goes to the session");
    let tick = 50_000u64;
    r.p.poll(&mut r.app, &r.st, &Device::default(), &LiveAll::default(), r.now, &|| tick, &mut r.cable, &mut r.bt);
    let decode = |out: &mut Out, seq: u8| {
        let k = out.0.iter().position(|&b| b == 0).expect("answer delimiter");
        let f = wire::parse(&mut out.0[..k]).unwrap();
        assert_eq!((f.ty, f.seq), (msg::TIME_SYNC | wire::ANSWER, seq));
        SyncAnswer::decode(&f.payload[1..]).unwrap()
    };
    let c = decode(&mut r.cable, 1);
    assert_eq!((c.t2_tick, c.t3_tick), (20_000, tick));
    assert_eq!(c.utc_t2_ms, 1_793_700_000_000 + (20_000 - 10_000) / 2);
    r.cable.0.clear();
    // Bluetooth's frame while the cable's link is active is dropped: no answer, no T2 leak.
    let to = feed(&mut r, Port::Bt, &bt, 30_000);
    assert!(to.iter().all(|&t| t == To::Drop), "dropped while the cable's link is active: {to:?}");
    r.bt.0.clear();
    // Once the cable's link is quiet past ACTIVE_MS, Bluetooth's frame takes the session with its own T2/T3.
    r.now += crate::link::ACTIVE_MS + 10;
    r.poll();
    let to = feed(&mut r, Port::Bt, &bt, 30_000);
    assert!(to.iter().all(|&t| t == To::Link), "Bluetooth takes over at the frame boundary: {to:?}");
    let tick = 60_000u64;
    r.p.poll(&mut r.app, &r.st, &Device::default(), &LiveAll::default(), r.now, &|| tick, &mut r.cable, &mut r.bt);
    let b = decode(&mut r.bt, 2);
    assert_eq!((b.t2_tick, b.t3_tick), (30_000, tick));
    assert_eq!(b.utc_t2_ms, 1_793_700_000_000 + (30_000 - 10_000) / 2);
}
