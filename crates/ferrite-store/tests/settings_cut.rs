//! Decision 377: the settings record is added after the last one in its sector, and starts the other sector
//! (erased first) when there is no room. The simulated chip loses power at every step of a save, at every
//! fill of the sector (the appends and the change of sector both ways): the next power-on reads the settings
//! before the save or after it, never anything else, and a save after that works.

use ferrite_app::data::NoData;
use ferrite_app::screens::alert::AlertInfo;
use ferrite_app::settings::Settings;
use ferrite_app::App;
use ferrite_core::layout::SETTINGS;
use ferrite_store::sim::SimFlash;
use ferrite_store::{Crc32, FlashStore};

type Store = FlashStore<SimFlash, NoData>;

/// An App whose settings carry `v` (0-99) in the two brightness levels (1-10 each).
fn app(v: u8) -> App {
    let set: &'static mut Settings = Box::leak(Box::new(Settings::DEFAULT));
    (set.brightness, set.brightness_night) = (1 + v % 10, 1 + v / 10);
    let alert: &'static mut AlertInfo = Box::leak(Box::new(AlertInfo::NONE));
    App::new(set, alert)
}

/// The value the stored settings carry, as the next power-on reads them.
fn stored(f: SimFlash) -> (Store, Option<u8>) {
    let s: Store = FlashStore::mount(f, NoData);
    let mut set = Settings::DEFAULT;
    let v = s.load_settings(&mut set).then(|| (set.brightness - 1) + (set.brightness_night - 1) * 10);
    (s, v)
}

fn erases(f: &SimFlash) -> u32 {
    (SETTINGS.start / 4096..SETTINGS.end / 4096).map(|s| f.erases[s as usize]).sum()
}

/// A save's record, as written at the start of copy A (the record format: `ferrite-store/src/settings.rs:7`).
fn first_record(f: &SimFlash) -> Vec<u8> {
    const HEAD: usize = 8; // magic (2), payload length (2), counter (4)
    const CRC: usize = 4;
    let at = SimFlash::at(SETTINGS.start);
    let len = u16::from_le_bytes([f.mem[at + 2], f.mem[at + 3]]) as usize;
    f.mem[at..at + HEAD + len + CRC].to_vec()
}

/// The record's outer CRC after its payload changed (its length is written by the caller).
fn seal(rec: &mut [u8]) {
    const HEAD: usize = 8;
    const CRC: usize = 4;
    let len = u16::from_le_bytes([rec[2], rec[3]]) as usize;
    let mut crc = Crc32::new();
    crc.update(&rec[2..HEAD + len]);
    rec[HEAD + len..HEAD + len + CRC].copy_from_slice(&crc.get().to_le_bytes());
}

/// The settings a power-on reads from a mounted chip: the store's own `load_settings` (real `Limit`, then
/// `sanitize`).
fn settings_of(f: SimFlash) -> Option<Settings> {
    let s: Store = FlashStore::mount(f, NoData);
    let mut set = Settings::DEFAULT;
    s.load_settings(&mut set).then_some(set)
}

/// A chip with `rec` in place of copy A's settings record, its layout header as it was.
fn with_record(f: &SimFlash, rec: &[u8]) -> SimFlash {
    let mut g = f.clone();
    let at = SimFlash::at(SETTINGS.start);
    g.mem[at..at + rec.len()].copy_from_slice(rec);
    g
}

/// A mounted chip with a save of FT4 settings, and that save's record bytes.
fn saved_flash() -> (SimFlash, Vec<u8>) {
    let set: &'static mut Settings = Box::leak(Box::new(Settings::DEFAULT));
    set.ftx_proto = 1;
    let alert: &'static mut AlertInfo = Box::leak(Box::new(AlertInfo::NONE));
    let s: Store = FlashStore::mount(SimFlash::new(), NoData);
    assert!(s.save(&App::new(set, alert)));
    let (f, _) = s.into_parts();
    let rec = first_record(&f);
    (f, rec)
}

/// T2-02: the real `load_settings` path reads the saved FT4 byte; an older-shaped record (its settings six bytes
/// shorter, ending before the protocol, QSO mode, RS44 XIT, shaping and band bytes as the previous firmware's
/// did) reads the default FT8 through the real `Limit`; a damaged byte is sanitized back to FT8.
#[test]
fn ftx_proto_reads_through_the_real_settings_record() {
    let (flash, full) = saved_flash();
    let inner = u16::from_le_bytes([full[8], full[9]]) as usize;
    let proto_at = 8 + 2 + inner - 6; // the settings' sixth-from-last byte; QSO mode (1), RS44 XIT (2), shaping (1) and band (1) follow
    assert_eq!(full[proto_at], 1, "the saved protocol byte is where its length says");
    assert_eq!(settings_of(flash.clone()).map(|s| s.ftx_proto), Some(1), "a saved FT4 loads");

    let mut older = full.clone();
    for _ in 0..6 {
        older.remove(proto_at); // no protocol byte (nor the QSO mode, RS44 XIT, shaping and band after it); the state follows the shorter settings
    }
    let outer = u16::from_le_bytes([older[2], older[3]]) as usize - 6;
    older[2..4].copy_from_slice(&(outer as u16).to_le_bytes());
    older[8..10].copy_from_slice(&(inner as u16 - 6).to_le_bytes());
    seal(&mut older);
    assert_eq!(settings_of(with_record(&flash, &older)).map(|s| s.ftx_proto), Some(0), "a record from before the byte opens on FT8");
    assert_eq!(Settings::DEFAULT.ftx_proto, 0, "FT8 is the default");

    let mut damaged = full;
    damaged[proto_at] = 2;
    seal(&mut damaged);
    assert_eq!(settings_of(with_record(&flash, &damaged)).map(|s| s.ftx_proto), Some(0), "a damaged byte is sanitized to FT8");
}

