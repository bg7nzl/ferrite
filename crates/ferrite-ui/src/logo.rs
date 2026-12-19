//! The boot crystal as an SPI part (decision 335, UPD-23): 112 px frames live on the SPI flash
//! ([`ferrite_core::part::LOGO`]), not in the MCU's. Without the part (missing, another build's, damaged)
//! the boot screen shows the wordmark alone.
//!
//! Body, little-endian: frame count u16, width u16, height u16, one u16 byte-length per frame, then the
//! frames. A frame byte is `(index << 6) | (len - 1)`: index 0-2, run length 1-64. Index 0 is the ground
//! (the square is already the screen's fill), 1 the bright ink, 2 the dim ink. The radio colours them from
//! the theme when it draws. Runs cross rows. `tools/mkcrystal.py` writes the bytes.
//!
//! One frame is streamed a row at a time through a 256-byte window ([`Rows`]): no RAM kept for the frames.
//! Only the boot screen draws them (its animation, then the still crystal).

use ferrite_core::part;

/// The crystal's size, px.
pub const SIZE: usize = 112;
/// Frames the reader will accept. The packed part holds fewer.
const MAX_FRAMES: u16 = 64;

/// The body as built into a host build (the packer, tests and the simulators without parts).
#[cfg(not(target_os = "none"))]
static CRYSTAL: &[u8] = include_bytes!("../../../assets/boot/crystal.bin");

/// The part's body (host builds: the packer writes it).
#[cfg(feature = "std")]
pub fn body() -> std::vec::Vec<u8> {
    CRYSTAL.to_vec()
}

/// Whether there is a crystal to draw (a host with no reader set: the built-in frames).
pub fn present() -> bool {
    (cfg!(not(target_os = "none")) && !part::has_reader()) || part::ok(&part::LOGO)
}

/// How many frames the part holds (0: none, or a body this firmware does not draw).
pub fn frames() -> u16 {
    #[cfg(not(target_os = "none"))]
    if !part::has_reader() {
        return counts(CRYSTAL).unwrap_or(0);
    }
    let mut h = [0u8; 6];
    if part::read_body(&part::LOGO, 0, &mut h) {
        counts(&h).unwrap_or(0)
    } else {
        0
    }
}

/// The frame count when `b` starts with a crystal header. The length table may follow in a later read.
fn counts(b: &[u8]) -> Option<u16> {
    if b.len() < 6 {
        return None;
    }
    let n = u16::from_le_bytes([b[0], b[1]]);
    let w = u16::from_le_bytes([b[2], b[3]]);
    let h = u16::from_le_bytes([b[4], b[5]]);
    (n > 0 && n <= MAX_FRAMES && w == SIZE as u16 && h == SIZE as u16).then_some(n)
}

/// Where frame `frame`'s bytes sit in the body: start and end. `lens` is the length table (2 bytes each).
fn offsets(n: u16, lens: &[u8], frame: u16) -> Option<(u32, u32)> {
    let need = n as usize * 2;
    if n == 0 || lens.len() < need {
        return None;
    }
    let f = (frame as usize).min(n as usize - 1);
    let mut off = 6 + n as u32 * 2;
    for i in 0..f {
        off += u16::from_le_bytes([lens[2 * i], lens[2 * i + 1]]) as u32;
    }
    let len = u16::from_le_bytes([lens[2 * f], lens[2 * f + 1]]) as u32;
    Some((off, off + len))
}

#[cfg(not(target_os = "none"))]
fn host_span(frame: u16) -> Option<(u32, u32)> {
    let n = counts(CRYSTAL)?;
    let (start, end) = offsets(n, &CRYSTAL[6..], frame)?;
    (end as usize <= CRYSTAL.len()).then_some((start, end))
}

fn part_span(frame: u16) -> Option<(u32, u32)> {
    let mut h = [0u8; 6];
    if !part::read_body(&part::LOGO, 0, &mut h) {
        return None;
    }
    let n = counts(&h)?;
    let mut lens = [0u8; MAX_FRAMES as usize * 2];
    let nbytes = n as usize * 2;
    if !part::read_body(&part::LOGO, 6, &mut lens[..nbytes]) {
        return None;
    }
    let (start, end) = offsets(n, &lens[..nbytes], frame)?;
    (end <= part::len(&part::LOGO)).then_some((start, end))
}

