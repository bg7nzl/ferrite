//! The FTX log ring (`FTX_LOG`: 48 sectors × 63 records × 64 B = 3,024 records): capacity and wrap, power cuts at
//! every operation of an append, torn-slot repair through the scratch sector, erase timing, the wide bad-slot
//! bitmap, and the store's submit / lost-count contract.

use ferrite_app::data::{Data, NoData, Op};
use ferrite_core::ftxlog::{self, FtxLog};
use ferrite_core::ftx_qso::StrBuf;
use ferrite_core::layout::FTX_LOG;
use ferrite_store::io::Flash;
use ferrite_store::logs::Ring;
use ferrite_store::sim::SimFlash;
use ferrite_store::store::Mounted;
use ferrite_store::{block, Crc32, FlashStore, SECTOR};

fn job(n: u32) -> [u8; ftxlog::JOB] {
    let txt = format!("r{n}");
    ftxlog::encode_job(&FtxLog {
        utc_slot: n,
        is_rx: n.is_multiple_of(2),
        mode: ftxlog::MODE_FT8,
        freq: 14_074_000,
        dt: -12,
        offset: 1200,
        text: StrBuf::from_bytes(txt.as_bytes()),
    })
}

fn rec(payload: &[u8; ftxlog::JOB]) -> [u8; ftxlog::REC] {
    let mut r = [0xFFu8; ftxlog::REC];
    ftxlog::write_job(&mut r, payload);
    r
}

fn ring(start: u32, end: u32) -> Ring<64, 63> {
    Ring::new(start, end, ftxlog::BODY_END)
}

fn total_erases(f: &Flash<SimFlash>) -> u32 {
    f.nor().erases.iter().sum()
}

/// V1: more than 3,024 records wrap a sector (63) at a time; the oldest are overwritten and the seqs stay
/// contiguous, newest first.
#[test]
fn v1_capacity_wrap_and_seq() {
    let f = Flash::new(SimFlash::new());
    let r = ring(FTX_LOG.start, FTX_LOG.end);
    block(r.mount(&f)).unwrap();
    assert_eq!(r.cap(), 3024);
    let total = 3024u32 + 100;
    for n in 0..total {
        let mut b = rec(&job(n));
        assert_eq!(block(r.append(&f, &mut b)), Ok(n));
    }
    assert!(r.len() <= 3024, "{} held", r.len());
    let newest = r.seq(0).unwrap();
    assert_eq!(newest, total - 1);
    for i in 0..r.len() {
        let seq = r.seq(i).unwrap();
        assert_eq!(seq, newest - i as u32, "contiguous seq at {i}");
        let b = r.read(&f, i).unwrap_or_else(|| panic!("record {i} (seq {seq}) is valid"));
        let d = ftxlog::decode_record(&b).expect("decodes");
        assert_eq!(d.utc_slot, seq);
    }
    let oldest = r.seq(r.len() - 1).unwrap();
    assert_eq!(oldest % ftxlog::PER as u32, 0, "whole sectors dropped on wrap");
    assert!(oldest > 0 && r.by_seq(&f, 0).is_none(), "the first records were overwritten");
    assert!(r.by_seq(&f, oldest - 1).is_none(), "nothing older than the window");
    let d = ftxlog::decode_record(&r.by_seq(&f, oldest).unwrap()).unwrap();
    assert_eq!(d.utc_slot, oldest);
}

