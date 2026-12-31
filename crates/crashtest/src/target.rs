//! What gets killed, how its acknowledgements reach the journal and how the
//! store is read back afterwards.

use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use bytes::Bytes;
use estrato_engine::{Engine, FsyncPolicy, Op, Options};

use crate::resp::Client;
use crate::workload::Workload;

/// Longer than any healthy write or recovery; past it, the run is stuck.
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct Setup {
    pub dir: PathBuf,
    pub workload: Workload,
    pub writers: u32,
    pub memtable_kb: usize,
    pub fsync_interval_ms: Option<u64>,
}

impl Setup {
    pub fn options(&self) -> Options {
        Options {
            memtable_bytes: self.memtable_kb << 10,
            fsync: match self.fsync_interval_ms {
                None => FsyncPolicy::Always,
                Some(ms) => FsyncPolicy::Interval(Duration::from_millis(ms)),
            },
            ..Options::default()
        }
    }
}

#[derive(Debug)]
pub enum Target {
    /// This same executable, writing through the engine.
    Engine,
    /// The server binary, written to over RESP by threads of this process.
    Server(PathBuf),
}

/// A live victim. Its writers report on `acks`, each in its own order.
#[derive(Debug)]
pub struct Victim {
    child: Child,
    acks: Receiver<Ack>,
}

/// What a writer reports.
#[derive(Debug)]
enum Ack {
    /// One acknowledged batch of this writer.
    Written(u32),
    /// The store refused a write.
    Refused(anyhow::Error),
    /// The connection to the server failed, which only the kill may cause.
    Lost(anyhow::Error),
}

impl Ack {
    /// The writer of a batch, from a victim that nobody has killed yet.
    fn alive(self) -> anyhow::Result<u32> {
        match self {
            Ack::Written(writer) => Ok(writer),
            Ack::Refused(error) => Err(error),
            Ack::Lost(error) => Err(error.context("a writer lost the server before the kill")),
        }
    }
}

impl Victim {
    /// The next acknowledgement, waiting for it.
    pub fn ack(&mut self) -> anyhow::Result<u32> {
        match self.acks.recv_timeout(PATIENCE) {
            Ok(ack) => ack.alive(),
            Err(RecvTimeoutError::Timeout) => bail!("no write acknowledged in {PATIENCE:?}"),
            Err(RecvTimeoutError::Disconnected) => {
                // It may be alive, having only dropped its connections.
                self.child.kill()?;
                bail!("the writers stopped by themselves: {}", self.child.wait()?)
            }
        }
    }

    /// `kill -9`, then everything that was acknowledged before the death.
    pub fn kill(mut self) -> anyhow::Result<Vec<u32>> {
        // What the writers reported while the victim was surely alive.
        let mut rest = Vec::new();
        while let Ok(ack) = self.acks.try_recv() {
            rest.push(ack.alive()?);
        }
        self.child.kill()?;
        let status = self.child.wait()?;
        if status.signal() != Some(9) {
            bail!("the process ended by itself before the kill: {status}");
        }
        loop {
            match self.acks.recv_timeout(PATIENCE) {
                Ok(Ack::Written(writer)) => rest.push(writer),
                Ok(Ack::Refused(error)) => return Err(error),
                Ok(Ack::Lost(_)) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(rest),
                Err(RecvTimeoutError::Timeout) => bail!("writers still alive after the kill"),
            }
        }
    }
}

