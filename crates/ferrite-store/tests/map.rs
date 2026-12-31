//! APRS map v2 §10: the dedicated map write through the store's own job. A whole small image (header, directory and
//! data) goes into the `MAP` region, its status reads back through `link::map::info`, the rest of the chip is left
//! alone, and a wrong CRC, an abort or an interrupted write never leaves a valid image.

use ferrite_app::chan::{channel, ChanWrite, ChannelStore, NO_ZONE};
use ferrite_app::data::{Data, DataWrite, NoData};
use ferrite_app::slot::DEFAULT_CFG;
use ferrite_core::layout::{CHANNELS, MAP};
use ferrite_core::link::map::{self as m, MapWrite};
use ferrite_core::part::crc32;
use ferrite_core::tmap::image::{DIR_OFF, MAGIC, TILE_LEN, VERSION};
use ferrite_store::sim::SimFlash;
use ferrite_store::{block, FlashStore, SECTOR};

type Store = FlashStore<SimFlash, NoData>;

const TOTAL: usize = 8192;
const GEN: u32 = 0x0042_1234;
const NTILES: u16 = 2;

/// A small valid two-tile image: a real header (magic, version, VALID, directory CRC and header CRC), an erased
/// gap where the real images keep their 0xFF padding, the directory at 4096 and bytes after it.
fn image() -> Vec<u8> {
    let mut img = vec![0xFFu8; TOTAL];
    let dir = DIR_OFF as usize;
    let dir_len = NTILES as usize * TILE_LEN as usize;
    for (i, b) in img[dir..dir + dir_len].iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3).wrapping_add(1);
    }
    for (i, b) in img[dir + dir_len..].iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(7) ^ 0x3C;
    }
    let dir_crc = crc32(0, &img[dir..dir + dir_len]);
    img[..4].copy_from_slice(&MAGIC);
    img[4..6].copy_from_slice(&VERSION.to_le_bytes());
    img[6..8].copy_from_slice(&64u16.to_le_bytes());
    img[8..12].copy_from_slice(&(TOTAL as u32).to_le_bytes());
    img[12..16].copy_from_slice(&GEN.to_le_bytes());
    img[16..18].copy_from_slice(&NTILES.to_le_bytes());
    img[18..20].copy_from_slice(&1u16.to_le_bytes()); // VALID
    img[20..24].copy_from_slice(&DIR_OFF.to_le_bytes());
    img[24..28].copy_from_slice(&(dir_len as u32).to_le_bytes());
    img[28..32].copy_from_slice(&dir_crc.to_le_bytes());
    img[32..36].copy_from_slice(&(TOTAL as u32).to_le_bytes()); // no glyph segment: off is total_len
    img[36..48].fill(0); // glyph len, crc and count
    img[48..58].fill(0); // every class in pinyin
    img[58..60].fill(0); // reserved
    let hcrc = crc32(0, &img[..60]);
    img[60..64].copy_from_slice(&hcrc.to_le_bytes());
    img
}

fn header_of(img: &[u8]) -> [u8; 64] {
    let mut h = [0u8; 64];
    h.copy_from_slice(&img[..64]);
    h
}

fn mount() -> Store {
    Store::mount(SimFlash::new(), NoData)
}

/// The queued jobs run as the Storage task runs them.
fn drain(s: &Store) {
    while let Some(j) = s.next_job() {
        let _ = block(s.run(j));
    }
}

fn info(s: &Store) -> [u8; 13] {
    let d = s.data();
    m::info(&mut |a, b| d.data_read(a, b), d.map_writing(), d.map_error())
}

