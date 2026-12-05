//! The chip owner simulator (TX-49.2 to TX-49.5, decision 492): the Radio task's use of its two BK4829s, step for
//! step as `firmware/src/tasks/radio/` does it (the receive path's tunes and sleeps, SAME, the pager, DTMF
//! detection, the key-ups of PTT, a beacon, a crossband pass and a satellite uplink, the keyed tones, the unkeys,
//! local beeps, Battery Save, the exclusive modes, the bench's FSK test), with the same owner table
//! ([`ferrite_core::chipown`]) and the real chip recipes ([`crate::chip`]) writing into the register model
//! ([`ferrite_core::chipown::Regs`]). After every event [`Sim::check`] says whether the invariants hold.
//!
//! Audio out too (decision 494; SND, SQL, WATCH-3, BCR-24): the home audio decision is the firmware's own
//! ([`ferrite_core::audioout`]), the key-ups and unkeys run the real sequencer and path plans
//! ([`ferrite_core::txseq`], [`ferrite_core::path`]) through [`crate::run`] on this model's pins, the broadcast's turn
//! is [`ferrite_core::watch::BcastTurn`]. After every home tick the audio-out invariants hold: the slot heard has its
//! chip receiving (REG_30 receive, the DAC on, REG_48 at stock's level), its REG_47 route open and the speaker amp on;
//! nothing heard, every route muted but a decoder's and the amp on only for the broadcast.
//!
//! What it leaves out: the frames' contents (a decoder's reads), the watch engine's choices (the hop's tune and the
//! audio slot are inputs here: [`Ev::Tune`], [`Ev::Signal`]; `watch`'s own property tests cover the engine), the
//! SI4732 (the broadcast is a flag), timing (10 ms a tick). Each step here names the firmware function it stands for;
//! keep the two in step. [`Sim::record`] logs every register write, pin, wait and speaker change in order, for the
//! write-sequence goldens (`tests/chipaudio/`).

extern crate std;

use crate::chip::{self, RxSetup, TxExpect, TxSetup};
use crate::run::{run, Hw, Pin};
use bk4829::{Bk4829, Bus, Fsk};
use core::cell::RefCell;
use ferrite_core::audioout;
use ferrite_core::chipown::{self, Act, Broken, Owners, Regs, Use, Writer};
use ferrite_core::path::{Cause, Path, Rx, Sel, Steps};
use ferrite_core::txseq::{self, Kind, Req, TxSeq};
use std::format;
use std::string::String;
use std::vec::Vec;

std::thread_local! {
    static LOG: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

fn log(line: impl FnOnce() -> String) {
    LOG.with(|l| {
        if let Some(v) = l.borrow_mut().as_mut() {
            v.push(line());
        }
    });
}

/// The register model as a BK4829 bus (chip `.1`): every write into the model, and into the log when recording;
/// through the firmware's register shadow (`shadow.rs`, PWR-26.16: REG_47 written only when it changes, a soft
/// reset forgets it), `.2`.
#[derive(Clone, Debug, Default)]
pub struct ModelBus(pub Regs, pub u8, pub Option<u16>);

impl Bus for ModelBus {
    fn write(&mut self, reg: u8, value: u16) {
        if reg == bk4829::reg::ID {
            self.2 = None;
        } else if reg == bk4829::reg::AF_OUT {
            if self.2 == Some(value) {
                return;
            }
            self.2 = Some(value);
        }
        self.0.write(reg, value);
        log(|| format!("bk{} {:02X}={:04X}", self.1, reg, value));
    }
    fn read(&mut self, reg: u8) -> u16 {
        self.0.read(reg)
    }
}

/// Stock's receive audio level, REG_48 (`bk4829::AF_GAIN_RX`, decision 102).
pub const AF_GAIN_RX: u16 = bk4829::AF_GAIN_RX;
/// The alert tone (`ferrite_app::ALERT_HZ`): it sounds over audio (SND-13).
pub const ALERT_HZ: u16 = 1050;
/// A tick, ms.
const TICK: u32 = 10;

/// Home slots; slot C (2) is the one APRS mode and Pager mode hold.
pub const SLOTS: u8 = 3;
pub const C: u8 = 2;
/// The slot an exclusive mode's or a key-up's tune stands for (not a home slot).
pub const AWAY: u8 = 9;

/// A key-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Ptt,
    Beacon,
    Crossband,
    Satellite,
}

/// An exclusive mode (MODE-*): its own tick instead of home's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Excl {
    Hf,
    Satellite,
    /// Satellite mode's pass list (`SAT_IDLE`): both chips taken, nothing tuned, nothing heard (SAT-1, decision 503).
    SatList,
    Crossband,
    Scope,
    Acars,
    Counter,
    ToneSearch,
}

impl Excl {
    /// The chip the mode listens with, and whether its audio is heard at all (the counter and tone search keep it
    /// muted: `counter.rs`).
    fn listens(self) -> (u8, bool) {
        match self {
            Excl::Hf => (1, true),
            Excl::Counter | Excl::ToneSearch | Excl::SatList => (0, false),
            _ => (0, true),
        }
    }
}

/// A keyed tone (TONE-*, DTMF-*, TERM-43, TERM-45).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Burst,
    Dtmf,
    Mic,
    EndTone,
    SynthFsk,
    FskFrame,
}

/// What happens to the radio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    /// The Radio task's tick.
    Tick,
    /// The watch hop or the user moves chip `chip` to a home slot (a new frequency, a weather channel or not, set
    /// up as `kind` says: bit 0 narrow, bit 1 AM, bit 2 a CTCSS tone), or sleeps it.
    Tune { chip: u8, slot: Option<u8>, wx: bool, kind: u8 },
    /// A slot's squelch open (a carrier) or closed, and its tone matched (CTCSS/DCS, or none set) or not: what the
    /// watch reads for it. Slot `AWAY` stands for an exclusive mode's own receiver (the downlink, the strip, ACARS).
    Signal { slot: u8, open: bool, toned: bool },
    /// SIDE1's monitor latched on the active slot, or let go (SQL-9).
    Monitor(bool),
    /// Quick mute (HOME-15) and off (HOME-15.1) of a slot.
    Mute { slot: u8, on: bool },
    Off { slot: u8, on: bool },
    /// The volume knob: analog, after the chips (BCR-7): no chip write.
    Volume(u8),
    /// The FM broadcast beside the chips (BCR-23.1) or not.
    Bcast(bool),
    /// An exclusive mode's own retune (a Doppler step, the strip, the repeater's side): the same mode, a new
    /// frequency.
    ModeStep,
    Dtmf(bool),
    Same(bool),
    /// Pager mode's speed (0: off).
    Pager(u16),
    /// APRS mode (holds slot C).
    Aprs(bool),
    KeyUp(Key, u8),
    Tone(Tone),
    Unkey,
    /// A local beep (SND-11): a key beep, or the alert tone (`true`), which sounds over audio (SND-13).
    Beep(bool),
    Sleep,
    Wake,
    Mode(Option<Excl>),
    /// TERM-43 `fsk rx` on the active slot, or `fsk off`.
    FskRx(bool),
    /// TERM-43 `fsk tx`: armed for the next PTT.
    FskTx,
    /// SAME's burst ended (listening again).
    SameBurst,
    /// The pager's transmission ended inside a frame (the modem off and on again).
    PagerOver,
    /// The active slot.
    Active(u8),
}

