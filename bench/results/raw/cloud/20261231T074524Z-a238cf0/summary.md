# Benchmark summary

Machine: **cloud** (provisional). 2,000,000 keys of 16 bytes with 512-byte values, 64 connections, fsync `always`, target rate 10,000/s, memory limit 256M (Redis: 16G).

Median of the valid runs, with minimum and maximum. A run with errors or thermal throttling is left out. Versions are in `env.json`, the settings in `settings.json` and the configuration of each server under `conf/`.

## Targets (estrato)

| Target | Needs | Measured | Result |
| --- | --- | --- | --- |
| M1 | 5 GB in 256 MiB for an hour, no OOM and no error | 1.1 GB, 256M, 3 min of soak | not measured |
| M2 | anon up to 230 MiB, growth up to 5% from minute 15 to 60 | peak 101 MiB, under an hour | not measured |
| M5 | p99 with compaction up to 3x the p99 without | 5.1x: 10,559 µs over 27 s, 2,079 µs over 153 s | fail |
| M6 | 64 connections at least 5x one connection | 19.8x | pass |

M5 compares the median of the p99 of each second of the soak, split by whether estrato's compaction thread worked during it.

## Ingest

| Database | Runs | ops/s | CPU µs/op | p99 µs | Bytes written per byte | Bytes on disk per byte | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| estrato | 3/3 | 77,797 (75,504 to 78,624) | 13.94 (13.91 to 14.24) | 3,285 (3,243 to 3,377) | 4.99 (4.26 to 5.00) | 1.02 (1.02 to 1.02) | 58 (55 to 59) | 208 (207 to 210) |  |

## Group commit (M6, target: at least 5x)

| Database | 1 connection ops/s | 64 connections ops/s | Ratio |
| --- | --- | --- | --- |
| estrato | 3,923 (3,261 to 4,277) | 77,797 (75,504 to 78,624) | 19.8x |

## At the target rate

| Scenario | Database | Runs | ops/s | ops/s per core | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| a-zipfian | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 55.30 (54.97 to 56.29) | 185 (180 to 186) | 1,374 (1,074 to 2,107) | 3,451 (2,837 to 4,819) | 6,043 (4,711 to 7,815) | 63 | 187 (187 to 187) |  |
| a-uniform | estrato | 3/3 | 10,000 (9,998 to 10,000) | 5,000 (4,999 to 5,000) | 74.53 (74.30 to 75.22) | 210 (209 to 225) | 1,652 (1,633 to 2,489) | 5,367 (4,447 to 12,999) | 14,135 (7,955 to 24,319) | 78 (78 to 78) | 173 (173 to 173) |  |
| b-zipfian | estrato | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (4,999 to 5,000) | 44.61 (41.73 to 45.78) | 44 (41 to 46) | 1,009 (759 to 1,519) | 3,073 (2,613 to 15,199) | 10,735 (8,895 to 32,799) | 76 | 176 (176 to 176) |  |
| b-uniform | estrato | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (4,999 to 5,000) | 74.40 (74.28 to 80.51) | 132 (131 to 156) | 1,755 (1,603 to 2,147) | 3,307 (3,071 to 6,103) | 6,775 (6,071 to 16,767) | 77 | 175 (175 to 175) |  |
| c-zipfian | estrato | 3/3 | 10,000 | 5,000 | 32.67 (31.46 to 35.00) | 34 (32 to 35) | 505 (362 to 569) | 2,177 (1,771 to 2,643) | 3,911 (3,593 to 9,671) | 79 | 173 (173 to 173) |  |
| c-uniform | estrato | 3/3 | 10,000 (9,998 to 10,000) | 5,000 (4,999 to 5,000) | 73.84 (69.48 to 74.84) | 127 (122 to 134) | 1,262 (871 to 1,566) | 3,687 (2,427 to 5,415) | 12,655 (8,807 to 13,775) | 79 | 173 (173 to 173) |  |

## Maximum throughput

| Scenario | Database | Runs | ops/s | ops/s per core | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| a-zipfian-max | estrato | 3/3 | 87,646 (85,235 to 93,868) | 43,823 (42,617 to 46,934) | 17.25 (16.36 to 17.48) | 666 (631 to 699) | 2,279 (2,145 to 2,473) | 4,659 (4,479 to 5,643) | 13,087 (9,231 to 104,255) | 64 (64 to 64) | 186 (186 to 187) |  |
| a-uniform-max | estrato | 3/3 | 47,360 (46,099 to 51,378) | 23,680 (23,049 to 25,689) | 35.30 (31.92 to 35.66) | 1,240 (1,129 to 1,257) | 3,667 (3,581 to 3,919) | 6,587 (5,807 to 6,675) | 15,343 (15,231 to 31,391) | 77 (77 to 78) | 174 (174 to 176) |  |
| b-zipfian-max | estrato | 3/3 | 72,795 (66,221 to 73,336) | 36,397 (33,111 to 36,668) | 24.79 (24.20 to 26.20) | 796 (781 to 865) | 2,629 (2,465 to 2,791) | 5,335 (4,923 to 5,527) | 15,039 (14,183 to 18,607) | 77 | 174 (174 to 176) |  |
| b-uniform-max | estrato | 3/3 | 43,651 (41,515 to 44,750) | 21,825 (20,757 to 22,375) | 38.83 (36.22 to 41.39) | 1,375 (1,317 to 1,457) | 3,949 (3,841 to 4,307) | 7,179 (6,987 to 8,399) | 17,039 (17,007 to 21,599) | 79 (78 to 79) | 173 (173 to 175) |  |
| c-zipfian-max | estrato | 3/3 | 86,103 (85,081 to 87,340) | 43,051 (42,541 to 43,670) | 21.98 (21.43 to 22.03) | 697 (679 to 700) | 1,658 (1,635 to 1,764) | 2,867 (2,833 to 3,001) | 9,063 (8,967 to 9,351) | 79 (79 to 79) | 173 (173 to 173) |  |
| c-uniform-max | estrato | 3/3 | 46,620 (44,764 to 47,572) | 23,310 (22,382 to 23,786) | 36.99 (35.47 to 37.35) | 1,306 (1,271 to 1,345) | 4,351 (3,539 to 4,507) | 7,003 (6,455 to 8,407) | 16,831 (11,143 to 17,087) | 79 (79 to 79) | 173 (173 to 173) |  |

## Soak (scenario A at 70% of the maximum)

| Database | Hours | ops/s | p99 µs | anon MiB peak | Growth, minute 15 to 60 | Note |
| --- | --- | --- | --- | --- | --- | --- |
| estrato | 0.05 | 61,352 | 8,327 | 101 | - |  |

![Ingest throughput, ops/s](ingest.svg)
![Bytes written per byte of key and value](write-amplification.svg)
![Maximum throughput, ops/s](throughput.svg)
![CPU per operation at the target rate, µs](cpu.svg)
![p99 latency at the target rate, µs](p99.svg)
![Peak anonymous memory at the target rate, MiB](memory.svg)
![Anonymous memory during the soak](soak-memory.svg)