/// The whole image through the link's steps, with the CRC `BEGIN` declares.
fn send(s: &Store, img: &[u8], declared_crc: u32) -> bool {
    let mut ok = s.map_write(MapWrite::Begin { version: VERSION as u8, total_len: img.len() as u32, generation: GEN, crc: declared_crc });
    drain(s);
    let mut off = 64usize;
    while ok && off < img.len() {
        let n = (img.len() - off).min(m::PROGRAM_MAX);
        let mut bytes = [0xFFu8; m::PROGRAM_MAX];
        bytes[..n].copy_from_slice(&img[off..off + n]);
        ok &= s.map_write(MapWrite::Program { off: off as u32, len: n as u8, bytes });
        drain(s);
        off += n;
    }
    if !ok {
        return false;
    }
    let ok = s.map_write(MapWrite::Finish { header: header_of(img) });
    drain(s);
    ok
}

/// APRS map v2 §10: the write's request stays small enough that the store's job doesn't grow (the arm build
/// asserts 132 bytes for it).
#[test]
fn map_write_and_the_job_stay_small() {
    assert!(core::mem::size_of::<MapWrite>() <= 100);
    #[cfg(target_arch = "arm")]
    assert_eq!(core::mem::size_of::<ferrite_store::store::Job>(), 132);
}

/// APRS map v2 §10: a whole image written through `map_write` becomes the valid map, `MAP_INFO` reports its header
/// fields, nothing outside `MAP` changed and the store was never stopped (an ordinary channel write still works).
#[test]
fn a_whole_image_writes_and_leaves_the_rest_alone() {
    let s = mount();
    let img = image();
    let before = s.nor().mem.clone();
    let mut sstv_before = [0u8; 64];
    assert!(s.data().data_read(ferrite_core::layout::SSTV.start, &mut sstv_before));
    s.set_deferred(true);
    assert!(send(&s, &img, crc32(0, &img)));
    let a = info(&s);
    assert_eq!(a[0], m::STATE_VALID);
    assert_eq!(a[1], VERSION as u8);
    assert_eq!(u16::from_le_bytes([a[2], a[3]]), NTILES);
    assert_eq!(u32::from_le_bytes([a[4], a[5], a[6], a[7]]), GEN);
    assert_eq!(u32::from_le_bytes([a[8], a[9], a[10], a[11]]), TOTAL as u32);
    assert_eq!(a[12], m::ERR_NONE);
    assert_eq!(s.data().layout_found(), 0, "not an update");
    // The image reads back byte for byte through the raw data read.
    for off in (0..TOTAL).step_by(232) {
        let n = (TOTAL - off).min(232);
        let mut b = [0u8; 232];
        assert!(s.data().data_read(MAP.start + off as u32, &mut b[..n]), "read at {off}");
        assert_eq!(&b[..n], &img[off..off + n], "byte {off}");
    }
    // Nothing the simulator holds outside MAP moved; SSTV still reads erased.
    assert_eq!(s.nor().mem, before, "bytes outside MAP changed");
    let mut sstv_after = [0u8; 64];
    assert!(s.data().data_read(ferrite_core::layout::SSTV.start, &mut sstv_after));
    assert_eq!(sstv_after, sstv_before);
    // The store was never stopped: an ordinary record write still works.
    let ch = channel(0, NO_ZONE, 14_520_000, "MAP", DEFAULT_CFG);
    assert!(s.apply(ChanWrite::Put { ch, from: None }));
    drain(&s);
    assert!(s.get(0).is_some());
}

/// APRS map v2 §10: a wrong declared CRC ends in `ERR_CRC`; the header is not programmed, so the first sector stays
/// erased and `MAP_INFO` reports the image invalid.
#[test]
fn a_wrong_crc_does_not_program_the_header() {
    let s = mount();
    let img = image();
    s.set_deferred(true);
    assert!(send(&s, &img, crc32(0, &img) ^ 0x0102_0304));
    assert_eq!(s.data().map_error(), m::ERR_CRC);
    assert!(!s.data().map_writing());
    let a = info(&s);
    assert_eq!((a[0], a[12]), (m::STATE_INVALID, m::ERR_CRC));
    let mut sector = vec![0u8; 4096];
    assert!(s.data().data_read(MAP.start, &mut sector));
    assert!(sector.iter().all(|&b| b == 0xFF), "the header's sector stays erased");
}

