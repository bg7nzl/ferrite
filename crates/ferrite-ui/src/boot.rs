//! The boot screen: logo, wordmark, version and callsign, nothing else while the start-up is quick (BOOT-9,
//! decision 215: no progress bar, no "Self-test n of m"); a step that takes long gets one line naming it ([`BootInfo::note`]).
//! A failed check shows on the same screen, in red, naming the check; the radio then waits for a key (BOOT-10).
//! With the boot screen set to the owner card (MENU 0 7 3 3, SETUP-11), the card fills the screen instead and
//! the wordmark, version and self-test shrink to its bottom line (BootC mock-up, less its small logo); a failed
//! check still shows the logo screen, as the failure matters more.
//!
//! BOOT-18 (decision 321): the logo screen animates for its first [`ANIM_MS`]: the crystal plays through its
//! frames, then the wordmark flashes with a glow that settles. [`draw_at`] draws the screen as the animation has it `t` ms
//! in, [`frame`] only the logo and the wordmark (the version, the line and the status are never redrawn by it);
//! from [`ANIM_MS`] on both are the still screen's pixels. The owner card doesn't animate.
use crate::assets::*;
use crate::bootanim::{self, Name};
use crate::gfx::{blend, rgb565, text4_ink, text4_width, Align, Gfx, BG, BLUE, LINE, RED, SUB, TEXT};
use crate::panel::Panel;
use crate::theme::{ink_on, map, map_bg};
use crate::text::Buf;
use crate::v;
use crate::widgets::{fit, hint_bar};

#[derive(Clone, Copy, PartialEq)]
pub enum State {
    Pending,
    Ok,
    Off,
    Fail,
}

#[derive(Clone, Copy)]
pub struct Check {
    pub label: &'static str,
    pub value: &'static str,
    pub state: State,
}

/// The owner card's lines (SETUP-11): user data, any bytes. Characters the fonts lack draw as '?', and a line
/// too long for the screen is cut.
#[derive(Clone, Copy, Default)]
pub struct Owner<'a> {
    pub name: &'a [u8],
    pub phone: &'a [u8],
    pub email: &'a [u8],
}

pub struct BootInfo<'a> {
    pub version: &'a str,
    /// The owner's callsign, on the owner card; None until one is set.
    pub callsign: Option<&'a [u8]>,
    /// The logo screen's line under the version: Power-on message (0 7 3 2) gives the callsign, a text or None.
    pub line: Option<&'a [u8]>,
    /// The owner card, when the boot screen is set to it (MENU 0 7 3 3); None: the logo.
    pub owner: Option<Owner<'a>>,
    pub checks: &'a [Check],
    /// A slow step's line ("Checking GPS…", "Installing SSB patch"); None: the status line stays empty.
    pub note: Option<&'a [u8]>,
}

/// The text column's width, 12 px margins.
const COL: i32 = 216;

/// The callsign in capitals (SETUP-12), at most 16 characters.
fn upper(call: &[u8], out: &mut [u8; 16]) -> usize {
    let n = call.len().min(out.len());
    for (d, s) in out.iter_mut().zip(call) {
        *d = s.to_ascii_uppercase();
    }
    n
}

/// Full screen.
pub fn draw(lcd: &mut dyn Panel, b: &BootInfo) {
    paint(lcd, b, true)
}

/// Only what the self-test changes: the bar and the status line (the logo, wordmark and card stay). Redrawing the
/// whole screen per check flashed the logo on the radio (Oct 12, 2026). Call after [`draw`], with the same
/// owner/failed layout (a failure switches from the card to the logo screen: [`draw`] again then).
pub fn update(lcd: &mut dyn Panel, b: &BootInfo) {
    paint(lcd, b, false)
}

/// Whether `b` shows the owner card (the logo screen otherwise): a change needs [`draw`].
pub fn shows_card(b: &BootInfo) -> bool {
    b.owner.is_some() && !b.checks.iter().any(|c| c.state == State::Fail)
}

/// BOOT-18: [`draw`] with the crystal and the wordmark as the animation has them `t` ms in (the wordmark waits).
pub fn draw_at(lcd: &mut dyn Panel, b: &BootInfo, t: u32) {
    paint_at(lcd, b, true, Some(t))
}

