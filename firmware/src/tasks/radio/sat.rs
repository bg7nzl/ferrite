//! Satellite mode (manual chapter 28a): both chips while the satellite screen is open (SAT-1, SAT-14), the
//! downlink retuned as the UI sends it (once a second, Doppler-corrected, SAT-8), and in the `tx` build the uplink
//! keyed on the other chip in full duplex (the downlink left receiving, `Path::key_up_fd`) or on a plain key-up in
//! half duplex (SAT-11), with the access tone (the arming tone first, as the UI sends it, SAT-10). The relay never
//! moves: a transponder that transmits is on 2 m and 70 cm (SAT-13), a receive-only downlink above HF (SAT-28),
//! refused at load and here by `Cause::Auto`. SAT-14.1: the downlink's audio (EARO) feeds the decoder a satellite's
//! transponder carries, its squelch sent as the APRS slot's (SAT-14.3).

use super::*;
#[cfg(feature = "tx")]
use super::ftx::FtxTxRun;

/// Satellite mode's own index in [`Radio::tuned`] (after the scope's).
pub(super) const SAT_TUNED: u8 = 6;
/// The UI's transmit slot for the uplink (`ferrite_app::sat::SAT_SLOT`).
#[cfg(feature = "tx")]
pub(super) const SAT_SLOT: u8 = 4;

/// Satellite mode running: the downlink, the uplink for the next key-up (and keyed, the one it is on), the
/// access or arming tone, half duplex.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct SatRun {
    pub down: Freq10,
    pub up: Freq10,
    pub tone: u16,
    pub hd: bool,
    /// The uplink's power (TX-9 levels: the satellite's choice, Low to start; SAT-22).
    pub power: u8,
}

impl Radio {
    /// SAT-1: on (or retuned) on the downlink, or off with 0: everything back as before (the next tick retunes the
    /// slots and the active slot's receive path).
    pub(super) async fn sat_rx(&mut self, f: Freq10) {
        if f == 0 {
            #[cfg(feature = "tx")]
            {
                // A frame already keyed is released first (that restores its REG_3B and takes `self.ftx_tx`); an
                // armed one has nothing to unkey and is simply dropped.
                if self.path.keyed().is_some() && self.tx.slot == SAT_SLOT {
                    self.sat_unkey().await;
                }
                self.ftx_tx = None;
                self.tx.carrier.leave();
            }
            self.sat_zif = false;
            let was = self.sat.take();
            // RS-44's zero-IF receiver: every chip that entered it gets its stock IF/AFC back before the ordinary
            // receive set-up, whichever downlink the pass was last on (the record, not `was.down`).
            self.sat_zif_restore(None);
            if was.is_some() {
                self.tuned = [None; 2];
                self.live.mode = ModeLive::Off;
                speaker(false);
                let a = self.slots[self.active as usize].freq;
                self.select_rx(a, Cause::Auto).await;
                log(b"sat off", 0);
            }
            return;
        }
        let old = self.sat.unwrap_or(SatRun { down: 0, up: 0, tone: 0, hd: false, power: 0 });
        let was = self.sat.replace(SatRun { down: f, ..old });
        if was.is_none() {
            // SAT-14: Battery Save's receivers awake (the tick steps it as busy); watch and scans don't run.
            let a = self.save.activity(now_ms());
            self.apply(a).await;
            self.tuned = [None; 2];
            speaker(false);
            log(b"sat on, khz ", f / 100);
        }
        if self.path.keyed().is_none() || self.tx_chip() != Some(Sel::rx(f).chip()) {
            self.sat_tune().await;
        }
    }

    /// The chip that transmits now, if any.
    fn tx_chip(&self) -> Option<u8> {
        #[cfg(feature = "tx")]
        return self.tx.chip;
        #[cfg(not(feature = "tx"))]
        None
    }

    /// Put back every chip that entered zero-IF except `keep` (the downlink still in zero-IF, when the App has the
    /// mark on), clearing a chip's record only after its stock IF/AFC are written. A keyed chip is left alone and its
    /// mark kept for the next pass: receive registers must not go to a chip that is transmitting.
    fn sat_zif_restore(&mut self, keep: Option<u8>) -> bool {
        let mut any = false;
        for n in 0..2u8 {
            if Some(n) == keep || self.tx_chip() == Some(n) || !self.has(n) {
                continue;
            }
            let mut mask = self.sat_zif_chips;
            if radio_chip::zif_restore(&mut self.chip(n), &mut mask, n) {
                self.sat_zif_chips = mask;
                self.tuned[n as usize] = None;
                self.rx_set[n as usize] = None;
                any = true;
            }
        }
        any
    }

