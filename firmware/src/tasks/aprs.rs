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
use ferrite_app::aprs_live::{AprsLive, Clear, ClearWait, DecoderSync, KissQueue, CLEAR_WAIT_MS, FRAME_MAX};
use ferrite_app::ports::Ports;
use ferrite_app::data::{Data, Event, MsgState, Pos, Src};
use ferrite_app::screens::{msgs, transmit};
use ferrite_app::App;
use ferrite_core::audio::{burst_push, BURST_MAX};
use ferrite_core::decoders::DecoderPool;
use ferrite_core::freq::Freq10;
use ferrite_core::msg::{DecoderKind, DspCmd, LiveAll};
use core::sync::atomic::Ordering::{Acquire, Release};
use ferrite_core::slot::{SendTag, SendTokens, SlotOwner};
use ferrite_core::txplan;
use ferrite_ui::text::Buf;

/// APRS mode's slot (APRS-15).
const SLOT_C: u8 = 2;
/// The last 8 bytes of a beacon frame's buffer, past its length: its real-GPS position for `BEACON_LOG`.
const BCN_AT: usize = FRAME_MAX - 8;
/// The Radio task keys within this long, or it refused.
const KEY_WAIT_MS: u32 = 1_500;
/// The longest key-up: a KISS burst (KISS-14, `BURST_MAX`, 600 bytes: about 4.8 s at 1200 Bd with bit stuffing at
/// worst) after up to 2.55 s of flags, with margin.
const PLAY_WAIT_MS: u32 = 9_000;
/// KISS-2's TX delay default, 300 ms (the app may change it); the APRS task's own frames use it too.
const TXDELAY_10MS: u8 = 30;

