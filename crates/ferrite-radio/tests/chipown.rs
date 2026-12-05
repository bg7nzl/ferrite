//! The chip owner layer against the real chip recipes (TX-49 to TX-49.5, SND-11.1, decision 492):
//!
//! - the register model fed each recipe's writes (DTMF detection, the pager's and SAME's modems, the transmit
//!   set-up, keying, the keyed tones, a beep's mute), so the model reads what the chip is actually left doing;
//! - every bug so far as a named test, on the simulator ([`ferrite_radio::chipsim`]): TX-49 (DTMF detection's tones
//!   under the voice), TX-49.1 (the pager's tone), #337 (a crossband pass), the satellite key-up that left SAME
//!   deaf, the pager's tone 2 turned off by DTMF detection's off, and the beep;
//! - random sequences: thousands of runs of key-ups, unkeys, beeps, retunes, decoders on and off, Battery Save,
//!   exclusive modes and the bench test, every invariant after every event;
//! - the `chip_owner` fuzz target's body on seeded, mutated inputs (`fuzz/`, tools/fuzz.sh).
//!
//! `FERRITE_FUZZ_SCALE=N` runs N times the random sequences.

use bk4829::{reg, Bk4829};
use ferrite_core::chipown::{self, ChipMode, Group, Off, Owners, Regs, Use, Writer};
use ferrite_fuzzkit::{mutate, Fuzz, Rng};
use ferrite_radio::chip::{self, TxExpect, TxSetup};
use ferrite_radio::chipsim::{event, run_bytes, Ev, Excl, Key, Reach, Sim, SimBroken, Tone, AWAY, C, REACH};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

fn model(owner: Use, writer: Writer) -> ferrite_radio::chipsim::ModelBus {
    let mut r = Regs::new();
    (r.owner, r.writer) = (owner, writer);
    ferrite_radio::chipsim::ModelBus(r, 0, None)
}

const SETUP: TxSetup = TxSetup { freq: 14_652_000, narrow: false, tone: 885, tone_dev: 0x50, mic: 0x2C, pre: ferrite_core::vox::PRE_STOCK };

/// The model's REG_30 values are the driver's: receive, the AF stage, transmit with the mic, tone transmit.
#[test]
fn model_modes_are_the_drivers() {
    let mut b = model(Use::None, Writer::Rx);
    let mut bk = Bk4829::new(&mut b);
    bk.rx_on();
    assert_eq!(b.0.mode(), ChipMode::Rx);
    let mut bk = Bk4829::new(&mut b);
    chip::sleep_begin(&mut bk);
    assert_eq!(b.0.mode(), ChipMode::Off);
    let mut b = model(Use::Tx, Writer::Of(Use::Tx));
    let mut bk = Bk4829::new(&mut b);
    bk.tx_on(bk4829::tx::Source::Mic, true);
    assert_eq!(bk.read(reg::POWER), chipown::R30_TX_MIC);
    bk.tx_on(bk4829::tx::Source::Tones, true);
    assert_eq!(b.0.mode(), ChipMode::TxTones);
    let mut bk = Bk4829::new(&mut b);
    bk.tx_start();
    assert_eq!(b.0.mode(), ChipMode::Off);
}

/// DEC-6: DTMF detection's set-up as the model reads it (REG_70 0xC5C5, REG_24 on), and its off.
#[test]
fn dec_6_dtmf_recipe_in_the_model() {
    let mut b = model(Use::Dtmf, Writer::Of(Use::Dtmf));
    Bk4829::new(&mut b).dtmf_rx(true);
    assert!(b.0.dtmf() && b.0.tones() && !b.0.modem());
    assert_eq!(b.0.read(reg::TONE), chipown::R70_DTMF);
    chip::own_off(&mut Bk4829::new(&mut b), Off::Dtmf);
    assert!(!b.0.dtmf() && !b.0.tones());
    assert_eq!((b.0.foul, b.0.mode()), (None, ChipMode::Off), "only DTMF's own registers");
}

