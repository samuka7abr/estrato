//! `kill -9` test. Each cycle starts writers, kills them at a random moment and
//! compares what the store holds with the journal of acknowledgements, which is
//! kept by this process, outside the store.
//!
//! It does not prove anything about power failure: the page cache survives the
//! process.

mod check;
mod resp;
mod tables;
mod target;
mod workload;
mod writer;

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use estrato_engine::Engine;
use rand::{RngExt, SeedableRng, rngs::StdRng};

use crate::check::Model;
use crate::tables::Tables;
use crate::target::{Setup, Target, Victim, newest_log};
use crate::workload::Workload;

/// Kills a writer with `kill -9` over and over and checks that every
/// acknowledged write survived, against a journal kept outside the store.
#[derive(Debug, Parser)]
struct Args {
    #[arg(long, default_value_t = 500)]
    cycles: u32,
    /// What is killed: a process that uses the engine directly, or the server.
    #[arg(long, value_enum, default_value_t = TargetKind::Engine)]
    target: TargetKind,
    /// Data directory; a temporary one if absent. It must start empty.
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// Threads (or connections) writing at the same time.
    #[arg(long, default_value_t = 4)]
    writers: u32,
    /// Keys of each writer. Without it, 200 for the engine and 1000 for the
    /// server, whose memtable cannot go below 1 MiB.
    #[arg(long)]
    keys: Option<u32>,
    /// Operations per batch, engine target only.
    #[arg(long, default_value_t = 8)]
    max_ops: u32,
    /// A kill comes after a random number of acknowledgements up to this.
    #[arg(long, default_value_t = 200)]
    max_acks: u32,
    /// Small, so that the writes of a run go through flush and compaction. The
    /// server takes whole MiB: less than 1 MiB means 1 MiB.
    #[arg(long, default_value_t = 64)]
    memtable_kb: usize,
    /// Fails a run in which no table was written and later replaced.
    #[arg(long)]
    expect_compaction: bool,
    /// Uses `fsync = "interval"` instead of `"always"`.
    #[arg(long)]
    fsync_interval_ms: Option<u64>,
    /// Server binary; the one next to this executable if absent.
    #[arg(long)]
    server_bin: Option<PathBuf>,
    /// Set by the parent on the process it is going to kill.
    #[arg(long, hide = true)]
    writer_cycle: Option<u32>,
    /// Set by the parent on the recovery it is going to interrupt.
    #[arg(long, hide = true)]
    recover_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, ValueEnum)]
