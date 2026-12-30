//! Runs the binary against an in-process RESP server, over real sockets.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

#[derive(Default)]
struct Server {
    data: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
    sets: AtomicU64,
    gets: AtomicU64,
    /// Held for writing while the server is stalled.
    stall: RwLock<()>,
    /// Answer every command with an error.
    failing: bool,
}

fn start(failing: bool) -> (SocketAddr, Arc<Server>) {
    let server = Arc::new(Server {
        failing,
        ..Server::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepting = server.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let server = accepting.clone();
            thread::spawn(move || serve(stream.unwrap(), &server));
        }
    });
    (addr, server)
}

fn serve(stream: TcpStream, server: &Server) {
    stream.set_nodelay(true).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    while let Some(args) = command(&mut reader) {
        drop(server.stall.read().unwrap());
        let reply = match args[0].as_slice() {
            _ if server.failing => b"-ERR no\r\n".to_vec(),
            b"SET" => {
                server.sets.fetch_add(1, Ordering::Relaxed);
                let mut data = server.data.lock().unwrap();
                data.insert(args[1].clone(), args[2].clone());
                b"+OK\r\n".to_vec()
            }
            b"GET" => {
                server.gets.fetch_add(1, Ordering::Relaxed);
                match server.data.lock().unwrap().get(&args[1]) {
                    None => b"$-1\r\n".to_vec(),
                    Some(value) => {
                        let mut out = format!("${}\r\n", value.len()).into_bytes();
                        out.extend_from_slice(value);
                        out.extend_from_slice(b"\r\n");
                        out
                    }
                }
            }
            _ => b"-ERR unknown\r\n".to_vec(),
        };
        if writer.write_all(&reply).is_err() {
            return;
        }
    }
}

fn command(reader: &mut impl BufRead) -> Option<Vec<Vec<u8>>> {
    let count = number(reader, '*')?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let len = number(reader, '$')?;
        let mut arg = vec![0; len + 2];
        reader.read_exact(&mut arg).ok()?;
        arg.truncate(len);
        args.push(arg);
    }
    Some(args)
}

fn number(reader: &mut impl BufRead, prefix: char) -> Option<usize> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    line.trim_end().strip_prefix(prefix)?.parse().ok()
}

