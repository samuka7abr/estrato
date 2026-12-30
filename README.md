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

### Reliability

- **Log before reply:** a write is in the write-ahead log, with a checksum, before it is acknowledged. With `fsync = "always"` it is also on disk.
- **Group commit:** writes that arrive together share one `fsync`.
- **Recovery:** a record cut at the end of the log is dropped and every earlier one comes back.
- **Tested with `kill -9`:** 2,000 kills of the engine and the server, with both `fsync` modes, lost no acknowledged write. This says nothing about power failure.

### Status

Stages 1 and 2 are done and tagged. Flush to SSTables, the sparse index, the manifest and the comparison suite are on `main`; their stage results are still to be published.

| Stage | Delivers |
| --- | --- |
| 1. Durable base | WAL, memtable, recovery, 500 cycles of `kill -9` |
| 2. Server and load | RESP, group commit, load generator, metrics |
| 3. Data on disk | SSTables, sparse index, manifest |
| 4. Reads and disk under control | Bloom filter, cache, compaction, write backpressure |
| 5. Report | Comparison with Redis, Kvrocks and Pebble |

## Performance

**Provisional:** stage 2 on a 4 vCPU cloud VM, server on 2 cores and load generator on the other 2, 1M keys of 16 bytes with 512-byte values, 64 connections, `fsync = "always"`, everything in memory. Zipfian access; medians of 5 runs.

| Scenario | Max ops/s | CPU per op at 20k ops/s | p99 at 20k ops/s |
| --- | ---: | ---: | ---: |
| A: 50% reads, 50% updates | 160 k | 29 µs | 2.0 ms |
| B: 95% reads, 5% updates | 219 k | 16 µs | 0.40 ms |
| C: reads only | 310 k | 10 µs | 0.05 ms |

Group commit: 64 connections write 24x as fast as one. This cloud disk is mounted `nobarrier`, so `fsync` costs less than on a real one.

These are not official results. The [stage 2 file](bench/results/stage-2-cloud.md) has the uniform runs, the tail latency and the cross-check.

## Run locally

Requires Rust (the version in `rust-toolchain.toml` is installed by `rustup`).

```sh
make run                    # Start the server with estrato.toml
docker compose up --build   # Server under 256 MB, with Prometheus and Grafana
make bench                  # Compare with Redis, Kvrocks and Pebble (needs Docker)
```

`make bench QUICK=1` is the short version. `make help` lists the other commands.

## Testing and failure recovery

```sh
make lint test                               # Format, clippy and tests
make build && ./target/release/crashtest     # 500 cycles of kill -9
```

Property tests compare the engine with a `BTreeMap` over random operations and restarts. The RESP parser, the log replay and the table reader have fuzz targets.

This is a study project on storage engines, not production infrastructure.
