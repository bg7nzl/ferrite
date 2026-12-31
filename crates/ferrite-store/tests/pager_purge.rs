//! The purge of the pager names' sector when the pager was removed: a chip with names stored loses the sector at
//! the first start that loads settings, and a mark at its start says it is done. An erase the chip refuses leaves
//! no mark, so the next start tries again.

use ferrite_app::data::NoData;
use ferrite_app::settings::Settings;
use ferrite_app::App;
use ferrite_core::layout::PAGER_NAMES;
use ferrite_store::sim::SimFlash;
use ferrite_store::{FlashStore, Nor, NorError, Result};

type Store = FlashStore<SimFlash, NoData>;

const MARK: [u8; 4] = [0xF0, 0xF1, 0xF2, 0xF3];

/// A chip with a settings record and the pager names' sector full of names.
fn seeded() -> SimFlash {
    let set: &'static mut Settings = Box::leak(Box::new(Settings::DEFAULT));
    let s: Store = FlashStore::mount(SimFlash::new(), NoData);
    assert!(s.save(&App::new(set)));
    let mut f = s.into_parts().0;
    let at = SimFlash::at(PAGER_NAMES.start);
    f.mem[at..at + PAGER_NAMES.len() as usize].fill(0x5A);
    f
}

#[test]
fn pager_names_erased_once() {
    let s: Store = FlashStore::mount(seeded(), NoData);
    let mut loaded = Settings::DEFAULT;
    assert!(s.load_settings(&mut loaded));
    let mut f = s.into_parts().0;
    let at = SimFlash::at(PAGER_NAMES.start);
    assert_eq!(f.mem[at..at + 4], MARK, "the mark");
    assert!(f.mem[at + 16..at + PAGER_NAMES.len() as usize].iter().all(|&b| b == 0xFF), "the names are erased");

    // A byte written there later stays: the mark means the sector is not erased again.
    f.mem[at + 64] = 0x7E;
    let s: Store = FlashStore::mount(f, NoData);
    let mut again = Settings::DEFAULT;
    assert!(s.load_settings(&mut again));
    let f = s.into_parts().0;
    assert_eq!(f.mem[at + 64], 0x7E, "a second start did not erase the sector again");
}

/// A flash that refuses to erase the pager names' sector.
struct NoPurge(SimFlash);

impl Nor for NoPurge {
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result {
        self.0.read(addr, buf)
    }
    fn start_program(&mut self, addr: u32, data: &[u8]) -> Result {
        self.0.start_program(addr, data)
    }
    fn start_erase(&mut self, addr: u32) -> Result {
        if addr == PAGER_NAMES.start {
            return Err(NorError);
        }
        self.0.start_erase(addr)
    }
    fn busy(&mut self) -> Result<bool> {
        self.0.busy()
    }
    async fn pause() {}
}

#[test]
fn pager_names_erased_again_after_a_refused_erase() {
    let s: FlashStore<NoPurge, NoData> = FlashStore::mount(NoPurge(seeded()), NoData);
    let mut loaded = Settings::DEFAULT;
    assert!(s.load_settings(&mut loaded));
    let f = s.into_parts().0.0;
    let at = SimFlash::at(PAGER_NAMES.start);
    assert!(f.mem[at..at + PAGER_NAMES.len() as usize].iter().all(|&b| b == 0x5A), "the refused erase left the names");

    // The next start, on a chip that answers, erases them: nothing said the purge was done.
    let s: Store = FlashStore::mount(f, NoData);
    let mut again = Settings::DEFAULT;
    assert!(s.load_settings(&mut again));
    let f = s.into_parts().0;
    assert_eq!(f.mem[at..at + 4], MARK);
    assert!(f.mem[at + 16..at + PAGER_NAMES.len() as usize].iter().all(|&b| b == 0xFF));
}
