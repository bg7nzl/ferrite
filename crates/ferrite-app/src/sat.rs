//! Satellite mode on the App (manual chapter 28a): the clock and observer it predicts from (SAT-5), the source
//! of satellites and passes ([`SatData`]: on-device prediction or Console's tracks, given by the platform with
//! [`App::sat_attach`]), the pass alarm and its toast (SAT-12, SAT-20), and what the Radio task is told while the
//! satellite screen is open (SAT-1, SAT-8, SAT-10, SAT-11, SAT-14). The screens are [`crate::screens::sat`].

use crate::App;
use ferrite_core::freq::Freq10;
use ferrite_core::utc::{ClockOwner, TICKS_PER_MS};
use ferrite_core::msg::{LiveAll, RadioCmd};
use ferrite_core::sat::data::{Prefs, SatData, State};
use ferrite_core::sat::look::{Look, Observer};
use ferrite_core::sat::pass::Pass;
use ferrite_core::sat::{Decoder, Sat, Transponder};

/// The slot number satellite mode transmits as (the Radio task's key-up with the uplink chip, SAT-11).
pub const SAT_SLOT: u8 = 4;
/// SAT-12: the alarm's lead times in minutes, and Off; 5 minutes to start.
pub const LEADS: [u8; 5] = [1, 2, 5, 10, 0];
pub const LEAD_START: u8 = 2;
/// SAT-6: propagations a tick while predicting (the simulator's whole share; the radio adds time slices between
/// keys and redraws, [`App::sat_work`]).
pub const BUDGET: u32 = 150;
/// SAT-6: propagations between two looks at the clock in [`App::sat_work`] (well under a millisecond on the radio).
pub const CHUNK: u32 = 24;
/// SAT-10: the arming tone's length.
pub const ARM_MS: u32 = 2_000;
/// SAT-8: the uplink is retuned this often while keyed (seconds): every 5 s until the bench shows the BK4829
/// retunes cleanly while keyed, then every second.
pub const TX_RETUNE_S: u32 = 5;
/// SAT-8.2: the downlink is retuned only once Doppler has moved it this far from what the chip has (10 Hz units: 1
/// kHz). Each retune needs the BK4829's receive off and on (a frequency write alone doesn't move it: black, Nov 21,
/// 2026), a click with monitor on or a signal open (ferrite#79); at 10 Hz a step it retuned nearly every second.
/// 1 kHz off is nothing to FM's filter; at a pass's fastest Doppler (about 150 Hz a second on 70 cm) that is a
/// retune every 6 s or so, and before the rise much less.
pub const DOWN_STEP: Freq10 = 100;
/// The uplink's power names and meter bars on the keyed page, by TX-9 level (0 Low, the default, 1 Mid, 2 High:
/// the satellite's choice, SAT-22).
pub const POWER_NAMES: [&str; 3] = ["LOW", "MID", "HIGH"];
pub const POWER_BARS: [i32; 3] = [2, 3, 5];
/// SAT-12: the alarm's toast stays this long (OK on it opens the pass page).
pub const TOAST_MS: u32 = 8_000;

/// What the App keeps for satellite mode (about 60 bytes; the passes are the source's).
#[derive(Clone, Copy, Debug, Default)]
pub struct SatUi {
    /// The observer: latitude and longitude in 1e-7 degree, height in metres (SAT-5).
    pub here: Option<(i32, i32, i32)>,
    /// SAT-12: the lead chosen last (an index into [`LEADS`]), and the alarm set: its lead in minutes, fired.
    pub lead: u8,
    pub alarm_lead: u8,
    pub fired: bool,
    /// When the alarm's toast went up (App clock, 0 none): OK on it opens the pass page.
    pub toast_at: u32,
    /// The pass the pass page shows.
    pub cur: Option<Pass>,
    /// SAT-10: the rise time of the pass whose arming tone went out (0 none), and when the arming tone ends.
    pub armed: u32,
    pub arm_until: u32,
    /// What the Radio task has: downlink, uplink, tone, half duplex, power; and the UTC second of the last retune.
    pub sent: (Freq10, Freq10, u16, bool, u8),
    pub sent_s: u32,
    /// SAT-24: the display stays lit until this UTC second (a near pass's set + [`AWAKE_S`]; 0 none, and
    /// cleared when the satellite screen closes), so a pass that has left the list still holds it.
    ///
    /// [`AWAKE_S`]: crate::screens::sat::AWAKE_S
    pub awake_until: u32,
    /// SAT-14.1: the decoder the open pass page's transponder carries, running now (None: none, or no pass page).
    pub dec: Option<Decoder>,
}