/// DEC-23, DEC-19: the pager's and SAME's modems as the model reads them (REG_58 on, receive on, tone 2), and the
/// modem's off (REG_70 and REG_58 to 0).
#[test]
fn dec_23_dec_19_modem_recipes_in_the_model() {
    for (who, mode) in [(Use::Pager, chip::pager_fsk(1200).mode), (Use::Same, chip::SAME_FSK.mode)] {
        let mut b = model(who, Writer::Of(who));
        let mut bk = Bk4829::new(&mut b);
        if who == Use::Pager {
            chip::pager_arm(&mut bk, 1200);
        } else {
            chip::same_arm(&mut bk);
        }
        assert!(b.0.modem() && b.0.tones() && !b.0.dtmf(), "{who:?}");
        assert_eq!(b.0.read(reg::FSK_MODE), mode | 1);
        assert_ne!(b.0.read(reg::FSK_CTRL) & 1 << 12, 0, "receiving");
        chip::own_off(&mut Bk4829::new(&mut b), Off::Fsk);
        assert!(!b.0.modem() && !b.0.tones(), "{who:?}");
        assert_eq!(b.0.foul, None);
    }
}

/// TX-46, TX-49.1: the transmit set-up leaves the generators and the modem off and REG_30 off for the keying;
/// keying leaves the mic; a keyed tone, tone transmit with transmit's generator; back to the mic, the generator
/// off. Everything written as transmit, on transmit's chip: no foul write.
#[test]
fn tx_49_1_transmit_recipes_in_the_model() {
    let mut b = model(Use::Tx, Writer::Of(Use::Tx));
    let mut bk = Bk4829::new(&mut b);
    chip::pager_arm(&mut bk, 2400); // left by a decoder (not counted: the set-up below must clear it alone)
    let mut bk = Bk4829::new(&mut b);
    chip::tx_setup(&mut bk, &SETUP);
    assert!(!b.0.tones() && !b.0.modem());
    assert_eq!(b.0.mode(), ChipMode::Off);
    let mut bk = Bk4829::new(&mut b);
    assert_eq!(chip::key_mic(&mut bk, false, &TxExpect { freq: SETUP.freq, reg3b: 0, narrow: false }), Ok(()));
    assert_eq!(b.0.mode(), ChipMode::TxMic);
    let mut bk = Bk4829::new(&mut b);
    chip::keyed_tone(&mut bk, Some(1750), None, true, false);
    assert_eq!((b.0.mode(), b.0.tones(), b.0.by(Group::Tone)), (ChipMode::TxTones, true, Writer::Of(Use::Tx)));
    let mut bk = Bk4829::new(&mut b);
    chip::keyed_tone(&mut bk, None, None, true, false);
    assert_eq!((b.0.mode(), b.0.tones()), (ChipMode::TxMic, false));
    let mut bk = Bk4829::new(&mut b);
    chip::tones_begin(&mut bk, false);
    bk.tone_tx(1000);
    assert!(b.0.tones());
    let mut bk = Bk4829::new(&mut b);
    chip::tones_end(&mut bk);
    assert!(!b.0.tones());
    Bk4829::new(&mut b).tx_off();
    assert_eq!(b.0.mode(), ChipMode::Off);
    assert_eq!(b.0.foul, None);
}

/// SND-11.1: a beep's part on a chip writes REG_47 alone: the mode, the tone register and the modem stay.
#[test]
fn snd_11_1_beep_mute_writes_the_audio_route_alone() {
    let mut b = model(Use::Pager, Writer::Of(Use::Pager));
    chip::pager_arm(&mut Bk4829::new(&mut b), 1200);
    b.0.writer = Writer::Rx;
    Bk4829::new(&mut b).rx_on();
    let before = b.0.r;
    let writes = b.0.writes;
    b.0.writer = Writer::Rx;
    chip::beep_mute(&mut Bk4829::new(&mut b));
    assert_eq!(b.0.writes, writes + 1);
    for r in 0..128 {
        if r != reg::AF_OUT as usize {
            assert_eq!(before[r], b.0.r[r], "REG_{r:02X}");
        }
    }
    assert_eq!(b.0.foul, None);
}

/// TX-49.3: the model catches the old order: a decoder's off written on a chip another decoder holds.
#[test]
fn tx_49_3_model_catches_another_users_off() {
    let mut b = model(Use::Pager, Writer::Of(Use::Pager));
    chip::pager_arm(&mut Bk4829::new(&mut b), 1200);
    b.0.writer = Writer::Of(Use::Dtmf);
    Bk4829::new(&mut b).dtmf_rx(false);
    assert_eq!(b.0.foul.map(|f| (f.reg, f.by)), Some((reg::DTMF, Writer::Of(Use::Dtmf))));
}