fn loadgen(addr: SocketAddr, args: &str) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_loadgen"))
        .args(args.split_whitespace())
        .args(["--addr", &addr.to_string()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn number_at(report: &Value, path: &str) -> u64 {
    report.pointer(path).and_then(Value::as_u64).unwrap()
}

#[test]
fn load_writes_every_key_once() {
    let (addr, server) = start(false);
    let report = loadgen(addr, "load --keys 1000 --value-size 100 --connections 7");

    assert_eq!(number_at(&report, "/operations"), 1000);
    assert_eq!(number_at(&report, "/errors"), 0);
    assert_eq!(report["scenario"], "load");
    assert_eq!(server.sets.load(Ordering::Relaxed), 1000);
    let data = server.data.lock().unwrap();
    assert_eq!(data.len(), 1000);
    assert!(data.iter().all(|(k, v)| k.len() == 16 && v.len() == 100));
}

#[test]
fn scenarios_read_existing_or_absent_keys() {
    let (addr, server) = start(false);
    loadgen(addr, "load --keys 200 --connections 4");

    let run = "run --keys 200 --connections 4 --duration 1";
    let report = loadgen(addr, &format!("{run} --scenario c"));
    assert!(number_at(&report, "/operations") > 0);
    assert_eq!(number_at(&report, "/misses"), 0);
    assert_eq!(server.sets.load(Ordering::Relaxed), 200);

    let report = loadgen(
        addr,
        &format!("{run} --scenario absent --distribution uniform"),
    );
    assert_eq!(
        number_at(&report, "/misses"),
        number_at(&report, "/operations")
    );
}

#[test]
fn scenario_a_is_half_updates() {
    let (addr, server) = start(false);
    loadgen(addr, "load --keys 200 --connections 4");
    let report = loadgen(
        addr,
        "run --scenario a --keys 200 --connections 4 --rate 4000 --duration 1",
    );

    let updates = server.sets.load(Ordering::Relaxed) - 200;
    let operations = number_at(&report, "/operations");
    assert_eq!(operations, 4000);
    assert!((operations * 45 / 100..operations * 55 / 100).contains(&updates));
}

#[test]
fn fixed_rate_sends_exactly_what_is_due_and_discards_the_warmup() {
    let (addr, server) = start(false);
    let report = loadgen(
        addr,
        "run --scenario c --keys 100 --connections 8 --rate 1000 --warmup 1 --duration 2",
    );

    assert_eq!(number_at(&report, "/operations"), 2000);
    assert_eq!(server.gets.load(Ordering::Relaxed), 3000);
    assert_eq!(number_at(&report, "/warmup_secs"), 1);
    assert_eq!(report["timeline"].as_array().unwrap().len(), 2);
}

#[test]
fn a_ramp_raises_the_rate() {
    let (addr, _server) = start(false);
    let report = loadgen(
        addr,
        "run --scenario c --keys 100 --connections 4 --rate 1000 --ramp-step 1000 \
         --ramp-every 1 --duration 3",
    );

    assert_eq!(number_at(&report, "/operations"), 1000 + 2000 + 3000);
}

#[test]
fn wide_samples_add_up_the_seconds() {
    let (addr, _server) = start(false);
    let report = loadgen(
        addr,
        "run --scenario c --keys 100 --connections 4 --rate 1000 --duration 3 --sample-secs 2",
    );

    assert_eq!(number_at(&report, "/timeline/0/operations"), 2000);
    assert_eq!(number_at(&report, "/timeline/1/second"), 2);
    assert_eq!(number_at(&report, "/timeline/1/operations"), 1000);
}

/// A generator that waits for each reply would record one slow request per
/// connection. One that keeps the schedule records every request that was due
/// while the server was stopped (coordinated omission).
#[test]
fn a_stalled_server_shows_in_the_percentiles() {
    let (addr, server) = start(false);
    let stalling = server.clone();
    let stall = thread::spawn(move || {
        // Starts counting when the traffic starts.
        while stalling.gets.load(Ordering::Relaxed) == 0 {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(500));
        let guard = stalling.stall.write().unwrap();
        thread::sleep(Duration::from_millis(600));
        drop(guard);
    });
    let report = loadgen(
        addr,
        "run --scenario c --keys 100 --connections 4 --rate 2000 --duration 2",
    );
    stall.join().unwrap();

    assert_eq!(number_at(&report, "/operations"), 4000);
    // 1200 requests were due during the stall: 30% of the run.
    assert!(number_at(&report, "/latency_us/p99") > 400_000, "{report}");
    assert!(number_at(&report, "/latency_us/max") >= 590_000, "{report}");
    // The server stalled, not the generator: every request left on time.
    assert!(
        number_at(&report, "/send_delay_us/p99") < 100_000,
        "{report}"
    );
}

/// The opposite case: when the generator itself cannot send, the latencies are
/// its fault, and the report has to say so.
#[test]
fn a_stalled_generator_shows_in_the_send_delay() {
    let (addr, server) = start(false);
    let child = Command::new(env!("CARGO_BIN_EXE_loadgen"))
        .args("run --scenario c --keys 100 --connections 4 --rate 2000 --duration 2".split(' '))
        .args(["--addr", &addr.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let signal = |name: &str| {
        let pid = child.id().to_string();
        assert!(
            Command::new("kill")
                .args([name, &pid])
                .status()
                .unwrap()
                .success()
        );
    };
    while server.gets.load(Ordering::Relaxed) == 0 {
        thread::yield_now();
    }
    signal("-STOP");
    thread::sleep(Duration::from_millis(600));
    signal("-CONT");
    let output = child.wait_with_output().unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();

    assert!(
        number_at(&report, "/send_delay_us/p99") > 300_000,
        "{report}"
    );
}

#[test]
fn the_report_says_when_it_measured_and_how_busy_the_generator_was() {
    let (addr, _server) = start(false);
    let unix_ms = || {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        u64::try_from(now.as_millis()).unwrap()
    };
    let before = unix_ms();
    let report = loadgen(
        addr,
        "run --scenario c --keys 100 --connections 4 --warmup 1 --duration 1",
    );

    let start = number_at(&report, "/window_start_unix_ms");
    assert!((before + 1000..=unix_ms()).contains(&start), "{report}");
    let busy = report["generator_busy"].as_f64().unwrap();
    assert!(busy > 0.0 && busy <= 1.0, "{report}");
    // A closed loop has no due times to be late for.
    assert!(report["send_delay_us"].is_null(), "{report}");
}

#[test]
fn error_replies_are_counted_apart() {
    let (addr, _server) = start(true);
    let report = loadgen(addr, "load --keys 50 --connections 2");

    assert_eq!(number_at(&report, "/operations"), 0);
    assert_eq!(number_at(&report, "/errors"), 50);
}