impl SatUi {
    pub const fn new() -> SatUi {
        SatUi { here: None, lead: LEAD_START, alarm_lead: 0, fired: false, toast_at: 0, cur: None, armed: 0, arm_until: 0, sent: (0, 0, 0, false, 0), sent_s: 0, awake_until: 0, dec: None }
    }
}

/// The corrected frequencies for a transponder at a look (SAT-8): the downlink as heard (with the trim), the
/// uplink to send; a side on 2 m stays where it is with Doppler on the 70 cm side only.
pub fn corrected(t: &Transponder, l: &Look, p: &Prefs) -> (Freq10, Freq10) {
    let uhf = |f: Freq10| f >= 30_000_000;
    let down = if p.uhf_only && !uhf(t.down) { t.down } else { (t.down as i32 + l.down_shift(t.down)) as Freq10 };
    let up = if t.up == 0 || p.uhf_only && !uhf(t.up) { t.up } else { (t.up as i32 + l.up_shift(t.up)) as Freq10 };
    ((down as i32 + p.trim as i32) as Freq10, up)
}

/// The transponder the pass page works: the one picked, or the first when the satellite holds fewer now (as
/// [`App::sat_cur`] falls back).
pub fn tp_index(s: &Sat, pr: &Prefs) -> u8 {
    if s.tp(pr.tp).is_some() { pr.tp } else { 0 }
}

/// SAT-14.1: what the pass page calls its transponder ("SSTV" for one carrying SSTV, else its kind's name).
pub fn tp_label(s: &Sat, pr: &Prefs) -> &'static str {
    s.tp_name(tp_index(s, pr))
}

impl App {
    /// The platform's satellite data (the firmware's build choice, the simulator's sample).
    pub fn sat_attach(&mut self, d: &'static mut dyn SatData) {
        self.satd = Some(d);
    }

    /// The observer, every tick (SAT-5): the GPS fix or the fixed position (latitude, longitude in 1e-7°,
    /// height in m). The clock the prediction reads is the App's one `UtcClock` via [`App::utc_at`].
    pub fn sat_here(&mut self, here: Option<(i32, i32, i32)>) {
        self.sat.here = here;
    }

    /// Test/simulator helper: set the UTC clock through the real [`UtcClock`] (never SatUi state). `by_gps`
    /// selects GPS ownership vs manual, and `utc` is whole UTC seconds binding the second's start to the
    /// current tick. This is an explicit test reset/re-sync (a fresh anchor in the one service); production
    /// paths are [`App::gps_time_sample`] and [`App::manual_clock_at`].
    pub fn sat_clock(&mut self, utc: Option<u32>, by_gps: bool, here: Option<(i32, i32, i32)>) {
        self.sat.here = here;
        match utc {
            None => self.clock.clear(),
            Some(u) => {
                let ms = u64::from(u) * 1000;
                let tick = self.now_tick;
                self.clock.clear();
                if by_gps {
                    let _ = self.clock.gps_sample(ms, tick, true);
                } else {
                    let _ = self.clock.manual_set(ms, tick, false);
                }
            }
        }
    }

