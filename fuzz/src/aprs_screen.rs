//! APRS from the decoder to the screen (ferrite#73): an App over the radio's own records (the flash store on a
//! simulated chip, its `extra` the APRS task's [`RadioData`]), each frame handed through what the firmware's APRS
//! task does with it (`firmware/src/tasks/aprs.rs`: the heard list, the station's row queued for the store, messages
//! to us with their toast and inbox entry, notices, acks, echoes, the event log), the store's queue run as the
//! Storage task runs it, power cycles (the heard list restored from the stored rows), keys, the knob, time, and a
//! draw of whatever screen is open (the APRS lists, a station's page, Traffic, the messages, the log, home with the
//! APRS card) with the readback after it.
//!
//! cargo-fuzz runs it (`fuzz_targets/aprs_screen.rs`); `crates/ferrite-store/tests/fuzz_aprs_screen.rs` runs it on
//! seeded, mutated inputs in `cargo nextest run`. Both include this file. Each step panics on a broken invariant.
#![allow(dead_code)]

use ferrite_app::aprs_live::uaprs::ax25::{Address, Frame, Tnc2};
use ferrite_app::aprs_live::FRAME_MAX;
use ferrite_app::data::{Data, Event, Src};
use ferrite_app::radio_data::RadioData;
use ferrite_app::screens::nav::Dest;
use ferrite_core::keys::Key;
use ferrite_core::msg::{Device, LiveAll};
use ferrite_store::sim::SimFlash;
use ferrite_store::FlashStore;
use ferrite_ui::text::Buf;

type Store = FlashStore<SimFlash, RadioData>;

/// Our callsign in the settings (the APRS task sends as it, with 0 5 5 1's SSID).
pub const ME: &[u8] = b"VE7ABC";

pub struct AprsUi {
    app: Option<Box<ferrite_app::App>>,
    store: Option<Box<Store>>,
    fb: ferrite_ui::fb::FrameBuffer,
    /// The UI task's milliseconds.
    t: u32,
    live: LiveAll,
    dev: Device,
    set: *mut ferrite_app::settings::Settings,
}

/// The screens a receive can be drawn under.
pub const DESTS: [Dest; 8] = [Dest::AprsHeard, Dest::AprsStation, Dest::AprsSent, Dest::AprsTraffic, Dest::AprsMessages, Dest::AprsMessage, Dest::EventLog, Dest::AprsHeard];

/// The keys the APRS screens take, and a few they don't.
pub const KEYS: [Key; 12] = [Key::Up, Key::Down, Key::Left, Key::Right, Key::Menu, Key::Exit, Key::Star, Key::Hash, Key::Digit(1), Key::Digit(5), Key::Digit(0), Key::Slot];

fn mount(f: SimFlash) -> Store {
    let s = FlashStore::mount(f, RadioData::new());
    s.set_deferred(true); // the radio's way: writes queue for the Storage task
    s
}

impl AprsUi {
    /// APRS mode on (slot C), our callsign set, the screen light on; `ssid` our SSID (0 5 5 1).
    pub fn new(flags: u8) -> Self {
        let set = Box::into_raw(Box::new(ferrite_app::settings::Settings::DEFAULT));
        // SAFETY: it lives until Drop, after the App that borrows it is gone
        let app = Box::new(ferrite_app::App::new(unsafe { &mut *set }));
        let mut u = AprsUi { app: Some(app), store: Some(Box::new(mount(SimFlash::new()))), fb: ferrite_ui::fb::FrameBuffer::new(), t: 1000, live: Default::default(), dev: Default::default(), set };
        {
            let s = u.app().settings_mut();
            s.set_callsign(ME);
            s.aprs_mode = true;
            s.decode_log = flags & 2 != 0;
            s.backlight = 0;
        }
        let call = u.app().aprs_call();
        u.store().extra.set_callsign(call.as_bytes());
        u.dev.clock_min = (flags & 4 != 0).then_some(19 * 60 + 6);
        while u.app().pop_cmd().is_some() {}
        u.wait(200);
        u
    }

    fn app(&mut self) -> &mut ferrite_app::App {
        self.app.as_deref_mut().unwrap()
    }

