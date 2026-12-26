//! The GPS as the screens read it (manual chapter 28): the GPS task's latest [`GpsFix`] and [`GpsSky`] turned
//! into the [`Data`] answers the GPS pages, Nearby, waypoints and APRS use, with the fix's age (GPS-2), the
//! fixed position when there is no fix (GPS-3), the clock from GPS time (GPS-7), and the arrival alarm
//! (GPS-12). The radio's UI task fills one from the `POSITION` and `SKY` watches; it holds about 160 bytes.
//! With the power manager (GPS-26) the module sleeps between fixes, so the last fix is kept with its age and is
//! the position for [`RECENT_MS`] (GPS-25); [`demand`] says who needs the module awake. GPS-34/FR-13: the
//! normal NMEA set carries GGA and RMC only, so [`GpsSky`] is filled while a GPS Position or Satellites page
//! (`demand(...).sky`) is open; otherwise the sky cache is explicitly empty and the fix's used count, altitude,
//! HDOP and 3D inference still come from GGA.

use crate::data::{Data, Fix, Pos, Sat};
use crate::settings::TIME_ZONES;
use core::cell::Cell;
use ferrite_core::gpspower::GpsDemand;
use ferrite_core::msg::{GpsFix, GpsSky, GpsState};

/// The age a stand-in fix from the fixed position carries (GPS-3): "Mark here" refuses it, as it isn't a fix.
pub const FIXED_AGE: u16 = u16::MAX;
/// GPS-3.1 (decision 388): the phone's position counts while younger than this (Pocket sends one about every 30 s).
pub const PHONE_FRESH_MS: u32 = 120_000;

/// A fix older than this is not shown as current (the position page turns its age amber past 10 s, GPS-15).
pub const STALE_MS: u32 = 10_000;

/// The last fix is the position this long after the module reported it (GPS-25): the status bar's icon solid,
/// Nearby and APRS taking it, its age shown. The module wakes once a minute (GPS-26), so this spans a couple of
/// wakes that found no sky.
pub const RECENT_MS: u32 = 180_000;

/// What the GPS task is asked to do (GPS-1, GPS-4): the module on or off, and off around signals
/// (0 always on, 1 off while receiving, 2 off while transmitting, 3 both).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpsCfg {
    pub on: bool,
    pub rxtx: u8,
}

impl GpsCfg {
    pub const DEFAULT: GpsCfg = GpsCfg { on: true, rxtx: 0 };

    /// Whether the module is powered now, given what the radio is doing.
    pub fn powered(&self, receiving: bool, keyed: bool) -> bool {
        self.on && !(receiving && self.rxtx & 1 != 0) && !(keyed && self.rxtx & 2 != 0)
    }
}

/// What the settings ask of the GPS task (0 6 1, 0 6 8): on for On; for Auto, `auto` (whether a need, or the
/// minute after one, has it powered: [`GpsAuto`], GPS-1.5).
pub fn cfg(set: &crate::settings::Settings, auto: bool) -> GpsCfg {
    use crate::settings::{GPS_AUTO, GPS_ON};
    GpsCfg { on: set.gps == GPS_ON || set.gps == GPS_AUTO && auto, rxtx: set.gps_rxtx & 3 }
}

/// GPS-1.5: in Auto the module stays powered this long after the last need ends, so a screen closed and opened
/// again doesn't cycle it.
pub const AUTO_HOLD_S: u16 = 60;

/// What needs a position now, for Auto (GPS-1.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    /// (a) APRS mode on with position beacons (any beacon mode, or a beacon after voice) using GPS (0 5 5 4 GPS, or no fixed position).
    pub aprs: bool,
    /// (b) A GPS screen open: position, satellites, waypoints, go to a waypoint.
    pub screen: bool,
    /// (c) The arrival alarm armed on the waypoint being gone to (a stored waypoint alone is not a need).
    pub alarm: bool,
    /// (d) The clock from GPS (0 6 6): one fix after power-on ([`GpsAuto`] drops it once taken).
    pub clock: bool,
    /// (e) The satellite screens open (or under their options), or the FTX satellite item up (or under an
    /// alert), with no fixed position: passes need one.
    pub sat: bool,
}

impl Needs {
    pub fn any(&self) -> bool {
        self.aprs || self.screen || self.alarm || self.clock || self.sat
    }
}

/// What needs a position now (GPS-1.5), from the App: `alarm` the arrival alarm armed ([`Arrival::armed`]).
pub fn needs(app: &crate::App, alarm: bool) -> Needs {
    let set = app.settings();
    let c = app.aprs_cfg();
    Needs {
        aprs: app.aprs_positions() && (c.mode() != 0 || c.after_voice) && !(set.fixed_on && set.aprs_fixed),
        screen: matches!(app.screen(), crate::Screen::Gps(_)),
        alarm,
        clock: set.clock_gps,
        sat: (app.sat_open() || crate::ftx::sat_link_open(app)) && !set.fixed_on,
    }
}

/// GPS-1.5: Auto's power, kept by the App: on while something needs a position and for [`AUTO_HOLD_S`] after;
/// never in Low Power Mode (PWR-24.4); the clock's one fix after power-on. Packed to 3 bytes for the App's
/// RAM gate (the u16 is read/written by value).
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub struct GpsAuto {
    /// When a need was last seen, in seconds (wrapping: only the minute after it counts; the App's RAM budget).
    need_at: u16,
    bits: u8,
}

const AUTO_POWERED: u8 = 1;
/// The power-on clock fix is taken, or won't be: Low Power Mode came first (GPS-1.5, PWR-24.4).
const AUTO_CLOCK_DONE: u8 = 2;

impl GpsAuto {
    pub const fn new() -> Self {
        GpsAuto { need_at: 0, bits: 0 }
    }

    fn powered_bit(&self) -> bool {
        let bits = self.bits;
        bits & AUTO_POWERED != 0
    }

    fn clock_done(&self) -> bool {
        let bits = self.bits;
        bits & AUTO_CLOCK_DONE != 0
    }

    /// One look: 0 6 1's stored value, Low Power Mode, the needs, whether a legal RMC established GPS
    /// clock ownership (never a position fix or `good`), and the time. True while Auto has the module
    /// powered.
    pub fn step(&mut self, now: u32, mode: u8, low_power: bool, mut n: Needs, clock_owned: bool) -> bool {
        // The clock takes one legal RMC after power-on; in Low Power Mode it takes none, and none on
        // leaving. A position fix without a legal RMC time does not consume it (FR-10).
        let mut bits = self.bits;
        if clock_owned || low_power {
            bits |= AUTO_CLOCK_DONE;
        }
        n.clock &= bits & AUTO_CLOCK_DONE == 0;
        let auto = mode == crate::settings::GPS_AUTO && !low_power;
        if auto && n.any() {
            self.need_at = (now / 1000) as u16;
            bits |= AUTO_POWERED;
        } else {
            let need_at = self.need_at;
            if !auto || ((now / 1000) as u16).wrapping_sub(need_at) >= AUTO_HOLD_S {
                bits &= !AUTO_POWERED;
            }
        }
        self.bits = bits;
        bits & AUTO_POWERED != 0
    }

