use std::time::Duration;

use crate::{Error, Result};

/// Largest accepted key, in bytes.
pub const MAX_KEY_LEN: usize = 1024;
/// Largest accepted value, in bytes.
pub const MAX_VALUE_LEN: usize = 1024 * 1024;

/// When a write is acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsyncPolicy {
    /// After `fsync`. An acknowledged write is never lost.
    Always,
    /// After `write`, with an `fsync` every interval. A power or kernel failure
    /// loses up to one interval; `kill -9` loses nothing.
    Interval(Duration),
}

/// Everything that changes how the engine uses memory and disk. The server
/// fills it from `estrato.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Size at which the active memtable is frozen.
    pub memtable_bytes: usize,
    pub block_cache_bytes: usize,
    /// Most memory that indexes and filters hold outside the block cache. What
    /// does not fit comes through the cache.
    pub table_memory_bytes: usize,
    pub block_bytes: usize,
    /// 0 turns the bloom filter off.
    pub bloom_bits_per_key: u8,
    pub fsync: FsyncPolicy,
    pub compaction_threads: usize,
    /// Number of tables of similar size that starts a compaction.
    pub compaction_trigger: usize,
    /// Number of tables at which writes wait for compaction.
    pub stall_tables: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memtable_bytes: 32 << 20,
            block_cache_bytes: 64 << 20,
            table_memory_bytes: 64 << 20,
            block_bytes: 4 << 10,
            bloom_bits_per_key: 10,
            fsync: FsyncPolicy::Always,
            compaction_threads: 1,
            compaction_trigger: 4,
            stall_tables: 12,
        }
    }
}

impl Options {
    pub fn validate(&self) -> Result<()> {
        if self.memtable_bytes == 0 {
            return Err(Error::InvalidOption("memtable_bytes must be positive"));
        }
        if self.block_bytes == 0 {
            return Err(Error::InvalidOption("block_bytes must be positive"));
        }
        if self.fsync == FsyncPolicy::Interval(Duration::ZERO) {
            return Err(Error::InvalidOption("fsync interval must be positive"));
        }
        if self.compaction_threads != 1 {
            return Err(Error::InvalidOption(
                "compaction_threads must be 1: only one is implemented",
            ));
        }
        if self.compaction_trigger < 2 {
            return Err(Error::InvalidOption(
                "compaction_trigger must be at least 2",
            ));
        }
        if self.stall_tables <= self.compaction_trigger {
            return Err(Error::InvalidOption(
                "stall_tables must be larger than compaction_trigger",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        Options::default().validate().unwrap();
    }

    #[test]
    fn stall_must_leave_room_for_compaction() {
        let options = Options {
            stall_tables: 4,
            ..Options::default()
        };
        assert!(options.validate().is_err());
    }
}
