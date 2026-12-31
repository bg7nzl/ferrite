//! Persistent FT8 QSO log in SPI flash (`FTX_QSO`: 4 sectors × 63 records × 64 B = 252 records).
//!
//! Each 4 KB sector holds 63 fixed-size 64-byte records with a trailing 64 B left free for
//! [`crate::scratch`] recovery footers. New records are programmed straight into erased (`0xFF`)
//! slots; updates to an existing `(my_call, peer_call, band, start_time)` record rewrite its sector
//! atomically through `SCRATCH_RING` only when bytes actually change.

use crate::io::Flash;
use crate::{crc16, scratch, u16_at, u32_at, Nor, Result, SECTOR};
use core::cell::Cell;
use ferrite_core::ftx_qso::{decode_record, encode_record, record_ok, record_worked_flags, FtxQso};
use ferrite_core::layout::FTX_QSO;

pub const REC_LEN: usize = 64;
pub const PER_SECTOR: u32 = 63;
const SECTORS: u32 = (FTX_QSO.end - FTX_QSO.start) / SECTOR;
pub const CAP: u32 = SECTORS * PER_SECTOR;
const MAGIC: [u8; 2] = [0xF8, 0x02];

const _: () = assert!(SECTORS == 4);
const _: () = assert!(CAP == 252);
const _: () = assert!(PER_SECTOR as usize * REC_LEN <= scratch::FOOTER_AT as usize);

/// Compact RAM index for the FT8 QSO flash ring (12 B).
pub struct FtxQsoLog {
    newest: Cell<Option<u32>>,
    oldest: Cell<u32>,
    /// FT8MAP-17: how often the log was wiped, so the map redraws a cleared/refilled log at the same count.
    clear_gen: Cell<u32>,
}

impl Default for FtxQsoLog {
    fn default() -> Self {
        Self::new()
    }
}

impl FtxQsoLog {
    pub const fn new() -> Self {
        Self { newest: Cell::new(None), oldest: Cell::new(0), clear_gen: Cell::new(0) }
    }

    /// FT8MAP-17: a counter that moves on each wipe (not on appends or updates).
    pub fn clear_gen(&self) -> u32 {
        self.clear_gen.get()
    }

    pub fn len(&self) -> u16 {
        self.newest.get().map_or(0, |n| (n.saturating_sub(self.oldest.get()) + 1).min(CAP) as u16)
    }

    pub fn is_empty(&self) -> bool {
        self.newest.get().is_none()
    }

    fn addr(seq: u32) -> u32 {
        let s = seq % CAP;
        FTX_QSO.start + (s / PER_SECTOR) * SECTOR + (s % PER_SECTOR) * REC_LEN as u32
    }

    fn seq_of(&self, i: u16) -> Option<u32> {
        let newest = self.newest.get()?;
        let n = self.len();
        if i >= n {
            return None;
        }
        Some(newest - u32::from(i))
    }

    /// Scan all 4 sectors at mount, build `newest`/`oldest`, and repair any torn slots left by a power cut.
    pub async fn mount<N: Nor>(&self, f: &Flash<N>) -> Result {
        let (mut newest, mut oldest): (Option<u32>, u32) = (None, u32::MAX);
        for sec in 0..SECTORS {
            let base = FTX_QSO.start + sec * SECTOR;
            let (good, bad) = {
                let mut b = [0u8; REC_LEN];
                let (mut good, mut bad) = (0u32, 0u64);
                for k in 0..PER_SECTOR {
                    f.raw_read(base + k * REC_LEN as u32, &mut b)?;
                    if b == [0xFF; REC_LEN] {
                        continue;
                    }
                    let seq = u32_at(&b, 0);
                    if seq % CAP == sec * PER_SECTOR + k && decode_with_seq(&b, seq).is_some() {
                        good += 1;
                        newest = Some(newest.map_or(seq, |n| n.max(seq)));
                        oldest = oldest.min(seq);
                    } else {
                        bad |= 1u64 << k;
                    }
                }
                (good, bad)
            };
            if bad != 0 && good == 0 {
                f.erase(base).await?;
            } else if bad != 0 {
                scratch::rewrite(f, base, &|o, piece| {
                    for (i, x) in piece.iter_mut().enumerate() {
                        let k = (o + i as u32) / REC_LEN as u32;
                        if k < PER_SECTOR && (bad & (1u64 << k)) != 0 {
                            *x = 0xFF;
                        }
                    }
                })
                .await?;
            }
        }
        if let Some(n) = newest {
            oldest = oldest.max(n.saturating_sub(CAP - 1));
        }
        self.newest.set(newest);
        self.oldest.set(if newest.is_some() { oldest } else { 0 });
        Ok(())
    }

