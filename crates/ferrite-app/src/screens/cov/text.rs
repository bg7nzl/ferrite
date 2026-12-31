//! Text entry (A7, KEY-12): each target's label, starting text and what OK does with it; the digits-only and
//! path kinds; the cursor; a full text.

use super::*;
use crate::chan::{ChanWrite, Channel, ChannelStore, NO_ZONE};
use crate::screens::text::{self, TextFor};
use crate::slot::DEFAULT_CFG;
use ferrite_core::name::NameRef;

fn open(t: &mut T, to: TextFor) {
    t.open(Dest::Status); // something to come back to
    text::open(&mut t.app, to, &t.s);
    t.draw();
    assert!(matches!(t.screen(), Screen::Text(_)), "{}", t.name());
}

fn typed(t: &T) -> String {
    String::from_utf8_lossy(t.app.text.as_bytes()).into_owned()
}

/// CHANUTF-3, CHANUTF-4: opening a v3 pooled name starts with an empty buffer; OK with nothing typed leaves the
/// pointer and pool alone; typing an English name keeps it as a v2 inline record.
#[test]
fn v3_name_edit_keeps_untouched_or_becomes_inline() {
    let mut t = T::new();
    let num = 3990u16;
    let r = NameRef { off: 32, raw_len: 6, glyphs: 2, flags: 0, crc: 0x1234 };
    let c = Channel { num, zone: NO_ZONE, rx: 146_520_000, name: r.to_bytes(), cfg: DEFAULT_CFG, flags: 0, tones: 0 };
    t.s.apply(ChanWrite::Put { ch: c, from: None });
    open(&mut t, TextFor::Channel(num));
    assert_eq!(typed(&t), "", "a v3 name opens with an empty editing buffer");
    assert!(t.texts().contains('?'), "the field shows the old name's stand-in: {}", t.texts());
    t.tap(Key::Menu); // OK with nothing typed: no rename
    assert_eq!(t.s.get(num).unwrap().name, r.to_bytes());
    open(&mut t, TextFor::Channel(num));
    t.app.text = ferrite_ui::text::Buf::from(b"NEW");
    t.tap(Key::Menu);
    let got = t.s.get(num).unwrap();
    assert!(!got.name_is_ref(), "a typed ASCII name writes the v2 inline record");
    assert_eq!(got.name(), b"NEW");
}

/// BOOT-9: the power-on message: its label, typed and kept.
#[test]
fn power_on_message() {
    let mut t = T::new();
    open(&mut t, TextFor::PowerOn);
    t.shows("Power-on text");
    t.tap(Key::Digit(4));
    t.tap(Key::Digit(4));
    t.wait(1100);
    t.tap(Key::Digit(4));
    t.tap(Key::Digit(4));
    t.tap(Key::Digit(4));
    t.tap(Key::Menu);
    assert_eq!(t.app.set.pon_text.as_bytes(), b"HI");
}

/// GPS-23: the clock set by hand: its label and tip; a date that isn't one is refused.
#[test]
fn clock_by_hand() {
    let mut t = T::new();
    open(&mut t, TextFor::Clock);
    t.shows("Date and time");
    t.shows("Year, month, day, hour, minute: 202610081430. Local time.");
    for d in [2, 0, 2, 6, 1, 3] {
        t.tap(Key::Digit(d));
    }
    t.tap(Key::Menu);
    assert_eq!(t.toast(), "Date and time / like 202610081430");
}

/// APRS-26: the custom path starts as the one kept; # types the comma; a path that isn't one is refused.
#[test]
fn aprs_path() {
    let mut t = T::new();
    t.wait(100);
    t.app.set_aprs_custom_path(b"WIDE1-1");
    open(&mut t, TextFor::AprsPath);
    assert_eq!(typed(&t), "WIDE1-1");
    t.tap(Key::Star);
    assert_eq!(typed(&t), "WIDE1-1,");
    t.app.text = ferrite_ui::text::Buf::from(b"A,B,C"); // three entries
    t.tap(Key::Menu);
    assert_eq!(t.toast(), "APRS path / like WIDE1-1,WIDE2-1");
}