    /// Test/simulator helper with an explicit whole-second anchor tick in milliseconds (the legacy anchor):
    /// routed through the one [`UtcClock`] with no SatUi copy.
    pub fn sat_clock_at(&mut self, utc: Option<(u32, u32)>, by_gps: bool, here: Option<(i32, i32, i32)>) {
        self.sat.here = here;
        match utc {
            None => self.clock.clear(),
            Some((sec, at_ms)) => {
                let ms = u64::from(sec) * 1000;
                let tick = u64::from(at_ms) * TICKS_PER_MS;
                if by_gps {
                    let _ = self.clock.gps_sample(ms, tick, true);
                } else {
                    let _ = self.clock.manual_set(ms, tick, false);
                }
            }
        }
    }

    /// Prediction/display time: the real UTC clock when set, otherwise the simulator-only fallback last
    /// given to the predictor (`SatData::tick`). Clock validity, source, alarm timing and radio retune
    /// never use this fallback.
    pub(crate) fn sat_pred_now(&self) -> Option<u32> {
        self.utc_ms_now().map(|ms| (ms / 1000) as u32).or_else(|| self.sat_data().tick_now())
    }

    /// Whether the one UTC clock is currently owned by GPS (`GpsOwned`), never from a fix or setting flag.
    pub fn clock_is_gps(&self) -> bool {
        self.clock.owner() == ClockOwner::GpsOwned
    }

    pub(crate) fn sat_data(&self) -> &dyn SatData {
        match &self.satd {
            Some(d) => &**d,
            None => &ferrite_core::sat::data::NoData,
        }
    }

    pub(crate) fn sat_data_mut(&mut self) -> Option<&mut (dyn SatData + 'static)> {
        self.satd.as_deref_mut()
    }

    /// The satellite screen up, or under the screen up (its options).
    pub(crate) fn sat_open(&self) -> bool {
        use crate::Screen;
        matches!(self.screen, Screen::Sat(_)) || self.back.iter().flatten().any(|s| matches!(s, Screen::Sat(_)))
    }

    /// SAT-22: the pass list's minimum elevation, whole degrees.
    pub(crate) fn min_el(&self) -> u8 {
        crate::settings::SAT_MIN_EL[self.set.sat_min_el as usize % crate::settings::SAT_MIN_EL.len()]
    }

    /// SAT-6: more of the prediction under way, in chunks while `more()` says there is time (the radio's UI task
    /// gives it a few milliseconds a pass, at its top clock, between keys and redraws). True while still predicting.
    pub fn sat_work(&mut self, more: &mut dyn FnMut() -> bool) -> bool {
        while self.sat_busy() && more() {
            if let Some(d) = self.sat_data_mut() {
                d.work(CHUNK);
            }
        }
        self.sat_busy()
    }

    /// SAT-6: satellites held and the last prediction's propagations (the firmware's speed line).
    pub fn sat_stats(&self) -> (u8, u32) {
        (self.sat_data().sats(), self.sat_data().propagations())
    }

    /// PWR-26.1: predicting wants the build's speed (SAT-6).
    pub fn sat_busy(&self) -> bool {
        self.sat_data().state() == State::Busy
    }

    /// Every tick: predicting while the screen is open (SAT-6), the alarm (SAT-12), the radio's retunes (SAT-8).
    #[inline(never)]
    pub(crate) fn sat_tick(&mut self) {
        self.sat_tick_with(None);
    }

