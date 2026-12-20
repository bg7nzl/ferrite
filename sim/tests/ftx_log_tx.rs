//! FTX log TX hooks and slot rebuild, driven through the real `App` + `FlashStore<SimFlash, Sample>` in the firmware's
//! own order (`app.set_now` / `tx_log_tick`), plus the slot-rebuild boundaries and the direct
//! `FtxLive::finish_tx_log` KEYED-without-flight branch.

use ferrite_app::data::Data;
use ferrite_app::ftx;
use ferrite_app::sample::Sample;
use ferrite_app::screens::alert::AlertInfo;
use ferrite_app::screens::nav::Dest;
use ferrite_app::settings::{Settings, Text};
use ferrite_app::App;
use ferrite_core::ftxlog::{self, FtxLog};
use ferrite_core::ftx_qso::StrBuf;
use ferrite_core::keys::{Key, PTT_A};
use ferrite_core::msg::{Device, LiveAll, ModeLive, RadioCmd};
use ferrite_sim::simcore::SimCore;
use ferrite_store::sim::SimFlash;
use ferrite_store::{block, FlashStore};
use ferrite_ui::fb::FrameBuffer;

type Store = FlashStore<SimFlash, Sample>;

fn utc_ms(app: &App, store: &Store) -> u64 {
    let (sec, ms) = ftx::utc_clock(app, store);
    u64::from(sec) * 1000 + u64::from(ms)
}

fn live_ftx(tx_done: u8) -> LiveAll {
    LiveAll {
        mode: ModeLive::Ftx { freq: 2_807_400, rssi: -100, si4732: false, loading: 255, tx: false, tx_done },
        ..Default::default()
    }
}

struct Rig {
    app: App,
    store: Store,
    live: LiveAll,
    now: u32,
}

fn rig() -> Rig {
    let set: &'static mut Settings = Box::leak(Box::new(Settings::DEFAULT));
    let alert: &'static mut AlertInfo = Box::leak(Box::new(AlertInfo::NONE));
    let mut app = App::new(set, alert);
    while app.pop_cmd().is_some() {}
    app.settings_mut().set_callsign(b"BG7NZL");
    app.settings_mut().ftx_grid = Text(*b"OL63\0\0");
    app.settings_mut().ftx_qso_mode = 0; // Stateless
    app.settings_mut().ftx_proto = 0; // FT8
    let store = FlashStore::mount(SimFlash::new(), Sample::new());
    let live = live_ftx(0);
    let dev = Device { tx_built: true, ..Default::default() };
    let mut fb = FrameBuffer::new();
    let mut now = 1000u32;
    app.open(Dest::Ftx);
    now += 50;
    app.tick(now, &live, &store);
    app.sat_clock(Some(1_800_000_000), false, None);
    now += 50;
    app.tick(now, &live, &store);
    app.render(&mut fb, &live, &dev, &store);
    for _ in 0..4 {
        app.knob(1, now, &store);
        now += 50;
        app.tick(now, &live, &store);
    }
    let cur = utc_ms(&app, &store);
    let target = (cur / 15_000 + 1) * 15_000 + 1_200;
    now += (target - cur) as u32;
    app.tick(now, &live, &store);
    while app.pop_cmd().is_some() {}
    Rig { app, store, live, now }
}

impl Rig {
    fn launch_cq(&mut self) {
        self.app.key_down(Key::Ptt(PTT_A), self.now, &self.store);
        self.app.key_up(Key::Ptt(PTT_A), self.now + 40, &self.store);
        while self.app.pop_cmd().is_some() {}
    }

    fn tick_at_now(&mut self, ms: u32) {
        self.now += ms;
        self.app.tick(self.now, &self.live, &self.store);
    }

    /// Moves the App clock and UTC to the middle of FT8 slot `slot` (15 s slots), the way `set_now` + a GPS clock
    /// update leave them.
    fn set_utc_slot(&mut self, slot: u32) {
        self.app.set_now(self.now);
        let at = self.now.wrapping_sub(500);
        self.app.sat_clock_at(Some((slot * 15, at)), false, None);
    }
}

