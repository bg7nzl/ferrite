//! Interrupt-side timestamp markers, correlated one-to-one with received byte markers.
//!
//! The UART receive interrupt records a monotonic 2000 Hz `u64` tick only for bytes a consumer must stamp
//! (the GPS NMEA `$` first byte here; T4 reuses the same queue for link frame `0x00` markers). Every retained
//! marked byte produces one marker; the UART consumer pops one marker for every such byte it sees. Bytes the
//! receive ring drops never get a marker, and clearing the ring clears the markers with it.
//!
//! The queue is fixed capacity and O(1). When it is full, the new marker is dropped and an unstamped debt is
//! remembered: the consumer still walks the gap in order and gets `None` for the dropped marker, so later
//! stored markers stay aligned with their bytes (never silently shifted onto an earlier sentence). No
//! allocation, and no `AtomicU64` needed: the ISR and the task share it through a critical section.

/// A fixed-capacity FIFO of receive ticks, aligned by marker sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkerQueue<const N: usize> {
    ticks: [u64; N],
    seqs: [u32; N],
    head: u8,
    len: u8,
    next_seq: u32,
    take_seq: u32,
    /// Markers dropped because the queue was full since their byte arrived: the consumer will get `None`
    /// for these positions in sequence order.
    unstamped: u32,
}

impl<const N: usize> Default for MarkerQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> MarkerQueue<N> {
    pub const fn new() -> Self {
        assert!(N > 0 && N <= u8::MAX as usize);
        MarkerQueue { ticks: [0; N], seqs: [0; N], head: 0, len: 0, next_seq: 0, take_seq: 0, unstamped: 0 }
    }