    /// Prediction tick with the simulator-only fallback: only `SatData::tick`/prediction sees
    /// `utc_at(now_tick).or(fallback)`; alarm timing and radio retune still require the real UTC clock.
    #[inline(never)]
    pub(crate) fn sat_tick_with(&mut self, fallback: Option<u32>) {
        let real = self.utc_ms_now().map(|ms| (ms / 1000) as u32);
        let pred = real.or(fallback);
        let obs = self.sat.here.map(|(a, o, h)| Observer::new(a, o, h));
        let open = self.sat_open();
        let min = self.min_el();
        if let Some(d) = self.sat_data_mut() {
            d.set_min_el(min);
            d.tick(pred, obs, open, BUDGET);
        }
        self.sat.dec = self.sat_dec_now(open);
        self.sat_update(real, open, false);
        let Some(now) = real else { return };
        self.alarm_tick(now);
        if open && self.radio.mode == crate::screens::activity::Mode::Sat {
            if self.sat_on_pass() {
                self.sat_retune(now, false);
            } else {
                self.sat_idle(); // SAT-1: the list tunes no downlink (decision 503)
            }
        }
        if self.sat.toast_at != 0 && self.now().wrapping_sub(self.sat.toast_at) >= TOAST_MS {
            self.sat.toast_at = 0;
        }
    }

    /// SAT-12: the alarm's toast at its lead time, with the alert tone when Alert tones (0 7 5 3) is on.
    fn alarm_tick(&mut self, now: u32) {
        let Some(p) = self.sat_data().alarm() else {
            self.sat.alarm_lead = 0;
            return;
        };
        if self.sat.fired || now + self.sat.alarm_lead as u32 * 60 < p.aos {
            return;
        }
        if now >= p.aos {
            // Risen already (the alarm set late, or the clock read ahead): no toast, and the alarm kept armed. A GPS
            // searching indoors can report a time ahead for a moment; marking it fired then spent the alarm, and the
            // real lead came with nothing (Discord, Nov 26-27; black, Nov 27). It goes at the pass's end (SAT-20).
            return;
        }
        self.sat.fired = true;
        let d = self.sat_data();
        let name = d.sat(p.sat).map(|s| s.name).unwrap_or_default();
        let mut head = ferrite_ui::text::Buf::<20>::new();
        head.set(&name[..name.iter().position(|&c| c == 0).unwrap_or(16)]);
        let mins = p.aos.saturating_sub(now).div_ceil(60);
        let _ = ufmt::uwrite!(head, " {} min", mins);
        let mut body = ferrite_ui::text::Buf::<28>::new();
        let _ = ufmt::uwrite!(body, "{}\u{b0}, rises {}", p.max_el, ferrite_core::sat::look::point8(p.aos_az as f32 * 2.0));
        self.show_toast(head.as_bytes(), body.as_bytes(), true);
        let now = self.now();
        if let Some(t) = self.toast.as_mut() {
            t.until = now.wrapping_add(TOAST_MS);
        }
        self.sat.toast_at = now.max(1);
        self.wake(now); // SAT-12: an alarm you set lights the screen (it stayed dark: black, Nov 27)
        if self.set.alert_tones {
            self.out.push(RadioCmd::Beep { hz: crate::ALERT_HZ, ms: crate::ALERT_MS });
        }
    }

    /// OK while the alarm's toast is up: the pass page (SAT-12). True when it took the key.
    pub(crate) fn sat_toast_ok(&mut self) -> bool {
        if self.sat.toast_at == 0 || self.toast.is_none() {
            return false;
        }
        self.sat.toast_at = 0;
        self.drawn.popup_gone |= self.toast.is_some_and(|t| t.center); // a centred one's box is drawn over again
        self.toast = None;
        if let Some(p) = self.sat_data().alarm() {
            self.sat.cur = Some(p);
            self.open(crate::screens::nav::Dest::Satellites);
            if let crate::Screen::Sat(s) = &mut self.screen {
                *s = crate::screens::sat::SatScr::pass_of(&p);
            }
        }
        true
    }

    /// SAT-20: the status bar's alarm mark ([`ferrite_ui::widgets::StatusBar::sat`]).
    pub(crate) fn sat_mark(&self) -> u16 {
        use ferrite_ui::widgets::{SAT_TEXT, SAT_UP};
        let (Some(p), Some(now)) = (self.sat_data().alarm(), self.sat_pred_now()) else { return 0 };
        let m = if p.up(now) { SAT_UP } else { (p.aos.saturating_sub(now).div_ceil(60) as u16).clamp(1, SAT_UP - 1) };
        m | if (self.now() / 2000) % 2 == 1 { SAT_TEXT } else { 0 }
    }

