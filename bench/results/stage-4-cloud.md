# Stage 4: reads and disk under control (cloud, provisional)

Bloom filter, block cache, compaction, write backpressure and a cap on the memory of indexes and filters, measured on commit `2f1f74a`. None of these numbers is official: the local machine decides M1, M2 and M5.

## Acceptance

Cloud VM, 4 shared vCPU Intel Xeon 2.10 GHz, 16 GiB, Linux 6.18, ext4 mounted `nobarrier`, cgroup v1. Server on 2 cores under a 256 MiB cgroup, load generator on the other 2. 10,000,000 keys of 16 bytes with 512-byte values, scenario A (50% reads, 50% updates), zipfian, 20,000 ops/s for one hour, `fsync = "always"`. One run.

| Goal | Target | Measured | |
| --- | --- | --- | --- |
| M1 | 5 GB in 256 MiB for an hour, no OOM and no error | 72,000,000 operations, no error, no OOM | pass |
| M2 | anon up to 230 MiB, growth up to 5% from minute 15 to 60 | peak 220 MiB, 214 to 220 MiB (+2.6%) | pass |
| M5 | p99 with compaction up to 3x the p99 without | median of the seconds: 2.9 ms against 1.2 ms (2.5x) | pass |

- Whole hour: p50 0.18 ms, p99 2.6 ms, p99.9 63 ms, maximum 426 ms. No write stall.
- M5 takes the p99 of each second, split by whether a compaction was running, and compares the medians. **The means are far apart: 17.5 ms against 3.5 ms (5x).** Some seconds with compaction are much worse than the typical one.
- M2 has little room: 10 MiB under the limit, read as MiB. In decimal megabytes the peak is 230.5 MB.
- 107 compactions and 355 flushes. 8.0 GB on disk at the end for 5.3 GB of live keys and values.
- Indexes and filters stayed at their 64 MiB cap, and the block cache at its own.

`make bench` cannot read memory on cgroup v1, so a one-off script did this run. It is kept with the report and the samples in [`raw/cloud/20261230T195100Z-2f1f74a`](raw/cloud/20261230T195100Z-2f1f74a/). On the local machine:

```sh
make bench DBS=estrato SCENARIOS=load,soak SOAK_DURATION=3600
```

## Before and after

Same VM and limits, 3,000,000 keys, scenario A at 20,000 ops/s for 240 s, one run each. Before is `b06b340`, with bloom filter, cache and compaction but reads inline on the server threads.

| | | p99 | p99.9 | p99 of a second with compaction / without (median) |
| --- | --- | ---: | ---: | ---: |
| zipfian | before | 6.6 ms | 53 ms | 5.5x |
| zipfian | after | 4.1 ms | 33 ms | 2.6x |
| uniform | before | 88 ms | 281 ms | 23x |
| uniform | after | 4.5 ms | 98 ms | 2.0x |

- **Reads that need the disk left the runtime threads.** One read waiting for the disk held every connection of its worker. This is most of the gain.
- **Indexes and filters have a cap.** With 1,000,000 keys of 1 KiB, a 256 MiB cgroup killed the server between 400k and 500k keys and the data could not be opened again. Now they load (peak 178 MiB of anonymous memory) and reopen in 30 ms using 18 MiB.
- Bloom filter and block cache, before and after: [stage-4-read-path-cloud.md](stage-4-read-path-cloud.md).

## What it costs when everything fits in memory

1,000,000 keys, no memory limit, zipfian, on the same VM with the same script: `a4ef626` (stage 2, everything in the memtable) against `2f1f74a`. Medians of 3 runs; maximum in closed loop, CPU and p99 at 20,000 ops/s.

| Scenario | Max ops/s | CPU µs/op | p99 |
| --- | --- | --- | --- |
| A | 135 k → 133 k | 33 → 34 | 0.96 → 1.5 ms |
| B | 212 k → 194 k | 20 → 21 | 0.59 → 0.51 ms |
| C | 242 k → 228 k | 13 → 13 | 0.05 → 0.05 ms |

Reading from tables instead of one map costs up to 9% of the maximum. The [stage 2 file](stage-2-cloud.md) has higher numbers for the same code: it was another VM, so they are not comparable with these. The long p99.9 of scenario A recorded there (31 to 44 ms) did not show as a property of the code: on this VM every version, `a4ef626` included, had runs from a few milliseconds to over 100.

## Cross-check

`memtier_benchmark` 2.2.0 against the load generator, reads of absent keys in closed loop, 1,000,000 keys, 64 connections, three runs of 30 s: medians differ 9.5% (278k against 254k ops/s). Within the 10% of the requirements, with little room.

## Not verified

- Anything on cgroup v2, on a disk where `fsync` costs what it should, or on the local machine.
- The hour with uniform access, and more than one hour.
- Power failure.
- The fuzz target of the new table format: updated and type checked, not run.
- M3 and M4: stage 5.
