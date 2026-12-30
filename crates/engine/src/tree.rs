//! The levels of the tree, newest to oldest: the active memtable, the frozen
//! one and the tables. The engine writes the first; the flush thread turns the
//! second into a table; the compaction thread merges tables.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock, RwLockReadGuard};
use std::time::Instant;

use crate::compaction::Schedule;
use crate::log_sync::LogSync;
use crate::manifest::{self, Manifest, TableMeta};
use crate::sstable::{Block, Table, TableOptions, TableWriter};
use crate::{Entry, Error, Memtable, Result};

/// A table being written is synced each time it grows by this much, so that the
/// disk never has a large backlog of it in front of an `fsync` of the log.
const SYNC_EVERY: usize = 1 << 20;

#[derive(Debug)]
pub(crate) struct State {
    pub(crate) active: Memtable,
    /// Full and waiting for its flush. There is at most one.
    pub(crate) frozen: Option<Arc<Memtable>>,
    /// Newest first. Shared, so that a read can leave the lock before it
    /// touches the disk.
    pub(crate) tables: Arc<Vec<Arc<LiveTable>>>,
}

#[derive(Debug)]
pub(crate) struct LiveTable {
    pub(crate) meta: TableMeta,
    pub(crate) table: Table,
}

/// The tables of one instant, newest first.
pub(crate) type Tables = Arc<Vec<Arc<LiveTable>>>;

/// How far [`Tree::probe`] got.
pub(crate) enum Probe {
    Found(Option<Entry>),
    /// `block` of `tables[at]` has to come from the disk.
    Disk {
        tables: Tables,
        at: usize,
        block: Block,
    },
}

