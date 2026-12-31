//! DSP: audio from ADC1 (PA2, the BK4829s' EARO) through the 4:1 step into the one decoder slot, and AFSK out
//! of DAC1 (APRS-1, APRS-14; roadmap 2f, 5b, 5c). Runs on its own interrupt executor, above the Radio task's (decision 357).
//!
//! - **Receive:** while a decoder runs, the capture runs ([`hal::audio`]); each 8 ms half goes through
//!   [`Decim`] to the slot. An AFSK frame with a good CRC goes to the UI task's APRS task through [`APRS_RX`].
//! - **One slot (DEC-18):** the APRS task asks for AFSK; APRS mode gives it slot C. Background jobs on watched
//!   slots (roadmap 6f) will share it more finely.
//! - **Transmit:** the UI task keys slot C, then hands a frame to [`AFSK_TX`]; it is played from TX delay's
//!   flags to the end (the flags cover the key-up), PC12 high meanwhile, and [`AFSK_DONE`] says it's out so the
//!   UI task unkeys. Receiving pauses while it plays.
//! - **Transmit test (TERM-33, TERM-34, the tx-bench build; TERM-38):** the Radio task, after a PTT key-up with `txtest` armed,
//!   signals [`TXTEST`] with the generator to play (a test signal at the arming's level, made a sample at a time:
//!   [`ferrite_core::txtest::Gen`]); a new generator while one plays takes over at the next half (the suite's
//!   steps, DAC1 running throughout); None at the release stops it. Receiving pauses while it plays, as for AFSK.

