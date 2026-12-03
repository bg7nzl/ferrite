//! The decoder slot. The radio runs one decoder at a time, so the active one lives in a single static of this
//! pool and every decoder shares its memory: the slot is as large as the largest. FT8/FT4 (uft8) and WSPR
//! (uwspr), about 12.75 KB each, sit beside [`Decoder`] in [`DecoderPool`]; the budget below holds them.

use core::mem::ManuallyDrop;

use udsc::Receiver as Dsc;
use uafsk::Demodulator as Afsk;

use crate::msg::{Ft8DspCfg, Ft8Mode};

/// Audio rate the DSP task feeds the decoders.
pub const RATE_HZ: u32 = 24_000;

/// RAM the slot may take: FT8's or WSPR's footprint.
pub const BUDGET: usize = 13 * 1024;

#[allow(clippy::large_enum_variant)] // the slot is as large as its largest decoder by design
pub enum Decoder {
    Off,
    /// APRS and other 1200-baud AFSK packet (uaprs parses the frames).
    Afsk(Afsk),
    /// Marine DSC, channel 70.
    Dsc(Dsc),
    /// SSTV pictures (chapter 27a), while the SSTV screen is open.
    Sstv(usstv::Decoder),
    /// ACARS (ACARS-11), while the ACARS screen is open and the radio tuned for it.
    Acars(crate::acarsrx::Demod),
}

/// A screen that takes the slot while it's open, the other decoders waiting (SSTV-1, ACARS-11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    None,
    Sstv,
    Acars,
}

