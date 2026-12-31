//! The records the radio's flash store doesn't keep itself (its `extra`, [`crate::data::Data`]): the APRS task's
//! heard list, beacon and messages being tried ([`AprsLive`]), the callsign the APRS task sends as (APRS-8: the
//! UI task copies it from the settings), and the GPS (the GPS task's fix and satellites through the UI task,
//! kept in [`GpsData`]: the fix's age, the fixed position without one, GPS-2, GPS-3). The simulators use their
//! sample data instead.

use crate::aprs::AprsCfg;
use crate::aprs_live::AprsLive;
use crate::data::{Beacon, Data, Draft, Fix, Op, Pos, Sat, Station};
use crate::gpsdata::GpsData;
use core::cell::Cell;
use ferrite_core::msg::GpsFix;
use ferrite_ui::text::Buf;

/// The APRS runtime state the `Data` methods proxy. Host builds keep it inline (existing tests); the radio
/// binds it to the decoder-slot APRS arm and only hands out a reference while the UI gate says that arm is
/// open and restored at the current epoch. Not `Deref`: a closed arm never forms a reference into the slot.
pub struct AprsRef {
    #[cfg(not(target_arch = "arm"))]
    inline: AprsLive,
    #[cfg(target_arch = "arm")]
    ptr: Cell<*mut AprsLive>,
    #[cfg(target_arch = "arm")]
    check: Cell<Option<fn() -> Option<u32>>>,
    #[cfg(target_arch = "arm")]
    restored: Cell<Option<u32>>,
    live: Cell<bool>,
}

impl AprsRef {
    pub const fn new() -> Self {
        Self {
            #[cfg(not(target_arch = "arm"))]
            inline: AprsLive::new(),
            #[cfg(target_arch = "arm")]
            ptr: Cell::new(core::ptr::null_mut()),
            #[cfg(target_arch = "arm")]
            check: Cell::new(None),
            #[cfg(target_arch = "arm")]
            restored: Cell::new(None),
            live: Cell::new(!cfg!(target_arch = "arm")),
        }
    }

    /// UI pass gate: true only while the APRS arm is open, restored and no non-APRS switch is requested.
    pub fn set_live(&self, live: bool) {
        self.live.set(live);
    }

    /// Radio only: the restored epoch the UI last published (`None`: not restored).
    #[cfg(target_arch = "arm")]
    pub fn set_restored(&self, epoch: Option<u32>) {
        self.restored.set(epoch);
    }

    #[inline(never)]
    fn get(&self) -> Option<&AprsLive> {
        if !self.live.get() {
            return None;
        }
        #[cfg(not(target_arch = "arm"))]
        {
            Some(&self.inline)
        }
        #[cfg(target_arch = "arm")]
        {
            let p = self.ptr.get();
            if p.is_null() {
                return None;
            }
            // Cross-check against the single slot snapshot: the arm must still be Open + APRS at the restored
            // epoch. A stale valid flag can never dereference memory another owner has overwritten.
            let restored = self.restored.get()?;
            let check = self.check.get()?;
            if check() != Some(restored) {
                return None;
            }
            // SAFETY: the check above proved the APRS arm is open and restored at this epoch; the UI pass holds
            // `SLOT_UI` while it dereferences the result.
            Some(unsafe { &*p })
        }
    }

    /// Radio only: bind to the decoder-slot `AprsLive` at offset 0 of the APRS state area and to the slot
    /// snapshot check.
    #[cfg(target_arch = "arm")]
    pub fn bind(&self, ptr: *mut AprsLive, check: fn() -> Option<u32>) {
        self.ptr.set(ptr);
        self.check.set(Some(check));
        self.restored.set(None);
        self.live.set(false);
    }
}

