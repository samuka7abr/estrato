//! A short run of the crash test on every build. The 500 cycles that close
//! stage 1 are run by hand: `cargo run --release -p estrato-crashtest`.

use std::process::Command;

fn crashtest(args: &[&str]) {
    let status = Command::new(env!("CARGO_BIN_EXE_crashtest"))
        .args(["--cycles", "20", "--keys", "50", "--max-acks", "50"])
        // Small enough that the kills land among flushes and compactions.
        .args(["--memtable-kb", "16", "--expect-compaction"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "crashtest {args:?}: {status}");
}

#[test]
fn acknowledged_writes_survive_kill_with_fsync_always() {
    crashtest(&[]);
}

#[test]
fn acknowledged_writes_survive_kill_with_fsync_interval() {
    crashtest(&["--fsync-interval-ms", "100"]);
}