// ----- named regressions, on the simulator -----

fn ok(s: &mut Sim, evs: &[Ev]) {
    for &e in evs {
        if let Err(b) = s.step(e) {
            panic!("{e:?}: {b:?}");
        }
    }
}

fn home(slot: u8, wx: bool) -> [Ev; 1] {
    [Ev::Tune { chip: 0, slot: Some(slot), wx, kind: 0 }]
}

fn tuned_both() -> Sim {
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Tune { chip: 0, slot: Some(0), wx: false, kind: 0 }, Ev::Tune { chip: 1, slot: Some(1), wx: false, kind: 0 }]);
    s.settle().unwrap();
    s
}

/// TX-49 (bench, Oct 27): DTMF detection on (0 4 3, the default) on the keyed chip: off before the key-up, so
/// neither 1000 nor 3300 Hz goes out; set up again after the unkey.
#[test]
fn tx_49_dtmf_tones_under_the_voice() {
    let mut s = tuned_both();
    assert_eq!(s.decoder_on(0), Some(Use::Dtmf));
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 0)]);
    let r = s.regs(0);
    assert!(!r.dtmf() && !r.tones() && r.transmitting());
    ok(&mut s, &[Ev::Tone(Tone::Burst), Ev::Tone(Tone::Mic), Ev::Tone(Tone::EndTone), Ev::Unkey]);
    s.settle().unwrap();
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Dtmf), Some(Use::Dtmf)));
}

/// TX-49.1 (daily use, Nov 28): the pager's tone 2 on the keyed chip goes off at the key-up; a page after the
/// PTT key-up is heard (the modem set up again the tick after the unkey).
#[test]
fn tx_49_1_pager_tone_and_a_page_after_ptt() {
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Pager(1200)]);
    ok(&mut s, &home(C, false));
    s.settle().unwrap();
    assert_eq!(s.decoder_on(0), Some(Use::Pager));
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 0)]);
    assert!(!s.regs(0).tones() && !s.regs(0).modem());
    ok(&mut s, &[Ev::Unkey, Ev::Tick, Ev::Tick]);
    assert_eq!(s.decoder_on(0), Some(Use::Pager), "the tick after the unkey's retune");
}

/// TX-49.1: SAME's modem likewise, with a beacon key-up.
#[test]
fn tx_49_1_same_after_a_beacon() {
    let mut s = Sim::new();
    ok(&mut s, &home(0, true));
    s.settle().unwrap();
    assert_eq!(s.decoder_on(0), Some(Use::Same));
    ok(&mut s, &[Ev::KeyUp(Key::Beacon, 0)]);
    assert!(!s.regs(0).modem() && !s.regs(0).tones());
    ok(&mut s, &[Ev::Unkey, Ev::Tick, Ev::Tick]);
    assert_eq!(s.decoder_on(0), Some(Use::Same));
}

/// #337: a crossband pass on a chip with DTMF detection: off for the pass, set up again after the repeater.
#[test]
fn xb_337_crossband_pass() {
    let mut s = tuned_both();
    ok(&mut s, &[Ev::Mode(Some(Excl::Crossband)), Ev::Tick, Ev::KeyUp(Key::Crossband, 1)]);
    assert!(!s.regs(1).dtmf() && !s.regs(1).tones());
    ok(&mut s, &[Ev::Tone(Tone::EndTone), Ev::Unkey, Ev::Tick, Ev::KeyUp(Key::Crossband, 0), Ev::Unkey, Ev::Mode(None)]);
    s.settle().unwrap();
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Dtmf), Some(Use::Dtmf)), "DTMF decode after a crossband pass");
}

/// #337: the pager parked for the repeater (DEC-23.1) and set up again after it.
#[test]
fn xb_337_pager_after_the_repeater() {
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Pager(2400)]);
    ok(&mut s, &home(C, false));
    s.settle().unwrap();
    ok(&mut s, &[Ev::Mode(Some(Excl::Crossband)), Ev::Tick]);
    assert!(!s.regs(0).modem(), "parked");
    ok(&mut s, &[Ev::KeyUp(Key::Crossband, 0), Ev::Unkey, Ev::Mode(None), Ev::Tick, Ev::Tick]);
    assert_eq!(s.decoder_on(0), Some(Use::Pager));
}