use crate::chan::DSP;
use crate::hal::{adc, audio, clock};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering::{Acquire, Relaxed, Release}};
use embassy_futures::select::{select, select4, Either, Either4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as M;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use ferrite_app::aprs_live::FRAME_MAX;
use ferrite_core::audio::{afsk_tx_at, burst_bits, to_dac, uafsk, Decim, TxBits, BLOCK_DAC, BLOCK_IN, BLOCK_OUT, BURST_MAX};
use ferrite_core::decoders::{Claim, DecoderPool, Found, FTX_CAND_QUEUE};
use ferrite_core::msg::{DecoderKind, DspCmd, FtxDspCfg, FtxMode};
use ferrite_core::slot::{SendTag, SlotOwner, SlotPhase, SlotStatus};

/// An AX.25 frame without its FCS, as the demodulator gives it and the modulator takes it.
#[derive(Clone, Copy)]
pub struct Frame {
    pub len: u16,
    /// Transmit: the flags ahead of it, in 10 ms (KISS's TX delay; 30 = 300 ms, KISS-2's default).
    pub txdelay_10ms: u8,
    /// Transmit: FX.25 check bytes (16, 32, 64), or 0 for plain AX.25 (APRS-45).
    pub fx25: u8,
    /// Transmit: the AFSK level (APRS-49: 0 Low, 1 Mid, 2 High).
    pub level: u8,
    pub b: [u8; FRAME_MAX],
}

impl Frame {
    pub fn bytes(&self) -> &[u8] {
        &self.b[..self.len as usize]
    }
}

/// KISS-14 (decision 516): what one key-up sends: one frame (ours, or a KISS client's), or a KISS client's frames
/// back to back, each after its 2-byte length (`ferrite_core::audio::burst_push`), [`BURST_MAX`] bytes at most.
#[derive(Clone, Copy)]
pub struct Burst {
    pub len: u16,
    /// The flags ahead of it, in 10 ms (the TX delay: KISS's, or 0 5 9 3's).
    pub txdelay_10ms: u8,
    /// FX.25 check bytes (16, 32, 64) for a frame alone, or 0 for plain AX.25 (APRS-45).
    pub fx25: u8,
    /// The AFSK level (APRS-49: 0 Low, 1 Mid, 2 High).
    pub level: u8,
    pub b: [u8; BURST_MAX],
}

/// What the decoder heard, for the APRS task: a frame, or an FX.25 block for it to correct (APRS-44: 0.27 to 1.03
/// M instructions, 3 to 13 ms at 120 MHz, too long for this task's 8 ms halves).
pub enum Heard {
    Frame(Frame),
    Fx25(uafsk::Fx25Block),
    /// APRS-56: a packet heard but not decoded (bad FCS on every slicer) and the audio's peak (0-32767) then, for
    /// the decode log.
    Miss(uafsk::Miss, u16),
}

/// Frames heard, to the UI task's APRS task: two deep (a second waits while the first is read; 672 B).
pub static APRS_RX: Channel<M, Heard, 2> = Channel::new();
/// A frame to send on the transmission the UI task just keyed (its `tag` carries the arm epoch and send token), and
/// its "sent" (true) or "not sent" (false), paired with the tag in [`AFSK_DONE_EPOCH`]/[`AFSK_DONE_TOKEN`].
pub static AFSK_TX: Signal<M, (SendTag, Burst)> = Signal::new();
pub static AFSK_DONE: Signal<M, bool> = Signal::new();
/// The tag of the last `AFSK_DONE` signal, so a stale completion cannot end a later send.
pub(crate) static AFSK_DONE_EPOCH: AtomicU32 = AtomicU32::new(0);
pub(crate) static AFSK_DONE_TOKEN: AtomicU32 = AtomicU32::new(0);
/// TERM-33, TERM-34: the transmit test's generator to play now (Some, from the key-up; another Some takes over
/// seamlessly) or to stop (None, at the release), and the equaliser its samples go through (TERM-33.16).
#[cfg(all(feature = "tx", feature = "bench"))]
pub static TXTEST: Signal<M, Option<(ferrite_core::txtest::Gen, ferrite_core::txeq::Eq)>> = Signal::new();
/// One capture half, ms (the blocks [`audio::ADC_HALF`] marks: 8 ms, decision 358).
const HALF_MS: u32 = BLOCK_IN as u32 * 1_000 / ferrite_core::audio::ADC_HZ;
/// SSTV-2: events naming received rows in [`SLOT`]'s four-row ring, with the slot epoch that produced them.
pub static SSTV_EV: Channel<M, (ferrite_core::sstv::Event, u32), 8> = Channel::new();
/// SSTV-5: a picture to send on the transmission the UI task just keyed; stop it (SSTV-5.4); its end (true: all of
/// it); and the frame being sent.
pub static SSTV_TX: Signal<M, ferrite_core::sstv::Send> = Signal::new();
pub static SSTV_STOP: AtomicBool = AtomicBool::new(false);
pub static SSTV_DONE: Signal<M, bool> = Signal::new();
pub static SSTV_FRAME: AtomicU32 = AtomicU32::new(0);
/// ACARS-11: a frame's bytes after SOH (up to its CRC) and how many.
#[cfg(feature = "acars")]
#[derive(Clone, Copy)]
pub struct AcarsFrame {
    pub len: u8,
    pub b: [u8; ferrite_core::acarsrx::FRAME_MAX],
}

/// ACARS-11: frames heard, to the UI task: two deep (476 B; bursts come a few seconds apart at the most).
#[cfg(feature = "acars")]
pub static ACARS_RX: Channel<M, AcarsFrame, 2> = Channel::new();
/// Streaming FT4/FT8 candidates, to the UI task (LDPC runs there). Four deep: one `scan()` emits every track
/// that finishes on the same hop, and the UI task cannot run inside the DSP task's callback, so a queue
/// shallower than such a burst drops the rest of it (the widest burst in ten recorded 20 m slots was four,
/// measured 2026-12-26). The stream is paced at this depth ([`FTX_CAND_QUEUE`]), so a wider burst waits in its
/// tracks for later hops instead of being lost. A full queue still drops the candidate; [`FTX_CAND_DROPS`]
/// counts those. 208 B a candidate.
pub static FTX_CANDS: Channel<M, ferrite_core::esftx::Candidate, FTX_CAND_QUEUE> = Channel::new();
/// Candidates dropped because [`FTX_CANDS`] was full. The UI task logs each change as an event.
pub static FTX_CAND_DROPS: AtomicU32 = AtomicU32::new(0);
/// Candidates dropped because their capture id did not resolve to an applied capture. The UI task logs each
/// change as an event.
pub static FTX_CAND_UNKNOWN_CAPTURE: AtomicU32 = AtomicU32::new(0);

/// Who owns an NRRW capture: the DSP task feeds it, the UI task runs `decode_step`, then the DSP
/// resets it for the next slot. Stream never leaves [`NRRW_DSP`].
pub const NRRW_DSP: u8 = 0;
pub const NRRW_UI: u8 = 1;
pub const NRRW_DONE: u8 = 2;
pub static NRRW_STATE: AtomicU8 = AtomicU8::new(NRRW_DSP);
/// Set near the end of an NRRW slot so the UI task can decode before the next boundary.
pub static NRRW_TRIGGER: AtomicBool = AtomicBool::new(false);
/// The capture `seq` carried by [`NRRW_TRIGGER`]. A trigger left over at a slot boundary must not
/// hand off the next capture before it has any samples.
pub static NRRW_TRIG_SEQ: AtomicU8 = AtomicU8::new(0);
/// Wakes the DSP task to restart the capture after the UI task finishes NRRW decode.
static NRRW_RESUME: Signal<M, ()> = Signal::new();
/// The capture is paused for NRRW decode (and until the UI governor drops from TOP).
static NRRW_PAUSED: AtomicBool = AtomicBool::new(false);
/// The UI finished the NRRW decode and the clock is safe to restart the capture.
static NRRW_RESUME_REQ: AtomicBool = AtomicBool::new(false);

/// True while the UI task is decoding an NRRW capture (the capture is paused and TOP is allowed).
pub fn nrrw_decoding() -> bool {
    NRRW_STATE.load(Acquire) == NRRW_UI
}

fn nrrw_paused() -> bool {
    NRRW_PAUSED.load(Acquire)
}

/// The UI task finished NRRW decode; the UI's governor restarts the DSP task once the clock is back
/// at the build's speed (PWR-26.4).
pub fn nrrw_decode_done() {
    NRRW_STATE.store(NRRW_DONE, Release);
    NRRW_RESUME_REQ.store(true, Release);
    clock::TOP_KEPT.store(false, Relaxed);
}

/// True from [`nrrw_decode_done`] until the DSP task is told to resume.
pub fn nrrw_decode_pending() -> bool {
    NRRW_RESUME_REQ.load(Acquire)
}

/// Let the DSP task reset the narrow receiver and restart the capture.
pub fn nrrw_resume() {
    NRRW_RESUME.signal(());
}

struct SlotCell(UnsafeCell<DecoderPool>);
// SAFETY: the DSP task feeds the slot while `NRRW_STATE != NRRW_UI`. The UI task borrows the
// narrow receiver only while `NRRW_STATE == NRRW_UI`. Stream LDPC runs on candidates copied
// into [`FTX_CANDS`].
unsafe impl Sync for SlotCell {}
static SLOT: SlotCell = SlotCell(UnsafeCell::new(DecoderPool::new()));
/// Published owner, phase and epoch of [`SLOT`]. DSP writes it around every switch; other tasks only read.
static SLOT_STATUS: SlotStatus = SlotStatus::new();
/// UI task is inside a pass that may hold slot state or SSTV-row references. DSP waits to switch.
static SLOT_UI: AtomicBool = AtomicBool::new(false);
/// Wakes the DSP task when a blocked slot switch can run again.
static SLOT_RETRY: Signal<M, ()> = Signal::new();
/// DSP left a switch pending because the UI pass or `pic_hold` was busy.
static SLOT_BLOCKED: AtomicBool = AtomicBool::new(false);

/// T3: the out-of-slot APRS transmit abort handshake. The APRS task sets [`APRS_TX_BIT`] in [`APRS_ABORT_FLAGS`]
/// while its `Tx` is not `Idle` (Clearing/Keying/Playing, including APRS Off beacons/KISS). The DSP or UI enters
/// `SlotPhase::Aborting` when another owner is wanted, sets the abort flags so the DAC wait loop stops within one
/// half and wakes the UI. The APRS task cancels its send and (only if it owns a data key-up) requests the unkey,
/// recording the Radio acknowledgement base; the UI confirms both that acknowledgement and the play stop, drains
/// the APRS signals, closes the abort flags and wakes DSP to switch.
///
/// The owner wanted when the abort began (or was last re-evaluated); `Aprs` means the target was withdrawn.
pub(crate) static APRS_ABORT_TARGET: AtomicU8 = AtomicU8::new(SlotOwner::Aprs as u8);
/// The owner wanted when the abort failed, to tell a new user request from the same condition.
pub(crate) static APRS_ABORT_FAILED_TARGET: AtomicU8 = AtomicU8::new(SlotOwner::Aprs as u8);
/// Radio processed the APRS data unkey: the UI confirms this before the switch.
pub(crate) static APRS_ABORT_UNKEY_OK: AtomicBool = AtomicBool::new(false);
pub(crate) static APRS_ABORT_UNKEY_PENDING: AtomicBool = AtomicBool::new(false);
pub(crate) static APRS_ABORT_UNKEY_BASE: AtomicU32 = AtomicU32::new(0);
/// DSP is inside `play()` for an AFSK burst (DAC may be running): the abort waits for this to clear.
pub(crate) static APRS_PLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
/// T3 abort/play-abort flags (one atomic so the fast path reads/writes them together): abort active, abort failed,
/// stop the DAC wait loop (APRS abort/Low Power Mode/power off), and APRS TX activity.
pub(crate) static APRS_ABORT_FLAGS: AtomicU8 = AtomicU8::new(0);
pub(crate) const ABORT_ACTIVE: u8 = 1;
pub(crate) const ABORT_FAILED: u8 = 2;
pub(crate) const ABORT_AFSK: u8 = 4;
pub(crate) const APRS_TX_BIT: u8 = 8;

/// Stop the DAC wait loop before the next half (set by an APRS abort, Low Power Mode or power off; cleared by the
/// APRS task on a fresh open send or by the abort handshake when it ends).
#[inline(always)]
fn afsk_abort_active() -> bool {
    APRS_ABORT_FLAGS.load(Acquire) & ABORT_AFSK != 0
}

/// Enter the bounded APRS abort before installing another owner while APRS is sending. The owner/epoch stay; the
/// abort control, target and bounded wait are driven by the UI task (slow side). Wakes the UI and asks the DSP to
/// retry; false when the snapshot is not an open APRS arm.
pub(crate) fn begin_aprs_abort(target: SlotOwner) -> bool {
    if !SLOT_STATUS.begin_abort() {
        return false;
    }
    APRS_ABORT_TARGET.store(target as u8, Release);
    APRS_ABORT_FLAGS.fetch_or(ABORT_ACTIVE | ABORT_AFSK, Release);
    crate::chan::TERM_WAKE.signal(());
    true
}

pub(crate) fn slot_retry_abort() -> bool {
    SLOT_STATUS.retry_abort().is_ok()
}

/// Safe exit confirmed and no non-APRS owner is taking the arm: reopen the APRS arm in the same epoch (its
/// memory was never overwritten, so no soft restart is needed).
pub(crate) fn slot_abort_resume() -> bool {
    SLOT_STATUS.abort_resumed().is_ok()
}

pub(crate) fn slot_abort_failed() -> bool {
    SLOT_STATUS.abort_failed().is_ok()
}

/// Current slot owner and epoch, for callbacks that must drop stale work.
pub fn slot_mark() -> ferrite_core::slot::SlotMark {
    SLOT_STATUS.mark()
}

/// UI finish of the APRS restore: publish `Restoring` -> `Open` in the same epoch (never bumps it). Returns
/// false if the owner/epoch moved meanwhile.
#[inline(always)]
pub fn slot_restore_done(epoch: u32) -> bool {
    SLOT_STATUS.restore_done(epoch).is_ok()
}

/// Epoch of the SSTV line last written into the slot ring. A later switch makes old `Line` events stale.
static SSTV_LINE_EPOCH: AtomicU32 = AtomicU32::new(0);
/// Epoch captured when the UI task took an NRRW decode borrow.
static NRRW_EPOCH: AtomicU32 = AtomicU32::new(0);

fn slot_owner(sstv: bool, acars: bool, ftx: Option<FtxDspCfg>, aprs: DecoderKind) -> SlotOwner {
    if sstv {
        SlotOwner::Sstv
    } else if acars {
        SlotOwner::Acars
    } else if ftx.is_some() {
        SlotOwner::Ftx
    } else if aprs == DecoderKind::Dsc {
        SlotOwner::Dsc
    } else {
        // APRS Off keeps the APRS arm: the slot belongs to APRS, the decoder just does not run.
        SlotOwner::Aprs
    }
}

/// Display-only coarse spectrum for NRRW. Only the DSP task touches it.
struct CoarseCell(UnsafeCell<ferrite_core::wfcoarse::CoarseFft>);
// SAFETY: only the DSP task accesses it (the interrupt executor has one task).
unsafe impl Sync for CoarseCell {}
static COARSE: CoarseCell = CoarseCell(UnsafeCell::new(ferrite_core::wfcoarse::CoarseFft::new()));

/// Borrows [`SLOT`] for the DSP task as a shared reference; the pool's fields mutate through their `UnsafeCell`
/// one arm at a time, never through an `&mut DecoderPool`. A finished NRRW decode is reset here before the next
/// push.
fn slot_if_owned() -> Option<&'static DecoderPool> {
    match NRRW_STATE.load(Acquire) {
        NRRW_UI => None,
        NRRW_DONE => {
            // SAFETY: the UI task stored `NRRW_DONE` with Release after dropping its borrow.
            let slot = unsafe { &*SLOT.0.get() };
            resume_nrrw(slot);
            Some(slot)
        }
        _ => {
            // SAFETY: `NRRW_DSP`: the UI task does not borrow the receiver.
            Some(unsafe { &*SLOT.0.get() })
        }
    }
}

/// Once per slot, after NRRW decode: open the next capture. Not on the every-block path.
#[inline(never)]
fn resume_nrrw(slot: &DecoderPool) {
    slot.ftx_resume_narrow();
    NRRW_STATE.store(NRRW_DSP, Release);
}

/// The NRRW receiver while the UI task owns [`SLOT`].
pub fn ftx_narrow_slot() -> Option<&'static mut ferrite_core::esftx::NarrowReceiver> {
    if NRRW_STATE.load(Acquire) != NRRW_UI {
        return None;
    }
    let mark = slot_mark();
    if mark.owner != SlotOwner::Ftx || mark.epoch != NRRW_EPOCH.load(Acquire) {
        return None;
    }
    // SAFETY: `NRRW_UI` means the DSP task is not in `slot_if_owned`; only the narrow receiver field is borrowed.
    let pool: &'static DecoderPool = unsafe { &*SLOT.0.get() };
    pool.ftx_narrow_mut()
}

