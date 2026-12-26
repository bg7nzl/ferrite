//! # bk4829
//!
//! A driver for the Beken BK4829 FM transceiver (two in the RT-950 Pro). `no_std`, no allocation. Register meanings
//! are from Beken's register table (DRT01-230606-C01); the start-up sequence and the values for each feature are
//! the ones Radtel's stock firmware writes, so the chip starts in a state known to work on this radio.
//!
//! **Transmit only with the `tx` feature.** Keying, PA control, sending sub-tones, DTMF and FSK exist only in
//! builds that enable it ([`tx`]); a receive-only build cannot contain them. Nothing here can key a transmitter
//! without it: receive never sets REG_30's transmit bits or REG_51's transmit sub-tone enable.
//!
//! The driver talks through [`Bus`]: two calls, a register write and a register read. [`wire::ThreeWire`] is the
//! bit-banged bus with both chips on it. The driver keeps no state of its own (read-modify-writes read the chip),
//! so it can be made for a call and dropped.
//!
//! Units: frequencies in Hz; sub-tones in tenths of a Hz (88.5 Hz = 885); RSSI in half dB.

#![no_std]

pub mod vernier;
pub mod wire;

#[cfg(feature = "tx")]
pub mod tx;

pub use vernier::{vernier_alpha_mhz, vernier_solve, VernierCache, VernierJob, VernierTune, VERNIER_CACHE_CAP};

/// Register access.
pub trait Bus {
    fn write(&mut self, reg: u8, value: u16);
    fn read(&mut self, reg: u8) -> u16;
    /// A short busy wait between writes where stock has one (microseconds). A bus with no delay of its own (a test
    /// recorder) may leave it out.
    fn delay_us(&mut self, _us: u32) {}
}

impl<B: Bus> Bus for &mut B {
    fn write(&mut self, reg: u8, value: u16) {
        (**self).write(reg, value)
    }
    fn read(&mut self, reg: u8) -> u16 {
        (**self).read(reg)
    }
    fn delay_us(&mut self, us: u32) {
        (**self).delay_us(us)
    }
}

/// Stock's wait between its two REG_30 writes turning receive on (AF only, then the whole receive chain), about
/// 50 us.
pub const RX_ON_GAP_US: u32 = 50;

/// Registers used by name.
pub mod reg {
    pub const ID: u8 = 0x00;
    pub const INT: u8 = 0x02;
    pub const CTC: u8 = 0x07;
    pub const CDCSS: u8 = 0x08;
    pub const DTMF_COEF: u8 = 0x09;
    pub const DTMF_CODE: u8 = 0x0B;
    pub const STATUS: u8 = 0x0C;
    pub const DTMF: u8 = 0x24;
    pub const AF_FILTERS: u8 = 0x2B;
    pub const POWER: u8 = 0x30;
    pub const FUNC: u8 = 0x31;
    pub const PA: u8 = 0x36;
    pub const LDO: u8 = 0x37;
    pub const FREQ_LO: u8 = 0x38;
    pub const FREQ_HI: u8 = 0x39;
    pub const XTAL: u8 = 0x3B;
    pub const INT_EN: u8 = 0x3F;
    pub const DEVIATION: u8 = 0x40;
    pub const RF_FILTER: u8 = 0x43;
    /// IF. Stock never writes it (the chip comes up at [`IF_NORMAL`]). Zero-IF receive writes 0.
    pub const IF: u8 = 0x3D;
    pub const AF_OUT: u8 = 0x47;
    pub const AF_GAIN: u8 = 0x48;
    pub const SQ_GLITCH_CLOSE: u8 = 0x4D;
    pub const SQ_GLITCH_OPEN: u8 = 0x4E;
    pub const SQ_NOISE: u8 = 0x4F;
    pub const SUBTONE: u8 = 0x51;
    pub const CTCSS_THRESH: u8 = 0x52;
    pub const FSK_MODE: u8 = 0x58;
    pub const FSK_CTRL: u8 = 0x59;
    pub const FSK_SYNC01: u8 = 0x5A;
    pub const FSK_SYNC23: u8 = 0x5B;
    pub const FSK_CRC: u8 = 0x5C;
    pub const FSK_LEN: u8 = 0x5D;
    pub const FSK_FIFO: u8 = 0x5F;
    pub const GLITCH: u8 = 0x63;
    pub const NOISE: u8 = 0x65;
    pub const RSSI: u8 = 0x67;
    pub const CDCSS_HI: u8 = 0x69;
    pub const CDCSS_LO: u8 = 0x6A;
    pub const FUNC2: u8 = 0x31;
    pub const FREQ_SCAN: u8 = 0x32;
    pub const SCAN_HI: u8 = 0x0D;
    pub const SCAN_LO: u8 = 0x0E;
    pub const TONE: u8 = 0x70;
    pub const TONE1_FREQ: u8 = 0x71;
    pub const TONE2_FREQ: u8 = 0x72;
    /// AFC. Bit 4 set disables it ([`AFC_RESET`] has the bit clear).
    pub const AFC: u8 = 0x73;
    pub const SQ_RSSI: u8 = 0x78;
    pub const MIC: u8 = 0x7D;
}

