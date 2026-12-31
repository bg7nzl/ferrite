//! PIN entry (A17; manual chapter 34, PIN-1 to PIN-3, BOOT-13, KEY-16): masked digits, attempts left, the
//! reset hint, and a 30 s wait after three misses. Uses: at power on ([`App::ask_pin`]; nothing else
//! works until it's right, hold BACK included), at unlock (hold # while locked, with "at power on and unlock"),
//! turning PIN lock off (0 9 3 1: the PIN first), and setting a PIN (0 9 3 3 Change PIN, or choosing a lock with
//! none set): the old PIN first if there is one, then the new one twice, its digits shown as typed.

use super::shared::*;
use super::{Cx, Hints, View};
use crate::chan::ChannelStore;
use crate::keys::{KeyEvent, Press};
use crate::{App, Screen};
use ferrite_core::keys::Key;
use ferrite_ui::assets::*;
use ferrite_ui::gfx::*;
use ferrite_ui::panel::Panel;
use ferrite_ui::text::Buf;
use ferrite_ui::widgets as w;
use ufmt::uwrite;

/// Misses before the wait, and the wait (PIN-3).
const TRIES: u8 = 3;
const WAIT_S: u16 = 30;
/// PIN length (0 9 3 1: 4-6 digits).
const MIN: u8 = 4;
const MAX: u8 = 6;

/// What the PIN is asked for.
const POWER_ON: u8 = 0;
const UNLOCK: u8 = 1;
/// The PIN, then PIN lock off.
const OFF: u8 = 2;
/// The old PIN, then a new one.
const CHANGE: u8 = 3;
/// The PIN, then channel-only mode off (PIN-5).
const LEAVE: u8 = 7;
/// A new PIN, then PIN lock mode `purpose - SET`.
const SET: u8 = 4;
/// The new PIN again (`purpose - AGAIN` = the mode); `first` holds the first entry.
const AGAIN: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pin {
    /// The digits typed, packed two to a byte, and how many.
    digits: [u8; 3],
    n: u8,
    /// POWER_ON, UNLOCK, OFF, CHANGE, SET + mode or AGAIN + mode.
    purpose: u8,
    /// The first entry of a new PIN, packed the same way, and its length.
    first: [u8; 3],
    first_n: u8,
}

impl Pin {
    pub fn power_on() -> Self {
        Pin { digits: [0; 3], n: 0, purpose: POWER_ON, first: [0; 3], first_n: 0 }
    }

    pub fn unlock() -> Self {
        Pin { purpose: UNLOCK, ..Pin::power_on() }
    }

    /// Setting a new PIN, then PIN lock mode `mode` (PIN_MODES).
    pub fn set(mode: u8) -> Self {
        Pin { purpose: SET + mode, ..Pin::power_on() }
    }

    /// 0 9 3 3 Change PIN: the old one first when there is one.
    pub fn change(app: &App) -> Self {
        if app.set.pin_len > 0 {
            Pin { purpose: CHANGE, ..Pin::power_on() }
        } else {
            Pin::set(app.set.pin_mode)
        }
    }

    /// Turning PIN lock off: the PIN first.
    pub fn off() -> Self {
        Pin { purpose: OFF, ..Pin::power_on() }
    }

    /// Leaving channel-only mode: the PIN first (PIN-5).
    pub fn leave() -> Self {
        Pin { purpose: LEAVE, ..Pin::power_on() }
    }

    /// A new PIN being typed (first or again): its digits show.
    fn new_pin(self) -> bool {
        self.purpose >= SET && self.purpose != LEAVE
    }

    /// Asked at power on: nothing else is usable until it's right (PIN-1).
    pub fn blocks(self) -> bool {
        self.purpose == POWER_ON
    }

    /// The line under the boxes (PIN-3): the wait after three wrong PINs, or the attempts left; amber once one
    /// was wrong.
    fn note(self, app: &App) -> (Buf<32>, bool) {
        let wait = self.waiting(app);
        let mut line = Buf::<32>::new();
        if wait > 0 {
            let _ = uwrite!(line, "Wait {} s", wait);
            return (line, true);
        }
        if !self.new_pin() {
            let left = TRIES.saturating_sub(app.set.pin_misses);
            let _ = uwrite!(line, "{} attempt{} left", left, if left == 1 { "" } else { "s" });
            return (line, left < TRIES);
        }
        (line, false)
    }