fn tx_tick(rig: &Rig) {
    ftx::tx_log_tick(&rig.app, &rig.live, &rig.store);
}

fn fake_job(text: &str) -> [u8; ftxlog::JOB] {
    ftxlog::encode_job(&FtxLog {
        utc_slot: 0,
        is_rx: false,
        mode: ftxlog::MODE_FT8,
        freq: 28_074_000,
        dt: 500,
        offset: 1500,
        text: StrBuf::from_bytes(text.as_bytes()),
    })
}

fn fill_queue(rig: &Rig) {
    rig.store.set_deferred(true);
    for _ in 0..8 {
        assert!(Data::ftx_log_submit(&rig.store, fake_job("filler")));
    }
}

fn drain_queue(rig: &Rig) {
    while let Some(j) = rig.store.next_job() {
        assert!(block(rig.store.run(j)));
    }
}

/// Q1: the simulator's FTX TX path emits no TX log record; the fake radio never keys or finishes FTX TX.
#[test]
fn q1_simulator_tx_log() {
    let mut sim = SimCore::new(1, false);
    let mut t = 0u32;
    while t < 3000 {
        t += 20;
        sim.step(t);
    }
    sim.set_clock(1_800_000_000);
    sim.app_mut().settings_mut().set_callsign(b"BG7NZL");
    sim.app_mut().settings_mut().ftx_grid = Text(*b"OL63\0\0");
    sim.app_mut().settings_mut().ftx_qso_mode = 0;
    sim.app_mut().settings_mut().ftx_proto = 0;
    sim.app_mut().open(Dest::Ftx);
    t += 100;
    sim.step(t);
    for _ in 0..4 {
        sim.knob(1);
        t += 40;
        sim.step(t);
        t += 40;
        sim.step(t);
    }
    // Wait until +1.2 s into a 15 s slot.
    loop {
        let (sec, ms) = ftx::utc_clock(sim.app(), sim.store());
        let in_slot = (sec % 15) * 1000 + u32::from(ms);
        if (1150..=1350).contains(&in_slot) {
            break;
        }
        t += 20;
        sim.step(t);
    }
    sim.log_cmds(true);
    sim.cmds.clear();
    sim.key(Key::Ptt(PTT_A), true);
    t += 20;
    sim.step(t);
    sim.key(Key::Ptt(PTT_A), false);
    t += 20;
    sim.step(t);
    let launched = sim.cmds.iter().any(|c| matches!(c, RadioCmd::FtxTx { audio_hz, .. } if *audio_hz != 0));
    let mut saw_keyed = false;
    let mut saw_tx_done = false;
    let start_logs = Data::ftx_logs(sim.store());
    let start_lost = sim.store().ftx_log_lost();
    for _ in 0..1000 {
        t += 20;
        sim.step(t);
        saw_keyed |= sim.radio().live.tx.keyed;
        if let ModeLive::Ftx { tx_done, .. } = sim.radio().live.mode {
            saw_tx_done |= tx_done != 0;
        }
    }
    let tx_logs = Data::ftx_logs(sim.store()) - start_logs;
    let tx_lost = sim.store().ftx_log_lost() - start_lost;
    // RX in the same simulator still logs through the same hook.
    let (sec, _) = ftx::utc_clock(sim.app(), sim.store());
    let slot = sec / 15;
    let payload = ftx::pack_ftx("CQ K1ABC FN42").expect("pack");
    sim.ftx_heard(&payload, 1500 * 10, -8, 6, 0, slot);
    let rx_logs = Data::ftx_logs(sim.store()) - start_logs - tx_logs;
    assert!(launched, "the simulator did emit an FtxTx command");
    assert!(!saw_keyed, "FakeRadio never sets live.tx.keyed for FtxTx");
    assert!(!saw_tx_done, "FakeRadio never advances tx_done for FTX");
    assert_eq!((tx_logs, tx_lost), (0, 0), "simulator produces no TX log record and no lost count");
    assert_eq!(rx_logs, 1, "simulator RX hit still logs");
}