    /// Whether Auto has the module powered (the status-bar icon follows the module, GPS-6).
    pub fn powered(&self) -> bool {
        self.powered_bit()
    }

    /// Whether the power-on clock fix is still to come.
    pub fn clock_pending(&self) -> bool {
        !self.clock_done()
    }
}

/// GPS-1.5: Auto's look, once a turn of the UI loop (the firmware's and the simulator's): the needs from the App
/// and the alarm, a real fix from `data`; [`crate::App::gps_cfg`] then says what the GPS task does.
pub fn auto_step(app: &mut crate::App, data: &dyn Data, alarm: bool, now: u32) {
    let mut n = needs(app, alarm);
    // GPS-33.1: a Beacon now waiting for a fresh fix powers Auto too (not with the fixed source, which needs no fix)
    let set = app.settings();
    n.aprs |= app.aprs_positions() && !(set.fixed_on && set.aprs_fixed) && data.beacon().fix_wait;
    // FR-10: only a legal RMC time sample establishing GpsOwned completes the power-on clock need.
    let clock_owned = app.clock_owner() == ferrite_core::utc::ClockOwner::GpsOwned;
    let (mode, lpm) = (app.settings().gps, app.low_power());
    app.gps_auto.step(now, mode, lpm, n, clock_owned);
}

/// Who needs the GPS module awake now (GPS-26 to GPS-28), for the GPS task's power manager: GPS on (0 6 1); a GPS
/// screen open (position, satellites, waypoints, go to) or the arrival alarm armed (`alarm`); smart or distance
/// beaconing; the next timed beacon, `now_ms` plus its seconds (APRS mode on). `sky` (GPS-34): the position or
/// satellites page is open, the two that show satellites in view (from GSV and GSA).
pub fn demand(app: &crate::App, data: &dyn Data, alarm: bool, now_ms: u32) -> GpsDemand {
    use crate::screens::gps::Page;
    let mut watch = alarm || matches!(app.screen(), crate::Screen::Gps(_));
    let sky = matches!(app.screen(), crate::Screen::Gps(g) if matches!(g.page, Page::Position | Page::Satellites));
    let (mut track, mut beacon_at) = (false, None);
    if app.aprs_positions() && !(app.settings().fixed_on && app.settings().aprs_fixed) {
        let c = data.aprs_cfg();
        let b = data.beacon();
        track = c.smart();
        // GPS-33.1: a beacon waiting for a fresh fix keeps the module awake (a wake now, not the next planned one)
        watch |= b.fix_wait;
        // Due now or overdue (waiting for a fix, the relay or a callsign) holds nothing: the minute wakes bring the fix.
        beacon_at = b.next_s.filter(|&s| s > 0).map(|s| now_ms.wrapping_add(s.saturating_mul(1000)));
    }
    GpsDemand { on: app.gps_cfg().on, watch, track, beacon_at, sky }
}

/// The arrival alarm's radius in metres, 0 when off (0 6 7, GPS-12).
pub fn arrival_radius_m(set: &crate::settings::Settings) -> u32 {
    crate::settings::ARRIVAL_M[set.arrival as usize % crate::settings::ARRIVAL_M.len()] as u32
}

/// The GPS's latest, read by the screens through the store (the radio's [`Data`] owner).
pub struct GpsData {
    fix: Cell<GpsFix>,
    /// The last report with a position (kept while the module sleeps or searches again; gone with GPS off).
    good: Cell<Option<GpsFix>>,
    sky: Cell<GpsSky>,
    /// Milliseconds now, the same clock as [`GpsFix::at_ms`].
    now: Cell<u32>,
    /// The fixed position (0 6 9), used when there is no fix (GPS-3).
    fixed: Cell<Option<Pos>>,
    /// GPS-25: the GPS is on or Auto (not Off, not Low Power Mode): the last fix is kept while the module is
    /// powered down (Auto's sleep, GPS-4's), and dropped only when this goes false.
    enabled: Cell<bool>,
    /// GPS-3.1: the phone's last position and when it was taken (the [`GpsData::now`] clock).
    phone: Cell<Option<(crate::data::PhonePos, u32)>>,
    ver: Cell<u32>,
}

impl Default for GpsData {
    fn default() -> Self {
        Self::new()
    }
}

impl GpsData {
    pub const fn new() -> Self {
        GpsData {
            fix: Cell::new(GpsFix { on: false, fix: 0, used: 0, view: 0, lat: 0, lon: 0, alt_dm: 0, speed_kn10: 0, course10: 0, hdop10: 0, unix: 0, at_ms: 0 }),
            good: Cell::new(None),
            sky: Cell::new(GpsSky { n: 0, sat: [ferrite_core::msg::SkySat { prn: 0, snr: 0, elev: 0, azim_2: 0, flags: 0 }; 16] }),
            now: Cell::new(0),
            fixed: Cell::new(None),
            enabled: Cell::new(true),
            phone: Cell::new(None),
            ver: Cell::new(0),
        }
    }

    /// A new fix from the GPS task. The module powered down (`on` false) keeps the last fix (GPS-25: Auto's sleep
    /// too, ferrite#749; until 0.9.18 Auto's sleep dropped it, and Beacon now had to wake the module for a fix
    /// seconds old); [`GpsData::set_enabled`] drops it.
    pub fn set_fix(&self, f: GpsFix) {
        if f != self.fix.get() {
            self.fix.set(f);
            if f.has_fix() {
                self.good.set(Some(f));
            }
            self.bump();
        }
    }

    /// GPS-25: whether the GPS is on or Auto (from the settings, each turn of the UI loop): off (GPS Off, or Low
    /// Power Mode) drops the last fix.
    pub fn set_enabled(&self, on: bool) {
        if on != self.enabled.get() {
            self.enabled.set(on);
            if !on {
                self.good.set(None);
            }
            self.bump();
        }
    }

    pub fn set_sky(&self, s: GpsSky) {
        if s != self.sky.get() {
            self.sky.set(s);
            self.bump();
        }
    }

    /// GPS-3.1 (LINK-72): the phone's position, taken `age_s` before now.
    pub fn set_phone(&self, p: crate::data::PhonePos) {
        let at = self.now.get().wrapping_sub(p.age_s as u32 * 1000);
        self.phone.set(Some((p, at)));
        self.bump();
    }

