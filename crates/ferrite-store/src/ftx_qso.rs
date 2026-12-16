//! Persistent FT8 QSO log in SPI flash (`FTX_QSO`: 4 sectors × 63 records × 64 B = 252 records).
//!
//! Each 4 KB sector holds 63 fixed-size 64-byte records with a trailing 64 B left free for
//! [`crate::scratch`] recovery footers. New records are programmed straight into erased (`0xFF`)
//! slots; updates to an existing `(my_call, peer_call, band, start_time)` record rewrite its sector
//! atomically through `SCRATCH_RING` only when bytes actually change.

use crate::io::Flash;
use crate::{crc16, scratch, u16_at, u32_at, Nor, Result, SECTOR};
use core::cell::Cell;
use ferrite_core::ftx_qso::{band_id, ieq, record_worked_flags, FtxQso, LogMode, StrBuf, CALL_CAP};
use ferrite_core::layout::FTX_QSO;

pub const REC_LEN: usize = 64;
pub const PER_SECTOR: u32 = 63;
const SECTORS: u32 = (FTX_QSO.end - FTX_QSO.start) / SECTOR;
pub const CAP: u32 = SECTORS * PER_SECTOR;
const MAGIC: [u8; 2] = [0xF8, 0x01];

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

    /// Six-tuple `worked` check across all confirmed (`!doubtful`) records.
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
        if q.my_call.is_empty() || q.peer_call.is_empty() || q.start_time == 0 {
            return Ok(());
        }
        let b_id = band_id(q.freq);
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
            if old.start_time == q.start_time
                && band_id(old.freq) == b_id
                && ieq(old.my_call.as_bytes(), q.my_call.as_bytes())
                && ieq(old.peer_call.as_bytes(), q.peer_call.as_bytes())
            {
                // Merge monotonically: preserve non-empty grids, confirmed status, higher stage, non-zero tx_hz/rx_hz.
                let mut merged = *q;
                merged.stage = merged.stage.max(old.stage);
                merged.doubtful = old.doubtful && q.doubtful;
                if merged.my_grid == [0; 4] {
                    merged.my_grid = old.my_grid;
                }
                if merged.peer_grid == [0; 4] {
                    merged.peer_grid = old.peer_grid;
                }
                if merged.tx_hz == 0 {
                    merged.tx_hz = old.tx_hz;
                }
                if merged.rx_hz == 0 {
                    merged.rx_hz = old.rx_hz;
                }
                if merged.end_time < old.end_time {
                    merged.end_time = old.end_time;
                }
                let new_raw = encode(seq, &merged);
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
        let addr = Self::addr(next_seq);
        let sec_base = addr - addr % SECTOR;
        if next_seq.is_multiple_of(PER_SECTOR) && !f.blank(sec_base, SECTOR)? {
            f.erase(sec_base).await?;
        }
        let raw = encode(next_seq, q);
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
        let next_seq = self.newest.get().map_or(0, |n| n.wrapping_add(1));
        let addr = Self::addr(next_seq);
        let sec_base = addr - addr % SECTOR;
        if next_seq.is_multiple_of(PER_SECTOR) && !f.blank(sec_base, SECTOR)? {
            f.erase(sec_base).await?;
        }
        f.program(addr, &encode(next_seq, q)).await?;
        self.newest.set(Some(next_seq));
        let min_oldest = next_seq.saturating_sub(CAP - 1);
        if self.oldest.get() < min_oldest {
            self.oldest.set(min_oldest);
        }
        Ok(())
    }
}

pub fn encode(seq: u32, q: &FtxQso) -> [u8; REC_LEN] {
    let mut b = [0xFFu8; REC_LEN];
    b[0..4].copy_from_slice(&seq.to_le_bytes());
    b[4..6].copy_from_slice(&MAGIC);
    b[6] = q.stage.clamp(1, 6);
    b[7] = u8::from(q.doubtful);
    b[8..12].copy_from_slice(&q.start_time.to_le_bytes());
    b[12..16].copy_from_slice(&q.end_time.to_le_bytes());
    b[16..28].fill(0);
    let mc = q.my_call.as_bytes();
    b[16..16 + mc.len().min(CALL_CAP)].copy_from_slice(&mc[..mc.len().min(CALL_CAP)]);
    b[28..40].fill(0);
    let pc = q.peer_call.as_bytes();
    b[28..28 + pc.len().min(CALL_CAP)].copy_from_slice(&pc[..pc.len().min(CALL_CAP)]);
    b[40] = q.rst_sent as u8;
    b[41] = q.rst_rcvd as u8;
    b[42..46].copy_from_slice(&q.my_grid);
    b[46..50].copy_from_slice(&q.peer_grid);
    b[50..54].copy_from_slice(&q.freq.to_le_bytes());
    b[54..56].copy_from_slice(&q.tx_hz.to_le_bytes());
    b[56..58].copy_from_slice(&q.rx_hz.to_le_bytes());
    // Byte 58: mode in the low 4 bits. The high nibble stays erased (`0xF`). 59..62 stay `0xFF`.
    b[58] = 0xF0 | q.mode.nibble();
    let c = crc16(&b[..62]);
    b[62..64].copy_from_slice(&c.to_le_bytes());
    b
}