    /// The downlink's chip on it, the other chip asleep unless keyed; the receive path to it.
    async fn sat_tune(&mut self) {
        let Some(r) = self.sat.filter(|r| r.down != ferrite_core::msg::SAT_IDLE) else {
            // the pass list: every chip that entered zero-IF gets its stock IF/AFC back before it sleeps
            self.sat_zif_restore(None);
            // the pass list: both chips taken, asleep
            for n in 0..2u8 {
                if self.tx_chip() != Some(n) {
                    self.tune_chip(n, None).await;
                }
            }
            return;
        };
        let n = Sel::rx(r.down).chip();
        // Only the current downlink may stay in zero-IF; a chip the downlink has left is restored first.
        self.sat_zif_restore(self.sat_zif.then_some(n));
        if self.tx_chip() != Some(n) {
            if self.sat_zif {
                self.sat_tune_zif(n, r.down).await;
            } else {
                self.tune_chip(n, Some((SAT_TUNED, r.down))).await;
            }
        }
        if self.path.keyed().is_none() {
            if self.tx_chip() != Some(n ^ 1) {
                self.tune_chip(n ^ 1, None).await;
            }
            self.select_rx(r.down, Cause::Auto).await;
        }
    }

    /// RS-44's downlink on chip `n` in zero-IF, as FT8's own receiver is tuned (`tune_zif`): the FT4 DSP task
    /// takes the raw baseband, not the voice path, so there is no FM receive set-up (`tune_chip`) and the
    /// chip's `AfOut::Raw(5)` must survive every tick.
    async fn sat_tune_zif(&mut self, n: u8, f: Freq10) {
        if self.tuned[n as usize] == Some((SAT_TUNED, f)) {
            return;
        }
        self.tuned[n as usize] = Some((SAT_TUNED, f));
        self.rx_set[n as usize] = None;
        self.maybe_awake |= 1 << n;
        if self.woke[n as usize].is_none() {
            self.woke[n as usize] = Some(now_ms() as u32);
        }
        self.sat_zif_chips = radio_chip::zif_enter(self.sat_zif_chips, n);
        radio_chip::tune_zif(&mut self.chip(n), f);
    }

    /// The tick in satellite mode (instead of watch and scans): keyed, the sequencer's checks; the downlink's level
    /// and squelch to the UI, its audio on the speaker (in full duplex while keyed too, SAT-11).
    pub(super) async fn sat_tick(&mut self) {
        let Some(r) = self.sat else { return };
        let a = self.save.tick(now_ms(), true);
        self.apply(a).await;
        let now = now_ms() as u32;
        #[cfg(feature = "tx")]
        let mut keyed = self.path.keyed().is_some();
        #[cfg(not(feature = "tx"))]
        let keyed = self.path.keyed().is_some();
        #[cfg(feature = "tx")]
        {
            // RS-44's FT4 key-up waits for its frame start in the shared `Armed` state (its due time already wakes
            // the main loop), then this takes it before `ftx_tx_step` would run FT8's own half-duplex begin. That
            // step's Sending branch ticks the sequencer itself, so only a non-FT4 key-up ticks it here (never twice).
            if let Some(FtxTxRun::Armed { slot_t0_us, due_us, tx_f, audio_hz, pa, power, region, extend, proto, duplex }) = self.ftx_tx {
                // Only a satellite (full-duplex) key-up is ours: a ground half-duplex `Armed` left in the
                // shared slot must not be keyed through `sat_ft4_begin` (ftx.rs's own guard is the backstop).
                if duplex && Instant::now().as_micros() >= due_us {
                    self.ftx_tx = None;
                    self.sat_ft4_begin(slot_t0_us, tx_f, audio_hz, pa, power, region, extend, proto).await;
                }
            }
            if self.ftx_tx.is_some() {
                self.ftx_tx_step().await;
            } else if keyed {
                self.tx_tick(now).await;
            }
            keyed = self.path.keyed().is_some();
        }
        let _ = now;
        if !keyed {
            self.sat_tune().await; // back after an unkey (the unkey cleared `tuned`)
        }
        let n = Sel::rx(r.down).chip();
        if r.down == ferrite_core::msg::SAT_IDLE || !self.has(n) || self.tx_chip() == Some(n) || self.tuned[n as usize] != Some((SAT_TUNED, r.down)) {
            // SAT-1 (decision 503): nothing heard with no downlink (the pass list after a pass page: the amp the
            // pass left on stayed on, as `sat_rx` turns it off only at the mode's start)
            if !keyed && SPEAKER_ON.load(core::sync::atomic::Ordering::Relaxed) {
                speaker(false);
            }
            if !self.sat_zif {
                self.aprs_squelch(false); // ordinary FM: close the downlink's APRS squelch
            }
            self.live.mode = ModeLive::Sat { rssi: -127, open: false, tx_done: self.ftx_tx_done, miss: self.sat_tx_miss, miss_why: self.sat_tx_miss_why };
            return;
        }
        let zif = self.sat_zif;
        let mut bk = self.chip(n);
        let (rssi, st) = (bk.rssi_dbm(), bk.status());
        if zif {
            // RS-44's zero-IF FT4 receiver: `tune_zif` put raw baseband on EARO (`AfOut::Raw(5)`), the DSP
            // task reads it, and this tick must not mute it or move the speaker for the voice path. A key
            // beep mutes every tuned chip's REG_47 (`beep_mute`), so put raw baseband back here as FT8's
            // `ftx_report` does; the register shadow makes an unchanged write free.
            bk.af_out(AfOut::Raw(5));
            self.live.mode = ModeLive::Sat { rssi, open: st.squelch_open, tx_done: self.ftx_tx_done, miss: self.sat_tx_miss, miss_why: self.sat_tx_miss_why };
            return;
        }
        // SQL-9.4: a monitor on the active slot (SIDE1 on the pass page) opens the downlink whatever it hears.
        // SAT-25: the downlink is no slot, so a slot's own mute or off doesn't squelch it
        let monitored = self.monitor & 1 << self.active != 0;
        let open = st.squelch_open || monitored;
        let hear = open && !(keyed && r.hd) && !self.muted;
        self.chip(n).af_out(if hear { AfOut::Normal } else { AfOut::Mute });
        // SAT-14.3: the downlink's squelch is the APRS decoder's (a satellite's APRS transponder during its pass;
        // the DSP task captures for AFSK only while the UI asked for it), never while the uplink is keyed
        self.aprs_squelch(hear && !keyed);
        if keyed {
            // SAT-11.1 (decision 433): PB8 on silences the radio's own mic (decision 431), so full duplex keeps it as
            // any key-up has it (off, or held for a speaker mic, SND-12) and hears the downlink on PE4 alone.
            super::pb8(false);
            AMP_EN[1].write(hear);
        } else {
            speaker(hear);
        }
        self.live.mode = ModeLive::Sat { rssi, open, tx_done: self.ftx_tx_done, miss: self.sat_tx_miss, miss_why: self.sat_tx_miss_why };
    }

