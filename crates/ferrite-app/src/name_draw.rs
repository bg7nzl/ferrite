//! CHANUTF: drawing a channel name, inline (v2) or from the name pool and font pack (v3).

use crate::chan::{Channel, ChannelStore};
use crate::screens::shared::GAP;
use ferrite_core::name::{GlyphBuf, GlyphRef, NameRef, NAME_REF_TAG, SIZE_22, SIZE_26};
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
    is_ref(&c.name) || !c.name().is_empty()
}

fn bytes(name: &[u8; 16]) -> &[u8] {
    &name[..name.iter().position(|&c| c == 0).unwrap_or(16)]
}

pub fn is_ref(name: &[u8; 16]) -> bool {
    name[0] == NAME_REF_TAG
}

/// The inline text for a raw name: the v2 name, or `?` for a v3 pointer.
pub fn display_name(name: &[u8; 16]) -> &[u8] {
    if is_ref(name) {
        &b"?"[..]
    } else {
        bytes(name)
    }
}

/// The width of a channel's name at `size`, including a single `?` for a bad v3 pointer or missing glyphs.
pub fn width_name(name: &[u8; 16], store: &dyn ChannelStore, size: u8) -> i32 {
    if !is_ref(name) {
        return ferrite_ui::gfx::text4_width(bytes(name), font_for(size));
    }
    let font = font_for(size);
    let Some(r) = NameRef::from_bytes(name) else {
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

/// The width of a channel's name at `size`.
pub fn width(c: &Channel, store: &dyn ChannelStore, size: u8) -> i32 {
    width_name(&c.name, store, size)
}

/// Draws the name in a box starting at `x`, `baseline`, shifted left by `shift` pixels (scrolling). The caller
/// draws inside a banded region so the box clips horizontally; `width_limit` is the name's visible width.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    lcd: &mut dyn Panel,
    x: i32,
    y0: i32,
    y1: i32,
    baseline: i32,
    width_limit: i32,
    shift: i32,
    c: &Channel,
    store: &dyn ChannelStore,
    size: u8,
    fg: u16,
    bg: u16,
) {
    draw_name(lcd, x, y0, y1, baseline, width_limit, shift, &c.name, store, size, fg, bg);
}

#[allow(clippy::too_many_arguments)]
fn draw_name(
    lcd: &mut dyn Panel,
    x: i32,
    y0: i32,
    y1: i32,
    baseline: i32,
    width_limit: i32,
    shift: i32,
    name: &[u8; 16],
    store: &dyn ChannelStore,
    size: u8,
    fg: u16,
    bg: u16,
) {
    draw_at_n(lcd, x, x - shift, y0, y1, baseline, width_limit, name, store, size, fg, bg);
}

/// Draws `prefix`, the channel name and `suffix` in the clipped box `(x, y0, width, y1 - y0)`: the name as
/// glyphs (v3) or its inline text, the suffix only when the whole name fits; the prefix cut ends the line.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub fn print(
    lcd: &mut dyn Panel,
    x: i32,
    y0: i32,
    y1: i32,
    baseline: i32,
    width: i32,
    prefix: &[u8],
    name: Option<&[u8; 16]>,
    suffix: &[u8],
    store: &dyn ChannelStore,
    font: &'static Font4,
    fg: u16,
    bg: u16,
) {
    const SIZE: u8 = ferrite_core::name::SIZE_12;
    if width <= 0 {
        return;
    }
    let p = w::fit(prefix, font, width);
    let av = x + width;
    let old = lcd.clip(x, av, y0, y1);
    lcd.fill(x, y0, width, y1 - y0, bg);
    lcd.text4_rows(x, baseline, p, font, fg, bg, y0, y1);
    if p.len() == prefix.len() {
        let pen = x + ferrite_ui::gfx::text4_width(p, font);
        let avail = av - pen;
        if avail > 0 {
            let (nw, pen) = match name {
                Some(n) => {
                    let w = self::width_name(n, store, SIZE);
                    draw_name(lcd, pen, y0, y1, baseline, avail, 0, n, store, SIZE, fg, bg);
                    (w, pen + w)
                }
                None => (0, pen),
            };
            if nw <= avail {
                let room = av - pen;
                if room > 0 {
                    let s = w::fit(suffix, font, room);
                    lcd.text4_rows(pen, baseline, s, font, fg, bg, y0, y1);
                }
            }
        }
    }
    lcd.restore_clip(old);
}

