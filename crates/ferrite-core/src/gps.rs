//! GPS (manual chapter 28): an incremental NMEA 0183 reader for the radio's ATGM336H, shared by the firmware's
//! GPS task and the host tests. Feed bytes as they arrive; [`Nmea::fix`] and [`Nmea::sky`] give the shared
//! [`GpsFix`] and [`GpsSky`]. `no_std`, integer only, no allocation.
//!
//! Grown from uradio's `nmea` crate for what the GPS screens need: GGA (fix quality, altitude, HDOP), RMC
//! (validity, position, speed, course, time and date), GSA (2D/3D and which satellites are used) and GSV
//! (satellites in view with elevation, azimuth and signal, for the sky plot, GPS-18). Any talker (GP, GN, GL,
//! GA, BD, GB); checksums checked, bad or overlong sentences counted and dropped. GPS-34 turns GSA and GSV off
//! in the normal NMEA set; [`Nmea::set_sky`] drops what they gave and ignores them until the detail set is back.
//!
//! RAM: 88 B for the line being read, 24 satellites of 6 B, two used-satellite masks: about 260 B, held by the
//! GPS task only.

use crate::msg::{GpsFix, GpsSky, SkySat};

/// A satellite from GSV.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Sat {
    pub prn: u8,
    /// dB-Hz; 0 = tracked but no signal.
    pub snr: u8,
    pub elev: u8,
    pub azim: u16,
    /// Index into the talker list: 0 GP, 1 GL, 2 GA, 3 BD, 4 GB, 5 GQ.
    pub talker: u8,
}

impl Sat {
    fn beidou(&self) -> bool {
        self.talker == 3 || self.talker == 4
    }
}

/// The longest sentence kept (NMEA allows 82 characters with `$` and CR LF).
const LINE: usize = 88;
/// Satellites kept from GSV.
const SATS: usize = 24;
const TALKERS: [&[u8; 2]; 6] = [b"GP", b"GL", b"GA", b"BD", b"GB", b"GQ"];

#[derive(Clone, Copy)]
pub struct Nmea {
    pub sentences: u32,
    pub checksum_errors: u32,
    pub overlong: u32,
    /// RMC status A.
    pub valid: bool,
    /// GGA fix quality, 0 = none.
    pub quality: u8,
    /// GSA mode: 1 none, 2 2D, 3 3D (0 until a GSA).
    pub mode: u8,
    /// GGA's satellites used; GSV's in view, summed over constellations.
    pub sats_used: u8,
    pub sats_view: u8,
    gsv_view: [u8; 6],
    pub sat: [Sat; SATS],
    pub nsat: u8,
    pub hdop10: u16,
    pub alt_dm: i32,
    pub lat_e7: i32,
    pub lon_e7: i32,
    /// hhmmss and ddmmyy from the latest *legal* RMC; `date_dmy` 0 until one has both.
    pub utc_hms: u32,
    pub date_dmy: u32,
    /// Milliseconds since 1970 from the latest legal RMC date and time (0: none); never from GGA.
    rmc_ms: u64,
    /// The last RMC sentence carried a legal UTC date and time (including its fraction).
    rmc_ok: bool,
    pub speed_kn10: u32,
    pub course10: u16,
    /// PRNs used in the fix from GSA, bit n = PRN n (1-63): GPS and the rest, and BeiDou.
    used_gps: u64,
    used_bds: u64,
    /// GSA sentences seen since the last GGA: the masks are rebuilt each second.
    gsa_since_gga: u8,
    /// GGA fixes in a row without an RMC: waits for RMC's speed first, falls back on the second GGA if none comes.
    gga_fixes: u8,
    /// GPS-34: whether the module's NMEA set includes GSA and GSV (the satellite-detail set); false with the
    /// normal set, whose GSA/GSV are ignored and whose old state [`Nmea::set_sky`] forgets.
    sky: bool,
    line: [u8; LINE],
    len: u8,
    in_sentence: bool,
}

/// Field i (0 = the address field) of a comma-separated sentence body.
fn field(body: &[u8], i: usize) -> Option<&[u8]> {
    body.split(|&c| c == b',').nth(i)
}

/// Unsigned decimal with up to `frac` fractional digits, scaled by 10^frac. None when empty, bad, or too big for an
/// i64 once scaled (checked: fifteen digits scaled by 10^5 overflowed, ferrite#534).
fn fixed(s: &[u8], frac: u32) -> Option<i64> {
    if s.is_empty() || s.len() > 15 {
        return None;
    }
    let (mut v, mut seen, mut dot, mut digits) = (0i64, 0, false, false);
    for &c in s {
        match c {
            b'.' if dot => return None,
            b'.' => dot = true,
            b'0'..=b'9' => {
                digits = true;
                if dot {
                    if seen >= frac {
                        continue;
                    }
                    seen += 1;
                }
                v = v.checked_mul(10)?.checked_add((c - b'0') as i64)?;
            }
            _ => return None,
        }
    }
    if !digits {
        return None;
    }
    for _ in seen..frac {
        v = v.checked_mul(10)?;
    }
    Some(v)
}

fn num(body: &[u8], idx: usize, frac: u32) -> Option<i64> {
    field(body, idx).and_then(|f| fixed(f, frac))
}

fn fixed_signed(s: &[u8], frac: u32) -> Option<i64> {
    match s {
        [b'-', rest @ ..] => fixed(rest, frac).map(|v| -v),
        _ => fixed(s, frac),
    }
}

/// ddmm.mmmm or dddmm.mmmm plus hemisphere -> degrees x 1e7.
fn coord(s: &[u8], h: &[u8], out: &mut i32) {
    let Some(v) = fixed(s, 5) else { return }; // ddmm.mmmmm x 1e5
    if h.is_empty() {
        return;
    }
    let (deg, min_e5) = (v / 10_000_000, v % 10_000_000);
    let Some(e7) = deg
        .checked_mul(10_000_000)
        .and_then(|d| min_e5.checked_mul(10).and_then(|m| m.checked_add(3)).map(|m| m / 6).and_then(|m| d.checked_add(m)))
    else {
        return; // overflow: keep the last valid fix
    };
    // a number past i32 would have wrapped into some other position: refused (as drivers/nmea, #163)
    let Ok(e7) = i32::try_from(e7) else { return };
    *out = if h[0] == b'S' || h[0] == b'W' { -e7 } else { e7 };
}

