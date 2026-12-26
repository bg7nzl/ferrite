//! The PA drive (APC) on DAC channel 2, PA5: only in the `tx` build, only from the Radio task's path plans
//! (`Act::PaRamp`, `Act::PaZero`). Until the first key-up, PA5 is the safe state's GPIO driven low (SAFE-7); a
//! key-up makes it analog with channel 2 holding the calibrated 8-bit value (stock's DHR8R2 write, TX-23), and
//! from then on channel 2 stays on, at 0 between key-ups, as stock's (TX-26.1).
use super::gpio::{pin, Mode, GPIOA};
use super::regs::*;
use super::{modify, wr};

/// The PA drive to `v` (0-255 = 0 V to Vref). Channel 1 (the audio tone) is left as it is. Dry TX on (TX-48,
/// [`crate::chan::DRY_TX`]) holds it at 0 whatever `v` is: the one choke point, as no other code writes DHR8R2 or
/// makes PA5 analog.
pub fn set(v: u8) {
    let dry = crate::chan::DRY_TX.load(core::sync::atomic::Ordering::SeqCst);
    let v = ferrite_core::txseq::pa_drive(v, dry);
    if v == 0 {
        return zero();
    }
    super::modify_shared(CRM_APB1EN, 0, CRM_APB1_DAC);
    modify(CRM_APB1RST, CRM_APB1_DAC, 0);
    wr(DAC_DHR8R2, v as u32);
    modify(DAC_CTRL, 0, DAC_CTRL_EN2);
    pin(GPIOA, 5).config(Mode::Analog);
}

/// PA drive 0 V (TX-26.1): the data 0 and nothing else, as stock's unkey (V0.30: one DAC2 = 0 write, then the
/// 100 ms wait; channel 2 is on from boot to power-off). Channel 2, once on, stays on and holds PA5 at 0 V through
/// the DAC's output. Switching PA5 to a GPIO driven low here, as before, cut the PA's current in one step at the
/// unkey, and some radios switched off on UHF High (ferrite#354). Before the first key-up PA5 is still the safe
/// state's GPIO low; the safe state itself (`board::safe_state`, SAFE-7) still resets the DAC and drives it low.
pub fn zero() {
    wr(DAC_DHR8R2, 0);
}

/// Write one step of a raised-cosine PA ramp from/to `base` (`steps` selects the 0/4/8/12/16 ms fade, `step`
/// 0..=steps, 0.5 ms apart): the symbol-transition dip in FTX. Goes through [`set`], so Dry TX still holds the PA
/// at 0.
pub fn set_cos(base: u8, step: u8, steps: u8, rising: bool) {
    set(ferrite_core::txseq::pa_cos_value(base, step, steps, rising));
}