pub struct RadioData {
    aprs: AprsRef,
    /// ACARS (chapter 27b): the messages heard since power-on.
    #[cfg(feature = "acars")]
    pub acars: crate::acars::AcarsLive,
    /// FT8 pure receive: decoded lines since power-on.
    pub ftx: crate::ftx::FtxLive,
    /// FT8MAP-2: the map's recent fields, kept across leaving and entering the screen.
    pub ftx_recent: crate::ftx_recent::RecentFields,
    /// FT8MAP-13: the map's old cells, so updates repaint only their boxes.
    pub map_marks: crate::screens::ftx_map::MapMarks,
    /// The APRS map's session: station snapshot, viewport and paged job.
    pub aprs_map: crate::screens::aprs_map::MapSession,
    cfg: Cell<AprsCfg>,
    callsign: Cell<Buf<10>>,
    /// The GPS as the screens read it: the UI task feeds it the GPS task's watches.
    pub gps: GpsData,
    draft: Cell<Draft>,
    ver: Cell<u32>,
    /// KISS frames sent and heard since power-on (APRS-17).
    kiss: Cell<(u16, u16)>,
    /// A restored heard list still wants its ages refreshed once UTC is known (boot and soft restart).
    aprs_utc_pending: Cell<bool>,
}

impl Default for RadioData {
    fn default() -> Self {
        Self::new()
    }
}

impl RadioData {
    pub const fn new() -> Self {
        RadioData {
            aprs: AprsRef::new(),
            #[cfg(feature = "acars")]
            acars: crate::acars::AcarsLive::new(),
            ftx: crate::ftx::FtxLive::new(),
            ftx_recent: crate::ftx_recent::RecentFields::new(),
            map_marks: crate::screens::ftx_map::MapMarks::new(),
            aprs_map: crate::screens::aprs_map::MapSession::new(),
            cfg: Cell::new(AprsCfg::DEFAULT),
            callsign: Cell::new(Buf::new()),
            gps: GpsData::new(),
            draft: Cell::new(Draft { to: Buf::new(), text: Buf::new() }),
            ver: Cell::new(0),
            kiss: Cell::new((0, 0)),
            aprs_utc_pending: Cell::new(false),
        }
    }

    /// The APRS runtime state, or None while the slot is not ours / not restored. The reference is valid only
    /// for the current UI pass; callers must not hold it across an await or store it.
    pub fn aprs_live(&self) -> Option<&AprsLive> {
        self.aprs.get()
    }

    /// UI pass gate for the `Data` proxy methods and device-side APRS entries.
    pub fn set_aprs_live(&self, live: bool) {
        self.aprs.set_live(live);
    }

    /// Radio only: bind this store's APRS reference to the slot's `AprsLive` (offset 0 of the APRS state area)
    /// and its Open/epoch cross-check.
    #[cfg(target_arch = "arm")]
    pub fn bind_slot_aprs(&self, ptr: *mut AprsLive, check: fn() -> Option<u32>) {
        self.aprs.bind(ptr, check);
    }

    /// Radio only: the UI's restored APRS epoch (used by `AprsRef`'s cross-check).
    pub fn set_aprs_restored_epoch(&self, epoch: Option<u32>) {
        #[cfg(target_arch = "arm")]
        self.aprs.set_restored(epoch);
        #[cfg(not(target_arch = "arm"))]
        let _ = epoch;
    }

    /// Reset the APRS-adjacent RAM views (map selection/empty state, compose draft, KISS counts). Leaves the
    /// APRS runtime state itself to the slot restore helper.
    pub fn reset_aprs_views(&self) {
        self.aprs_map.reset();
        self.draft.set(Draft::default());
        self.kiss.set((0, 0));
    }

    /// A restore happened: the next UTC availability refresh must re-read the heard rows' ages.
    pub fn mark_aprs_utc_refresh(&self) {
        self.aprs_utc_pending.set(true);
    }

    pub fn set_aprs_utc_refresh_pending(&self, pending: bool) {
        self.aprs_utc_pending.set(pending);
    }

    pub fn aprs_utc_refresh_pending(&self) -> bool {
        self.aprs_utc_pending.get()
    }