/// SAT-1, SAT-25 (decision 503): the pass list tunes no downlink and hears nothing: from home with monitor latched
/// (SAT-25's open downlink), and back from a pass page whose downlink was heard, no route open and the amp off.
#[test]
fn sat_list_hears_nothing() {
    let mut s = Sim::new();
    ok(&mut s, &home(0, false));
    s.settle().unwrap();
    ok(&mut s, &[Ev::Monitor(true), Ev::Tick, Ev::Mode(Some(Excl::SatList)), Ev::Tick, Ev::Tick]);
    let quiet = |s: &Sim| !s.speaker && s.amp == [false; 2] && !s.regs(0).route_open() && !s.regs(1).route_open();
    assert!(quiet(&s), "{}", s.state());
    ok(&mut s, &[Ev::Mode(Some(Excl::Satellite)), Ev::Signal { slot: AWAY, open: true, toned: true }, Ev::Tick, Ev::Tick]);
    assert!(s.speaker, "the pass's downlink heard: {}", s.state());
    ok(&mut s, &[Ev::Mode(Some(Excl::SatList)), Ev::Tick]);
    assert!(quiet(&s), "back on the list: {}", s.state());
}

/// TX-49.2: a satellite key-up takes SAME's chip too (before, only DTMF detection was turned off there, and SAME
/// thought itself set up after it).
#[test]
fn tx_49_2_satellite_key_up_takes_same() {
    let mut s = Sim::new();
    ok(&mut s, &home(0, true));
    s.settle().unwrap();
    ok(&mut s, &[Ev::Mode(Some(Excl::Satellite)), Ev::Tick, Ev::KeyUp(Key::Satellite, 0)]);
    assert!(!s.regs(0).modem());
    ok(&mut s, &[Ev::Unkey, Ev::Mode(None), Ev::Tick, Ev::Tick]);
    assert_eq!(s.decoder_on(0), Some(Use::Same));
}

/// TX-49.3: turning Pager mode on with DTMF detection on its chip: DTMF detection lets go (its own off), then the
/// pager sets up; DTMF's off never lands on the pager's set-up (before, the same tick armed the pager and then
/// wrote REG_70 = 0 under it).
#[test]
fn tx_49_3_dtmf_off_never_wipes_the_pager() {
    let mut s = Sim::new();
    ok(&mut s, &home(C, false));
    s.settle().unwrap();
    assert_eq!(s.decoder_on(0), Some(Use::Dtmf));
    ok(&mut s, &[Ev::Pager(1200), Ev::Tick]);
    ok(&mut s, &[Ev::Tick]);
    assert_eq!(s.decoder_on(0), Some(Use::Pager));
    assert_eq!(s.regs(0).read(reg::TONE), 1 << 7 | 0x2C, "the pager's tone 2 as it set it");
    assert!(!s.regs(0).dtmf());
}

/// DEC-6: DTMF detection stands aside on SAME's chip; SAME gets it the tick after.
#[test]
fn dec_6_dtmf_gives_same_its_chip() {
    let mut s = tuned_both();
    ok(&mut s, &[Ev::Tune { chip: 0, slot: Some(0), wx: true, kind: 0 }, Ev::Tick, Ev::Tick, Ev::Tick]);
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Same), Some(Use::Dtmf)));
}

/// DEC-19: after each burst SAME sets its modem up again on the next tick (listening for the next burst).
#[test]
fn dec_19_same_listens_again_after_a_burst() {
    let mut s = Sim::new();
    ok(&mut s, &home(0, true));
    s.settle().unwrap();
    let w = s.regs(0).writes;
    ok(&mut s, &[Ev::Tick]);
    assert_eq!(s.regs(0).writes, w, "set up: nothing written");
    ok(&mut s, &[Ev::SameBurst, Ev::Tick]);
    assert!(s.regs(0).writes > w + 5, "same_arm again");
    assert_eq!(s.decoder_on(0), Some(Use::Same));
}

