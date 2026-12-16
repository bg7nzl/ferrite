//! FT4/FT8 side of the UI task. The DSP task captures and queues candidates; LDPC runs here, in
//! thread mode (slow flash), outside any display drawing frame.

use super::dsp::{FTX_CAND_UNKNOWN_CAPTURE, FTX_CANDS};
use crate::chan::DSP;
use crate::store::Store;
use core::sync::atomic::Ordering::Relaxed;
use ferrite_app::chan::ChannelStore;
use ferrite_app::App;
use ferrite_core::decoders::{ft4_same_receiver, Ft4CaptureLog};
use ferrite_core::msg::{DspCmd, FtxDspCfg, FtxProto, LiveAll};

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
}

/// Time budget per UI pass for waterfall Costas search and LDPC, matching `SAT_SLICE_US` (8 ms).
const WF_SLICE_US: u32 = 8_000;

impl Ftx {
    pub const fn new() -> Self {
        Ftx {
            last: None,
            tight: false,
            origin_ms: 0,
            origin_slot: 0,
            ft4_captures: Ft4CaptureLog::new(),
        }
    }

    /// True while a stepped waterfall decode, a queued FT8 or FT4 candidate, or an FT4 boundary still
    /// needs another turn.
    pub fn busy(&self) -> bool {
        self.tight || !FTX_CANDS.is_empty()
    }

    /// Whether the next turn has anything to do.
    pub fn due(&self, app: &App, store: &Store, live: &LiveAll) -> bool {
        let want = want_cfg(app, store, live);
        self.tight || self.last != want || !FTX_CANDS.is_empty() || ft4_near_boundary(app, store, want)
    }

    /// One turn of the UI task's loop. Returns `true` when at least one new decode was added.
    #[inline(never)]
    pub fn poll(&mut self, app: &mut App, store: &Store, live: &LiveAll) -> bool {
        let want = want_cfg(app, store, live);
        self.tight = ft4_near_boundary(app, store, want);
        // FT8's waterfall/stream keep the passband rule it already had. FT4's queued candidates
        // survive a per-capture `seq`/slope step; only a real receiver change drops them (PM-7).
        let previous = self.last;
        let mut got = false;
        if self.last != want && DSP.try_send(DspCmd::Ftx(want)).is_ok() {
            let resets = want.is_some_and(|cfg| cfg.resets_receiver(previous));
            self.last = want;
            match want {
                Some(cfg) => {
                    let (slot, ms) = slot_and_origin(app, store, cfg);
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
            got = decode_cands(app, store, keep, &self.ft4_captures);
        }
        got
    }
}

/// The config to install. FT4's `seq` is its 7.5 s slot index taken [`FT4_LEAD_MS`] early, so the reset
/// (and with it the feed start) lands before the boundary the frame's sync block needs (FT4-3).
fn want_cfg(app: &App, store: &Store, live: &LiveAll) -> Option<FtxDspCfg> {
    let cfg = app.ftx_dsp_cfg(live, store)?;
    if cfg.proto == FtxProto::Ft8 {
        return Some(cfg);
    }
    let (sec, ms) = ferrite_app::ftx::utc_clock(app, store.data());
    let utc_ms = u64::from(sec) * 1000 + u64::from(ms) + FT4_LEAD_MS;
    Some(FtxDspCfg { seq: ferrite_core::ftx_ft4::slot_phase(utc_ms).slot as u8, ..cfg })
}

/// Drains queued candidates on its own frame. LDPC stays off the audio path. Each candidate is
/// signed with the capture id it carried, not the slot the UI happens to be in.
#[inline(never)]
fn decode_cands(app: &mut App, store: &Store, keep: bool, captures: &Ft4CaptureLog) -> bool {
    let mut got = false;
    let mut decoder = ferrite_core::esftx::Decoder::new();
    let (c0, mhz) = (crate::hal::time::cycles(), crate::hal::clock::mhz().max(1));
    let budget = WF_SLICE_US * mhz;
    while let Ok(cand) = FTX_CANDS.try_receive() {
        if keep {
            match u8::try_from(cand.capture).ok().and_then(|seq| captures.resolve(seq)) {
                Some(cap) => {
                    if let Some(payload) = decoder.decode(&cand, 20) {
                        let bytes = payload.to_bytes();
                        let hz_tenths = cand.hz * 10.0;
                        let hz10 = (if hz_tenths >= 0.0 { hz_tenths + 0.5 } else { 0.0 }) as u16;
                        let start_ms = i32::try_from(cand.start_ms).unwrap_or(i32::MAX);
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
fn ft4_near_boundary(app: &App, store: &Store, want: Option<FtxDspCfg>) -> bool {
    if !want.is_some_and(|cfg| cfg.proto == FtxProto::Ft4) {
        return false;
    }
    let (sec, ms) = ferrite_app::ftx::utc_clock(app, store.data());
    let utc_ms = u64::from(sec) * 1000 + u64::from(ms);
    utc_ms % ferrite_core::ftx_ft4::FT4_SLOT_MS >= ferrite_core::ftx_ft4::FT4_SLOT_MS - FT4_TIGHT_MS
}

/// Where hop 0 sits from the slot boundary, and which UTC slot it is, measured when the reset command is sent.
fn slot_and_origin(app: &App, store: &Store, cfg: FtxDspCfg) -> (u32, i32) {
    let (sec, ms) = ferrite_app::ftx::utc_clock(app, store.data());
    match cfg.proto {
        FtxProto::Ft8 => {
            let into = (sec % 15) * 1000 + u32::from(ms);
            (sec / 15, into.min(14_999) as i32)
        }
        FtxProto::Ft4 => {
            let utc_ms = u64::from(sec) * 1000 + u64::from(ms);
            ferrite_core::decoders::ft4_capture_identity(utc_ms, FT4_LEAD_MS, cfg.seq)
        }
    }
}

fn same_passband(a: Option<FtxDspCfg>, b: Option<FtxDspCfg>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x.band == y.band && x.mode == y.mode && x.center_hz == y.center_hz
        && x.invert == y.invert && x.proto == y.proto && x.freq_slope_c_hz_s == y.freq_slope_c_hz_s)
}
