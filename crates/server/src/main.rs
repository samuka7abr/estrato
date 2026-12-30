use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use estrato_engine::Engine;
use estrato_server::config::Config;

/// Persistent key-value server that speaks RESP.
#[derive(Debug, Parser)]
struct Args {
    /// TOML configuration file. Without it, the defaults apply.
    #[arg(long, short)]
    config: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = match &args.config {
        Some(path) => Config::load(path)?,
        None => Config::default(),
    };
    let _engine = Engine::open(&config.data_dir, config.engine_options()?)
        .with_context(|| format!("opening {}", config.data_dir.display()))?;

    eprintln!("estrato: engine opened; the RESP listener arrives in stage 2");
    Ok(())
}
