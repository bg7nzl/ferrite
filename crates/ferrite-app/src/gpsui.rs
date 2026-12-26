//! FR-5/FR-9: the host-testable state machine of the firmware's `GpsUi` manual-clock gate. The firmware
//! supplies the sample and recovery channels through [`GpsUiHost`]; this module owns the RMC candidates and
//! a sample received after a manual event's tick.
//!
//! Every entry point (`pass`, `before_manual`) runs the same [`GpsUiGate::consume`] helper: a sample with
//! `tick <= manual event tick` is applied before the manual decision (GPS protection and same-tick order);
//! a sample with `tick > event` waits in `pending_sample`, never crossing the manual event. A sentence that
//! is still being received is not waited for: if it turns out to be a legal RMC it is a late sample by then
//! (its tick is older than the manual event), and the next legal RMC takes the clock back (FR-5).

use crate::data::Data;
use crate::screens::text;
use crate::App;
use ferrite_core::discipline::GpsDiscipline;
use ferrite_core::msg::LiveAll;
use ferrite_core::utc::GpsTimeSample;

/// FR-11/T10: whether a transmit timing window is active: the radio is keyed (`live.tx.keyed`, or the App's
/// voice/data key-up state), an FTX frame is armed or in flight, or an RS-44 carrier/XIT schedule runs.
/// Deliberately not `FtxLive::has_pending_or_target`, which stays true for a long-lived State QSO.
pub fn tx_timing_active(app: &App, live: &LiveAll, data: &dyn Data) -> bool {
    live.tx.keyed
        || app.radio.keyed.is_some()
        || app.radio.data_keyed
        || data.ftx().is_some_and(|f| f.tx_timing_active())
}

/// The firmware side of the gate: the channel signals for GPS time samples and module wake/off/reset.
pub trait GpsUiHost {
    /// Take the wake/off/reset recovery notice (clears RMC candidates only).
    fn recover(&mut self) -> bool;
    /// Take the latest unconsumed legal-RMC sample.
    fn sample(&mut self) -> Option<GpsTimeSample>;
}

/// FR-5/FR-9: the RMC candidates and a sample received after a manual event's tick. Not part of [`App`].
#[derive(Clone, Copy)]
pub struct GpsUiGate {
    /// FR-11/T10: the external trim companion driving the App's one `UtcClock` (gate candidates, filter,
    /// deferred hard rebase). RAM only, reset on accepted manual/recapture.
    discipline: GpsDiscipline,
    /// A sample received after a manual event's tick, held until the manual event is decided.
    pending_sample: Option<GpsTimeSample>,
    /// Whether a transmit timing window is active, as last observed from the latest `LiveAll`/`Data`.
    tx_safe: bool,
}

impl GpsUiGate {
    pub fn new() -> Self {
        GpsUiGate { discipline: GpsDiscipline::new(), pending_sample: None, tx_safe: true }
    }

    /// The companion state (tests verify reset and bitwise no-ops against it).
    pub fn discipline(&self) -> &GpsDiscipline {
        &self.discipline
    }

    /// Update the shared transmit-safety state from the latest radio snapshot and data store.
    pub fn observe_tx(&mut self, app: &App, live: &LiveAll, data: &dyn Data) {
        self.tx_safe = !tx_timing_active(app, live, data);
    }

    /// FR-11/T10: reconcile the companion owner after any manual event applied outside the companion
    /// (link `CLOCK`/`TIME_SET`, local `0 6 6`, simulator host clock). Only an accepted manual set the App's
    /// dirty bit, so protected/stale/ignored events leave clock and companion bit-for-bit unchanged.
    pub fn reconcile(&mut self, app: &mut App) {
        app.reconcile_gps_owner(&mut self.discipline);
    }

    /// Reconcile the owner and apply a deferred hard rebase when safety is current.
    fn prepare(&mut self, app: &mut App) {
        self.reconcile(app);
        let _ = app.gps_apply_pending(&mut self.discipline, self.tx_safe);
    }

    /// Every UI pass, before link/terminal input: consume the latest GPS legal-RMC sample and apply it to
    /// the App's one UTC clock immediately (not waiting for housekeeping).
    pub fn pass(&mut self, app: &mut App, host: &mut impl GpsUiHost, live: &LiveAll, data: &dyn Data) {
        self.observe_tx(app, live, data);
        self.prepare(app);
        self.consume(app, host, None);
        self.reconcile(app);
    }

    /// FR-5: a manual clock event at `tick` is decided against every GPS sample already signalled at or
    /// before it (GPS wins on equal ticks); a sample that arrived later waits in `pending_sample`.
    pub fn before_manual(&mut self, app: &mut App, host: &mut impl GpsUiHost, tick: u64) {
        self.prepare(app);
        self.consume(app, host, Some(tick));
    }

    /// FR-5/FR-6: consume a guarded `0 6 6` confirmation from App's normal key path (local key or remote KEY)
    /// and apply it at its event tick, through the same sample ordering as a link request.
    pub fn take_clock_confirm(&mut self, app: &mut App, host: &mut impl GpsUiHost) -> bool {
        self.reconcile(app);
        if !text::clock_confirm_pending(app) {
            return false;
        }
        let Some(utc_ms) = text::clock_confirm_utc(app) else {
            let _ = text::take_clock_confirm(app);
            return true;
        };
        if !text::take_clock_confirm(app) {
            return false;
        }
        let tick = app.now_tick();
        self.before_manual(app, host, tick);
        text::apply_clock(app, utc_ms, tick);
        self.reconcile(app);
        true
    }

    /// Consume the recovery notice, `clock_gps` state and signalled sample (plus any held sample). Samples
    /// at or before the manual event tick apply before the decision; later ones wait in `pending_sample`.
    fn consume(&mut self, app: &mut App, host: &mut impl GpsUiHost, manual_tick: Option<u64>) {
        if host.recover() {
            self.discipline.on_wake_or_off();
            self.pending_sample = None;
        }
        if !app.settings().clock_gps {
            self.discipline.on_clock_gps_off();
            self.pending_sample = None;
            let _ = host.sample(); // ignored while clock_gps is off
            return;
        }
        let incoming = host.sample();
        let pending = self.pending_sample.take();
        match (pending, incoming) {
            (Some(p), Some(s)) if s.tick < p.tick => {
                self.offer(app, s, manual_tick);
                self.offer(app, p, manual_tick);
            }
            (Some(p), Some(s)) => {
                self.offer(app, p, manual_tick);
                self.offer(app, s, manual_tick);
            }
            (Some(p), None) => self.offer(app, p, manual_tick),
            (None, Some(s)) => self.offer(app, s, manual_tick),
            (None, None) => {}
        }
    }

    fn offer(&mut self, app: &mut App, sample: GpsTimeSample, manual_tick: Option<u64>) {
        if manual_tick.is_some_and(|t| sample.tick > t) {
            if self.pending_sample.is_none_or(|p| sample.tick >= p.tick) {
                self.pending_sample = Some(sample);
            }
        } else {
            app.gps_time_disciplined(&mut self.discipline, sample, self.tx_safe);
        }
    }
}