/// What a decoder found, handed to the event bus.
pub enum Found<'a> {
    Frame(&'a [u8]),
    /// An FX.25 block, collected but not corrected (APRS-44): too slow for the DSP task, so the APRS task
    /// corrects it ([`uafsk::Fx25Block::decode`]).
    Fx25(&'a uafsk::Fx25Block),
    /// A frame heard but not decoded (APRS-56): its FCS failed on every slicer.
    Miss(&'a uafsk::Miss),
    Call(&'a udsc::Call<'a>),
    /// SSTV-2: a picture started (its VIS code), a line of it, or its end (whole or not).
    SstvStart(u8),
    SstvLine(u16, &'a [u16; usstv::mode::WIDTH]),
    SstvEnd(bool),
    /// ACARS-11: a frame's bytes after SOH, up to its CRC.
    Acars(&'a [u8]),
}

/// The SSTV decoder's lines, to the slot's caller.
struct SstvOut<'f, F: FnMut(Found)>(&'f mut F);

impl<F: FnMut(Found)> usstv::Sink for SstvOut<'_, F> {
    fn start(&mut self, mode: &'static usstv::Mode) {
        (self.0)(Found::SstvStart(mode.vis));
    }
    fn line(&mut self, y: u16, px: &[u16; usstv::mode::WIDTH]) {
        (self.0)(Found::SstvLine(y, px));
    }
    fn end(&mut self, complete: bool) {
        (self.0)(Found::SstvEnd(complete));
    }
}

impl Decoder {
    pub fn afsk() -> Self {
        Decoder::Afsk(Afsk::new(uafsk::fsk::Config::new(RATE_HZ)))
    }

    pub fn dsc() -> Self {
        Decoder::Dsc(Dsc::new(uafsk::fsk::Config::new(RATE_HZ)))
    }

    pub fn sstv() -> Self {
        Decoder::Sstv(usstv::Decoder::new(RATE_HZ))
    }

    /// Which screen has the slot now.
    pub fn claim(&self) -> Claim {
        match self {
            Decoder::Sstv(_) => Claim::Sstv,
            Decoder::Acars(_) => Claim::Acars,
            _ => Claim::None,
        }
    }

    /// Puts a new decoder in the slot: SSTV's or ACARS's while its screen has it (SSTV-1, ACARS-11), else `kind`. In a frame of its own:
    /// a decoder is built by value, as large as the slot, and built inline in the DSP task's poll it made that frame
    /// 12.9 KB on every poll, on top of what the DSP's interrupt preempts. Black faulted receiving SSTV (the stack ran
    /// into the statics, Nov 17, 2026); here the temporary (9.6 KB for SSTV's) is on the stack only while the slot
    /// changes, not on every block of audio.
    #[inline(never)]
    pub fn set(&mut self, claim: Claim, kind: crate::msg::DecoderKind) {
        use crate::msg::DecoderKind;
        *self = Decoder::Off; // the old one dropped first (nothing of it is kept)
        // ferrite#73: each kind built in a frame of its own, as large as that decoder: one frame for all held SSTV's
        // 11 KB for any change, APRS's on or off too, on top of whatever the DSP task's interrupt preempted.
        match (claim, kind) {
            (Claim::Sstv, _) => set_sstv(self),
            (Claim::Acars, _) => set_acars(self),
            (Claim::None, DecoderKind::Off) => {}
            (Claim::None, DecoderKind::Afsk) => set_afsk(self),
            (Claim::None, DecoderKind::Dsc) => set_dsc(self),
        }
    }

    /// SSTV-2.5: a mode started by hand (its VIS code; 0 stops the picture being received).
    pub fn sstv_force(&mut self, vis: u8, mut found: impl FnMut(Found)) {
        if let Decoder::Sstv(d) = self {
            let mut out = SstvOut(&mut found);
            match usstv::Mode::by_vis(vis) {
                Some(m) => d.force(m, &mut out),
                None => d.stop(&mut out),
            }
        }
    }

    /// The AFSK demodulator's carrier detect: 1200-baud data heard now (APRS-56.4); false for the others.
    pub fn busy(&self) -> bool {
        matches!(self, Decoder::Afsk(d) if d.busy())
    }

    /// One block of audio. Each decoder in a frame of its own (ferrite#73): inline, the AFSK path that runs on
    /// every block while APRS listens carried SSTV's and ACARS's locals too, on the stack the DSP task's interrupt
    /// adds to whatever it preempts.
    #[inline]
    pub fn push(&mut self, block: &[i16], mut found: impl FnMut(Found)) {
        match self {
            Decoder::Off => {}
            Decoder::Afsk(d) => push_afsk(d, block, &mut found),
            Decoder::Dsc(d) => push_dsc(d, block, &mut found),
            Decoder::Sstv(d) => push_sstv(d, block, &mut found),
            Decoder::Acars(d) => push_acars(d, block, &mut found),
        }
    }
}

#[inline(never)]
fn set_sstv(d: &mut Decoder) {
    *d = Decoder::sstv();
}

#[inline(never)]
fn set_acars(d: &mut Decoder) {
    *d = Decoder::Acars(crate::acarsrx::Demod::new(RATE_HZ));
}

#[inline(never)]
fn set_afsk(d: &mut Decoder) {
    *d = Decoder::afsk();
}

#[inline(never)]
fn set_dsc(d: &mut Decoder) {
    *d = Decoder::dsc();
}

#[inline(never)]
fn push_afsk<F: FnMut(Found)>(d: &mut Afsk, block: &[i16], found: &mut F) {
    block.iter().for_each(|&x| d.push(x, |f| found(Found::Frame(f))));
    // The demodulator's one block buffer: handed over (the DSP task copies it into APRS_RX's slot, which a plain
    // frame's size already sets), then freed for the next tag.
    if let Some(b) = d.pending_fx25() {
        found(Found::Fx25(b));
        d.release_fx25();
    }
    if let Some(m) = d.take_miss() {
        found(Found::Miss(&m)); // a miss's window (32 bits) is longer than a block: one at most
    }
}

#[inline(never)]
fn push_dsc<F: FnMut(Found)>(d: &mut Dsc, block: &[i16], found: &mut F) {
    block.iter().for_each(|&x| d.push(x, |c| found(Found::Call(c))));
}

#[inline(never)]
fn push_sstv<F: FnMut(Found)>(d: &mut usstv::Decoder, block: &[i16], found: &mut F) {
    d.feed(block, &mut SstvOut(found));
}

#[inline(never)]
fn push_acars<F: FnMut(Found)>(d: &mut crate::acarsrx::Demod, block: &[i16], found: &mut F) {
    d.feed(block, |f| found(Found::Acars(f)));
}

const _: () = assert!(core::mem::size_of::<Decoder>() <= BUDGET);
const _: () = assert!(!core::mem::needs_drop::<Decoder>());

/// The two FT8 receivers share one allocation; [`Ft8DspCfg::mode`] selects the live arm.
#[repr(C)]
union Ft8Slot {
    stream: ManuallyDrop<uft8::StreamReceiver>,
    waterfall: ManuallyDrop<uft8::WaterfallReceiver>,
}

struct Ft8Decoder {
    slot: Ft8Slot,
    cfg: Ft8DspCfg,
    wf_handed: bool,
}

const _: () = assert!(!core::mem::needs_drop::<Ft8Decoder>());

#[repr(C)]
struct OtherArm {
    dec: Decoder,
    /// SSTV-2's four-row ring (`2,560 B`), live only while `POOL_OTHER` owns the pool (`6,088 + 2,560 = 8,648 B`).
    sstv_rows: core::cell::UnsafeCell<[[u16; usstv::mode::WIDTH]; 4]>,
}

const _: () = assert!(!core::mem::needs_drop::<OtherArm>());

#[repr(C)]
union PoolInner {
    empty: u8,
    other: ManuallyDrop<OtherArm>,
    ft8: ManuallyDrop<Ft8Decoder>,
}

const POOL_OFF: u8 = 0;
const POOL_OTHER: u8 = 1;
const POOL_FT8: u8 = 2;

/// Shared memory for [`Decoder`] + SSTV's 4-row ring (~8.6 KB) and FT8 (~11.5 KB) side by side,
/// keeping [`Decoder`]'s own size untouched so `set_afsk` never allocates an oversized return slot (ferrite#73).
/// Starts in `POOL_OFF` (`empty: 0`) so a static pool sits in `.bss`, not `.data`.
pub struct DecoderPool {
    inner: PoolInner,
    state: u8,
}

const _: () = assert!(core::mem::size_of::<DecoderPool>() <= BUDGET);

impl Default for DecoderPool {
    fn default() -> Self {
        Self::new()
    }
}

impl DecoderPool {
    pub const fn new() -> Self {
        Self { inner: PoolInner { empty: 0 }, state: POOL_OFF }
    }

    pub fn is_ft8(&self) -> bool {
        self.state == POOL_FT8
    }

    pub fn claim(&self) -> Claim {
        if self.state == POOL_OTHER {
            // SAFETY: `POOL_OTHER` keeps `other.dec` live; never touches `sstv_rows`.
            unsafe { (*core::ptr::addr_of!(self.inner.other).cast::<OtherArm>()).dec.claim() }
        } else {
            Claim::None
        }
    }

    #[inline]
    pub fn set(&mut self, claim: Claim, kind: crate::msg::DecoderKind) {
        if matches!((claim, kind), (Claim::None, crate::msg::DecoderKind::Off)) {
            self.inner = PoolInner { empty: 0 };
            self.state = POOL_OFF;
            return;
        }
        let arm = core::ptr::addr_of_mut!(self.inner.other).cast::<OtherArm>();
        if self.state != POOL_OTHER {
            // SAFETY: neither union arm needs drop; initialise `dec` and zero `sstv_rows` before setting `POOL_OTHER`.
            unsafe {
                core::ptr::addr_of_mut!((*arm).dec).write(Decoder::Off);
                core::ptr::write_bytes(
                    core::ptr::addr_of_mut!((*arm).sstv_rows).cast::<u8>(),
                    0,
                    core::mem::size_of::<[[u16; usstv::mode::WIDTH]; 4]>(),
                );
            }
            self.state = POOL_OTHER;
        }
        // SAFETY: `POOL_OTHER` keeps `other.dec` live; borrows only `dec`, disjoint from `sstv_rows`.
        unsafe { (*core::ptr::addr_of_mut!((*arm).dec)).set(claim, kind) };
    }

    /// Install or retune FT8 in place with no 13 KB stack temporary (ferrite#73).
    #[inline(never)]
    pub fn set_ft8(&mut self, cfg: Ft8DspCfg) {
        let p = core::ptr::addr_of_mut!(self.inner.ft8).cast::<Ft8Decoder>();
        if self.state == POOL_FT8 {
            // SAFETY: `POOL_FT8` keeps `ft8` initialised and active.
            apply_ft8(unsafe { &mut *p }, cfg);
            return;
        }
        // SAFETY: neither arm needs drop; initialise `ft8` field by field in place before setting `POOL_FT8`.
        unsafe {
            core::ptr::addr_of_mut!((*p).cfg).write(cfg);
            core::ptr::addr_of_mut!((*p).wf_handed).write(false);
            init_ft8_slot(core::ptr::addr_of_mut!((*p).slot), cfg);
        }
        self.state = POOL_FT8;
    }

    /// The live waterfall and the handed flag, when FT8 Wide or Zoom owns the pool.
    pub fn ft8_waterfall_mut(&mut self) -> Option<(&mut uft8::WaterfallReceiver, &mut bool)> {
        if self.state != POOL_FT8 {
            return None;
        }
        // SAFETY: `POOL_FT8` keeps `ft8` live.
        let d = unsafe { &mut *self.inner.ft8 };
        if !matches!(d.cfg.mode, Ft8Mode::Wide | Ft8Mode::Zoom) {
            return None;
        }
        // SAFETY: Wide/Zoom keeps the waterfall arm live; `wf_handed` is a disjoint field.
        let handed = core::ptr::addr_of_mut!(d.wf_handed);
        let wf = unsafe { &mut *d.slot.waterfall };
        Some((wf, unsafe { &mut *handed }))
    }

    pub fn sstv_force(&mut self, vis: u8, found: impl FnMut(Found)) {
        if self.state == POOL_OTHER {
            let arm = core::ptr::addr_of_mut!(self.inner.other).cast::<OtherArm>();
            // SAFETY: `POOL_OTHER` keeps `other.dec` live; disjoint from `sstv_rows`.
            unsafe { (*core::ptr::addr_of_mut!((*arm).dec)).sstv_force(vis, found) };
        }
    }

    pub fn busy(&self) -> bool {
        // SAFETY: `POOL_OTHER` keeps `other.dec` live.
        self.state == POOL_OTHER && unsafe { (*core::ptr::addr_of!(self.inner.other).cast::<OtherArm>()).dec.busy() }
    }

    #[inline]
    pub fn push(
        &mut self,
        block: &[i16],
        found: impl FnMut(Found),
        on_ft8_cand: fn(&uft8::Ft8StreamCand) -> bool,
        on_ft8_wf_ready: fn(),
    ) {
        match self.state {
            POOL_FT8 => push_ft8(unsafe { &mut self.inner.ft8 }, block, on_ft8_cand, on_ft8_wf_ready),
            POOL_OTHER => {
                let arm = core::ptr::addr_of_mut!(self.inner.other).cast::<OtherArm>();
                // SAFETY: borrows only `other.dec`, leaving `other.sstv_rows` disjoint for `write_sstv_row`.
                unsafe { (*core::ptr::addr_of_mut!((*arm).dec)).push(block, found) };
            }
            _ => {}
        }
    }

    /// Writes SSTV row `i & 3` when `POOL_OTHER` is active, touching only `state` and `sstv_rows` (disjoint from `dec`).
    ///
    /// # Safety
    /// `pool` must be valid, and access to `sstv_rows` must be serialised (e.g. inside `critical_section::with`).
    pub unsafe fn write_sstv_row(pool: *const Self, i: usize, px: &[u16; usstv::mode::WIDTH]) {
        if unsafe { core::ptr::addr_of!((*pool).state).read() } == POOL_OTHER {
            let rows = unsafe { (*core::ptr::addr_of!((*pool).inner.other).cast::<OtherArm>()).sstv_rows.get() };
            unsafe { (*rows)[i & 3] = *px };
        }
    }

    /// Reads SSTV row `i & 3` when `POOL_OTHER` is active, or zeros otherwise.
    ///
    /// # Safety
    /// `pool` must be valid, and access to `sstv_rows` must be serialised with [`Self::write_sstv_row`].
    pub unsafe fn read_sstv_row(pool: *const Self, i: u8) -> [u16; usstv::mode::WIDTH] {
        if unsafe { core::ptr::addr_of!((*pool).state).read() } == POOL_OTHER {
            let rows = unsafe { (*core::ptr::addr_of!((*pool).inner.other).cast::<OtherArm>()).sstv_rows.get() };
            unsafe { (*rows)[usize::from(i) & 3] }
        } else {
            [0; usstv::mode::WIDTH]
        }
    }
}

fn apply_ft8(d: &mut Ft8Decoder, cfg: Ft8DspCfg) {
    let mode_changed = d.cfg.mode != cfg.mode;
    let reset = mode_changed || d.cfg.band != cfg.band || d.cfg.seq != cfg.seq || d.cfg.center_hz != cfg.center_hz || d.cfg.invert != cfg.invert;
    d.cfg = cfg;
    d.wf_handed = false;
    if mode_changed {
        // SAFETY: both arms are `ManuallyDrop` with no destructor.
        unsafe { init_ft8_slot(core::ptr::addr_of_mut!(d.slot), cfg) };
        return;
    }
    match cfg.mode {
        Ft8Mode::Stream => {
            // SAFETY: Stream keeps the stream arm live.
            let rx = unsafe { &mut *d.slot.stream };
            if reset {
                rx.reset_in_place();
            }
            rx.set_invert_tones(cfg.invert);
        }
        Ft8Mode::Wide | Ft8Mode::Zoom => {
            // SAFETY: Wide/Zoom keeps the waterfall arm live.
            let rx = unsafe { &mut *d.slot.waterfall };
            if reset {
                rx.reset_in_place();
            }
            tune_waterfall(rx, cfg);
        }
    }
}

/// SAFETY: `slot` points to uninitialised or `ManuallyDrop` FT8 storage ready to be overwritten.
unsafe fn init_ft8_slot(slot: *mut Ft8Slot, cfg: Ft8DspCfg) {
    match cfg.mode {
        Ft8Mode::Stream => {
            let rx = unsafe { core::ptr::addr_of_mut!((*slot).stream).cast::<uft8::StreamReceiver>() };
            unsafe {
                core::ptr::write_bytes(rx.cast::<u8>(), 0, core::mem::size_of::<uft8::StreamReceiver>());
                (*rx).init_in_place();
                (*rx).set_invert_tones(cfg.invert);
            }
        }
        Ft8Mode::Wide | Ft8Mode::Zoom => {
            let rx = unsafe { core::ptr::addr_of_mut!((*slot).waterfall).cast::<uft8::WaterfallReceiver>() };
            unsafe {
                core::ptr::write_bytes(rx.cast::<u8>(), 0, core::mem::size_of::<uft8::WaterfallReceiver>());
                (*rx).init_in_place();
                tune_waterfall(&mut *rx, cfg);
            }
        }
    }
}

fn tune_waterfall(rx: &mut uft8::WaterfallReceiver, cfg: Ft8DspCfg) {
    let mode = if cfg.mode == Ft8Mode::Zoom { uft8::WaterfallMode::Zoom2x } else { uft8::WaterfallMode::Wide };
    rx.set_mode(mode);
    rx.set_center_hz(cfg.center_hz);
    rx.set_invert_tones(cfg.invert);
}

#[inline(never)]
fn push_ft8(
    d: &mut Ft8Decoder,
    block: &[i16],
    on_cand: fn(&uft8::Ft8StreamCand) -> bool,
    on_wf_ready: fn(),
) {
    match d.cfg.mode {
        Ft8Mode::Stream => {
            // SAFETY: Stream keeps the stream arm live.
            let rx = unsafe { &mut *d.slot.stream };
            rx.push_24k_candidates(block, on_cand);
        }
        Ft8Mode::Wide | Ft8Mode::Zoom => {
            // SAFETY: Wide/Zoom keeps the waterfall arm live.
            let rx = unsafe { &mut *d.slot.waterfall };
            rx.push_24k(block);
            if rx.hops() >= uft8::WF_HOPS as u16 && !d.wf_handed {
                d.wf_handed = true;
                on_wf_ready();
            }
        }
    }
}

/// A pager message's characters kept (DEC-4.5): the event log keeps a long page in up to four records of 64.
pub const PAGE_TEXT: usize = 240;
/// What ends a page cut at [`PAGE_TEXT`] (DEC-4.5), in place of the last three characters kept.
pub const PAGE_CUT: &[u8; 3] = b"...";
/// The largest capcode: POCSAG addresses are 21 bits.
pub const CAPCODE_MAX: u32 = (1 << 21) - 1;

/// A decoded page, crossing from the Radio task to the UI task (DEC-4, DEC-7): 248 bytes, two at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page {
    /// The 21-bit address (capcode).
    pub capcode: u32,
    pub baud: u16,
    /// Function bits, 0-3.
    pub function: u8,
    /// Read as numeric characters (else 7-bit text).
    pub numeric: bool,
    pub len: u8,
    pub text: [u8; PAGE_TEXT],
}

impl Page {
    /// A message's text, read the way it most likely is (DEC-4.1): as 7-bit characters when nine in ten of them are
    /// printable (the padding senders end with, NUL, ETX and EOT, left out), else as numeric digits. Function 0 is
    /// numeric by convention, so there a clean digit reading (digits, space, '-' and '.' only) still wins; but many
    /// networks send text on function 0 too (fire and CAD pages, the sigid test pages), and going by the function
    /// bits alone showed those as digits and U, [ and ]. A tone-only page has no text.
    pub fn from(m: &upocsag::Message) -> Page {
        let mut p = Page { capcode: m.address, baud: m.baud, function: m.function, numeric: false, len: 0, text: [0; PAGE_TEXT] };
        let (mut n, mut ok, mut pad) = (0usize, 0usize, 0usize);
        for c in m.alpha() {
            n += 1;
            let printable = (0x20..0x7F).contains(&c);
            ok += printable as usize;
            pad = if matches!(c, 0 | 3 | 4) { pad + 1 } else { 0 };
        }
        let n = n - pad.min(n); // the trailing padding isn't the message
        let digits = m.numeric().filter(|&c| c != b' ').all(|c| c.is_ascii_digit() || c == b'-' || c == b'.');
        let text = n > 0 && ok * 10 >= n * 9;
        // DEC-4.5: a character past PAGE_TEXT, other than the spaces numeric pages end padded with, means a cut
        let mut cut = false;
        let mut put = |c: u8| {
            if (p.len as usize) < PAGE_TEXT {
                p.text[p.len as usize] = c;
                p.len += 1;
            } else {
                cut |= c != b' ';
            }
        };
        // function 0 is numeric by convention: text only when the digits aren't clean; the others text first
        if text && (m.function != 0 || !digits) {
            m.alpha().filter(|c| (0x20..0x7F).contains(c)).for_each(&mut put);
        } else {
            p.numeric = true;
            m.numeric().for_each(&mut put);
        }
        if cut {
            p.text[PAGE_TEXT - PAGE_CUT.len()..].copy_from_slice(PAGE_CUT);
        }
        while p.len > 0 && p.text[p.len as usize - 1] == b' ' {
            p.len -= 1; // numeric pages end padded with spaces
        }
        p
    }

    pub fn text(&self) -> &[u8] {
        &self.text[..self.len as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page through the codec and back, as both kinds.
    #[test]
    fn page_text() {
        extern crate std;
        use std::vec::Vec;
        for (function, content, want, numeric) in [
            (3, upocsag::encode::Content::Alpha(b"STN 4 RESPOND HWY 417"), &b"STN 4 RESPOND HWY 417"[..], false),
            (0, upocsag::encode::Content::Numeric(b"5551234"), &b"5551234"[..], true),
            (0, upocsag::encode::Content::Numeric(b"0151-234.56"), &b"0151-234.56"[..], true),
            // DEC-4.1: text on function 0, as fire and CAD networks send it
            (0, upocsag::encode::Content::Alpha(b"STN 4 RESPOND HWY 417"), &b"STN 4 RESPOND HWY 417"[..], false),
            (0, upocsag::encode::Content::Alpha(b"THE QUICK BROWN FOX\x04\0\0"), &b"THE QUICK BROWN FOX"[..], false),
            // a short text page on function 3 stays text even where its digit reading would be clean
            (3, upocsag::encode::Content::Alpha(b"OK"), &b"OK"[..], false),
        ] {
            let mut words = Vec::new();
            upocsag::encode::encode(1_234_567, function, content, |w| words.push(w));
            let mut d: upocsag::decode::Decoder = upocsag::decode::Decoder::new();
            d.baud = 1200;
            let mut got = None;
            for w in words {
                if w == upocsag::SYNC {
                    d.sync(); // a batch starts
                } else {
                    d.word(w, |m| got = Some(Page::from(m)));
                }
            }
            d.end(|m| got = got.or(Some(Page::from(m))));
            let p = got.expect("decoded");
            assert_eq!((p.capcode, p.function, p.baud, p.numeric), (1_234_567, function, 1200, numeric));
            assert_eq!(p.text(), want);
        }
    }

    /// DEC-4.1: the recordings' text pages sent on function 0 (the sigid test page, a CAD fire page) show as text,
    /// as multimon-ng's alpha reading has them, through the same path the radio takes (upocsag's receiver, then
    /// [`Page::from`]). A missing recording is skipped.
    #[test]
    fn recorded_function_0_text_pages_read_as_text() {
        extern crate std;
        use std::vec::Vec;
        for (name, want) in [("sigid_1200", &b"THE QUICK BROWN FOX JUMPS OVER THE LAZY DOG 1234567890"[..]), ("sigid_1200_variant", b"FROM: sducad@fire.ca.gov")] {
            let Some(path) = ferrite_fuzzkit::testdata_file(&std::format!("pocsag/{name}.9600.wav")) else { continue };
            let (samples, rate) = ferrite_fuzzkit::read_wav(&path).expect("a wav");
            let mut rx: upocsag::Receiver = upocsag::Receiver::new(rate);
            let mut pages = Vec::new();
            for x in samples {
                rx.push(x, |m| pages.push(Page::from(m)));
            }
            rx.flush(|m| pages.push(Page::from(m)));
            let p = pages.iter().find(|p| p.function == 0 && p.len > 0).unwrap_or_else(|| panic!("{name}: a function 0 page"));
            assert!(!p.numeric && p.text().starts_with(want), "{name}: {:?}", std::string::String::from_utf8_lossy(p.text()));
        }
    }

    #[test]
    fn slot_size() {
        let dec = core::mem::size_of::<Decoder>();
        let pool = core::mem::size_of::<DecoderPool>();
        std::println!("decoder: {dec} B, pool: {pool} B");
        assert!(dec <= 10 * 1024);
        assert!(pool <= BUDGET);
    }

    /// ferrite#73: Off → FT8 Stream → Wide → Zoom → AFSK → Off, in place, with no 13 KiB temporary.
    #[test]
    fn ft8_switches_in_place() {
        use crate::msg::{DecoderKind, Ft8DspCfg, Ft8Mode};
        fn noop_cand(_: &uft8::Ft8StreamCand) -> bool {
            true
        }
        fn noop_wf() {}

        let mut pool = DecoderPool::new();
        let stream = Ft8DspCfg { mode: Ft8Mode::Stream, band: 2, center_hz: 1_500, invert: true, seq: 1 };
        pool.set_ft8(stream);
        assert!(pool.is_ft8());
        assert_eq!(pool.claim(), Claim::None);
        pool.push(&[0i16; 192], |_| {}, noop_cand, noop_wf);
        pool.set_ft8(Ft8DspCfg { mode: Ft8Mode::Wide, seq: 2, invert: false, ..stream });
        pool.push(&[0i16; 192], |_| {}, noop_cand, noop_wf);
        let (wf, handed) = pool.ft8_waterfall_mut().expect("wide waterfall");
        assert_eq!(wf.hops(), 0);
        assert!(!*handed);
        pool.push(&[0i16; 4_000], |_| {}, noop_cand, noop_wf);
        assert!(pool.ft8_waterfall_mut().expect("wide").0.hops() > 0);
        pool.set_ft8(Ft8DspCfg { mode: Ft8Mode::Wide, band: 2, center_hz: 800, seq: 2, invert: false });
        assert_eq!(pool.ft8_waterfall_mut().expect("wide").0.hops(), 0, "a new centre clears the waterfall");
        pool.set_ft8(Ft8DspCfg { mode: Ft8Mode::Zoom, center_hz: 1_200, seq: 3, ..stream });
        pool.push(&[0i16; 4_000], |_| {}, noop_cand, noop_wf);
        assert!(pool.ft8_waterfall_mut().expect("zoom").0.hops() > 0, "zoom capture advanced");
        pool.set_ft8(Ft8DspCfg { mode: Ft8Mode::Stream, seq: 4, ..stream });
        assert!(pool.ft8_waterfall_mut().is_none());
        pool.set(Claim::None, DecoderKind::Afsk);
        assert!(!pool.is_ft8());
        pool.push(&[0i16; 32], |_| {}, noop_cand, noop_wf);
        pool.set(Claim::None, DecoderKind::Off);
        assert_eq!(pool.claim(), Claim::None);
    }

    /// The other slots: Off takes audio and does nothing; DSC and AFSK decode nothing from silence.
    #[test]
    fn other_slots_on_silence() {
        let mut hits = 0;
        for mut d in [Decoder::Off, Decoder::dsc(), Decoder::afsk()] {
            d.push(&[0; 2400], |_| hits += 1);
        }
        assert_eq!(hits, 0);
    }

    /// A page of `content` through the codec and back, with the radio's decoder buffer ([`crate::pagerrx::PAGE_BYTES`]).
    fn round_trip(function: u8, content: upocsag::encode::Content) -> Page {
        extern crate std;
        use std::vec::Vec;
        let mut words = Vec::new();
        upocsag::encode::encode(42, function, content, |w| words.push(w));
        let mut d: upocsag::decode::Decoder<{ crate::pagerrx::PAGE_BYTES }> = upocsag::decode::Decoder::new();
        d.baud = 1200;
        let mut got = None;
        for w in words {
            if w == upocsag::SYNC {
                d.sync();
            } else {
                d.word(w, |m| got = Some(Page::from(m)));
            }
        }
        d.end(|m| got = got.or(Some(Page::from(m))));
        got.expect("decoded")
    }

    /// DEC-4.5: text pages of 64, 65, 150 and 240 characters are kept whole, through the radio's decoder buffer.
    #[test]
    fn dec_4_5_long_pages_kept_whole() {
        extern crate std;
        use std::vec::Vec;
        for n in [64usize, 65, 150, 240] {
            let text: Vec<u8> = (0..n).map(|i| if i % 7 == 6 && i + 1 < n { b' ' } else { b'A' + (i % 26) as u8 }).collect();
            let p = round_trip(3, upocsag::encode::Content::Alpha(&text));
            assert!(!p.numeric);
            assert_eq!(p.text(), &text[..], "{n} characters");
        }
    }

    /// DEC-4.5: a page longer than [`PAGE_TEXT`] keeps its first 237 characters and ends "...", text or numeric;
    /// a numeric page of exactly 240 digits is whole (its padding spaces past the end are no cut).
    #[test]
    fn dec_4_5_page_past_240_cut_and_marked() {
        extern crate std;
        use std::vec::Vec;
        let text: Vec<u8> = (0..300usize).map(|i| b'A' + (i % 26) as u8).collect();
        let p = round_trip(3, upocsag::encode::Content::Alpha(&text));
        assert_eq!(p.len as usize, PAGE_TEXT);
        assert_eq!(&p.text()[..PAGE_TEXT - 3], &text[..PAGE_TEXT - 3]);
        assert!(p.text().ends_with(PAGE_CUT));
        let digits: Vec<u8> = (0..300usize).map(|i| b'0' + (i % 10) as u8).collect();
        let p = round_trip(0, upocsag::encode::Content::Numeric(&digits));
        assert!(p.numeric && p.text().ends_with(PAGE_CUT) && p.text().starts_with(&digits[..PAGE_TEXT - 3]));
        let p = round_trip(0, upocsag::encode::Content::Numeric(&digits[..PAGE_TEXT]));
        assert_eq!(p.text(), &digits[..PAGE_TEXT]);
    }
}
