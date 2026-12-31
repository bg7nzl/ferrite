//! Zones (MENU 0 2 3; manual chapters 10 and 14, CHAN-6, CHAN-11, CHAN-12, CHAN-27 to CHAN-30; C11) and one zone's
//! settings (A12): name, in "scan all", shown in ◀▶ on home, sort by distance, resume, dwell, priority 1 and 2. The
//! knob or ◀▶ change a setting at once (MENU-16, MENU-19); # resets it (MENU-18). On the list OK puts the active
//! slot on the zone and goes home (decision 178), SLOT opens the zone's editor, # makes a new zone, \* deletes one
//! after asking (CHAN-12: its channels go to no zone and stay in All).
//!
//! The page (CHAN-27, decision 155): a compact list, one line per zone (its name, chips for the active slot's zone,
//! "in scan all" and hidden, its channel count), and under it a preview of the selected zone: its name and state,
//! its first four channels (name, distance, frequency) and a footer. Location shows only where it exists (CHAN-29):
//! with a GPS fix (or the fixed position) and a channel with a position, a pinned Nearby row heads the list with
//! the nearest one's direction and distance, and a previewed channel with a position shows how far it is. Nothing
//! switches by itself: the page only informs.
//!
//! Cost: a move redraws the two rows that changed and the preview. Channel slot scans are resumable and sliced:
//! the one scanner in the App ([`ZoneScan`]) reads [`SCAN_SLOTS`] records per UI pass for the Zones preview and
//! Nearby row, Browse Nearby's list, or Local's rebuild, sharing one top-K scratch; the page draws the partial
//! result and converges, and key/render never walk every channel slot. The Nearby row's nearest channel is found
//! again only when the fix moved about 100 m or the channels changed ([`NearCache`], 12 bytes in the App).

use super::lists::*;
use super::shared::*;
use super::{Cx, Hints, View};
use crate::chan::{Channel, ChannelStore, FLAG_HIDDEN, MAX_CHANNELS, NO_ZONE, ZoneId};
use crate::data::{Op, Pos, ZoneCfg};
use crate::keys::{KeyEvent, Press};
use crate::local::LOCAL;
use crate::slot::chan_label;
use crate::{App, Screen, MENU_TIMEOUT_MS};
use ferrite_core::freq::{mhz, Freq10};
use ferrite_core::keys::Key;
use ferrite_ui::assets::{ICON_GPS, UI_12, UI_12B};
use ferrite_ui::gfx::*;
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ferrite_ui::widgets as w;
use ufmt::uwrite;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Zones {
    pub cur: Cursor,
    /// 0 the list on a zone, 1 the list on the Nearby row (CHAN-29; deleting asks with the shared confirm), 2 + row:
    /// the zone editor (A12). One byte keeps the state six bytes.
    pub mode: u8,
}

impl Zones {
    pub fn new() -> Self {
        Zones { cur: Cursor::default(), mode: 0 }
    }

    /// The editor's row, when the editor is up.
    pub fn edit(self) -> Option<u8> {
        self.mode.checked_sub(2)
    }

    /// On the Nearby row (while it shows).
    pub fn on_nearby(self) -> bool {
        self.mode == 1
    }
}

// ---- the page's layout (240 x 320) ----

/// The list: one-line rows of 21 px from [`LIST_Y`], seven above the preview (six zones under the Nearby row).
pub(crate) const ZROW_H: i32 = 21;
pub(crate) const ZROWS: u16 = 7;
/// The preview panel: from under the list (y 188) to the hint bar.
const PV_Y: i32 = LIST_Y + ZROWS as i32 * ZROW_H;
pub(crate) const PV_ROWS: usize = 4;
const PV_ROW_H: i32 = 18;
const PV_HEAD_H: i32 = 20;
/// The preview's header band (CHAN-27, decision 178): LINE, the theme's strongest neutral fill, between the list's
/// BG and the channels' SURFACE, so the three parts read apart in every theme.
pub(crate) const PV_BAND: u16 = LINE;
/// Preview columns: the frequency right-aligned at 232 in a column for "439.9875" (8 characters), the distance
/// left-aligned in a column for the widest place ("NW 23.4km", 9), the name in what is left, clipped.
pub(crate) const FREQ_W: i32 = 8 * 7;
pub(crate) const DIST_W: i32 = 9 * 7;
const GAP: i32 = 6;
/// Regions: the list rows are R_ROW..; the preview's header, four rows and footer follow them.
const R_PV: usize = R_ROW + ZROWS as usize;

/// The nearest channel with a position (CHAN-29): its number, distance (m) and bearing (degrees).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Near {
    pub num: u16,
    pub m: u32,
    pub deg: u16,
}

/// The Nearby row's last answer and what it was found for (key 0: not yet; num `u16::MAX`: none). 12 bytes.
#[derive(Clone, Copy, Debug)]
pub struct NearCache {
    key: u32,
    m: u32,
    num: u16,
    deg: u16,
}

impl NearCache {
    pub const NONE: NearCache = NearCache { key: 0, m: 0, num: u16::MAX, deg: 0 };

    fn near(&self) -> Option<Near> {
        (self.num != u16::MAX).then_some(Near { num: self.num, m: self.m, deg: self.deg })
    }
}

/// The Nearby view's rows (CHAN-15): the numbers of the nearest [`NEAR_MAX`] listed channels with a position,
/// nearest first, and what they were found for ([`near_key`]). Found by the single slot scanner when the key
/// changes, never per draw: the view read its rows again on every redraw, a pass over the channels each, and a
/// full radio (4000 channels with positions) spent seconds a frame (sim/tests/limits.rs). 72 bytes.
#[derive(Clone, Copy, Debug)]
pub struct NearList {
    key: u32,
    pub n: u8,
    pub nums: [u16; NEAR_MAX],
}

/// The Nearby view's length: the nearest this many.
pub const NEAR_MAX: usize = 32;

impl NearList {
    pub const NONE: NearList = NearList { key: 0, n: 0, nums: [0; NEAR_MAX] };

}

/// What the Nearby answer depends on: the fix to about 100 m (0.001 degree), the records, show hidden.
fn near_key(here: Pos, store: &impl ChannelStore, hidden: bool) -> u32 {
    Mix::new().h(&(here.lat / 10_000)).h(&(here.lon / 10_000)).h(&(store.chan_version())).h(&hidden).get()
}

/// The place the zones page measures from: the fix, or the fixed position standing in (GPS-3).
pub(crate) fn here(store: &impl ChannelStore) -> Option<Pos> {
    store.data().fix().map(|f| f.pos)
}

/// Whether a channel shows in the lists (CHAN-24: hidden ones only with "show hidden").
fn listed(c: &Channel, hidden: bool) -> bool {
    hidden || c.flags & FLAG_HIDDEN == 0
}

/// The Nearby row without the App's cache (the readback, LINK-19): the cached answer when it is current;
/// otherwise the single slot scanner run to its end, as the zones page runs it in slices.
pub(crate) fn nearby_now(app: &App, store: &impl ChannelStore) -> Option<Near> {
    let here = here(store)?;
    if app.near.key == near_key(here, store, app.set.show_hidden) {
        return app.near.near();
    }
    let sc = scan_zone_once(app, store, ScanView::Nearby, 0);
    let num = *sc.near_rows.first().filter(|_| sc.near_nrows > 0)?;
    let (_, Some(pos)) = store.channel_pos(num)? else { return None };
    let (m, deg) = dist_bearing(here, pos);
    Some(Near { num, m, deg })
}

/// What the zones page's preview scan is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanView {
    Zone,
    Nearby,
    Local,
}

/// What the single slot scanner is working on now (one at a time; the buffers below are shared).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanJob {
    None,
    Zone,
    NearbyList,
    Local,
}

/// How many channel slots one UI pass scans (about 6 ms at the 0.1 ms short read on the radio).
const SCAN_SLOTS: u16 = 64;