/// Q2: a keyed frame whose submit was refused by a full queue and retried in the next slot still records its
/// **launch** slot (the `c2817445` rebuild from `InFlight.slot`), not the slot the retry succeeded in.
#[test]
fn q2_tx_slot_stays_launch_slot_across_boundary() {
    let mut r = rig();
    fill_queue(&r);
    r.launch_cq();
    let launch_slot = (utc_ms(&r.app, &r.store) / 15_000) as u32;
    r.live.tx.keyed = true;
    tx_tick(&r); // LAUNCHED -> KEYED, submit refused by the full queue
    assert_eq!(Data::ftx_logs(&r.store), 0);
    assert_eq!(r.store.ftx_log_lost(), 0);
    // Move the real App clock and UTC into the next slot (without an app.tick that would abandon the frame).
    let next_slot = launch_slot + 1;
    r.now += 15_000;
    r.set_utc_slot(next_slot);
    assert_eq!((utc_ms(&r.app, &r.store) / 15_000) as u32, next_slot, "clock crossed into the next slot");
    drain_queue(&r);
    tx_tick(&r); // retry succeeds now, in the next slot
    drain_queue(&r);
    let log = Data::ftx_log(&r.store, 0).expect("newest record is the TX record");
    assert!(!log.is_rx);
    assert_eq!(log.utc_slot, launch_slot * 2, "the record keeps the launch slot, not the next slot");
    assert_ne!(log.utc_slot, next_slot * 2);
}

/// Q2 control: without moving the App clock, the record carries the launch slot.
#[test]
fn q2_control_same_slot() {
    let mut r = rig();
    fill_queue(&r);
    r.launch_cq();
    let launch_slot = (utc_ms(&r.app, &r.store) / 15_000) as u32;
    r.live.tx.keyed = true;
    tx_tick(&r);
    r.store.set_deferred(false);
    drain_queue(&r);
    tx_tick(&r);
    drain_queue(&r);
    let log = Data::ftx_log(&r.store, 0).expect("TX record");
    assert_eq!(log.utc_slot, launch_slot * 2);
}

/// Q3: keying happens but no `tx_log_tick` observes it before in_flight is cleared: silent drop (0 records, 0 lost).
/// Accepted known boundary (see plan upgrade notes): only a UI loop blocked past a whole frame can miss it.
#[test]
fn q3_keyed_window_silent_drop() {
    // abandon_in_flight path
    let mut r = rig();
    r.launch_cq();
    r.live.tx.keyed = true;
    assert!(r.store.ftx().unwrap().abandon_in_flight());
    tx_tick(&r);
    assert_eq!((Data::ftx_logs(&r.store), r.store.ftx_log_lost()), (0, 0), "keyed frame silently dropped");

    // cancel_all path
    let mut r = rig();
    r.launch_cq();
    r.live.tx.keyed = true;
    let _ = r.store.ftx().unwrap().cancel_all();
    tx_tick(&r);
    assert_eq!((Data::ftx_logs(&r.store), r.store.ftx_log_lost()), (0, 0), "keyed frame silently dropped");
}

/// Q3b: when a tick did observe keyed (state KEYED) and in_flight is then cleared, the next tick counts one lost.
#[test]
fn q3_observed_keyed_then_clear_counts_lost() {
    let mut r = rig();
    r.launch_cq();
    fill_queue(&r);
    r.live.tx.keyed = true;
    tx_tick(&r);
    assert_eq!((Data::ftx_logs(&r.store), r.store.ftx_log_lost()), (0, 0));
    assert!(r.store.ftx().unwrap().abandon_in_flight());
    tx_tick(&r);
    assert_eq!(r.store.ftx_log_lost(), 1);
}

