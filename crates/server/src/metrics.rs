//! Server metrics and the `/metrics` endpoint.
//!
//! What the server measures lives in `prometheus` types, whose handles are
//! resolved once so that recording is a few atomic operations. What the engine
//! and the kernel count is read when scraped.

use std::fmt::Write;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use estrato_engine::{Engine, Stats};
use prometheus::{
    Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, Opts, Registry,
    TextEncoder,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// Names exposed on `/metrics`, also used by the dashboard.
pub mod names {
    // Recorded by the server.
    pub const COMMANDS: &str = "estrato_commands_total";
    pub const COMMAND_ERRORS: &str = "estrato_command_errors_total";
    pub const COMMAND_DURATION: &str = "estrato_command_duration_seconds";
    pub const CONNECTIONS: &str = "estrato_connections";
    pub const GROUP_COMMIT_WRITES: &str = "estrato_group_commit_writes";
    /// Labelled `kind="anon"` or `kind="file"`, never added together.
    pub const RESIDENT_MEMORY: &str = "estrato_resident_memory_bytes";

    // Taken from `estrato_engine::Stats`.
    pub const MEMTABLE_BYTES: &str = "estrato_memtable_bytes";
    pub const WAL_BYTES: &str = "estrato_wal_bytes_total";
    pub const WAL_FSYNCS: &str = "estrato_wal_fsyncs_total";
    pub const WAL_FSYNC_SECONDS: &str = "estrato_wal_fsync_seconds_total";
    pub const FLUSHES: &str = "estrato_flushes_total";
    pub const FLUSH_BYTES: &str = "estrato_flush_bytes_total";
    pub const FLUSH_SECONDS: &str = "estrato_flush_seconds_total";
    pub const COMPACTIONS: &str = "estrato_compactions_total";
    pub const COMPACTION_READ_BYTES: &str = "estrato_compaction_read_bytes_total";
    pub const COMPACTION_WRITTEN_BYTES: &str = "estrato_compaction_written_bytes_total";
    pub const COMPACTION_SECONDS: &str = "estrato_compaction_seconds_total";
    pub const TABLES: &str = "estrato_sstables";
    pub const TABLE_BYTES: &str = "estrato_sstable_bytes";
    pub const BLOCK_CACHE_BYTES: &str = "estrato_block_cache_bytes";
    pub const TABLE_MEMORY_BYTES: &str = "estrato_table_memory_bytes";
    pub const BLOCK_CACHE_HITS: &str = "estrato_block_cache_hits_total";
    pub const BLOCK_CACHE_MISSES: &str = "estrato_block_cache_misses_total";
    pub const BLOOM_NEGATIVES: &str = "estrato_bloom_negatives_total";
    pub const BLOOM_FALSE_POSITIVES: &str = "estrato_bloom_false_positives_total";
    pub const WRITE_STALL_SECONDS: &str = "estrato_write_stall_seconds_total";
}

/// Scrapes served at once; further ones are dropped.
const SCRAPES: usize = 4;
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    Ping,
    Get,
    Set,
    Del,
    /// Requests refused before they became a command.
    Other,
}

impl CommandKind {
    const LABELS: [&str; 5] = ["ping", "get", "set", "del", "other"];
}

#[derive(Debug)]
struct PerCommand {
    total: IntCounter,
    errors: IntCounter,
    seconds: Histogram,
}

#[derive(Debug)]
pub struct Metrics {
    registry: Registry,
    /// Indexed by `CommandKind`.
    commands: [PerCommand; 5],
    connections: IntGauge,
    group_writes: Histogram,
}

impl Default for Metrics {
    fn default() -> Self {
        // Names, labels and buckets are constants, so none of this can fail:
        // the test below builds it.
        Self::new().expect("metric definitions")
    }
}