/// V2: cutting the power at every flash operation of an append leaves every readable record valid; the records
/// appended before stay, only the newest may be missing, and `oldest` is right (also across a lap's sector erase).
#[test]
fn v2_power_cut_safe_append() {
    // 1) Appending into a blank slot, cut at every operation of the append.
    let base = {
        let f = Flash::new(SimFlash::new());
        let r = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(r.mount(&f)).unwrap();
        for n in 0..10u32 {
            let mut b = rec(&job(n));
            block(r.append(&f, &mut b)).unwrap();
        }
        f.into_inner()
    };
    let ops = base.ops;
    let probe = {
        let f = Flash::new(base.clone());
        let r = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(r.mount(&f)).unwrap();
        let mut b = rec(&job(10));
        block(r.append(&f, &mut b)).unwrap();
        f.into_inner().ops - ops
    };
    assert!(probe > 0);
    for cut in 1..=probe {
        let mut sf = base.clone();
        sf.cut_at = Some(ops + cut);
        let f = Flash::new(sf);
        let r = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(r.mount(&f)).unwrap();
        let mut b = rec(&job(10));
        assert!(block(r.append(&f, &mut b)).is_err(), "cut at op {cut}");
        let mut sf = f.into_inner();
        sf.power_on();
        let f = Flash::new(sf);
        let again = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(again.mount(&f)).unwrap();
        let len = again.len();
        assert!(len == 10 || len == 11, "cut at op {cut}: at most the last append missing, got {len}");
        assert_eq!(again.seq(0), Some(len as u32 - 1));
        assert_eq!(again.seq(len - 1), Some(0));
        for i in 0..len {
            let seq = again.seq(i).unwrap();
            let b = again.read(&f, i).unwrap_or_else(|| panic!("cut at op {cut}: record seq {seq} valid"));
            assert_eq!(ftxlog::decode_record(&b).unwrap().utc_slot, seq);
        }
        if len == 10 {
            let mut raw = [0u8; ftxlog::REC];
            f.raw_read(FTX_LOG.start + 10 * 64, &mut raw).unwrap();
            assert_eq!(raw, [0xFF; ftxlog::REC], "cut at op {cut}: the torn slot is blanked");
        }
    }

    // 2) Entering a new lap (erase of a used sector), cut at every operation.
    let base = {
        let f = Flash::new(SimFlash::new());
        let r = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(r.mount(&f)).unwrap();
        for n in 0..126u32 {
            let mut b = rec(&job(n));
            block(r.append(&f, &mut b)).unwrap();
        }
        f.into_inner()
    };
    let ops = base.ops;
    let probe = {
        let f = Flash::new(base.clone());
        let r = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(r.mount(&f)).unwrap();
        let mut b = rec(&job(126));
        block(r.append(&f, &mut b)).unwrap();
        f.into_inner().ops - ops
    };
    assert!(probe > 64, "erase and program operations: {probe}");
    for cut in 1..=probe {
        let mut sf = base.clone();
        sf.cut_at = Some(ops + cut);
        let f = Flash::new(sf);
        let r = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(r.mount(&f)).unwrap();
        let mut b = rec(&job(126));
        assert!(block(r.append(&f, &mut b)).is_err(), "lap cut at op {cut}");
        let mut sf = f.into_inner();
        sf.power_on();
        let f = Flash::new(sf);
        let again = ring(FTX_LOG.start, FTX_LOG.start + 2 * SECTOR);
        block(again.mount(&f)).unwrap();
        let len = again.len();
        assert!(len == 63 || len == 64, "lap cut at op {cut}: at most the new record missing, got {len}");
        assert_eq!(again.seq(again.len() - 1), Some(63), "oldest is the lap's first record");
        assert_eq!(again.seq(0), Some(62 + len as u32));
        for i in 0..len {
            let seq = again.seq(i).unwrap();
            let b = again.read(&f, i).unwrap_or_else(|| panic!("lap cut at op {cut}: record seq {seq} valid"));
            assert_eq!(ftxlog::decode_record(&b).unwrap().utc_slot, seq);
        }
        assert!(again.by_seq(&f, 62).is_none());
    }
}

