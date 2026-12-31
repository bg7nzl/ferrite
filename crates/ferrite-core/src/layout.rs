//! The SPI flash map, layout version 4 (`docs/firmware-design.md`, "SPI flash layout"; the developer page
//! `docs/dev/spi-flash.html`). The addresses are constants: no region table at runtime. A layout or record-format
//! change is migrated by Ferrite Console during an update (LINK-59 – LINK-62): it reads the old layout's data over
//! the link, keeps it on the PC, translates it, writes the new layout and stamps its version in the layout header
//! last. A firmware that finds another layout's header leaves the data alone (UPD-16).
//!
//! Ferrite writes only inside [`WRITABLE`]: the data range less factory calibration and the bootloader's update
//! area, so neither can be written by any bug above the flash driver (uradio `w25q`), which refuses everything
//! else. The first 64 KB block holds calibration, so it is only ever erased a 4 KB sector at a time (INST-7: the
//! driver has no block erase at all). Layout 4 gives the stock bootloader's fonts and the first two SSTV slots to
//! [`MAP`]; the fonts come back from the install backup before the stock bootloader is used again.

use core::ops::Range;

/// The layout this firmware stores. 3 was the fixed map of decision 333; 2 was the fixed map of Oct 4, 2026 (its
/// header at [`V2_HEADER`]); 1 was never released.
pub const LAYOUT_VERSION: u16 = 4;