/// SND-11.1: a beep with the pager, SAME and DTMF detection set up changes no chip's mode, tone register or modem,
/// and the next tick finds them all still set up: nothing to set up again (the beep that would have left the
/// pager deaf, had it played on the chip).
#[test]
fn snd_11_1_beep_leaves_the_decoders() {
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Pager(1200), Ev::Tune { chip: 0, slot: Some(C), wx: false, kind: 0 }, Ev::Tune { chip: 1, slot: Some(1), wx: true, kind: 0 }]);
    s.settle().unwrap();
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Pager), Some(Use::Same)));
    let before = [s.regs(0).clone(), s.regs(1).clone()];
    ok(&mut s, &[Ev::Beep(false)]);
    for n in 0..2u8 {
        let (a, b) = (&before[n as usize], s.regs(n));
        for r in [reg::POWER, reg::TONE, reg::FSK_MODE, reg::FSK_CTRL, reg::DTMF] {
            assert_eq!(a.read(r), b.read(r), "chip {n} REG_{r:02X}");
        }
    }
    let owners = s.own;
    ok(&mut s, &[Ev::Tick]);
    assert_eq!(s.own, owners, "nobody set up again");
    let mut s = tuned_both();
    ok(&mut s, &[Ev::Beep(false)]);
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Dtmf), Some(Use::Dtmf)));
}

/// SND-11: never while keyed: a beep then writes nothing.
#[test]
fn snd_11_no_beep_while_keyed() {
    let mut s = tuned_both();
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 0)]);
    let w = [s.regs(0).writes, s.regs(1).writes];
    ok(&mut s, &[Ev::Beep(false)]);
    assert_eq!(w, [s.regs(0).writes, s.regs(1).writes]);
}

/// PWR-4, TX-49.4: Battery Save: the kept APRS slot's pager stays set up through the sleep; DTMF detection on the
/// other chip sets up again on waking.
#[test]
fn tx_49_4_battery_save() {
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Pager(1200), Ev::Tune { chip: 0, slot: Some(C), wx: false, kind: 0 }, Ev::Tune { chip: 1, slot: Some(1), wx: false, kind: 0 }, Ev::Aprs(false)]);
    s.settle().unwrap();
    // DTMF is off with Pager mode on (DEC-6.3); turn Pager mode off for the DTMF half after
    ok(&mut s, &[Ev::Sleep, Ev::Tick, Ev::Tick]);
    assert_eq!(s.decoder_on(0), Some(Use::Pager), "kept");
    assert!(s.regs(1).mode() == ChipMode::Off);
    ok(&mut s, &[Ev::Wake, Ev::Pager(0), Ev::Tick, Ev::Tick]);
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Dtmf), Some(Use::Dtmf)));
}

/// TERM-43, TX-49.4: the bench's FSK test takes the active slot's chip from DTMF detection; DTMF and SAME set up
/// again once it stops.
#[test]
fn term_43_bench_test_and_back() {
    let mut s = tuned_both();
    ok(&mut s, &[Ev::Tune { chip: 1, slot: Some(1), wx: true, kind: 0 }]);
    s.settle().unwrap();
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Dtmf), Some(Use::Same)));
    ok(&mut s, &[Ev::Active(0), Ev::FskRx(true), Ev::Tick]);
    assert_eq!(s.decoder_on(0), Some(Use::FskBench));
    ok(&mut s, &[Ev::FskRx(false)]);
    s.settle().unwrap();
    assert_eq!((s.decoder_on(0), s.decoder_on(1)), (Some(Use::Dtmf), Some(Use::Same)));
}

/// TERM-43 `fsk tx`: the frames go out under transmit's claim and the modem is off at the unkey, cut or done.
#[test]
fn term_43_fsk_tx_under_transmit() {
    for done in [false, true] {
        let mut s = tuned_both();
        ok(&mut s, &[Ev::FskTx, Ev::KeyUp(Key::Ptt, 0)]);
        assert!(s.regs(0).modem());
        assert_eq!(s.regs(0).by(Group::Modem), Writer::Of(Use::Tx));
        if done {
            ok(&mut s, &[Ev::Tone(Tone::FskFrame)]);
        }
        ok(&mut s, &[Ev::Unkey]);
        assert!(!s.regs(0).modem());
    }
}