/// V3: a sector with good records and a bad slot is repaired through the scratch sector; the good records stay.
/// (`scratch`'s own tests check the FTX_LOG sector is a valid scratch target.)
#[test]
fn v3_torn_slot_repaired_keeping_good_records() {
    let f = Flash::new(SimFlash::new());
    let r = ring(FTX_LOG.start, FTX_LOG.start + SECTOR);
    block(r.mount(&f)).unwrap();
    for n in 0..5u32 {
        let mut b = rec(&job(n));
        block(r.append(&f, &mut b)).unwrap();
    }
    // Slot 2 (seq 2) made bad: its seq byte cleared to 0.
    let slot = FTX_LOG.start + 2 * 64;
    block(f.program(slot, &[0x00])).unwrap();
    let f = Flash::new(f.into_inner());
    let again = ring(FTX_LOG.start, FTX_LOG.start + SECTOR);
    block(again.mount(&f)).unwrap();
    for seq in [0, 1, 3, 4] {
        let b = again.by_seq(&f, seq).unwrap_or_else(|| panic!("good seq {seq} kept"));
        assert_eq!(ftxlog::decode_record(&b).unwrap().utc_slot, seq);
    }
    assert!(again.by_seq(&f, 2).is_none(), "the bad slot dropped");
    let mut raw = [0u8; ftxlog::REC];
    f.raw_read(slot, &mut raw).unwrap();
    assert_eq!(raw, [0xFF; ftxlog::REC], "the bad slot blanked");
}

/// V4: the first lap programs only (0 erases); the second lap erases one sector per 63 records.
#[test]
fn v4_erase_timing() {
    let f = Flash::new(SimFlash::new());
    let r = ring(FTX_LOG.start, FTX_LOG.end);
    block(r.mount(&f)).unwrap();
    for n in 0..3024u32 {
        let mut b = rec(&job(n));
        block(r.append(&f, &mut b)).unwrap();
    }
    assert_eq!(total_erases(&f), 0, "the first lap of 3,024 records erases nothing");
    let first = (FTX_LOG.start / SECTOR) as usize;
    for lap_block in 0..2usize {
        for k in 0..63u32 {
            let mut b = rec(&job(3024 + lap_block as u32 * 63 + k));
            block(r.append(&f, &mut b)).unwrap();
        }
        assert_eq!(f.nor().erases[first + lap_block], 1, "63 records into the lap: one erase of sector {lap_block}");
        assert_eq!(total_erases(&f), lap_block as u32 + 1, "no other sector erased");
    }
}

/// V7: a bad slot at k = 40 (past a 32-bit bitmap) is marked and repaired; good slots at k >= 32 stay.
#[test]
fn v7_bad_slot_past_bit_32_is_repaired() {
    let f = Flash::new(SimFlash::new());
    let r = ring(FTX_LOG.start, FTX_LOG.start + SECTOR);
    block(r.mount(&f)).unwrap();
    for n in 0..41u32 {
        let mut b = rec(&job(n));
        block(r.append(&f, &mut b)).unwrap();
    }
    let slot = FTX_LOG.start + 40 * 64;
    block(f.program(slot, &[0x00])).unwrap();
    let f = Flash::new(f.into_inner());
    let again = ring(FTX_LOG.start, FTX_LOG.start + SECTOR);
    block(again.mount(&f)).unwrap();
    assert_eq!(again.len(), 40, "slot 40 dropped, slots 0..39 kept");
    assert_eq!(again.seq(0), Some(39));
    for i in 0..again.len() {
        let seq = again.seq(i).unwrap();
        let b = again.read(&f, i).unwrap_or_else(|| panic!("good seq {seq} kept"));
        assert_eq!(ftxlog::decode_record(&b).unwrap().utc_slot, seq);
    }
    let mut raw = [0u8; ftxlog::REC];
    f.raw_read(slot, &mut raw).unwrap();
    assert_eq!(raw, [0xFF; ftxlog::REC], "slot 40 blanked");
    let mut b = rec(&job(40));
    assert_eq!(block(again.append(&f, &mut b)), Ok(40), "the blanked slot is reused");
}

