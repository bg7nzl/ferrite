//! FT4/FT8 side of the UI task. The DSP task captures. Stream candidates are queued and LDPC runs
//! here; NRRW's search and LDPC run here too, on the receiver itself, in thread mode (slow flash).

use super::dsp::{ftx_narrow_slot, nrrw_decode_done, FTX_CAND_DROPS, FTX_CAND_UNKNOWN_CAPTURE, FTX_CANDS, NRRW_DSP, NRRW_STATE, NRRW_TRIGGER, NRRW_TRIG_SEQ, NRRW_UI};
use crate::chan::DSP;
use crate::store::Store;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use ferrite_app::data::{Event, Src};
use ferrite_app::App;
use ferrite_core::decoders::{ft4_same_receiver, Ft4Capture, Ft4CaptureLog};
use ferrite_core::msg::{DspCmd, FtxDspCfg, FtxMode, FtxProto, LiveAll};
use ferrite_ui::text::Buf;

/// Milliseconds before an FT4 7.5 s boundary the receiver starts feeding: its first sync block needs two
/// symbols inside the capture, so a frame with DT `-1.0 s` starts `0.5 s` before the boundary (FT4-3). One
/// second leaves that margin plus the UI task's poll jitter.
const FT4_LEAD_MS: u64 = 1_000;
/// The UI task polls tightly for this long before an FT4 boundary, so [`FT4_LEAD_MS`] holds however long the
/// panel has been dark (its idle period is longer than the lead).
const FT4_TIGHT_MS: u64 = 2_000;

pub struct Ftx {
    /// The config the DSP task was last given (`None`: the slot was released, or not yet told).
    last: Option<FtxDspCfg>,
    /// Within [`FT4_TIGHT_MS`] of an FT4 boundary: keep the UI task's period at its 1 ms floor.
    tight: bool,
    /// Milliseconds from the slot boundary to hop 0 of the current capture: 0..15000 for FT8, negative
    /// for FT4, which starts feeding before the boundary.
    origin_ms: i32,
    /// The UTC slot the current capture began in. Locked when the reset is sent, not when a
    /// decode returns: the UI's 8 ms decode slices can finish after the boundary.
    origin_slot: u32,
    /// FT4 captures whose candidates may still be queued or in the 8 ms decode slice, keyed by
    /// the `seq` stamped into them when the DSP applied the config. FT8's single capture still
    /// uses `origin_ms`/`origin_slot` above.
    ft4_captures: Ft4CaptureLog,
    /// `start_decode` has been called for the capture the UI task currently owns.
    nrrw_started: bool,
    /// The current slot has already been handed to the UI task. Reset outside the slot tail so a
    /// completed decode cannot trigger the same slot again after the DSP resumes feeding.
    nrrw_handed: bool,
    /// UTC milliseconds at which the decode of the current slot must let go: [`NRRW_STOP_MARGIN_MS`] before
    /// its boundary, set when the slot is handed to the UI task. `0` lets go at once.
    nrrw_stop_at: u64,
    /// The current slot's decode was cut off at [`Self::nrrw_stop_at`]; the pass that cut it logs it.
    nrrw_cut: bool,
    /// [`FTX_CAND_DROPS`] and [`FTX_CAND_UNKNOWN_CAPTURE`] as last logged; a change since then is an event.
    seen_drops: u32,
    seen_unknown: u32,
}

/// Time budget per UI pass for NRRW search and LDPC, matching `SAT_SLICE_US` (8 ms).
const WF_SLICE_US: u32 = 8_000;
/// An on-time FT8 frame is 79 × 160 ms after its nominal 500 ms start, ending at 13,140 ms.
/// Keep its trailing sync block and one 80 ms capture row, then leave 1.75 s for decoding.
const NRRW_FT8_HANDOFF_MS: u32 = 13_250;
/// An on-time FT4 frame ends at 500 + 105 × 48 = 5,540 ms. Leave one row and 1.9 s for decoding.
const NRRW_FT4_HANDOFF_MS: u32 = 5_600;
/// Milliseconds before the slot boundary the NRRW decode lets go, whatever it is still doing. Between the
/// deadline and the boundary the UI's governor drops the clock back to the build's speed and resumes the DSP
/// task, which resets the narrow receiver (PWR-26.4); a config sent late starts the next slot's capture late
/// and that slot decodes nothing. The switch itself takes microseconds and the resume goes out in the same UI
/// pass, so this covers a deferred switch and one pass of slack, not the work itself.
const NRRW_STOP_MARGIN_MS: u32 = 100;

