//! The settings groups (chapter 11 and appendix A): rows that show their state (the power-on text, the log's
//! new count), OK on the power-on text, the calibration's names, Dry TX from the link.

use super::*;
use crate::screens::groups::{self, Group};
use ferrite_core::msg::CalState;
use ferrite_ui::text::Buf;

fn row(t: &T, path: &[u8]) -> String {
    let mut b = Buf::<24>::new();
    groups::wired(&t.app, &t.dev, path, &mut b);
    String::from_utf8_lossy(b.as_bytes()).into_owned()
}

/// BOOT-9: the power-on message row shows its text when Text is chosen; OK on it edits the text.
#[test]
fn power_on_text() {
    let mut t = T::new();
    t.app.set.pon = 2;
    t.app.set.pon_text = crate::settings::Text::EMPTY;
    for &c in b"HELLO" {
        t.app.set.pon_text.push(c);
    }
    assert_eq!(row(&t, &[7, 3, 2]), "HELLO");
    t.open(Dest::Sub(7, 3));
    t.tap(Key::Digit(2));
    t.tap(Key::Menu);
    assert!(matches!(t.screen(), Screen::Text(x) if x.to == crate::screens::text::TextFor::PowerOn), "{}", t.name());
    assert_eq!(t.app.text.as_bytes(), b"HELLO");
}

/// INBOX-6: the log's row shows its new count.
#[test]
fn rows_with_state() {
    let mut t = T::new();
    t.app.log_unread = 3;
    t.open(Dest::Sub(9, 9));
    t.shows("3 new");
    assert_eq!(Screen::Group(Group { g: 9, sub: 9, row: 4 }).mockup(), None, "a third-level list has none");
}

/// CAL-5, CAL-6: the calibration state's names.
#[test]
fn calibration_names() {
    for (c, want) in [
        (CalState::Unknown, "Not checked"),
        (CalState::Ok, "Valid"),
        (CalState::Blank, "Blank: TX locked"),
        (CalState::Invalid, "Invalid: TX locked"),
        (CalState::CrcMismatch, "Changed: TX locked"),
    ] {
        assert_eq!(groups::cal_text(c), want);
    }
}

/// TX-48: Dry TX changes from the radio's own keys only, never the link's remote keys.
#[test]
fn dry_tx_not_from_the_link() {
    let mut t = T::ready();
    t.app.remote_in = true;
    assert!(!groups::change(&mut t.app, &[8, 8, 5], 1));
    assert!(!t.app.dry_tx());
    t.app.remote_in = false;
    assert!(groups::change(&mut t.app, &[8, 8, 5], 1));
    assert!(t.app.dry_tx());
}

/// MENU-14, TX-48: 8 8 5's two greyed reasons fit: on the help line with the row picked, in the toast a turn
/// shows, and as its value with another row picked.
#[test]
fn dry_tx_reasons_fit() {
    for (built, remote, why) in [(false, false, "not in this build"), (true, true, "on the radio only")] {
        let mut t = T::ready();
        t.dev.tx_built = built; // the app's copy follows the device's each tick
        t.app.radio.tx_built = built;
        t.app.remote_in = remote;
        t.app.screen = Screen::Group(Group { g: 8, sub: 8, row: 4 });
        t.draw();
        t.shows(why);
        t.knob(1);
        assert!(t.toast().ends_with(why), "{}", t.toast());
        t.draw();
        t.app.screen = Screen::Group(Group { g: 8, sub: 8, row: 0 }); // another row picked: the reason as 5's value
        t.draw();
        t.shows(why);
    }
}
