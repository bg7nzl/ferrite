//! BOOT-18 (decision 321): the boot animation's pixels. The crystal's frames come from the logo part
//! ([`crate::logo`]); this paints one frame, and the wordmark, in the fast flash (memory.x `.fast_ui`).
//! The timing is worked out once a frame in [`crate::boot`].
use crate::font4::Font4;
use crate::gfx::{blend, text_row, RleAt};
use crate::logo::Rows;
use crate::panel::{Panel, W};

/// The crystal is this square (112 px).
pub const SIZE: i32 = 112;

/// Draws frame `frame` at (x, y). `ink` is the ground, the bright ink and the dim ink (indices 0, 1, 2).
/// Every pixel of the square is written, so the previous frame's ink does not stay. Index 0 is the ground
/// the screen was already filled with.
#[inline(never)]
pub fn crystal(lcd: &mut dyn Panel, x: i32, y: i32, frame: u16, ink: &[u16; 3]) {
    lcd.window(x, y, x + SIZE - 1, y + SIZE - 1);
    lcd.mask_hint(x, y, x + SIZE - 1, y + SIZE - 1, ink[1]);
    if lcd.text_only() {
        return;
    }
    let mut rows = Rows::open(frame);
    let mut idx = [0u8; SIZE as usize];
    let mut line = [0u16; SIZE as usize];
    for _ in 0..SIZE {
        rows.next_row(&mut idx);
        for (px, &i) in line.iter_mut().zip(idx.iter()) {
            *px = ink[(i as usize).min(2)];
        }
        lcd.push_buf(&line);
    }
}

/// One frame's wordmark: the text's colour and alpha (0-15) over the ground, and its halo: colours by level, the
/// strength (0-15; 0 none), the core box it is full over (x0, x1, y0, y1) and how far past it it fades (px).
pub struct Name {
    pub bg: u16,
    pub fg: u16,
    pub alpha: u8,
    pub halo: [u16; 16],
    pub peak: u8,
    pub core: (i32, i32, i32, i32),
    pub reach: i32,
}

/// Coverage as it is: [`text_row`] gives each pixel's ink 0-15.
static IDENT: [u16; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// Draws the wordmark `s` (pen at `x`, on `baseline`) into the box x0..x1, y0..y1 as `n` has it: every pixel of
/// the box once, a row at a time. With no halo and full alpha the text's pixels are
/// [`crate::gfx::Gfx::text4`]'s and the rest is the ground.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub fn name(lcd: &mut dyn Panel, s: &[u8], f: &'static Font4, x: i32, baseline: i32, (x0, x1, y0, y1): (i32, i32, i32, i32), n: &Name) {
    let (x0, x1) = (x0.max(0), x1.min(W));
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    lcd.window(x0, y0, x1 - 1, y1 - 1);
    lcd.text_style(f, n.fg, n.bg);
    lcd.text_hint(x0, y0, x1 - 1, y1 - 1, s);
    if lcd.text_only() {
        return;
    }
    let w = (x1 - x0) as usize;
    let (cx0, cx1, cy0, cy1) = n.core;
    let r2 = n.reach * n.reach;
    let mut at = RleAt::default();
    let mut line = [0u16; W as usize];
    for row in y0..y1 {
        text_row(&mut line[..w], &IDENT, s, f, x, x0, baseline, row, &mut at);
        let ddy = (cy0 - row).max(row - cy1).max(0);
        for (i, px) in line[..w].iter_mut().enumerate() {
            let mut c = n.bg;
            if n.peak != 0 {
                let col = x0 + i as i32;
                let ddx = (cx0 - col).max(col - cx1).max(0);
                let d2 = ddx * ddx + ddy * ddy;
                if d2 < r2 {
                    let k = (r2 - d2) * 255 / r2; // squared: soft at the edge
                    let g = (k * k / 255) as u32;
                    c = n.halo[((g * n.peak as u32 + 128) >> 8) as usize];
                }
            }
            let a = *px as u32;
            *px = if a == 0 { c } else { blend(c, n.fg, ((a * n.alpha as u32 * 17 + 128) >> 8) as u8) };
        }
        lcd.push_buf(&line[..w]);
    }
}
