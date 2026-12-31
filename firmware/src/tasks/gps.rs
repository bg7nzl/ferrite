//! GPS (manual chapter 28, roadmap 5a): the ATGM336H on USART3 (PB11 in, 9600 baud, as stock) and
//! its power on PA8 (low = on), which this task owns (decision 76).
//!
//! - **Power (GPS-1, GPS-4):** on or off with 0 6 1 (Auto: on while something needs a position, decided in the UI
//!   task by `ferrite_app::gpsdata::auto_step`, GPS-1.5), and off around signals as 0 6 8 asks (the UI sends
//!   [`GPS_CFG`]; the Radio task's [`RF_STATE`] says what it is doing). After a signal the module comes back
//!   2 s later, so a burst of short signals doesn't cycle it. GPS off forgets the fix and publishes "off";
//!   powered off with GPS on, the last fix stays with its age (GPS-25).
//! - **PB10 while keyed (GPS-5, GPS-22):** USART3's TX pin is driven low while any chip transmits and handed
//!   back to the UART after, as stock does (0x080252D8 / 0x0802530C).
//! - **The power manager (GPS-26 to GPS-33, [`ferrite_core::gpspower`]):** with GPS on, the module sleeps between
//!   fixes: `$PCAS12,N` on USART3 TX (CASIC standby, it wakes itself N s later), a wake byte when a GPS screen
//!   or a beacon needs it sooner, a PA8 power cycle when that brings no NMEA (to confirm on the radio). The UI
//!   sends who needs a position ([`GPS_DEMAND`]); nothing goes to the module while keyed.
//! - **The NMEA set (GPS-34, [`ferrite_core::gpspower::NmeaSet`]):** once the module is heard after each power-up
//!   and wake, `$PCAS03` cuts its output to GGA and RMC every fix, with GSA and GSV off; while the position or
//!   satellites page is open GSA and GSV come every fix too. A module still sending a sentence the set turns off
//!   (GLL, VTG or ZDA, or GSA/GSV in the normal set) 2 s later is sent it again.
//! - **The terminal's bench test (TERM-36, `ferrite_core::gpspower::GpsBench`; a bench build's, TERM-38):** `gps nmea off|on`, `gps standby
//!   N [quiet]`, `gps query N`; from NMEA off or a standby until NMEA is on and the standby over, the manager is held
//!   (nothing of its sent, no power cycle) and nothing else goes to the module during a standby.
//! - **Parsing:** [`ferrite_core::gps::Nmea`] (about 260 B, here only). The fix goes to [`POSITION`] for the UI
//!   and the APRS task at most twice a second and whenever it changes state; the satellites go to [`SKY`] once
//!   a second for the sky plot.
//! - **The clock and the screens** are the UI task's: it reads POSITION and SKY into the store's GPS data
//!   (`ferrite_app::gpsdata`), and sets the clock from GPS time (GPS-7).
//! - **Slow flash** (memory.x, since Oct 13, 2026): the task and the parser run from the slow part. It is thread mode,
//!   the UART interrupt (fast) fills the ring, and NMEA at 9600 bd is under 1 KB/s.

use crate::board::GPS_PWR_N;
use crate::chan::{GPS_CFG, GPS_DEMAND, GPS_PHASE, GPS_RECOVER, GPS_SAMPLE, POSITION, RF_BUSY_KEYED, RF_BUSY_RX, RF_STATE, SKY};
use crate::hal::gpio::{pin, Mode, GPIOB};
use crate::hal::uart;
use crate::report::UART_GPS;
use core::sync::atomic::Ordering::Relaxed;
use embassy_time::{Instant, Timer};
use ferrite_app::data::Data;
use ferrite_app::gpsdata::GpsCfg;
use ferrite_app::gpsui::{GpsUiGate, GpsUiHost};
use ferrite_core::gps::Nmea;
#[cfg(feature = "bench")]
use ferrite_core::gpspower::GpsBench;
use ferrite_core::gpspower::{casic, shown, GpsDemand, GpsManager, GpsOut, GpsPhase, NmeaSet, Stray, CASIC_MAX, CAS_NMEA, CAS_STANDBY, POKE};
#[cfg(feature = "bench")]
use ferrite_core::msg::{DebugAns, GGA_MAX, GPS_REPLY_MS};
use ferrite_core::msg::{GpsFix, GpsSky, LiveAll};
use ferrite_core::utc::GpsTimeSample;
use ferrite_radio::gps::GpsPower;