    pub fn take_aprs_utc_refresh(&self) -> bool {
        self.aprs_utc_pending.replace(false)
    }

    /// The settings' callsign (SETUP-12), copied by the UI task when it changes.
    pub fn set_callsign(&self, c: &[u8]) {
        if self.callsign.get().as_bytes() != c {
            self.callsign.set(Buf::from(c));
            self.changed();
        }
    }

    /// The GPS task's latest report (`chan::POSITION`), read at `now_ms` on the same clock: the fix the beacons
    /// and "mark here" use, or None with the GPS off or no fix.
    pub fn set_gps(&self, g: &GpsFix, now_ms: u32) {
        self.gps.set_fix(*g);
        self.gps.tick(now_ms);
    }

    pub fn cfg(&self) -> AprsCfg {
        self.cfg.get()
    }

    /// A KISS frame from the client went out (APRS-17's count; the APRS task calls it at the key-up).
    pub fn kiss_sent(&self) {
        let (s, h) = self.kiss.get();
        self.kiss.set((s.saturating_add(1), h));
        self.changed();
    }

    /// A frame heard went to the KISS client (APRS-17's count).
    pub fn kiss_heard(&self) {
        let (s, h) = self.kiss.get();
        self.kiss.set((s, h.saturating_add(1)));
        self.changed();
    }

    /// Something the lists show moved on.
    pub fn changed(&self) {
        self.ver.set(self.ver.get().wrapping_add(1));
    }
}

impl Data for RadioData {
    fn version(&self) -> u32 {
        self.ver.get().wrapping_add(self.gps.version())
    }

    fn acars(&self) -> Option<&crate::acars::AcarsLive> {
        #[cfg(feature = "acars")]
        {
            Some(&self.acars)
        }
        #[cfg(not(feature = "acars"))]
        {
            None
        }
    }

    fn ftx(&self) -> Option<&crate::ftx::FtxLive> {
        Some(&self.ftx)
    }

    fn ftx_recent(&self) -> Option<&crate::ftx_recent::RecentFields> {
        Some(&self.ftx_recent)
    }

    fn map_marks(&self) -> Option<&crate::screens::ftx_map::MapMarks> {
        Some(&self.map_marks)
    }

    fn aprs_map(&self) -> Option<&crate::screens::aprs_map::MapSession> {
        Some(&self.aprs_map)
    }

    fn gps(&self) -> Option<&crate::gpsdata::GpsData> {
        Some(&self.gps)
    }

    fn stations(&self) -> u16 {
        self.aprs.get().map_or(0, AprsLive::stations)
    }

    fn station(&self, i: u16) -> Option<Station> {
        self.aprs.get().and_then(|a| a.station(i))
    }

    fn row_of(&self, i: u16) -> Option<(u32, u8)> {
        self.aprs.get().and_then(|a| a.row_of(i))
    }

    fn row_stored(&self, call: &Buf<10>, seq: u32) {
        if let Some(a) = self.aprs.get() {
            a.row_stored(call, seq);
        }
    }

    fn callsign(&self) -> Option<Buf<10>> {
        Some(self.callsign.get()).filter(|c| !c.is_empty())
    }

    fn aprs_cfg(&self) -> AprsCfg {
        self.cfg.get()
    }

    fn beacon(&self) -> Beacon {
        self.aprs.get().map_or(Beacon::default(), |a| a.beacon(&self.cfg.get()))
    }

    fn traffic(&self) -> Option<&crate::aprs_traffic::Traffic> {
        self.aprs.get().and_then(AprsLive::traffic)
    }

    fn beacons_sent(&self) -> u16 {
        self.aprs.get().map_or(0, AprsLive::beacons_sent)
    }

    fn beacon_sent(&self, i: u16) -> Option<crate::data::SentBeacon> {
        self.aprs.get().and_then(|a| a.sent_beacon(i))
    }

    fn kiss_counts(&self) -> (u16, u16) {
        self.kiss.get()
    }

