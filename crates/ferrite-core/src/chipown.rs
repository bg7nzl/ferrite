//! One owner for each BK4829 (TX-49.2 to TX-49.5, decision 492): who has a chip's tone register (REG_70), its FSK
//! modem (REG_58-5F, with DTMF detection's REG_24) and its mode (REG_30) now. Transmit, the bench's FSK test and three
//! decoders (DTMF detection, DEC-6; the pager, DEC-23; SAME, DEC-19) share them; before this table each kept its own
//! idea of whether it was set up, and a path that took a chip had to tell every other user (TX-49, TX-49.1, #337).
//!
//! - A user claims a chip before writing its set-up there ([`Owners::claim`]). Taking it from another user, the
//!   claim says what to turn off first ([`Off`]); the claimer writes that, then its own set-up.
//! - Priority ([`Use::rank`]): transmit takes a chip from anyone, at every key-up; the bench's FSK test from a
//!   decoder; between decoders the first to claim keeps it.
//! - A decoder has no "armed" flag: it is set up while it owns the chip and the table says it is ready. The receive
//!   path's retune or wake ([`Owners::retuned`]) and the decoder's own end of a frame ([`Owners::again`]) make it
//!   set up again on its next tick.
//! - A release clears the table; a user letting go of a chip it no longer wants turns its own set-up off
//!   ([`Owners::release`]), and transmit's unkey ends its own ([`Owners::release_tx`]). Nobody turns off another
//!   user's set-up but by a claim.
//! - REG_30 (receive, sleep, transmit, tone transmit) is transmit's while it owns the chip, the receive path's
//!   otherwise ([`Owners::mode`]). Local beeps don't appear here: they play from the MCU's DAC1 and only mute the
//!   chip passing audio (SND-11, SND-11.1).
//!
//! [`Regs`] models the registers concerned, fed the very writes the chip recipes make (`ferrite-radio`'s tests and
//! its `chipsim`), and [`check`] says whether a state keeps the invariants.

/// Who may use a chip's tone register and modem.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Use {
    #[default]
    None,
    /// DTMF detection (DEC-6): REG_70 0xC5C5, REG_24, the DTMF interrupt.
    Dtmf,
    /// POCSAG through the modem (DEC-23).
    Pager,
    /// The SAME weather alerts through the modem (DEC-19).
    Same,
    /// The bench's FSK modem test receiving (TERM-43); its `fsk tx` sends under transmit's claim.
    FskBench,
    /// A key-up (PTT, a beacon, a crossband pass, a satellite uplink), with its own tones.
    Tx,
    /// FT8 Zero-IF receive. Holds the chip so a modem decoder does not rewrite REG_30 or REG_73.
    /// No modem of its own: leaving calls `zif_off`.
    Ft8,
}

/// Every user, for tests.
pub const USES: [Use; 7] = [Use::None, Use::Dtmf, Use::Pager, Use::Same, Use::FskBench, Use::Tx, Use::Ft8];

/// What turns a user's set-up off: DTMF detection's off (`Bk4829::dtmf_rx(false)`), or the modem's
/// (`Bk4829::fsk_off`: REG_70 then REG_58 to 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Off {
    Dtmf,
    Fsk,
}

impl Use {
    /// TX-49.3: who takes a chip from whom. Transmit from anyone, the bench's test from a decoder; decoders are
    /// equal (the first to claim keeps the chip).
    pub const fn rank(self) -> u8 {
        match self {
            Use::None => 0,
            Use::Dtmf | Use::Pager | Use::Same | Use::Ft8 => 1,
            Use::FskBench => 2,
            Use::Tx => 3,
        }
    }

    /// How this user's set-up is turned off when another takes the chip. Transmit has none: nobody takes a chip
    /// from it, and its unkey ends its own ([`Owners::release_tx`]).
    pub const fn off(self) -> Option<Off> {
        match self {
            Use::Dtmf => Some(Off::Dtmf),
            Use::Pager | Use::Same | Use::FskBench => Some(Off::Fsk),
            Use::None | Use::Tx | Use::Ft8 => None,
        }
    }

    pub const fn decoder(self) -> bool {
        matches!(self, Use::Dtmf | Use::Pager | Use::Same)
    }
}

