//! Write-ahead log. Format and recovery rules: docs/ARCHITECTURE.md.
//!
//! This is the contract of the module; the implementation is a stage 1 task.

/// Largest payload of a record, so that a garbage length is rejected before
/// anything is allocated. A writer splits groups that would pass it.
pub const MAX_RECORD_LEN: usize = 64 << 20;

/// First bytes of every log file.
pub const MAGIC: [u8; 8] = *b"ESTRWAL1";

/// Operation tags inside a record.
pub const KIND_PUT: u8 = 1;
pub const KIND_DELETE: u8 = 2;
