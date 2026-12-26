//! The owner table's own tests (TX-49.2 to TX-49.5): every claim, release and priority pair, each user's set-up
//! again after transmit, the bench test, a retune and an exclusive mode, and [`check`] on hand-made states. The
//! register model against the real chip recipes, the random sequences and the named regressions are in
//! `ferrite-radio` (`chipsim`), where the recipes are.

use super::*;
use std::vec::Vec;

fn held(n: u8, u: Use) -> Owners {
    let mut o = Owners::new();
    if u != Use::None {
        assert!(matches!(o.claim(n, u), Claim::SetUp(None)));
    }
    o
}

/// TX-49.3: every pair: `b` claims a chip `a` holds. Taken only by a higher rank, and then `a`'s off comes back.
#[test]
fn tx_49_3_every_claim_pair() {
    for a in USES {
        for b in USES {
            for n in 0..2u8 {
                let mut o = held(n, a);
                let got = o.claim(n, b);
                let want = if b == Use::None {
                    Claim::Refused
                } else if a == b {
                    Claim::Keep
                } else if a == Use::None || b.rank() > a.rank() {
                    Claim::SetUp(a.off())
                } else {
                    Claim::Refused
                };
                assert_eq!(got, want, "{b:?} claims chip {n} from {a:?}");
                let owner = if matches!(want, Claim::SetUp(_)) { b } else { a };
                assert_eq!(o.owner(n), owner, "{b:?} from {a:?}");
                assert_eq!(o.owner(n ^ 1), Use::None, "the other chip untouched");
            }
        }
    }
}

/// TX-49.3: the ranks: transmit over everything, the bench over FT8 receive, nobody last.
#[test]
fn tx_49_3_ranks() {
    assert!(Use::Tx.rank() > Use::FskBench.rank());
    assert!(Use::FskBench.rank() > Use::Ftx.rank());
    assert!(Use::Ftx.rank() > Use::None.rank());
}

/// TX-49.3: each user's off: the modem's for the bench; none for transmit (its unkey ends its own), FT8 receive or
/// nobody.
#[test]
fn tx_49_3_offs() {
    assert_eq!(Use::FskBench.off(), Some(Off::Fsk));
    assert_eq!(Use::Tx.off(), None);
    assert_eq!(Use::Ftx.off(), None);
    assert_eq!(Use::None.off(), None);
}

/// TX-49.3: every pair: `b` releases a chip `a` holds. Only the owner's release does anything, and it gives back
/// only its own off (transmit's only by `release_tx`); a chip asleep is kept, not ready, and nothing is written.
#[test]
fn tx_49_3_every_release_pair() {
    for a in USES {
        for b in USES {
            for awake in [true, false] {
                let mut o = held(1, a);
                let off = o.release(1, b, awake);
                if a == b && a != Use::None && a != Use::Tx {
                    if awake {
                        assert_eq!((off, o.owner(1)), (a.off(), Use::None), "{a:?} lets go");
                    } else {
                        assert_eq!((off, o.owner(1), o.ready(1)), (None, a, false), "{a:?} asleep");
                    }
                } else {
                    assert_eq!((off, o.owner(1), o.ready(1)), (None, a, a != Use::None), "{b:?} can't release {a:?}'s chip");
                }
            }
        }
    }
}

/// TX-49.2: a key-up takes a chip from every user, giving back that user's off, and the unkey frees it.
#[test]
fn tx_49_2_take_from_anyone_and_release() {
    for a in USES {
        let mut o = held(0, a);
        assert_eq!(o.take_tx(0), a.off(), "from {a:?}");
        assert_eq!((o.owner(0), o.mode(0), o.mode(1)), (Use::Tx, Mode::Tx, Mode::Rx));
        // a second key-up's claim (a crossband pass after a PTT) writes nothing more
        assert_eq!(o.take_tx(0), None);
        assert_eq!(o.release_tx(), Some((0, Off::Fsk)), "its tones off after the unkey");
        assert_eq!((o.owner(0), o.mode(0), o.ready(0)), (Use::None, Mode::Rx, false));
        assert_eq!(o.release_tx(), None, "once");
    }
}

/// TX-49.4: FT8 receive sets up again after a key-up on its chip: refused while keyed, set up (nothing to turn
/// off: the unkey left nothing) the first tick after.
#[test]
fn tx_49_4_each_user_again_after_tx() {
    let d = Use::Ftx;
    let mut o = held(1, d);
    assert_eq!(step(&mut o, d, [false, true], [true; 2]), [Act::Idle, Act::Keep]);
    assert_eq!(o.take_tx(1), d.off());
    assert_eq!(step(&mut o, d, [false, true], [true; 2]), [Act::Idle, Act::Wait], "{d:?} waits while keyed");
    o.release_tx();
    assert_eq!(step(&mut o, d, [false, true], [true; 2]), [Act::Idle, Act::SetUp(None)], "{d:?} again");
    assert_eq!(step(&mut o, d, [false, true], [true; 2]), [Act::Idle, Act::Keep]);
}