/// Who has a chip's REG_30: transmit while it owns the chip, else the receive path (tuning, sleep, wake).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Rx,
    Tx,
}

/// A claim's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    /// Already this user's and set up: nothing to write.
    Keep,
    /// This user's now and to be set up: first turn off what the [`Off`] says (the user it was taken from), then
    /// write the set-up.
    SetUp(Option<Off>),
    /// Someone of the same or a higher rank has it.
    Refused,
}

/// Each chip's owner, and whether the owner's set-up is current (not since retuned or woken).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Owners {
    who: [Use; 2],
    ready: [bool; 2],
}

impl Owners {
    pub const fn new() -> Self {
        Owners { who: [Use::None; 2], ready: [false; 2] }
    }

    pub fn owner(&self, n: u8) -> Use {
        self.who[n as usize & 1]
    }

    /// The owner's set-up is current: a decoder reads its flags only then.
    pub fn ready(&self, n: u8) -> bool {
        self.who[n as usize & 1] != Use::None && self.ready[n as usize & 1]
    }

    /// TX-49.2: who has REG_30.
    pub fn mode(&self, n: u8) -> Mode {
        if self.owner(n) == Use::Tx { Mode::Tx } else { Mode::Rx }
    }

    /// The chip `me` owns, the lower first (a decoder owns at most one, but for DTMF detection).
    pub fn chip_of(&self, me: Use) -> Option<u8> {
        (0..2u8).find(|&n| me != Use::None && self.owner(n) == me)
    }

    /// TX-49.2, TX-49.3: `me` wants chip `n`. See [`Claim`].
    #[inline(never)]
    pub fn claim(&mut self, n: u8, me: Use) -> Claim {
        let i = n as usize & 1;
        let was = self.who[i];
        if me == Use::None {
            return Claim::Refused;
        }
        if was == me {
            if self.ready[i] {
                return Claim::Keep;
            }
            self.ready[i] = true;
            return Claim::SetUp(None);
        }
        if was != Use::None && me.rank() <= was.rank() {
            return Claim::Refused;
        }
        (self.who[i], self.ready[i]) = (me, true);
        Claim::SetUp(was.off())
    }

    /// TX-49.2: a key-up takes chip `n` from anyone. What to turn off before the transmit set-up.
    pub fn take_tx(&mut self, n: u8) -> Option<Off> {
        match self.claim(n, Use::Tx) {
            Claim::SetUp(off) => off,
            Claim::Keep | Claim::Refused => None,
        }
    }

    /// `me` lets go of chip `n`, which it no longer wants: its own set-up to turn off. Never anyone else's: a chip
    /// `me` doesn't own is left as it is (TX-49.3). A chip asleep (`awake` false) isn't written: `me` keeps it,
    /// not ready, until it wakes, and lets go then (a decoder asks every tick). Transmit lets go only with
    /// [`Owners::release_tx`].
    #[inline(never)]
    pub fn release(&mut self, n: u8, me: Use, awake: bool) -> Option<Off> {
        let i = n as usize & 1;
        if me == Use::None || me == Use::Tx || self.who[i] != me {
            return None;
        }
        self.ready[i] = false;
        if !awake {
            return None;
        }
        self.who[i] = Use::None;
        me.off()
    }

    /// TX-49.2: any unkey (release, cut, a refusal after the set-up, a crossband pass's end): the chip transmit
    /// had, if any, and what turns its tones off there. The unkey's own steps end its mode (REG_30 = 0), but a cut
    /// in the middle of a tone burst, a DTMF digit or the end tone leaves the generator on (REG_70): stock's
    /// "tones off" (`fsk_off`: REG_70, then REG_58, to 0) after the unkey ends that too. The receive tick after it
    /// tunes the chip and the decoders set up again.
    pub fn release_tx(&mut self) -> Option<(u8, Off)> {
        let mut had = None;
        for i in 0..2 {
            if self.who[i] == Use::Tx {
                (self.who[i], self.ready[i]) = (Use::None, false);
                had = Some((i as u8, Off::Fsk));
            }
        }
        had
    }

    /// The receive path tuned, woke or slept chip `n`: its owner (not transmit) sets up again on its next tick.
    pub fn retuned(&mut self, n: u8) {
        let i = n as usize & 1;
        if self.who[i] != Use::Tx {
            self.ready[i] = false;
        }
    }

