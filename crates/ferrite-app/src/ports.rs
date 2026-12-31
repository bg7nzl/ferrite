//! The two remote ports, the programming cable and Bluetooth (manual chapters 26, 29 and 37, roadmap 3d), and
//! what runs on them: the terminal ([`Term`]), the link protocol ([`Session`]) and the KISS TNC. The firmware
//! and the simulators feed both ports' bytes through here, so both run the same rules.
//!
//! - **One link session** (single-link): the cable's and Bluetooth's link frames share one [`Session`]. The cable
//!   has it first: any cable Link byte takes it back and starts the session over. Bluetooth takes it only when the
//!   cable's link has been idle for [`link::ACTIVE_MS`] (or never started), and only at a frame boundary (a
//!   `0x00`); while the cable's link is active, Bluetooth's link bytes are dropped. The session's write, PIN,
//!   subscription and remote transmissions end when the port changes.
//! - **One terminal**, held by one port at a time (RAM: a second VT100 screen state isn't worth it; the link's `CMD`
//!   runs the same command lines on either port). The cable always wins: physical access (LINK-7), and the way
//!   back if a phone left it open. Bluetooth takes it when the cable's terminal is closed; while the cable has
//!   it, Bluetooth's terminal bytes are dropped. A link session never takes or blocks the terminal.
//! - **KISS** needs neither, so it runs on its port alongside the other one (KISS-6): the cable by 0 9 2 3 on
//!   KISS or 0 5 8 on Cable, Bluetooth by 0 5 8 on Bluetooth. Its bytes go back to the caller.
//! - **Trust:** the cable is trusted (TERM-3, LINK-7). On Bluetooth, while the radio's PIN lock is on, the
//!   terminal and the link each ask for the PIN first (LINK-30); `BAUD` takes only its two rates (LINK-15.1, LINK-25).
//! - **A Bluetooth connection** ends when it has been quiet for [`BT_IDLE_MS`]: the module tells the radio
//!   nothing about connects (it is a transparent bridge, LINK-25), so silence is the only sign the phone left.
//!   Its terminal closes, the link session starts over as the cable's, and the PIN it gave ends with it.

use crate::chan::ChannelStore;
use crate::link::{self, Route, Session};
use crate::term::{Sink, Term};
use crate::App;
#[cfg(any(feature = "line-cmds", feature = "bench"))]
use ferrite_core::msg::{DebugAns, DebugReq};
use ferrite_core::msg::{Device, LiveAll};

/// Bluetooth's only rate (LINK-25, decision 152): the module's resting 9600.
pub use ferrite_core::link::BT_BAUD;
/// A Bluetooth connection is taken as over after this long with no byte from it.
pub const BT_IDLE_MS: u32 = 120_000;
/// A debug request waits this long for the firmware's answer before another may go (the asking command gives up
/// after [`crate::term::debug::ANSWER_MS`]).
#[cfg(any(feature = "line-cmds", feature = "bench"))]
const DEBUG_WAIT_MS: u32 = 2_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Port {
    Cable,
    Bt,
}

impl Port {
    /// The port's index in the per-port tables ([`Ports::link_at`], [`Ports::hellos`]): 0 the cable, 1 Bluetooth.
    pub const fn i(self) -> usize {
        match self {
            Port::Cable => 0,
            Port::Bt => 1,
        }
    }
}

/// Where a byte from a port goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    Term,
    /// The one link session.
    Link,
    /// The KISS TNC has this port (KISS-6): the caller's KISS decoder.
    Kiss,
    /// Dropped: a Bluetooth terminal byte while the cable holds it, or a Bluetooth Link byte while the cable's link
    /// is active (or not at a frame boundary for a handover).
    Drop,
}

/// Who asked the debug request in flight (TERM-21, LINK-34).
#[cfg(any(feature = "line-cmds", feature = "bench"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asker {
    Term,
    Link,
}