/// True while the last SSTV line still belongs to the current slot epoch.
pub fn sstv_line_live() -> bool {
    let mark = slot_mark();
    mark.owner == SlotOwner::Sstv && mark.epoch == SSTV_LINE_EPOCH.load(Acquire)
}

/// Start of the APRS arm's 8-aligned raw state area. The pointer stays put for the life of [`SLOT`].
pub fn aprs_state_ptr() -> *mut u8 {
    // SAFETY: `SLOT` is a static; the area is owned only while the APRS arm owns the pool.
    unsafe { DecoderPool::aprs_state_ptr(SLOT.0.get()) }
}

/// Start of the ACARS arm's log area. The pointer stays put for the life of [`SLOT`].
#[cfg(feature = "acars")]
pub fn acars_log_ptr() -> *mut u8 {
    // SAFETY: `SLOT` is a static; the log is owned only while the ACARS arm owns the pool.
    unsafe { DecoderPool::acars_log_ptr(SLOT.0.get()) }
}

/// UI pass that may touch slot state or SSTV rows.
pub fn slot_ui_enter() {
    SLOT_UI.store(true, Release);
}

/// UI pass finished; a blocked slot switch may run.
pub fn slot_ui_leave() {
    SLOT_UI.store(false, Release);
    if SLOT_BLOCKED.swap(false, Acquire) {
        slot_retry();
    }
}

/// Ask the DSP task to retry a slot switch after `pic_hold` or the UI pass ends.
pub fn slot_retry() {
    SLOT_RETRY.signal(());
}

fn slot_block() {
    SLOT_BLOCKED.store(true, Release);
}

fn slot_ui_busy() -> bool {
    SLOT_UI.load(Acquire)
}

fn begin_slot_switch() {
    // Close the status first: the one snapshot marks the transition before the old owner's caches are closed
    // and the union is rewritten.
    SLOT_STATUS.close();
    crate::store::close_slot_caches();
    crate::store::set_pic_rows_open(false);
}

fn end_slot_switch(owner: SlotOwner) {
    SLOT_STATUS.open(owner);
}

/// The flash-row ring inside [`SLOT`]. Valid as a pointer for the life of the pool; the bytes are
/// the SSTV store's only while [`DecoderPool::pic_rows_open`].
pub fn pic_rows_ptr() -> *mut [[u8; ferrite_core::sstv::ROW_LEN]; 4] {
    // SAFETY: `SLOT` is a static. The store writes a ring slot only while that slot is not being read.
    unsafe { DecoderPool::pic_rows_ptr(SLOT.0.get()) }
}

/// Reads SSTV row `i & 3` out of [`SLOT`]'s SSTV arm.
pub fn sstv_row_read(i: u8) -> [u16; ferrite_core::sstv::WIDTH] {
    critical_section::with(|_| {
        let mark = slot_mark();
        if mark.owner != SlotOwner::Sstv || mark.epoch != SSTV_LINE_EPOCH.load(Acquire) {
            return [0; ferrite_core::sstv::WIDTH];
        }
        unsafe { DecoderPool::read_sstv_row(SLOT.0.get(), i) }
    })
}

/// LINK-13.4: blocks made; dropped (the queue below full: the cable's ring had no room for 128 ms); and the times
/// a block waited (the ring full, or a thread-mode writer mid-frame). The readback's `audio` line.
pub static AUDIO_MADE: AtomicU32 = AtomicU32::new(0);
pub static AUDIO_DROPS: AtomicU32 = AtomicU32::new(0);
pub static AUDIO_WAITS: AtomicU32 = AtomicU32::new(0);
/// TERM-32.1 (decision 294): raw PA2 counts at a rail since power-on, the loudest sample of the last second (after
/// the DC is taken off, full scale 32767), and the stream's gain (Q8, LINK-13.8). The readback's `audio` line.
pub static AUDIO_CLIPS: AtomicU32 = AtomicU32::new(0);
pub static AUDIO_PEAK: AtomicU32 = AtomicU32::new(0);
pub static AUDIO_GAIN: AtomicU32 = AtomicU32::new(ferrite_core::rxlevel::UNITY as u32);
/// PWR-26.4: how often (in capture halves: 10 s) a capture running at 24 MHz asks again for the build's speed.
const RECHECK_HALVES: u32 = 10_000 / HALF_MS;
/// The peak's window, in capture halves: one second.
const PEAK_HALVES: u32 = 1_000 / HALF_MS;
/// The miss log's level buckets (`lvl`), in capture halves: 64 ms each.
const LVL_HALVES: u32 = 64 / HALF_MS;
/// Decision 290: blocks waiting for room in `TERM_OUT`, at most this many (128 ms of 16 ms blocks, decision 330),
/// each with what it was heard from.
const AUDIO_QUEUE: usize = 8;
/// A keep-alive this many blocks apart while nothing is heard (about 1 s, LINK-13.4).
const KEEPALIVE_BLOCKS: u8 = (ferrite_core::rxaudio::RATE_HZ as usize / ferrite_core::rxaudio::BLOCK) as u8;

/// Decision 290: the DSP task's own sender of receive audio. Blocks are framed and put straight into the cable's
/// output ring (its transmit interrupt sends them), never waiting for the UI task, whose redraws took longer than
/// the old six-block hand-off held. A block waits here only while the ring is full or a thread-mode writer is
/// mid-frame ([`crate::chan::TERM_OUT_LOCK`]).
struct AudioOut {
    q: [(ferrite_core::rxaudio::Block, u16); AUDIO_QUEUE],
    head: u8,
    n: u8,
    seq: u16,
    quiet: u8,
}

impl AudioOut {
    fn new() -> Self {
        AudioOut { q: [([0; ferrite_core::rxaudio::BLOCK], 0); AUDIO_QUEUE], head: 0, n: 0, seq: 0, quiet: 0 }
    }

    /// One whole frame into `TERM_OUT`, or nothing (`false`).
    fn put(&mut self, src: u16, blk: Option<&ferrite_core::rxaudio::Block>) -> bool {
        let (slot, flags) = ferrite_core::rxaudio::unpack_source(src);
        let mut w = [0u8; ferrite_core::link::MAX_WIRE];
        let Some(k) = ferrite_core::rxaudio::frame(self.seq, slot, flags, blk, &mut w) else { return false };
        if !to_cable(&w[..k]) {
            return false;
        }
        self.seq = self.seq.wrapping_add(1);
        true
    }

    /// A block made: queued if something is heard (the oldest dropped when full), a keep-alive about once a second
    /// otherwise; then as many queued as fit go out.
    fn block(&mut self, b: &ferrite_core::rxaudio::Block) {
        let src = crate::chan::AUDIO_SRC.load(Relaxed);
        if ferrite_core::rxaudio::unpack_source(src).1 & ferrite_core::rxaudio::SQ_OPEN != 0 {
            if self.n as usize == AUDIO_QUEUE {
                AUDIO_DROPS.fetch_add(1, Relaxed); // the oldest goes: the PC hears a gap
                self.head = (self.head + 1) % AUDIO_QUEUE as u8;
                self.n -= 1;
            }
            self.q[(self.head + self.n) as usize % AUDIO_QUEUE] = (*b, src);
            self.n += 1;
            self.quiet = 0;
        } else {
            self.quiet = self.quiet.saturating_add(1);
            if self.quiet >= KEEPALIVE_BLOCKS && self.n == 0 && self.put(src, None) {
                self.quiet = 0;
            }
        }
        self.drain(true);
    }

    /// As many queued as fit go out. `fresh`: a block was just made (a block still left then counts as waiting);
    /// else the capture half's retry (decision 331), which keeps the ring topped up between blocks.
    fn drain(&mut self, fresh: bool) {
        while self.n > 0 {
            let (b, src) = self.q[self.head as usize];
            if !self.put(src, Some(&b)) {
                if fresh {
                    AUDIO_WAITS.fetch_add(1, Relaxed);
                }
                return;
            }
            self.head = (self.head + 1) % AUDIO_QUEUE as u8;
            self.n -= 1;
        }
    }
}
/// A whole link frame into the cable's send ring (decision 290), or nothing (`false`): not while the bring-up log has
/// the cable, a thread-mode writer is mid-frame, or the ring lacks room. Decision 331: room for the frame and one
/// more of the session's ([`ferrite_core::link::MAX_WIRE`]) stays free, so a session that found room for its answer
/// before working it out still finds it after, whatever audio went in meanwhile.
fn to_cable(w: &[u8]) -> bool {
    use crate::chan::{TERM_OUT, TERM_OUT_LOCK};
    if crate::bringup::ON.load(Relaxed)
        || TERM_OUT_LOCK.load(core::sync::atomic::Ordering::SeqCst)
        || (TERM_OUT.room() as usize) < w.len() + ferrite_core::link::MAX_WIRE
    {
        return false;
    }
    for &b in w {
        TERM_OUT.put(b);
    }
    crate::hal::uart::tx_ring(crate::report::UART_CPS, &TERM_OUT);
    true
}

/// LINK-13.9 (decision 307): blocks of the bench's raw stream waiting for room in `TERM_OUT`, at most this many
/// (38 ms at 12 kHz, 28 ms at 16 kHz; the ring itself holds four more).
#[cfg(feature = "bench")]
const RAW_QUEUE: usize = 3;