    /// SAT-8: the uplink for the next key-up; keyed, the transmitting chip retuned there (to confirm on the bench:
    /// a retune while keyed must not click or unlock, SAT-8's open point). SAT-8.1: a retune while keyed passes the
    /// key-up's frequency checks first, or the transmission ends there (a review of Nov 20, 2026: the uplink was
    /// retuned keyed with no band-plan, emergency or power-table check).
    pub(super) async fn sat_up(&mut self, f: Freq10) {
        let Some(r) = self.sat.as_mut() else { return };
        r.up = f;
        #[cfg(feature = "tx")]
        if matches!(self.ftx_tx, Some(FtxTxRun::Sending { .. } | FtxTxRun::Gfsk { .. } | FtxTxRun::Carrier { .. })) {
            // RS-44's per-symbol loop or the fixed-frequency carrier window owns REG_38/39 now; a raw retune here
            // would overwrite it. RS-44's uplink frequency comes from `TxPlan.tx` (`sat_ftx_tx`), not from `r.up`,
            // so skipping the retune loses nothing the frame needs.
            return;
        }
        #[cfg(feature = "tx")]
        if let (Some(n), true) = (self.tx.chip, self.tx.slot == SAT_SLOT && self.path.keyed().is_some()) {
            if self.tuned[n as usize].is_some_and(|(_, was)| was != f) {
                if let Err(why) = self.retune_ok(f).and(if Sel::tx(f).chip() == n { Ok(()) } else { Err(Refusal::OutOfBand) }) {
                    log(b"sat: uplink retune refused ", why as u32);
                    self.transmit_cut().await;
                    return self.refuse(SAT_SLOT, why);
                }
                let w = self.tx.cal.map_or(f, |c| c.tx_word(f));
                self.chip(n).set_freq(w * 10);
                self.tuned[n as usize] = Some((SAT_SLOT, f));
            }
        }
    }

    /// SAT-8.1: may the keyed uplink move to `f`: the key-up's frequency checks (`TxCal::keyed_retune`) with the
    /// region and Extend TX of the last plan and the key-up's power level.
    #[cfg(feature = "tx")]
    fn retune_ok(&self, f: Freq10) -> Result<(), Refusal> {
        let (region, extend) = self.tx.region.ok_or(Refusal::Locked)?;
        let power = self.tx.data.unwrap_or(self.tx.power[self.tx.slot as usize % 4]).min(2);
        self.tx.cal.ok_or(Refusal::NotCalibrated)?.keyed_retune(f, region, extend, power)
    }

    /// SAT-10, SAT-11: the uplink's tone (keyed: on the transmitting chip now, the arming tone giving way to the
    /// access tone), half duplex and the power for the next key-up.
    pub(super) fn sat_tone(&mut self, tone: u16, hd: bool, power: u8) {
        let Some(r) = self.sat.as_mut() else { return };
        let changed = r.tone != tone;
        (r.tone, r.hd, r.power) = (tone, hd, power.min(2));
        #[cfg(feature = "tx")]
        if let (Some(n), true) = (self.tx.chip, changed && self.tx.slot == SAT_SLOT && self.path.keyed().is_some()) {
            self.chip(n).ctcss_tx(tone);
        }
        let _ = changed;
    }

