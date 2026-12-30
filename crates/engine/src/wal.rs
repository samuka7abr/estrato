//! Write-ahead log. Format and recovery rules: docs/ARCHITECTURE.md.
//!
//! This is the contract of the module; the bodies are a stage 1 task.

use std::fs::File;
use std::path::Path;

use crate::{Op, Result, WriteBatch};

/// Largest payload of a record, so that a garbage length is rejected before
/// anything is allocated. A writer splits groups that would pass it.
pub const MAX_RECORD_LEN: usize = 64 << 20;

/// First bytes of every log file.
pub const MAGIC: [u8; 8] = *b"ESTRWAL1";

/// Operation tags inside a record.
pub const KIND_PUT: u8 = 1;
pub const KIND_DELETE: u8 = 2;

/// The log being written.
#[derive(Debug)]
pub struct Wal {}

impl Wal {
    /// Creates an empty log: writes the header and syncs file and directory.
    pub fn create(_path: &Path) -> Result<Self> {
        unimplemented!("stage 1: write-ahead log")
    }

    /// Reopens the newest log after [`replay`], to append to it. Writes the
    /// header if recovery left the file empty.
    pub fn open(_path: &Path) -> Result<Self> {
        unimplemented!("stage 1: write-ahead log")
    }

    /// Appends the batch as one record and returns the bytes written. The
    /// record is in the page cache when this returns, so it survives `kill -9`,
    /// and is durable only after a sync.
    pub fn append(&mut self, _batch: &WriteBatch) -> Result<u64> {
        unimplemented!("stage 1: write-ahead log")
    }

    pub fn sync(&mut self) -> Result<()> {
        unimplemented!("stage 1: write-ahead log")
    }

    /// A second handle to the file, so that the interval `fsync` does not hold
    /// the writer while the disk works.
    pub fn sync_handle(&self) -> Result<File> {
        unimplemented!("stage 1: write-ahead log")
    }
}

/// Where a log stands, which decides what damage in it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    /// The last one written: a bad record ends it, and the file is truncated.
    Newest,
    /// Synced before a newer one was started: a bad record is corruption.
    Sealed,
}

/// Calls `apply` for every operation of every valid record, in order.
pub fn replay(_path: &Path, _position: Position, _apply: impl FnMut(Op)) -> Result<()> {
    unimplemented!("stage 1: write-ahead log")
}