/// Interrupt flags (REG_02, enables in REG_3F at the same bits).
pub mod int {
    pub const FSK_TX_DONE: u16 = 1 << 15;
    pub const FSK_FIFO_EMPTY: u16 = 1 << 14;
    pub const FSK_RX_DONE: u16 = 1 << 13;
    pub const FSK_FIFO_FULL: u16 = 1 << 12;
    pub const DTMF: u16 = 1 << 11;
    pub const TAIL: u16 = 1 << 10;
    pub const CDCSS_FOUND: u16 = 1 << 9;
    pub const CDCSS_LOST: u16 = 1 << 8;
    pub const CTCSS_FOUND: u16 = 1 << 7;
    pub const CTCSS_LOST: u16 = 1 << 6;
    pub const VOX_FOUND: u16 = 1 << 5;
    pub const VOX_LOST: u16 = 1 << 4;
    pub const SQ_OPEN: u16 = 1 << 3;
    pub const SQ_CLOSE: u16 = 1 << 2;
    pub const FSK_SYNC: u16 = 1 << 1;
    /// The FSK modem's own bits: [`Bk4829::fsk_rx`] and the transmit side set and clear only these.
    pub const FSK_ALL: u16 = FSK_TX_DONE | FSK_FIFO_EMPTY | FSK_RX_DONE | FSK_FIFO_FULL | FSK_SYNC;
}

/// Stock's register settings at start-up, in its order (two halves around a read-modify-write of REG_40). REG_00 0x8000 then 0
/// is a soft reset; REG_10-14 the AGC table; REG_3F the interrupts stock uses.
const INIT_A: &[(u8, u16)] = &[
    (0x00, 0x8000), (0x00, 0x0000), (0x37, 0x9D1F), (0x13, 0x03DF), (0x12, 0x03DB), (0x11, 0x033A), (0x10, 0x0318),
    (0x14, 0x0210), (0x49, 0x2AB2), (0x7B, 0x73DC), (0x1C, 0x07C0), (0x1D, 0xE555), (0x1E, 0x4C58), (0x1F, 0x865A),
    (0x3E, 0x94C6), (0x3F, 0x07FE), (0x25, 0xC1BA), (0x3A, 0x9A7C), (0x19, 0x1041), (0x28, 0x0B40), (0x29, 0xAA00),
    (0x2A, 0x6600), (0x2C, 0x0022), (0x2F, 0x9890), (0x53, 0x2028), (0x7E, 0x303E), (0x46, 0x6050), (0x4A, 0x5430),
    (0x48, 0xB3BF), (0x49, 0x2AB2), (0x4A, 0x5430), (0x4D, 0xA004), (0x4E, 0x3815), (0x4F, 0x3F3B), (0x77, 0xCCEF),
    (0x7E, 0x303E),
];
/// REG_40 keeps bits 15:12 and takes this deviation.
const INIT_DEVIATION: u16 = 0x4D2;
const INIT_B: &[(u8, u16)] = &[
    (0x7D, 0xE912), (0x48, 0xB3FF), (0x74, 0xDF22), (0x44, 0x91C1), (0x45, 0x3040), (0x75, 0xE61C), (0x54, 0x91C1),
    (0x55, 0x3040),
];

/// Stock's register settings for the DTMF detector coefficients (REG_09, index in bits 15:12).
const DTMF_COEFS: [u16; 16] = [
    0x006F, 0x106B, 0x2067, 0x3062, 0x4050, 0x5047, 0x603A, 0x702C, 0x8041, 0x9037, 0xA025, 0xB017, 0xC0E4, 0xD0CB,
    0xE0B5, 0xF09F,
];

/// REG_30 values stock uses: receive (VCO calibration, receive chain, AF DAC, PLL, receive DSP).
const POWER_RX: u16 = 0xBFF1;

/// REG_3D at reset. Not in [`INIT_A`] / [`INIT_B`] (stock never rewrites it). FM/AM receive uses this;
/// zero-IF writes 0.
pub const IF_NORMAL: u16 = 0x2AAB;
/// REG_73 at reset: AFC on (bit 4 clear), widest range. Not in the start-up table.
pub const AFC_RESET: u16 = 0x4682;
/// REG_73 bit 4: AFC off.
const AFC_OFF_BIT: u16 = 1 << 4;

