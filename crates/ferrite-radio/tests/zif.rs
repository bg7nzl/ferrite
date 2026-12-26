//! Zero-IF baseband receive: the register sequence `tune_zif` writes, and `zif_off` restoring stock IF and AFC.

use bk4829::{reg, AfOut, Bk4829, Bus};
use ferrite_radio::chip::{sleep_begin, tune_zif, zif_enter, zif_off, zif_owes, zif_restore, ZifMask, DATA_RX_AF};

struct Regs {
    regs: [u16; 128],
    writes: Vec<(u8, u16)>,
}

impl Bus for Regs {
    fn write(&mut self, reg: u8, value: u16) {
        self.writes.push((reg, value));
        self.regs[reg as usize] = value;
    }
    fn read(&mut self, reg: u8) -> u16 {
        self.regs[reg as usize]
    }
}

#[test]
fn tune_zif_then_off_restores_stock_if() {
    let mut r = Regs { regs: [0; 128], writes: Vec::new() };
    r.regs[reg::IF as usize] = bk4829::IF_NORMAL;
    r.regs[reg::AFC as usize] = bk4829::AFC_RESET;
    r.regs[reg::FUNC as usize] = 1; // AM bit, FM must clear it
    // 145.500 MHz in 10 Hz units. The driver stores Hz / 10.
    {
        let mut bk = Bk4829::new(&mut r);
        tune_zif(&mut bk, 14_550_000);
    }
    assert_eq!(r.regs[reg::LDO as usize], bk4829::LDO_RX);
    assert_eq!(r.regs[reg::POWER as usize], 0xBFF1);
    assert_eq!(r.regs[reg::FREQ_LO as usize], 0x03F0);
    assert_eq!(r.regs[reg::FREQ_HI as usize], 0x00DE);
    assert_eq!(r.regs[reg::RF_FILTER as usize], 0x4008, "narrow");
    assert_eq!(r.regs[reg::FUNC as usize] & 1, 0, "FM, not AM");
    assert_eq!(r.regs[reg::AF_FILTERS as usize], DATA_RX_AF);
    assert_eq!(r.regs[reg::IF as usize], 0);
    assert_eq!(r.regs[reg::AFC as usize], 0x4692, "AFC off, other reset bits kept");
    assert_eq!(r.regs[reg::SQ_RSSI as usize], 0);
    assert_eq!(r.regs[reg::SQ_NOISE as usize], 0x7F7F);
    assert_eq!(r.regs[reg::SQ_GLITCH_OPEN as usize] & 0xFF, 255);
    assert_eq!(r.regs[reg::SQ_GLITCH_CLOSE as usize] & 0xFF, 255);
    assert_eq!(r.regs[reg::AF_GAIN as usize], bk4829::AF_GAIN_RX);
    assert_eq!(r.regs[reg::AF_OUT as usize], 0x6542);
    assert_eq!(*r.writes.last().unwrap(), (reg::AF_OUT, 0x6542));
    // Raw(5) is the same word the driver writes for that route.
    let mut check = Regs { regs: [0; 128], writes: Vec::new() };
    Bk4829::new(&mut check).af_out(AfOut::Raw(5));
    assert_eq!(check.regs[reg::AF_OUT as usize], 0x6542);

    {
        let mut bk = Bk4829::new(&mut r);
        zif_off(&mut bk);
    }
    assert_eq!(r.regs[reg::IF as usize], bk4829::IF_NORMAL);
    assert_eq!(r.regs[reg::AFC as usize], bk4829::AFC_RESET);
}

fn stock_regs() -> Regs {
    let mut r = Regs { regs: [0; 128], writes: Vec::new() };
    r.regs[reg::IF as usize] = bk4829::IF_NORMAL;
    r.regs[reg::AFC as usize] = bk4829::AFC_RESET;
    r
}