/// LINK-13.9: the bench's raw receive audio, framed and sent by this task as the listening stream is: every block,
/// whatever the squelch; the oldest dropped when the queue is full (the PC sees the gap in the sample index).
#[cfg(feature = "bench")]
struct RawOut {
    pack: ferrite_core::rawaudio::Packer,
    q: [(ferrite_core::rawaudio::Block, u16); RAW_QUEUE],
    head: u8,
    n: u8,
    seq: u16,
}

#[cfg(feature = "bench")]
impl RawOut {
    fn new(mode: u8) -> Self {
        let p = ferrite_core::rawaudio::Packer::new(mode);
        let blank = ferrite_core::rawaudio::Block { first: 0, clipped: false, bytes: [0; ferrite_core::rawaudio::BLOCK_BYTES] };
        RawOut { pack: p, q: [(blank, 0); RAW_QUEUE], head: 0, n: 0, seq: 0 }
    }

    /// A chunk of decoder samples in; the blocks made queued, and as many as fit sent.
    fn chunk(&mut self, x: &[i16]) {
        let (q, head, n) = (&mut self.q, &mut self.head, &mut self.n);
        for &s in x {
            self.pack.push(s, |b| {
                AUDIO_MADE.fetch_add(1, Relaxed);
                if *n as usize == RAW_QUEUE {
                    AUDIO_DROPS.fetch_add(1, Relaxed);
                    *head = (*head + 1) % RAW_QUEUE as u8;
                    *n -= 1;
                }
                q[(*head + *n) as usize % RAW_QUEUE] = (*b, crate::chan::AUDIO_SRC.load(Relaxed));
                *n += 1;
            });
        }
        while self.n > 0 {
            let (b, src) = &self.q[self.head as usize];
            let (slot, flags) = ferrite_core::rxaudio::unpack_source(*src);
            let mut w = [0u8; ferrite_core::link::MAX_WIRE];
            let Some(k) = ferrite_core::rawaudio::frame(self.seq, slot, flags, b, &mut w) else { return };
            if !to_cable(&w[..k]) {
                AUDIO_WAITS.fetch_add(1, Relaxed);
                return;
            }
            self.seq = self.seq.wrapping_add(1);
            self.head = (self.head + 1) % RAW_QUEUE as u8;
            self.n -= 1;
        }
    }
}

/// LINK-13.4, LINK-13.9: the stream to the PC. One place in the task's future for any: the raw stream's coder and
/// queue sit where the listening stream's do. Boxing a variant isn't an option here: the room is the task's static
/// future, held whichever runs.
#[allow(clippy::large_enum_variant)]
enum Stream {
    Off,
    Listen { pack: ferrite_core::rxaudio::Packer, sender: AudioOut, agc: ferrite_core::rxlevel::Agc },
    #[cfg(feature = "bench")]
    Raw(RawOut),
}

impl Stream {
    /// Changed in place, in a frame of its own (ferrite#73, as `Decoder::set`): built by value in the task's poll,
    /// the stream's queue (about 1.6 KB) sat in that frame on every block of audio.
    #[inline(never)]
    fn set(&mut self, mode: u8) {
        *self = Stream::Off;
        *self = Stream::new(mode);
    }

    fn new(mode: u8) -> Self {
        match mode {
            0 => Stream::Off,
            #[cfg(feature = "bench")]
            m if ferrite_core::rawaudio::rate(m).is_some() => Stream::Raw(RawOut::new(m)),
            _ => Stream::Listen { pack: ferrite_core::rxaudio::Packer::new(), sender: AudioOut::new(), agc: ferrite_core::rxlevel::Agc::new() },
        }
    }
}

/// TERM-44 (decision 315): the receive level meter's last report, for the Radio task's answer.
#[cfg(feature = "bench")]
static METER: embassy_sync::blocking_mutex::Mutex<M, core::cell::Cell<ferrite_core::rxmeter::Report>> =
    embassy_sync::blocking_mutex::Mutex::new(core::cell::Cell::new(ferrite_core::rxmeter::Report::OFF));

/// TERM-44: `meter on` zeroes the report, `meter off` keeps its bins.
#[cfg(feature = "bench")]
pub fn meter_reset(on: bool) {
    METER.lock(|m| {
        let r = m.get();
        m.set(if on { ferrite_core::rxmeter::FRESH.report } else { ferrite_core::rxmeter::Report { on: false, ..r } });
    });
}

/// TERM-44: the meter's last report.
#[cfg(feature = "bench")]
pub fn meter_report() -> ferrite_core::rxmeter::Report {
    METER.lock(|m| m.get())
}

/// Decision 316: the decimator for the listening mode: the data path (flat to 8 kHz) under the bench's raw stream
/// (LINK-13.9), the decoders' own otherwise. The decoders take the same samples.
fn decim(listen: u8) -> Decim {
    #[cfg(feature = "bench")]
    if ferrite_core::rawaudio::rate(listen).is_some() {
        return Decim::wide();
    }
    let _ = listen;
    Decim::new()
}

/// Frames decoded and dropped (the UI hadn't taken the last two). APRS-56: with the frames that failed their FCS
/// (an AX.25 address field: packets missed; none: noise between chance flags) and the FX.25 blocks the APRS task
/// couldn't correct, counted since power-on for the readback's `decode` line.
pub static FRAMES: AtomicU32 = AtomicU32::new(0);
pub static DROPPED: AtomicU32 = AtomicU32::new(0);
pub static MISSED: AtomicU32 = AtomicU32::new(0);
pub static NOISE: AtomicU32 = AtomicU32::new(0);
pub static FX25_FAILED: AtomicU32 = AtomicU32::new(0);
/// PWR-26.9.1: the last and the longest time from the APRS slot's squelch opening to the capture running, ms.
pub static CAPTURE_MS: AtomicU32 = AtomicU32::new(0);
pub static CAPTURE_MAX_MS: AtomicU32 = AtomicU32::new(0);
/// APRS-56.4: the receive path's later stages, counted since power-on: the AFSK capture starting on the APRS
/// squelch, and the demodulator hearing 1200-baud data (each start of its carrier detect). With the squelch's
/// opens (SQL-19.4), a packet lost shows where: no open, no capture, nothing heard, or heard but not framed.
pub static CAPTURES: AtomicU32 = AtomicU32::new(0);
/// APRS-56.7 (ferrite#566): captures found dead (running, but no half for [`CAPTURE_DEAD_MS`]) and started again.
/// A shared register written back stale (ADC1's CTRL2, the APB clock enables) left the capture running with no
/// samples, and APRS deaf until a restart; `hal::modify_shared` closes that, and this catches whatever else does it.
pub static CAPTURE_RESTARTS: AtomicU32 = AtomicU32::new(0);
/// A capture announces a half every 8 ms; none for this long and it's dead.
pub const CAPTURE_DEAD_MS: u64 = 100;
pub static HEARD: AtomicU32 = AtomicU32::new(0);
/// APRS-56.4: the longest a capture half waited for the DSP task after its interrupt, and the longest the task
/// spent on one, us since power-on: a half is 8 ms, so their sum over that loses audio (`late`).
#[cfg(feature = "bench")]
pub static WAKE_MAX_US: AtomicU32 = AtomicU32::new(0);
/// APRS-56.4, the last capture's timeline: the APRS squelch's lag (its first open reading to the slot opening, ms:
/// the Radio task's), the Radio task's tick period then (10 or 50 ms: a reading can be that late), and the time
/// from the capture starting to the demodulator first hearing data (ms; 0 when it already heard data in the
/// first half: the capture began inside the preamble or later).
pub static SQ_LAG_MS: AtomicU32 = AtomicU32::new(0);
pub static TICK_PERIOD_MS: AtomicU32 = AtomicU32::new(0);
pub static FIRST_DATA_MS: AtomicU32 = AtomicU32::new(0);

/// Low-resolution 0–3000 Hz background while NRRW is installed. The high-resolution rows from
/// the narrow receiver own the decode window, so those columns are left for them. During decode
/// the high-resolution path is stopped and the coarse frame fills the whole row.
fn ftx_coarse(cfg: FtxDspCfg, block: &[i16]) {
    if cfg.mode != FtxMode::Narrow {
        return;
    }
    let decoding = NRRW_STATE.load(Acquire) == NRRW_UI;
    // SAFETY: only the DSP task touches `COARSE`.
    let coarse = unsafe { &mut *COARSE.0.get() };
    if let Some(bins) = coarse.push_24k(block) {
        let skip = if decoding {
            None
        } else {
            Some(ferrite_core::wfdisp::window_cols(true, cfg.center_hz))
        };
        crate::tasks::ftxwf::on_coarse(&bins, skip);
    }
}