/// REG_37: everything on (stock's start-up and wake value), and the sleep value (enables in bits 4:0 and the DSP
/// enable, bit 15, cleared; the LDO selections kept).
const LDO_ON: u16 = 0x9D1F;
/// SQL-18.9: REG_37 for receive: stock's receive set-up writes 0x9F1F first (bit 9 on over the start-up's and
/// transmit's 0x9D1F; V0.29 0x0801E4C8, V0.27 0x0801E4D4), and its squelch and RSSI calibration was made so.
pub const LDO_RX: u16 = 0x9F1F;
const LDO_SLEEP: u16 = 0x1D00;
const POWER_AF_ONLY: u16 = 0x0200;

/// REG_47 without the route field (bits 11:8), as stock always writes it. (Local beeps play from the MCU's DAC1,
/// SND-11: the chip's own beep, stock's REG_30 mode 3 with tone 1, isn't used.)
const AF_OUT_BASE: u16 = 0x6042;
/// REG_48 while receiving: stock's 0xB00F | (gain2 << 4) with gain2 = 0x2B (Gain1 0 dB, Gain2 -4.5 dB, AF DAC 15).
/// Stock's loader forces the calibration's two gain bytes (0xF210[3], [4]) to 0x2B on every radio, so this is a
/// constant (`analysis/audio_path.md` §4, `analysis/calibration.md`). The start-up 0xB3FF (Gain2 +3.5 dB) is 8 dB
/// hotter and distorted receive audio on the RT-950 Pro (Oct 12, 2026).
pub const AF_GAIN_RX: u16 = 0xB2BF;
/// REG_32, the frequency scan (stock's counter, 0x0801E1BC / 0x0801E1CC): scan time 0.8 s (bits 15:14 = 10),
/// stock's other bits, enable in bit 0.
const FREQ_SCAN_ON: u16 = 0x8245;
const FREQ_SCAN_OFF: u16 = 0x8244;

/// The demodulator: stock's receive-path modes (V0.27 0x0801DED8): 7 FM, 6 AM (the airband, or a channel's AM).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Demod {
    /// REG_31 bit 0 clear, REG_42 0x6B5A, REG_2A 0x7400, REG_2B 0 (every AF filter on).
    Fm,
    /// REG_31 bit 0 set (the AM demodulator), REG_42 0x6F5C, REG_2A 0x7434, REG_2B 0x0500 (receive high-pass and
    /// de-emphasis off, the 3 kHz low-pass on).
    Am,
}

/// Channel bandwidth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bandwidth {
    /// 25 kHz channels (REG_43 0x3028, stock's).
    Wide,
    /// 12.5 kHz channels (REG_43 0x4008, stock's).
    Narrow,
}

/// What the AF output carries (REG_47 bits 11:8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfOut {
    Mute,
    /// Demodulated audio.
    Normal,
    /// The tone generator (tone 1 enabled), heard on receive.
    Tone,
    /// Any other value of the field (the table calls the rest reserved).
    Raw(u8),
}

/// Squelch thresholds: open when all three pass, close when any fails (hysteresis between the pairs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Squelch {
    /// RSSI to open and to close, half dB on REG_67's scale (dBm = value / 2 - 160).
    pub rssi_open: u8,
    pub rssi_close: u8,
    /// Out-of-band noise to open and to close (REG_65's scale, dB): lower is quieter.
    pub noise_open: u8,
    pub noise_close: u8,
    /// Glitches per 10 ms to open and to close.
    pub glitch_open: u8,
    pub glitch_close: u8,
}

/// REG_51 for DCS receive, stock's (0x0800D3D4): the same mode bits as a DCS transmission (bit 15, bit 13 set for a
/// normal code, CDCSS, 23 bits, auto bandwidths), with the gain the scan detector uses (51; the gain is the
/// transmit's and does nothing on receive, where stock leaves its calibration byte).
pub const DCS_RX_NORMAL: u16 = 0xA000 | 51;
pub const DCS_RX_INVERTED: u16 = 0x8000 | 51;

/// The receive status (REG_0C).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub squelch_open: bool,
    pub vox: bool,
    pub ctcss: bool,
    /// The 55 Hz tail tone.
    pub tail: bool,
    /// REG_0C bit 14, "CDCSS positive code received": the code set by [`Bk4829::dcs_rx`] heard as a normal code.
    pub cdcss_pos: bool,
    /// REG_0C bit 15, "CDCSS negative code received": heard as an inverted code.
    pub cdcss_neg: bool,
    /// An interrupt flag is waiting in REG_02.
    pub interrupt: bool,
}