/// A broken invariant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimBroken {
    Check(Broken),
    /// TX-49.4: a decoder wanted on a tuned chip nobody else held wasn't set up by the end of the tick.
    Deaf { who: Use, chip: u8 },
    /// SQL-18.10 (decision 494): the model's click: see `chipown::Broken::Click` (reported through `Check`).
    /// SND-11.1: a beep changed a chip's register other than REG_47.
    BeepWrote { chip: u8, reg: u8 },
    /// DEC-6: DTMF detection kept the chip SAME wants past the tick (its interrupt flags are SAME's).
    DtmfOnSame { chip: u8 },
    /// The audio out isn't as the rules say after a tick: `what` names the check (WATCH-3, SQL-9, HOME-15, BCR-24,
    /// SND-11, decision 102).
    Audio { what: &'static str, chip: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FskRun {
    tx: bool,
    spent: bool,
    sent: bool,
    chip: Option<u8>,
}

/// What a chip is tuned to: a slot and a frequency (a counter: each tune a new one), a weather channel or not.
type Tuned = Option<(u8, u16, bool)>;

/// The radio.
#[derive(Clone, Debug)]
pub struct Sim {
    pub own: Owners,
    pub chips: [ModelBus; 2],
    /// What the hop wants on each chip at home, and what each is tuned to.
    target: [Tuned; 2],
    tuned: [Tuned; 2],
    /// Each target's set-up kind (`Ev::Tune`), and each chip's last receive set-up (`rx_set`; None after a sleep or
    /// a key-up).
    kind: [u8; 2],
    rx_set: [Option<RxSetup>; 2],
    /// Each chip's REG_37 supplies on (`woke`): a wake writes them only when off (PWR-21).
    woke: [bool; 2],
    /// The speaker as `speaker()` last set it (`SPEAKER_ON`), the amp pins (PB8, PE4), the path's mute (`Hw::muted`).
    pub speaker: bool,
    pub amp: [bool; 2],
    pub path_muted: bool,
    pub bcast: bool,
    bturn: ferrite_core::watch::BcastTurn,
    si_heard: bool,
    /// Per slot (home slots, then an exclusive mode's own at `AWAY`): squelch open, tone matched.
    open: [bool; 10],
    toned: [bool; 10],
    pub monitor: u8,
    pub user_mute: u8,
    pub user_off: u8,
    /// The last home tick's decision (for the tests).
    pub heard: audioout::Out,
    path: Path,
    seq: TxSeq,
    now: u32,
    excl_freq: u16,
    freq: u16,
    pub dtmf_on: bool,
    pub same_on: bool,
    pub pager_baud: u16,
    pager_set: u16,
    pub aprs: bool,
    pub keyed: Option<(u8, Key)>,
    pub excl: Option<Excl>,
    pub asleep: bool,
    pub active: u8,
    fsk: Option<FskRun>,
    /// SAME's chip as its last tick found it (DTMF detection stands aside there).
    same_chip: Option<u8>,
    /// Counts of what the runs reached, for the tests' coverage checks ([`Reach`]).
    pub reached: [u32; REACH],
}

/// What [`Sim::reached`] counts.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum Reach {
    DtmfSetUp,
    PagerSetUp,
    SameSetUp,
    FskSetUp,
    TxTookDtmf,
    TxTookPager,
    TxTookSame,
    TxTookFsk,
    BenchTookDecoder,
    DecoderWaited,
    ReleasedAsleep,
    BeepPlayed,
    KeyedTone,
    DeafChecked,
    /// A receive retune of a chip whose audio was open, to a slot set up otherwise (SQL-18.10).
    OpenChanged,
    /// A home tick with a slot heard.
    Heard,
}
pub const REACH: usize = 16;

impl Default for Sim {
    fn default() -> Self {
        Self::new()
    }
}

impl Sim {
    pub fn new() -> Self {
        let mut s = Sim {
            own: Owners::new(),
            chips: [ModelBus(Regs::new(), 0, None), ModelBus(Regs::new(), 1, None)],
            target: [None; 2],
            tuned: [None; 2],
            kind: [0; 2],
            rx_set: [None; 2],
            woke: [false; 2],
            speaker: false,
            amp: [false; 2],
            path_muted: false,
            bcast: false,
            bturn: ferrite_core::watch::BcastTurn::new(),
            si_heard: false,
            open: [false; 10],
            toned: [true; 10],
            monitor: 0,
            user_mute: 0,
            user_off: 0,
            heard: audioout::Out::default(),
            path: Path::new(),
            seq: TxSeq::new(),
            now: 0,
            excl_freq: 0,
            freq: 0,
            dtmf_on: true, // 0 4 3's default
            same_on: true,
            pager_baud: 0,
            pager_set: 0,
            aprs: false,
            keyed: None,
            excl: None,
            asleep: false,
            active: 0,
            fsk: None,
            same_chip: None,
            reached: [0; REACH],
        };
        // power-on: both chips off (`Radio::new` sleeps them until the engines give them a slot); the path's safe
        // state, then receive on VHF
        for n in 0..2u8 {
            chip::sleep_begin(&mut s.bk(n, Writer::Rx));
        }
        let mut st = Steps::default();
        s.path.safe(0, &mut st);
        let _ = s.path.rx(Rx::Bk(Sel::VhfRx), Cause::ActiveSlot, 0, &mut st);
        s.plan(&st, None);
        s
    }

    /// Start (or stop) logging every write, pin, wait and speaker change; [`Sim::take_log`] hands it over.
    pub fn record(&self, on: bool) {
        LOG.with(|l| *l.borrow_mut() = on.then(Vec::new));
    }

    pub fn take_log(&self) -> Vec<String> {
        LOG.with(|l| l.borrow_mut().take().unwrap_or_default())
    }

    /// `speaker()`: SPEAKER_ON, the shared stage (PB8) and the amp (PE4).
    fn speaker_set(&mut self, on: bool) {
        if self.speaker != on || self.amp != [on; 2] {
            log(|| format!("speaker {}", on as u8));
        }
        (self.speaker, self.amp) = (on, [on; 2]);
    }

    /// A path plan carried out by [`crate::run`] on this model (`Radio::run`); `tx`: the keyed chip.
    fn plan(&mut self, st: &Steps, tx: Option<u8>) -> bool {
        let owners = [self.own.owner(0), self.own.owner(1)];
        let mut hw = SimHw { chips: &mut self.chips, owners, amp: &mut self.amp, muted: &mut self.path_muted, tx, fault: false, si_used: false };
        block_on(run(&mut hw, st));
        !hw.fault
    }

    fn reach(&mut self, r: Reach) {
        self.reached[r as usize] += 1;
    }

    /// Chip `n` as `w` writes it, the table's owner now noted for the model's write rule.
    fn bk(&mut self, n: u8, w: Writer) -> Bk4829<&mut ModelBus> {
        let owner = self.own.owner(n);
        let b = &mut self.chips[n as usize];
        (b.0.writer, b.0.owner) = (w, owner);
        Bk4829::new(b)
    }

    /// Chip `n` as `me` writes its own off while letting go: the model takes `me` as the holder for those writes
    /// (the table says nobody by then; `Owners::release` gave the off only because `me` held it).
    fn bk_releasing(&mut self, n: u8, me: Use) -> Bk4829<&mut ModelBus> {
        let b = &mut self.chips[n as usize];
        (b.0.writer, b.0.owner) = (Writer::Of(me), me);
        Bk4829::new(b)
    }

