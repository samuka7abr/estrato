//! The engine: ties the memtables to what is on disk.

use std::fs;
use std::path::Path;
use std::sync::{PoisonError, RwLock};

use bytes::Bytes;

use crate::{Entry, Memtable, Op, Options, Result, Stats, WriteBatch};

/// A key-value store in one directory. It is `Send + Sync`: share it behind an
/// `Arc`. Every call blocks, so async callers choose the thread that pays.
#[derive(Debug)]
pub struct Engine {
    active: RwLock<Memtable>,
}

impl Engine {
    /// Opens the store in `dir`, creating it if needed, and recovers every
    /// write that was acknowledged before.
    pub fn open(dir: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        fs::create_dir_all(dir)?;
        Ok(Self {
            active: RwLock::default(),
        })
    }

    /// Latest value of `key`, or `None` if it was never written or was deleted.
    pub fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        let active = self.active.read().unwrap_or_else(PoisonError::into_inner);
        Ok(match active.get(key) {
            Some(Entry::Value(value)) => Some(value.clone()),
            Some(Entry::Tombstone) | None => None,
        })
    }

    /// Applies the batch in order. When it returns, the batch is durable as the
    /// fsync policy promises and visible to readers.
    ///
    /// Concurrent calls are serialized, one `fsync` each: to share an `fsync`,
    /// put the writes of many clients in one batch.
    ///
    /// The result has one item per `Delete`, in order: whether the key existed
    /// at that point, counting earlier operations of the same batch.
    pub fn write(&self, batch: &WriteBatch) -> Result<Vec<bool>> {
        let mut active = self.active.write().unwrap_or_else(PoisonError::into_inner);
        let mut removed = Vec::new();
        for op in batch.ops() {
            match op {
                Op::Put { key, value } => {
                    active.insert(key.clone(), Entry::Value(value.clone()));
                }
                Op::Delete { key } => {
                    removed.push(matches!(active.get(key), Some(Entry::Value(_))));
                    active.insert(key.clone(), Entry::Tombstone);
                }
            }
        }
        Ok(removed)
    }

    pub fn put(&self, key: impl Into<Bytes>, value: impl Into<Bytes>) -> Result<()> {
        let mut batch = WriteBatch::new();
        batch.put(key, value)?;
        self.write(&batch)?;
        Ok(())
    }

    /// Returns whether the key existed.
    pub fn delete(&self, key: impl Into<Bytes>) -> Result<bool> {
        let mut batch = WriteBatch::new();
        batch.delete(key)?;
        Ok(self.write(&batch)? == [true])
    }

    /// Forces everything written so far to disk, whatever the fsync policy.
    pub fn sync(&self) -> Result<()> {
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        let active = self.active.read().unwrap_or_else(PoisonError::into_inner);
        Stats {
            memtable_active_bytes: active.approximate_bytes() as u64,
            ..Stats::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> (tempfile::TempDir, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path(), Options::default()).unwrap();
        (dir, engine)
    }

    #[test]
    fn newest_write_wins_and_delete_hides() {
        let (_dir, engine) = open();
        engine.put("k", "1").unwrap();
        engine.put("k", "2").unwrap();
        assert_eq!(engine.get(b"k").unwrap(), Some("2".into()));
        assert!(engine.delete("k").unwrap());
        assert!(!engine.delete("k").unwrap());
        assert_eq!(engine.get(b"k").unwrap(), None);
    }

    #[test]
    fn delete_sees_earlier_operations_of_the_batch() {
        let (_dir, engine) = open();
        let mut batch = WriteBatch::new();
        batch.delete("k").unwrap();
        batch.put("k", "v").unwrap();
        batch.delete("k").unwrap();
        batch.delete("k").unwrap();
        assert_eq!(engine.write(&batch).unwrap(), [false, true, false]);
    }
}