impl Ftx {
    pub const fn new() -> Self {
        Ftx {
            last: None,
            tight: false,
            origin_ms: 0,
            origin_slot: 0,
            ft4_captures: Ft4CaptureLog::new(),
            nrrw_started: false,
            nrrw_handed: false,
            nrrw_stop_at: 0,
            nrrw_cut: false,
            seen_drops: 0,
            seen_unknown: 0,
        }
    }

    /// True while an NRRW decode, its resume, a queued candidate, or a slot boundary still needs another turn.
    pub fn busy(&self) -> bool {
        self.tight || !FTX_CANDS.is_empty() || NRRW_STATE.load(Relaxed) != NRRW_DSP
    }

    /// Whether the next turn has anything to do.
    pub fn due(&self, app: &App, store: &Store, live: &LiveAll) -> bool {
        let want = want_cfg(app, store, live);
        self.tight || self.last != want || !FTX_CANDS.is_empty() || ft4_near_boundary(app, store, want) || nrrw_near_end(app, store, want) || NRRW_STATE.load(Relaxed) != NRRW_DSP
    }

    /// One turn of the UI task's loop. Returns `true` when at least one new decode was added.
    #[inline(never)]
    pub fn poll(&mut self, app: &mut App, store: &Store, live: &LiveAll) -> bool {
        let want = want_cfg(app, store, live);
        let near_nrrw = nrrw_near_end(app, store, want);
        self.tight = ft4_near_boundary(app, store, want) || near_nrrw;
        if !near_nrrw {
            self.nrrw_handed = false;
            NRRW_TRIGGER.store(false, Release);
        }
        if near_nrrw && NRRW_STATE.load(Acquire) == NRRW_DSP && !self.nrrw_handed {
            // Only while the slot tail can still be decoded without taking the next slot's capture with it:
            // past the stop point a handoff would be cut off at once, so the slot is left alone.
            if let Some(cfg) = want {
                if let Some(slot) = nrrw_slot_phase(app, cfg) {
                    let stop = slot.period - u64::from(NRRW_STOP_MARGIN_MS);
                    if u64::from(slot.into) < stop {
                        self.nrrw_stop_at = slot.boundary + stop;
                        NRRW_TRIG_SEQ.store(cfg.seq, Release);
                        NRRW_TRIGGER.store(true, Release);
                        self.nrrw_handed = true;
                    }
                }
            }
        }
        let mut got = false;
        if NRRW_STATE.load(Acquire) == NRRW_UI {
            got = decode_narrow(self, app, store);
        }
        if self.nrrw_cut {
            self.nrrw_cut = false;
            if let Some(slot) = want.and_then(|cfg| nrrw_slot_phase(app, cfg)) {
                log_timing(store, b"NRRW stop", |b| {
                    let _ = ufmt::uwrite!(b, "s{} into{}", slot.slot, slot.into);
                });
            }
        }
        // FT8's stream keeps the passband rule it already had. FT4's queued candidates
        // survive a per-capture `seq`/slope step; only a real receiver change drops them (PM-7).
        // A new config waits until the UI task has finished the NRRW capture it borrowed.
        let previous = self.last;
        if NRRW_STATE.load(Acquire) == NRRW_DSP && self.last != want && DSP.try_send(DspCmd::Ftx(want)).is_ok() {
            let resets = want.is_some_and(|cfg| cfg.resets_receiver(previous));
            self.last = want;
            match want {
                Some(cfg) => {
                    let (slot, ms) = slot_and_origin(app, store, cfg);
                    crate::tasks::ftx::log_timing(store, b"FTX config", |b| {
                        let _ = ufmt::uwrite!(b, "q{} m{} r{} s{} o{}", cfg.seq, cfg.mode as u8, resets, slot, ms);
                    });
                    self.origin_slot = slot;
                    self.origin_ms = ms;
                    // Only a capture the DSP accepted gets an identity. A failed send leaves
                    // `last` and the log untouched, so a queued candidate still resolves by its
                    // own capture (PM-10). A reset (first install or a real receiver change)
                    // moves the anchor to this capture; a seq-only slot step keeps the anchor
                    // pinned because the running receiver still stamps its candidates with it.
                    if resets {
                        self.ft4_captures.set_anchor(cfg.seq, slot, ms);
                    } else {
                        self.ft4_captures.record(cfg.seq, slot, ms);
                    }
                }
                None => self.ft4_captures.clear_anchor(),
            }
        }
        if !FTX_CANDS.is_empty() {
            let keep = ft4_same_receiver(previous, self.last) || same_passband(previous, self.last);
            got |= decode_cands(app, store, keep, &self.ft4_captures);
        }
        self.log_lost_cands(store);
        got
    }

