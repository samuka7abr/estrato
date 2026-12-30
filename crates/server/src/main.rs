use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use estrato_engine::Engine;
use estrato_server::Limits;
use estrato_server::config::Config;
use estrato_server::metrics::{self, Metrics};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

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
    let engine = Engine::open(&config.data_dir, config.engine_options()?)
        .with_context(|| format!("opening {}", config.data_dir.display()))?;

    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    if config.worker_threads > 0 {
        runtime.worker_threads(config.worker_threads);
    }
    // Only reads that need the disk go to these; capped, because each thread
    // that allocates costs memory.
    runtime.max_blocking_threads(config.read_threads);
    runtime
        .enable_all()
        .build()?
        .block_on(serve(config, Arc::new(engine)))
}

async fn serve(config: Config, engine: Arc<Engine>) -> anyhow::Result<()> {
    let listener = bind(config.listen).await?;
    let exposition = bind(config.metrics_listen).await?;
    // Installed before anything is served, so that no signal is missed.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    let metrics = Arc::new(Metrics::default());
    tokio::spawn(metrics::serve(
        exposition,
        Arc::clone(&metrics),
        Arc::clone(&engine),
    ));
    eprintln!(
        "estrato: listening on {}, metrics on {}",
        config.listen, config.metrics_listen
    );
    let shutdown = async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        eprintln!("estrato: shutting down");
    };
    let limits = Limits::new(config.max_connections);
    estrato_server::run(listener, engine, metrics, limits, shutdown).await
}

async fn bind(address: std::net::SocketAddr) -> anyhow::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("listening on {address}"))
}