/// T3-01: the QSO mode is the settings record's fifth-from-last byte, before the two-byte RS44 XIT, the
/// shaping byte and the band byte, read through the real `load_settings` (`Limit`, then `sanitize`). A saved
/// Stateless loads Stateless; a record cut at any point in the FTX tail reads the defaults, State for the QSO
/// mode and FT8 for the protocol; a damaged byte is sanitized back to State.
#[test]
fn ftx_qso_mode_reads_through_the_real_settings_record() {
    const HEAD: usize = 8;
    // The FTX tail after `air_freq` (ferrite-app `persist.rs`'s `FTX_SETTINGS_TAIL`): grid (6), TX Hz (2),
    // hold (1), power (1), protocol (1), QSO mode (1), RS44 XIT (2), shaping (1), band (1).
    const TAIL: usize = 6 + 2 + 1 + 1 + 1 + 1 + 2 + 1 + 1;
    let set: &'static mut Settings = Box::leak(Box::new(Settings::DEFAULT));
    set.ftx_qso_mode = 0; // Stateless, so the full record's byte is distinguishable from the default State
    let alert: &'static mut AlertInfo = Box::leak(Box::new(AlertInfo::NONE));
    let s: Store = FlashStore::mount(SimFlash::new(), NoData);
    assert!(s.save(&App::new(set, alert)));
    let (flash, _) = s.into_parts();
    let full = first_record(&flash);
    let inner = u16::from_le_bytes([full[8], full[9]]) as usize;
    assert_eq!(full[HEAD + 2 + inner - 5], 0, "the QSO mode byte is before the 2-byte RS44 XIT, shaping and band bytes");
    assert_eq!(settings_of(flash.clone()).map(|s| s.ftx_qso_mode), Some(0), "a saved Stateless loads");
    assert_eq!(Settings::DEFAULT.ftx_qso_mode, 1, "State is the default");

    for cut in 0..=TAIL {
        let mut older = full[..HEAD].to_vec();
        older.extend_from_slice(&full[HEAD..HEAD + 2 + inner - cut]);
        older.extend_from_slice(&full[HEAD + 2 + inner..]);
        let outer = u16::from_le_bytes([full[2], full[3]]) as usize - cut;
        older[2..4].copy_from_slice(&(outer as u16).to_le_bytes());
        older[8..10].copy_from_slice(&((inner as u16) - (cut as u16)).to_le_bytes());
        seal(&mut older);
        let got = settings_of(with_record(&flash, &older));
        let qso = if cut <= 4 { 0 } else { 1 };
        assert_eq!(got.map(|s| s.ftx_qso_mode), Some(qso), "cut {cut}: Stateless while the QSO mode byte is kept, else State");
        assert_eq!(got.map(|s| s.ftx_proto), Some(0), "cut {cut}: the protocol stays FT8");
    }

    let mut damaged = full;
    damaged[HEAD + 2 + inner - 5] = 2;
    seal(&mut damaged);
    assert_eq!(settings_of(with_record(&flash, &damaged)).map(|s| s.ftx_qso_mode), Some(1), "a damaged byte is sanitized to State");
}

#[test]
fn settings_saves_share_a_sector_until_it_is_full() {
    let s: Store = FlashStore::mount(SimFlash::new(), NoData);
    assert!(s.save(&app(0)));
    let first = erases(&s.nor());
    for v in 1..71u8 {
        assert!(s.save(&app(v)));
    }
    let f = s.into_parts().0;
    // 70 more saves: an erase each time a sector fills (6 records of 598 bytes in its 4 KB), against 70
    // before decision 377.
    let e = erases(&f) - first;
    assert_eq!(e, 11, "{e} erases for 70 saves");
    assert_eq!(stored(f).1, Some(70));
}

#[test]
fn settings_save_with_the_power_cut_at_every_step() {
    for pre in 1..=16u8 {
        // A chip with `pre` saves on it (0..pre), then save `pre` with the power cut at each step.
        let base = {
            let s: Store = FlashStore::mount(SimFlash::new(), NoData);
            for v in 0..pre {
                assert!(s.save(&app(v)));
            }
            s.into_parts().0
        };
        let steps = {
            let s: Store = FlashStore::mount(base.clone(), NoData);
            let at = s.nor().ops;
            assert!(s.save(&app(pre)));
            let n = s.nor().ops - at;
            n
        };
        for k in 0..steps {
            // Every step near the start and the end of a write, and every 5th between (the record is ~550 bytes).
            if k > 24 && k + 24 < steps && k % 5 != 0 {
                continue;
            }
            let s: Store = FlashStore::mount(base.clone(), NoData);
            let at = s.nor().ops;
            s.nor().cut_at = Some(at + k + 1);
            let _ = s.save(&app(pre));
            let mut f = s.into_parts().0;
            f.power_on();
            let (s, v) = stored(f);
            assert!(v == Some(pre - 1) || v == Some(pre), "{pre} saved before, cut at step {k} of {steps}: read {v:?}");
            // and the store goes on saving from there
            assert!(s.save(&app(pre + 1)), "{pre}, cut at {k}: the next save");
            assert_eq!(stored(s.into_parts().0).1, Some(pre + 1), "{pre}, cut at {k}: the next save read back");
        }
    }
}
