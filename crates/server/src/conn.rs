//! One client connection.
//!
//! Replies leave in request order. The writes of a pipeline are submitted
//! together, and a `GET` of a key that has a write pending waits for it, so a
//! client always reads its own writes. A `GET` of any other key is answered at
//! once and only its reply is held back: that keeps a mixed pipeline at one
//! commit instead of one per write.
//!
//! Memory is bounded for clients that misbehave too. Buffers are sent or given
//! back past [`KEEP`] bytes. Requests and replies larger than that, and the
//! requests of a client that does not wait to be answered, come out of budgets
//! that all connections share. A client that does not take its replies, or
//! sends a large request too slowly, is disconnected: see [`Shared::patience`].

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use estrato_engine::{Engine, MAX_VALUE_LEN, Read, WriteBatch};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::commit::CommitQueue;
use crate::metrics::{CommandKind, Metrics};
use crate::resp::{Command, Parser, Reply, Request, bulk_header};

/// Room made in the read buffer before reading.
const READ_CHUNK: usize = 16 << 10;
/// A request that needs more than this waits for a slot.
const KEEP: usize = 64 << 10;
/// Replies are sent once they reach this.
const SEND_AT: usize = 32 << 10;
/// An empty buffer larger than this is given back before waiting for a client.
const IDLE_KEEP: usize = 32 << 10;
/// The slowest transfer that is waited for, in bytes per second, once
/// [`Shared::patience`] has passed.
const SLOWEST: u64 = 256 << 10;
/// Requests sent ahead of their replies and held in memory, over all
/// connections, past the first [`KEEP`] bytes of each, in MiB.
pub(crate) const BACKLOG_MIB: usize = 32;
/// Bytes of values larger than [`DIRECT_VALUE`] being sent at once.
pub(crate) const LARGE_REPLY_BYTES: usize = 16 << 20;
/// Values of replies held behind pending writes that make them commit.
const HELD_VALUES: usize = 32 << 10;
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
    /// [`LARGE_REPLY_BYTES`], one permit per byte.
    pub(crate) large_replies: Arc<Semaphore>,
    /// [`BACKLOG_MIB`], one permit per MiB.
    pub(crate) backlog: Arc<Semaphore>,
    /// How long a client may take to receive what it was sent, or to send a
    /// large request, on top of the time the slowest transfer needs.
    pub(crate) patience: Duration,
}

/// A reply that waits for the pending writes.
enum Held {
    Set(Instant),
    Del { keys: usize, start: Instant },
    Ready(Reply),
}

/// What was received and not parsed yet.
#[derive(Default)]
struct Input {
    buffer: BytesMut,
    /// What the buffer holds past [`KEEP`], out of the shared backlog.
    room: Option<OwnedSemaphorePermit>,
    /// Bytes arrived while replies were being sent.
    unparsed: bool,
    /// Most the buffer has held since it was last replaced. Its capacity does
    /// not say: what was consumed from the front no longer counts in it.
    high: usize,
}

impl Input {
    /// Whether more can be taken in from a client that is not being answered.
    fn may_grow(&mut self, backlog: &Arc<Semaphore>) -> bool {
        let Some(over) = self.buffer.len().checked_sub(KEEP) else {
            return true;
        };
        let needed = (over >> 20) + 1;
        let held = self
            .room
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits);
        if needed <= held {
            return true;
        }
        let more = (needed - held) as u32;
        let Ok(permit) = Arc::clone(backlog).try_acquire_many_owned(more) else {
            return false;
        };
        match &mut self.room {
            Some(room) => room.merge(permit),
            None => self.room = Some(permit),
        }
        true
    }

    /// Notes what a read added.
    fn received(&mut self) {
        self.high = self.high.max(self.buffer.len());
    }

    fn reserve(&mut self) {
        if self.buffer.capacity() - self.buffer.len() < READ_CHUNK / 4 {
            self.buffer.reserve(READ_CHUNK);
        }
    }

    /// Gives memory back once it is not needed.
    fn shrink(&mut self) {
        let len = self.buffer.len();
        if len > KEEP {
            return;
        }
        let was_backlog = self.room.take().is_some();
        if was_backlog || self.high > 2 * KEEP || (len == 0 && self.high > IDLE_KEEP) {
            self.buffer = BytesMut::from(&self.buffer[..]);
            self.high = len;
        }
    }
}

struct Connection {
    stream: TcpStream,
    shared: Arc<Shared>,
    input: Input,
    out: BytesMut,
    writes: WriteBatch,
    held: Vec<Held>,
    /// Bytes of the pending writes and of the values in `held`.
    held_bytes: usize,
    /// Bytes of the values in `held` alone.
    held_values: usize,
}

/// A large request being received.
struct Slot<'a> {
    _permit: tokio::sync::SemaphorePermit<'a>,
    since: tokio::time::Instant,
    received: usize,
}