/// FSK modem settings (REG_58-5E).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fsk {
    /// REG_58: mode, receive gain, preamble type, receive bandwidth (bits 15:1; bit 0, enable, is set by the
    /// driver). Use [`Fsk::FSK2400`], [`Fsk::FFSK1200`] or the table's values.
    pub mode: u16,
    /// Tone 2 (the FSK tone generator) control word and gain, for sending.
    pub tone_word: u16,
    pub tone_gain: u8,
    /// Preamble bytes, 1-16.
    pub preamble: u8,
    /// Sync bytes 0-3; with `sync4` false only 0 and 1 are used.
    pub sync: [u8; 4],
    pub sync4: bool,
    /// REG_5C (CRC enable is bit 6; stock's other bits kept as they are).
    pub crc: u16,
    pub scramble: bool,
    /// REG_59 bit 10: received data inverted (the modem then takes the other polarity's sync as its own).
    pub rx_invert: bool,
    /// Packet length in bytes, 1-2048.
    pub len: u16,
}

impl Fsk {
    /// Stock's 2400 baud FSK: REG_58 0x00C8.
    pub const FSK2400: u16 = 0x00C8;
    /// Stock's FFSK 1200/1800 (transmit and receive), receive gain 3: REG_58 0x3FC2.
    pub const FFSK1200: u16 = 0x3FC2;
}

/// The chip's interrupt flags.
pub type Interrupts = u16;

/// The transceiver, through a bus.
pub struct Bk4829<B: Bus> {
    bus: B,
}

/// Tone 1 / tone 2 frequency word: Hz x 10.32444 (26 MHz crystal family, which the RT-950's chips use: REG_3B/3C
/// reset to 26 MHz and stock's sub-tone words fit it).
pub const fn tone_word(hz: u32) -> u16 {
    ((hz as u64 * 1_032_444 + 50_000) / 100_000) as u16
}

/// CTCSS detector word, tenths of a Hz x 2.064888.
pub const fn ctcss_word(dhz: u16) -> u16 {
    ((dhz as u64 * 2_064_888 + 500_000) / 1_000_000) as u16
}

/// The 23-bit DCS codeword for an octal code written as its digits' value (023 = 0o23 = 19): code in bits 8:0, then
/// the fixed 100, then 11 Golay (23,12) parity bits. Inverted DCS sends the complement.
pub const fn dcs_codeword(code: u16, inverted: bool) -> u32 {
    let data = 0x800 | (code as u32 & 0x1FF);
    let mut r = data << 11;
    let mut i = 22;
    while i >= 11 {
        if r >> i & 1 != 0 {
            r ^= 0xC75 << (i - 11);
        }
        i -= 1;
    }
    let w = data | r << 12;
    if inverted {
        !w & 0x7F_FFFF
    } else {
        w
    }
}

impl<B: Bus> Bk4829<B> {
    pub fn new(bus: B) -> Self {
        Bk4829 { bus }
    }

    pub fn release(self) -> B {
        self.bus
    }

    pub fn write(&mut self, reg: u8, value: u16) {
        self.bus.write(reg, value)
    }

    pub fn read(&mut self, reg: u8) -> u16 {
        self.bus.read(reg)
    }

    fn modify(&mut self, reg: u8, mask: u16, value: u16) {
        let v = self.bus.read(reg);
        self.bus.write(reg, (v & !mask) | (value & mask));
    }

    /// REG_00: 0x4829.
    pub fn id(&mut self) -> u16 {
        self.read(reg::ID)
    }

    /// Soft reset and stock's start-up. The chip is then on, not receiving: call [`Bk4829::rx_on`].
    pub fn init(&mut self) {
        for &(r, v) in INIT_A {
            self.write(r, v);
        }
        self.modify(reg::DEVIATION, 0x0FFF, INIT_DEVIATION);
        for &(r, v) in INIT_B {
            self.write(r, v);
        }
    }

    /// Frequency, Hz (10 Hz steps). Takes effect at the next [`Bk4829::rx_on`] (which recalibrates the VCO).
    pub fn set_freq(&mut self, hz: u32) {
        let n = hz / 10;
        self.write(reg::FREQ_LO, n as u16);
        self.write(reg::FREQ_HI, (n >> 16) as u16);
    }

    pub fn freq(&mut self) -> u32 {
        let lo = self.read(reg::FREQ_LO) as u32;
        let hi = self.read(reg::FREQ_HI) as u32;
        // a garbled read (bits no frequency word sets) overflowed the u32 Hz: found by fuzzing
        (hi << 16 | lo).saturating_mul(10)
    }

    /// Reference crystal trim (`REG_3B`).
    pub fn xtal(&mut self) -> u16 {
        self.read(reg::XTAL)
    }

    /// Write the reference crystal trim (`REG_3B`), e.g. restoring the boot-saved baseline on unkey.
    pub fn set_xtal(&mut self, reg3b: u16) {
        self.write(reg::XTAL, reg3b);
    }

