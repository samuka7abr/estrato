//! One client connection.
//!
//! Replies leave in request order. The writes of a pipeline are submitted
//! together, and a `GET` of a key that has a write pending waits for it, so a
//! client always reads its own writes. A `GET` of any other key is answered at
//! once and only its reply is held back: that keeps a mixed pipeline at one
//! commit instead of one per write.
//!
//! Memory per connection is bounded: buffers are sent or given back past
//! [`KEEP`] bytes, and requests larger than that take one of a few slots, which
//! a client that stops sending loses after [`LARGE_PATIENCE`].

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use estrato_engine::{Engine, Read, WriteBatch};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, watch};

use crate::commit::CommitQueue;
use crate::metrics::{CommandKind, Metrics};
use crate::resp::{Command, Parser, Reply, Request, bulk_header};

/// Room made in the read buffer before reading.
const READ_CHUNK: usize = 16 << 10;
/// Buffers larger than this are not kept: a request that needs more waits for a
/// slot, and replies are sent once they reach it.
const KEEP: usize = 64 << 10;
/// A client holding a large-request slot that sends nothing for this long is
/// disconnected.
const LARGE_PATIENCE: Duration = Duration::from_secs(30);
/// Values larger than this go to the socket from where they are, not copied.
const DIRECT_VALUE: usize = 16 << 10;
/// Pending writes of a pipeline are committed without waiting for its end when
/// they reach any of these.
const COMMIT_BYTES: usize = 128 << 10;
const COMMIT_OPS: usize = 256;
/// Charged per write on top of key and value.
const OP_OVERHEAD: usize = 64;

/// What all connections use.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) engine: Arc<Engine>,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) commits: CommitQueue,
    /// Slots for requests larger than [`KEEP`].
    pub(crate) large: Semaphore,
}

/// A reply that waits for the pending writes.
enum Held {
    Set(Instant),
    Del { keys: usize, start: Instant },
    Ready(Reply),
}

struct Connection {
    stream: TcpStream,
    shared: Arc<Shared>,
    out: BytesMut,
    writes: WriteBatch,
    held: Vec<Held>,
    /// Bytes of the pending writes and of the values in `held`.
    held_bytes: usize,
}

/// Serves the client until it leaves, breaks the protocol or the server stops.
pub(crate) async fn serve(
    stream: TcpStream,
    shared: Arc<Shared>,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    shared.metrics.connection_opened();
    let _open = Open(Arc::clone(&shared.metrics));
    let gate = Arc::clone(&shared);
    let mut connection = Connection {
        stream,
        shared,
        out: BytesMut::new(),
        writes: WriteBatch::new(),
        held: Vec::new(),
        held_bytes: 0,
    };
    let mut parser = Parser::default();
    let mut input = BytesMut::new();
    let mut slot = None;
    loop {
        if slot.is_none() && parser.buffered().max(input.len()) > KEEP {
            // The semaphore is never closed, so this cannot fail.
            slot = gate.large.acquire().await.ok();
        }
        if input.capacity() - input.len() < READ_CHUNK / 4 {
            input.reserve(READ_CHUNK);
        }
        let receive = connection.stream.read_buf(&mut input);
        let read = tokio::select! {
            _ = stop.changed() => return Ok(()),
            read = async {
                match slot {
                    Some(_) => tokio::time::timeout(LARGE_PATIENCE, receive).await?,
                    None => receive.await,
                }
            } => read?,
        };
        if read == 0 {
            return Ok(());
        }
        loop {
            match parser.parse(&mut input) {
                Ok(Some(request)) => connection.execute(request).await?,
                Ok(None) => break,
                Err(error) => {
                    connection.commit().await?;
                    connection.out.put_slice(b"-ERR Protocol error: ");
                    connection.out.put_slice(error.0.as_bytes());
                    connection.out.put_slice(b"\r\n");
                    return connection.flush().await;
                }
            }
        }
        connection.commit().await?;
        connection.flush().await?;
        if slot.is_some() && parser.buffered().max(input.len()) <= KEEP {
            // Give the large buffer back with its slot.
            input = BytesMut::from(&input[..]);
            slot = None;
        }
    }
}

/// Counts the connection out even if its task is aborted.
struct Open(Arc<Metrics>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.connection_closed();
    }
}