/// The layout header: magic, layout version, the installer's bytes, CRC (ferrite-store `store`).
pub const LAYOUT_HEADER: Range<u32> = 0x00_0000..0x00_1000;
/// Settings and slots, copies A and B.
pub const SETTINGS: Range<u32> = 0x00_1000..0x00_3000;
/// User trims (CAL-17): two alternating copies.
pub const TRIMS: Range<u32> = 0x00_3000..0x00_4000;
/// 16 range presets × 224 B, then the DTMF memories and their names, in one sector.
pub const PRESETS: Range<u32> = 0x00_4000..0x00_5000;
/// HF mode's state (planned).
pub const HF_STATE: Range<u32> = 0x00_5000..0x00_6000;
/// Satellites (SAT-2, chapter 28a; ferrite-store `sats`): 32 records of 192 B, the info and the per-satellite
/// choices in logs after them, 16 records a sector.
pub const SATELLITES: Range<u32> = 0x00_6000..0x00_8000;
/// The SI4732 SSB patch (15,832 B with its 64-byte header): imported from the owner's stock firmware, never shipped.
pub const SSB_PATCH: Range<u32> = 0x00_8000..0x00_C000;
/// The pager names' old sector (DEC-24, decision 514): 16 records of 32 B, from what was free (erased on every
/// radio seen: stock left it blank). The pager is gone: the first start after the upgrade erases the sector and
/// leaves a 16-byte mark at its start (format and wipe erase it again, mark and all), and nothing reads it; the
/// address stays so the layout does.
pub const PAGER_NAMES: Range<u32> = 0x00_C000..0x00_D000;
/// Free: room for the settings and records above to grow. The first 16 bytes hold the name-pool maintenance mark.
pub const CONFIG_FREE: Range<u32> = 0x00_D000..0x00_E000;
/// The name-pool maintenance mark (CHANUTF): `FNM1`, state, generation, CRC-16; inside [`CONFIG_FREE`].
pub const NAME_MARK: Range<u32> = 0x00_D000..0x00_D010;
/// The migration mark (decision 339, LINK-62): while Console moves the chip's data raw, a mark here says the move
/// isn't finished, so a restart at any point waits for Console (UPD-16) and never formats; the stamp clears it.
/// Records of 16 bytes (ferrite-store `store`), a new one in the next erased place each move.
pub const MIGRATE_MARK: Range<u32> = 0x00_E000..0x00_F000;
/// Factory calibration: read only, never erased or written; it stays at stock's address (going back to stock needs
/// it there).
pub const CALIBRATION: Range<u32> = 0x00_F000..0x01_0000;
/// 64 sectors of 63 channels × 64 B (4,032 slots, 4,000 used); each sector's last 64 bytes stay free.
pub const CHANNELS: Range<u32> = 0x01_0000..0x05_0000;
/// 5 sectors of 127 zones × 32 B (635 slots, 512 used); each sector's last 32 bytes stay free.
pub const ZONES: Range<u32> = 0x05_0000..0x05_5000;
/// The APRS settings and quick messages, copies A and B, and a sector to grow into.
pub const APRS: Range<u32> = 0x05_5000..0x05_8000;
/// APRS contacts (APRS-37): 1,016 in callsign order, 127 a sector.
pub const CONTACTS: Range<u32> = 0x05_8000..0x06_0000;
/// The APRS heard list kept across restarts (APRS-4, decision 282): a ring of 496 station rows of 128 B, 31 a
/// sector.
pub const HEARD: Range<u32> = 0x06_0000..0x07_0000;
/// The APRS message ring: 496 messages of 128 B, 31 a sector.
pub const MESSAGES: Range<u32> = 0x07_0000..0x08_0000;
/// GPS waypoints (GPS-10): 2,032, 127 a sector.
pub const WAYPOINTS: Range<u32> = 0x08_0000..0x09_0000;
/// The text pack (English): long text kept off the MCU's flash, an SPI part in every update file (`text-en.bin`).
pub const TEXT_PACK: Range<u32> = 0x09_0000..0x0A_0000;
/// Held for the packet mailbox (chapter 38).
pub const MAILBOX: Range<u32> = 0x0A_0000..0x0B_0000;
/// Predictive text's words (decision 345): an SPI part, with room for a bigger dictionary.
pub const DICTIONARY: Range<u32> = 0x0B_0000..0x0C_0000;
/// The airline table (ACARS-6, decision 495): IATA code to ICAO code and name ([`crate::airlines`]), an SPI part in
/// every update file (`airlines.bin`), refreshed by Console from data.ferritefw.dev. The first 32 KB of what was free.
pub const AIRLINES: Range<u32> = 0x0C_0000..0x0C_8000;
/// FT8 QSO log: 4 sectors of 63 records × 64 B (252 records); each sector's last 64 bytes stay free for scratch.
pub const FTX_QSO: Range<u32> = 0x0C_8000..0x0C_C000;
/// The channel-name pool (CHANUTF): UTF-8 names and their shaped glyphs. The whole of what was free.
pub const NAME_POOL: Range<u32> = 0x0C_C000..0x0E_0000;
/// The tile map's data: 904 KiB (226 sectors), laid out by the map's own format. It takes what layout 3 kept for
/// the stock bootloader's fonts (0x0E0000-0x15CFFF) and the front of its SSTV region. The fonts are the only thing
/// here that is not ours: the install's whole-chip backup holds them, and the way back to stock puts them back
/// before the stock bootloader's update screen is used.
pub const MAP: Range<u32> = 0x0E_0000..0x1C_2000;
/// SSTV pictures (SSTV-4): three slots of 21 sectors ([`crate::sstv`]), one to send and two received. They sit at
/// the end of layout 3's four 41-sector slots, so the front of that region could become part of [`MAP`].
pub const SSTV: Range<u32> = 0x1C_2000..0x20_1000;
/// FTX world map (`ftx-map.bin`): the land masks and the Mercator row table, 39,811 bytes plus a 16-byte header,
/// fixed at 10 sectors, after the picture slots. An SPI part in every update file, the same for every build.
pub const FTX_MAP: Range<u32> = 0x20_1000..0x20_B000;
/// Free: the rest of what was the SSTV region's room to spare, after the FTX world map.
pub const FREE: Range<u32> = 0x20_B000..0x21_0000;
/// FTX log: the whole of what was free between SSTV and the boot screens.
pub const FTX_LOG: Range<u32> = 0x21_0000..0x24_0000;
/// The boot animation and custom screens (planned; the boot logo's SPI part takes the first 32 KB).
pub const SCREENS: Range<u32> = 0x24_0000..0x24_8000;
/// APRS beacons sent with a real GPS fix (65-bit-format history, [`crate::beaconlog`]): 56 sectors of 8-byte
/// records in a `ferrite_store` `RawRing`, one sector kept erased.
pub const BEACON_LOG: Range<u32> = 0x24_8000..0x28_0000;
/// The user glyph pack (CHANUTF): channel-name bitmaps at 26/22/12 px and their directory.
pub const FONTS: Range<u32> = 0x28_0000..0x2C_0000;
/// The event log (INBOX-6): a ring of 992 records of 128 B, 31 a sector.
pub const EVENT_LOG: Range<u32> = 0x2C_0000..0x2E_0000;
/// The scratch ring (decision 227): 32 sectors taking turns at holding a data sector's new content while it is
/// rewritten, with a footer saying where it goes (ferrite-store `scratch`), so no one sector takes every rewrite's
/// erase. The free last bytes of every data sector make room for that footer.
pub const SCRATCH_RING: Range<u32> = 0x2E_0000..0x30_0000;
/// The bootloader reflashes the MCU from here if it finds its header: never written.
pub const UPDATE_AREA: Range<u32> = 0x30_0000..0x40_0000;

