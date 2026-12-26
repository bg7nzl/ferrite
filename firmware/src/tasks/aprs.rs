//! The APRS task (manual chapter 25, roadmap 5b-5d), run by the UI task beside the App and the store it feeds,
//! as the simulators run theirs: frames from the DSP task's decoder go to [`AprsLive`] (the heard list, messages
//! to us into the inbox and the log, acks), and once a second it may give a frame to send (an ack, a digipeat,
//! one of ours, a beacon), which goes out as a data transmission on slot C:
//!
//! 0. APRS-10, APRS-29 (decision 181): the frame waits for a clear moment on the APRS frequency (p-persistence on
//!    C's squelch, [`ClearWait`]) for up to 5 s, else it isn't sent;
//! 1. [`transmit::data_key`]: the automatic transmission's checks (TX-35, APRS-8, APRS-10), then the data key-up
//!    at the APRS power (0 5 6 3, default Low);
//! 2. once the Radio task says slot C is keyed, the frame to the DSP task ([`AFSK_TX`]), which plays it from the TX
//!    delay's flags (the key-up's ramp fits in them);
//! 3. when it's out ([`AFSK_DONE`]), the unkey. A key-up the Radio task refuses, or a frame that never finishes,
//!    unkeys after a timeout.
//!
//! The decoder runs while APRS mode is on (APRS-16), and without it while a slot on a channel flagged APRS is
//! the active one (APRS-22: decode only, nothing sent). With APRS mode off and automatic beacons on (APRS-29),
//! beacons alone go out, on C. Bluetooth KISS waits for roadmap 3d. The digipeater
//! follows 0 5 7 (off by default, APRS-12, APRS-26).

use super::dsp::{Burst, Frame, Heard, AFSK_DONE, AFSK_TX, APRS_RX};
use crate::chan::DSP;
use crate::store::Store;
use ferrite_app::aprs_live::uaprs::kiss;
use ferrite_app::aprs_live::{Clear, ClearWait, KissQueue, CLEAR_WAIT_MS, FRAME_MAX};
use ferrite_app::data::{Data, Event, MsgState, Src};
use ferrite_app::screens::{msgs, transmit};
use ferrite_app::App;
use ferrite_core::audio::{burst_push, BURST_MAX};
use ferrite_core::msg::{DecoderKind, DspCmd, LiveAll};
use ferrite_core::txplan;
use ferrite_ui::text::Buf;

/// APRS mode's slot (APRS-15).
const SLOT_C: u8 = 2;
/// The Radio task keys within this long, or it refused.
const KEY_WAIT_MS: u32 = 1_500;
/// The longest key-up: a KISS burst (KISS-14, `BURST_MAX`, 600 bytes: about 4.8 s at 1200 Bd with bit stuffing at
/// worst) after up to 2.55 s of flags, with margin.
const PLAY_WAIT_MS: u32 = 9_000;
/// KISS-2's TX delay default, 300 ms (the app may change it); the APRS task's own frames use it too.
const TXDELAY_10MS: u8 = 30;