    /// SAT-12: set or clear the alarm on a pass with a lead (an index into [`LEADS`]); the lead becomes the next
    /// default.
    pub(crate) fn sat_set_alarm(&mut self, p: Pass, lead: u8) {
        let lead = lead.min(LEADS.len() as u8 - 1);
        self.sat.lead = lead;
        let mins = LEADS[lead as usize];
        let on = mins != 0;
        (self.sat.alarm_lead, self.sat.fired) = (mins, false);
        if let Some(d) = self.sat_data_mut() {
            d.set_alarm(on.then_some(p));
        }
    }

    /// The pass page's satellite, its transponder and its choices.
    pub(crate) fn sat_cur(&self) -> Option<(Pass, Sat, Transponder, Prefs)> {
        let p = self.sat.cur?;
        let d = self.sat_data();
        let s = d.sat(p.sat)?;
        let pr = d.prefs(p.sat);
        let t = *s.tp(pr.tp).or(s.tp(0))?;
        Some((p, s, t, pr))
    }

    /// SAT-14.1: the decoder that runs now: the open pass page's transponder's (SSTV or APRS), with satellite mode
    /// running and the SSTV screen not open over it; None otherwise. Kept by [`App::sat_tick`].
    pub fn sat_decoder(&self) -> Option<Decoder> {
        self.sat.dec.filter(|_| !self.sstv.open)
    }

    /// SAT-14.1: the decoder for this tick (the satellite's record read once a tick, as the retune reads it). None
    /// in Low Power Mode (PWR-24.4: the decoders off; satellite mode is closed there too), behind the power-on PIN
    /// (PIN-11), outside satellite mode or off a pass page.
    fn sat_dec_now(&self, open: bool) -> Option<Decoder> {
        if !open || self.pin_locked() || self.low_power() || self.radio.mode != crate::screens::activity::Mode::Sat || !self.sat_on_pass() {
            return None;
        }
        let (_, s, _, pr) = self.sat_cur()?;
        s.decoder(tp_index(&s, &pr))
    }

    /// SAT-13, TX-30, TX-50: the keyed satellite uplink's Radio refusal (unkey at once) and timeout (unkey, say
    /// so). Run from the pass page's tick, and from the app tick while another screen covers it, so
    /// either still unkeys there rather than waiting for the covered page to come back.
    pub(crate) fn sat_keyed_tick(&mut self, live: &LiveAll) {
        if self.radio.keyed != Some(SAT_SLOT) {
            return;
        }
        // the Radio task refused (calibration, read-back, battery under load)
        // TX-50: a refusal after this key-up; unkeyed all the same, in case it keyed
        if let Some(r) = live.tx.refused.filter(|_| live.tx.slot == SAT_SLOT && live.tx.refusals != self.radio.refusals_at_key) {
            self.out.push(RadioCmd::Transmit { slot: SAT_SLOT, on: false });
            self.radio.keyed = None;
            crate::screens::transmit::refuse(self, SAT_SLOT, r);
            return;
        }
        // TX-30: unkey at the timeout; PTT must come up before the next transmission
        if self.now().wrapping_sub(self.radio.t0) >= self.settings().tx_timeout_s() * 1000 {
            self.ptt_released();
            self.show_toast(b"TX timeout", b"release PTT", false);
            self.timeout_beep = self.now().wrapping_add(400).max(1);
        }
    }

