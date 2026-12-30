//! The engine: the write path, and opening the store.
//!
//! A write goes to the log, is synced as the policy asks, and only then enters
//! the memtable: a reader never sees what could still be lost by `kill -9`, and
//! never waits for an `fsync`.
//!
//! A full memtable is frozen and a new log takes over; the flush thread turns
//! the frozen one into a table and deletes its log. Only one can wait, so a
//! write that fills the next one before that is done waits too. So does one
//! that would add a table while compaction has too many left to merge.

use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use bytes::Bytes;

use crate::log_sync::{LogSync, Syncer};
use crate::manifest::Manifest;
use crate::sstable::{Block, TableOptions};
use crate::tree::{self, Probe, Tables, Tree, log_path, numbered, search_tables};
use crate::wal::{self, Position, Wal};
use crate::{Entry, Error, FsyncPolicy, Memtable, Op, Options, Result, Stats, WriteBatch};

/// A log this many times larger than a memtable is rotated even if the memtable
/// has room, which happens when the same keys are written again and again. It
/// bounds the disk used by logs and the time of a recovery.
const LOG_CAP: u64 = 4;

/// A key-value store in one directory. It is `Send + Sync`: share it behind an
/// `Arc`. Every call blocks, so async callers choose the thread that pays.
#[derive(Debug)]
pub struct Engine {
    tree: Arc<Tree>,
    /// Held for a whole write, which keeps the log and the memtable in step.
    writer: Mutex<Writer>,
    memtable_bytes: usize,
    fsync: FsyncPolicy,
    /// Only with [`FsyncPolicy::Interval`].
    syncer: Option<Syncer>,
    /// `None` only while dropping.
    flusher: Option<Flusher>,
    /// `None` only while dropping.
    compactor: Option<JoinHandle<()>>,
    /// Number of tables at which writes wait for compaction.
    stall_tables: usize,
    stall_nanos: AtomicU64,
    /// Locked, so that no second engine writes to the same directory.
    _directory: File,
}

/// What [`Engine::read`] could do without waiting for the disk.
#[derive(Debug)]
pub enum Read {
    Ready(Option<Bytes>),
    Disk(DiskRead),
}

/// A read that needs the disk. It holds the tables of the instant it started,
/// whose files compaction keeps until it is dropped.
#[derive(Debug)]
pub struct DiskRead {
    key: Box<[u8]>,
    tables: Tables,
    /// The table and the block to read first.
    at: usize,
    block: Block,
}

impl DiskRead {
    /// Finishes the read. It blocks.
    pub fn wait(self) -> Result<Option<Bytes>> {
        let table = &self.tables[self.at].table;
        let payload = table.load(self.block)?;
        let entry = match table.search(&payload, &self.key)? {
            Some(entry) => Some(entry),
            None => search_tables(&self.tables[self.at + 1..], &self.key)?,
        };
        Ok(value_of(entry))
    }
}

/// The log being written.
#[derive(Debug)]
struct Writer {
    wal: Wal,
    bytes: u64,
}

#[derive(Debug)]
struct Flusher {
    /// Takes the number of the oldest log that the flush does not cover.
    jobs: Sender<u64>,
    thread: JoinHandle<()>,
}