/// The ATGM336H's default rate.
const BAUD: u32 = 9600;
/// USART3 TX to the module.
const GPS_TX: crate::hal::gpio::Pin = pin(GPIOB, 10);
/// How often the task looks: 960 bytes/s at most, and the UART's 1 KB ring holds a second.
const POLL_MS: u64 = 50;
/// PWR-23: the look's period while GPS is off.
const OFF_POLL_MS: u64 = 500;
/// The fix is published at most this often (the module sends once a second, in several sentences).
const PUBLISH_MS: u32 = 500;

/// GPS-22 (TX audit F15): PB10 driven low now, by the Radio task just before a key-up, as stock's PTT press does
/// (0x0801C6D4) before its key-up; the GPS task's next look keeps it low while keyed, or hands it back.
#[cfg(feature = "tx")]
#[inline(always)] // called from the Radio task (fast flash): inlined there, never a call into this task's slow code
pub fn pb10_low_now() {
    GPS_TX.output(false, Mode::OutPp);
    crate::chan::PB10_FORCED.store(true, Relaxed);
}

fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

/// Sends bytes to the module with their cable-log line (TERM-28, GPS-26): "gps: > " and the bytes exactly as they
/// go out, CR and LF shown as `<CR>` `<LF>`, so the bench can check every command. SAFE-8.7: the line says what
/// actually went (and what was dropped when the port stopped taking bytes).
#[inline(never)] // in .slow_text (memory.x)
fn send(b: &[u8]) {
    let sent = uart::write(UART_GPS, b);
    let dropped = b.len() - sent;
    if dropped != 0 {
        uart::note_dropped(dropped);
    }
    let mut t = [0u8; 56];
    let n = shown(b, &mut t);
    crate::bringup::linef(|l| {
        if sent == b.len() {
            let _ = ufmt::uwrite!(l, "gps: > {} ({} bytes)", core::str::from_utf8(&t[..n]).unwrap_or("?"), sent);
        } else {
            let _ = ufmt::uwrite!(
                l,
                "gps: > {} ({} of {} bytes, {} dropped)",
                core::str::from_utf8(&t[..n]).unwrap_or("?"),
                sent,
                b.len(),
                dropped
            );
        }
    });
}

/// A CASIC sentence ([`casic`]) to the module, logged.
#[inline(never)] // in .slow_text (memory.x)
fn send_casic(id: u8, arg: u16) {
    let mut b = [0u8; CASIC_MAX];
    let n = casic(id, arg, &mut b);
    send(&b[..n]);
}

/// TERM-36: the terminal's CASIC sentence, sent now (checked again: only CAS03 NMEA off/on, CAS06 queries and CAS12
/// standby, and nothing during a bench standby, [`GpsBench::command`]), or refused; the first TXT sentence within
/// [`GPS_REPLY_MS`] is its answer (`Query` keeps the wait).
#[cfg(feature = "bench")]
#[inline(never)] // in .slow_text (memory.x)
fn term_send(bench: &mut GpsBench, set: &mut NmeaSet, nmea: &mut Nmea, (id, arg, quiet): (u8, u16, bool), powered: bool, keyed: bool, now: u32) -> Option<Query> {
    let refuse = |why| {
        crate::bringup::linef(|l| {
            let _ = ufmt::uwrite!(l, "gps: bench: refused: {}", why);
        });
        crate::chan::GPS_ANS.signal(DebugAns::Refused(why));
        crate::chan::TERM_WAKE.signal(());
        None
    };
    if !powered {
        return refuse("the GPS module is off (0 6 1)");
    }
    if keyed {
        return refuse("transmitting: PB10 is held low (GPS-22)");
    }
    match bench.command(id, arg, quiet, now) {
        Err(why) => refuse(why),
        Ok((id, arg)) => {
            if quiet {
                crate::bringup::linef(|l| {
                    let _ = ufmt::uwrite!(l, "gps: bench: quiet standby {} s (NMEA off, CAS12 in 100 ms)", arg);
                });
            }
            send_casic(id, arg);
            set.bench_sent(id, arg, now);
            if id == CAS_NMEA {
                nmea.set_sky(arg == 2);
            }
            Some(Query { at: now, data: [0; GGA_MAX], n: 0 })
        }
    }
}

