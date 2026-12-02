//! FT8 receive (MENU 0 3 9). Pure receive: below 24 MHz the SI4732 in SSB with a 3 kHz audio bandwidth,
//! from 24 MHz the BK4829 in zero-IF. The speaker stays off unless the monitor is latched. Watch, scans and
//! Battery Save's sleeps wait, as in ACARS. Nothing here transmits.

use super::*;

/// FT8's own index in [`Radio::tuned`] (after ACARS).
pub(super) const FT8_TUNED: u8 = 8;
/// SI4732 below this (10 Hz units). 24.915 MHz and up are zero-IF.
const ZIF_FROM: Freq10 = 2_400_000;
/// USB and LSB as the UI sends them (`Param::Mode`).
const MODE_USB: u8 = 3;
const MODE_LSB: u8 = 4;

/// What FT8 is receiving, and which radio has it.
#[derive(Clone, Copy)]
pub(super) struct Ft8On {
    freq: Freq10,
    lsb: bool,
    /// The SI4732. False: BK4829 zero-IF (also the fallback when the SSB patch is missing at 18 MHz and up).
    si: bool,
}

impl Radio {
    /// On (or retuned) at `freq`, or off with 0. Below 24 MHz the SI4732 in SSB; from there, zero-IF.
    /// 18.100 and 21.074 fall back to BK4829 #1 when the SSB patch will not load.
    pub(super) async fn ft8_rx(&mut self, freq: Freq10, lsb: bool) {
        if freq == 0 {
            self.ft8_stop().await;
            return;
        }
        let a = self.save.activity(now_ms());
        self.apply(a).await;
        speaker(false);
        if freq < ZIF_FROM {
            self.ft8_si(freq, lsb).await;
        } else {
            self.ft8_zif(freq, lsb).await;
        }
    }

    /// The tick while FT8 listens (instead of watch and scans): Battery Save stays awake, and the level
    /// is reported. A zero-IF chip a key-up cleared is tuned again.
    pub(super) async fn ft8_tick(&mut self) {
        let Some(on) = self.ft8 else { return };
        let a = self.save.tick(now_ms(), true);
        self.apply(a).await;
        #[cfg(feature = "tx")]
        if self.path.keyed().is_some() {
            return self.tx_tick(now_ms() as u32).await;
        }
        if !on.si {
            let n = Sel::rx(on.freq).chip();
            if self.has(n) && self.tuned[n as usize] != Some((FT8_TUNED, on.freq)) {
                self.ft8_zif(on.freq, on.lsb).await;
                return;
            }
        }
        self.ft8_report();
    }

    async fn ft8_stop(&mut self) {
        let Some(was) = self.ft8.take() else { return };
        if was.si {
            let _ = broadcast(&mut self.si, BroadcastCmd::Off, self.si_opts).await;
        } else {
            self.ft8_release_zif(Sel::rx(was.freq).chip());
        }
        self.tuned = [None; 2];
        self.rx_set = [None; 2];
        self.live.mode = ModeLive::Off;
        speaker(false);
        let f = self.slots[self.active as usize].freq;
        let mut s = Steps::default();
        let _ = self.path.rx(Rx::Bk(Sel::rx(f)), Cause::HfReceiver, now_ms() as u32, &mut s);
        self.run(&s).await;
        log(b"ft8 off", 0);
    }

    /// SI4732 in USB or LSB, 3.0 kHz audio (`am_filter` 0 → `audio_bw` 2), both BK4829s asleep, the HF
    /// front end selected. A narrow CW filter left from HF mode must not cut FT8's 300..2500 Hz passband.
    async fn ft8_si(&mut self, freq: Freq10, lsb: bool) {
        self.ft8_drop_zif();
        self.tune_chip(0, None).await;
        self.tune_chip(1, None).await;
        let mut s = Steps::default();
        let _ = self.path.rx(Rx::Si, Cause::HfReceiver, now_ms() as u32, &mut s);
        self.run(&s).await;
        // Set before the patch download so its progress is reported as FT8, not HF.
        self.ft8 = Some(Ft8On { freq, lsb, si: true });
        let mode = if lsb { MODE_LSB } else { MODE_USB };
        let ok = self.si_ssb(freq, mode).await;
        if ok.is_ok() {
            let opts = SiOpts { am_filter: 0, ..self.si_opts };
            if si_apply(&mut self.si, opts).is_err() {
                log(b"ft8 si bw FAILED, khz ", freq / 100);
            }
        }
        log(if ok.is_ok() { b"ft8 si ssb ok, khz " } else { b"ft8 si ssb FAILED, khz " }, freq / 100);
        // 18.100 and 21.074: no stored patch, chip 1's zero-IF instead (below 18 MHz the BK4829 cannot tune).
        if ok.is_err() {
            if freq >= mhz(18) {
                self.ft8_zif(freq, lsb).await;
                return;
            }
            let _ = broadcast(&mut self.si, BroadcastCmd::Off, self.si_opts).await;
        }
        self.ft8_report();
    }

