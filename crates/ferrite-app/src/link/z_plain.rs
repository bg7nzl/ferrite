//! LINK-51 without compression (`lz` feature off): the same small surface the ports and sessions keep, with no
//! windows, encoders or decoders and every byte passed on plain.

use crate::term::Sink;

/// A `Z` frame's type (| 0x80 for an answer); without `lz` it is just an unknown type the session refuses.
pub const Z: u8 = 0x7D;

/// No shared block: only the owner slot, which is never taken without compression.
pub struct Zip {
    pub owner: Option<usize>,
}

impl Default for Zip {
    fn default() -> Self {
        Self::new()
    }
}

impl Zip {
    pub const fn new() -> Self {
        Zip { owner: None }
    }

    /// Nothing to reset: no windows or counts.
    pub fn reset(&mut self) {}

    /// Bytes on a port that owns the block: plain, never coded (no session ever owns it without `lz`).
    pub fn take(&mut self, b: u8, frame_t2: Option<u64>, feed: &mut impl FnMut(u8, Option<u64>)) {
        if b == 0 {
            feed(0, frame_t2);
        } else {
            feed(b, None);
        }
    }
}

/// The owning session's output, straight through the plain path.
pub struct ZOut<'a, S: Sink> {
    pub z: &'a mut Zip,
    pub inner: &'a mut S,
}

impl<S: Sink> Sink for ZOut<'_, S> {
    fn room(&self) -> usize {
        self.inner.room()
    }

    fn put(&mut self, b: &[u8]) {
        self.inner.put(b);
    }
}
