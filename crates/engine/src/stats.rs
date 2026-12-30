/// Snapshot of the engine counters. The server turns it into metrics; the
/// engine itself depends on no metrics library. Counters only grow, the other
/// fields are current values. What a stage has not built yet stays at zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    pub memtable_active_bytes: u64,
    pub memtable_frozen_bytes: u64,
    pub wal_bytes_total: u64,
    pub wal_fsyncs_total: u64,
    pub wal_fsync_nanos_total: u64,
    pub flushes_total: u64,
    pub flush_bytes_total: u64,
    pub flush_nanos_total: u64,
    pub compactions_total: u64,
    pub compaction_read_bytes_total: u64,
    pub compaction_written_bytes_total: u64,
    pub compaction_nanos_total: u64,
    pub tables: u64,
    pub table_bytes: u64,
    pub block_cache_bytes: u64,
    /// Indexes and filters held in memory.
    pub table_memory_bytes: u64,
    pub block_cache_hits_total: u64,
    pub block_cache_misses_total: u64,
    pub bloom_negatives_total: u64,
    pub bloom_false_positives_total: u64,
    pub write_stall_nanos_total: u64,
}
