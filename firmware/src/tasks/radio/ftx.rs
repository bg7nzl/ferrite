//! FT8 receive and minimal pure-carrier Vernier 8-FSK transmit (MENU 0 4 1).
//!
//! Receive: below 24 MHz the SI4732 in SSB with a 3 kHz audio bandwidth, from 24 MHz the BK4829 in zero-IF.
//! Transmit (`tx` build): pure carrier (`Source::Tones` with tone generators and mic off) stepped across 79
//! FT8 symbols via `Bk4829::tx_set_freq_mhz`, starting within `0..5.0 s` of the UTC slot and ending at `13.14 s`,
//! then restoring `REG_3B` and returning to the dial receive path.

use super::*;
#[cfg(feature = "tx")]
use ferrite_core::msg::{FtxEmit, FtxProto};

/// FT8's own index in [`Radio::tuned`] (after ACARS).
pub(super) const FT8_TUNED: u8 = 8;
/// SI4732 below this (10 Hz units). 24.915 MHz and up are zero-IF.
const ZIF_FROM: Freq10 = 2_400_000;
/// USB and LSB as the UI sends them (`Param::Mode`).
const MODE_USB: u8 = 3;
const MODE_LSB: u8 = 4;

/// What FT8 is receiving, and which radio has it.
#[derive(Clone, Copy)]
pub(super) struct FtxOn {
    freq: Freq10,
    lsb: bool,
    /// The SI4732. False: BK4829 zero-IF (also the fallback when the SSB patch is missing at 18 MHz and up).
    si: bool,
}

/// The worst-case number of crystal-trim candidates in one Vernier search ([`bk4829::MAX_XTAL_TRIM`] + 1).
#[cfg(feature = "tx")]
const FTX_SOLVE_MAX: u16 = bk4829::vernier::MAX_XTAL_TRIM + 1;
/// With PA lag, the actual VCO relock is deferred this far beyond the nominal relock point. The PA ramps are
/// untouched: the ramp may already be rising/up when the registers are written and bit 15 is pulsed.
#[cfg(feature = "tx")]
const FTX_RELOCK_DELAY_US: u64 = 6_000;

#[cfg(feature = "tx")]
#[derive(Clone, Copy)]
pub(super) struct FtxSwitch {
    mhz: u64,
    base_3b: u16,
    job: Option<bk4829::VernierJob>,
    tune: Option<bk4829::VernierTune>,
    /// Ramp step, `0..=FTX_FADE_STEPS` (`FTX_FADE_STEPS` = the end of the ramp).
    step: u8,
    /// False: falling from the keyed PA level to 0; true: rising back to it.
    up: bool,
    /// Start of the current ramp (0.5 ms per step).
    t0_us: u64,
    base_pa: u8,
}

/// A deferred symbol-switch relock: the PA ramp runs untouched, while `set_vernier` and the bit-15 pulse happen
/// `FTX_RELOCK_DELAY_US` after the nominal relock point.
#[cfg(feature = "tx")]
#[derive(Clone, Copy)]
pub(super) struct FtxRelock {
    chip: u8,
    tune: bk4829::VernierTune,
    due_us: u64,
}

/// One carrier of a GFSK frame: the update it starts at, its solved registers, and the symbols it sends.
#[cfg(feature = "tx")]
#[derive(Clone, Copy)]
pub(super) struct FtxCarrier {
    /// The first update on this carrier, counted from the frame's start.
    pub(super) first_step: u16,
    /// The PLL word and crystal trim for [`ferrite_core::ftx_gfsk::Slice::carrier_mhz`].
    pub(super) tune: bk4829::VernierTune,
    /// The carrier's share of the frame.
    pub(super) slice: ferrite_core::ftx_gfsk::Slice,
}

/// A GFSK frame on the air: the update last written, the carriers it is cut into, and what the sub-tone set-up
/// has to put back at the unkey.
#[cfg(feature = "tx")]
#[derive(Clone, Copy)]
pub(super) struct FtxGm {
    /// The last update written, and its mantissa: an update that leaves the mantissa alone writes nothing.
    pub(super) step: u16,
    pub(super) last_m: u8,
    /// The carriers in order, and the one on air.
    pub(super) carriers: [FtxCarrier; ferrite_core::ftx_gfsk::MAX_SLICES],
    pub(super) len: u8,
    pub(super) cur: u8,
    /// What [`radio_chip::tx_cdcss_setup`] saved, once the set-up has run.
    pub(super) saved: Option<radio_chip::SubToneSaved>,
    /// The last `tx_tick` (ms): the 10 ms housekeeping runs between the 2 ms updates, not at each one.
    pub(super) tick_ms: u32,
    /// Mantissa writes so far, for the log.
    pub(super) writes: u32,
}