    /// SAT-8: the downlink retuned once a second; the uplink and tone sent with it (the Radio task uses them at
    /// the next key-up and, keyed, every [`TX_RETUNE_S`]). `force`: now, whatever changed (a key).
    #[inline(never)]
    pub(crate) fn sat_retune(&mut self, now: u32, force: bool) {
        let Some((p, _, t, pr)) = self.sat_cur() else { return };
        let keyed = self.radio.keyed == Some(SAT_SLOT);
        // SAT-10: the arming tone for its first seconds on the first key-up of a pass (its end retunes at once)
        let tone = if keyed && self.now().wrapping_sub(self.sat.arm_until) > u32::MAX / 2 { t.arm } else { t.tone };
        if !force && now == self.sat.sent_s && tone == self.sat.sent.2 {
            return;
        }
        let l = self.sat_data().look(p.sat, now).unwrap_or_default();
        let (down, up) = corrected(&t, &l, &pr);
        let was = self.sat.sent;
        self.sat.sent_s = now;
        // SAT-8.2: only past DOWN_STEP of drift (a key, or the first tune from SAT_IDLE, always)
        let down = if force || was.0 == ferrite_core::msg::SAT_IDLE || down.abs_diff(was.0) >= DOWN_STEP { down } else { was.0 };
        if down != was.0 || force {
            self.out.push(RadioCmd::SatRx(down));
        }
        let up_due = !keyed || force || now.is_multiple_of(TX_RETUNE_S);
        let up = if up_due { up } else { was.1 };
        if up != was.1 || force {
            self.out.push(RadioCmd::SatUp(up));
        }
        if tone != was.2 || pr.hd != was.3 || pr.power != was.4 || force {
            self.out.push(RadioCmd::SatTone { tone, hd: pr.hd, power: pr.power });
        }
        self.sat.sent = (down, up, tone, pr.hd, pr.power);
    }

    /// The mode's start and stop (MODE-2): both chips taken with the downlink tuned, or given back (SAT-1).
    /// Decision 503: the downlink only with a pass open that is still there; otherwise (the list, a satellite since
    /// deleted) both chips taken with nothing tuned. Sending nothing, as a pass left from an earlier visit whose
    /// satellite had gone did, left the Radio task on home with SAT-25's monitor latched on the active slot: its
    /// route and the amp open on the noise (black, Nov 29, 2026).
    pub(crate) fn sat_start(&mut self) {
        self.sat.sent = (ferrite_core::msg::SAT_IDLE, 0, 0, false, 0);
        match self.utc_ms_now().map(|ms| (ms / 1000) as u32) {
            Some(now) if self.sat_on_pass() && self.sat_cur().is_some() => self.sat_retune(now, true),
            _ => self.out.push(RadioCmd::SatRx(ferrite_core::msg::SAT_IDLE)),
        }
    }

    /// A pass open on the satellite screen (up or under the screen up): its page, pointing page, keyed or options.
    pub(crate) fn sat_on_pass(&self) -> bool {
        use crate::Screen;
        core::iter::once(&self.screen).chain(self.back.iter().flatten()).any(|s| matches!(s, Screen::Sat(x) if x.on_pass()))
    }

    /// SAT-1 (decision 503): the pass list: both chips kept with nothing tuned, once, unkeyed; the next pass page
    /// tunes its downlink at once.
    fn sat_idle(&mut self) {
        if self.sat.sent.0 != ferrite_core::msg::SAT_IDLE && self.radio.keyed.is_none() {
            self.out.push(RadioCmd::SatRx(ferrite_core::msg::SAT_IDLE));
            (self.sat.sent, self.sat.sent_s) = ((ferrite_core::msg::SAT_IDLE, 0, 0, false, 0), 0);
        }
    }

