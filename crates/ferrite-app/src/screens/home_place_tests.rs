//! HOME-19: the active channel's distance and direction on home, in each layout: shown with a position (a fix or
//! the fixed position) and a channel position, hidden without either, in the units of 0 6 4, and found once, not
//! a frame.

use super::*;
use crate::chan::{Channel, Name};
use crate::data::Pos;
use crate::sample::{Sample, HERE};
use crate::screens::lists::{dist_bearing, place_text};
use core::cell::Cell;
use ferrite_core::msg::Device;
use ferrite_ui::fb::FrameBuffer;
use std::string::String;
use std::vec::Vec;

/// The sample's records with a count of the position lookups.
struct Count {
    s: Sample,
    looks: Cell<u32>,
}

impl ChannelStore for Count {
    fn zones(&self) -> ZoneId {
        self.s.zones()
    }
    fn zone_name(&self, z: ZoneId) -> Option<Name> {
        self.s.zone_name(z)
    }
    fn zone_len(&self, z: ZoneId) -> u16 {
        self.s.zone_len(z)
    }
    fn zone_at(&self, z: ZoneId, i: u16) -> Option<Channel> {
        self.s.zone_at(z, i)
    }
    fn count(&self) -> u16 {
        self.s.count()
    }
    fn get(&self, num: u16) -> Option<Channel> {
        self.s.get(num)
    }
    fn by_number(&self, i: u16) -> Option<Channel> {
        self.s.by_number(i)
    }
    fn position(&self, num: u16) -> Option<Pos> {
        self.looks.set(self.looks.get() + 1);
        self.s.position(num)
    }
    fn chan_version(&self) -> u32 {
        self.s.chan_version()
    }
    fn data(&self) -> &dyn Data {
        self.s.data()
    }
}

/// A panel that keeps the texts drawn on it, the frame buffer under it.
struct Rec {
    fb: FrameBuffer,
    texts: Vec<String>,
}

impl Panel for Rec {
    fn window(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        self.fb.window(x0, y0, x1, y1);
    }
    fn push(&mut self, color: u16, count: u32) {
        self.fb.push(color, count);
    }
    fn push_buf(&mut self, px: &[u16]) {
        self.fb.push_buf(px);
    }
    fn text_hint(&mut self, _x0: i32, _y0: i32, _x1: i32, _y1: i32, s: &[u8]) {
        self.texts.push(String::from_utf8_lossy(s).into_owned());
    }
}

struct T {
    app: App,
    t: u32,
    st: Count,
    lcd: Rec,
}

impl T {
    /// B active, on "Club repeater" (channel 11, with a position), in `layout`.
    fn new(layout: u8) -> Self {
        let mut app = App::new(crate::tests::set());
        while app.pop_cmd().is_some() {}
        app.set.layout = layout;
        let mut t = T { app, t: 1000, st: Count { s: Sample::new(), looks: Cell::new(0) }, lcd: Rec { fb: FrameBuffer::new(), texts: Vec::new() } };
        t.app.slots[1].ch = t.st.s.get(11);
        t.app.slots[1].vfo_mode = false;
        t.tap(Key::Slot);
        assert_eq!(t.app.active, 1);
        assert!(t.app.slots[1].on_channel());
        t
    }

    fn tap(&mut self, k: Key) {
        let live = LiveAll::default();
        self.app.key_down(k, self.t, &self.st);
        self.t += 100;
        self.app.tick(self.t, &live, &self.st);
        self.app.key_up(k, self.t, &self.st);
        self.t += 50;
        self.app.tick(self.t, &live, &self.st);
        self.draw();
    }

    fn draw(&mut self) {
        self.app.render(&mut self.lcd, &LiveAll::default(), &Device::default(), &self.st);
    }

    /// Card `slot`'s readback line (LINK-19).
    fn card(&self, slot: char) -> String {
        let mut l = crate::term::cmd::Line::new();
        let mut i = 0;
        let want = std::format!("card {slot} ");
        while crate::uistate::line(&self.app, &self.st, &Device::default(), &LiveAll::default(), i, &mut l) {
            let s = String::from_utf8_lossy(l.as_bytes()).into_owned();
            if s.starts_with(&want) {
                return s;
            }
            i += 1;
        }
        panic!("no card {slot}");
    }
}

/// The place channel 11 is at from HERE, in `units`.
fn want(units: u8) -> String {
    let (m, deg) = dist_bearing(HERE, Sample::new().position(11).expect("Club repeater has a position"));
    let mut b = Buf::<12>::new();
    place_text(m, deg, units, &mut b);
    String::from_utf8_lossy(b.as_bytes()).into_owned()
}

fn place_of(line: &str) -> Option<&str> {
    let i = line.find("place=\"")? + 7;
    Some(&line[i..i + line[i..].find('"')?])
}

#[test]
fn shown_in_every_layout_with_a_fix_and_a_channel_position() {
    for layout in 0..3 {
        let t = T::new(layout);
        let line = t.card('B');
        assert_eq!(place_of(&line), Some(want(0).as_str()), "layout {layout}: {line}");
        assert!(want(0).ends_with("km"), "{}", want(0));
        // the other cards never show one
        assert_eq!(place_of(&t.card('A')), None);
        assert_eq!(place_of(&t.card('C')), None);
    }
}

#[test]
fn hidden_without_a_fix_or_a_channel_position() {
    let mut t = T::new(0);
    t.st.s.fix.set(None);
    t.draw();
    assert_eq!(place_of(&t.card('B')), None, "no fix, no fixed position");
    t.st.s.fix.set(Sample::sample_fix());
    t.draw();
    assert!(place_of(&t.card('B')).is_some());
    t.st.s.hide_positions(true);
    t.app.place = PlaceCache::NONE; // the sample's switch changes no record version
    t.draw();
    assert_eq!(place_of(&t.card('B')), None, "the channel has no position");
    t.st.s.hide_positions(false);
    // a VFO has none
    t.tap(Key::VfoMem);
    assert!(!t.app.slots[1].on_channel());
    assert_eq!(place_of(&t.card('B')), None, "VFO");
}

#[test]
fn in_the_units_of_0_6_4() {
    for (units, end) in [(1u8, "mi"), (2, "nm"), (0, "km")] {
        let mut t = T::new(2);
        t.app.set.units = units;
        t.draw();
        let line = t.card('B');
        assert_eq!(place_of(&line), Some(want(units).as_str()));
        assert!(want(units).ends_with(end), "{}", want(units));
    }
}

/// CHAN-15's way: one record read when the fix, the channel or the records change, none a frame.
#[test]
fn found_once_not_per_frame() {
    let mut t = T::new(0);
    let before = t.st.looks.get();
    for _ in 0..20 {
        t.t += 100;
        t.app.tick(t.t, &LiveAll::default(), &t.st);
        t.draw();
    }
    assert_eq!(t.st.looks.get(), before, "kept, not looked up again");
}

/// The activity layout's value line holds the longest place between the longest tone and power.
#[test]
fn fits_the_activity_value_line() {
    assert!(super::super::layouts::place_fits(b"NW 99.9km", b"T100.0*", b"No TX"));
    assert!(!super::super::layouts::place_fits(b"", b"", b""));
}

#[test]
fn drawn_where_the_readback_says() {
    for layout in 0..3 {
        let t = T::new(layout);
        assert!(t.lcd.texts.iter().any(|x| *x == want(0)), "layout {layout}: {:?}", t.lcd.texts);
    }
}