    /// `me` sets its own set-up up again on its next tick (SAME after a burst, the pager at a new speed).
    pub fn again(&mut self, n: u8, me: Use) {
        let i = n as usize & 1;
        if self.who[i] == me {
            self.ready[i] = false;
        }
    }

    /// DEC-23.1: an exclusive mode has the chips: the decoders set up again when home is back.
    pub fn park(&mut self) {
        for i in 0..2 {
            if self.who[i].decoder() {
                self.ready[i] = false;
            }
        }
    }
}

/// One chip's part in a user's tick ([`step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Not wanted, not owned: nothing.
    Idle,
    /// Not wanted any more: turn this off (the user's own set-up); the chip is free.
    Off(Off),
    /// Wanted, but someone else has it.
    Wait,
    /// Wanted and now owned: turn off what the [`Off`] says, then write the set-up.
    SetUp(Option<Off>),
    /// Owned and set up: read it.
    Keep,
}

impl Act {
    /// What to turn off on the chip before anything else.
    pub fn off(self) -> Option<Off> {
        match self {
            Act::Off(o) | Act::SetUp(Some(o)) => Some(o),
            _ => None,
        }
    }
}

/// A user's tick: chips it owns and no longer wants let go first, then the chips it wants claimed. `awake`: the
/// chip is tuned (a chip asleep isn't written, [`Owners::release`]).
#[inline(never)]
pub fn step(own: &mut Owners, me: Use, want: [bool; 2], awake: [bool; 2]) -> [Act; 2] {
    let mut acts = [Act::Idle; 2];
    for n in 0..2u8 {
        let i = n as usize;
        if !want[i] && own.owner(n) == me {
            acts[i] = own.release(n, me, awake[i]).map_or(Act::Idle, Act::Off);
        }
    }
    for n in 0..2u8 {
        let i = n as usize;
        if want[i] {
            acts[i] = match own.claim(n, me) {
                Claim::Keep => Act::Keep,
                Claim::SetUp(o) => Act::SetUp(o),
                Claim::Refused => Act::Wait,
            };
        }
    }
    acts
}

/// DEC-6: the chips DTMF detection wants: on (0 4 3), no APRS slot held (DEC-6.3: the packet tones; Pager mode holds
/// slot C the same way), the chip receiving for a home slot (`home`), and not the chip SAME wants (its interrupt
/// flags are SAME's, DEC-19).
pub fn dtmf_want(on: bool, held: bool, home: [bool; 2], same: Option<u8>) -> [bool; 2] {
    let w = |n: u8| on && !held && home[n as usize] && same != Some(n);
    [w(0), w(1)]
}

/// Who wrote a register group last, in [`Regs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Writer {
    /// Power-on: nobody yet.
    #[default]
    Reset,
    /// The receive path: tuning, sleep, wake, the audio route.
    Rx,
    /// A user of the table.
    Of(Use),
}

/// REG_30 read as a mode (the values the driver writes; `ferrite-radio`'s tests check they agree).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipMode {
    Off,
    /// 0x0200: the AF stage alone (receive's first step, a wide key-up's).
    AfOnly,
    Rx,
    TxMic,
    TxTones,
    /// Stock's chip beep, its mode 3 (0x0302); Ferrite's beeps play from DAC1 and never write it (SND-11.1).
    Beep,
    Other(u16),
}

pub const R30_RX: u16 = 0xBFF1;
pub const R30_AF_ONLY: u16 = 0x0200;
pub const R30_TX_MIC: u16 = 0xC1FE;
pub const R30_TX_TONES: u16 = 0xC3FA;
pub const R30_BEEP: u16 = 0x0302;
/// REG_70 with DTMF detection on: both generators on at 0x45 (stock's).
pub const R70_DTMF: u16 = 0xC5C5;
/// REG_30 bit 9: the AF DAC (decision 494: clearing it clicks in the shared amplifier).
pub const R30_AF_DAC: u16 = 1 << 9;

/// The register groups [`Regs`] tracks the writer of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Group {
    /// REG_30.
    Mode,
    /// REG_70-72: the tone generators.
    Tone,
    /// REG_58-5F: the FSK modem.
    Modem,
    /// REG_09, REG_24: DTMF detection.
    Dtmf,
}