    fn store(&self) -> &Store {
        self.store.as_deref().unwrap()
    }

    fn now_s(&self) -> u32 {
        self.t / 1000
    }

    /// A frame from the decoder (an AX.25 frame without its FCS), as the APRS task takes it from `APRS_RX`.
    pub fn heard(&mut self, f: &[u8]) {
        let f = &f[..f.len().min(FRAME_MAX)]; // the DSP task's slot
        let now_s = self.now_s();
        let me = self.app().aprs_call();
        let freq = self.app().aprs_freq();
        let app = self.app.as_deref_mut().unwrap();
        let store = self.store.as_deref().unwrap();
        let extra = &store.extra;
        let aprs = extra.aprs_live().expect("host keeps the inline APRS state");
        let rx = aprs.receive(f, now_s, me.as_bytes(), &extra.cfg());
        if let Some(s) = Data::station(store, 0).filter(|_| rx.row) {
            store.heard_row(&s);
        }
        if let Some((from, text)) = rx.inbound.filter(|(f, t)| !store.message_heard(f.as_bytes(), rx.inbound_id.as_bytes(), t.as_bytes())) {
            app.notify_message(from.as_bytes(), text.as_bytes());
            store.message_to_us(from.as_bytes(), text.as_bytes(), rx.inbound_id.as_bytes(), rx.inbound_to.as_bytes());
            store.log(&log_event(freq, from.as_bytes(), text.as_bytes()));
        }
        if let Some((from, to, text)) = rx.notice {
            app.notify_notice(from.as_bytes(), to.as_bytes(), text.as_bytes());
            let mut t = Buf::<80>::new();
            t.push(b"To ");
            t.push(to.as_bytes());
            t.push(b": ");
            t.push(text.as_bytes());
            store.log(&log_event(freq, from.as_bytes(), t.as_bytes()));
        }
        if let Some((peer, text, st)) = rx.state {
            store.message_state(peer.as_bytes(), text.as_bytes(), st);
            if st == ferrite_app::data::MsgState::Rejected {
                ferrite_app::screens::msgs::rejected(app, peer.as_bytes());
            }
        }
        if let Some(by) = rx.echo {
            ferrite_app::screens::msgs::digipeated(app, by.as_bytes());
            store.log(&log_event(freq, by.as_bytes(), b"digipeated our frame"));
        }
        if rx.changed || rx.state.is_some() {
            extra.changed();
        }
        self.storage();
    }

    /// The APRS task's once-a-second turn: the auto reply, acks, digipeats, our messages and beacons (each frame
    /// it would send taken as sent).
    pub fn aprs_tick(&mut self) {
        let now_s = self.now_s();
        let me = self.app().aprs_call();
        let send = self.app().aprs_sending();
        let store = self.store.as_deref().unwrap();
        let extra = &store.extra;
        let aprs = extra.aprs_live().expect("host keeps the inline APRS state");
        if let Some(to) = aprs.reply_now(now_s) {
            let cfg = extra.cfg();
            if !me.is_empty() && aprs.room() && store.message_in(false, to.as_bytes(), cfg.reply_text(), 0) {
                aprs.send(to.as_bytes(), cfg.reply_text());
            }
        }
        let cfg = extra.cfg();
        let mut out = [0u8; FRAME_MAX];
        let fix = self.app.as_deref().unwrap().beacon_fix(store.fix());
        let t = aprs.tick(now_s, send, true, me.as_bytes(), fix, &cfg, &mut out);
        for (peer, text, st) in t.states.into_iter().flatten() {
            store.message_state(peer.as_bytes(), text.as_bytes(), st);
        }
        if t.changed {
            extra.changed();
        }
        assert!(t.len <= FRAME_MAX);
        if t.len > 0 && t.what == "Beacon" {
            aprs.beacon_sent(now_s);
            extra.changed();
        }
        self.storage();
    }

    /// The Storage task: every job queued, run.
    fn storage(&mut self) {
        let t = self.t;
        let store = self.store.as_deref().unwrap();
        let mut n = 0;
        while let Some(j) = store.next_job() {
            let _ = ferrite_store::block(store.run(j));
            n += 1;
            assert!(n < 1000, "the store's queue never empties");
        }
        store.autosave(t, self.app.as_deref().unwrap());
        while let Some(j) = store.next_job() {
            let _ = ferrite_store::block(store.run(j));
        }
    }

