# Stage 2: server and load (cloud, provisional)

RESP server, group commit, load generator and metrics, measured on commit `a4ef626`: the last state where all data lives in the memtable, before SSTables. The dataset fits in RAM.

## Before and after

Before this stage there was no server to load, so there is no earlier number to compare with. These are the baseline for the stages that follow.

## Setup

- Cloud VM, 4 shared vCPU Intel Xeon 2.30 GHz, 16 GiB, Linux 6.18, ext4 mounted `nobarrier` (`fsync` is not representative).
- Server on 2 cores, load generator on the other 2.
- No cgroup on this VM: no memory limit, and CPU and memory come from `/proc`.
- 1,000,000 keys of 16 bytes, 512-byte values, 64 connections, `fsync = "always"`, fixed rate of 20,000 ops/s; `-max` rows are closed loop.
- 300 s warm-up, 5 runs of 60 s (30 s for `-max`). Ingest and M6 are a single run each.

## Results

Median, with minimum and maximum.

| Run | Runs | ops/s | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| load-1-connection | 1/1 | 3,581 | 120.00 | 237 | 690 | 1,986 | 3,365 | 4 |  |
| load | 1/1 | 86,166 | 10.74 | 642 | 2,203 | 5,155 | 10,103 | 630 |  |
| a-zipfian | 5/5 | 20,000 (20,000 to 20,000) | 29.18 (27.18 to 29.50) | 164 (157 to 179) | 1,966 (989 to 29,103) | 44,223 (14,183 to 336,895) | 81,471 (36,639 to 408,319) | 639 (638 to 639) |  |
| a-zipfian-max | 5/5 | 160,528 (157,915 to 163,475) | 8.44 (8.27 to 8.67) | 395 (386 to 397) | 1,067 (1,001 to 1,129) | 2,603 (2,239 to 2,835) | 27,663 (7,519 to 49,215) | 639 |  |
| a-uniform | 5/5 | 20,000 (19,996 to 20,000) | 29.75 (29.26 to 30.61) | 178 (173 to 188) | 4,187 (2,441 to 20,431) | 31,199 (12,311 to 37,183) | 51,839 (43,999 to 54,943) | 648 (648 to 648) |  |
| a-uniform-max | 5/5 | 128,574 (125,850 to 132,467) | 10.08 (9.83 to 10.41) | 491 (486 to 506) | 1,464 (1,399 to 1,486) | 3,583 (2,973 to 4,147) | 40,735 (31,023 to 55,135) | 648 (648 to 648) |  |
| b-zipfian | 5/5 | 20,000 (20,000 to 20,000) | 16.15 (15.16 to 16.51) | 25 (23 to 26) | 400 (384 to 407) | 2,543 (1,525 to 2,839) | 49,343 (23,071 to 74,175) | 653 (653 to 653) |  |
| b-zipfian-max | 5/5 | 218,550 (209,511 to 233,114) | 8.64 (8.13 to 8.98) | 225 (210 to 232) | 1,327 (1,236 to 1,413) | 2,491 (2,287 to 2,827) | 22,351 (8,815 to 50,687) | 653 |  |
| b-uniform | 5/5 | 20,000 (20,000 to 20,000) | 15.12 (14.49 to 15.64) | 23 (22 to 24) | 362 (344 to 388) | 1,516 (739 to 16,199) | 15,671 (10,447 to 40,319) | 661 (661 to 661) |  |
| b-uniform-max | 5/5 | 220,760 (218,009 to 238,225) | 8.44 (7.95 to 8.73) | 223 (213 to 232) | 1,250 (1,120 to 1,285) | 2,223 (1,955 to 2,563) | 33,567 (7,699 to 46,847) | 661 (661 to 661) |  |
| c-zipfian | 5/5 | 20,000 (20,000 to 20,000) | 10.35 (9.88 to 10.68) | 23 (22 to 24) | 48 (41 to 57) | 174 (127 to 188) | 1,941 (1,344 to 5,391) | 661 (661 to 661) |  |
| c-zipfian-max | 5/5 | 310,232 (303,605 to 317,378) | 6.16 (6.03 to 6.30) | 187 (183 to 193) | 315 (301 to 329) | 400 (366 to 413) | 2,889 (2,355 to 4,359) | 661 (661 to 661) |  |
| c-uniform | 5/5 | 20,000 (20,000 to 20,000) | 10.12 (9.85 to 10.65) | 22 | 42 (36 to 50) | 66 (51 to 121) | 1,366 (1,006 to 2,959) | 662 (662 to 662) |  |
| c-uniform-max | 5/5 | 309,097 (300,805 to 322,075) | 6.22 (5.96 to 6.38) | 192 (184 to 197) | 309 (293 to 323) | 358 (331 to 372) | 2,443 (2,075 to 4,359) | 662 (662 to 662) |  |

- Ingest wrote 1.26 bytes to disk per byte of key and value.
- Data directory after the ingest: 1.01 bytes per live byte.
- M6: 64 connections write 24.1x as fast as one (target: at least 5x).

Raw runs: [`raw/cloud/20261230T161222Z-a4ef626`](raw/cloud/20261230T161222Z-a4ef626/).

## M6: group commit

64 connections write 24.1x as fast as one (86,166 against 3,581 ops/s). Target: at least 5x. One run each; to be measured again on the local machine, where `fsync` reaches the disk.

## Cross-check

`memtier_benchmark` is not in the system's package registry here, so the check the requirements ask for was not done. As a sanity check only, `redis-benchmark` (same 2 cores, random keys, median of three):

| 64 connections | `loadgen` ops/s | `redis-benchmark` ops/s | Difference |
| --- | --- | --- | --- |
| SET | 115,681 | 99,960 | +16% |
| GET | 300,811 | 266,667 | +13% |

The two tools draw keys differently, so this does not count as agreement within 10%.

## Open

- Scenario A at the fixed rate has a long tail: the median p99.9 is 44 ms (zipfian) and 31 ms (uniform), and one run reached 337 ms. The same mix in closed loop stays under 4 ms at p99.9. The cause has not been profiled; it needs measuring again on current main, where the write path now flushes to SSTables.
- No run had errors.