impl Engine {
    /// Opens the store in `dir`, creating it if needed, and recovers every
    /// write that was acknowledged before.
    ///
    /// Fails if another engine has the directory open.
    pub fn open(dir: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let dir = dir.as_ref();
        create_dir_durably(dir)?;
        let directory = lock(dir)?;

        let manifest = match Manifest::load(dir)? {
            Some(manifest) => manifest,
            None => first_manifest(dir)?,
        };
        let table_options = TableOptions::from(&options);
        let tables = tree::open_tables(dir, &manifest, &table_options)?;
        tree::delete_leftovers(dir, &manifest)?;

        let logs = numbered(dir, "wal")?;
        let mut next_file = manifest.next_file;
        if let Some((newest, _)) = logs.last() {
            next_file = next_file.max(newest + 1);
        }
        // The newest log stays the one being written.
        let mut active = Memtable::default();
        let (wal, bytes) = match logs.last() {
            Some((_, path)) => {
                wal::replay(path, Position::Newest, |op| apply(&mut active, op))?;
                (Wal::open(path)?, fs::metadata(path)?.len())
            }
            None => {
                let wal = Wal::create(&log_path(dir, next_file))?;
                next_file += 1;
                (wal, wal::MAGIC.len() as u64)
            }
        };

        let log = Arc::new(LogSync::new(wal.sync_handle()?));
        let tree = Arc::new(Tree::new(
            dir.to_owned(),
            table_options,
            tables,
            next_file,
            manifest.oldest_wal,
            Arc::clone(&log),
        ));
        // Older logs were frozen memtables that did not reach a table. They are
        // flushed now, one at a time, so that recovery needs no more memory
        // than writing did.
        for pair in logs.windows(2) {
            let ((_, path), (following, _)) = (&pair[0], &pair[1]);
            let mut sealed = Memtable::default();
            wal::replay(path, Position::Sealed, |op| apply(&mut sealed, op))?;
            if !sealed.is_empty() {
                tree.flush(&sealed, *following)?;
            }
        }
        tree.update(|state| state.active = active);

        let syncer = match options.fsync {
            FsyncPolicy::Always => None,
            FsyncPolicy::Interval(every) => {
                let failed = Arc::clone(&tree);
                Some(Syncer::start(log, every, move |error| failed.fail(error))?)
            }
        };
        let (jobs, queue) = mpsc::channel();
        let flushes = Arc::clone(&tree);
        let thread = thread::Builder::new()
            .name("estrato-flush".into())
            .spawn(move || flushes.run_flushes(queue))?;
        let compactions = Arc::clone(&tree);
        let (trigger, stall_tables) = (options.compaction_trigger, options.stall_tables);
        let compactor = thread::Builder::new()
            .name("estrato-compact".into())
            .spawn(move || compactions.run_compactions(trigger, stall_tables))?;
        Ok(Self {
            tree,
            writer: Mutex::new(Writer { wal, bytes }),
            memtable_bytes: options.memtable_bytes,
            fsync: options.fsync,
            syncer,
            flusher: Some(Flusher { jobs, thread }),
            compactor: Some(compactor),
            stall_tables,
            stall_nanos: AtomicU64::new(0),
            _directory: directory,
        })
    }