/// Q4: crossing a slot boundary while in_flight is retained (no app.tick / slot_tick to abandon it): the record is
/// still written under the launch slot, not the later current slot.
#[test]
fn q4_hidden_screen_cross_slot() {
    let mut r = rig();
    r.launch_cq();
    let launch_slot = (utc_ms(&r.app, &r.store) / 15_000) as u32;
    fill_queue(&r);
    r.live.tx.keyed = true;
    tx_tick(&r); // KEYED, refused
    let next_slot = launch_slot + 1;
    r.now += 15_000;
    r.set_utc_slot(next_slot);
    tx_tick(&r); // still refused, still no tick/slot_tick -> in_flight retained across the slot
    assert_eq!(Data::ftx_logs(&r.store), 0);
    drain_queue(&r);
    tx_tick(&r);
    drain_queue(&r);
    let log = Data::ftx_log(&r.store, 0).expect("record");
    assert_eq!(log.utc_slot, launch_slot * 2, "the record keeps the launch slot");
    assert_ne!(log.utc_slot, next_slot * 2);
}

/// Q5: an early-returning key path that skips finish_ftx_tx_log still leaves the next tx_log_tick to settle
/// KEYED + no in_flight as one lost record (never stuck KEYED).
#[test]
fn q5_next_tick_settles_keyed_once() {
    let mut r = rig();
    fill_queue(&r);
    r.launch_cq();
    r.live.tx.keyed = true;
    tx_tick(&r); // KEYED, refused
    assert!(r.store.ftx().unwrap().abandon_in_flight());
    tx_tick(&r); // flight none + KEYED -> one lost
    tx_tick(&r);
    tx_tick(&r);
    assert_eq!(r.store.ftx_log_lost(), 1, "settled once by the next tick");
    assert_eq!(Data::ftx_logs(&r.store), 0);
}

/// Q3 real key path: pressing Exit after the radio keyed but before any tick observed it (the screen's Exit
/// handler calls cancel_all) also drops the record silently.
#[test]
fn q3_exit_short_after_keyed_silent_drop() {
    let mut r = rig();
    r.launch_cq();
    r.live.tx.keyed = true;
    r.app.key_down(Key::Exit, r.now, &r.store);
    r.tick_at_now(10);
    r.app.key_up(Key::Exit, r.now, &r.store);
    r.tick_at_now(10);
    while r.app.pop_cmd().is_some() {}
    tx_tick(&r);
    assert_eq!((Data::ftx_logs(&r.store), r.store.ftx_log_lost()), (0, 0), "keyed frame silently dropped by Exit");
}

/// Leave the screen via go_home (the real long-BACK path) before any tick observed keying: stop_mode cancels
/// the radio frame while in_flight stays in the App; finish_ftx_tx_log settles LAUNCHED to NONE without a loss.
#[test]
fn go_home_after_keyed_settles_once() {
    let mut r = rig();
    r.launch_cq();
    r.live.tx.keyed = true;
    r.app.go_home();
    r.tick_at_now(10);
    while r.app.pop_cmd().is_some() {}
    tx_tick(&r);
    tx_tick(&r);
    // keyed was never observed by a tick: LAUNCHED is dropped silently (no record, and lost stays 0 even
    // though the radio did key before the stop). Not stuck and never double counted.
    assert_eq!(r.app.screen().name(), "Home");
    assert_eq!(r.store.ftx_log_lost(), 0);
    assert_eq!(Data::ftx_logs(&r.store), 0);
}

/// Leave the screen via go_home after a tick did observe keying while the queue was full: finish_stopped_tx_log
/// gets one submit attempt, fails, and counts exactly one loss; later ticks do not count again.
#[test]
fn go_home_after_observed_keyed_counts_one_loss() {
    let mut r = rig();
    r.launch_cq();
    fill_queue(&r);
    r.live.tx.keyed = true;
    tx_tick(&r); // KEYED, refused
    assert_eq!(r.store.ftx_log_lost(), 0);
    r.app.go_home();
    r.tick_at_now(10);
    while r.app.pop_cmd().is_some() {}
    tx_tick(&r);
    tx_tick(&r);
    assert_eq!(r.store.ftx_log_lost(), 1, "one attempt at the mode stop, one loss, not repeated");
    assert_eq!(Data::ftx_logs(&r.store), 0);
}

