//! Sub-10-Hz Vernier frequency synthesis across the BK4829 tuning range.
//!
//! `REG_38` / `REG_39` step the fractional-N PLL in 10 Hz increments (`10_000` mHz), while `REG_3B` trims the
//! 26 MHz crystal reference by about `5 Hz` (`5_000` mHz) per LSB at 26 MHz (`1 / 5_200_000` fractional pull per
//! LSB). Decreasing `REG_3B` by `xt` raises the crystal frequency and scales any synthesized PLL word `pll` to:
//!
//! `f_mhz = pll * 10_000 * (5_200_000 + xt) / 5_200_000 = pll * (5_200_000 + xt) / 520`
//!
//! Searching `xt` in `0..=600` (bounded by `base_3b`) and picking the nearest integer `pll` places arbitrary
//! millihertz targets within ~0.03 Hz across the amateur HF/VHF/UHF/23cm bands, and never worse than the 10 Hz
//! grid (`±5 Hz`) even at exact harmonics of the 26 MHz crystal or when `base_3b == 0`.

/// Nominal reference crystal frequency, Hz.
pub const XTAL_HZ: u32 = 26_000_000;
/// `REG_3B` pull sensitivity at [`XTAL_HZ`], millihertz per LSB (`5.000 Hz/LSB`).
pub const XTAL_PULL_MHZ: u32 = 5_000;
/// One LSB of `REG_38` / `REG_39` in millihertz (`10.000 Hz`).
pub const PLL_STEP_MHZ: u32 = 10_000;
/// Maximum downward offset from a chip's baseline `REG_3B`.
pub const MAX_XTAL_TRIM: u16 = 600;
/// Maximum 10 Hz word [`crate::Bk4829::set_freq`] can express without overflowing `u32` Hz.
pub const MAX_FREQ_WORD: u32 = u32::MAX / 10;
/// Maximum target frequency in millihertz corresponding to [`MAX_FREQ_WORD`].
pub const MAX_FREQ_MHZ: u64 = MAX_FREQ_WORD as u64 * PLL_STEP_MHZ as u64;
/// Entries retained by [`VernierCache`] (covers 16-FSK / 8-FSK tone sets without eviction).
pub const VERNIER_CACHE_CAP: usize = 16;

/// `XTAL_HZ / (XTAL_PULL_MHZ / 1000)` = `26_000_000 / 5`.
const PULL_DENOM_BASE: u64 = 5_200_000;
/// `PULL_DENOM_BASE / PLL_STEP_MHZ` = `5_200_000 / 10_000`.
const SUB_SCALE: u64 = 520;

/// Register pair and residual error for a Vernier-synthesized frequency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VernierTune {
    /// 10 Hz PLL word for `REG_38` (low 16 bits) and `REG_39` (high 16 bits).
    pub freq_word: u32,
    /// Crystal trim word for `REG_3B` (`base_3b - xtal_trim`).
    pub reg3b: u16,
    /// Signed residual `actual_mhz - target_mhz` in millihertz (`i16::MIN` if `mhz > MAX_FREQ_MHZ`).
    pub error_mhz: i16,
}

/// Approximate carrier pull sensitivity in millihertz per `REG_3B` LSB at `hz` (`5000 * hz / 26_000_000`).
pub const fn vernier_alpha_mhz(hz: u32) -> u32 {
    hz / 5_200
}