    fn of(u: Use) -> Writer {
        Writer::Of(u)
    }

    fn awake(&self) -> [bool; 2] {
        [self.tuned[0].is_some(), self.tuned[1].is_some()]
    }

    /// The slot APRS mode or Pager mode holds (`aprs_slots`).
    fn held(&self) -> bool {
        self.aprs || self.pager_baud != 0
    }

    fn home(&self, n: u8) -> bool {
        self.tuned[n as usize].is_some_and(|(s, _, _)| s < SLOTS)
    }

    /// The firmware's `turn_off`: what a step's acts say to turn off, written as `me`.
    fn offs(&mut self, me: Use, acts: [Act; 2]) {
        for n in 0..2u8 {
            match acts[n as usize] {
                Act::Off(o) => chip::own_off(&mut self.bk_releasing(n, me), o),
                Act::SetUp(Some(o)) => chip::own_off(&mut self.bk(n, Self::of(me)), o),
                _ => {}
            }
        }
    }

    // ----- the decoders: `same_tick`, `pager_tick`, `dtmf_tick` -----

    /// SAME's chip: the first tuned to a weather channel for a home slot, alerts on.
    fn same_want(&self) -> Option<u8> {
        if !self.same_on {
            return None;
        }
        (0..2u8).find(|&n| self.tuned[n as usize].is_some_and(|(s, _, wx)| s < SLOTS && wx))
    }

    fn pager_want(&self) -> Option<u8> {
        if self.pager_baud == 0 {
            return None;
        }
        (0..2u8).find(|&n| self.tuned[n as usize].is_some_and(|(s, _, _)| s == C))
    }

    fn dtmf_want(&self) -> [bool; 2] {
        chipown::dtmf_want(self.dtmf_on, self.held(), [self.home(0), self.home(1)], self.same_chip)
    }

    fn same_tick(&mut self) {
        if self.fsk.is_some() {
            return self.fsk_tick();
        }
        let want = self.same_want();
        self.same_chip = want;
        let awake = self.awake();
        let acts = chipown::step(&mut self.own, Use::Same, mask(want), awake);
        self.offs(Use::Same, acts);
        let Some(n) = want else { return };
        match acts[n as usize] {
            Act::SetUp(_) => {
                chip::same_arm(&mut self.bk(n, Self::of(Use::Same)));
                self.reach(Reach::SameSetUp);
            }
            Act::Wait => self.reach(Reach::DecoderWaited),
            _ => {}
        }
    }

    fn pager_tick(&mut self) {
        if self.fsk.is_some() {
            return;
        }
        let want = self.pager_want();
        if let Some(n) = want.filter(|_| self.pager_baud != self.pager_set) {
            self.own.again(n, Use::Pager); // a new speed: set up again
        }
        let awake = self.awake();
        let acts = chipown::step(&mut self.own, Use::Pager, mask(want), awake);
        self.offs(Use::Pager, acts);
        let Some(n) = want else { return };
        match acts[n as usize] {
            Act::SetUp(_) => {
                self.pager_set = self.pager_baud;
                let baud = self.pager_baud;
                chip::pager_arm(&mut self.bk(n, Self::of(Use::Pager)), baud);
                self.reach(Reach::PagerSetUp);
            }
            Act::Keep => {
                let baud = self.pager_baud;
                chip::pager_clear(&mut self.bk(n, Self::of(Use::Pager)), baud);
            }
            Act::Wait => self.reach(Reach::DecoderWaited),
            _ => {}
        }
    }

    fn dtmf_tick(&mut self) {
        let want = self.dtmf_want();
        let awake = self.awake();
        let acts = chipown::step(&mut self.own, Use::Dtmf, want, awake);
        self.offs(Use::Dtmf, acts);
        for n in 0..2u8 {
            match acts[n as usize] {
                Act::SetUp(_) => {
                    self.bk(n, Self::of(Use::Dtmf)).dtmf_rx(true);
                    self.reach(Reach::DtmfSetUp);
                }
                Act::Keep => {
                    let _ = self.bk(n, Self::of(Use::Dtmf)).interrupts();
                }
                Act::Wait => self.reach(Reach::DecoderWaited),
                _ => {}
            }
        }
    }

    /// DEC-23.1: `pager_park`, each tick of an exclusive mode.
    fn pager_park(&mut self) {
        if let Some(n) = self.own.chip_of(Use::Pager) {
            let awake = self.tuned[n as usize].is_some();
            if let Some(o) = self.own.release(n, Use::Pager, awake) {
                chip::own_off(&mut self.bk_releasing(n, Use::Pager), o);
            } else {
                self.reach(Reach::ReleasedAsleep);
            }
        }
        self.own.park();
    }

    // ----- the bench's FSK test (`fskbench.rs`) -----

    fn bench_fsk() -> Fsk {
        Fsk { mode: Fsk::FSK2400, tone_word: 0x3065, tone_gain: 0x30, preamble: 4, sync: [0x30, 0xD4, 0, 0], sync4: false, crc: 0, scramble: false, rx_invert: false, len: 16 }
    }

    fn fsk_stop(&mut self) {
        let Some(run) = self.fsk.take() else { return };
        if let Some(n) = run.chip {
            if !run.tx {
                if let Some(o) = self.own.release(n, Use::FskBench, true) {
                    chip::own_off(&mut self.bk_releasing(n, Use::FskBench), o);
                }
                self.retune(n);
            } else if self.keyed.is_some_and(|k| k.0 == n) && !run.sent {
                self.fsk_tx_end(n);
            }
        }
        // SAME and the pager stood aside meanwhile, unread: set up again (`same` reset, `pager_after_fsk`)
        self.same_chip = None;
        for u in [Use::Same, Use::Pager] {
            if let Some(n) = self.own.chip_of(u) {
                self.own.again(n, u);
            }
        }
    }

    fn fsk_tick(&mut self) {
        let Some(mut run) = self.fsk.take() else { return };
        if !run.tx {
            let active = self.active;
            let want = (0..2u8).find(|&n| self.tuned[n as usize].is_some_and(|(s, _, _)| s == active));
            let awake = self.awake();
        let acts = chipown::step(&mut self.own, Use::FskBench, mask(want), awake);
            if acts.iter().any(|a| matches!(a, Act::SetUp(Some(_)))) {
                self.reach(Reach::BenchTookDecoder);
            }
            self.offs(Use::FskBench, acts);
            run.chip = want;
            if let Some(n) = want {
                if let Act::SetUp(_) = acts[n as usize] {
                    let f = Self::bench_fsk();
                    let mut bk = self.bk(n, Self::of(Use::FskBench));
                    bk.fsk_setup(&f);
                    bk.fsk_rx(&f);
                    self.reach(Reach::FskSetUp);
                }
            }
        }
        self.fsk = Some(run);
    }

    fn fsk_tx_end(&mut self, n: u8) {
        let f = Self::bench_fsk();
        let mut bk = self.bk(n, Self::of(Use::Tx));
        bk.fsk_tx_end(&f);
        bk.fsk_off();
    }

    // ----- the receive path (`tune_start`, `retune`, `apply`) -----