impl Connection {
    async fn execute(&mut self, request: Request) -> io::Result<()> {
        let start = Instant::now();
        match request {
            Request::Command(Command::Set { key, value }) => {
                // Copies: a slice would keep the whole read buffer alive for as
                // long as the memtable holds the entry.
                let bytes = key.len() + value.len() + OP_OVERHEAD;
                let put = self
                    .writes
                    .put(Bytes::copy_from_slice(&key), Bytes::copy_from_slice(&value));
                match put {
                    Ok(()) => {
                        self.held_bytes += bytes;
                        self.held.push(Held::Set(start));
                    }
                    // The parser enforces the same limits.
                    Err(_) => {
                        self.answer(Reply::Error("ERR invalid key or value"))
                            .await?
                    }
                }
            }
            Request::Command(Command::Del(keys)) => {
                let before = self.writes.len();
                for key in &keys {
                    if self.writes.delete(Bytes::copy_from_slice(key)).is_ok() {
                        self.held_bytes += key.len() + OP_OVERHEAD;
                    }
                }
                let keys = self.writes.len() - before;
                self.held.push(Held::Del { keys, start });
            }
            Request::Command(Command::Get(key)) => {
                if self.writes.ops().iter().any(|op| op.key() == &key) {
                    self.commit().await?;
                }
                let (reply, ok) = match self.read(&key).await? {
                    Ok(value) => (Reply::Bulk(value), true),
                    Err(error) => {
                        eprintln!("estrato: read failed: {error}");
                        (Reply::Error("ERR read failed, see the server log"), false)
                    }
                };
                self.shared
                    .metrics
                    .command(CommandKind::Get, ok, start.elapsed());
                self.answer(reply).await?;
            }
            Request::Command(Command::Ping(message)) => {
                let reply = match message {
                    Some(message) => Reply::Bulk(Some(Bytes::copy_from_slice(&message))),
                    None => Reply::Simple("PONG"),
                };
                self.shared
                    .metrics
                    .command(CommandKind::Ping, true, start.elapsed());
                self.answer(reply).await?;
            }
            Request::Rejected(rejection) => {
                self.shared
                    .metrics
                    .command(CommandKind::Other, false, start.elapsed());
                self.answer(Reply::Error(rejection.message())).await?;
            }
        }
        if self.held_bytes >= COMMIT_BYTES || self.held.len() >= COMMIT_OPS {
            self.commit().await?;
        }
        Ok(())
    }

    /// What needs the disk is read on a thread that may block, so that one
    /// client waiting for it does not hold up the others of this worker.
    async fn read(&self, key: &[u8]) -> io::Result<estrato_engine::Result<Option<Bytes>>> {
        Ok(match self.shared.engine.read(key) {
            Ok(Read::Ready(value)) => Ok(value),
            Ok(Read::Disk(rest)) => tokio::task::spawn_blocking(move || rest.wait())
                .await
                .map_err(io::Error::other)?,
            Err(error) => Err(error),
        })
    }

    /// Sends a reply, or queues it behind the writes that came before it.
    async fn answer(&mut self, reply: Reply) -> io::Result<()> {
        if self.held.is_empty() {
            return self.encode(reply).await;
        }
        if let Reply::Bulk(Some(value)) = &reply {
            self.held_bytes += value.len();
        }
        self.held.push(Held::Ready(reply));
        Ok(())
    }

    /// Commits the pending writes and encodes every reply that was waiting.
    async fn commit(&mut self) -> io::Result<()> {
        if self.held.is_empty() {
            return Ok(());
        }
        let writes = std::mem::take(&mut self.writes);
        let outcome = if writes.is_empty() {
            Ok(Vec::new())
        } else {
            self.shared.commits.write(writes, self.held_bytes).await
        };
        self.held_bytes = 0;
        let mut removed = outcome.as_deref().unwrap_or_default().iter();
        // Put back below, to keep the allocation.
        let mut waiting = std::mem::take(&mut self.held);
        for held in waiting.drain(..) {
            let (kind, start, reply) = match held {
                Held::Ready(reply) => {
                    self.encode(reply).await?;
                    continue;
                }
                Held::Set(start) => (CommandKind::Set, start, Reply::Simple("OK")),
                Held::Del { keys, start } => {
                    let existed = removed.by_ref().take(keys).filter(|&&existed| existed);
                    let count = existed.count() as u64;
                    (CommandKind::Del, start, Reply::Integer(count))
                }
            };
            let reply = match &outcome {
                Ok(_) => reply,
                Err(message) => Reply::Error(message),
            };
            self.shared
                .metrics
                .command(kind, outcome.is_ok(), start.elapsed());
            self.encode(reply).await?;
        }
        self.held = waiting;
        Ok(())
    }

    async fn encode(&mut self, reply: Reply) -> io::Result<()> {
        match reply {
            Reply::Bulk(Some(value)) if value.len() > DIRECT_VALUE => {
                bulk_header(&mut self.out, value.len());
                self.flush().await?;
                self.stream.write_all(&value).await?;
                self.out.put_slice(b"\r\n");
            }
            reply => reply.encode(&mut self.out),
        }
        if self.out.len() >= KEEP {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> io::Result<()> {
        if self.out.is_empty() {
            return Ok(());
        }
        self.stream.write_all(&self.out).await?;
        if self.out.capacity() > 2 * KEEP {
            self.out = BytesMut::new();
        } else {
            self.out.clear();
        }
        Ok(())
    }
}