/// Decoder samples through the slot's decoder: what it finds to the APRS task and the demodulator's carrier
/// detect counted (APRS-56.4). `level`: the miss log's peak; `since_cap`: decoder samples since
/// the capture began, until data is first heard. Out of line: the live path, the backlog and the drain share it.
#[inline(never)]
fn feed(x: &[i16], level: u16, heard: &mut bool, since_cap: &mut Option<u32>) {
    let Some(slot) = slot_if_owned() else { return };
    if NRRW_TRIGGER.swap(false, Acquire) && slot.ftx_seq() == Some(NRRW_TRIG_SEQ.load(Acquire)) {
        slot.ftx_hand_off();
    }
    if !slot.ftx_wants_decode() {
        slot.push(
            x,
            |f| match f {
                Found::Frame(b) => frame_found(b),
                Found::Fx25(b) => fx25_found(b),
                Found::Miss(m) => miss_found(m, level),
                Found::Call(_) => {} // DSC: roadmap 6c
                Found::SstvStart(_) | Found::SstvLine(..) | Found::SstvEnd(_) => sstv_found(f),
                #[cfg(feature = "acars")]
                Found::Acars(b) => acars_found(b),
            },
            ftx_cand_found,
        );
    }
    if slot.ftx_wants_decode() && NRRW_STATE.load(Relaxed) == NRRW_DSP {
        NRRW_EPOCH.store(slot_mark().epoch, Release);
        NRRW_STATE.store(NRRW_UI, Release);
        crate::chan::TERM_WAKE.signal(());
    }
    let at = since_cap.map(|s| s * 1_000 / ferrite_core::decoders::RATE_HZ);
    if let Some(s) = since_cap {
        *s += x.len() as u32;
    }
    let busy = slot.busy();
    if busy && !*heard {
        HEARD.fetch_add(1, Relaxed); // APRS-56.4
        if let Some(ms) = at {
            FIRST_DATA_MS.store(ms, Relaxed); // the start of the chunk it was heard in
            *since_cap = None;
        }
    }
    *heard = busy;
}

fn ftx_cand_found(cand: &ferrite_core::esftx::Candidate) {
    if FTX_CANDS.try_send(*cand).is_ok() {
        crate::chan::TERM_WAKE.signal(());
    } else {
        FTX_CAND_DROPS.fetch_add(1, Relaxed);
    }
}

/// True when this switch would leave the SSTV arm (closing its row ring) or enter it (reinitialising the ring).
fn pic_rows_reused(slot: &DecoderPool, sstv: bool) -> bool {
    slot.pic_rows_open() || sstv
}

/// Syncs [`SLOT`] with the requested decoders once the UI task is not borrowing the waterfall.
#[inline]
fn sync_slot(sstv: bool, acars: bool, ftx: Option<FtxDspCfg>, ftx_dirty: &mut bool, aprs: &mut DecoderKind, running: &mut DecoderKind, applied_ftx: &mut Option<FtxDspCfg>) -> bool {
    let Some(slot) = slot_if_owned() else { return false };
    // Flash rows live in the SSTV arm (overlaid by the other arms). Do not reuse that memory while a row is
    // still being written.
    let pic_hold = crate::store::pic_rows_busy();
    let owner = slot_owner(sstv, acars, ftx, *aprs);
    let mark = SLOT_STATUS.mark();
    // Leaving the APRS arm / entering Restoring drops a stale local AFSK request (a later unrelated slot sync
    // must not install AFSK while APRS decoding is off).
    ferrite_core::slot::normalize_aprs_request(aprs, owner, mark.is_aprs_arm());
    // T3: APRS abort handshake. While the APRS arm is `Aborting`/`AbortFailed`, keep its decoder Off and never
    // write another arm's memory or start its decoder. Once the safe exit is confirmed (or a late confirmation
    // arrives after a failure), complete the switch to the final target, or soft-restart APRS if withdrawn.
    let flags = APRS_ABORT_FLAGS.load(Acquire);
    if flags & ABORT_ACTIVE != 0 {
        // Keep the APRS arm's decoder Off and never write another arm's memory while the UI's abort handshake is
        // active (it clears ACTIVE only once the safe exit is confirmed). A failed wait stays put without auto retry.
        slot.set(Claim::None, DecoderKind::Off);
        *running = DecoderKind::Off;
        return flags & ABORT_FAILED != 0;
    } else if mark.is_aprs_arm() && owner != SlotOwner::Aprs && flags & APRS_TX_BIT != 0 {
        // APRS is sending (Clearing/Keying/Playing, including beacons/KISS with APRS off): abort first; do not
        // overwrite the arm while it is active. The next sync's abort branch keeps the decoder Off before audio.
        if slot_ui_busy() {
            slot_block();
            return false;
        }
        let _ = begin_aprs_abort(owner);
        slot.set(Claim::None, DecoderKind::Off);
        *running = DecoderKind::Off;
        return false;
    } else if mark.owner == SlotOwner::Aprs && matches!(mark.phase, SlotPhase::Aborting | SlotPhase::AbortFailed) && owner == SlotOwner::Aprs {
        // T6/B1: the safe exit was confirmed but no non-APRS owner claims the arm. Hold the arm untouched here:
        // the UI task is the single `abort_resumed` caller, so the same-epoch resume also resets the event
        // signatures and notifies APRS subscriptions (APRS_RESET). Reopening it here silently lost that.
        slot.set(Claim::None, DecoderKind::Off);
        *running = DecoderKind::Off;
        return true;
    }
    if !sstv && !acars {
        if let Some(cfg) = ftx {
            if *ftx_dirty || !slot.is_ftx() {
                let reinstall = cfg.resets_receiver(*applied_ftx) || SLOT_STATUS.owner() != SlotOwner::Ftx;
                let mut switching = false;
                if !slot.is_ftx() || reinstall {
                    if (!slot.is_ftx() && pic_hold) || slot_ui_busy() {
                        slot_block();
                        return false;
                    }
                    begin_slot_switch();
                    switching = true;
                }
                slot.set_ftx(cfg);
                crate::store::set_pic_rows_open(false);
                *applied_ftx = Some(cfg);
                if switching {
                    end_slot_switch(SlotOwner::Ftx);
                }
            }
            *ftx_dirty = false;
            *running = DecoderKind::Off;
            return true;
        }
    }
    *ftx_dirty = false;
    *applied_ftx = None;
    #[cfg(feature = "acars")]
    let claim = if sstv { Claim::Sstv } else if acars { Claim::Acars } else { Claim::None };
    #[cfg(not(feature = "acars"))]
    let claim = if sstv { Claim::Sstv } else { Claim::None };
    let owner_change = mark.owner != owner;
    // Before the UI finishes the APRS restore (`Open`), the decoder stays Off; only the restored arm may run AFSK.
    let want_kind = if claim == Claim::None && (owner != SlotOwner::Aprs || mark.is_aprs_arm()) { *aprs } else { DecoderKind::Off };
    let kind_change = claim == Claim::None && slot.kind() != want_kind;
    // APRS Off <-> Afsk is the same arm: only the AFSK decoder field changes. Keep owner/phase/epoch (no
    // Switching publish, no epoch bump, no soft restart, no slot-cache close).
    if owner == SlotOwner::Aprs && !owner_change && kind_change {
        slot.set(claim, want_kind);
        *running = want_kind;
        crate::store::set_pic_rows_open(false);
        return true;
    }
    let pool_change = slot.is_ftx()
        || slot.claim() != claim
        || kind_change;
    if pool_change || owner_change {
        if (pic_hold && pic_rows_reused(slot, sstv)) || slot_ui_busy() {
            slot_block();
            return false;
        }
        begin_slot_switch();
        if pool_change {
            slot.set(claim, want_kind);
            *running = want_kind;
        }
        crate::store::set_pic_rows_open(slot.pic_rows_open());
        end_slot_switch(owner);
        return true;
    }
    crate::store::set_pic_rows_open(slot.pic_rows_open());
    true
}

/// What the decoder found, to the task that takes it, each in a frame of its own (ferrite#73): built inline, the
/// frames' copies for the queues (a frame, a block, ACARS's) all sat in `feed`'s frame on every block of audio, on
/// the stack the DSP task's interrupt adds to whatever it preempts.
#[inline(never)]
fn frame_found(b: &[u8]) {
    FRAMES.fetch_add(1, Relaxed);
    let mut fr = Frame { len: b.len().min(FRAME_MAX) as u16, txdelay_10ms: 0, fx25: 0, level: 1, b: [0; FRAME_MAX] };
    fr.b[..fr.len as usize].copy_from_slice(&b[..fr.len as usize]);
    if APRS_RX.try_send(Heard::Frame(fr)).is_err() {
        DROPPED.fetch_add(1, Relaxed);
    }
}

#[inline(never)]
fn fx25_found(b: &uafsk::Fx25Block) {
    if APRS_RX.try_send(Heard::Fx25(*b)).is_err() {
        DROPPED.fetch_add(1, Relaxed);
    }
}

#[inline(never)]
fn miss_found(m: &uafsk::Miss, level: u16) {
    // APRS-56.1: an AX.25 address field, a packet missed; none, a packet whose start was lost (or chance flags in
    // noise): counted apart, both logged (0 5 9 8; rare, Alex, Nov 4)
    if m.addresses { &MISSED } else { &NOISE }.fetch_add(1, Relaxed);
    let _ = APRS_RX.try_send(Heard::Miss(*m, level)); // only for the log: a full queue skips it
}

#[cfg(feature = "acars")]
#[inline(never)]
fn acars_found(b: &[u8]) {
    FRAMES.fetch_add(1, Relaxed);
    let mut fr = AcarsFrame { len: b.len().min(ferrite_core::acarsrx::FRAME_MAX) as u8, b: [0; ferrite_core::acarsrx::FRAME_MAX] };
    fr.b[..fr.len as usize].copy_from_slice(&b[..fr.len as usize]);
    if ACARS_RX.try_send(fr).is_err() {
        DROPPED.fetch_add(1, Relaxed);
    }
}