/// The one resumable channel-slot scanner: Zones preview/Nearby, Browse Nearby and Local all share its slot
/// walk and its top-K scratch (`top_nums`/`top_dist`), reading a few records at a time from the UI loop.
#[derive(Clone, Copy)]
pub struct ZoneScan {
    // Four-byte fields first, then two- and one-byte fields, so the struct has no interior padding.
    zone_key: u32,
    job_key: u32,
    pub(crate) stamp: u32,
    local_ver: u32,
    // Shared top-K scratch: nums + distance in metres, sorted by (distance, number).
    top_dist: [u32; crate::local::LOCAL_MAX],
    top_nums: [u16; crate::local::LOCAL_MAX],
    local_here: Pos,
    rows: [u16; PV_ROWS],
    near_rows: [u16; PV_ROWS],
    zone: ZoneId,
    next: u16,
    bits: u16,
    listed: u16,
    near_count: u16,
    /// Shown range (km) of a Local rebuild waiting for the scanner (0: none), with `local_here`/`local_ver`.
    local_km: u16,
    nrows: u8,
    near_nrows: u8,
    top_n: u8,
    zone_view: ScanView,
    zone_done: bool,
    job: ScanJob,
}

impl ZoneScan {
    pub const NONE: ZoneScan = ZoneScan {
        zone_key: 0,
        job_key: 0,
        stamp: 0,
        local_ver: 0,
        top_dist: [0; crate::local::LOCAL_MAX],
        top_nums: [0; crate::local::LOCAL_MAX],
        local_here: Pos { lat: 0, lon: 0 },
        rows: [0; PV_ROWS],
        near_rows: [0; PV_ROWS],
        zone: 0,
        next: 0,
        bits: 0,
        listed: 0,
        near_count: 0,
        local_km: 0,
        nrows: 0,
        near_nrows: 0,
        top_n: 0,
        zone_view: ScanView::Zone,
        zone_done: false,
        job: ScanJob::None,
    };

    fn finished(&self) -> bool {
        self.job != ScanJob::None && self.next >= MAX_CHANNELS
    }