pub struct Ports {
    pub term: Term,
    /// The one link session shared by both ports; owned by one port at a time.
    pub link: Session,
    /// Which port owns the link session now.
    link_owner: Port,
    /// Each port's last link activity (a `0x00` routed to the link): 0 the cable, 1 Bluetooth.
    link_at: [Option<u32>; 2],
    /// LINK-11: the fastest cable rate the caller's UART reaches, and LINK-25.1: whether Bluetooth runs unlocked;
    /// applied to the session while that port owns it.
    cable_max_baud: u32,
    bt_fast: bool,
    /// `HELLO`s handled on each port (0 the cable, 1 Bluetooth), counted across polls.
    hellos: [u16; 2],
    /// Which port holds the terminal now.
    owner: Port,
    /// When Bluetooth last sent a byte, and whether it has since the connection started.
    bt_last: u32,
    bt_seen: bool,
    /// PWR-26.2: when the cable last sent a byte (None: never).
    cable_last: Option<u32>,
    /// Bluetooth terminal bytes dropped while the cable held the terminal.
    pub dropped: u32,
    /// A port switch ended the old connection: close its write progress screen at the next pass.
    write_done: bool,
    /// The debug request in flight: who asked, and when.
    #[cfg(any(feature = "line-cmds", feature = "bench"))]
    dbg: Option<(Asker, u32)>,
    now: u32,
    /// LINK-51: the compression block for the one session while it owns it (2.6 KB of windows, 0.5 KB of frames).
    z: link::z::Zip,
    /// LINK-13.4: when the last receive-audio frame (a block or a keep-alive) went, and blocks not sent for want of
    /// room in the cable's send ring.
    audio_at: u32,
    audio_noroom: u32,
}

/// LINK-13.4: a keep-alive this often while nothing is heard (the PC knows the stream is still there).
pub const AUDIO_KEEPALIVE_MS: u32 = 1_000;

impl Default for Ports {
    fn default() -> Self {
        Self::new()
    }
}

impl Ports {
    pub const fn new() -> Self {
        Ports {
            term: Term::new(),
            link: Session::new(true), // the cable is the trusted default identity
            link_owner: Port::Cable,
            link_at: [None, None],
            cable_max_baud: 115_200,
            bt_fast: false,
            hellos: [0, 0],
            owner: Port::Cable,
            bt_last: 0,
            bt_seen: false,
            cable_last: None,
            dropped: 0,
            write_done: false,
            #[cfg(any(feature = "line-cmds", feature = "bench"))]
            dbg: None,
            now: 0,
            z: link::z::Zip::new(),
            audio_at: 0,
            audio_noroom: 0,
        }
    }

    /// LINK-13.4: blocks not sent for want of room in the cable's send ring (the bench's readback).
    pub fn audio_noroom(&self) -> u32 {
        self.audio_noroom
    }

    /// LINK-13.4: the cable's session asked for receive audio (the caller's tick is short enough to take its blocks).
    pub fn listening(&self) -> bool {
        self.link_owner == Port::Cable && self.link.listening()
    }

    /// LINK-13.4, LINK-13.5: what the cable's session listens to (the `AUDIO` mode: 0 nothing; asked for, and still
    /// active): the caller runs the capture and hands its µ-law blocks to [`Ports::audio`] only
    /// while this is 1.
    pub fn audio_wanted(&mut self, now: u32) -> u8 {
        if self.link_owner == Port::Cable {
            self.link.audio_on(now)
        } else {
            0
        }
    }

    /// LINK-13.4: one block of receive audio for the cable's session: sent while a slot's squelch is open
    /// (with the slot heard), else only a keep-alive each [`AUDIO_KEEPALIVE_MS`]; nothing unless it listens.
    pub fn audio(&mut self, blk: &ferrite_core::rxaudio::Block, live: &LiveAll, now: u32, cable: &mut impl Sink) {
        use ferrite_core::rxaudio::{NO_SLOT, SQ_OPEN};
        if self.link_owner != Port::Cable || self.link.audio_on(now) != 1 {
            return; // LINK-13.9: the raw stream is the DSP task's alone; Bluetooth can't carry audio
        }
        match live.slots.iter().position(|s| s.squelch_open) {
            Some(slot) => {
                if !self.link.audio_out(slot as u8, SQ_OPEN, Some(blk), cable) {
                    self.audio_noroom += 1;
                }
                self.audio_at = now;
            }
            None if now.wrapping_sub(self.audio_at) >= AUDIO_KEEPALIVE_MS => {
                self.link.audio_out(NO_SLOT, 0, None, cable);
                self.audio_at = now;
            }
            None => {}
        }
    }

    /// Bluetooth runs at its unlocked rate now (LINK-25.1): the events' rate cap follows.
    pub fn set_bt_fast(&mut self, fast: bool) {
        self.bt_fast = fast;
        if self.link_owner == Port::Bt {
            self.link.fast = fast;
        }
    }

    /// The fastest cable rate the caller's UART runs within 2 % (LINK-11).
    pub fn set_cable_max_baud(&mut self, b: u32) {
        self.cable_max_baud = b;
        if self.link_owner == Port::Cable {
            self.link.set_max_baud(b);
        }
    }

