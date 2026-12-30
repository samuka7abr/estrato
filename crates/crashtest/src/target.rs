//! What gets killed, how its acknowledgements reach the journal and how the
//! store is read back afterwards.

use std::io::{BufRead, BufReader};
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

/// A live victim. Each message on `acks` is one acknowledged batch of the writer
/// it names, in order per writer.
#[derive(Debug)]
pub struct Victim {
    child: Child,
    acks: Receiver<Ack>,
}

/// The writer of an acknowledged batch, or why a writer gave up.
type Ack = anyhow::Result<u32>;

impl Victim {
    /// The next acknowledgement, waiting for it.
    pub fn ack(&mut self) -> anyhow::Result<u32> {
        match self.acks.recv_timeout(PATIENCE) {
            Ok(ack) => ack,
            Err(RecvTimeoutError::Timeout) => bail!("no write acknowledged in {PATIENCE:?}"),
            Err(RecvTimeoutError::Disconnected) => {
                bail!("the writers stopped by themselves: {}", self.child.wait()?)
            }
        }
    }

    /// `kill -9`, then everything that was acknowledged before the death.
    pub fn kill(mut self) -> anyhow::Result<Vec<u32>> {
        self.child.kill()?;
        let status = self.child.wait()?;
        if status.signal() != Some(9) {
            bail!("the process ended by itself before the kill: {status}");
        }
        let mut rest = Vec::new();
        loop {
            match self.acks.recv_timeout(PATIENCE) {
                Ok(ack) => rest.push(ack?),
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

    /// Opens the store as it was left and hands out a reader. Returns whether
    /// recovery shortened a log, which means the kill cut a record in half;
    /// only seen with the engine target.
    pub fn read_back(
        &self,
        setup: &Setup,
        check: impl FnOnce(&mut dyn FnMut(&[u8]) -> anyhow::Result<Option<Bytes>>) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        match self {
            Target::Engine => {
                let left = log_bytes(&setup.dir)?;
                let engine = Engine::open(&setup.dir, setup.options()).context("recovery")?;
                let cut = log_bytes(&setup.dir)? < left;
                check(&mut |key| Ok(engine.get(key)?))?;
                Ok(cut)
            }
            Target::Server(binary) => {
                let (child, addr) = start_server(binary, setup)?;
                // Kills the server when it goes out of scope.
                let _server = Victim {
                    child,
                    acks: channel().1,
                };
                let mut client = Client::connect(addr)?;
                check(&mut |key| client.get(key))?;
                Ok(false)
            }
        }
    }
}

/// Total size of the write-ahead logs in `dir`.
fn log_bytes(dir: &Path) -> std::io::Result<u64> {
    if !dir.try_exists()? {
        return Ok(0);
    }
    let mut bytes = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|name| name == "wal") {
            bytes += entry.metadata()?.len();
        }
    }
    Ok(bytes)
}

fn start_writer(setup: &Setup, cycle: u32, journal: Sender<Ack>) -> anyhow::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--dir")
        .arg(&setup.dir)
        .args(["--seed", &setup.workload.seed.to_string()])
        .args(["--keys", &setup.workload.keys.to_string()])
        .args(["--max-ops", &setup.workload.max_ops.to_string()])
        .args(["--writers", &setup.writers.to_string()])
        .args(["--memtable-kb", &setup.memtable_kb.to_string()])
        .args(["--writer-cycle", &cycle.to_string()])
        .stdout(Stdio::piped());
    if let Some(ms) = setup.fsync_interval_ms {
        command.args(["--fsync-interval-ms", &ms.to_string()]);
    }
    let mut child = command.spawn().context("starting the writer process")?;
    let pipe = child.stdout.take().context("writer without a pipe")?;
    thread::spawn(move || {
        let mut pipe = BufReader::new(pipe);
        let mut line = String::new();
        // A line without its newline was not fully written: not acknowledged.
        while pipe.read_line(&mut line).is_ok() && line.ends_with('\n') {
            let Ok(writer) = line.trim_end().parse() else {
                break;
            };
            if journal.send(Ok(writer)).is_err() {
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
    let Ok(mut client) = Client::connect(addr) else {
        return;
    };
    for index in 0.. {
        let batch: Vec<Op> = workload.batch(cycle, writer, index);
        // Over RESP a batch is one command; `max_ops` is 1 for this target.
        for op in &batch {
            match client.write(op) {
                Ok(None) => {}
                Ok(Some(refusal)) => {
                    let refusal = anyhow!("writer {writer}: write refused: {refusal}");
                    let _ = journal.send(Err(refusal));
                    return;
                }
                // The connection died with the server.
                Err(_) => return,
            }
        }
        if journal.send(Ok(writer)).is_err() {
            return;
        }
    }
}

/// Starts the server on free ports and waits until it answers.
fn start_server(binary: &Path, setup: &Setup) -> anyhow::Result<(Child, SocketAddr)> {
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
    let mut child = Command::new(binary)
        .arg("--config")
        .arg(&path)
        .spawn()
        .with_context(|| format!("starting {}", binary.display()))?;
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
}