    /// Candidates that were lost, as events: the DSP task counts a full queue ([`FTX_CAND_DROPS`]), this
    /// task counts a capture id that resolved to nothing ([`FTX_CAND_UNKNOWN_CAPTURE`]), and neither counter
    /// had a way out to the operator. Both are read here, once per pass: a change is one event carrying what
    /// the counter rose by and its total, so a burst costs one record, not one each.
    fn log_lost_cands(&mut self, store: &Store) {
        let (drops, seen) = (FTX_CAND_DROPS.load(Relaxed), self.seen_drops);
        if drops != seen {
            log_timing(store, b"FTX cand drop", |b| {
                let _ = ufmt::uwrite!(b, "queue full: +{} = {}", drops.wrapping_sub(seen), drops);
            });
            self.seen_drops = drops;
        }
        let (unknown, seen) = (FTX_CAND_UNKNOWN_CAPTURE.load(Relaxed), self.seen_unknown);
        if unknown != seen {
            log_timing(store, b"FTX unknown cap", |b| {
                let _ = ufmt::uwrite!(b, "unknown capture: +{} = {}", unknown.wrapping_sub(seen), unknown);
            });
            self.seen_unknown = unknown;
        }
    }
}

/// The config to install. Stream FT4's `seq` is its 7.5 s slot index taken [`FT4_LEAD_MS`] early, so the
/// feed start lands before the boundary the frame's sync block needs (FT4-3). NRRW starts at the boundary
/// itself: the slot capture is exactly one period, and its search margin covers an early frame.
fn want_cfg(app: &App, store: &Store, live: &LiveAll) -> Option<FtxDspCfg> {
    let cfg = app.ftx_dsp_cfg(live, store)?;
    if cfg.proto == FtxProto::Ft8 {
        return Some(cfg);
    }
    let lead = if cfg.mode == FtxMode::Narrow { 0 } else { FT4_LEAD_MS };
    let utc_ms = app.utc_ms_now().unwrap_or(0) + lead;
    Some(FtxDspCfg { seq: ferrite_core::ftx_ft4::slot_phase(utc_ms).slot as u8, ..cfg })
}

/// The NRRW slot the clock is in: its index (the `s` of an `FTX config` line), its UTC boundary, the
/// milliseconds into it and its period.
struct NrrwSlot {
    slot: u32,
    boundary: u64,
    into: u32,
    period: u64,
}

/// [`NrrwSlot`] for a narrow config (`None`: not one, or no clock yet, which keeps the slot from being handed
/// off at all). Each arm divides by a constant: a runtime period would be a 64-bit division.
fn nrrw_slot_phase(app: &App, cfg: FtxDspCfg) -> Option<NrrwSlot> {
    if cfg.mode != FtxMode::Narrow {
        return None;
    }
    let utc_ms = app.utc_ms_now()?;
    let (period, slot, boundary) = if cfg.proto == FtxProto::Ft4 {
        let period = ferrite_core::ftx_ft4::FT4_SLOT_MS;
        (period, utc_ms / period, utc_ms - utc_ms % period)
    } else {
        (15_000, utc_ms / 15_000, utc_ms - utc_ms % 15_000)
    };
    Some(NrrwSlot { slot: slot as u32, boundary, into: (utc_ms - boundary) as u32, period })
}