/// BOOT-18: one frame of the animation, `t` ms in: only the logo's square and the wordmark's line (every pixel of
/// them once, no blank between). Nothing on the owner card. From [`ANIM_MS`] on, the still screen's pixels.
pub fn frame(lcd: &mut dyn Panel, b: &BootInfo, t: u32) {
    if !shows_card(b) {
        anim(lcd, t)
    }
}

/// BOOT-9: the logo screen shows at least this long, ms.
pub const LOGO_MS: u32 = 1500;
/// BOOT-9 (decision 531, #268): the owner card shows at least this long, ms (any key skips it), long enough for a
/// finder to read it.
pub const CARD_MS: u32 = 8000;
/// BOOT-9: a check still pending this long, ms, counts as failed.
pub const CHECKS_MS: u32 = 5000;

/// BOOT-9: whether the boot screen ends `t` ms in: every check reported (`done`), the screen's least time gone or
/// a key pressed on the owner card (`skip`), the animation over; or a check still pending at [`CHECKS_MS`]. The
/// owner card's longer time holds only the screen: the checks still fail at [`CHECKS_MS`].
pub fn ends(t: u32, card: bool, done: bool, skip: bool, animating: bool) -> bool {
    let least = if card { CARD_MS } else { LOGO_MS };
    (done && (t >= least || skip) && !animating) || (!done && t >= CHECKS_MS) || t >= least.max(CHECKS_MS)
}

/// BOOT-18: the animation's length, ms. The crystal's frames are spread across this, the wordmark flashes at
/// [`FLASH_AT`], and the glow has settled by here: the screen is the still one. The logo already shows for
/// [`LOGO_MS`], so the animation does not make a boot longer.
pub const ANIM_MS: u32 = 1300;
/// The wordmark appears, ms (where the old winding charge ended). The crystal plays the whole time; the name waits.
pub const FLASH_AT: u32 = 100 + 14 * 25 + 180;
/// The flash's strength (0-255) every 10 ms from [`FLASH_AT`]: a 60 ms rise, then the preview's decay
/// (e^(-t/260 ms)) scaled to reach 0 at [`ANIM_MS`] so the last frame is the still one. Read once a frame: a
/// `const`, in the slow flash.
const FLASH: [u8; 68] = [
    0, 42, 85, 128, 170, 207, 198, 190, 182, 174, 167, 160, 153, 146, 140, 134, 128, 123, 117, 112, 107, 102, 97, 93,
    89, 85, 81, 77, 73, 69, 66, 63, 60, 57, 54, 51, 48, 46, 43, 41, 38, 36, 34, 32, 30, 28, 26, 24, 23, 21, 19, 18,
    16, 15, 14, 12, 11, 10, 9, 8, 6, 5, 4, 3, 3, 2, 1, 0,
];
/// The wordmark's line box: its top and bottom rows (the version's box starts at 196).
const NAME_Y: (i32, i32) = (188 - 40, 188 - 40 + 48);
/// How far the wordmark's glow reaches past its core box, px; the core box is the ink's, less this much each side
/// and between these rows.
const NAME_REACH: i32 = 15;
const NAME_IN: i32 = 10;
const NAME_CORE_Y: (i32, i32) = (168, 180);
/// The wordmark halo's strongest level (of 15) at the flash's peak.
const NAME_HALO: u32 = 6;

/// x/den eased out (cubic) as 0-256; x past den is 256.
fn ease(x: u32, den: u32) -> u32 {
    let k = 256 - x.min(den) * 256 / den;
    256 - k * k * k / 65536
}

/// 0-256 as a blend level 0-15.
fn level(a: u32) -> u8 {
    ((a * 15 + 128) >> 8).min(15) as u8
}

/// The flash's strength `t` ms in (0-255).
fn flash(t: u32) -> u32 {
    if t < FLASH_AT {
        return 0;
    }
    FLASH.get(((t - FLASH_AT) / 10) as usize).map_or(0, |&f| f as u32)
}

/// The crystal's three indices in the current theme: ground, bright, dim. Night red has no blue and no grey, so
/// its two inks are two reds; every other theme uses the accent and the secondary text.
fn crystal_ink() -> [u16; 3] {
    let bg = map_bg(BG);
    if crate::theme::get() == crate::theme::NIGHT_RED {
        [bg, rgb565(0xE6, 0, 0), rgb565(0xB4, 0, 0)]
    } else {
        [bg, map(BLUE), map(SUB)]
    }
}