/// A terminal query waiting for its TXT answer.
#[cfg(feature = "bench")]
struct Query {
    at: u32,
    data: [u8; GGA_MAX],
    n: u8,
}

/// The power manager's look (GPS-26 to GPS-33): what it sends the module goes out here, with a line in the cable
/// log (TERM-28); its phase goes to [`GPS_PHASE`]. The power wanted (PA8) is the caller's, through GPS-4's rule.
/// True as the module comes out of standby (its own wake or the byte): the parser has started afresh, so the fix
/// from before the sleep isn't taken for this wake's.
#[inline(never)] // in .slow_text (memory.x): once a look of the GPS task, never from an interrupt
fn manage(mgr: &mut GpsManager, nmea: &mut Nmea, phase: &mut GpsPhase, now: u32, d: &GpsDemand, keyed: bool) -> (GpsOut, bool) {
    let out = mgr.step(now, d, keyed);
    let was = core::mem::replace(phase, mgr.phase(now));
    let woke = matches!(was, GpsPhase::Standby(_)) && !matches!(*phase, GpsPhase::Standby(_));
    if woke {
        nmea.reset();
        crate::bringup::line(b"gps: awake");
    }
    GPS_PHASE.store(phase.pack(), Relaxed);
    if let Some(s) = out.standby_s {
        crate::bringup::linef(|l| {
            let _ = ufmt::uwrite!(l, "gps: standby {} s", s);
        });
        send_casic(CAS_STANDBY, s);
    }
    if out.poke {
        crate::bringup::line(b"gps: wake byte (needed sooner)");
        send(POKE);
    }
    if out.cycled {
        crate::bringup::line(b"gps: no NMEA after a wake: power cycled");
    }
    (out, woke)
}

/// TERM-30: the GGA sentence just parsed, with its `$`, into [`crate::chan::GGA`] for the terminal's `gps`.
#[cfg(any(feature = "line-cmds", feature = "bench"))]
#[inline(never)] // in .slow_text (memory.x): once a second, never from an interrupt
fn keep_gga(nmea: &Nmea, now: u32) {
    crate::chan::GGA.lock(|g| {
        let mut g = g.borrow_mut();
        let s = nmea.last();
        let n = s.len().min(g.data.len() - 1);
        g.data[0] = b'$';
        g.data[1..=n].copy_from_slice(&s[..n]);
        (g.n, g.at_ms) = (n as u8 + 1, now);
    });
}

