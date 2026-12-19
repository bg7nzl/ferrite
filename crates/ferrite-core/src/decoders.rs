//! The decoder slot. The radio runs one decoder at a time, so the active one lives in a single static of this
//! pool and every decoder shares its memory: the slot is as large as the largest. FT8/FT4 ([`esftx::Receiver`])
//! sits beside [`Decoder`] in [`DecoderPool`]; the budget below holds them.

use core::mem::ManuallyDrop;

use udsc::Receiver as Dsc;
use uafsk::Demodulator as Afsk;

use crate::msg::{FtxDspCfg, FtxMode, FtxProto};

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

/// Capture identities an FT4 candidate may still need after it is queued. One capture can emit
/// several candidates (one per station) but they all share `seq`, so the log needs one entry per
/// capture, not per candidate. The candidate queue is two deep and the UI holds at most one
/// candidate in its 8 ms decode slice, so three captures can be in flight; the rest is headroom
/// for a failed send being retried (which writes nothing) and a config flap.
pub const FT4_CAPTURE_LOG: usize = 8;

/// One applied FT4 capture: the `seq` stamped into its candidates, the full UTC slot, and the
/// capture's origin in milliseconds from that slot's boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ft4Capture {
    pub seq: u8,
    pub slot: u32,
    pub origin_ms: i32,
}

impl Ft4Capture {
    const EMPTY: Self = Self { seq: 0, slot: 0, origin_ms: 0 };
}

/// A small bounded log of applied FT4 captures, oldest first. Firmware records an entry only
/// after `DSP.try_send` succeeded, so a candidate is never resolved against a capture the DSP
/// did not accept. Resolution is by the candidate's own `seq`, never the current capture.
///
/// The receiver runs continuously across `seq`-only slot steps, so every candidate it produces
/// while running carries the `seq` of the capture that installed or last reset it. That capture
/// is the pinned anchor and is never evicted while it is the anchor; the other entries still
/// rotate oldest-first.
#[derive(Clone, Copy)]
pub struct Ft4CaptureLog {
    entries: [Ft4Capture; FT4_CAPTURE_LOG],
    len: u8,
    anchor: Option<u8>,
}

impl Ft4CaptureLog {
    #[must_use]
    pub const fn new() -> Self {
        Self { entries: [Ft4Capture::EMPTY; FT4_CAPTURE_LOG], len: 0, anchor: None }
    }

    fn put(&mut self, seq: u8, slot: u32, origin_ms: i32, preserve: Option<u8>) {
        let entry = Ft4Capture { seq, slot, origin_ms };
        let occupied = usize::from(self.len).min(FT4_CAPTURE_LOG);
        if let Some(at) = self.entries[..occupied].iter().position(|entry| entry.seq == seq) {
            self.entries[at] = entry;
            return;
        }
        if occupied < FT4_CAPTURE_LOG {
            self.entries[occupied] = entry;
            self.len = (occupied + 1) as u8;
            return;
        }
        // Full: drop the oldest entry that is neither the pinned anchor nor being preserved.
        let victim = self.entries[..occupied]
            .iter()
            .position(|entry| Some(entry.seq) != self.anchor && Some(entry.seq) != preserve)
            .or_else(|| self.entries[..occupied].iter().position(|entry| Some(entry.seq) != self.anchor))
            .unwrap_or(0);
        self.entries.copy_within(victim + 1..occupied, victim);
        self.entries[FT4_CAPTURE_LOG - 1] = entry;
    }

    /// Record a capture step that did not reset the receiver (a `seq`-only slot step). The pinned
    /// anchor is left untouched, even if a 256-slot wrap reuses its `seq`; the other entries
    /// still rotate oldest-first. A repeated non-anchor `seq` replaces its entry in place.
    pub fn record(&mut self, seq: u8, slot: u32, origin_ms: i32) {
        if self.anchor == Some(seq) {
            return;
        }
        self.put(seq, slot, origin_ms, None);
    }

    /// Record a capture that installed or reset the receiver, and pin it as the anchor. The old
    /// anchor stays resolvable for its already-queued candidates until normal eviction.
    pub fn set_anchor(&mut self, seq: u8, slot: u32, origin_ms: i32) {
        let previous = self.anchor;
        self.anchor = Some(seq);
        self.put(seq, slot, origin_ms, previous);
    }

    /// The receiver was released (or has not been installed); the next install is a new capture.
    pub fn clear_anchor(&mut self) {
        self.anchor = None;
    }

    /// The capture whose `seq` produced a candidate, or `None` when it is not in the log. There
    /// is deliberately no current/last-slot fallback: a missing identity is a firmware fault.
    #[must_use]
    pub fn resolve(&self, seq: u8) -> Option<Ft4Capture> {
        let occupied = usize::from(self.len).min(FT4_CAPTURE_LOG);
        self.entries[..occupied].iter().rev().find(|entry| entry.seq == seq).copied()
    }