    /// Latest value of `key`, or `None` if it was never written or was deleted.
    pub fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        Ok(value_of(self.tree.lookup(key)?))
    }

    /// [`Engine::get`] for a caller that must not wait for the disk: it answers
    /// from the memtables, the block cache and the page cache, and otherwise
    /// hands back the rest of the read, to be finished on a thread that can
    /// block. The answer is the same as `get` would have given at this call.
    pub fn read(&self, key: &[u8]) -> Result<Read> {
        Ok(match self.tree.probe(key)? {
            Probe::Found(entry) => Read::Ready(value_of(entry)),
            Probe::Disk { tables, at, block } => Read::Disk(DiskRead {
                key: key.into(),
                tables,
                at,
                block,
            }),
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
    ///
    /// The memtable keeps copies of the keys and values: the batch may hold
    /// slices of a larger buffer.
    pub fn write(&self, batch: &WriteBatch) -> Result<Vec<bool>> {
        let mut writer = self.writer()?;
        let removed = self.log(&mut writer, batch)?;
        self.tree.update(|state| {
            for op in batch.ops() {
                apply(&mut state.active, detached(op));
            }
        });
        Ok(removed)
    }

    /// [`Engine::write`] without the copy: the memtable takes the keys and
    /// values of the batch, which is left empty whatever the outcome.
    ///
    /// Only for keys and values that own their memory. A slice of a network
    /// buffer would keep the whole buffer alive, outside the memory budget.
    pub fn write_owned(&self, batch: &mut WriteBatch) -> Result<Vec<bool>> {
        let written = self.writer().and_then(|mut writer| {
            let removed = self.log(&mut writer, batch)?;
            self.tree.update(|state| {
                for op in batch.drain() {
                    apply(&mut state.active, op);
                }
            });
            Ok(removed)
        });
        batch.clear();
        written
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
        self.tree.log.sync()
    }

    /// Writes what is in the memtables to tables and returns when it is there.
    pub fn flush(&self) -> Result<()> {
        let mut writer = self.writer()?;
        self.tree.healthy()?;
        self.tree.wait_for_flush();
        self.tree.healthy()?;
        if !self.tree.state().active.is_empty() {
            self.freeze(&mut writer)?;
            self.tree.wait_for_flush();
        }
        self.tree.healthy()
    }

    /// Returns when no flush or compaction is running or due. Writes made in
    /// the meantime may start new ones.
    pub fn wait_idle(&self) -> Result<()> {
        self.tree.wait_for_flush();
        self.tree.schedule.wait_idle();
        self.tree.healthy()
    }

    pub fn stats(&self) -> Stats {
        let tree = &self.tree;
        let state = tree.state();
        let mut stats = Stats {
            memtable_active_bytes: state.active.approximate_bytes() as u64,
            memtable_frozen_bytes: state
                .frozen
                .as_ref()
                .map_or(0, |frozen| frozen.approximate_bytes() as u64),
            tables: state.tables.len() as u64,
            table_bytes: state.tables.iter().map(|live| live.meta.bytes).sum(),
            wal_bytes_total: tree.log.written.load(Ordering::Relaxed),
            wal_fsyncs_total: tree.log.fsyncs.load(Ordering::Relaxed),
            wal_fsync_nanos_total: tree.log.fsync_nanos.load(Ordering::Relaxed),
            flushes_total: tree.flushes.load(Ordering::Relaxed),
            flush_bytes_total: tree.flush_bytes.load(Ordering::Relaxed),
            flush_nanos_total: tree.flush_nanos.load(Ordering::Relaxed),
            compactions_total: tree.compactions.load(Ordering::Relaxed),
            compaction_read_bytes_total: tree.compaction_read_bytes.load(Ordering::Relaxed),
            compaction_written_bytes_total: tree.compaction_written_bytes.load(Ordering::Relaxed),
            compaction_nanos_total: tree.compaction_nanos.load(Ordering::Relaxed),
            write_stall_nanos_total: self.stall_nanos.load(Ordering::Relaxed),
            ..Stats::default()
        };
        tree.table_options.cache.fill(&mut stats);
        stats
    }

    fn writer(&self) -> Result<MutexGuard<'_, Writer>> {
        // A panic in the middle of a write leaves the log unknown, like an
        // I/O error does.
        self.writer.lock().map_err(|_| Error::Poisoned)
    }

    /// Everything that comes before the memtable: room for the batch, what its
    /// deletes will find, and the log.
    fn log(&self, writer: &mut Writer, batch: &WriteBatch) -> Result<Vec<bool>> {
        self.tree.healthy()?;
        self.make_room(writer)?;
        // Looked up before the log: an unreadable table fails the whole write.
        let removed = self.existing(batch.ops())?;
        let log = &self.tree.log;
        match writer.wal.append(batch) {
            Ok(bytes) => {
                writer.bytes += bytes;
                log.written.fetch_add(bytes, Ordering::Release);
            }
            Err(error) => {
                log.poison();
                return Err(error);
            }
        }
        if self.fsync == FsyncPolicy::Always {
            log.sync()?;
        }
        Ok(removed)
    }

    /// Freezes the memtable if it is full, after waiting for the flush of the
    /// one before and for compaction to leave room for one more table. A
    /// memtable passes its cap by one batch at most.
    fn make_room(&self, writer: &mut Writer) -> Result<()> {
        let cap = self.memtable_bytes;
        let full = {
            let state = self.tree.state();
            !state.active.is_empty()
                && (state.active.approximate_bytes() >= cap
                    || writer.bytes >= LOG_CAP.saturating_mul(cap as u64))
        };
        if !full {
            return Ok(());
        }
        let flush = self.tree.wait_for_flush();
        let compaction = self
            .tree
            .schedule
            .wait_while(|| self.tree.state().tables.len() >= self.stall_tables);
        if flush.is_some() || compaction.is_some() {
            let waited = flush.unwrap_or_default() + compaction.unwrap_or_default();
            self.stall_nanos
                .fetch_add(waited.as_nanos() as u64, Ordering::Relaxed);
        }
        // Checked with the flush thread idle: a memtable whose flush failed
        // must not be replaced, even if it failed before anyone waited.
        self.tree.healthy()?;
        self.freeze(writer)
    }

    /// Starts a new log, freezes the memtable of the old one and hands it to
    /// the flush thread, which must be idle.
    fn freeze(&self, writer: &mut Writer) -> Result<()> {
        let number = self.tree.new_file_number();
        let path = log_path(self.tree.dir(), number);
        writer.wal = self.tree.log.rotate(|| {
            let wal = Wal::create(&path)?;
            let handle = wal.sync_handle()?;
            Ok((wal, handle))
        })?;
        writer.bytes = wal::MAGIC.len() as u64;
        self.tree.update(|state| {
            state.frozen = Some(Arc::new(std::mem::take(&mut state.active)));
        });
        self.tree.flush_started();
        // The thread ends only when this end of the channel is dropped.
        match &self.flusher {
            Some(flusher) if flusher.jobs.send(number).is_ok() => Ok(()),
            _ => {
                self.tree.log.poison();
                Err(Error::Poisoned)
            }
        }
    }

    /// For each delete of `ops`, in order, whether its key has a value then.
    fn existing(&self, ops: &[Op]) -> Result<Vec<bool>> {
        let mut existed = Vec::new();
        if !ops.iter().any(|op| matches!(op, Op::Delete { .. })) {
            return Ok(existed);
        }
        // What earlier operations of the batch leave behind.
        let mut batch = HashMap::new();
        for op in ops {
            match op {
                Op::Put { key, .. } => {
                    batch.insert(key, true);
                }
                Op::Delete { key } => {
                    existed.push(match batch.insert(key, false) {
                        Some(before) => before,
                        None => matches!(self.tree.lookup(key)?, Some(Entry::Value(_))),
                    });
                }
            }
        }
        Ok(existed)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(Flusher { jobs, thread }) = self.flusher.take() {
            // The thread finishes the flush it has and ends.
            drop(jobs);
            let _ = thread.join();
        }
        if let Some(thread) = self.compactor.take() {
            // A compaction under way is given up: its inputs are still there.
            self.tree.schedule.stop();
            let _ = thread.join();
        }
        if let Some(syncer) = self.syncer.take() {
            syncer.stop();
            // Best effort: nothing can be reported from here, and `interval`
            // promises nothing about these bytes before the next tick anyway.
            let _ = self.tree.log.sync();
        }
    }
}

/// `create_dir_all`, and the entry of every directory it made synced in its
/// parent, so that a power failure cannot take the store away with one of them.
/// The entry of `dir` itself is synced even if it was there.
fn create_dir_durably(dir: &Path) -> io::Result<()> {
    let missing: Vec<&Path> = dir
        .ancestors()
        .skip(1)
        .take_while(|ancestor| !ancestor.as_os_str().is_empty() && !ancestor.exists())
        .collect();
    fs::create_dir_all(dir)?;
    wal::sync_parent(dir)?;
    for created in missing {
        wal::sync_parent(created)?;
    }
    Ok(())
}

/// A new store has an empty manifest before it has any table, so that a lost
/// one is never taken for a new store and its tables for leftovers.
fn first_manifest(dir: &Path) -> Result<Manifest> {
    if !numbered(dir, "sst")?.is_empty() {
        return Err(Error::Corrupted {
            path: dir.join(crate::manifest::FILE),
            reason: "there are tables and no manifest",
        });
    }
    let manifest = Manifest {
        next_file: 1,
        ..Manifest::default()
    };
    manifest.store(dir)?;
    Ok(manifest)
}

fn value_of(entry: Option<Entry>) -> Option<Bytes> {
    match entry {
        Some(Entry::Value(value)) => Some(value),
        Some(Entry::Tombstone) | None => None,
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

    /// A compaction that was running when a flush failed to write the manifest
    /// must not write it afterwards: it would say that the log of that flush is
    /// no longer needed.
    #[test]
    fn nothing_publishes_a_manifest_after_a_flush_failed_to() {
        let (dir, engine) = open();
        engine.put("acknowledged", "1").unwrap();
        // The new manifest cannot be created: a directory has its name.
        let in_the_way = dir.path().join(crate::manifest::TEMPORARY);
        fs::create_dir(&in_the_way).unwrap();
        assert!(matches!(engine.flush(), Err(Error::Io(_))));
        fs::remove_dir(&in_the_way).unwrap();

        // What a compaction does when its merge is done.
        let late = engine.tree.install(None, |tables| tables.to_vec());
        assert!(matches!(late, Err(Error::Poisoned)));
        assert!(matches!(engine.put("after", "2"), Err(Error::Poisoned)));
        // The log is sound: what `interval` acknowledged can still be synced.
        engine.sync().unwrap();

        drop(engine);
        let engine = Engine::open(dir.path(), Options::default()).unwrap();
        assert_eq!(engine.get(b"acknowledged").unwrap(), Some("1".into()));
    }

    /// A failure in the background leaves the log able to sync what was
    /// acknowledged before it, and keeps its own cause.
    #[test]
    fn a_background_failure_stops_writes_and_not_the_sync_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let options = Options {
            fsync: FsyncPolicy::Interval(std::time::Duration::from_secs(3600)),
            ..Options::default()
        };
        let engine = Engine::open(dir.path(), options).unwrap();
        engine.put("acknowledged", "1").unwrap();
        engine.tree.fail(Error::InvalidOption("the disk said no"));
        engine.tree.fail(Error::Poisoned);

        engine.sync().unwrap();
        assert_eq!(engine.stats().wal_fsyncs_total, 1);
        assert!(matches!(
            engine.put("after", "2"),
            Err(Error::InvalidOption("the disk said no"))
        ));
        assert!(matches!(engine.put("after", "2"), Err(Error::Poisoned)));
    }

    #[test]
    fn a_failed_write_disables_writes_until_the_next_open() {
        let (dir, engine) = open();
        engine.put("kept", "1").unwrap();
        engine.writer.lock().unwrap().wal = Wal::read_only(&dir.path().join("000001.wal"));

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