#[embassy_executor::task]
pub async fn task() {
    GPS_PWR_N.write(true); // off until the first look below decides
    // PWR-23: USART3 runs only while the module is powered; off, its pins float, so PB10 idling high doesn't
    // feed the unpowered module through its RX pin.
    uart::deinit(UART_GPS);
    let mut nmea = Nmea::new();
    let (tx, sky) = (POSITION.sender(), SKY.sender());
    let mut fix_shown = GpsFix::default();
    tx.send(fix_shown);
    let mut cfg = GpsCfg::DEFAULT;
    // The power and PB10 decisions (`ferrite_radio::gps`, host-tested), and when the fix and the sky were last
    // published.
    let mut power = GpsPower::default();
    let (mut mgr, mut demand) = (GpsManager::new(), GpsDemand::default());
    let mut phase = GpsPhase::Off;
    let mut set = NmeaSet::new();
    let (mut fix_at, mut sky_at) = (0u32, 0u32);
    let mut last_state = (false, 0u8);
    // The RMC sentence's `$` receive tick, paired with the marker popped for that byte.
    let mut sentence_tick: Option<u64> = None;
    #[cfg(feature = "bench")]
    let mut query: Option<Query> = None;
    #[cfg(feature = "bench")]
    let mut bench = GpsBench::new();
    // The cable log (TERM-28): sentences and bytes from the module per 5 s while powered, and the fix.
    let (mut sentences, mut bytes, mut log_at) = (0u32, 0u32, 0u32);
    loop {
        if let Some(c) = GPS_CFG.try_take() {
            cfg = c;
        }
        if let Some(d) = GPS_DEMAND.try_take() {
            demand = d;
        }
        let now = now_ms();
        let rf = RF_STATE.load(Relaxed);
        let (keyed, rx) = (rf & RF_BUSY_KEYED != 0, rf & RF_BUSY_RX != 0);
        // GPS-26: the manager's look (standby, wake byte, power cycle); nothing sent while keyed (GPS-32). Held
        // during the terminal's bench test (TERM-36): the module stays powered and gets nothing of the manager's.
        #[cfg(feature = "bench")]
        let held = bench.holds();
        #[cfg(not(feature = "bench"))]
        let held = false;
        let (m, woke) = if held {
            (GpsOut { power: true, ..GpsOut::default() }, false)
        } else {
            manage(&mut mgr, &mut nmea, &mut phase, now, &GpsDemand { on: cfg.on, ..demand }, keyed)
        };
        if woke {
            last_state = (false, 0);
            (sentences, bytes, log_at) = (0, 0, now);
            sentence_tick = None;
            GPS_SAMPLE.reset(); // a sample queued before the wake must not refresh this wake
            GPS_RECOVER.signal(()); // FR-9: clear pending abnormal-RMC candidates only
        }
        // GPS-22: PB10 low while keyed, back to the UART after. GPS-4: off around signals as asked, back on
        // `QUIET_MS` after the last.
        if crate::chan::PB10_FORCED.swap(false, Relaxed) {
            power.forced_low();
        }
        let out = power.step(now, cfg.on && m.power, cfg.powered(rx, keyed), keyed);
        #[cfg(feature = "bench")]
        if out.pb10_low == Some(true) && bench.in_standby() {
            // TERM-36: a transmit during a bench standby holds the module's RX line low (a break), which may wake it.
            crate::bringup::line(b"gps: bench: PB10 low (keyed) during the standby");
        }
        match out.pb10_low {
            Some(true) => GPS_TX.output(false, Mode::OutPp),
            // Back to the UART, or floating while the module is off (PWR-23).
            Some(false) if power.powered && out.power != Some(false) => GPS_TX.output(true, Mode::AfPp),
            Some(false) => GPS_TX.config(Mode::Analog),
            None => {}
        }
        let powered = power.powered;
        if let Some(want) = out.power {
            // PWR-23: the port with the module; PB10 stays low if keyed.
            if want {
                uart::init(UART_GPS, BAUD);
                if keyed {
                    GPS_TX.output(false, Mode::OutPp);
                }
            } else {
                uart::deinit(UART_GPS);
                if keyed {
                    GPS_TX.output(false, Mode::OutPp);
                }
            }
            GPS_PWR_N.write(!want);
            GPS_RECOVER.signal(()); // FR-9: power/reset clears pending abnormal-RMC candidates only
            mgr.powered(now, want);
            crate::bringup::line(if want { b"gps: power on" } else { b"gps: power off" });
            (sentences, bytes, log_at) = (0, 0, now);
            if !want {
                #[cfg(feature = "bench")]
                {
                    if bench.holds() {
                        crate::bringup::line(b"gps: bench: test over (power off: the module's RAM settings are gone)");
                    }
                    bench.off();
                }
                nmea.reset();
                sentence_tick = None;
                GPS_SAMPLE.reset(); // power cycle/off: drop any queued pre-reset sample
                GPS_RECOVER.signal(()); // FR-9: clear pending abnormal-RMC candidates only
                // GPS on but powered off for a while (GPS-4, the power cycle): the last fix stays, with its age.
                fix_shown = GpsFix { on: cfg.on, at_ms: now, ..GpsFix::default() };
                tx.send(fix_shown);
                sky.send(GpsSky::default());
                last_state = (false, 0);
            } else {
                fix_shown = GpsFix { on: true, at_ms: now, ..GpsFix::default() };
                tx.send(fix_shown);
            }
        }
        #[cfg(feature = "bench")]
        if let Some(c) = crate::chan::GPS_SEND.try_take() {
            query = term_send(&mut bench, &mut set, &mut nmea, c, powered, keyed, now);
        }
        // TERM-36.4: a bench command taken just now holds the module from here on, this pass included (the NMEA set
        // below used to go right after a quiet standby's NMEA off).
        #[cfg(feature = "bench")]
        let held = held || bench.holds();
        // A quiet standby's CAS12 and its NMEA on at the latest (TERM-36); not while keyed (PB10 low).
        #[cfg(feature = "bench")]
        if powered && !keyed {
            let was = bench.holds();
            if let Some((id, arg)) = bench.step(now) {
                send_casic(id, arg);
                set.bench_sent(id, arg, now);
                if id == CAS_NMEA {
                    nmea.set_sky(arg == 2);
                }
            }
            if was && !bench.holds() {
                crate::bringup::line(b"gps: bench: over, back to the power manager");
            }
        }
        // GPS-34: Ferrite's NMEA set once the module is heard after a power-up or wake, and the sky variant as the
        // position or satellites page opens and closes; not while keyed (GPS-32: the next look), nor while the bench
        // holds the module. The parser follows the variant actually sent: the normal set drops GSA/GSV state and
        // ignores any still arriving, and its old sky and GSA-derived fix kind are cleared here.
        if powered && !held {
            if let Some(sky_set) = set.step(now, demand.sky, mgr.awake(), keyed) {
                send_casic(CAS_NMEA, 1 + sky_set as u16);
                nmea.set_sky(sky_set);
                if !sky_set {
                    sky.send(GpsSky::default());
                    sky_at = now;
                    let f = nmea.fix(fix_shown.at_ms);
                    if f != fix_shown {
                        fix_shown = f;
                        tx.send(f);
                        last_state = (f.has_fix(), f.fix);
                    }
                }
            }
        }
        let mut fresh = false;
        let mut complete = false;
        while let Some(c) = uart::getc(UART_GPS) {
            if powered {
                bytes += 1;
                // FR-9: stamp every NMEA sentence from its retained `$` first byte's ISR marker. A marker
                // dropped from the fixed FIFO (or absent) leaves this sentence unstamped: it still parses
                // position/fix, but cannot produce a UTC time sample.
                if c == b'$' {
                    sentence_tick = uart::take_marker(UART_GPS);
                }
                let done = nmea.feed(c);
                complete |= done && nmea.fix_complete();
                #[cfg(any(feature = "line-cmds", feature = "bench"))]
                if done && nmea.last_is_gga() {
                    keep_gga(&nmea, now);
                }
                if done {
                    // FR-9: one legal RMC sentence gives the atomic `(utc_ms, rx_tick)` sample,
                    // independent of position/status/GGA/publication throttling.
                    if let (Some(utc_ms), Some(rx_tick)) = (nmea.rmc_utc_ms(), sentence_tick) {
                        GPS_SAMPLE.signal(GpsTimeSample { utc_ms, tick: rx_tick });
                    }
                }
                if done && !held {
                    match set.stray(now, nmea.last()) {
                        Stray::Again => crate::bringup::line(b"gps: NMEA set not taken (a sentence it turns off still coming): again"),
                        Stray::GaveUp => crate::bringup::line(b"gps: NMEA set not taken 3 times: left until the next wake"),
                        Stray::None => {}
                    }
                }
                // TERM-36: the module's answer to a query is a TXT sentence; the first one is kept.
                #[cfg(feature = "bench")]
                if let Some(q) = query.as_mut().filter(|q| q.n == 0 && done) {
                    let s = nmea.last();
                    if s.len() >= 5 && s[2..5] == *b"TXT" {
                        let k = s.len().min(GGA_MAX - 1);
                        q.data[0] = b'$';
                        q.data[1..=k].copy_from_slice(&s[..k]);
                        q.n = k as u8 + 1;
                    }
                }
                sentences += done as u32;
                fresh |= done;
            }
        }
        #[cfg(feature = "bench")]
        if let Some(q) = query.take_if(|q| q.n > 0 || now.wrapping_sub(q.at) >= GPS_REPLY_MS) {
            crate::chan::GPS_ANS.signal(DebugAns::GpsSent { data: q.data, n: q.n });
            crate::chan::TERM_WAKE.signal(());
        }
        // The 5 s counts go on through a standby too (GPS-26): 0 sentences there is the module asleep.
        if powered && now.wrapping_sub(log_at) >= 5_000 {
            let f = nmea.fix(now);
            crate::bringup::linef(|b| {
                let _ = ufmt::uwrite!(b, "gps: {} sentences, {} bytes in 5 s; fix {}D, {} used, {} in view", sentences, bytes, f.fix, f.used, f.view);
            });
            (sentences, bytes, log_at) = (0, 0, now);
        }
        #[cfg(feature = "bench")]
        if powered && fresh && bench.holds() && !keyed {
            // TERM-36: the first sentence in a bench standby (it woke, or never slept), and a quiet standby's NMEA on.
            let (first, on) = bench.heard(now);
            if let Some(s) = first {
                crate::bringup::linef(|l| {
                    let _ = ufmt::uwrite!(l, "gps: bench: NMEA {} s into the standby", s);
                });
            }
            if let Some((id, arg)) = on {
                send_casic(id, arg);
                set.bench_sent(id, arg, now);
                if id == CAS_NMEA {
                    nmea.set_sky(arg == 2);
                }
                crate::bringup::line(b"gps: bench: over, back to the power manager");
            }
        }
        if powered && fresh {
            let f = nmea.fix(now);
            let ignored = if held {
                false
            } else if complete {
                mgr.fix(now, ((f.speed_kn10 as u32 * 1852 + 5000) / 10_000) as u16)
            } else {
                mgr.sentence(now)
            };
            if ignored {
                // Decision 143: NMEA still coming 2 s into a standby; the plan holds to its end all the same.
                crate::bringup::line(b"gps: standby ignored: NMEA still coming");
            }
            let state = (f.has_fix(), f.fix);
            if state != last_state || complete || now.wrapping_sub(fix_at) >= PUBLISH_MS {
                fix_shown = f;
                tx.send(f);
                (fix_at, last_state) = (now, state);
            }
            if now.wrapping_sub(sky_at) >= 1000 {
                sky.send(nmea.sky());
                sky_at = now;
            }
        }
        // PWR-23: every 50 ms while the module is on or wanted, every 500 ms while GPS is off (a key-up's PB10 goes
        // low at once through `pb10_low_now`; the release waits for the next look).
        Timer::after_millis(if power.powered || cfg.on { POLL_MS } else { OFF_POLL_MS })
        .await;
    }
}