    /// PTT on the pass page (SAT-10, SAT-13): the uplink keyed with the access tone (the arming tone first on a
    /// pass's first key-up), or refused as any key-up.
    pub(crate) fn sat_ptt(&mut self) {
        use crate::screens::transmit;
        use ferrite_core::txplan::{self, Refusal};
        let Some((p, _, t, _)) = self.sat_cur() else { return };
        if !t.tx() {
            return transmit::refuse(self, SAT_SLOT, Refusal::ReceiveOnlyHere);
        }
        if self.qmenu.is_some() || self.remote_tx_refused() {
            return;
        }
        let up = self.sat.sent.1.max(t.up);
        let refusal = if self.pin_locked() {
            Some(Refusal::Locked) // PIN-11: nothing keys behind the power-on PIN
        } else if self.radio.keyed.is_some() {
            Some(Refusal::InProgress)
        } else if !self.radio.tx_built {
            Some(Refusal::RxOnlyBuild)
        } else if self.radio.batt_cut {
            Some(Refusal::Battery)
        } else {
            txplan::check(up, self.set.tx_region(), self.set.extend_tx).err()
        };
        if let Some(r) = refusal {
            return transmit::refuse(self, SAT_SLOT, r);
        }
        if t.arm != 0 && self.sat.armed != p.aos {
            self.sat.armed = p.aos;
            self.sat.arm_until = self.now().wrapping_add(ARM_MS);
        } else {
            self.sat.arm_until = self.now();
        }
        self.radio.keyed = Some(SAT_SLOT);
        self.radio.refusals_at_key = self.radio.refusals_seen; // TX-50
        self.radio.t0 = self.now();
        if let Some(now) = self.utc_ms_now().map(|ms| (ms / 1000) as u32) {
            self.sat_retune(now, true);
        }
        let region = txplan::Region::ALL.iter().position(|&r| r == self.set.tx_region()).unwrap_or(0) as u8;
        self.out.push(RadioCmd::TxPlan { tx: self.sat.sent.1, region, extend: self.set.extend_tx, confirmed: false });
        self.out.push(RadioCmd::Transmit { slot: SAT_SLOT, on: true });
    }
}

/// The simulator's and bench builds' satellites: data.ferritefw.dev's fixture (CelesTrak elements of Oct 31,
/// 2026, SatNOGS transponders; CC BY-SA 4.0), as Console would send them; SO-50's arming tone added (SAT-10).
pub fn sample() -> [Sat; 5] {
    use ferrite_core::sat::{tle, Kind, Transponder as T};
    let el = |a: &[u8], b: &[u8]| tle::parse(a, b).unwrap_or_default();
    let name = |n: &[u8]| {
        let mut b = [0u8; 16];
        b[..n.len()].copy_from_slice(n);
        b
    };
    let tp = |up: Freq10, down: Freq10, tone: u16, kind: Kind| T { up, down, tone, arm: 0, kind };
    let none = T::default();
    [
        Sat {
            id: 25_544,
            name: name(b"ISS"),
            el: el(
                b"1 25544U 98067A   26304.75703384  .00006360  00000+0  12291-3 0  9994",
                b"2 25544  51.6332 344.2755 0007028 332.5119  27.5497 15.49131714592920",
            ),
            tps: [
                tp(14_599_000, 43_780_000, 670, Kind::Voice),
                tp(14_449_000, 14_580_000, 0, Kind::Voice),
                tp(14_520_000, 14_580_000, 0, Kind::Voice),
                tp(14_582_500, 14_582_500, 0, Kind::Aprs),
                tp(43_782_500, 43_782_500, 0, Kind::Aprs),
            ],
            ntp: 5,
            ..Default::default()
        },
        Sat {
            id: 27_607,
            name: name(b"SO-50"),
            el: el(
                b"1 27607U 02058C   26304.82911449  .00000904  00000+0  12403-3 0  9995",
                b"2 27607  64.5527  66.1378 0068979 237.1936 122.2515 14.83296838284727",
            ),
            tps: [T { arm: 744, ..tp(14_585_000, 43_679_500, 670, Kind::Voice) }, none, none, none, none],
            ntp: 1,
            ..Default::default()
        },
        Sat {
            id: 40_908,
            name: name(b"LILACSAT-2"),
            el: el(
                b"1 40908U 15049K   26304.94554550  .00018681  00000+0  27069-3 0  9992",
                b"2 40908  97.4479 347.2901 0007925 107.5381 252.6740 15.55884743616983",
            ),
            tps: [tp(14_439_000, 14_439_000, 0, Kind::Aprs), none, none, none, none],
            ntp: 1,
            ..Default::default()
        },
        Sat {
            id: 63_213,
            name: name(b"TEVEL2-4"),
            el: el(
                b"1 63213U 25052D   26304.45667330  .00018502  00000+0  47709-3 0  9993",
                b"2 63213  97.3717 201.3703 0003020  36.1670 323.9779 15.39230540 91041",
            ),
            tps: [tp(14_597_000, 43_640_000, 0, Kind::Voice), none, none, none, none],
            ntp: 1,
            ..Default::default()
        },
        // RS-44 (RADIOSPUTNIK): the FT4 downlink this screen listens to. The transponder (not the CW
        // beacon): uplink centred 145.965 MHz, downlink centred 435.640 MHz (145.965 + 435.640 = 581.605).
        Sat {
            id: 44_909,
            name: name(b"RS-44"),
            el: el(
                b"1 44909U 19096E   26304.50000000  .00000050  00000+0  28000-4 0  9995",
                b"2 44909  82.5200 120.0000 0012000  90.0000 270.0000 12.60000000 30000",
            ),
            tps: [tp(14_596_500, 43_564_000, 0, Kind::Voice), none, none, none, none],
            ntp: 1,
            ..Default::default()
        },
    ]
}