impl Drop for Victim {
    fn drop(&mut self) {
        // Only matters when a run fails: nothing keeps writing behind it.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Target {
    /// Where the store keeps its files.
    pub fn data_dir(&self, setup: &Setup) -> PathBuf {
        match self {
            Target::Engine => setup.dir.clone(),
            Target::Server(_) => setup.dir.join("data"),
        }
    }

    /// Starts the writers of `cycle`.
    pub fn start(&self, setup: &Setup, cycle: u32) -> anyhow::Result<Victim> {
        let (journal, acks) = channel();
        let child = match self {
            Target::Engine => start_writer(setup, cycle, journal)?,
            Target::Server(binary) => {
                let (child, addr) = start_server(binary, setup)?;
                for writer in 0..setup.writers {
                    let (workload, journal) = (setup.workload, journal.clone());
                    thread::spawn(move || write_to_server(addr, workload, cycle, writer, journal));
                }
                child
            }
        };
        Ok(Victim { child, acks })
    }

    /// Starts a recovery alone and kills it `after` a moment, as a crash during
    /// a restart does. Returns whether it was still recovering.
    pub fn interrupt_recovery(&self, setup: &Setup, after: Duration) -> anyhow::Result<bool> {
        let (mut child, addr) = match self {
            Target::Engine => {
                let child = writer_command(setup)?
                    .arg("--recover-only")
                    .stdout(Stdio::piped())
                    .spawn()
                    .context("starting a recovery")?;
                (child, None)
            }
            Target::Server(binary) => {
                let (child, addr) = spawn_server(binary, setup)?;
                (child, Some(addr))
            }
        };
        thread::sleep(after);
        let listening = addr.is_some_and(|addr| Client::connect(addr).is_ok());
        child.kill()?;
        let status = child.wait()?;
        if status.signal() != Some(9) {
            bail!("recovery failed: {status}");
        }
        // The engine says so on its output once it is open.
        let mut said = String::new();
        if let Some(mut pipe) = child.stdout.take() {
            pipe.read_to_string(&mut said)?;
        }
        Ok(!listening && said.is_empty())
    }

    /// Opens the store as it was left and hands out a reader.
    pub fn read_back(
        &self,
        setup: &Setup,
        check: impl FnOnce(&mut dyn FnMut(&[u8]) -> anyhow::Result<Option<Bytes>>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        match self {
            Target::Engine => {
                let engine = Engine::open(&setup.dir, setup.options()).context("recovery")?;
                check(&mut |key| Ok(engine.get(key)?))
            }
            Target::Server(binary) => {
                let (child, addr) = start_server(binary, setup)?;
                // Kills the server when it goes out of scope.
                let _server = Victim {
                    child,
                    acks: channel().1,
                };
                let mut client = Client::connect(addr)?;
                check(&mut |key| client.get(key))
            }
        }
    }
}

/// The log being written when a process died, and its length then. Recovery
/// shortens it if the kill cut a record in half.
#[derive(Debug, PartialEq)]
pub struct Log {
    pub path: PathBuf,
    pub len: u64,
}

pub fn newest_log(dir: &Path) -> std::io::Result<Option<Log>> {
    if !dir.try_exists()? {
        return Ok(None);
    }
    let mut newest: Option<(u64, PathBuf)> = None;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let number = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<u64>().ok());
        if let Some(number) = number
            && path.extension().is_some_and(|name| name == "wal")
            && newest.as_ref().is_none_or(|(highest, _)| number > *highest)
        {
            newest = Some((number, path));
        }
    }
    newest
        .map(|(_, path)| {
            let len = std::fs::metadata(&path)?.len();
            Ok(Log { path, len })
        })
        .transpose()
}

/// This executable as a process of its own over the store.
fn writer_command(setup: &Setup) -> anyhow::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--dir")
        .arg(&setup.dir)
        .args(["--seed", &setup.workload.seed.to_string()])
        .args(["--keys", &setup.workload.keys.to_string()])
        .args(["--max-ops", &setup.workload.max_ops.to_string()])
        .args(["--writers", &setup.writers.to_string()])
        .args(["--memtable-kb", &setup.memtable_kb.to_string()]);
    if let Some(ms) = setup.fsync_interval_ms {
        command.args(["--fsync-interval-ms", &ms.to_string()]);
    }
    Ok(command)
}

fn start_writer(setup: &Setup, cycle: u32, journal: Sender<Ack>) -> anyhow::Result<Child> {
    let mut child = writer_command(setup)?
        .args(["--writer-cycle", &cycle.to_string()])
        .stdout(Stdio::piped())
        .spawn()
        .context("starting the writer process")?;
    let pipe = child.stdout.take().context("writer without a pipe")?;
    thread::spawn(move || {
        let mut pipe = BufReader::new(pipe);
        let mut line = String::new();
        // A line without its newline was not fully written: not acknowledged.
        while pipe.read_line(&mut line).is_ok() && line.ends_with('\n') {
            let Ok(writer) = line.trim_end().parse() else {
                break;
            };
            if journal.send(Ack::Written(writer)).is_err() {
                break;
            }
            line.clear();
        }
    });
    Ok(child)
}