    /// Which port holds the terminal now.
    pub fn owner(&self) -> Port {
        self.owner
    }

    /// `port` takes another byte now (TERM-4, TERM-13: a whole line or frame waits for the store). A port that does
    /// not own the link takes its bytes at once (they preempt, drop or belong to its terminal).
    pub fn ready_for(&self, port: Port) -> bool {
        (port != self.link_owner || self.link.ready()) && (self.owner != port || self.term.ready())
    }

    /// Both ports take another byte now.
    pub fn ready(&self) -> bool {
        self.term.ready() && self.link.ready()
    }

    /// The terminal or the session has work waiting: poll again soon.
    pub fn busy(&self) -> bool {
        self.term.busy() || !self.ready() || self.link.events_waiting()
    }

    /// The terminal moves to `port`: a fresh one (the other port's closes).
    fn switch(&mut self, port: Port) {
        self.owner = port;
        self.term = Term::new();
        self.term.set_bluetooth(port == Port::Bt);
    }

    /// Gives the link session to `port` (if it isn't already its): the connection starts over as that port
    /// (LINK-29), with its `max_baud` and `fast`, and the compression block goes back (LINK-51).
    fn take_link(&mut self, port: Port) {
        if self.link_owner == port {
            return;
        }
        match port {
            Port::Cable => {
                self.link.set_port(true, self.cable_max_baud);
                self.link.fast = false;
            }
            Port::Bt => {
                self.link.set_port(false, 0);
                self.link.fast = self.bt_fast;
            }
        }
        self.link_owner = port;
        self.write_done = true;
        if self.z.owner {
            self.link.lz = false;
            self.z.owner = false;
            self.z.reset();
        }
    }

    /// The old connection's write progress screen closes after a port switch (LINK-9).
    fn flush_write_done(&mut self, app: &mut App) {
        if core::mem::take(&mut self.write_done) {
            app.link_write_done();
        }
    }

    /// Where byte `b` from `port` goes (TERM-2 on the cable; auto on Bluetooth). A terminal byte may move the
    /// terminal to `port`: always for the cable, for Bluetooth when the cable's terminal is closed. A Link byte
    /// goes to the one session, taking it for the cable at once, or for Bluetooth only at a frame boundary once the
    /// cable's link has gone quiet.
    pub fn route(&mut self, app: &App, port: Port, b: u8, now: u32) -> To {
        if port == Port::Bt {
            (self.bt_last, self.bt_seen) = (now, true);
        } else {
            self.cable_last = Some(now);
        }
        let kiss = match port {
            Port::Cable => app.set.kiss_on_cable(),
            Port::Bt => app.set.kiss_on_bt(),
        };
        if kiss {
            return To::Kiss;
        }
        let mode = if port == Port::Cable { app.set.cable_port } else { 0 };
        match link::route(mode, self.link_on(port, now), b) {
            Route::Link => {
                if b == 0 {
                    self.link_at[port.i()] = Some(now);
                }
                match port {
                    Port::Cable => self.take_link(Port::Cable),
                    Port::Bt if self.link_owner != Port::Bt => {
                        if self.link_on(Port::Cable, now) {
                            return To::Drop; // the cable's link holds the session
                        }
                        if b != 0 {
                            return To::Drop; // wait for a frame boundary before taking the session over
                        }
                        self.take_link(Port::Bt);
                    }
                    Port::Bt => {}
                }
                To::Link
            }
            Route::Term => {
                if port != self.owner {
                    if port == Port::Bt && self.term.on() {
                        self.dropped = self.dropped.wrapping_add(1);
                        return To::Drop;
                    }
                    self.switch(port);
                }
                To::Term
            }
        }
    }

    /// A routed byte to the terminal or the link session (call the App's `pop_write` after each: a channel edit
    /// writes one channel per key). `frame_t2` is the receive-interrupt tick of a 0x00 delimiter (FR-2).
    #[allow(clippy::too_many_arguments)]
    pub fn feed<S: ChannelStore>(&mut self, app: &mut App, store: &S, dev: &Device, live: &LiveAll, to: To, b: u8, now: u32, frame_t2: Option<u64>) {
        self.flush_write_done(app);
        match to {
            To::Term => self.term.feed(app, b, now, store, dev, live),
            To::Link if self.z.owner => {
                let s = &mut self.link;
                self.z.take(b, frame_t2, &mut |c, t2| s.feed(c, now, t2)); // LINK-51: decoded, then the session's as ever
            }
            To::Link => self.link.feed(b, now, frame_t2),
            To::Kiss | To::Drop => {}
        }
    }