    /// Reads at most `slots` channel records, continuing from `next`; returns true when the result changed.
    fn step(&mut self, hidden: bool, old: &crate::local::Local, store: &impl ChannelStore, slots: u16) -> bool {
        if self.job == ScanJob::None || self.next >= MAX_CHANNELS {
            return false;
        }
        let here = here(store);
        let mut left = slots.max(1);
        let mut changed = false;
        while left > 0 && self.next < MAX_CHANNELS {
            let num = self.next;
            self.next = self.next.wrapping_add(1);
            left -= 1;
            if let Some((c, pos)) = store.channel_pos(num) {
                match self.job {
                    ScanJob::Zone => {
                        if self.zone_view == ScanView::Zone {
                            let zf = if c.zone < crate::chan::MAX_ZONES { c.zone } else { NO_ZONE };
                            if zf == self.zone {
                                self.bits |= band_bit(c.rx);
                                if listed(&c, hidden) {
                                    self.listed = self.listed.saturating_add(1);
                                    if (self.nrows as usize) < PV_ROWS {
                                        self.rows[self.nrows as usize] = num;
                                        self.nrows += 1;
                                    }
                                    changed = true;
                                }
                            }
                        }
                        if let (Some(h), Some(p)) = (here, pos) {
                            if listed(&c, hidden) {
                                self.near_count = self.near_count.saturating_add(1);
                                let m = dist_bearing(h, p).0;
                                if top_insert(&mut self.top_nums, &mut self.top_dist, &mut self.top_n, NEAR_MAX, num, m) {
                                    self.near_rows = [0; PV_ROWS];
                                    let k = (self.top_n as usize).min(PV_ROWS);
                                    self.near_rows[..k].copy_from_slice(&self.top_nums[..k]);
                                    self.near_nrows = k as u8;
                                    changed = true;
                                }
                            }
                        }
                    }
                    ScanJob::NearbyList => {
                        if let (Some(h), Some(p)) = (here, pos) {
                            if listed(&c, hidden) {
                                let m = dist_bearing(h, p).0;
                                if top_insert(&mut self.top_nums, &mut self.top_dist, &mut self.top_n, NEAR_MAX, num, m) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    ScanJob::Local => {
                        if self.local_km != 0 {
                            if let Some(p) = pos {
                                let m = dist_bearing(self.local_here, p).0;
                                let range = self.local_km as u32 * 1000;
                                let out = range + range / 10;
                                let kept = old.state() == crate::local::State::Ready && old.km() == self.local_km && old.has(num);
                                if m <= out && (m <= range || kept) {
                                    if top_insert(&mut self.top_nums, &mut self.top_dist, &mut self.top_n, crate::local::LOCAL_MAX, num, m) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    ScanJob::None => {}
                }
            }
        }
        if changed {
            self.stamp = self.stamp.wrapping_add(1);
        }
        changed
    }
}

/// Inserts `(m, num)` into the sorted top-`cap` scratch; returns true when it entered the list.
fn top_insert(nums: &mut [u16; crate::local::LOCAL_MAX], dist: &mut [u32; crate::local::LOCAL_MAX], n: &mut u8, cap: usize, num: u16, m: u32) -> bool {
    if cap == 0 {
        return false;
    }
    let k = (*n as usize).min(cap);
    let pos = (0..k).find(|&i| (m, num) < (dist[i], nums[i])).unwrap_or(k);
    if pos >= cap {
        return false;
    }
    let new_n = (k + 1).min(cap);
    let mut j = new_n;
    while j > pos + 1 {
        j -= 1;
        dist[j] = dist[j - 1];
        nums[j] = nums[j - 1];
    }
    dist[pos] = m;
    nums[pos] = num;
    *n = new_n as u8;
    true
}

fn scan_view(s: Zones, store: &impl ChannelStore) -> (ScanView, ZoneId) {
    if s.on_nearby() {
        (ScanView::Nearby, 0)
    } else {
        let z = zid(store, s.cur.sel);
        if z == LOCAL {
            (ScanView::Local, LOCAL)
        } else {
            (ScanView::Zone, z)
        }
    }
}

fn scan_key(app: &App, store: &impl ChannelStore, view: ScanView, zone: ZoneId) -> (u32, u32) {
    let hidden = app.set.show_hidden;
    let here = here(store);
    let nk = here.map_or(0, |h| near_key(h, store, hidden));
    let mut m = Mix::new().n(view as u32).n(zone as u32).n(hidden as u32).n(store.chan_version());
    if let Some(h) = here {
        m = m.h(&(h.lat / 10_000)).h(&(h.lon / 10_000));
    }
    (m.get(), nk)
}

fn local_key(here: Pos, km: u16, ver: u32) -> u32 {
    Mix::new().n(3).h(&here.lat).h(&here.lon).n(km as u32).n(ver).get()
}

fn reset_zone_summary(sc: &mut ZoneScan) {
    sc.zone_done = false;
    sc.bits = 0;
    sc.listed = 0;
    sc.rows = [0; PV_ROWS];
    sc.nrows = 0;
    sc.near_rows = [0; PV_ROWS];
    sc.near_nrows = 0;
    sc.near_count = 0;
}

/// Makes the Zones preview request current; clears the old summary when the view/zone/key changed.
fn ensure_zone_key(app: &mut App, store: &impl ChannelStore, view: ScanView, zone: ZoneId) -> u32 {
    let (key, _) = scan_key(app, store, view, zone);
    let sc = &mut app.zone_scan;
    if sc.zone_key == key && sc.zone_view == view && sc.zone == zone {
        return key;
    }
    if sc.job == ScanJob::Zone {
        sc.job = ScanJob::None;
        sc.next = 0;
    }
    sc.zone_key = key;
    sc.zone_view = view;
    sc.zone = zone;
    reset_zone_summary(sc);
    sc.stamp = sc.stamp.wrapping_add(1);
    key
}

fn publish_near(
    near: &mut NearCache,
    near_list: &mut NearList,
    store: &impl ChannelStore,
    key: u32,
    top_nums: &[u16; crate::local::LOCAL_MAX],
    top_dist: &[u32; crate::local::LOCAL_MAX],
    top_n: u8,
) {
    let Some(here) = here(store) else { return };
    let k = (top_n as usize).min(NEAR_MAX);
    let mut nums = [0u16; NEAR_MAX];
    nums[..k].copy_from_slice(&top_nums[..k]);
    *near_list = NearList { key, n: k as u8, nums };
    let (m, num, deg) = if k > 0 {
        let num = top_nums[0];
        let m = top_dist[0];
        let deg = store.located(num).map_or(0, |(_, p)| dist_bearing(here, p).1);
        (m, num, deg)
    } else {
        (0, u16::MAX, 0)
    };
    *near = NearCache { key, m, num, deg };
}

/// The Nearby row from the cache (cheap: no scan); the resumable scan refreshes the cache.
pub(crate) fn near_shown(app: &App, store: &impl ChannelStore) -> Option<Near> {
    here(store)?;
    app.near.near()
}

/// The Browse Nearby list from the cache; the resumable scan refreshes it.
pub(crate) fn near_list_shown(app: &App, store: &impl ChannelStore) -> NearList {
    if here(store).is_none() {
        return NearList::NONE;
    }
    app.near_list
}

/// local::tick asks for a rebuild; the single scanner does the channel reads in slices.
pub(crate) fn request_local_scan(app: &mut App, here: Pos, km: u16, ver: u32) {
    let sc = &mut app.zone_scan;
    if sc.local_km == km
        && sc.local_ver == ver
        && (here.lat - sc.local_here.lat).abs() < crate::local::MOVE
        && (here.lon - sc.local_here.lon).abs() < crate::local::MOVE
    {
        return;
    }
    sc.local_here = here;
    sc.local_km = km;
    sc.local_ver = ver;
    sc.stamp = sc.stamp.wrapping_add(1);
}

/// No Local rebuild is wanted any more (Off, no position): drop the pending request.
pub(crate) fn clear_local_scan(app: &mut App) {
    let sc = &mut app.zone_scan;
    if sc.local_km != 0 {
        sc.local_km = 0;
        sc.stamp = sc.stamp.wrapping_add(1);
    }
}

#[derive(Clone, Copy)]
struct JobReq {
    job: ScanJob,
    key: u32,
}

/// Advances the single channel-slot scanner by one small slice (called from the App tick).
pub(crate) fn tick_scan(app: &mut App, store: &impl ChannelStore) {
    let mut req: Option<JobReq> = None;
    let mut zone_view = ScanView::Zone;
    let mut zone_id = 0;
    if let Screen::Zones(s) = app.screen {
        if s.edit().is_none() {
            let near = near_shown(app, store);
            let s = s.settled(near.is_some());
            let (view, zone) = scan_view(s, store);
            let key = ensure_zone_key(app, store, view, zone);
            zone_view = view;
            zone_id = zone;
            let need = match view {
                ScanView::Local => {
                    let nk = here(store).map_or(0, |h| near_key(h, store, app.set.show_hidden));
                    nk != 0 && app.near.key != nk
                }
                _ => !(app.zone_scan.zone_key == key && app.zone_scan.zone_done),
            };
            if need {
                req = Some(JobReq { job: ScanJob::Zone, key });
            }
        }
    }
    if req.is_none() {
        if let Screen::Browse(b) = app.screen {
            if b.view == super::browse::V_NEARBY {
                if let Some(h) = here(store) {
                    let nk = near_key(h, store, app.set.show_hidden);
                    if app.near_list.key != nk {
                        req = Some(JobReq { job: ScanJob::NearbyList, key: nk });
                    }
                }
            }
        }
    }
    if req.is_none() {
        let sc = &app.zone_scan;
        if sc.local_km != 0 {
            req = Some(JobReq { job: ScanJob::Local, key: local_key(sc.local_here, sc.local_km, sc.local_ver) });
        }
    }

    let hidden = app.set.show_hidden;
    let mut published_near = false;
    let App { zone_scan: sc, local, slots, near, near_list, .. } = app;
    let active = sc.job != ScanJob::None && req.is_some_and(|r| r.job == sc.job && r.key == sc.job_key);
    if !active {
        if sc.job != ScanJob::None {
            if sc.job == ScanJob::Zone {
                reset_zone_summary(sc);
            }
            sc.job = ScanJob::None;
            sc.next = 0;
        }
        if let Some(r) = req {
            sc.job = r.job;
            sc.job_key = r.key;
            sc.next = 0;
            sc.top_n = 0;
            if r.job == ScanJob::Zone {
                sc.zone_key = r.key;
                sc.zone_view = zone_view;
                sc.zone = zone_id;
                reset_zone_summary(sc);
            }
            sc.stamp = sc.stamp.wrapping_add(1);
        }
    }
    if sc.job != ScanJob::None {
        sc.step(hidden, local, store, SCAN_SLOTS);
        if sc.finished() {
            let nk = here(store).map_or(0, |h| near_key(h, store, hidden));
            match sc.job {
                ScanJob::Zone => {
                    sc.zone_done = true;
                    if nk != 0 {
                        publish_near(near, near_list, store, nk, &sc.top_nums, &sc.top_dist, sc.top_n);
                        published_near = true;
                    }
                }
                ScanJob::NearbyList => {
                    if nk != 0 {
                        publish_near(near, near_list, store, nk, &sc.top_nums, &sc.top_dist, sc.top_n);
                        published_near = true;
                    }
                }
                ScanJob::Local => {
                    if sc.local_km != 0 {
                        let (here, km, ver) = (sc.local_here, sc.local_km, sc.local_ver);
                        ferrite_core::flashstats::add(&ferrite_core::flashstats::LOCAL_FINDS, 1);
                        crate::local::apply_local_scan(local, slots, here, km, ver, &sc.top_nums[..sc.top_n as usize]);
                        sc.local_km = 0;
                    }
                }
                ScanJob::None => {}
            }
            sc.job = ScanJob::None;
            sc.stamp = sc.stamp.wrapping_add(1);
        }
    }
    if published_near {
        super::browse::near_list_published(app);
    }
}

/// True while the single scanner has work (the UI task wakes promptly).
pub(crate) fn scanning(app: &App) -> bool {
    app.zone_scan.job != ScanJob::None || app.zone_scan.local_km != 0
}

/// Tests: drive the single scanner to completion before checking the drawn page.
#[cfg(test)]
pub(crate) fn finish_zones_scan(app: &mut App, store: &impl ChannelStore) {
    for _ in 0..400 {
        tick_scan(app, store);
        if app.zone_scan.job == ScanJob::None && app.zone_scan.local_km == 0 {
            break;
        }
    }
}

// ---- the list's rows ----

/// A zone row's chips (CHAN-30): the active slot's zone, "in scan all", hidden from ◀▶.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Chip {
    Slot(u8),
    Scan,
    Hidden,
}

impl Chip {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Chip::Slot(s) => ["A", "B", "C"][s as usize % 3],
            Chip::Scan => "SCAN",
            Chip::Hidden => "HID",
        }
    }
}

/// What a zone's row shows: name, chips, channel count, and whether it is empty (dimmed).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ZoneRow {
    pub name: crate::chan::Name,
    pub chips: [Option<Chip>; 3],
    pub count: u16,
}

impl ZoneRow {
    pub(crate) fn of(app: &App, store: &impl ChannelStore, z: ZoneId) -> ZoneRow {
        let s = app.slot(app.active);
        if z == LOCAL {
            // CHAN-34: no settings of its own, so no SCAN or HID; dimmed while empty (no position, none in range)
            let chip = (s.on_channel() && s.zone == LOCAL).then_some(Chip::Slot(app.active));
            return ZoneRow { name: crate::chan::Name::from(b"Local".as_slice()), chips: [chip, None, None], count: app.local.len() };
        }
        // CHAN-37: the implicit zone has no settings of its own either
        let c = if z == NO_ZONE { DEFAULT } else { store.data().zone_cfg(z) };
        ZoneRow {
            name: store.zone_label(z, NO_ZONE_NAME, b""),
            // only the active slot's: B and C on a zone say nothing here (decision 155)
            chips: [(s.on_channel() && s.zone == z).then_some(Chip::Slot(app.active)), c.scan_all.then_some(Chip::Scan), (!c.shown).then_some(Chip::Hidden)],
            count: store.known_zone_len(z).unwrap_or(0),
        }
    }

    /// "A SCAN HID": the chips as words (the readback).
    pub(crate) fn chip_words(&self, b: &mut Buf<16>) {
        for c in self.chips.iter().flatten() {
            if !b.is_empty() {
                b.push(b" ");
            }
            b.push(c.text().as_bytes());
        }
    }
}

/// A chip's width at UI_12B: text plus 4 px each side; the slot's has its dot too.
fn chip_w(c: Chip) -> i32 {
    text4_width(c.text().as_bytes(), &UI_12B) + 8 + if matches!(c, Chip::Slot(_)) { 9 } else { 0 }
}

/// A chip at x on the row at y (15 px tall, the 9 px capitals centred: DISP-19). The active slot's is filled in its
/// colour with a dot ("● A"); SCAN is amber, HID dim, outlined. On a selected row they take the row's dark text.
fn chip(lcd: &mut impl Panel, x: i32, y: i32, c: Chip, selected: bool, bg: u16) -> i32 {
    let wd = chip_w(c);
    let (cy, h) = (y + 3, 15);
    match c {
        Chip::Slot(s) => {
            let (fill, fg) = if selected { (BLUE_FG, w::slot_colour(s)) } else { (w::slot_colour(s), BLUE_FG) };
            lcd.fill_r(x, cy, wd, h, 2, fill);
            lcd.fill_r(x + 4, cy + 5, 6, 6, 3, fg);
            lcd.text4_rows(x + 13, cy + 12, c.text().as_bytes(), &UI_12B, fg, fill, cy + 1, cy + h - 1);
        }
        _ => {
            let fg = if selected { BLUE_FG } else if c == Chip::Scan { AMBER } else { DIM };
            lcd.text4_rows(x + 4, cy + 12, c.text().as_bytes(), &UI_12B, fg, bg, cy + 1, cy + h - 1);
            lcd.frame_r(x, cy, wd, h, 2, fg);
        }
    }
    wd
}

/// One zone's line (CHAN-27): name, chips after it, the count at the right; an empty zone dimmed. In bands, with its
/// part of the scroll cue (DISP-25). The channel browser's zone list draws its zones with it too, `h` tall.
pub(crate) fn zone_row(lcd: &mut impl Panel, y: i32, h: i32, r: &ZoneRow, selected: bool, cue: w::Cue) {
    ferrite_ui::canvas::banded(lcd, 0, y, 240, h, BG, |b| {
        let bg = if selected { BLUE } else { BG };
        let grey = r.count == 0;
        let (fg, sub) = if selected { (BLUE_FG, BLUE_FG) } else if grey { (DIM, DIM) } else { (TEXT, SUB) };
        b.fill(0, y, 240, h, bg);
        let base = y + h / 2 + 5;
        let mut cnt = Buf::<8>::new();
        let _ = uwrite!(cnt, "{}", r.count);
        let cw = text4_width(cnt.as_bytes(), &UI_12);
        b.text4_rows(232 - cw, base, cnt.as_bytes(), &UI_12, sub, bg, y, y + h);
        // the chips keep their room; the name is clipped to what is left
        let chips: i32 = r.chips.iter().flatten().map(|&c| chip_w(c) + 4).sum();
        let room = 232 - cw - 8 - 8 - chips;
        let name = w::fit(r.name.as_bytes(), &UI_12, room);
        let mut x = 8 + b.text4_rows(8, base, name, &UI_12, fg, bg, y, y + h) + 6;
        for &c in r.chips.iter().flatten() {
            x += chip(b, x, y + (h - ZROW_H) / 2, c, selected, bg) + 4;
        }
        cue.draw(b);
    });
}

/// The Nearby row (CHAN-29): the GPS mark in green, "Nearby", and only the nearest channel's place at the right.
fn nearby_row(lcd: &mut impl Panel, y: i32, place: &[u8], selected: bool, cue: w::Cue) {
    ferrite_ui::canvas::banded(lcd, 0, y, 240, ZROW_H, BG, |b| {
        let bg = if selected { BLUE } else { BG };
        let (fg, sub, mark) = if selected { (BLUE_FG, BLUE_FG, BLUE_FG) } else { (TEXT, SUB, GREEN) };
        b.fill(0, y, 240, ZROW_H, bg);
        let base = y + ZROW_H / 2 + 5;
        b.mask4(8, y + 4, &ICON_GPS, mark, None, bg);
        b.text4_rows(24, base, b"Nearby", &UI_12, fg, bg, y, y + ZROW_H);
        let pw = text4_width(place, &UI_12);
        b.text4_rows(232 - pw, base, place, &UI_12, sub, bg, y, y + ZROW_H);
        cue.draw(b);
    });
}

// ---- the preview ----

/// One previewed channel: name, place (empty without a position or a fix) and frequency (CHAN-27, CHAN-28).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct PvRow {
    pub name: crate::chan::Name,
    pub chan: Option<Channel>,
    pub place: Buf<12>,
    pub freq: Buf<16>,
}

/// The preview of a zone or of Nearby: header (name in capitals, state), up to four rows, the footer, and whether
/// the distance column shows (a row has a place).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct Preview {
    pub head: crate::chan::Name,
    pub state: Buf<24>,
    pub rows: [Option<PvRow>; PV_ROWS],
    pub foot: Buf<40>,
    pub foot_chan: Option<Channel>,
}

impl Preview {
    pub(crate) fn dist_col(&self) -> bool {
        self.rows.iter().flatten().any(|r| !r.place.is_empty())
    }
}

/// The bands a zone spans, as the header names them (CHAN-27): in frequency order.
const BAND_LABELS: [(&str, Freq10, Freq10); 9] = [
    ("HF", 0, mhz(50)),
    ("6m", mhz(50), mhz(54)),
    ("air", mhz(108), mhz(137)),
    ("2m", mhz(144), mhz(148)),
    ("marine", mhz(156), mhz(163)),
    ("1.25m", mhz(220), mhz(225)),
    ("70cm", mhz(420), mhz(450)),
    ("VHF", mhz(54), mhz(300)),
    ("UHF", mhz(300), u32::MAX),
];

fn band_bit(f: Freq10) -> u16 {
    // the first label that holds it: a ham or service band before the plain VHF and UHF
    BAND_LABELS.iter().position(|&(_, lo, hi)| f >= lo && f < hi).map_or(0, |i| 1 << i)
}

/// "2m · 70cm": at most three, then "+N".
fn bands_text(bits: u16, b: &mut Buf<24>) {
    // frequency order: HF, 6m, VHF (54-300 outside the named bands sorts by its low edge), ...
    const ORDER: [usize; 9] = [0, 1, 7, 2, 3, 4, 5, 6, 8];
    let total = bits.count_ones();
    for (shown, &i) in ORDER.iter().filter(|&&i| bits & 1 << i != 0).enumerate() {
        if shown == 3 {
            let _ = uwrite!(b, " +{}", total - 3);
            break;
        }
        if shown > 0 {
            b.push(" \u{b7} ".as_bytes());
        }
        b.push(BAND_LABELS[i].0.as_bytes());
    }
}

fn caps(s: &[u8]) -> crate::chan::Name {
    let mut n = crate::chan::Name::new();
    for &c in s {
        n.push(&[c.to_ascii_uppercase()]);
    }
    n
}

/// A previewed row for channel `c`: its place from `here` when both it and the fix have a position.
fn pv_row(app: &App, store: &impl ChannelStore, c: &Channel, here: Option<Pos>, near: Option<Near>) -> PvRow {
    let mut r = PvRow {
        name: crate::chan::Name::from(if c.name_is_ref() { &b"?"[..] } else { c.name() }),
        chan: c.name_is_ref().then_some(*c),
        ..PvRow::default()
    };
    if r.name.is_empty() {
        let mut l = Buf::<32>::new();
        chan_label(c.num, &mut l);
        r.name.set(l.as_bytes());
    }
    mhz_text(c.rx, &mut r.freq);
    let place = match near {
        Some(n) => Some((n.m, n.deg)),
        None => here.zip(store.position(c.num)).map(|(h, p)| dist_bearing(h, p)),
    };
    if let Some((m, deg)) = place {
        place_text(m, deg, app.set.units, &mut r.place);
    }
    r
}

/// The preview of zone `z` (CHAN-27): one pass over its channels in number order (CHAN-10): the first four listed
/// ones drawn, every one counted for "+N more" and the bands. Header right: "scan on", else the bands; footer: "+N
/// more", then "★ NAME" for the first priority channel while in scan (the star, not the word "priority", so a full
/// name fits 240 px without scrolling: decision 157), or "scan off".
/// The synchronous form for tests and the readback: drives the same resumable scan to its end.
pub(crate) fn preview_zone(app: &App, store: &impl ChannelStore, z: ZoneId) -> Preview {
    if z == LOCAL {
        return preview_local(app, store);
    }
    let sc = scan_zone_once(app, store, ScanView::Zone, z);
    preview_zone_scan(app, store, &sc)
}

fn scan_zone_once(app: &App, store: &impl ChannelStore, view: ScanView, zone: ZoneId) -> ZoneScan {
    let (key, _) = scan_key(app, store, view, zone);
    let mut sc = ZoneScan {
        zone_key: key,
        job_key: key,
        stamp: 0,
        local_ver: 0,
        top_dist: [0; crate::local::LOCAL_MAX],
        top_nums: [0; crate::local::LOCAL_MAX],
        local_here: Pos { lat: 0, lon: 0 },
        rows: [0; PV_ROWS],
        near_rows: [0; PV_ROWS],
        zone,
        next: 0,
        bits: 0,
        listed: 0,
        near_count: 0,
        local_km: 0,
        nrows: 0,
        near_nrows: 0,
        top_n: 0,
        zone_view: view,
        zone_done: false,
        job: ScanJob::Zone,
    };
    if view == ScanView::Nearby && here(store).is_none() {
        sc.next = MAX_CHANNELS;
        sc.zone_done = true;
        return sc;
    }
    while !sc.finished() {
        sc.step(app.set.show_hidden, &app.local, store, MAX_CHANNELS);
    }
    sc.zone_done = true;
    sc
}

fn preview_zone_scan(app: &App, store: &impl ChannelStore, sc: &ZoneScan) -> Preview {
    let z = sc.zone;
    let here = here(store);
    let cfg = if z == NO_ZONE { DEFAULT } else { store.data().zone_cfg(z) }; // CHAN-37: no settings of its own
    let mut p = Preview { head: caps(store.zone_label(z, NO_ZONE_NAME, b"").as_bytes()), ..Preview::default() };
    for i in 0..sc.nrows as usize {
        if let Some(c) = store.get(sc.rows[i]) {
            p.rows[i] = Some(pv_row(app, store, &c, here, None));
        }
    }
    if cfg.scan_all {
        p.state.set(b"scan on");
    } else if sc.bits == 0 {
        if sc.zone_done || sc.job != ScanJob::Zone {
            p.state.set(b"empty");
        }
    } else {
        bands_text(sc.bits, &mut p.state);
    }
    let more = sc.listed.saturating_sub(sc.nrows as u16);
    if more > 0 {
        let _ = uwrite!(p.foot, "+{} more", more);
    }
    let tail: Option<Buf<24>> = if z == NO_ZONE {
        None // CHAN-37: it can't join "scan all"; SIDE2 still scans it
    } else if cfg.scan_all {
        cfg.pri[0].and_then(|n| store.get(n)).map(|c| {
            if c.name_is_ref() {
                p.foot_chan = Some(c);
            }
            let mut t = Buf::<24>::from("\u{2605} ".as_bytes());
            t.push(pv_row(app, store, &c, None, None).name.as_bytes());
            t
        })
    } else {
        Some(Buf::from(b"scan off".as_slice()))
    };
    if let Some(t) = tail {
        if !p.foot.is_empty() {
            p.foot.push(" \u{b7} ".as_bytes());
        }
        p.foot.push(t.as_bytes());
    }
    p
}

/// The preview of Local (CHAN-34): "within 50 km" and its four nearest with their places, "+N more" for the rest;
/// without a position "no position" and what it needs; none in range says so.
fn preview_local(app: &App, store: &impl ChannelStore) -> Preview {
    let l = app.local;
    let mut p = Preview { head: crate::chan::Name::from(b"LOCAL".as_slice()), ..Preview::default() };
    let km = crate::local::range_km(app);
    match l.state() {
        crate::local::State::Ready => _ = uwrite!(p.state, "within {} km", km),
        _ => {
            p.state.set(b"no position");
            p.foot.set(b"Needs a GPS fix, or set 0 6 9");
            return p;
        }
    }
    let here = here(store);
    let mut filled = 0;
    for c in (0..l.len()).filter_map(|i| app.zat(store, LOCAL, i)).filter(|c| listed(c, app.set.show_hidden)) {
        if filled < PV_ROWS {
            p.rows[filled] = Some(pv_row(app, store, &c, here, None));
        }
        filled += 1;
    }
    if filled > PV_ROWS {
        let _ = uwrite!(p.foot, "+{} more \u{b7} nearest first", filled - PV_ROWS);
    } else if filled == 0 {
        let _ = uwrite!(p.foot, "No channel with a position within {} km", km);
    } else {
        p.foot.set(NEAREST_FIRST);
    }
    p
}

/// The preview of Nearby (CHAN-29): the four nearest channels with a position, "+N more" for the rest.
pub(crate) fn preview_nearby(app: &App, store: &impl ChannelStore) -> Preview {
    let p = Preview { head: crate::chan::Name::from(b"NEARBY".as_slice()), state: Buf::from(NEAREST_FIRST), ..Preview::default() };
    if here(store).is_none() {
        return p;
    }
    let sc = scan_zone_once(app, store, ScanView::Nearby, 0);
    preview_nearby_scan(app, store, &sc)
}

fn preview_nearby_scan(app: &App, store: &impl ChannelStore, sc: &ZoneScan) -> Preview {
    let mut p = Preview { head: crate::chan::Name::from(b"NEARBY".as_slice()), state: Buf::from(NEAREST_FIRST), ..Preview::default() };
    let Some(here) = here(store) else { return p };
    let mut shown = 0;
    for i in 0..(sc.near_nrows as usize).min(PV_ROWS) {
        let num = sc.near_rows[i];
        if let Some((c, Some(pos))) = store.channel_pos(num) {
            let (m, deg) = dist_bearing(here, pos);
            p.rows[i] = Some(pv_row(app, store, &c, Some(here), Some(Near { num, m, deg })));
            shown += 1;
        }
    }
    if sc.near_count > shown {
        let _ = uwrite!(p.foot, "+{} more", sc.near_count - shown);
    }
    p
}

/// A preview row's columns (CHAN-27): the name from 8 to its end, the place from its x, the frequency from its x to
/// 232; none overlaps, whatever the name's length (it is clipped) or the frequency's.
pub(crate) fn pv_columns(r: &PvRow, dist_col: bool) -> (&[u8], i32, i32) {
    let fw = text4_width(r.freq.as_bytes(), &UI_12);
    let fx = 232 - fw.max(FREQ_W);
    let dx = if dist_col { fx - GAP - DIST_W } else { fx };
    (w::fit(r.name.as_bytes(), &UI_12, dx - GAP - 8), dx, 232 - fw)
}

fn pv_row_draw(lcd: &mut impl Panel, y: i32, r: Option<&PvRow>, dist_col: bool, store: &impl ChannelStore) {
    ferrite_ui::canvas::banded(lcd, 0, y, 240, PV_ROW_H, SURFACE, |b| {
        b.fill(0, y, 240, PV_ROW_H, SURFACE);
        let Some(r) = r else { return };
        let base = y + 13;
        let (name, dx, fx) = pv_columns(r, dist_col);
        match r.chan {
            Some(c) => crate::name_draw::print(b, 8, y, y + PV_ROW_H, base, dx - GAP - 8, b"", Some(&c.name), b"", store, &UI_12, TEXT, SURFACE),
            None => {
                b.text4_rows(8, base, name, &UI_12, TEXT, SURFACE, y, y + PV_ROW_H);
            }
        }
        if dist_col && !r.place.is_empty() {
            let place = w::fit(r.place.as_bytes(), &UI_12, fx - GAP - dx);
            b.text4_rows(dx, base, place, &UI_12, GREEN, SURFACE, y, y + PV_ROW_H);
        }
        b.text4_rows(fx, base, r.freq.as_bytes(), &UI_12, SUB, SURFACE, y, y + PV_ROW_H);
    });
}

impl App {
    /// The preview panel (CHAN-27): each part redrawn when it changed.
    fn preview(&mut self, lcd: &mut impl Panel, p: &Preview, store: &impl ChannelStore) {
        if self.dirty(R_PV, Mix::new().h(&p.head).h(&p.state).get()) {
            // A filled band (decision 178): the list (BG) above it and the channels (SURFACE) under it can't be
            // mistaken for each other; a DIM rule on its top edge ends the list.
            ferrite_ui::canvas::banded(lcd, 0, PV_Y, 240, PV_HEAD_H, PV_BAND, |b| {
                b.fill(0, PV_Y, 240, PV_HEAD_H, PV_BAND);
                b.fill(0, PV_Y, 240, 2, DIM);
                let sw = text4_width(p.state.as_bytes(), &UI_12);
                b.text4_rows(232 - sw, PV_Y + 16, p.state.as_bytes(), &UI_12, SUB, PV_BAND, PV_Y + 2, PV_Y + PV_HEAD_H);
                let name = w::fit(p.head.as_bytes(), &UI_12B, 232 - sw - 8 - 8);
                b.text4_rows(8, PV_Y + 16, name, &UI_12B, TEXT, PV_BAND, PV_Y + 2, PV_Y + PV_HEAD_H);
            });
        }
        let dist = p.dist_col();
        for (i, r) in p.rows.iter().enumerate() {
            if self.dirty(R_PV + 1 + i, Mix::new().any(&r).h(&dist).get()) {
                pv_row_draw(lcd, PV_Y + PV_HEAD_H + i as i32 * PV_ROW_H, r.as_ref(), dist, store);
            }
        }
        let fy = PV_Y + PV_HEAD_H + PV_ROWS as i32 * PV_ROW_H;
        if self.dirty(R_PV + 1 + PV_ROWS, Mix::new().h(&p.foot).any(&p.foot_chan).get()) {
            ferrite_ui::canvas::banded(lcd, 0, fy, 240, w::HINT_Y - fy, SURFACE, |b| {
                b.fill(0, fy, 240, w::HINT_Y - fy, SURFACE);
                let f = p.foot.as_bytes();
                match p.foot_chan {
                    Some(c) if f.last() == Some(&b'?') => {
                        crate::name_draw::print(b, 8, fy, w::HINT_Y, fy + 14, 224, &f[..f.len() - 1], Some(&c.name), b"", store, &UI_12, DIM, SURFACE);
                    }
                    _ => {
                        b.text4_rows(8, fy + 14, w::fit(f, &UI_12, 224), &UI_12, DIM, SURFACE, fy, w::HINT_Y);
                    }
                }
            });
        }
    }
}

/// "6 zones · 21 ch": the zones shown and every channel stored.
pub(crate) fn head_text(store: &impl ChannelStore) -> Buf<32> {
    let n = (0..store.zones()).filter(|&i| keep(store, false)(i)).count();
    let mut l = Buf::<32>::new();
    if n == 0 {
        let _ = uwrite!(l, "No zones \u{b7} {} ch", store.count()); // CHAN-37: the implicit zone isn't counted
    } else {
        let _ = uwrite!(l, "{} {} \u{b7} {} ch", n, if n == 1 { "zone" } else { "zones" }, store.count());
    }
    l
}

/// The zone list's page: with the Nearby row, one row fewer for zones.
pub(crate) fn zone_rows(near: bool) -> u16 {
    if near { ZROWS - 1 } else { ZROWS }
}


/// The editor's rows: label and help (layout as data; values from [`value`]).
const ROWS: [(&str, crate::text::Txt); 8] = [
    ("Name", txt!("Up to 16 characters")),
    ("Scan all", txt!("In the set \"zones in scan all\" scans")),
    ("Shown on home", txt!("Home's left and right stop on it (CHAN-11)")),
    ("Sort by distance", txt!("Nearest channel first, with a GPS fix")),
    ("Resume", txt!("After a hit; the radio's rule unless set")),
    ("Dwell", txt!("Wait before resuming")),
    ("Priority 1", txt!("Checked during scans (SCAN-12)")),
    ("Priority 2", txt!("Checked during scans (SCAN-12)")),
];

/// The implicit zone's name (CHAN-37), as the browser calls channels in no zone.
pub(crate) const NO_ZONE_NAME: &[u8] = b"No zone";

/// The defaults, for the dot (MENU-12) and # (MENU-18).
const DEFAULT: ZoneCfg = ZoneCfg { scan_all: false, shown: true, by_distance: false, resume: 0, dwell: 255, pri: [None, None] };

/// How many list rows the zones take before Local: the stored zones, or with none the implicit "No zone" (CHAN-37).
fn zone_n(store: &impl ChannelStore) -> u16 {
    if crate::chan::implicit_zone(store) { 1 } else { store.zones() }
}

/// The list's rows that exist: the stored zones (or the implicit one, CHAN-37), and Local after them when it is on
/// (CHAN-34).
pub(crate) fn keep(store: &impl ChannelStore, local: bool) -> impl Fn(u16) -> bool + '_ {
    let (n, implicit) = (zone_n(store), crate::chan::implicit_zone(store));
    move |i| if i < n { implicit || store.zone_name(i).is_some() } else { local && i == n }
}