/// One frame's rows in turn, from the part (or the built-in frames).
pub struct Rows {
    /// The next byte, and the end of this frame's bytes. Body offsets, except a host slice uses 0-based.
    pos: u32,
    end: u32,
    /// The window: `n` bytes from body offset `at`.
    win: [u8; 256],
    at: u32,
    n: usize,
    /// The run under way: its index and how many pixels are left.
    idx: u8,
    left: u16,
    #[cfg(not(target_os = "none"))]
    host: Option<&'static [u8]>,
}

impl Rows {
    /// Frame `frame` (past the last: the last). With no part, rows read as the ground.
    pub fn open(frame: u16) -> Rows {
        let mut r = Rows {
            pos: 0,
            end: 0,
            win: [0; 256],
            at: 0,
            n: 0,
            idx: 0,
            left: 0,
            #[cfg(not(target_os = "none"))]
            host: None,
        };
        #[cfg(not(target_os = "none"))]
        if !part::has_reader() {
            if let Some((start, end)) = host_span(frame) {
                r.host = Some(&CRYSTAL[start as usize..end as usize]);
            }
            return r;
        }
        if let Some((start, end)) = part_span(frame) {
            r.pos = start;
            r.end = end;
        }
        r
    }

    fn next_byte(&mut self) -> Option<u8> {
        #[cfg(not(target_os = "none"))]
        if let Some(b) = self.host {
            let i = self.pos as usize;
            if i >= b.len() {
                return None;
            }
            self.pos += 1;
            return Some(b[i]);
        }
        if self.pos >= self.end {
            return None;
        }
        if self.pos < self.at || self.pos >= self.at + self.n as u32 {
            let n = ((self.end - self.pos) as usize).min(self.win.len());
            let ok = part::read_body(&part::LOGO, self.pos, &mut self.win[..n]);
            self.at = self.pos;
            self.n = if ok { n } else { 0 };
        }
        if self.n == 0 {
            return None;
        }
        let b = self.win[(self.pos - self.at) as usize];
        self.pos += 1;
        Some(b)
    }

    /// The next row's indices (0 ground, 1 bright, 2 dim) into out[..SIZE].
    pub fn next_row(&mut self, out: &mut [u8]) {
        let w = SIZE.min(out.len());
        let mut x = 0;
        while x < w {
            if self.left == 0 {
                let Some(b) = self.next_byte() else {
                    out[x..w].fill(0);
                    return;
                };
                let idx = b >> 6;
                self.idx = if idx > 2 { 0 } else { idx };
                self.left = (b & 63) as u16 + 1;
            }
            let n = (self.left as usize).min(w - x);
            out[x..x + n].fill(self.idx);
            self.left -= n as u16;
            x += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(frame: u16) -> std::vec::Vec<u8> {
        let (start, end) = host_span(frame).unwrap();
        let mut px = std::vec::Vec::new();
        for &b in &CRYSTAL[start as usize..end as usize] {
            px.extend(std::iter::repeat(b >> 6).take((b & 63) as usize + 1));
        }
        px
    }

    /// The streamed rows are the packed frames: one 112 px square each, corners the ground, both inks used.
    #[test]
    fn rows_are_the_frames() {
        let n = frames();
        assert!(n > 1, "{n} frames");
        let slot = part::LOGO.slot.end - part::LOGO.slot.start;
        assert!(
            CRYSTAL.len() as u32 + part::HEADER as u32 <= slot,
            "{} byte body",
            CRYSTAL.len()
        );
        let (mut saw_bright, mut saw_dim, mut moved) = (false, false, false);
        let first = raw(0);
        for f in 0..n {
            let px = raw(f);
            assert_eq!(px.len(), SIZE * SIZE, "frame {f}");
            assert!(px.iter().all(|&i| i < 3), "frame {f}");
            for (x, y) in [(0, 0), (SIZE - 1, 0), (0, SIZE - 1), (SIZE - 1, SIZE - 1)] {
                assert_eq!(px[y * SIZE + x], 0, "frame {f} corner");
            }
            saw_bright |= px.contains(&1);
            saw_dim |= px.contains(&2);
            moved |= px != first;
            let mut rows = Rows::open(f);
            for y in 0..SIZE {
                let mut got = [9u8; SIZE];
                rows.next_row(&mut got);
                assert_eq!(got, px[y * SIZE..(y + 1) * SIZE], "frame {f} row {y}");
            }
        }
        assert!(
            saw_bright && saw_dim && moved,
            "bright {saw_bright} dim {saw_dim} moved {moved}"
        );
    }
}
