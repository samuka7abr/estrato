# Stage 5: comparison with Redis, Kvrocks and Pebble (cloud, provisional)

The first run of the whole suite with the four databases. None of these numbers is official: the local machine decides M3 and M4 ([how to run it](../../docs/LOCAL.md)).

The full report, as `make bench` wrote it, is in [`raw/cloud/20261231T020140Z-fbd2171/summary.md`](raw/cloud/20261231T020140Z-fbd2171/summary.md).

![Throughput under a memory limit, scenario B](raw/cloud/20261231T020140Z-fbd2171/memory-ladder.svg)

## The run

Cloud VM, 4 shared vCPU Intel Xeon 2.30 GHz, 16 GiB, Linux 6.18, ext4, cgroup v1. Server on 2 cores under 256 MiB (Redis: 4 GiB), load generator on the other 2. 2,000,000 keys of 16 bytes with 512-byte values (about 1.1 GB), 64 connections, `fsync = "always"`, 10,000 ops/s for the fixed-rate runs, 3 runs of 15 s, a 3 minute soak.

```sh
make bench KEYS=2000000 RATE=10000 RUNS=3 DURATION=15 MAX_DURATION=10 WARMUP=15 \
  SOAK_DURATION=180 RAMP_STEPS=4 RAMP_EVERY=15 M6_KEYS=2000 REDIS_MEMORY=4G
```

- The machine restarted near the end. Pebble has no soak and no dataset without filters; everything else is complete. `summary.md` was redrawn from the files with `make charts`.
- The sandbox reaches the package registries through a proxy, so the estrato and Pebble images were built beforehand with the repository's Dockerfiles plus the proxy's certificate.
- **The memtier cross-check inside this run is not valid.** Its keys all sorted at one place of the keyspace and every client used the same seed. Both are fixed; [a second run](raw/cloud/20261231T071313Z-91ce01d/summary.md) with 1,000,000 keys gives +8.2% for estrato and -3.4% for Pebble, within the 10% of the requirements. Redis and Kvrocks were not repeated.

## Goals

| Goal | Target | Measured | |
| --- | --- | --- | --- |
| M3 | less CPU per operation than Pebble | zipfian 0.73x to 0.85x, **uniform 1.18x to 1.22x**, absent keys 0.23x | fail |
| M4 | CPU per operation up to 1.5x Kvrocks's | 0.72x to 1.49x, **1.58x in B uniform** | fail |
| M5 | p99 with compaction up to 3x the p99 without | **8.0x** (12.3 ms against 1.5 ms) at 68,600 ops/s | fail |
| M6 | 64 connections at least 5x one connection | 21.4x | pass |

M5 passed in [stage 4](stage-4-cloud.md) with 2.5x, at 20,000 ops/s for an hour. This soak runs at 70% of the maximum, more than three times that rate, for 3 minutes.

## What each comparison says

At the target rate, over the scenarios A, B, C and absent keys:

| estrato against | Anonymous memory | CPU per operation | Maximum throughput |
| --- | --- | --- | --- |
| Redis | 0.10x to 0.13x | 1.2x to 5.6x | 0.22x to 1.16x |
| Kvrocks | 0.95x to 1.55x | 0.72x to 1.58x | 0.74x to 2.91x |
| Pebble | 0.90x to 1.23x | 0.23x to 1.22x | 1.6x to 10x |

- **Redis:** the design on disk holds the data in about a tenth of the memory and pays in CPU and latency. This says nothing about Rust.
- **Kvrocks:** estrato writes faster (84,000 against 17,000 ops/s in the ingest, with `fsync = "always"`) and reads slower, with up to half as much again of anonymous memory.
- **Pebble:** more throughput in every scenario, less CPU with zipfian access and more with uniform. Pebble's `Get` skips the filters of its last level, so the rows of absent keys favour estrato.
- **Memory ladder:** nobody died, down to 128 MiB. estrato goes from 114,000 ops/s at 1 GiB to 73,000 at 128 MiB, Kvrocks from 104,000 to 83,000, Pebble from 63,000 to 36,000.

## Where to look next

The gap is in uniform reads that miss the block cache. [The read path measurements](stage-4-read-path-cloud.md) already had a cache of 0 as fast as 64 MiB or faster; that is the first thing to try, and it is not proven here.

## Not verified

- Anything on cgroup v2 or on the local machine.
- M1 and M2: the soak was 3 minutes and the dataset 1.1 GB. The hour is in [stage 4](stage-4-cloud.md).
- Five runs of each scenario, and the 6 hour soak.
