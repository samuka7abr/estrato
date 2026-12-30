//! RESP server of estrato: a thin layer over `estrato-engine`.

pub mod commit;
pub mod config;
mod conn;
pub mod metrics;
pub mod resp;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use estrato_engine::Engine;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::commit::CommitQueue;
use crate::conn::Shared;
use crate::metrics::Metrics;

/// Requests larger than a connection buffer that can be in memory at once.
const LARGE_REQUESTS: usize = 8;
/// How long shutdown waits for clients to take their last replies.
const GRACE: Duration = Duration::from_secs(5);

/// Serves clients until `shutdown` completes. Then it stops reading, finishes
/// what was already received, and syncs the engine.
pub async fn run(
    listener: TcpListener,
    engine: Arc<Engine>,
    metrics: Arc<Metrics>,
    max_connections: usize,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let (commits, committer) = CommitQueue::start(Arc::clone(&engine), Arc::clone(&metrics))
        .context("starting the commit thread")?;
    let shared = Arc::new(Shared {
        engine: Arc::clone(&engine),
        metrics,
        commits,
        large: Semaphore::new(LARGE_REQUESTS),
    });
    let (stop, stopped) = watch::channel(false);
    let mut connections = JoinSet::new();
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let accepted = tokio::select! {
            () = &mut shutdown => break,
            Some(_) = connections.join_next() => continue,
            accepted = listener.accept() => accepted,
        };
        let mut stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Usually out of file descriptors: wait for some to close.
                eprintln!("estrato: accept failed: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        while connections.try_join_next().is_some() {}
        if connections.len() >= max_connections {
            tokio::spawn(async move {
                let _ = stream
                    .write_all(b"-ERR max number of clients reached\r\n")
                    .await;
            });
            continue;
        }
        // Replies are written whole, so there is nothing for Nagle to join.
        if let Err(error) = stream.set_nodelay(true) {
            eprintln!("estrato: set_nodelay failed: {error}");
        }
        connections.spawn(conn::serve(stream, Arc::clone(&shared), stopped.clone()));
    }

    drop(listener);
    // Nothing to do if every connection already left.
    let _ = stop.send(true);
    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(GRACE, drain).await.is_err() {
        connections.shutdown().await;
    }
    // The last handle of the queue: the commit thread finishes and returns.
    drop(shared);
    tokio::task::spawn_blocking(move || {
        committer
            .join()
            .map_err(|_| anyhow!("the commit thread panicked"))?;
        engine.sync().context("syncing the engine")
    })
    .await?
}