    /// A power cycle: the store mounted again from its chip, the heard list restored from its rows as the UI task
    /// does at power-on, and our message numbers going on.
    pub fn power_cycle(&mut self) {
        let old = self.store.take().unwrap();
        let (f, _) = old.into_parts();
        let s = Box::new(mount(f));
        let now_s = self.now_s();
        let aprs = s.extra.aprs_live().expect("host keeps the inline APRS state");
        s.heard_rows(ferrite_app::aprs::HEARD_MAX as usize, &mut |st, seq| aprs.restore(&st, seq, now_s));
        if let Some(n) = s.last_sent_id() {
            aprs.after_id(n);
        }
        self.store = Some(s);
        let call = self.app().aprs_call();
        self.store().extra.set_callsign(call.as_bytes());
        assert!(self.store().stations() <= ferrite_app::aprs::HEARD_MAX);
    }

    /// Time passing: the UI task's turns, 100 ms apart, or at most 20 of them over a long wait; the APRS task's
    /// turn once a second.
    pub fn wait(&mut self, ms: u32) {
        let end = self.t.wrapping_add(ms);
        let step = (ms / 20).max(100);
        while self.t != end {
            let s0 = self.now_s();
            self.t = self.t.wrapping_add(step.min(end.wrapping_sub(self.t)));
            let (app, store) = (self.app.as_deref_mut().unwrap(), self.store.as_deref().unwrap());
            app.tick(self.t, &self.live, store);
            while app.pop_cmd().is_some() {}
            if self.now_s() != s0 {
                self.aprs_tick();
            }
        }
    }

    /// A key pressed and held `ms` (repeats past the hold time).
    pub fn key(&mut self, k: Key, ms: u32) {
        let (app, store) = (self.app.as_deref_mut().unwrap(), self.store.as_deref().unwrap());
        app.key_down(k, self.t, store);
        self.wait(ms.max(50));
        let (app, store) = (self.app.as_deref_mut().unwrap(), self.store.as_deref().unwrap());
        app.key_up(k, self.t, store);
        self.wait(50);
        self.storage();
    }

    pub fn knob(&mut self, d: i8) {
        let (app, store) = (self.app.as_deref_mut().unwrap(), self.store.as_deref().unwrap());
        app.knob(d, self.t, store);
        self.wait(50);
    }

    pub fn open(&mut self, d: Dest) {
        self.app().open(d);
        self.wait(50);
    }

    /// Draws the screen and reads every readback line.
    pub fn render(&mut self) {
        let (app, store) = (self.app.as_deref_mut().unwrap(), self.store.as_deref().unwrap());
        app.render(&mut self.fb, &self.live, &self.dev, store);
        let mut l = ferrite_app::term::cmd::Line::new();
        for i in 0..512 {
            if !ferrite_app::uistate::line(self.app.as_deref().unwrap(), self.store.as_deref().unwrap(), &self.dev, &self.live, i, &mut l) {
                break;
            }
        }
    }

    /// Every heard station's page and every message, drawn, scrolled and stepped through; then home.
    pub fn every_page(&mut self) {
        for d in [Dest::AprsHeard, Dest::AprsMessages] {
            self.open(d);
            self.render();
            self.key(Key::Menu, 50);
            for _ in 0..=self.store().stations().max(4) {
                self.render();
                for _ in 0..2 {
                    self.knob(40);
                    self.render();
                }
                self.key(Key::Down, 50);
                self.render();
            }
            self.key(Key::Exit, 50);
        }
        self.open(Dest::AprsTraffic);
        for _ in 0..8 {
            self.render();
            self.key(Key::Down, 50);
        }
        self.key(Key::Menu, 50);
        self.render();
        for _ in 0..4 {
            self.key(Key::Exit, 50);
        }
        self.render();
    }
}