#[cfg(feature = "tx")]
#[derive(Clone, Copy)]
pub(super) enum FtxTxRun {
    /// Waiting until `slot_t0_us + 500_000` (`+0.5 s`) before keying the PA.
    Armed {
        slot_t0_us: u64,
        due_us: u64,
        tx_f: Freq10,
        audio_hz: u16,
        pa: u8,
        /// TX-9 level the PA byte was looked up at (0 Low, 1 Mid, 2 High).
        power: u8,
        region: Region,
        extend: bool,
        proto: FtxProto,
        /// Satellite FT4 (`SatFtxTx`): full duplex, no waterfall TX marker, `sat_unkey` at the frame end.
        duplex: bool,
    },
    /// Key-up plan running: `Radio::key_chip` verifies `expect` (`TX-7`).
    Keying {
        chip: u8,
        expect: bk4829::VernierTune,
        /// Power level 2 (High): `key_chip` sets REG_36 to its High bias (0x7F).
        high: bool,
    },
    /// Carrier on air: `next_sym` (`1..=tones`) fires at `due_us`; the last unkeys at the frame end.
    Sending {
        slot_t0_us: u64,
        base_mhz: u64,
        /// The frame's start from the slot boundary: nominal for FT8 even when late (its grid does not move), the
        /// actual start for FT4.
        frame_start_us: u64,
        due_us: u64,
        chip: u8,
        next_sym: u8,
        proto: FtxProto,
        duplex: bool,
        /// Active PA dip / rise, if a symbol transition is under way.
        sw: Option<FtxSwitch>,
        /// A symbol-switch relock deferred behind the PA ramp.
        relock: Option<FtxRelock>,
    },
    /// Satellite pulsed carrier (`SatCarrier`): fixed frequency for the window, `sat_unkey` at `end_us`.
    Carrier {
        chip: u8,
        end_us: u64,
    },
    /// GFSK on the sub-tone path (the method from Matt, NQ6N; [`ferrite_core::ftx_gfsk`]): the carrier stays
    /// where it was keyed and `REG_40`'s mantissa follows the shaped tone every
    /// [`ferrite_core::ftx_gfsk::UPD_US`]. A frame cut into several carriers re-locks the PLL at the symbol
    /// boundary where the next one takes over.
    Gfsk {
        slot_t0_us: u64,
        /// The frame's base frequency in millihertz: tone 0's, before Doppler.
        base_mhz: u64,
        frame_start_us: u64,
        /// The next update's time.
        due_us: u64,
        chip: u8,
        proto: FtxProto,
        emit: FtxEmit,
        duplex: bool,
        g: FtxGm,
    },
}

/// `base_mhz` shifted by a signed Doppler offset, floored at 0 (the offset is added on its own, never to a step).
#[cfg(feature = "tx")]
fn shifted_mhz(base_mhz: u64, offset_mhz: i32) -> u64 {
    let f = base_mhz as i64 + i64::from(offset_mhz);
    if f <= 0 {
        0
    } else {
        f as u64
    }
}