/// Once the on-time frame, including its trailing sync block, is inside the NRRW capture.
fn nrrw_near_end(app: &App, _store: &Store, want: Option<FtxDspCfg>) -> bool {
    let Some(cfg) = want else { return false };
    let Some(slot) = nrrw_slot_phase(app, cfg) else {
        return false;
    };
    let handoff = if cfg.proto == FtxProto::Ft4 { NRRW_FT4_HANDOFF_MS } else { NRRW_FT8_HANDOFF_MS };
    slot.into >= handoff
}

/// One 8 ms slice of the NRRW search. The payload is already checked; this does not run LDPC again.
/// The OSD workspace lives on this frame. The narrow job keeps its own failed-hypothesis budget across slices.
/// Past [`Ftx::nrrw_stop_at`] the slot is let go the way a finished job is: what was emitted stays.
#[inline(never)]
fn decode_narrow(ftx: &mut Ftx, app: &mut App, store: &Store) -> bool {
    if app.utc_ms_now().unwrap_or(0) >= ftx.nrrw_stop_at {
        nrrw_decode_done();
        ftx.nrrw_started = false;
        ftx.nrrw_cut = true;
        return false;
    }
    let Some(rx) = ftx_narrow_slot() else {
        nrrw_decode_done();
        ftx.nrrw_started = false;
        return false;
    };
    if !ftx.nrrw_started {
        rx.start_decode(20);
        ftx.nrrw_started = true;
    }
    let mut osd = ferrite_core::esftx::Osd::new();
    let (c0, mhz) = (crate::hal::time::cycles(), crate::hal::clock::mhz().max(1));
    let budget = WF_SLICE_US * mhz;
    let mut more = true;
    let mut got = false;
    while more && crate::hal::time::cycles().wrapping_sub(c0) < budget {
        more = rx.decode_step_with_osd(&mut osd, |cand, payload| {
            if note_narrow(app, store, &ftx.ft4_captures, cand, payload) {
                got = true;
            }
        });
    }
    if !more {
        nrrw_decode_done();
        ftx.nrrw_started = false;
    }
    got
}

fn log_timing(store: &Store, name: &[u8], f: impl FnOnce(&mut Buf<64>)) {
    let mut text = Buf::<64>::new();
    f(&mut text);
    let e = Event {
        part: 0,
        src: Src::Ftx,
        ago_s: 0,
        freq: 0,
        slot: 0,
        unread: true,
        id: 0,
        x: 0,
        y: 0,
        pos: None,
        name: Buf::from(name),
        text: Buf::from(text.as_bytes()),
    };
    store.log(&e);
}

fn log_es_timing(store: &Store, name: &[u8], cand: ferrite_core::esftx::Candidate, cap: Ft4Capture, start_ms: i32) {
    let ft4 = cand.mode == ferrite_core::esftx::Mode::Ft4;
    let (slot, dt) = ferrite_app::ftx::es_slot_dt(cap.slot, cap.origin_ms, start_ms, ft4);
    log_timing(store, name, |b| {
        let _ = ufmt::uwrite!(b, "st{} or{} c{} s{} ->{} dt{}", cand.start_ms, cap.origin_ms, cap.seq, cap.slot, slot, dt);
    });
}

fn note_narrow(app: &mut App, store: &Store, captures: &Ft4CaptureLog, cand: ferrite_core::esftx::Candidate, payload: ferrite_core::esftx::Payload) -> bool {
    let Some(cap) = u8::try_from(cand.capture).ok().and_then(|seq| captures.resolve(seq)) else {
        FTX_CAND_UNKNOWN_CAPTURE.fetch_add(1, Relaxed);
        return false;
    };
    let bytes = payload.to_bytes();
    let hz_tenths = cand.hz * 10.0;
    let hz10 = if hz_tenths >= 0.0 { (hz_tenths + 0.5) as u16 } else { 0 };
    let start_ms = i32::try_from(cand.start_ms).unwrap_or(if cand.start_ms < 0 { i32::MIN } else { i32::MAX });
    crate::tasks::ftx::log_es_timing(store, b"NRRW timing", cand, cap, start_ms);
    app.ftx_heard_es(store, &bytes, hz10, cand.snr_db, start_ms, cap.origin_ms, cap.slot, cand.mode == ferrite_core::esftx::Mode::Ft4, cand.measured_drift());
    true
}