enum TargetKind {
    Engine,
    Server,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    // Removed when the run passes and kept, for inspection, when it fails.
    let (dir, temporary) = match &args.dir {
        Some(dir) => (dir.clone(), false),
        None => {
            let name = format!("estrato-crashtest-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
            (dir, true)
        }
    };
    let setup = Setup {
        dir,
        workload: Workload {
            seed: args.seed,
            keys: args.keys.unwrap_or(match args.target {
                TargetKind::Engine => 200,
                TargetKind::Server => 1000,
            }),
            max_ops: match args.target {
                TargetKind::Engine => args.max_ops,
                TargetKind::Server => 1,
            },
        },
        writers: args.writers,
        memtable_kb: args.memtable_kb,
        fsync_interval_ms: args.fsync_interval_ms,
    };
    if let Some(cycle) = args.writer_cycle {
        return writer::run(
            &setup.dir,
            setup.options(),
            setup.workload,
            cycle,
            setup.writers,
        );
    }
    if args.recover_only {
        let _engine = Engine::open(&setup.dir, setup.options())?;
        println!("open");
        loop {
            thread::park();
        }
    }
    let target = match args.target {
        TargetKind::Engine => Target::Engine,
        TargetKind::Server => Target::Server(match args.server_bin {
            Some(binary) => binary,
            None => std::env::current_exe()?.with_file_name("estrato-server"),
        }),
    };
    run(&target, &setup, args.cycles, args.max_acks)
        .and_then(|tables| {
            let reached = tables.written > 0 && tables.replaced > 0;
            anyhow::ensure!(
                reached || !args.expect_compaction,
                "no table was written and later replaced: flush or compaction was not tried"
            );
            Ok(())
        })
        .with_context(|| format!("data left in {}", setup.dir.display()))?;
    if temporary {
        std::fs::remove_dir_all(&setup.dir)?;
    }
    Ok(())
}

fn run(target: &Target, setup: &Setup, cycles: u32, max_acks: u32) -> anyhow::Result<Tables> {
    let started = Instant::now();
    let mut rng = StdRng::seed_from_u64(setup.workload.seed);
    let mut model = Model::default();
    let mut tables = Tables::default();
    let (mut acked, mut applied_in_flight, mut cut_logs) = (0_u64, 0_u64, 0_u64);
    let mut interrupted = 0_u64;
    for cycle in 0..cycles {
        let victim = target.start(setup, cycle)?;
        let counts = kill_at_random(victim, &mut rng, setup.writers, max_acks)
            .with_context(|| format!("cycle {cycle}"))?;

        for (writer, &count) in (0..).zip(&counts) {
            for index in 0..count {
                model.apply(&setup.workload.batch(cycle, writer, index));
            }
            acked += u64::from(count);
        }
        let log = newest_log(&target.data_dir(setup))?;
        // One restart in four crashes too, before the store is read.
        if rng.random_ratio(1, 4) {
            let after = Duration::from_micros(rng.random_range(0..8_000));
            let cut_short = target
                .interrupt_recovery(setup, after)
                .with_context(|| format!("cycle {cycle}, seed {}", setup.workload.seed))?;
            interrupted += u64::from(cut_short);
        }
        target
            .read_back(setup, |get| {
                for (writer, &count) in (0..).zip(&counts) {
                    let in_flight = setup.workload.batch(cycle, writer, count);
                    let applied =
                        model.check(writer, setup.workload.keys, &in_flight, &mut *get)?;
                    applied_in_flight += u64::from(applied);
                }
                Ok(())
            })
            .with_context(|| {
                format!(
                    "cycle {cycle}, seed {}, acknowledged per writer {counts:?}",
                    setup.workload.seed
                )
            })?;
        if let Some(log) = log {
            // Gone if it was flushed, and then nothing in it was cut.
            let shorter = std::fs::metadata(&log.path).is_ok_and(|now| now.len() < log.len);
            cut_logs += u64::from(shorter);
        }
        tables.observe(&target.data_dir(setup))?;
        if (cycle + 1) % 50 == 0 {
            println!("{}/{cycles} cycles", cycle + 1);
        }
    }
    println!(
        "ok: {cycles} kills, {acked} acknowledged batches all present, \
         {applied_in_flight} batches in flight at a kill found applied, \
         {cut_logs} records cut in half discarded by recovery, \
         {interrupted} recoveries killed before they finished, \
         {} tables written and {} replaced by compaction, {:.1?}",
        tables.written,
        tables.replaced,
        started.elapsed()
    );
    Ok(tables)
}

/// Lets the victim run for a random number of writes, or kills it while it is
/// still starting. Returns the acknowledged batches of each writer.
fn kill_at_random(
    mut victim: Victim,
    rng: &mut StdRng,
    writers: u32,
    max_acks: u32,
) -> anyhow::Result<Vec<u32>> {
    let mut counts = vec![0_u32; writers as usize];
    let mut count = |writer: u32| {
        let slot = counts
            .get_mut(writer as usize)
            .context("acknowledgement from an unknown writer")?;
        *slot += 1;
        anyhow::Ok(())
    };
    // One cycle in ten dies early, inside recovery or the first write.
    if rng.random_ratio(1, 10) {
        thread::sleep(Duration::from_micros(rng.random_range(0..5_000)));
    } else {
        for _ in 0..rng.random_range(1..=max_acks.max(1)) {
            count(victim.ack()?)?;
        }
        // So that the kill does not always follow an acknowledgement closely.
        thread::sleep(Duration::from_micros(rng.random_range(0..500)));
    }
    for writer in victim.kill()? {
        count(writer)?;
    }
    Ok(counts)
}