impl Radio {
    /// On (or retuned) at `freq`, or off with 0. Below 24 MHz the SI4732 in SSB; from there, zero-IF.
    /// 18.100 and 21.074 fall back to BK4829 #1 when the SSB patch will not load.
    pub(super) async fn ftx_rx(&mut self, freq: Freq10, lsb: bool) {
        #[cfg(feature = "tx")]
        if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
            self.tx.carrier.note_off(now_ms() as u32);
            self.tx.carrier.stop();
        }
        if freq == 0 {
            self.ftx_stop().await;
            return;
        }
        #[cfg(feature = "tx")]
        if self.ftx_tx.is_some() {
            self.ftx_tx_stop_only().await;
        }
        let a = self.save.activity(now_ms());
        self.apply(a).await;
        speaker(false);
        if freq < ZIF_FROM {
            self.ftx_si(freq, lsb).await;
        } else {
            self.ftx_zif(freq, lsb).await;
        }
    }

    /// The tick while FT8 runs (instead of watch and scans): Battery Save stays awake, any scheduled FT8
    /// symbols step on time, and receive is restored after any unkey.
    pub(super) async fn ftx_tick(&mut self) {
        let Some(on) = self.ftx else { return };
        let a = self.save.tick(now_ms(), true);
        self.apply(a).await;
        #[cfg(feature = "tx")]
        if self.ftx_tx_step().await {
            return;
        }
        #[cfg(feature = "tx")]
        if self.path.keyed().is_some() {
            return self.tx_tick(now_ms() as u32).await;
        }
        if on.si {
            // A failed SSB patch download leaves the chip powered down with no patch: retry the full load rather
            // than the warm restore, which starts no power-up and reloads no patch (QA Stage C, Dec 22, 2026).
            if !self.si.patched() {
                self.ftx_si(on.freq, on.lsb).await;
                return;
            }
            if self.path.rx_now() != Rx::Si {
                self.ftx_restore_si().await;
                return;
            }
        } else {
            let n = Sel::rx(on.freq).chip();
            if self.has(n) && self.tuned[n as usize] != Some((FT8_TUNED, on.freq)) {
                self.ftx_zif(on.freq, on.lsb).await;
                return;
            }
        }
        self.ftx_report();
    }

    async fn ftx_stop(&mut self) {
        #[cfg(feature = "tx")]
        if self.ftx_tx.is_some() {
            self.ftx_tx_stop_only().await;
        }
        // Leaving FT8 (and so RS44) drops the per-frame uplink settings: the next ordinary FT8 frame is FT8.
        #[cfg(feature = "tx")]
        {
            if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
                self.tx.carrier.note_off(now_ms() as u32);
                self.tx.carrier.stop();
            }
            self.tx.ftx_proto = FtxProto::Ft8;
            self.tx.ftx_doppler = (0, 0, 0);
        }
        let Some(was) = self.ftx.take() else { return };
        if was.si {
            let _ = self.broadcast(BroadcastCmd::Off).await;
        } else {
            self.ftx_release_zif(Sel::rx(was.freq).chip());
        }
        self.tuned = [None; 2];
        self.rx_set = [None; 2];
        self.live.mode = ModeLive::Off;
        speaker(false);
        let f = self.slots[self.active as usize].freq;
        let mut s = Steps::default();
        let _ = self.path.rx(Rx::Bk(Sel::rx(f)), Cause::HfReceiver, now_ms() as u32, &mut s);
        self.run(&s).await;
        log(b"ftx off", 0);
    }

    /// SI4732 in USB or LSB, 3.0 kHz audio (`am_filter` 0 → `audio_bw` 2), both BK4829s asleep, the HF
    /// front end selected. A narrow CW filter left from HF mode must not cut FT8's 300..2500 Hz passband.
    async fn ftx_si(&mut self, freq: Freq10, lsb: bool) {
        self.ftx_drop_zif();
        self.tune_chip(0, None).await;
        self.tune_chip(1, None).await;
        let mut s = Steps::default();
        let _ = self.path.rx(Rx::Si, Cause::HfReceiver, now_ms() as u32, &mut s);
        self.run(&s).await;
        // Set before the patch download so its progress is reported as FT8, not HF.
        self.ftx = Some(FtxOn { freq, lsb, si: true });
        let mode = if lsb { MODE_LSB } else { MODE_USB };
        let ok = self.si_ssb(freq, mode).await;
        if ok.is_ok() {
            let _ = self.si.mute(false, &mut BusyDelay);
            let opts = SiOpts { am_filter: 0, ..self.si_opts };
            if si_apply(&mut self.si, opts).is_err() {
                log(b"ftx si bw FAILED, khz ", freq / 100);
            }
        }
        log(if ok.is_ok() { b"ftx si ssb ok, khz " } else { b"ftx si ssb FAILED, khz " }, freq / 100);
        // 18.100 and 21.074: no stored patch, chip 1's zero-IF instead (below 18 MHz the BK4829 cannot tune).
        if ok.is_err() {
            if freq >= mhz(18) {
                self.ftx_zif(freq, lsb).await;
                return;
            }
            let _ = self.broadcast(BroadcastCmd::Off).await;
        }
        self.ftx_report();
    }

    /// Put the antenna back on the warm SI4732 and lift `RX_HARD_MUTE` (no 850 ms SSB patch reload).
    async fn ftx_restore_si(&mut self) {
        self.tune_chip(0, None).await;
        self.tune_chip(1, None).await;
        let mut s = Steps::default();
        let _ = self.path.rx(Rx::Si, Cause::HfReceiver, now_ms() as u32, &mut s);
        self.run(&s).await;
        let _ = self.si.mute(false, &mut BusyDelay);
        self.ftx_report();
    }

    /// BK4829 zero-IF. `Sel::rx` picks the chip and [`Path::rx`] the diplexer: HF (PC4 energised) below
    /// 64 MHz, VHF (PB0) to 300, UHF (PE12) above.
    async fn ftx_zif(&mut self, freq: Freq10, lsb: bool) {
        if self.si.mode().is_some() {
            let _ = self.broadcast(BroadcastCmd::Off).await;
        }
        let sel = Sel::rx(freq);
        let n = sel.chip();
        if let Some(on) = self.ftx.filter(|f| !f.si) {
            let prev = Sel::rx(on.freq).chip();
            if prev != n {
                // Release `Use::Ftx` and restore normal IF on `prev` before `tune_chip` puts it to sleep.
                self.ftx_release_zif(prev);
            }
        }
        let mut s = Steps::default();
        let _ = self.path.rx(Rx::Bk(sel), Cause::HfReceiver, now_ms() as u32, &mut s);
        self.run(&s).await;
        self.tune_chip(n ^ 1, None).await;
        self.ftx = Some(FtxOn { freq, lsb, si: false });
        if self.has(n) && self.tuned[n as usize] != Some((FT8_TUNED, freq)) {
            self.tuned[n as usize] = Some((FT8_TUNED, freq));
            self.rx_set[n as usize] = None;
            self.maybe_awake |= 1 << n;
            if self.woke[n as usize].is_none() {
                self.woke[n as usize] = Some(now_ms() as u32);
            }
            self.ftx_claim(n);
            radio_chip::tune_zif(&mut self.chip(n), freq);
        } else {
            self.ftx_claim(n);
        }
        self.ftx_report();
        log(b"ftx zif khz ", freq / 100);
    }

    /// Zero-IF off and its claim released on `n` (even if a key-up had cleared `tuned`).
    fn ftx_release_zif(&mut self, n: u8) {
        if self.has(n) {
            radio_chip::zif_off(&mut self.chip(n));
        }
        let _ = self.own_step(Use::Ftx, [false; 2]);
        for i in 0..2u8 {
            let _ = self.own.release(i, Use::Ftx, true);
        }
    }

    /// Zero-IF off and its claim released, before the SI4732 path sleeps both chips.
    fn ftx_drop_zif(&mut self) {
        let Some(on) = self.ftx.filter(|f| !f.si) else { return };
        self.ftx_release_zif(Sel::rx(on.freq).chip());
    }

    /// The bench's `fsk` test lets go while `tuned[n]` is live, then FT8 holds chip `n` (TX still outranks it).
    fn ftx_claim(&mut self, n: u8) {
        #[cfg(feature = "bench")]
        let _ = self.own_step(Use::FskBench, [false; 2]);
        let _ = self.own_step(Use::Ftx, [n == 0, n == 1]);
    }

    fn ftx_speaker(&self) {
        let monitored = self.monitor & !(self.user_mute | self.user_off) & 1 << self.active != 0;
        speaker(monitored && !self.muted);
    }

    fn ftx_tx_active(&self) -> bool {
        #[cfg(feature = "tx")]
        return self.ftx_tx.is_some();
        #[cfg(not(feature = "tx"))]
        false
    }

    fn ftx_report(&mut self) {
        let Some(on) = self.ftx else { return };
        let tx = self.ftx_tx_active();
        let rssi = if tx {
            -127
        } else if on.si {
            if self.si.mode() == Some(SiMode::Ssb) {
                match self.si.rsq(&mut BusyDelay) {
                    // HF-15.1: dBuV at the chip to dBm at the antenna, the same 20 dB front-end estimate.
                    Ok(q) => q.rssi as i16 - 107 - 20,
                    Err(_) => -127,
                }
            } else {
                -127
            }
        } else {
            let n = Sel::rx(on.freq).chip();
            if self.has(n) {
                let mut bk = self.chip(n);
                let r = bk.rssi_dbm();
                // Restore raw baseband on EARO if a key beep muted REG_47 (shadowed: free when unchanged).
                bk.af_out(AfOut::Raw(5));
                r
            } else {
                -127
            }
        };
        if !tx {
            self.ftx_speaker();
        }
        self.live.mode = ModeLive::Ftx { freq: on.freq, rssi, si4732: on.si, loading: 255, tx, tx_done: self.ftx_tx_done };
    }
}