/// The list's length and whether Local is in it (after the stored zones, CHAN-34).
pub(crate) fn list_n(app: &App, store: &impl ChannelStore) -> (u16, bool) {
    let local = crate::local::on(app);
    (zone_n(store) + local as u16, local)
}

/// The zone on list row `i`: a stored zone's number (or with none the implicit one, CHAN-37), or Local after them
/// (CHAN-34).
pub(crate) fn zid(store: &impl ChannelStore, i: u16) -> ZoneId {
    match i {
        _ if i == zone_n(store) => LOCAL,
        0 if crate::chan::implicit_zone(store) => NO_ZONE,
        _ => i,
    }
}

fn pri_chan(store: &impl ChannelStore, z: ZoneId, c: &ZoneCfg, row: usize) -> Option<Channel> {
    let n = c.pri[row.checked_sub(6)?]?;
    (0..store.zone_len(z)).filter_map(|i| store.zone_at(z, i)).find(|ch| ch.num == n)
}

fn value(store: &impl ChannelStore, z: ZoneId, c: &ZoneCfg, row: usize, b: &mut Buf<24>) {
    let on = |v: bool| if v { "On" } else { "Off" };
    b.clear();
    let _ = match row {
        0 => {
            b.set(store.zone_name(z).unwrap_or_else(|| crate::chan::Name::from(b"")).as_bytes());
            Ok(())
        }
        1 => uwrite!(b, "{}", on(c.scan_all)),
        2 => uwrite!(b, "{}", on(c.shown)),
        3 => uwrite!(b, "{}", on(c.by_distance)),
        4 => match c.resume {
            0 => uwrite!(b, "Radio's"),
            11 => uwrite!(b, "Carrier drop"),
            12 => uwrite!(b, "Stop on hit"),
            s => uwrite!(b, "After {} s", s),
        },
        5 => match c.dwell {
            255 => uwrite!(b, "Radio's"),
            s => uwrite!(b, "{} s", s),
        },
        _ => match pri_chan(store, z, c, row) {
            // the channel's name (the number and name together didn't fit beside "Priority 1" at 14 px); the
            // number when it has none
            Some(ch) if ch.name_is_ref() || !ch.name().is_empty() => {
                b.push(if ch.name_is_ref() { &b"?"[..] } else { ch.name() });
                Ok(())
            }
            Some(ch) => {
                let mut l = Buf::<32>::new();
                chan_label(ch.num, &mut l);
                b.push(l.as_bytes());
                Ok(())
            }
            None => uwrite!(b, "None"),
        },
    };
}