/// Solve the best `(freq_word, reg3b)` pair for target frequency `mhz` (millihertz, `1 Hz = 1_000 mHz`) around a
/// chip's baseline `REG_3B` (`base_3b`).
pub const fn vernier_solve(mhz: u64, base_3b: u16) -> VernierTune {
    let clamped = mhz > MAX_FREQ_MHZ;
    let target = if clamped { MAX_FREQ_MHZ } else { mhz };
    let num = SUB_SCALE * target;
    let limit = if base_3b < MAX_XTAL_TRIM { base_3b } else { MAX_XTAL_TRIM };

    let mut best_abs = u64::MAX;
    let mut best_diff = 0i64;
    let mut best_pll = 0u32;
    let mut best_xt = 0u16;

    let mut xt = 0u16;
    while xt <= limit {
        let denom = PULL_DENOM_BASE + xt as u64;
        let mut pll = (num + denom / 2) / denom;
        if pll > MAX_FREQ_WORD as u64 {
            pll = MAX_FREQ_WORD as u64;
        }
        let diff = (pll * denom) as i64 - num as i64;
        let abs = diff.unsigned_abs();
        if abs < best_abs {
            best_abs = abs;
            best_diff = diff;
            best_pll = pll as u32;
            best_xt = xt;
            if abs == 0 {
                break;
            }
        }
        xt += 1;
    }

    let error_mhz = if clamped {
        i16::MIN
    } else {
        let half = (SUB_SCALE / 2) as i64;
        let rounded = if best_diff >= 0 {
            (best_diff + half) / SUB_SCALE as i64
        } else {
            -(((-best_diff) + half) / SUB_SCALE as i64)
        };
        rounded as i16
    };

    VernierTune {
        freq_word: best_pll,
        reg3b: base_3b - best_xt,
        error_mhz,
    }
}

/// A resumable [`vernier_solve`]: the FTX symbol path steps it in slices while the PA is ramped down, so solving
/// does not hold the Radio task for the whole search.
#[derive(Clone, Copy, Debug)]
pub struct VernierJob {
    num: u64,
    base_3b: u16,
    limit: u16,
    clamped: bool,
    next_xt: u16,
    best_abs: u64,
    best_diff: i64,
    best_pll: u32,
    best_xt: u16,
    done: bool,
    tune: VernierTune,
}

impl VernierJob {
    pub fn new(mhz: u64, base_3b: u16) -> Self {
        let clamped = mhz > MAX_FREQ_MHZ;
        let target = if clamped { MAX_FREQ_MHZ } else { mhz };
        let limit = if base_3b < MAX_XTAL_TRIM { base_3b } else { MAX_XTAL_TRIM };
        Self {
            num: SUB_SCALE * target,
            base_3b,
            limit,
            clamped,
            next_xt: 0,
            best_abs: u64::MAX,
            best_diff: 0,
            best_pll: 0,
            best_xt: 0,
            done: false,
            tune: VernierTune { freq_word: 0, reg3b: 0, error_mhz: 0 },
        }
    }

