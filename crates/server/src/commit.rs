//! Group commit (ADR 0002).
//!
//! One thread owns writes. It takes every batch queued while the previous
//! `fsync` ran, joins them, calls `Engine::write_owned` once and answers each caller.
//! There is no timer: an idle server commits at once and a busy one gets larger
//! groups. The queue is bounded in bytes, so a stalled engine slows clients
//! down instead of growing memory.

use std::io;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use estrato_engine::{Engine, Error, Op, WriteBatch};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use crate::metrics::Metrics;

/// Bytes that can wait for the commit thread.
const QUEUE_BYTES: usize = 8 << 20;
/// A group stops growing here, which also bounds the latency of its first write.
const GROUP_BYTES: usize = 4 << 20;

/// What a writer gets back: for each `Delete` of its batch, whether the key
/// existed. Or the text of the error reply.
pub type Outcome = Result<Vec<bool>, &'static str>;

const STOPPING: &str = "ERR the server is shutting down";

struct Job {
    batch: WriteBatch,
    bytes: usize,
    done: oneshot::Sender<Outcome>,
    /// Frees its room in the queue when the job is dropped.
    _room: OwnedSemaphorePermit,
}

/// Where connections hand their writes. The thread stops once every clone is
/// dropped and the queue is empty.
#[derive(Debug, Clone)]
pub struct CommitQueue {
    jobs: mpsc::UnboundedSender<Job>,
    room: Arc<Semaphore>,
}

impl CommitQueue {
    pub fn start(engine: Arc<Engine>, metrics: Arc<Metrics>) -> io::Result<(Self, JoinHandle<()>)> {
        let (jobs, queue) = mpsc::unbounded_channel();
        let thread = thread::Builder::new()
            .name("commit".into())
            .spawn(move || run(&engine, &metrics, queue))?;
        let room = Arc::new(Semaphore::new(QUEUE_BYTES));
        Ok((Self { jobs, room }, thread))
    }

    /// Returns after the batch is durable and visible. `bytes` is what the
    /// batch holds in memory.
    pub async fn write(&self, batch: WriteBatch, bytes: usize) -> Outcome {
        // A batch larger than the queue takes all of it, and still goes.
        let cost = bytes.min(QUEUE_BYTES) as u32;
        let room = Arc::clone(&self.room);
        let room = room.acquire_many_owned(cost).await.map_err(|_| STOPPING)?;
        let (done, outcome) = oneshot::channel();
        let job = Job {
            batch,
            bytes,
            done,
            _room: room,
        };
        self.jobs.send(job).map_err(|_| STOPPING)?;
        outcome.await.map_err(|_| STOPPING)?
    }
}

fn run(engine: &Engine, metrics: &Metrics, mut queue: mpsc::UnboundedReceiver<Job>) {
    let mut group = WriteBatch::new();
    let mut waiting = Vec::new();
    while let Some(first) = queue.blocking_recv() {
        let mut next = Some(first);
        let mut bytes = 0;
        while let Some(mut job) = next {
            bytes += job.bytes;
            let deletes = job
                .batch
                .ops()
                .iter()
                .filter(|op| matches!(op, Op::Delete { .. }))
                .count();
            group.append(&mut job.batch);
            waiting.push((deletes, job));
            next = if bytes < GROUP_BYTES {
                queue.try_recv().ok()
            } else {
                None
            };
        }

        // The connections already copied keys and values out of their read
        // buffers, in parallel, so the engine takes them without a second copy.
        let writes = group.len();
        match engine.write_owned(&mut group) {
            Ok(removed) => {
                metrics.group_committed(writes);
                let mut removed = removed.into_iter();
                for (deletes, job) in waiting.drain(..) {
                    // A client that left no longer wants the answer.
                    let _ = job.done.send(Ok(removed.by_ref().take(deletes).collect()));
                }
            }
            Err(error) => {
                eprintln!("estrato: write failed: {error}");
                let message = match error {
                    Error::Poisoned => "ERR writes are disabled after an earlier I/O failure",
                    _ => "ERR write failed, see the server log",
                };
                for (_, job) in waiting.drain(..) {
                    let _ = job.done.send(Err(message));
                }
            }
        }
    }
}