/// [`print`] with only a channel name, right aligned in `(x, y0, width, y1 - y0)` and clipped there.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub fn print_right(lcd: &mut dyn Panel, x: i32, y0: i32, y1: i32, baseline: i32, width: i32, name: &[u8; 16], store: &dyn ChannelStore, fg: u16, bg: u16) {
    let nw = self::width_name(name, store, ferrite_core::name::SIZE_12).min(width).max(0);
    if nw > 0 {
        print(lcd, x + width - nw, y0, y1, baseline, nw, b"", Some(name), b"", store, &ferrite_ui::assets::UI_12B, fg, bg);
    }
}

/// Draws a scrolling name that loops: the name at `x - shift`, and a second copy [`GAP`] px after its end
/// (`total` wide) once that copy's left edge enters the box (`width_limit` wide). Only names wider than the box
/// loop, so a fitting name is drawn once.
#[allow(clippy::too_many_arguments)]
pub fn draw_loop(
    lcd: &mut dyn Panel,
    x: i32,
    y0: i32,
    y1: i32,
    baseline: i32,
    width_limit: i32,
    shift: i32,
    total: i32,
    c: &Channel,
    store: &dyn ChannelStore,
    size: u8,
    fg: u16,
    bg: u16,
) {
    let font = font_for(size);
    let pen0 = x - shift;
    let period = total + GAP;
    let second = total > width_limit && shift + width_limit > total + GAP;
    if !c.name_is_ref() {
        lcd.text4_rows(pen0, baseline, c.name(), font, fg, bg, y0, y1);
        if second {
            lcd.text4_rows(pen0 + period, baseline, c.name(), font, fg, bg, y0, y1);
        }
        return;
    }
    let Some(r) = c.name_ref().filter(|r| store.name_valid(r)) else {
        lcd.text4_rows(pen0, baseline, b"?", font, fg, bg, y0, y1);
        if second {
            lcd.text4_rows(pen0 + period, baseline, b"?", font, fg, bg, y0, y1);
        }
        return;
    };
    // A packed glyph's i8 x bearing reaches -128: ink can start 128 px left of pen.
    let bound = x + width_limit + 128;
    let mut pen = pen0;
    let mut g = GlyphRef::default();
    for i in 0..r.glyphs {
        let pen2 = pen + period;
        if !store.name_glyph(&r, i, &mut g) {
            lcd.text4_rows(pen, baseline, b"?", font, fg, bg, y0, y1);
            if second && pen2 > x && pen2 <= bound {
                lcd.text4_rows(pen2, baseline, b"?", font, fg, bg, y0, y1);
            }
            return;
        }
        let adv = g.adv(size) as i32;
        if g.flags & GlyphRef::BUILTIN != 0 {
            let mut s = [0u8; 4];
            let b: &[u8] = match char::from_u32(g.id as u32) {
                Some(ch) => ch.encode_utf8(&mut s).as_bytes(),
                None => b"?",
            };
            let fa = if pen < x || pen2 < x { ferrite_ui::gfx::text4_width(b, font) } else { 0 };
            let skip1 = pen < x && pen + fa + 2 <= x;
            let skip2 = pen2 < x && pen2 + fa + 2 <= x;
            if !skip1 {
                lcd.text4_rows(pen, baseline, b, font, fg, bg, y0, y1);
            }
            if second && pen2 > x && pen2 <= bound && !skip2 {
                lcd.text4_rows(pen2, baseline, b, font, fg, bg, y0, y1);
            }
        } else {
            let skip1 = pen + adv + 175 <= x;
            let skip2 = pen2 + adv + 175 <= x;
            let draw1 = !skip1;
            let draw2 = second && pen2 > x && pen2 <= bound && !skip2;
            if draw1 || draw2 {
                let mut buf = GlyphBuf::new();
                if store.glyph(g.id, size, &mut buf) {
                    if draw1 {
                        lcd.glyph_mask(
                            pen + buf.x as i32,
                            baseline + buf.y as i32,
                            buf.w as i32,
                            buf.h as i32,
                            &buf.bits[..buf.len as usize],
                            fg,
                            bg,
                        );
                    }
                    if draw2 {
                        lcd.glyph_mask(
                            pen2 + buf.x as i32,
                            baseline + buf.y as i32,
                            buf.w as i32,
                            buf.h as i32,
                            &buf.bits[..buf.len as usize],
                            fg,
                            bg,
                        );
                    }
                } else {
                    if draw1 {
                        lcd.text4_rows(pen, baseline, b"?", font, fg, bg, y0, y1);
                    }
                    if draw2 {
                        lcd.text4_rows(pen2, baseline, b"?", font, fg, bg, y0, y1);
                    }
                }
            }
        }
        pen += adv;
        if pen > bound && pen + period > bound {
            break;
        }
    }
}