/// SSTV-2: the decoder's news to the UI task; a row into the ring first. A full queue drops it (the picture keeps
/// a gap).
#[inline(never)]
fn sstv_found(f: Found) {
    use ferrite_core::sstv::Event;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let epoch = slot_mark().epoch;
    let ev = match f {
        Found::SstvStart(vis) => Event::Start(vis),
        Found::SstvEnd(whole) => Event::End(whole),
        Found::SstvLine(y, px) => {
            let i = NEXT.fetch_add(1, Relaxed) % 4;
            SSTV_LINE_EPOCH.store(epoch, Release);
            critical_section::with(|_| unsafe { DecoderPool::write_sstv_row(SLOT.0.get(), i as usize, px) });
            Event::Line(y, i as u8)
        }
        _ => return,
    };
    if SSTV_EV.try_send((ev, epoch)).is_err() {
        DROPPED.fetch_add(1, Relaxed);
    }
}

#[cfg(feature = "bench")]
pub static WORK_MAX_US: AtomicU32 = AtomicU32::new(0);


/// Whether the current local requests need the ADC capture (DEC-18 / PWR-26.9).
fn capture_wanted(claimed: bool, kind: DecoderKind, listen: u8, meter_on: bool, sq: bool, tail: u32) -> bool {
    claimed || kind != DecoderKind::Off && (kind != DecoderKind::Afsk || sq || tail != 0) || listen != 0 || meter_on
}