impl Drop for AprsUi {
    fn drop(&mut self) {
        drop(self.app.take());
        drop(self.store.take());
        // SAFETY: from Box::into_raw in new; the App that borrowed them is dropped
        unsafe {
            drop(Box::from_raw(self.set));
        }
    }
}

fn log_event(freq: ferrite_core::freq::Freq10, name: &[u8], text: &[u8]) -> Event {
    Event { part: 0, src: Src::Aprs, ago_s: 0, freq, slot: 2, unread: true, id: 0, x: 0, y: 0, pos: None, name: Buf::from(name), text: Buf::from(text) }
}

/// The whole path. Input: a byte of flags (bit 1 the decode log, bit 2 a clock), then operations: a frame (a length
/// byte, two for a long one, then its bytes), a key (held up to 2.5 s), the knob, time passing (seconds to days),
/// a screen opened, a draw, a power cycle, the readback alone. A draw after each operation; at the end every page.
pub fn aprs_screen(data: &[u8]) {
    let Some((&flags, mut d)) = data.split_first() else { return };
    let mut u = AprsUi::new(flags);
    u.open(DESTS[(flags >> 3) as usize % DESTS.len()]);
    let take = |n: usize, d: &mut &[u8]| -> Vec<u8> {
        let k = n.min(d.len());
        let (a, b) = d.split_at(k);
        *d = b;
        a.to_vec()
    };
    let mut ops = 0;
    while let Some((&op, rest)) = d.split_first() {
        d = rest;
        ops += 1;
        if ops > 300 {
            break;
        }
        let arg = take(1, &mut d).first().copied().unwrap_or(0);
        match op % 10 {
            0 => {
                let f = take(arg as usize, &mut d);
                u.heard(&f);
            }
            1 => {
                // a long frame: two length bytes
                let hi = take(1, &mut d).first().copied().unwrap_or(0);
                let f = take((arg as usize) | (hi as usize & 1) << 8, &mut d);
                u.heard(&f);
            }
            2 => u.key(KEYS[arg as usize % KEYS.len()], if arg >= 0xC0 { (arg as u32 - 0xC0) * 40 } else { 50 }),
            3 => u.knob(arg as i8),
            4 => u.wait(match arg >> 6 {
                0 => arg as u32 * 100,
                1 => (arg as u32 & 0x3F) * 10_000,
                2 => (arg as u32 & 0x3F) * 3_600_000,
                _ => u32::MAX - u.t % 1000, // the millisecond count's wrap
            }),
            5 => u.open(DESTS[arg as usize % DESTS.len()]),
            6 if arg == 0xA5 => u.power_cycle(),
            7 => {
                // home, where slot C shows APRS
                for _ in 0..4 {
                    u.key(Key::Exit, 50);
                }
            }
            _ => {}
        }
        u.render();
    }
    u.every_page();
}

// ---- seeds ----

/// A TNC2 line as an AX.25 frame (no FCS).
pub fn frame(line: &[u8]) -> Option<Vec<u8>> {
    let t = Tnc2::split(line)?;
    let src = Address::from_text(t.src)?;
    let dest = Address::from_text(t.dest)?;
    let mut path = Vec::new();
    if !t.path.is_empty() {
        for p in t.path.split(|&c| c == b',') {
            path.push(Address::from_text(p)?);
        }
    }
    let f = Frame::new(src, dest, &path, t.info)?;
    let mut out = vec![0u8; f.len()];
    f.write(&mut out)?;
    Some(out)
}

