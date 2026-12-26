//! TMAP v2: the tile map image in the `MAP` region, as the radio reads it. The format is
//! `console/docs/TMAP_FORMAT.md`; the packer is Ferrite Console's `core/src/tmap`.
//!
//! - [`image`]: the header, the tile directory, what is checked when the map opens and a segment's lazy CRC.
//! - [`stream`]: a small buffered reader over a segment and the source layers' record heads.
//! - `view`, `geom`, `label`, `job`: the projection, clipping and filling, the label engine and the paged job
//!   that draws one viewport.
//!
//! Everything here is plain data and integer maths: no floating point, no allocation, nothing drawn. A
//! [`Painter`] puts pixels on the panel; the map screen implements it over `ferrite_ui::panel::Panel`.

pub mod geom;
pub mod image;
pub mod job;
pub mod label;
pub mod stream;
#[cfg(test)]
mod crosscheck;
pub mod view;

/// The map area of the screen: the content rows, 240 × 280 pixels (the screen is 240 × 320). A [`Painter`]
/// works in these coordinates; the screen adds the status bar's height.
pub const MAP_W: i32 = 240;
pub const MAP_H: i32 = 280;
/// The map-area pixel a viewport's grid centre projects to: (120, 160), 20 rows below the geometric centre
/// of the 280-row area.
pub const CENTRE: (i32, i32) = (120, 160);

/// The POI classes, in the image's canonical order (`class_mode` in the header, `MapPalette::poi`).
pub const CLASSES: [[u8; 2]; 10] = [*b"AD", *b"AE", *b"AF", *b"CA", *b"DA", *b"DH", *b"HA", *b"HB", *b"IE", *b"IG"];

/// Each canonical class's label rank (0 is drawn first): cities, then transport, then nature, then offices.
pub const CLASS_RANK: [u8; 10] = [0, 1, 2, 9, 3, 4, 5, 6, 8, 7];

/// The canonical index of a two-letter class code.
pub fn class_index(code: [u8; 2]) -> Option<u8> {
    CLASSES.iter().position(|c| *c == code).map(|i| i as u8)
}

/// The colours one draw uses, as raw role colours in RGB565 (plan §7.5). They are not themed here: the screen
/// picks the set once, when the map opens and when the theme changes, and the panel painter maps each raw pixel
/// through the theme (the text and glyph kit maps its own colours).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapPalette {
    pub land: u16,
    /// Residential areas.
    pub resa: u16,
    /// Water.
    pub water: u16,
    /// Roads by class: 0 expressway, 1 class 1–3, 2 other.
    pub road: [u16; 3],
    pub rail: u16,
    /// POI symbols, in canonical class order.
    pub poi: [u16; 10],
    pub poi_text: u16,
    pub road_text: u16,
    /// A station's callsign beside its marker.
    pub station_text: u16,
    /// The ground a label's text is drawn on.
    pub label_bg: u16,
}

/// A station on the map area (pixels), for the job's label passes: the job keeps its label box clear of other
/// labels; the screen draws the marker itself, over the finished map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StationMark {
    pub x: i16,
    pub y: i16,
    pub call: [u8; 9],
    pub call_len: u8,
}

/// Where the job's pixels go. Coordinates are map-area pixels; a painter clips to `0..MAP_W`, `0..MAP_H`.
pub trait Painter {
    /// A horizontal run of one colour on row `y`, from `x0` to `x1` inclusive.
    fn span(&mut self, y: i32, x0: i32, x1: i32, color: u16);
    /// One pixel.
    fn dot(&mut self, x: i32, y: i32, color: u16);
    /// A line between two pixels, one pixel wide, or two when `thick`.
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u16, thick: bool);
    /// A filled rectangle.
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u16);
    /// A glyph of the image's glyph segment: `bits` is its run-length bitmap, drawn at `(x, y)` with the
    /// glyph's own bearings already applied by the caller.
    fn glyph(&mut self, x: i32, y: i32, w: i32, h: i32, bits: &[u8], fg: u16, bg: u16);
    /// Text in the radio's own 12 px bold font (pinyin, initials, callsigns), baseline at `baseline`.
    fn text(&mut self, x: i32, baseline: i32, s: &[u8], fg: u16, bg: u16);
    /// The width [`Painter::text`] would give `s`.
    fn text_width(&self, s: &[u8]) -> i32;
    /// The line box of [`Painter::text`]: pixels above and below the baseline.
    fn text_metrics(&self) -> (i32, i32);
    /// A page boundary inside a long step (a label pass gathers and places in one step): the screen feeds the
    /// watchdog here. True when a key or knob is waiting, so the step should stop and be run again from its
    /// start; the painters that have nothing to wait for say false.
    fn pause(&self) -> bool {
        false
    }
}

/// How a [`MapJob`](job::MapJob) step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStatus {
    /// A page was drawn; call again for the next one.
    More,
    /// The viewport is complete.
    Done,
    /// The image could not be read; the screen shows the empty state.
    Failed,
}