    fn aprs_malformed(&self) -> (u16, &'static str) {
        self.aprs.get().map_or((0, ""), AprsLive::malformed)
    }

    fn draft(&self) -> Draft {
        self.draft.get()
    }

    fn send_room(&self) -> bool {
        self.aprs.get().is_some_and(AprsLive::room)
    }

    fn next_msg_id(&self) -> Option<u8> {
        self.aprs.get().map(AprsLive::next_id)
    }

    fn notices(&self) -> u16 {
        self.aprs.get().map_or(0, AprsLive::notices)
    }

    fn notice(&self, i: u16) -> Option<crate::data::Notice> {
        self.aprs.get().and_then(|a| a.notice_at(i))
    }

    fn notice_read(&self, i: u16) -> bool {
        let Some(a) = self.aprs.get() else { return false };
        let was = a.notice_read(i);
        self.changed();
        was
    }

    fn fix(&self) -> Option<Fix> {
        self.gps.fix()
    }

    fn phone_position(&self, p: crate::data::PhonePos) {
        self.gps.set_phone(p);
    }

    fn sats(&self) -> u8 {
        self.gps.sats()
    }

    fn sat(&self, i: u8) -> Option<Sat> {
        self.gps.sat(i)
    }

    fn request(&self, op: Op) -> bool {
        let Some(a) = self.aprs.get() else {
            // APRS runtime state is not ours: refuse live-dependent changes without side effects (the store's
            // pure Flash/config paths handle the rest). Unqueue is a safe no-op for MSG_STOP/MSG_DELETE.
            return match op {
                Op::Draft(d) => {
                    self.draft.set(d);
                    self.changed();
                    true
                }
                Op::Unqueue(..) => true,
                Op::AprsCfg(c) => {
                    self.cfg.set(c);
                    self.changed();
                    true
                }
                Op::Wipe => {
                    self.cfg.set(AprsCfg::DEFAULT);
                    self.changed();
                    true
                }
                _ => false,
            };
        };
        match op {
            Op::Draft(d) => self.draft.set(d),
            // The store has saved it (pending); the APRS task tries it (APRS-13).
            Op::Send => {
                let d = self.draft.get();
                if !a.send(d.to.as_bytes(), d.text.as_bytes()) {
                    return false; // APRS-13.3: four being tried already
                }
            }
            Op::Queue(to, text) if !a.send(to.as_bytes(), text.as_bytes()) => return false,
            Op::Queue(..) => {}
            Op::Unqueue(to, text) => {
                a.unqueue(to.as_bytes(), text.as_bytes());
            }
            Op::ClearMessages => a.clear_out(), // APRS-46: deleted messages are tried no more
            Op::BeaconNow if !crate::data::ax25_call_ok(self.callsign.get().as_bytes()) => return false, // SETUP-13
            Op::BeaconNow => a.beacon_now(),
            Op::AfterVoice => a.after_voice(),
            Op::ClearHeard => a.clear_heard(),
            Op::AprsCfg(c) => self.cfg.set(c),
            Op::Wipe => {
                a.clear();
                self.cfg.set(AprsCfg::DEFAULT);
            }
            _ => return false,
        }
        self.changed();
        true
    }
}

