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
        cache["Index · Bloom filters · Block cache"]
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
- **Recovery:** a record cut at the end of the log is dropped and every earlier one comes back. Damage with whole records after it refuses to open instead of dropping them.
- **Bounded memory:** memtables, index, bloom filters, block cache and what a client can hold all have a cap.
- **Tested with `kill -9`:** CI kills the engine and the server 500 times each, through flushes and compactions, and no acknowledged write is lost. This says nothing about power failure.

### Status

Stages 1 to 4 are done on a cloud VM; their official numbers wait for the local machine. Stage 5, the comparison, has its suite ready and no results yet.

| Stage | Delivers |
| --- | --- |
| 1. Durable base | WAL, memtable, recovery, 500 cycles of `kill -9` |
| 2. Server and load | RESP, group commit, load generator, metrics |
| 3. Data on disk | SSTables, sparse index, manifest |
| 4. Reads and disk under control | Bloom filter, cache, compaction, write backpressure |
| 5. Report | Comparison with Redis, Kvrocks and Pebble |

## Performance

**Provisional:** all of this comes from a 4 vCPU cloud VM, with the server on 2 cores and the load generator on the other 2. Keys of 16 bytes, values of 512 bytes, 64 connections, `fsync = "always"`, zipfian access. These are not official results.

**5.3 GB in 256 MiB, for an hour.** 10M keys, 50% reads and 50% updates at 20,000 ops/s: 72M operations with no error, p99 2.6 ms, anonymous memory peaking at 220 MiB. The p99 of a typical second with compaction running was 2.5x the one without. [Stage 4](bench/results/stage-4-cloud.md) has the method and what was not verified.

With 1M keys and no memory limit, so that reads come from the page cache; medians of 3 runs:

| Scenario | Max ops/s | CPU per op at 20k ops/s | p99 at 20k ops/s |
| --- | ---: | ---: | ---: |
| A: 50% reads, 50% updates | 133 k | 34 µs | 1.5 ms |
| B: 95% reads, 5% updates | 194 k | 21 µs | 0.51 ms |
| C: reads only | 228 k | 13 µs | 0.05 ms |

Group commit: 64 connections write 24x as fast as one ([stage 2](bench/results/stage-2-cloud.md)). This cloud disk is mounted `nobarrier`, so `fsync` costs less than on a real one.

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
make crash                                   # 500 cycles of kill -9, engine and server
```

Property tests compare the engine with a `BTreeMap` over random operations and restarts. The RESP parser, the log replay and the table reader have fuzz targets.

This is a study project on storage engines, not production infrastructure.