#[cfg(feature = "tx")]
impl Radio {
    pub(super) fn ftx_tones(&mut self, chunk: u8, packed: [u8; 5]) {
        // The same 30-byte, 6 x 5 chunk layout carries either frame; only the tone width differs on the way out.
        match self.tx.ftx_proto {
            FtxProto::Ft8 => ferrite_core::ftx_tx::set_chunk(&mut self.tx.ftx_tones, chunk, &packed),
            FtxProto::Ft4 => ferrite_core::ftx_ft4::set_chunk(&mut self.tx.ftx_tones, chunk, &packed),
        }
    }

    pub(super) fn ftx_tx_due_us(&self) -> Option<u64> {
        match self.ftx_tx {
            Some(FtxTxRun::Armed { due_us, .. }) => Some(due_us),
            Some(FtxTxRun::Sending { due_us, next_sym, proto, sw, relock, .. }) => {
                let fade = ferrite_core::txseq::FTX_FADE_STEPS;
                let mut next = u64::MAX;
                if let Some(r) = relock {
                    next = next.min(r.due_us);
                }
                if let Some(s) = sw {
                    let step = s.step.saturating_add(1).min(fade);
                    next = next.min(s.t0_us + u64::from(step) * ferrite_core::txseq::PA_COS_STEP_US);
                } else if next_sym as usize >= proto.tones() {
                    next = next.min(due_us);
                } else {
                    next = next.min(due_us.saturating_sub(u64::from(fade) * ferrite_core::txseq::PA_COS_STEP_US));
                }
                (next != u64::MAX).then_some(next)
            }
            Some(FtxTxRun::Carrier { end_us, .. }) => Some(end_us),
            Some(FtxTxRun::Gfsk { due_us, .. }) => Some(due_us),
            _ => None,
        }
    }

    pub(super) fn ftx_tx_ready(&self) -> bool {
        self.ftx_tx_due_us().is_some_and(|d| Instant::now().as_micros() >= d)
    }

    pub(super) fn ftx_tx_expect(&self, n: u8) -> Option<(bk4829::VernierTune, bool)> {
        match self.ftx_tx {
            Some(FtxTxRun::Keying { chip, expect, high, .. }) if chip == n => Some((expect, high)),
            _ => None,
        }
    }

    /// Called by [`Radio::unkeyed`] on every unkey path: restores the startup `REG_3B` baseline and clears
    /// Vernier state.
    pub(super) fn ftx_on_unkey(&mut self) {
        crate::tasks::ftxwf::tx_unkeyed();
        let was = self.ftx_tx.take();
        self.tx.vernier.clear();
        // RS44's uplink protocol and Doppler live only for the frame they were sent before; a plain FT8 key-up
        // after this always has a zero offset and steps the carrier itself.
        self.tx.ftx_proto = FtxProto::Ft8;
        self.tx.ftx_emit = FtxEmit::Fsk;
        self.tx.ftx_doppler = (0, 0, 0);
        if let Some(FtxTxRun::Gfsk { chip, g, .. }) = &was {
            if let (Some(saved), true) = (g.saved, self.has(*chip)) {
                radio_chip::tx_cdcss_end(&mut self.chip(*chip), &saved);
            }
        }
        if let Some(FtxTxRun::Keying { chip, .. } | FtxTxRun::Sending { chip, .. } | FtxTxRun::Carrier { chip, .. } | FtxTxRun::Gfsk { chip, .. }) = was {
            if self.has(chip) {
                let base_3b = self.tx.reg3b[chip as usize];
                self.chip(chip).set_xtal(base_3b);
            }
        }
    }

    pub(super) async fn ftx_tx_cmd(&mut self, elapsed_ms: u16, audio_hz: u16, power: u8) {
        if audio_hz == 0 {
            self.ftx_tx_stop().await;
            return;
        }
        if self.tx.carrier.t0_ms.is_some() {
            // A satellite carrier session owns the transmitter (on air, keying, or between windows): refuse
            // without touching the session start.
            return self.refuse(0, Refusal::InProgress);
        }
        if self.ftx_tx.is_some() {
            return;
        }
        let cmd_us = Instant::now().as_micros();
        let Some(on) = self.ftx else { return };
        if on.freq < mhz(18) {
            return self.refuse(0, Refusal::ReceiveOnlyHere);
        }
        let proto = self.tx.ftx_proto;
        let elapsed_us = u64::from(elapsed_ms) * 1_000;
        // FT8 keeps its cut-off at 5.000 s; FT4 (RS44) is still this slot at exactly +1.500 s.
        let late = match proto {
            FtxProto::Ft8 => elapsed_ms >= ferrite_core::ftx_tx::FT8_MAX_START_MS,
            FtxProto::Ft4 => elapsed_us > ferrite_core::ftx_ft4::FT4_MAX_START_US,
        };
        if late {
            return;
        }
        self.tx.end_heard.key_up();
        if let Some(c) = crate::chan::TX_CAL.try_take() {
            (self.tx.cal, self.tx.gauge) = c;
        }
        let Some((plan_f, region, extend, _)) = self.tx.plan.take() else {
            return self.refuse(0, Refusal::Locked);
        };
        if !self.ptt_seen_released() {
            return self.refuse(0, Refusal::PttAtBoot);
        }
        let tx_f = on.freq + u32::from(audio_hz) / 10;
        if plan_f != tx_f {
            return self.refuse(0, Refusal::Locked);
        }
        let power = power.min(2);
        let req = self.ftx_tx_req(tx_f, on.freq, region, extend, power);
        if let Err(r) = self.tx.seq.check(&req, &self.path, now_ms() as u32) {
            return self.refuse(0, r);
        }
        let pa = match self.tx.cal.map(|c| c.pa(tx_f, power)) {
            Some(Ok(pa)) => pa,
            Some(Err(why)) => return self.refuse(0, why),
            None => return self.refuse(0, Refusal::NotCalibrated),
        };
        let n = Sel::tx(tx_f).chip();
        if !self.has(n) {
            return self.refuse(0, Refusal::Locked);
        }
        let slot_t0_us = cmd_us.saturating_sub(elapsed_us);
        let start_us = slot_t0_us + proto.nom_start_us();
        if Instant::now().as_micros() < start_us {
            self.ftx_tx = Some(FtxTxRun::Armed { slot_t0_us, due_us: start_us, tx_f, audio_hz, pa, power, region, extend, proto, duplex: false });
            self.ftx_report();
            log(b"ftx tx armed ms ", elapsed_ms as u32);
        } else {
            self.ftx_tx_begin(slot_t0_us, tx_f, audio_hz, pa, power, region, extend, proto).await;
        }
    }

