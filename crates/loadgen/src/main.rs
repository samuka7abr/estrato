use std::io::Write;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use clap::{Parser, ValueEnum};

mod cli;
mod driver;
mod keys;
mod recorder;
mod report;
mod resp;
mod schedule;
mod workload;

use cli::{Command, Common};
use driver::Plan;
use report::Report;
use workload::{Source, Values};

fn main() -> anyhow::Result<()> {
    let args = cli::Cli::parse();
    // Linux rounds sleeps up by 50 µs by default. Threads inherit this.
    let _ = std::fs::write("/proc/self/timerslack_ns", "1000");

    let (common, report) = match args.command {
        Command::Load(common) => {
            let report = load(&common)?;
            (common, report)
        }
        Command::Run(run) => {
            let report = mix(&run)?;
            (run.common, report)
        }
    };

    let json = serde_json::to_string_pretty(&report)?;
    match &common.out {
        Some(path) => {
            std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))?
        }
        None => writeln!(std::io::stdout(), "{json}")?,
    }
    eprintln!(
        "loadgen: {} {}: {:.0} ops/s, p50 {} µs, p99 {} µs, {} errors",
        report.scenario,
        report.distribution,
        report.throughput_ops_s,
        report.latency_us.p50,
        report.latency_us.p99,
        report.errors,
    );
    Ok(())
}

fn plan(common: &Common) -> Plan {
    Plan {
        addr: common.addr,
        threads: match common.threads {
            0 => std::thread::available_parallelism().map_or(1, NonZeroUsize::get),
            threads => threads,
        },
        rate: common.rate,
        ramp_step: 0,
        ramp_every: 1,
        warmup: Duration::ZERO,
        duration: None,
        sample_secs: 1,
    }
}

fn load(common: &Common) -> anyhow::Result<Report> {
    anyhow::ensure!(common.connections > 0, "--connections must be at least 1");
    let values = Values::new(common.value_size, common.seed);
    let connections = common.connections as u64;
    let sources = (0..connections)
        .map(|c| Source::load(c, connections, common.keys, values.clone()))
        .collect();
    measure(common, "load", "sequential", plan(common), sources)
}

fn mix(run: &cli::Run) -> anyhow::Result<Report> {
    let common = &run.common;
    anyhow::ensure!(common.connections > 0, "--connections must be at least 1");
    anyhow::ensure!(run.duration > 0, "--duration must be at least 1");
    let values = Values::new(common.value_size, common.seed);
    let sources = (0..common.connections as u64)
        .map(|c| {
            // A different stream of keys for each connection.
            let seed = common
                .seed
                .wrapping_add(c.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            Source::mix(
                run.scenario,
                run.distribution,
                common.keys,
                seed,
                values.clone(),
            )
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let plan = Plan {
        ramp_step: run.ramp_step,
        ramp_every: run.ramp_every,
        sample_secs: run.sample_secs.max(1),
        warmup: Duration::from_secs(run.warmup),
        duration: Some(Duration::from_secs(run.duration)),
        ..plan(common)
    };
    let name = |value: Option<clap::builder::PossibleValue>| {
        value.map_or_else(String::new, |v| v.get_name().to_owned())
    };
    measure(
        common,
        &name(run.scenario.to_possible_value()),
        &name(run.distribution.to_possible_value()),
        plan,
        sources,
    )
}

fn measure(
    common: &Common,
    scenario: &str,
    distribution: &str,
    plan: Plan,
    sources: Vec<Source>,
) -> anyhow::Result<Report> {
    let started_at_unix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let timeline = Arc::default();
    let totals = driver::run(plan, sources, &timeline)?;
    // A saturated server answers after the measured time: that time counts.
    let span = plan.duration.map_or(totals.span, |d| d.max(totals.span));
    let duration_secs = span.as_secs_f64();

    Ok(Report {
        schema_version: report::SCHEMA_VERSION,
        scenario: scenario.to_owned(),
        distribution: distribution.to_owned(),
        keys: common.keys,
        value_size: common.value_size,
        connections: common.connections,
        target_rate: common.rate,
        warmup_secs: plan.warmup.as_secs(),
        duration_secs,
        seed: common.seed,
        started_at_unix,
        window_start_unix_ms: totals.window_start.duration_since(UNIX_EPOCH)?.as_millis() as u64,
        operations: totals.operations,
        errors: totals.errors,
        misses: totals.misses,
        throughput_ops_s: if duration_secs > 0.0 {
            totals.operations as f64 / duration_secs
        } else {
            0.0
        },
        latency_us: totals.latency(),
        send_delay_us: totals.send_delay(),
        generator_busy: totals.busy_share,
        sample_secs: plan.sample_secs,
        timeline: recorder::samples(&timeline, plan.sample_secs),
    })
}
