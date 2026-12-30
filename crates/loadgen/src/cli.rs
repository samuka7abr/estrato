//! Command line of the load generator. This is the contract the benchmark
//! scripts are written against.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Open-loop load generator: requests leave at a fixed rate and latency is
/// measured from the instant each one was due, so a stalled server cannot hide
/// its worst cases (coordinated omission).
#[derive(Debug, Parser)]
#[command(name = "loadgen")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Writes every key of the dataset once (the ingest scenario).
    Load(Common),
    /// Runs a read and update mix over a loaded dataset.
    Run(Run),
}

#[derive(Debug, Args)]
pub struct Common {
    #[arg(long, default_value = "127.0.0.1:6379")]
    pub addr: SocketAddr,
    /// Number of keys in the dataset.
    #[arg(long, default_value_t = 10_000_000)]
    pub keys: u64,
    #[arg(long, default_value_t = 512)]
    pub value_size: usize,
    #[arg(long, default_value_t = 64)]
    pub connections: usize,
    /// Threads that drive the connections; 0 uses one per available core.
    #[arg(long, default_value_t = 0)]
    pub threads: usize,
    /// Requests per second. 0 sends the next one when the reply arrives, which
    /// measures maximum throughput and not latency.
    #[arg(long, default_value_t = 0)]
    pub rate: u64,
    #[arg(long, default_value_t = 42)]
    pub seed: u64,
    /// JSON report; standard output if absent.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct Run {
    #[command(flatten)]
    pub common: Common,
    #[arg(long, value_enum)]
    pub scenario: Scenario,
    #[arg(long, value_enum, default_value_t = Distribution::Zipfian)]
    pub distribution: Distribution,
    /// Measured time, in seconds.
    #[arg(long, default_value_t = 60)]
    pub duration: u64,
    /// Time discarded before measuring, in seconds.
    #[arg(long, default_value_t = 0)]
    pub warmup: u64,
    /// Ramp: add this many requests per second every `--ramp-every` seconds.
    #[arg(long, default_value_t = 0, requires = "rate")]
    pub ramp_step: u64,
    #[arg(long, default_value_t = 30)]
    pub ramp_every: u64,
    /// Width of each sample of the timeline, in seconds. Wider samples keep a
    /// run of hours small.
    #[arg(long, default_value_t = 1)]
    pub sample_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scenario {
    /// 50% reads, 50% updates.
    A,
    /// 95% reads, 5% updates.
    B,
    /// Reads only.
    C,
    /// Reads of keys that do not exist.
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Distribution {
    /// Scrambled zipfian, constant 0.99, as in YCSB.
    Zipfian,
    Uniform,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }
}
