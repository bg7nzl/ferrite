//! What the screens share for drawing: region dirty-tracking, the status bar, the hint bar and toast, list
//! rows, the edit grid's cells, the help box, and the slot texts several screens show. Each region of the
//! screen is hashed from what it shows; a screen draws a region only when its hash changed (HOME-7), so a meter
//! update never touches the frequency and a still screen costs nothing. Layouts follow the look review's
//! mock-ups (`docs/img/screens`).

use crate::chan::ChannelStore;
use crate::slot::band_name;
use crate::App;
use core::hash::{Hash, Hasher};
use ferrite_core::msg::{Device, LiveAll};
use ferrite_ui::gfx::*;
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ferrite_ui::widgets::{self as w, Row, StatusBar};

// Regions. Screens reuse the numbers; a screen change clears the content and forgets every hash.
/// A region's hash after its box was just filled with its background: [`App::dirty_shape`] draws it without a
/// blank (bit 1 clear, so no hash `dirty_shape` makes equals it).
pub(crate) const FRESH: u32 = 0xFFFF_FFF0;
pub(crate) const R_HINT: usize = 0;
pub(crate) const R_FRAME: usize = 1; // home: three cards' frames (1-3)
pub(crate) const R_HEAD: usize = 4; // card headers (4-6)
pub(crate) const R_FREQ: usize = 7; // frequencies (7-9)
pub(crate) const R_INFO: usize = 10; // chips, or the compact card's name (10-12)
pub(crate) const R_SUB: usize = 13; // S-meter text, or the compact card's second line (13-15)
pub(crate) const R_ROW: usize = 1; // lists and the edit grid: rows 1-13
pub(crate) const R_TOP: usize = 14; // menu header / Recent row / edit header
pub(crate) const R_HELP: usize = 15;
pub(crate) const R_NOTE: usize = 16;
pub(crate) const R_LINE: usize = 17; // edit: the other two slots (17-18)
pub(crate) const R_PAGE: usize = 19; // a screen's page: see App::new_page
pub(crate) const R_SCROLL: usize = 20; // the scroll cue (DISP-24)
pub(crate) const REGIONS: usize = 21;
/// FT8's map views (FT8MAP-1 to FT8MAP-13): the last map or list state drawn.
pub(crate) const R_MAP: usize = 18;

/// What a screen draws from besides the App: the Radio task's snapshot, the radio-wide state, the channels.
pub struct Cx<'a, S: ChannelStore> {
    pub live: &'a LiveAll,
    pub dev: &'a Device,
    pub store: &'a S,
}

/// The hint bar's key + label pairs (KEY-9): at most three ([`w::HINT_MAX`]; four overflow 240 px at 12 px).
/// One rule: a screen lists its three most important, in the order they show; what it leaves out first is the
/// universal (BACK Back, which every screen has), then the least used of its own keys.
#[derive(Clone, Copy, Debug)]
pub struct Hints {
    items: [(&'static str, &'static str); w::HINT_MAX],
    n: u8,
}

impl Hints {
    pub const fn new(items: &[(&'static str, &'static str)]) -> Self {
        assert!(items.len() <= w::HINT_MAX, "at most three hints (KEY-9)");
        let mut h = Hints { items: [("", ""); w::HINT_MAX], n: 0 };
        while (h.n as usize) < items.len() && (h.n as usize) < w::HINT_MAX {
            h.items[h.n as usize] = items[h.n as usize];
            h.n += 1;
        }
        h
    }

    pub fn as_slice(&self) -> &[(&'static str, &'static str)] {
        &self.items[..self.n as usize]
    }
}

/// List head footers shared by the list screens (one copy of each literal).
pub(crate) const NEWEST_FIRST: &[u8] = b"newest first";
pub(crate) const NEAREST_FIRST: &[u8] = b"nearest first";

pub(crate) const ARROWS_LR: &str = "\x1b\x1a";
pub(crate) const ARROWS_UD: &str = "\x18\x19";
pub(crate) const ARROWS_4: &str = "\x1b\x18\x19\x1a";

/// FNV-1a, for region hashes.
struct Fnv(u32);
impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0 as u64
    }
    fn write(&mut self, b: &[u8]) {
        for &x in b {
            self.0 = (self.0 ^ x as u32).wrapping_mul(16_777_619);
        }
    }
}

/// CHANUTF: the gap between a scrolling name and its next copy, in pixels.
pub(crate) const GAP: i32 = 24;

/// CHANUTF: the scroll animation for the one name that scrolls (the current big card or selected list/edit row).
#[derive(Clone, Copy, Default)]
pub(crate) struct NameScroll {
    key: u32,
    start: u32,
    /// CHANUTF: some name scrolled in the last frame (cleared at the start of each one).
    pub(crate) moving: bool,
}

