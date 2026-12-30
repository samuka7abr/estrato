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
//! the store replays it. Until stage 3 writes SSTables, all the data also has to
//! fit in memory.

mod batch;
mod db;
mod error;
mod memtable;
mod options;
mod stats;
pub mod wal;

pub use batch::{Op, WriteBatch};
pub use db::Engine;
pub use error::{Error, Result};
pub use memtable::{Entry, Memtable};
pub use options::{FsyncPolicy, MAX_KEY_LEN, MAX_VALUE_LEN, Options};
pub use stats::Stats;