    fn retune(&mut self, n: u8) {
        if let Some(t) = self.tuned[n as usize].as_mut() {
            t.1 = u16::MAX; // a frequency no slot has: the next tick tunes again
        }
    }

    /// The receive set-up for chip `n` on `t` (`tune_finish`'s `RxSetup`).
    fn setup_for(&self, n: u8, t: (u8, u16, bool)) -> RxSetup {
        let kind = if t.0 < SLOTS { self.kind[n as usize] } else { 0 };
        let am = kind & 2 != 0;
        let data = t.0 == C && self.held() && !am;
        RxSetup { freq: [14_600_000, 44_600_000][n as usize & 1] + t.1 as u32 * 1250, narrow: kind & 1 != 0, am, rx_tone: if kind & 4 != 0 { 885 } else { 0 }, rx_tail: false, data }
    }

    /// `tune_start` and `tune_finish`: chip `n` to `want`, when it changes; the owner sets up again
    /// (`Owners::retuned`). Receive in the order `chip::rx_order` chooses (SQL-18.10, decision 494): the model
    /// guards the chip's REG_30 bit 9 for the retune when its audio was open at the start.
    fn tune(&mut self, n: u8, want: Tuned) {
        if self.tuned[n as usize] == want {
            return;
        }
        let old = self.tuned[n as usize];
        self.tuned[n as usize] = want;
        self.own.retuned(n);
        let Some(t) = want else {
            // a sleep, not a retune (PWR-21, BCR-23.1 beside a broadcast): unguarded; the supplies off after the
            // settle, but kept on beside the broadcast (PWR-21.6)
            self.rx_set[n as usize] = None;
            let keep = self.bcast;
            let mut bk = self.bk(n, Writer::Rx);
            chip::sleep_begin(&mut bk);
            if !keep {
                bk.ldo_sleep();
            }
            self.woke[n as usize] = keep && self.woke[n as usize];
            return;
        };
        let light = (old.is_some() && self.rx_set[n as usize].is_some()).then(|| old.map(|o| o.0) == Some(t.0));
        let setup = self.setup_for(n, t);
        let was = self.rx_set[n as usize];
        let (speaker, bcast) = (self.speaker, self.bcast);
        let open = chip::audio_open(self.chips[n as usize].0.route_open(), speaker, bcast);
        let receiving = self.rx_set[n as usize].is_some();
        let order = chip::rx_order(light, receiving, was.as_ref(), &setup, open);
        if order == chip::RxOrder::Changed {
            self.reach(Reach::OpenChanged);
        }
        self.chips[n as usize].0.guard = self.chips[n as usize].0.audio_open(speaker || bcast);
        let woke = core::mem::replace(&mut self.woke[n as usize], true);
        let mut bk = self.bk(n, Writer::Rx);
        if !woke {
            bk.wake(); // `wake_start`
        }
        chip::rx_retune(&mut bk, order, was.as_ref(), &setup, None);
        chip::rx_data(&mut bk, setup.data);
        self.chips[n as usize].0.guard = false;
        self.rx_set[n as usize] = Some(setup);
    }

    /// The APRS slot's chip (C held) stays awake through Battery Save and a key-up on the other chip (PWR-4).
    fn kept(&self, n: u8) -> bool {
        self.held() && self.tuned[n as usize].is_some_and(|(s, _, _)| s == C)
    }

    // ----- transmit (`transmit`, `xb_key`, `sat_key`, the unkeys) -----

    fn tx_req(&self, how: Key, n: u8) -> Req {
        let f = [14_652_000, 44_647_500][n as usize & 1];
        Req {
            tx: f,
            rx: f,
            kind: if how == Key::Beacon { Kind::Data } else { Kind::Voice },
            person: how != Key::Beacon,
            confirmed: false,
            am: false,
            rx_only: false,
            busy: false,
            hf_si: false,
            si_on: self.bcast,
            region: ferrite_core::txplan::Region::Us,
            extend: false,
            cal_ok: true,
            cal_window: true,
            batt_ok: true,
            power: 2,
        }
    }

    fn tx_cfg(how: Key) -> txseq::Cfg {
        txseq::Cfg { timeout_s: 125, prealert_s: 0, end_tone: how == Key::Ptt, cw_id: false, cw_each: false, tail: false }
    }

    /// `transmit`, `xb_key`, `sat_key`: the speaker off, the other chip asleep (PTT, a beacon), the chip woken and
    /// taken (TX-49.2), the transmit set-up, then the sequencer's plan (`Act::ChipTx`: keying with the read-back).
    fn key_up(&mut self, how: Key, n: u8) {
        if self.keyed.is_some() {
            return; // TX-24.2: refused, the one under way carries on
        }
        match (how, self.excl) {
            (Key::Crossband, Some(Excl::Crossband)) | (Key::Satellite, Some(Excl::Satellite)) => {}
            (Key::Ptt | Key::Beacon, None | Some(Excl::Hf | Excl::Crossband)) => {}
            _ => return,
        }
        let req = self.tx_req(how, n);
        if let Err(_why) = self.seq.check(&req, &self.path, self.now) {
            log(|| format!("refused {_why:?}"));
            return; // refused before anything is touched
        }
        if how == Key::Crossband {
            self.amp[0] = false; // decision 95: stock's TX set-up clears PB8
            log(|| String::from("pb8 0"));
        } else {
            self.speaker_set(false);
        }
        if matches!(how, Key::Ptt | Key::Beacon) && !self.kept(n ^ 1) {
            self.tune(n ^ 1, None); // decision 111: the other chip sleeps while keyed
        }
        if !core::mem::replace(&mut self.woke[n as usize], true) {
            self.bk(n, Writer::Rx).wake(); // `ldo_on`
        }
        self.tuned[n as usize] = Some((AWAY, 0, false));
        self.rx_set[n as usize] = None; // SQL-18.10: the next receive tune is the full one
        // TX-49.2: the key-up takes the chip; what was there is turned off first
        let off = self.own.take_tx(n);
        if let Some(o) = off {
            let r = match self.chips[n as usize].0.by(match o {
                chipown::Off::Dtmf => chipown::Group::Dtmf,
                chipown::Off::Fsk => chipown::Group::Modem,
            }) {
                Writer::Of(Use::Dtmf) => Some(Reach::TxTookDtmf),
                Writer::Of(Use::Pager) => Some(Reach::TxTookPager),
                Writer::Of(Use::Same) => Some(Reach::TxTookSame),
                Writer::Of(Use::FskBench) => Some(Reach::TxTookFsk),
                _ => None,
            };
            if let Some(r) = r {
                self.reach(r);
            }
            chip::own_off(&mut self.bk(n, Writer::Of(Use::Tx)), o);
        }
        let setup = TxSetup { freq: req.tx, narrow: false, tone: 0x8000 | 0o23, tone_dev: 0x50, mic: 0x2C, pre: ferrite_core::vox::PRE_STOCK };
        chip::tx_setup(&mut self.bk(n, Writer::Of(Use::Tx)), &setup);
        let mut st = Steps::default();
        let k = if how == Key::Crossband { self.seq.key_xb(&req, &mut self.path, self.now, &mut st) } else { self.seq.key(&req, &mut self.path, self.now, &mut st) };
        self.keyed = Some((n, how));
        if k.is_err() {
            return self.unkeyed(n, how);
        }
        if !self.plan(&st, Some(n)) {
            // TX-7: the read-back failed: the safe state, then unkeyed
            let mut st = Steps::default();
            self.seq.safe(&mut self.path, self.now, &mut st);
            self.plan(&st, Some(n));
            return self.unkeyed(n, how);
        }
        // TERM-43: `fsk tx`'s frames go out on a PTT key-up
        if how == Key::Ptt {
            if let Some(run) = self.fsk.as_mut().filter(|r| r.tx && !r.spent) {
                (run.spent, run.chip, run.sent) = (true, Some(n), false);
                let f = Self::bench_fsk();
                let mut bk = self.bk(n, Writer::Of(Use::Tx));
                bk.tx_on(bk4829::tx::Source::Tones, true);
                bk.fsk_setup(&f);
                bk.fsk_send(&f, &[0x1234, 0x5678]);
            }
        }
    }

