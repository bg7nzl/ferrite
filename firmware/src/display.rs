//! The ST7789 (uradio) as the drawing layer's panel. Only the UI task has one.

use crate::bus::Lcd;
use ferrite_ui::panel::{Panel, H, W};
use st7789::St7789;

pub struct Screen(pub St7789<Lcd>);

impl Screen {
    pub fn new() -> Self {
        Screen(St7789::new(Lcd::new(), W as u16, H as u16))
    }
}

impl Panel for Screen {
    fn window(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        // The drawing layer clips before it gets here.
        self.0.window(x0 as u16, y0 as u16, (x1 - x0 + 1) as u16, (y1 - y0 + 1) as u16);
    }
    fn push(&mut self, color: u16, count: u32) {
        // A whole map draw stays inside one UI poll, and the watchdog is fed only when that poll returns.
        // A draw longer than the watchdog resets the radio mid-screen. Feeding here keeps a draw that is
        // still writing pixels alive; a draw that stops writing still runs the watchdog out.
        crate::hal::wdt::feed();
        self.0.repeat(color, count)
    }
    fn push_buf(&mut self, px: &[u16]) {
        crate::hal::wdt::feed();
        self.0.pixels(px)
    }
    /// SCOPE-14: a key or knob step waiting in the input channel.
    fn input_pending(&self) -> bool {
        !crate::chan::INPUT.is_empty()
    }
    /// The APRS map's page boundary: a page that only computes still feeds the watchdog.
    fn keep_alive(&self) {
        crate::hal::wdt::feed();
    }
}