    /// BK4829 zero-IF. `Sel::rx` picks the chip and [`Path::rx`] the diplexer: HF (PC4 energised) below
    /// 64 MHz, VHF (PB0) to 300, UHF (PE12) above.
    async fn ft8_zif(&mut self, freq: Freq10, lsb: bool) {
        if self.si.mode().is_some() {
            let _ = broadcast(&mut self.si, BroadcastCmd::Off, self.si_opts).await;
        }
        let sel = Sel::rx(freq);
        let n = sel.chip();
        if let Some(on) = self.ft8.filter(|f| !f.si) {
            let prev = Sel::rx(on.freq).chip();
            if prev != n {
                // Release `Use::Ft8` and restore normal IF on `prev` before `tune_chip` puts it to sleep.
                self.ft8_release_zif(prev);
            }
        }
        let mut s = Steps::default();
        let _ = self.path.rx(Rx::Bk(sel), Cause::HfReceiver, now_ms() as u32, &mut s);
        self.run(&s).await;
        self.tune_chip(n ^ 1, None).await;
        self.ft8 = Some(Ft8On { freq, lsb, si: false });
        if self.has(n) && self.tuned[n as usize] != Some((FT8_TUNED, freq)) {
            self.tuned[n as usize] = Some((FT8_TUNED, freq));
            self.rx_set[n as usize] = None;
            self.maybe_awake |= 1 << n;
            if self.woke[n as usize].is_none() {
                self.woke[n as usize] = Some(now_ms() as u32);
            }
            self.ft8_claim(n);
            radio_chip::tune_zif(&mut self.chip(n), freq);
        } else {
            self.ft8_claim(n);
        }
        self.ft8_report();
        log(b"ft8 zif khz ", freq / 100);
    }

    /// Zero-IF off and its claim released on `n` (even if a key-up had cleared `tuned`).
    fn ft8_release_zif(&mut self, n: u8) {
        if self.has(n) {
            radio_chip::zif_off(&mut self.chip(n));
        }
        let _ = self.own_step(Use::Ft8, [false; 2]);
        for i in 0..2u8 {
            let _ = self.own.release(i, Use::Ft8, true);
        }
    }

    /// Zero-IF off and its claim released, before the SI4732 path sleeps both chips.
    fn ft8_drop_zif(&mut self) {
        let Some(on) = self.ft8.filter(|f| !f.si) else { return };
        self.ft8_release_zif(Sel::rx(on.freq).chip());
    }

    /// Modem decoders let go while `tuned[n]` is live, then FT8 holds chip `n` (TX still outranks it).
    fn ft8_claim(&mut self, n: u8) {
        let _ = self.own_step(Use::Dtmf, [false; 2]);
        let _ = self.own_step(Use::Pager, [false; 2]);
        let _ = self.own_step(Use::Same, [false; 2]);
        #[cfg(feature = "bench")]
        let _ = self.own_step(Use::FskBench, [false; 2]);
        let _ = self.own_step(Use::Ft8, [n == 0, n == 1]);
    }

    fn ft8_speaker(&self) {
        let monitored = self.monitor & !(self.user_mute | self.user_off) & 1 << self.active != 0;
        speaker(monitored && !self.muted);
    }

    fn ft8_report(&mut self) {
        let Some(on) = self.ft8 else { return };
        let rssi = if on.si {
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
        self.ft8_speaker();
        self.live.mode = ModeLive::Ft8 { freq: on.freq, rssi, si4732: on.si, loading: 255 };
    }
}