/// One command in flight at a time, so at most one is unacknowledged.
fn write_to_server(
    addr: SocketAddr,
    workload: Workload,
    cycle: u32,
    writer: u32,
    journal: Sender<Ack>,
) {
    let mut client = match Client::connect(addr) {
        Ok(client) => client,
        Err(error) => {
            let _ = journal.send(Ack::Lost(error.into()));
            return;
        }
    };
    for index in 0.. {
        let batch: Vec<Op> = workload.batch(cycle, writer, index);
        // Over RESP a batch is one command; `max_ops` is 1 for this target.
        for op in &batch {
            match client.write(op) {
                Ok(None) => {}
                Ok(Some(refusal)) => {
                    let refusal = anyhow!("writer {writer}: write refused: {refusal}");
                    let _ = journal.send(Ack::Refused(refusal));
                    return;
                }
                // With the server, if it was killed: the parent tells.
                Err(error) => {
                    let _ = journal.send(Ack::Lost(error));
                    return;
                }
            }
        }
        if journal.send(Ack::Written(writer)).is_err() {
            return;
        }
    }
}

/// Starts the server on free ports.
fn spawn_server(binary: &Path, setup: &Setup) -> anyhow::Result<(Child, SocketAddr)> {
    let (listen, metrics) = (free_port()?, free_port()?);
    let mut config = format!(
        "listen = \"{listen}\"\nmetrics_listen = \"{metrics}\"\ndata_dir = {:?}\nmemtable_mb = {}\n",
        Target::Server(binary.to_owned()).data_dir(setup),
        (setup.memtable_kb >> 10).max(1),
    );
    if let Some(ms) = setup.fsync_interval_ms {
        config += &format!("fsync = \"interval\"\nfsync_interval_ms = {ms}\n");
    }
    let path = setup.dir.join("estrato.toml");
    std::fs::write(&path, config)?;
    let child = Command::new(binary)
        .arg("--config")
        .arg(&path)
        .spawn()
        .with_context(|| format!("starting {}", binary.display()))?;
    Ok((child, listen))
}

/// Starts the server and waits until it answers.
fn start_server(binary: &Path, setup: &Setup) -> anyhow::Result<(Child, SocketAddr)> {
    let (mut child, listen) = spawn_server(binary, setup)?;
    let deadline = Instant::now() + PATIENCE;
    while Client::connect(listen).is_err() {
        if let Some(status) = child.try_wait()? {
            bail!("the server exited while starting: {status}");
        }
        if Instant::now() > deadline {
            child.kill()?;
            bail!("the server did not listen in {PATIENCE:?}");
        }
        thread::sleep(Duration::from_millis(1));
    }
    Ok((child, listen))
}

/// A port below the range the kernel hands to outgoing connections (32768 up on
/// Linux). A port picked in that range can be taken again before the server
/// binds it, even by the connection attempts that wait for the server, which can
/// connect to themselves.
fn free_port() -> anyhow::Result<SocketAddr> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    const FIRST: u32 = 10_000;
    const COUNT: u32 = 20_000;
    // Runs at the same time start far apart.
    let start = std::process::id().wrapping_mul(131);
    for _ in 0..COUNT {
        let offset = start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)) % COUNT;
        let port = u16::try_from(FIRST + offset)?;
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            return Ok(listener.local_addr()?);
        }
    }
    bail!("no free port between {FIRST} and {}", FIRST + COUNT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_for_the_server_is_never_an_ephemeral_one() {
        let (first, second) = (free_port().unwrap(), free_port().unwrap());
        assert!(first.port() < 32_768 && second.port() < 32_768);
        assert_ne!(first, second);
    }

    /// A victim that stays alive until it is killed, with what its writers sent.
    fn victim(sent: Vec<Ack>) -> Victim {
        let (journal, acks) = channel();
        for ack in sent {
            journal.send(ack).unwrap();
        }
        let child = Command::new("sleep").arg("600").spawn().unwrap();
        Victim { child, acks }
    }

    #[test]
    fn writers_that_give_up_on_a_live_victim_fail_the_run_instead_of_hanging() {
        let error = victim(Vec::new()).ack().unwrap_err();
        assert!(
            error.to_string().contains("stopped by themselves"),
            "{error}"
        );
    }

    #[test]
    fn a_connection_lost_before_the_kill_fails_the_run() {
        let lost = Ack::Lost(anyhow!("connection reset"));
        let error = victim(vec![Ack::Written(0), lost]).kill().unwrap_err();
        assert!(error.to_string().contains("before the kill"), "{error}");
    }

    #[test]
    fn the_newest_log_is_the_one_with_the_highest_number() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(newest_log(dir.path()).unwrap(), None);
        for (name, bytes) in [
            ("000002.wal", "ab"),
            ("000010.wal", "a"),
            ("000011.sst", "abc"),
        ] {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        let newest = newest_log(dir.path()).unwrap().unwrap();
        assert_eq!(
            (newest.path, newest.len),
            (dir.path().join("000010.wal"), 1)
        );
    }
}