/// TERM-45: `synthfsk` writes REG_70 only on transmit's own chip, and puts it back.
#[test]
fn term_45_synthfsk_on_transmits_chip() {
    let mut s = tuned_both();
    ok(&mut s, &[Ev::KeyUp(Key::Ptt, 1), Ev::Tone(Tone::SynthFsk)]);
    assert!(!s.regs(1).tones());
}

// ----- random sequences -----

static REACHED: [AtomicU32; REACH] = [const { AtomicU32::new(0) }; REACH];

fn random_run(rng: &mut Rng, len: usize) -> Result<Sim, (usize, Ev, SimBroken, Vec<Ev>)> {
    let mut s = Sim::new();
    let mut log = Vec::with_capacity(len);
    for i in 0..len {
        let ev = event(rng.byte(), rng.byte());
        log.push(ev);
        if let Err(b) = s.step(ev) {
            return Err((i, ev, b, log));
        }
    }
    Ok(s)
}

/// TX-49.2 to TX-49.5, SND-11.1, SQL-18.10 (no REG_30 = 0 on a receive retune of a chip whose audio is open):
/// thousands of random event sequences (key-ups of every kind, keyed tones, unkeys,
/// beeps, retunes, the decoders on and off, Battery Save, the exclusive modes, the bench test), every invariant
/// after every event, and each decoder set up within a tick of its chip coming free.
#[test]
fn tx_49_random_sequences() {
    let scale = std::env::var("FERRITE_FUZZ_SCALE").ok().and_then(|s| s.parse().ok()).unwrap_or(1usize);
    let runs = 20_000 * scale;
    for seed in 0..runs as u64 {
        let mut rng = Rng::new(0x0492_0000 + seed);
        match random_run(&mut rng, 300) {
            Ok(s) => {
                for (i, c) in s.reached.iter().enumerate() {
                    REACHED[i].fetch_add(*c, Relaxed);
                }
            }
            Err((i, ev, b, log)) => panic!("seed {seed}, step {i}: {ev:?} broke {b:?}\nevents: {:?}", &log[log.len().saturating_sub(40)..]),
        }
    }
    // every part was reached, many times
    for r in [
        Reach::DtmfSetUp,
        Reach::PagerSetUp,
        Reach::SameSetUp,
        Reach::FskSetUp,
        Reach::TxTookDtmf,
        Reach::TxTookPager,
        Reach::TxTookSame,
        Reach::TxTookFsk,
        Reach::BenchTookDecoder,
        Reach::DecoderWaited,
        Reach::ReleasedAsleep,
        Reach::BeepPlayed,
        Reach::KeyedTone,
        Reach::DeafChecked,
        Reach::OpenChanged,
        Reach::Heard,
    ] {
        let n = REACHED[r as usize].load(Relaxed);
        assert!(n >= 20, "{r:?} reached only {n} times");
    }
}

/// The table alone, on long random runs: after any mix of claims and releases each user's set-up comes back once
/// nothing outranks it (no user left out for good).
#[test]
fn tx_49_4_nobody_left_out() {
    let mut rng = Rng::new(492);
    for _ in 0..2000 {
        let mut o = Owners::new();
        for _ in 0..rng.range(1, 40) {
            let n = rng.below(2) as u8;
            let u = *rng.pick(&chipown::USES);
            match rng.below(4) {
                0 => {
                    o.claim(n, u);
                }
                1 => {
                    o.release(n, u, rng.one_in(2));
                }
                2 => {
                    o.take_tx(n);
                }
                _ => {
                    o.release_tx();
                }
            }
        }
        // the key-up ends, the bench stops, the other decoders let go: then any decoder gets each chip
        o.release_tx();
        for n in 0..2u8 {
            // FT8 holds a chip only while its screen is open, then lets go, like the bench's test.
            for u in [Use::FskBench, Use::Dtmf, Use::Pager, Use::Same, Use::Ft8] {
                o.release(n, u, true);
            }
            for d in [Use::Dtmf, Use::Pager, Use::Same] {
                let mut p = o;
                assert!(matches!(p.claim(n, d), chipown::Claim::SetUp(None)), "{d:?} on {n}");
            }
        }
    }
}

// ----- the fuzz target, deterministic -----