    /// What the screen shows, for the UI readback (LINK-19): the heading, how many digits are typed (never the
    /// digits), and the line under them.
    pub(crate) fn shown(self, app: &App) -> (crate::text::Txt, u8, Buf<32>) {
        let head = match self.purpose {
            AGAIN.. => txt!("New PIN again"),
            SET.. => txt!("New PIN"),
            CHANGE | OFF => txt!("Current PIN"),
            _ => txt!("Enter PIN"),
        };
        (head, self.n, self.note(app).0)
    }

    /// Seconds still to wait (PIN-3), rounded up: the wait owed, less what has run since it began counting in
    /// this power-on (not yet: all of it).
    fn waiting(self, app: &App) -> u16 {
        let owed = app.pin_owed_ms();
        if owed == 0 {
            return 0;
        }
        let gone = if app.pin_wait_at == 0 { 0 } else { (app.now().wrapping_sub(app.pin_wait_at) as i32).max(0) as u32 };
        owed.saturating_sub(gone).div_ceil(1000) as u16
    }

    fn digit(self, i: usize) -> u8 {
        self.digits[i / 2] >> (4 * (i % 2)) & 15
    }

    /// The digits typed as a number.
    fn value(self) -> u32 {
        (0..self.n as usize).fold(0, |v, i| v * 10 + self.digit(i) as u32)
    }

    fn typed(mut self, d: u8) -> Self {
        let i = self.n as usize;
        self.digits[i / 2] = self.digits[i / 2] & !(15 << (4 * (i % 2))) | d << (4 * (i % 2));
        self.n += 1;
        self
    }

    fn put(self, app: &mut App) {
        app.screen = Screen::Pin(self);
    }

    fn submit(self, app: &mut App) {
        if self.n < MIN {
            return app.show_toast(b"PIN", b"4 to 6 digits", false);
        }
        if self.purpose >= AGAIN {
            // The second entry must match the first.
            let first = Pin { digits: self.first, n: self.first_n, ..self };
            if first.value() != self.value() || self.first_n != self.n {
                Pin::set(self.purpose - AGAIN).put(app);
                return app.show_toast(b"PINs differ", b"type it again", false);
            }
            let s = &mut app.set;
            (s.pin, s.pin_len, s.pin_mode) = (self.value(), self.n, self.purpose - AGAIN);
            app.back();
            return app.show_toast(b"PIN set", b"", false);
        }
        if self.purpose >= SET && self.purpose != LEAVE {
            let again = Pin { digits: [0; 3], n: 0, purpose: self.purpose - SET + AGAIN, first: self.digits, first_n: self.n };
            return again.put(app);
        }
        if self.value() == app.set.pin && self.n == app.set.pin_len {
            app.pin_right();
            match self.purpose {
                UNLOCK => {
                    app.unlock();
                    app.back();
                    app.show_toast(b"Keys unlocked", b"", false);
                }
                OFF => {
                    app.set.pin_mode = 0;
                    app.back();
                    app.show_toast(b"PIN lock off", b"", false);
                }
                CHANGE => Pin::set(app.set.pin_mode).put(app),
                LEAVE => {
                    app.set.chan_only = false;
                    app.back();
                    app.show_toast(b"Channel-only mode", b"off", false);
                }
                _ => {
                    app.screen = Screen::Home; // PIN-1.1: go_home keeps a power-on PIN up; this one is right
                    app.go_home();
                    app.resume_tool(); // BOOT-19: the tool open at power off, after the PIN
                }
            }
            return;
        }
        app.pin_miss();
        Pin { n: 0, ..self }.put(app);
        app.show_toast(b"Wrong PIN", b"", false);
    }
}

/// PIN-2.1: at power on, the owner card (SETUP-11) under the boxes, so a found radio says whose it is: the
/// callsign, name, phone and e-mail that are set. Nothing when the card is empty (the callsign alone isn't a card).
#[inline(never)]
fn owner_lines(app: &App, lcd: &mut impl Panel) {
    let s = &app.set;
    lcd.fill(0, 184, 240, w::HINT_Y - 184, BG);
    if s.owner.iter().all(|t| t.is_empty()) {
        return;
    }
    lcd.fill(10, 186, 220, 1, LINE);
    lcd.text4_aligned(120, 206, Align::Center, b"IF FOUND, PLEASE CONTACT", &UI_12, SUB, BG);
    // PIN-2.1: the name first and larger (what a finder reads), then the callsign, phone and e-mail.
    let mut y = 228;
    for (k, line) in [s.owner[0].as_bytes(), s.callsign.as_bytes(), s.owner[1].as_bytes(), s.owner[2].as_bytes()].into_iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        let (f, step) = if k == 0 { (&UI_15B, 21) } else { (&UI_12B, 17) };
        lcd.text4_aligned(120, y, Align::Center, w::fit(line, f, 220), f, TEXT, BG);
        y += step;
    }
}