/// The GPS seen from the UI task: the watches read into the store's GPS data, the status bar's GPS and clock
/// (GPS-6, GPS-7, GPS-8), the settings sent to the GPS task, and the arrival alarm (GPS-12).
pub struct GpsUi {
    pos: embassy_sync::watch::Receiver<'static, embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex, GpsFix, 3>,
    sky: embassy_sync::watch::Receiver<'static, embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex, GpsSky, 1>,
    cfg: Option<GpsCfg>,
    arrival: ferrite_app::gpsdata::Arrival,
    /// Who needs a position, as last sent to the GPS task (GPS-26).
    demand: Option<GpsDemand>,
    /// FR-9/FR-10: the pending samples and RMC candidates (host-testable state machine; the channels come
    /// from `GpsUiHost` below).
    gate: GpsUiGate,
}

/// The firmware's channel side of [`GpsUiGate`].
struct GpsHost;

impl GpsUiHost for GpsHost {
    fn recover(&mut self) -> bool {
        GPS_RECOVER.try_take().is_some()
    }

    fn sample(&mut self) -> Option<GpsTimeSample> {
        GPS_SAMPLE.try_take()
    }
}

impl GpsUi {
    pub fn new() -> Self {
        GpsUi {
            pos: POSITION.receiver().unwrap(),
            sky: SKY.receiver().unwrap(),
            cfg: None,
            arrival: ferrite_app::gpsdata::Arrival::default(),
            demand: None,
            gate: GpsUiGate::new(),
        }
    }