/// The store's `Data` layer reads the ring back across a remount; the reset erases FTX_LOG and forgets the ring.
#[test]
fn ftx_log_reads_through_data_and_the_reset_clears_it() {
    let s = FlashStore::mount(SimFlash::new(), NoData);
    assert_eq!(Data::ftx_log_capacity(&s), 3024);
    for n in 0..3u32 {
        assert!(s.ftx_log_submit(job(n)));
    }
    assert_eq!(Data::ftx_logs(&s), 3);
    assert_eq!(Data::ftx_log_lost(&s), 0);
    let s = FlashStore::mount(s.into_parts().0, NoData);
    assert_eq!(Data::ftx_logs(&s), 3);
    for i in 0..3u16 {
        let d = Data::ftx_log(&s, i).unwrap();
        assert_eq!((d.utc_slot, d.is_rx, d.freq, d.dt, d.offset), (2 - i as u32, (2 - i as u32).is_multiple_of(2), 14_074_000, -12, 1200));
    }
    assert!(Data::ftx_log(&s, 3).is_none());
    assert!(s.request(Op::Wipe));
    assert_eq!(Data::ftx_logs(&s), 0, "the reset forgets the ring's RAM state");
    let s = FlashStore::mount(s.into_parts().0, NoData);
    assert_eq!(Data::ftx_logs(&s), 0);
}

/// Lost records: the submit method never counts; a failed append counts once; a job rejected while the store
/// isn't mounted counts once; a full queue returns false and counts nothing; `ftx_log_lost_inc` counts for a caller.
#[test]
fn lost_count_and_submit_contract() {
    let s = FlashStore::mount(SimFlash::new(), NoData);
    assert!(s.ftx_log_submit(job(1)));
    assert_eq!((Data::ftx_logs(&s), Data::ftx_log_lost(&s)), (1, 0), "written at once, nothing lost");
    let d = Data::ftx_log(&s, 0).unwrap();
    assert_eq!((d.utc_slot, d.text.as_bytes()), (1, &b"r1"[..]));
    Data::ftx_log_lost_inc(&s);
    assert_eq!(Data::ftx_log_lost(&s), 1, "the caller's explicit count");

    // Deferred: queued, the append fails on a dead chip: counted once when run.
    s.set_deferred(true);
    assert!(s.ftx_log_submit(job(2)));
    assert_eq!(Data::ftx_log_lost(&s), 1, "queued: nothing counted by submit");
    let j = s.next_job().unwrap();
    s.nor().dead = true;
    assert!(!block(s.run(j)));
    assert_eq!((Data::ftx_logs(&s), Data::ftx_log_lost(&s)), (1, 2), "append failure counted once");
    // Written at once on the dead chip: run_job counts; true means accepted for processing (no double count).
    s.set_deferred(false);
    assert!(s.ftx_log_submit(job(3)));
    assert_eq!(Data::ftx_log_lost(&s), 3, "append failure counted once, not twice");
    s.nor().dead = false;

    // A full queue: false, and nothing counted.
    s.set_deferred(true);
    for n in 0..8u32 {
        assert!(s.ftx_log_submit(job(10 + n)));
    }
    assert!(!s.ftx_log_submit(job(99)), "the queue of 8 is full");
    assert_eq!(Data::ftx_log_lost(&s), 3, "a full queue counts nothing");
    assert_eq!(Data::ftx_logs(&s), 1, "nothing written yet");
}

/// A store not mounted (a failed chip, or another layout's data): a submitted FTX job is rejected and counted lost
/// once, in the `run_job` early return; a deferred submission counts when run.
#[test]
fn rejected_while_not_mounted_counts_lost() {
    // Another layout's header: Mounted::Update.
    let mut h = ferrite_store::store::header_bytes();
    h[4..6].copy_from_slice(&3u16.to_le_bytes());
    let mut c = Crc32::new();
    c.update(&h[..16]);
    h[16..20].copy_from_slice(&c.get().to_le_bytes());
    let f = Flash::new(SimFlash::new());
    block(f.program(ferrite_core::layout::LAYOUT_HEADER.start, &h)).unwrap();
    let s = FlashStore::mount(f.into_inner(), NoData);
    assert_eq!(s.mounted(), Mounted::Update(3));
    assert_eq!(Data::ftx_log_lost(&s), 0);
    assert!(s.ftx_log_submit(job(1)), "accepted for processing; rejected and counted in run_job");
    assert_eq!(Data::ftx_log_lost(&s), 1);
    s.set_deferred(true);
    assert!(s.ftx_log_submit(job(2)));
    assert_eq!(Data::ftx_log_lost(&s), 1);
    let j = s.next_job().unwrap();
    assert!(!block(s.run(j)));
    assert_eq!(Data::ftx_log_lost(&s), 2);
    assert_eq!(Data::ftx_logs(&s), 0);
}