/// A PIN typed over Bluetooth (LINK-31): right, wrong (counted toward the radio's wait), or the wait's seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemotePin {
    Ok,
    Wrong,
    Wait(u16),
}

impl App {
    /// LINK-30: a PIN lock is on, so a Bluetooth session must give the radio's PIN before anything else.
    pub fn pin_required(&self) -> bool {
        self.set.pin_mode != 0 && self.set.pin_len > 0
    }

    /// LINK-31: the radio's PIN as typed over Bluetooth (ASCII digits). Same PIN, same counter and the same 30 s
    /// wait as on the radio (PIN-3); a wrong one and the wait show on the radio's screen too.
    pub fn remote_pin(&mut self, digits: &[u8]) -> RemotePin {
        let wait = Pin::power_on().waiting(self);
        if wait > 0 {
            return RemotePin::Wait(wait);
        }
        let ok = digits.len() == self.set.pin_len as usize
            && digits.iter().all(u8::is_ascii_digit)
            && digits.iter().fold(0u32, |v, &d| v * 10 + (d - b'0') as u32) == self.set.pin;
        if ok {
            self.pin_right();
            return RemotePin::Ok;
        }
        if self.pin_miss() {
            self.show_toast(b"PIN locked 30 s", b"Bluetooth", false);
        } else {
            self.show_toast(b"Wrong PIN", b"Bluetooth", false);
        }
        RemotePin::Wrong
    }

    /// PIN-3: one more miss; the third starts the wait (true then). Both kept with the settings, so a power cycle
    /// doesn't undo them (decision 498).
    fn pin_miss(&mut self) -> bool {
        let s = &mut self.set;
        s.pin_misses = s.pin_misses.saturating_add(1);
        if s.pin_misses >= TRIES {
            s.pin_misses = 0;
            s.pin_wait = WAIT_S;
            self.pin_wait_at = self.now().max(1);
            return true;
        }
        false
    }

    /// PIN-3: the right PIN clears the count and any wait.
    fn pin_right(&mut self) {
        (self.set.pin_misses, self.set.pin_wait, self.pin_wait_at) = (0, 0, 0);
    }

    /// PIN-3: the wait owed in ms, never more than the rule's 30 s (an older record held an end time in seconds of
    /// uptime: the 0.9.9 to-do's "~800 s lockout").
    fn pin_owed_ms(&self) -> u32 {
        self.set.pin_wait.min(WAIT_S) as u32 * 1000
    }

    /// PIN-3: a wait owed starts counting at this power-on's first tick, and is cleared once it has run (one
    /// settings write, not one a second); the clock wrapping round never brings it back.
    pub(crate) fn pin_wait_tick(&mut self) {
        let owed = self.pin_owed_ms();
        if owed == 0 {
            self.pin_wait_at = 0;
        } else if self.pin_wait_at == 0 {
            self.pin_wait_at = self.now().max(1);
        } else if self.now().wrapping_sub(self.pin_wait_at) as i32 >= owed as i32 {
            (self.set.pin_wait, self.pin_wait_at) = (0, 0);
        }
    }
}

impl App {
    /// 0 9 3 2 on (PIN-5): slots with a channel go to it; V/M, MENU 0 and editing are refused until hold #.
    pub(crate) fn set_chan_only(&mut self) {
        self.set.chan_only = true;
        for s in 0..crate::SLOTS {
            let sl = &mut self.slots[s];
            if sl.vfo_mode && sl.ch.is_some() {
                sl.vfo_mode = false;
                self.send_slot(s as u8);
            }
        }
        self.go_home();
        self.show_toast(b"Channel-only", b"hold # to leave", false);
    }

    /// PIN-5: hold # leaves channel-only mode (the PIN first when one is set); it isn't the key lock there.
    pub(crate) fn leave_chan_only(&mut self) {
        if self.set.pin_len > 0 {
            self.open(super::nav::Dest::Pin);
            self.screen = Screen::Pin(Pin::leave());
        } else {
            self.set.chan_only = false;
            self.show_toast(b"Channel-only mode", b"off", false);
        }
    }

    /// PIN-5: in channel-only mode this is refused, with a toast. True when refused.
    pub(crate) fn chan_only_refuse(&mut self) -> bool {
        if self.set.chan_only {
            self.show_toast(b"Channel-only", b"hold # to leave", false);
        }
        self.set.chan_only
    }
}

impl View for Pin {
    /// KEY-19: ◀ deletes a digit.
    fn own_arrows(self) -> bool {
        true
    }