impl NameScroll {
    /// Pixels to the left at `now`: 700 ms hold, 30 px/s, then the same name again after [`GAP`] pixels
    /// (period = width + GAP) in a continuous loop. The full u32 clock and key are used.
    pub(crate) fn offset(&mut self, key: u32, width: i32, view: i32, now: u32) -> i32 {
        if width <= view {
            self.key = key;
            self.start = now;
            self.moving = false;
            return 0;
        }
        self.moving = true;
        if self.key != key {
            self.key = key;
            self.start = now;
        }
        let period = width + GAP;
        let period_ms = period as u32 * 1000 / 30;
        let cycle = 700 + period_ms;
        let t = now.wrapping_sub(self.start) % cycle.max(1);
        // Re-anchor to this cycle's start: start only measures elapsed time, so the next frame sees t + dt and
        // the elapsed span never reaches 2^32 ms.
        self.start = now.wrapping_sub(t);
        if t < 700 {
            0
        } else {
            (((t - 700) * 30 / 1000) % period as u32) as i32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP_PX: i32 = GAP;

    /// CHANUTF-6: the clock is 32 bits, not 16: the offset keeps moving across 65.536 s instead of jumping back.
    #[test]
    fn chanutf_scroll_continuous_across_16_bit_wrap() {
        let mut s = NameScroll::default();
        let (w, view) = (3000, 211);
        assert_eq!(s.offset(1, w, view, 10_000), 0);
        let a = s.offset(1, w, view, 10_000 + 65_535);
        let b = s.offset(1, w, view, 10_000 + 65_536);
        assert!(a > 0, "still scrolling after 65.535 s: {a}");
        assert!((b - a).abs() <= 1, "continuous across 65.536 s: {a} -> {b}");
        let c = s.offset(1, w, view, 10_000 + 65_536 + 33);
        assert!((c - b).abs() <= 2, "keeps moving: {b} -> {c}");
    }

    /// CHANUTF-6: a cycle past 65.536 s reaches the period's end and loops continuously to the start.
    #[test]
    fn chanutf_scroll_cycles_past_65536_and_loops() {
        let mut s = NameScroll::default();
        let (key, width, view) = (7, 3000, 211);
        let period = width + GAP_PX;
        let period_ms = period as u32 * 1000 / 30;
        let cycle = 700 + period_ms;
        assert!(cycle > 65_536, "cycle {cycle} must exceed 16 bits");
        assert_eq!(s.offset(key, width, view, 1000), 0);
        let end = s.offset(key, width, view, 1000 + cycle - 1);
        assert_eq!(end, period - 1, "the last frame reaches the end of the period");
        let next = s.offset(key, width, view, 1000 + cycle);
        assert_eq!(next, 0, "then loops to the start");
        assert_eq!(s.offset(key, width, view, 1000 + 2 * cycle - 1), period - 1, "and reaches the end again");
    }

    /// CHANUTF: a new key or selection resets to the start of the 700 ms hold; the full u32 key is compared.
    #[test]
    fn chanutf_scroll_key_change_resets_to_hold() {
        let mut s = NameScroll::default();
        let (width, view) = (500, 211);
        assert_eq!(s.offset(0x1_0001, width, view, 1000), 0);
        assert!(s.offset(0x1_0001, width, view, 1000 + 700 + 500) > 0, "moves after the hold");
        assert_eq!(s.offset(0x2_0001, width, view, 3000), 0, "a key differing above the low 16 bits resets");
        assert_eq!(s.offset(0x2_0001, width, view, 3000 + 699), 0, "held for 700 ms");
        assert!(s.offset(0x2_0001, width, view, 3000 + 700 + 500) > 0, "moves again after the hold");
        assert_eq!(s.offset(3, 100, view, 5000), 0, "a fitting name stays at 0");
    }

    /// CHANUTF: the 32-bit clock wrapping from u32::MAX to 0 does not jump the offset.
    #[test]
    fn chanutf_scroll_continuous_across_now_wrap() {
        let mut s = NameScroll::default();
        let (w, view) = (3000, 211);
        let start = u32::MAX - 5000;
        assert_eq!(s.offset(9, w, view, start), 0);
        let a = s.offset(9, w, view, u32::MAX);
        let b = s.offset(9, w, view, 0);
        assert!(a > 0, "moving before the wrap: {a}");
        assert!((b - a).abs() <= 1, "continuous across the wrap: {a} -> {b}");
    }

    /// CHANUTF-6: the seam between the end of the cycle and its start keeps the two copies within 1 px.
    #[test]
    fn chanutf_scroll_seam_moves_at_most_one_pixel() {
        let mut s = NameScroll::default();
        let (width, view, x) = (500, 211, 15);
        let period = width + GAP_PX;
        let period_ms = period as u32 * 1000 / 30;
        let cycle = 700 + period_ms;
        let start = 1000;
        assert_eq!(s.offset(5, width, view, start), 0);
        let before = s.offset(5, width, view, start + cycle - 1);
        assert_eq!(before, period - 1);
        let second = x - before + period;
        let after = s.offset(5, width, view, start + cycle);
        assert_eq!(after, 0);
        let first = x - after;
        assert!((first - second).abs() <= 1, "seam: {second} -> {first}");
    }

    /// CHANUTF: adjacent 30 fps samples move by at most ceil(frame * 30 / 1000) + 1 px.
    #[test]
    fn chanutf_scroll_frame_steps_are_bounded() {
        let mut s = NameScroll::default();
        let (width, view) = (3000, 211);
        let period = width + GAP_PX;
        let period_ms = period as u32 * 1000 / 30;
        let cycle = 700 + period_ms;
        assert_eq!(s.offset(11, width, view, 0), 0);
        let (mut prev, mut t) = (0, 0);
        while t + 33 < cycle - 1 {
            t += 33;
            let cur = s.offset(11, width, view, t);
            let d = (cur - prev).abs();
            assert!(d <= 2, "t={t}: {prev} -> {cur}");
            prev = cur;
        }
    }

    /// CHANUTF: past 2^32 ms of continuous scrolling the offset stays in phase with the u64 elapsed time; the
    /// start is re-anchored to the current cycle, so a frame never sees a wrapped elapsed time.
    #[test]
    fn chanutf_scroll_elapsed_past_2_32_ms_matches_u64() {
        let mut s = NameScroll::default();
        let (key, width, view) = (9, 3000, 211);
        let period = width + GAP_PX;
        let period_ms = period as u32 * 1000 / 30;
        let cycle = (700 + period_ms) as u64;
        let start = 1000u64;
        let reference = |elapsed: u64| -> i32 {
            let t = elapsed % cycle;
            if t < 700 {
                0
            } else {
                (((t - 700) * 30 / 1000) % period as u64) as i32
            }
        };
        let offsets = [0u64, 1_000_000_000, 2_000_000_000, (1 << 32) + 1000, (1 << 32) + 33_000, (1 << 32) + 33_033];
        for &elapsed in &offsets {
            let now = (start + elapsed) as u32;
            assert_eq!(s.offset(key, width, view, now), reference(elapsed), "offset at {elapsed} ms");
        }
    }
}

/// A hint-bar toast naming a v3 channel: `w::toast` with the channel's glyphs where the name's `?` is.
#[inline(never)]
fn toast_chan(lcd: &mut dyn Panel, head: &[u8], body: &[u8], name: &[u8; 16], store: &dyn ChannelStore) {
    use ferrite_ui::assets::{UI_12, UI_12B};
    use ferrite_core::name::SIZE_12;
    let y = w::HINT_Y;
    lcd.fill(0, y, 240, 1, BLUE);
    lcd.fill(0, y + 1, 240, 19, TOAST);
    let base = y + 15;
    let mut x = 8;
    if head == b"?" {
        let nw = crate::name_draw::width_name(name, store, SIZE_12).min(232 - x);
        crate::name_draw::print(lcd, x, y + 1, y + 20, base, nw, b"", Some(name), b"", store, &UI_12B, TEXT, TOAST);
        x += nw;
    } else {
        x += lcd.text4_rows(x, base, w::fit(head, &UI_12B, 232 - x), &UI_12B, TEXT, TOAST, y + 1, y + 20);
    }
    if !body.is_empty() && x < 225 {
        x += if head.is_empty() { 0 } else { 7 };
        if body.last() == Some(&b'?') {
            crate::name_draw::print(lcd, x, y + 1, y + 20, base, 232 - x, &body[..body.len() - 1], Some(name), b"", store, &UI_12, TEXT, TOAST);
        } else {
            lcd.text4_rows(x, base, w::fit(body, &UI_12, 232 - x), &UI_12, TEXT, TOAST, y + 1, y + 20);
        }
    }
}

/// A region's hash mixed value by value (FNV-1a), one small path: `Mix::new().n(f).b(name).get()`. The generic
/// [`hash`] of a tuple is made again at each call site for its field types; a direct mix is two instructions and a
/// call a value. Numbers go in as u32 (`as u32` for bools, enums and small ints), text as bytes.
#[derive(Clone, Copy)]
pub(crate) struct Mix(u32);

impl Mix {
    pub(crate) const fn new() -> Mix {
        Mix(2_166_136_261)
    }
    #[inline(never)]
    pub(crate) fn b(self, s: &[u8]) -> Mix {
        let mut h = self.0;
        for &x in s {
            h = (h ^ x as u32).wrapping_mul(16_777_619);
        }
        Mix(h.rotate_left(5) ^ s.len() as u32)
    }
    #[inline(never)]
    pub(crate) fn n(self, v: u32) -> Mix {
        let mut h = self.0;
        for k in 0..4 {
            h = (h ^ (v >> (8 * k)) & 0xFF).wrapping_mul(16_777_619);
        }
        Mix(h)
    }
    /// Any value that knows how it mixes ([`MixIn`]): numbers as u32, text as bytes.
    #[inline(always)]
    pub(crate) fn h<T: MixIn + ?Sized>(self, t: &T) -> Mix {
        t.mix(self)
    }
    /// A v3 channel's raw name, or zero when none.
    #[inline(never)]
    pub(crate) fn name(self, n: Option<&[u8; 16]>) -> Mix {
        match n {
            Some(n) => self.b(&n[..]),
            None => self.n(0),
        }
    }
    /// A value of a type with only `Hash` (made per type: for the few that aren't [`MixIn`]).
    #[inline(never)]
    pub(crate) fn any<T: Hash + ?Sized>(self, t: &T) -> Mix {
        self.n(hash(t))
    }
    /// Never 0, which means "not drawn".
    pub(crate) fn get(self) -> u32 {
        self.0 | 1
    }
}

/// F6: the bound satellite's activation state, scan index and table version as one redraw gate key.
pub(crate) fn sat_gate(app: &App) -> Mix {
    Mix::new().n(app.aprs_sat_state() as u32).n(app.aprs_sat_idx() as u32).n(app.sat_data().sat_version())
}

/// How a value goes into a region's [`Mix`]: one call, inlined at the call site.
pub(crate) trait MixIn {
    fn mix(&self, m: Mix) -> Mix;
}

macro_rules! mix_num {
    ($($t:ty),*) => {$(
        impl MixIn for $t {
            #[inline(always)]
            fn mix(&self, m: Mix) -> Mix {
                m.n(*self as u32)
            }
        }
    )*};
}
mix_num!(u8, u16, u32, usize, i8, i16, i32, bool, char);

impl MixIn for u64 {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        m.n(*self as u32).n((*self >> 32) as u32)
    }
}
impl MixIn for i64 {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        (*self as u64).mix(m)
    }
}
impl MixIn for [u8] {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        m.b(self)
    }
}
impl MixIn for str {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        m.b(self.as_bytes())
    }
}
impl<const N: usize> MixIn for Buf<N> {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        m.b(self.as_bytes())
    }
}
impl<T: MixIn + ?Sized> MixIn for &T {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        (**self).mix(m)
    }
}
impl<const N: usize> MixIn for crate::settings::Text<N> {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        m.b(self.as_bytes())
    }
}
impl<T: MixIn, const N: usize> MixIn for [T; N] {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        self.iter().fold(m, |m, v| v.mix(m))
    }
}
macro_rules! mix_tuple {
    ($($n:ident $i:tt),*) => {
        impl<$($n: MixIn),*> MixIn for ($($n,)*) {
            #[inline(always)]
            fn mix(&self, m: Mix) -> Mix {
                m$(.h(&self.$i))*
            }
        }
    };
}
mix_tuple!(A 0, B 1);
mix_tuple!(A 0, B 1, C 2);
mix_tuple!(A 0, B 1, C 2, D 3);
impl<T: MixIn> MixIn for Option<T> {
    #[inline(always)]
    fn mix(&self, m: Mix) -> Mix {
        match self {
            Some(v) => v.mix(m.n(1)),
            None => m.n(0),
        }
    }
}

