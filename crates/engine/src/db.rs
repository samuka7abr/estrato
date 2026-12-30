//! The engine: ties the memtables to what is on disk.
//!
//! A write goes to the log, is synced as the policy asks, and only then enters
//! the memtable: a reader never sees what could still be lost by `kill -9`, and
//! never waits for an `fsync`.

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::wal::{self, Position, Wal};
use crate::{Entry, Error, FsyncPolicy, Memtable, Op, Options, Result, Stats, WriteBatch};

/// A key-value store in one directory. It is `Send + Sync`: share it behind an
/// `Arc`. Every call blocks, so async callers choose the thread that pays.
#[derive(Debug)]
pub struct Engine {
    active: RwLock<Memtable>,
    /// Held for a whole write, which keeps the log and the memtable in step.
    writer: Mutex<Wal>,
    log: Arc<LogSync>,
    fsync: FsyncPolicy,
    /// Only with [`FsyncPolicy::Interval`].
    flusher: Option<Flusher>,
    /// Locked, so that no second engine writes to the same directory.
    _directory: File,
}

impl Engine {
    /// Opens the store in `dir`, creating it if needed, and recovers every
    /// write that was acknowledged before.
    ///
    /// Fails if another engine has the directory open.
    pub fn open(dir: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        let directory = lock(dir)?;
        wal::sync_parent(dir)?;

        let mut active = Memtable::default();
        let logs = logs(dir)?;
        let wal = match logs.split_last() {
            Some((newest, sealed)) => {
                for path in sealed {
                    wal::replay(path, Position::Sealed, |op| apply(&mut active, op))?;
                }
                wal::replay(newest, Position::Newest, |op| apply(&mut active, op))?;
                Wal::open(newest)?
            }
            None => Wal::create(&dir.join("000001.wal"))?,
        };

        let log = Arc::new(LogSync::new(wal.sync_handle()?));
        let flusher = match options.fsync {
            FsyncPolicy::Always => None,
            FsyncPolicy::Interval(every) => Some(Flusher::start(Arc::clone(&log), every)?),
        };
        Ok(Self {
            active: RwLock::new(active),
            writer: Mutex::new(wal),
            log,
            fsync: options.fsync,
            flusher,
            _directory: directory,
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
        // A panic in the middle of a write leaves the log unknown, like an
        // I/O error does.
        let mut wal = self.writer.lock().map_err(|_| Error::Poisoned)?;
        self.log.check()?;
        match wal.append(batch) {
            Ok(bytes) => self.log.written.fetch_add(bytes, Ordering::Release),
            Err(error) => {
                self.log.poisoned.store(true, Ordering::Release);
                return Err(error);
            }
        };
        if self.fsync == FsyncPolicy::Always {
            self.log.sync()?;
        }

        let mut active = self.active.write().unwrap_or_else(PoisonError::into_inner);
        let mut removed = Vec::new();
        for op in batch.ops() {
            if let Op::Delete { key } = op {
                removed.push(matches!(active.get(key), Some(Entry::Value(_))));
            }
            // The memtable owns its bytes: a caller's `Bytes` may be a small
            // slice of a large network buffer, which it would keep alive.
            apply(&mut active, detached(op));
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
        self.log.sync()
    }

    pub fn stats(&self) -> Stats {
        let active = self.active.read().unwrap_or_else(PoisonError::into_inner);
        Stats {
            memtable_active_bytes: active.approximate_bytes() as u64,
            wal_bytes_total: self.log.written.load(Ordering::Relaxed),
            wal_fsyncs_total: self.log.fsyncs.load(Ordering::Relaxed),
            wal_fsync_nanos_total: self.log.fsync_nanos.load(Ordering::Relaxed),
            ..Stats::default()
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(flusher) = self.flusher.take() {
            flusher.stop();
            // Best effort: nothing can be reported from here, and `interval`
            // promises nothing about these bytes before the next tick anyway.
            let _ = self.log.sync();
        }
    }
}

fn apply(table: &mut Memtable, op: Op) {
    match op {
        Op::Put { key, value } => table.insert(key, Entry::Value(value)),
        Op::Delete { key } => table.insert(key, Entry::Tombstone),
    }
}

fn detached(op: &Op) -> Op {
    match op {
        Op::Put { key, value } => Op::Put {
            key: Bytes::copy_from_slice(key),
            value: Bytes::copy_from_slice(value),
        },
        Op::Delete { key } => Op::Delete {
            key: Bytes::copy_from_slice(key),
        },
    }
}

fn lock(dir: &Path) -> io::Result<File> {
    let directory = File::open(dir)?;
    match directory.try_lock() {
        Ok(()) => Ok(directory),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "the data directory is open in another engine",
        )),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// The logs in `dir`, oldest first.
fn logs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut logs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "wal")
            && let Some(number) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<u64>().ok())
        {
            logs.push((number, path));
        }
    }
    logs.sort_unstable();
    Ok(logs.into_iter().map(|(_, path)| path).collect())
}

