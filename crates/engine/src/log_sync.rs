//! The `fsync` of the log: what is known to be on disk, and the thread of the
//! `interval` policy.

use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{Error, Result};

/// What is known about how much of the log is on disk. It is the only place
/// that calls `fsync` on the log being written, one call at a time: two
/// concurrent ones could report a failure to only one of the callers.
#[derive(Debug)]
pub(crate) struct LogSync {
    file: Mutex<SyncedFile>,
    /// Bytes appended since the engine was opened, over all logs.
    pub(crate) written: AtomicU64,
    pub(crate) fsyncs: AtomicU64,
    pub(crate) fsync_nanos: AtomicU64,
    /// A write or `fsync` of the log failed: what is on disk is unknown.
    pub(crate) poisoned: AtomicBool,
}

#[derive(Debug)]
struct SyncedFile {
    file: File,
    /// Value of `written` covered by the last `fsync`.
    up_to: u64,
}

impl LogSync {
    pub(crate) fn new(file: File) -> Self {
        Self {
            file: Mutex::new(SyncedFile { file, up_to: 0 }),
            written: AtomicU64::new(0),
            fsyncs: AtomicU64::new(0),
            fsync_nanos: AtomicU64::new(0),
            poisoned: AtomicBool::new(false),
        }
    }

    pub(crate) fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        Ok(())
    }

    /// Returns once everything appended before the call is on disk.
    pub(crate) fn sync(&self) -> Result<()> {
        let mut synced = self.lock()?;
        self.sync_locked(&mut synced)
    }

    /// Syncs the current log and only then lets `create` make the next one,
    /// whose second handle it returns. After it, `sync` means the new log.
    pub(crate) fn rotate<T>(&self, create: impl FnOnce() -> Result<(T, File)>) -> Result<T> {
        let mut synced = self.lock()?;
        self.sync_locked(&mut synced)?;
        let (next, file) = create().inspect_err(|_| self.poison())?;
        synced.file = file;
        Ok(next)
    }

    fn lock(&self) -> Result<MutexGuard<'_, SyncedFile>> {
        self.file.lock().map_err(|_| Error::Poisoned)
    }

    fn sync_locked(&self, synced: &mut SyncedFile) -> Result<()> {
        self.check()?;
        let written = self.written.load(Ordering::Acquire);
        if written == synced.up_to {
            return Ok(());
        }
        let started = Instant::now();
        if let Err(error) = synced.file.sync_data() {
            self.poison();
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
pub(crate) struct Syncer {
    /// Dropping it wakes the thread up to end.
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Syncer {
    /// `failed` gets the error that ends the thread.
    pub(crate) fn start(
        log: Arc<LogSync>,
        every: Duration,
        failed: impl FnOnce(Error) + Send + 'static,
    ) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("estrato-fsync".into())
            .spawn(move || {
                while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                    // A failure poisons the engine, and the next write says why.
                    if let Err(error) = log.sync() {
                        failed(error);
                        break;
                    }
                }
            })?;
        Ok(Self { stop, thread })
    }

    pub(crate) fn stop(self) {
        drop(self.stop);
        // The thread only panics on a bug, which has already been reported.
        let _ = self.thread.join();
    }
}