impl Metrics {
    fn new() -> prometheus::Result<Self> {
        let registry = Registry::new();
        let total = IntCounterVec::new(
            Opts::new(names::COMMANDS, "Commands answered."),
            &["command"],
        )?;
        let errors = IntCounterVec::new(
            Opts::new(names::COMMAND_ERRORS, "Commands answered with an error."),
            &["command"],
        )?;
        // From 4 us to 2 s, doubling.
        let seconds = HistogramVec::new(
            HistogramOpts::new(names::COMMAND_DURATION, "Time to serve a command.")
                .buckets(prometheus::exponential_buckets(4e-6, 2.0, 20)?),
            &["command"],
        )?;
        let connections = IntGauge::new(names::CONNECTIONS, "Open client connections.")?;
        let group_writes = Histogram::with_opts(
            HistogramOpts::new(names::GROUP_COMMIT_WRITES, "Writes that shared one commit.")
                .buckets(prometheus::exponential_buckets(1.0, 2.0, 14)?),
        )?;
        registry.register(Box::new(total.clone()))?;
        registry.register(Box::new(errors.clone()))?;
        registry.register(Box::new(seconds.clone()))?;
        registry.register(Box::new(connections.clone()))?;
        registry.register(Box::new(group_writes.clone()))?;
        let commands = CommandKind::LABELS.map(|label| PerCommand {
            total: total.with_label_values(&[label]),
            errors: errors.with_label_values(&[label]),
            seconds: seconds.with_label_values(&[label]),
        });
        Ok(Self {
            registry,
            commands,
            connections,
            group_writes,
        })
    }

    pub fn command(&self, kind: CommandKind, ok: bool, elapsed: Duration) {
        let command = &self.commands[kind as usize];
        command.total.inc();
        if !ok {
            command.errors.inc();
        }
        command.seconds.observe(elapsed.as_secs_f64());
    }

    pub fn connection_opened(&self) {
        self.connections.inc();
    }

    pub fn connection_closed(&self) {
        self.connections.dec();
    }

    /// Number of write operations that shared one `fsync`.
    pub fn group_committed(&self, writes: usize) {
        self.group_writes.observe(writes as f64);
    }

    /// Text exposition format.
    pub fn render(&self, engine: &Stats) -> String {
        let mut out = String::new();
        if let Err(error) = TextEncoder::new().encode_utf8(&self.registry.gather(), &mut out) {
            eprintln!("estrato: encoding metrics failed: {error}");
        }
        render_engine(&mut out, engine);
        render_memory(&mut out);
        out
    }
}

fn family(out: &mut String, name: &str, kind: &str, help: &str) {
    // Writing to a `String` cannot fail.
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

fn render_engine(out: &mut String, stats: &Stats) {
    let seconds = |nanos: u64| nanos as f64 / 1e9;
    family(
        out,
        names::MEMTABLE_BYTES,
        "gauge",
        "Memory of the memtables.",
    );
    for (state, bytes) in [
        ("active", stats.memtable_active_bytes),
        ("frozen", stats.memtable_frozen_bytes),
    ] {
        let _ = writeln!(
            out,
            "{}{{state=\"{state}\"}} {bytes}",
            names::MEMTABLE_BYTES
        );
    }

    let mut value = |name: &str, kind: &str, help: &str, number: f64| {
        family(out, name, kind, help);
        let _ = writeln!(out, "{name} {number}");
    };
    let mut gauge = |name, help, number: u64| value(name, "gauge", help, number as f64);
    gauge(names::TABLES, "Live SSTables.", stats.tables);
    gauge(
        names::TABLE_BYTES,
        "Size of the SSTables.",
        stats.table_bytes,
    );
    gauge(
        names::BLOCK_CACHE_BYTES,
        "Memory of the block cache.",
        stats.block_cache_bytes,
    );
    gauge(
        names::TABLE_MEMORY_BYTES,
        "Indexes and filters held in memory.",
        stats.table_memory_bytes,
    );
    let mut counter = |name, help, number: f64| value(name, "counter", help, number);
    counter(
        names::WAL_BYTES,
        "Bytes appended to the log.",
        stats.wal_bytes_total as f64,
    );
    counter(
        names::WAL_FSYNCS,
        "Syncs of the log.",
        stats.wal_fsyncs_total as f64,
    );
    counter(
        names::WAL_FSYNC_SECONDS,
        "Time in syncs of the log.",
        seconds(stats.wal_fsync_nanos_total),
    );
    counter(
        names::FLUSHES,
        "Memtables written to disk.",
        stats.flushes_total as f64,
    );
    counter(
        names::FLUSH_BYTES,
        "Bytes written by flushes.",
        stats.flush_bytes_total as f64,
    );
    counter(
        names::FLUSH_SECONDS,
        "Time flushing.",
        seconds(stats.flush_nanos_total),
    );
    counter(
        names::COMPACTIONS,
        "Compactions finished.",
        stats.compactions_total as f64,
    );
    counter(
        names::COMPACTION_READ_BYTES,
        "Bytes read by compactions.",
        stats.compaction_read_bytes_total as f64,
    );
    counter(
        names::COMPACTION_WRITTEN_BYTES,
        "Bytes written by compactions.",
        stats.compaction_written_bytes_total as f64,
    );
    counter(
        names::COMPACTION_SECONDS,
        "Time compacting.",
        seconds(stats.compaction_nanos_total),
    );
    counter(
        names::BLOCK_CACHE_HITS,
        "Blocks found in the cache.",
        stats.block_cache_hits_total as f64,
    );
    counter(
        names::BLOCK_CACHE_MISSES,
        "Blocks read from disk.",
        stats.block_cache_misses_total as f64,
    );
    counter(
        names::BLOOM_NEGATIVES,
        "Table reads avoided by a bloom filter.",
        stats.bloom_negatives_total as f64,
    );
    counter(
        names::BLOOM_FALSE_POSITIVES,
        "Table reads that a bloom filter let through in vain.",
        stats.bloom_false_positives_total as f64,
    );
    counter(
        names::WRITE_STALL_SECONDS,
        "Time writes waited for flush or compaction.",
        seconds(stats.write_stall_nanos_total),
    );
}

/// Resident memory from the kernel; nothing where `/proc` is absent.
fn render_memory(out: &mut String) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return;
    };
    family(
        out,
        names::RESIDENT_MEMORY,
        "gauge",
        "Resident memory of the process.",
    );
    for (kind, field) in [("anon", "RssAnon:"), ("file", "RssFile:")] {
        let kilobytes = status
            .lines()
            .find_map(|line| line.strip_prefix(field))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|number| number.trim().parse::<u64>().ok());
        if let Some(kilobytes) = kilobytes {
            let _ = writeln!(
                out,
                "{}{{kind=\"{kind}\"}} {}",
                names::RESIDENT_MEMORY,
                kilobytes * 1024
            );
        }
    }
}

