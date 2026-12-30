# estrato

A persistent key-value store built from scratch in Rust on an LSM tree, speaking the Redis protocol. The goal: serve about 5 GB of data inside a 256 MB container, under sustained load, without losing an acknowledged write.

[![Tech stack](https://skillicons.dev/icons?i=rust,redis,docker,prometheus,grafana,githubactions)](https://skillicons.dev)

Rust 1.100 · Tokio · RESP2 · LSM tree · Prometheus · Grafana · GitHub Actions

## Architecture

Every write goes to the write-ahead log before it reaches the memtable. A read checks the memtables, then the tables from newest to oldest.

```mermaid
flowchart TB
    client["Redis client / load generator"] -->|RESP2| server["Server (tokio)<br/>Parser · Group commit"]

    subgraph RAM["Memory, capped"]
        active["Active memtable"] --> frozen["Frozen memtable"]
        cache["Bloom filters · Index · Block cache"]
    end

    subgraph DISK["Disk"]
        wal["WAL"]
        fresh["New SSTables"] --> compacted["Compacted SSTables"]
    end

    server -->|1. log and fsync| wal
    server -->|2. insert and acknowledge| active
    server -->|read| cache
    frozen -->|flush| fresh
    compacted -->|4 KB blocks| cache
```

### Status

The workspace and its contracts are in place. The engine still keeps data in memory only and the server does not listen yet.

| Stage | Delivers |
| --- | --- |
| 1. Durable base | WAL, memtable, recovery, 500 cycles of `kill -9` |
| 2. Server and load | RESP, group commit, load generator, metrics |
| 3. Data on disk | SSTables, sparse index, manifest |
| 4. Reads and disk under control | Bloom filter, cache, compaction, write backpressure |
| 5. Report | Comparison with Redis, Kvrocks and Pebble |

## Performance

No numbers yet. Each stage closes with before and after results in [`bench/results/`](bench/results/); numbers measured in the cloud are provisional.

## Run locally

Requires Rust (the version in `rust-toolchain.toml` is installed by `rustup`).

```sh
make run      # Start the server with estrato.toml
make bench    # Benchmarks and charts; QUICK=1 for a run of a few minutes
```

`make help` lists the other commands.

## Testing

```sh
make lint test   # Format, clippy and tests
```

This is a study project on storage engines, not production infrastructure.