pub(crate) fn hash<T: Hash + ?Sized>(t: &T) -> u32 {
    let mut h = Fnv(2_166_136_261);
    t.hash(&mut h);
    h.0 | 1 // never 0, which means "not drawn"
}

/// Off, A+B, A+B+C.
pub(crate) const WATCH_TEXT: [&str; 3] = ["Off", "A+B", "A+B+C"];

/// HOME-13: how long the knob rests before home draws its heavier parts again.
pub const KNOB_REST_MS: u32 = 400;

impl App {
    /// HOME-13: the knob stepped within [`KNOB_REST_MS`]. Signed, since a step can carry a time just ahead of
    /// the last tick's.
    /// DISP-31: some regions wait on purpose now, and a fresh repaint may differ until they don't: the knob turning
    /// (HOME-13), home under a shortcut's popup (HOME-8) and under the quick menu (HOME-17): each waits until it goes.
    pub fn redraw_deferred(&self) -> bool {
        self.knob_busy()
            || matches!(self.screen, crate::Screen::Home) && self.drawn.popup != 0 && self.toast.is_some_and(|t| t.center)
            || super::qmenu::frozen(self)
            // the APRS map draws a page a pass: a repaint from scratch is the same picture only after its last page
            || self.map_view()
    }

    /// DISP-31: rows y0..y1 that hold history a fresh repaint can't have, left out of the comparison: the band
    /// scope's waterfall (SCOPE-6.2), whose older rows are earlier sweeps.
    pub fn redraw_history(&self) -> Option<(i32, i32)> {
        matches!(self.screen, crate::Screen::Scope(_)).then(|| super::scope::history_rows(self)).flatten()
    }

