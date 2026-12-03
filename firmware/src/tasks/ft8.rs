//! FT8's side of the UI task. The DSP task captures and finds candidates; LDPC and the waterfall decode
//! run here, in thread mode (slow flash), outside any display drawing frame.

use core::sync::atomic::Ordering::{Acquire, Release};

use super::dsp::{ft8_waterfall_slot, FT8_CANDS, FT8_WF_STATE, FT8_WF_TRIGGER, DONE_RESET, THREAD_OWNS};
use crate::chan::DSP;
use crate::store::Store;
use ferrite_app::chan::ChannelStore;
use ferrite_app::App;
use ferrite_core::msg::{DspCmd, Ft8DspCfg, Ft8Mode, LiveAll};

pub struct Ft8 {
    /// The config the DSP task was last given (`None`: the slot was released, or not yet told).
    last: Option<Ft8DspCfg>,
    wf_decoding: bool,
    /// Milliseconds into the 15 s slot when hop 0 of the current capture began.
    origin_ms: u16,
}

/// Time budget per UI pass for waterfall Costas search and LDPC, matching `SAT_SLICE_US` (8 ms).
const WF_SLICE_US: u32 = 8_000;

impl Ft8 {
    pub const fn new() -> Self {
        Ft8 { last: None, wf_decoding: false, origin_ms: 0 }
    }

    /// True while a stepped waterfall decode or queued stream candidates still need another turn.
    pub fn busy(&self) -> bool {
        self.wf_decoding || !FT8_CANDS.is_empty()
    }

    /// Whether the next turn has anything to do.
    pub fn due(&self, app: &App, store: &Store, live: &LiveAll) -> bool {
        let want = app.ft8_dsp_cfg(live, store);
        self.wf_decoding
            || self.last != want
            || FT8_WF_STATE.load(Acquire) == THREAD_OWNS
            || !FT8_CANDS.is_empty()
            || early(app, store, want)
    }

    /// One turn of the UI task's loop. Returns `true` when at least one new decode was added.
    #[inline(never)]
    pub fn poll(&mut self, app: &mut App, store: &Store, live: &LiveAll) -> bool {
        let want = app.ft8_dsp_cfg(live, store);
        let keep = same_passband(self.last, want);
        let mut got = false;
        // Hits already queued belong to the capture that is running now. A reset sent below starts the next one.
        let origin = self.origin_ms;
        // `THREAD_OWNS` is cleared immediately if the passband changed so `DspCmd::Ft8` applies at once;
        // otherwise decode runs in bounded slices so the UI loop and watchdog keep running.
        if FT8_WF_STATE.load(Acquire) == THREAD_OWNS {
            if !keep {
                self.wf_decoding = false;
                FT8_WF_STATE.store(DONE_RESET, Release);
            } else if let Some((wf, _)) = ft8_waterfall_slot() {
                if !self.wf_decoding {
                    wf.start_decode();
                    self.wf_decoding = true;
                }
                let (c0, mhz) = (crate::hal::time::cycles(), crate::hal::clock::mhz().max(1));
                let budget = WF_SLICE_US * mhz;
                let mut more = true;
                while more {
                    more = wf.decode_step(|hit| {
                        app.ft8_heard(store, &hit.payload, hit.freq_hz_tenths, hit.snr_db, hit.start_hop, origin);
                        got = true;
                    });
                    if crate::hal::time::cycles().wrapping_sub(c0) >= budget {
                        break;
                    }
                }
                if !more {
                    self.wf_decoding = false;
                    FT8_WF_STATE.store(DONE_RESET, Release);
                }
            } else {
                self.wf_decoding = false;
                FT8_WF_STATE.store(DONE_RESET, Release);
            }
        } else {
            self.wf_decoding = false;
        }
        if FT8_WF_STATE.load(Acquire) != THREAD_OWNS && self.last != want && DSP.try_send(DspCmd::Ft8(want)).is_ok() {
            self.last = want;
            self.origin_ms = slot_origin(app, store);
        }
        if !FT8_CANDS.is_empty() {
            got |= decode_cands(app, store, keep, origin);
        }
        // Past 14.4 s of a Wide/Zoom period (after a full 178-hop capture would have finished at 14.24 s):
        // a slot opened mid-period still has its >= 100 hops decoded before `:15` resets the waterfall.
        FT8_WF_TRIGGER.store(early(app, store, want), Release);
        got
    }
}

/// Drains queued streaming candidates on its own frame (930 B `Ldpc` on the thread stack, zero permanent `.bss`).
#[inline(never)]
fn decode_cands(app: &mut App, store: &Store, keep: bool, origin: u16) -> bool {
    let mut got = false;
    let mut ldpc = ferrite_core::uft8::Ldpc::new();
    while let Ok(cand) = FT8_CANDS.try_receive() {
        if keep {
            if let Some(payload) = ferrite_core::uft8::decode_stream_cand(&mut ldpc, &cand, 20) {
                app.ft8_heard(store, &payload, cand.freq_hz_tenths, cand.snr_db, cand.start_row as i16, origin);
                got = true;
            }
        }
    }
    got
}

/// Where hop 0 sits in the current 15 s slot, measured when the reset command is sent.
fn slot_origin(app: &App, store: &Store) -> u16 {
    let (sec, ms) = ferrite_app::ft8::utc_clock(app, store.data());
    let into = (sec % 15) * 1000 + u32::from(ms);
    into.min(14_999) as u16
}

fn same_passband(a: Option<Ft8DspCfg>, b: Option<Ft8DspCfg>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x.band == y.band && x.mode == y.mode && x.center_hz == y.center_hz && x.invert == y.invert)
}

fn early(app: &App, store: &Store, want: Option<Ft8DspCfg>) -> bool {
    let Some(cfg) = want else { return false };
    if !matches!(cfg.mode, Ft8Mode::Wide | Ft8Mode::Zoom) {
        return false;
    }
    let (sec, ms) = ferrite_app::ft8::utc_clock(app, store.data());
    sec % 15 == 14 && ms >= 400
}