    /// Write a solved [`VernierTune`] (`REG_38`, `REG_39`, `REG_3B`). Latched by [`Bk4829::rx_on`],
    /// [`Bk4829::tx_on`] or `Bk4829::tx_relock`.
    pub fn set_vernier(&mut self, t: VernierTune) {
        self.write(reg::FREQ_LO, t.freq_word as u16);
        self.write(reg::FREQ_HI, (t.freq_word >> 16) as u16);
        self.write(reg::XTAL, t.reg3b);
    }

    /// Sub-Hz frequency in millihertz (`1 Hz = 1_000 mHz`), solved or fetched via `cache` around `base_3b` and
    /// written to `REG_38`, `REG_39` and `REG_3B`. Latched by [`Bk4829::rx_on`], [`Bk4829::tx_on`] or
    /// `Bk4829::tx_relock`.
    pub fn set_freq_mhz(&mut self, mhz: u64, base_3b: u16, cache: &mut VernierCache) -> VernierTune {
        let t = cache.get(mhz, base_3b);
        self.set_vernier(t);
        t
    }

    /// Receive (stock: REG_30 0x0200 then 0xBFF1; the 0-to-1 of bit 15 recalibrates the VCO).
    /// Stock's receive audio level, [`AF_GAIN_RX`] (written with each receive setup, as stock writes it with the AF
    /// route).
    pub fn af_gain_rx(&mut self) {
        self.write(reg::AF_GAIN, AF_GAIN_RX);
    }

    /// Receive on, as stock: REG_30 AF only, about 50 us ([`RX_ON_GAP_US`], the bus's busy wait), then the whole
    /// receive chain.
    pub fn rx_on(&mut self) {
        self.write(reg::POWER, POWER_AF_ONLY);
        self.bus.delay_us(RX_ON_GAP_US);
        self.write(reg::POWER, POWER_RX);
    }

    /// Everything in REG_30 off: no receive, no transmit.
    pub fn off(&mut self) {
        self.write(reg::POWER, 0);
    }

    /// Deep sleep, about 30 uA (Beken's figure, against 49 mA receiving): everything in REG_30 off, then REG_37 with
    /// the crystal, band-gap, LDO and DSP enables cleared. Registers are kept. Stock's Battery Save writes exactly
    /// this, to both chips at once.
    pub fn sleep(&mut self) {
        self.off();
        self.ldo_sleep();
    }

    /// The second half of [`Bk4829::sleep`] on its own: REG_37's enables cleared, for a caller that waits between
    /// [`Bk4829::off`] and this (stock writes the two back to back).
    pub fn ldo_sleep(&mut self) {
        self.write(reg::LDO, LDO_SLEEP);
    }

    /// Out of [`Bk4829::sleep`]: LDOs, crystal, band-gap and DSP back on (stock's start-up value). Then
    /// [`Bk4829::rx_on`] to receive: stock does it straight after, with no wait between; a caller may wait for the
    /// supplies to settle first.
    pub fn wake(&mut self) {
        self.write(reg::LDO, LDO_ON);
    }

    /// SQL-18.9: REG_37 as stock's receive set-up leaves it ([`LDO_RX`]); [`Bk4829::wake`]'s value is the
    /// transmit set-up's.
    pub fn ldo_rx(&mut self) {
        self.write(reg::LDO, LDO_RX);
    }

    /// Receive off (REG_30 0), as stock's receive set-up starts before it tunes.
    pub fn rx_off(&mut self) {
        self.write(reg::POWER, 0);
    }

    pub fn bandwidth(&mut self, bw: Bandwidth) {
        self.write(reg::RF_FILTER, if bw == Bandwidth::Wide { 0x3028 } else { 0x4008 });
    }

    pub fn af_out(&mut self, out: AfOut) {
        let v = match out {
            AfOut::Mute => 0,
            AfOut::Normal => 1,
            AfOut::Tone => 2,
            AfOut::Raw(v) => v & 15,
        };
        // Stock writes the whole register, 0x6042 | route (V0.27 0x0801E82C / 0x0801EFB0, LUT 0x0802B80C): bit 1 is
        // never clear in stock, and with only the route field changed (keeping the power-on 0x6040) no receive
        // audio reached the speaker on the RT-950 Pro (Oct 12, 2026).
        self.write(reg::AF_OUT, AF_OUT_BASE | (v as u16) << 8);
    }

    /// Receive audio level: `gain2` 0-63 (-28 to +3.5 dB, 0.5 dB steps), `dac` 0-15 (about 2 dB steps).
    pub fn af_gain(&mut self, gain2: u8, dac: u8) {
        self.modify(reg::AF_GAIN, 0x03FF, ((gain2 as u16 & 63) << 4) | (dac as u16 & 15));
    }