/// TX-49.4: FT8 receive sets up again after the bench's FSK test had its chip (TERM-43).
#[test]
fn tx_49_4_each_user_again_after_the_bench() {
    let d = Use::Ftx;
    let mut o = held(0, d);
    assert_eq!(o.claim(0, Use::FskBench), Claim::SetUp(d.off()));
    assert_eq!(step(&mut o, d, [true, false], [true; 2])[0], Act::Wait);
    assert_eq!(o.release(0, Use::FskBench, true), Some(Off::Fsk));
    assert_eq!(step(&mut o, d, [true, false], [true; 2])[0], Act::SetUp(None));
}

/// TX-49.4: a retune, a wake or the frame's end makes the owner set up again; transmit isn't touched.
#[test]
fn tx_49_4_retune_wake() {
    let d = Use::Ftx;
    let mut o = held(0, d);
    o.retuned(0);
    assert_eq!(o.claim(0, d), Claim::SetUp(None));
    o.retuned(1); // the other chip: nothing
    assert_eq!(o.claim(0, d), Claim::Keep);
    o.again(0, Use::Tx); // not its owner: nothing
    assert_eq!(o.claim(0, d), Claim::Keep);
    o.again(0, d);
    assert_eq!(o.claim(0, d), Claim::SetUp(None));
    let mut o = held(0, Use::Tx);
    o.retuned(0);
    assert!(o.ready(0));
    let mut o = held(0, Use::FskBench);
    o.retuned(0);
    assert!(!o.ready(0), "sets up again after a retune (TERM-43)");
}

/// A user moving chips: the old one let go (its own off) in the same step as the new one is claimed.
#[test]
fn step_moves_chips() {
    let d = Use::FskBench;
    let mut o = Owners::new();
    assert_eq!(step(&mut o, d, [true, false], [true; 2]), [Act::SetUp(None), Act::Idle]);
    assert_eq!(step(&mut o, d, [false, true], [true; 2]), [Act::Off(d.off().unwrap()), Act::SetUp(None)]);
    assert_eq!((o.owner(0), o.owner(1)), (Use::None, d));
    // its chip asleep: kept, nothing written, let go when awake
    assert_eq!(step(&mut o, d, [false, false], [true, false]), [Act::Idle, Act::Idle]);
    assert_eq!(o.owner(1), d);
    assert_eq!(step(&mut o, d, [false, false], [true, true]), [Act::Idle, Act::Off(d.off().unwrap())]);
    assert_eq!(o.owner(1), Use::None);
}

fn regs() -> [Regs; 2] {
    [Regs::new(), Regs::new()]
}

/// TX-49.3: the model's write rule: REG_30 is the receive path's but while transmit owns the chip; the tone and
/// modem registers only the owner's.
#[test]
fn tx_49_3_model_write_rule() {
    let mut r = Regs::new();
    r.write(0x30, R30_RX);
    r.write(0x47, 0); // the audio route: anyone's
    assert_eq!(r.foul, None);
    r.write(0x70, 0xC5C5); // the receive path never writes the generators
    assert_eq!(r.foul.map(|f| f.reg), Some(0x70));
    let mut r = Regs::new();
    (r.owner, r.writer) = (Use::FskBench, Writer::Of(Use::FskBench));
    r.write(0x58, 0x00C1);
    r.write(0x70, 0x00AC);
    assert_eq!(r.foul, None);
    r.write(0x30, R30_TX_MIC); // a decoder never writes REG_30
    assert!(r.foul.is_some());
    let mut r = Regs::new();
    (r.owner, r.writer) = (Use::Tx, Writer::Rx);
    r.write(0x30, R30_RX); // a receive tune of a keyed chip
    assert!(r.foul.is_some());
}

/// The model reads REG_30, REG_70, REG_58 and REG_24 as the chip is left.
#[test]
fn model_reads() {
    let mut r = Regs::new();
    r.writer = Writer::Rx;
    for (v, m) in [(0, ChipMode::Off), (R30_AF_ONLY, ChipMode::AfOnly), (R30_RX, ChipMode::Rx), (R30_BEEP, ChipMode::Beep), (0x1234, ChipMode::Other(0x1234))] {
        r.write(0x30, v);
        assert_eq!(r.mode(), m);
        assert!(!r.transmitting());
    }
    r.owner = Use::Tx;
    r.writer = Writer::Of(Use::Tx);
    for (v, m) in [(R30_TX_MIC, ChipMode::TxMic), (R30_TX_TONES, ChipMode::TxTones)] {
        r.write(0x30, v);
        assert_eq!(r.mode(), m);
        assert!(r.transmitting());
    }
    assert_eq!(r.holders(), [None; 2]);
    r.write(0x70, 0x9700);
    assert!(r.tones());
    r.write(0x70, 0x0045);
    assert!(!r.tones(), "a gain without its enable bit is off");
    r.write(0x70, 0x00C5);
    r.write(0x58, 0x00C1);
    assert_eq!(r.holders(), [Some(Writer::Of(Use::Tx)), Some(Writer::Of(Use::Tx))]);
    assert_eq!(r.foul, None);
}