    pub(crate) fn knob_busy(&self) -> bool {
        self.knob_at.is_some_and(|t| (self.now().wrapping_sub(t) as i32) < KNOB_REST_MS as i32)
    }

    /// HOME-13: region r is on the screen and waits while the knob turns; it redraws once the knob rests (its
    /// hash still differs then). A region not yet drawn is never held.
    pub(crate) fn held(&self, r: usize) -> bool {
        self.drawn.hash[r] != 0 && self.knob_busy()
    }

    /// Regions `r..r + n` count as not drawn: they repaint on their next check (a box drawn over them).
    pub(crate) fn forget(&mut self, r: usize, n: usize) {
        self.drawn.hash[r..r + n].iter_mut().for_each(|h| *h = 0);
    }

    /// True (and remembered) when region r's content differs from what is on screen.
    #[inline(never)] // one copy for every region check (size review #9)
    pub(crate) fn dirty(&mut self, r: usize, h: u32) -> bool {
        let d = self.drawn.hash[r] != h;
        self.drawn.hash[r] = h;
        d
    }

    /// As [`App::dirty`] for a box whose content can take two layouts (`shape`: e.g. a bare frequency or a name
    /// over a small one). Some(true): blank the box first (first draw, or the layout changed); Some(false): draw
    /// straight over it, since each part repaints its own rows and the rest is already background. Blanking on
    /// every change showed as tearing on the radio while the knob turned (Oct 12, 2026). The layout rides in the
    /// hash's low bit; bit 1 keeps it non-zero (0 = not drawn).
    pub(crate) fn dirty_shape(&mut self, r: usize, h: u32, shape: bool) -> Option<bool> {
        let prev = self.drawn.hash[r];
        let h = (h & !3) | 2 | shape as u32;
        if !self.dirty(r, h) {
            return None;
        }
        Some(prev != FRESH && (prev == 0 || prev & 1 != shape as u32))
    }

    /// DISP-24: the scroll cue beside rows `R_ROW + from ..+ count`, drawn from `y` for `h` when there are rows
    /// above or below the page (`top` of `n`, `shown` on it); redrawn whenever those rows redraw (a list's blank
    /// rows paint full width, over the cue) or the page moves, and cleared once a list no longer scrolls. A page
    /// whose every row draws its own part of the cue (a [`super::table::Table`]) passes no rows: a row's change
    /// then redraws that row only, not the whole cue as well (Oct 13, 2026).
    pub(crate) fn scroll_cue(&mut self, lcd: &mut impl Panel, rows: (usize, usize), y: i32, h: i32, more: bool, top: u32, shown: u32, n: u32) {
        self.scroll_cue_skip(lcd, rows, usize::MAX, y, h, more, top, shown, n);
    }

