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
}

impl Ft8 {
    pub const fn new() -> Self {
        Ft8 { last: None }
    }

    /// Whether the next turn has anything to do.
    pub fn due(&self, app: &App, store: &Store, live: &LiveAll) -> bool {
        let want = app.ft8_dsp_cfg(live, store);
        self.last != want || FT8_WF_STATE.load(Acquire) == THREAD_OWNS || !FT8_CANDS.is_empty() || early(app, store, want)
    }

    /// One turn of the UI task's loop.
    pub fn poll(&mut self, app: &mut App, store: &Store, live: &LiveAll) {
        let want = app.ft8_dsp_cfg(live, store);
        let keep = same_passband(self.last, want);
        // `THREAD_OWNS` is cleared before sending a new `DspCmd::Ft8` so the DSP task can apply it at once.
        if FT8_WF_STATE.load(Acquire) == THREAD_OWNS {
            if keep {
                if let Some((wf, _)) = ft8_waterfall_slot() {
                    wf.decode(|hit| app.ft8_heard(store, &hit.payload, hit.freq_hz_tenths, hit.snr_db));
                }
            }
            FT8_WF_STATE.store(DONE_RESET, Release);
        }
        if self.last != want && DSP.try_send(DspCmd::Ft8(want)).is_ok() {
            self.last = want;
        }
        if !FT8_CANDS.is_empty() {
            decode_cands(app, store, keep);
        }
        // Past 14.4 s of a Wide/Zoom period (after a full 178-hop capture would have finished at 14.24 s):
        // a slot opened mid-period still has its >= 100 hops decoded before `:15` resets the waterfall.
        FT8_WF_TRIGGER.store(early(app, store, want), Release);
    }
}

/// Drains queued streaming candidates on its own frame (930 B `Ldpc` on the thread stack, zero permanent `.bss`).
#[inline(never)]
fn decode_cands(app: &mut App, store: &Store, keep: bool) {
    let mut ldpc = ferrite_core::uft8::Ldpc::new();
    while let Ok(cand) = FT8_CANDS.try_receive() {
        if keep {
            if let Some(payload) = ferrite_core::uft8::decode_stream_cand(&mut ldpc, &cand, 20) {
                app.ft8_heard(store, &payload, cand.freq_hz_tenths, cand.snr_db);
            }
        }
    }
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