    /// Every UI pass, before link/terminal input: consume the latest GPS legal-RMC sample and apply it to
    /// the App's one UTC clock immediately (not waiting for housekeeping).
    pub fn pass(&mut self, app: &mut ferrite_app::App, live: &LiveAll, data: &dyn Data) {
        self.gate.pass(app, &mut GpsHost, live, data);
    }

    /// FR-11/T10: refresh the shared transmit-safety state from the latest radio snapshot and store data.
    pub fn observe_tx(&mut self, app: &ferrite_app::App, live: &LiveAll, data: &dyn Data) {
        self.gate.observe_tx(app, live, data);
    }

    /// FR-11/T10: reconcile the trim companion owner after a link poll or other manual-setting entry.
    pub fn reconcile(&mut self, app: &mut ferrite_app::App) {
        self.gate.reconcile(app);
    }

    /// FR-5: a manual clock event at `tick` (a link `TIME_SET`/with-payload `CLOCK` at its receive tick, or a
    /// local `0 6 6` confirm) is decided against every GPS sample already signalled at or before that tick.
    pub fn before_manual(&mut self, app: &mut ferrite_app::App, tick: u64) {
        self.gate.before_manual(app, &mut GpsHost, tick);
    }

    /// FR-5: consume a guarded `0 6 6` confirmation from App's normal key path (local key or remote KEY) and
    /// apply it at its event tick. The guarded path already handled swallow/lock/modal/wake and invalid text
    /// before recording the confirm.
    pub fn take_clock_confirm(&mut self, app: &mut ferrite_app::App) -> bool {
        self.gate.take_clock_confirm(app, &mut GpsHost)
    }