    /// [`App::scroll_cue`] leaving page row `skip` out of the `under` hash (a scrolling selected row redraws its
    /// own cue segment every frame); `usize::MAX` skips none.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scroll_cue_skip(&mut self, lcd: &mut impl Panel, rows: (usize, usize), skip: usize, y: i32, h: i32, more: bool, top: u32, shown: u32, n: u32) {
        let start = R_ROW + rows.0;
        let end = (start + rows.1).min(R_PAGE);
        let mut m = Mix::new();
        for r in start..end {
            if r - start != skip {
                m = m.n(self.drawn.hash[r]);
            }
        }
        let under = m.get();
        let prev = self.drawn.hash[R_SCROLL];
        // bit 0: the cue is on the screen
        if !self.dirty(R_SCROLL, (Mix::new().h(&under).h(&y).h(&h).h(&more).h(&top).h(&shown).h(&n).get() & !1) | more as u32) {
            return;
        }
        if more {
            self.drawn.cue = w::Cue::new(y, h, top, shown, n);
            w::scroll_cue(lcd, self.drawn.cue);
        } else if prev & 1 != 0 {
            lcd.fill(w::CUE_X, y, 3, h, BG);
        }
    }

    /// The scroll cue on the screen, for the rows beside it to draw with (none once the region is forgotten).
    pub(crate) fn cue(&self) -> w::Cue {
        if self.drawn.hash[R_SCROLL] & 1 != 0 { self.drawn.cue } else { w::Cue::default() }
    }

    /// A screen with pages (setup, About, a list and its detail): when the page changes, the content area is
    /// cleared and every region but the hint bar forgotten, as on a screen change. Returns true then.
    pub(crate) fn page<K: Hash>(&mut self, lcd: &mut impl Panel, key: K) -> bool {
        if !self.dirty(R_PAGE, Mix::new().any(&key).get() | 1) {
            return false;
        }
        lcd.fill(0, w::SBAR_H, 240, w::HINT_Y - w::SBAR_H, BG);
        self.drawn.hash[R_HINT + 1..R_PAGE].fill(0);
        // DISP-31: the scroll cue went with the fill; kept as drawn, the next page's rows drew their part of a cue
        // that wasn't there (the ACARS list's cue beside its filtered rows)
        self.drawn.hash[R_SCROLL] = 0;
        true
    }

    /// [`App::page`] by number.
    pub(crate) fn new_page(&mut self, lcd: &mut impl Panel, page: u32) -> bool {
        self.page(lcd, page)
    }

    pub(crate) fn status_bar(&self, live: &LiveAll, dev: &Device) -> StatusBar {
        let mut name = Buf::<10>::new();
        self.screen.title(self, &mut name);
        // SBAR-16: TW with three slots watched, DW with two, counting the relay rule's drops.
        let m = self.watch_mask() & !self.relay_mask;
        // HF-5: in HF mode TW/DW and SCN are absent (everything pauses).
        // TX-34: watching pauses while transmitting, so no TW/DW then either.
        let hf = super::hf::in_hf(self);
        // SBAR-16: only where watch matters (home, the Status page, Watch and scan settings); elsewhere it
        // cost the screen name its room.
        let here = matches!(self.screen, crate::Screen::Home | crate::Screen::Status(_) | crate::Screen::Group(super::groups::Group { g: 1, .. }));
        let n = if hf || self.radio.keyed.is_some() || !here { 0 } else { m.count_ones() as u8 };
        StatusBar {
            name,
            locked: self.locked(),
            lock_ptt: self.lock_mode() == Some(crate::settings::Lock::All),
            // SBAR-11: the bar shows what changes what a key does, so SCN is the active slot scanning; a
            // watched slot's scan shows on its card.
            scan: !hf && live.slots[self.active as usize].scanning,
            watch: if self.watch == 0 || n < 2 { 0 } else { n },
            vox: self.set.vox, // SBAR-25
            spk: dev.spkmic, // SBAR-26
            inbox: self.badge(), // INBOX-3.1, DEC-22
            clock: dev.clock_min,
            utc: dev.utc,
            h12: self.set.clock == 1, // SBAR-2.1: MENU 0 6 6's 12 h
            // SBAR-2: the callsign stands in for a clock with no time source.
            call: if dev.clock_min.is_none() { Buf::from(self.set.callsign.as_bytes()) } else { Buf::new() },
            gps: dev.gps,
            bt_on: self.bt_on(), // SBAR-8 (never in Low Power Mode, PWR-24)
            bt: dev.bt,
            battery: ferrite_core::battery::bars(dev.battery_pct), // SBAR-9: stock's bars, at the thresholds
            battery_low: dev.battery_low,
            battery_tier: ferrite_core::battery::tier(dev.battery_pct, dev.battery_low || dev.battery_cutoff),
            battery_cutoff: dev.battery_cutoff,
            blink_off: dev.battery_cutoff && (self.now() / 500) % 2 == 1,
            dry: self.dry_tx(), // SBAR-22, TX-48
            lpm: self.low_power(), // SBAR-24, PWR-24
            sat: self.sat_mark(), // SAT-20
        }
    }

    /// The hint bar, or the toast over it (HOME-9); a shortcut's popup leaves the hint bar alone.
    /// A toast is up over the hint bar.
    pub(crate) fn toast_shown(&self) -> bool {
        self.toast.is_some_and(|t| !t.center)
    }

    /// Low Power Mode's home is up (PWR-24.7): it draws the whole screen, bands included.
    pub(crate) fn lpm_home(&self) -> bool {
        matches!(self.screen, crate::Screen::Home) && self.low_power()
    }

    pub(crate) fn render_hint(&mut self, lcd: &mut dyn Panel, store: &impl ChannelStore) {
        if let Some(t) = self.toast.filter(|t| !t.center) {
            let chan = self.toast_chan;
            if self.dirty(R_HINT, Mix::new().h(&1u8).h(&t.head).h(&t.body).h(&t.icon).h(&chan).get()) {
                match (chan.and_then(|n| store.get(n)).filter(|c| c.name_is_ref()), t.icon) {
                    (Some(c), false) => toast_chan(&mut ferrite_ui::canvas::direct(lcd), t.head.as_bytes(), t.body.as_bytes(), &c.name, store),
                    _ => w::toast(lcd, t.head.as_bytes(), t.body.as_bytes(), t.icon),
                }
            }
            return;
        }
        if self.lpm_home() {
            // PWR-24.7: Low Power Mode's home draws its own band, over the hint bar. Forget the hint so the
            // next ordinary frame draws it again (the screen is still Home, so a screen change won't).
            self.drawn.hash[R_HINT] = 0;
            return;
        }
        let h = self.screen.hints(self);
        if self.dirty(R_HINT, Mix::new().h(&0u8).any(&h.as_slice()).get()) {
            w::hint_bar(lcd, h.as_slice());
        }
    }

    /// List row `i` (region R_ROW + i) at y, drawn when what it shows changed (MENU-12).
    pub(crate) fn list_row(&mut self, lcd: &mut impl Panel, i: usize, y: i32, h: i32, r: &Row) {
        if self.dirty(R_ROW + i, Mix::new().h(&r.num).h(&r.name).h(&r.value).h(&r.dot).h(&r.selected).h(&r.grey).get()) {
            w::list_row(lcd, y, h, r, self.cue(), false);
        }
    }

    /// A menu's row (DISP-6, decision 372: MENU 0, Quick settings, the options pages): [`App::list_row`] in the
    /// menus' 14 px text.
    pub(crate) fn menu_row(&mut self, lcd: &mut impl Panel, i: usize, y: i32, h: i32, r: &Row) {
        if self.dirty(R_ROW + i, Mix::new().h(&r.num).h(&r.name).h(&r.value).h(&r.dot).h(&r.selected).h(&r.grey).get()) {
            w::list_row(lcd, y, h, r, self.cue(), true);
        }
    }

    /// [`App::menu_row`] with an extra redraw gate key (F6: the satellite APRS rows also redraw on state,
    /// index or table-version changes).
    pub(crate) fn menu_row_key(&mut self, lcd: &mut impl Panel, i: usize, y: i32, h: i32, r: &Row, key: Mix) {
        if self.dirty(R_ROW + i, Mix::new().h(&r.num).h(&r.name).h(&r.value).h(&r.dot).h(&r.selected).h(&r.grey).n(key.get()).get()) {
            w::list_row(lcd, y, h, r, self.cue(), true);
        }
    }

    /// Edit grid cell `i` (region R_ROW + i): label over value, focused or greyed (EDIT-3, EDIT-7).
    pub(crate) fn grid_cell(&mut self, lcd: &mut impl Panel, i: usize, x: i32, y: i32, w_: i32, h: i32, label: &[u8], value: &[u8], focused: bool, grey: bool) {
        if self.dirty(R_ROW + i, Mix::new().h(&label).h(&value).h(&focused).h(&grey).get()) {
            w::edit_cell(lcd, x, y, w_, h, label, value, focused, grey);
        }
    }

    /// The help box at the foot of a list: one line of help and the item's path (MENU-15).
    pub(crate) fn help_box(&mut self, lcd: &mut impl Panel, y: i32, h: i32, text: &[u8], path: &[u8]) {
        if self.dirty(R_HELP, Mix::new().h(&text).h(&path).get()) {
            w::help_box(lcd, y, h, text, path);
        }
    }

    /// The help box with a menu's [`Help`]: its region hashes the note's number, so the note is read from the text
    /// pack only when the box is drawn (UPD-22).
    pub(crate) fn help_note(&mut self, lcd: &mut impl Panel, y: i32, h: i32, help: crate::screens::groups::Help, path: &[u8]) {
        use crate::screens::groups::Help;
        let m = match help {
            Help::Note(t) => Mix::new().h(&1u8).h(&t.map_or(0xFFFF, |t| t.0)),
            Help::Why(w) => Mix::new().h(&2u8).h(w),
        };
        if self.dirty(R_HELP, m.h(&path).get()) {
            w::help_box(lcd, y, h, help.load().as_bytes(), path);
        }
    }

    /// The help box with a note from the text pack (UPD-22), read only when the box is drawn.
    pub(crate) fn help_txt(&mut self, lcd: &mut impl Panel, y: i32, h: i32, t: crate::text::Txt, path: &[u8]) {
        self.help_note(lcd, y, h, crate::screens::groups::Help::Note(Some(t)), path)
    }

    /// A message page (prompts, power off): a centred heading in `c`, an optional second line, wrapped text.
    pub(crate) fn message(&mut self, lcd: &mut impl Panel, head: &[u8], line: &[u8], text: &[u8], c: u16) {
        if self.dirty(R_TOP, Mix::new().h(&head).h(&line).h(&text).get()) {
            self.message_draw(lcd, head, line, text, c);
        }
    }

    /// [`App::message`] with the heading and text in the text pack (UPD-22): the region hashes their numbers,
    /// so they are read from SPI only when the page is drawn. `head_or` shows if the pack is missing.
    pub(crate) fn message_txt(&mut self, lcd: &mut impl Panel, head: crate::text::Txt, head_or: &[u8], line: &[u8], text: crate::text::Txt, c: u16) {
        if self.dirty(R_TOP, Mix::new().n(head.0 as u32).h(&line).n(text.0 as u32).get()) {
            let h = crate::text::load(head);
            let t = crate::text::load(text);
            self.message_draw(lcd, h.or(head_or), line, t.as_bytes(), c);
        }
    }

    fn message_draw(&mut self, lcd: &mut impl Panel, head: &[u8], line: &[u8], text: &[u8], c: u16) {
        use ferrite_ui::assets::{UI_12, UI_15B};
        w::field(lcd, 10, 220, 60, 86, 80, head, &w::st(&UI_15B, c, BG, Align::Center));
        w::field(lcd, 10, 220, 92, 116, 110, line, const { &w::st(&UI_15B, TEXT, BG, Align::Center) });
        w::wrap(lcd, 16, 208, 124, 290, 140, 15, text, &UI_12, SUB, BG);
    }

    // ---- slot texts (home cards, edit header) ----

    /// "VFO · VHF", "012 · Repeaters", "SCAN · Airband" (HOME-4.3): a channel names its zone where a VFO names its
    /// band (decision 178); a channel in no zone keeps the band.
    pub(crate) fn head_text(&self, s: u8, live: &LiveAll, store: &impl ChannelStore, b: &mut Buf<32>) {
        // TX-39.1 (decision 438): a key-up's slot needn't be A-C (satellite mode keys SAT_SLOT, HF mode 3): named,
        // not looked up (a refused satellite key-up drew the TX refused screen here and faulted, Nov 22, 2026)
        if s as usize >= ferrite_core::msg::SLOTS {
            b.set(if s == crate::sat::SAT_SLOT { b"Satellite".as_slice() } else { b"HF mode" });
            return;
        }
        let sl = &self.slots[s as usize];
        let lv = &live.slots[s as usize];
        b.clear();
        if let Some(h) = self.aprs_holder().filter(|_| s == crate::aprs::APRS_SLOT) {
            // APRS-17 (decision 181): what holds C, "APRS Mode", "APRS KISS", "APRS Beacon"; APRS-17.5 (decision
            // 313): beacons beside APRS mode show on the beacon row, not in the header
            b.push(match h {
                crate::aprs::Holder::Mode => b"APRS Mode".as_slice(),
                crate::aprs::Holder::Kiss => b"APRS KISS",
                crate::aprs::Holder::Beacon => b"APRS Tracker",
            });
        } else if lv.scanning {
            b.push(b"SCAN");
        } else if sl.on_channel() {
            crate::slot::chan_num(sl.ch.map_or(0, |c| c.num), b);
        } else {
            b.push(b"VFO");
        }
        b.push(" \u{b7} ".as_bytes());
        // CHAN-34: a slot on Local names Local, where ◀▶ go on from
        let zone = sl.ch.filter(|_| sl.on_channel() && !lv.scanning && !self.aprs_slot(s)).and_then(|c| if sl.zone == crate::local::LOCAL { Some(crate::chan::Name::from(b"Local".as_slice())) } else { store.zone_name(c.zone) });
        if self.in_bcast_band(s) && !lv.scanning {
            // BCR-21: a slot in the broadcast band says so where the band goes; BCR-26.8: the programme type there
            // while it plays a station that sends one
            let pty = self.bcast_pty(live, s);
            b.push(if pty.is_empty() { b"Broadcast".as_slice() } else { pty.as_bytes() });
        } else if let Some(z) = zone {
            b.push(z.as_bytes());
        } else {
            b.push(band_name(self.shown_freq(s, live)).as_bytes());
        }
    }

    /// A channel slot's name, the cards' main line in channel mode (HOME-4); empty for a VFO, a scan or a
    /// channel without a name, which show their frequency large instead. A v3 name reads `?` here: the drawing
    /// path resolves its glyphs through [`crate::name_draw`].
    pub(crate) fn chan_name(&self, s: u8, live: &LiveAll) -> Buf<16> {
        self.chan_chan(s, live).map_or_else(Buf::new, |n| Buf::from(crate::name_draw::display_name(&n)))
    }

    /// The name of the channel slot `s` is at rest on, for the glyph drawing path.
    pub(crate) fn chan_chan(&self, s: u8, live: &LiveAll) -> Option<[u8; 16]> {
        if s as usize >= ferrite_core::msg::SLOTS || live.slots[s as usize].scanning || self.aprs_slot(s) {
            return None; // TX-39.1: no channel outside A-C
        }
        let sl = &self.slots[s as usize];
        if sl.on_channel() {
            sl.ch.as_ref().map(|c| c.name)
        } else {
            None
        }
    }

    /// The channel whose name a card shows (for the glyph path), when the card is in name display mode.
    pub(crate) fn card_chan(&self, s: u8, live: &LiveAll, store: &impl ChannelStore) -> Option<crate::chan::Channel> {
        if s as usize >= ferrite_core::msg::SLOTS || self.set.ch_display != 0 {
            return None;
        }
        let lv = &live.slots[s as usize];
        if lv.scanning {
            return self.scanned(s, lv.chan, store);
        }
        let sl = &self.slots[s as usize];
        (!self.aprs_slot(s)).then(|| sl.ch.filter(|_| sl.on_channel())).flatten()
    }

    /// The card's name: [`Self::chan_name`], or while a channel list scans the name of the channel it is on
    /// (HOME-4.1), read from the store as the scan screen's hits are.
    /// CHAN-33: 0 2 4 shows a channel by its name (the default), its number ("CH 012") or, empty here, by its
    /// frequency as a VFO is shown.
    pub(crate) fn card_name(&self, s: u8, live: &LiveAll, store: &impl ChannelStore) -> Buf<16> {
        let lv = &live.slots[s as usize];
        let scanned = if lv.scanning { self.scanned(s, lv.chan, store) } else { None };
        let name = if lv.scanning { scanned.map_or_else(Buf::new, |c| if c.name_is_ref() { Buf::from(b"?".as_slice()) } else { Buf::from(c.name()) }) } else { self.chan_name(s, live) };
        let sl = &self.slots[s as usize];
        match self.set.ch_display {
            1 if !name.is_empty() || sl.on_channel() && !lv.scanning && !self.aprs_slot(s) => {
                let num = if lv.scanning { scanned.map_or(0, |c| c.num) } else { sl.ch.map_or(0, |c| c.num) };
                let mut l = Buf::<32>::new();
                crate::slot::chan_label(num, &mut l);
                Buf::from(l.as_bytes())
            }
            2 => Buf::new(),
            _ => name,
        }
    }

    /// A channel scan's last hit by name (HOME-4.1); empty for a band scan or a channel without a name.
    pub(crate) fn hit_name(&self, s: u8, live: &LiveAll, store: &impl ChannelStore) -> Buf<16> {
        self.hit_chan(s, live, store).map_or_else(Buf::new, |n| Buf::from(crate::name_draw::display_name(&n)))
    }

    /// The raw name of the channel a channel scan's last hit is (HOME-4.1).
    pub(crate) fn hit_chan(&self, s: u8, live: &LiveAll, store: &impl ChannelStore) -> Option<[u8; 16]> {
        self.scanned(s, live.slots[s as usize].hit_chan, store).map(|c| c.name)
    }

    /// The channel at a channel scan's position plus 1 as the Radio task reports it (0: none): the scan list is the
    /// UI's (SCAN-25), so it knows which channel that is.
    fn scanned(&self, s: u8, at: u16, store: &impl ChannelStore) -> Option<crate::chan::Channel> {
        let p = at.checked_sub(1)?;
        self.slot(s).on_channel().then(|| crate::chanscan::at(self, s, p, store)).flatten()
    }

    /// f as slot s draws it: on the airband with the 8.33 kHz step, the channel name ("118.010" for 118.00833,
    /// VFO-18.2), tagged [`ferrite_core::freq::NAMED`] for the widgets; else f.
    pub(crate) fn label(&self, s: u8, f: u32) -> u32 {
        self.label_step(self.tuned_cfg(s).step, f)
    }

    /// f as drawn with the step index `step`: the 8.33 kHz step's channel name on the airband (VFO-18.2), unless
    /// 0 7 3 4 shows the frequency (VFO-18.3); else f.
    pub(crate) fn label_step(&self, step: u8, f: u32) -> u32 {
        if step == crate::slot::STEP_833 && !self.set.air_freq { ferrite_core::freq::shown_833(f) } else { f }
    }

    /// The slot's frequency, or the scan's current step while it scans.
    pub(crate) fn shown_freq(&self, s: u8, live: &LiveAll) -> u32 {
        let lv = &live.slots[s as usize];
        if lv.scanning { lv.freq } else { self.tuned_freq(s) }
    }

    /// The slot's state word and colour on a card: TX (a data key-up, HOME-18), Off (turned off with \*, HOME-15.1),
    /// Muted or RX muted (quick mute; drawn as "Muted" with the RX tag, HOME-15.3), RX, relay, off (not watched),
    /// heard (a tone hint), scanning, idle; on a broadcast slot WFM (playing), muted (a slot heard has the speaker) or off, and "WFM on B" on
    /// another slot in the band (BCR-22, BCR-27); "Watch off: relay" while broadcast plays (BCR-15).
    pub(crate) fn state(&self, s: u8, live: &LiveAll) -> (&'static str, u16) {
        let lv = &live.slots[s as usize];
        // HOME-18: a data key-up (APRS, KISS) has no Transmit screen; the card shows it
        if live.tx.keyed && live.tx.slot == s && self.radio.keyed.is_none() {
            return ("TX", RED);
        }
        // HOME-15.1: a slot turned off with \* says so whatever else (its card is the powered-down one)
        if self.slot_off(s) {
            return ("Off", SUB);
        }
        // WATCH-16.2: APRS isn't listening (another slot transmits, a relay cancel): say so
        if live.dropped & 1 << s != 0 && s == crate::aprs::APRS_SLOT && self.aprs_c() {
            return ("paused", AMBER);
        }
        // HOME-15: quick mute takes the state word, "RX muted" while it receives (the broadcast slot too); the cards
        // draw that as "Muted" with the RX tag beside it (HOME-15.3), the readback says both.
        if self.mute & 1 << s != 0 && !self.relay_off(s) && !lv.relay {
            return if lv.squelch_open { ("RX muted", AMBER) } else { ("Muted", AMBER) };
        }
        let watched = s == self.active || self.watch_mask() & 1 << s != 0;
        if self.in_bcast_band(s) && !lv.scanning {
            return match self.bcast_slot() {
                Some(b) if b != s => (["WFM on A", "WFM on B", "WFM on C"][b as usize % 3], DIM),
                Some(_) if !self.radio.fm_on => ("off", DIM),
                Some(_) if self.bcast_heard(live) => ("WFM", GREEN),
                Some(_) => ("muted", AMBER),
                None => ("off", DIM),
            };
        }
        if self.relay_off(s) {
            ("Watch off: relay", AMBER)
        } else if lv.relay {
            ("relay", AMBER)
        } else if self.monitor & 1 << s != 0 {
            ("MON", AMBER) // a latched monitor: squelch held open (decided Oct 6, 2026)
        } else if self.defers_to_c(s) && !lv.squelch_open {
            ("APRS on C", DIM) // APRS-21.2: C listens here; the card shows RX when C receives
        } else if !watched {
            ("off", DIM)
        } else if lv.heard_tone != 0 {
            ("heard", AMBER) // TSRCH-13: the card shows "Heard 88.5" ([`heard_text`])
        } else if lv.squelch_open {
            ("RX", GREEN)
        } else if lv.scanning {
            ("scanning", SUB)
        } else if self.paused_until.is_some() && s != self.active && !(s == crate::aprs::APRS_SLOT && self.aprs_c()) {
            ("paused", SUB) // the APRS slot keeps listening through a pause (WATCH-16.1)
        } else {
            ("idle", SUB)
        }
    }
}