impl Group {
    pub const fn of(reg: u8) -> Option<Group> {
        match reg {
            0x30 => Some(Group::Mode),
            0x70..=0x72 => Some(Group::Tone),
            0x58..=0x5F => Some(Group::Modem),
            0x09 | 0x24 => Some(Group::Dtmf),
            _ => None,
        }
    }
}

/// A foul write: a group written by someone who doesn't hold it (TX-49.3; [`Regs::foul`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Foul {
    pub reg: u8,
    pub value: u16,
    pub by: Writer,
    pub owner: Use,
}

/// A model of one BK4829's registers that the table governs: a register file fed every write a chip recipe makes,
/// read as the chip would be left (mode, generators, modem, DTMF detection), with each group's last writer. The
/// caller says who is writing ([`Regs::writer`]) and who owns the chip ([`Regs::owner`]); a write to a group the
/// writer doesn't hold is kept in [`Regs::foul`] (the first one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Regs {
    pub r: [u16; 128],
    pub by: [Writer; 4],
    pub writer: Writer,
    pub owner: Use,
    pub foul: Option<Foul>,
    /// Writes made, all registers.
    pub writes: u32,
    /// Receive (re)starts: the receive path's REG_30 writes of receive. A set-up written before the last one is
    /// stale: the firmware sets a decoder up again after every retune or wake ([`Owners::retuned`]).
    pub rx_starts: u32,
    /// Each group's [`Regs::rx_starts`] at its last write.
    pub at: [u32; 4],
    /// SQL-18.10 (decision 494): the receive path holds this chip's audio open for the writes now being made (its
    /// caller sets it at the start of a receive retune, from [`Regs::audio_open`]): none may clear REG_30 bit 9.
    pub guard: bool,
    /// The first REG_30 write that cleared bit 9 under [`Regs::guard`] (the click).
    pub click: Option<u16>,
    /// The receive path's REG_30 writes that cleared bit 9, guarded or not (the full order's, a sleep's).
    pub dac_offs: u32,
}

impl Default for Regs {
    fn default() -> Self {
        Self::new()
    }
}

impl Regs {
    pub const fn new() -> Self {
        Regs { r: [0; 128], by: [Writer::Reset; 4], writer: Writer::Rx, owner: Use::None, foul: None, writes: 0, rx_starts: 0, at: [0; 4], guard: false, click: None, dac_offs: 0 }
    }

    /// Who may write `g` now: REG_30 the mode's holder ([`Owners::mode`]); the tone generators, the modem and
    /// DTMF detection only the owner.
    pub fn may(&self, g: Group) -> bool {
        match (g, self.writer) {
            (Group::Mode, Writer::Rx) => self.owner != Use::Tx,
            (Group::Mode, Writer::Of(u)) => u == Use::Tx && self.owner == Use::Tx,
            (_, Writer::Of(u)) => u != Use::None && u == self.owner,
            (_, _) => false,
        }
    }

    pub fn write(&mut self, reg: u8, v: u16) {
        let reg = reg & 0x7F;
        self.writes += 1;
        if let Some(g) = Group::of(reg) {
            if self.foul.is_none() && !self.may(g) {
                self.foul = Some(Foul { reg, value: v, by: self.writer, owner: self.owner });
            }
            if g == Group::Mode && self.writer == Writer::Rx && v & R30_AF_DAC == 0 {
                self.dac_offs += 1;
                if self.guard && self.click.is_none() {
                    self.click = Some(v);
                }
            }
            if g == Group::Mode && v == R30_RX && self.writer == Writer::Rx {
                self.rx_starts += 1;
            }
            self.by[g as usize] = self.writer;
            self.at[g as usize] = self.rx_starts;
        }
        self.r[reg as usize] = v;
    }

    pub fn read(&self, reg: u8) -> u16 {
        self.r[reg as usize & 0x7F]
    }

    pub fn by(&self, g: Group) -> Writer {
        self.by[g as usize]
    }

    /// Group `g` written since the last receive (re)start.
    pub fn fresh(&self, g: Group) -> bool {
        self.at[g as usize] == self.rx_starts
    }

