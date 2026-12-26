//! The screens' less-travelled paths as host tests, on the sample records: every page and option drawn, each
//! key's branch taken, checked by what the readback (LINK-19) says and what the drawing shows.

use crate::sample::Sample;
use crate::screens::nav::Dest;
use crate::screens::Screen;
use crate::App;
use ferrite_core::keys::Key;
use ferrite_core::msg::{Device, GpsState, LiveAll, RadioCmd};
use ferrite_ui::fb::FrameBuffer;
use std::string::String;
use std::vec::Vec;

mod aprs;
mod browse;
mod chedit;
mod coming;
mod confirm;
mod edit;
mod entry;
mod fm;
mod gps;
mod groups;
mod hf;
mod info;
mod home;
mod keytest;
mod layouts;
mod log;
mod misc;
mod lowpower;
mod msgs;
mod opts;
mod pin;
mod posentry;
mod probe;
mod autoreply;
mod save;
mod quick;
mod scan;
mod scanlists;
mod scope;
mod setup;
mod status;
mod text;
mod tones;
mod transmit;
mod xb;
mod zones;

/// An app on the sample records, a clock, a quiet radio and a panel.
pub(super) struct T {
    pub app: App,
    pub t: u32,
    pub s: Sample,
    pub fb: FrameBuffer,
    pub live: LiveAll,
    pub dev: Device,
}

#[allow(dead_code)]
impl T {
    pub fn new() -> Self {
        let mut app = App::new(crate::tests::set());
        while app.pop_cmd().is_some() {}
        let dev = Device { gps: GpsState::Fix, sats: 9, clock_min: Some(14 * 60 + 32), battery_pct: 80, ..Default::default() };
        ferrite_ui::clipcheck::start(); // text cut off fails the test (Drop below)
        T { app, t: 1000, s: Sample::new(), fb: FrameBuffer::new(), live: LiveAll::default(), dev }
    }

    pub fn press(&mut self, k: Key, hold: u32) {
        self.app.key_down(k, self.t, &self.s);
        let end = self.t + hold;
        while self.t < end {
            self.t += 10;
            self.app.tick(self.t, &self.live, &self.s);
        }
        self.app.key_up(k, self.t, &self.s);
        self.t += 50;
        self.app.tick(self.t, &self.live, &self.s);
        self.apply();
        self.draw();
    }

    pub fn tap(&mut self, k: Key) {
        self.press(k, 100);
    }

    pub fn taps(&mut self, ks: &[Key]) {
        for &k in ks {
            self.tap(k);
        }
    }

    pub fn hold(&mut self, k: Key) {
        self.press(k, 800);
    }

    /// A key down (or up) alone, then a tick.
    pub fn down(&mut self, k: Key, down: bool) {
        if down {
            self.app.key_down(k, self.t, &self.s);
        } else {
            self.app.key_up(k, self.t, &self.s);
        }
        self.t += 50;
        self.app.tick(self.t, &self.live, &self.s);
        self.apply();
        self.draw();
    }

    /// The active PTT down or up.
    pub fn ptt(&mut self, down: bool) {
        self.down(Key::PTT, down);
    }

    /// An app that can transmit (the tx build, the US region).
    pub fn ready() -> Self {
        let mut t = T::new();
        t.app.radio.tx_built = true;
        t.dev.tx_built = true;
        t.app.set_region(Some(ferrite_core::txplan::Region::Us), false);
        t
    }

    /// Tune the active slot's VFO.
    pub fn tune(&mut self, f: ferrite_core::freq::Freq10) {
        let a = self.app.active as usize;
        self.app.slots[a].vfo = f;
        self.app.slots[a].vfo_mode = true;
    }

    /// The toast's head and body, or "".
    pub fn toast(&self) -> String {
        self.app.toast.map(|x| std::format!("{} / {}", String::from_utf8_lossy(x.head.as_bytes()), String::from_utf8_lossy(x.body.as_bytes()))).unwrap_or_default()
    }

    pub fn knob(&mut self, d: i8) {
        self.app.knob(d, self.t, &self.s);
        self.apply();
        self.draw();
    }

    pub fn wait(&mut self, ms: u32) {
        let end = self.t + ms;
        while self.t < end {
            self.t += 100;
            self.app.tick(self.t, &self.live, &self.s);
        }
        self.draw();
    }

    pub fn open(&mut self, d: Dest) {
        self.app.open(d);
        self.t += 50;
        self.app.tick(self.t, &self.live, &self.s);
        self.draw();
    }

    /// The channel writes asked for, applied to the sample records (as the store task does).
    pub fn apply(&mut self) {
        while let Some(w) = self.app.pop_write() {
            self.s.apply(w);
        }
    }