pub fn decode_with_seq(b: &[u8; REC_LEN], seq: u32) -> Option<FtxQso> {
    if u32_at(b, 0) != seq || b[4..6] != MAGIC || crc16(&b[..62]) != u16_at(b, 62) {
        return None;
    }
    let stage = b[6];
    if !(1..=6).contains(&stage) {
        return None;
    }
    let start_time = u32_at(b, 8);
    if start_time == 0 {
        return None;
    }
    let end_time = u32_at(b, 12);
    let mc_len = b[16..28].iter().position(|&c| c == 0).unwrap_or(CALL_CAP);
    let pc_len = b[28..40].iter().position(|&c| c == 0).unwrap_or(CALL_CAP);
    if mc_len == 0 || pc_len == 0 {
        return None;
    }
    let mut my_grid = [0u8; 4];
    my_grid.copy_from_slice(&b[42..46]);
    let mut peer_grid = [0u8; 4];
    peer_grid.copy_from_slice(&b[46..50]);
    Some(FtxQso {
        start_time,
        end_time,
        my_call: StrBuf::from_bytes(&b[16..16 + mc_len]),
        peer_call: StrBuf::from_bytes(&b[28..28 + pc_len]),
        stage,
        doubtful: (b[7] & 1) != 0,
        rst_sent: b[40] as i8,
        rst_rcvd: b[41] as i8,
        my_grid,
        peer_grid,
        freq: u32_at(b, 50),
        tx_hz: u16_at(b, 54),
        rx_hz: u16_at(b, 56),
        mode: LogMode::from_nibble(b[58]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block;
    use crate::sim::SimFlash;
    use ferrite_core::freq::mhz;

    fn sample(peer: &[u8], start: u32, stage: u8, doubtful: bool) -> FtxQso {
        FtxQso {
            start_time: start,
            end_time: start + 15,
            my_call: StrBuf::from_bytes(b"BG7NZL"),
            peer_call: StrBuf::from_bytes(peer),
            stage,
            doubtful,
            rst_sent: -8,
            rst_rcvd: -12,
            my_grid: *b"OL63",
            peer_grid: *b"FN42",
            freq: mhz(28) + 7_400,
            tx_hz: 1500,
            rx_hz: 1420,
            mode: LogMode::FT8,
        }
    }

    #[test]
    fn round_trip_upsert_and_remount() {
        let nor = SimFlash::new();
        let f = Flash::new(nor);
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();
        assert_eq!(log.len(), 0);

        let q1 = sample(b"K1ABC", 1_700_000_000, 4, true);
        block(log.upsert(&f, &q1)).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log.worked(&f, b"BG7NZL", Some(*b"OL63"), 10, b"K1ABC", Some(*b"FN42")), (false, false));

        // Same key upgraded to confirmed (doubtful=false) updates in place, no duplicate row.
        let mut q2 = q1;
        q2.stage = 5;
        q2.doubtful = false;
        q2.end_time = q1.start_time + 45;
        block(log.upsert(&f, &q2)).unwrap();
        assert_eq!(log.len(), 1);
        let got = log.read(&f, 0).unwrap();
        assert!(!got.doubtful);
        assert_eq!(got.stage, 5);
        assert_eq!(log.worked(&f, b"BG7NZL", Some(*b"OL63"), 10, b"K1ABC", Some(*b"FN42")), (true, true));

        // Fresh index remount recovers everything.
        let log2 = FtxQsoLog::new();
        block(log2.mount(&f)).unwrap();
        assert_eq!(log2.len(), 1);
        assert_eq!(log2.read(&f, 0).unwrap(), got);
    }

    #[test]
    fn mode_nibble_and_an_erased_byte_still_mounts() {
        let q = sample(b"K1ABC", 1_700_000_000, 5, false);
        let ft8 = encode(0, &q);
        assert_eq!(ft8[58], 0xF0, "FT8 is the low nibble, high nibble stays erased");
        assert_eq!(&ft8[59..62], &[0xFF, 0xFF, 0xFF]);
        let mut ft4 = q;
        ft4.mode = LogMode::FT4;
        assert_eq!(encode(0, &ft4)[58], 0xF1);

        let mut old = ft8;
        old[58] = 0xFF;
        let c = crc16(&old[..62]);
        old[62..64].copy_from_slice(&c.to_le_bytes());
        let f = Flash::new(SimFlash::new());
        block(f.program(FTX_QSO.start, &old)).unwrap();
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();
        assert_eq!(log.len(), 1);
        let got = log.read(&f, 0).unwrap();
        assert_eq!(got.mode, LogMode::UNKNOWN);
        assert_eq!(got.peer_call.as_bytes(), b"K1ABC");
    }

    #[test]
    fn wraps_cleanly_past_252_records() {
        let nor = SimFlash::new();
        let f = Flash::new(nor);
        let log = FtxQsoLog::new();
        block(log.mount(&f)).unwrap();

        for i in 0..260u32 {
            let q = sample(b"W1AW", 1_700_000_000 + i * 30, 5, false);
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
        block(log.upsert(&f, &sample(b"K1ABC", 1_700_000_000, 5, false))).unwrap();
        block(log.wipe(&f)).unwrap();
        assert_eq!(log.len(), 0);
        let older = sample(b"W1AW", 1_700_000_100, 4, true);
        let newer = sample(b"K1ABC", 1_700_000_200, 6, false);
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
}