/// `fuzz/fuzz_targets/chip_owner.rs`'s body on seeded inputs: random bytes, then mutated runs of the named tests'
/// sequences.
#[test]
fn fuzz_chip_owner() {
    let seeds: Vec<Vec<u8>> = vec![
        vec![8, 0, 0, 0, 0, 0, 15, 0, 17, 0, 19, 0, 0, 0, 0, 0],
        vec![13, 1, 8, 4, 0, 0, 0, 0, 15, 0, 19, 0, 0, 0],
        vec![8, 8, 0, 0, 24, 3, 0, 0, 15, 4, 19, 0, 24, 0, 0, 0, 0, 0],
        vec![8, 0, 8, 3, 0, 0, 29, 0, 25, 1, 0, 0, 21, 0, 25, 0, 0, 0],
        vec![13, 1, 8, 4, 8, 3, 22, 0, 0, 0, 0, 0, 23, 0, 0, 0],
    ];
    Fuzz::new("chip_owner", 0x0492, 3000).run(
        |r| {
            if r.one_in(2) {
                let n = r.len(600);
                r.bytes(n)
            } else {
                let mut v = r.pick(&seeds).clone();
                mutate(r, &mut v, 800, &seeds);
                v
            }
        },
        run_bytes,
    );
}

// ----- SQL-18.10 (decision 494): the DAC guard -----

fn rx(narrow: bool, am: bool, rx_tone: u16, data: bool) -> chip::RxSetup {
    chip::RxSetup { freq: 14_652_000, narrow, am, rx_tone, rx_tail: false, data }
}

/// SQL-18.10 (decision 494): the order of a receive tune, every case: light when only the frequency moved, receive
/// kept on for a set-up change with the audio open (also with `tuned` reset, the light retune not allowed), the
/// full order otherwise.
#[test]
fn sql_18_10_rx_order() {
    use chip::RxOrder::*;
    let (fm, am, dcs, data) = (rx(false, false, 0, false), rx(false, true, 0, false), rx(false, false, 0x8000 | 23, false), rx(false, false, 0, true));
    let moved = chip::RxSetup { freq: 14_660_000, ..fm };
    for open in [false, true] {
        assert_eq!(chip::rx_order(Some(true), true, Some(&fm), &moved, open), Light { mute: false });
        assert_eq!(chip::rx_order(Some(false), true, Some(&fm), &moved, open), Light { mute: true });
        assert_eq!(chip::rx_order(None, false, None, &fm, open), Full, "not receiving");
        assert_eq!(chip::rx_order(Some(true), false, Some(&fm), &moved, open), Full, "asleep");
        for next in [am, dcs, data] {
            let want = if open { Changed } else { Full };
            assert_eq!(chip::rx_order(Some(false), true, Some(&fm), &next, open), want, "{next:?} open {open}");
            assert_eq!(chip::rx_order(None, true, Some(&fm), &next, open), want, "reset tuned, {next:?} open {open}");
        }
    }
    assert!(chip::audio_open(true, false, false) && chip::audio_open(false, true, false) && chip::audio_open(false, false, true));
    assert!(!chip::audio_open(false, false, false));
}