enum Tx {
    Idle,
    /// [`Aprs::frame`] (a `what`) waits for a clear moment (APRS-10, APRS-29).
    Clearing { what: &'static str },
    /// Keyed for [`Aprs::frame`] (a `what`: a beacon goes on APRS-53's Sent page, a KISS frame on the KISS
    /// card's count), waiting for the Radio task; its refusal count when asked (TX-50: a new one is ours).
    Keying { at_ms: u32, what: &'static str, refusals: u8 },
    Playing { at_ms: u32, unkeyed: bool },
}

pub struct Aprs {
    on: bool,
    last_s: u32,
    tx: Tx,
    /// The frame being sent.
    frame: Frame,
    /// The KISS TNC (chapter 26): the port's bytes in, the app's settings, the frames waiting to go (KISS-14), and
    /// their channel access.
    kiss: kiss::Decoder,
    params: kiss::Params,
    kiss_q: KissQueue,
    /// KISS-13: since when the front frame has waited for a clear moment (its 5 s), once it is the one being tried.
    kiss_at: Option<u32>,
    access: kiss::Access,
    clear: ClearWait,
    seed: u32,
}

impl Aprs {
    pub fn new() -> Self {
        let params = kiss::Params { tx_delay: TXDELAY_10MS, ..kiss::Params::default() };
        Aprs { on: false, last_s: u32::MAX, tx: Tx::Idle, frame: Frame { len: 0, txdelay_10ms: 0, fx25: 0, level: 1, b: [0; FRAME_MAX] }, kiss: kiss::Decoder::new(), params, kiss_q: KissQueue::new(), kiss_at: None, access: kiss::Access::default(), clear: ClearWait::default(), seed: 0x2545_F491 }
    }

    /// A byte from the KISS port, the cable or Bluetooth (KISS-6; TERM-2's route on the cable).
    pub fn kiss_in(&mut self, b: u8, locked: bool) {
        let Some(r) = self.kiss.push(b) else { return };
        // KISS-11: port 0; the shortest AX.25 frame is two addresses and a control byte (15). KISS-12: only data
        // acts; settings change `params`, and hardware commands (PTT tests, a frequency set, a save) do nothing
        // KISS-14: behind any already waiting, with the TX delay it came with
        let (port, command, len) = (r.port, r.command, r.data.len());
        match ferrite_app::aprs_live::kiss_frame(&r, &mut self.params) {
            Some(_) if locked => {
                // PIN-11: a frame received behind the power-on PIN is dropped, not queued for unlock.
            }
            Some(d) => {
                // KISS-2.1: never under 100 ms
                let txdelay = ferrite_app::aprs_live::kiss_txdelay(self.params.tx_delay);
                let ok = self.kiss_q.push(d, txdelay);
                let asked = self.params.tx_delay;
                kiss_log(|b| {
                    let _ = ufmt::uwrite!(b, "kiss: frame {} B, txdelay {} ms", d.len(), txdelay as u16 * 10);
                    if asked != txdelay {
                        let _ = ufmt::uwrite!(b, " (raised from {} ms)", asked as u16 * 10);
                    }
                    b.push(b", ");
                    if ok {
                        let _ = ufmt::uwrite!(b, "queued {}", self.kiss_q.len());
                    } else {
                        let _ = ufmt::uwrite!(b, "dropped: queue full ({} so far)", self.kiss_q.dropped());
                    }
                });
            }
            None => kiss_log(|b| {
                let _ = ufmt::uwrite!(b, "kiss: port {} command {} ({} B), not a frame to send", port, command, len);
            }),
        }
    }

    /// A random byte for p-persistence (xorshift).
    fn random(&mut self) -> u8 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 17;
        self.seed ^= self.seed << 5;
        self.seed as u8
    }

    /// PWR-26.15: something waits for this turn now (a frame heard, a KISS frame, one being sent), not only on the
    /// once-a-second turn.
    pub fn due(&self) -> bool {
        self.busy() || !self.kiss_q.is_empty() || !APRS_RX.is_empty()
    }

    /// A frame is being keyed or played: the UI task turns faster meanwhile.
    pub fn busy(&self) -> bool {
        !matches!(self.tx, Tx::Idle)
    }

    /// One turn of the UI task's loop.
    #[inline(never)] // its frames and buffers in its own stack frame, not the UI task's (SBAR-23)
    pub fn poll(&mut self, app: &mut App, store: &Store, live: &LiveAll, dev: &ferrite_core::msg::Device, now_ms: u32) {
        let extra = &store.extra;
        let mark = crate::tasks::dsp::slot_mark();
        extra.aprs.sync_slot_cache(ferrite_core::slot::aprs_cache_ok(mark, crate::tasks::dsp::slot_tail_open()));
        extra.aprs.readings(dev.battery_mv, dev.mcu_temp, app.aprs_freq()); // APRS-54: the values in our position reports
        let me = app.aprs_call(); // APRS-30: callsign and SSID
        extra.set_callsign(me.as_bytes());
        // KISS-6: the cable (0 9 2 3 on KISS, or 0 5 8 on Cable) or Bluetooth (0 5 8, with Bluetooth on).
        let kiss_cable = app.settings().kiss_on_cable();
        let kiss_on = app.kiss_on(); // PWR-24: none in Low Power Mode. KISS-9: C is the APRS slot meanwhile (`App::aprs_c`)
        let send = app.aprs_sending();
        let locked = app.pin_locked(); // PIN-11: nothing keys or replies behind the power-on PIN
        let paused = !locked && app.auto_tx_paused(); // TX-51: HF mode, the scope, the counter, tone search, the satellite screen
        let decode = app.aprs_decoding(); // APRS-22; HF-6.1: off in HF mode
        // KISS-13: a client's frame doesn't outlive KISS (nor wait in Low Power Mode, PWR-24), nor the PIN.
        if !kiss_on || locked {
            self.kiss_q.clear();
        }
        // PIN-11: received frames while locked decode/log as usual but never arm an auto reply or digipeat.
        let rx_cfg = if locked {
            let mut c = extra.cfg();
            c.reply = 0;
            c.digi = 0;
            c
        } else {
            extra.cfg()
        };
        // KISS-13, KISS-14: the front frame's 5 s start once it is the one being tried (the frames ahead have gone).
        self.kiss_at = match (self.kiss_q.is_empty(), self.kiss_at, &self.tx) {
            (true, ..) => None,
            (false, None, Tx::Idle) => Some(now_ms),
            (false, at, _) => at,
        };
        if decode != self.on && DSP.try_send(DspCmd::Decoder(if decode { DecoderKind::Afsk } else { DecoderKind::Off })).is_ok() {
            self.on = decode;
        }
        // Seconds since power-on from the 64-bit count, never going back: `now_ms / 1000` went back to 0 after 49.7
        // days, and our messages being tried (APRS-13.6), a digipeat waiting and the beacon's timer then waited
        // another 49.7 days for the clock to come round (found by fuzz_aprs_clock).
        let now_s = embassy_time::Instant::now().as_secs() as u32;
        // Frames heard (APRS-3, APRS-6), and FX.25 blocks corrected here (APRS-44: 3 to 13 ms of this task's
        // time, not the DSP task's).
        while let Ok(h) = APRS_RX.try_receive() {
            let mut block;
            let (f, fx) = match h {
                Heard::Frame(ref f) => (f.bytes(), None),
                // APRS-56: heard, not decoded; logged only with 0 5 9 8 on, read (no badge: a diagnosis, not news)
                Heard::Miss(m, peak) => {
                    if app.settings().decode_log && ferrite_app::aprs_live::miss_logged(&m) {
                        let mut e = log_event(app.aprs_freq(), b"", b"");
                        ferrite_app::aprs_live::miss_text(&m, peak, &mut e.name, &mut e.text);
                        e.unread = false;
                        store.log(&e);
                    }
                    continue;
                }
                Heard::Fx25(b) => {
                    block = b;
                    let Some(d) = block.decode() else {
                        super::dsp::FX25_FAILED.fetch_add(1, core::sync::atomic::Ordering::Relaxed); // APRS-56
                        if app.settings().decode_log {
                            let mut e = log_event(app.aprs_freq(), b"?", b"Not decoded: FX.25 block, too many errors");
                            e.unread = false;
                            store.log(&e);
                        }
                        continue;
                    };
                    if d.duplicate {
                        extra.aprs.note_fx25(d.frame, d.corrected); // heard plain already
                        continue;
                    }
                    (d.frame, Some(d.corrected))
                }
            };
            if app.kiss_hears() {
                // KISS-4; SAT-14.3: never a frame heard through a satellite
                extra.kiss_heard(); // APRS-17.2: the KISS card's count
                let out = if kiss_cable { &crate::chan::TERM_OUT } else { &crate::chan::BT_OUT };
                // decision 290: held against the DSP task's audio frames, as every thread-mode writer of TERM_OUT
                crate::chan::term_out_locked(|| {
                    kiss::encode(0, f, |b| {
                        out.put(b); // KISS-4; a full ring drops the rest of the frame
                    })
                });
                if kiss_cable {
                    crate::hal::uart::tx_ring(crate::report::UART_CPS, &crate::chan::TERM_OUT);
                }
                crate::chan::TERM_WAKE.signal(());
            }
            // SAT-14.3: heard through a satellite, as with no callsign set (APRS-8): heard and in Traffic, never acked,
            // answered, digipeated or replied to (nothing heard there keys the radio later on the APRS frequency)
            let rx = extra.aprs.receive(f, now_s, app.aprs_rx_call().as_bytes(), &rx_cfg);
            if let Some(n) = fx {
                extra.aprs.note_fx25(f, n);
            }
            // APRS-4: the station's row, when its rule says one is due (the front of the heard list); through the
            // store, so details RAM no longer holds come from its last row (APRS-4.5). SAT-14.3: a station heard
            // through a satellite stays in RAM only, no Heard row written to flash.
            if app.heard_row_stored() {
                if let Some(s) = ferrite_app::data::Data::station(store, 0).filter(|_| rx.row) {
                    store.heard_row(&s);
                }
            }
            // APRS-32: a retry heard again after a power cycle is in the store already (acked all the same).
            if let Some((from, text)) = rx.inbound.filter(|(f, t)| !store.message_heard(f.as_bytes(), rx.inbound_id.as_bytes(), t.as_bytes())) {
                app.notify_message(from.as_bytes(), text.as_bytes()); // INBOX-3.1
                store.message_to_us(from.as_bytes(), text.as_bytes(), rx.inbound_id.as_bytes(), rx.inbound_to.as_bytes());
                store.log(&log_event(app.aprs_freq(), from.as_bytes(), text.as_bytes())); // INBOX-6
            }
            // APRS-6.4: a message to everyone: a quiet toast, and the event log ("To CQ: ...")
            if let Some((from, to, text)) = rx.notice {
                app.notify_notice(from.as_bytes(), to.as_bytes(), text.as_bytes());
                let mut t = ferrite_ui::text::Buf::<80>::new();
                t.push(b"To ");
                t.push(to.as_bytes());
                t.push(b": ");
                t.push(text.as_bytes());
                store.log(&log_event(app.aprs_freq(), from.as_bytes(), t.as_bytes()));
            }
            if let Some((peer, text, st)) = rx.state {
                store.message_state(peer.as_bytes(), text.as_bytes(), st);
                if st == MsgState::Rejected {
                    msgs::rejected(app, peer.as_bytes()); // APRS-34
                }
            }
            if let Some(by) = rx.echo {
                msgs::digipeated(app, by.as_bytes()); // APRS-36
                store.log(&log_event(app.aprs_freq(), by.as_bytes(), b"digipeated our frame")); // APRS-36.1: findable later
            }
            if rx.changed || rx.state.is_some() {
                extra.changed();
            }
        }
        // APRS-57: the auto reply, once its delay is up: one of our messages, stored and tried as any (APRS-13);
        // none without room for it (APRS-13.3) or a callsign to send as (APRS-8).
        if !locked {
            if let Some(to) = extra.aprs.reply_now(now_s) {
                let cfg = extra.cfg();
                if !me.is_empty() && extra.aprs.room() && store.message_in(false, to.as_bytes(), cfg.reply_text(), 0) {
                    extra.aprs.send(to.as_bytes(), cfg.reply_text());
                }
            }
        }
        let mut out = [0u8; FRAME_MAX];
        // PIN-11: `send` is Nothing, so the APRS turn drops owed acks, a digipeat, Beacon now and the beacon after
        // voice (not our persistent message queue). Do it every turn while locked, even while a key-up/play out is
        // draining, so nothing queued meanwhile can go out when the PIN clears mid-second.
        if locked {
            self.last_s = now_s;
            let cfg = extra.cfg();
            let t = extra.aprs.tick(now_s, send, true, me.as_bytes(), app.beacon_fix(extra.fix()), &cfg, &mut out);
            for (peer, text, st) in t.states.into_iter().flatten() {
                store.message_state(peer.as_bytes(), text.as_bytes(), st);
            }
            if t.changed {
                extra.changed();
            }
        }
        match &self.tx {
            Tx::Clearing { .. } if locked => self.tx = Tx::Idle,
            Tx::Keying { .. } if locked => {
                transmit::data_unkey(app, SLOT_C); // stop any key-up at once
                self.tx = Tx::Idle;
            }
            Tx::Playing { at_ms, unkeyed } if locked => {
                let (at_ms, unkeyed) = (*at_ms, *unkeyed);
                if !unkeyed {
                    transmit::data_unkey(app, SLOT_C); // unkey at once, once
                    self.tx = Tx::Playing { at_ms, unkeyed: true };
                }
                // Keep Playing until the DSP's AFSK_DONE or the existing timeout, so a frame after unlock cannot
                // overlap the old AFSK still draining. No second unkey.
                let done = AFSK_DONE.try_take().is_some();
                if done || now_ms.wrapping_sub(at_ms) > PLAY_WAIT_MS {
                    let ms = now_ms.wrapping_sub(at_ms);
                    kiss_log(|b| {
                        let _ = ufmt::uwrite!(b, "aprs: played in {} ms{}", ms, if done { "" } else { ", timed out" });
                    });
                    self.tx = Tx::Idle;
                }
            }
            // APRS-10.1: APRS mode or beacons turned off (or Low Power Mode, or KISS) while it waited: dropped,
            // never keyed on C's own channel.
            &Tx::Clearing { what } if !send.may_send(what) => self.tx = Tx::Idle,
            // TX-51.2: an ack or a digipeat would be stale once the mode ends: dropped
            &Tx::Clearing { what: "Ack" | "Digipeat" } if paused => self.tx = Tx::Idle,
            // TX-24.2: another key-up under way (an SSTV picture, PTT): waited out, not timed against the channel;
            // TX-51.1: so is HF mode, the scope, the counter, tone search or the satellite screen
            Tx::Clearing { .. } if app.tx_busy() || paused => {}
            &Tx::Clearing { what } => {
                let busy = live.slots[SLOT_C as usize].carrier; // SQL-13.1
                let r = self.random();
                match self.clear.poll(now_ms, busy, r) {
                    Clear::Wait => {}
                    Clear::Send => {
                        self.tx = if transmit::data_key(app, SLOT_C, extra.cfg().power, what.as_bytes()) { Tx::Keying { at_ms: now_ms, what, refusals: live.tx.refusals } } else { Tx::Idle };
                    }
                    Clear::GiveUp => {
                        let w = what.as_bytes();
                        transmit::not_sent(app, w, b"channel busy");
                        store.log(&log_event(app.aprs_freq(), w, b"not sent: channel busy"));
                        self.tx = Tx::Idle;
                    }
                }
            }
            &Tx::Keying { at_ms, what, refusals } => {
                if live.tx.keyed && live.tx.slot == SLOT_C {
                    // KISS-14: the client's frames waiting now, as many as one key-up takes, back to back
                    let mut out = Burst { len: 0, txdelay_10ms: self.frame.txdelay_10ms, fx25: self.frame.fx25, level: self.frame.level, b: [0; BURST_MAX] };
                    let mut frames = 1;
                    if what == "KISS" {
                        if let Some((used, n, txdelay)) = self.kiss_q.pop_burst(&mut out.b) {
                            (out.len, out.txdelay_10ms, out.fx25, out.level, frames) = (used as u16, txdelay, 0, 1, n);
                        }
                    } else if let Some(used) = burst_push(&mut out.b, 0, self.frame.bytes()) {
                        out.len = used as u16;
                    }
                    if out.len == 0 {
                        // KISS turned off while keying: nothing left to send
                        transmit::data_unkey(app, SLOT_C);
                        self.tx = Tx::Idle;
                        return;
                    }
                    AFSK_TX.signal(out);
                    if what == "Beacon" {
                        extra.aprs.beacon_sent(now_s); // APRS-53: on the Sent page
                        extra.changed();
                    }
                    if what == "KISS" {
                        for _ in 0..frames {
                            extra.kiss_sent(); // APRS-17.2: frames that go out, not ones only asked for
                        }
                        kiss_log(|b| {
                            let _ = ufmt::uwrite!(b, "kiss: keyed after {} ms, playing {} frames, {} B, txdelay {} ms", now_ms.wrapping_sub(at_ms), frames, out.len, out.txdelay_10ms as u16 * 10);
                        });
                    }
                    self.tx = Tx::Playing { at_ms: now_ms, unkeyed: false };
                } else if let Some(why) = transmit::data_refused(&live.tx, refusals) {
                    // TX-50: the Radio task refused it (duty limit, battery, busy channel, calibration ...): said,
                    // and our own frames logged, as a frame the channel kept busy is; never counted as sent
                    transmit::data_unkey(app, SLOT_C);
                    let why = transmit::short(why).as_bytes();
                    transmit::not_sent(app, what.as_bytes(), why);
                    if what == "KISS" {
                        self.kiss_q.drop_front(); // as a frame refused always was: the client resends as it sees fit
                        kiss_log(|b| {
                            b.push(b"kiss: not sent: ");
                            b.push(why);
                        });
                    }
                    if what != "KISS" {
                        let mut t = Buf::<48>::new();
                        t.push(b"not sent: ");
                        t.push(why);
                        store.log(&log_event(app.aprs_freq(), what.as_bytes(), t.as_bytes()));
                    }
                    self.tx = Tx::Idle;
                } else if now_ms.wrapping_sub(at_ms) > KEY_WAIT_MS {
                    transmit::data_unkey(app, SLOT_C); // refused by the Radio task (its toast says why)
                    if what == "KISS" {
                        self.kiss_q.drop_front();
                        kiss_log(|b| b.push(b"kiss: not keyed within 1.5 s"));
                    }
                    self.tx = Tx::Idle;
                }
            }
            Tx::Playing { at_ms, unkeyed } => {
                let done = AFSK_DONE.try_take().is_some();
                if done || now_ms.wrapping_sub(*at_ms) > PLAY_WAIT_MS {
                    let ms = now_ms.wrapping_sub(*at_ms);
                    kiss_log(|b| {
                        let _ = ufmt::uwrite!(b, "aprs: played in {} ms{}", ms, if done { "" } else { ", timed out" });
                    });
                    if !*unkeyed {
                        transmit::data_unkey(app, SLOT_C);
                    }
                    self.tx = Tx::Idle;
                }
            }
            // KISS-2: the app's frame, exempt from the 30 s spacing, once the channel is clear (p-persistence).
            // KISS-13: a frame the channel stays busy for gives up after APRS-10's 5 s (the client resends as it
            // sees fit), so it neither waits for ever nor holds back the frames after it.
            // TX-51.3 (HF-7): one that waited out a paused mode is refused with the reason.
            // KISS-14: the next frame then has its own 5 s.
            Tx::Idle if kiss_on && self.kiss_at.is_some_and(|t| now_ms.wrapping_sub(t) >= CLEAR_WAIT_MS) => {
                self.kiss_q.drop_front();
                self.kiss_at = None;
                kiss_log(|b| b.push(b"kiss: not sent: no clear moment in 5 s"));
                if let Some(why) = app.auto_tx_pause() {
                    transmit::not_sent(app, b"KISS", why.as_bytes());
                }
            }
            // TX-51.3: and while automatic transmissions are paused it just waits (within KISS-13's 5 s).
            Tx::Idle if !locked && kiss_on && !self.kiss_q.is_empty() && !app.tx_busy() && !paused => {
                let busy = live.slots[SLOT_C as usize].carrier; // SQL-13.1
                let r = self.random();
                // KISS-14: the frames stay queued until the key-up: those that come meanwhile go with them. KISS
                // frames go as they came: plain AX.25 (APRS-45), at Mid (APRS-49 is for our own).
                if self.access.may_send(&self.params, now_ms, busy, r) {
                    self.kiss_at = None;
                    if transmit::data_key(app, SLOT_C, extra.cfg().power, b"KISS") {
                        self.tx = Tx::Keying { at_ms: now_ms, what: "KISS", refusals: live.tx.refusals };
                    } else {
                        self.kiss_q.drop_front();
                        kiss_log(|b| b.push(b"kiss: not sent: the transmit checks refused it"));
                    }
                }
            }
            // TX-51.1, TX-51.2: paused, beacons and our messages wait for the mode's end; acks and digipeats go
            Tx::Idle if paused && now_s != self.last_s => {
                self.last_s = now_s;
                extra.aprs.paused();
            }
            Tx::Idle if now_s != self.last_s => {
                self.last_s = now_s;
                let relay_ok = txplan::relay_ok(app.tuned_freq(app.active()), app.aprs_freq());
                let cfg = extra.cfg();
                let t = extra.aprs.tick(now_s, send, relay_ok, me.as_bytes(), app.beacon_fix(extra.fix()), &cfg, &mut out);
                for (peer, text, st) in t.states.into_iter().flatten() {
                    store.message_state(peer.as_bytes(), text.as_bytes(), st);
                }
                if t.changed {
                    extra.changed();
                }
                if t.len > 0 {
                    // APRS-45: our own frames as FX.25 when 0 5 9 5 says so (a digipeat goes out plain).
                    // APRS-48, APRS-49: 0 5 9 3's delay and 0 5 9 4's level for our own frames (KISS's frames keep the host's)
                    self.frame = Frame { len: t.len as u16, txdelay_10ms: cfg.txdelay_10ms(), fx25: cfg.fx25_for(t.what), level: cfg.tx_level.min(2), b: [0; FRAME_MAX] };
                    self.frame.b[..t.len].copy_from_slice(&out[..t.len]);
                    self.clear.start(now_ms);
                    self.tx = Tx::Clearing { what: t.what };
                } else if let Some(why) = match t.what {
                    "Beacon: no position" => Some(&b"no position"[..]),
                    "Beacon: old fix" => Some(&b"fix too old"[..]),
                    _ => None,
                } {
                    // GPS-33: a beacon not sent is said and logged (one waiting for a fresh fix says nothing yet).
                    transmit::not_sent(app, b"Beacon", why);
                    store.log(&log_event(app.aprs_freq(), b"Beacon not sent", why));
                }
            }
            Tx::Idle => {}
        }
    }
}

/// The cable log's KISS lines (TERM-28, bench builds only; ferrite#343): each frame from the client, and what
/// became of it.
fn kiss_log(f: impl FnOnce(&mut Buf<96>)) {
    crate::bringup::linef(f);
}

fn log_event(freq: ferrite_core::freq::Freq10, name: &[u8], text: &[u8]) -> Event {
    Event { part: 0, src: Src::Aprs, ago_s: 0, freq, slot: SLOT_C, unread: true, id: 0, x: 0, y: 0, pos: None, name: Buf::from(name), text: Buf::from(text) }
}
