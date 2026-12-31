# Benchmark summary

Machine: **cloud** (provisional). 1,000,000 keys of 16 bytes with 512-byte values, 64 connections, fsync `always`, target rate 20,000/s, memory limit 256M (Redis: 16G).

Median of the valid runs, with minimum and maximum. A run with errors or thermal throttling is left out. Versions are in `env.json`, the settings in `settings.json` and the configuration of each server under `conf/`.

Block cache at 256M: estrato has 64 MiB and holds about 6 MiB of index and filter outside it. Kvrocks and Pebble keep those inside the cache and get 70 MiB.

## Targets (estrato)

| Target | Needs | Measured | Result |
| --- | --- | --- | --- |
| M1 | 5 GB in 256 MiB for an hour, no OOM and no error | 0.5 GB, 256M, 0 min of soak | not measured |
| M2 | anon up to 230 MiB, growth up to 5% from minute 15 to 60 | no soak | not measured |
| M3 | less CPU per operation than Pebble, same rate and limit | no run where estrato and pebble both held the rate | not measured |
| M5 | p99 with compaction up to 3x the p99 without | no soak | not measured |
| M6 | 64 connections at least 5x one connection | 19.8x | pass |

M5 compares the median of the p99 of each second of the soak, split by whether estrato's compaction thread worked during it.

## Ingest

| Database | Runs | ops/s | CPU µs/op | p99 µs | Bytes written per byte | Bytes on disk per byte | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| estrato | 3/3 | 82,857 (82,270 to 85,645) | 12.34 (11.47 to 12.57) | 2,809 (2,727 to 2,957) | 4.13 (4.13 to 4.13) | 1.02 (1.02 to 1.57) | 48 (47 to 49) | 209 (204 to 210) |  |
| pebble | 3/3 | 89,817 (84,330 to 93,634) | 13.57 (13.06 to 14.28) | 3,295 (3,141 to 3,463) | 3.28 (3.28 to 3.28) | 1.21 (1.21 to 1.21) | 76 (75 to 76) | 176 (175 to 177) |  |

## Group commit (M6, target: at least 5x)

| Database | 1 connection ops/s | 64 connections ops/s | Ratio |
| --- | --- | --- | --- |
| estrato | 4,174 (3,939 to 4,305) | 82,857 (82,270 to 85,645) | 19.8x |
| pebble | 5,188 (5,134 to 5,293) | 89,817 (84,330 to 93,634) | 17.3x |

## Maximum throughput

| Scenario | Database | Runs | ops/s | ops/s per core | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| absent-uniform-max | estrato | 1/1 | 340,318 | 170,159 | 5.53 | 157 | 296 | 480 | 3,967 | 85 | 166 |  |
| absent-uniform-max | pebble | 1/1 | 32,807 | 16,404 | 24.59 | 1,685 | 5,511 | 6,619 | 11,759 | 89 | 167 |  |

## Cross-check with memtier_benchmark (reads of absent keys, closed loop)

| Database | loadgen ops/s | memtier ops/s | Difference |
| --- | --- | --- | --- |
| estrato | 340,318 | 314,608 (301,974 to 315,305) | +8.2% |
| pebble | 32,807 | 33,964 (33,817 to 33,983) | -3.4% |

![Ingest throughput, ops/s](ingest.svg)
![Bytes written per byte of key and value](write-amplification.svg)
![Maximum throughput, ops/s](throughput.svg)