    /// Draws, as the UI task does after every input (renders must never panic).
    pub fn draw(&mut self) {
        ferrite_ui::clipcheck::context(self.name());
        self.app.render(&mut self.fb, &self.live, &self.dev, &self.s);
    }

    pub fn name(&self) -> &'static str {
        self.app.screen().name()
    }

    pub fn screen(&self) -> Screen {
        self.app.screen()
    }

    pub fn cmds(&mut self) -> Vec<RadioCmd> {
        let mut v = Vec::new();
        while let Some(c) = self.app.pop_cmd() {
            v.push(c);
        }
        v
    }

    /// The readback's lines (LINK-19), as the link's `UI` gives them.
    pub fn readback(&self) -> Vec<String> {
        let mut l = crate::term::cmd::Line::new();
        (0..)
            .map_while(|i| crate::uistate::line(&self.app, &self.s, &self.dev, &self.live, i, &mut l).then(|| String::from_utf8_lossy(l.as_bytes()).into_owned()))
            .collect()
    }

    /// The readback in one string, to look for a line or a value in.
    pub fn ui(&self) -> String {
        self.readback().join("\n")
    }

    /// The texts the screen draws, all of it drawn again (as LINK-19.5's readback does), in drawing order, joined
    /// by spaces (a wrapped paragraph reads as one).
    pub fn texts(&mut self) -> String {
        let mut rec = Texts(Vec::new());
        self.app.render_texts(&mut rec, &self.live, &self.dev, &self.s);
        rec.0.join(" ")
    }

    /// [`T::texts`] with another store (records the sample doesn't have).
    pub fn texts_in(&mut self, store: &impl crate::chan::ChannelStore) -> String {
        let mut rec = Texts(Vec::new());
        self.app.render_texts(&mut rec, &self.live, &self.dev, store);
        rec.0.join(" ")
    }

    /// A tap with another store, drawn with it.
    pub fn tap_in(&mut self, k: Key, store: &impl crate::chan::ChannelStore) {
        self.app.key_down(k, self.t, store);
        self.t += 100;
        self.app.tick(self.t, &self.live, store);
        self.app.key_up(k, self.t, store);
        self.t += 50;
        self.app.tick(self.t, &self.live, store);
        self.app.render(&mut self.fb, &self.live, &self.dev, store);
    }

    /// Asserts the screen draws `text` somewhere.
    #[track_caller]
    pub fn shows(&mut self, text: &str) {
        let d = self.texts();
        assert!(d.contains(text), "{text:?} not drawn on {}:\n{d}", self.name());
    }

    /// Asserts the screen doesn't draw `text`.
    #[track_caller]
    pub fn hides(&mut self, text: &str) {
        let d = self.texts();
        assert!(!d.contains(text), "{text:?} drawn on {}:\n{d}", self.name());
    }

    /// Asserts the readback has `text` somewhere.
    #[track_caller]
    pub fn reads(&self, text: &str) {
        let d = self.ui();
        assert!(d.contains(text), "{text:?} not in the readback of {}:\n{d}", self.name());
    }

    /// Pixels of colour `c` drawn between rows `y0` and `y1`.
    pub fn px(&self, y0: i32, y1: i32, c: u16) -> usize {
        (y0..y1).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| self.fb.at(x, y) == c).count()
    }
}

/// No text drawn was cut off without a `w::fit` asking for it (ferrite-ui's `clipcheck`): every coverage test is
/// also a check of the screens and states it draws.
impl Drop for T {
    fn drop(&mut self) {
        let clips = ferrite_ui::clipcheck::take();
        if !clips.is_empty() && !std::thread::panicking() {
            panic!("text cut off (shorten it, widen its field, or w::fit it when the cut is meant):\n{}", ferrite_ui::clipcheck::report(&clips));
        }
    }
}

/// A panel that keeps only the texts drawn on it.
struct Texts(Vec<String>);

impl ferrite_ui::panel::Panel for Texts {
    fn window(&mut self, _: i32, _: i32, _: i32, _: i32) {}
    fn push(&mut self, _: u16, _: u32) {}
    fn push_buf(&mut self, _: &[u16]) {}
    fn text_hint(&mut self, _: i32, _: i32, _: i32, _: i32, s: &[u8]) {
        self.0.push(String::from_utf8_lossy(s).into_owned());
    }
    fn offscreen(&self) -> bool {
        true
    }
    fn text_only(&self) -> bool {
        true
    }
}