/// APRS map v2 §10: `ABORT` reports `ERR_ABORTED` and leaves no image (the header went at `BEGIN`).
#[test]
fn abort_leaves_the_map_invalid() {
    let s = mount();
    let img = image();
    s.set_deferred(true);
    assert!(s.map_write(MapWrite::Begin { version: VERSION as u8, total_len: TOTAL as u32, generation: GEN, crc: crc32(0, &img) }));
    drain(&s);
    assert!(s.data().map_writing());
    assert!(s.map_write(MapWrite::Abort));
    drain(&s);
    assert_eq!(s.data().map_error(), m::ERR_ABORTED);
    assert!(!s.data().map_writing());
    let a = info(&s);
    assert_eq!((a[0], a[12]), (m::STATE_INVALID, m::ERR_ABORTED));
    let mut header = [0u8; 64];
    assert!(s.data().data_read(MAP.start, &mut header));
    assert_eq!(header, [0xFF; 64]);
}

/// APRS map v2 §10: a raw write running (LINK-61) refuses map writes; a write left without `FINISH` (a restart
/// after a cut) leaves the old header erased, so the image is invalid.
#[test]
fn map_write_refused_during_raw_and_invalid_after_interruption() {
    let s = mount();
    s.set_deferred(true);
    assert!(s.data().data_write(DataWrite::Erase(CHANNELS.start)));
    assert!(s.raw());
    assert!(!s.map_write(MapWrite::Abort), "a raw write is under way");
    // A BEGIN and one PROGRAM, no FINISH, then the power goes.
    let s = mount();
    let img = image();
    s.set_deferred(true);
    assert!(s.map_write(MapWrite::Begin { version: VERSION as u8, total_len: TOTAL as u32, generation: GEN, crc: crc32(0, &img) }));
    drain(&s);
    let mut bytes = [0xFFu8; m::PROGRAM_MAX];
    bytes[..8].copy_from_slice(&img[64..72]);
    assert!(s.map_write(MapWrite::Program { off: 64, len: 8, bytes }));
    drain(&s);
    assert!(s.data().map_writing());
    let s = Store::mount(s.into_parts().0, NoData);
    let a = info(&s);
    assert_eq!(a[0], m::STATE_INVALID, "no FINISH: the image never became valid");
}

/// APRS map v2 §10: `Begin` refuses while a map write is already in progress, leaving the state `WRITING` and
/// its error alone, and without erasing the header sector again.
#[test]
fn begin_refused_while_writing_leaves_the_state_alone() {
    let s = mount();
    let img = image();
    let crc = crc32(0, &img);
    assert!(s.map_write(MapWrite::Begin { version: VERSION as u8, total_len: TOTAL as u32, generation: GEN, crc }));
    assert!(s.data().map_writing());
    let mut bytes = [0xFFu8; m::PROGRAM_MAX];
    bytes[..8].copy_from_slice(&img[64..72]);
    assert!(s.map_write(MapWrite::Program { off: 64, len: 8, bytes }));
    let erases = s.nor().erases[(MAP.start / SECTOR) as usize];
    assert!(!s.map_write(MapWrite::Begin { version: VERSION as u8, total_len: TOTAL as u32, generation: GEN, crc }), "refused");
    assert!(s.data().map_writing(), "still writing");
    assert_eq!(s.data().map_error(), m::ERR_NONE, "error left alone");
    assert_eq!(s.nor().erases[(MAP.start / SECTOR) as usize], erases, "header not erased again");
    assert!(s.map_write(MapWrite::Abort));
    assert_eq!(s.data().map_error(), m::ERR_ABORTED);
}