    /// GPS-3.1: the phone's position while fresh ([`PHONE_FRESH_MS`]), and its age now (s).
    fn phone_fresh(&self) -> Option<(crate::data::PhonePos, u32)> {
        self.phone.get().map(|(p, at)| (p, self.now.get().wrapping_sub(at))).filter(|&(_, ms)| ms < PHONE_FRESH_MS).map(|(p, ms)| (p, ms / 1000))
    }

    /// The fixed position from the settings (None: none set).
    pub fn set_fixed(&self, p: Option<Pos>) {
        if p != self.fixed.get() {
            self.fixed.set(p);
            self.bump();
        }
    }

    /// Time passes: a fix going stale is a change the screens see.
    pub fn tick(&self, now_ms: u32) {
        let was = self.current();
        self.now.set(now_ms);
        if self.current() != was {
            self.bump();
        }
    }

    fn bump(&self) {
        self.ver.set(self.ver.get().wrapping_add(1));
    }

    /// The raw fix as the GPS task sent it.
    pub fn raw(&self) -> GpsFix {
        self.fix.get()
    }

    /// The last fix while it is recent (GPS-25): reported within [`RECENT_MS`].
    fn recent(&self) -> Option<GpsFix> {
        self.good.get().filter(|f| self.enabled.get() && self.now.get().wrapping_sub(f.at_ms) < RECENT_MS)
    }

    /// Whether there is a recent fix (what a tick watches change).
    fn current(&self) -> bool {
        self.recent().is_some()
    }

    /// The status bar's GPS state (GPS-6): solid with a fix in the last [`RECENT_MS`], not while the module
    /// merely runs; and the satellites the fix used.
    pub fn state(&self) -> (GpsState, u8) {
        let f = self.fix.get();
        match (f.on, self.recent()) {
            (false, _) => (GpsState::Off, 0),
            (true, None) => (GpsState::Searching, f.used),
            (true, Some(g)) => (GpsState::Fix, g.used),
        }
    }

    /// The position users take (GPS-3): a recent fix, else the fixed position, else none.
    pub fn position(&self) -> Option<Pos> {
        if let Some(f) = self.recent() {
            return Some(Pos { lat: f.lat, lon: f.lon });
        }
        self.fixed.get()
    }
}

/// Minutes since local midnight for UTC seconds `utc` in time zone `tz` (an index into [`TIME_ZONES`]), and
/// whether that is UTC itself (the bar shows `Z`, GPS-8).
pub fn local_clock(utc: u32, tz: u8) -> (u16, bool) {
    let q = TIME_ZONES[tz as usize % TIME_ZONES.len()] as i32;
    let min = (utc / 60) as i64 + q as i64 * 15;
    (min.rem_euclid(1440) as u16, q == 0)
}

/// A clock typed by hand (GPS-23): 12 digits YYYYMMDDhhmm, years 2000-2099, as seconds since 1970 in the
/// same time it was typed in (local); None if it isn't a real date and time.
pub fn parse_clock(t: &[u8]) -> Option<u32> {
    if t.len() != 12 || !t.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n = |a: usize, b: usize| t[a..b].iter().fold(0u32, |v, &c| v * 10 + (c - b'0') as u32);
    let (y, m, d, hh, mm) = (n(0, 4), n(4, 6), n(6, 8), n(8, 10), n(10, 12));
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(2000..=2099).contains(&y) || !(1..=12).contains(&m) || d == 0 || d > days[m as usize - 1] {
        return None;
    }
    ferrite_core::gps::unix_time(d * 10_000 + m * 100 + y % 100, hh * 10_000 + mm * 100)
}

/// Local seconds (as [`parse_clock`] gives them) back to UTC for time zone `tz` (an index into [`TIME_ZONES`]).
pub fn local_to_utc(local: u32, tz: u8) -> u32 {
    let q = TIME_ZONES[tz as usize % TIME_ZONES.len()] as i32;
    (local as i64 - q as i64 * 900) as u32
}

/// Metres between two positions (equirectangular: plenty for the arrival radii of 50 m to 1 km).
pub fn metres(a: Pos, b: Pos) -> u32 {
    let lat = ((a.lat as f32 + b.lat as f32) * 0.5e-7).to_radians();
    let dy = (a.lat - b.lat) as f32 * 1e-7;
    let dx = (a.lon - b.lon) as f32 * 1e-7 * cos(lat);
    let deg = sqrt(dx * dx + dy * dy);
    (deg * 111_195.0) as u32
}

// no_std: the two float helpers the arrival check needs.
fn cos(x: f32) -> f32 {
    // Bhaskara-free: a short Taylor series is plenty for |x| <= 90 degrees.
    let x2 = x * x;
    1.0 - x2 / 2.0 + x2 * x2 / 24.0 - x2 * x2 * x2 / 720.0
}

fn sqrt(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut r = x.max(1e-12);
    for _ in 0..20 {
        r = 0.5 * (r + x / r);
    }
    r
}

/// The arrival alarm (GPS-12): fires once when a current fix comes within `radius_m` of the waypoint being
/// gone to, and is armed again by a new target or by leaving twice the radius.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arrival {
    target: Option<(u16, Pos)>,
    fired: bool,
}

impl Arrival {
    /// The waypoint being gone to (its index and position); None stops watching.
    pub fn target(&mut self, t: Option<(u16, Pos)>) {
        if t.map(|t| t.0) != self.target.map(|t| t.0) {
            *self = Arrival { target: t, fired: false };
        }
    }

    /// Watching a waypoint: the module stays awake (GPS-28) while the radius is on.
    pub fn armed(&self, radius_m: u32) -> bool {
        self.target.is_some() && radius_m > 0
    }

    /// A new position: Some(waypoint index, metres) when the alarm fires.
    pub fn check(&mut self, here: Pos, radius_m: u32) -> Option<(u16, u32)> {
        let (i, at) = self.target?;
        if radius_m == 0 {
            return None;
        }
        let d = metres(here, at);
        if !self.fired && d <= radius_m {
            self.fired = true;
            return Some((i, d));
        }
        if self.fired && d > radius_m * 2 {
            self.fired = false;
        }
        None
    }
}

impl Data for GpsData {
    fn version(&self) -> u32 {
        self.ver.get()
    }