    /// Run at most `budget` crystal-trim candidates; `Some(tune)` once the whole search is done.
    pub fn step(&mut self, budget: u16) -> Option<VernierTune> {
        if self.done {
            return Some(self.tune);
        }
        let mut left = budget;
        while self.next_xt <= self.limit && left > 0 {
            let xt = self.next_xt;
            self.next_xt += 1;
            let denom = PULL_DENOM_BASE + xt as u64;
            let mut pll = (self.num + denom / 2) / denom;
            if pll > MAX_FREQ_WORD as u64 {
                pll = MAX_FREQ_WORD as u64;
            }
            let diff = (pll * denom) as i64 - self.num as i64;
            let abs = diff.unsigned_abs();
            if abs < self.best_abs {
                self.best_abs = abs;
                self.best_diff = diff;
                self.best_pll = pll as u32;
                self.best_xt = xt;
                if abs == 0 {
                    self.next_xt = self.limit.saturating_add(1);
                    break;
                }
            }
            left -= 1;
        }
        if self.next_xt > self.limit {
            let error_mhz = if self.clamped {
                i16::MIN
            } else {
                let half = (SUB_SCALE / 2) as i64;
                let rounded = if self.best_diff >= 0 {
                    (self.best_diff + half) / SUB_SCALE as i64
                } else {
                    -(((-self.best_diff) + half) / SUB_SCALE as i64)
                };
                rounded as i16
            };
            self.tune = VernierTune { freq_word: self.best_pll, reg3b: self.base_3b - self.best_xt, error_mhz };
            self.done = true;
            return Some(self.tune);
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    mhz: u64,
    tune: VernierTune,
}

impl Entry {
    const ZERO: Self = Self {
        mhz: 0,
        tune: VernierTune {
            freq_word: 0,
            reg3b: 0,
            error_mhz: 0,
        },
    };
}

/// Fixed-capacity LRU cache of [`VernierTune`] solutions for one `base_3b`.
///
/// Switching `base_3b` (for instance, sharing one cache across two chips) automatically flushes stale entries.
#[derive(Clone, Copy, Debug)]
pub struct VernierCache {
    entries: [Entry; VERNIER_CACHE_CAP],
    base_3b: u16,
    len: u8,
}

impl Default for VernierCache {
    fn default() -> Self {
        Self::new()
    }
}

impl VernierCache {
    pub const fn new() -> Self {
        Self {
            entries: [Entry::ZERO; VERNIER_CACHE_CAP],
            base_3b: 0,
            len: 0,
        }
    }

    /// Drop all cached entries.
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Number of valid entries currently held (`0..=VERNIER_CACHE_CAP`).
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Look up `(mhz, base_3b)` without changing LRU order or computing on a miss.
    pub fn peek(&self, mhz: u64, base_3b: u16) -> Option<VernierTune> {
        if self.len == 0 || self.base_3b != base_3b {
            return None;
        }
        let n = (self.len as usize).min(VERNIER_CACHE_CAP);
        let mut i = 0;
        while i < n {
            if self.entries[i].mhz == mhz {
                return Some(self.entries[i].tune);
            }
            i += 1;
        }
        None
    }

    /// Resolve `(mhz, base_3b)`: returns a cached [`VernierTune`] on hit (promoting it to MRU) or solves and
    /// inserts it on miss, evicting the least-recently-used entry when full.
    pub fn get(&mut self, mhz: u64, base_3b: u16) -> VernierTune {
        if self.len > 0 && self.base_3b != base_3b {
            self.len = 0;
        }
        let n = (self.len as usize).min(VERNIER_CACHE_CAP);
        let mut i = 0;
        while i < n {
            if self.entries[i].mhz == mhz {
                let hit = self.entries[i];
                let mut j = i;
                while j > 0 {
                    self.entries[j] = self.entries[j - 1];
                    j -= 1;
                }
                self.entries[0] = hit;
                return hit.tune;
            }
            i += 1;
        }

        let tune = vernier_solve(mhz, base_3b);
        self.insert(mhz, base_3b, tune);
        tune
    }

    /// Cache an already solved `(mhz, base_3b)` pair (for a resumable [`VernierJob`]).
    pub fn insert(&mut self, mhz: u64, base_3b: u16, tune: VernierTune) {
        if self.len > 0 && self.base_3b != base_3b {
            self.len = 0;
        }
        let n = (self.len as usize).min(VERNIER_CACHE_CAP);
        let mut i = 0;
        while i < n {
            if self.entries[i].mhz == mhz {
                self.entries[i].tune = tune;
                return;
            }
            i += 1;
        }
        let shift = if n < VERNIER_CACHE_CAP {
            self.len = (n + 1) as u8;
            n
        } else {
            VERNIER_CACHE_CAP - 1
        };
        let mut j = shift;
        while j > 0 {
            self.entries[j] = self.entries[j - 1];
            j -= 1;
        }
        self.base_3b = base_3b;
        self.entries[0] = Entry { mhz, tune };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumable_job_matches_solve_at_any_budget() {
        for &(mhz, base_3b) in &[
            (50_314_506_250, 0x5880),
            (14_074_000_000, 0x5880),
            (146_520_123_000, 0x5A00),
            (MAX_FREQ_MHZ + 1, 0x5880),
            (123_456_789_000, 0),
            (435_610_000_000, 37),
        ] {
            let want = vernier_solve(mhz, base_3b);
            for budget in [1u16, 7, 64, 600] {
                let mut job = VernierJob::new(mhz, base_3b);
                let mut got = None;
                let mut polls = 0u32;
                while got.is_none() {
                    got = job.step(budget);
                    polls += 1;
                    assert!(polls < 10_000);
                }
                assert_eq!(got, Some(want), "mhz {mhz} base {base_3b:#x} budget {budget}");
                assert_eq!(job.step(budget), Some(want), "finished job repeats its result");
            }
        }
    }
}