pub(crate) fn search_tables(tables: &[Arc<LiveTable>], key: &[u8]) -> Result<Option<Entry>> {
    for live in tables {
        if let Some(entry) = live.table.get(key)? {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// Whether the flush thread has work, and what failed in the background.
#[derive(Debug, Default)]
struct Flushing {
    busy: bool,
    /// Why writes stopped, until a caller has been told.
    failure: Option<Error>,
}

/// What the engine and its background threads share.
#[derive(Debug)]
pub(crate) struct Tree {
    dir: PathBuf,
    pub(crate) table_options: TableOptions,
    state: RwLock<State>,
    /// The next number for a log or a table.
    next_file: AtomicU64,
    /// Held while the list of tables changes, on disk and then in memory. It
    /// guards the number of the oldest log that the manifest does not cover.
    oldest_wal: Mutex<u64>,
    pub(crate) log: Arc<LogSync>,
    pub(crate) schedule: Schedule,
    flushing: Mutex<Flushing>,
    /// A flush, a compaction or the manifest failed. No more writes, but the
    /// log is sound and can still be synced.
    stopped: AtomicBool,
    flushed: Condvar,
    pub(crate) flushes: AtomicU64,
    pub(crate) flush_bytes: AtomicU64,
    pub(crate) flush_nanos: AtomicU64,
    pub(crate) compactions: AtomicU64,
    pub(crate) compaction_read_bytes: AtomicU64,
    pub(crate) compaction_written_bytes: AtomicU64,
    pub(crate) compaction_nanos: AtomicU64,
}

impl Tree {
    pub(crate) fn new(
        dir: PathBuf,
        table_options: TableOptions,
        tables: Vec<Arc<LiveTable>>,
        next_file: u64,
        oldest_wal: u64,
        log: Arc<LogSync>,
    ) -> Self {
        Self {
            dir,
            table_options,
            state: RwLock::new(State {
                active: Memtable::default(),
                frozen: None,
                tables: Arc::new(tables),
            }),
            next_file: AtomicU64::new(next_file),
            oldest_wal: Mutex::new(oldest_wal),
            log,
            schedule: Schedule::default(),
            flushing: Mutex::default(),
            stopped: AtomicBool::new(false),
            flushed: Condvar::new(),
            flushes: AtomicU64::new(0),
            flush_bytes: AtomicU64::new(0),
            flush_nanos: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
            compaction_read_bytes: AtomicU64::new(0),
            compaction_written_bytes: AtomicU64::new(0),
            compaction_nanos: AtomicU64::new(0),
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        change(&mut self.state.write().unwrap_or_else(PoisonError::into_inner))
    }

    /// The newest thing known about `key`.
    pub(crate) fn lookup(&self, key: &[u8]) -> Result<Option<Entry>> {
        match self.search_memtables(key) {
            Ok(entry) => Ok(Some(entry)),
            Err(tables) => search_tables(&tables, key),
        }
    }

    /// [`Tree::lookup`] as far as it goes without waiting for the disk.
    pub(crate) fn probe(&self, key: &[u8]) -> Result<Probe> {
        let tables = match self.search_memtables(key) {
            Ok(entry) => return Ok(Probe::Found(Some(entry))),
            Err(tables) => tables,
        };
        for (at, live) in tables.iter().enumerate() {
            let Some(block) = live.table.candidate(key) else {
                continue;
            };
            let payload = match live.table.cached(block) {
                Some(payload) => Some(payload),
                None => live.table.resident(block)?,
            };
            let Some(payload) = payload else {
                return Ok(Probe::Disk { tables, at, block });
            };
            if let Some(entry) = live.table.search(&payload, key)? {
                return Ok(Probe::Found(Some(entry)));
            }
        }
        Ok(Probe::Found(None))
    }

    /// The entry of a memtable, or else the tables to search, as they were at
    /// the same instant.
    fn search_memtables(&self, key: &[u8]) -> Result<Entry, Tables> {
        let (frozen, tables) = {
            let state = self.state();
            if let Some(entry) = state.active.get(key) {
                return Ok(entry.clone());
            }
            (state.frozen.clone(), Arc::clone(&state.tables))
        };
        match frozen.as_ref().and_then(|frozen| frozen.get(key)) {
            Some(entry) => Ok(entry.clone()),
            None => Err(tables),
        }
    }

    pub(crate) fn new_file_number(&self) -> u64 {
        self.next_file.fetch_add(1, Ordering::Relaxed)
    }

    /// Writes the entries of `memtable` as a table, durable when it returns.
    fn write_table(&self, memtable: &Memtable) -> Result<LiveTable> {
        let started = Instant::now();
        let mut new = NewTable::create(self)?;
        for (key, entry) in memtable.iter() {
            new.add(key, entry)?;
        }
        let live = new.finish()?;
        self.flushes.fetch_add(1, Ordering::Relaxed);
        self.flush_bytes
            .fetch_add(live.meta.bytes, Ordering::Relaxed);
        self.flush_nanos
            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok(live)
    }

    /// Turns `memtable`, which holds the logs below `oldest_wal`, into the
    /// newest table: table, then manifest, then the logs go. A frozen memtable
    /// leaves in the same step as its table arrives.
    ///
    /// Only one thread at a time may call it: the engine while it opens, the
    /// flush thread afterwards.
    pub(crate) fn flush(&self, memtable: &Memtable, oldest_wal: u64) -> Result<()> {
        let table = Arc::new(self.write_table(memtable)?);
        self.install(Some(oldest_wal), |tables| {
            let mut next = vec![table];
            next.extend_from_slice(tables);
            next
        })?;
        delete_logs_below(&self.dir, oldest_wal)?;
        Ok(())
    }

    /// Replaces the list of tables, on disk and then in memory. `flushed` says
    /// that the change is a flush: the logs below it are now in the tables and
    /// the frozen memtable goes.
    pub(crate) fn install(
        &self,
        flushed: Option<u64>,
        change: impl FnOnce(&[Arc<LiveTable>]) -> Vec<Arc<LiveTable>>,
    ) -> Result<()> {
        let mut oldest_wal = self
            .oldest_wal
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // After a failure nothing may rewrite the manifest: a compaction that
        // was already running would otherwise publish over the flush that did
        // not make it.
        self.check()?;
        let covered = flushed.unwrap_or(*oldest_wal);
        let tables = change(&self.state().tables);
        let manifest = Manifest {
            next_file: self.next_file.load(Ordering::Relaxed),
            oldest_wal: covered,
            tables: tables.iter().map(|live| live.meta.clone()).collect(),
        };
        // Stopped under the lock, before anyone else can get here. Which of the
        // two manifests is on disk is unknown, and both recover: no file of
        // either is deleted.
        manifest
            .store(&self.dir)
            .inspect_err(|_| self.stopped.store(true, Ordering::Release))?;
        *oldest_wal = covered;
        self.update(|state| {
            state.tables = Arc::new(tables);
            if flushed.is_some() {
                state.frozen = None;
            }
        });
        drop(oldest_wal);
        self.schedule.tables_changed(flushed.is_some());
        Ok(())
    }

    /// Marks the flush thread as busy, before the job is sent to it.
    pub(crate) fn flush_started(&self) {
        self.flushing().busy = true;
    }

    /// Waits for the flush thread to be idle and says how long that took.
    pub(crate) fn wait_for_flush(&self) -> Option<std::time::Duration> {
        let mut flushing = self.flushing();
        if !flushing.busy {
            return None;
        }
        let started = Instant::now();
        while flushing.busy {
            flushing = self
                .flushed
                .wait(flushing)
                .unwrap_or_else(PoisonError::into_inner);
        }
        Some(started.elapsed())
    }

    /// Fails once anything has failed to reach the disk. The first caller
    /// after a failure in the background gets its cause.
    pub(crate) fn healthy(&self) -> Result<()> {
        if let Some(failure) = self.flushing().failure.take() {
            return Err(failure);
        }
        self.check()
    }

    /// [`Tree::healthy`] without taking the cause, for the background threads.
    pub(crate) fn check(&self) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        self.log.check()
    }

    /// Stops all writes because of what a background thread could not do. The
    /// next write gets the cause.
    pub(crate) fn fail(&self, error: Error) {
        self.stopped.store(true, Ordering::Release);
        // `Poisoned` only says that something else failed first.
        if !matches!(error, Error::Poisoned) {
            self.flushing().failure.get_or_insert(error);
        }
        self.schedule.failed();
    }

    fn flushing(&self) -> std::sync::MutexGuard<'_, Flushing> {
        self.flushing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The flush thread: one job for each frozen memtable, until the engine
    /// drops the sender.
    pub(crate) fn run_flushes(&self, jobs: Receiver<u64>) {
        for oldest_wal in jobs {
            let frozen = self.state().frozen.clone();
            let outcome = match frozen {
                Some(frozen) => self.flush(&frozen, oldest_wal),
                None => Ok(()),
            };
            // Poisoned before anyone can see the thread as idle: nothing may
            // replace the frozen memtable that is not on disk.
            if let Err(error) = outcome {
                self.fail(error);
            }
            let mut flushing = self.flushing();
            flushing.busy = false;
            drop(flushing);
            self.flushed.notify_all();
        }
    }
}

/// Opens the tables of the manifest, newest first, and checks that they are the
/// ones it describes.
pub(crate) fn open_tables(
    dir: &Path,
    manifest: &Manifest,
    options: &TableOptions,
) -> Result<Vec<Arc<LiveTable>>> {
    let mut tables = Vec::with_capacity(manifest.tables.len());
    for meta in &manifest.tables {
        let path = table_path(dir, meta.number);
        let table = Table::open(&path, options)?;
        if TableMeta::of(meta.number, &table) != *meta {
            return Err(Error::Corrupted {
                path,
                reason: "not the table of the manifest",
            });
        }
        tables.push(Arc::new(LiveTable {
            meta: meta.clone(),
            table,
        }));
    }
    Ok(tables)
}

/// Deletes what a crash left behind: tables that the manifest does not list,
/// logs that are already in tables and half a manifest.
pub(crate) fn delete_leftovers(dir: &Path, manifest: &Manifest) -> io::Result<()> {
    let live: HashSet<u64> = manifest.tables.iter().map(|table| table.number).collect();
    for (number, path) in numbered(dir, "sst")? {
        if !live.contains(&number) {
            fs::remove_file(path)?;
        }
    }
    match fs::remove_file(dir.join(manifest::TEMPORARY)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    delete_logs_below(dir, manifest.oldest_wal)
}

fn delete_logs_below(dir: &Path, oldest_wal: u64) -> io::Result<()> {
    for (number, path) in numbered(dir, "wal")? {
        if number < oldest_wal {
            remove_gradually(&path)?;
        }
    }
    // The directory is not synced: a log that comes back after a power failure
    // is below the number in the manifest, and the next open deletes it.
    Ok(())
}

/// Removes a file a few megabytes at a time. Freeing a large file in one step
/// holds the filesystem journal for as long as it takes, and every `fsync` of
/// the log waits behind it: 45 ms for a 128 MiB log on an ext4 disk mounted
/// with `discard`.
///
/// Only for files that nothing reads any more.
pub(crate) fn remove_gradually(path: &Path) -> io::Result<()> {
    const STEP: u64 = 4 << 20;
    let file = fs::OpenOptions::new().write(true).open(path)?;
    let mut len = file.metadata()?.len();
    while len > STEP {
        len -= STEP;
        file.set_len(len)?;
    }
    fs::remove_file(path)
}

/// A table being written, under a number of its own. Dropped before
/// [`NewTable::finish`] returns it, it leaves no file behind.
pub(crate) struct NewTable {
    number: u64,
    writer: TableWriter,
    /// A second handle, to sync what the writer has handed to the kernel.
    file: File,
    unsynced: usize,
    unfinished: Unfinished,
}

/// The path of a table that is not finished, deleted when this is dropped.
struct Unfinished(Option<PathBuf>);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            // Best effort: the manifest does not list it, so the next open
            // deletes what stays.
            let _ = fs::remove_file(path);
        }
    }
}

impl NewTable {
    pub(crate) fn create(tree: &Tree) -> Result<Self> {
        let number = tree.new_file_number();
        let path = table_path(&tree.dir, number);
        let writer = TableWriter::create(&path, &tree.table_options)?;
        let unfinished = Unfinished(Some(path.clone()));
        Ok(Self {
            number,
            writer,
            file: File::open(path)?,
            unsynced: 0,
            unfinished,
        })
    }

    /// Keys go in ascending order.
    pub(crate) fn add(&mut self, key: &[u8], entry: &Entry) -> Result<()> {
        self.writer.add(key, entry)?;
        self.unsynced += key.len()
            + match entry {
                Entry::Value(value) => value.len(),
                Entry::Tombstone => 0,
            };
        if self.unsynced >= SYNC_EVERY {
            self.file.sync_data()?;
            self.unsynced = 0;
        }
        Ok(())
    }

    /// The table, durable, ready to go into the manifest.
    pub(crate) fn finish(mut self) -> Result<LiveTable> {
        let table = self.writer.finish()?;
        self.unfinished.0 = None;
        Ok(LiveTable {
            meta: TableMeta::of(self.number, &table),
            table,
        })
    }
}

pub(crate) fn log_path(dir: &Path, number: u64) -> PathBuf {
    dir.join(format!("{number:06}.wal"))
}

pub(crate) fn table_path(dir: &Path, number: u64) -> PathBuf {
    dir.join(format!("{number:06}.sst"))
}

/// The files of `dir` with this extension and a number for a name, oldest
/// first.
pub(crate) fn numbered(dir: &Path, extension: &str) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|found| found == extension)
            && let Some(number) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<u64>().ok())
        {
            files.push((number, path));
        }
    }
    files.sort_unstable();
    Ok(files)
}