    fn tone(&mut self, t: Tone) {
        let Some((n, _)) = self.keyed else { return };
        self.reach(Reach::KeyedTone);
        if t == Tone::FskFrame {
            if let Some(run) = self.fsk.as_mut().filter(|r| r.tx && r.chip == Some(n) && !r.sent) {
                run.sent = true;
                self.fsk_tx_end(n);
            }
            return;
        }
        // TERM-45 (`synth_fsk`): only on transmit's own chip
        if t == Tone::SynthFsk && self.own.owner(n) != Use::Tx {
            return;
        }
        let mut bk = self.bk(n, Writer::Of(Use::Tx));
        match t {
            Tone::Burst => {
                chip::keyed_tone(&mut bk, Some(1750), None, true, false);
            }
            Tone::Dtmf => {
                chip::keyed_tone(&mut bk, None, Some('5'), true, false);
            }
            Tone::Mic => {
                chip::keyed_tone(&mut bk, None, None, true, false);
            }
            Tone::EndTone => {
                chip::tones_begin(&mut bk, false);
                bk.tone_tx(1000);
                bk.tone_tx(0);
                bk.tone_tx(1300);
                chip::tones_end(&mut bk);
            }
            Tone::SynthFsk => {
                // REG_70 written directly, then put back
                let saved = bk.read(0x70);
                bk.tx_on(bk4829::tx::Source::Tones, true);
                for g in [10u16, 60, 120, 30] {
                    bk.write(0x70, 1 << 15 | g << 8);
                }
                bk.write(0x70, saved);
                bk.tx_on(bk4829::tx::Source::Mic, true);
            }
            Tone::FskFrame => {}
        }
    }

    /// Any unkey: the bench's frames stopped (`fsk_tx_stop`), the sequencer's release plan (the end tone, the unkey
    /// wait, `Act::ChipRx`: the chip out of transmit, the receive path back), then [`Sim::unkeyed`].
    fn unkey(&mut self) {
        let Some((n, how)) = self.keyed else { return };
        if let Some(run) = self.fsk.as_mut().filter(|r| r.tx && r.chip == Some(n)) {
            let sent = run.sent;
            run.chip = None;
            if !sent {
                self.fsk_tx_end(n);
            }
        }
        let mut st = Steps::default();
        self.seq.release(&Self::tx_cfg(how), &mut self.path, self.now, &mut st);
        self.plan(&st, Some(n));
        self.unkeyed(n, how);
    }

    /// `unkeyed` (or `xb_after_unkey`): transmit lets go (its tones off, TX-49.2) and the chips retune on the next
    /// tick.
    fn unkeyed(&mut self, n: u8, how: Key) {
        self.keyed = None;
        if let Some((m, o)) = self.own.release_tx() {
            chip::own_off(&mut self.bk_releasing(m, Use::Tx), o);
        }
        if how == Key::Crossband {
            self.tuned[n as usize] = None;
        } else {
            self.tuned = [None; 2];
        }
    }

    /// `tx_tick`: the sequencer's backstops (TX-30 timeout); a cut unkeys.
    fn tx_tick(&mut self) {
        let Some((n, how)) = self.keyed else { return };
        let mut st = Steps::default();
        if self.seq.tick(&Self::tx_cfg(how), true, &mut self.path, self.now, &mut st).is_some() && self.path.keyed().is_none() {
            self.plan(&st, Some(n));
            self.unkeyed(n, how);
        } else {
            self.plan(&st, Some(n));
        }
    }

    // ----- SND-11: a beep (`beep`) -----

    /// `beep`: only as SND-13 allows (`audioout::beep_plays`); each tuned chip muted (REG_47 alone, SND-11.1), the
    /// DAC's tone with the amp on and off around it when nothing played (an alert over audio leaves it on); the
    /// next tick's audio decision opens the heard route again.
    fn beep(&mut self, alert: bool) -> Result<(), SimBroken> {
        let hz = if alert { ALERT_HZ } else { 1000 };
        let playing = self.speaker;
        if !audioout::beep_plays(self.keyed.is_some(), playing, hz, ALERT_HZ) {
            return Ok(());
        }
        self.reach(Reach::BeepPlayed);
        let before = [self.chips[0].0.r, self.chips[1].0.r];
        for n in 0..2u8 {
            if self.tuned[n as usize].is_some() {
                chip::beep_mute(&mut self.bk(n, Writer::Rx));
            }
        }
        log(|| format!("dac beep {hz}"));
        if !playing {
            self.speaker_set(true);
            self.speaker_set(false);
        }
        for n in 0..2u8 {
            for reg in 0..128u8 {
                if reg != bk4829::reg::AF_OUT && before[n as usize][reg as usize] != self.chips[n as usize].0.r[reg as usize] {
                    return Err(SimBroken::BeepWrote { chip: n, reg });
                }
            }
        }
        Ok(())
    }

    /// The receive path to the band of the chip heard (or the active slot's): `select_rx`, the path plan run.
    fn select(&mut self, n: u8) {
        let want = Rx::Bk(if n == 0 { Sel::VhfRx } else { Sel::UhfRx });
        if self.path.rx_now() != want {
            let mut st = Steps::default();
            let _ = self.path.rx(want, Cause::Auto, self.now, &mut st);
            self.plan(&st, None);
        }
    }

    /// The watch's audio pick (a stand-in for `watch::Watcher::turn`'s `out.audio`): an open home slot on a chip,
    /// not muted or off, the active one first.
    fn watch_audio(&self) -> Option<u8> {
        let ok = |s: u8| self.open[s as usize] && (self.user_mute | self.user_off) & 1 << s == 0 && self.tuned.iter().any(|t| t.is_some_and(|(x, _, _)| x == s));
        if ok(self.active) {
            return Some(self.active);
        }
        (0..SLOTS).find(|&s| ok(s))
    }