    /// The AF filters: receive high-pass 300 Hz, low-pass 3 kHz, de-emphasis (off for data modes, which want flat
    /// audio).
    pub fn rx_filters(&mut self, hpf: bool, lpf: bool, deemphasis: bool) {
        let off = (!hpf as u16) << 10 | (!lpf as u16) << 9 | (!deemphasis as u16) << 8;
        self.modify(reg::AF_FILTERS, 0x0700, off);
    }

    pub fn squelch(&mut self, sq: &Squelch) {
        self.write(reg::SQ_RSSI, (sq.rssi_open as u16) << 8 | sq.rssi_close as u16);
        self.write(reg::SQ_NOISE, (sq.noise_close as u16 & 0x7F) << 8 | (sq.noise_open as u16 & 0x7F));
        self.modify(reg::SQ_GLITCH_CLOSE, 0x00FF, sq.glitch_close as u16);
        self.modify(reg::SQ_GLITCH_OPEN, 0x00FF, sq.glitch_open as u16);
    }

    /// The squelch's open delay, REG_4E[15:12] (0-15; the start-up table's 0x3815 has 3): how long the open
    /// conditions must hold before the squelch reads open. The close delay (REG_4E[11:8]) and the glitch threshold
    /// below are kept (SQL-17.1: this wrote bits 13:11, the BK4819's layout, and a 0 cleared the close delay too,
    /// a review of Nov 20, 2026; the BK4829 register table, REG_4E).
    pub fn open_delay(&mut self, d: u8) {
        self.modify(reg::SQ_GLITCH_OPEN, 0xF000, (d as u16 & 0xF) << 12);
    }

    /// RSSI, half dB: dBm = value / 2 - 160.
    pub fn rssi(&mut self) -> u16 {
        self.read(reg::RSSI) & 0x1FF
    }

    /// RSSI in dBm.
    pub fn rssi_dbm(&mut self) -> i16 {
        self.rssi() as i16 / 2 - 160
    }

    /// Out-of-band (above 10 kHz) noise, dB.
    pub fn noise(&mut self) -> u8 {
        (self.read(reg::NOISE) & 0x7F) as u8
    }

    /// Glitches in the last 10 ms.
    pub fn glitch(&mut self) -> u8 {
        self.read(reg::GLITCH) as u8
    }

    pub fn status(&mut self) -> Status {
        let s = self.read(reg::STATUS);
        Status {
            squelch_open: s & 2 != 0,
            vox: s & 4 != 0,
            ctcss: s & 1 << 10 != 0,
            tail: s & 1 << 11 != 0,
            cdcss_pos: s & 1 << 14 != 0,
            cdcss_neg: s & 1 << 15 != 0,
            interrupt: s & 1 != 0,
        }
    }

    /// Which interrupts to raise (the [`int`] flags), all at once. The detectors ([`Bk4829::dtmf_rx`], the FSK
    /// modem) switch only their own bits, so they can share a chip.
    pub fn interrupts_enable(&mut self, mask: Interrupts) {
        self.write(reg::INT_EN, mask);
    }

    /// The waiting interrupt flags, cleared; 0 if none (REG_0C bit 0, then REG_02 cleared and read, as stock).
    pub fn interrupts(&mut self) -> Interrupts {
        if self.read(reg::STATUS) & 1 == 0 {
            return 0;
        }
        self.write(reg::INT, 0);
        self.read(reg::INT)
    }

    /// Receive sub-tone: none.
    pub fn subtone_off(&mut self) {
        self.write(reg::SUBTONE, 0);
    }

    /// Detect a CTCSS tone (tenths of a Hz) on receive. The same detector finds the 55 Hz tail instead after
    /// [`Bk4829::tail_detect`].
    pub fn ctcss_rx(&mut self, dhz: u16) {
        // CTCSS mode, auto bandwidths, gain 74 (BK4819 practice); transmit enable (bit 15) left off.
        self.write(reg::SUBTONE, 1 << 12 | 74);
        self.write(reg::CTC, ctcss_word(dhz) & 0x1FFF);
        self.write(reg::CTCSS_THRESH, 0x0292);
    }

    /// Detect a DCS code on receive (octal digits' value: 023 is 0o23), as stock V0.27 sets it up (0x0801E4C8 ->
    /// 0x0800A50C -> 0x0800D3CC, the transmit's set-up): REG_51 [`DCS_RX_NORMAL`] or [`DCS_RX_INVERTED`] (bit 13
    /// alone differs) and the normal codeword for both polarities. The chip then reports a normal code in REG_0C
    /// bit 14 ([`Status::cdcss_pos`]) and an inverted one in bit 15 ([`Status::cdcss_neg`]); the caller opens on
    /// the channel's polarity only, as stock's 0x0801EAC4 (TONE-20, decision 142).
    pub fn dcs_rx(&mut self, code: u16, inverted: bool) {
        self.write(reg::SUBTONE, if inverted { DCS_RX_INVERTED } else { DCS_RX_NORMAL });
        self.cdcss_word(dcs_codeword(code, false));
    }