#[test]
fn hf2_zif_mask_restores_each_entered_chip() {
    // Two chips enter zero-IF in turn; the record must keep both, not only the last downlink's chip.
    let (mut uhf, mut vhf) = (stock_regs(), stock_regs());
    let mut mask: ZifMask = 0;
    {
        let mut bk = Bk4829::new(&mut uhf);
        tune_zif(&mut bk, 43_550_000);
    }
    mask = zif_enter(mask, 0);
    {
        let mut bk = Bk4829::new(&mut vhf);
        tune_zif(&mut bk, 14_550_000);
    }
    mask = zif_enter(mask, 1);
    assert!(zif_owes(mask, 0), "the first chip stays recorded, not just the last");
    assert!(zif_owes(mask, 1));
    assert_eq!(uhf.regs[reg::IF as usize], 0);
    assert_eq!(vhf.regs[reg::IF as usize], 0);
    assert_eq!(uhf.regs[reg::AFC as usize] & 1 << 4, 1 << 4);
    assert_eq!(vhf.regs[reg::AFC as usize] & 1 << 4, 1 << 4);

    // Restoring the chip entered last must not stand in for the first one.
    {
        let mut bk = Bk4829::new(&mut vhf);
        assert!(zif_restore(&mut bk, &mut mask, 1));
    }
    assert!(!zif_owes(mask, 1));
    assert!(zif_owes(mask, 0));
    assert_eq!(uhf.regs[reg::IF as usize], 0, "the first chip is still in zero-IF");
    assert_eq!(uhf.regs[reg::AFC as usize] & 1 << 4, 1 << 4);
    assert_eq!(vhf.regs[reg::IF as usize], bk4829::IF_NORMAL);
    assert_eq!(vhf.regs[reg::AFC as usize], bk4829::AFC_RESET);

    {
        let mut bk = Bk4829::new(&mut uhf);
        assert!(zif_restore(&mut bk, &mut mask, 0));
    }
    assert_eq!(mask, 0);
    assert_eq!(uhf.regs[reg::IF as usize], bk4829::IF_NORMAL);
    assert_eq!(uhf.regs[reg::AFC as usize], bk4829::AFC_RESET);
}

#[test]
fn hf2_zif_mask_survives_idle_and_down_change() {
    // Chip 0 is the downlink in zero-IF; the downlink then moves to chip 1, which also enters zero-IF.
    let (mut old_down, mut new_down) = (stock_regs(), stock_regs());
    let mut mask: ZifMask = 0;
    {
        let mut bk = Bk4829::new(&mut old_down);
        tune_zif(&mut bk, 43_550_000);
    }
    let mut down: Option<u8> = Some(0);
    mask = zif_enter(mask, down.unwrap());
    {
        let mut bk = Bk4829::new(&mut new_down);
        tune_zif(&mut bk, 14_550_000);
    }
    down = Some(1);
    mask = zif_enter(mask, down.unwrap());
    // The pass list (SAT_IDLE) has no current downlink, but the old chip must still be owed a restore.
    down = None;
    assert_eq!(down, None);
    assert!(zif_owes(mask, 0), "the old downlink was not lost when the downlink moved");
    assert!(zif_owes(mask, 1));

    // Restoring a chip the current downlink no longer names clears only that chip's mark.
    {
        let mut bk = Bk4829::new(&mut old_down);
        assert!(zif_restore(&mut bk, &mut mask, 0));
    }
    assert!(!zif_owes(mask, 0));
    assert!(zif_owes(mask, 1), "the other entered chip stays owed");
    assert_eq!(old_down.regs[reg::IF as usize], bk4829::IF_NORMAL);
    assert_eq!(old_down.regs[reg::AFC as usize], bk4829::AFC_RESET);
    assert_eq!(new_down.regs[reg::IF as usize], 0);

    let writes = new_down.writes.len();
    {
        let mut bk = Bk4829::new(&mut new_down);
        assert!(zif_restore(&mut bk, &mut mask, 1));
    }
    assert_eq!(mask, 0);
    assert_eq!(new_down.regs[reg::IF as usize], bk4829::IF_NORMAL);
    assert_eq!(new_down.regs[reg::AFC as usize], bk4829::AFC_RESET);
    assert!(new_down.writes.len() > writes);
    // A second restore of an empty set writes nothing.
    let writes = new_down.writes.len();
    {
        let mut bk = Bk4829::new(&mut new_down);
        assert!(!zif_restore(&mut bk, &mut mask, 1));
    }
    assert_eq!(new_down.writes.len(), writes);
}

#[test]
fn hf2_zif_off_restores_if_and_afc_after_sleep() {
    let mut r = stock_regs();
    {
        let mut bk = Bk4829::new(&mut r);
        tune_zif(&mut bk, 43_550_000);
    }
    {
        let mut bk = Bk4829::new(&mut r);
        sleep_begin(&mut bk);
    }
    // PWR-21's sleep clears REG_30 and (after the settle) REG_37; it does not put IF or AFC back.
    assert_eq!(r.regs[reg::IF as usize], 0, "sleep leaves zero-IF in place");
    assert_eq!(r.regs[reg::AFC as usize] & 1 << 4, 1 << 4, "sleep leaves AFC off in place");

    let mut mask: ZifMask = zif_enter(0, 0);
    {
        let mut bk = Bk4829::new(&mut r);
        assert!(zif_restore(&mut bk, &mut mask, 0));
    }
    assert_eq!(mask, 0);
    assert_eq!(r.regs[reg::IF as usize], bk4829::IF_NORMAL);
    assert_eq!(r.regs[reg::AFC as usize], bk4829::AFC_RESET);
}