/// Drains queued candidates on its own frame. LDPC stays off the audio path. Each candidate is
/// signed with the capture id it carried, not the slot the UI happens to be in.
#[inline(never)]
fn decode_cands(app: &mut App, store: &Store, keep: bool, captures: &Ft4CaptureLog) -> bool {
    let mut got = false;
    let mut decoder = ferrite_core::esftx::Decoder::new();
    let mut osd = ferrite_core::esftx::Osd::new();
    let (c0, mhz) = (crate::hal::time::cycles(), crate::hal::clock::mhz().max(1));
    let budget = WF_SLICE_US * mhz;
    while let Ok(cand) = FTX_CANDS.try_receive() {
        if keep {
            match u8::try_from(cand.capture).ok().and_then(|seq| captures.resolve(seq)) {
                Some(cap) => {
                    if let Some(payload) = decoder.decode_with_osd(&mut osd, &cand, 20) {
                        let bytes = payload.to_bytes();
                        let hz_tenths = cand.hz * 10.0;
                        let hz10 = (if hz_tenths >= 0.0 { hz_tenths + 0.5 } else { 0.0 }) as u16;
                        let start_ms = i32::try_from(cand.start_ms).unwrap_or(i32::MAX);
                        crate::tasks::ftx::log_es_timing(store, b"Stream timing", cand, cap, start_ms);
                        app.ftx_heard_es(
                            store,
                            &bytes,
                            hz10,
                            cand.snr_db,
                            start_ms,
                            cap.origin_ms,
                            cap.slot,
                            cand.mode == ferrite_core::esftx::Mode::Ft4,
                            cand.measured_drift(),
                        );
                        got = true;
                    }
                }
                None => {
                    FTX_CAND_UNKNOWN_CAPTURE.fetch_add(1, Relaxed);
                }
            }
        }
        if crate::hal::time::cycles().wrapping_sub(c0) >= budget {
            break;
        }
    }
    got
}

/// Whether an FT4 config is within [`FT4_TIGHT_MS`] of its next 7.5 s boundary.
fn ft4_near_boundary(app: &App, _store: &Store, want: Option<FtxDspCfg>) -> bool {
    if !want.is_some_and(|cfg| cfg.proto == FtxProto::Ft4) {
        return false;
    }
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    utc_ms % ferrite_core::ftx_ft4::FT4_SLOT_MS >= ferrite_core::ftx_ft4::FT4_SLOT_MS - FT4_TIGHT_MS
}

/// Where hop 0 sits from the slot boundary, and which UTC slot it is, measured when the reset command is sent.
fn slot_and_origin(app: &App, _store: &Store, cfg: FtxDspCfg) -> (u32, i32) {
    let utc_ms = app.utc_ms_now().unwrap_or(0);
    match cfg.proto {
        FtxProto::Ft8 => {
            let into = (utc_ms % 15_000) as i32;
            ((utc_ms / 15_000) as u32, into.min(14_999))
        }
        FtxProto::Ft4 => {
            let lead = if cfg.mode == FtxMode::Narrow { 0 } else { FT4_LEAD_MS };
            ferrite_core::decoders::ft4_capture_identity(utc_ms, lead, cfg.seq)
        }
    }
}

fn same_passband(a: Option<FtxDspCfg>, b: Option<FtxDspCfg>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x.band == y.band && x.mode == y.mode && x.center_hz == y.center_hz
        && x.invert == y.invert && x.proto == y.proto && x.freq_slope_c_hz_s == y.freq_slope_c_hz_s)
}