    /// The 23-bit CDCSS codeword `w` for the sub-tone generator: the 134.4 Hz bit rate as a CTC1 word (134.4 x
    /// 20.64888 = 0x0AD7, as stock and the BK4819 drivers write), the low 12 bits, then the high 11 with bit 15.
    /// An all-ones word is a constant +1 into the modulator: keyed, it holds the carrier at a fixed offset.
    pub fn cdcss_word(&mut self, w: u32) {
        self.write(reg::CTC, 0x0AD7);
        self.write(reg::CDCSS, (w & 0xFFF) as u16);
        self.write(reg::CDCSS, 0x8000 | (w >> 12 & 0xFFF) as u16);
    }

    /// Detect the 55 Hz tail (end-of-transmission tone) with the CTCSS detector (stock: REG_07 0x21CD).
    pub fn tail_detect(&mut self) {
        self.write(reg::CTC, 0x2000 | (25391 / 55));
    }

    /// Sub-tone scan: no compare, the detectors only measure whatever CTCSS tone or DCS code is on air, read with
    /// [`Bk4829::subtone_scan`]. As the BK4819 drivers' tone scan: REG_51 = 51 (CDCSS mode, auto bandwidths, gain
    /// 51) and CTC1 at the 134.4 Hz bit rate. Put the slot's own detector back after ([`Bk4829::ctcss_rx`],
    /// [`Bk4829::dcs_rx`]). Bench-confirm on the BK4829.
    pub fn subtone_scan_on(&mut self) {
        self.write(reg::SUBTONE, 51);
        self.write(reg::CTC, 0x0AD7);
    }

    /// The CTCSS frequency or DCS code being received, from the scan detectors (REG_68, REG_69/6A): tenths of a Hz,
    /// or the 23-bit word. None while scanning.
    pub fn subtone_scan(&mut self) -> (Option<u16>, Option<u32>) {
        let c = self.read(0x68);
        let ctcss = (c & 0x8000 == 0).then(|| scan_dhz(c));
        let hi = self.read(reg::CDCSS_HI);
        let dcs = if hi & 0x8000 == 0 {
            let lo = self.read(reg::CDCSS_LO);
            Some((hi as u32 & 0xFFF) << 12 | (lo as u32 & 0xFFF))
        } else {
            None
        };
        (ctcss, dcs)
    }

    /// DTMF detection on or off (stock's coefficients and settings), with its interrupt bit alone: the others
    /// stay as they were. REG_70 is the tone generator's too, so not while transmitting tones or FSK.
    pub fn dtmf_rx(&mut self, on: bool) {
        if on {
            for c in DTMF_COEFS {
                self.write(reg::DTMF_COEF, c);
            }
            self.write(reg::DTMF, 0x87FF);
            self.write(reg::TONE, 0xC5C5);
            self.modify(reg::INT_EN, int::DTMF, int::DTMF);
        } else {
            self.modify(reg::DTMF, 0x0020, 0);
            self.write(reg::TONE, 0);
            self.modify(reg::INT_EN, int::DTMF, 0);
        }
    }

    /// The last DTMF symbol received (after the DTMF interrupt).
    pub fn dtmf_code(&mut self) -> char {
        b"0123456789ABCD*#"[self.dtmf_index() as usize] as char
    }

    /// The same as its code, 0-15 in that order.
    pub fn dtmf_index(&mut self) -> u8 {
        (self.read(reg::DTMF_CODE) >> 8 & 15) as u8
    }

    /// Set up the FSK modem (not yet receiving or sending).
    pub fn fsk_setup(&mut self, f: &Fsk) {
        self.write(reg::FSK_MODE, f.mode | 1);
        self.write(reg::TONE, 1 << 7 | (f.tone_gain as u16 & 0x7F));
        self.write(reg::TONE2_FREQ, f.tone_word);
        self.write(reg::FSK_SYNC01, (f.sync[0] as u16) << 8 | f.sync[1] as u16);
        self.write(reg::FSK_SYNC23, (f.sync[2] as u16) << 8 | f.sync[3] as u16);
        self.write(reg::FSK_CRC, f.crc);
        let n = f.len.clamp(1, 2048) - 1;
        self.write(reg::FSK_LEN, (n & 0xFF) << 8 | (n >> 8 & 7) << 5);
        self.write(reg::FSK_CTRL, self.fsk_ctrl(f));
    }

