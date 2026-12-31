# Benchmark summary

Machine: **cloud** (provisional). 2,000,000 keys of 16 bytes with 512-byte values, 64 connections, fsync `always`, target rate 10,000/s, memory limit 256M (Redis: 16G).

Median of the valid runs, with minimum and maximum. A run with errors or thermal throttling is left out. Versions are in `env.json`, the settings in `settings.json` and the configuration of each server under `conf/`.

## Targets (estrato)

| Target | Needs | Measured | Result |
| --- | --- | --- | --- |
| M1 | 5 GB in 256 MiB for an hour, no OOM and no error | 1.1 GB, 256M, 3 min of soak | not measured |
| M2 | anon up to 230 MiB, growth up to 5% from minute 15 to 60 | peak 170 MiB, under an hour | not measured |
| M5 | p99 with compaction up to 3x the p99 without | 5.2x: 10,623 µs over 21 s, 2,047 µs over 159 s | fail |
| M6 | 64 connections at least 5x one connection | 21.6x | pass |

M5 compares the median of the p99 of each second of the soak, split by whether estrato's compaction thread worked during it.

## Ingest

| Database | Runs | ops/s | CPU µs/op | p99 µs | Bytes written per byte | Bytes on disk per byte | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| estrato | 3/3 | 77,685 (72,257 to 78,275) | 14.78 (14.59 to 14.91) | 3,129 (3,125 to 3,529) | 4.27 (4.27 to 4.86) | 1.02 (1.02 to 1.65) | 55 (54 to 56) | 209 (209 to 210) |  |

## Group commit (M6, target: at least 5x)

| Database | 1 connection ops/s | 64 connections ops/s | Ratio |
| --- | --- | --- | --- |
| estrato | 3,590 (2,943 to 4,194) | 77,685 (72,257 to 78,275) | 21.6x |

## At the target rate

| Scenario | Database | Runs | ops/s | ops/s per core | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| a-zipfian | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 58.67 (58.43 to 60.31) | 192 (192 to 199) | 2,167 (1,883 to 2,467) | 4,659 (4,343 to 5,039) | 7,739 (7,411 to 9,143) | 129 (129 to 129) | 122 (122 to 122) |  |
| a-uniform | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 76.05 (74.75 to 77.05) | 200 (199 to 202) | 1,576 (1,315 to 2,105) | 4,815 (4,519 to 10,599) | 8,703 (7,703 to 23,695) | 157 (156 to 157) | 95 (95 to 97) |  |
| b-zipfian | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 43.53 (42.55 to 44.20) | 40 (40 to 42) | 627 (509 to 697) | 2,599 (2,401 to 3,621) | 13,743 (5,243 to 15,711) | 162 (162 to 162) | 90 (89 to 90) |  |
| b-uniform | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 84.54 (83.25 to 84.57) | 148 (145 to 152) | 1,218 (574 to 1,498) | 2,835 (2,227 to 2,959) | 7,183 (5,811 to 9,831) | 162 (162 to 162) | 90 (90 to 90) |  |
| c-zipfian | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 35.68 (34.99 to 35.98) | 34 (33 to 34) | 283 (274 to 390) | 1,298 (1,187 to 15,679) | 3,751 (3,377 to 41,247) | 170 | 81 (81 to 81) |  |
| c-uniform | estrato | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (4,999 to 5,000) | 79.93 (79.80 to 81.46) | 140 (135 to 142) | 1,064 (973 to 1,305) | 3,099 (2,533 to 5,515) | 12,463 (5,823 to 19,695) | 170 | 81 (81 to 81) |  |

## Maximum throughput

| Scenario | Database | Runs | ops/s | ops/s per core | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| a-zipfian-max | estrato | 3/3 | 85,219 (81,265 to 91,740) | 42,609 (40,632 to 45,870) | 18.28 (16.70 to 19.35) | 699 (646 to 726) | 2,207 (2,165 to 2,335) | 4,855 (3,845 to 5,051) | 11,063 (10,903 to 18,463) | 145 (136 to 145) | 115 (107 to 121) |  |
| a-uniform-max | estrato | 3/3 | 48,406 (44,657 to 48,557) | 24,203 (22,328 to 24,279) | 35.04 (34.69 to 35.39) | 1,202 (1,192 to 1,246) | 3,785 (3,591 to 4,067) | 6,075 (5,275 to 7,255) | 9,447 (8,423 to 109,183) | 161 (161 to 162) | 91 (90 to 95) |  |
| b-zipfian-max | estrato | 3/3 | 72,827 (72,483 to 76,004) | 36,413 (36,242 to 38,002) | 24.26 (23.69 to 24.69) | 800 (770 to 802) | 2,313 (2,113 to 2,413) | 4,719 (4,651 to 4,975) | 12,599 (11,935 to 13,279) | 162 (162 to 162) | 90 (90 to 90) |  |
| b-uniform-max | estrato | 3/3 | 37,407 (32,977 to 37,859) | 18,703 (16,489 to 18,929) | 47.29 (47.17 to 53.91) | 1,620 (1,607 to 1,854) | 4,391 (4,147 to 4,795) | 7,175 (7,131 to 7,443) | 12,751 (12,527 to 17,215) | 169 (166 to 170) | 86 (83 to 90) |  |
| c-zipfian-max | estrato | 3/3 | 85,406 (83,969 to 86,009) | 42,703 (41,985 to 43,005) | 22.11 (21.87 to 22.31) | 706 (697 to 712) | 1,623 (1,587 to 1,677) | 2,715 (2,497 to 3,193) | 9,007 (8,855 to 9,247) | 170 | 81 (81 to 81) |  |
| c-uniform-max | estrato | 3/3 | 38,669 (38,425 to 39,105) | 19,334 (19,213 to 19,553) | 45.59 (45.28 to 45.93) | 1,576 (1,563 to 1,590) | 4,435 (4,387 to 4,455) | 7,427 (7,099 to 7,527) | 12,143 (11,095 to 12,951) | 171 (171 to 171) | 81 (81 to 81) |  |

## Soak (scenario A at 70% of the maximum)

| Database | Hours | ops/s | p99 µs | anon MiB peak | Growth, minute 15 to 60 | Note |
| --- | --- | --- | --- | --- | --- | --- |
| estrato | 0.05 | 59,653 | 10,399 | 170 | - |  |

![Ingest throughput, ops/s](ingest.svg)
![Bytes written per byte of key and value](write-amplification.svg)
![Maximum throughput, ops/s](throughput.svg)
![CPU per operation at the target rate, µs](cpu.svg)
![p99 latency at the target rate, µs](p99.svg)
![Peak anonymous memory at the target rate, MiB](memory.svg)
![Anonymous memory during the soak](soak-memory.svg)