/// Which crystal frame `t` ms shows. The frames are spread across [`ANIM_MS`]; the last one is the still crystal.
fn crystal_frame(t: u32) -> u16 {
    let n = crate::logo::frames();
    if n <= 1 {
        return 0;
    }
    let t = t.min(ANIM_MS);
    if t >= ANIM_MS { n - 1 } else { (t * n as u32 / ANIM_MS) as u16 }
}

/// One frame: the crystal and the wordmark as they are `t` ms in. Worked out here once a frame; the pixels are
/// `bootanim`'s.
#[inline(never)]
fn anim(lcd: &mut dyn Panel, t: u32) {
    let t = t.min(ANIM_MS);
    let ink = crystal_ink();
    let bg = ink[0];
    let hi = ink_on(map(TEXT), bg);
    let f = flash(t);
    let flashed = t >= FLASH_AT;
    let mut halo = [0u16; 16];
    for (a, c) in halo.iter_mut().enumerate() {
        *c = blend(bg, ink[1], a as u8);
    }
    if crate::logo::present() {
        // UPD-23: no logo part, the wordmark alone
        bootanim::crystal(lcd, 64, 28, crystal_frame(t), &ink);
    }
    if !flashed {
        return; // the wordmark's line stays as drawn: empty
    }
    // The wordmark in 90 ms from the flash, as the still screen places it (text4_aligned, centred on its ink).
    let s = b"CEMENTITE";
    let w = text4_width(s, &WORD_40);
    let (l, r) = text4_ink(s, &WORD_40).unwrap_or((0, w));
    let x = 120 - (l + r) / 2;
    let core = (x + l + NAME_IN, x + r - NAME_IN, NAME_CORE_Y.0, NAME_CORE_Y.1);
    let area = (x.min(x + l - NAME_REACH), (x + w).max(x + r + NAME_REACH), NAME_Y.0, NAME_Y.1);
    let peak = ((NAME_HALO * f + 127) / 255) as u8;
    let name = Name { bg, fg: hi, alpha: level(ease(t - FLASH_AT, 90)), halo, peak, core, reach: NAME_REACH };
    bootanim::name(lcd, s, &WORD_40, x, 188, area, &name);
}

/// The still crystal (the animation's last frame), when the logo part is there (UPD-23); the wordmark alone otherwise.
#[inline(never)]
fn still_logo(lcd: &mut dyn Panel) {
    if crate::logo::present() {
        bootanim::crystal(lcd, 64, 28, crystal_frame(ANIM_MS), &crystal_ink());
    }
}

fn paint(lcd: &mut dyn Panel, b: &BootInfo, full: bool) {
    paint_at(lcd, b, full, None)
}

fn paint_at(lcd: &mut dyn Panel, b: &BootInfo, full: bool, t: Option<u32>) {
    let n = b.checks.len() as i32;
    let done = b.checks.iter().filter(|c| c.state != State::Pending).count() as i32;
    let failed = b.checks.iter().find(|c| c.state == State::Fail);
    if let (Some(o), None) = (b.owner, failed) {
        return card(lcd, b, &o, done, n, full);
    }
    if full {
        lcd.fill(0, 0, 240, 320, BG);
        if let Some(t) = t {
            anim(lcd, t);
        } else {
            still_logo(lcd);
            lcd.text4_aligned(120, 188, Align::Center, b"CEMENTITE", &WORD_40, TEXT, BG);
        }
        lcd.text4_aligned(120, 209, Align::Center, b.version.as_bytes(), &UI_12, SUB, BG);
        if let Some(l) = b.line {
            lcd.text4_aligned(120, 243, Align::Center, fit(l, &UI_15B, COL), &UI_15B, TEXT, BG);
        }
    }
    let _ = (done, n);
    let mut line = Buf::<31>::new();
    let (text, col): (&[u8], u16) = if let Some(c) = failed {
        (v!(line, "{}: {}", c.label, if c.value.is_empty() { "failed" } else { c.value }), RED)
    } else {
        (b.note.unwrap_or(b""), SUB)
    };
    // Each line paints its own full width (no blank first).
    crate::widgets::field_dyn(lcd, 0, 240, 276, 298, 290, text, &crate::widgets::st(&UI_12, col, BG, Align::Center));
    // BOOT-9.1: the foot says # is help (HOME-10), unless a failed check needs its "any key"
    let more: &[u8] = if failed.is_some() { b"Any key: continue" } else { b"Press # for help" };
    crate::widgets::field_dyn(lcd, 0, 240, 298, 320, 308, more, const { &crate::widgets::st(&UI_12, SUB, BG, Align::Center) });
}

