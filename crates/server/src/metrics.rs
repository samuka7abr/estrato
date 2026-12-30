//! Server metrics. The names and this API are the contract; recording and the
//! `/metrics` endpoint are a stage 2 task, so the calls do nothing yet.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use estrato_engine::{Engine, Stats};
use tokio::net::TcpListener;

/// Names exposed on `/metrics`, also used by the dashboard.
pub mod names {
    // Recorded by the server.
    pub const COMMANDS: &str = "estrato_commands_total";
    pub const COMMAND_ERRORS: &str = "estrato_command_errors_total";
    pub const COMMAND_DURATION: &str = "estrato_command_duration_seconds";
    pub const CONNECTIONS: &str = "estrato_connections";
    pub const GROUP_COMMIT_WRITES: &str = "estrato_group_commit_writes";
    /// Labelled `kind="anon"` or `kind="file"`, never added together.
    pub const RESIDENT_MEMORY: &str = "estrato_resident_memory_bytes";

    // Taken from `estrato_engine::Stats`.
    pub const MEMTABLE_BYTES: &str = "estrato_memtable_bytes";
    pub const WAL_BYTES: &str = "estrato_wal_bytes_total";
    pub const WAL_FSYNCS: &str = "estrato_wal_fsyncs_total";
    pub const WAL_FSYNC_SECONDS: &str = "estrato_wal_fsync_seconds_total";
    pub const FLUSHES: &str = "estrato_flushes_total";
    pub const FLUSH_BYTES: &str = "estrato_flush_bytes_total";
    pub const FLUSH_SECONDS: &str = "estrato_flush_seconds_total";
    pub const COMPACTIONS: &str = "estrato_compactions_total";
    pub const COMPACTION_READ_BYTES: &str = "estrato_compaction_read_bytes_total";
    pub const COMPACTION_WRITTEN_BYTES: &str = "estrato_compaction_written_bytes_total";
    pub const COMPACTION_SECONDS: &str = "estrato_compaction_seconds_total";
    pub const TABLES: &str = "estrato_sstables";
    pub const TABLE_BYTES: &str = "estrato_sstable_bytes";
    pub const BLOCK_CACHE_BYTES: &str = "estrato_block_cache_bytes";
    pub const BLOCK_CACHE_HITS: &str = "estrato_block_cache_hits_total";
    pub const BLOCK_CACHE_MISSES: &str = "estrato_block_cache_misses_total";
    pub const BLOOM_NEGATIVES: &str = "estrato_bloom_negatives_total";
    pub const BLOOM_FALSE_POSITIVES: &str = "estrato_bloom_false_positives_total";
    pub const WRITE_STALL_SECONDS: &str = "estrato_write_stall_seconds_total";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    Ping,
    Get,
    Set,
    Del,
}

#[derive(Debug, Default)]
pub struct Metrics {}

impl Metrics {
    pub fn command(&self, _kind: CommandKind, _ok: bool, _elapsed: Duration) {}

    pub fn connection_opened(&self) {}

    pub fn connection_closed(&self) {}

    /// Number of write commands that shared one `fsync`.
    pub fn group_committed(&self, _writes: usize) {}

    /// Text exposition format.
    pub fn render(&self, _engine: &Stats) -> String {
        String::new()
    }
}

/// Serves `GET /metrics` until the listener fails.
pub async fn serve(
    _listener: TcpListener,
    _metrics: Arc<Metrics>,
    _engine: Arc<Engine>,
) -> io::Result<()> {
    std::future::pending().await
}