// ---- the link (FTX_LOG read side) ----

use ferrite_app::link::Session;
use ferrite_core::link::{self as wire, msg, what, MAX_PAYLOAD, MAX_WIRE};
use ferrite_core::msg::{Device, LiveAll};

struct Cable(Vec<u8>);

impl ferrite_app::term::Sink for Cable {
    fn room(&self) -> usize {
        4096
    }
    fn put(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
}

fn app() -> ferrite_app::App {
    let set: &'static mut ferrite_app::settings::Settings = Box::leak(Box::new(ferrite_app::settings::Settings::DEFAULT));
    ferrite_app::App::new(set)
}

/// The cable's other end on a real store: one request, polled until its answer (status, the rest).
fn ask(app: &mut ferrite_app::App, link: &mut Session, s: &FlashStore<SimFlash, NoData>, now: &mut u32, ty: u8, p: &[u8]) -> (u8, Vec<u8>) {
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

fn read_req(w: u8, idx: u16, off: u16, len: u8) -> Vec<u8> {
    let mut p = vec![w];
    p.extend_from_slice(&idx.to_le_bytes());
    p.extend_from_slice(&off.to_le_bytes());
    p.push(len);
    p
}

fn many_req(w: u8, first: u16, count: u16) -> Vec<u8> {
    let mut p = vec![w];
    p.extend_from_slice(&first.to_le_bytes());
    p.extend_from_slice(&count.to_le_bytes());
    p
}

fn job_with(n: u32, text: &[u8]) -> (FtxLog, [u8; ftxlog::JOB]) {
    let e = FtxLog {
        utc_slot: 1_700_000_000 + n,
        is_rx: n % 2 == 0,
        mode: if n % 3 == 0 { ftxlog::MODE_FT4 } else { ftxlog::MODE_FT8 },
        freq: 14_074_000 + n * 100,
        dt: -100 + n as i16,
        offset: 1000 + n as u16,
        text: StrBuf::from_bytes(text),
    };
    (e, ftxlog::encode_job(&e))
}

fn hello(app: &mut ferrite_app::App, link: &mut Session, s: &FlashStore<SimFlash, NoData>, now: &mut u32) {
    let (st, _) = ask(app, link, s, now, msg::HELLO, &[ferrite_core::link::PROTOCOL, b'T']);
    assert_eq!(st, 0);
}

/// The status record: held, lost and capacity (3024), read by `READ` at index 0; `lost` moves after `ftx_log_lost_inc`.
#[test]
fn link_reads_ftx_log_status() {
    let s = FlashStore::mount(SimFlash::new(), NoData);
    let mut a = app();
    let mut link = Session::new(true);
    let mut now = 1_000;
    hello(&mut a, &mut link, &s, &mut now);

    let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ, &read_req(what::FTX_LOG, 0, 0, 200));
    assert_eq!(st, 0);
    assert_eq!(&ans[..2], &(ftxlog::STATUS_LEN as u16).to_le_bytes());
    let st0 = ftxlog::decode_status(&ans[2..]).expect("8-byte status");
    assert_eq!(st0, ftxlog::LinkStatus { held: 0, lost: 0, capacity: 3024 });

    for n in 0..3 {
        let (_, j) = job_with(n, b"r");
        assert!(s.ftx_log_submit(j));
    }
    Data::ftx_log_lost_inc(&s);
    let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ, &read_req(what::FTX_LOG, 0, 0, 200));
    assert_eq!(st, 0);
    let st1 = ftxlog::decode_status(&ans[2..]).expect("8-byte status");
    assert_eq!(st1, ftxlog::LinkStatus { held: 3, lost: 1, capacity: 3024 });
    assert_eq!(ans.len(), 2 + ftxlog::STATUS_LEN);

    // Only index 0 holds the status.
    let (st, _) = ask(&mut a, &mut link, &s, &mut now, msg::READ, &read_req(what::FTX_LOG, 1, 0, 200));
    assert_eq!(st, wire::Status::BadArg as u8);
}