/// Beacons shaped as DMR radios send them (ferrite#73: reboots on an Anytone D890UV's or a DM-32UV's beacon).
pub fn dmr_shapes() -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = [
        // Anytone D878UV / D578UV Mic-E: the `'` and `` ` `` type bytes, `}` altitude, the (8 and (5 device codes
        &b"VE7XYZ-7>T7SVWP,WIDE1-1,WIDE2-1:'2(\x1cl \x1c>/\"4V}(8"[..],
        b"VE7XYZ-7>T7SVWP,WIDE1-1,WIDE2-1:`2(\x1cl \x1c>/\"4V}Anytone comment (5",
        b"VE7XYZ-7>T7SVWP:'2(\x1cl \x1c>/(8",
        b"VE7XYZ-7>T7SVWP:'2(\x1cl \x1c>/   (8",
        b"VE7XYZ-7>T7SVWP:'2(\x1cl \x1c>/\"4V}",
        b"VE7XYZ-7>T7SVWP:'2(\x1cl \x1c>/\"4V}\x00\x00\x00\x00\x00\x00\x00\x00(8",
        b"VE7XYZ-7>T7SVWP:'2(\x1cl \x1c>/|!!!!!!!!!!|(8",
        b"VE7XYZ-7>T7SVWP:'2(\x1cl \x1c>/'(8",
        b"VE7XYZ-7>T7SVWP:''(8",
        b"VE7XYZ-7>T7SVWP:'2(\x1cl",
        // the same as a plain position with the fixed-length comment a DMR codeplug keeps
        b"VE7XYZ-9>APAT81,WIDE1-1,WIDE2-1:!4916.21N/12301.85W>000/000/A=000098D890UV\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        b"VE7XYZ-9>APAT81,WIDE1-1:=4916.21N/12301.85W[/A=000098\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff",
        b"VE7XYZ-9>APAT81:/092345z4916.21N/12301.85W>090/010/A=001234 DM-32UV                                        \r\n",
        b"VE7XYZ-9>APDM32,WIDE1-1:@092345h4916.21N/12301.85Wk",
        b"VE7XYZ-9>APRS,WIDE1-1:!4916.21N/12301.85W>\xc3\xa9t\xc3\xa9 \xe4\xbd\xa0\xe5\xa5\xbd",
        b"VE7XYZ-9>APRS,WIDE1-1:>Status text from a DMR radio \x00\x00\x00\x00",
        b"VE7XYZ-9>APRS,WIDE1-1:!4916.21N/12301.85W>!W5!",
        // eight digipeaters, all used
        b"VE7XYZ-9>APAT81,VE7A-1*,VE7B-2*,VE7C-3*,VE7D-4*,VE7E-5*,VE7F-6*,VE7G-7*,WIDE2*:!4916.21N/12301.85W>long path",
        // a message to us, to everyone, and an ack
        b"VE7XYZ-9>APAT81::VE7ABC   :hello from the D890UV{12",
        b"VE7XYZ-9>APAT81::CQ       :anyone on?",
        b"VE7XYZ-9>APAT81::VE7ABC   :ack1",
    ]
    .iter()
    .filter_map(|l| frame(l))
    .collect();
    // a comment up to the frame's end
    let mut long = b"VE7XYZ-9>APAT81,WIDE1-1,WIDE2-1:!4916.21N/12301.85W>".to_vec();
    long.extend(std::iter::repeat_n(b'x', 250));
    v.extend(frame(&long));
    v
}

/// Seed inputs: TNC2 lines (the spec packets; `N0CALL` given SSIDs so the heard list fills) and [`dmr_shapes`],
/// six frames an input with keys and screens between, a power cycle at the end; and the DMR shapes heard again and
/// again.
pub fn seeds(tnc2: impl Iterator<Item = Vec<u8>>) -> Vec<Vec<u8>> {
    let mut frames: Vec<Vec<u8>> = tnc2.enumerate().filter_map(|(i, l)| frame(&String::from_utf8_lossy(&l).replacen("N0CALL>", &format!("N0CALL-{}>", i % 16), 1).into_bytes())).collect();
    frames.extend(dmr_shapes());
    let mut out = Vec::new();
    for (k, chunk) in frames.chunks(6).enumerate() {
        let mut v = vec![k as u8];
        for f in chunk {
            v.extend([1, f.len() as u8, (f.len() >> 8) as u8]);
            v.extend_from_slice(f);
            v.extend([2, (k * 3) as u8, 4, 12, 5, k as u8]);
        }
        v.extend([6, 0xA5]);
        out.push(v);
    }
    // the DMR shapes again and again, as a beacon repeated within minutes
    let mut v = vec![0x0B];
    for _ in 0..3 {
        for f in dmr_shapes() {
            v.extend([1, f.len() as u8, (f.len() >> 8) as u8]);
            v.extend_from_slice(&f);
            v.extend([4, 0x43]); // 30 s
        }
    }
    out.push(v);
    out
}
