//! What the BK4829 reads back, fuzzed (ferrite-fuzzkit): every reading the drivers decode from a register (RSSI,
//! noise, status, interrupts, the sub-tone scan, DTMF, FSK, the frequency scan) on any register values, as a
//! glitch on the 3-wire bus could give. No panic, every result inside its range.

use bk4829::vernier::{MAX_FREQ_MHZ, MAX_FREQ_WORD, MAX_XTAL_TRIM};
use bk4829::{scan_dhz, vernier_solve, Bk4829, Bus, VernierCache};
use ferrite_fuzzkit::Fuzz;

/// A chip whose registers read as the input's bytes, in turn.
struct Regs<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bus for Regs<'_> {
    fn write(&mut self, _reg: u8, _value: u16) {}
    fn read(&mut self, _reg: u8) -> u16 {
        let b = |i: usize| self.data.get(i % self.data.len().max(1)).copied().unwrap_or(0);
        let v = u16::from_le_bytes([b(self.at), b(self.at + 1)]);
        self.at += 2;
        v
    }
}

#[test]
fn fuzz_bk4829_readings() {
    Fuzz::new("bk4829_readings", 0xB482, 20_000).run(
        |r| {
            let n = r.len(64);
            let mut d = r.bytes(n);
            // the edges a scan or a status bit turns on
            for _ in 0..r.below(4) {
                if d.len() > 1 {
                    let i = r.below(d.len() - 1);
                    d[i..i + 2].copy_from_slice(&(r.edge(2) as u16).to_le_bytes());
                }
            }
            d
        },
        |data| {
            let mut bk = Bk4829::new(Regs { data, at: 0 });
            for _ in 0..4 {
                assert!(bk.rssi() <= 0x1FF);
                assert!((-160..=95).contains(&bk.rssi_dbm()));
                assert!(bk.noise() <= 0x7F);
                let _ = (bk.glitch(), bk.status(), bk.interrupts(), bk.freq(), bk.id());
                if let (Some(dhz), _) = bk.subtone_scan() {
                    assert!(dhz <= scan_dhz(0x1FFF));
                }
                assert!("0123456789ABCD*#".contains(bk.dtmf_code()));
                assert!(bk.dtmf_index() < 16);
                let _ = (bk.fsk_read(), bk.fsk_crc_ok(), bk.freq_scan_result());
            }
        },
    );
}

#[test]
fn fuzz_vernier_solve_and_cache() {
    const EDGES_MHZ: [u64; 8] = [
        0,
        5_199,
        18_000_000_000,
        52_000_005_000,
        144_175_506_250,
        432_175_506_250,
        1_300_000_005_000,
        MAX_FREQ_MHZ,
    ];
    const EDGES_3B: [u16; 6] = [0, 1, 599, 600, 22_656, u16::MAX];

    Fuzz::new("bk4829_vernier", 0x4829_003B, 5_000).run(
        |r| {
            let steps = 1 + r.below(24);
            let mut out = Vec::with_capacity(steps * 10);
            let mut base = if r.below(4) == 0 {
                EDGES_3B[r.below(EDGES_3B.len())]
            } else {
                r.u16()
            };
            for _ in 0..steps {
                if r.below(8) == 0 {
                    base = EDGES_3B[r.below(EDGES_3B.len())];
                }
                let mhz = match r.below(4) {
                    0 => EDGES_MHZ[r.below(EDGES_MHZ.len())].wrapping_add(r.below(20_000) as u64),
                    1 => r.below(1_350_000_000) as u64 * 1_000 + r.below(10_000) as u64,
                    _ => r.u64(),
                };
                out.extend_from_slice(&mhz.to_le_bytes());
                out.extend_from_slice(&base.to_le_bytes());
            }
            out
        },
        |data| {
            let mut cache = VernierCache::new();
            for chunk in data.as_chunks::<10>().0 {
                let mhz = u64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]);
                let base_3b = u16::from_le_bytes([chunk[8], chunk[9]]);
                let got = cache.get(mhz, base_3b);
                let direct = vernier_solve(mhz, base_3b);
                assert_eq!(got, direct);
                assert_eq!(cache.peek(mhz, base_3b), Some(direct));
                assert!(got.freq_word <= MAX_FREQ_WORD);
                assert!(got.reg3b <= base_3b);
                assert!(base_3b - got.reg3b <= MAX_XTAL_TRIM);
                if mhz <= MAX_FREQ_MHZ {
                    assert!(got.error_mhz.abs() <= 5_000, "mhz={mhz} base_3b={base_3b} got={got:?}");
                } else {
                    assert_eq!(got.error_mhz, i16::MIN);
                }
            }
        },
    );
}