/// The tone hint on a card (TSRCH-13): "Heard 88.5", "Heard D023I". A DCS code read on air is also the other
/// polarity's code that sends the same bits (TONE-20.5: D023I is D047N), so both show, the one with the slot's
/// own code number (`own`, its receive tone) first, else the normal one: "Heard D023I/D047N" on a D023N slot. At
/// most 17 characters (120 px at UI_12), so a card's state field widens to fit it ([`HEARD_W`] at least).
/// A state shown as text in a wider field: the tone hint (TSRCH-13, "Heard 88.5"); false for the plain state
/// words.
pub(crate) fn wide_state(state: &str, lv: &ferrite_core::msg::SlotLive, own: u16, b: &mut Buf<24>) -> bool {
    match state {
        "heard" => heard_text(lv.heard_tone, own, b),
        _ => return false,
    }
    true
}

pub(crate) fn heard_text(t: u16, own: u16, b: &mut Buf<24>) {
    let mut tone = Buf::<16>::new();
    crate::slot::tone_text(t, &mut tone);
    let tb = tone.as_bytes();
    b.set(b"Heard ");
    let Some(other) = ferrite_core::dcs::twin(t, &crate::slot::DCS) else {
        b.push(tb.strip_prefix(b"T ").unwrap_or(tb));
        return;
    };
    let mut ob = Buf::<16>::new();
    crate::slot::tone_text(other, &mut ob);
    let mine = own & crate::slot::DCS_FLAG != 0 && other & 0x1FF == own & 0x1FF;
    let (first, second) = if mine { (ob.as_bytes(), tb) } else { (tb, ob.as_bytes()) };
    b.push(first);
    b.push(b"/");
    b.push(second);
}

/// The state field's width for a tone hint (TSRCH-13): 11 characters.
pub(crate) const HEARD_W: i32 = 80;