/// The simulator's satellite time when its clock isn't set (headless runs): 2026-11-01 14:00 UTC, a day after
/// the sample's elements.
pub const SIM_T0: u32 = 1_793_541_600;

/// The declination at the sample's fix (Ottawa, about 13° W), 0.1° east positive (SAT-18).
pub const SIM_DECL: i16 = -130;

/// The sample in RAM, its choices with it (the App's tests; the simulator's `--sats` fixture), predicted on the
/// host as on the radio (SAT-6). The simulator itself keeps its satellites in its store, as the radio does.
pub struct SimSats(pub [Sat; 5], core::cell::Cell<[Option<Prefs>; 5]>);

impl SimSats {
    pub fn new(list: [Sat; 5]) -> SimSats {
        SimSats(list, core::cell::Cell::new([None; 5]))
    }
}

impl ferrite_core::sat::SatSource for SimSats {
    fn count(&self) -> u8 {
        self.0.len() as u8
    }
    fn get(&self, i: u8) -> Option<Sat> {
        self.0.get(i as usize).copied()
    }
    fn declination(&self) -> Option<i16> {
        Some(SIM_DECL)
    }
    fn prefs(&self, i: u8) -> Option<Prefs> {
        self.1.get().get(i as usize).copied().flatten()
    }
    fn set_prefs(&self, i: u8, p: Prefs) {
        let mut a = self.1.get();
        if let Some(x) = a.get_mut(i as usize) {
            *x = Some(p);
        }
        self.1.set(a);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SAT-8: both sides corrected, or the 70 cm side only; the trim on the downlink.
    #[test]
    fn doppler_rules() {
        let so50 = Transponder { up: 14_585_000, down: 43_679_500, tone: 670, arm: 744, kind: ferrite_core::sat::Kind::Voice };
        let l = Look { rate: -6.85, ..Default::default() }; // coming closer
        let both = Prefs::default();
        assert_eq!(corrected(&so50, &l, &both), (43_680_498, 14_584_667));
        // SAT-8: the 70 cm side only leaves the 2 m uplink alone; the trim moves the downlink
        let uhf = Prefs { uhf_only: true, trim: 20, ..Default::default() };
        assert_eq!(corrected(&so50, &l, &uhf), (43_680_518, 14_585_000));
        // V/U: the 2 m downlink stays, the 70 cm uplink moves
        let ao91 = Transponder { up: 43_525_000, down: 14_596_000, ..so50 };
        let (d, u) = corrected(&ao91, &l, &uhf);
        assert_eq!(d, 14_596_020);
        assert!(u < 43_525_000);
    }
}
