//! The block cache: the data blocks that were read, verified, up to
//! `block_cache_mb`. Every table of an engine shares one, and it also holds the
//! counters of the read path.
//!
//! Sharded, so that readers seldom meet on a lock. Eviction is second chance:
//! a block leaves when it reaches the end of the queue without having been read
//! since it was last there.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use bytes::Bytes;

use crate::Stats;

/// A block of a table: the number the cache gave the table and the offset.
pub(crate) type BlockId = (u64, u64);

/// Bytes charged per block on top of its own: the entries of the map and the
/// queue, the `Bytes` handle and the allocator.
const BLOCK_OVERHEAD: usize = 160;
const MAX_SHARDS: usize = 16;
/// A cache smaller than this per shard uses fewer of them, so that a block
/// with a value of the largest size still fits.
const SHARD_BYTES: usize = 4 << 20;

#[derive(Debug, Default)]
struct Shard {
    blocks: HashMap<BlockId, Cached>,
    /// The same ids as `blocks`, next to be looked at first.
    queue: VecDeque<BlockId>,
    bytes: usize,
}

#[derive(Debug)]
struct Cached {
    block: Bytes,
    used: bool,
}

#[derive(Debug)]
pub struct BlockCache {
    capacity: usize,
    shards: Box<[Mutex<Shard>]>,
    next_table: AtomicU64,
    bytes: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    bloom_negatives: AtomicU64,
    bloom_false_positives: AtomicU64,
}

impl BlockCache {
    /// A cap of 0 caches nothing.
    pub fn new(capacity: usize) -> Self {
        let shards = (capacity / SHARD_BYTES).clamp(1, MAX_SHARDS);
        Self {
            capacity,
            shards: (0..shards).map(|_| Mutex::default()).collect(),
            next_table: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bloom_negatives: AtomicU64::new(0),
            bloom_false_positives: AtomicU64::new(0),
        }
    }

    /// The configured cap, in bytes.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// A number no other table of this cache has. The blocks of a table that is
    /// gone are never asked for again, so they are the first to be evicted.
    pub(crate) fn table_id(&self) -> u64 {
        self.next_table.fetch_add(1, Ordering::Relaxed)
    }

    /// A data block, counted as a hit if it is there.
    pub(crate) fn get(&self, id: BlockId) -> Option<Bytes> {
        let found = self.get_partition(id);
        if found.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        found
    }

    /// An index partition. The counters are about data blocks only.
    pub(crate) fn get_partition(&self, id: BlockId) -> Option<Bytes> {
        self.shard(id).blocks.get_mut(&id).map(|cached| {
            cached.used = true;
            cached.block.clone()
        })
    }

    /// A data block was not there and was read.
    pub(crate) fn miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn insert(&self, id: BlockId, block: Bytes) {
        let charge = block.len() + BLOCK_OVERHEAD;
        let cap = self.capacity / self.shards.len();
        if charge > cap {
            return;
        }
        let mut shard = self.shard(id);
        // Another reader of the same block may have been first.
        if shard.blocks.contains_key(&id) {
            return;
        }
        let before = shard.bytes;
        while shard.bytes + charge > cap {
            let Some(oldest) = shard.queue.pop_front() else {
                break;
            };
            match shard.blocks.get_mut(&oldest) {
                Some(cached) if cached.used => {
                    cached.used = false;
                    shard.queue.push_back(oldest);
                }
                _ => {
                    if let Some(gone) = shard.blocks.remove(&oldest) {
                        shard.bytes -= gone.block.len() + BLOCK_OVERHEAD;
                    }
                }
            }
        }
        shard.bytes += charge;
        shard.queue.push_back(id);
        shard.blocks.insert(id, Cached { block, used: false });
        // Under the lock, so the gauge never goes below zero.
        if shard.bytes >= before {
            self.bytes
                .fetch_add((shard.bytes - before) as u64, Ordering::Relaxed);
        } else {
            self.bytes
                .fetch_sub((before - shard.bytes) as u64, Ordering::Relaxed);
        }
    }

    /// The filter of a table said no, and saved reading a block.
    pub(crate) fn bloom_negative(&self) {
        self.bloom_negatives.fetch_add(1, Ordering::Relaxed);
    }

    /// The filter said maybe and the block did not have the key.
    pub(crate) fn bloom_false_positive(&self) {
        self.bloom_false_positives.fetch_add(1, Ordering::Relaxed);
    }

    /// Adds what the read path counts.
    pub(crate) fn fill(&self, stats: &mut Stats) {
        stats.block_cache_bytes = self.bytes.load(Ordering::Relaxed);
        stats.block_cache_hits_total = self.hits.load(Ordering::Relaxed);
        stats.block_cache_misses_total = self.misses.load(Ordering::Relaxed);
        stats.bloom_negatives_total = self.bloom_negatives.load(Ordering::Relaxed);
        stats.bloom_false_positives_total = self.bloom_false_positives.load(Ordering::Relaxed);
    }

    fn shard(&self, (table, offset): BlockId) -> MutexGuard<'_, Shard> {
        // Multiplying spreads neighbouring offsets; the high bits pick.
        let mixed = (table.rotate_left(32) ^ offset).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let index = (mixed >> 32) as usize % self.shards.len();
        self.shards[index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: usize = 1000;

    fn block(byte: u8) -> Bytes {
        vec![byte; BLOCK].into()
    }

    fn held(cache: &BlockCache) -> u64 {
        let mut stats = Stats::default();
        cache.fill(&mut stats);
        stats.block_cache_bytes
    }

    /// Room for `blocks` blocks, in one shard.
    fn cache(blocks: usize) -> BlockCache {
        BlockCache::new(blocks * (BLOCK + BLOCK_OVERHEAD))
    }

    #[test]
    fn what_fits_is_kept_and_the_rest_is_evicted_oldest_first() {
        let cache = cache(3);
        for i in 0..5 {
            cache.insert((0, i), block(i as u8));
            assert!(held(&cache) <= cache.capacity() as u64);
        }
        assert_eq!(cache.get((0, 0)), None);
        assert_eq!(cache.get((0, 1)), None);
        for i in 2..5 {
            assert_eq!(cache.get((0, i)), Some(block(i as u8)), "{i}");
        }
        assert_eq!(held(&cache), cache.capacity() as u64);
    }

    #[test]
    fn a_block_that_was_read_gets_a_second_chance() {
        let cache = cache(3);
        for i in 0..3 {
            cache.insert((0, i), block(0));
        }
        cache.get((0, 0));
        cache.insert((0, 3), block(0));
        assert!(cache.get((0, 0)).is_some());
        assert!(cache.get((0, 1)).is_none());
    }

    #[test]
    fn a_block_larger_than_the_cap_stays_out_and_evicts_nothing() {
        let cache = cache(2);
        cache.insert((0, 0), block(0));
        cache.insert((0, 1), vec![0; 4 * BLOCK].into());
        assert!(cache.get((0, 0)).is_some());
        assert!(cache.get((0, 1)).is_none());
    }

    #[test]
    fn the_same_block_twice_is_charged_once() {
        let cache = cache(3);
        cache.insert((0, 0), block(0));
        cache.insert((0, 0), block(0));
        assert_eq!(held(&cache), (BLOCK + BLOCK_OVERHEAD) as u64);
    }
}