/// DISP-6: every MENU 0 row's name and value fit the row at the menus' 14 px (a value never cut): each
/// row as drawn (a fresh radio and a set-up one, the row highlighted or not) and every value each setting can show,
/// with the not-default dot.
#[test]
fn menu_rows_fit_at_14px() {
    use crate::screens::groups::{Group, GROUP_ITEMS, SUBS};
    use ferrite_ui::assets::UI_14;
    use ferrite_ui::gfx::text4_width;
    let mut out = std::collections::BTreeSet::new();
    for ready in [false, true] {
        let t = if ready { T::ready() } else { T::new() };
        let mut pages: std::vec::Vec<(u8, u8)> = (1..=9u8).map(|g| (g, 0)).collect();
        pages.extend(SUBS.iter().map(|x| x.0));
        for (g, sub) in pages {
            let grp = Group { g, sub, row: 0 };
            let n = if sub == 0 { GROUP_ITEMS[g as usize - 1].len() } else { grp.items().len() };
            for i in 0..n as u8 {
                for sel in [0u8, 1] {
                    let grp = Group { row: if sel == 1 { i } else { 255 }, ..grp };
                    let (name, v, dot, _) = grp.row(&t.app, &t.dev, &t.s, i);
                    let nw = text4_width(name.as_bytes(), &UI_14).min(232 - 25 - 40);
                    let room = 232 - 25 - nw - if dot { 18 } else { 8 };
                    let vw = text4_width(v.as_bytes(), &UI_14);
                    if vw > room {
                        out.insert(std::format!("0 {} {} {}: {:?} {:?} ({} > {})", g, sub, i + 1, name, core::str::from_utf8(v.as_bytes()).unwrap(), vw, room));
                    }
                }
            }
        }
    }
    // every value each setting can show
    for (p, vals) in crate::screens::groups::all_values() {
        let name = if p[2] == 0 {
            GROUP_ITEMS[p[0] as usize - 1].get(p[1] as usize - 1).map(|e| e.name())
        } else {
            SUBS.iter().find(|x| x.0 == (p[0], p[1])).and_then(|x| x.1.get(p[2] as usize - 1)).map(|e| e.name())
        };
        let Some(name) = name else { continue };
        let nw = text4_width(name.as_bytes(), &UI_14).min(232 - 25 - 40);
        for v in vals {
            for dot in [false, true] {
                let room = 232 - 25 - nw - if dot { 18 } else { 8 };
                let vw = text4_width(v.as_bytes(), &UI_14);
                if vw > room {
                    out.insert(std::format!("0 {} {} {}: {:?} {:?} ({} > {}{})", p[0], p[1], p[2], name, v, vw, room, if dot { " with the dot" } else { "" }));
                }
            }
        }
    }
    // MENU 0's top level (D2): every group with its longest summary (a scan running, a long count, no GPS fix)
    {
        let mut t = T::ready();
        t.app.scan_mask = 1;
        t.dev.gps = ferrite_core::msg::GpsState::Searching;
        t.dev.tx_built = false;
        for (i, (name, _)) in crate::screens::advanced::GROUPS.iter().enumerate() {
            for v in [crate::screens::advanced::group_value(&t.app, 1024, &t.dev, i), crate::screens::advanced::group_value(&T::new().app, 1024, &T::new().dev, i)] {
                let nw = text4_width(name.as_bytes(), &UI_14).min(232 - 25 - 40);
                let (room, vw) = (232 - 25 - nw - 8, text4_width(v.as_bytes(), &UI_14));
                let name_room = 232 - 25 - if v.is_empty() { 8 } else { 40 };
                if vw > room || text4_width(name.as_bytes(), &UI_14) > name_room {
                    out.insert(std::format!("0 {}: {:?} {:?} ({} > {})", i + 1, name, core::str::from_utf8(v.as_bytes()).unwrap(), vw, room));
                }
            }
        }
        // Quick settings (D1): every row, its value with the not-default dot
        for t in [T::new(), T::ready()] {
            for item in crate::slot::QUICK {
                let v = crate::screens::quick::row_value(&t.app, item);
                let nw = text4_width(item.name().as_bytes(), &UI_14).min(232 - 25 - 40);
                let (room, vw) = (232 - 25 - nw - 18, text4_width(v.as_bytes(), &UI_14));
                if vw > room {
                    out.insert(std::format!("Quick {:?}: {:?} ({} > {} with the dot)", item.name(), core::str::from_utf8(v.as_bytes()).unwrap(), vw, room));
                }
            }
        }
    }
    assert!(out.is_empty(), "menu values that don't fit at 14 px:\n{}", out.iter().cloned().collect::<std::vec::Vec<_>>().join("\n"));
}