    fn fsk_ctrl(&self, f: &Fsk) -> u16 {
        (f.scramble as u16) << 13 | (f.rx_invert as u16) << 10 | ((f.preamble.clamp(1, 16) - 1) as u16) << 4 | (f.sync4 as u16) << 3
    }

    /// Receive packets: FIFO cleared, receive on, the receive interrupts enabled (sync, FIFO almost full, done).
    pub fn fsk_rx(&mut self, f: &Fsk) {
        let c = self.fsk_ctrl(f);
        self.write(reg::FSK_CTRL, c | 1 << 14);
        self.write(reg::FSK_CTRL, c | 1 << 12);
        self.modify(reg::INT_EN, int::FSK_ALL, int::FSK_RX_DONE | int::FSK_FIFO_FULL | int::FSK_SYNC);
    }

    /// The receive FIFO emptied, receive staying on (REG_59 bit 14 with bit 12).
    pub fn fsk_rx_clear(&mut self, f: &Fsk) {
        let c = self.fsk_ctrl(f) | 1 << 12;
        self.write(reg::FSK_CTRL, c | 1 << 14);
        self.write(reg::FSK_CTRL, c);
    }

    /// One word from the receive FIFO (on FIFO almost full: REG_5E bits 2:0 words; on done: the rest).
    pub fn fsk_read(&mut self) -> u16 {
        self.read(reg::FSK_FIFO)
    }

    /// The received packet's CRC passed (after done).
    pub fn fsk_crc_ok(&mut self) -> bool {
        self.read(reg::DTMF_CODE) & 0x10 != 0
    }

    /// FM or AM (stock's writes; REG_42 and REG_2A are undocumented). Set after [`Bk4829::rx_filters`]: it
    /// rewrites REG_2B.
    pub fn demod(&mut self, d: Demod) {
        let (am, r42, r2a, r2b) = match d {
            Demod::Fm => (0, 0x6B5A, 0x7400, 0x0000),
            Demod::Am => (1, 0x6F5C, 0x7434, 0x0500),
        };
        self.modify(reg::FUNC2, 1, am);
        self.write(0x42, r42);
        self.write(0x2A, r2a);
        self.write(reg::AF_FILTERS, r2b);
    }

    /// Zero-IF direct conversion: REG_3D cleared, AFC off (REG_73 bit 4). Other AFC bits are kept.
    /// The caller has already selected FM, the audio route and the frequency.
    pub fn zif_enter(&mut self) {
        self.write(reg::IF, 0);
        self.modify(reg::AFC, AFC_OFF_BIT, AFC_OFF_BIT);
    }

    /// Back to stock FM/AM: REG_3D [`IF_NORMAL`], REG_73 [`AFC_RESET`].
    pub fn zif_leave(&mut self) {
        self.write(reg::IF, IF_NORMAL);
        self.write(reg::AFC, AFC_RESET);
    }

    /// The frequency scan (frequency counter): on, it measures the strongest carrier the chip's front end hears
    /// over 0.8 s; off, it stops. Receive must be on.
    pub fn freq_scan(&mut self, on: bool) {
        self.write(reg::FREQ_SCAN, if on { FREQ_SCAN_ON } else { FREQ_SCAN_OFF });
    }

    /// The scan's reading, Hz: None while it is still measuring (REG_0D bit 15), as stock reads it (0x0801DEB0:
    /// REG_0D bits 10:0 high, REG_0E low, 10 Hz units).
    pub fn freq_scan_result(&mut self) -> Option<u32> {
        let hi = self.read(reg::SCAN_HI);
        if hi & 0x8000 != 0 {
            return None;
        }
        let lo = self.read(reg::SCAN_LO);
        Some(((hi as u32 & 0x7FF) << 16 | lo as u32) * 10)
    }

    /// Modem off (stock: REG_70 then REG_58 to 0).
    pub fn fsk_off(&mut self) {
        self.write(reg::TONE, 0);
        self.write(reg::FSK_MODE, 0);
    }
}

/// REG_68's CTCSS reading (bits 0-12) in tenths of a Hz, rounded. The BK4819's scale (20.64888 per Hz, the CTC1
/// word's) read 1.3 % low on the BK4829: the clear radio's 88.5 Hz came back as 87.3 (TSRCH-3, Oct 15, 2026), so the
/// scan detector counts at about 20.38 per Hz. Bench-confirm across the table (67.0 and 250.3 at least).
pub fn scan_dhz(reg68: u16) -> u16 {
    (((reg68 as u32 & 0x1FFF) * 10_000 + SCAN_PER_HZ_X1000 / 2) / SCAN_PER_HZ_X1000) as u16
}

/// The scan detector's counts per Hz, times 1000 (see [`scan_dhz`]).
pub const SCAN_PER_HZ_X1000: u32 = 20_380;