/// Where layout 2 kept its header (in stock's old codeplug space): a valid one there, with no current layout
/// header, means a radio updated from a layout 2 firmware, whose data waits for Console to move it (UPD-16).
pub const V2_HEADER: Range<u32> = 0x02_C000..0x02_D000;

/// The layout `HELLO` and `INFO` say the chip's data is in (LINK-62) while it is half moved: a raw write was made
/// this power-on (LINK-61), or a move was cut before its stamp, or the chip holds Ferrite's records with no header
/// (UPD-16). Only Console's copy of the old data can finish it; the chip itself is never read as a backup.
pub const LAYOUT_MOVING: u16 = 255;

/// Everything Ferrite may erase or program: the data range (the layout header to the end of the scratch ring)
/// less calibration. The update area is past its end. The link's raw data writes (`DATA_WRITE`, LINK-60) and the
/// way back to stock (`STOCK_RESTORE`) are held to the same ranges.
pub static WRITABLE: [Range<u32>; 2] = [LAYOUT_HEADER.start..CALIBRATION.start, CALIBRATION.end..UPDATE_AREA.start];

/// The data range the link's raw data reads and writes stay inside (LINK-59): the chip below the update area.
/// Calibration lies inside it, but `link::data::allowed` refuses it to both.
pub const DATA: Range<u32> = 0..UPDATE_AREA.start;

/// Every region in address order, with its name as the developer page and the build report show it.
pub const REGIONS: [(&str, Range<u32>); 35] = [
    ("Layout header", LAYOUT_HEADER),
    ("Settings and slots", SETTINGS),
    ("User trims", TRIMS),
    ("Range presets and DTMF memories", PRESETS),
    ("HF state (planned)", HF_STATE),
    ("Satellites", SATELLITES),
    ("SSB patch", SSB_PATCH),
    ("Pager names", PAGER_NAMES),
    ("Free: config growth", CONFIG_FREE),
    ("Migration mark", MIGRATE_MARK),
    ("Factory calibration", CALIBRATION),
    ("Channels", CHANNELS),
    ("Zones", ZONES),
    ("APRS settings and quick messages", APRS),
    ("APRS contacts", CONTACTS),
    ("APRS heard list", HEARD),
    ("APRS messages", MESSAGES),
    ("GPS waypoints", WAYPOINTS),
    ("Text pack", TEXT_PACK),
    ("Packet mailbox (held)", MAILBOX),
    ("Dictionary", DICTIONARY),
    ("Airline table (ACARS)", AIRLINES),
    ("FTX QSO log", FTX_QSO),
    ("Name pool", NAME_POOL),
    ("Tile map", MAP),
    ("SSTV pictures", SSTV),
    ("FTX world map", FTX_MAP),
    ("Free: after the FTX map", FREE),
    ("FTX log", FTX_LOG),
    ("Boot animation and screens", SCREENS),
    ("Beacon history", BEACON_LOG),
    ("Fonts", FONTS),
    ("Event log", EVENT_LOG),
    ("Scratch ring", SCRATCH_RING),
    ("Update area", UPDATE_AREA),
];

/// SSTV-4.5: `len` bytes at `addr` lie wholly inside the picture slots: a link write there is a picture's, not an
/// update's (it doesn't stop the store, LINK-61).
pub fn in_pictures(addr: u32, len: u32) -> bool {
    let end = addr as u64 + len as u64;
    addr >= SSTV.start && end <= SSTV.end as u64
}