#[embassy_executor::task]
pub async fn task() {
    super::ftxwf::init();
    let mut dec = Decim::new();
    let mut capturing = false;
    // What each side asks for, and what runs (DEC-18).
    let (mut aprs, mut running) = (DecoderKind::Off, DecoderKind::Off);
    // SSTV-1, ACARS-11, FT8: the open screen has [`SLOT`] while it's up.
    #[cfg(feature = "acars")]
    let (mut sstv, mut acars) = (false, false);
    #[cfg(not(feature = "acars"))]
    let mut sstv = false;
    #[cfg(not(feature = "acars"))]
    let acars = false;
    let mut ftx: Option<FtxDspCfg> = None;
    let mut applied_ftx: Option<FtxDspCfg> = None;
    let (mut ftx_dirty, mut slot_dirty) = (false, false);
    // LINK-13.4: receive audio for the PC, coded from the same samples the decoder gets (the `AUDIO` mode: 0 none, 1
    // µ-law, 2 or 3 the bench's raw stream, LINK-13.9). LINK-13.8: the listening stream's gain is its own, ahead of its
    // coder only (the decoders take the samples as they are).
    let mut listen = 0u8;
    let mut stream = Stream::Off;
    let mut peak = 0i32;
    // APRS-56: the audio's peak over the last 64-128 ms (two 32-half buckets), a missed packet's level
    let mut lvl = (0u16, 0u16);
    let mut halves = 0u32;
    // TERM-44 (decision 315): the bench's receive level meter, on ADC1's 48 kHz samples ahead of `dec`
    let mut meter_on = false;
    #[cfg(feature = "bench")]
    let mut meter: Option<ferrite_core::rxmeter::Meter> = None;
    // PWR-26.9: the APRS slot's squelch (the Radio task's), and the halves left of the capture's tail once it shut
    let (mut sq, mut tail) = (false, 0u32);
    let mut sq_at: Option<embassy_time::Instant> = None;
    let mut heard = false; // APRS-56.4: the demodulator's carrier detect at the last block
    let mut since_cap: Option<u32> = None; // APRS-56.4: decoder samples since the capture began, until data is heard
    loop {
        if slot_dirty && sync_slot(sstv, acars, ftx, &mut ftx_dirty, &mut aprs, &mut running, &mut applied_ftx) {
            slot_dirty = false;
        }
        // TERM-33's signal only in a `tx` bench build: the others never wait on it, nor carry its generators.
        #[cfg(all(feature = "tx", feature = "bench"))]
        let test = TXTEST.wait();
        #[cfg(not(all(feature = "tx", feature = "bench")))]
        let test = core::future::pending::<Option<core::convert::Infallible>>();
        // APRS-56.7: while capturing, a half or, after CAPTURE_DEAD_MS without one, None (the capture is dead).
        // NRRW's UI/DONE states, a pause or a legal stop disarm it; a running tail and a slot switch that has
        // not stopped the capture stay armed.
        let armed = capturing
            && audio::CAPTURING.load(Acquire)
            && !nrrw_paused()
            && NRRW_STATE.load(Acquire) == NRRW_DSP;
        let half = async {
            if !armed {
                return Some(audio::ADC_HALF.wait().await);
            }
            match select(audio::ADC_HALF.wait(), embassy_time::Timer::after_millis(CAPTURE_DEAD_MS)).await {
                Either::First(h) => Some(h),
                Either::Second(()) => None,
            }
        };
        match select(SLOT_RETRY.wait(), select(NRRW_RESUME.wait(), select4(DSP.receive(), half, select(AFSK_TX.wait(), SSTV_TX.wait()), test))).await {
            Either::First(()) => {
                // A retry was asked (UI pass ended, abort progress): let the top re-run `sync_slot`.
                slot_dirty = true;
                continue;
            }
            Either::Second(Either::First(())) => {
                // NRRW decode finished: restart the capture now that the UI governor has put the clock
                // back at the build's speed (or at TOP where something else still wants it).
                if NRRW_RESUME_REQ.swap(false, Acquire) && nrrw_paused() {
                    let claimed = sstv || acars || ftx.is_some();
                    let want = capture_wanted(claimed, aprs, listen, meter_on, sq, tail);
                    NRRW_PAUSED.store(false, Release);
                    // Reset the narrow capture and leave NRRW_DONE even if nothing wants audio now, so
                    // the next FTX command (or a screen change) is not held back by the handoff state.
                    if NRRW_STATE.load(Acquire) == NRRW_DONE {
                        let _ = slot_if_owned();
                    }
                    if want && !capturing {
                        clock::for_audio().await; // PWR-26.4: the speed first, never under a running capture
                        adc::init();
                        dec = decim(listen);
                        audio::ADC_HALF.reset();
                        audio::capture_start();
                        capturing = true;
                    }
                }
            }
            Either::Second(Either::Second(ev)) => match ev {
            Either4::First(DspCmd::SstvForce(vis)) => {
                if slot_mark().owner == SlotOwner::Sstv {
                    if let Some(slot) = slot_if_owned() {
                        slot.sstv_force(vis, sstv_found);
                    }
                }
            }
            Either4::First(cmd @ (DspCmd::Decoder(_) | DspCmd::Audio(_) | DspCmd::Meter(_) | DspCmd::Squelch(_) | DspCmd::Sstv(_) | DspCmd::Acars(_) | DspCmd::Ftx(_))) => {
                match cmd {
                    DspCmd::Sstv(on) => sstv = on,
                    #[cfg(feature = "acars")]
                    DspCmd::Acars(on) => acars = on,
                    DspCmd::Ftx(cfg) => {
                        ftx = cfg;
                        ftx_dirty = cfg.is_some();
                        // A new mode, centre or slot: drop any partial coarse frame.
                        // SAFETY: only the DSP task touches `COARSE`.
                        unsafe { (*COARSE.0.get()).reset() };
                    }
                    DspCmd::Decoder(k) => aprs = k,
                    DspCmd::Audio(mode) => {
                        if mode != listen {
                            stream.set(mode);
                            dec = decim(mode); // the raw stream takes the data path (decision 316)
                        }
                        listen = mode;
                    }
                    DspCmd::Meter(on) => {
                        meter_on = on && cfg!(feature = "bench");
                        #[cfg(feature = "bench")]
                        {
                            meter = on.then_some(ferrite_core::rxmeter::FRESH);
                        }
                    }
                    DspCmd::Squelch(open) => {
                        if sq && !open {
                            tail = ferrite_core::msg::SQ_TAIL_MS / HALF_MS;
                        }
                        if open && !sq {
                            sq_at = Some(embassy_time::Instant::now());
                        }
                        sq = open;
                    }
                    _ => {}
                }
                slot_dirty = !sync_slot(sstv, acars, ftx, &mut ftx_dirty, &mut aprs, &mut running, &mut applied_ftx);
                let kind = aprs; // DEC-18: AFSK or nothing (after the slot decision reset a stale request)
                let claimed = sstv || acars || ftx.is_some();
                // PWR-26.9: AFSK only while the APRS slot's squelch is open, and its tail; the screen decoders always
                let want = capture_wanted(claimed, kind, listen, meter_on, sq, tail);
                if !want && nrrw_paused() {
                    NRRW_PAUSED.store(false, Release);
                    NRRW_RESUME_REQ.store(false, Release);
                    capturing = false;
                } else if want && !capturing && !nrrw_paused() {
                    clock::for_audio().await; // PWR-26.4: the speed first, never under a running capture
                    adc::init();
                    dec = decim(listen);
                    audio::capture_start();
                    capturing = true;
                    if running == DecoderKind::Afsk {
                        CAPTURES.fetch_add(1, Relaxed);
                        since_cap = Some(0);
                    }
                    // PWR-26.9.1: how long after the squelch opened the capture started (the readback's `decode` line),
                    // to check it lands well inside a packet's TX delay
                    if let Some(at) = sq_at.take() {
                        let ms = at.elapsed().as_millis() as u32;
                        CAPTURE_MS.store(ms, Relaxed);
                        CAPTURE_MAX_MS.fetch_max(ms, Relaxed);
                    }
                } else if !want && capturing {
                    audio::capture_stop();
                    capturing = false;
                }
            }
            Either4::First(DspCmd::Beep { .. }) => {} // beeps are the BK4829's (SND-11)
            Either4::Second(None) => {
                // APRS-56.7: running with no samples: started again from scratch, and counted once per event.
                audio::capture_stop();
                clock::for_audio().await;
                adc::init();
                dec = decim(listen);
                audio::ADC_HALF.reset();
                audio::capture_start();
                capturing = true;
                CAPTURE_RESTARTS.fetch_add(1, Relaxed);
            }
            Either4::Second(Some(half)) => {
                // APRS-56.4: the half's wake and work times, bench builds only (decision 363)
                #[cfg(feature = "bench")]
                let (t0, mhz) = (crate::hal::time::cycles(), crate::hal::clock::mhz().max(1));
                #[cfg(feature = "bench")]
                WAKE_MAX_US.fetch_max(t0.wrapping_sub(crate::hal::audio::ADC_AT.load(Relaxed)) / mhz, Relaxed);
                // PWR-26.4: a capture that started at 24 MHz (the governor didn't answer in time) gets the build's
                // speed: stopped, the speed asked for, started again; looked at every 10 s.
                halves = halves.wrapping_add(1);
                // PWR-26.9: the squelch shut and its tail done: AFSK's capture stops (the build's speed may go)
                if tail != 0 {
                    tail -= 1;
                    if tail == 0 && !sq && running == DecoderKind::Afsk && listen == 0 && !meter_on {
                        audio::capture_stop();
                        capturing = false;
                        continue;
                    }
                }
                if halves.is_multiple_of(RECHECK_HALVES) && clock::is_low() && clock::AUDIO_RAISES.load(Relaxed) {
                    audio::capture_stop();
                    clock::for_audio().await;
                    dec = decim(listen);
                    audio::capture_start();
                    continue;
                }
                let base = half as usize * BLOCK_IN;
                let mut out = [0i16; BLOCK_OUT];
                let mut n = 0;
                let mut clips = 0;
                for s in &audio::ADC_BUF[base..base + BLOCK_IN] {
                    let s = s.load(Relaxed);
                    clips += ferrite_core::rxlevel::at_rail(s) as u32; // TERM-32.1
                    dec.push(s, |x| {
                        if n < BLOCK_OUT {
                            out[n] = x;
                            n += 1;
                        }
                    });
                }
                #[cfg(feature = "bench")]
                if let Some(m) = &mut meter {
                    for s in &audio::ADC_BUF[base..base + BLOCK_IN] {
                        if m.push(s.load(Relaxed)) {
                            let r = m.report;
                            METER.lock(|c| c.set(r));
                        }
                    }
                }
                if clips != 0 {
                    AUDIO_CLIPS.fetch_add(clips, Relaxed);
                }
                peak = out[..n].iter().fold(peak, |p, &x| p.max((x as i32).abs()));
                lvl.0 = out[..n].iter().fold(lvl.0, |p, &x| p.max(x.unsigned_abs()));
                if halves.is_multiple_of(LVL_HALVES) {
                    lvl = (0, lvl.0);
                }
                if halves.is_multiple_of(PEAK_HALVES) {
                    AUDIO_PEAK.store(peak as u32, Relaxed);
                    peak = 0;
                }
                match &mut stream {
                    Stream::Off => {}
                    Stream::Listen { pack, sender, agc } => {
                        // LINK-13.8: scaled for the PC only, held while nothing is heard
                        let open = ferrite_core::rxaudio::unpack_source(crate::chan::AUDIO_SRC.load(Relaxed)).1 & ferrite_core::rxaudio::SQ_OPEN != 0;
                        let mut y = out;
                        // the AGC's steps are per 2 ms chunk (its release rate), whatever the half
                        for c in y[..n].chunks_mut(ferrite_core::rxlevel::CHUNK) {
                            agc.chunk(c, open);
                        }
                        AUDIO_GAIN.store(agc.gain() as u32, Relaxed);
                        let mut made = false;
                        for &x in &y[..n] {
                            pack.push(x, |b| {
                                AUDIO_MADE.fetch_add(1, Relaxed);
                                sender.block(b);
                                made = true;
                            });
                        }
                        if !made {
                            sender.drain(false); // decision 331: blocks left waiting go as soon as there's room
                        }
                    }
                    // LINK-13.9: the decoders' samples as they are (no gain)
                    #[cfg(feature = "bench")]
                    Stream::Raw(r) => r.chunk(&out[..n]),
                }
                if let Some(cfg) = ftx {
                    ftx_coarse(cfg, &out[..n]);
                }
                feed(&out[..n], lvl.0.max(lvl.1), &mut heard, &mut since_cap);
                // NRRW decode switches to TOP, which needs no audio running (PWR-26.4): pause the
                // capture until the UI task is done with the capture.
                if nrrw_decoding() && capturing {
                    audio::capture_stop();
                    audio::ADC_HALF.reset();
                    NRRW_PAUSED.store(true, Release);
                    capturing = false;
                }
                #[cfg(feature = "bench")]
                WORK_MAX_US.fetch_max(crate::hal::time::cycles().wrapping_sub(t0) / mhz, Relaxed);
            }
            Either4::Fourth(None) => {} // a stop with nothing playing
            #[cfg(not(all(feature = "tx", feature = "bench")))]
            Either4::Fourth(Some(never)) => match never {},
            #[cfg(all(feature = "tx", feature = "bench"))]
            Either4::Fourth(Some((g, eq))) => {
                if capturing {
                    audio::capture_stop();
                }
                play_test(g, eq).await;
                if capturing {
                    clock::for_audio().await;
                    dec = decim(listen);
                    audio::capture_start();
                }
            }
            Either4::Third(Either::Second(send)) => {
                if matches!(slot_mark().phase, SlotPhase::Aborting | SlotPhase::AbortFailed) {
                    // T3: never start new-mode audio while the APRS abort safe exit is unfinished.
                    SSTV_DONE.signal(false);
                    crate::chan::TERM_WAKE.signal(());
                } else {
                    // SSTV-5: the picture out of DAC1; the capture (SSTV's own, on its screen) back after
                    if capturing {
                        audio::capture_stop();
                    }
                    let whole = play_sstv(send).await;
                    if capturing {
                        clock::for_audio().await;
                        adc::init();
                        dec = decim(listen);
                        audio::capture_start();
                    }
                    SSTV_DONE.signal(whole);
                    crate::chan::TERM_WAKE.signal(());
                }
            }
            Either4::Third(Either::First((tag, frame))) => {
                let aborting = afsk_abort_active();
                if !tag.accepts_burst(slot_mark(), aborting) {
                    // Stale epoch/arm or an aborted send: drop the burst without starting the DAC or signalling
                    // done. Ask the top to finish/retry the slot decision when an abort is active.
                    if aborting {
                        slot_dirty = true;
                        crate::chan::TERM_WAKE.signal(());
                    }
                } else {
                    if capturing {
                        audio::capture_stop();
                    }
                    APRS_PLAY_ACTIVE.store(true, Release);
                    let ended_early = play(&frame).await;
                    APRS_PLAY_ACTIVE.store(false, Release);
                    if ended_early || afsk_abort_active() {
                        // T3: DAC stopped and the burst discarded; no `AFSK_DONE(true)` for an aborted send.
                        capturing = false;
                        slot_dirty = true;
                        crate::chan::TERM_WAKE.signal(());
                    } else {
                        // PWR-26.9.1: a digipeater's copy comes back before the squelch's open reaches here (Alex,
                        // Nov 4, clear: the speaker broke squelch on the echo, nothing framed): capture now,
                        // whatever the squelch.
                        if running == DecoderKind::Afsk {
                            tail = tail.max(ferrite_core::msg::AFTER_TX_MS / HALF_MS);
                        }
                        let want = capturing || running == DecoderKind::Afsk;
                        if want {
                            clock::for_audio().await;
                            if !capturing {
                                adc::init();
                            }
                            dec = decim(listen);
                            audio::capture_start();
                        }
                        capturing = want;
                        AFSK_DONE_EPOCH.store(tag.epoch, Release);
                        AFSK_DONE_TOKEN.store(tag.token, Release);
                        AFSK_DONE.signal(true);
                        crate::chan::TERM_WAKE.signal(()); // the UI task's APRS unkeys now, not at its next 20 ms pass
                    }
                }
            }
            }
        }
    }
}