    /// The terminal redrawn into its port's output and the session's waiting frame answered into its owner's. Ends a
    /// Bluetooth connection gone quiet; a Bluetooth terminal asks for the PIN while the PIN lock is on (LINK-30).
    #[allow(clippy::too_many_arguments)]
    pub fn poll<S: ChannelStore>(&mut self, app: &mut App, store: &S, dev: &Device, live: &LiveAll, now: u32, tick: &dyn Fn() -> u64, cable: &mut impl Sink, bt: &mut impl Sink) {
        let mut none = |_: &mut App, _: u64| {};
        self.poll_with_gps(app, store, dev, live, now, tick, &mut none, cable, bt);
    }

    /// [`Ports::poll`] with the firmware's FR-5 hook for manual-clock link frames: `gate(app, t2)` runs once for
    /// an authorised `TIME_SET` / with-payload `CLOCK` frame at its original receive tick.
    #[allow(clippy::too_many_arguments)]
    pub fn poll_with_gps<S: ChannelStore, G: FnMut(&mut App, u64)>(&mut self, app: &mut App, store: &S, dev: &Device, live: &LiveAll, now: u32, tick: &dyn Fn() -> u64, gate: &mut G, cable: &mut impl Sink, bt: &mut impl Sink) {
        self.now = now;
        if self.bt_seen && (now.wrapping_sub(self.bt_last) >= BT_IDLE_MS || !app.set.bt) {
            self.bt_seen = false;
            self.link_at[Port::Bt.i()] = None;
            if self.owner == Port::Bt {
                self.switch(Port::Cable);
            }
            self.take_link(Port::Cable); // LINK-29: the next connection starts over (its PIN too)
        }
        self.flush_write_done(app);
        self.term.set_pin_needed(self.owner == Port::Bt && app.pin_required());
        match self.owner {
            Port::Cable => self.term.poll(app, store, dev, live, now, cable),
            Port::Bt => self.term.poll(app, store, dev, live, now, bt),
        }
        // LINK-51: the block goes back when its session ends or goes quiet; it is free for the one session else.
        if self.z.owner && (!self.link.lz || !self.link.active(now)) {
            self.link.lz = false;
            self.z.owner = false;
            self.z.reset();
        }
        self.link.lz_free = !self.z.owner || self.link.lz;
        let owner = self.link_owner;
        let before = self.link.hellos();
        {
            let link = &mut self.link;
            let z = &mut self.z;
            let mut g = |app: &mut App, t| gate(app, t);
            match (owner, z.owner) {
                (Port::Cable, true) => link.poll_with_gps(app, store, dev, live, now, tick, &mut g, &mut link::z::ZOut { z, inner: cable }),
                (Port::Cable, false) => link.poll_with_gps(app, store, dev, live, now, tick, &mut g, cable),
                (Port::Bt, true) => link.poll_with_gps(app, store, dev, live, now, tick, &mut g, &mut link::z::ZOut { z, inner: bt }),
                (Port::Bt, false) => link.poll_with_gps(app, store, dev, live, now, tick, &mut g, bt),
            }
        }
        self.hellos[owner.i()] = self.hellos[owner.i()].wrapping_add(self.link.hellos().wrapping_sub(before));
        if self.link.lz && !self.z.owner {
            self.z.owner = true; // its HELLO answer has gone, plain: both ends start from here
            self.z.reset();
        }
        // LINK-46: events for the subscribed session.
        {
            let link = &mut self.link;
            let z = &mut self.z;
            match (owner, z.owner) {
                (Port::Cable, true) => link.events(app, store, dev, live, now, &mut link::z::ZOut { z, inner: cable }),
                (Port::Cable, false) => link.events(app, store, dev, live, now, cable),
                (Port::Bt, true) => link.events(app, store, dev, live, now, &mut link::z::ZOut { z, inner: bt }),
                (Port::Bt, false) => link.events(app, store, dev, live, now, bt),
            }
        }
    }

    /// APRS soft restart: the session drops its APRS event signatures so the next poll re-reads the restored state
    /// instead of comparing against the closed arm.
    pub fn reset_aprs_events(&mut self) {
        self.link.reset_aprs_events();
    }

    /// APRS soft restart finished (the UI published the restored epoch): an APRS subscription on the session is
    /// sent the explicit reset event on its next poll.
    pub fn aprs_restored(&mut self) {
        self.link.aprs_restored();
    }