/// How long a transfer of `bytes` is waited for.
fn time_for(patience: Duration, bytes: usize) -> Duration {
    patience + Duration::from_secs(bytes as u64 / SLOWEST)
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
        input: Input::default(),
        out: BytesMut::new(),
        writes: WriteBatch::new(),
        held: Vec::new(),
        held_bytes: 0,
        held_values: 0,
    };
    let mut parser = Parser::default();
    let mut slot: Option<Slot<'_>> = None;
    loop {
        connection.input.unparsed = false;
        loop {
            match parser.parse(&mut connection.input.buffer) {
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
            // A client far ahead of its replies must not keep the thread.
            tokio::task::consume_budget().await;
        }
        connection.commit().await?;
        connection.flush().await?;
        if connection.input.unparsed {
            continue;
        }
        let waiting = parser.buffered().max(connection.input.buffer.len());
        if waiting <= KEEP {
            // Give the large buffer back with its slot.
            slot = None;
            connection.input.shrink();
        } else if slot.is_none() {
            // The semaphore is never closed, so this cannot fail.
            slot = gate.large.acquire().await.ok().map(|permit| Slot {
                _permit: permit,
                since: tokio::time::Instant::now(),
                received: 0,
            });
        }
        connection.input.reserve();
        let receive = connection.stream.read_buf(&mut connection.input.buffer);
        let read = tokio::select! {
            _ = stop.changed() => return Ok(()),
            read = async {
                match &slot {
                    Some(slot) => {
                        let patience = time_for(gate.patience, slot.received);
                        tokio::time::timeout_at(slot.since + patience, receive).await?
                    }
                    None => receive.await,
                }
            } => read?,
        };
        if read == 0 {
            return Ok(());
        }
        connection.input.received();
        if let Some(slot) = &mut slot {
            slot.received += read;
        }
    }
}

/// Writes all of `bytes`. A client that writes its whole pipeline before it
/// reads would leave both sides waiting on each other, so what it sends in the
/// meantime is taken in, as far as the backlog has room. One that does not take
/// its replies in time is an error.
async fn send(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    input: &mut Input,
    shared: &Shared,
) -> io::Result<()> {
    // Nearly always the socket takes everything at once.
    match stream.try_write(bytes) {
        Ok(written) => bytes = &bytes[written..],
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error),
    }
    if bytes.is_empty() {
        return Ok(());
    }
    let late = tokio::time::sleep(time_for(shared.patience, bytes.len()));
    tokio::pin!(late);
    let (mut reader, mut writer) = stream.split();
    let mut open = true;
    while !bytes.is_empty() {
        let reading = open && input.may_grow(&shared.backlog);
        if reading {
            input.reserve();
        }
        tokio::select! {
            biased;
            written = writer.write(bytes) => match written? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                written => bytes = &bytes[written..],
            },
            read = reader.read_buf(&mut input.buffer), if reading => {
                open = read? > 0;
                input.unparsed |= open;
                input.received();
            }
            () = &mut late => {
                eprintln!("estrato: a client did not take its replies in time, closing");
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
    Ok(())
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
                let (reply, ok) = self.get(&key).await?;
                self.shared
                    .metrics
                    .command(CommandKind::Get, ok, start.elapsed());
                match reply {
                    Reply::Bulk(Some(value)) if value.len() > DIRECT_VALUE => {
                        self.answer_large(&key, value).await?;
                    }
                    reply => self.answer(reply).await?,
                }
            }
            Request::Command(Command::Echo(message)) => {
                let message = Bytes::copy_from_slice(&message);
                self.shared
                    .metrics
                    .command(CommandKind::Other, true, start.elapsed());
                self.answer(Reply::Bulk(Some(message))).await?;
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
        if self.held_bytes >= COMMIT_BYTES
            || self.held.len() >= COMMIT_OPS
            || self.held_values >= HELD_VALUES
        {
            self.commit().await?;
        }
        Ok(())
    }

    /// The reply to a `GET`, and whether the read worked.
    async fn get(&mut self, key: &[u8]) -> io::Result<(Reply, bool)> {
        Ok(match self.read(key).await? {
            Ok(value) => (Reply::Bulk(value), true),
            Err(error) => {
                eprintln!("estrato: read failed: {error}");
                (Reply::Error("ERR read failed, see the server log"), false)
            }
        })
    }

    /// Sends a large value, once the budget that all connections share has
    /// room for it. Without room, the value is not kept while waiting: it is
    /// read again, which is as good an answer to a request still unanswered.
    async fn answer_large(&mut self, key: &[u8], value: Bytes) -> io::Result<()> {
        // Its own writes of other keys may still be pending: replies leave in
        // order.
        self.commit().await?;
        let budget = Arc::clone(&self.shared.large_replies);
        match Arc::clone(&budget).try_acquire_many_owned(value.len() as u32) {
            Ok(room) => self.send_value(value, room).await,
            Err(_) => {
                drop(value);
                self.flush().await?;
                // Room for any value, since this one may have changed. The
                // semaphore is never closed, so this cannot fail.
                let room = budget
                    .acquire_many_owned(MAX_VALUE_LEN as u32)
                    .await
                    .map_err(io::Error::other)?;
                match self.get(key).await?.0 {
                    Reply::Bulk(Some(value)) => self.send_value(value, room).await,
                    reply => self.encode(reply).await,
                }
            }
        }
    }

    /// Writes a bulk reply from where the value is, not through `out`.
    async fn send_value(&mut self, value: Bytes, _room: OwnedSemaphorePermit) -> io::Result<()> {
        bulk_header(&mut self.out, value.len());
        self.flush().await?;
        send(&mut self.stream, &value, &mut self.input, &self.shared).await?;
        self.out.put_slice(b"\r\n");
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
            self.held_values += value.len();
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
        self.held_values = 0;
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
                // Only the message of a `PING` or `ECHO` comes here: a large
                // value of a `GET` is never held behind writes.
                let room = Arc::clone(&self.shared.large_replies)
                    .acquire_many_owned(value.len() as u32)
                    .await
                    .map_err(io::Error::other)?;
                self.send_value(value, room).await?;
            }
            reply => reply.encode(&mut self.out),
        }
        if self.out.len() >= SEND_AT {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> io::Result<()> {
        if self.out.is_empty() {
            return Ok(());
        }
        send(&mut self.stream, &self.out, &mut self.input, &self.shared).await?;
        if self.out.capacity() > IDLE_KEEP {
            self.out = BytesMut::new();
        } else {
            self.out.clear();
        }
        Ok(())
    }
}
