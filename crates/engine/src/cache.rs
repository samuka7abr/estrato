//! The block cache. Every table of an engine shares one.

use crate::Stats;

/// Caps the memory of cached blocks at `block_cache_mb`. It holds nothing yet:
/// the blocks come with the next change, behind this same type.
#[derive(Debug)]
pub struct BlockCache {
    capacity: usize,
}

impl BlockCache {
    pub fn new(capacity: usize) -> Self {
        Self { capacity }
    }

    /// The configured cap, in bytes.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Adds what the read path counts.
    pub(crate) fn fill(&self, _stats: &mut Stats) {}
}