    /// A debug command's next request for the firmware (TERM-21), from the terminal or from a command run over the
    /// link session (LINK-34): one in flight at a time. Answer with [`Ports::debug_answer`].
    #[cfg(any(feature = "line-cmds", feature = "bench"))]
    pub fn debug_req(&mut self) -> Option<DebugReq> {
        if self.dbg.is_some_and(|(_, at)| self.now.wrapping_sub(at) < DEBUG_WAIT_MS) {
            return None;
        }
        self.dbg = None;
        let (who, r) = if let Some(r) = self.term.debug_req() {
            (Asker::Term, r)
        } else {
            (Asker::Link, self.link.debug_req()?)
        };
        self.dbg = Some((who, self.now));
        Some(r)
    }

    /// The firmware's answer to the last [`Ports::debug_req`], to whichever asked.
    #[cfg(any(feature = "line-cmds", feature = "bench"))]
    pub fn debug_answer(&mut self, a: DebugAns) {
        match self.dbg.take() {
            Some((Asker::Term, _)) => self.term.debug_answer(a),
            Some((Asker::Link, _)) => self.link.debug_answer(a),
            None => {}
        }
    }

    /// A rate agreed by the cable's `BAUD` for its UART, once (LINK-11).
    pub fn take_baud(&mut self) -> Option<u32> {
        if self.link_owner == Port::Cable {
            self.link.take_baud()
        } else {
            None
        }
    }

    /// A rate agreed by Bluetooth's `BAUD` (LINK-15.1: 9600 or 115200), once: USART1 switches after the answer has
    /// gone, and goes back to 9600 unless a `HELLO` arrives at the new rate within 3 s.
    pub fn take_bt_baud(&mut self) -> Option<u32> {
        if self.link_owner == Port::Bt {
            self.link.take_baud()
        } else {
            None
        }
    }

    /// Bluetooth's session's `HELLO`s (LINK-15.1's proof).
    pub fn bt_hellos(&self) -> u16 {
        self.hellos[Port::Bt.i()]
    }

    /// `REBOOT` accepted on the link session, once (LINK-24).
    pub fn take_reboot(&mut self) -> bool {
        self.link.take_reboot()
    }

    /// `STOCK_RESTORE` accepted on the cable, once, with its seq (BACKUP-7, LINK-8; Bluetooth's session refuses it).
    pub fn take_restore(&mut self) -> Option<u8> {
        self.link.take_restore()
    }

    /// The cable session's `HELLO`s (LINK-11: a new rate stays once one arrives at it).
    pub fn hellos(&self) -> u16 {
        self.hellos[Port::Cable.i()]
    }

    /// A write session's progress (LINK-9), for the Link page.
    pub fn progress(&self) -> Option<u8> {
        self.link.progress()
    }

    /// The link protocol is running on `port` now (TERM-2: for its flow control and the Link status page).
    pub fn link_on(&self, port: Port, now: u32) -> bool {
        self.link_at[port.i()].is_some_and(|t| now.wrapping_sub(t) < link::ACTIVE_MS)
    }

    /// The port carries binary bytes now, a link session's frames or KISS (KISS-6.2, decision 517): no XON/XOFF
    /// goes into it (TERM-13.1, LINK-23), and a 0x11 or 0x13 from it is data.
    pub fn binary(&self, app: &App, port: Port, now: u32) -> bool {
        let kiss = match port {
            Port::Cable => app.set.kiss_on_cable(),
            Port::Bt => app.set.kiss_on_bt(),
        };
        kiss || self.link_on(port, now)
    }

    /// A Bluetooth device is connected, as far as the radio can tell: Bluetooth is on and the device has sent
    /// something within [`BT_IDLE_MS`] (the status bar's icon, SBAR).
    pub fn bt_connected(&self, app: &App, now: u32) -> bool {
        app.set.bt && self.bt_seen && now.wrapping_sub(self.bt_last) < BT_IDLE_MS
    }

    /// PWR-26.2: a live session, for the MCU clock: a link session active on either port (a frame within
    /// `link::ACTIVE_MS`), or a byte (terminal, link or KISS) from the cable, or from a connected Bluetooth device,
    /// within `clocktree::LINK_MS`.
    pub fn live(&self, app: &App, now: u32) -> bool {
        use ferrite_core::clocktree::LINK_MS;
        self.link_on(Port::Cable, now)
            || self.link_on(Port::Bt, now)
            || self.cable_last.is_some_and(|t| now.wrapping_sub(t) < LINK_MS)
            || self.bt_connected(app, now) && now.wrapping_sub(self.bt_last) < LINK_MS
    }
}