    pub fn mode(&self) -> ChipMode {
        match self.r[0x30] {
            0 => ChipMode::Off,
            R30_AF_ONLY => ChipMode::AfOnly,
            R30_RX => ChipMode::Rx,
            R30_TX_MIC => ChipMode::TxMic,
            R30_TX_TONES => ChipMode::TxTones,
            R30_BEEP => ChipMode::Beep,
            v => ChipMode::Other(v),
        }
    }

    /// The AF DAC on (REG_30 bit 9): receiving, the AF stage alone, transmitting.
    pub fn dac(&self) -> bool {
        self.r[0x30] & R30_AF_DAC != 0
    }

    /// REG_47's route open (bits 11:8 not 0, muted): the chip's own audio is heard.
    pub fn route_open(&self) -> bool {
        self.r[0x47] >> 8 & 15 != 0
    }

    /// SQL-18.10 (decision 494): the chip's audio is open: it receives (REG_30 receive) and its own route is open or
    /// the shared stage carries something (`shared`: the speaker amp on, or the broadcast beside it).
    pub fn audio_open(&self, shared: bool) -> bool {
        self.mode() == ChipMode::Rx && (self.route_open() || shared)
    }

    /// Transmitting (with the mic or the tones).
    pub fn transmitting(&self) -> bool {
        matches!(self.mode(), ChipMode::TxMic | ChipMode::TxTones)
    }

    /// Either tone generator on (REG_70 bit 15 or 7): on air while transmitting.
    pub fn tones(&self) -> bool {
        self.r[0x70] & 0x8080 != 0
    }

    /// The FSK modem on (REG_58 bit 0).
    pub fn modem(&self) -> bool {
        self.r[0x58] & 1 != 0
    }

    /// DTMF detection on (REG_24 bit 5).
    pub fn dtmf(&self) -> bool {
        self.r[0x24] & 0x20 != 0
    }

    /// Whose set-ups the chip holds now, from the values and their writers: a generator on (its writer), the modem
    /// on (its writer), DTMF detection on (its writer).
    pub fn holders(&self) -> [Option<Writer>; 3] {
        [
            self.tones().then_some(self.by(Group::Tone)),
            self.modem().then_some(self.by(Group::Modem)),
            self.dtmf().then_some(self.by(Group::Dtmf)),
        ]
    }
}

/// A broken invariant, named for its rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broken {
    /// TX-49.5: keyed, a set-up that isn't transmit's is on the keyed chip (a decoder's tone, modem or detector).
    ToneUnderVoice { chip: u8 },
    /// TX-49.2: keyed, the keyed chip isn't transmit's in the table.
    KeyedNotTx { chip: u8 },
    /// TX-49.2: transmit owns a chip that isn't keyed, or a chip not keyed is left transmitting.
    TxLeft { chip: u8 },
    /// TX-49.3: a write by someone who didn't hold the register.
    Foul { chip: u8, foul: Foul },
    /// TX-49.2: a set-up left on a chip by someone who doesn't own it (two users' set-ups at once, or a user's
    /// left behind).
    NotOwners { chip: u8, by: Writer },
    /// SQL-18.10 (decision 494): a receive retune of a chip whose audio was open cleared REG_30 bit 9 (the click).
    Click { chip: u8, value: u16 },
}

/// The invariants that hold after every step, whatever happened before (TX-49.2 to TX-49.5, SQL-18.10). `keyed`:
/// the chip keyed now.
#[inline(never)]
pub fn check(own: &Owners, regs: &[Regs; 2], keyed: Option<u8>) -> Result<(), Broken> {
    for n in 0..2u8 {
        let r = &regs[n as usize];
        if let Some(foul) = r.foul {
            return Err(Broken::Foul { chip: n, foul });
        }
        if let Some(value) = r.click {
            return Err(Broken::Click { chip: n, value });
        }
        let owner = own.owner(n);
        if keyed == Some(n) {
            if owner != Use::Tx {
                return Err(Broken::KeyedNotTx { chip: n });
            }
            if r.dtmf() || r.holders().iter().flatten().any(|&w| w != Writer::Of(Use::Tx)) {
                return Err(Broken::ToneUnderVoice { chip: n });
            }
        } else if owner == Use::Tx || r.transmitting() {
            return Err(Broken::TxLeft { chip: n });
        }
        for &w in r.holders().iter().flatten() {
            if w != Writer::Of(owner) {
                return Err(Broken::NotOwners { chip: n, by: w });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