    pub fn clear_index(&self) {
        self.newest.set(None);
        self.oldest.set(0);
    }

    /// Read record `i`, newest first (`0` = newest).
    pub fn read<N: Nor>(&self, f: &Flash<N>, i: u16) -> Option<FtxQso> {
        let seq = self.seq_of(i)?;
        let mut b = [0u8; REC_LEN];
        f.read(Self::addr(seq), &mut b).ok()?;
        decode_with_seq(&b, seq)
    }

    /// Six-tuple `worked` check across all completed (`complete`) records.
    pub fn worked<N: Nor>(
        &self,
        f: &Flash<N>,
        my_call: &[u8],
        my_grid4: Option<[u8; 4]>,
        band: u8,
        peer_call: &[u8],
        peer_grid4: Option<[u8; 4]>,
    ) -> (bool, bool) {
        let (mut cw, mut gw) = (false, false);
        let n = self.len();
        for i in 0..n {
            if let Some(rec) = self.read(f, i) {
                let (c, g) = record_worked_flags(&rec, my_call, my_grid4, band, peer_call, peer_grid4);
                cw |= c;
                gw |= g;
                if cw && (gw || peer_grid4.is_none()) {
                    break;
                }
            }
        }
        (cw, gw)
    }

    /// Idempotent upsert by `(my_call, peer_call, band, start_time)`.
    /// Updates an existing matching record in place via `scratch::rewrite` (only when bytes differ);
    /// otherwise appends a new record into the next erased slot, erasing the oldest sector on wrap.
    pub async fn upsert<N: Nor>(&self, f: &Flash<N>, q: &FtxQso) -> Result {
        // Only records the layout can store and read back go to flash; an invalid one is refused
        // silently (no slot written, `newest` unchanged, no bad slot left for the next mount).
        if q.my_call.is_empty() || q.peer_call.is_empty() || q.start_time == 0 || !record_ok(q) {
            return Ok(());
        }
        // Check recent records (up to 32 newest) for an existing same-key exchange.
        let scan = self.len().min(32);
        for i in 0..scan {
            let Some(seq) = self.seq_of(i) else { break };
            let addr = Self::addr(seq);
            let mut old_raw = [0u8; REC_LEN];
            if f.read(addr, &mut old_raw).is_err() {
                continue;
            }
            let Some(old) = decode_with_seq(&old_raw, seq) else { continue };
            if old.same_exchange(q) {
                let Some(new_raw) = encode(seq, &old.merged(*q)) else { return Ok(()) };
                if new_raw == old_raw {
                    return Ok(());
                }
                let sec_base = addr - addr % SECTOR;
                let off_in_sec = addr - sec_base;
                return scratch::rewrite(f, sec_base, &|o, piece| {
                    for (k, x) in piece.iter_mut().enumerate() {
                        let p = o + k as u32;
                        if p >= off_in_sec && p < off_in_sec + REC_LEN as u32 {
                            *x = new_raw[(p - off_in_sec) as usize];
                        }
                    }
                })
                .await;
            }
        }

        // Append a new record.
        let next_seq = self.newest.get().map_or(0, |n| n.wrapping_add(1));
        let Some(raw) = encode(next_seq, q) else { return Ok(()) };
        let addr = Self::addr(next_seq);
        let sec_base = addr - addr % SECTOR;
        if next_seq.is_multiple_of(PER_SECTOR) && !f.blank(sec_base, SECTOR)? {
            f.erase(sec_base).await?;
        }
        f.program(addr, &raw).await?;
        self.newest.set(Some(next_seq));
        let min_oldest = next_seq.saturating_sub(CAP - 1);
        if self.oldest.get() < min_oldest {
            self.oldest.set(min_oldest);
        }
        Ok(())
    }