/// 0 5 4 6: the satellite custom path starts as the one kept; a bad path is refused, a good one kept and chosen;
/// clearing it also puts a Sat path set to Custom back to the default.
#[test]
fn sat_path() {
    let mut t = T::new();
    t.wait(100);
    t.app.set_aprs_sat_custom_path(b"ARISS");
    open(&mut t, TextFor::SatPath);
    assert_eq!(typed(&t), "ARISS");
    t.shows("Sat path");
    t.app.text = ferrite_ui::text::Buf::from(b"A,B,C");
    t.tap(Key::Menu);
    assert_eq!(t.toast(), "Sat path / like WIDE1-1,WIDE2-1");
    assert_eq!(t.app.aprs_sat_custom_path(), b"ARISS", "a refusal changes nothing");
    t.app.text = ferrite_ui::text::Buf::from(b"WIDE2-2");
    t.tap(Key::Menu);
    assert_eq!(t.app.aprs_cfg().sat_path, crate::aprs::PATH_CUSTOM);
    assert_eq!(t.app.aprs_sat_custom_path(), b"WIDE2-2");
    crate::screens::groups::reset(&mut t.app, &[5, 4, 6]);
    assert!(t.app.aprs_sat_custom_path().is_empty());
    assert_eq!(t.app.aprs_cfg().sat_path, crate::aprs::PATH_SAT_DEFAULT);
}

/// SETUP-12, GPS-21: the callsign starts as the one set; a grid square for the fixed position: a wrong one
/// refused, a right one kept.
#[test]
fn callsign_and_grid() {
    let mut t = T::new();
    t.app.set.set_callsign(b"VA7FER");
    open(&mut t, TextFor::Callsign);
    assert_eq!(typed(&t), "VA7FER");
    open(&mut t, TextFor::GridFixed);
    t.app.text = ferrite_ui::text::Buf::from(b"FN3");
    t.tap(Key::Menu);
    assert_eq!(t.toast(), "Grid square / like FN31 or FN31PR");
    t.app.text = ferrite_ui::text::Buf::from(b"FN31");
    t.tap(Key::Menu);
    assert!(t.app.set.fixed_on);
    assert!(t.toast().starts_with("Fixed position / FN31"), "{}", t.toast());
}

/// TEXT-12: \u{25c0} puts the cursor inside the text, drawn there; a full text takes no more (# nor a letter).
#[test]
fn cursor_and_full() {
    let mut t = T::new();
    open(&mut t, TextFor::Zone(0));
    t.app.text = ferrite_ui::text::Buf::from(b"ABCDEFGHIJKLMNOP"); // 16, the most
    t.tap(Key::Hash);
    t.tap(Key::Digit(2));
    assert_eq!(typed(&t), "ABCDEFGHIJKLMNOP");
    t.tap(Key::Left);
    t.tap(Key::Left);
    assert!(matches!(t.screen(), Screen::Text(x) if x.tail == 2));
    let before = t.px(44, 75, ferrite_ui::gfx::TEXT);
    assert!(before > 0, "the cursor drawn inside");
    t.tap(Key::Right);
    assert!(matches!(t.screen(), Screen::Text(x) if x.tail == 1));
}

/// C8: renaming a channel a slot is on shows the new name on the slot too.
#[test]
fn rename_a_channel_on_a_slot() {
    let mut t = T::ready();
    let a = t.app.active;
    t.app.set_channel(a, 0, 0, &t.s);
    let n = t.app.slot(a).ch.unwrap().num;
    open(&mut t, TextFor::Channel(n));
    t.app.text = ferrite_ui::text::Buf::from(b"Renamed");
    t.tap(Key::Menu);
    assert_eq!(t.app.slot(a).ch.unwrap().name(), b"Renamed");
}