/// The editor's rows, for the readback (LINK-19).
pub(crate) const EDITOR_ROWS: usize = ROWS.len();

/// Editor row `i`: its label, value and whether it differs from the default (MENU-12).
pub(crate) fn editor_row(store: &impl ChannelStore, z: ZoneId, i: usize) -> (&'static str, Buf<24>, bool) {
    let c = store.data().zone_cfg(z);
    let (mut v, mut dv) = (Buf::<24>::new(), Buf::<24>::new());
    value(store, z, &c, i, &mut v);
    value(store, z, &DEFAULT, i, &mut dv);
    (ROWS[i].0, v, i > 0 && v != dv)
}

/// A setting stepped by d.
fn change(store: &impl ChannelStore, z: ZoneId, c: &mut ZoneCfg, row: usize, d: i32) {
    match row {
        1 => c.scan_all = !c.scan_all,
        2 => c.shown = !c.shown,
        3 => c.by_distance = !c.by_distance,
        4 => c.resume = (c.resume as i32 + d).rem_euclid(13) as u8,
        5 => {
            // the radio's, then 0-5 s
            let i = (if c.dwell == 255 { 0 } else { c.dwell as i32 + 1 } + d).rem_euclid(7);
            c.dwell = if i == 0 { 255 } else { i as u8 - 1 };
        }
        6 | 7 => {
            // None, then the zone's channels in order
            let n = store.zone_len(z) as i32;
            let at = c.pri[row - 6].and_then(|num| (0..store.zone_len(z)).position(|i| store.zone_at(z, i).is_some_and(|ch| ch.num == num)));
            let i = (at.map_or(-1, |p| p as i32) + d + 1).rem_euclid(n + 1) - 1;
            c.pri[row - 6] = if i < 0 { None } else { store.zone_at(z, i as u16).map(|ch| ch.num) };
        }
        _ => {}
    }
}

