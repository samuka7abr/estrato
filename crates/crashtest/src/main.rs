use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// Kills a writer with `kill -9` over and over and checks that every
/// acknowledged write survived, against a journal kept outside the store.
#[derive(Debug, Parser)]
struct Args {
    #[arg(long, default_value_t = 500)]
    cycles: u32,
    /// What is killed: a process that uses the engine directly, or the server.
    #[arg(long, value_enum, default_value_t = Target::Engine)]
    target: Target,
    /// Data directory; a temporary one if absent.
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long, default_value_t = 42)]
    seed: u64,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Target {
    Engine,
    Server,
}

fn main() -> anyhow::Result<()> {
    let _args = Args::parse();
    anyhow::bail!("crashtest: not implemented yet (stage 1)")
}