    /// Erase the FT8 QSO sectors and forget the index. The records appended afterwards are the log.
    pub async fn wipe<N: Nor>(&self, f: &Flash<N>) -> Result {
        let mut a = FTX_QSO.start;
        while a < FTX_QSO.end {
            f.erase(a).await?;
            a += SECTOR;
        }
        self.clear_index();
        self.clear_gen.set(self.clear_gen.get().wrapping_add(1));
        Ok(())
    }

    /// Append `q` as the newest record. Does not merge an older one. Full at [`CAP`].
    pub async fn append<N: Nor>(&self, f: &Flash<N>, q: &FtxQso) -> Result {
        if self.len() as u32 >= CAP {
            return Err(crate::NorError);
        }
        if !record_ok(q) {
            return Ok(());
        }
        let next_seq = self.newest.get().map_or(0, |n| n.wrapping_add(1));
        let Some(raw) = encode(next_seq, q) else { return Ok(()) };
        let addr = Self::addr(next_seq);
        let sec_base = addr - addr % SECTOR;
        if next_seq.is_multiple_of(PER_SECTOR) && !f.blank(sec_base, SECTOR)? {
            f.erase(sec_base).await?;
        }
        f.program(addr, &raw).await?;
        self.newest.set(Some(next_seq));
        let min_oldest = next_seq.saturating_sub(CAP - 1);
        if self.oldest.get() < min_oldest {
            self.oldest.set(min_oldest);
        }
        Ok(())
    }
}

pub fn encode(seq: u32, q: &FtxQso) -> Option<[u8; REC_LEN]> {
    let mut b = encode_record(q)?;
    b[0..4].copy_from_slice(&seq.to_le_bytes());
    b[4..6].copy_from_slice(&MAGIC);
    let c = crc16(&b[..62]);
    b[62..64].copy_from_slice(&c.to_le_bytes());
    Some(b)
}