    fn fix(&self) -> Option<Fix> {
        if let Some(f) = self.recent() {
            let age = self.now.get().wrapping_sub(f.at_ms) / 1000;
            return Some(Fix {
                pos: Pos { lat: f.lat, lon: f.lon },
                three_d: f.fix >= 3,
                alt_m: f.alt_dm / 10,
                speed_kmh: ((f.speed_kn10 as u32 * 1852 + 5000) / 10_000) as u16,
                heading: f.course10 / 10,
                hdop_x10: f.hdop10,
                used: f.used,
                age_s: age.min(u16::MAX as u32) as u16,
                // Legacy position display only: the unified UTC clock is `App::utc_at`, not GpsFix.
                utc_s: if f.unix != 0 { f.unix % 86_400 } else { 0 },
                phone: false,
            });
        }
        // GPS-3.1 (decision 388): then the phone's, while fresh, marked as the phone's (never beaconed)
        if let Some((p, age)) = self.phone_fresh() {
            return Some(Fix { pos: p.pos, three_d: p.alt_m.is_some(), alt_m: p.alt_m.unwrap_or(0) as i32, speed_kmh: 0, heading: 0, hdop_x10: 0, used: 0, age_s: age.min(u16::MAX as u32 - 1) as u16, utc_s: 0, phone: true });
        }
        // GPS-3: the fixed position stands in, as an old 2D fix with nothing heard.
        self.fixed.get().map(|pos| Fix { pos, three_d: false, alt_m: 0, speed_kmh: 0, heading: 0, hdop_x10: 0, used: 0, age_s: FIXED_AGE, utc_s: 0, phone: false })
    }

    fn sats(&self) -> u8 {
        if self.fix.get().on { self.sky.get().n } else { 0 }
    }

