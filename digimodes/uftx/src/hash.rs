//! 22-bit callsign hashes and a fixed-capacity ring table.
//!
//! `hash22` matches `save_callsign` in ft8_lib. The call is packed in base 38
//! (` 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/`), right-padded with spaces out to 11 symbols.
//! `47055833459 * n58` is a wrapping `u64` product: C's `uint64_t` multiply is modulo 2^64.
//! The 22-bit hash is bits 42..63 of that product. The 12-bit and 10-bit hashes are `n22 >> 10`
//! and `n22 >> 12`.
//!
//! [`CallHashTable`] is a ring of owned callsigns. It drops the oldest entry when it is full.
//! `CallHashTable<16>` is 242 bytes. [`NoHash`] stores nothing, so a hashed call decodes as `<...>`.

/// Which slice of the 22-bit hash a lookup is asking for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashBits {
    /// The whole 22-bit value (`n22`), used by standard messages.
    Bits22,
    /// The top 12 bits (`n22 >> 10`), used by nonstandard messages.
    Bits12,
    /// The top 10 bits (`n22 >> 12`).
    Bits10,
}

/// Place a callsign's 22-bit hash is remembered, and later resolved.
///
/// `save` receives the hash already computed by [`hash22`]. `lookup` writes the stored call,
/// without angle brackets, into `out` and returns its length.
pub trait CallHash {
    /// Remember `call` under `n22`. A duplicate call refreshes the stored hash in place.
    fn save(&mut self, call: &str, n22: u32);

    /// Resolve `hash`. `None` when this table has no matching call.
    fn lookup(&self, bits: HashBits, hash: u32, out: &mut [u8; 11]) -> Option<usize>;
}

/// A hash interface that remembers nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHash;

impl CallHash for NoHash {
    fn save(&mut self, _call: &str, _n22: u32) {}

    fn lookup(&self, _bits: HashBits, _hash: u32, _out: &mut [u8; 11]) -> Option<usize> {
        None
    }
}

const HASH_MUL: u64 = 47_055_833_459;

/// 22-bit hash of `call`, or `None` when a character is outside the 38-symbol alphabet.
///
/// Only the first 11 characters contribute. Shorter calls are padded with spaces, matching
/// `save_callsign`.
#[must_use]
pub fn hash22(call: &str) -> Option<u32> {
    let bytes = call.as_bytes();
    let take = bytes.len().min(11);
    let mut n58 = 0u64;
    for index in 0..11 {
        let symbol = if index < take { symbol38(bytes[index])? } else { 0 };
        n58 = n58.wrapping_mul(38).wrapping_add(u64::from(symbol));
    }
    let mixed = HASH_MUL.wrapping_mul(n58);
    Some(((mixed >> 42) & 0x003F_FFFF) as u32)
}

/// Index of `c` in ` 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/`.
fn symbol38(c: u8) -> Option<u8> {
    match c {
        b' ' => Some(0),
        b'0'..=b'9' => Some(1 + (c - b'0')),
        b'A'..=b'Z' => Some(11 + (c - b'A')),
        b'/' => Some(37),
        _ => None,
    }
}

/// One remembered call: 11 characters, a length, and the 22-bit hash split into bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Slot {
    call: [u8; 11],
    len: u8,
    n0: u8,
    n1: u8,
    n2: u8,
}

impl Slot {
    const EMPTY: Self = Self { call: [0; 11], len: 0, n0: 0, n1: 0, n2: 0 };

    fn store(&mut self, call: &[u8], n22: u32) {
        self.call = [0; 11];
        self.call[..call.len()].copy_from_slice(call);
        self.len = call.len() as u8;
        let n22 = n22 & 0x003F_FFFF;
        self.n0 = n22 as u8;
        self.n1 = (n22 >> 8) as u8;
        self.n2 = (n22 >> 16) as u8;
    }

    fn n22(&self) -> u32 {
        u32::from(self.n0) | (u32::from(self.n1) << 8) | (u32::from(self.n2) << 16)
    }

    fn same(&self, call: &[u8]) -> bool {
        usize::from(self.len) == call.len() && self.call[..call.len()] == *call
    }

    fn matches(&self, bits: HashBits, hash: u32) -> bool {
        if self.len == 0 {
            return false;
        }
        let n22 = self.n22();
        let got = match bits {
            HashBits::Bits22 => n22,
            HashBits::Bits12 => n22 >> 10,
            HashBits::Bits10 => n22 >> 12,
        };
        got == hash
    }
}

/// Fixed ring of callsigns. `CAP` is 1..=255. The default, 16, is 242 bytes.
///
/// New calls append until the ring is full, then the oldest slot is overwritten. Saving a call
/// that is already stored refreshes its hash and leaves its slot where it is.
#[repr(C)]
pub struct CallHashTable<const CAP: usize = 16> {
    slots: [Slot; CAP],
    /// Next slot to overwrite once every slot is occupied.
    next: u8,
    /// Occupied slots, saturating at `CAP`.
    count: u8,
}

impl<const CAP: usize> CallHashTable<CAP> {
    /// Empty table. Suitable for a `static` initialiser.
    ///
    /// # Panics
    ///
    /// Panics if `CAP` is 0 or greater than 255. The indexes are stored in a byte.
    #[must_use]
    pub const fn new() -> Self {
        assert!(CAP > 0 && CAP <= 255, "CallHashTable capacity must be 1..=255");
        Self { slots: [Slot::EMPTY; CAP], next: 0, count: 0 }
    }

    /// Drop every remembered call without building a second table.
    pub fn reset_in_place(&mut self) {
        reset_slots(&mut self.slots, &mut self.next, &mut self.count);
    }
}

impl<const CAP: usize> CallHash for CallHashTable<CAP> {
    fn save(&mut self, call: &str, n22: u32) {
        save_slots(&mut self.slots, &mut self.next, &mut self.count, call, n22);
    }

    fn lookup(&self, bits: HashBits, hash: u32, out: &mut [u8; 11]) -> Option<usize> {
        lookup_slots(&self.slots, self.count, bits, hash, out)
    }
}

fn reset_slots(slots: &mut [Slot], next: &mut u8, count: &mut u8) {
    slots.fill(Slot::EMPTY);
    *next = 0;
    *count = 0;
}

/// Ring insert. `slots.len()` is the capacity, so this is not monomorphised per `CAP`.
fn save_slots(slots: &mut [Slot], next: &mut u8, count: &mut u8, call: &str, n22: u32) {
    let cap = slots.len();
    let bytes = call.as_bytes();
    let n = bytes.len().min(11);
    if cap == 0 || n == 0 {
        return;
    }
    let bytes = &bytes[..n];
    let occupied = usize::from(*count).min(cap);
    for slot in slots.iter_mut().take(occupied) {
        if slot.same(bytes) {
            slot.store(bytes, n22);
            return;
        }
    }
    if occupied < cap {
        slots[occupied].store(bytes, n22);
        *count = (occupied + 1) as u8;
    } else {
        let index = usize::from(*next) % cap;
        slots[index].store(bytes, n22);
        *next = ((index + 1) % cap) as u8;
    }
}

fn lookup_slots(slots: &[Slot], count: u8, bits: HashBits, hash: u32, out: &mut [u8; 11]) -> Option<usize> {
    let occupied = usize::from(count).min(slots.len());
    for slot in slots.iter().take(occupied) {
        if slot.matches(bits, hash) {
            let n = usize::from(slot.len);
            out[..n].copy_from_slice(&slot.call[..n]);
            return Some(n);
        }
    }
    None
}