/// `READ_MANY` of the empty log answers only `next` (0), and a count of 0 answers only `next` (the first index).
#[test]
fn link_read_many_ftx_log_empty_and_zero_count() {
    let s = FlashStore::mount(SimFlash::new(), NoData);
    let mut a = app();
    let mut link = Session::new(true);
    let mut now = 1_000;
    hello(&mut a, &mut link, &s, &mut now);

    let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ_MANY, &many_req(what::FTX_LOG, 0, 10));
    assert_eq!(st, 0);
    assert_eq!(ans, [0, 0]);

    for n in 0..2 {
        let (_, j) = job_with(n, b"one");
        assert!(s.ftx_log_submit(j));
    }
    let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ_MANY, &many_req(what::FTX_LOG, 1, 0));
    assert_eq!(st, 0);
    assert_eq!(ans, [1, 0], "count 0: next stays at first");

    // Past the held records: next stays at first, no records.
    let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ_MANY, &many_req(what::FTX_LOG, 10, 5));
    assert_eq!(st, 0);
    assert_eq!(ans, [10, 0]);
}

/// Writes through the store (directly, and deferred with the queue drained), then `READ_MANY` pages through them
/// newest first: every record decodes, matches what was written, and `next` walks across pages to the end.
#[test]
fn link_read_many_ftx_log_pages_newest_first() {
    let s = FlashStore::mount(SimFlash::new(), NoData);
    let mut a = app();
    let mut link = Session::new(true);
    let mut now = 1_000;
    hello(&mut a, &mut link, &s, &mut now);

    let texts: [&[u8]; 8] = [b"CQ BG7NZL OL63", b"K1ABC BG7NZL -08", b"BG7NZL K1ABC RR73", b"",
        b"0123456789012345678901234567", b"W1AW BG7NZL FN31", b"A", b"CQ DX 0123456789012345"];
    let mut written = Vec::new();
    for (n, t) in texts.iter().enumerate() {
        let (e, j) = job_with(n as u32, t);
        written.push(e);
        assert!(s.ftx_log_submit(j));
    }
    // A deferred batch: two more, queued then drained through the store's queue.
    s.set_deferred(true);
    for n in 8..10u32 {
        let (e, j) = job_with(n, if n == 8 { b"deferred one" } else { b"deferred two ==================" });
        written.push(e);
        assert!(s.ftx_log_submit(j));
    }
    assert_eq!(Data::ftx_logs(&s), 8, "queued, not written yet");
    while let Some(j) = s.next_job() {
        assert!(block(s.run(j)));
    }
    s.set_deferred(false);
    assert_eq!(Data::ftx_logs(&s), 10);

    let n = Data::ftx_logs(&s);
    assert_eq!(n, 10);
    let mut got: Vec<(u16, FtxLog)> = Vec::new();
    let mut first = 0u16;
    let mut pages = 0;
    loop {
        let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ_MANY, &many_req(what::FTX_LOG, first, 200));
        assert_eq!(st, 0);
        assert!(ans.len() < MAX_PAYLOAD, "fits one frame");
        let next = u16::from_le_bytes([ans[0], ans[1]]);
        pages += 1;
        let mut r = &ans[2..];
        while r.len() >= 3 {
            let idx = u16::from_le_bytes([r[0], r[1]]);
            let len = r[2] as usize;
            let body = &r[3..3 + len];
            assert!((ftxlog::LINK_HEAD..=ftxlog::LINK_MAX).contains(&len), "variable length {len}");
            let e = ftxlog::decode_link(body).expect("online record decodes");
            // newest first: index i is written[written.len() - 1 - i]
            let expect = written[written.len() - 1 - idx as usize];
            assert_eq!(e, expect, "record {idx}");
            assert_eq!(e, Data::ftx_log(&s, idx).unwrap());
            got.push((idx, e));
            r = &r[3 + len..];
        }
        assert!(r.is_empty(), "whole records only");
        if next as usize >= n as usize {
            break;
        }
        assert!(next > first, "next advances");
        first = next;
    }
    assert_eq!(got.len(), n as usize);
    assert_eq!(got.iter().map(|&(i, _)| i).collect::<Vec<_>>(), (0..n).collect::<Vec<_>>());
    assert!(pages > 1, "pages through 10 records: {pages}");
}