pub fn decode_with_seq(b: &[u8; REC_LEN], seq: u32) -> Option<FtxQso> {
    if u32_at(b, 0) != seq || b[4..6] != MAGIC || crc16(&b[..62]) != u16_at(b, 62) {
        return None;
    }
    decode_record(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block;
    use crate::sim::SimFlash;
    use ferrite_core::ftx_qso::StrBuf;
    fn sample(peer: &[u8], start: u32, stage: u8, complete: bool) -> FtxQso {
        FtxQso {
            start_time: start,
            end_time: start + 15,
            my_call: StrBuf::from_bytes(b"BG7NZL"),
            peer_call: StrBuf::from_bytes(peer),
            stage,
            complete,
            rst_sent: -8,
            rst_rcvd: -12,
            my_grid: *b"OL63",
            peer_grid: *b"FN42",
            tx_freq_hz: 28_074_000 + 1_500,
            tx_offset_hz: 1500,
            rx_carrier_hz: 28_074_000,
            rx_offset_hz: 1420,
            proto: ferrite_core::msg::FtxProto::Ft8,
            prop: ferrite_core::ftx_qso::FtxProp::Terrestrial,
            submode: 0,
        }
    }

    #[test]
    fn round_trip_upsert_and_remount() {
        let nor = SimFlash::new();
        let f = Flash::new(nor);
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();
        assert_eq!(log.len(), 0);

        let q1 = sample(b"K1ABC", 1_700_000_000, 4, false);
        block(log.upsert(&f, &q1)).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log.worked(&f, b"BG7NZL", Some(*b"OL63"), 10, b"K1ABC", Some(*b"FN42")), (false, false));

        // Same key upgraded to confirmed (complete=true) updates in place, no duplicate row.
        let mut q2 = q1;
        q2.stage = 5;
        q2.complete = true;
        q2.end_time = q1.start_time + 45;
        block(log.upsert(&f, &q2)).unwrap();
        assert_eq!(log.len(), 1);
        let got = log.read(&f, 0).unwrap();
        assert!(got.complete);
        assert_eq!(got.stage, 5);
        assert_eq!(log.worked(&f, b"BG7NZL", Some(*b"OL63"), 10, b"K1ABC", Some(*b"FN42")), (true, true));

        // Fresh index remount recovers everything.
        let log2 = FtxQsoLog::new();
        block(log2.mount(&f)).unwrap();
        assert_eq!(log2.len(), 1);
        assert_eq!(log2.read(&f, 0).unwrap(), got);
    }

    #[test]
    fn partial_reports_survive_upsert_and_remount() {
        use ferrite_core::ftx_qso::NO_RST;
        let f = Flash::new(SimFlash::new());
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();
        let mut q = sample(b"K1ABC", 1_700_000_000, 6, true);
        q.rst_rcvd = NO_RST;
        block(log.upsert(&f, &q)).unwrap();
        let update = FtxQso { rst_sent: NO_RST, rst_rcvd: 0, end_time: q.end_time + 15, ..q };
        block(log.upsert(&f, &update)).unwrap();
        block(log.upsert(&f, &q)).unwrap();

        let mounted = FtxQsoLog::new();
        block(mounted.mount(&f)).unwrap();
        assert_eq!(mounted.len(), 1);
        assert_eq!(mounted.read(&f, 0), Some(FtxQso { rst_sent: -8, ..update }));
    }

    #[test]
    fn record_framing_pins_seq_magic_crc_and_ff_padding() {
        let q = sample(b"K1ABC", 1_700_000_000, 5, true);
        let b = encode(42, &q).expect("valid");
        assert_eq!(b.len(), REC_LEN);
        assert_eq!(&b[0..4], &42u32.to_le_bytes());
        assert_eq!(&b[4..6], &[0xF8, 0x02], "new MAGIC");
        // Core owns 6..54; the 7 padding bytes stay 0xFF and the CRC covers 0..62.
        let mut layout = encode_record(&q).expect("valid");
        layout[0..4].copy_from_slice(&42u32.to_le_bytes());
        layout[4..6].copy_from_slice(&[0xF8, 0x02]);
        assert_eq!(&b[6..62], &layout[6..62]);
        assert_eq!(&b[55..62], &[0xFF; 7], "padding stays erased");
        let c = crc16(&b[..62]);
        assert_eq!(&b[62..64], &c.to_le_bytes());
        assert_eq!(decode_with_seq(&b, 42), Some(q));
        assert!(decode_with_seq(&b, 43).is_none(), "seq must match");
        let mut wrong_crc = b;
        wrong_crc[62] ^= 1;
        assert!(decode_with_seq(&wrong_crc, 42).is_none(), "CRC must match");
    }

    #[test]
    fn old_magic_record_is_cleared_on_first_mount() {
        let q = sample(b"K1ABC", 1_700_000_000, 5, true);
        let mut old = encode(0, &q).expect("valid");
        old[4..6].copy_from_slice(&[0xF8, 0x01]);
        let c = crc16(&old[..62]);
        old[62..64].copy_from_slice(&c.to_le_bytes());

        let f = Flash::new(SimFlash::new());
        for sec in 0..4u32 {
            let mut slot = old;
            slot[0..4].copy_from_slice(&(sec * PER_SECTOR).to_le_bytes());
            let c = crc16(&slot[..62]);
            slot[62..64].copy_from_slice(&c.to_le_bytes());
            block(f.program(FTX_QSO.start + sec * SECTOR, &slot)).unwrap();
        }
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();
        assert_eq!(log.len(), 0, "old-MAGIC records are not part of the new log");
        for sec in 0..4u32 {
            let mut b = [0u8; REC_LEN];
            f.raw_read(FTX_QSO.start + sec * SECTOR, &mut b).unwrap();
            assert_eq!(b, [0xFF; REC_LEN], "sector {sec} was erased by the mount");
        }
    }

    #[test]
    fn wraps_cleanly_past_252_records() {
        let nor = SimFlash::new();
        let f = Flash::new(nor);
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();

        for i in 0..260u32 {
            let q = sample(b"W1AW", 1_700_000_000 + i * 30, 5, true);
            block(log.upsert(&f, &q)).unwrap();
        }
        assert!(log.len() <= CAP as u16);
        assert_eq!(log.read(&f, 0).unwrap().start_time, 1_700_000_000 + 259 * 30);
    }

    #[test]
    fn wipe_then_append_is_the_new_log() {
        let f = Flash::new(SimFlash::new());
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();
        block(log.upsert(&f, &sample(b"K1ABC", 1_700_000_000, 5, true))).unwrap();
        block(log.wipe(&f)).unwrap();
        assert_eq!(log.len(), 0);
        let older = sample(b"W1AW", 1_700_000_100, 4, false);
        let newer = sample(b"K1ABC", 1_700_000_200, 6, true);
        block(log.append(&f, &older)).unwrap();
        block(log.append(&f, &newer)).unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log.read(&f, 0).unwrap().peer_call.as_bytes(), b"K1ABC");
        assert_eq!(log.read(&f, 1).unwrap().peer_call.as_bytes(), b"W1AW");
        let log2 = FtxQsoLog::new();
        block(log2.mount(&f)).unwrap();
        assert_eq!(log2.len(), 2);
        assert_eq!(log2.read(&f, 0).unwrap().start_time, newer.start_time);
    }

    #[test]
    fn invalid_upsert_and_append_leave_no_bad_slot() {
        let f = Flash::new(SimFlash::new());
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();
        let good = sample(b"K1ABC", 1_700_000_000, 4, false);
        block(log.upsert(&f, &good)).unwrap();
        assert_eq!(log.len(), 1);
        let newest = log.newest.get();
        assert_eq!(log.read(&f, 0), Some(good));

        let bad_call = FtxQso { peer_call: StrBuf::from_bytes(b"..."), ..good };
        assert!(!record_ok(&bad_call));
        block(log.upsert(&f, &bad_call)).unwrap();
        assert_eq!(log.len(), 1, "upsert refused the invalid call");
        assert_eq!(log.newest.get(), newest, "upsert left newest unchanged");

        let mut bad_stage = good;
        bad_stage.start_time += 30;
        bad_stage.stage = 7;
        assert!(!record_ok(&bad_stage));
        block(log.append(&f, &bad_stage)).unwrap();
        assert_eq!(log.len(), 1, "append refused the invalid stage");
        assert_eq!(log.newest.get(), newest, "append left newest unchanged");
        assert_eq!(log.read(&f, 0), Some(good), "the original record is untouched");

        let mounted = FtxQsoLog::new();
        block(mounted.mount(&f)).unwrap();
        assert_eq!(mounted.len(), 1, "no bad slot was programmed");
        assert_eq!(mounted.read(&f, 0), Some(good));

        let valid_upsert = sample(b"W1AW", 1_700_000_100, 5, true);
        block(log.upsert(&f, &valid_upsert)).unwrap();
        assert_eq!(log.len(), 2, "a valid upsert still writes");
        assert_eq!(log.read(&f, 0), Some(valid_upsert));
        let valid_append = sample(b"K2XYZ", 1_700_000_200, 5, true);
        block(log.append(&f, &valid_append)).unwrap();
        assert_eq!(log.len(), 3, "a valid append still writes");
        assert_eq!(log.read(&f, 0), Some(valid_append));

        let remount = FtxQsoLog::new();
        block(remount.mount(&f)).unwrap();
        assert_eq!(remount.len(), 3);
        assert_eq!(remount.read(&f, 0), Some(valid_append));
        assert_eq!(remount.read(&f, 1), Some(valid_upsert));
        assert_eq!(remount.read(&f, 2), Some(good));
    }
}
