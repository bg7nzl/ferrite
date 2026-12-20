//! CHANUTF: drawing a channel name, inline (v2) or from the name pool and font pack (v3).

use crate::chan::{Channel, ChannelStore};
use ferrite_core::name::{GlyphBuf, GlyphRef, SIZE_22, SIZE_26};
use ferrite_ui::assets::{NAME_22, NAME_26, UI_12B};
use ferrite_ui::font4::Font4;
use ferrite_ui::gfx::Gfx;
use ferrite_ui::panel::Panel;
use ferrite_ui::widgets as w;

pub fn font_for(size: u8) -> &'static Font4 {
    match size {
        SIZE_26 => &NAME_26,
        SIZE_22 => &NAME_22,
        _ => &UI_12B,
    }
}

/// Whether a channel has a name to show at all (an inline name or a v3 pointer, even a bad one: it shows `?`).
pub fn has_name(c: &Channel) -> bool {
    c.name_is_ref() || !c.name().is_empty()
}

/// The width of a channel's name at `size`, including a single `?` for a bad v3 pointer or missing glyphs.
pub fn width(c: &Channel, store: &(impl ChannelStore + ?Sized), size: u8) -> i32 {
    if !c.name_is_ref() {
        return ferrite_ui::gfx::text4_width(c.name(), font_for(size));
    }
    let font = font_for(size);
    let Some(r) = c.name_ref() else {
        return ferrite_ui::gfx::text4_width(b"?", font);
    };
    if !store.name_valid(&r) {
        return ferrite_ui::gfx::text4_width(b"?", font);
    }
    let mut total = 0;
    let mut g = GlyphRef::default();
    for i in 0..r.glyphs {
        if !store.name_glyph(&r, i, &mut g) {
            return total + ferrite_ui::gfx::text4_width(b"?", font);
        }
        total += g.adv(size) as i32;
    }
    total
}

/// Draws the name in a box starting at `x`, `baseline`, shifted left by `shift` pixels (scrolling). The caller
/// draws inside a banded region so the box clips horizontally; `width_limit` is the name's visible width.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    lcd: &mut impl Panel,
    x: i32,
    y0: i32,
    y1: i32,
    baseline: i32,
    width_limit: i32,
    shift: i32,
    c: &Channel,
    store: &(impl ChannelStore + ?Sized),
    size: u8,
    fg: u16,
    bg: u16,
) {
    let font = font_for(size);
    if !c.name_is_ref() {
        lcd.text4_rows(x - shift, baseline, c.name(), font, fg, bg, y0, y1);
        return;
    }
    let Some(r) = c.name_ref().filter(|r| store.name_valid(r)) else {
        lcd.text4_rows(x - shift, baseline, b"?", font, fg, bg, y0, y1);
        return;
    };
    let mut pen = x - shift;
    let mut g = GlyphRef::default();
    for i in 0..r.glyphs {
        if !store.name_glyph(&r, i, &mut g) {
            lcd.text4_rows(pen, baseline, b"?", font, fg, bg, y0, y1);
            return;
        }
        let adv = g.adv(size) as i32;
        if g.flags & GlyphRef::BUILTIN != 0 {
            if let Some(ch) = char::from_u32(g.id as u32) {
                let mut s = [0u8; 4];
                let b = ch.encode_utf8(&mut s).as_bytes();
                lcd.text4_rows(pen, baseline, b, font, fg, bg, y0, y1);
            } else {
                lcd.text4_rows(pen, baseline, b"?", font, fg, bg, y0, y1);
            }
        } else {
            let mut buf = GlyphBuf::new();
            if store.glyph(g.id, size, &mut buf) {
                lcd.glyph_mask(
                    pen + buf.x as i32,
                    baseline + buf.y as i32,
                    buf.w as i32,
                    buf.h as i32,
                    &buf.bits[..buf.len as usize],
                    fg,
                    bg,
                );
            } else {
                lcd.text4_rows(pen, baseline, b"?", font, fg, bg, y0, y1);
            }
        }
        pen += adv;
        if pen > x + width_limit + 64 {
            break;
        }
    }
}

/// The inline text for places that use the built-in English fonts only (toasts, headers, terminal, old lists):
/// the v2 name, or `?` for a v3 pointer (the glyph path is used where the full name is drawn).
pub fn display(c: &Channel) -> &[u8] {
    if c.name_is_ref() {
        &b"?"[..]
    } else {
        c.name()
    }
}

/// The name as a short inline buffer for places that stay truncated (toasts, scan hits, zone previews): an inline
/// name as it is; a v3 name as `?` (the full glyphs need the draw path). Keeps the old callers safe.
pub fn short(c: &Channel, out: &mut ferrite_ui::text::Buf<16>) {
    out.clear();
    out.push(display(c));
}