/// A page stops before it would exceed `MAX_PAYLOAD`; the next page continues where it stopped. Records are
/// variable length: full 43-byte rows take five per frame.
#[test]
fn link_read_many_ftx_log_page_boundary_and_max_payload() {
    let s = FlashStore::mount(SimFlash::new(), NoData);
    let mut a = app();
    let mut link = Session::new(true);
    let mut now = 1_000;
    hello(&mut a, &mut link, &s, &mut now);

    let long = *b"0123456789012345678901234567";
    for n in 0..7 {
        let (_, j) = job_with(n, &long);
        assert!(s.ftx_log_submit(j));
    }
    assert_eq!(Data::ftx_logs(&s), 7);

    let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ_MANY, &many_req(what::FTX_LOG, 0, 200));
    assert_eq!(st, 0);
    assert!(ans.len() <= MAX_PAYLOAD - 1, "{} after status", ans.len());
    assert_eq!(u16::from_le_bytes([ans[0], ans[1]]), 5, "5 full rows fill a frame");
    assert_eq!(ans.len(), 2 + 5 * (3 + ftxlog::LINK_MAX));
    let mut r = &ans[2..];
    for idx in 0..5u16 {
        let len = r[2] as usize;
        assert_eq!(len, ftxlog::LINK_MAX);
        let e = ftxlog::decode_link(&r[3..3 + len]).unwrap();
        assert_eq!(e.utc_slot, 1_700_000_000 + (6 - idx as u32), "newest first");
        r = &r[3 + len..];
    }
    assert!(r.is_empty());

    let (st, ans) = ask(&mut a, &mut link, &s, &mut now, msg::READ_MANY, &many_req(what::FTX_LOG, 5, 200));
    assert_eq!(st, 0);
    assert_eq!(u16::from_le_bytes([ans[0], ans[1]]), 7);
    assert_eq!(ans.len(), 2 + 2 * (3 + ftxlog::LINK_MAX));
}

/// A channel record as the link's `what::CHANNEL` expects (`channel_save`: CHAN-21/Appendix G, 41 bytes).
fn channel_rec(n: u16, name: &[u8]) -> Vec<u8> {
    use ferrite_app::chan::{Channel, NO_ZONE};
    use ferrite_app::persist::{Persist, Sink as PersistSink};
    use ferrite_app::slot::DEFAULT_CFG;
    struct Bytes(Vec<u8>);
    impl PersistSink for Bytes {
        fn put(&mut self, b: &[u8]) {
            self.0.extend_from_slice(b);
        }
    }
    let mut c = Channel { num: n, zone: NO_ZONE, rx: 14_652_000, name: [0; 16], cfg: DEFAULT_CFG, flags: 0, tones: 0 };
    c.set_name(name);
    let mut b = Bytes(Vec::new());
    c.num.save(&mut b);
    c.zone.save(&mut b);
    c.rx.save(&mut b);
    PersistSink::put(&mut b, &c.name);
    c.cfg.save(&mut b);
    c.flags.save(&mut b);
    c.tones.save(&mut b);
    b.0
}