/// The GPS task's report as the screens' and the APRS task's [`Fix`].
pub fn fix_of(g: &GpsFix, now_ms: u32) -> Option<Fix> {
    g.has_fix().then(|| Fix {
        pos: Pos { lat: g.lat, lon: g.lon },
        three_d: g.fix >= 3,
        alt_m: g.alt_dm / 10,
        speed_kmh: (g.speed_kn10 as u32 * 1852 / 10_000) as u16,
        heading: g.course10 / 10,
        hdop_x10: g.hdop10,
        used: g.used,
        age_s: (now_ms.wrapping_sub(g.at_ms) / 1000).min(u16::MAX as u32) as u16,
        utc_s: g.unix % 86_400,
        phone: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::Sym;

    fn st(call: &[u8], ago_s: u32, times: u16) -> Station {
        Station {
            call: Buf::from(call),
            sym: Sym::Home,
            pos: None,
            ago_s,
            via: Buf::new(),
            course: None,
            alt_m: None,
            times,
            comment: Buf::new(),
            msg: Buf::new(),
            msg_min: None,
            msg_to: Buf::new(),
            fx25: None,
            device: None,
            mic_e: 0,
        }
    }

    #[test]
    fn gps_to_fix() {
        let g = GpsFix { on: true, fix: 3, used: 7, view: 11, lat: 454_252_000, lon: -756_901_000, alt_dm: 812, speed_kn10: 270, course10: 905, hdop10: 9, unix: 1_791_400_000, at_ms: 1_000 };
        let f = fix_of(&g, 3_500).unwrap();
        assert_eq!((f.pos.lat, f.alt_m, f.speed_kmh, f.heading, f.age_s), (454_252_000, 81, 50, 90, 2));
        assert!(fix_of(&GpsFix { fix: 0, ..g }, 0).is_none());
        let d = RadioData::new();
        d.set_gps(&g, 2_000);
        assert!(d.fix().is_some());
        d.set_callsign(b"VE3XYZ");
        assert_eq!(d.callsign().unwrap().as_bytes(), b"VE3XYZ");
        assert!(d.request(Op::Draft(Draft { to: Buf::from(b"VE3KPW"), text: Buf::from(b"Hi") })));
        assert!(d.request(Op::Send));
        let mut out = [0u8; crate::aprs_live::FRAME_MAX];
        let t = d.aprs_live().unwrap().tick(0, crate::aprs_live::Sending::All, true, b"VE3XYZ", d.fix(), &d.cfg(), &mut out);
        assert_eq!(t.what, "Message");
    }

    /// SETUP-13.1: with a callsign over 6 (kept for CW ID, SETUP-13), "Beacon now" is refused up front, not
    /// accepted and dropped by the APRS task; an SSID isn't counted.
    #[test]
    fn long_callsign_refuses_beacon_now() {
        let d = RadioData::new();
        d.set_callsign(b"VE7TEST-7");
        assert!(!d.request(Op::BeaconNow));
        d.set_callsign(b"VE7TES-7");
        assert!(d.request(Op::BeaconNow));
        assert!(!crate::data::ax25_call_ok(b"") && crate::data::ax25_call_ok(b"VE7TES") && !crate::data::ax25_call_ok(b"VE7TEST"));
    }

    /// APRS-17: the KISS counts, sent and heard; each moves the lists' version, as a callsign change does (and the
    /// same callsign again doesn't).
    #[test]
    fn kiss_counts_and_version() {
        let d = RadioData::default();
        assert_eq!(d.callsign(), None, "no callsign yet");
        let v = d.version();
        d.kiss_sent();
        d.kiss_heard();
        d.kiss_heard();
        assert_eq!(d.kiss_counts(), (1, 2));
        assert_eq!(d.version(), v + 3);
        d.set_callsign(b"VE3XYZ");
        let v = d.version();
        d.set_callsign(b"VE3XYZ");
        assert_eq!(d.version(), v, "the same callsign: no change");
    }

    /// T2: when the APRS arm is not open/restored, every `Data` proxy returns a safe empty/default value and
    /// live-dependent requests refuse without side effects; Draft and Unqueue stay safe (no-op/ordinary).
    #[test]
    fn unavailable_aprs_is_safe_and_has_no_side_effects() {
        let d = RadioData::new();
        d.set_callsign(b"VE3XYZ");
        {
            let a = d.aprs_live().expect("host keeps the inline state");
            assert!(a.send(b"VE3AA", b"hi"));
            a.restore(&st(b"VE3AA", 5, 1), 1, 10);
        }
        assert_eq!(d.stations(), 1);
        let v = d.version();
        d.set_aprs_live(false);
        assert!(d.aprs_live().is_none());
        assert_eq!(d.stations(), 0);
        assert!(d.station(0).is_none());
        assert_eq!(d.row_of(0), None);
        d.row_stored(&Buf::from(&b"VE3AA"[..]), 3);
        assert!(d.traffic().is_none());
        assert_eq!(d.beacons_sent(), 0);
        assert!(d.beacon_sent(0).is_none());
        assert_eq!(d.aprs_malformed(), (0, ""));
        assert!(!d.send_room());
        assert_eq!(d.next_msg_id(), None);
        assert_eq!(d.notices(), 0);
        assert!(d.notice(0).is_none());
        assert!(!d.notice_read(0));
        let beacon_default = d.beacon();
        assert!(!beacon_default.waiting && beacon_default.next_s.is_none());
        // Live-dependent requests refuse with no side effect (the AprsLive state stays untouched).
        assert!(!d.request(Op::Queue(Buf::from(&b"VE3AA"[..]), Buf::from(&b"x"[..]))));
        assert!(!d.request(Op::BeaconNow));
        assert!(!d.request(Op::AfterVoice));
        assert!(!d.request(Op::ClearHeard));
        assert!(d.request(Op::Draft(Draft { to: Buf::from(&b"VE3AA"[..]), text: Buf::from(&b"y"[..]) })));
        assert_eq!(d.draft().text.as_bytes(), b"y");
        assert!(d.request(Op::Unqueue(Buf::from(&b"VE3AA"[..]), Buf::from(&b"x"[..]))), "MSG_STOP's unqueue is a safe no-op");
        let mut cfg = AprsCfg::DEFAULT;
        cfg.power = 2;
        assert!(d.request(Op::AprsCfg(cfg)), "a settings write keeps its config without AprsLive");
        assert_eq!(d.aprs_cfg(), cfg);
        assert_eq!(d.version(), v + 2, "only the successful Draft and AprsCfg touched the version");
        // The live state was not mutated while unavailable: re-enabling proves the heard row is still there.
        d.set_aprs_live(true);
        assert_eq!(d.stations(), 1);
        assert_eq!(d.station(0).unwrap().call.as_bytes(), b"VE3AA");
        assert!(d.send_room());
        let mut out = [0u8; crate::aprs_live::FRAME_MAX];
        let t = d.aprs_live().unwrap().tick(10, crate::aprs_live::Sending::All, true, b"VE3XYZ", d.fix(), &d.cfg(), &mut out);
        assert_ne!(t.what, "Beacon", "BeaconNow/AfterVoice while unavailable did not queue a beacon");
    }

    /// T2: the shared restore clears adjacent RAM views (map, draft, KISS counts), marks UTC age refresh,
    /// restores heard rows and message numbering, and bumps the version for Console re-reads.
    #[test]
    fn restore_resets_adjacent_views_and_reports_version_bump() {
        let d = RadioData::new();
        d.set_callsign(b"VE3XYZ");
        let to = Buf::from(&b"VE3KPW"[..]);
        assert!(d.request(Op::Draft(Draft { to, text: Buf::from(&b"hi"[..]) })));
        d.kiss_sent();
        d.kiss_heard();
        d.aprs_map.enter(&d);
        let v = d.version();
        assert!(!d.aprs_utc_refresh_pending());
        let a = d.aprs_live().unwrap();
        a.reset();
        a.restore(&st(b"VE3JLH", 45, 2), 9, 100);
        let mut out = [0u8; crate::aprs_live::FRAME_MAX];
        a.tick(100, crate::aprs_live::Sending::Nothing, true, b"VE3XYZ", None, &d.cfg(), &mut out);
        a.restore_last_sent(Some(20));
        d.reset_aprs_views();
        d.mark_aprs_utc_refresh();
        d.changed();
        assert_eq!((d.stations(), d.next_msg_id()), (1, Some(21)));
        assert_eq!(d.station(0).unwrap().ago_s, 45);
        assert_eq!(d.kiss_counts(), (0, 0));
        assert_eq!(d.draft().to.as_bytes(), b"", "draft follows the boot semantics after a soft restart");
        assert_eq!(d.version(), v + 1);
        assert!(d.aprs_utc_refresh_pending());
        assert!(d.take_aprs_utc_refresh());
        assert!(!d.take_aprs_utc_refresh());
        let probe = d.aprs_map.probe();
        assert_eq!((probe.selected.1, probe.detail, probe.empty_drawn), (0, false, false));
    }

    /// T2 review race: the pass clears the live gate before `slot_ui_leave`; while unavailable every proxy is
    /// safe, and a pending UTC age refresh stays pending (not consumed against a closed arm) until the gate is
    /// valid again. Then the first UTC-available pass consumes it exactly once.
    #[test]
    fn pass_gate_invalidation_and_utc_refresh_pending_are_safe() {
        let d = RadioData::new();
        d.set_callsign(b"VE3XYZ");
        let a = d.aprs_live().unwrap();
        a.restore(&st(b"VE3JLH", 10, 1), 4, 50);
        d.set_aprs_live(true);
        d.mark_aprs_utc_refresh();
        assert_eq!(d.stations(), 1);
        // Pass end before slot_ui_leave: clear live; the old epoch/live flag must not hand out the state.
        d.set_aprs_live(false);
        assert!(d.aprs_live().is_none());
        assert_eq!((d.stations(), d.next_msg_id()), (0, None));
        assert!(d.aprs_utc_refresh_pending(), "stays pending while unavailable");
        // Next pass gate refresh: live valid again, pending consumed once (UTC became available).
        d.set_aprs_live(true);
        assert_eq!(d.stations(), 1);
        assert!(d.take_aprs_utc_refresh());
        assert!(!d.aprs_utc_refresh_pending());
    }

    /// APRS-13, APRS-13.3, APRS-46: messages queued (four tried at once at most), one taken back, all cleared; the
    /// heard list, the beacon and the APRS settings through the store's requests; Wipe puts the settings back; a
    /// request that isn't the APRS side's is refused.
    #[test]
    fn requests() {
        let d = RadioData::new();
        d.set_callsign(b"VE3XYZ");
        let to = Buf::<10>::from(&b"VE3KPW"[..]);
        for i in 0..4u8 {
            assert!(d.request(Op::Queue(to, Buf::from(&[b'a' + i][..]))), "{i}");
        }
        assert!(!d.aprs_live().unwrap().room());
        assert!(!d.request(Op::Queue(to, Buf::from(&b"e"[..]))), "APRS-13.3: four being tried already");
        assert!(d.request(Op::Draft(Draft { to: Buf::from(&b"VE3KPW"[..]), text: Buf::from(&b"x"[..]) })));
        assert!(!d.request(Op::Send), "APRS-13.3: the draft waits too");
        assert!(d.request(Op::Unqueue(to, Buf::from(&b"a"[..]))));
        assert!(d.send_room());
        assert!(d.request(Op::ClearMessages));
        let mut cfg = AprsCfg::DEFAULT;
        cfg.power = 2;
        assert!(d.request(Op::AprsCfg(cfg)));
        assert_eq!(d.aprs_cfg(), cfg);
        assert_eq!(d.cfg(), cfg);
        assert!(d.request(Op::AfterVoice));
        assert!(d.request(Op::ClearHeard));
        assert_eq!(d.stations(), 0);
        assert!(d.station(0).is_none());
        assert_eq!(d.row_of(0), None);
        d.row_stored(&Buf::from(&b"VE3AA"[..]), 1);
        let _ = d.beacon();
        assert!(d.request(Op::Wipe));
        assert_eq!(d.aprs_cfg(), AprsCfg::DEFAULT);
        assert!(!d.request(Op::ReadAll), "the log is the flash store's");
        assert_eq!(d.sats(), 0);
        assert!(d.sat(0).is_none());
    }
}