/// Accepted boundary: if the clock steps backwards after launch, the 16-bit rebuild `cur - ((cur - slot) & 0xFFFF)`
/// wraps down by a full circle: the value is 65536 slots off (one whole lap), but nothing panics and the record is
/// still written. We accept this boundary and do not try to fix it.
#[test]
fn tx_slot_clock_rewind_records_one_circle_low() {
    let mut r = rig();
    fill_queue(&r);
    r.launch_cq();
    let launch_slot = (utc_ms(&r.app, &r.store) / 15_000) as u32;
    r.live.tx.keyed = true;
    tx_tick(&r); // KEYED, refused
    assert_eq!(Data::ftx_logs(&r.store), 0);
    // Rewind `app.now` and UTC by one slot, then free the queue and submit.
    let back_slot = launch_slot - 1;
    r.now -= 2_000;
    r.set_utc_slot(back_slot);
    assert_eq!((utc_ms(&r.app, &r.store) / 15_000) as u32, back_slot, "clock stepped back one slot");
    drain_queue(&r);
    tx_tick(&r);
    drain_queue(&r);
    let log = Data::ftx_log(&r.store, 0).expect("the TX record is still written, no panic");
    assert!(!log.is_rx);
    // Accepted boundary: one full circle (65536 slots) lower than the launch slot because the frame's age looks
    // negative in the 16-bit rebuild. Do not fix, just record the known value.
    assert_eq!(log.utc_slot, (launch_slot - 65_536) * 2, "one full circle (65536 slots) low");
}

/// Accepted boundary: a frame submitted more than 65536 slots after launch cannot be told from a frame one lap
/// later by the 16-bit launch slot: the rebuild adds the whole lap. Nothing panics and the record is still written.
#[test]
fn tx_slot_beyond_16_bit_age_records_extra_circle() {
    let mut r = rig();
    fill_queue(&r);
    r.launch_cq();
    let launch_slot = (utc_ms(&r.app, &r.store) / 15_000) as u32;
    r.live.tx.keyed = true;
    tx_tick(&r); // KEYED, refused
    assert_eq!(Data::ftx_logs(&r.store), 0);
    // Move the App clock and UTC forward past a full 65536-slot lap plus one slot, then free the queue.
    let ahead_slot = launch_slot + 65_537;
    r.now += 65_537 * 15_000;
    r.set_utc_slot(ahead_slot);
    assert_eq!((utc_ms(&r.app, &r.store) / 15_000) as u32, ahead_slot, "clock passed a full lap");
    drain_queue(&r);
    tx_tick(&r);
    drain_queue(&r);
    let log = Data::ftx_log(&r.store, 0).expect("the TX record is still written, no panic");
    assert!(!log.is_rx);
    // Accepted boundary: the rebuild rounds the age down to 16 bits, so the recorded value is one circle
    // (65536 slots) ahead of the launch slot. Do not fix, just record the known value.
    assert_eq!(log.utc_slot, (launch_slot + 65_536) * 2, "one full circle (65536 slots) ahead");
}

/// The direct `FtxLive::finish_tx_log` branch `KEYED + in_flight == None`: keyed and unsubmitted, the frame has left
/// flight and FTX mode is no longer running -> exactly one lost count, and a repeated call adds no more.
#[test]
fn finish_tx_log_keyed_without_flight_counts_lost_once() {
    let mut r = rig();
    fill_queue(&r);
    r.launch_cq();
    r.live.tx.keyed = true;
    tx_tick(&r); // KEYED, submit refused
    assert_eq!(r.store.ftx_log_lost(), 0);
    assert!(r.store.ftx().unwrap().abandon_in_flight(), "frame left flight");
    r.app.go_home(); // mode is no longer Ftx; go_home does not settle the log itself
    assert_eq!(r.app.screen().name(), "Home");
    assert_eq!(r.store.ftx_log_lost(), 0);
    let ftx = r.store.ftx().unwrap();
    ftx.finish_tx_log(&r.app, &r.store);
    assert_eq!(r.store.ftx_log_lost(), 1, "KEYED without flight counts one loss");
    ftx.finish_tx_log(&r.app, &r.store);
    assert_eq!(r.store.ftx_log_lost(), 1, "a repeated call does not count again");
    assert_eq!(Data::ftx_logs(&r.store), 0);
}