    #[must_use]
    pub fn len(&self) -> u8 {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Default for Ft4CaptureLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether two FT4 configs select the same receiver: the programme, band, receiver mode, mixer
/// centre and inversion. `seq` and `freq_slope_c_hz_s` change per capture, so they must not
/// invalidate a candidate already queued from an earlier capture (PM-7). `None` is a released
/// slot, which is a real change for this purpose.
#[must_use]
pub fn ft4_same_receiver(a: Option<FtxDspCfg>, b: Option<FtxDspCfg>) -> bool {
    matches!((a, b), (Some(x), Some(y))
        if x.proto == FtxProto::Ft4 && y.proto == FtxProto::Ft4
            && x.band == y.band && x.mode == y.mode && x.center_hz == y.center_hz
            && x.invert == y.invert)
}

/// The full slot and origin of an FT4 capture, anchored to the `seq` the DSP was given. Normally
/// the phase at the reset is that slot, but if the boundary passed between choosing the config
/// and sending it, the command still carried the earlier `seq`; anchoring to `seq` keeps the
/// candidate's slot and its DT consistent instead of borrowing the now-current slot.
#[must_use]
pub fn ft4_capture_identity(utc_ms: u64, lead_ms: u64, seq: u8) -> (u32, i32) {
    let phase = crate::ftx_ft4::slot_phase(utc_ms.saturating_add(lead_ms));
    let (slot, boundary_ms) = if phase.slot as u8 == seq {
        (phase.slot, phase.boundary_ms)
    } else {
        (phase.slot.wrapping_sub(1), phase.boundary_ms.saturating_sub(crate::ftx_ft4::FT4_SLOT_MS))
    };
    (slot as u32, (utc_ms as i64 - boundary_ms as i64) as i32)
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

/// STRM and NRRW share the slot. NRRW is esftx's one-slot capture, about 800 Hz around the centre,
/// for FT8, FT4 and RS-44. The waterfall strip in STRM still comes from the streaming spectrum rows.
#[repr(C)]
union FtxRx {
    stream: ManuallyDrop<esftx::Receiver>,
    narrow: ManuallyDrop<esftx::NarrowReceiver>,
}

#[repr(C)]
struct FtxSlot {
    rx: FtxRx,
}

/// The settings the slot keeps for its receiver, packed into the eight bytes after [`FtxSlot`]
/// (ferrite#73: `DecoderPool` stays 13,304 B, so the full [`FtxDspCfg`] cannot live here).
#[derive(Clone, Copy, PartialEq, Eq)]
struct FtxCfg {
    /// Bits 0-1 [`FtxMode`], bit 2 `invert`, bit 3 FT4.
    flags: u8,
    band: u8,
    seq: u8,
    /// An NRRW capture handed to the UI task for `decode_step`.
    wf_handed: bool,
    center_hz: u16,
    freq_slope_c_hz_s: i16,
}

impl FtxCfg {
    const fn new(cfg: FtxDspCfg) -> Self {
        let flags = (cfg.mode as u8 & 0x03)
            | ((cfg.invert as u8) << 2)
            | ((cfg.proto as u8 & 0x01) << 3);
        Self { flags, band: cfg.band, seq: cfg.seq, wf_handed: false, center_hz: cfg.center_hz, freq_slope_c_hz_s: cfg.freq_slope_c_hz_s }
    }

    const fn proto(self) -> FtxProto {
        if self.flags & 0x08 != 0 {
            FtxProto::Ft4
        } else {
            FtxProto::Ft8
        }
    }

    const fn mode(self) -> FtxMode {
        if self.flags & 0x03 == 1 {
            FtxMode::Narrow
        } else {
            FtxMode::Stream
        }
    }

    const fn invert(self) -> bool {
        self.flags & 0x04 != 0
    }

    const fn dsp_cfg(self) -> FtxDspCfg {
        FtxDspCfg {
            mode: self.mode(),
            band: self.band,
            center_hz: self.center_hz,
            invert: self.invert(),
            seq: self.seq,
            proto: self.proto(),
            freq_slope_c_hz_s: self.freq_slope_c_hz_s,
        }
    }
}

struct FtxDecoder {
    slot: FtxSlot,
    cfg: FtxCfg,
}

const _: () = assert!(!core::mem::needs_drop::<FtxDecoder>());
/// The eight spare bytes the pool leaves after [`FtxSlot`]: the packed settings must not outgrow them.
const _: () = assert!(core::mem::size_of::<FtxCfg>() == 8);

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
    ftx: ManuallyDrop<FtxDecoder>,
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

    pub fn is_ftx(&self) -> bool {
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

    /// Install or retune FT8 or FT4 in place with no 13 KB stack temporary (ferrite#73).
    #[inline(never)]
    pub fn set_ftx(&mut self, cfg: FtxDspCfg) {
        let p = core::ptr::addr_of_mut!(self.inner.ftx).cast::<FtxDecoder>();
        let next = FtxCfg::new(cfg);
        if self.state == POOL_FT8 {
            // SAFETY: `POOL_FT8` keeps `ftx` initialised and active.
            apply_ftx(unsafe { &mut *p }, cfg, next);
            return;
        }
        // SAFETY: neither arm needs drop; initialise `ftx` field by field in place before setting `POOL_FT8`.
        unsafe {
            core::ptr::addr_of_mut!((*p).cfg).write(next);
            init_ftx_slot(core::ptr::addr_of_mut!((*p).slot), cfg);
        }
        self.state = POOL_FT8;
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
        on_ftx_cand: fn(&esftx::Candidate),
    ) {
        match self.state {
            POOL_FT8 => push_ftx(unsafe { &mut self.inner.ftx }, block, on_ftx_cand),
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

    /// NRRW is installed and its capture is waiting for the UI task.
    pub fn ftx_wants_decode(&self) -> bool {
        self.state == POOL_FT8 && unsafe { (*core::ptr::addr_of!(self.inner.ftx).cast::<FtxDecoder>()).cfg.wf_handed }
    }

    /// Freeze an NRRW capture so the UI task can decode it. False when the slot is not NRRW,
    /// or the handoff was already taken.
    pub fn ftx_hand_off(&mut self) -> bool {
        if self.state != POOL_FT8 {
            return false;
        }
        // SAFETY: `POOL_FT8` keeps `ftx` initialised.
        let d = unsafe { &mut *core::ptr::addr_of_mut!(self.inner.ftx).cast::<FtxDecoder>() };
        if d.cfg.mode() != FtxMode::Narrow || d.cfg.wf_handed {
            return false;
        }
        d.cfg.wf_handed = true;
        true
    }

    /// The NRRW receiver. The DSP task must not [`Self::push`] while the UI task holds this borrow.
    pub fn ftx_narrow_mut(&mut self) -> Option<&mut esftx::NarrowReceiver> {
        if self.state != POOL_FT8 {
            return None;
        }
        // SAFETY: `POOL_FT8` keeps `ftx` initialised. The narrow arm is live only in NRRW.
        let d = unsafe { &mut *core::ptr::addr_of_mut!(self.inner.ftx).cast::<FtxDecoder>() };
        if d.cfg.mode() != FtxMode::Narrow {
            return None;
        }
        Some(unsafe { &mut *core::ptr::addr_of_mut!(d.slot.rx.narrow).cast::<esftx::NarrowReceiver>() })
    }

    /// After the UI task finishes an NRRW decode: clear the handoff and open the next capture.
    pub fn ftx_resume_narrow(&mut self) {
        if self.state != POOL_FT8 {
            return;
        }
        // SAFETY: `POOL_FT8` keeps `ftx` initialised. Resume only touches the live narrow arm.
        let d = unsafe { &mut *core::ptr::addr_of_mut!(self.inner.ftx).cast::<FtxDecoder>() };
        if d.cfg.mode() != FtxMode::Narrow {
            return;
        }
        let cfg = d.cfg.dsp_cfg();
        d.cfg.wf_handed = false;
        unsafe {
            (*core::ptr::addr_of_mut!(d.slot.rx.narrow).cast::<esftx::NarrowReceiver>()).reset(esftx_config(cfg), cfg.center_hz);
        }
    }
}

fn esftx_config(cfg: FtxDspCfg) -> esftx::Config {
    let mode = if cfg.proto == FtxProto::Ft4 { esftx::Mode::Ft4 } else { esftx::Mode::Ft8 };
    esftx::Config {
        mode,
        rate: esftx::SampleRate::Hz24000,
        drift_hz_s: f32::from(cfg.freq_slope_c_hz_s) / 100.0,
        inverted: cfg.invert,
        capture: u32::from(cfg.seq),
    }
}

fn apply_ftx(d: &mut FtxDecoder, cfg: FtxDspCfg, next: FtxCfg) {
    // STRM and NRRW are different arms. A switch zero-fills the new one; `reset` on the old
    // bytes would read the wrong receiver. The shared predicate is the one the UI uses to
    // decide whether the anchor moves.
    let switch = d.cfg.mode() != next.mode();
    let reset = cfg.resets_receiver(Some(d.cfg.dsp_cfg()));
    d.cfg = next;
    if switch {
        // SAFETY: both arms are `ManuallyDrop` with no destructor.
        unsafe { init_ftx_slot(core::ptr::addr_of_mut!(d.slot), cfg) };
        return;
    }
    if reset {
        reset_ftx(d, cfg);
    }
}

fn reset_ftx(d: &mut FtxDecoder, cfg: FtxDspCfg) {
    match d.cfg.mode() {
        FtxMode::Narrow => unsafe {
            (*core::ptr::addr_of_mut!(d.slot.rx.narrow).cast::<esftx::NarrowReceiver>()).reset(esftx_config(cfg), cfg.center_hz);
        },
        FtxMode::Stream => unsafe {
            (*core::ptr::addr_of_mut!(d.slot.rx.stream).cast::<esftx::Receiver>()).reset(esftx_config(cfg));
        },
    }
}

/// SAFETY: `slot` points to uninitialised or `ManuallyDrop` storage ready to be overwritten.
/// Zero the bytes, then `reset`. `Receiver::new` or `NarrowReceiver::new` would put a second
/// 13 KiB temporary on the stack.
unsafe fn init_ftx_slot(slot: *mut FtxSlot, cfg: FtxDspCfg) {
    match cfg.mode {
        FtxMode::Narrow => {
            let rx = unsafe { core::ptr::addr_of_mut!((*slot).rx.narrow).cast::<esftx::NarrowReceiver>() };
            unsafe {
                core::ptr::write_bytes(rx.cast::<u8>(), 0, core::mem::size_of::<esftx::NarrowReceiver>());
                (*rx).reset(esftx_config(cfg), cfg.center_hz);
            }
        }
        FtxMode::Stream => {
            let rx = unsafe { core::ptr::addr_of_mut!((*slot).rx.stream).cast::<esftx::Receiver>() };
            unsafe {
                core::ptr::write_bytes(rx.cast::<u8>(), 0, core::mem::size_of::<esftx::Receiver>());
                (*rx).reset(esftx_config(cfg));
            }
        }
    }
}

#[inline(never)]
fn narrow_row(first_hz: f32, step_hz: f32, levels: &[i8]) {
    crate::wfdisp::emit_spectrum(first_hz, step_hz, levels);
}

fn push_ftx(d: &mut FtxDecoder, block: &[i16], on_cand: fn(&esftx::Candidate)) {
    if d.cfg.mode() == FtxMode::Narrow {
        // Capture only. Search and LDPC run on the UI task after the handoff. A full slot
        // stops accepting samples; the flag tells the DSP task to lend the receiver across.
        if d.cfg.wf_handed {
            return;
        }
        // SAFETY: NRRW keeps the narrow arm live.
        let rx = unsafe { &mut *core::ptr::addr_of_mut!(d.slot.rx.narrow).cast::<esftx::NarrowReceiver>() };
        let used = rx.push_with_spectrum(block, narrow_row);
        if !block.is_empty() && used < block.len() {
            d.cfg.wf_handed = true;
        }
        return;
    }
    // The callback only copies a candidate out of the audio path. The spectrum row is the
    // receiver's own; the display folds those levels onto columns and does not quantize again.
    // SAFETY: STRM keeps the stream arm live.
    let rx = unsafe { &mut *core::ptr::addr_of_mut!(d.slot.rx.stream).cast::<esftx::Receiver>() };
    rx.push_with_spectrum(block, |cand| on_cand(&cand), |spec| {
        crate::wfdisp::emit_spectrum(spec.first_hz, spec.step_hz, spec.levels);
    });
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

    fn ft4_cfg() -> FtxDspCfg {
        FtxDspCfg {
            mode: FtxMode::Stream,
            band: 26,
            center_hz: 1_500,
            invert: false,
            seq: 5,
            proto: FtxProto::Ft4,
            freq_slope_c_hz_s: 500,
        }
    }

    /// PM-6/10: a candidate's `seq` resolves to the full slot and origin of the capture that
    /// produced it. A reused `seq` replaces its entry; an absent `seq` has no fallback.
    #[test]
    fn pre_f02_capture_log_maps_seq_to_full_slot_and_origin() {
        let mut log = Ft4CaptureLog::new();
        assert_eq!(log.resolve(7), None, "an unrecorded capture must not resolve");
        log.record(7, 300, -990);
        log.record(8, 301, -980);
        assert_eq!(log.resolve(7), Some(Ft4Capture { seq: 7, slot: 300, origin_ms: -990 }));
        assert_eq!(log.resolve(8), Some(Ft4Capture { seq: 8, slot: 301, origin_ms: -980 }));
        assert_eq!(log.resolve(9), None, "no fallback to the latest capture");
        // A repeated seq (a retry or reuse after the 256-slot u8 wrap) replaces in place.
        log.record(7, 556, -970);
        assert_eq!(log.resolve(7), Some(Ft4Capture { seq: 7, slot: 556, origin_ms: -970 }));
        assert_eq!(log.len(), 2, "a repeated seq must not grow the log");
        // Capacity: only the most recent FT4_CAPTURE_LOG captures stay resolvable.
        for i in 0..FT4_CAPTURE_LOG as u8 {
            log.record(100 + i, 400 + u32::from(i), -900);
        }
        assert_eq!(log.len(), FT4_CAPTURE_LOG as u8);
        assert_eq!(log.resolve(7), None, "the oldest capture was evicted");
        assert_eq!(log.resolve(8), None, "the next oldest capture was evicted");
        assert_eq!(log.resolve(107), Some(Ft4Capture { seq: 107, slot: 407, origin_ms: -900 }));
    }

    /// B-1: the receiver's anchor capture is never evicted by seq-only slot steps (even across
    /// more than [`FT4_CAPTURE_LOG`] steps and a 256-slot `seq` wrap), while the other entries
    /// still rotate. A reset moves the anchor; clearing lets the old anchor evict normally.
    #[test]
    fn ft4_capture_log_pins_anchor_and_rotates_the_rest() {
        let anchor = Ft4Capture { seq: 5, slot: 100, origin_ms: -995 };
        let mut log = Ft4CaptureLog::new();
        log.set_anchor(anchor.seq, anchor.slot, anchor.origin_ms);
        for i in 0..20u32 {
            let seq = anchor.seq.wrapping_add((i + 1) as u8);
            log.record(seq, 101 + i, -980);
            assert_eq!(log.resolve(anchor.seq), Some(anchor), "anchor stays after {i} seq-only records");
        }
        // A wrap that reuses the anchor's seq on a non-reset step must not overwrite the anchor.
        log.record(anchor.seq, 999, 999);
        assert_eq!(log.resolve(anchor.seq), Some(anchor), "seq reuse must not replace the anchor");
        // The other entries still rotate: the most recent non-anchor seqs resolve, older ones evict.
        assert_eq!(log.len(), FT4_CAPTURE_LOG as u8);
        assert_eq!(log.resolve(25).map(|c| c.slot), Some(101 + 19), "newest non-anchor survives");
        // The oldest non-anchor entries were evicted (the log stays bounded).
        let resolvable_non_anchor = (1..=30u8).filter(|&s| s != anchor.seq && log.resolve(s).is_some()).count();
        assert_eq!(resolvable_non_anchor, FT4_CAPTURE_LOG - 1);

        // A reset moves the anchor to the new capture; the old anchor is still resolvable now.
        let next = Ft4Capture { seq: 77, slot: 200, origin_ms: -990 };
        log.set_anchor(next.seq, next.slot, next.origin_ms);
        assert_eq!(log.resolve(next.seq), Some(next), "new anchor resolves");
        assert_eq!(log.resolve(anchor.seq), Some(anchor), "old anchor stays for queued candidates");
        for i in 0..(FT4_CAPTURE_LOG as u32 + 2) {
            log.record(90u8.wrapping_add(i as u8), 300 + i, 0);
            assert_eq!(log.resolve(next.seq), Some(next), "new anchor stays across {i} records");
        }

        // Release clears the anchor, so nothing is pinned against eviction any more.
        log.clear_anchor();
        for i in 0..(FT4_CAPTURE_LOG as u32 + 2) {
            log.record(200u8.wrapping_add(i as u8), 500 + i, 0);
        }
        assert_eq!(log.resolve(next.seq), None, "a cleared anchor can evict");
    }

    /// B-1: the shared reset predicate `FtxDspCfg::resets_receiver` (used by both the DSP's
    /// `apply_ftx` and the UI's anchor decision) matches `apply_ftx`'s field set exactly.
    #[test]
    fn ftx_receiver_reset_predicate_matches_apply_ftx() {
        let base = ft4_cfg();
        assert!(base.resets_receiver(None), "first install / after release resets");
        assert!(!base.resets_receiver(Some(base)), "the same config does not reset");

        // Stream keeps counting across a seq step. NRRW is a different receiver.
        for same in [
            FtxDspCfg { seq: base.seq.wrapping_add(1), ..base },
            FtxDspCfg { seq: base.seq.wrapping_add(9), ..base },
        ] {
            assert!(!same.resets_receiver(Some(base)), "{same:?} does not reset the receiver");
        }
        let narrow = FtxDspCfg { mode: FtxMode::Narrow, ..base };
        assert!(narrow.resets_receiver(Some(base)), "STRM to NRRW installs the other receiver");
        assert!(FtxDspCfg { seq: narrow.seq.wrapping_add(1), ..narrow }.resets_receiver(Some(narrow)), "a narrow slot starts a capture");
        assert!(
            !FtxDspCfg { freq_slope_c_hz_s: narrow.freq_slope_c_hz_s + 1, ..narrow }.resets_receiver(Some(narrow)),
            "a slope tick must not restart an NRRW capture"
        );

        // Reset changes: exactly apply_ftx's proto/band/center_hz/invert/freq_slope fields.
        for changed in [
            FtxDspCfg { proto: FtxProto::Ft8, ..base },
            FtxDspCfg { band: base.band + 1, ..base },
            FtxDspCfg { center_hz: base.center_hz + 100, ..base },
            FtxDspCfg { invert: !base.invert, ..base },
            FtxDspCfg { freq_slope_c_hz_s: base.freq_slope_c_hz_s + 1, ..base },
        ] {
            assert!(changed.resets_receiver(Some(base)), "{changed:?} must reset");
        }
        // A slope change is a receiver reset even though PM-7 keeps queued candidates across it.
        let slope = FtxDspCfg { freq_slope_c_hz_s: base.freq_slope_c_hz_s + 200, seq: base.seq + 1, ..base };
        assert!(ft4_same_receiver(Some(base), Some(slope)));
        assert!(slope.resets_receiver(Some(base)));
    }

    /// PM-7/8: a per-capture `seq` or slope step keeps the queued candidate, and its own `seq`
    /// still resolves to the capture it came from rather than the new one.
    #[test]
    fn pre_f02_slope_and_seq_steps_do_not_drop_queued_candidates() {
        let before = ft4_cfg();
        let after = FtxDspCfg { seq: before.seq + 1, freq_slope_c_hz_s: before.freq_slope_c_hz_s + 200, ..before };
        assert!(ft4_same_receiver(Some(before), Some(after)), "a seq/slope step is not a receiver change");
        let mut log = Ft4CaptureLog::new();
        log.record(before.seq, 100, -990);
        log.record(after.seq, 101, -980);
        // The candidate was produced by `before`; its own seq must not be re-signed with `after`.
        assert_eq!(log.resolve(before.seq), Some(Ft4Capture { seq: before.seq, slot: 100, origin_ms: -990 }));
        assert_eq!(log.resolve(after.seq), Some(Ft4Capture { seq: after.seq, slot: 101, origin_ms: -980 }));
        assert_ne!(before.seq & 1, after.seq & 1, "the step crosses the slot parity");
    }

    /// PM-7: a real proto/band/mode/centre/invert change still drops queued candidates.
    #[test]
    fn pre_f02_real_receiver_change_keeps_existing_drop_semantics() {
        let base = ft4_cfg();
        for changed in [
            FtxDspCfg { band: base.band + 1, ..base },
            FtxDspCfg { mode: FtxMode::Narrow, ..base },
            FtxDspCfg { center_hz: base.center_hz + 100, ..base },
            FtxDspCfg { invert: !base.invert, ..base },
            FtxDspCfg { proto: FtxProto::Ft8, ..base },
        ] {
            assert!(!ft4_same_receiver(Some(base), Some(changed)), "{changed:?} must drop queued candidates");
        }
        assert!(!ft4_same_receiver(Some(base), None), "a released slot drops them");
        assert!(!ft4_same_receiver(None, None), "a released slot has no capture to keep");
    }

    /// PM-8/10: a failed command records nothing and does not re-sign the queued candidate;
    /// only the successful retry adds the new capture.
    #[test]
    fn pre_f02_send_failure_and_async_reset_preserve_capture_identity() {
        let mut log = Ft4CaptureLog::new();
        let applied = ft4_cfg();
        // Capture 5 is applied and its candidate is queued.
        log.record(applied.seq, 100, -990);
        // A new config (seq 6) is chosen but DSP.try_send fails: no entry is written and the
        // applied receiver is still capture 5, so the keep decision sees no change.
        let requested = FtxDspCfg { seq: 6, center_hz: applied.center_hz + 100, ..applied };
        assert!(!ft4_same_receiver(Some(applied), Some(requested)), "the request would be a real change");
        assert_eq!(log.resolve(6), None, "a failed send must not create an identity");
        assert!(ft4_same_receiver(Some(applied), Some(applied)), "the applied receiver did not change");
        // The queued candidate still resolves to capture 5, not to the requested 6.
        assert_eq!(log.resolve(applied.seq).map(|c| c.slot), Some(100));
        // The retry succeeds; only then is capture 6 recorded, and capture 5 still resolves.
        let retried = FtxDspCfg { seq: 6, ..applied };
        log.record(retried.seq, 101, -980);
        assert_eq!(log.resolve(applied.seq).map(|c| c.slot), Some(100));
        assert_eq!(log.resolve(retried.seq).map(|c| c.slot), Some(101));
        // A receiver that has since applied seq 6 does not re-sign the seq-5 candidate.
        assert_eq!(log.resolve(applied.seq).map(|c| c.slot), Some(100));
    }

    /// PM-6/10: the identity is anchored to the seq the DSP was given even if the boundary
    /// passed between choosing the config and sending it.
    #[test]
    fn pre_f02_capture_identity_anchors_to_the_applied_seq() {
        assert_eq!(ft4_capture_identity(14_005, 1_000, 2), (2, -995));
        assert_eq!(ft4_capture_identity(15_007, 1_000, 1), (1, 7_507));
    }

    /// ferrite#73: Off → FT8 → a retune → FT4 → AFSK → Off, in place, with no 13 KiB temporary.
    /// A `seq` bump alone does not reset the receiver.
    #[test]
    fn ftx_switches_in_place() {
        use crate::msg::{DecoderKind, FtxDspCfg, FtxMode};
        fn noop_cand(_: &esftx::Candidate) {}

        let mut pool = DecoderPool::new();
        let stream = FtxDspCfg { mode: FtxMode::Stream, band: 2, center_hz: 1_500, invert: true, seq: 1, proto: crate::msg::FtxProto::Ft8, freq_slope_c_hz_s: 0 };
        pool.set_ftx(stream);
        assert!(pool.is_ftx());
        assert_eq!(pool.claim(), Claim::None);
        pool.push(&[0i16; 192], |_| {}, noop_cand);
        pool.set_ftx(FtxDspCfg { seq: 2, ..stream });
        pool.push(&[0i16; 192], |_| {}, noop_cand);
        pool.set_ftx(FtxDspCfg { center_hz: 800, seq: 3, invert: false, ..stream });
        pool.set_ftx(FtxDspCfg { mode: FtxMode::Narrow, center_hz: 1_200, seq: 4, ..stream });
        pool.push(&[0i16; 192], |_| {}, noop_cand);
        assert!(pool.ftx_hand_off());
        assert!(pool.ftx_wants_decode());
        pool.ftx_resume_narrow();
        assert!(!pool.ftx_wants_decode());
        pool.set_ftx(FtxDspCfg { proto: crate::msg::FtxProto::Ft4, freq_slope_c_hz_s: 120, seq: 5, ..stream });
        pool.push(&[0i16; 192], |_| {}, noop_cand);
        pool.set(Claim::None, DecoderKind::Afsk);
        assert!(!pool.is_ftx());
        pool.push(&[0i16; 32], |_| {}, noop_cand);
        pool.set(Claim::None, DecoderKind::Off);
        assert_eq!(pool.claim(), Claim::None);
        assert!(core::mem::size_of::<esftx::Receiver>() <= BUDGET);
    }

    /// FT4 in the shared slot: 24 kHz PCM through [`DecoderPool::push`] yields a candidate the
    /// thread-side decoder accepts. A later `seq` bump keeps the same receiver.
    #[test]
    fn ft4_runs_in_the_shared_slot() {
        extern crate std;
        use std::sync::Mutex;
        use std::vec::Vec;
        use crate::msg::FtxProto;

        static CANDS: Mutex<Vec<esftx::Candidate>> = Mutex::new(Vec::new());
        fn collect(cand: &esftx::Candidate) {
            CANDS.lock().unwrap().push(*cand);
        }

        let payload = esftx::Payload::pack("CQ BG7NZL OL63").expect("message");
        let tones = payload.ft4_tones();
        const FS: f64 = 24_000.0;
        const SYMBOL: f64 = 0.048;
        let start = 0.5f64;
        let mut pcm = std::vec![0i16; (8.0 * FS) as usize];
        let mut phase = 0.0f64;
        for (i, sample) in pcm.iter_mut().enumerate() {
            let rel = i as f64 / FS - start;
            if (0.0..tones.len() as f64 * SYMBOL).contains(&rel) {
                let tone = tones[(rel / SYMBOL) as usize];
                let hz = 1_200.0 + f64::from(tone) * (1000.0 / 48.0);
                phase += 2.0 * core::f64::consts::PI * hz / FS;
                *sample = (8_000.0 * phase.sin()) as i16;
            }
        }

        let mut pool = DecoderPool::new();
        let cfg = FtxDspCfg { mode: FtxMode::Stream, band: 2, center_hz: 1_500, invert: false, seq: 1, proto: FtxProto::Ft4, freq_slope_c_hz_s: 0 };
        pool.set_ftx(cfg);
        CANDS.lock().unwrap().clear();
        for chunk in pcm.chunks(192) {
            pool.push(chunk, |_| {}, collect);
        }
        let cands = std::mem::take(&mut *CANDS.lock().unwrap());
        assert!(!cands.is_empty(), "no FT4 candidates");
        let mut decoder = esftx::Decoder::new();
        let heard = cands.iter().find_map(|cand| decoder.decode(cand, 20));
        let heard = heard.expect("no CRC-checked FT4 decode");
        assert_eq!(heard.to_bytes(), payload.to_bytes());
        pool.set_ftx(FtxDspCfg { seq: 2, ..cfg });
        assert!(pool.is_ftx());
    }

    /// B-1: a continuous FT4 receiver fed 16 consecutive slots keeps its capture anchor and
    /// produces a candidate in every slot whose `capture` resolves to that anchor; the candidate's
    /// start time attributes it to its own later slot, not the anchor's. A real receiver change
    /// (band) resets the receiver and stamps the new seq instead.
    #[test]
    fn ft4_continuous_receiver_keeps_anchor_across_sixteen_slots() {
        extern crate std;
        use std::sync::Mutex;
        use std::vec::Vec;
        use crate::msg::FtxProto;

        static CANDS: Mutex<Vec<esftx::Candidate>> = Mutex::new(Vec::new());
        fn collect(cand: &esftx::Candidate) {
            CANDS.lock().unwrap().push(*cand);
        }

        let payload = esftx::Payload::pack("CQ BG7NZL OL63").expect("message");
        let want = payload.to_bytes();
        let tones = payload.ft4_tones();
        const FS: f64 = 24_000.0;
        const SYMBOL_S: f64 = 0.048;
        const CHUNK_MS: usize = 7_500;
        // The anchor capture began 995 ms before its slot boundary (origin -995); a frame starting
        // at the nominal +0.5 s of each slot starts 1495 ms into each chunk, then every 7.5 s.
        const FRAME_AT_MS: usize = 1_495;
        let mut chunk = std::vec![0i16; CHUNK_MS * 24];
        let start = FRAME_AT_MS as f64 / 1000.0;
        let mut phase = 0.0f64;
        for (i, sample) in chunk.iter_mut().enumerate() {
            let rel = i as f64 / FS - start;
            if (0.0..tones.len() as f64 * SYMBOL_S).contains(&rel) {
                let tone = tones[(rel / SYMBOL_S) as usize];
                let hz = 1_200.0 + f64::from(tone) * (1000.0 / 48.0);
                phase += 2.0 * core::f64::consts::PI * hz / FS;
                *sample = (8_000.0 * phase.sin()) as i16;
            }
        }

        let mut pool = DecoderPool::new();
        let anchor_cfg = FtxDspCfg {
            mode: FtxMode::Stream,
            band: 2,
            center_hz: 1_500,
            invert: false,
            seq: 2,
            proto: FtxProto::Ft4,
            freq_slope_c_hz_s: 0,
        };
        let (anchor_slot, anchor_origin) = ft4_capture_identity(14_005, 1_000, anchor_cfg.seq);
        assert_eq!((anchor_slot, anchor_origin), (2, -995));
        let anchor = Ft4Capture { seq: anchor_cfg.seq, slot: anchor_slot, origin_ms: anchor_origin };
        let mut log = Ft4CaptureLog::new();
        pool.set_ftx(anchor_cfg);
        log.set_anchor(anchor.seq, anchor.slot, anchor.origin_ms);

        let mut decoder = esftx::Decoder::new();
        let mut prev_cfg = anchor_cfg;
        for k in 0..16u32 {
            if k > 0 {
                // A seq-only slot step: the DSP must not reset the receiver and the log's anchor
                // must not move or be evicted.
                let step = FtxDspCfg { seq: anchor_cfg.seq.wrapping_add(k as u8), ..anchor_cfg };
                assert!(!step.resets_receiver(Some(prev_cfg)), "seq-only step must not reset");
                pool.set_ftx(step);
                log.record(step.seq, anchor_slot + k, anchor_origin);
                prev_cfg = step;
            }
            CANDS.lock().unwrap().clear();
            for block in chunk.chunks(192) {
                pool.push(block, |_| {}, collect);
            }
            let cands = std::mem::take(&mut *CANDS.lock().unwrap());
            assert!(!cands.is_empty(), "slot {k} produced no candidates");
            for cand in &cands {
                // Every candidate from the running receiver carries the anchor's seq and resolves.
                let seq = u8::try_from(cand.capture).expect("capture fits the seq");
                assert_eq!(log.resolve(seq), Some(anchor), "slot {k}: candidate capture resolves to anchor");
                assert_eq!(cand.capture, u32::from(anchor.seq), "slot {k}: receiver stays on the anchor seq");
            }
            let decoded = cands.iter().find_map(|cand| {
                let h = decoder.decode(cand, 20)?;
                (h.to_bytes() == want).then_some(*cand)
            });
            let cand = decoded.unwrap_or_else(|| panic!("slot {k}: no decoded candidate"));
            let abs = i64::from(anchor.origin_ms) + cand.start_ms;
            let slot = u64::from(anchor.slot) + abs.div_euclid(7_500) as u64;
            let dt_ms = abs.rem_euclid(7_500) - 500;
            assert_eq!(slot, u64::from(anchor.slot + k), "slot {k}: attributed to its own slot");
            assert!(dt_ms.abs() <= 100, "slot {k}: nominal timing, dt_ms = {dt_ms}");
        }

        // A real change (band) resets the receiver: the next candidate carries the new seq.
        let reset_cfg = FtxDspCfg { band: anchor_cfg.band + 1, seq: 30, ..anchor_cfg };
        assert!(reset_cfg.resets_receiver(Some(prev_cfg)));
        pool.set_ftx(reset_cfg);
        let reset_anchor = Ft4Capture { seq: reset_cfg.seq, slot: 100, origin_ms: -995 };
        log.set_anchor(reset_anchor.seq, reset_anchor.slot, reset_anchor.origin_ms);
        CANDS.lock().unwrap().clear();
        for block in chunk.chunks(192) {
            pool.push(block, |_| {}, collect);
        }
        let cands = std::mem::take(&mut *CANDS.lock().unwrap());
        assert!(!cands.is_empty(), "the reset receiver produced no candidates");
        for cand in &cands {
            let seq = u8::try_from(cand.capture).expect("capture fits the seq");
            assert_eq!(log.resolve(seq), Some(reset_anchor), "reset candidate resolves to the new anchor");
        }
        let cand = cands
            .iter()
            .find_map(|cand| {
                let h = decoder.decode(cand, 20)?;
                (h.to_bytes() == want).then_some(*cand)
            })
            .expect("reset slot: no decoded candidate");
        assert_eq!(cand.capture, 30, "a band change resets capture to the new seq");
        let abs = i64::from(reset_anchor.origin_ms) + cand.start_ms;
        assert_eq!(u64::from(reset_anchor.slot) + abs.div_euclid(7_500) as u64, u64::from(reset_anchor.slot));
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
