//! Bounded in-memory op-ID replay ring for `kleya/node/1` operation deduplication.

use crate::{config_invalid, is_lower_hex_64};
use kleya_core::Result;
use std::collections::{HashSet, VecDeque};

/// Default number of started operation IDs remembered across connections.
pub const OP_RING_CAPACITY: usize = 4096;

/// Bounded FIFO set tracking begun operation IDs across connections.
///
/// An operation enters the ring only once its first effectful step starts
/// (for stream-carrying requests, when the controller's first stream arrives).
/// Re-submitting any ID currently in the ring is rejected as a replay.
#[derive(Debug, Clone)]
pub struct OpReplayRing {
    capacity: usize,
    known: HashSet<String>,
    order: VecDeque<String>,
}

impl Default for OpReplayRing {
    fn default() -> Self {
        Self::new(OP_RING_CAPACITY)
    }
}

impl OpReplayRing {
    /// Construct a replay ring with a positive fixed capacity.
    ///
    /// # Panics
    ///
    /// Panics if `capacity == 0`.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "OpReplayRing capacity must be positive");
        Self {
            capacity,
            known: HashSet::with_capacity(capacity.min(1024)),
            order: VecDeque::with_capacity(capacity.min(1024)),
        }
    }

    /// Maximum number of operation IDs retained before FIFO eviction.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of operation IDs currently retained.
    #[must_use]
    pub fn len(&self) -> usize {
        debug_assert_eq!(self.known.len(), self.order.len());
        self.order.len()
    }

    /// Return `true` when no operation IDs are recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Return `true` if `id` is currently remembered as begun.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.known.contains(id)
    }

    /// Record a validated 64-hex operation ID as begun.
    ///
    /// Returns `Ok(true)` if `id` was newly recorded, or `Ok(false)` if `id`
    /// was already present in the ring (replay). Evicts the oldest entry when
    /// exceeding capacity.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `id` is not a valid
    /// 64-character lowercase hexadecimal digest.
    pub fn record(&mut self, id: &str) -> Result<bool> {
        if !is_lower_hex_64(id) {
            return Err(config_invalid(
                "operation id must be a 64-character lowercase hex digest",
            ));
        }
        debug_assert!(self.capacity > 0);
        if !self.known.insert(id.to_owned()) {
            return Ok(false);
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                let removed = self.known.remove(&oldest);
                debug_assert!(removed, "ring invariant violated: oldest entry missing");
            }
        }
        debug_assert!(self.order.len() <= self.capacity);
        debug_assert_eq!(self.known.len(), self.order.len());
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op_id(n: u64) -> String {
        format!("{n:064x}")
    }

    #[test]
    fn rejects_invalid_op_ids() {
        let mut ring = OpReplayRing::new(4);
        for bad in ["", "abc", &"A".repeat(64), &"g".repeat(64), &"0".repeat(63)] {
            assert!(ring.record(bad).is_err(), "expected error for {bad}");
        }
        assert!(ring.is_empty());
    }

    #[test]
    fn deduplicates_and_evicts_oldest_fifo() {
        let mut ring = OpReplayRing::new(2);
        let a = op_id(1);
        let b = op_id(2);
        let c = op_id(3);

        assert!(ring.record(&a).unwrap());
        assert!(!ring.record(&a).unwrap());
        assert!(ring.contains(&a));

        assert!(ring.record(&b).unwrap());
        assert!(!ring.record(&a).unwrap());
        assert_eq!(ring.len(), 2);

        // Inserting c evicts a, keeping b and c.
        assert!(ring.record(&c).unwrap());
        assert!(!ring.contains(&a));
        assert!(ring.contains(&b));
        assert!(ring.contains(&c));
        assert!(!ring.record(&b).unwrap());

        // a can now be inserted again, evicting b.
        assert!(ring.record(&a).unwrap());
        assert!(!ring.contains(&b));
        assert_eq!(ring.len(), 2);
    }

    #[test]
    fn default_capacity_is_4096() {
        let mut ring = OpReplayRing::default();
        assert_eq!(ring.capacity(), 4096);
        for i in 0..4096u64 {
            assert!(ring.record(&op_id(i)).unwrap());
        }
        assert_eq!(ring.len(), 4096);
        assert!(!ring.record(&op_id(0)).unwrap());
        // 4097th evicts op_id(0) only.
        assert!(ring.record(&op_id(4096)).unwrap());
        assert!(!ring.contains(&op_id(0)));
        assert!(ring.contains(&op_id(1)));
        assert!(ring.contains(&op_id(4096)));
    }
}