    /// Step 5 of the receive tick and `bcast_audio`: the firmware's own decision (`audioout::home`), each tuned chip's
    /// route, the broadcast's turn, the speaker.
    fn audio(&mut self) {
        let tuned = self.tuned.map(|t| t.map(|(s, _, _)| s));
        let toned = tuned.map(|t| t.is_some_and(|s| self.toned[s as usize % 10]));
        let aprs_arming = (0..2u8).find(|&n| self.held() && tuned[n as usize] == Some(C) && self.open[C as usize]);
        let h = audioout::Home { tuned, toned, watch_audio: self.watch_audio(), hold: None, aprs_arming, monitor: self.monitor, user_mute: self.user_mute, user_off: self.user_off, active: self.active, si_on: self.bcast };
        let out = audioout::home(&h);
        for n in 0..2u8 {
            if self.tuned[n as usize].is_some() {
                let route = if Some(n) == out.decode_chip { bk4829::AfOut::Normal } else { bk4829::AfOut::Mute };
                self.bk(n, Writer::Rx).af_out(route);
            }
        }
        let slot_heard = out.audio_chip.is_some();
        let turn = self.bturn.tick(self.now, slot_heard);
        let muted = false; // the broadcast slot's own mute: not modelled
        self.si_heard = self.bcast && turn && !muted;
        let on = audioout::speaker(slot_heard, self.si_heard, self.path_muted);
        self.speaker_set(on);
        self.heard = out;
    }

    /// An exclusive mode's audio (`sat_tick`, `xb_tick`, `acars_tick`, `scope_tick`, HF on chip 1; the counter and
    /// tone search keep it muted): its chip's route open while its receiver hears, the other muted, the speaker so.
    fn excl_audio(&mut self, m: Excl) {
        let (c, hears) = m.listens();
        let hear = hears && self.open[AWAY as usize] && self.toned[AWAY as usize];
        for n in 0..2u8 {
            if self.tuned[n as usize].is_some() {
                let route = if n == c && hear { bk4829::AfOut::Normal } else { bk4829::AfOut::Mute };
                self.bk(n, Writer::Rx).af_out(route);
            }
        }
        let on = hear && !self.path_muted;
        self.si_heard = false; // the mode has the speaker (`bcast_audio` doesn't run in its tick)
        self.speaker_set(on);
        self.heard = audioout::Out { audio_chip: hear.then_some(c), decode_chip: hear.then_some(c) };
    }

    /// The audio out as the rules say, after a tick: the chip heard receives (REG_30 receive with the DAC on, REG_48
    /// at stock's level), its route open, the amp on; every other route muted but a decoder's, and the amp on only
    /// for what plays.
    pub fn check_audio(&self) -> Result<(), SimBroken> {
        let out = self.heard;
        let bad = |what, chip| Err(SimBroken::Audio { what, chip });
        if let Some(n) = out.audio_chip {
            let r = &self.chips[n as usize].0;
            if r.mode() != chipown::ChipMode::Rx || !r.dac() {
                return bad("heard chip not receiving", n);
            }
            if !r.route_open() {
                return bad("heard chip's route muted", n);
            }
            if r.read(bk4829::reg::AF_GAIN) != AF_GAIN_RX {
                return bad("heard chip's REG_48 not stock's", n);
            }
            if !self.speaker || self.amp != [true; 2] {
                return bad("heard, amp off", n);
            }
        } else if self.speaker != (self.si_heard && !self.path_muted) || self.amp[1] != self.speaker {
            return bad("nothing heard, amp not as the broadcast says", 0);
        }
        for n in 0..2u8 {
            if self.tuned[n as usize].is_some() && self.chips[n as usize].0.route_open() != (out.decode_chip == Some(n)) {
                return bad("route open on a chip not heard", n);
            }
        }
        Ok(())
    }

    /// The spec's heard slot, on its own (WATCH-3, SQL-9, HOME-15, tone squelch): monitor on the active slot (not
    /// muted or off) whatever it hears, else the watch's pick with its tone matched; heard only on a chip.
    fn oracle(&self) -> Option<u8> {
        let gone = (self.user_mute | self.user_off) & 1 << self.active != 0;
        let s = if self.monitor & 1 << self.active != 0 && !gone { Some(self.active) } else { self.watch_audio().filter(|&s| self.toned[s as usize]) };
        s.and_then(|s| (0..2u8).find(|&n| self.tuned[n as usize].is_some_and(|(x, _, _)| x == s)))
    }

    // ----- the tick -----

    /// The tick (`tick`): keyed, the sequencer's backstops; an exclusive mode's tick; Battery Save asleep; else
    /// home's: SAME, the pager, DTMF detection, then the hop's tune and the receive path, then the audio.
    fn tick(&mut self) -> Result<(), SimBroken> {
        self.now = self.now.wrapping_add(TICK);
        if self.keyed.is_some() {
            self.tx_tick();
            return Ok(());
        }
        if let Some(m) = self.excl {
            self.pager_park();
            if m == Excl::SatList {
                // `sat_tune` with `SAT_IDLE`: both chips asleep; `sat_tick`: the amp off with no downlink
                for n in 0..2u8 {
                    self.tune(n, None);
                }
                if self.speaker {
                    self.speaker_set(false);
                }
                (self.si_heard, self.heard) = (false, audioout::Out::default());
                return self.check_audio();
            }
            // the mode's own tune (sat downlink, HF, the repeater's sides, the scope), through `tune_chip` too
            for n in 0..2u8 {
                // the repeater listens on its sides' slots, as home does (`xb_tick`): back home, nothing retunes
                let want = if m == Excl::Crossband && self.target[n as usize].is_some() { self.target[n as usize] } else { Some((AWAY, self.excl_freq, false)) };
                self.tune(n, want);
            }
            self.select(m.listens().0);
            self.excl_audio(m);
            return self.check_audio();
        }
        let target = if self.asleep { [0, 1].map(|n| self.target[n].filter(|_| self.kept(n as u8))) } else { self.target };
        if self.asleep && target == [None; 2] {
            for n in 0..2u8 {
                self.tune(n, None);
            }
            return Ok(());
        }
        // TX-49.4: who is free and wanted now, to see they are set up by the end of this tick
        let before = self.wanted();
        let owners = [self.own.owner(0), self.own.owner(1)];
        self.same_tick();
        self.pager_tick();
        self.dtmf_tick();
        if let Some(n) = self.same_want().filter(|_| self.fsk.is_none()) {
            if self.own.owner(n) == Use::Dtmf {
                return Err(SimBroken::DtmfOnSame { chip: n });
            }
        }
        let after = self.wanted();
        for (who, want) in after {
            for n in 0..2u8 {
                let free = |o: Use| o == Use::None || o == who;
                let was = before.iter().any(|&(w, m)| w == who && m[n as usize]);
                if want[n as usize] && was && free(owners[n as usize]) && free(self.own.owner(n)) {
                    self.reach(Reach::DeafChecked);
                    if !(self.own.owner(n) == who && self.own.ready(n) && self.set_up(n, who)) {
                        return Err(SimBroken::Deaf { who, chip: n });
                    }
                }
            }
        }
        // 4. the hop's tune (the chips to listen with), the receive path on the chip heard or the active slot's
        for n in 0..2u8 {
            self.tune(n, target[n as usize]);
        }
        let listen = self.oracle().or_else(|| (0..2u8).find(|&n| self.tuned[n as usize].is_some_and(|(s, _, _)| s == self.active)));
        if let Some(n) = listen {
            self.select(n);
        }
        // 5. the audio
        self.audio();
        if self.heard.audio_chip != self.oracle() {
            return Err(SimBroken::Audio { what: "heard chip not the spec's", chip: self.heard.audio_chip.unwrap_or(9) });
        }
        if self.heard.audio_chip.is_some() {
            self.reach(Reach::Heard);
        }
        self.check_audio()
    }