impl Zones {
    /// One row up (-1) or down (+1) through the Nearby row (when it shows) and the zones, wrapping (CHAN-29).
    fn step(self, near: bool, app: &App, store: &impl ChannelStore, dir: i32) -> Zones {
        let (n, local) = list_n(app, store);
        let k = keep(store, local);
        let vis = zone_rows(near);
        let first = (0..n).find(|&i| k(i));
        let last = (0..n).rev().find(|&i| k(i));
        if self.on_nearby() && near {
            return match if dir > 0 { first } else { last } {
                Some(i) => Zones { cur: Cursor { sel: i, top: self.cur.top }.shown(n, vis, &k), mode: 0 },
                None => self,
            };
        }
        if near && (dir < 0 && Some(self.cur.sel) == first || dir > 0 && Some(self.cur.sel) == last) {
            return Zones { mode: 1, ..self };
        }
        Zones { cur: self.cur.step(dir, n, vis, &k).shown(n, vis, &k), mode: 0 }
    }

    /// The list as it shows now: off the Nearby row when it has gone.
    fn settled(self, near: bool) -> Zones {
        if self.on_nearby() && !near { Zones { mode: 0, ..self } } else { self }
    }
}

impl View for Zones {
    fn name(self) -> &'static str {
        if self.edit().is_some() { "Zone editor" } else { "Zones" }
    }

    fn title(self, _: &App, b: &mut Buf<10>) {
        b.set(if self.edit().is_some() { b"Zone" } else { b"Zones" });
    }

    fn timeout(self) -> Option<u32> {
        Some(MENU_TIMEOUT_MS)
    }

    fn key(self, app: &mut App, e: KeyEvent, store: &impl ChannelStore) {
        use Press::*;
        let near = self.edit().is_none() && near_shown(app, store).is_some();
        let mut s = self.settled(near);
        let z = if s.edit().is_some() { s.cur.sel }  else { zid(store, s.cur.sel) };
        let d = store.data();
        match (e.key, e.press, s.edit()) {
            (Key::Up | Key::Down, Short | Repeat, _) => {
                let dir = if e.key == Key::Up { -1 } else { 1 };
                match s.edit() {
                    Some(r) => s.mode = 2 + (r as i32 + dir).rem_euclid(ROWS.len() as i32) as u8,
                    None => s = s.step(near, app, store, dir),
                }
            }
            // OK on Nearby: the channel browser's Nearby view (CHAN-29)
            (Key::Menu, Short, None) if s.on_nearby() => {
                let b = super::browse::nearby_view(store, app);
                return app.open_screen(Screen::Browse(b));
            }
            // OK on a zone: the active slot takes it and home shows it (CHAN-27, decision 178)
            (Key::Menu, Short, None) if store.zone_name(z).is_some() || z == LOCAL || z == NO_ZONE => return accept(app, store, z),
            // SLOT on Local: its setting, MENU 0 2 5 (CHAN-34: Local has no zone settings); BACK returns here
            (Key::Slot, Short, None) if z == LOCAL && !s.on_nearby() => return app.open_screen(Screen::Group(super::groups::Group { g: 2, sub: 0, row: 4 })),
            // SLOT on a zone: its editor (A12); SLOT edits, as hold SLOT on home and EDIT-6
            (Key::Slot, Short, None) if !s.on_nearby() && store.zone_name(z).is_some() => s.mode = 2,
            (Key::Menu, Short, Some(0)) => return super::text::open(app, super::text::TextFor::Zone(z), store), // rename (A7)
            (Key::Hash, Short, None) => {
                if d.request(Op::NewZone) {
                    let (n, local) = list_n(app, store);
                    let made = store.zones() - 1;
                    s.cur = Cursor { sel: made, top: s.cur.top }.shown(n, zone_rows(near), &keep(store, local));
                    s.mode = 0;
                    app.show_toast(b"New zone", store.zone_name(made).unwrap_or_default().as_bytes(), false);
                } else {
                    let mut m = Buf::<24>::new();
                    let _ = uwrite!(m, "{} zones at most", crate::chan::MAX_ZONES);
                    app.show_toast(b"No room", m.as_bytes(), false);
                }
            }
            // CHAN-12, MENU-23: the shared confirm asks.
            (Key::Star, Short, None) if !s.on_nearby() && store.zone_name(z).is_some() => return super::confirm::ask(app, super::confirm::Ask::DeleteZone(z)),
            (Key::Hash, Short, Some(r)) => {
                // MENU-18: back to the default
                let mut c = d.zone_cfg(z);
                match r {
                    1 => c.scan_all = DEFAULT.scan_all,
                    2 => c.shown = DEFAULT.shown,
                    3 => c.by_distance = DEFAULT.by_distance,
                    4 => c.resume = DEFAULT.resume,
                    5 => c.dwell = DEFAULT.dwell,
                    6 | 7 => c.pri[r as usize - 6] = None,
                    _ => {}
                }
                d.request(Op::Zone(z, c));
            }
            // BACK, or SLOT again (EDIT-6): back to the list on the zone
            (Key::Exit | Key::Slot, Short, Some(_)) => s.mode = 0,
            (Key::Exit, Short, None) => return app.back(),
            _ => return,
        }
        app.screen = Screen::Zones(s);
    }

    fn knob(self, app: &mut App, d: i32, store: &impl ChannelStore) {
        match self.edit() {
            Some(r) if r > 0 => {
                let z = self.cur.sel;
                let mut c = store.data().zone_cfg(z);
                change(store, z, &mut c, r as usize, d);
                store.data().request(Op::Zone(z, c));
            }
            Some(_) => {}
            None => {
                let near = near_shown(app, store).is_some();
                let mut s = self.settled(near);
                for _ in 0..d.unsigned_abs().min(255) {
                    s = s.step(near, app, store, d.signum());
                }
                app.screen = Screen::Zones(s);
            }
        }
    }

    fn render(self, app: &mut App, lcd: &mut impl Panel, cx: &Cx<impl ChannelStore>) {
        let store = cx.store;
        let data = store.data();
        app.page(lcd, self.edit().is_some());
        // what the page shows besides its state: the records, the fix (to ~100 m), the active slot's zone, the units
        // and "show hidden"
        let s = app.slot(app.active);
        let at = (app.active, s.on_channel().then_some(s.zone));
        let fix = here(store).map(|p| (p.lat / 10_000, p.lon / 10_000));
        if !app.gate((self, data.version(), fix, at, app.set.units, app.set.show_hidden, app.local, app.zone_scan.stamp)) {
            return;
        }
        let z = self.cur.sel;
        if let Some(row) = self.edit() {
            let c = data.zone_cfg(z);
            let mut r = Buf::<16>::new();
            let _ = uwrite!(r, "{} channels", store.known_zone_len(z).unwrap_or(0));
            app.list_head(lcd, store.zone_name(z).unwrap_or_default().as_bytes(), r.as_bytes());
            for (i, (label, _)) in ROWS.iter().enumerate() {
                let mut v = Buf::<24>::new();
                value(store, z, &c, i, &mut v);
                let mut dv = Buf::<24>::new();
                value(store, z, &DEFAULT, i, &mut dv);
                let dot = i > 0 && v != dv;
                match pri_chan(store, z, &c, i).filter(|ch| ch.name_is_ref()) {
                    Some(ch) => app.row1_value_chan(lcd, i, label.as_bytes(), &ch, store, dot, i as u8 == row, false),
                    None => app.row1(lcd, i, label.as_bytes(), v.as_bytes(), dot, i as u8 == row, false),
                }
            }
            let mut p = Buf::<16>::new();
            let _ = uwrite!(p, "MENU 0 2 3");
            app.help_txt(lcd, 300 - 38, 34, ROWS[row as usize].1, p.as_bytes());
            return;
        }
        let near = near_shown(app, store);
        let s = self.settled(near.is_some());
        let (n, local) = list_n(app, store);
        let k = keep(store, local);
        app.list_head(lcd, head_text(store).as_bytes(), b"");
        let mut first = 0;
        if let Some(nr) = near {
            let mut place = Buf::<12>::new();
            place_text(nr.m, nr.deg, app.set.units, &mut place);
            if app.dirty(R_ROW, Mix::new().h(&1u8).h(&place).h(&s.on_nearby()).get()) {
                nearby_row(lcd, LIST_Y, place.as_bytes(), s.on_nearby(), app.cue());
            }
            first = 1;
        }
        let vis = zone_rows(near.is_some());
        let cur = s.cur.shown(n, vis, &k);
        let rows = cur.rows(n, vis, &k, |row, i| {
            let r = ZoneRow::of(app, store, zid(store, i));
            let sel = !s.on_nearby() && i == cur.sel;
            let at = first + row;
            if app.dirty(R_ROW + at, Mix::new().h(&2u8).any(&r).h(&sel).get()) {
                zone_row(lcd, LIST_Y + at as i32 * ZROW_H, ZROW_H, &r, sel, app.cue());
            }
        });
        for i in first + rows..ZROWS as usize {
            if app.dirty(R_ROW + i, 1) {
                lcd.fill(0, LIST_Y + i as i32 * ZROW_H, 240, ZROW_H, BG);
            }
        }
        let more = cur.more(n, vis, rows, &k);
        app.scroll_cue(lcd, (first, vis as usize), LIST_Y + first as i32 * ZROW_H, vis as i32 * ZROW_H, more, cur.top as u32, vis as u32, n as u32);
        if rows == 0 {
            app.empty(lcd, b"No zones", b"# makes one");
        } else {
            app.drawn.hash[R_NOTE] = 0;
        }
        let p = if s.on_nearby() {
            ensure_zone_key(app, store, ScanView::Nearby, 0);
            preview_nearby_scan(app, store, &app.zone_scan)
        } else if rows > 0 {
            let zs = zid(store, cur.sel);
            let (view, zone) = if zs == LOCAL { (ScanView::Local, LOCAL) } else { (ScanView::Zone, zs) };
            ensure_zone_key(app, store, view, zone);
            if zs == LOCAL { preview_local(app, store) } else { preview_zone_scan(app, store, &app.zone_scan) }
        } else {
            Preview::default()
        };
        app.preview(lcd, &p, store);
    }

    fn hints(self, _: &App) -> Hints {
        match self.edit() {
            Some(_) => Hints::new(&[(ARROWS_UD, "Move"), ("Knob", "Change"), ("#", "Reset")]),
            None if self.on_nearby() => Hints::new(&[("OK", "Open"), ("#", "New"), ("BACK", "Back")]),
            None => Hints::new(&[("OK", "Use"), ("ABC", "Edit"), ("#", "New")]), // KEY-9: three; \* still deletes (CHAN-12)
        }
    }
}