    /// The App says whether the downlink is RS-44's zero-IF one (no frequency guess). Turning it off restores the
    /// stock IF/AFC of every chip that entered zero-IF (the current downlink or not) before the ordinary receive
    /// set-up; a repeated off still finishes a restore deferred while its chip was keyed. [`Radio::sat_rx`] clears
    /// it when the mode ends.
    pub(super) async fn sat_zif(&mut self, on: bool) {
        let was = core::mem::replace(&mut self.sat_zif, on);
        if on {
            if was {
                return;
            }
            // The chip's set-up changes: force `sat_tune` to reinstall zero-IF (its marker alone would not). This
            // clears only the current downlink; a chip the downlink left is restored by `sat_tune` itself.
            if let Some(r) = self.sat.filter(|r| r.down != ferrite_core::msg::SAT_IDLE) {
                let n = Sel::rx(r.down).chip();
                if self.tx_chip() != Some(n) {
                    self.tuned[n as usize] = None;
                    self.rx_set[n as usize] = None;
                }
            }
        } else {
            let restored = self.sat_zif_restore(None);
            if !was && !restored {
                // Nothing changed and nothing was owed (a repeated off): no set-up to reinstall.
                return;
            }
        }
        // A restore may still be owed with no satellite mode (a deferred keyed chip), but there is no downlink to
        // reinstall here: `sat_tune`'s pass-list branch would sleep ordinary receive.
        if self.sat.is_none() {
            return;
        }
        if self.path.keyed().is_none() {
            self.sat_tune().await;
        }
    }
}

#[cfg(feature = "tx")]
impl Radio {
    /// P1-9: a satellite FT4 frame that did not go out: count it (wrapping, as `tx_done`) and keep the reason
    /// [`ModeLive::Sat`] reports.
    fn sat_miss(&mut self, why: SatTxMiss) {
        self.sat_tx_miss = self.sat_tx_miss.wrapping_add(1);
        self.sat_tx_miss_why = why;
    }

    /// A satellite key-up refused by the Radio task's own checks: the usual [`Radio::refuse`] answer, and the
    /// frame counted as a miss with its reason.
    fn sat_refuse(&mut self, why: Refusal) {
        self.refuse(SAT_SLOT, why);
        self.sat_miss(SatTxMiss::Refused(why));
    }

    /// PTT on the pass page: the uplink keyed (SAT-11): full duplex on the other chip with the downlink left
    /// receiving, or half duplex (asked for, or both ends on one chip: a V/V transponder, an APRS digipeater) as
    /// a plain key-up; every normal check (region, calibration, battery, duty, PTT since boot: SAT-13).
    pub(super) async fn sat_key(&mut self) {
        if self.tx.carrier.t0_ms.is_some() {
            // A carrier session owns the transmitter (window on air, keying, or between windows): refuse without
            // touching the session start.
            return self.refuse(SAT_SLOT, Refusal::InProgress);
        }
        let now = now_ms() as u32;
        if let Some(c) = crate::chan::TX_CAL.try_take() {
            (self.tx.cal, self.tx.gauge) = c;
        }
        let Some(r) = self.sat else { return self.refuse(SAT_SLOT, Refusal::Locked) };
        let Some((f, region, extend, _)) = self.tx.plan.take() else {
            return self.refuse(SAT_SLOT, Refusal::Locked);
        };
        if !self.ptt_seen_released() {
            return self.refuse(SAT_SLOT, Refusal::PttAtBoot);
        }
        let n = Sel::tx(f).chip();
        let fd = !r.hd && n != Sel::rx(r.down).chip();
        let req = Req {
            tx: f,
            rx: r.down,
            kind: TxKind::Voice,
            person: true,
            confirmed: false,
            am: false,
            rx_only: false,
            busy: false,
            hf_si: false,
            si_on: self.si.mode().is_some(),
            region,
            extend,
            cal_ok: self.tx.cal.is_some(),
            cal_window: self.tx.cal.is_some_and(|c| c.in_window(f)),
            batt_ok: self.battery_ok(),
            power: r.power,
        };
        if let Err(why) = self.tx.seq.check(&req, &self.path, now) {
            return self.refuse(SAT_SLOT, why);
        }
        // CAL-6.1: a band whose curves failed a check is locked; outside every row, not calibrated
        let pa = match self.tx.cal.map(|c| c.pa(f, r.power)) {
            Some(Ok(pa)) => pa,
            Some(Err(why)) => return self.refuse(SAT_SLOT, why),
            None => return self.refuse(SAT_SLOT, Refusal::NotCalibrated),
        };
        if !self.has(n) {
            return self.refuse(SAT_SLOT, Refusal::Locked);
        }
        crate::chan::RF_STATE.fetch_or(crate::chan::RF_BUSY_KEYED, core::sync::atomic::Ordering::Relaxed);
        crate::tasks::gps::pb10_low_now();
        if !fd {
            speaker(false);
        }
        self.ldo_on(n);
        self.tuned[n as usize] = Some((SAT_SLOT, f));
        self.tx_take(n); // TX-49.2: whatever else had the uplink's chip off
        let setup = self.tx_chip_setup(f, false, r.tone, false);
        radio_chip::tx_setup(&mut self.chip(n), &setup);
        self.rx_set[n as usize] = None; // SQL-18.10: the next receive tune is the full one
        self.tx.pa = pa;
        self.tx.fault = false;
        (self.tx.data, self.tx.slot, self.tx.dialled) = (Some(r.power), SAT_SLOT, false);
        let mic_src = self.mic_route(); // SND-12.7
        self.live.tx = TxLive { keyed: false, slot: SAT_SLOT, mic: 0, refused: None, refusals: self.live.tx.refusals, dtmf_sent: self.live.tx.dtmf_sent, voice: self.live.tx.voice, ptt_stuck: self.live.tx.ptt_stuck, mic_src };
        let mut st = Steps::default();
        let k = if fd { self.tx.seq.key_fd(&req, &mut self.path, now, &mut st) } else { self.tx.seq.key(&req, &mut self.path, now, &mut st) };
        if let Err(why) = k {
            self.unkeyed();
            return self.refuse(SAT_SLOT, why);
        }
        self.run(&st).await;
        if self.tx.fault {
            let mut st = Steps::default();
            self.tx.seq.safe(&mut self.path, now_ms() as u32, &mut st);
            self.run(&st).await;
            self.unkeyed();
            return self.refuse(SAT_SLOT, Refusal::Locked);
        }
        self.tx.chip = Some(n);
        self.live.tx.keyed = true;
        log(if fd { b"sat key fd, khz " } else { b"sat key hd, khz " }, f / 100);
    }