/// One frame out of DAC1: both halves filled, then each half refilled as it goes out; mid-scale after the last
/// sample, and stopped once that has played too. `true` when an abort stopped it early (DAC stopped, burst
/// discarded; the caller must not signal `AFSK_DONE(true)`). The DAC wait is checked every half (2.7 ms), never
/// waiting out a whole frame after an abort.
async fn play(f: &Burst) -> bool {
    // The TX delay's flags first: the transmitter's key-up fits in them. FX.25 (APRS-45) when a frame alone asks
    // for it; KISS-14: a client's frames back to back.
    let cfg = afsk_tx_at(f.txdelay_10ms as u16 * 10, f.level);
    let mut enc = None;
    let mut m = uafsk::Modulator::from_bits(burst_bits(&f.b[..f.len as usize], f.fx25, &cfg, &mut enc), cfg);
    let fill = |half: usize, m: &mut uafsk::Modulator<TxBits>| -> bool {
        let mut more = true;
        for d in &audio::DAC_BUF[half * BLOCK_DAC..(half + 1) * BLOCK_DAC] {
            let s = if more { m.next() } else { None };
            more &= s.is_some();
            d.store(to_dac(s.unwrap_or(0)), Relaxed);
        }
        more
    };
    let mut more = fill(0, &mut m) && fill(1, &mut m);
    clock::for_audio().await; // PWR-26.4
    if afsk_abort_active() {
        return true;
    }
    audio::DAC_HALF.reset();
    audio::play_start();
    // After the modulator ends: one half of silence written, then wait for it to play. Each half (2.7 ms) checks
    // the abort flag; an abort stops the DAC at the next half.
    let mut tail = 2;
    let mut aborted = false;
    while tail > 0 {
        let half = audio::DAC_HALF.wait().await as usize;
        if afsk_abort_active() {
            aborted = true;
            break;
        }
        if more {
            more = fill(half, &mut m);
        } else {
            fill(half, &mut m);
            tail -= 1;
        }
    }
    audio::play_stop();
    aborted
}

/// SSTV-5: a picture to send, read from its slot a few rows ahead (the SPI flash, `part_read`: never inside the
/// sample loop) or drawn (the test card).
struct FlashPic {
    src: u8,
    call: [u8; 10],
    /// The stored picture's lines (SSTV-5.3: a shorter one repeats its last), and the rows skipped at the top
    /// (Robot 36's 240 from the middle of 256).
    lines: u16,
    skip: u16,
    /// The stored pixels' format and, for a picture to send, its palette.
    pixels: u8,
    palette: [u8; ferrite_core::sstv::PALETTE_LEN],
    rows: [[u8; ferrite_core::sstv::ROW_LEN]; 4],
    tag: [u16; 4],
}

impl FlashPic {
    #[inline(never)]
    fn new(s: &ferrite_core::sstv::Send, mode: &usstv::Mode) -> FlashPic {
        use ferrite_core::sstv::{palette_addr, slot_addr, Header, HEADER_LEN, LINES, PALETTE_LEN, PIXEL_INDEXED, PIXEL_RGB332, TEST_CARD};
        let mut lines = LINES as u16;
        let mut pixels = PIXEL_RGB332;
        let mut palette = [0xFFu8; PALETTE_LEN];
        if s.src != TEST_CARD {
            let mut h = [0xFFu8; HEADER_LEN];
            if let Some(h) = crate::store::part_read(slot_addr(s.src), &mut h).then(|| Header::decode(&h)).flatten() {
                lines = h.lines.unwrap_or(LINES as u16).max(1);
                pixels = h.pixels;
                if pixels == PIXEL_INDEXED {
                    crate::store::part_read(palette_addr(s.src), &mut palette);
                }
            }
        }
        // SSTV-5.3: the picture's own middle (a 256-line one sent in Robot 36 loses 8 at each end; a 240-line one none).
        let skip = lines.saturating_sub(mode.lines) / 2;
        FlashPic { src: s.src, call: s.call, lines, skip, pixels, palette, rows: [[0x80; ferrite_core::sstv::ROW_LEN]; 4], tag: [u16::MAX; 4] }
    }

    fn row_of(&self, y: usize) -> u16 {
        ((y as u16).saturating_add(self.skip)).min(self.lines - 1)
    }

    /// The rows frame `f` and the next use, read now if they aren't here.
    fn prefetch(&mut self, mode: &usstv::Mode, f: u16) {
        if self.src == ferrite_core::sstv::TEST_CARD {
            return;
        }
        let used = |f: u16| -> core::ops::Range<u16> {
            let l = mode.lines_of(f);
            match mode.layout {
                usstv::mode::Layout::Robot if f.is_multiple_of(2) => f..(f + 2).min(mode.lines),
                usstv::mode::Layout::Robot => f - 1..f + 1,
                _ => l,
            }
        };
        let (a, b) = (used(f), used((f + 1).min(mode.frames - 1)));
        let want = a.start.min(b.start)..a.end.max(b.end);
        for y in want.clone() {
            let r = self.row_of(y as usize);
            if self.tag.contains(&r) {
                continue;
            }
            let Some(k) = (0..4).find(|&k| !want.clone().any(|w| self.row_of(w as usize) == self.tag[k])) else { return };
            if crate::store::part_read(ferrite_core::sstv::row_addr(self.src, r), &mut self.rows[k]) {
                self.tag[k] = r;
            }
        }
    }
}

impl usstv::Picture for FlashPic {
    fn rgb(&mut self, x: usize, y: usize) -> (u8, u8, u8) {
        if self.src == ferrite_core::sstv::TEST_CARD {
            return ferrite_core::sstv::test_card(x, self.row_of(y) as usize, &self.call);
        }
        let r = self.row_of(y);
        match self.tag.iter().position(|&t| t == r) {
            Some(k) => {
                let px = self.rows[k][x];
                let v = match self.pixels {
                    ferrite_core::sstv::PIXEL_INDEXED => ferrite_core::sstv::palette_rgb565(&self.palette, px).unwrap_or(0),
                    ferrite_core::sstv::PIXEL_RGB332 => ferrite_core::sstv::rgb332_to_rgb565(px),
                    _ => 0,
                };
                usstv::color::from565(v)
            }
            None => (128, 128, 128), // not read in time: grey
        }
    }
}

/// SSTV-5: a picture out of DAC1, VIS first, until it ends or [`SSTV_STOP`]; true when all of it went.
async fn play_sstv(s: ferrite_core::sstv::Send) -> bool {
    let Some(mode) = usstv::Mode::by_vis(s.vis) else { return false };
    let mut pic = FlashPic::new(&s, mode);
    let mut e = usstv::Encoder::new(mode, ferrite_core::audio::DAC_HZ, s.amp);
    SSTV_STOP.store(false, Relaxed);
    SSTV_FRAME.store(0, Relaxed);
    pic.prefetch(mode, 0);
    let fill = |half: usize, e: &mut usstv::Encoder, pic: &mut FlashPic, more: bool| -> bool {
        let mut more = more;
        for d in &audio::DAC_BUF[half * BLOCK_DAC..(half + 1) * BLOCK_DAC] {
            let x = if more { e.next(pic) } else { None };
            more &= x.is_some();
            d.store(to_dac(x.unwrap_or(0)), Relaxed);
        }
        more
    };
    let mut more = fill(0, &mut e, &mut pic, true);
    more = fill(1, &mut e, &mut pic, more);
    clock::for_audio().await; // PWR-26.4
    audio::DAC_HALF.reset();
    audio::play_start();
    let mut stopped = false;
    let mut tail = 2;
    while tail > 0 {
        let half = audio::DAC_HALF.wait().await as usize;
        if more && SSTV_STOP.load(Relaxed) {
            (more, stopped) = (false, true);
        }
        if more {
            pic.prefetch(mode, e.frame());
            SSTV_FRAME.store(e.frame() as u32, Relaxed);
        } else {
            tail -= 1;
        }
        more = fill(half, &mut e, &mut pic, more);
    }
    audio::play_stop();
    !stopped
}

/// TERM-33, TERM-34: the test signal out of DAC1 until [`TXTEST`] says stop (None); a new generator (Some) takes
/// over from the next half filled, DAC1 still running (the suite's steps). Each generator loops or ends in silence
/// by itself. Then a half of silence, and stopped once that has played. TERM-33.16: the samples through the
/// equaliser asked for (its 380-byte delay line lives here, in the DSP task's future: bench builds only).
#[cfg(all(feature = "tx", feature = "bench"))]
async fn play_test(mut g: ferrite_core::txtest::Gen, eq: ferrite_core::txeq::Eq) {
    use ferrite_core::txeq::Fir;
    let mut fir = Fir::new(eq);
    let fill = |half: usize, g: Option<&mut ferrite_core::txtest::Gen>, fir: &mut Fir| match g {
        Some(g) => {
            for d in &audio::DAC_BUF[half * BLOCK_DAC..(half + 1) * BLOCK_DAC] {
                d.store(to_dac(fir.run(g.sample())), Relaxed);
            }
        }
        None => {
            for d in &audio::DAC_BUF[half * BLOCK_DAC..(half + 1) * BLOCK_DAC] {
                d.store(to_dac(0), Relaxed);
            }
        }
    };
    fill(0, Some(&mut g), &mut fir);
    fill(1, Some(&mut g), &mut fir);
    clock::for_audio().await; // PWR-26.4
    audio::DAC_HALF.reset();
    audio::play_start();
    loop {
        use embassy_futures::select::{select, Either};
        match select(audio::DAC_HALF.wait(), TXTEST.wait()).await {
            Either::First(half) => fill(half as usize, Some(&mut g), &mut fir),
            Either::Second(Some((next, e))) => {
                g = next;
                if e != fir.eq() {
                    fir = Fir::new(e);
                }
            }
            Either::Second(None) => break,
        }
    }
    // Both halves silent, so whichever plays next is mid-scale; then off.
    for _ in 0..2 {
        let half = audio::DAC_HALF.wait().await as usize;
        fill(half, None, &mut fir);
    }
    audio::play_stop();
}