/// The width of an inline name fitted to `max` (like [`w::fit`]); used by callers that keep the old truncation.
pub fn fit_inline<'a>(c: &'a Channel, f: &'static Font4, max: i32) -> &'a [u8] {
    if c.name_is_ref() {
        &b"?"[..]
    } else {
        w::fit(c.name(), f, max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chan::{Name, ZoneId};
    use ferrite_core::name::{GlyphBuf, GlyphRef, NameRef, SIZE_26};
    use ferrite_ui::fb::FrameBuffer;
    use ferrite_ui::gfx::{BG, TEXT};
    use ferrite_ui::panel::Panel;
    use std::string::String;
    use std::vec::Vec;

    /// A fake channel store carrying one fixed name record and one packed glyph.
    struct Fake {
        valid: bool,
        glyphs: Vec<GlyphRef>,
        missing_at: Option<u16>,
    }
    impl Fake {
        fn new() -> Self {
            Fake {
                valid: true,
                glyphs: std::vec![
                    GlyphRef { id: 1, adv26: 10, adv22: 9, adv12: 6, flags: 0 },
                    GlyphRef { id: 'A' as u16, adv26: 15, adv22: 13, adv12: 7, flags: GlyphRef::BUILTIN },
                ],
                missing_at: None,
            }
        }
    }
    impl ChannelStore for Fake {
        fn zones(&self) -> ZoneId {
            0
        }
        fn zone_name(&self, _: ZoneId) -> Option<Name> {
            None
        }
        fn zone_len(&self, _: ZoneId) -> u16 {
            0
        }
        fn zone_at(&self, _: ZoneId, _: u16) -> Option<Channel> {
            None
        }
        fn count(&self) -> u16 {
            0
        }
        fn name_valid(&self, r: &NameRef) -> bool {
            self.valid && r.crc == 0xABCD
        }
        fn name_glyph(&self, r: &NameRef, i: u16, out: &mut GlyphRef) -> bool {
            if self.missing_at == Some(i) || i >= r.glyphs {
                return false;
            }
            match self.glyphs.get(i as usize) {
                Some(g) => {
                    *out = *g;
                    true
                }
                None => false,
            }
        }
        fn glyph(&self, id: u16, _size: u8, out: &mut GlyphBuf) -> bool {
            if id != 1 {
                return false;
            }
            *out = GlyphBuf::new();
            out.w = 2;
            out.h = 1;
            out.len = 1;
            out.bits[0] = 0x41; // two pixels of 15
            true
        }
    }

    fn v3() -> Channel {
        let r = NameRef { off: 32, raw_len: 3, glyphs: 2, flags: 0, crc: 0xABCD };
        Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 }
    }

    struct Rec {
        fb: FrameBuffer,
        texts: Vec<String>,
        masks: Vec<(i32, i32, i32, i32)>,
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
        fn text_hint(&mut self, _: i32, _: i32, _: i32, _: i32, s: &[u8]) {
            self.texts.push(String::from_utf8_lossy(s).into_owned());
        }
        fn mask_hint(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, _c: u16) {
            self.masks.push((x0, y0, x1, y1));
        }
    }

    /// CHANUTF: an inline v2 name draws through the radio's own font; a valid v3 pointer draws its packed glyph
    /// with `glyph_mask` and its built-in glyph with `text4_rows`; a missing glyph, a bad pointer or the mark
    /// showing (`name_valid` false) all fall back to `?`.
    #[test]
    fn names_draw_inline_v3_and_fallbacks() {
        let st = Fake::new();
        let mut inline = Channel { num: 0, zone: 0, rx: 14_652_000, name: [0; 16], cfg: Default::default(), flags: 0, tones: 0 };
        inline.set_name(b"AB");
        assert!(has_name(&inline));
        assert_eq!(display(&inline), b"AB");
        assert_eq!(width(&inline, &st, SIZE_26), ferrite_ui::gfx::text4_width(b"AB", &NAME_26));

        let c = v3();
        assert!(has_name(&c));
        assert_eq!(display(&c), b"?");
        assert_eq!(width(&c, &st, SIZE_26), 10 + 15, "packed advance + built-in 'A'");

        let mut lcd = Rec { fb: FrameBuffer::new(), texts: Vec::new(), masks: Vec::new() };
        draw(&mut lcd, 20, 0, 40, 30, 200, 5, &c, &st, SIZE_26, TEXT, BG);
        assert_eq!(lcd.masks.len(), 1, "the packed glyph goes through glyph_mask");
        assert_eq!(lcd.masks[0], (15, 30, 16, 30), "shifted left by 5");
        assert_eq!(lcd.texts, ["A"]);

        let mut bad = Fake::new();
        bad.missing_at = Some(1);
        assert_eq!(width(&c, &bad, SIZE_26), 10 + ferrite_ui::gfx::text4_width(b"?", &NAME_26));
        lcd.texts.clear();
        draw(&mut lcd, 20, 0, 40, 30, 200, 0, &c, &bad, SIZE_26, TEXT, BG);
        assert!(lcd.texts.contains(&String::from("?")), "{:?}", lcd.texts);

        let mut hidden = Fake::new();
        hidden.valid = false; // NAME_MARK set or a bad pool record
        assert_eq!(width(&c, &hidden, SIZE_26), ferrite_ui::gfx::text4_width(b"?", &NAME_26));
        lcd.texts.clear();
        draw(&mut lcd, 20, 0, 40, 30, 200, 0, &c, &hidden, SIZE_26, TEXT, BG);
        assert_eq!(lcd.texts, ["?"]);

        // A malformed pointer is still a v3 name: `?`, never empty or the pointer bytes.
        let mut broken = c;
        broken.name[2] = 2; // not 4-byte aligned
        assert!(has_name(&broken));
        assert_eq!(display(&broken), b"?");
        assert_eq!(width(&broken, &st, SIZE_26), ferrite_ui::gfx::text4_width(b"?", &NAME_26));
        lcd.texts.clear();
        draw(&mut lcd, 20, 0, 40, 30, 200, 0, &broken, &st, SIZE_26, TEXT, BG);
        assert_eq!(lcd.texts, ["?"]);
    }
}
