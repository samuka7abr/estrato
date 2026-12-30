//! Drives the connections. A few threads poll non-blocking sockets and never
//! wait on any single one: a request leaves within microseconds of being due,
//! where an async timer would round departures to the millisecond, and a thread
//! per connection would spend the generator's time in context switches. The
//! price is that the generator keeps its cores busy, so it needs cores of its
//! own.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;

use crate::recorder::{Recorder, Timeline, Totals, Window};
use crate::resp;
use crate::schedule::Schedule;
use crate::workload::Source;

/// A server silent for this long has failed.
const TIMEOUT: Duration = Duration::from_secs(30);
/// No more requests are encoded while this many bytes wait for the socket.
const MAX_UNSENT: usize = 256 * 1024;
const READ_BUFFER: usize = 64 * 1024;
/// Closer than this to the next departure, the thread spins instead of sleeping.
const SPIN: Duration = Duration::from_micros(150);

#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub addr: SocketAddr,
    pub threads: usize,
    /// Requests per second over all connections; 0 is closed loop.
    pub rate: u64,
    pub ramp_step: u64,
    pub ramp_every: u64,
    pub warmup: Duration,
    /// `None` runs until the sources end.
    pub duration: Option<Duration>,
    /// Width of each sample of the timeline.
    pub sample_secs: u64,
}

/// Departures of one open-loop connection, as offsets from the start.
#[derive(Debug)]
struct Departures {
    schedule: Schedule,
    next: Duration,
}

impl Departures {
    fn new(mut schedule: Schedule) -> Option<Self> {
        let next = schedule.next()?;
        Some(Self { schedule, next })
    }

    fn advance(&mut self) {
        // The schedule has no end.
        if let Some(next) = self.schedule.next() {
            self.next = next;
        }
    }
}

#[derive(Debug)]
struct Connection {
    stream: TcpStream,
    source: Source,
    /// `None` is closed loop: the next request leaves with the reply.
    departures: Option<Departures>,
    /// When each request in flight was due, in order.
    in_flight: VecDeque<Instant>,
    output: Vec<u8>,
    written: usize,
    input: Vec<u8>,
    last_progress: Instant,
    /// The socket filled up and the requests that waited for it have not all
    /// left yet: their delay is the server's doing.
    blocked: bool,
    /// Nothing more to send.
    finished: bool,
    broken: bool,
}

#[derive(Debug, Clone, Copy)]
struct Clock {
    start: Instant,
    /// Offset from the start after which nothing is sent.
    end: Option<Duration>,
}

