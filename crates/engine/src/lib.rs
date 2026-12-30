//! Storage engine of estrato: an LSM tree, as a synchronous library with no
//! network dependency.
//!
//! ```
//! use estrato_engine::{Engine, Options};
//!
//! let dir = tempfile::tempdir()?;
//! let engine = Engine::open(dir.path(), Options::default())?;
//! engine.put("key", "value")?;
//! assert_eq!(engine.get(b"key")?.as_deref(), Some(&b"value"[..]));
//! # Ok::<(), estrato_engine::Error>(())
//! ```
//!
//! Every write is in the write-ahead log before it is acknowledged, and opening
//! the store replays it. Full memtables are written to sorted tables on disk, of
//! which only a sparse index stays in memory, and tables of similar size are
//! merged in the background.

mod batch;
mod bloom;
mod cache;
mod compaction;
mod db;
mod error;
mod log_sync;
mod manifest;
mod memtable;
mod options;
pub mod sstable;
mod stats;
mod tree;
pub mod wal;

pub use batch::{Op, WriteBatch};
pub use cache::BlockCache;
pub use db::{DiskRead, Engine, Read};
pub use error::{Error, Result};
pub use memtable::{Entry, Memtable};
pub use options::{FsyncPolicy, MAX_KEY_LEN, MAX_VALUE_LEN, Options};
pub use stats::Stats;