    /// The key-up's request: a data key-up at the uplink frequency, the downlink kept receiving (SAT-11's full
    /// duplex), the same checks every other key-up gets (TX-17).
    fn sat_ft4_req(&mut self, tx_f: Freq10, rx: Freq10, region: Region, extend: bool, power: u8) -> Req {
        Req {
            tx: tx_f,
            rx,
            kind: TxKind::Data,
            person: true,
            confirmed: false,
            am: false,
            rx_only: false,
            busy: false,
            hf_si: false,
            si_on: self.si.mode().is_some(),
            region,
            extend,
            cal_ok: self.tx.cal.is_some(),
            cal_window: self.tx.cal.is_some_and(|c| c.in_window(tx_f)),
            batt_ok: self.battery_ok(),
            power,
        }
    }

    /// RS-44's uplink FT4 frame: checks it like a key-up, then waits for the frame start in
    /// [`FtxTxRun::Armed`] (so no carrier starts early) or keys now. `audio_hz == 0` cancels: a pending frame is
    /// dropped and a live one is
    /// unkeyed (which also restores its `REG_3B` and takes `self.ftx_tx`).
    pub(super) async fn sat_ftx_tx(&mut self, elapsed_ms: u16, audio_hz: u16, power: u8) {
        if audio_hz == 0 {
            if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
                // A carrier window owns the transmitter; a frame cancel does not touch it.
                return;
            }
            // Keyed first (its unkey restores REG_3B and takes `self.ftx_tx`); an armed frame has nothing to unkey.
            if self.path.keyed().is_some() && self.tx.slot == SAT_SLOT {
                self.sat_unkey().await;
            }
            self.ftx_tx = None;
            return;
        }
        if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
            // Reverse exclusion: a carrier window is on air; refuse without interrupting it.
            return self.refuse(SAT_SLOT, Refusal::InProgress);
        }
        if self.tx.carrier.t0_ms.is_some() {
            // A carrier session owns the transmitter (keying or between windows): refuse without touching the
            // session start or counting a frame miss.
            return self.refuse(SAT_SLOT, Refusal::InProgress);
        }
        if self.ftx_tx.is_some() {
            // A frame is already armed or on air; this one never reaches the transmit path.
            self.sat_miss(SatTxMiss::Busy);
            return;
        }
        let Some(r) = self.sat else { return self.sat_refuse(Refusal::Locked) };
        let cmd_us = Instant::now().as_micros();
        let elapsed_us = u64::from(elapsed_ms) * 1_000;
        let Some(frame_start_us) = ferrite_core::ftx_ft4::frame_start_us(elapsed_us) else {
            self.sat_miss(SatTxMiss::Late);
            return;
        };
        if let Some(c) = crate::chan::TX_CAL.try_take() {
            (self.tx.cal, self.tx.gauge) = c;
        }
        let Some((tx_f, region, extend, _)) = self.tx.plan.take() else {
            return self.sat_refuse(Refusal::Locked);
        };
        if !self.ptt_seen_released() {
            return self.sat_refuse(Refusal::PttAtBoot);
        }
        let power = power.min(2);
        let n = Sel::tx(tx_f).chip();
        // Full duplex is the point of this path: the downlink's chip keeps receiving. RS-44's 2 m uplink and 70 cm
        // downlink are always on different chips, so the same chip means the App sent a plan this mode cannot key.
        if !self.has(n) || n == Sel::rx(r.down).chip() {
            return self.sat_refuse(Refusal::Locked);
        }
        let req = self.sat_ft4_req(tx_f, r.down, region, extend, power);
        if let Err(why) = self.tx.seq.check(&req, &self.path, now_ms() as u32) {
            return self.sat_refuse(why);
        }
        let pa = match self.tx.cal.map(|c| c.pa(tx_f, power)) {
            Some(Ok(pa)) => pa,
            Some(Err(why)) => return self.sat_refuse(why),
            None => return self.sat_refuse(Refusal::NotCalibrated),
        };
        let slot_t0_us = cmd_us.saturating_sub(elapsed_us);
        let due_us = slot_t0_us + frame_start_us;
        if Instant::now().as_micros() < due_us {
            // The shared FT8 `Armed` carries exactly this state and its due time wakes the main loop; `sat_tick`
            // takes it at that time so FT8's half-duplex begin never runs.
            self.ftx_tx = Some(FtxTxRun::Armed { slot_t0_us, due_us, tx_f, audio_hz, pa, power, region, extend, proto: FtxProto::Ft4, duplex: true });
            log(b"sat ft4 armed ms ", elapsed_ms as u32);
        } else {
            self.sat_ft4_begin(slot_t0_us, tx_f, audio_hz, pa, power, region, extend, FtxProto::Ft4).await;
        }
    }

    /// Key RS-44's uplink full duplex at the frame's start and hand the frame to the shared symbol loop. The
    /// downlink's chip is not slept (FT8's `ftx_tx_begin` does that and keys `key()`, not `key_fd`), and nothing is
    /// muted. The pure-carrier expect goes in `self.ftx_tx` first so `key_chip` verifies `key_carrier`'s read-back.
    async fn sat_ft4_begin(&mut self, slot_t0_us: u64, tx_f: Freq10, audio_hz: u16, pa: u8, power: u8, region: Region, extend: bool, proto: FtxProto) {
        let Some(r) = self.sat else {
            // No satellite mode: the frame cannot be sent. Current callers already hold `self.sat`, so this is a
            // guard; count it should a future caller miss that.
            self.sat_miss(SatTxMiss::NotSent);
            return;
        };
        let now_us = Instant::now().as_micros();
        let elapsed_us = now_us.saturating_sub(slot_t0_us);
        let Some((k0, next_edge_us)) = proto.start(elapsed_us) else {
            self.ftx_tx = None;
            self.sat_miss(SatTxMiss::Late);
            return;
        };
        let Some(frame_start_us) = proto.frame_start_us(elapsed_us) else {
            self.ftx_tx = None;
            self.sat_miss(SatTxMiss::Late);
            return;
        };
        let n = Sel::tx(tx_f).chip();
        if !self.has(n) || n == Sel::rx(r.down).chip() {
            return self.sat_refuse(Refusal::Locked);
        }
        // The same dial model as FT8: the calibrated dial word times 10 kHz plus the audio base in Hz times 1 kHz.
        // `TxPlan.tx` is the uplink (SAT-8's coarse Doppler included) and `audio_hz` is the audio offset inside it,
        // so one symbol's carrier is `symbol_mhz(base_mhz, tone, offset)`.
        let dial = self.tx.cal.map_or(tx_f, |c| c.tx_word(tx_f));
        let base_mhz = u64::from(dial) * 10_000 + u64::from(audio_hz) * 1_000;
        let base_3b = self.tx.reg3b[n as usize];
        self.tx.vernier.clear();
        let (d_start, d_rate, d_accel) = self.tx.ftx_doppler;
        // GFSK keeps the carrier at the base frequency and sends the tones as an offset from it; FSK steps the
        // carrier itself, starting at the first symbol's frequency.
        let gm = if self.tx.ftx_emit == ferrite_core::msg::FtxEmit::Fsk {
            None
        } else {
            match self.ftx_gfsk_start(self.tx.ftx_emit, proto, k0 as usize, base_mhz, base_3b, slot_t0_us) {
                Some(g) => Some(g),
                None => {
                    log(b"sat gfsk span too wide", 0);
                    self.ftx_tx = None;
                    self.sat_miss(SatTxMiss::NotSent);
                    return;
                }
            }
        };
        let first_tune = match &gm {
            Some(g) => g.carriers[0].tune,
            None => {
                let tone0 = proto.unpack_tone(&self.tx.ftx_tones, k0 as usize);
                let offset0 = proto.offset_mhz(k0 as usize, slot_t0_us, d_start, d_rate, d_accel);
                self.tx.vernier.get(ferrite_core::ftx_ft4::symbol_mhz(base_mhz, tone0, offset0), base_3b)
            }
        };

        crate::chan::RF_STATE.fetch_or(crate::chan::RF_BUSY_KEYED, core::sync::atomic::Ordering::Relaxed);
        crate::tasks::gps::pb10_low_now();
        self.ldo_on(n);
        self.tuned[n as usize] = Some((SAT_SLOT, tx_f));
        self.tx.narrow = gm.is_none(); // GFSK keys wide (the sub-tone step is a wide-channel figure)
        self.tx_take(n); // TX-49.2: whatever else had the uplink's chip off
        let saved = match &gm {
            Some(g) => Some(radio_chip::tx_cdcss_setup(&mut self.chip(n), first_tune, g.last_m)),
            None => {
                radio_chip::tx_vernier_setup(&mut self.chip(n), first_tune);
                None
            }
        };
        self.rx_set[n as usize] = None; // SQL-18.10: the next receive tune is the full one
        self.tx.data = Some(power);
        self.tx.pa = pa;
        self.tx.fault = false;
        (self.tx.slot, self.tx.dialled) = (SAT_SLOT, true);
        self.live.tx = TxLive { keyed: false, slot: SAT_SLOT, mic: 0, refused: None, refusals: self.live.tx.refusals, dtmf_sent: self.live.tx.dtmf_sent, voice: self.live.tx.voice, ptt_stuck: self.live.tx.ptt_stuck, mic_src: 0 };
        self.ftx_tx = Some(FtxTxRun::Keying { chip: n, expect: first_tune, high: power.min(2) == 2 });
        let req = self.sat_ft4_req(tx_f, r.down, region, extend, power);
        let mut st = Steps::default();
        if let Err(why) = self.tx.seq.key_fd(&req, &mut self.path, now_ms() as u32, &mut st) {
            self.ftx_sub_tone_end(n, saved);
            self.unkeyed();
            return self.sat_refuse(why);
        }
        self.run(&st).await;
        if self.tx.fault {
            let mut st = Steps::default();
            self.tx.seq.safe(&mut self.path, now_ms() as u32, &mut st);
            self.run(&st).await;
            self.ftx_sub_tone_end(n, saved);
            self.unkeyed();
            return self.sat_refuse(Refusal::Locked);
        }
        if let Some(g) = &gm {
            if !self.ftx_sub_tone_ok(n, g.last_m) {
                log(b"sat gfsk read-back wrong", 0);
                let mut st = Steps::default();
                self.tx.seq.safe(&mut self.path, now_ms() as u32, &mut st);
                self.run(&st).await;
                self.ftx_sub_tone_end(n, saved);
                self.unkeyed();
                return self.sat_refuse(Refusal::Locked);
            }
        }
        self.tx.chip = Some(n);
        self.live.tx.keyed = true;
        self.ftx_tx = Some(match gm {
            Some(mut g) => {
                g.saved = saved;
                FtxTxRun::Gfsk {
                    slot_t0_us,
                    base_mhz,
                    frame_start_us,
                    due_us: slot_t0_us + frame_start_us + (g.step as u64 + 1) * ferrite_core::ftx_gfsk::UPD_US,
                    chip: n,
                    proto,
                    emit: self.tx.ftx_emit,
                    duplex: true,
                    g,
                }
            }
            None => FtxTxRun::Sending {
                slot_t0_us,
                base_mhz,
                frame_start_us,
                due_us: slot_t0_us + next_edge_us,
                chip: n,
                next_sym: k0 + 1,
                proto,
                duplex: true,
                sw: None,
                relock: None,
            },
        });
        log(b"sat ft4 key sym ", k0 as u32);
    }

    /// A satellite pulsed carrier window (`SatCarrier`): keyed at once full duplex at a fixed frequency (the frame
    /// path's dial model), unkeyed at its end. `on_ms == 0` or `audio_hz == 0` stops at once and ends the session.
    pub(super) async fn sat_carrier(&mut self, audio_hz: u16, power: u8, on_ms: u16, tone: u8) {
        if on_ms == 0 || audio_hz == 0 {
            self.sat_carrier_stop().await;
            return;
        }
        let Some((tx_f, region, extend, _)) = self.tx.plan.take() else {
            return self.carrier_refuse(Refusal::Locked);
        };
        let Some(r) = self.sat else { return self.carrier_refuse(Refusal::Locked) };
        if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
            // An earlier window of this session is still on air: refuse without touching it or the session start,
            // so a repeated start cannot refresh the TX timeout.
            return self.refuse(SAT_SLOT, Refusal::InProgress);
        }
        if self.ftx_tx.is_some() {
            // A frame (armed, keying or sending) is in flight: refuse without touching it.
            return self.carrier_refuse(Refusal::InProgress);
        }
        let now = now_ms() as u32;
        if let Err(why) = self.tx.carrier.admit(now, self.tx.timeout_s) {
            return self.carrier_refuse(why);
        }
        if let Some(c) = crate::chan::TX_CAL.try_take() {
            (self.tx.cal, self.tx.gauge) = c;
        }
        if !self.ptt_seen_released() {
            return self.carrier_refuse(Refusal::PttAtBoot);
        }
        let power = power.min(2);
        let n = Sel::tx(tx_f).chip();
        if !self.has(n) || n == Sel::rx(r.down).chip() {
            return self.carrier_refuse(Refusal::Locked);
        }
        let req = self.sat_ft4_req(tx_f, r.down, region, extend, power);
        if let Err(why) = self.tx.seq.check(&req, &self.path, now) {
            return self.carrier_refuse(why);
        }
        let pa = match self.tx.cal.map(|c| c.pa(tx_f, power)) {
            Some(Ok(pa)) => pa,
            Some(Err(why)) => return self.carrier_refuse(why),
            None => return self.carrier_refuse(Refusal::NotCalibrated),
        };
        let now_us = Instant::now().as_micros();
        let dial = self.tx.cal.map_or(tx_f, |c| c.tx_word(tx_f));
        let base_mhz = u64::from(dial) * 10_000 + u64::from(audio_hz) * 1_000;
        let base_3b = self.tx.reg3b[n as usize];
        self.tx.vernier.clear();
        let (d_start, d_rate, d_accel) = self.tx.ftx_doppler;
        // The carrier has no slot grid: symbol 0 at its nominal start gives dt 0, so only the start residual applies.
        let offset0 = ferrite_core::ftx_ft4::doppler_offset_mhz(
            0,
            now_us,
            now_us + ferrite_core::ftx_ft4::FT4_NOM_START_US,
            d_start,
            d_rate,
            d_accel,
        );
        let first_tune = self.tx.vernier.get(ferrite_core::ftx_ft4::symbol_mhz(base_mhz, tone, offset0), base_3b);
        let end_us = now_us + u64::from(on_ms.clamp(100, 1000)) * 1_000;

        crate::chan::RF_STATE.fetch_or(crate::chan::RF_BUSY_KEYED, core::sync::atomic::Ordering::Relaxed);
        crate::tasks::gps::pb10_low_now();
        self.ldo_on(n);
        self.tuned[n as usize] = Some((SAT_SLOT, tx_f));
        self.tx.narrow = true;
        self.tx_take(n);
        radio_chip::tx_vernier_setup(&mut self.chip(n), first_tune);
        self.rx_set[n as usize] = None;
        self.tx.data = Some(power);
        self.tx.pa = pa;
        self.tx.fault = false;
        (self.tx.slot, self.tx.dialled) = (SAT_SLOT, true);
        self.live.tx = TxLive { keyed: false, slot: SAT_SLOT, mic: 0, refused: None, refusals: self.live.tx.refusals, dtmf_sent: self.live.tx.dtmf_sent, voice: self.live.tx.voice, ptt_stuck: self.live.tx.ptt_stuck, mic_src: 0 };
        self.ftx_tx = Some(FtxTxRun::Keying { chip: n, expect: first_tune, high: power.min(2) == 2 });
        let mut st = Steps::default();
        if let Err(why) = self.tx.seq.key_fd(&req, &mut self.path, now, &mut st) {
            self.unkeyed();
            return self.carrier_refuse(why);
        }
        self.run(&st).await;
        if self.tx.fault {
            self.tx.carrier.note_off(now_ms() as u32);
            let mut st = Steps::default();
            self.tx.seq.safe(&mut self.path, now_ms() as u32, &mut st);
            self.run(&st).await;
            self.unkeyed();
            return self.carrier_refuse(Refusal::Locked);
        }
        self.tx.chip = Some(n);
        self.live.tx.keyed = true;
        self.ftx_tx = Some(FtxTxRun::Carrier { chip: n, end_us });
    }

    /// A carrier refusal: the session start is cleared and the refusal answered as any other (no `sat_miss`:
    /// frames alone own the satellite miss counter).
    fn carrier_refuse(&mut self, why: Refusal) {
        self.tx.carrier.stop();
        self.refuse(SAT_SLOT, why);
    }

    /// Stop the pulsed carrier: clear its session start, unkey a keyed carrier (restoring REG_3B) and drop its run.
    /// A frame or voice key-up in the shared transmitter is left untouched (the frame path's own cancel stops it).
    async fn sat_carrier_stop(&mut self) {
        self.tx.carrier.stop();
        if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
            self.sat_unkey().await;
        }
    }

    /// The uplink unkeyed: no end tone or tail (a satellite repeats them to everyone), CW ID as set; the downlink
    /// back on the next tick.
    pub(super) async fn sat_unkey(&mut self) {
        let now = now_ms() as u32;
        if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
            self.tx.carrier.note_off(now);
        }
        let mut cfg = self.tx_cfg();
        (cfg.end_tone, cfg.tail) = (false, false);
        let mut st = Steps::default();
        self.tx.seq.release(&cfg, &mut self.path, now, &mut st);
        self.run(&st).await;
        self.tx.data = None;
        self.unkeyed();
        log(b"sat unkey", 0);
    }
}