    fn ftx_tx_req(&mut self, tx_f: Freq10, rx_f: Freq10, region: Region, extend: bool, power: u8) -> Req {
        Req {
            tx: tx_f,
            rx: rx_f,
            kind: TxKind::Data,
            person: true,
            confirmed: false,
            am: false,
            rx_only: false,
            busy: false,
            hf_si: false,
            si_on: false,
            region,
            extend,
            cal_ok: self.tx.cal.is_some(),
            cal_window: self.tx.cal.is_some_and(|c| c.in_window(tx_f)),
            batt_ok: self.battery_ok(),
            power,
        }
    }

    async fn ftx_tx_begin(&mut self, slot_t0_us: u64, tx_f: Freq10, audio_hz: u16, pa: u8, power: u8, region: Region, extend: bool, proto: FtxProto) {
        let Some(on) = self.ftx else {
            self.ftx_tx = None;
            return;
        };
        let sel_tx = Sel::tx(tx_f);
        let n = sel_tx.chip();
        if on.si {
            let _ = self.si.mute(true, &mut BusyDelay);
            let mut s = Steps::default();
            if self.path.rx(Rx::Bk(Sel::rx(tx_f)), Cause::HfReceiver, now_ms() as u32, &mut s).is_err() {
                let _ = self.si.mute(false, &mut BusyDelay);
                self.ftx_tx = None;
                self.ftx_report();
                return self.refuse(0, Refusal::RelayMismatch);
            }
            self.run(&s).await;
        } else {
            self.ftx_release_zif(n);
        }

        let now_us = Instant::now().as_micros();
        let elapsed_us = now_us.saturating_sub(slot_t0_us);
        let Some((k0, next_edge_us)) = proto.start(elapsed_us) else {
            self.ftx_tx = None;
            self.ftx_restore_after_tx().await;
            return;
        };
        let Some(frame_start_us) = proto.frame_start_us(elapsed_us) else {
            self.ftx_tx = None;
            self.ftx_restore_after_tx().await;
            return;
        };

        let req = self.ftx_tx_req(tx_f, on.freq, region, extend, power);
        let dial_trimmed = self.tx.cal.map_or(on.freq, |c| c.tx_word(on.freq));
        let base_mhz = u64::from(dial_trimmed) * 10_000 + u64::from(audio_hz) * 1_000;
        let base_3b = self.tx.reg3b[n as usize];
        self.tx.vernier.clear();
        let (d_start, d_rate, d_accel) = self.tx.ftx_doppler;
        // GFSK keeps the carrier at the base frequency and sends the tones as an offset from it; FSK steps the
        // carrier itself, starting at the first symbol's frequency.
        let gm = if self.tx.ftx_emit == FtxEmit::Fsk {
            None
        } else {
            match self.ftx_gfsk_start(self.tx.ftx_emit, proto, k0 as usize, base_mhz, base_3b, slot_t0_us) {
                Some(g) => Some(g),
                None => {
                    log(b"ftx gfsk span too wide", 0);
                    self.ftx_tx = None;
                    self.ftx_restore_after_tx().await;
                    return self.refuse(0, Refusal::Locked);
                }
            }
        };
        let first_tune = match &gm {
            Some(g) => g.carriers[0].tune,
            None => {
                let tone0 = proto.unpack_tone(&self.tx.ftx_tones, k0 as usize);
                let offset0 = proto.offset_mhz(k0 as usize, slot_t0_us, d_start, d_rate, d_accel);
                self.tx.vernier.get(shifted_mhz(base_mhz + u64::from(tone0) * proto.step_mhz(), offset0), base_3b)
            }
        };

        crate::chan::RF_STATE.fetch_or(crate::chan::RF_BUSY_KEYED, core::sync::atomic::Ordering::Relaxed);
        crate::tasks::gps::pb10_low_now();
        speaker(false);
        let a = self.save.activity(now_ms());
        self.apply(a).await;
        self.tune_chip(n ^ 1, None).await;
        self.tuned[n as usize] = Some((FT8_TUNED, tx_f));
        self.ldo_on(n);
        // GFSK keys wide: the sub-tone step in `ftx_gfsk::SLOPE_1E4` is a wide-channel figure, and narrow FM
        // halves the deviation.
        self.tx.narrow = gm.is_none();
        self.tx_take(n);
        let saved = match &gm {
            Some(g) => Some(radio_chip::tx_cdcss_setup(&mut self.chip(n), first_tune, g.last_m)),
            None => {
                radio_chip::tx_vernier_setup(&mut self.chip(n), first_tune);
                None
            }
        };
        self.rx_set[n as usize] = None;
        self.tx.data = Some(0);
        self.tx.pa = pa;
        self.tx.fault = false;
        (self.tx.slot, self.tx.dialled) = (0, true);
        self.live.tx = TxLive {
            keyed: false,
            slot: 0,
            mic: 0,
            refused: None,
            refusals: self.live.tx.refusals,
            dtmf_sent: self.live.tx.dtmf_sent,
            voice: self.live.tx.voice,
            ptt_stuck: self.live.tx.ptt_stuck,
            mic_src: 0,
        };
        self.ftx_tx = Some(FtxTxRun::Keying { chip: n, expect: first_tune, high: power.min(2) == 2 });
        let mut st = Steps::default();
        if let Err(r) = self.tx.seq.key(&req, &mut self.path, now_ms() as u32, &mut st) {
            self.ftx_sub_tone_end(n, saved);
            self.unkeyed();
            self.ftx_restore_after_tx().await;
            return self.refuse(0, r);
        }
        log(b"ftx tx key sym ", k0 as u32);
        self.run(&st).await;
        if self.tx.fault {
            let mut st = Steps::default();
            self.tx.seq.safe(&mut self.path, now_ms() as u32, &mut st);
            self.run(&st).await;
            self.ftx_sub_tone_end(n, saved);
            self.unkeyed();
            self.ftx_restore_after_tx().await;
            return self.refuse(0, Refusal::Locked);
        }
        if let Some(g) = &gm {
            if !self.ftx_sub_tone_ok(n, g.last_m) {
                log(b"ftx gfsk read-back wrong", 0);
                let mut st = Steps::default();
                self.tx.seq.safe(&mut self.path, now_ms() as u32, &mut st);
                self.run(&st).await;
                self.ftx_sub_tone_end(n, saved);
                self.unkeyed();
                self.ftx_restore_after_tx().await;
                return self.refuse(0, Refusal::Locked);
            }
        }
        self.live.tx.keyed = true;
        self.tx.chip = Some(n);
        // Half duplex only (`duplex: false`): satellite FT4's key-up does not mark the waterfall.
        crate::tasks::ftxwf::tx_keyed(audio_hz, power);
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
                    duplex: false,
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
                duplex: false,
                sw: None,
                relock: None,
            },
        });
        self.ftx_report();
    }

    /// The GFSK state for a frame starting at symbol `k0` on `base_mhz` (tone 0's frequency): its carriers
    /// predicted and solved, and the mantissa its first update writes. `None` when the frame's tones do not fit
    /// [`ferrite_core::ftx_gfsk::MAX_SLICES`] carriers.
    pub(super) fn ftx_gfsk_start(&mut self, emit: FtxEmit, proto: FtxProto, k0: usize, base_mhz: u64, base_3b: u16, slot_t0_us: u64) -> Option<FtxGm> {
        use ferrite_core::ftx_gfsk::{self, Doppler};
        let (d_start, d_rate, d_accel) = self.tx.ftx_doppler;
        let d = Doppler { slot_t0_us, start_chz: d_start, rate_chz_s: d_rate, accel_chz_s2: d_accel };
        let plan = ftx_gfsk::plan(&self.tx.ftx_tones, proto, k0, base_mhz, &d, ftx_gfsk::SLOPE_1E4)?;
        let upd = ftx_gfsk::upd_per_sym(proto);
        let mut carriers = [FtxCarrier { first_step: 0, tune: bk4829::vernier_solve(0, base_3b), slice: plan.slices[0] }; ftx_gfsk::MAX_SLICES];
        for (c, s) in carriers.iter_mut().zip(plan.slices[..plan.len].iter()) {
            // Every carrier is solved now, so a re-lock at a symbol boundary is two register writes and no search.
            *c = FtxCarrier { first_step: (s.start as usize * upd) as u16, tune: self.tx.vernier.get(s.carrier_mhz.max(0) as u64, base_3b), slice: *s };
        }
        let first = k0 * upd;
        let extra = proto.offset_mhz(k0, slot_t0_us, d_start, d_rate, d_accel);
        let m = ftx_gfsk::m_at(emit, &self.tx.ftx_tones, proto, first, base_mhz, &carriers[0].slice, extra, ftx_gfsk::SLOPE_1E4);
        Some(FtxGm { step: first as u16, last_m: m, carriers, len: plan.len as u8, cur: 0, saved: None, tick_ms: now_ms() as u32, writes: 0 })
    }

    /// A key-up that fails after the sub-tone set-up: its registers back, then the unkey.
    pub(super) fn ftx_sub_tone_end(&mut self, n: u8, saved: Option<radio_chip::SubToneSaved>) {
        if let (Some(saved), true) = (saved, self.has(n)) {
            radio_chip::tx_cdcss_end(&mut self.chip(n), &saved);
        }
    }

    /// TX-7 for the sub-tone path: the chip holds the mantissa and the sub-tone word the set-up wrote.
    pub(super) fn ftx_sub_tone_ok(&mut self, n: u8, m: u8) -> bool {
        self.has(n) && radio_chip::tx_cdcss_check(&mut self.chip(n), m)
    }

    pub(super) async fn ftx_tx_step(&mut self) -> bool {
        let Some(run) = self.ftx_tx else { return false };
        match run {
            FtxTxRun::Keying { .. } => true,
            FtxTxRun::Armed { slot_t0_us, due_us, tx_f, audio_hz, pa, power, region, extend, proto, .. } => {
                // The satellite mode's FT4 frame waits in this same `Armed`; its due time is taken only by
                // `sat_tick`'s check (which keys it full duplex in `sat_ft4_begin`). Here the step owns
                // `Sending` and `Keying` only: beginning it as FT8 would key half duplex (`ftx_tx_begin`),
                // and with no `self.ftx` it would drop the frame instead.
                if self.sat.is_some() {
                    return true;
                }
                if Instant::now().as_micros() >= due_us {
                    self.ftx_tx_begin(slot_t0_us, tx_f, audio_hz, pa, power, region, extend, proto).await;
                } else {
                    self.ftx_report();
                }
                true
            }
            FtxTxRun::Carrier { end_us, .. } => {
                self.tx_tick(now_ms() as u32).await;
                if self.ftx_tx.is_none() {
                    if self.path.keyed().is_some() {
                        self.sat_unkey().await;
                    }
                    return true;
                }
                if self.path.keyed().is_none() || Instant::now().as_micros() >= end_us {
                    self.sat_unkey().await;
                }
                true
            }
            FtxTxRun::Sending { slot_t0_us, base_mhz, frame_start_us, mut due_us, chip, mut next_sym, proto, duplex, mut sw, mut relock } => {
                // The 0.5 ms ramp ticks skip `tx_tick`: its meter read and battery check are for the 10 ms tick, and
                // would crowd out the PA step and the solver slice.
                if sw.is_none() {
                    self.tx_tick(now_ms() as u32).await;
                }
                if self.path.keyed().is_none() || self.ftx_tx.is_none() {
                    self.ftx_restore_after_tx().await;
                    return true;
                }
                let now_us = Instant::now().as_micros();
                if let Some(r) = relock {
                    if now_us >= r.due_us {
                        if self.has(r.chip) {
                            let mut bk = self.chip(r.chip);
                            bk.set_vernier(r.tune);
                            bk.tx_relock_bit15();
                        }
                        relock = None;
                    }
                }
                let base_3b = self.tx.reg3b[chip as usize];
                let (d_start, d_rate, d_accel) = self.tx.ftx_doppler;
                let fade = ferrite_core::txseq::FTX_FADE_STEPS;
                let dip_us = u64::from(fade) * ferrite_core::txseq::PA_COS_STEP_US;
                let slice = (FTX_SOLVE_MAX + u16::from(fade) - 1) / u16::from(fade);
                if sw.is_none() && next_sym as usize >= proto.tones() {
                    if now_us >= due_us {
                        log(b"ftx tx done", 0);
                        self.ftx_tx_done = self.ftx_tx_done.wrapping_add(1);
                        if duplex {
                            self.sat_unkey().await;
                        } else {
                            self.ftx_tx_stop().await;
                        }
                        return true;
                    }
                    self.ftx_tx = Some(FtxTxRun::Sending { slot_t0_us, base_mhz, frame_start_us, due_us, chip, next_sym, proto, duplex, sw: None, relock });
                    self.ftx_report();
                    return true;
                }
                if sw.is_none() {
                    let start_us = due_us.saturating_sub(dip_us);
                    if now_us < start_us {
                        self.ftx_tx = Some(FtxTxRun::Sending { slot_t0_us, base_mhz, frame_start_us, due_us, chip, next_sym, proto, duplex, sw: None, relock });
                        self.ftx_report();
                        return true;
                    }
                    let tone = proto.unpack_tone(&self.tx.ftx_tones, next_sym as usize);
                    let offset = proto.offset_mhz(next_sym as usize, slot_t0_us, d_start, d_rate, d_accel);
                    let mhz = shifted_mhz(base_mhz + u64::from(tone) * proto.step_mhz(), offset);
                    let (job, tune) = match self.tx.vernier.peek(mhz, base_3b) {
                        Some(t) => (None, Some(t)),
                        None => (Some(bk4829::VernierJob::new(mhz, base_3b)), None),
                    };
                    let mut s = FtxSwitch { mhz, base_3b, job, tune, step: 0, up: false, t0_us: now_us, base_pa: self.tx.pa };
                    if s.tune.is_none() {
                        if let Some(t) = s.job.as_mut().and_then(|j| j.step(slice)) {
                            s.tune = Some(t);
                            self.tx.vernier.insert(s.mhz, s.base_3b, t);
                        }
                    }
                    crate::hal::pa::set_cos(s.base_pa, 0, fade, false);
                    sw = Some(s);
                    self.ftx_tx = Some(FtxTxRun::Sending { slot_t0_us, base_mhz, frame_start_us, due_us, chip, next_sym, proto, duplex, sw, relock });
                    self.ftx_report();
                    return true;
                }
                let mut s = sw.unwrap();
                if s.tune.is_none() {
                    if let Some(t) = s.job.as_mut().and_then(|j| j.step(slice)) {
                        s.tune = Some(t);
                        self.tx.vernier.insert(s.mhz, s.base_3b, t);
                    }
                }
                let elapsed = now_us.saturating_sub(s.t0_us);
                let target = ((elapsed / ferrite_core::txseq::PA_COS_STEP_US) as u8).min(fade);
                if !s.up {
                    if target > s.step {
                        s.step = target;
                        crate::hal::pa::set_cos(s.base_pa, s.step, fade, false);
                    }
                    if s.step >= fade || now_us >= s.t0_us + dip_us {
                        crate::hal::pa::set_cos(s.base_pa, fade, fade, false);
                        let tune = if let Some(t) = s.tune {
                            t
                        } else {
                            let mut job = s.job.take().unwrap_or_else(|| bk4829::VernierJob::new(s.mhz, s.base_3b));
                            let t = job.step(u16::MAX).unwrap_or_else(|| bk4829::vernier_solve(s.mhz, s.base_3b));
                            self.tx.vernier.insert(s.mhz, s.base_3b, t);
                            t
                        };
                        // Keep the PA ramp unchanged; only the register write and bit-15 relock move 6 ms later
                        // (the PA may already be rising/up by then under PA lag).
                        relock = Some(FtxRelock {
                            chip,
                            tune,
                            due_us: Instant::now().as_micros() + FTX_RELOCK_DELAY_US,
                        });
                        if !duplex {
                            crate::tasks::ftxwf::tx_tick();
                        }
                        next_sym += 1;
                        due_us = slot_t0_us + frame_start_us + u64::from(next_sym) * proto.sym_us();
                        s.up = true;
                        s.step = 0;
                        s.t0_us = Instant::now().as_micros();
                        s.job = None;
                        s.tune = None;
                    }
                    sw = Some(s);
                } else {
                    if target > s.step {
                        s.step = target;
                        crate::hal::pa::set_cos(s.base_pa, s.step, fade, true);
                    }
                    if s.step >= fade || now_us >= s.t0_us + dip_us {
                        crate::hal::pa::set_cos(s.base_pa, fade, fade, true);
                        sw = None;
                    } else {
                        sw = Some(s);
                    }
                }
                self.ftx_tx = Some(FtxTxRun::Sending { slot_t0_us, base_mhz, frame_start_us, due_us, chip, next_sym, proto, duplex, sw, relock });
                self.ftx_report();
                true
            }
            // `due_us` is the wake time the last turn stored; this one works it out again from the clock.
            FtxTxRun::Gfsk { slot_t0_us, base_mhz, frame_start_us, due_us: _, chip, proto, emit, duplex, mut g } => {
                // The 2 ms updates skip `tx_tick`: its meter read and battery check are for the 10 ms tick, and
                // would crowd out the mantissa write.
                let now = now_ms() as u32;
                if now.wrapping_sub(g.tick_ms) >= 10 {
                    g.tick_ms = now;
                    self.tx_tick(now).await;
                }
                if self.path.keyed().is_none() || self.ftx_tx.is_none() {
                    self.ftx_restore_after_tx().await;
                    return true;
                }
                let now_us = Instant::now().as_micros();
                let upd = ferrite_core::ftx_gfsk::upd_per_sym(proto);
                let total = proto.tones() * upd;
                let t0 = slot_t0_us + frame_start_us;
                // The update on air now by the clock: a late turn writes the tone of this moment, not one the
                // frame has passed.
                let step = ((now_us.saturating_sub(t0)) / ferrite_core::ftx_gfsk::UPD_US).min(total as u64) as usize;
                // The next carrier takes over at this symbol boundary, the PLL re-locking to it at once.
                while (g.cur as usize) + 1 < g.len as usize && step >= g.carriers[g.cur as usize + 1].first_step as usize {
                    g.cur += 1;
                    let tune = g.carriers[g.cur as usize].tune;
                    if self.has(chip) {
                        let mut bk = self.chip(chip);
                        bk.set_vernier(tune);
                        bk.tx_relock_bit15();
                    }
                    log(b"ftx gfsk relock ", g.cur as u32);
                }
                // Past the last update: write it if this turn is the first to get there, then wait for the end
                // of the last symbol.
                let last = if step < total { step } else { total - 1 };
                let slice = g.carriers[g.cur as usize].slice;
                let (d_start, d_rate, d_accel) = self.tx.ftx_doppler;
                let sym = last / upd;
                let extra = proto.offset_mhz(sym, slot_t0_us, d_start, d_rate, d_accel);
                let m = ferrite_core::ftx_gfsk::m_at(emit, &self.tx.ftx_tones, proto, last, base_mhz, &slice, extra, ferrite_core::ftx_gfsk::SLOPE_1E4);
                if step < total || g.step as usize != last {
                    if !duplex && sym != g.step as usize / upd {
                        crate::tasks::ftxwf::tx_tick();
                    }
                    if m != g.last_m && self.has(chip) {
                        radio_chip::tx_cdcss_set_m(&mut self.chip(chip), m);
                        g.last_m = m;
                        g.writes += 1;
                    }
                    g.step = last as u16;
                }
                let due_us = if step < total {
                    t0 + (last as u64 + 1) * ferrite_core::ftx_gfsk::UPD_US
                } else {
                    let end_us = t0 + total as u64 * ferrite_core::ftx_gfsk::UPD_US;
                    if now_us >= end_us {
                        log(b"ftx gfsk done ", g.writes);
                        self.ftx_tx_done = self.ftx_tx_done.wrapping_add(1);
                        if duplex {
                            self.sat_unkey().await;
                        } else {
                            self.ftx_tx_stop().await;
                        }
                        return true;
                    }
                    end_us
                };
                self.ftx_tx = Some(FtxTxRun::Gfsk { slot_t0_us, base_mhz, frame_start_us, due_us, chip, proto, emit, duplex, g });
                self.ftx_report();
                true
            }
        }
    }

    /// Unkey FT8 carrier without re-entering the old dial RX (used when retuning or leaving FT8).
    async fn ftx_tx_stop_only(&mut self) {
        if self.path.keyed().is_some() {
            let now = now_ms() as u32;
            if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
                self.tx.carrier.note_off(now);
                self.tx.carrier.stop();
            }
            let mut st = Steps::default();
            let cfg = self.tx_cfg();
            self.tx.seq.cut(&cfg, &mut self.path, now, &mut st);
            self.run(&st).await;
            self.unkeyed();
        } else {
            if matches!(self.ftx_tx, Some(FtxTxRun::Carrier { .. })) {
                self.tx.carrier.note_off(now_ms() as u32);
                self.tx.carrier.stop();
            }
            self.ftx_on_unkey();
        }
    }

    /// Stop FT8 TX (`REG_3B` restored in [`Radio::unkeyed`]) and return immediately to the FT8 dial RX path.
    async fn ftx_tx_stop(&mut self) {
        self.ftx_tx_stop_only().await;
        self.ftx_restore_after_tx().await;
    }

    async fn ftx_restore_after_tx(&mut self) {
        let Some(on) = self.ftx else { return };
        if on.si {
            self.ftx_restore_si().await;
        } else {
            self.ftx_zif(on.freq, on.lsb).await;
        }
    }
}