/// APRS map v2 §10: `Finish` checks the header parses and agrees with `BEGIN`'s length before hashing or
/// programming it; a bad header or a different length fails with `ERR_CRC` and leaves the header sector erased.
#[test]
fn finish_refuses_a_bad_or_mismatched_header() {
    // A header that doesn't parse as a TMAP header.
    let s = mount();
    let img = image();
    assert!(s.map_write(MapWrite::Begin { version: VERSION as u8, total_len: TOTAL as u32, generation: GEN, crc: crc32(0, &img) }));
    let mut off = 64usize;
    while off < img.len() {
        let n = (img.len() - off).min(m::PROGRAM_MAX);
        let mut bytes = [0xFFu8; m::PROGRAM_MAX];
        bytes[..n].copy_from_slice(&img[off..off + n]);
        assert!(s.map_write(MapWrite::Program { off: off as u32, len: n as u8, bytes }));
        off += n;
    }
    assert!(!s.map_write(MapWrite::Finish { header: [0u8; 64] }), "a header that doesn't parse");
    assert_eq!(s.data().map_error(), m::ERR_CRC);
    assert!(!s.data().map_writing());
    assert_eq!((info(&s)[0], info(&s)[12]), (m::STATE_INVALID, m::ERR_CRC));
    let mut sector = vec![0u8; SECTOR as usize];
    assert!(s.data().data_read(MAP.start, &mut sector));
    assert!(sector.iter().all(|&b| b == 0xFF), "the header was not programmed");

    // A header that parses, with a different total length from `BEGIN`'s.
    let s = mount();
    let img = image();
    let ext = TOTAL as u32 + 4;
    assert!(s.map_write(MapWrite::Begin { version: VERSION as u8, total_len: ext, generation: GEN, crc: crc32(0, &img) }));
    let mut off = 64usize;
    while off < ext as usize {
        let n = (ext as usize - off).min(m::PROGRAM_MAX);
        let mut bytes = [0xFFu8; m::PROGRAM_MAX];
        let take = n.min(TOTAL - off);
        bytes[..take].copy_from_slice(&img[off..off + take]);
        assert!(s.map_write(MapWrite::Program { off: off as u32, len: n as u8, bytes }));
        off += n;
    }
    assert!(!s.map_write(MapWrite::Finish { header: header_of(&img) }), "header length disagrees");
    assert_eq!(s.data().map_error(), m::ERR_CRC);
    assert!(!s.data().map_writing());
    let a = info(&s);
    assert_eq!((a[0], a[12]), (m::STATE_INVALID, m::ERR_CRC));
    let mut sector = vec![0u8; SECTOR as usize];
    assert!(s.data().data_read(MAP.start, &mut sector));
    assert!(sector.iter().all(|&b| b == 0xFF), "the header was not programmed");
}

// ---- the map write over the link, on a real store ----

use ferrite_app::link::Session;
use ferrite_app::term::Sink;
use ferrite_core::link::{self as wire, msg, MAX_WIRE};
use ferrite_core::msg::{Device, LiveAll};

struct Cable(Vec<u8>);