fn state(owner: [Use; 2]) -> (Owners, [Regs; 2]) {
    let mut o = Owners::new();
    for n in 0..2u8 {
        if owner[n as usize] != Use::None {
            o.claim(n, owner[n as usize]);
        }
    }
    let mut r = regs();
    for n in 0..2 {
        r[n].owner = owner[n];
    }
    (o, r)
}

/// TX-49.1 (Nov 28): a received tone left on the keyed chip is a broken state.
#[test]
fn tx_49_1_check_tone_under_the_voice() {
    let (o, mut r) = state([Use::Tx, Use::None]);
    r[0].by[Group::Tone as usize] = Writer::Of(Use::FskBench);
    r[0].r[0x70] = 0x00AC;
    assert_eq!(check(&o, &r, Some(0)), Err(Broken::ToneUnderVoice { chip: 0 }));
    // transmit's own end tone is fine
    r[0].by[Group::Tone as usize] = Writer::Of(Use::Tx);
    r[0].r[0x70] = 0x9700;
    assert_eq!(check(&o, &r, Some(0)), Ok(()));
}

/// TX-49.2: keyed on a chip the table doesn't give transmit, transmit owning a chip not keyed, a chip left
/// transmitting after the unkey, a set-up that isn't the owner's.
#[test]
fn tx_49_2_check_states() {
    let (o, r) = state([Use::Ftx, Use::None]);
    assert_eq!(check(&o, &r, Some(0)), Err(Broken::KeyedNotTx { chip: 0 }));
    let (o, r) = state([Use::None, Use::Tx]);
    assert_eq!(check(&o, &r, None), Err(Broken::TxLeft { chip: 1 }));
    let (o, mut r) = state([Use::None, Use::None]);
    r[1].r[0x30] = R30_TX_TONES;
    assert_eq!(check(&o, &r, None), Err(Broken::TxLeft { chip: 1 }));
    let (o, mut r) = state([Use::Ftx, Use::None]);
    r[0].by[Group::Modem as usize] = Writer::Of(Use::FskBench);
    r[0].r[0x58] = 1;
    assert_eq!(check(&o, &r, None), Err(Broken::NotOwners { chip: 0, by: Writer::Of(Use::FskBench) }));
}

/// Every claim, release, retune and again in random order keeps the table's own laws: at most one owner per chip
/// (by construction), a release changes only its own chip's entry, transmit's entry only by `take_tx` and
/// `release_tx`, and `ready` only with an owner.
#[test]
fn table_laws_random() {
    let mut seed = 0x5EED_0492u64;
    let mut rnd = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    for _ in 0..2000 {
        let mut o = Owners::new();
        let mut log = Vec::new();
        for _ in 0..60 {
            let (n, u) = (rnd(2) as u8, USES[rnd(USES.len() as u64) as usize]);
            let before = o;
            let op = rnd(6);
            log.push((op, n, u));
            match op {
                0 => {
                    o.claim(n, u);
                }
                1 => {
                    o.release(n, u, rnd(2) == 0);
                }
                2 => o.retuned(n),
                3 => {
                    o.take_tx(n);
                }
                4 => {
                    o.release_tx();
                }
                _ => o.again(n, u),
            }
            for c in 0..2u8 {
                assert!(!o.ready(c) || o.owner(c) != Use::None, "{log:?}");
                let tx_moved = (before.owner(c) == Use::Tx) != (o.owner(c) == Use::Tx);
                assert!(!tx_moved || op == 3 || op == 4 || (op == 0 && u == Use::Tx), "{log:?}");
                if op <= 1 && c != n {
                    assert_eq!(before.owner(c), o.owner(c), "{log:?}");
                }
            }
        }
    }
}

/// SQL-18.10 (decision 494): under the receive path's guard (audio open), a REG_30 write that clears the AF DAC bit
/// is a click; receive's own steps (0x0200, then receive) aren't; nor is transmit's (out of the rule), nor a write
/// without the guard (audio closed: the full order).
#[test]
fn sql_18_10_model_click() {
    let mut r = Regs::new();
    r.write(0x30, R30_RX);
    r.write(0x47, 0x6142); // route open
    assert!(r.dac() && r.route_open() && r.audio_open(false));
    r.guard = r.audio_open(false);
    r.write(0x30, R30_AF_ONLY);
    r.write(0x30, R30_RX);
    assert_eq!(r.click, None);
    r.write(0x30, 0);
    assert_eq!(r.click, Some(0));
    let (o, mut rs) = (Owners::new(), regs());
    rs[1] = r;
    assert_eq!(check(&o, &rs, None), Err(Broken::Click { chip: 1, value: 0 }));
    // muted, nothing shared: closed, no guard
    let mut r = Regs::new();
    r.write(0x30, R30_RX);
    r.write(0x47, 0x6042);
    assert!(!r.audio_open(false) && r.audio_open(true));
    r.guard = r.audio_open(false);
    r.write(0x30, 0);
    assert_eq!(r.click, None);
    // transmit's steps under a guard left on: not the receive path's
    let mut r = Regs::new();
    (r.guard, r.owner, r.writer) = (true, Use::Tx, Writer::Of(Use::Tx));
    r.write(0x30, 0);
    assert_eq!(r.click, None);
}