/// What is known about how much of the log is on disk. It is the only place
/// that calls `fsync` on the log being written, one call at a time: two
/// concurrent ones could report a failure to only one of the callers.
#[derive(Debug)]
struct LogSync {
    file: Mutex<SyncedFile>,
    /// Bytes appended since the engine was opened.
    written: AtomicU64,
    fsyncs: AtomicU64,
    fsync_nanos: AtomicU64,
    /// An append or `fsync` failed.
    poisoned: AtomicBool,
}

#[derive(Debug)]
struct SyncedFile {
    file: File,
    /// Value of `written` covered by the last `fsync`.
    up_to: u64,
}

impl LogSync {
    fn new(file: File) -> Self {
        Self {
            file: Mutex::new(SyncedFile { file, up_to: 0 }),
            written: AtomicU64::new(0),
            fsyncs: AtomicU64::new(0),
            fsync_nanos: AtomicU64::new(0),
            poisoned: AtomicBool::new(false),
        }
    }

    fn check(&self) -> Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        Ok(())
    }

    /// Returns once everything appended before the call is on disk.
    fn sync(&self) -> Result<()> {
        let mut synced = self.file.lock().map_err(|_| Error::Poisoned)?;
        self.check()?;
        let written = self.written.load(Ordering::Acquire);
        if written == synced.up_to {
            return Ok(());
        }
        let started = Instant::now();
        if let Err(error) = synced.file.sync_data() {
            self.poisoned.store(true, Ordering::Release);
            return Err(error.into());
        }
        synced.up_to = written;
        self.fsyncs.fetch_add(1, Ordering::Relaxed);
        self.fsync_nanos
            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok(())
    }
}

/// The thread of the interval `fsync`.
#[derive(Debug)]
struct Flusher {
    /// Dropping it wakes the thread up to end.
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Flusher {
    fn start(log: Arc<LogSync>, every: Duration) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("estrato-fsync".into())
            .spawn(move || {
                while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                    // A failure poisons the engine, and the next write says so.
                    if log.sync().is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { stop, thread })
    }

    fn stop(self) {
        drop(self.stop);
        // The thread only panics on a bug, which has already been reported.
        let _ = self.thread.join();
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

    #[test]
    fn a_failed_write_disables_writes_until_the_next_open() {
        let (dir, engine) = open();
        engine.put("kept", "1").unwrap();
        *engine.writer.lock().unwrap() = Wal::read_only(&dir.path().join("000001.wal"));

        assert!(matches!(engine.put("lost", "2"), Err(Error::Io(_))));
        assert!(matches!(engine.put("after", "3"), Err(Error::Poisoned)));
        assert!(matches!(engine.sync(), Err(Error::Poisoned)));
        assert_eq!(engine.get(b"lost").unwrap(), None);
        assert_eq!(engine.get(b"kept").unwrap(), Some("1".into()));

        drop(engine);
        let engine = Engine::open(dir.path(), Options::default()).unwrap();
        engine.put("after", "3").unwrap();
        assert_eq!(engine.get(b"kept").unwrap(), Some("1".into()));
    }
}