    fn own_hold_menu(self) -> bool {
        true
    }

    fn name(self) -> &'static str {
        "PIN entry"
    }

    fn title(self, _: &App, b: &mut Buf<10>) {
        b.set(b"PIN");
    }

    /// At power on and at unlock every key is the PIN's (PIN-1; the keys are locked otherwise, KEY-16).
    fn modal(self) -> bool {
        self.purpose <= UNLOCK
    }

    fn key(self, app: &mut App, e: KeyEvent, _: &impl ChannelStore) {
        if e.press != Press::Short {
            return;
        }
        let wait = self.waiting(app);
        match e.key {
            Key::Digit(d) if wait == 0 && self.n < MAX => self.typed(d).put(app),
            Key::Left => Pin { n: self.n.saturating_sub(1), ..self }.put(app),
            Key::Menu if wait == 0 => self.submit(app),
            Key::Exit if self.blocks() => Pin { n: self.n.saturating_sub(1), ..self }.put(app),
            Key::Exit => app.back(),
            _ => {}
        }
    }

    fn ptt(self, app: &mut App, down: bool) {
        // At power on PTT waits for the PIN too (PIN-1); otherwise PTT works as the lock allows (KEY-14).
        if down && !self.blocks() {
            super::nav::transmit(app);
        }
    }

    fn render(self, app: &mut App, lcd: &mut impl Panel, _: &Cx<impl ChannelStore>) {
        let set = self.new_pin();
        let (head, t): (crate::text::Txt, crate::text::Txt) = match self.purpose {
            AGAIN.. => (txt!("New PIN again"), txt!("The same digits once more.")),
            SET.. => (txt!("New PIN"), txt!("4 to 6 digits.")),
            CHANGE | OFF => (txt!("Current PIN"), txt!("The PIN set on this radio.")),
            _ => (txt!("Enter PIN"), txt!("This radio has a PIN.")),
        };
        if app.dirty(R_TOP, Mix::new().n(head.0 as u32).n(t.0 as u32).get()) {
            let head = crate::text::load(head);
            let t = crate::text::load(t);
            w::field(lcd, 10, 220, 40, 66, 60, head.or(b"PIN"), const { &w::st(&UI_15B, TEXT, BG, Align::Center) });
            w::field(lcd, 10, 220, 70, 88, 84, t.as_bytes(), const { &w::st(&UI_12, SUB, BG, Align::Center) });
        }
        // Six boxes: a dot per digit typed (PIN-2), the digit itself when setting.
        let n = self.n;
        if app.dirty(R_ROW, Mix::new().h(&n).h(&self.value()).h(&set).get()) {
            let mut digits = [0u8; 6];
            for (i, d) in digits.iter_mut().enumerate().take(n as usize) {
                *d = b'0' + self.digit(i);
            }
            for i in 0..MAX as i32 {
                let (bx, filled) = (36 + 29 * i, i < n as i32);
                ferrite_ui::canvas::banded(lcd, bx, 110, 24, 32, BG, |lcd| {
                    lcd.frame_r(bx, 110, 24, 32, 2, if i == n as i32 { BLUE } else { LINE });
                    if filled && set {
                        lcd.text4_aligned(bx + 12, 132, Align::Center, &digits[i as usize..i as usize + 1], &UI_15B, TEXT, BG);
                    } else if filled {
                        lcd.fill_r(bx + 8, 122, 8, 8, 4, TEXT);
                    }
                });
            }
        }
        let (line, amber) = self.note(app);
        let c = if amber { AMBER } else { SUB };
        if app.dirty(R_NOTE, Mix::new().h(&line).h(&c).get()) {
            w::field(lcd, 10, 220, 156, 174, 170, line.as_bytes(), &w::st(&UI_12, c, BG, Align::Center));
        }
        // No "forgot it" hint on the screen (Alex, Oct 15, 2026): the way out (hold MENU at power on, PIN-6) is in the
        // manual only.
        if self.blocks() && app.dirty(R_HELP, Mix::new().h(&app.set.owner).h(&app.set.callsign).get()) {
            owner_lines(app, lcd);
        }
    }

    fn hints(self, _: &App) -> Hints {
        let ok = match self.purpose {
            AGAIN.. => "Save",
            SET.. | CHANGE => "Next",
            OFF => "Turn off",
            _ => "Unlock",
        };
        if self.blocks() {
            Hints::new(&[("0-9", "Type"), ("OK", ok), ("BACK", "Delete")])
        } else {
            Hints::new(&[("0-9", "Type"), ("OK", ok), ("BACK", "Cancel")])
        }
    }
}