/// Serves `GET /metrics` for as long as the task runs.
pub async fn serve(
    listener: TcpListener,
    metrics: Arc<Metrics>,
    engine: Arc<Engine>,
) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(SCRAPES));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                eprintln!("estrato: metrics accept failed: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            continue;
        };
        let (metrics, engine) = (Arc::clone(&metrics), Arc::clone(&engine));
        tokio::spawn(async move {
            // A scraper that gives up or stalls is its own problem.
            let _ = tokio::time::timeout(SCRAPE_TIMEOUT, respond(stream, &metrics, &engine)).await;
            drop(slot);
        });
    }
}

/// Just enough HTTP for a scraper: one request, then close.
async fn respond(mut stream: TcpStream, metrics: &Metrics, engine: &Engine) -> io::Result<()> {
    let mut request = [0; 4096];
    let mut len = 0;
    while !request[..len].windows(4).any(|end| end == b"\r\n\r\n") {
        let read = stream.read(&mut request[len..]).await?;
        if read == 0 {
            return Ok(());
        }
        len += read;
    }
    let mut words = request[..len].split(|&byte| byte == b' ');
    let (method, path) = (words.next(), words.next());
    let (status, body) = if method == Some(b"GET") && path == Some(b"/metrics") {
        ("200 OK", metrics.render(&engine.stats()))
    } else {
        ("404 Not Found", "only GET /metrics is served\n".into())
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_every_name() {
        let metrics = Metrics::default();
        metrics.command(CommandKind::Set, false, Duration::from_micros(10));
        metrics.group_committed(3);
        let text = metrics.render(&Stats::default());
        let declared = include_str!("metrics.rs")
            .lines()
            .filter_map(|line| line.trim().strip_prefix("pub const "))
            .filter_map(|line| line.split('"').nth(1));
        let mut count = 0;
        for name in declared {
            assert!(text.contains(&format!("# TYPE {name} ")), "{name}");
            count += 1;
        }
        assert_eq!(count, 26);
        assert!(text.contains("estrato_command_errors_total{command=\"set\"} 1"));
    }
}