/// [`draw`] with the box's left edge `x` and the first pen `pen0` apart, so a loop's later copy keeps the box's
/// clipping and skips glyphs left of the box.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn draw_at(
    lcd: &mut dyn Panel,
    x: i32,
    pen0: i32,
    y0: i32,
    y1: i32,
    baseline: i32,
    width_limit: i32,
    c: &Channel,
    store: &dyn ChannelStore,
    size: u8,
    fg: u16,
    bg: u16,
) {
    draw_at_n(lcd, x, pen0, y0, y1, baseline, width_limit, &c.name, store, size, fg, bg);
}

#[allow(clippy::too_many_arguments)]
fn draw_at_n(
    lcd: &mut dyn Panel,
    x: i32,
    pen0: i32,
    y0: i32,
    y1: i32,
    baseline: i32,
    width_limit: i32,
    name: &[u8; 16],
    store: &dyn ChannelStore,
    size: u8,
    fg: u16,
    bg: u16,
) {
    let font = font_for(size);
    if !is_ref(name) {
        lcd.text4_rows(pen0, baseline, bytes(name), font, fg, bg, y0, y1);
        return;
    }
    let Some(r) = NameRef::from_bytes(name).filter(|r| store.name_valid(r)) else {
        lcd.text4_rows(pen0, baseline, b"?", font, fg, bg, y0, y1);
        return;
    };
    let mut pen = pen0;
    let mut g = GlyphRef::default();
    for i in 0..r.glyphs {
        if !store.name_glyph(&r, i, &mut g) {
            lcd.text4_rows(pen, baseline, b"?", font, fg, bg, y0, y1);
            return;
        }
        let adv = g.adv(size) as i32;
        if g.flags & GlyphRef::BUILTIN != 0 {
            let mut s = [0u8; 4];
            let b: &[u8] = match char::from_u32(g.id as u32) {
                Some(ch) => ch.encode_utf8(&mut s).as_bytes(),
                None => b"?",
            };
            // CHANUTF-6: the built-in glyph's ink is the radio font's, so skip by the font's own advance, not
            // the pool record's (which can be smaller if Console and the firmware font drift apart). Only a
            // glyph starting left of the box can be skipped; pen still advances by the record's advance.
            if pen < x {
                let fa = ferrite_ui::gfx::text4_width(b, font);
                if pen + fa + 2 <= x {
                    pen += adv;
                    continue;
                }
            }
            lcd.text4_rows(pen, baseline, b, font, fg, bg, y0, y1);
        } else {
            // CHANUTF-6: the packed glyph's right edge is at most pen + 127 (i8 bearing) + 48 (glyph width)
            // left of the box: skip the NOR bitmap read and the draw
            if pen + adv + 175 <= x {
                pen += adv;
                continue;
            }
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
        // i8 x bearing's lower bound -128: a later glyph's ink can still reach the box.
        if pen > x + width_limit + 128 {
            break;
        }
    }
}

/// The inline text for places that use the built-in English fonts only (toasts, headers, terminal, old lists):
/// the v2 name, or `?` for a v3 pointer (the glyph path is used where the full name is drawn).
pub fn display(c: &Channel) -> &[u8] {
    display_name(&c.name)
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
        reads: std::cell::Cell<u32>,
        valids: std::cell::Cell<u32>,
        glyph_refs: std::cell::Cell<u32>,
        glyph_ok: u16,
        fail_id: Option<u16>,
        glyph_x: i8,
        glyph_y: i8,
        glyph_w: u8,
        glyph_h: u8,
        glyph_bits: Vec<u8>,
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
                reads: std::cell::Cell::new(0),
                valids: std::cell::Cell::new(0),
                glyph_refs: std::cell::Cell::new(0),
                glyph_ok: 1,
                fail_id: None,
                glyph_x: 0,
                glyph_y: 0,
                glyph_w: 2,
                glyph_h: 1,
                glyph_bits: std::vec![0x41], // two pixels of 15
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
            self.valids.set(self.valids.get() + 1);
            self.valid && r.crc == 0xABCD
        }
        fn name_glyph(&self, r: &NameRef, i: u16, out: &mut GlyphRef) -> bool {
            self.glyph_refs.set(self.glyph_refs.get() + 1);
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
            self.reads.set(self.reads.get() + 1);
            if id == 0 || id > self.glyph_ok || self.fail_id == Some(id) {
                return false;
            }
            *out = GlyphBuf::new();
            out.x = self.glyph_x;
            out.y = self.glyph_y;
            out.w = self.glyph_w;
            out.h = self.glyph_h;
            out.len = self.glyph_bits.len() as u16;
            out.bits[..self.glyph_bits.len()].copy_from_slice(&self.glyph_bits);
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

    /// CHANUTF-6: glyphs certainly left of the box are skipped without reading their bitmaps, and the visible
    /// pixels stay identical to a draw that visits every glyph.
    #[test]
    fn offbox_glyphs_skip_reads_and_match_every_glyph() {
        use ferrite_ui::canvas;
        let r = NameRef { off: 32, raw_len: 30, glyphs: 30, flags: 0, crc: 0xABCD };
        let c = Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 };
        let mut st = Fake::new();
        st.glyphs = std::vec![GlyphRef { id: 1, adv26: 10, adv22: 9, adv12: 6, flags: 0 }; 30];
        let mut skip = FrameBuffer::new();
        canvas::banded(&mut skip, 20, 0, 100, 40, BG, |b| draw(b, 20, 0, 40, 30, 100, 200, &c, &st, SIZE_26, TEXT, BG));
        assert_eq!(st.reads.get(), 28, "the two packed glyphs fully left of the box are not read");
        let mut all = FrameBuffer::new();
        canvas::banded(&mut all, 20, 0, 100, 40, BG, |b| {
            draw(b, 20 - 10_000, 0, 40, 30, 100 + 10_000, 200 - 10_000, &c, &st, SIZE_26, TEXT, BG)
        });
        for y in 0..40 {
            for x in 0..240 {
                assert_eq!(skip.at(x, y), all.at(x, y), "packed pixel at {x},{y}");
            }
        }

        let r = NameRef { off: 32, raw_len: 30, glyphs: 30, flags: 0, crc: 0xABCD };
        let c = Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 };
        let mut st = Fake::new();
        st.glyphs = std::vec![GlyphRef { id: 'A' as u16, adv26: 15, adv22: 13, adv12: 7, flags: GlyphRef::BUILTIN }; 30];
        let mut skip = FrameBuffer::new();
        canvas::banded(&mut skip, 20, 0, 100, 40, BG, |b| draw(b, 20, 0, 40, 30, 100, 100, &c, &st, SIZE_26, TEXT, BG));
        let mut all = FrameBuffer::new();
        canvas::banded(&mut all, 20, 0, 100, 40, BG, |b| {
            draw(b, 20 - 10_000, 0, 40, 30, 100 + 10_000, 100 - 10_000, &c, &st, SIZE_26, TEXT, BG)
        });
        for y in 0..40 {
            for x in 0..240 {
                assert_eq!(skip.at(x, y), all.at(x, y), "builtin pixel at {x},{y}");
            }
        }
    }

    /// CHANUTF-6: a built-in glyph's left-edge skip uses the radio font's own advance, not the pool record's
    /// (which can be smaller if Console and the firmware font drift apart); the record's advance still moves pen.
    #[test]
    fn builtin_skip_uses_font_advance_not_record_advance() {
        use ferrite_ui::canvas;
        let r = NameRef { off: 32, raw_len: 1, glyphs: 1, flags: 0, crc: 0xABCD };
        let c = Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 };
        let mut st = Fake::new();
        // Record advance 10, but NAME_26's own advance for 'W' is 16 and its cell reaches into the box.
        st.glyphs = std::vec![GlyphRef { id: 'W' as u16, adv26: 10, adv22: 9, adv12: 6, flags: GlyphRef::BUILTIN }];
        let mut skip = FrameBuffer::new();
        canvas::banded(&mut skip, 20, 0, 80, 40, BG, |b| draw(b, 20, 0, 40, 30, 80, 14, &c, &st, SIZE_26, TEXT, BG));
        let mut all = FrameBuffer::new();
        canvas::banded(&mut all, 20, 0, 80, 40, BG, |b| {
            draw(b, 20 - 10_000, 0, 40, 30, 80 + 10_000, 14 - 10_000, &c, &st, SIZE_26, TEXT, BG)
        });
        let mut ink = 0;
        for y in 0..40 {
            for x in 0..240 {
                assert_eq!(skip.at(x, y), all.at(x, y), "builtin pixel at {x},{y}");
                if all.at(x, y) != BG {
                    ink += 1;
                }
            }
        }
        assert!(ink > 0, "the glyph reaches the box with ink");
    }

    /// CHANUTF-6: a loop with both copies visible reads the name record once, walks the glyph refs once, and
    /// reads each packed glyph's bitmap at most once; the pixels match two independent single-copy draws.
    #[test]
    fn loop_draws_two_copies_in_one_pass() {
        use ferrite_ui::canvas;
        let n = 10;
        let r = NameRef { off: 32, raw_len: n, glyphs: n, flags: 0, crc: 0xABCD };
        let c = Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 };
        let mut st = Fake::new();
        st.glyphs = std::vec![GlyphRef { id: 1, adv26: 10, adv22: 9, adv12: 6, flags: 0 }; n as usize];
        let (x, view, shift, total) = (20, 60, 70, 100);
        let mut got = FrameBuffer::new();
        canvas::banded(&mut got, x, 0, view, 40, BG, |b| {
            draw_loop(b, x, 0, 40, 30, view, shift, total, &c, &st, SIZE_26, TEXT, BG)
        });
        assert_eq!(st.valids.get(), 1, "one name_valid for both copies");
        assert!(st.glyph_refs.get() <= n as u32, "glyph refs walked once: {}", st.glyph_refs.get());
        assert_eq!(st.reads.get(), n as u32, "each packed bitmap read once");
        let mut want = FrameBuffer::new();
        let period = total + GAP;
        canvas::banded(&mut want, x, 0, view, 40, BG, |b| {
            draw_at(b, x, x - shift, 0, 40, 30, view, &c, &st, SIZE_26, TEXT, BG);
            draw_at(b, x, x - shift + period, 0, 40, 30, view, &c, &st, SIZE_26, TEXT, BG);
        });
        for y in 0..40 {
            for x in 0..240 {
                assert_eq!(got.at(x, y), want.at(x, y), "loop pixel at {x},{y}");
            }
        }
    }

    /// CHANUTF-7: a packed glyph whose bitmap read fails draws `?` at that glyph and the loop keeps drawing
    /// the following good glyphs (both copies), exactly as two independent single-copy draws do.
    #[test]
    fn loop_packed_glyph_failure_draws_question_and_continues() {
        use ferrite_ui::canvas;
        let n = 10u16;
        let r = NameRef { off: 32, raw_len: n, glyphs: n, flags: 0, crc: 0xABCD };
        let c = Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 };
        let mut st = Fake::new();
        st.glyph_ok = n;
        st.fail_id = Some(5);
        st.glyphs = (0..n).map(|i| GlyphRef { id: i + 1, adv26: 20, adv22: 13, adv12: 7, flags: 0 }).collect();
        let (x, view, shift, total) = (20, 150, 80, 200);
        let mut got = FrameBuffer::new();
        canvas::banded(&mut got, x, 0, view, 40, BG, |b| {
            draw_loop(b, x, 0, 40, 30, view, shift, total, &c, &st, SIZE_26, TEXT, BG)
        });
        let mut want = FrameBuffer::new();
        let period = total + GAP;
        canvas::banded(&mut want, x, 0, view, 40, BG, |b| {
            draw_at(b, x, x - shift, 0, 40, 30, view, &c, &st, SIZE_26, TEXT, BG);
            draw_at(b, x, x - shift + period, 0, 40, 30, view, &c, &st, SIZE_26, TEXT, BG);
        });
        for y in 0..40 {
            for x in 0..240 {
                assert_eq!(got.at(x, y), want.at(x, y), "loop pixel at {x},{y}");
            }
        }
        // Glyph 4 (id 5) is the failing one: its first-copy pen is 20 - 80 + 4 * 20 = 20.
        let mut q = FrameBuffer::new();
        canvas::banded(&mut q, x, 0, view, 40, BG, |b| {
            b.text4_rows(20, 30, b"?", font_for(SIZE_26), TEXT, BG, 0, 40);
        });
        for y in 0..40 {
            for xx in 20..40 {
                assert_eq!(got.at(xx, y), q.at(xx, y), "the failed glyph draws ? at {xx},{y}");
            }
        }
        // Glyph 5 (id 6) is good and starts at pen 40: it must still be drawn after the failure.
        let mut ink = 0;
        for y in 0..40 {
            for xx in 40..60 {
                if got.at(xx, y) != BG {
                    ink += 1;
                }
            }
        }
        assert!(ink > 0, "the good glyph after the failure is drawn");
    }

    /// A zero-step packed glyph whose box overlaps the built-in glyph's ink paints only its covered pixels: the
    /// built-in glyph's ink stays under the packed box's zero-coverage pixels.
    #[test]
    fn packed_glyph_box_keeps_builtin_ink() {
        use ferrite_ui::canvas;
        use ferrite_ui::gfx::blend;
        let r = NameRef { off: 32, raw_len: 2, glyphs: 2, flags: 0, crc: 0xABCD };
        let c = Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 };
        let (x, baseline, py) = (20, 30, 20);
        let mut base = FrameBuffer::new();
        base.text4(x, baseline, b"A", &NAME_26, TEXT, BG);
        let col = (x..x + 16).find(|&px| base.at(px, py) != BG).expect("'A' has ink on row 20");
        let dx = (col - x) as u8;
        let mut st = Fake::new();
        st.glyphs = std::vec![
            GlyphRef { id: 'A' as u16, adv26: dx, adv22: 13, adv12: 7, flags: GlyphRef::BUILTIN },
            GlyphRef { id: 1, adv26: 0, adv22: 0, adv12: 0, flags: 0 },
        ];
        st.glyph_y = (py - baseline) as i8;
        st.glyph_bits = std::vec![0x00, 0x40]; // zero at box column 0, ink at column 1
        let mut got = FrameBuffer::new();
        canvas::banded(&mut got, x, 0, 100, 40, BG, |b| {
            draw(b, x, 0, 40, baseline, 100, 0, &c, &st, SIZE_26, TEXT, BG)
        });
        let ink = blend(BG, TEXT, 15);
        let mut want = FrameBuffer::new();
        canvas::banded(&mut want, x, 0, 100, 40, BG, |b| {
            b.text4_rows(x, baseline, b"A", &NAME_26, TEXT, BG, 0, 40);
            b.window(col + 1, py, col + 1, py);
            b.push(ink, 1);
        });
        assert_ne!(base.at(col, py), BG, "the chosen pixel is built-in ink");
        assert_eq!(got.at(col, py), base.at(col, py), "built-in ink under the packed box's zero coverage");
        assert_eq!(got.at(col + 1, py), ink, "packed ink drawn");
        for y in 0..40 {
            for xx in x..x + 100 {
                assert_eq!(got.at(xx, y), want.at(xx, y), "pixel {xx},{y}");
            }
        }
    }

    /// CHANUTF: a packed glyph's i8 bearing can move its ink up to 128 px left of the pen, so a glyph whose pen
    /// is past the box's right edge by up to 128 px can still put ink in the box: `draw` and `draw_loop` keep
    /// drawing it, and their pixels match drawing every glyph then clipping.
    #[test]
    fn negative_bearing_glyph_beyond_right_bound_still_draws() {
        use ferrite_ui::canvas;
        let n = 2u16;
        let r = NameRef { off: 32, raw_len: n, glyphs: n, flags: 0, crc: 0xABCD };
        let c = Channel { num: 0, zone: 0, rx: 14_652_000, name: r.to_bytes(), cfg: Default::default(), flags: 0, tones: 0 };
        let mut st = Fake::new();
        st.glyphs = std::vec![
            GlyphRef { id: 'A' as u16, adv26: 165, adv22: 13, adv12: 7, flags: GlyphRef::BUILTIN },
            GlyphRef { id: 1, adv26: 10, adv22: 3, adv12: 2, flags: 0 },
        ];
        st.glyph_x = -100;
        st.glyph_y = 0;
        st.glyph_w = 48;
        st.glyph_h = 1;
        st.glyph_bits = std::vec![0x7D];
        let (x, y0, y1, view, baseline) = (10, 10, 40, 100, 30);
        let mut want = FrameBuffer::new();
        canvas::banded(&mut want, x, y0, view, y1 - y0, BG, |b| {
            draw(b, -9990, y0, y1, baseline, 11_100, -10_000, &c, &st, SIZE_26, TEXT, BG)
        });
        let mut ink = 0;
        for y in y0..y1 {
            for xx in 75..110 {
                if want.at(xx, y) != BG {
                    ink += 1;
                }
            }
        }
        assert!(ink > 0, "the reference has ink inside the box");
        let mut got = FrameBuffer::new();
        canvas::banded(&mut got, x, y0, view, y1 - y0, BG, |b| {
            draw(b, x, y0, y1, baseline, view, 0, &c, &st, SIZE_26, TEXT, BG)
        });
        let mut got_loop = FrameBuffer::new();
        canvas::banded(&mut got_loop, x, y0, view, y1 - y0, BG, |b| {
            draw_loop(b, x, y0, y1, baseline, view, 0, 175, &c, &st, SIZE_26, TEXT, BG)
        });
        for y in y0..y1 {
            for xx in x..x + view {
                assert_eq!(got.at(xx, y), want.at(xx, y), "draw pixel {xx},{y}");
                assert_eq!(got_loop.at(xx, y), want.at(xx, y), "draw_loop pixel {xx},{y}");
            }
        }
    }
}