/// The owner card (D13, BootC mock-up): who owns the radio and how to reach them, with the logo, version and
/// self-test in one line at the bottom. Any key skips it (the firmware's UI task).
fn card(lcd: &mut dyn Panel, b: &BootInfo, o: &Owner, done: i32, n: i32, full: bool) {
    if full {
        card_static(lcd, b, o);
    }
    // The bottom line: wordmark and version, the self-test on the right (the version gives way); the bar.
    let x = 12 + crate::gfx::text4_width(b"CEMENTITE", &UI_12B);
    // A slow step's note on the right (the version gives way); nothing while the start-up is quick (decision 215).
    let _ = (done, n);
    let status: &[u8] = b.note.unwrap_or(b"");
    let right = 228 - crate::gfx::text4_width(status, &UI_12);
    crate::widgets::field_dyn(lcd, x + 6, 222 - x, 265, 281, 277, fit(b.version.as_bytes(), &UI_12, right - x - 8), const { &crate::widgets::st(&UI_12, SUB, BG, Align::Left) });
    crate::widgets::field_dyn(lcd, right, 228 - right, 265, 281, 277, status, const { &crate::widgets::st(&UI_12, SUB, BG, Align::Left) });
}

/// The card's fixed part: drawn once.
fn card_static(lcd: &mut dyn Panel, b: &BootInfo, o: &Owner) {
    lcd.fill(0, 0, 240, 320, BG);
    lcd.text4(12, 32, b"THIS RADIO BELONGS TO", &UI_12, SUB, BG);
    if let Some(call) = b.callsign {
        let mut up = [0u8; 16];
        let k = upper(call, &mut up);
        lcd.text4(12, 66, fit(&up[..k], &NAME_26, COL), &NAME_26, TEXT, BG); // 13 characters fit (decision 220)
    }
    lcd.text4(12, 93, fit(o.name, &UI_12B, COL), &UI_12B, TEXT, BG);
    if !o.phone.is_empty() || !o.email.is_empty() {
        lcd.fill(12, 113, COL, 1, LINE);
        lcd.text4(12, 137, b"IF FOUND, PLEASE CONTACT", &UI_12, SUB, BG);
        let mut y = 155;
        for line in [o.phone, o.email].into_iter().filter(|l| !l.is_empty()) {
            lcd.text4(12, y, fit(line, &UI_12B, COL), &UI_12B, TEXT, BG);
            y += 17;
        }
    }
    lcd.text4(12, 277, b"CEMENTITE", &UI_12B, TEXT, BG);
    hint_bar(lcd, &[("Any key", "skip"), ("", "Set in Console")]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fb::FrameBuffer;

    fn count(fb: &FrameBuffer, y0: i32, y1: i32, c: u16) -> usize {
        (y0..y1).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) == c).count()
    }

    fn info<'a>(owner: Option<Owner<'a>>, checks: &'a [Check]) -> BootInfo<'a> {
        BootInfo { version: "v0.9.0", callsign: Some(b"va7fer"), line: Some(b"Hello"), owner, checks, note: None }
    }

    /// BOOT-9 (decision 531, #268): the owner card shows at least 8 s, any key skips it; the logo at least 1.5 s;
    /// a check still pending at 5 s ends the boot screen (it counts as failed) even while the card shows.
    #[test]
    fn the_owner_card_shows_8_s_unless_a_key_skips_it() {
        assert_eq!(CARD_MS, 8000);
        // The card, every check done: held until 8 s, or ended by a key.
        assert!(!ends(7999, true, true, false, false));
        assert!(ends(8000, true, true, false, false));
        assert!(ends(600, true, true, true, false));
        // The logo: 1.5 s, not before the animation ends.
        assert!(!ends(1499, false, true, false, false));
        assert!(ends(1500, false, true, false, false));
        assert!(!ends(1500, false, true, false, true));
        // A check still pending: 5 s, card or not; the card's time doesn't delay the failure.
        assert!(!ends(4999, true, false, false, false));
        assert!(ends(5000, true, false, false, false));
        assert!(ends(5000, false, false, false, true));
    }

    /// BOOT-10: a failed check names itself in red ("failed" when it has no value of its own) with "Any key:
    /// continue" under it, on the logo screen even when the owner card is set.
    #[test]
    fn a_failed_check_shows_in_red_on_the_logo_screen() {
        let owner = Owner { name: b"Alex", phone: b"", email: b"" };
        let bad = [Check { label: "Flash", value: "", state: State::Fail }];
        let b = info(Some(owner), &bad);
        assert!(!shows_card(&b));
        let mut fb = FrameBuffer::new();
        draw(&mut fb, &b);
        assert!(count(&fb, 276, 298, RED) > 50, "the check's line in red");
        assert!((298..320).flat_map(|y| (0..240).map(move |x| (x, y))).any(|(x, y)| fb.at(x, y) != BG), "any key: continue");
        let logo = (28..140).flat_map(|y| (64..176).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != BG).count();
        assert!(logo > 100, "the logo");
    }

    /// BOOT-9.1: with every check fine, the logo screen's foot says "Press # for help" (a line of text there).
    #[test]
    fn the_foot_says_hash_is_help() {
        let ok = [Check { label: "Flash", value: "", state: State::Ok }];
        let mut fb = FrameBuffer::new();
        draw(&mut fb, &info(None, &ok));
        let lit = (298..320).flat_map(|y| (0..240).map(move |x| (x, y))).filter(|&(x, y)| fb.at(x, y) != BG).count();
        assert!(lit > 100, "the help line: {lit} pixels");
    }

    /// SETUP-11: the owner card with only a name has no contact block (no rule, no "If found"); with a phone or an
    /// email it has. The callsign shows in capitals.
    #[test]
    fn the_owner_card_shows_contact_lines_only_when_set() {
        let mut fb = FrameBuffer::new();
        let ok = [Check { label: "Flash", value: "", state: State::Ok }];
        let b = info(Some(Owner { name: b"Alex", phone: b"", email: b"" }), &ok);
        assert!(shows_card(&b));
        draw(&mut fb, &b);
        assert_eq!(count(&fb, 113, 114, LINE), 0);
        assert_eq!(count(&fb, 130, 190, TEXT) + count(&fb, 130, 190, SUB), 0, "no contact block");
        draw(&mut fb, &info(Some(Owner { name: b"Alex", phone: b"", email: b"a@example.ca" }), &ok));
        assert_eq!(count(&fb, 113, 114, LINE), COL as usize, "the rule over the contact block");
        assert!(count(&fb, 150, 170, TEXT) > 50, "the email on the first contact line");
        let mut up = [0u8; 16];
        let n = upper(b"va7fer-9", &mut up);
        assert_eq!(&up[..n], b"VA7FER-9");
    }

    fn shot(fb: &FrameBuffer, y0: i32, y1: i32) -> std::vec::Vec<u16> {
        fb.px[(y0 * 240) as usize..(y1 * 240) as usize].to_vec()
    }

    /// BOOT-18.1: from [`ANIM_MS`] on, the animated screen is the still one, pixel for pixel, in every theme: the
    /// boot screen after the animation is unchanged. A frame writes only the logo's square and the wordmark's
    /// line, never the version under them.
    #[test]
    fn the_animation_ends_on_the_still_screen() {
        for theme in [crate::theme::DARK, crate::theme::DAYLIGHT, crate::theme::NIGHT_RED, crate::theme::CYBERPUNK, crate::theme::COLOR] {
            crate::theme::set(theme);
            let b = info(None, &[]);
            let (mut still, mut anim) = (FrameBuffer::new(), FrameBuffer::new());
            draw(&mut still, &b);
            draw_at(&mut anim, &b, ANIM_MS);
            assert!(still.px == anim.px, "theme {theme}: draw_at(ANIM_MS) is the still screen");
            let mut f = FrameBuffer::new();
            draw_at(&mut f, &b, 0);
            for t in (0..=ANIM_MS + 40).step_by(33) {
                frame(&mut f, &b, t);
            }
            frame(&mut f, &b, ANIM_MS);
            assert!(still.px == f.px, "theme {theme}: frames end on the still screen");
            let before = f.writes.clone();
            frame(&mut f, &b, 700);
            for y in 0..320 {
                for x in 0..240 {
                    let i = (y * 240 + x) as usize;
                    let ours = (64..176).contains(&x) && (28..140).contains(&y) || (NAME_Y.0..NAME_Y.1).contains(&y);
                    assert!(ours || f.writes[i] == before[i], "theme {theme}: ({x}, {y}) written by a frame");
                }
            }
        }
        crate::theme::set(crate::theme::DARK);
    }

    fn square(fb: &FrameBuffer) -> std::vec::Vec<u16> {
        (28..140).flat_map(|y| (64..176).map(move |x| fb.at(x, y))).collect()
    }

    /// BOOT-18.1: the version (and the line and status under it) are on the screen from the first frame and never
    /// animated. The wordmark waits for the flash. The crystal may already be in its first frame.
    #[test]
    fn the_version_is_there_from_the_first_frame() {
        let b = info(None, &[]);
        let (mut still, mut first) = (FrameBuffer::new(), FrameBuffer::new());
        draw(&mut still, &b);
        draw_at(&mut first, &b, 0);
        assert!(shot(&still, NAME_Y.1, 320) == shot(&first, NAME_Y.1, 320), "below the wordmark: as the still screen");
        assert!(shot(&first, NAME_Y.0, NAME_Y.1).iter().all(|&c| c == BG), "no wordmark yet");
    }

    /// BOOT-18.1: the crystal changes across the animation and its corners stay the ground. The wordmark stays
    /// blank until the flash.
    #[test]
    fn the_crystal_plays_and_the_name_waits() {
        let b = info(None, &[]);
        let (mut early, mut mid) = (FrameBuffer::new(), FrameBuffer::new());
        draw_at(&mut early, &b, 0);
        draw_at(&mut mid, &b, ANIM_MS / 2);
        for &(x, y) in &[(64, 28), (175, 28), (64, 139), (175, 139)] {
            assert_eq!(early.at(x, y), BG, "({x}, {y})");
            assert_eq!(mid.at(x, y), BG, "({x}, {y})");
        }
        assert!(square(&early) != square(&mid), "the crystal changes");
        let ink = square(&mid).iter().filter(|&&c| c != BG).count();
        assert!(ink > 100, "the crystal at mid: {ink}");
        draw_at(&mut early, &b, FLASH_AT - 1);
        assert!(shot(&early, NAME_Y.0, NAME_Y.1).iter().all(|&c| c == BG), "no wordmark before the flash");
    }

    /// BOOT-18.1: at the flash the wordmark lights, with a glow under it that has faded out by the version's line.
    /// The crystal's corners stay the ground.
    #[test]
    fn the_flash_lights_the_name() {
        let b = info(None, &[]);
        let (mut still, mut fb) = (FrameBuffer::new(), FrameBuffer::new());
        draw(&mut still, &b);
        draw_at(&mut fb, &b, FLASH_AT + 60);
        let red = |f: &FrameBuffer, y0: i32, y1: i32| -> u32 {
            (y0..y1).flat_map(|y| (0..240).map(move |x| (x, y))).map(|(x, y)| (f.at(x, y) >> 11) as u32).sum()
        };
        assert!(red(&fb, NAME_Y.0, NAME_Y.1) * 2 > red(&still, NAME_Y.0, NAME_Y.1), "the wordmark there");
        assert_ne!(fb.at(120, NAME_Y.1 - 8), BG, "a glow under the wordmark");
        assert_eq!(fb.at(120, NAME_Y.1 - 1), BG, "faded out by the version's line");
        assert_eq!(fb.at(64, 28), BG, "no square");
        assert!(square(&fb).iter().any(|&c| c != BG), "the crystal");
    }

    /// BOOT-18.4: the owner card isn't animated: a frame draws nothing on it.
    #[test]
    fn the_owner_card_stays_still() {
        let b = info(Some(Owner { name: b"Alex", phone: b"", email: b"" }), &[]);
        let mut fb = FrameBuffer::new();
        draw(&mut fb, &b);
        let before = fb.writes.clone();
        frame(&mut fb, &b, 700);
        assert!(fb.writes == before);
    }

    /// BOOT-9: an update repaints only the status line (the logo stays as drawn: redrawing it flashed on the radio).
    #[test]
    fn an_update_leaves_the_logo_alone() {
        let mut fb = FrameBuffer::new();
        let pending = [Check { label: "GPS", value: "", state: State::Pending }];
        let b = BootInfo { note: Some(b"Checking GPS"), ..info(None, &pending) };
        draw(&mut fb, &b);
        let before = fb.writes.clone();
        update(&mut fb, &BootInfo { note: None, ..b });
        for y in 0..270 {
            for x in 0..240 {
                let i = (y * 240 + x) as usize;
                assert_eq!(fb.writes[i], before[i], "({x}, {y}) written again");
            }
        }
        assert_eq!(count(&fb, 276, 298, SUB), 0, "the note cleared");
    }
}