impl Sink for Cable {
    fn room(&self) -> usize {
        4096
    }
    fn put(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
}

fn link_app() -> ferrite_app::App {
    let set: &'static mut ferrite_app::settings::Settings = Box::leak(Box::new(ferrite_app::settings::Settings::DEFAULT));
    ferrite_app::App::new(set)
}

/// The cable's other end on a real store: one request, polled until its answer (status, the rest).
fn ask_link(app: &mut ferrite_app::App, link: &mut Session, s: &Store, now: &mut u32, ty: u8, p: &[u8]) -> (u8, Vec<u8>) {
    let mut w = [0u8; MAX_WIRE];
    let n = wire::build(ty, 7, p, &mut w).unwrap();
    let tick = 10_000u64;
    for &c in &w[..n] {
        link.feed(c, *now, if c == 0 { Some(tick) } else { None });
    }
    let mut out = Cable(Vec::new());
    for _ in 0..8 {
        *now += 10;
        link.poll(app, s, &Device::default(), &LiveAll::default(), *now, &|| tick, &mut out);
        if !out.0.is_empty() {
            break;
        }
    }
    let k = out.0.len() - 1;
    let f = wire::parse(&mut out.0[..k]).unwrap();
    (f.payload[0], f.payload[1..].to_vec())
}

/// APRS map v2 §10: the whole image through `ferrite_app::link::Session` (BEGIN, every 64-byte PROGRAM from
/// offset 64, FINISH): `MAP_INFO` answers the valid header's fields and the header is on the flash. A wrong
/// declared CRC is refused at FINISH and `MAP_INFO` answers invalid with the CRC error and the header erased.
#[test]
fn link_map_write_end_to_end_and_bad_crc() {
    let s = mount();
    let mut a = link_app();
    let mut link = Session::new(true);
    let mut now = 1_000u32;
    let img = image();
    let begin = |crc: u32| {
        let mut p = vec![m::BEGIN, VERSION as u8];
        p.extend_from_slice(&(TOTAL as u32).to_le_bytes());
        p.extend_from_slice(&GEN.to_le_bytes());
        p.extend_from_slice(&crc.to_le_bytes());
        p
    };
    assert_eq!(ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_WRITE, &begin(crc32(0, &img))).0, 0, "BEGIN");
    let mut off = 64usize;
    while off < img.len() {
        let n = (img.len() - off).min(m::PROGRAM_MAX);
        let mut p = vec![m::PROGRAM];
        p.extend_from_slice(&(off as u32).to_le_bytes());
        p.extend_from_slice(&img[off..off + n]);
        assert_eq!(ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_WRITE, &p).0, 0, "PROGRAM at {off}");
        off += n;
    }
    let mut fin = vec![m::FINISH];
    fin.extend_from_slice(&header_of(&img));
    assert_eq!(ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_WRITE, &fin).0, 0, "FINISH");
    let (st, ans) = ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_INFO, &[]);
    assert_eq!(st, 0);
    assert_eq!(ans.len(), 13);
    assert_eq!(ans[0], m::STATE_VALID);
    assert_eq!(ans[1], VERSION as u8);
    assert_eq!(u16::from_le_bytes([ans[2], ans[3]]), NTILES);
    assert_eq!(u32::from_le_bytes([ans[4], ans[5], ans[6], ans[7]]), GEN);
    assert_eq!(u32::from_le_bytes([ans[8], ans[9], ans[10], ans[11]]), TOTAL as u32);
    assert_eq!(ans[12], m::ERR_NONE);
    let mut header = [0u8; 64];
    assert!(s.data().data_read(MAP.start, &mut header));
    assert_eq!(header, header_of(&img));

    // A wrong declared CRC: FINISH answers invalid with the reason; the map stays invalid with the header erased.
    assert_eq!(ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_WRITE, &begin(crc32(0, &img) ^ 0x0102_0304)).0, 0, "BEGIN");
    let mut off = 64usize;
    while off < img.len() {
        let n = (img.len() - off).min(m::PROGRAM_MAX);
        let mut p = vec![m::PROGRAM];
        p.extend_from_slice(&(off as u32).to_le_bytes());
        p.extend_from_slice(&img[off..off + n]);
        assert_eq!(ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_WRITE, &p).0, 0, "PROGRAM at {off}");
        off += n;
    }
    let (st, why) = ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_WRITE, &fin);
    assert_eq!((st, &why[..]), (wire::Status::Invalid as u8, &b"map: image CRC mismatch"[..]));
    let (st, ans) = ask_link(&mut a, &mut link, &s, &mut now, msg::MAP_INFO, &[]);
    assert_eq!(st, 0);
    assert_eq!(ans.len(), 13);
    assert_eq!((ans[0], ans[12]), (m::STATE_INVALID, m::ERR_CRC));
    let mut sector = vec![0u8; SECTOR as usize];
    assert!(s.data().data_read(MAP.start, &mut sector));
    assert!(sector.iter().all(|&b| b == 0xFF), "the header sector is erased");
}
