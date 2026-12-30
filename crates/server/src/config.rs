//! `estrato.toml`: the one file with everything that changes a benchmark result.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use estrato_engine::{FsyncPolicy, Options};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fsync {
    Always,
    Interval,
}

/// Missing keys take the default; unknown keys are an error, so that a typo
/// never produces a benchmark of the wrong configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub metrics_listen: SocketAddr,
    pub data_dir: PathBuf,
    pub memtable_mb: usize,
    pub block_cache_mb: usize,
    /// Most memory for the indexes and filters of the tables.
    pub table_memory_mb: usize,
    pub block_size_kb: usize,
    pub bloom_bits_per_key: u8,
    pub fsync: Fsync,
    pub fsync_interval_ms: u64,
    pub compaction_threads: usize,
    pub compaction_trigger: usize,
    pub stall_tables: usize,
    /// Further clients get an error and are disconnected.
    pub max_connections: usize,
    /// Threads that serve connections. 0 means one per core the process may use.
    pub worker_threads: usize,
    /// Most threads that read from the disk at once, for what is not in memory.
    pub read_threads: usize,
}

impl Default for Config {
    fn default() -> Self {
        let options = Options::default();
        Self {
            listen: ([127, 0, 0, 1], 6379).into(),
            metrics_listen: ([127, 0, 0, 1], 9100).into(),
            data_dir: "data".into(),
            memtable_mb: options.memtable_bytes >> 20,
            block_cache_mb: options.block_cache_bytes >> 20,
            table_memory_mb: options.table_memory_bytes >> 20,
            block_size_kb: options.block_bytes >> 10,
            bloom_bits_per_key: options.bloom_bits_per_key,
            fsync: Fsync::Always,
            fsync_interval_ms: 100,
            compaction_threads: options.compaction_threads,
            compaction_trigger: options.compaction_trigger,
            stall_tables: options.stall_tables,
            max_connections: 1024,
            worker_threads: 0,
            read_threads: 16,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Self =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        anyhow::ensure!(
            config.max_connections > 0,
            "max_connections must be positive"
        );
        anyhow::ensure!(config.read_threads > 0, "read_threads must be positive");
        Ok(config)
    }

    pub fn engine_options(&self) -> anyhow::Result<Options> {
        let options = Options {
            memtable_bytes: self.memtable_mb << 20,
            block_cache_bytes: self.block_cache_mb << 20,
            table_memory_bytes: self.table_memory_mb << 20,
            block_bytes: self.block_size_kb << 10,
            bloom_bits_per_key: self.bloom_bits_per_key,
            fsync: match self.fsync {
                Fsync::Always => FsyncPolicy::Always,
                Fsync::Interval => {
                    FsyncPolicy::Interval(Duration::from_millis(self.fsync_interval_ms))
                }
            },
            compaction_threads: self.compaction_threads,
            compaction_trigger: self.compaction_trigger,
            stall_tables: self.stall_tables,
        };
        options.validate()?;
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_in_the_repository_matches_the_defaults() {
        let config: Config = toml::from_str(include_str!("../../../estrato.toml")).unwrap();
        assert_eq!(format!("{config:?}"), format!("{:?}", Config::default()));
    }

    #[test]
    fn a_typo_is_an_error() {
        assert!(toml::from_str::<Config>("memtable = 1").is_err());
    }
}