    fn sat(&self, i: u8) -> Option<Sat> {
        let sky = self.sky.get();
        if i >= sky.n || !self.fix.get().on {
            return None;
        }
        let s = sky.sat[i as usize];
        Some(Sat { prn: s.prn, snr: s.snr, used: s.flags & 1 != 0, beidou: s.flags & 2 != 0, elev: s.elev, azim: s.azim_2 as u16 * 2 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix_at(at_ms: u32) -> GpsFix {
        GpsFix { on: true, fix: 3, used: 9, view: 15, lat: 454_215_833, lon: -756_976_667, alt_dm: 712, speed_kn10: 126, course10: 873, hdop10: 9, unix: 1_791_383_530, at_ms }
    }

    /// GPS-25: a fix is the position for 3 minutes after the module last reported it, with its age; after that the
    /// state reads searching and no fix is offered. A report without a fix (the module waking, searching) keeps
    /// the last one; GPS off drops it.
    #[test]
    fn fix_age_and_state() {
        let g = GpsData::new();
        assert_eq!(g.state().0, GpsState::Off);
        assert!(g.fix().is_none());
        g.set_fix(fix_at(1000));
        g.tick(3000);
        let f = g.fix().unwrap();
        assert_eq!((f.age_s, f.alt_m, f.speed_kmh, f.heading, f.used, f.three_d), (2, 71, 23, 87, 9, true));
        assert_eq!(f.utc_s, 1_791_383_530 % 86_400, "legacy fix display only; UTC is the UtcClock");
        assert_eq!(g.state(), (GpsState::Fix, 9));
        g.tick(61_000); // the module asleep a minute: the fix stands, a minute old
        assert_eq!(g.fix().unwrap().age_s, 60);
        assert_eq!(g.state(), (GpsState::Fix, 9));
        g.set_fix(GpsFix { on: true, used: 2, at_ms: 62_000, ..GpsFix::default() }); // awake, no fix yet
        g.tick(62_000);
        assert_eq!(g.fix().unwrap().age_s, 61, "the last fix kept");
        let v = g.version();
        g.tick(181_500); // past RECENT_MS: no longer current, and the screens hear of it
        assert_ne!(g.version(), v);
        assert!(g.fix().is_none());
        assert_eq!(g.state(), (GpsState::Searching, 2));
        g.set_fix(fix_at(182_000));
        g.tick(182_000);
        assert!(g.fix().is_some());
        g.set_fix(GpsFix::default()); // GPS off
        g.set_enabled(false);
        assert!(g.fix().is_none());
        assert_eq!(g.state().0, GpsState::Off);
    }

    /// GPS-25 (ferrite#749, Discord): Auto powering the module down (nothing needs it) keeps the last fix current
    /// for its 3 minutes, so Beacon now sends it at once rather than waiting to wake the module; the icon goes, as
    /// GPS-6 has Auto's show only while the module is powered. GPS Off (or Low Power Mode) drops the fix.
    #[test]
    fn auto_sleep_keeps_the_fix() {
        let g = GpsData::new();
        g.set_fix(fix_at(1000));
        g.tick(5000);
        g.set_fix(GpsFix { on: false, at_ms: 5000, ..GpsFix::default() }); // Auto: the module off
        g.tick(30_000);
        let f = g.fix().expect("the fix 29 s old, kept");
        assert_eq!(f.age_s, 29);
        assert_eq!(g.position(), Some(Pos { lat: f.pos.lat, lon: f.pos.lon }));
        assert_eq!(g.state().0, GpsState::Off, "GPS-6: Auto's icon only while powered");
        g.tick(182_000);
        assert!(g.fix().is_none(), "past 3 minutes: no longer current");
        g.set_fix(fix_at(190_000));
        g.tick(191_000);
        assert!(g.fix().is_some());
        let v = g.version();
        g.set_enabled(false);
        assert!(g.fix().is_none(), "GPS Off / Low Power Mode drops it");
        assert_ne!(g.version(), v, "and the screens hear of it");
        assert_eq!(g.state().0, GpsState::Searching, "the icon still follows the module's report (fix.on)");
        g.set_enabled(true);
        assert!(g.fix().is_none(), "and it stays dropped");
        g.set_fix(fix_at(200_000));
        g.tick(200_000);
        assert!(g.fix().is_some(), "a new fix is current again");
    }

    /// GPS-3.1 (decision 388): the phone's position comes after the radio's own fix and before the fixed position,
    /// marked as the phone's, while younger than 2 minutes (its age when sent counts); it never counts as the radio's
    /// own fix for GPS Auto; the beacon never takes it (the fixed position instead, or none).
    #[test]
    fn phone_position_between_the_fix_and_the_fixed() {
        use crate::data::PhonePos;
        let g = GpsData::new();
        g.tick(100_000);
        let fixed = Pos { lat: 1, lon: 2 };
        g.set_fixed(Some(fixed));
        let ph = Pos { lat: 491_000_000, lon: -1_231_000_000 };
        g.set_phone(PhonePos { pos: ph, alt_m: Some(40), acc_m: 8, age_s: 10 });
        let f = g.fix().unwrap();
        assert_eq!((f.pos, f.phone, f.age_s, f.alt_m, f.three_d), (ph, true, 10, 40, true), "the phone's before the fixed");
        g.tick(209_000); // 119 s old
        assert!(g.fix().unwrap().phone);
        g.tick(211_000); // 121 s old: stale
        assert_eq!(g.fix().unwrap().pos, fixed, "stale: the fixed position again");
        g.set_phone(PhonePos { pos: ph, alt_m: None, acc_m: 8, age_s: 0 });
        g.set_fix(fix_at(211_000));
        g.tick(211_000);
        assert!(!g.fix().unwrap().phone, "the radio's own fix wins");
        // the beacon: never the phone's
        let mut app = crate::App::new(crate::tests::set());
        let phone_fix = Some(crate::data::Fix { phone: true, ..g.fix().unwrap() });
        assert!(app.beacon_fix(phone_fix).is_none(), "no fixed position: no position to beacon");
        app.set.fixed_on = true;
        app.set.fixed = fixed;
        assert!(app.beacon_fix(phone_fix).is_none(), "GPS Auto: the phone never stands in, even with a fixed position");
        app.settings_mut().gps = crate::settings::GPS_OFF;
        assert_eq!(app.beacon_fix(phone_fix).map(|f| (f.pos, f.phone)), Some((fixed, false)), "GPS off: the fixed position instead");
    }

    /// GPS-3: with no current fix, position users take the fixed position, or none; a current fix wins.
    #[test]
    fn fixed_position_stands_in() {
        let g = GpsData::new();
        assert_eq!(g.position(), None, "no fix and no fixed position: none");
        let p = Pos { lat: 1, lon: 2 };
        g.set_fixed(Some(p));
        assert_eq!(g.position(), Some(p));
        assert_eq!(g.fix().unwrap().pos, p);
        assert_eq!(g.fix().unwrap().age_s, u16::MAX, "marked as old");
        g.set_fix(fix_at(0));
        g.tick(0);
        assert_eq!(g.position(), Some(Pos { lat: 454_215_833, lon: -756_976_667 }), "a current fix wins");
    }

    #[test]
    fn local_clock_offsets() {
        let u = 1_791_383_460u32;
        assert_eq!(local_clock(u, crate::settings::TZ_DEFAULT), ((14 * 60 + 31), true));
        // UTC-4 (index 9 = -16 quarter hours): 10:31, not UTC
        assert_eq!(TIME_ZONES[9], -16);
        assert_eq!(local_clock(1_791_383_460, 9), ((10 * 60 + 31), false));
        // across midnight
        assert_eq!(local_clock(60, 9).0, 20 * 60 + 1);
    }

    /// GPS-4: GPS during RX/TX powers the module off for the chosen cases (receiving, transmitting, both) and
    /// on otherwise.
    #[test]
    fn powered_around_signals() {
        let c = GpsCfg { on: true, rxtx: 1 };
        assert!(c.powered(false, true));
        assert!(!c.powered(true, false));
        assert!(!GpsCfg { on: true, rxtx: 3 }.powered(false, true));
        assert!(!GpsCfg { on: false, rxtx: 0 }.powered(false, false));
        assert!(GpsCfg::DEFAULT.powered(true, true));
    }

    /// GPS-12: the arrival alarm fires once inside the radius, and again only after leaving it.
    #[test]
    fn arrival_fires_once() {
        let wp = Pos { lat: 454_215_833, lon: -756_976_667 };
        let mut a = Arrival::default();
        assert_eq!(a.check(wp, 100), None, "no target");
        a.target(Some((3, wp)));
        let far = Pos { lat: wp.lat + 50_000, lon: wp.lon }; // about 556 m north
        assert_eq!(a.check(far, 100), None);
        let near = Pos { lat: wp.lat + 5_000, lon: wp.lon }; // about 56 m
        let (i, d) = a.check(near, 100).unwrap();
        assert_eq!(i, 3);
        assert!((50..=62).contains(&d), "{d}");
        assert_eq!(a.check(near, 100), None, "once");
        assert_eq!(a.check(far, 100), None); // beyond twice the radius: armed again
        assert!(a.check(near, 100).is_some());
        assert_eq!(a.check(near, 0), None, "radius off");
        let east = Pos { lat: wp.lat, lon: wp.lon + 10_000 }; // 0.001 deg at 45.4 N is about 78 m
        assert!((74..=82).contains(&metres(wp, east)), "{}", metres(wp, east));
    }

    /// GPS-26 to GPS-28: who needs the module: GPS off, a GPS screen or the alarm, smart beaconing, the next
    /// timed beacon (APRS mode on only); GPS-34.3: the position or satellites page asks for GSV every fix.
    #[test]
    fn demand_from_the_app() {
        struct D(crate::aprs::AprsCfg, Option<u32>, bool);
        impl Data for D {
            fn version(&self) -> u32 {
                0
            }
            fn aprs_cfg(&self) -> crate::aprs::AprsCfg {
                self.0
            }
            fn beacon(&self) -> crate::data::Beacon {
                crate::data::Beacon { waiting: false, next_s: self.1, fix_wait: self.2, ..Default::default() }
            }
        }
        let mut app = crate::App::new(crate::tests::set());
        app.settings_mut().gps = crate::settings::GPS_ON; // Auto by default (GPS-1.4)
        let timed = D(crate::aprs::AprsCfg { beacon: 2 + 3, ..crate::aprs::AprsCfg::DEFAULT }, Some(400), false); // 10 minutes
        let d = demand(&app, &timed, false, 1000);
        assert_eq!(d, GpsDemand { on: true, watch: false, track: false, beacon_at: None, sky: false }, "APRS mode off: no beacon");
        app.set_aprs_mode(true);
        assert_eq!(demand(&app, &timed, false, 1000).beacon_at, Some(401_000));
        assert!(demand(&app, &timed, true, 1000).watch, "the arrival alarm");
        // GPS-33.1: a beacon waiting for a fresh fix keeps the module awake
        let waiting = D(crate::aprs::AprsCfg { beacon: 2 + 3, ..crate::aprs::AprsCfg::DEFAULT }, Some(0), true);
        assert!(demand(&app, &waiting, false, 1000).watch, "a beacon waiting for a fix");
        assert!(!demand(&app, &timed, false, 1000).watch);
        // The fixed source waits for no fix: no GPS demand from it
        app.settings_mut().fixed_on = true;
        app.settings_mut().aprs_fixed = true;
        assert!(!demand(&app, &waiting, false, 1000).watch, "source Fixed: no fix wait need");
        app.settings_mut().aprs_fixed = false;
        app.settings_mut().fixed_on = false;
        let smart = D(crate::aprs::AprsCfg { beacon: crate::aprs::SMART as u8, ..crate::aprs::AprsCfg::DEFAULT }, None, false);
        assert!(demand(&app, &smart, false, 0).track);
        app.open(crate::screens::nav::Dest::GpsPosition);
        assert!(demand(&app, &smart, false, 0).watch, "the GPS screen");
        // GPS-34.3: the position and satellites pages show satellites in view: GSV every fix; the waypoints don't.
        assert!(demand(&app, &smart, false, 0).sky, "the position page");
        app.screen = crate::Screen::Gps(crate::screens::gps::Gps::new(crate::screens::gps::Page::Satellites));
        assert!(demand(&app, &smart, false, 0).sky, "the satellites page");
        app.open(crate::screens::nav::Dest::Waypoints);
        let d = demand(&app, &smart, false, 0);
        assert!(d.watch && !d.sky, "the waypoints: running, the normal set (GSA and GSV off)");
        app.settings_mut().gps = crate::settings::GPS_OFF;
        assert!(!demand(&app, &smart, false, 0).on);
    }

    /// GPS-1.4: Auto by default (decision 268), off until something needs it; GPS-14: always on when on.
    #[test]
    fn settings_reach_the_gps() {
        use crate::settings::{GPS_AUTO, GPS_OFF, GPS_ON};
        let mut set = crate::settings::Settings::DEFAULT;
        assert_eq!(set.gps, GPS_AUTO, "Auto by default (GPS-1.4)");
        assert_eq!(cfg(&set, false), GpsCfg { on: false, ..GpsCfg::DEFAULT }, "Auto, nothing needing it: off");
        assert_eq!(cfg(&set, true), GpsCfg::DEFAULT, "Auto, needed: on, always on (GPS-14)");
        assert_eq!(arrival_radius_m(&set), 0, "arrival alarm off by default");
        (set.gps, set.gps_rxtx, set.arrival) = (GPS_OFF, 2, 2);
        assert_eq!(cfg(&set, true), GpsCfg { on: false, rxtx: 2 }, "Off: off whatever Auto says");
        set.gps = GPS_ON;
        assert_eq!(cfg(&set, false), GpsCfg { on: true, rxtx: 2 }, "On: on whatever Auto says");
        assert_eq!(arrival_radius_m(&set), 100);
    }

    fn auto_app() -> crate::App {
        let mut app = crate::App::new(crate::tests::set());
        app.settings_mut().gps = crate::settings::GPS_AUTO;
        app.settings_mut().clock_gps = false; // the clock's need tested on its own
        app
    }

    /// A Data with a real fix or none.
    struct F(bool);
    impl Data for F {
        fn version(&self) -> u32 {
            0
        }
        fn fix(&self) -> Option<Fix> {
            self.0.then_some(Fix { pos: Pos { lat: 1, lon: 2 }, three_d: true, alt_m: 0, speed_kmh: 0, heading: 0, hdop_x10: 0, used: 6, age_s: 1, utc_s: 0, phone: false })
        }
    }

    /// GPS-1.5 (a): APRS mode on with position beacons and no fixed position needs it; beacons off, a fixed
    /// position, or APRS mode off don't. A beacon after voice is a position beacon too.
    #[test]
    fn auto_needs_aprs_beacons_without_a_fixed_position() {
        let mut app = auto_app();
        let timed = crate::aprs::AprsCfg { beacon: 2 + 3, ..crate::aprs::AprsCfg::DEFAULT };
        app.set_aprs(timed);
        assert!(!needs(&app, false).any(), "APRS mode off: no need");
        app.set_aprs_mode(true);
        assert!(needs(&app, false).aprs, "timed beacons, no fixed position");
        auto_step(&mut app, &F(false), false, 0);
        assert!(app.gps_cfg().on, "Auto powers the module (GPS-1.5)");
        app.settings_mut().fixed_on = true;
        assert!(needs(&app, false).aprs, "0 5 5 4 GPS still needs the receiver");
        app.settings_mut().aprs_fixed = true;
        assert!(!needs(&app, false).aprs, "0 5 5 4 Fixed: the fixed position stands in (APRS-31)");
        app.settings_mut().aprs_fixed = false;
        app.settings_mut().fixed_on = false;
        app.set_aprs(crate::aprs::AprsCfg { beacon: 0, ..timed });
        assert!(!needs(&app, false).aprs, "beacons off");
        app.set_aprs(crate::aprs::AprsCfg { beacon: 0, after_voice: true, ..timed });
        assert!(needs(&app, false).aprs, "a beacon after voice");
    }

    /// GPS-1.5 (b), (c): a GPS screen open (position, satellites, waypoints, go to) or the arrival alarm armed
    /// needs it; home doesn't, nor a stored waypoint alone.
    #[test]
    fn auto_needs_a_gps_screen_or_the_alarm() {
        use crate::screens::nav::Dest;
        let mut app = auto_app();
        assert!(!needs(&app, false).any(), "home, nothing needs a position");
        for d in [Dest::GpsPosition, Dest::Waypoints] {
            app.open(d);
            assert!(needs(&app, false).screen);
        }
        for p in [crate::screens::gps::Page::Satellites, crate::screens::gps::Page::Go] {
            app.screen = crate::Screen::Gps(crate::screens::gps::Gps::new(p));
            assert!(needs(&app, false).screen);
        }
        app.go_home();
        assert!(!needs(&app, false).any());
        assert!(needs(&app, true).alarm, "the arrival alarm armed (Arrival::armed)");
        let mut a = Arrival::default();
        assert!(!a.armed(100), "no waypoint being gone to: a stored waypoint alone is not a need");
        a.target(Some((0, Pos { lat: 0, lon: 0 })));
        assert!(a.armed(100));
    }

    /// GPS-1.5 (e): the satellite tracker open needs a position unless a fixed one stands in; Auto then powers
    /// the module (a Discord report, ferrite#98: Auto never searched with the tracker open).
    #[test]
    fn auto_needs_the_satellite_tracker_without_a_fixed_position() {
        use crate::screens::nav::Dest;
        let mut app = auto_app();
        app.open(Dest::Satellites);
        assert!(app.sat_open());
        assert!(needs(&app, false).sat, "the tracker, no fixed position");
        auto_step(&mut app, &F(false), false, 0);
        assert!(app.gps_cfg().on, "Auto powers the module for the tracker");
        app.settings_mut().fixed_on = true;
        assert!(!needs(&app, false).sat, "the fixed position stands in (GPS-3)");
        app.settings_mut().fixed_on = false;
        app.go_home();
        assert!(!needs(&app, false).any(), "the tracker closed");
    }

    /// GPS-1.5 (a), APRS-29.2: Tracker (beacons only, APRS mode itself off) needs a position like APRS mode does,
    /// so Auto powers the module for its beacons; a fixed position stands in.
    #[test]
    fn auto_needs_a_position_for_tracker() {
        let mut app = auto_app();
        app.set_aprs_select(1);
        assert!(!app.aprs_on() && app.aprs_positions(), "Tracker: APRS mode off, beacons on");
        assert!(needs(&app, false).aprs, "Tracker's beacons need a position");
        app.settings_mut().fixed_on = true;
        assert!(needs(&app, false).aprs, "0 5 5 4 GPS still needs the receiver");
        app.settings_mut().aprs_fixed = true;
        assert!(!needs(&app, false).aprs, "0 5 5 4 Fixed: the fixed position stands in (APRS-31)");
        app.settings_mut().aprs_fixed = false;
        app.settings_mut().fixed_on = false;
        app.set_aprs_select(0);
        assert!(!needs(&app, false).aprs, "Off needs nothing");
    }

    /// GPS-33.1: with beacons Off (no GPS-1.5 need), a Beacon now waiting for a fresh fix powers Auto's module;
    /// with the fixed source it doesn't (no fix is waited for).
    #[test]
    fn auto_powers_for_a_beacon_waiting() {
        struct W;
        impl Data for W {
            fn version(&self) -> u32 {
                0
            }
            fn beacon(&self) -> crate::data::Beacon {
                crate::data::Beacon { fix_wait: true, ..Default::default() }
            }
        }
        let mut app = auto_app();
        app.set_aprs(crate::aprs::AprsCfg { beacon: 0, ..crate::aprs::AprsCfg::DEFAULT });
        app.set_aprs_mode(true);
        auto_step(&mut app, &F(false), false, 0);
        assert!(!app.gps_cfg().on, "beacons off: no need");
        auto_step(&mut app, &W, false, 1_000);
        assert!(app.gps_cfg().on, "a beacon waiting for a fix");
        let mut app = auto_app();
        app.set_aprs(crate::aprs::AprsCfg { beacon: 0, ..crate::aprs::AprsCfg::DEFAULT });
        app.set_aprs_mode(true);
        app.settings_mut().fixed_on = true;
        app.settings_mut().aprs_fixed = true;
        auto_step(&mut app, &W, false, 0);
        assert!(!app.gps_cfg().on, "source Fixed waits for no fix");
    }

    /// GPS-1.5: when the last need ends the module powers off a minute later, and a screen closed and opened
    /// again inside the minute doesn't cycle it. Off and On don't follow the needs; Auto doesn't power the module
    /// with nothing needing it.
    #[test]
    fn auto_holds_a_minute() {
        use crate::screens::nav::Dest;
        let mut app = auto_app();
        let none = F(false);
        auto_step(&mut app, &none, false, 0);
        assert!(!app.gps_cfg().on, "Auto, no need: off (PA8, as Off)");
        app.open(Dest::GpsPosition);
        auto_step(&mut app, &none, false, 1_000);
        assert!(app.gps_cfg().on && app.gps_auto().powered());
        app.go_home();
        auto_step(&mut app, &none, false, 30_000);
        assert!(app.gps_cfg().on, "held after the screen closed");
        app.open(Dest::Waypoints); // opened again inside the minute: the module stayed on
        auto_step(&mut app, &none, false, 40_000);
        app.go_home();
        auto_step(&mut app, &none, false, 99_000);
        assert!(app.gps_cfg().on, "a minute from the last need (40 s), not the first");
        auto_step(&mut app, &none, false, 100_000);
        assert!(!app.gps_cfg().on, "off a minute after the last need");
        // Off and On
        app.open(Dest::GpsPosition);
        app.settings_mut().gps = crate::settings::GPS_OFF;
        auto_step(&mut app, &none, false, 101_000);
        assert!(!app.gps_cfg().on, "Off: off with a GPS screen open (GPS-1.1)");
        app.go_home();
        app.settings_mut().gps = crate::settings::GPS_ON;
        auto_step(&mut app, &none, false, 102_000);
        assert!(app.gps_cfg().on, "On: on with nothing needing it (GPS-1.2)");
    }

    /// GPS-1.5 (d): the clock from GPS (0 6 6) takes one legal RMC sample after power-on, then nothing more
    /// for the clock; a position fix alone does not consume it; with the clock not from GPS it needs nothing.
    #[test]
    fn auto_power_on_clock_fix() {
        let mut app = auto_app();
        app.settings_mut().clock_gps = true;
        assert!(app.gps_auto().clock_pending());
        auto_step(&mut app, &F(false), false, 0);
        assert!(app.gps_cfg().on, "power-on: the clock's fix");
        auto_step(&mut app, &F(false), false, 300_000);
        assert!(app.gps_cfg().on, "still waiting for the fix");
        // A position fix without a legal RMC time sample does not consume the clock need.
        auto_step(&mut app, &F(true), false, 305_000);
        assert!(app.gps_auto().clock_pending(), "a position fix alone doesn't consume the clock");
        // Only a legal RMC establishing GpsOwned does.
        assert!(app.gps_time_sample(ferrite_core::utc::GpsTimeSample { utc_ms: 1_791_383_530_000, tick: app.now_tick() }));
        auto_step(&mut app, &F(false), false, 310_000);
        assert!(!app.gps_auto().clock_pending(), "the legal RMC takes the clock need");
        auto_step(&mut app, &F(false), false, 364_000);
        assert!(app.gps_cfg().on, "the minute's hold, from the last look that needed it");
        auto_step(&mut app, &F(false), false, 365_000);
        assert!(!app.gps_cfg().on, "then nothing more for the clock");
        let mut app = auto_app(); // 0 6 6 not from GPS: no need
        auto_step(&mut app, &F(false), false, 0);
        assert!(!app.gps_cfg().on);
    }

    /// GPS-1.5, PWR-24.4: in Low Power Mode GPS is off whatever the setting and whatever needs it; a power-on in the
    /// mode takes no clock fix, nor does leaving it.
    #[test]
    fn auto_off_in_low_power_mode() {
        let mut app = auto_app();
        app.settings_mut().clock_gps = true;
        app.set_lpm_mode(1); // On: in at once
        assert!(app.low_power());
        app.open(crate::screens::nav::Dest::GpsPosition);
        auto_step(&mut app, &F(false), false, 0);
        assert!(!app.gps_cfg().on, "Auto: off in the mode");
        assert!(!app.gps_auto().clock_pending(), "a power-on in the mode takes no clock fix");
        app.settings_mut().gps = crate::settings::GPS_ON;
        assert!(!app.gps_cfg().on, "On: off in the mode too");
        app.settings_mut().gps = crate::settings::GPS_AUTO;
        app.set_lpm_mode(0);
        assert!(!app.low_power());
        app.go_home();
        auto_step(&mut app, &F(false), false, 1_000);
        assert!(!app.gps_cfg().on, "left: no clock fix taken on leaving");
    }

    /// GPS-6: the status-bar icon shows while the module is powered: in Auto the GPS task is told off with nothing
    /// needing it, so it publishes "off" and the bar shows no icon; powered, searching.
    #[test]
    fn auto_icon_follows_the_module() {
        let mut app = auto_app();
        auto_step(&mut app, &F(false), false, 0);
        let g = GpsData::new();
        g.set_fix(GpsFix { on: app.gps_cfg().on, ..GpsFix::default() });
        assert_eq!(g.state().0, GpsState::Off, "Auto, unneeded: no icon");
        app.open(crate::screens::nav::Dest::GpsPosition);
        auto_step(&mut app, &F(false), false, 1_000);
        g.set_fix(GpsFix { on: app.gps_cfg().on, at_ms: 1_000, ..GpsFix::default() });
        assert_eq!(g.state().0, GpsState::Searching, "powered: the icon, searching");
    }

    /// GPS-1: 0 6 1 turns Off, Auto, On in turn (stored 0, 2, 1); # resets it to Auto (GPS-1.4).
    #[test]
    fn menu_off_auto_on() {
        use crate::settings::{GPS_AUTO, GPS_OFF, GPS_ON};
        let mut app = crate::App::new(crate::tests::set());
        app.settings_mut().gps = GPS_OFF;
        let shown = |app: &crate::App| {
            let mut b = ferrite_ui::text::Buf::<24>::new();
            crate::screens::groups::wired(app, &ferrite_core::msg::Device::default(), &[6, 1], &mut b);
            std::string::String::from_utf8_lossy(b.as_bytes()).into_owned()
        };
        assert_eq!(shown(&app), "Off");
        for (want, name) in [(GPS_AUTO, "Auto"), (GPS_ON, "On"), (GPS_OFF, "Off")] {
            crate::screens::groups::change(&mut app, &[6, 1], 1);
            assert_eq!((app.settings().gps, shown(&app).as_str()), (want, name));
        }
        crate::screens::groups::change(&mut app, &[6, 1], -1);
        assert_eq!(app.settings().gps, GPS_ON);
        crate::screens::groups::reset(&mut app, &[6, 1]);
        assert_eq!(app.settings().gps, GPS_AUTO);
    }

    /// GPS-23: a typed clock: real dates only, and back to UTC by the zone.
    #[test]
    fn clock_by_hand() {
        let t = parse_clock(b"202610081430").expect("a real date");
        assert_eq!(t, ferrite_core::gps::unix_time(81_026, 143_000).unwrap());
        assert!(parse_clock(b"202602300000").is_none(), "no 30 February");
        assert!(parse_clock(b"202402290000").is_some(), "2024 is a leap year");
        assert!(parse_clock(b"202613010000").is_none());
        assert!(parse_clock(b"202610082460").is_none());
        assert!(parse_clock(b"2026100814").is_none(), "12 digits");
        let utc0 = TIME_ZONES.iter().position(|&q| q == 0).unwrap() as u8;
        assert_eq!(local_to_utc(t, utc0), t);
        if let Some(east) = TIME_ZONES.iter().position(|&q| q == 4) {
            assert_eq!(local_to_utc(t, east as u8), t - 3600, "UTC+1: local is an hour ahead");
        }
    }

    /// GPS-18: the satellites page's list, from the GPS task's sky: used and BeiDou marks, azimuth in degrees;
    /// none while the module is off; a new sky is a change the screens see, the same one again isn't.
    #[test]
    fn satellites() {
        use ferrite_core::msg::{GpsSky, SkySat};
        let g = GpsData::default();
        let mut sky = GpsSky { n: 2, sat: [SkySat::default(); 16] };
        sky.sat[0] = SkySat { prn: 5, snr: 40, elev: 60, azim_2: 90, flags: 1 };
        sky.sat[1] = SkySat { prn: 21, snr: 0, elev: 10, azim_2: 170, flags: 2 };
        let v = g.version();
        g.set_sky(sky);
        assert_eq!(g.version(), v + 1);
        g.set_sky(sky);
        assert_eq!(g.version(), v + 1, "the same sky: no change");
        assert_eq!(g.sats(), 0, "the module off: none");
        assert!(g.sat(0).is_none());
        g.set_fix(GpsFix { on: true, ..GpsFix::default() });
        assert_eq!(g.sats(), 2);
        let s = g.sat(0).unwrap();
        assert_eq!((s.prn, s.snr, s.used, s.beidou, s.elev, s.azim), (5, 40, true, false, 60, 180));
        let s = g.sat(1).unwrap();
        assert_eq!((s.used, s.beidou, s.azim), (false, true, 340));
        assert!(g.sat(2).is_none());
        assert!(g.raw().on);
    }

    /// GPS-34/FR-13: clearing the sky cache when the normal set is back leaves the GGA-derived fix (3D, satellites
    /// used, altitude, HDOP) and the status bar's count untouched; the sky list is explicitly empty until a new
    /// detail-set sky arrives.
    #[test]
    fn normal_set_clears_sky_but_keeps_gga_fix() {
        use ferrite_core::msg::{GpsSky, SkySat};
        let g = GpsData::new();
        g.set_fix(fix_at(1000));
        let mut sky = GpsSky { n: 2, sat: [SkySat::default(); 16] };
        sky.sat[0] = SkySat { prn: 5, snr: 40, elev: 60, azim_2: 90, flags: 1 };
        sky.sat[1] = SkySat { prn: 21, snr: 0, elev: 10, azim_2: 170, flags: 0 };
        g.set_sky(sky);
        g.tick(5000);
        assert_eq!(g.sats(), 2);
        assert!(g.sat(0).is_some());
        let f = g.fix().unwrap();
        assert_eq!((f.three_d, f.used, f.alt_m, f.hdop_x10, f.age_s), (true, 9, 71, 9, 4));
        // The normal set: the firmware clears the sky watch; GSA/GSV state is gone and doesn't come back.
        g.set_sky(GpsSky::default());
        assert_eq!(g.sats(), 0, "explicitly empty, not the old list");
        assert!(g.sat(0).is_none() && g.sat(1).is_none());
        assert_eq!(g.state(), (GpsState::Fix, 9), "the status bar uses GGA's sats_used");
        let f = g.fix().unwrap();
        assert_eq!((f.three_d, f.used, f.alt_m, f.hdop_x10), (true, 9, 71, 9), "GGA fix untouched");
        // A later GGA-only 3D-inferred fix (mode 0, used >= 4) is still current with no sky.
        g.set_fix(GpsFix { fix: 3, used: 7, view: 0, lat: 454_215_833, lon: -756_976_667, alt_dm: 712, hdop10: 9, unix: 1_791_383_530, at_ms: 6000, ..fix_at(6000) });
        g.tick(7000);
        assert_eq!((g.fix().unwrap().three_d, g.fix().unwrap().used, g.sats()), (true, 7, 0));
        // Reopening the detail set fills the sky again.
        g.set_sky(sky);
        assert_eq!(g.sats(), 2);
        assert_eq!(g.sat(0).unwrap().prn, 5);
    }

    /// GPS-12, GPS-28: the arrival alarm keeps the module awake only while it watches a waypoint with a radius.
    #[test]
    fn arrival_armed() {
        let mut a = Arrival::default();
        assert!(!a.armed(100));
        a.target(Some((3, Pos { lat: 0, lon: 0 })));
        assert!(a.armed(100));
        assert!(!a.armed(0), "the alarm off");
        assert_eq!(a.check(Pos { lat: 0, lon: 0 }, 0), None, "no radius: never fires");
    }
}