/// Whether `len` bytes at `addr` lie wholly inside one of the writable ranges (the link's raw writes, LINK-60).
pub fn writable(addr: u32, len: u32) -> bool {
    let end = addr as u64 + len as u64;
    WRITABLE.iter().any(|r| addr >= r.start && end <= r.end as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlaps(a: &Range<u32>, b: &Range<u32>) -> bool {
        a.start < b.end && b.start < a.end
    }

    /// SAFE-5, UPD-7, decision 333: calibration and the update area are never writable; nothing else below the
    /// update area is out of reach. Layout 4 gives the whole map range, the stock bootloader's fonts included, to
    /// the tile map.
    #[test]
    fn protected_ranges_are_not_writable() {
        for w in &WRITABLE {
            for p in [CALIBRATION, UPDATE_AREA] {
                assert!(!overlaps(w, &p), "{w:x?} overlaps {p:x?}");
            }
        }
        assert!(writable(0, 0x1000) && writable(0xE000, 0x1000) && writable(0x2F_F000, 0x1000));
        assert!(!writable(0xE000, 0x1001) && !writable(0xF000, 1) && !writable(0xFFFF, 2) && !writable(0x30_0000, 1));
        assert!(!writable(0x2F_FFFF, 2) && !writable(u32::MAX, 2), "no wrap");
        // layout 4: the stock bootloader's fonts (0x0E0000-0x15CFFF) are the map's now, written like any data
        assert!(writable(0x0E_0000, 1) && writable(0x15_C000, 0x1000) && writable(0x0D_F000, 0x2000));
        assert!(writable(MAP.start, MAP.len() as u32) && writable(SSTV.start, SSTV.len() as u32));
    }

    /// Decision 333's table: the regions tile the chip from 0 to 4 MB in order, each on a sector boundary; the
    /// big ones on 64 KB boundaries; the counts each holds.
    #[test]
    fn regions_tile_the_chip() {
        for p in REGIONS.windows(2) {
            assert_eq!(p[0].1.end, p[1].1.start, "{} then {}", p[0].0, p[1].0);
        }
        assert_eq!((REGIONS[0].1.start, REGIONS[REGIONS.len() - 1].1.end), (0, 4 << 20));
        for (n, r) in &REGIONS {
            assert!(r.start % 4096 == 0 && r.end % 4096 == 0, "{n}: sector aligned");
        }
        for r in [CHANNELS, HEARD, MESSAGES, WAYPOINTS, TEXT_PACK, MAILBOX, DICTIONARY, MAP, FTX_LOG, SCREENS, FONTS, EVENT_LOG, SCRATCH_RING, UPDATE_AREA] {
            assert_eq!(r.start % 0x1_0000, 0, "{r:x?}: on a 64 KB boundary");
        }
        assert_eq!(CALIBRATION, 0xF000..0x1_0000, "calibration stays at stock's address");
        assert_eq!(UPDATE_AREA, 0x30_0000..0x40_0000);
        let sectors = |r: &Range<u32>| r.len() as u32 / 4096;
        assert!(sectors(&CHANNELS) * 63 >= 4000, "4,000 channels at 63 a sector");
        assert!(sectors(&ZONES) * 127 >= 512, "512 zones at 127 a sector");
        assert_eq!((sectors(&CONTACTS) * 127, sectors(&WAYPOINTS) * 127), (1016, 2032));
        assert_eq!((sectors(&HEARD) * 31, sectors(&MESSAGES) * 31, sectors(&EVENT_LOG) * 31), (496, 496, 992));
        assert_eq!(sectors(&SCRATCH_RING), 32);
        assert_eq!((SSB_PATCH.len(), FTX_LOG.len(), FTX_QSO.len(), NAME_POOL.len()), (16 << 10, 192 << 10, 16 << 10, 80 << 10));
        assert!(NAME_MARK.start >= CONFIG_FREE.start && NAME_MARK.end <= CONFIG_FREE.end, "the name mark sits in config free");
        assert_eq!((AIRLINES.start, AIRLINES.len()), (0x0C_0000, 32 << 10), "ACARS-6: 32 KB at the start of what was free");
        assert_eq!((MAP.start, MAP.end, MAP.len()), (0x0E_0000, 0x1C_2000, 904 << 10), "the tile map: the old fonts and the front of the picture region");
        assert_eq!((SSTV.start, SSTV.end, sectors(&SSTV)), (0x1C_2000, 0x20_1000, 3 * 21), "SSTV-4: one picture to send and two received");
        assert_eq!((SSTV.end, FTX_MAP.start, FTX_MAP.end, FREE.end), (0x20_1000, 0x20_1000, 0x20_B000, 0x21_0000), "the world map follows the picture slots");
        assert_eq!((FTX_MAP.len(), FREE.len()), (40 << 10, 20 << 10));
        assert_eq!((SCREENS.len(), BEACON_LOG.len(), BEACON_LOG.start), (32 << 10, 224 << 10, 0x24_8000));
        assert_eq!(BEACON_LOG.len() / 4096, 56, "56 sectors, one kept erased by the raw ring");
        assert!(FTX_MAP.len() >= 39_811, "the map tables fit in the fixed map region");
        assert!(!overlaps(&V2_HEADER, &LAYOUT_HEADER) && CHANNELS.contains(&V2_HEADER.start), "layout 2's header sits where channels go now");
        assert_eq!(DATA.end, UPDATE_AREA.start);
    }
}