enum Tx {
    Idle,
    /// [`Aprs::frame`] (a `what`) waits for a clear moment (APRS-10, APRS-29); `sat` is the uplink snapshotted
    /// with the frame's path at framing (None: framed out of the pass) (F4).
    Clearing { what: &'static str, sat: Option<Freq10> },
    /// Keyed for [`Aprs::frame`] (a `what`: a beacon goes on APRS-53's Sent page, a KISS frame on the KISS
    /// card's count), waiting for the Radio task; its refusal count when asked (TX-50: a new one is ours).
    Keying { at_ms: u32, what: &'static str, refusals: u8 },
    Playing { at_ms: u32, unkeyed: bool, tag: SendTag, unkey_base: Option<u32> },
}

/// The APRS arm's state area at offset 0 of [`DecoderPool::aprs_state_ptr`]: the `AprsLive` the store's
/// `RadioData` binds to, followed by the UI's APRS task. Both are pure RAM state, discarded when another
/// owner takes the slot and rebuilt by the shared restore helper when APRS returns.
#[repr(C, align(8))]
pub struct AprsSlotState {
    pub live: AprsLive,
    pub task: Aprs,
}

const _: () = assert!(core::mem::offset_of!(AprsSlotState, live) == 0);
const _: () = assert!(core::mem::align_of::<AprsSlotState>() <= 8);
const _: () = assert!(core::mem::size_of::<AprsSlotState>() <= DecoderPool::aprs_state_len());
const _: () = assert!(!core::mem::needs_drop::<AprsSlotState>());

impl AprsSlotState {
    /// Build both embedded states in place (boot, before any task touches the APRS arm).
    ///
    /// # Safety
    /// `dst` must point to uninitialised, 8-aligned storage for an `AprsSlotState` that is not aliased.
    pub unsafe fn init_in_place(dst: *mut core::mem::MaybeUninit<Self>) {
        let p = dst.cast::<Self>();
        // SAFETY: the caller gives uninitialised storage; both fields are written once in place.
        unsafe {
            AprsLive::init_in_place(core::ptr::addr_of_mut!((*p).live).cast::<core::mem::MaybeUninit<AprsLive>>());
            Aprs::init_in_place(core::ptr::addr_of_mut!((*p).task).cast::<core::mem::MaybeUninit<Aprs>>());
        }
    }
}

pub struct Aprs {
    /// The decoder request last sent to the DSP (unknown after boot/restore, so the first poll sends the
    /// current `aprs_decoding()` state explicitly even when decoding is off).
    on: DecoderSync,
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
    /// Per-send tokens for AFSK signals in this session (isolated by the tag's epoch too).
    tokens: SendTokens,
}

impl Aprs {
    /// Write a fresh APRS task state into uninitialised storage (no large stack temporary).
    ///
    /// # Safety
    /// `dst` must point to uninitialised, aligned storage for an `Aprs` that is not aliased.
    pub unsafe fn init_in_place(dst: *mut core::mem::MaybeUninit<Self>) {
        let p = dst.cast::<Self>();
        // SAFETY: every field is written directly (no old bytes read) and the struct has no drop glue.
        unsafe {
            core::ptr::write(core::ptr::addr_of_mut!((*p).on), DecoderSync::new());
            core::ptr::write(core::ptr::addr_of_mut!((*p).last_s), u32::MAX);
            core::ptr::write(core::ptr::addr_of_mut!((*p).tx), Tx::Idle);
            let fr = core::ptr::addr_of_mut!((*p).frame);
            core::ptr::write(core::ptr::addr_of_mut!((*fr).len), 0);
            core::ptr::write(core::ptr::addr_of_mut!((*fr).txdelay_10ms), 0);
            core::ptr::write(core::ptr::addr_of_mut!((*fr).fx25), 0);
            core::ptr::write(core::ptr::addr_of_mut!((*fr).level), 1);
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*fr).b).cast::<u8>(), 0, FRAME_MAX);
            core::ptr::write(core::ptr::addr_of_mut!((*p).kiss), kiss::Decoder::new());
            core::ptr::write(core::ptr::addr_of_mut!((*p).params), kiss::Params { tx_delay: TXDELAY_10MS, ..kiss::Params::default() });
            KissQueue::init_in_place(core::ptr::addr_of_mut!((*p).kiss_q).cast::<core::mem::MaybeUninit<KissQueue>>());
            core::ptr::write(core::ptr::addr_of_mut!((*p).kiss_at), None);
            core::ptr::write(core::ptr::addr_of_mut!((*p).access), kiss::Access::default());
            core::ptr::write(core::ptr::addr_of_mut!((*p).clear), ClearWait::default());
            core::ptr::write(core::ptr::addr_of_mut!((*p).seed), 0x2545_F491);
            core::ptr::write(core::ptr::addr_of_mut!((*p).tokens), SendTokens::new());
        }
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
        self.on.unknown() || self.busy() || !self.kiss_q.is_empty() || !APRS_RX.is_empty()
    }

    /// A frame is being keyed or played: the UI task turns faster meanwhile.
    pub fn busy(&self) -> bool {
        !matches!(self.tx, Tx::Idle)
    }

    /// T4: an APRS abort normalized the DSP's local decoder request to Off while the arm was not open; reset the
    /// sync so the next poll re-sends the current `aprs_decoding()` state once the arm is `Open` again (decoding on
    /// or off), so a same-epoch abort resume never leaves AFSK silently stopped.
    pub fn reset_decoder_sync(&mut self) {
        self.on.reset();
    }

    /// One turn of the UI task's loop.
    #[inline(never)] // its frames and buffers in its own stack frame, not the UI task's (SBAR-23)
    pub fn poll(&mut self, app: &mut App, store: &Store, live: &LiveAll, dev: &ferrite_core::msg::Device, now_ms: u32) {
        let extra = &store.extra;
        let Some(aprs) = extra.aprs_live() else { return };
        aprs.readings(dev.battery_mv, dev.mcu_temp, app.aprs_freq()); // APRS-54: the values in our position reports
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
        if self.on.needs(decode) && DSP.try_send(DspCmd::Decoder(if decode { DecoderKind::Afsk } else { DecoderKind::Off })).is_ok() {
            self.on.sent(decode);
        }
        let now_s = mono_s();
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
                        aprs.note_fx25(d.frame, d.corrected); // heard plain already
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
            let rx = aprs.receive(f, now_s, app.aprs_rx_call().as_bytes(), &rx_cfg);
            if let Some(n) = fx {
                aprs.note_fx25(f, n);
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
            if let Some(to) = aprs.reply_now(now_s) {
                let cfg = extra.cfg();
                if !me.is_empty() && aprs.room() && store.message_in(false, to.as_bytes(), cfg.reply_text(), 0) {
                    aprs.send(to.as_bytes(), cfg.reply_text());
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
            let t = aprs.tick(now_s, send, true, me.as_bytes(), app.beacon_fix(extra.fix()), &cfg, &mut out);
            for (peer, text, st) in t.states.into_iter().flatten() {
                store.message_state(peer.as_bytes(), text.as_bytes(), st);
            }
            if t.changed {
                extra.changed();
            }
        }
        match &self.tx {
            // PWR-24: Low Power Mode turns APRS off; an in-flight key-up or burst is stopped safely, never left
            // keyed or audible. The Playing arm waits only for the DSP's DAC loop to stop (no `AFSK_DONE(true)`
            // is produced for it), then goes Idle. Checked before the PIN path so a locked radio in Low Power Mode
            // still stops its DAC.
            Tx::Clearing { .. } if app.low_power() => self.tx = Tx::Idle,
            Tx::Keying { .. } if app.low_power() => {
                transmit::data_unkey(app, SLOT_C);
                self.tx = Tx::Idle;
            }
            Tx::Playing { at_ms, unkeyed, tag, .. } if app.low_power() => {
                let (at_ms, unkeyed, tag) = (*at_ms, *unkeyed, *tag);
                if !unkeyed {
                    let base = unkey_now(app);
                    self.tx = Tx::Playing { at_ms, unkeyed: true, tag, unkey_base: Some(base) };
                }
                abort_play();
                if !play_active() {
                    drain_io(); // discard any burst still waiting in AFSK_TX
                    self.tx = Tx::Idle;
                    clear_play_abort_if_open_aprs();
                }
            }
            Tx::Clearing { .. } if locked => self.tx = Tx::Idle,
            Tx::Keying { .. } if locked => {
                transmit::data_unkey(app, SLOT_C); // stop any key-up at once
                self.tx = Tx::Idle;
            }
            Tx::Playing { at_ms, unkeyed, tag, .. } if locked => {
                let (at_ms, unkeyed, tag) = (*at_ms, *unkeyed, *tag);
                if !unkeyed {
                    let base = unkey_now(app); // unkey at once, once
                    self.tx = Tx::Playing { at_ms, unkeyed: true, tag, unkey_base: Some(base) };
                }
                // Keep Playing until the DSP's AFSK_DONE or the existing timeout, so a frame after unlock cannot
                // overlap the old AFSK still draining. No second unkey.
                let done = take_done(tag);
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
            &Tx::Clearing { what, .. } if !send.may_send(what) => self.tx = Tx::Idle,
            // TX-51.2: an ack or a digipeat would be stale once the mode ends: dropped
            &Tx::Clearing { what: "Ack" | "Digipeat", .. } if paused => self.tx = Tx::Idle,
            // TX-24.2: another key-up under way (an SSTV picture, PTT): waited out, not timed against the channel;
            // TX-51.1: so is HF mode, the scope, the counter, tone search or the satellite screen
            Tx::Clearing { .. } if app.tx_busy() || paused => {}
            &Tx::Clearing { what, sat } => {
                let busy = live.slots[SLOT_C as usize].carrier; // SQL-13.1
                let r = self.random();
                match self.clear.poll(now_ms, busy, r) {
                    Clear::Wait => {}
                    Clear::Send => {
                        app.set_key_sat(sat);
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
                        set_tx_active(false);
                        return;
                    }
                    let Some(epoch) = slot_restored_epoch() else {
                        // The arm is no longer this open APRS session: never start a burst into a changing slot.
                        transmit::data_unkey(app, SLOT_C);
                        self.tx = Tx::Idle;
                        set_tx_active(false);
                        return;
                    };
                    let tag = SendTag::new(epoch, self.tokens.take());
                    clear_play_abort_if_open_aprs();
                    AFSK_TX.signal((tag, out));
                    if what == "Beacon" {
                        aprs.beacon_sent(now_s); // APRS-53: on the Sent page
                        // BEACON_LOG: only a real GPS fix, stamped by the GPS-owned clock. Its position rides in
                        // the frame buffer's spare tail (past `len`), set when the beacon was framed.
                        let tail = &self.frame.b[BCN_AT..];
                        let lat = i32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
                        let lon = i32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
                        if self.frame.len as usize <= BCN_AT && (lat != i32::MIN || lon != i32::MIN) && app.clock_owner() == ferrite_core::utc::ClockOwner::GpsOwned {
                            if let Some(rec) = app.utc_ms_now().and_then(|ms| ferrite_core::beaconlog::encode(ms, lat, lon)) {
                                store.beacon_log_submit(rec);
                            }
                        }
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
                    self.tx = Tx::Playing { at_ms: now_ms, unkeyed: false, tag, unkey_base: None };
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
            Tx::Playing { at_ms, unkeyed, tag, .. } => {
                let (at_ms, unkeyed, tag) = (*at_ms, *unkeyed, *tag);
                let done = take_done(tag);
                if done || now_ms.wrapping_sub(at_ms) > PLAY_WAIT_MS {
                    let ms = now_ms.wrapping_sub(at_ms);
                    kiss_log(|b| {
                        let _ = ufmt::uwrite!(b, "aprs: played in {} ms{}", ms, if done { "" } else { ", timed out" });
                    });
                    if !unkeyed {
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
                aprs.paused();
            }
            Tx::Idle if now_s != self.last_s => {
                self.last_s = now_s;
                let relay_ok = txplan::relay_ok(app.tuned_freq(app.active()), app.aprs_freq());
                let cfg = extra.cfg();
                let fix = app.beacon_fix(extra.fix());
                let bcn = fix.filter(|f| !f.phone && f.age_s != ferrite_app::gpsdata::FIXED_AGE).map(|f| f.pos);
                let sat = app.aprs_sat_active();
                let sat_up = sat.then(|| app.aprs_sat_tx_freq());
                let t = aprs.tick_path(now_s, send, relay_ok, me.as_bytes(), fix, &cfg, sat, &mut out);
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
                    if t.what == "Beacon" && t.len <= BCN_AT {
                        let p = bcn.unwrap_or(Pos { lat: i32::MIN, lon: i32::MIN });
                        self.frame.b[BCN_AT..BCN_AT + 4].copy_from_slice(&p.lat.to_le_bytes());
                        self.frame.b[BCN_AT + 4..BCN_AT + 8].copy_from_slice(&p.lon.to_le_bytes());
                    }
                    self.clear.start(now_ms);
                    self.tx = Tx::Clearing { what: t.what, sat: sat_up };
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
        set_tx_active(!matches!(self.tx, Tx::Idle));
    }

    /// T3: cancel an in-flight APRS transmission during a slot abort. Only a data key-up this task owns is
    /// unkeyed (never another source's PTT/cross-band key-up); a Playing burst also asks DSP to stop the DAC loop.
    /// The Radio unkey acknowledgement base is handed to the shared abort control so the UI can wait for it.
    pub fn abort_tx(&mut self, app: &mut App) {
        let active = !matches!(self.tx, Tx::Idle);
        if !active {
            set_tx_active(false);
            return;
        }
        match &self.tx {
            Tx::Idle => {}
            Tx::Clearing { .. } => {
                abort_unkey_not_needed();
            }
            Tx::Keying { .. } => {
                if app.data_keyed() {
                    let base = unkey_now(app);
                    abort_unkey_wait(base);
                } else {
                    abort_unkey_not_needed();
                }
            }
            Tx::Playing { unkeyed, unkey_base, .. } => {
                abort_play();
                if !*unkeyed && app.data_keyed() {
                    let base = unkey_now(app);
                    abort_unkey_wait(base);
                } else if let Some(base) = *unkey_base {
                    abort_unkey_wait(base);
                } else {
                    abort_unkey_not_needed();
                }
            }
        }
        self.tx = Tx::Idle;
        set_tx_active(false);
    }
}

/// Queue the APRS data unkey and return the Radio acknowledgement counter before it.
fn unkey_now(app: &mut App) -> u32 {
    let base = crate::tasks::radio::DATA_UNKEYS.load(core::sync::atomic::Ordering::Acquire);
    transmit::data_unkey(app, SLOT_C);
    base
}

/// Accept only the completion belonging to `tag` (stale earlier sends are discarded).
fn take_done(tag: SendTag) -> bool {
    loop {
        match AFSK_DONE.try_take() {
            None => return false,
            Some(ok) => {
                let done = SendTag::new(
                    crate::tasks::dsp::AFSK_DONE_EPOCH.load(Acquire),
                    crate::tasks::dsp::AFSK_DONE_TOKEN.load(Acquire),
                );
                if tag.accepts_done(done) {
                    return ok;
                }
            }
        }
    }
}

// T3 abort control helpers run in the UI/APRS task (slow flash); the shared atomics live in `dsp` (out of the
// slot) and the DSP task reads only the few it needs on its own path.
fn owner_from_u8(v: u8) -> SlotOwner {
    match v {
        0 => SlotOwner::Aprs,
        2 => SlotOwner::Dsc,
        3 => SlotOwner::Sstv,
        4 => SlotOwner::Acars,
        5 => SlotOwner::Ftx,
        _ => SlotOwner::None,
    }
}

/// The APRS task has a transmission active (written at the end of its poll and on abort cleanup).
pub fn tx_active() -> bool {
    crate::tasks::dsp::APRS_ABORT_FLAGS.load(Acquire) & crate::tasks::dsp::APRS_TX_BIT != 0
}

fn set_tx_active(on: bool) {
    if on {
        crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_or(crate::tasks::dsp::APRS_TX_BIT, Release);
    } else {
        crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_and(!crate::tasks::dsp::APRS_TX_BIT, Release);
    }
}

fn play_active() -> bool {
    crate::tasks::dsp::APRS_PLAY_ACTIVE.load(Acquire)
}

/// Stop the AFSK DAC loop and discard any waiting burst (Low Power Mode / abort cleanup).
fn abort_play() {
    crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_or(crate::tasks::dsp::ABORT_AFSK, Release);
}

/// Power off: stop the AFSK DAC loop at once (the Radio task's Shutdown unkeys the transmitter).
pub fn abort_play_for_power_off() {
    crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_or(crate::tasks::dsp::ABORT_AFSK, Release);
    crate::chan::TERM_WAKE.signal(());
}

fn clear_play_abort_if_open_aprs() {
    if slot_restored_epoch().is_some() {
        crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_and(!crate::tasks::dsp::ABORT_AFSK, Release);
    }
}

/// Drain the out-of-slot APRS channels so no old frame/burst/done reaches another owner or a new session.
pub fn drain_io() {
    APRS_RX.clear();
    let _ = AFSK_TX.try_take();
    let _ = AFSK_DONE.try_take();
}

fn reset_slot_io() {
    drain_io();
    crate::tasks::dsp::APRS_PLAY_ACTIVE.store(false, Release);
    crate::tasks::dsp::APRS_ABORT_FLAGS.store(0, Release);
    crate::tasks::dsp::APRS_ABORT_TARGET.store(SlotOwner::Aprs as u8, Release);
    crate::tasks::dsp::APRS_ABORT_FAILED_TARGET.store(SlotOwner::Aprs as u8, Release);
    crate::tasks::dsp::APRS_ABORT_UNKEY_OK.store(false, Release);
    crate::tasks::dsp::APRS_ABORT_UNKEY_PENDING.store(false, Release);
    crate::tasks::dsp::APRS_ABORT_UNKEY_BASE.store(0, Release);
}

/// Safe exit confirmed (both in the UI's view): drain stale APRS signals and let the DSP complete the switch.
pub fn set_abort_safe() {
    drain_io();
    crate::tasks::dsp::APRS_ABORT_FLAGS.store(0, Release);
}

/// Safe exit confirmed: the APRS task cancelled its send, the DAC loop is stopped and Radio acknowledged unkey.
pub fn abort_ready() -> bool {
    !tx_active()
        && !play_active()
        && crate::tasks::dsp::APRS_ABORT_UNKEY_OK.load(Acquire)
        && !crate::tasks::dsp::APRS_ABORT_UNKEY_PENDING.load(Acquire)
}

pub fn set_abort_target(owner: SlotOwner) {
    crate::tasks::dsp::APRS_ABORT_TARGET.store(owner as u8, Release);
}

/// Enter (or update) the bounded APRS abort from the UI task; returns true when it newly began.
pub fn request_aprs_abort(target: SlotOwner) -> bool {
    let mark = crate::tasks::dsp::slot_mark();
    if mark.owner != SlotOwner::Aprs {
        return false;
    }
    match mark.phase {
        ferrite_core::slot::SlotPhase::Open => {
            if !crate::tasks::dsp::begin_aprs_abort(target) {
                return false;
            }
            set_abort_target(target);
            crate::tasks::dsp::APRS_ABORT_UNKEY_OK.store(false, Release);
            crate::tasks::dsp::APRS_ABORT_UNKEY_PENDING.store(false, Release);
            crate::tasks::dsp::APRS_ABORT_UNKEY_BASE.store(0, Release);
            crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_and(!crate::tasks::dsp::ABORT_FAILED, Release);
            crate::tasks::dsp::slot_retry();
            true
        }
        ferrite_core::slot::SlotPhase::Aborting => {
            set_abort_target(target);
            crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_or(crate::tasks::dsp::ABORT_AFSK, Release);
            crate::chan::TERM_WAKE.signal(());
            false
        }
        _ => false,
    }
}

pub fn abort_failed_target() -> SlotOwner {
    owner_from_u8(crate::tasks::dsp::APRS_ABORT_FAILED_TARGET.load(Acquire))
}

pub fn abort_target_owner() -> SlotOwner {
    owner_from_u8(crate::tasks::dsp::APRS_ABORT_TARGET.load(Acquire))
}

fn abort_unkey_wait(base: u32) {
    crate::tasks::dsp::APRS_ABORT_UNKEY_BASE.store(base, Release);
    crate::tasks::dsp::APRS_ABORT_UNKEY_PENDING.store(true, Release);
    crate::tasks::dsp::APRS_ABORT_UNKEY_OK.store(false, Release);
}

fn abort_unkey_not_needed() {
    if !crate::tasks::dsp::APRS_ABORT_UNKEY_PENDING.load(Acquire) {
        crate::tasks::dsp::APRS_ABORT_UNKEY_OK.store(true, Release);
    }
}

pub fn abort_unkey_pending() -> bool {
    crate::tasks::dsp::APRS_ABORT_UNKEY_PENDING.load(Acquire)
}

pub fn abort_unkey_base() -> u32 {
    crate::tasks::dsp::APRS_ABORT_UNKEY_BASE.load(Acquire)
}

pub fn abort_unkey_confirm() {
    crate::tasks::dsp::APRS_ABORT_UNKEY_PENDING.store(false, Release);
    crate::tasks::dsp::APRS_ABORT_UNKEY_OK.store(true, Release);
}

/// The bounded abort wait expired: keep the APRS arm/epoch and publish the explicit failure phase.
pub fn fail_abort(target: SlotOwner) {
    if crate::tasks::dsp::slot_abort_failed() {
        crate::tasks::dsp::APRS_ABORT_TARGET.store(target as u8, Release);
        crate::tasks::dsp::APRS_ABORT_FAILED_TARGET.store(target as u8, Release);
        crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_or(crate::tasks::dsp::ABORT_FAILED, Release);
        crate::chan::TERM_WAKE.signal(());
    }
}

/// A new user target requested during AbortFailed re-enters the bounded abort wait (never automatic).
pub fn retry_abort(target: SlotOwner) {
    if crate::tasks::dsp::slot_retry_abort() {
        set_abort_target(target);
        crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_and(!crate::tasks::dsp::ABORT_FAILED, Release);
        crate::tasks::dsp::APRS_ABORT_FLAGS.fetch_or(crate::tasks::dsp::ABORT_AFSK, Release);
        crate::chan::TERM_WAKE.signal(());
    }
}

/// Pointer to the APRS arm's slot state. The pointer is stable for the life of `SLOT`; dereference it only
/// while the APRS arm is open and its UI restore is complete (or while the UI task holds `SLOT_UI` restoring it).
pub fn slot_state_ptr() -> *mut AprsSlotState {
    crate::tasks::dsp::aprs_state_ptr().cast()
}

/// The restored APRS arm's current epoch (Open + Aprs), for `AprsRef`'s cross-check against the single slot
/// snapshot. Lives in the slow APRS task section (UI-only).
pub fn slot_restored_epoch() -> Option<u32> {
    let mark = crate::tasks::dsp::slot_mark();
    (mark.owner == ferrite_core::slot::SlotOwner::Aprs && mark.phase == ferrite_core::slot::SlotPhase::Open).then_some(mark.epoch)
}

/// The APRS task inside the slot state. To be dereferenced only for the current UI pass while the gate is valid.
pub fn slot_task_ptr() -> *mut Aprs {
    // SAFETY: `SLOT` is a static; only the address is taken here, no memory is read.
    unsafe { core::ptr::addr_of_mut!((*slot_state_ptr()).task) }
}

/// Boot-time in-place construction of the APRS slot state (called in `store::alloc` before tasks run, with
/// interrupts masked and an empty stack; no large stack temporary).
pub fn init_slot_state() {
    // SAFETY: `SLOT`'s APRS arm state area is uninitialised at this point and owned solely by this call.
    unsafe { AprsSlotState::init_in_place(slot_state_ptr().cast::<core::mem::MaybeUninit<AprsSlotState>>()) };
}

/// Seconds since power-on from the 64-bit count, never going back: the single APRS clock base shared by the
/// task's poll, restore and UTC age refresh. `now_ms / 1000` goes back to 0 after 49.7 days, and our messages
/// being tried (APRS-13.6), a digipeat waiting and the beacon's timer then waited another 49.7 days for the
/// clock to come round (found by fuzz_aprs_clock); restored rows would also be aged 49.7 days too old.
pub fn mono_s() -> u32 {
    embassy_time::Instant::now().as_secs() as u32
}

/// Shared boot and soft-restart APRS runtime reset and Flash restore. Runs on the UI task (never DSP/interrupt);
/// the caller publishes the restored `SlotStatus` phase only after this returns. `read_flash` is false only in
/// the bring-up build (no store mounted). `close_open` runs the boot open-message->Failed pass on a soft
/// restart (at boot the mount has already done it).
#[inline(never)]
pub fn restore_aprs(store: &Store, mut app: Option<&mut App>, mut ports: Option<&mut Ports>, read_flash: bool, close_open: bool) {
    // Drain the out-of-slot channels and abort control so no old frame/burst/done reaches the new session.
    reset_slot_io();
    let state = slot_state_ptr();
    // Not usable while its bytes are rebuilt, and no stale restored epoch may match.
    store.extra.set_aprs_live(false);
    store.extra.set_aprs_restored_epoch(None);
    // Rebuild both states in place without reading the previous bytes: another owner (FTX/SSTV/ACARS) may have
    // overwritten the raw area with arbitrary data, so resetting an existing value would read garbage (a stale
    // `RefCell` borrow flag could panic/UB).
    // SAFETY: the UI task holds the slot for this pass (`SLOT_UI`) and owns the APRS arm; `init_in_place` writes
    // every field, and `live` at offset 0 is bound to `RadioData`.
    unsafe { AprsSlotState::init_in_place(state.cast::<core::mem::MaybeUninit<AprsSlotState>>()) };
    store.extra.reset_aprs_views();
    if let Some(a) = app.as_deref_mut() {
        a.aprs_views_reset();
    }
    if let Some(p) = ports.as_deref_mut() {
        p.reset_aprs_events();
    }
    let now_s = mono_s();
    let live = unsafe { &*core::ptr::addr_of!((*state).live) };
    live.set_now(now_s);
    if read_flash {
        store.heard_rows(ferrite_app::aprs::HEARD_MAX as usize, &mut |s, seq| live.restore(&s, seq, now_s));
        live.restore_last_sent(store.last_sent_id());
        if close_open {
            store.fail_open_messages();
        }
    }
    // If UTC is already known the rows just read carry real ages; only wait for the second pass otherwise.
    store.extra.set_aprs_utc_refresh_pending(read_flash && !store.utc_known());
    store.extra.changed(); // Console re-reads the restored lists/state
}

/// The UI's pointer wrappers: every one checks the pass gate before touching the slot-embedded task.
pub fn task_kiss_in(ptr: *mut Aprs, available: bool, b: u8, locked: bool) {
    if available {
        // SAFETY: the UI gate says the APRS arm is open and restored; the pointer is its embedded task.
        unsafe { (*ptr).kiss_in(b, locked) };
    } // unavailable: explicitly dropped, no queue, no half frame carried over
}

pub fn task_due(ptr: *const Aprs, available: bool) -> bool {
    available && unsafe { (*ptr).due() }
}

pub fn task_busy(ptr: *const Aprs, available: bool) -> bool {
    available && unsafe { (*ptr).busy() }
}

pub fn task_poll(ptr: *mut Aprs, available: bool, app: &mut App, store: &Store, live: &LiveAll, dev: &ferrite_core::msg::Device, now_ms: u32) {
    if available {
        // SAFETY: as `task_kiss_in`.
        unsafe { (*ptr).poll(app, store, live, dev, now_ms) };
    }
}

/// T3: cancel the APRS task's in-flight transmission while the slot is aborting (the arm memory is still valid,
/// though the public gate is closed; the UI holds `SLOT_UI` for this pass).
pub fn task_abort(ptr: *mut Aprs, arm_restored: bool, app: &mut App) {
    if arm_restored {
        // SAFETY: as `task_kiss_in`: the UI task holds the slot for this pass and the arm is not overwritten until
        // the abort's safe exit is confirmed.
        unsafe {
            (*ptr).abort_tx(app);
            // The DSP drops its local AFSK request while the arm is Aborting; a same-arm resume needs the next
            // poll to send the current decoder state again (blocker: decoding silently stayed off after resume).
            (*ptr).reset_decoder_sync();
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