    /// Once a second (housekeeping): fix/sky store data, GPS power demand and display state. Clock state
    /// itself lives only in the App's `UtcClock`; the store's derived view is synced on every UI pass.
    pub fn step(&mut self, app: &mut ferrite_app::App, store: &crate::store::Store, dev: &mut ferrite_core::msg::Device) {
        use ferrite_app::chan::ChannelStore;
        use ferrite_app::data::Data;
        let now = now_ms();
        let g = &store.extra.gps;
        if let Some(f) = self.pos.try_changed() {
            g.set_fix(f);
        }
        if let Some(s) = self.sky.try_changed() {
            g.set_sky(s);
        }
        g.tick(now);
        let set = app.settings();
        g.set_fixed(set.fixed_on.then_some(set.fixed));
        // GPS-25: the last fix stays while the module sleeps (Auto, GPS-4); GPS Off or Low Power Mode drops it
        g.set_enabled(set.gps != ferrite_app::settings::GPS_OFF && !app.low_power());
        // GPS-1.5: Auto powers the module while something needs a position (and a minute after); the arrival
        // alarm armed is one of those needs, as it keeps the module running (GPS-28).
        let alarm = self.arrival.armed(ferrite_app::gpsdata::arrival_radius_m(app.settings()));
        ferrite_app::gpsdata::auto_step(app, store.data(), alarm, now);
        let cfg = app.gps_cfg(); // 0 6 1 (Off, Auto, On), off in Low Power Mode (PWR-24)
        if self.cfg != Some(cfg) {
            GPS_CFG.signal(cfg);
            self.cfg = Some(cfg);
        }
        (dev.gps, dev.sats) = g.state();
        // GPS-26 to GPS-28: who needs the module awake, sent when it changes (a beacon time that only moves with
        // the second's rounding isn't a change); and what the manager has it doing, for Status.
        let d = ferrite_app::gpsdata::demand(app, store.data(), alarm, now);
        let moved = |a: Option<u32>, b: Option<u32>| match (a, b) {
            (Some(a), Some(b)) => a.abs_diff(b) > 2000,
            (a, b) => a.is_some() != b.is_some(),
        };
        if self.demand.is_none_or(|o| GpsDemand { beacon_at: d.beacon_at, ..o } != d || moved(o.beacon_at, d.beacon_at)) {
            GPS_DEMAND.signal(d);
            self.demand = Some(d);
        }
        dev.gps_phase = GpsPhase::unpack(GPS_PHASE.load(Relaxed));
        // SAT-5/FR-10: satellite mode's clock is the App's one UTC clock; only the observer here.
        let here = g.fix().map(|f| (f.pos.lat, f.pos.lon, f.alt_m));
        app.sat_here(here);
        let set = app.settings();
        let snap = app.clock_snapshot();
        match snap.utc_ms {
            Some(ms) => {
                let u = (ms / 1000) as u32;
                let (min, is_utc) = ferrite_app::gpsdata::local_clock(u, set.tz);
                (dev.clock_min, dev.utc) = (Some(min), is_utc);
            }
            None => (dev.clock_min, dev.utc) = (None, false),
        }
        // GPS-12: the waypoint being gone to is the one the Go to page shows; the alarm keeps it after.
        if let ferrite_app::Screen::Gps(s) = app.screen() {
            if s.page == ferrite_app::screens::gps::Page::Go {
                let wp = store.data().waypoint(s.cur.sel).map(|w| (s.cur.sel, w.pos));
                self.arrival.target(wp);
            }
        }
        let radius = ferrite_app::gpsdata::arrival_radius_m(set);
        // Only a fresh fix moves the alarm (GPS-2): the last one, kept while the module sleeps, already counted.
        if let Some(here) = g.fix().filter(|f| f.age_s != ferrite_app::gpsdata::FIXED_AGE && (f.age_s as u32) * 1000 < ferrite_app::gpsdata::STALE_MS).map(|f| f.pos) {
            if let Some((i, m)) = self.arrival.check(here, radius) {
                if let Some(w) = store.data().waypoint(i) {
                    arrived(app, store, &w, m);
                }
            }
        }
    }
}

/// GPS-12: a toast with the waypoint and the distance, an event in the log, and the tone when 0 7 5 4 is on.
fn arrived(app: &mut ferrite_app::App, store: &crate::store::Store, w: &ferrite_app::data::Waypoint, m: u32) {
    use ferrite_app::data::{Event, Src};
    let mut text = ferrite_ui::text::Buf::<64>::new();
    let _ = ufmt::uwrite!(text, "Arrived, {} m", m);
    app.notify(w.name.as_bytes(), text.as_bytes());
    let mut name = ferrite_ui::text::Buf::<20>::new();
    name.set(w.name.as_bytes());
    let e = Event { part: 0, src: Src::Gps, ago_s: 0, freq: 0, slot: 0, unread: true, id: 0, x: 0, y: 0, pos: Some(w.pos), name, text };
    store.log(&e);
    if app.settings().arrival_tone {
        let _ = crate::chan::RADIO.try_send(ferrite_core::msg::RadioCmd::Beep { hz: 880, ms: 400 });
    }
}