    /// The decoders (and the bench test) that want each chip now and may run (the bench test stands SAME and the
    /// pager aside meanwhile).
    fn wanted(&self) -> [(Use, [bool; 2]); 4] {
        let bench = self.fsk.is_some();
        let fsk = self.fsk.filter(|r| !r.tx).and_then(|_| (0..2u8).find(|&n| self.tuned[n as usize].is_some_and(|(s, _, _)| s == self.active)));
        [
            (Use::Same, if bench { [false; 2] } else { mask(self.same_want()) }),
            (Use::Pager, if bench { [false; 2] } else { mask(self.pager_want()) }),
            (Use::Dtmf, chipown::dtmf_want(self.dtmf_on, self.held(), [self.home(0), self.home(1)], if bench { self.same_chip } else { self.same_want() })),
            (Use::FskBench, mask(fsk)),
        ]
    }

    /// The model shows `who`'s set-up on chip `n`.
    fn set_up(&self, n: u8, who: Use) -> bool {
        let r = &self.chips[n as usize].0;
        // the modem on in receive with this user's mode, and tone 2 as its set-up wrote it (REG_70 bit 7)
        let modem = |mode: u16| {
            r.modem() && r.read(0x58) == mode | 1 && r.read(0x59) & 1 << 12 != 0 && r.read(0x70) & 0x80 != 0 && r.by(chipown::Group::Modem) == Writer::Of(who) && r.by(chipown::Group::Tone) == Writer::Of(who) && r.fresh(chipown::Group::Tone)
        };
        match who {
            Use::Dtmf => r.dtmf() && r.read(0x70) == chipown::R70_DTMF && r.by(chipown::Group::Tone) == Writer::Of(who) && r.fresh(chipown::Group::Dtmf),
            Use::Pager => modem(chip::pager_fsk(self.pager_baud).mode),
            Use::Same => modem(chip::SAME_FSK.mode),
            Use::FskBench => modem(Self::bench_fsk().mode),
            Use::None | Use::Tx | Use::Ft8 => false,
        }
    }

    /// One event, then the invariants.
    pub fn step(&mut self, ev: Ev) -> Result<(), SimBroken> {
        match ev {
            Ev::Tick => self.tick()?,
            Ev::Tune { chip, slot, wx, kind } => {
                self.freq = self.freq.wrapping_add(1) % 1000;
                let n = chip & 1;
                self.target[n as usize] = slot.map(|s| (s % SLOTS, self.freq, wx));
                self.kind[n as usize] = kind & 7;
            }
            Ev::Signal { slot, open, toned } => {
                let i = if slot >= SLOTS { AWAY } else { slot } as usize;
                (self.open[i], self.toned[i]) = (open, toned);
            }
            Ev::Monitor(on) => {
                // HOME-15.4: an off slot doesn't latch monitor
                let a = 1 << self.active;
                self.monitor = if on && self.user_off & a == 0 { a } else { 0 };
            }
            Ev::Mute { slot, on } => self.user_mute = mask_set(self.user_mute, slot % SLOTS, on),
            Ev::Off { slot, on } => {
                self.user_off = mask_set(self.user_off, slot % SLOTS, on);
                self.monitor &= !self.user_off;
            }
            Ev::Volume(v) => log(|| format!("volume {v}")),
            Ev::Bcast(on) => {
                // TX-24.1: never started while keyed (a data key-up stops it first)
                if self.keyed.is_none() {
                    self.bcast = on;
                }
            }
            Ev::ModeStep => {
                if self.excl.is_some() && self.keyed.is_none() {
                    self.excl_freq = self.excl_freq.wrapping_add(1) % 1000;
                }
            }
            Ev::Dtmf(on) => self.dtmf_on = on,
            Ev::Same(on) => self.same_on = on,
            Ev::Pager(b) => self.pager_baud = b,
            Ev::Aprs(on) => self.aprs = on,
            Ev::KeyUp(how, n) => self.key_up(how, n & 1),
            Ev::Tone(t) => self.tone(t),
            Ev::Unkey => self.unkey(),
            Ev::Beep(alert) => self.beep(alert)?,
            Ev::Sleep => {
                // TX-29: never while keyed; `apply(Sleep)`: the speaker for the broadcast alone
                if self.keyed.is_none() && self.excl.is_none() {
                    self.asleep = true;
                    let on = self.si_heard && !self.path_muted;
                    self.speaker_set(on);
                }
            }
            Ev::Wake => self.asleep = false,
            Ev::Mode(m) => {
                if self.keyed.is_none() && m != self.excl {
                    // every mode's start and end: the speaker off (`sat`, `acars`, `counter`, `hf`, `scope`, `xb_start`),
                    // and the slots retuned on the next tick (`tuned` reset); not between a pass page and the pass
                    // list, which is a retune within satellite mode (`sat_rx` with the mode already on)
                    let sat = |m: Option<Excl>| matches!(m, Some(Excl::Satellite | Excl::SatList));
                    if !(sat(m) && sat(self.excl)) {
                        self.speaker_set(false);
                    }
                    self.excl = m;
                    if m.is_some() {
                        self.fsk_stop();
                    } else {
                        self.tuned = [None; 2];
                    }
                }
            }
            Ev::FskRx(on) => {
                if self.keyed.is_none() {
                    self.fsk_stop();
                    if on && self.excl.is_none() {
                        self.fsk = Some(FskRun { tx: false, spent: false, sent: false, chip: None });
                    }
                }
            }
            Ev::FskTx => {
                if self.keyed.is_none() && self.excl.is_none() {
                    self.fsk_stop();
                    self.fsk = Some(FskRun { tx: true, spent: false, sent: false, chip: None });
                }
            }
            Ev::SameBurst => {
                if let Some(n) = self.own.chip_of(Use::Same).filter(|&n| self.own.ready(n)) {
                    self.own.again(n, Use::Same);
                }
            }
            Ev::PagerOver => {
                if let Some(n) = self.own.chip_of(Use::Pager).filter(|&n| self.own.ready(n) && self.excl.is_none() && self.fsk.is_none()) {
                    let baud = self.pager_set;
                    let mut bk = self.bk(n, Writer::Of(Use::Pager));
                    bk.fsk_off();
                    chip::pager_arm(&mut bk, baud);
                }
            }
            Ev::Active(s) => {
                if self.keyed.is_none() && s % SLOTS != self.active {
                    self.active = s % SLOTS;
                    self.monitor = 0; // SQL-14.1: a monitor latched on the slot left goes off
                }
            }
        }
        self.check()
    }

    /// TX-49.2, TX-49.3, TX-49.5 on the state now.
    pub fn check(&self) -> Result<(), SimBroken> {
        let regs = [self.chips[0].0.clone(), self.chips[1].0.clone()];
        chipown::check(&self.own, &regs, self.keyed.map(|k| k.0)).map_err(SimBroken::Check)
    }

    /// Ticks until nothing changes (a few): the decoders settled.
    pub fn settle(&mut self) -> Result<(), SimBroken> {
        for _ in 0..4 {
            self.step(Ev::Tick)?;
        }
        Ok(())
    }