/// SQL-18.10, BCR-23.2 (decision 494): the click. A chip whose audio is open (its route open; the speaker on; a
/// broadcast beside it) retuned to a slot set up otherwise (AM against FM, a DCS tone, the APRS data set-up, NFM)
/// keeps receive on: no REG_30 = 0. With the audio closed the full order, as before (REG_30 through 0).
#[test]
fn sql_18_10_open_chip_retuned_to_a_slot_set_up_otherwise_doesnt_click() {
    for how in 0..4 {
        for kind in [1u8, 2, 4] {
            let mut s = Sim::new();
            ok(&mut s, &[Ev::Tune { chip: 0, slot: Some(0), wx: false, kind: 0 }]);
            s.settle().unwrap();
            match how {
                0 => ok(&mut s, &[Ev::Signal { slot: 0, open: true, toned: true }, Ev::Tick]), // heard: its route open
                1 => ok(&mut s, &[Ev::Signal { slot: 2, open: true, toned: true }, Ev::Tune { chip: 1, slot: Some(2), wx: false, kind: 0 }, Ev::Tick]), // C heard on chip 1: the speaker on
                2 => ok(&mut s, &[Ev::Bcast(true), Ev::Tick]),
                _ => {} // closed
            }
            let offs = s.regs(0).dac_offs;
            ok(&mut s, &[Ev::Tune { chip: 0, slot: Some(1), wx: false, kind }, Ev::Tick]);
            assert_eq!(s.regs(0).mode(), ChipMode::Rx);
            if how < 3 {
                assert_eq!(s.regs(0).dac_offs, offs, "audio open ({how}), kind {kind}: no REG_30 = 0");
            } else {
                assert_eq!(s.regs(0).dac_offs, offs + 1, "audio closed, kind {kind}: the full order");
            }
        }
    }
    // the APRS data set-up: slot C held by APRS mode, a turn from FM voice to C's data set-up with audio open
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Tune { chip: 0, slot: Some(0), wx: false, kind: 0 }, Ev::Aprs(true)]);
    s.settle().unwrap();
    ok(&mut s, &[Ev::Signal { slot: 0, open: true, toned: true }, Ev::Tick]);
    let offs = s.regs(0).dac_offs;
    ok(&mut s, &[Ev::Tune { chip: 0, slot: Some(C), wx: false, kind: 0 }, Ev::Signal { slot: C, open: true, toned: true }, Ev::Tick]);
    assert_eq!(s.regs(0).dac_offs, offs);
    assert_eq!(s.regs(0).read(reg::AF_FILTERS), chip::DATA_RX_AF);
}

/// SQL-18.10 (decision 494): the APRS slot's chip, kept receiving through a key-up on the other chip, retuned after
/// the unkey (which resets `tuned`) with the speaker on: receive kept on, no click.
#[test]
fn sql_18_10_kept_chip_after_the_other_chips_key_up() {
    let mut s = Sim::new();
    ok(&mut s, &[Ev::Aprs(true), Ev::Tune { chip: 0, slot: Some(C), wx: false, kind: 0 }, Ev::Tune { chip: 1, slot: Some(1), wx: false, kind: 0 }]);
    s.settle().unwrap();
    ok(&mut s, &[Ev::Signal { slot: C, open: true, toned: true }, Ev::Tick, Ev::KeyUp(Key::Ptt, 1)]);
    assert_eq!(s.regs(0).mode(), ChipMode::Rx, "kept");
    let offs = s.regs(0).dac_offs;
    ok(&mut s, &[Ev::Unkey, Ev::Tick]);
    assert_eq!(s.regs(0).dac_offs, offs);
}

/// A recording bus of REG_30's writes alone.
struct R30(Vec<u16>, [u16; 128]);

impl Default for R30 {
    fn default() -> Self {
        R30(Vec::new(), [0; 128])
    }
}

impl bk4829::Bus for R30 {
    fn write(&mut self, r: u8, v: u16) {
        if r == reg::POWER {
            self.0.push(v);
        }
        self.1[r as usize & 0x7F] = v;
    }
    fn read(&mut self, r: u8) -> u16 {
        self.1[r as usize & 0x7F]
    }
}

/// TX-46, decision 494: transmit is out of the DAC guard and keeps its REG_30 steps exactly: the set-up's 0, the
/// keying's wide step 0x0200 (0 narrow) then 0xC1FE, a tone through the step to 0xC3FA and back to 0xC1FE, the end
/// tone's lead-in to 0xC3FA, the unkey's 0.
#[test]
fn tx_46_key_up_and_unkey_reg30_unchanged() {
    for narrow in [false, true] {
        let step = if narrow { 0 } else { 0x0200 };
        let mut b = R30::default();
        let mut bk = Bk4829::new(&mut b);
        chip::tx_setup(&mut bk, &TxSetup { narrow, ..SETUP });
        let reg3b = bk.read(0x3B);
        assert_eq!(chip::key_mic(&mut bk, false, &TxExpect { freq: SETUP.freq, reg3b, narrow }), Ok(()));
        chip::keyed_tone(&mut bk, Some(1750), None, true, narrow);
        chip::keyed_tone(&mut bk, None, None, true, narrow);
        chip::tones_begin(&mut bk, narrow);
        chip::tones_end(&mut bk);
        bk.tx_off();
        assert_eq!(b.0, [0, step, 0xC1FE, step, 0xC3FA, step, 0xC1FE, step, 0xC3FA, 0], "narrow {narrow}");
    }
}