/// V14 (host): with 8 FTX jobs in the store's 8-deep queue (`set_deferred(true)`), Console's channel write
/// (`WRITE_MANY` of `what::CHANNEL`) cannot be answered while the FTX jobs have the queue. The link holds that
/// frame (LINK-41.1 `write_room` waits; it is neither applied silently nor a panic), and once the Storage task
/// drains the 8 jobs — all 8 FTX records in the ring, none lost — the same write succeeds.
#[test]
fn v14_channel_write_with_ftx_jobs_queued_waits_then_succeeds() {
    use ferrite_app::chan::ChannelStore;
    let s = FlashStore::mount(SimFlash::new(), NoData);
    let mut a = app();
    let mut link = Session::new(true);
    let mut now = 1_000u32;
    hello(&mut a, &mut link, &s, &mut now);

    s.set_deferred(true);
    for n in 0..8u32 {
        assert!(s.ftx_log_submit(job(n)), "FTX job {n} queued");
    }
    assert!(s.has_jobs());
    assert_eq!(Data::ftx_logs(&s), 0);
    assert_eq!(Data::ftx_log_lost(&s), 0);

    let ch = 5u16;
    let rec = channel_rec(ch, b"V14");
    let mut p = vec![what::CHANNEL];
    p.extend_from_slice(&ch.to_le_bytes());
    p.push(rec.len() as u8);
    p.extend_from_slice(&rec);
    let mut w = [0u8; MAX_WIRE];
    let n = wire::build(msg::WRITE_MANY, 9, &p, &mut w).unwrap();
    for &c in &w[..n] {
        link.feed(c, now, if c == 0 { Some(10_000) } else { None });
    }
    let mut out = Cable(Vec::new());
    for _ in 0..20 {
        now += 10;
        link.poll(&mut a, &s, &Device::default(), &LiveAll::default(), now, &|| 10_000, &mut out);
    }
    assert!(out.0.is_empty(), "the channel write is not accepted while the FTX jobs fill the queue");
    assert!(!link.ready(), "the WRITE_MANY frame is held, not silently dropped");
    assert_eq!(ChannelStore::get(&s, ch), None, "the channel write has not been applied yet");
    assert_eq!(Data::ftx_logs(&s), 0, "queued, not written yet");
    assert_eq!(Data::ftx_log_lost(&s), 0);

    // The Storage task drains the queue: all 8 FTX records reach the ring, none counted lost.
    let mut drained = 0;
    while let Some(j) = s.next_job() {
        assert!(block(s.run(j)));
        drained += 1;
    }
    assert_eq!(drained, 8);
    assert_eq!(Data::ftx_logs(&s), 8);
    assert_eq!(Data::ftx_log_lost(&s), 0);

    // The held request is answered now: the same channel write succeeds.
    for _ in 0..8 {
        now += 10;
        link.poll(&mut a, &s, &Device::default(), &LiveAll::default(), now, &|| 10_000, &mut out);
        if !out.0.is_empty() {
            break;
        }
    }
    let k = out.0.len() - 1;
    let f = wire::parse(&mut out.0[..k]).unwrap();
    assert_eq!((f.ty, f.seq), (msg::WRITE_MANY | wire::ANSWER, 9));
    assert_eq!(f.payload, [0, 1], "the channel write succeeded after the queue drained");
    assert!(link.ready());
    // The channel write itself is a store job too: drain it, then the channel is stored.
    let mut ch_jobs = 0;
    while let Some(j) = s.next_job() {
        assert!(block(s.run(j)));
        ch_jobs += 1;
    }
    assert_eq!(ch_jobs, 1, "the channel write was queued after the FTX jobs");
    let c = ChannelStore::get(&s, ch).expect("channel stored");
    assert_eq!((c.num, c.rx, &c.name[..3]), (ch, 14_652_000, &b"V14"[..]));

    // Sending the same channel write again also succeeds.
    let mut out = Cable(Vec::new());
    let n = wire::build(msg::WRITE_MANY, 10, &p, &mut w).unwrap();
    for &c in &w[..n] {
        link.feed(c, now, if c == 0 { Some(10_000) } else { None });
    }
    for _ in 0..8 {
        now += 10;
        link.poll(&mut a, &s, &Device::default(), &LiveAll::default(), now, &|| 10_000, &mut out);
        if !out.0.is_empty() {
            break;
        }
    }
    let k = out.0.len() - 1;
    let f = wire::parse(&mut out.0[..k]).unwrap();
    assert_eq!((f.ty, f.seq), (msg::WRITE_MANY | wire::ANSWER, 10));
    assert_eq!(f.payload, [0, 1], "retrying the same write succeeds");
    assert_eq!(Data::ftx_logs(&s), 8);
    assert_eq!(Data::ftx_log_lost(&s), 0);
}