    /// Drop every pending marker and restart sequence numbering (UART reset/clear/reinit/deinit).
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        self.next_seq = 0;
        self.take_seq = 0;
        self.unstamped = 0;
    }

    /// Record the tick for one retained marked byte. When full, remember an unstamped marker (debt) instead
    /// of overwriting an older one, so ordering stays true.
    pub fn push(&mut self, tick: u64) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if (self.len as usize) < N {
            let i = (self.head as usize + self.len as usize) % N;
            self.ticks[i] = tick;
            self.seqs[i] = seq;
            self.len += 1;
        } else {
            self.unstamped = self.unstamped.saturating_add(1);
        }
    }

    /// Pop the marker for the next marked byte the consumer sees. `None` means that byte's marker was
    /// dropped (unstamped debt), or no marker was ever produced for it; sequence consumption still advances
    /// when walking a known dropped marker so later markers stay aligned.
    pub fn pop(&mut self) -> Option<u64> {
        if self.take_seq == self.next_seq {
            return None;
        }
        let expected = self.take_seq;
        self.take_seq = self.take_seq.wrapping_add(1);
        if self.len > 0 && self.seqs[self.head as usize] == expected {
            let tick = self.ticks[self.head as usize];
            self.head = (self.head + 1) % N as u8;
            self.len -= 1;
            return Some(tick);
        }
        // The expected marker was dropped while the queue was full.
        self.unstamped = self.unstamped.saturating_sub(1);
        None
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Unstamped markers (dropped while full) that the consumer has not walked yet.
    pub fn unstamped(&self) -> u32 {
        self.unstamped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_pop_in_order_with_sentences() {
        let mut q = MarkerQueue::<4>::new();
        for t in [100, 2_000, 4_500] {
            q.push(t);
        }
        assert_eq!((q.len(), q.unstamped()), (3, 0));
        assert_eq!([q.pop(), q.pop(), q.pop(), q.pop()], [Some(100), Some(2_000), Some(4_500), None]);
        assert!(q.is_empty());
    }

    #[test]
    fn overflow_keeps_later_markers_aligned() {
        let mut q = MarkerQueue::<2>::new();
        // Four markers arrive before any sentence is consumed: first two stored, two dropped.
        q.push(10);
        q.push(20);
        q.push(30);
        q.push(40);
        assert_eq!((q.len(), q.unstamped()), (2, 2));
        // Consumer walks all four marked bytes in order: two stamped, two unstamped.
        assert_eq!(q.pop(), Some(10));
        assert_eq!(q.pop(), Some(20));
        assert_eq!(q.pop(), None);
        assert_eq!(q.pop(), None);
        // A new marker after room returns lines up with the next byte, not an older one.
        q.push(50);
        assert_eq!(q.pop(), Some(50));
        assert_eq!(q.unstamped(), 0);
    }

    #[test]
    fn overflow_with_new_push_after_partial_consume_stays_aligned() {
        let mut q = MarkerQueue::<2>::new();
        q.push(1);
        q.push(2);
        q.push(3); // dropped (seq 2)
        assert_eq!(q.pop(), Some(1)); // seq 0
        q.push(4); // seq 3 stored
        assert_eq!(q.pop(), Some(2)); // seq 1
        assert_eq!(q.pop(), None); // seq 2 dropped
        assert_eq!(q.pop(), Some(4)); // seq 3
    }

    #[test]
    fn clear_restarts_and_missing_marker_does_not_shift() {
        let mut q = MarkerQueue::<4>::new();
        q.push(1);
        q.push(2);
        q.clear();
        assert!(q.is_empty() && q.unstamped() == 0);
        assert_eq!(q.pop(), None, "nothing pending before the clear");
        // Marker for the first byte after clear, then one byte whose marker never came (no push): pop must
        // not consume the later marker's position for it? The consumer pops only for retained marked bytes;
        // a byte without a produced marker means none was pushed, so pop at next_seq is None and keeps next.
        q.push(10);
        assert_eq!(q.pop(), Some(10));
        assert_eq!(q.pop(), None);
        q.push(20);
        assert_eq!(q.pop(), Some(20));
    }

    #[test]
    fn full_sequence_debt_is_walked_even_with_late_push() {
        let mut q = MarkerQueue::<1>::new();
        q.push(1); // seq0 stored
        q.push(2); // seq1 dropped
        assert_eq!(q.pop(), Some(1));
        q.push(3); // seq2 stored
        assert_eq!(q.pop(), None); // seq1 gap
        assert_eq!(q.pop(), Some(3));
        assert_eq!(q.unstamped(), 0);
    }

    fn rmc(time: &str, status: &str) -> std::string::String {
        let body = std::format!("GNRMC,{time},{status},4525.2950,N,07541.8600,W,12.6,87.3,071026,,,A,V");
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        std::format!("${body}*{sum:02X}\r\n")
    }

    fn gga() -> std::string::String {
        let body = "GNGGA,143210.000,4525.2950,N,07541.8600,W,1,09,0.9,71.2,M,,M,,";
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        std::format!("${body}*{sum:02X}\r\n")
    }

    /// Feed one complete sentence as the GPS task does: pop the marker for its retained `$` first byte, and
    /// publish an RMC UTC sample only if the sentence is a legal RMC *and* its marker was stamped.
    fn feed_sentence<const N: usize>(n: &mut crate::gps::Nmea, q: &mut MarkerQueue<N>, s: &str, samples: &mut std::vec::Vec<(u64, u64)>) {
        let mut tick = None;
        for b in s.bytes() {
            if b == b'$' {
                tick = q.pop();
            }
            if n.feed(b) {
                if let (Some(utc_ms), Some(t)) = (n.rmc_utc_ms(), tick) {
                    samples.push((utc_ms, t));
                }
            }
        }
    }

    #[test]
    fn gps_stream_markers_pair_with_sentences_and_no_tick_still_parses_position() {
        use crate::gps::Nmea;
        let mut n = Nmea::new();
        let mut q = MarkerQueue::<8>::new();
        let mut samples = std::vec::Vec::new();
        // A GGA then two RMCs, each marked at its `$`.
        let s1 = gga();
        q.push(1_000);
        feed_sentence(&mut n, &mut q, &s1, &mut samples);
        assert!(samples.is_empty());
        let r1 = rmc("143210.900", "A");
        q.push(2_000);
        feed_sentence(&mut n, &mut q, &r1, &mut samples);
        let r2 = rmc("143211.250", "V"); // status V still a legal time sample
        q.push(3_000);
        feed_sentence(&mut n, &mut q, &r2, &mut samples);
        assert_eq!(samples, [(1_791_383_530_900, 2_000), (1_791_383_531_250, 3_000)]);
        assert_eq!(n.fix(0).unix, 1_791_383_531);
    }

    #[test]
    fn overflow_debt_keeps_later_sentences_stamped_or_unstamped_in_order() {
        use crate::gps::Nmea;
        let mut n = Nmea::new();
        let mut q = MarkerQueue::<1>::new();
        let mut samples = std::vec::Vec::new();
        // Sentence 1 marker stamped and consumed normally (capacity 1 empty after).
        let r1 = rmc("143210.100", "A");
        q.push(100);
        feed_sentence(&mut n, &mut q, &r1, &mut samples);
        assert_eq!(samples.pop(), Some((1_791_383_530_100, 100)));
        // The ISR saw sentences 2 and 3 before the task consumed sentence 2: capacity 1 stores 2's marker and
        // drops 3's marker into unstamped debt.
        let r2 = rmc("143211.200", "A");
        let r3 = rmc("143212.300", "A");
        let r4 = rmc("143213.400", "A");
        q.push(200);
        q.push(300); // dropped debt
        // Consume sentence 2: stamped.
        feed_sentence(&mut n, &mut q, &r2, &mut samples);
        assert_eq!(samples.pop(), Some((1_791_383_531_200, 200)));
        // By now room returned; sentence 4's marker arrives before the task consumes the unstamped sentence 3.
        q.push(400);
        feed_sentence(&mut n, &mut q, &r3, &mut samples);
        assert_eq!(samples.pop(), None, "sentence 3 is unstamped, not given sentence 4's tick");
        // Its own marker still aligns with sentence 4.
        feed_sentence(&mut n, &mut q, &r4, &mut samples);
        assert_eq!(samples.pop(), Some((1_791_383_533_400, 400)));
        // The unstamped RMC still parsed its position/date/unix and kept ownership data updated.
        assert_eq!(n.fix(0).unix, 1_791_383_533);
        assert!(n.fix(0).has_fix());
        assert_eq!(q.unstamped(), 0);
    }

    #[test]
    fn clear_reset_and_dropped_bytes_never_misalign() {
        use crate::gps::Nmea;
        let mut n = Nmea::new();
        let mut q = MarkerQueue::<8>::new();
        let mut samples = std::vec::Vec::new();
        q.push(10);
        n.reset();
        q.clear(); // parser reset + UART/marker clear together
        // The old sentence bytes must not leak into the reset parser; even if a stale marker were gone, the
        // first retained sentence's marker is its own.
        let g = gga();
        q.push(20);
        feed_sentence(&mut n, &mut q, &g, &mut samples);
        assert!(samples.is_empty(), "reset -> GGA-only makes no UTC sample");
        assert_eq!(n.fix(0).unix, 0);
        // A dropped byte/sentence gets no marker; the next retained RMC still pairs with its marker.
        // its bytes were dropped by the ring: no push, no feed
        let r_new = rmc("143213.750", "A");
        q.push(30);
        feed_sentence(&mut n, &mut q, &r_new, &mut samples);
        assert_eq!(samples, [(1_791_383_533_750, 30)]);
        // Silently feeding an unstamped RMC updates position but never creates a UTC sample.
        let before = samples.len();
        feed_sentence(&mut n, &mut q, &rmc("143214.800", "A"), &mut samples);
        assert_eq!(samples.len(), before, "no marker: no UTC sample");
        assert_eq!(n.fix(0).unix, 1_791_383_534, "position/time fields still parsed");
    }
}