fn hexval(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// Days from 1970-01-01 to a civil date (Howard Hinnant's algorithm), for years 2000-2099 here.
fn days_from_civil(y: i32, m: u32, d: u32) -> i32 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as i32;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

fn digits2(s: &[u8]) -> Option<u32> {
    match s {
        [a, b] if a.is_ascii_digit() && b.is_ascii_digit() => Some(((a - b'0') as u32) * 10 + (b - b'0') as u32),
        _ => None,
    }
}

/// RMC time `hhmmss[.fff]`: complete milliseconds, `.5` = 500 ms, more than three fraction digits
/// truncated to milliseconds, no fraction accepted; illegal times and leap second 60 refused.
pub fn parse_rmc_time(s: &[u8]) -> Option<(u32, u16)> {
    let dot = s.iter().position(|&c| c == b'.');
    let (hms, frac) = match dot {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    if hms.len() != 6 || !hms.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let (hh, mm, ss) = (digits2(&hms[0..2])?, digits2(&hms[2..4])?, digits2(&hms[4..6])?);
    if hh > 23 || mm > 59 || ss > 59 {
        return None; // ss == 60 (leap second) is refused too
    }
    let ms = match frac {
        None => 0,
        Some(f) if f.is_empty() || !f.iter().all(u8::is_ascii_digit) => return None,
        Some(f) => {
            let mut v = 0u16;
            for i in 0..3 {
                v = v * 10 + f.get(i).map_or(0, |&c| (c - b'0') as u16);
            }
            v
        }
    };
    Some((hh * 10_000 + mm * 100 + ss, ms))
}

/// RMC date `ddmmyy` as the module's numeric date (years 2000-2099); impossible dates refused.
pub fn parse_rmc_date(s: &[u8]) -> Option<u32> {
    if s.len() != 6 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let (d, m, yy) = (digits2(&s[0..2])?, digits2(&s[2..4])?, digits2(&s[4..6])?);
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(2000 + yy as i32, m) {
        return None;
    }
    Some(d * 10_000 + m * 100 + yy)
}

/// UTC milliseconds since 1970 from an RMC's ddmmyy, hhmmss and milliseconds; None for a missing or
/// impossible date or time (including second 60).
pub fn unix_time_ms(date_dmy: u32, utc_hms: u32, ms: u16) -> Option<u64> {
    if ms >= 1000 {
        return None;
    }
    let (d, m, yy) = (date_dmy / 10_000, date_dmy / 100 % 100, date_dmy % 100);
    let (hh, mm, ss) = (utc_hms / 10_000, utc_hms / 100 % 100, utc_hms % 100);
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(2000 + yy as i32, m) || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    let days = days_from_civil(2000 + yy as i32, m, d);
    if days < 0 {
        return None;
    }
    let secs = days as u64 * 86_400 + hh as u64 * 3600 + mm as u64 * 60 + ss as u64;
    Some(secs * 1000 + ms as u64)
}

/// UTC seconds since 1970 from RMC's ddmmyy and hhmmss; None for a missing or impossible date.
pub fn unix_time(date_dmy: u32, utc_hms: u32) -> Option<u32> {
    unix_time_ms(date_dmy, utc_hms, 0).map(|ms| (ms / 1000) as u32)
}

impl Default for Nmea {
    fn default() -> Self {
        Self::new()
    }
}

impl Nmea {
    pub const fn new() -> Self {
        Nmea {
            sentences: 0,
            checksum_errors: 0,
            overlong: 0,
            valid: false,
            quality: 0,
            mode: 0,
            sats_used: 0,
            sats_view: 0,
            gsv_view: [0; 6],
            sat: [Sat { prn: 0, snr: 0, elev: 0, azim: 0, talker: 0 }; SATS],
            nsat: 0,
            hdop10: 0,
            alt_dm: 0,
            lat_e7: 0,
            lon_e7: 0,
            utc_hms: 0,
            date_dmy: 0,
            rmc_ms: 0,
            rmc_ok: false,
            speed_kn10: 0,
            course10: 0,
            used_gps: 0,
            used_bds: 0,
            gsa_since_gga: 0,
            gga_fixes: 0,
            sky: true,
            line: [0; LINE],
            len: 0,
            in_sentence: false,
        }
    }

    /// GPS-34: the NMEA set now sent (`sky`: the detail set with GSA and GSV, else the normal set). Turning GSA
    /// and GSV off forgets what they gave — the 2D/3D mode and used masks, the in-view count and the sky list —
    /// and ignores any GSA or GSV still arriving (already on the wire before the module took the normal set, or
    /// the module not taking it), so old satellite data never reads as current. GGA's `sats_used` and `quality`
    /// stay, and [`Nmea::fix`] falls back to its `sats_used >= 4` 3D inference; the detail set fills them again.
    pub fn set_sky(&mut self, sky: bool) {
        self.sky = sky;
        if !sky {
            self.mode = 0;
            self.used_gps = 0;
            self.used_bds = 0;
            self.gsa_since_gga = 0;
            self.sats_view = 0;
            self.gsv_view = [0; 6];
            self.sat = [Sat::default(); SATS];
            self.nsat = 0;
        }
    }

    /// A position fix: RMC valid or GGA quality above 0.
    pub fn has_fix(&self) -> bool {
        self.valid || self.quality > 0
    }

    /// True when a sentence with a good checksum was just parsed.
    pub fn feed(&mut self, c: u8) -> bool {
        if c == b'$' {
            self.in_sentence = true;
            self.len = 0;
            self.rmc_ok = false;
            return false;
        }
        if !self.in_sentence {
            return false;
        }
        if c == b'\r' || c == b'\n' {
            self.in_sentence = false;
            let line = self.line;
            let mut s = &line[..self.len as usize];
            if let Some(nul) = s.iter().position(|&b| b == 0) {
                s = &s[..nul];
            }
            let ok = match s.iter().rposition(|&b| b == b'*') {
                Some(star) if star + 2 < s.len() => {
                    let sum = s[..star].iter().fold(0u8, |a, &b| a ^ b);
                    match (hexval(s[star + 1]), hexval(s[star + 2])) {
                        (Some(hi), Some(lo)) if sum == hi << 4 | lo => Some(star),
                        _ => None,
                    }
                }
                _ => None,
            };
            let Some(star) = ok else {
                self.checksum_errors += 1;
                return false;
            };
            self.sentences += 1;
            self.parse(&s[..star]);
            return true;
        }
        if self.len as usize >= LINE - 1 {
            self.in_sentence = false;
            self.overlong += 1;
            return false;
        }
        self.line[self.len as usize] = c;
        self.len += 1;
        false
    }

    /// The sentence [`Nmea::feed`] just took (after it returned true), without its `$`, checksum included.
    pub fn last(&self) -> &[u8] {
        &self.line[..self.len as usize]
    }

    /// The last sentence was a GGA (any talker).
    pub fn last_is_gga(&self) -> bool {
        self.len >= 5 && self.line[2..5] == *b"GGA"
    }

    /// The last sentence was an RMC (any talker): the end of a second's report, carrying speed, course and date.
    pub fn last_is_rmc(&self) -> bool {
        self.len >= 5 && self.line[2..5] == *b"RMC"
    }

    /// FR-9: the UTC milliseconds of the RMC sentence just parsed, only when that sentence's date and
    /// time were both legal. None for a duplicate/flawed sentence, GGA or after `reset`.
    pub fn rmc_utc_ms(&self) -> Option<u64> {
        (self.last_is_rmc() && self.rmc_ok && self.rmc_ms != 0).then_some(self.rmc_ms)
    }

    /// The fix on this sentence completes a report for the power manager: RMC (with speed over ground), or a
    /// second GGA fix in a row from a module that sends no RMC.
    pub fn fix_complete(&self) -> bool {
        self.has_fix() && (self.last_is_rmc() || self.last_is_gga() && self.gga_fixes >= 2)
    }

    /// Forget the fix (the module was powered off, GPS-1): the next one starts from nothing. GPS-34: the NMEA
    /// set variant stays in force (the next set is sent again once heard) so GSA/GSV stay ignored in the normal
    /// set across a wake or power cycle too.
    pub fn reset(&mut self) {
        *self = Nmea { sentences: self.sentences, checksum_errors: self.checksum_errors, overlong: self.overlong, sky: self.sky, ..Nmea::new() };
    }

    fn parse(&mut self, body: &[u8]) {
        let Some(addr) = field(body, 0).filter(|a| a.len() == 5) else { return };
        let talker = TALKERS.iter().position(|t| addr[..2] == t[..]);
        match &addr[2..] {
            b"GGA" => {
                // FR-9: GGA carries no UTC date/time and never updates the UTC time sample.
                self.quality = num(body, 6, 0).unwrap_or(0) as u8;
                self.sats_used = num(body, 7, 0).unwrap_or(0) as u8;
                self.hdop10 = num(body, 8, 1).unwrap_or(0) as u16;
                if let Some(v) = field(body, 9).and_then(|f| fixed_signed(f, 1)) {
                    self.alt_dm = v as i32;
                }
                if self.quality != 0 {
                    if let (Some(f), Some(g)) = (field(body, 2), field(body, 3)) {
                        coord(f, g, &mut self.lat_e7);
                    }
                    if let (Some(f), Some(g)) = (field(body, 4), field(body, 5)) {
                        coord(f, g, &mut self.lon_e7);
                    }
                    self.gga_fixes = self.gga_fixes.saturating_add(1);
                } else {
                    self.gga_fixes = 0;
                }
                self.gsa_since_gga = 0;
            }
            b"RMC" => {
                self.gga_fixes = 0;
                self.rmc_ok = false;
                // FR-9: the same sentence's time and date update the UTC sample atomically. Illegal
                // dates/times (including leap second 60) are refused without touching the last sample.
                let time = field(body, 1).and_then(parse_rmc_time);
                let date = field(body, 9).and_then(parse_rmc_date);
                if let (Some((hms, frac_ms)), Some(dmy)) = (time, date) {
                    if let Some(ms) = unix_time_ms(dmy, hms, frac_ms) {
                        self.rmc_ms = ms;
                        self.rmc_ok = true;
                        self.utc_hms = hms;
                        self.date_dmy = dmy;
                    }
                }
                self.valid = field(body, 2) == Some(&b"A"[..]);
                if self.valid {
                    if let (Some(f), Some(g)) = (field(body, 3), field(body, 4)) {
                        coord(f, g, &mut self.lat_e7);
                    }
                    if let (Some(f), Some(g)) = (field(body, 5), field(body, 6)) {
                        coord(f, g, &mut self.lon_e7);
                    }
                    self.speed_kn10 = num(body, 7, 1).unwrap_or(0).clamp(0, u32::MAX as i64) as u32;
                    self.course10 = num(body, 8, 1).unwrap_or(0).clamp(0, 3599) as u16;
                }
            }
            b"GSA" => {
                if !self.sky {
                    return;
                }
                // One GSA per constellation each second: the first after a GGA starts the masks afresh.
                if self.gsa_since_gga == 0 {
                    (self.used_gps, self.used_bds) = (0, 0);
                }
                self.gsa_since_gga = self.gsa_since_gga.saturating_add(1);
                self.mode = num(body, 2, 0).unwrap_or(0) as u8;
                // NMEA 4.10 ends with a system ID (1 GPS, 2 GLONASS, 3 Galileo, 4 BeiDou); before that, the talker.
                let nf = 1 + body.iter().filter(|&&c| c == b',').count();
                let sys = if nf >= 19 { num(body, 18, 0) } else { None };
                let bds = sys == Some(4) || (sys.is_none() && matches!(talker, Some(3 | 4)));
                for i in 3..15 {
                    if let Some(prn) = num(body, i, 0).filter(|&p| (1..64).contains(&p)) {
                        if bds {
                            self.used_bds |= 1 << prn;
                        } else {
                            self.used_gps |= 1 << prn;
                        }
                    }
                }
            }
            b"GSV" => {
                if !self.sky {
                    return;
                }
                let Some(slot) = talker else { return };
                if let Some(v) = num(body, 3, 0) {
                    self.gsv_view[slot] = v as u8;
                    let sum: u32 = self.gsv_view.iter().map(|&n| n as u32).sum();
                    self.sats_view = sum.min(255) as u8;
                }
                // Message 1 of a talker's group starts that talker's list afresh.
                if num(body, 2, 0) == Some(1) {
                    let mut keep = 0;
                    for i in 0..self.nsat as usize {
                        if self.sat[i].talker as usize != slot {
                            self.sat[keep] = self.sat[i];
                            keep += 1;
                        }
                    }
                    self.nsat = keep as u8;
                }
                let nfields = 1 + body.iter().filter(|&&c| c == b',').count();
                let blocks = if nfields >= 4 { (nfields - 4) / 4 } else { 0 }; // 4.10 adds a trailing signal ID
                for k in 0..blocks.min(4) {
                    let prn = num(body, 4 + 4 * k, 0).unwrap_or(-1);
                    if prn <= 0 || prn > 255 || self.nsat as usize >= SATS {
                        continue;
                    }
                    let elev = num(body, 5 + 4 * k, 0).unwrap_or(0).clamp(0, 90) as u8;
                    let azim = num(body, 6 + 4 * k, 0).unwrap_or(0).clamp(0, 359) as u16;
                    let snr = num(body, 7 + 4 * k, 0).unwrap_or(0).clamp(0, 99) as u8;
                    self.sat[self.nsat as usize] = Sat { prn: prn as u8, snr, elev, azim, talker: slot as u8 };
                    self.nsat += 1;
                }
            }
            _ => {}
        }
    }

    /// Whether this satellite is used in the fix (GSA).
    pub fn used(&self, s: &Sat) -> bool {
        let mask = if s.beidou() { self.used_bds } else { self.used_gps };
        s.prn < 64 && mask & 1 << s.prn != 0
    }

    /// The shared fix (module on), stamped `at_ms`.
    pub fn fix(&self, at_ms: u32) -> GpsFix {
        let fix = match (self.has_fix(), self.mode) {
            (false, _) => 0,
            (true, 3) => 3,
            (true, 2) => 2,
            // no GSA: GGA's altitude with 4 or more satellites is as good as 3D
            (true, _) => if self.sats_used >= 4 { 3 } else { 2 },
        };
        GpsFix {
            on: true,
            fix,
            used: self.sats_used,
            view: self.sats_view,
            lat: self.lat_e7,
            lon: self.lon_e7,
            alt_dm: self.alt_dm,
            speed_kn10: self.speed_kn10.min(u16::MAX as u32) as u16,
            course10: self.course10,
            hdop10: self.hdop10,
            unix: if self.rmc_ms != 0 { (self.rmc_ms / 1000) as u32 } else { 0 },
            at_ms,
        }
    }

    /// The satellites in view for the sky plot: used ones first, then by signal, 16 at most.
    pub fn sky(&self) -> GpsSky {
        let mut sky = GpsSky::default();
        let mut idx: [u8; SATS] = core::array::from_fn(|i| i as u8);
        let n = self.nsat as usize;
        let key = |i: u8| {
            let s = &self.sat[i as usize];
            (!self.used(s), u8::MAX - s.snr)
        };
        idx[..n].sort_unstable_by_key(|&i| key(i));
        for &i in idx[..n].iter().take(sky.sat.len()) {
            let s = &self.sat[i as usize];
            sky.sat[sky.n as usize] = SkySat {
                prn: s.prn,
                snr: s.snr,
                elev: s.elev,
                azim_2: (s.azim / 2) as u8,
                flags: self.used(s) as u8 | (s.beidou() as u8) << 1,
            };
            sky.n += 1;
        }
        sky
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    /// One second of the ATGM336H's output, written as it sends it (GPS and BeiDou, NMEA 4.1).
    fn feed(n: &mut Nmea, lines: &[&str]) {
        for l in lines {
            let body = l.trim_start_matches('$');
            let sum = body.bytes().fold(0u8, |a, b| a ^ b);
            let s = std::format!("${body}*{sum:02X}\r\n");
            for b in s.bytes() {
                n.feed(b);
            }
        }
    }

    #[test]
    fn unix_from_rmc() {
        assert_eq!(unix_time(10_100, 0), Some(946_684_800)); // 1 Jan 2000
        assert_eq!(unix_time(71_026, 143_210), Some(1_791_383_530)); // 7 Oct 2026 14:32:10 UTC
        assert_eq!(unix_time(290_224, 0), Some(1_709_164_800)); // 29 Feb 2024
        assert_eq!(unix_time(0, 0), None);
        assert_eq!(unix_time(320_126, 0), None);
    }

    /// A number too long for its field is refused and the last good position kept (ferrite#534, as drivers/nmea's
    /// #163 fix): fifteen digits of latitude scaled to 1e-7 degree overflowed an i64, and a coordinate past i32
    /// wrapped into some other position.
    #[test]
    fn overlong_numbers_are_refused() {
        let mut n = Nmea::new();
        feed(&mut n, &["GPRMC,183413.00,A,4900.60000,N,12305.40000,W,0.0,,290926,,,A"]);
        assert_eq!(n.lat_e7, 490_100_000);
        feed(&mut n, &["GPRMC,183413.00,A,999999999999999,N,12305.40000,W,0.0,,290926,,,A"]);
        assert_eq!(n.lat_e7, 490_100_000, "fifteen digits: refused, not overflowed");
        feed(&mut n, &["GNGGA,000000.00,99968438368563,S,17959.99999,E,2,12,99.9,-420.5,M,,M,,"]);
        assert_eq!(n.lat_e7, 490_100_000, "past i32: kept, not wrapped");
        // 14 digits fit the scaled i64, but deg * 1e7 + the minutes overflow it: checked, old fix kept, no panic.
        feed(&mut n, &["GPRMC,183414.00,A,92233720368547,N,12305.40000,W,0.0,,290926,,,A"]);
        assert_eq!(n.lat_e7, 490_100_000, "minute addition overflow: kept, not wrapped");
        feed(&mut n, &["GNGGA,183415.00,92233720368547,N,92233720368547,E,2,12,0.9,10.0,M,,M,,"]);
        assert_eq!((n.lat_e7, n.lon_e7), (490_100_000, -1_230_900_000), "both coordinates kept");
    }

    /// A field with no digits (`"."`) is refused, so a bad coordinate leaves the last good fix; `"0"` and
    /// `"0.0"` remain numbers.
    #[test]
    fn dot_field_is_not_zero_and_keeps_the_last_good_fix() {
        assert_eq!(fixed(b".", 5), None);
        assert_eq!(fixed_signed(b"-.", 5), None);
        assert_eq!(fixed(b"0", 5), Some(0));
        assert_eq!(fixed(b"0.0", 5), Some(0));
        let mut n = Nmea::new();
        feed(&mut n, &["GPRMC,183413.00,A,4900.60000,N,12305.40000,W,0.0,,290926,,,A"]);
        assert_eq!((n.lat_e7, n.lon_e7), (490_100_000, -1_230_900_000));
        assert!(n.valid && n.has_fix());
        feed(&mut n, &["GPRMC,183414.00,A,.,N,.,W,0.0,,290926,,,A"]);
        assert_eq!((n.lat_e7, n.lon_e7), (490_100_000, -1_230_900_000), "RMC '.' keeps the old position");
        assert!(n.valid && n.has_fix());
        feed(&mut n, &["GNGGA,183415.00,.,N,.,W,2,12,0.9,10.0,M,,M,,"]);
        assert_eq!((n.lat_e7, n.lon_e7), (490_100_000, -1_230_900_000), "GGA '.' keeps the old position");
        assert_eq!(n.quality, 2);
        assert!(n.has_fix());
    }

    #[test]
    fn checksum_and_overlong() {
        let mut n = Nmea::new();
        for b in b"$GNRMC,1*00\r\n" {
            n.feed(*b);
        }
        assert_eq!((n.sentences, n.checksum_errors), (0, 1));
        let long = [b'A'; 120];
        n.feed(b'$');
        for b in long {
            n.feed(b);
        }
        assert_eq!(n.overlong, 1);
    }

    #[test]
    fn a_second_of_output() {
        let mut n = Nmea::new();
        feed(&mut n, FIX_SECOND);
        let f = n.fix(1234);
        assert!(f.has_fix());
        assert_eq!(f.fix, 3);
        assert_eq!((f.used, f.view), (9, 15));
        assert_eq!(f.lat, 454_215_833); // 45 25.2950 N
        assert_eq!(f.lon, -756_976_667); // 075 41.8600 W
        assert_eq!(f.alt_dm, 712);
        assert_eq!((f.speed_kn10, f.course10, f.hdop10), (126, 873, 9));
        assert_eq!(f.unix, 1_791_383_530);
        assert_eq!(f.at_ms, 1234);
        let sky = n.sky();
        assert_eq!(sky.n, 15);
        // used first (9 of them), strongest first among those
        assert!(sky.sat[..9].iter().all(|s| s.flags & 1 != 0));
        assert!(sky.sat[9..15].iter().all(|s| s.flags & 1 == 0));
        assert!(sky.sat[..9].windows(2).all(|w| w[0].snr >= w[1].snr));
        let bd = sky.sat[..15].iter().find(|s| s.prn == 6 && s.flags & 2 != 0).unwrap();
        assert_eq!((bd.elev, bd.azim_2 as u16 * 2, bd.snr, bd.flags), (62, 120, 38, 3));
        let gp = sky.sat[..15].iter().find(|s| s.prn == 6 && s.flags & 2 == 0).unwrap();
        assert_eq!(gp.flags & 1, 0, "GPS 6 isn't used; BeiDou 6 is (two masks)");
    }

    /// GPS-34, FR-13: switching to the normal set drops the GSA-derived 2D/3D mode and used masks and the GSV
    /// in-view count/sky list, ignoring GSA/GSV still arriving, so GGA's `sats_used >= 4` gives the fix kind
    /// again; reopening the detail set fills them normally.
    #[test]
    fn normal_set_forgets_gsa_and_gsv() {
        let mut n = Nmea::new();
        feed(&mut n, FIX_SECOND);
        let f = n.fix(1000);
        assert_eq!((f.fix, f.used, f.view, n.sky().n), (3, 9, 15, 15));
        feed(&mut n, &["GNGSA,A,2,05,,,,,,,,,,,,1.0,1.0,1.0,1"]);
        assert_eq!(n.fix(1000).fix, 2, "GSA says 2D");
        n.set_sky(false);
        let f = n.fix(1000);
        assert_eq!((f.fix, f.used, f.view), (3, 9, 0), "GGA sats_used >= 4: 3D again; GGA used kept, view cleared");
        assert_eq!(n.sky().n, 0);
        assert_eq!((n.mode, n.used_gps, n.used_bds, n.sats_view), (0, 0, 0, 0));
        assert!(n.sat.iter().all(|s| s.prn == 0 && s.snr == 0 && s.talker == 0));
        // A residual GSA/GSV (the old set not taken yet) stays ignored and doesn't bring the cache back.
        feed(&mut n, FIX_SECOND);
        let f = n.fix(1000);
        assert_eq!((f.fix, f.view, n.mode, n.sky().n), (3, 0, 0, 0));
        assert_eq!((n.used_gps, n.used_bds, n.sats_view), (0, 0, 0));
        // GGA alone with fewer than 4 used reads 2D (no GSA mode).
        feed(&mut n, &["GNGGA,143211.000,4525.2950,N,07541.8600,W,1,03,0.9,71.2,M,-34.0,M,,"]);
        assert_eq!((n.fix(1000).fix, n.fix(1000).used), (2, 3));
        // A reset keeps the normal variant (GSA/GSV ignored) until the detail set returns.
        n.reset();
        feed(&mut n, FIX_SECOND);
        assert_eq!((n.fix(1000).fix, n.sky().n), (3, 0), "GGA sats_used >= 4, GSA/GSV still ignored");
        // The detail set back: GSA and GSV fill the mode, masks and sky again.
        n.set_sky(true);
        feed(&mut n, FIX_SECOND);
        let f = n.fix(1000);
        assert_eq!((f.fix, f.view, n.sky().n), (3, 15, 15));
        let sky = n.sky();
        assert!(sky.sat[..9].iter().all(|s| s.flags & 1 != 0), "GSA used masks filled again");
        assert!(sky.sat[9..15].iter().all(|s| s.flags & 1 == 0));
    }

    #[test]
    fn no_fix_yet_still_has_time() {
        let mut n = Nmea::new();
        feed(&mut n, NO_FIX_SECOND);
        let f = n.fix(0);
        assert!(!f.has_fix());
        assert_eq!(f.fix, 0);
        assert_eq!(f.unix, 1_791_383_400, "the clock can be set before a position fix (GPS-7)");
        assert_eq!(n.sky().n, 3);
    }

    #[test]
    fn reset_forgets() {
        let mut n = Nmea::new();
        feed(&mut n, FIX_SECOND);
        n.reset();
        assert!(!n.fix(0).has_fix());
        assert_eq!(n.sky().n, 0);
        assert!(n.sentences > 0, "the counters stay");
    }

    /// TERM-30: the last sentence is kept until the next `$`, so the GPS task can copy a GGA as received.
    #[test]
    fn last_sentence() {
        let mut n = Nmea::new();
        feed(&mut n, &FIX_SECOND[..1]);
        assert!(n.last_is_gga() && !n.last_is_rmc() && !n.fix_complete(), "GGA waits for RMC's speed");
        assert!(n.last().starts_with(b"GNGGA,143210.000,") && n.last()[n.last().len() - 3] == b'*');
        feed(&mut n, &FIX_SECOND[1..10]);
        assert!(n.last_is_rmc() && n.fix_complete(), "RMC completes the fix with speed");
        feed(&mut n, &FIX_SECOND[1..2]);
        assert!(!n.last_is_gga());
        assert!(n.last().starts_with(b"GNGLL,"));
        n.reset();
        feed(&mut n, &FIX_SECOND[..1]);
        assert!(!n.fix_complete());
        feed(&mut n, &FIX_SECOND[..1]);
        assert!(n.fix_complete(), "a module without RMC still completes on the second GGA");
    }

    /// Sends `s` as it is (no checksum added).
    fn raw(n: &mut Nmea, s: &[u8]) {
        s.iter().for_each(|&b| {
            n.feed(b);
        });
    }

    /// The number reader: fractions cut or padded to their digits; a second dot, a letter, nothing or too many
    /// digits refused; a minus only where signed.
    #[test]
    fn fixed_point_fields() {
        assert_eq!(fixed(b"12.345", 2), Some(1234));
        assert_eq!(fixed(b"12", 2), Some(1200));
        assert_eq!(fixed(b".5", 1), Some(5));
        assert_eq!(fixed(b"1.2.3", 1), None);
        assert_eq!(fixed(b"1a", 0), None);
        assert_eq!(fixed(b"-1", 0), None);
        assert_eq!(fixed(b"", 0), None);
        assert_eq!(fixed(b"1234567890123456", 0), None);
        assert_eq!(fixed_signed(b"-34.05", 1), Some(-340));
        assert_eq!(fixed_signed(b"34.05", 1), Some(340));
    }

    /// Bytes before a `$` are ignored; a NUL ends the line; a checksum too short or not hex is an error; an
    /// address that isn't five letters is counted but read as nothing.
    #[test]
    fn framing_edges() {
        let mut n = Nmea::default();
        raw(&mut n, b"noise\r\n");
        assert_eq!((n.sentences, n.checksum_errors), (0, 0));
        let body = b"GPGGA,010203,,,,,0,00,,,,,,,";
        let sum = body.iter().fold(0u8, |a, &b| a ^ b);
        let line = std::format!("${}*{sum:02X}\0junk\r\n", core::str::from_utf8(body).unwrap());
        raw(&mut n, line.as_bytes());
        assert_eq!((n.sentences, n.checksum_errors, n.utc_hms), (1, 0, 0), "GGA carries no UTC time");
        raw(&mut n, b"$GPGGA,1*5\r\n");
        raw(&mut n, b"$GPGGA,1*ZZ\r\n");
        raw(&mut n, b"$GPGGA,1\r\n");
        assert_eq!((n.sentences, n.checksum_errors), (1, 3));
        feed(&mut n, &["GPGGAX,020000,,,,,1,05,,,,,,,", "GP,1", "GPXYZ,1"]);
        assert_eq!((n.sentences, n.utc_hms, n.quality), (4, 0, 0), "parsed as nothing");
    }

    /// The fix kinds: without a GSA, GGA's fix with 4 or more satellites is 3D and with fewer 2D; a GSA's mode
    /// 2 is 2D. Southern and eastern positions, a negative altitude; a position without its hemisphere, or a fix
    /// with its position fields empty, keeps the last one.
    #[test]
    fn fix_kinds_signs_and_missing_fields() {
        let mut n = Nmea::new();
        feed(&mut n, &["GPGGA,010203,3352.1234,S,15112.5000,E,1,04,1.2,-12.3,M,,M,,"]);
        let f = n.fix(0);
        assert_eq!((f.fix, f.lat, f.lon, f.alt_dm, f.hdop10), (3, -338_687_233, 1_512_083_333, -123, 12));
        feed(&mut n, &["GPGGA,,,,,,1,03,1.2,5.0,M,,M,,"]);
        let f = n.fix(0);
        assert_eq!((f.fix, f.lat, f.lon, n.utc_hms), (2, -338_687_233, 1_512_083_333, 0), "GGA doesn't set time");
        feed(&mut n, &["GPGGA,010205,3352.1234,S,15112.5000,E,1,08,1.0,5.0,M,,M,,", "GNGSA,A,2,05,,,,,,,,,,,,2.0,1.2,1.6"]);
        assert_eq!((n.mode, n.fix(0).fix), (2, 2));
        feed(&mut n, &["GPRMC,010206,A,4525.0000,,07541.8600,W,0.0,0.0,010126,,,A"]);
        assert_eq!((n.lat_e7, n.lon_e7), (-338_687_233, -756_976_667), "no hemisphere: latitude kept");
        // RMC valid but cut short (no time/date): position kept, no speed or course, the old time/date kept.
        feed(&mut n, &["GPRMC,,A"]);
        assert!(n.valid);
        assert_eq!((n.lon_e7, n.speed_kn10, n.course10, n.date_dmy, n.utc_hms), (-756_976_667, 0, 0, 10_126, 10_206));
    }

    /// GPS-18: a BeiDou GSA without NMEA 4.10's system ID is told by its talker; a GSV of an unknown talker,
    /// without its total, or with satellites numbered 0 or over 255, adds nothing.
    #[test]
    fn beidou_by_talker_and_odd_gsv() {
        let mut n = Nmea::new();
        feed(&mut n, &["GNGGA,010203,4525.2950,N,07541.8600,W,1,05,0.9,71.2,M,,M,,", "BDGSA,A,3,07,,,,,,,,,,,,1.0,1.0,1.0"]);
        feed(&mut n, &["BDGSV,1,1,02,07,40,200,36,00,10,10,10,0", "GPGSV,1,1,01,07,40,200,30,0"]);
        assert_eq!((n.nsat, n.sats_view), (2, 3));
        let bd = n.sat[..2].iter().find(|s| s.talker == 3).copied().unwrap();
        let gp = n.sat[..2].iter().find(|s| s.talker == 0).copied().unwrap();
        assert!(n.used(&bd) && !n.used(&gp), "BeiDou 7 is used, GPS 7 isn't");
        feed(&mut n, &["GNGSV,1,1,01,08,40,200,30,0", "GPGSV,1,2,,09,40,200,30,0", "GPGSV,1,2,01,256,40,200,30,0", "GPGSV,1"]);
        assert_eq!((n.nsat, n.sats_view), (3, 3), "only GPS 9, added to the group");
        assert_eq!(n.sat[2].prn, 9);
    }

    /// 7 Oct 2026, 14:32:10 UTC near Ottawa, moving at 12.6 kn: what the ATGM336H sends each second.
    pub(crate) const FIX_SECOND: &[&str] = &[
        "GNGGA,143210.000,4525.2950,N,07541.8600,W,1,09,0.9,71.2,M,-34.0,M,,",
        "GNGLL,4525.2950,N,07541.8600,W,143210.000,A,A",
        "GNGSA,A,3,02,05,12,25,29,,,,,,,,1.6,0.9,1.3,1",
        "GNGSA,A,3,06,09,16,22,,,,,,,,,1.6,0.9,1.3,4",
        "GPGSV,3,1,09,02,45,080,42,05,30,150,40,06,10,300,22,12,70,020,45,0",
        "GPGSV,3,2,09,15,05,210,0,19,15,260,18,24,08,330,20,25,55,110,44,0",
        "GPGSV,3,3,09,29,35,060,41,0",
        "BDGSV,2,1,06,06,62,120,38,09,40,200,36,16,25,250,33,22,50,170,37,0",
        "BDGSV,2,2,06,30,12,030,15,35,03,090,0,0",
        "GNRMC,143210.000,A,4525.2950,N,07541.8600,W,12.6,87.3,071026,,,A,V",
        "GNVTG,87.3,T,,M,12.6,N,23.3,K,A",
        "GNZDA,143210.000,07,10,2026,00,00",
        "GPTXT,01,01,01,ANTENNA OK",
    ];

    /// Searching: time and date already known, no position, three satellites heard.
    const NO_FIX_SECOND: &[&str] = &[
        "GNGGA,143000.000,,,,,0,00,25.5,,,,,,",
        "GNGSA,A,1,,,,,,,,,,,,,25.5,25.5,25.5,1",
        "GPGSV,1,1,03,02,45,080,22,12,70,020,25,25,55,110,0,0",
        "GNRMC,143000.000,V,,,,,,,071026,,,N,V",
    ];

    fn rmc_at(time: &str, date: &str, status: &str) -> std::string::String {
        let s = std::format!("GNRMC,{time},{status},4525.2950,N,07541.8600,W,12.6,87.3,{date},,,A,V");
        let sum = s.bytes().fold(0u8, |a, b| a ^ b);
        std::format!("${s}*{sum:02X}")
    }

    fn feed_sentence(n: &mut Nmea, s: &str) {
        if let Some(body) = s.strip_prefix('$') {
            for b in std::format!("${body}\r\n").bytes() {
                n.feed(b);
            }
        } else {
            let sum = s.bytes().fold(0u8, |a, b| a ^ b);
            for b in std::format!("${s}*{sum:02X}\r\n").bytes() {
                n.feed(b);
            }
        }
    }

    #[test]
    fn rmc_fractional_seconds_are_full_milliseconds() {
        // 7 Oct 2026 14:32:10 = 1_791_383_530 s; every session's fraction is independent.
        let base = 1_791_383_530_000u64;
        for (time, want) in [
            ("143210.000", base + 0),
            ("143210.5", base + 500),
            ("143210.123", base + 123),
            ("143210.900", base + 900),
            ("143210", base),
            ("143210.1239", base + 123), // beyond 3 digits: fixed truncation
            ("143210.999999", base + 999),
        ] {
            let mut n = Nmea::new();
            let s = rmc_at(time, "071026", "A");
            feed_sentence(&mut n, &s);
            assert_eq!(n.rmc_utc_ms(), Some(want), "time {time}");
            assert_eq!(n.fix(0).unix, 1_791_383_530, "legacy unix seconds {time}");
        }
        // Different sessions: a hard-coded compensation cannot satisfy both.
        for (frac, ms) in [("100", 100u64), ("400", 400), ("750", 750)] {
            let mut n = Nmea::new();
            feed_sentence(&mut n, &rmc_at(&std::format!("143210.{frac}"), "071026", "A"));
            assert_eq!(n.rmc_utc_ms(), Some(base + ms));
        }
    }

    #[test]
    fn rmc_rejects_impossible_time_date_and_leap_second() {
        // control: a legal sentence of the same shape still parses
        let mut n = Nmea::new();
        feed_sentence(&mut n, &rmc_at("143210.000", "071026", "A"));
        assert!(n.rmc_utc_ms().is_some());
        for (time, date) in [
            ("240000.000", "071026"), // hour 24
            ("146000.000", "071026"), // minute 60
            ("143260.000", "071026"), // leap second 60 refused
            ("143210.000", "310226"), // 31 February
            ("143210.000", "290225"), // 29 Feb 2025 not leap (time itself is legal)
            ("143210.000", "320126"), // day 32
            ("143210.000", "001326"), // month 13
            ("143210.000", "07102"),  // short date
            ("14321.000", "071026"),  // short time
            ("143210.", "071026"),    // dot without digits
            ("143210.12x", "071026"), // non-digit fraction
        ] {
            let mut n = Nmea::new();
            feed_sentence(&mut n, &rmc_at(time, date, "A"));
            assert_eq!(n.rmc_utc_ms(), None, "time {time} date {date}");
            assert_eq!(n.fix(0).unix, 0);
        }
        assert_eq!(unix_time_ms(290_224, 143_210, 0), Some(1_709_164_800_000 + 14 * 3600 * 1000 + 32 * 60 * 1000 + 10 * 1000));
        assert_eq!(unix_time_ms(290_224, 143_260, 0), None, "leap second in unix_time_ms");
        assert_eq!(unix_time_ms(310_426, 0, 0), None, "April 31");
    }

    #[test]
    fn rmc_is_atomic_across_midnight_and_status_v_still_counts() {
        // 23:59:59.900 on 7 Oct then 00:00:00.100 on 8 Oct: the date moves with time, never old date.
        let mut n = Nmea::new();
        feed_sentence(&mut n, &rmc_at("235959.900", "071026", "A"));
        let t0 = n.rmc_utc_ms().unwrap();
        assert_eq!(t0 % 1000, 900);
        feed_sentence(&mut n, &rmc_at("000000.100", "081026", "A"));
        let t1 = n.rmc_utc_ms().unwrap();
        assert_eq!(t1 - t0, 200);
        assert_eq!(n.date_dmy, 81_026);
        // RMC status=V (no position fix) with legal date/time is still a legal time sample.
        let mut n = Nmea::new();
        feed_sentence(&mut n, &rmc_at("143210.250", "071026", "V"));
        assert_eq!(n.rmc_utc_ms(), Some(1_791_383_530_250));
        assert!(!n.fix(0).has_fix());
    }

    #[test]
    fn gga_never_updates_utc_and_reset_forgets_rmc_time() {
        let mut n = Nmea::new();
        feed_sentence(&mut n, &rmc_at("143210.900", "071026", "A"));
        assert_eq!(n.rmc_utc_ms(), Some(1_791_383_530_900));
        // A GGA with a different time must not overwrite UTC/date (and last sentence is GGA => no RMC sample).
        feed_sentence(&mut n, "GNGGA,235959.000,4525.2950,N,07541.8600,W,1,09,0.9,71.2,M,,M,,");
        assert_eq!(n.rmc_utc_ms(), None, "GGA is not an RMC time sample");
        assert_eq!(n.utc_hms, 143_210, "GGA left the RMC time untouched");
        assert_eq!(n.fix(0).unix, 1_791_383_530);
        // Parser reset (standby wake / power cycle) forgets the old RMC UTC and date; a GGA-only
        // afterwards cannot build a UTC sample.
        n.reset();
        assert_eq!(n.rmc_utc_ms(), None);
        assert_eq!(n.fix(0).unix, 0);
        feed_sentence(&mut n, "GNGGA,143211.000,4525.2950,N,07541.8600,W,1,09,0.9,71.2,M,,M,,");
        assert_eq!(n.rmc_utc_ms(), None);
        assert_eq!(n.fix(0).unix, 0, "no UTC from GGA after reset");
        assert!(n.fix(0).has_fix(), "position still comes from GGA");
        // The first legal RMC after reset is the only way back.
        feed_sentence(&mut n, &rmc_at("143212.500", "071026", "A"));
        assert_eq!(n.rmc_utc_ms(), Some(1_791_383_532_500));
    }

    #[test]
    fn duplicate_rmc_and_same_session_anchor_is_idempotent() {
        let mut n = Nmea::new();
        let s = rmc_at("143210.900", "071026", "A");
        feed_sentence(&mut n, &s);
        assert_eq!(n.rmc_utc_ms(), Some(1_791_383_530_900));
        feed_sentence(&mut n, &s);
        assert_eq!(n.rmc_utc_ms(), Some(1_791_383_530_900), "same sentence parses to the same UTC ms");
    }
}