/// Where OK on zone `z` puts the active slot (CHAN-27, decision 178): its position in the zone. The slot's own last
/// channel there when it was last on this zone (`zone` and `pos` stay while it is on its VFO), else the zone's first
/// channel a slot can sit on in number order (CHAN-10): listed (CHAN-24: hidden ones only with "show hidden") and
/// not one below 18 MHz (CHAN-26). None: no such channel.
pub(crate) fn accept_pos(app: &App, store: &impl ChannelStore, z: ZoneId) -> Option<u16> {
    let hidden = app.set.show_hidden;
    let usable = |p: u16| app.zat(store, z, p).is_some_and(|c| !c.hf_mode_only() && listed(&c, hidden));
    let s = app.slot(app.active);
    if s.zone == z && s.ch.is_some() && usable(s.pos) {
        return Some(s.pos);
    }
    (0..app.zlen(store, z)).find(|&p| usable(p))
}

/// OK on zone `z` (CHAN-27, decision 178): the active slot goes to channel mode on [`accept_pos`] and the page goes
/// home, where ◀▶ and the knob go on from there (NAV-1). The APRS slot refuses (APRS-19, KISS-9) and an empty zone
/// says so; both stay on the page. A retune ends a scan on the slot, as ◀▶ on home does; a slot already on that
/// channel is left as it is.
fn accept(app: &mut App, store: &impl ChannelStore, z: ZoneId) {
    let a = app.active;
    if app.aprs_refuse(a) {
        return;
    }
    let Some(pos) = accept_pos(app, store, z) else {
        return if z == LOCAL && app.local.is_empty() {
            crate::local::refuse(app) // CHAN-34: no position, or none in range
        } else if app.zlen(store, z) == 0 {
            app.show_toast(b"No channels", b"in this zone", false)
        } else {
            app.show_toast(b"No channels", b"<18 MHz or hidden", false) // CHAN-26.1: below 18 MHz is HF mode's
        };
    };
    let s = *app.slot(a);
    if !(s.on_channel() && s.zone == z && s.pos == pos) {
        app.set_channel(a, z, pos, store);
    }
    app.go_home();
    let mut h = Buf::<20>::new();
    let _ = uwrite!(h, "Slot {}", w::LETTERS[a as usize] as char);
    app.show_toast(h.as_bytes(), store.zone_label(z, NO_ZONE_NAME, b"").as_bytes(), false);
}

/// After the shared confirm deleted a zone: the list again from its first zone.
pub(crate) fn after_delete(store: &impl ChannelStore) -> Zones {
    Zones { mode: 0, cur: Cursor::first(zone_n(store), &keep(store, false)) }
}

#[cfg(test)]
#[path = "zones_tests.rs"]
mod tests;
