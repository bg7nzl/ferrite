//! Zero-IF baseband receive: the register sequence `tune_zif` writes, and `zif_off` restoring stock IF and AFC.

use bk4829::{reg, AfOut, Bk4829, Bus};
use ferrite_radio::chip::{tune_zif, zif_off, DATA_RX_AF};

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