    /// A line on the state, for a failure's message.
    pub fn state(&self) -> String {
        format!(
            "keyed {:?} excl {:?} asleep {} tuned {:?} heard {:?} speaker {} amp {:?} si_heard {} path_muted {} bcast {} open {:?} mon {} mute {} off {} r47 {:04X}/{:04X} r30 {:04X}/{:04X}",
            self.keyed, self.excl, self.asleep, self.tuned, self.heard, self.speaker, self.amp, self.si_heard, self.path_muted, self.bcast, &self.open[..3], self.monitor, self.user_mute, self.user_off,
            self.chips[0].0.read(0x47), self.chips[1].0.read(0x47), self.chips[0].0.read(0x30), self.chips[1].0.read(0x30)
        )
    }

    /// The model of chip `n`.
    pub fn regs(&self, n: u8) -> &Regs {
        &self.chips[n as usize & 1].0
    }

    /// The decoder set up on chip `n` now (as the model shows it), if any.
    pub fn decoder_on(&self, n: u8) -> Option<Use> {
        [Use::Dtmf, Use::Pager, Use::Same, Use::FskBench].into_iter().find(|&u| self.own.owner(n) == u && self.own.ready(n) && self.set_up(n, u))
    }
}

fn mask(n: Option<u8>) -> [bool; 2] {
    [n == Some(0), n == Some(1)]
}

/// An event from a byte or two (the fuzz target's and the property tests' alphabet): every event reachable, the
/// common ones (ticks, tunes) more often.
pub fn event(b: u8, arg: u8) -> Ev {
    let chip = arg & 1;
    let slot = (arg >> 1) % SLOTS;
    match b % 40 {
        0..=8 => Ev::Tick,
        9..=11 => Ev::Tune { chip, slot: if arg & 6 == 6 { None } else { Some(slot) }, wx: arg & 8 != 0, kind: arg >> 4 },
        12 => Ev::Dtmf(arg & 1 != 0),
        13 => Ev::Same(arg & 1 != 0),
        14 => Ev::Pager([0, 1200, 2400, 0][(arg & 3) as usize]),
        15 => Ev::Aprs(arg & 2 != 0),
        16 | 17 => Ev::KeyUp([Key::Ptt, Key::Beacon, Key::Crossband, Key::Satellite][(arg >> 1 & 3) as usize], chip),
        18 => Ev::Tone([Tone::Burst, Tone::Dtmf, Tone::Mic, Tone::EndTone, Tone::SynthFsk, Tone::FskFrame][(arg as usize >> 1) % 6]),
        19 | 20 => Ev::Unkey,
        21 => Ev::Beep(arg & 1 != 0),
        22 => Ev::Sleep,
        23 => Ev::Wake,
        24 => Ev::Mode([None, Some(Excl::Hf), Some(Excl::Satellite), Some(Excl::Crossband), Some(Excl::Scope), Some(Excl::Acars), Some(Excl::Counter), Some(Excl::ToneSearch), Some(Excl::SatList), None][(arg % 10) as usize]),
        25 => Ev::FskRx(arg & 1 != 0),
        26 => Ev::FskTx,
        27 => Ev::SameBurst,
        28 => Ev::PagerOver,
        29 => Ev::Active(arg),
        30..=33 => Ev::Signal { slot: if arg & 0x80 != 0 { AWAY } else { slot }, open: arg & 8 != 0, toned: arg & 0x30 != 0 },
        34 => Ev::Monitor(arg & 1 != 0),
        35 => Ev::Mute { slot, on: arg & 8 != 0 },
        36 => Ev::Off { slot, on: arg & 8 != 0 && arg & 0x30 == 0 },
        37 => Ev::Bcast(arg & 1 != 0),
        38 => Ev::ModeStep,
        _ => Ev::Volume(arg),
    }
}

fn mask_set(m: u8, bit: u8, on: bool) -> u8 {
    if on { m | 1 << bit } else { m & !(1 << bit) }
}

/// A future run to its end on the spot: the sim's waits are instant.
fn block_on<F: core::future::Future>(f: F) -> F::Output {
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn noop(_: *const ()) {}
    fn clone(p: *const ()) -> RawWaker {
        RawWaker::new(p, &VTABLE)
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    // SAFETY: the vtable's functions do nothing and the data pointer is never read
    let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut f = core::pin::pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// [`crate::Hw`] on the model: the pins the plans drive (the amp's two logged and kept), the key-up's read-back on
/// the keyed chip (`key_mic`), its unkey (`tx_off`), the end tone on the generator.
struct SimHw<'a> {
    chips: &'a mut [ModelBus; 2],
    owners: [Use; 2],
    amp: &'a mut [bool; 2],
    muted: &'a mut bool,
    tx: Option<u8>,
    fault: bool,
    si_used: bool,
}

impl SimHw<'_> {
    fn bk(&mut self, n: u8) -> Bk4829<&mut ModelBus> {
        let b = &mut self.chips[n as usize & 1];
        (b.0.writer, b.0.owner) = (Writer::Of(Use::Tx), self.owners[n as usize & 1]);
        Bk4829::new(b)
    }
}

impl Hw for SimHw<'_> {
    fn pin(&mut self, p: Pin, high: bool) {
        if let Pin::Amp(i) = p {
            self.amp[i as usize & 1] = high;
        }
        log(|| format!("pin {p:?}={}", high as u8));
    }
    fn relay_is(&mut self) -> bool {
        false
    }
    async fn wait_ms(&mut self, ms: u32) {
        log(|| format!("wait {ms}"));
    }
    fn muted(&mut self, m: bool) {
        *self.muted = m;
        log(|| format!("path muted {}", m as u8));
    }
    fn si_used(&mut self) -> bool {
        self.si_used
    }
    fn set_si_used(&mut self) {
        self.si_used = true;
    }
    fn pa_zero(&mut self) {
        log(|| String::from("pa 0"));
    }
    fn pa_set(&mut self, v: u8) {
        log(|| format!("pa {v}"));
    }
    fn pa_level(&mut self) -> u8 {
        100
    }
    fn key_chip(&mut self, n: u8) -> bool {
        let mut bk = self.bk(n);
        let reg3b = bk.read(0x3B);
        let freq = bk.read(0x38) as u32 | (bk.read(0x39) as u32) << 16;
        chip::key_mic(&mut bk, true, &TxExpect { freq, reg3b, narrow: false }).is_ok()
    }
    fn chip_fault(&mut self, _n: u8) {
        self.fault = true;
    }
    fn unkey_chip(&mut self, n: u8) {
        self.bk(n).tx_off();
    }
    async fn end_tone(&mut self) {
        if let Some(n) = self.tx {
            let mut bk = self.bk(n);
            chip::tones_begin(&mut bk, false);
            bk.tone_tx(1000);
            bk.tone_tx(1300);
            chip::tones_end(&mut bk);
        }
    }
    async fn cw_id(&mut self) {}
    async fn tail_elim(&mut self) {}
}

/// The fuzz target's body (`fuzz/fuzz_targets/chip_owner.rs`, and the host tests): two bytes an event, every
/// invariant after each. Panics on a broken one, naming the step.
pub fn run_bytes(data: &[u8]) {
    let mut s = Sim::new();
    let mut last: Vec<Ev> = Vec::new();
    for (i, p) in data.chunks(2).enumerate() {
        let ev = event(p[0], p.get(1).copied().unwrap_or(0));
        last.push(ev);
        if let Err(e) = s.step(ev) {
            panic!("step {i}: {ev:?} broke {e:?}\n  state: {}\n  last events: {:?}", s.state(), &last[last.len().saturating_sub(12)..]);
        }
    }
}