impl Connection {
    fn connect(
        addr: SocketAddr,
        source: Source,
        schedule: Option<Schedule>,
    ) -> anyhow::Result<Self> {
        let stream = TcpStream::connect_timeout(&addr, TIMEOUT)
            .with_context(|| format!("connecting to {addr}"))?;
        stream.set_nodelay(true)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            source,
            departures: schedule.and_then(Departures::new),
            in_flight: VecDeque::new(),
            output: Vec::new(),
            written: 0,
            input: Vec::new(),
            last_progress: Instant::now(),
            blocked: false,
            finished: false,
            broken: false,
        })
    }

    fn done(&self) -> bool {
        self.broken || (self.finished && self.in_flight.is_empty())
    }

    /// Sends what is due and reads what arrived. True if anything moved.
    fn poll(
        &mut self,
        clock: Clock,
        chunk: &mut [u8],
        recorder: &mut Recorder,
    ) -> io::Result<bool> {
        let queued = self.queue(clock, recorder)?;
        let written = self.flush()?;
        let read = self.receive(chunk, recorder)?;
        let moved = queued || written || read;
        if moved {
            self.last_progress = Instant::now();
        } else if !self.in_flight.is_empty() && self.last_progress.elapsed() > TIMEOUT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(moved)
    }

    /// Encodes the requests that are due.
    fn queue(&mut self, clock: Clock, recorder: &mut Recorder) -> io::Result<bool> {
        if self.finished {
            return Ok(false);
        }
        let mut queued = false;
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(clock.start);
        if clock.end.is_some_and(|end| elapsed > end + TIMEOUT) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // Bytes still unsent from before mean the socket is full.
        self.blocked |= self.written < self.output.len();
        let drained = !self.blocked;
        while self.output.len() - self.written < MAX_UNSENT {
            let due = match &self.departures {
                Some(departures) => {
                    if clock.end.is_some_and(|end| departures.next >= end) {
                        self.finished = true;
                        break;
                    }
                    if departures.next > elapsed {
                        // Caught up with the schedule.
                        self.blocked &= self.written < self.output.len();
                        break;
                    }
                    clock.start + departures.next
                }
                None => {
                    if clock.end.is_some_and(|end| elapsed >= end) {
                        self.finished = true;
                        break;
                    }
                    if !self.in_flight.is_empty() {
                        break;
                    }
                    now
                }
            };
            if !self.source.write_next(&mut self.output) {
                self.finished = true;
                break;
            }
            self.in_flight.push_back(due);
            if let Some(departures) = &mut self.departures {
                departures.advance();
                if drained {
                    recorder.sent(due, now.saturating_duration_since(due));
                }
            }
            queued = true;
        }
        Ok(queued)
    }

    fn flush(&mut self) -> io::Result<bool> {
        let mut moved = false;
        while self.written < self.output.len() {
            match self.stream.write(&self.output[self.written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(bytes) => {
                    self.written += bytes;
                    moved = true;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(moved),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.output.clear();
        self.written = 0;
        Ok(moved)
    }

    fn receive(&mut self, chunk: &mut [u8], recorder: &mut Recorder) -> io::Result<bool> {
        if self.in_flight.is_empty() {
            return Ok(false);
        }
        let bytes = match self.stream.read(chunk) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(bytes) => bytes,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        self.input.extend_from_slice(&chunk[..bytes]);
        let now = Instant::now();
        let mut used = 0;
        while let Some((answer, length)) = resp::parse_reply(&self.input[used..])? {
            let due = self
                .in_flight
                .pop_front()
                .ok_or(io::ErrorKind::InvalidData)?;
            recorder.reply(due, now, answer);
            used += length;
        }
        self.input.drain(..used);
        Ok(true)
    }

    /// Counts as errors the requests in flight and those never to be sent.
    fn abandon(&mut self, clock: Clock, recorder: &mut Recorder) {
        self.broken = true;
        for due in self.in_flight.drain(..) {
            recorder.lost(due);
        }
        match (&mut self.departures, clock.end) {
            (Some(departures), Some(end)) => {
                while departures.next < end {
                    recorder.lost(clock.start + departures.next);
                    departures.advance();
                }
            }
            _ => recorder.lost_count(self.source.remaining()),
        }
    }
}

/// Runs one connection per source and merges what they measured.
pub fn run(plan: Plan, sources: Vec<Source>, timeline: &Timeline) -> anyhow::Result<Totals> {
    let total = sources.len() as u64;
    let threads = plan.threads.clamp(1, sources.len().max(1));
    let mut groups: Vec<Vec<Connection>> = (0..threads).map(|_| Vec::new()).collect();
    for (source, index) in sources.into_iter().zip(0..) {
        let schedule = (plan.rate > 0)
            .then(|| Schedule::new(plan.rate, plan.ramp_step, plan.ramp_every, index, total));
        groups[index as usize % threads].push(Connection::connect(plan.addr, source, schedule)?);
    }

    // Slightly ahead, so that every thread is waiting when the clock starts.
    let lead = Duration::from_millis(100);
    let start = Instant::now() + lead;
    let window_start = SystemTime::now() + lead + plan.warmup;
    let clock = Clock {
        start,
        end: plan.duration.map(|d| plan.warmup + d),
    };
    let window = Window {
        start: start + plan.warmup,
        end: clock.end.map(|end| start + end),
        sample_secs: plan.sample_secs.max(1),
    };

    let mut totals = Totals::new();
    totals.window_start = window_start;
    thread::scope(|scope| {
        let workers: Vec<_> = groups
            .into_iter()
            .map(|group| {
                let recorder = Recorder::new(window, timeline.clone());
                scope.spawn(move || drive(clock, group, recorder))
            })
            .collect();
        for worker in workers {
            totals.add(worker.join().expect("a generator thread panicked"));
        }
    });
    Ok(totals)
}

fn drive(clock: Clock, mut connections: Vec<Connection>, mut recorder: Recorder) -> Recorder {
    let mut chunk = vec![0; READ_BUFFER];
    thread::sleep(clock.start.saturating_duration_since(Instant::now()));
    for connection in &mut connections {
        connection.last_progress = clock.start;
    }
    loop {
        let mut moved = false;
        for connection in &mut connections {
            if connection.done() {
                continue;
            }
            let before = Instant::now();
            match connection.poll(clock, &mut chunk, &mut recorder) {
                Ok(progress) => {
                    moved |= progress;
                    if progress {
                        recorder.busy += before.elapsed();
                    }
                }
                Err(error) => {
                    eprintln!("loadgen: connection lost: {error}");
                    connection.abandon(clock, &mut recorder);
                }
            }
        }
        if connections.iter().all(Connection::done) {
            recorder.active = clock.start.elapsed();
            return recorder;
        }
        if !moved {
            pause(clock, &connections);
        }
    }
}

/// Sleeps when nothing is in flight and the next departure is far; otherwise
/// only gives up the processor to whoever else wants it.
fn pause(clock: Clock, connections: &[Connection]) {
    let waiting = connections
        .iter()
        .any(|c| !c.broken && !c.in_flight.is_empty());
    let next = connections
        .iter()
        .filter(|c| !c.done())
        .filter_map(|c| c.departures.as_ref().map(|d| d.next))
        .min();
    match next {
        Some(next) if !waiting => {
            let wait = (clock.start + next).saturating_duration_since(Instant::now());
            if wait > SPIN {
                thread::sleep(wait - SPIN);
            }
        }
        _ => thread::yield_now(),
    }
}
