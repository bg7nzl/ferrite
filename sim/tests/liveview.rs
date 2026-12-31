//! Live View events retired (LINK-46, LINK-47, LINK-48): over the simulator's Bluetooth, a `SUBSCRIBE` asking for
//! the old UI event stream is refused with `UnknownType` (2), no UI event is ever pushed, while the ordinary UI
//! text readback (`msg::UI`) and the other events keep working.

mod common;
use common::{key, Radio};
use ferrite_core::link::{self as wire, event as ev, msg, Status, MAX_WIRE, PROTOCOL};

#[derive(Default)]
struct Phone {
    seq: u8,
    buf: Vec<u8>,
    answers: Vec<(u8, u8, Vec<u8>)>,
    events: Vec<Vec<u8>>,
}

impl Phone {
    fn send(&mut self, r: &mut Radio, ty: u8, payload: &[u8]) -> u8 {
        self.seq = self.seq.wrapping_add(1);
        let mut w = [0u8; MAX_WIRE];
        let n = wire::build(ty, self.seq, payload, &mut w).unwrap();
        let mut b = vec![0u8];
        b.extend_from_slice(&w[..n]);
        r.sim.bt_feed(&b);
        self.seq
    }

    /// Bluetooth's bytes so far: events kept by kind, answers kept.
    fn pump(&mut self, r: &mut Radio) {
        self.buf.extend(r.sim.bt_take());
        while let Some(end) = self.buf.iter().position(|&b| b == 0) {
            let mut f: Vec<u8> = self.buf.drain(..=end).collect();
            f.pop();
            if f.is_empty() {
                continue;
            }
            let p = wire::parse(&mut f).expect("a good frame");
            if p.ty == msg::EVENT {
                self.events.push(p.payload.to_vec());
            } else {
                self.answers.push((p.ty, p.seq, p.payload.to_vec()));
            }
        }
    }

    fn ask(&mut self, r: &mut Radio, ty: u8, payload: &[u8]) -> Vec<u8> {
        let seq = self.send(r, ty, payload);
        for _ in 0..50 {
            r.wait(20);
            self.pump(r);
            if let Some(i) = self.answers.iter().position(|a| a.0 == ty | wire::ANSWER && a.1 == seq) {
                return self.answers.remove(i).2;
            }
        }
        panic!("no answer to {ty:#x}");
    }

    /// `ms` pass, pumping the phone's bytes.
    fn wait(&mut self, r: &mut Radio, ms: u32) {
        let mut t = 0;
        while t < ms {
            r.wait(20);
            t += 20;
            self.pump(r);
        }
    }
}

/// A radio with Bluetooth on (0 9 2 1) and the cable's terminal closed.
fn bluetooth_radio() -> Radio {
    let mut r = Radio::new();
    r.sim.term_feed(b"\r:set 0 9 2 1 On\r");
    r.wait(200);
    r.sim.term_feed(&[0x03]);
    r.wait(200);
    r.sim.term_take();
    r
}

/// LINK-47, LINK-48: over Bluetooth, any `SUBSCRIBE` with the retired UI bit (alone, with other bits, or as a
/// renew) answers `UnknownType` (2) and leaves the plain subscription alone; no kind-4 UI event is ever sent;
/// `STATE` still arrives; and the ordinary `UI` text readback (what 0 and 3) still works.
#[test]
fn live_view_events_retired_over_bluetooth() {
    let mut r = bluetooth_radio();
    let mut ph = Phone::default();
    assert_eq!(ph.ask(&mut r, msg::HELLO, &[PROTOCOL])[0], 0);
    // A plain subscription without bit 4 is accepted, answered [mask, 1] as ever.
    let mask = ev::SUB_STATE | ev::SUB_LOG | ev::SUB_LISTS;
    assert_eq!(ph.ask(&mut r, msg::SUBSCRIBE, &[mask, 1]), [0, mask, ev::DICT_VERSION]);
    // Old Console subscriptions asking for the UI event stream are refused with status 2.
    for payload in [
        vec![ev::SUB_UI, 1],
        vec![ev::SUB_UI | ev::SUB_HEARD | ev::SUB_MSGS | ev::SUB_LOG | ev::SUB_STATE | ev::SUB_LISTS, 1],
        vec![ev::SUB_UI, 0, ev::RENEW],
        vec![ev::SUB_UI | ev::SUB_STATE, 1, ev::RENEW],
    ] {
        assert_eq!(ph.ask(&mut r, msg::SUBSCRIBE, &payload), [Status::UnknownType as u8], "payload {payload:?}");
    }
    // The screen readback over `UI` still works: what 0 the state and what 3 the screen's texts.
    let ui = ph.ask(&mut r, msg::UI, &[0]);
    assert_eq!(ui[0], 0, "UI what=0 readback");
    assert!(ui.len() > 1, "UI what=0 text came");
    let texts = ph.ask(&mut r, msg::UI, &[3]);
    assert_eq!(texts[0], 0, "UI what=3 readback");
    assert!(texts.len() > 1, "UI what=3 text came");
    // A key redraws the screen: STATE still arrives and no UI event (kind 4) is ever sent.
    r.press(key("MENU"));
    ph.wait(&mut r, 2500);
    assert!(ph.events.iter().any(|e| e[0] == ev::STATE), "STATE events still arrive: {:?}", ph.events);
    assert!(ph.events.iter().all(|e| e[0] != ev::UI), "no UI event is ever sent: {:?}", ph.events);
}
