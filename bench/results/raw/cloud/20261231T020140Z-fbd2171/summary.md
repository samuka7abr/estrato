# Benchmark summary

Machine: **cloud** (provisional). 2,000,000 keys of 16 bytes with 512-byte values, 64 connections, fsync `always`, target rate 10,000/s, memory limit 256M (Redis: 4G).

Median of the valid runs, with minimum and maximum. A run with errors or thermal throttling is left out. Versions are in `env.json`, the settings in `settings.json` and the configuration of each server under `conf/`.

Block cache at 256M: estrato has 64 MiB and holds about 11 MiB of index and filter outside it. Kvrocks and Pebble keep those inside the cache and get 75 MiB.

## Targets (estrato)

| Target | Needs | Measured | Result |
| --- | --- | --- | --- |
| M1 | 5 GB in 256 MiB for an hour, no OOM and no error | 1.1 GB, 256M, 3 min of soak | not measured |
| M2 | anon up to 230 MiB, growth up to 5% from minute 15 to 60 | peak 169 MiB, under an hour | not measured |
| M3 | less CPU per operation than Pebble, same rate and limit | 0.77x (a-zipfian), 1.18x (a-uniform), 0.85x (b-zipfian), 1.22x (b-uniform), 0.73x (c-zipfian), 1.21x (c-uniform), 0.23x (absent-uniform) | fail |
| M4 | CPU per operation up to 1.5x Kvrocks's, same rate and limit | 0.99x (a-zipfian), 1.29x (a-uniform), 1.30x (b-zipfian), 1.58x (b-uniform), 0.98x (c-zipfian), 1.49x (c-uniform), 0.72x (absent-uniform) | fail |
| M5 | p99 with compaction up to 3x the p99 without | 8.0x: 12,255 µs over 22 s, 1,527 µs over 158 s | fail |
| M6 | 64 connections at least 5x one connection | 21.4x | pass |

M5 compares the median of the p99 of each second of the soak, split by whether estrato's compaction thread worked during it.

## estrato against Redis

Redis, with its AOF, keeps the whole dataset in RAM, under a limit of its own, and estrato keeps it on disk. This says how much RAM the design on disk saves and what it costs in latency. Using less memory than Redis proves nothing about Rust.

Each cell is estrato / Redis (ratio). `-` is not measured, or a server that did not hold the target rate.

| Scenario | anon MiB | CPU µs/op | p99 µs | Maximum ops/s |
| --- | --- | --- | --- | --- |
| a-zipfian | 131 / 1,339 (0.10x) | 54.71 / 30.56 (1.79x) | 1,939 / 711 (2.73x) | 98,026 / 84,781 (1.16x) |
| a-uniform | 158 / 1,339 (0.12x) | 77.76 / 29.99 (2.59x) | 1,319 / 818 (1.61x) | 50,197 / 95,438 (0.53x) |
| b-zipfian | 162 / 1,339 (0.12x) | 45.68 / 16.24 (2.81x) | 689 / 379 (1.82x) | 74,715 / 113,025 (0.66x) |
| b-uniform | 162 / 1,339 (0.12x) | 77.03 / 16.97 (4.54x) | 1,412 / 438 (3.22x) | 38,516 / 106,532 (0.36x) |
| c-zipfian | 171 / 1,339 (0.13x) | 34.39 / 13.65 (2.52x) | 293 / 60 (4.88x) | 87,595 / 223,086 (0.39x) |
| c-uniform | 171 / 1,339 (0.13x) | 72.62 / 12.95 (5.61x) | 1,112 / 54 (20.59x) | 43,300 / 198,156 (0.22x) |
| absent-uniform | 172 / 1,339 (0.13x) | 14.29 / 12.31 (1.16x) | 66 / 60 (1.10x) | 206,526 / 234,851 (0.88x) |

## estrato against Kvrocks

The Redis protocol over RocksDB, a mature engine with the same design, under the same limits. This says how close estrato gets to it. Lower throughput than Kvrocks is expected.

Each cell is estrato / Kvrocks (ratio). `-` is not measured, or a server that did not hold the target rate.

| Scenario | anon MiB | CPU µs/op | p99 µs | Maximum ops/s |
| --- | --- | --- | --- | --- |
| a-zipfian | 131 / 138 (0.95x) | 54.71 / 55.07 (0.99x) | 1,939 / 1,051 (1.84x) | 98,026 / 33,675 (2.91x) |
| a-uniform | 158 / 137 (1.15x) | 77.76 / 60.47 (1.29x) | 1,319 / 1,873 (0.70x) | 50,197 / 28,656 (1.75x) |
| b-zipfian | 162 / 119 (1.36x) | 45.68 / 35.10 (1.30x) | 689 / 289 (2.38x) | 74,715 / 91,127 (0.82x) |
| b-uniform | 162 / 123 (1.32x) | 77.03 / 48.64 (1.58x) | 1,412 / 295 (4.79x) | 38,516 / 50,611 (0.76x) |
| c-zipfian | 171 / 111 (1.54x) | 34.39 / 35.17 (0.98x) | 293 / 231 (1.27x) | 87,595 / 103,826 (0.84x) |
| c-uniform | 171 / 111 (1.54x) | 72.62 / 48.78 (1.49x) | 1,112 / 293 (3.80x) | 43,300 / 58,817 (0.74x) |
| absent-uniform | 172 / 111 (1.55x) | 14.29 / 19.78 (0.72x) | 66 / 103 (0.64x) | 206,526 / 221,854 (0.93x) |

## estrato against Pebble

An LSM tree in Go behind the thin RESP server of this repository, under the same limits. The difference mixes language, algorithm and maturity: the claim is that estrato spends more or less on this load, never that Rust is some times better than Go. Pebble's Get does not use the bloom filters of its last level, so an absent key costs it a block read and the `absent` rows favour estrato.

Each cell is estrato / Pebble (ratio). `-` is not measured, or a server that did not hold the target rate.

| Scenario | anon MiB | CPU µs/op | p99 µs | Maximum ops/s |
| --- | --- | --- | --- | --- |
| a-zipfian | 131 / 106 (1.23x) | 54.71 / 70.62 (0.77x) | 1,939 / 1,025 (1.89x) | 98,026 / 46,687 (2.10x) |
| a-uniform | 158 / 138 (1.14x) | 77.76 / 66.13 (1.18x) | 1,319 / 1,516 (0.87x) | 50,197 / 23,258 (2.16x) |
| b-zipfian | 162 / 160 (1.01x) | 45.68 / 53.92 (0.85x) | 689 / 779 (0.88x) | 74,715 / 45,812 (1.63x) |
| b-uniform | 162 / 176 (0.93x) | 77.03 / 63.05 (1.22x) | 1,412 / 761 (1.86x) | 38,516 / 19,998 (1.93x) |
| c-zipfian | 171 / 178 (0.96x) | 34.39 / 47.25 (0.73x) | 293 / 262 (1.12x) | 87,595 / 43,913 (1.99x) |
| c-uniform | 171 / 182 (0.94x) | 72.62 / 60.18 (1.21x) | 1,112 / 616 (1.81x) | 43,300 / 19,846 (2.18x) |
| absent-uniform | 172 / 191 (0.90x) | 14.29 / 62.07 (0.23x) | 66 / 483 (0.14x) | 206,526 / 20,462 (10.09x) |

## Ingest

| Database | Runs | ops/s | CPU µs/op | p99 µs | Bytes written per byte | Bytes on disk per byte | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| estrato | 3/3 | 83,781 (82,066 to 84,865) | 13.03 (12.94 to 13.14) | 3,035 (2,913 to 3,051) | 4.39 (4.33 to 4.99) | 1.02 (1.02 to 1.02) | 57 (54 to 59) | 206 (202 to 207) |  |
| redis | 3/3 | 83,013 (82,707 to 87,634) | 9.89 (9.22 to 10.37) | 2,173 (2,061 to 2,351) | 2.04 (2.04 to 2.26) | 1.25 (1.23 to 1.48) | 1,358 (1,358 to 1,365) | 580 (534 to 613) |  |
| kvrocks | 3/3 | 17,133 (16,642 to 17,876) | 48.34 (48.26 to 49.54) | 7,499 (7,075 to 7,611) | 6.88 (6.59 to 7.11) | 1.04 (1.04 to 1.04) | 118 (118 to 122) | 178 (176 to 180) |  |
| pebble | 3/3 | 84,713 (82,966 to 87,502) | 14.84 (14.29 to 15.46) | 3,793 (3,561 to 3,895) | 3.29 (3.28 to 3.33) | 1.11 (1.11 to 1.12) | 76 (76 to 76) | 176 (176 to 177) |  |

## Group commit (M6, target: at least 5x)

| Database | 1 connection ops/s | 64 connections ops/s | Ratio |
| --- | --- | --- | --- |
| estrato | 3,908 (3,531 to 4,459) | 83,781 (82,066 to 84,865) | 21.4x |
| redis | 6,898 (6,304 to 7,101) | 83,013 (82,707 to 87,634) | 12.0x |
| kvrocks | 5,345 (5,038 to 5,892) | 17,133 (16,642 to 17,876) | 3.2x |
| pebble | 4,883 (4,796 to 5,242) | 84,713 (82,966 to 87,502) | 17.3x |

## At the target rate

| Scenario | Database | Runs | ops/s | ops/s per core | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| a-zipfian | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 54.71 (53.52 to 54.74) | 178 (176 to 181) | 1,939 (1,251 to 2,345) | 4,543 (2,913 to 5,451) | 8,051 (5,571 to 12,455) | 131 (131 to 131) | 120 (120 to 121) |  |
| a-zipfian | redis | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 30.56 (30.45 to 30.72) | 176 (166 to 178) | 711 (667 to 926) | 2,381 (2,013 to 2,675) | 5,231 (3,155 to 6,431) | 1,339 (1,339 to 1,339) | 225 (185 to 265) |  |
| a-zipfian | kvrocks | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (5,000 to 5,000) | 55.07 (53.05 to 55.89) | 160 (155 to 169) | 1,051 (708 to 1,815) | 12,039 (9,119 to 29,199) | 20,975 (16,719 to 42,015) | 138 (137 to 138) | 125 (124 to 125) |  |
| a-zipfian | pebble | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (5,000 to 5,000) | 70.62 (68.03 to 75.28) | 128 (120 to 132) | 1,025 (938 to 1,498) | 4,307 (3,211 to 7,847) | 10,655 (6,683 to 16,311) | 106 (105 to 107) | 148 (145 to 148) |  |
| a-uniform | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 77.76 (75.86 to 79.12) | 202 (192 to 212) | 1,319 (1,014 to 2,131) | 4,511 (4,215 to 4,523) | 10,047 (8,455 to 19,423) | 158 (156 to 158) | 95 (94 to 97) |  |
| a-uniform | redis | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 29.99 (29.75 to 30.61) | 162 (155 to 170) | 818 (764 to 828) | 5,823 (2,849 to 9,383) | 19,247 (5,999 to 24,367) | 1,339 (1,339 to 1,339) | 1,057 (1,017 to 1,097) |  |
| a-uniform | kvrocks | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 60.47 (59.65 to 67.41) | 168 (163 to 177) | 1,873 (1,168 to 25,839) | 68,223 (18,367 to 71,679) | 94,591 (32,159 to 94,719) | 137 (137 to 137) | 123 (122 to 124) |  |
| a-uniform | pebble | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 66.13 (64.27 to 68.31) | 131 (129 to 136) | 1,516 (1,306 to 2,803) | 5,991 (5,143 to 8,903) | 15,223 (12,151 to 20,079) | 138 (137 to 140) | 114 (114 to 115) |  |
| b-zipfian | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 45.68 (43.20 to 46.22) | 47 (41 to 55) | 689 (621 to 743) | 2,919 (2,599 to 3,181) | 9,567 (5,191 to 10,239) | 162 | 89 (89 to 89) |  |
| b-zipfian | redis | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 16.24 (16.03 to 16.81) | 29 (28 to 29) | 379 (329 to 411) | 1,473 (855 to 1,596) | 3,531 (2,449 to 4,923) | 1,339 (1,339 to 1,339) | 725 (721 to 729) |  |
| b-zipfian | kvrocks | 3/3 | 9,999 (9,998 to 9,999) | 4,999 (4,999 to 5,000) | 35.10 (34.89 to 36.66) | 47 (47 to 51) | 289 (280 to 299) | 7,499 (4,707 to 19,871) | 24,495 (19,791 to 37,151) | 119 (115 to 123) | 126 (122 to 130) |  |
| b-zipfian | pebble | 3/3 | 9,997 (9,996 to 9,999) | 4,998 (4,998 to 4,999) | 53.92 (51.21 to 54.28) | 60 (59 to 67) | 779 (581 to 1,193) | 2,993 (2,971 to 4,251) | 10,511 (9,767 to 16,495) | 160 (155 to 162) | 95 (89 to 97) |  |
| b-uniform | estrato | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (4,999 to 5,000) | 77.03 (74.00 to 77.39) | 131 (126 to 133) | 1,412 (1,183 to 1,700) | 2,865 (2,387 to 2,989) | 5,599 (4,443 to 6,535) | 162 (162 to 162) | 89 (89 to 89) |  |
| b-uniform | redis | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 16.97 (16.45 to 17.19) | 30 (30 to 31) | 438 (437 to 481) | 3,629 (1,928 to 3,777) | 8,183 (4,203 to 9,719) | 1,339 (1,339 to 1,339) | 832 (827 to 836) |  |
| b-uniform | kvrocks | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 48.64 (48.54 to 49.51) | 104 (103 to 104) | 295 (292 to 326) | 3,949 (1,445 to 6,863) | 16,703 (12,679 to 18,479) | 123 (119 to 131) | 120 (116 to 125) |  |
| b-uniform | pebble | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 63.05 (62.58 to 63.73) | 126 (125 to 138) | 761 (494 to 873) | 12,311 (2,225 to 34,175) | 34,559 (4,599 to 58,399) | 176 (174 to 177) | 75 (74 to 77) |  |
| c-zipfian | estrato | 3/3 | 10,000 | 5,000 | 34.39 (33.94 to 35.29) | 31 (31 to 33) | 293 (254 to 303) | 1,408 (746 to 1,783) | 3,985 (3,231 to 5,583) | 171 | 81 |  |
| c-zipfian | redis | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 13.65 (13.20 to 14.55) | 29 | 60 (48 to 65) | 186 (168 to 191) | 2,035 (1,555 to 2,175) | 1,339 (1,339 to 1,339) | 920 |  |
| c-zipfian | kvrocks | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 35.17 (34.66 to 35.36) | 47 (46 to 48) | 231 (229 to 243) | 491 (489 to 627) | 4,055 (2,345 to 4,175) | 111 (111 to 111) | 133 (132 to 133) |  |
| c-zipfian | pebble | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 47.25 (46.94 to 48.96) | 55 (50 to 57) | 262 (258 to 279) | 646 (622 to 770) | 4,719 (4,399 to 6,687) | 178 (178 to 179) | 72 (72 to 72) |  |
| c-uniform | estrato | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (5,000 to 5,000) | 72.62 (72.62 to 74.64) | 121 (121 to 123) | 1,112 (1,010 to 1,167) | 2,395 (2,209 to 2,491) | 6,915 (5,135 to 8,367) | 171 | 80 (80 to 80) |  |
| c-uniform | redis | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 12.95 (12.15 to 14.07) | 26 (25 to 28) | 54 (46 to 70) | 152 (148 to 162) | 2,065 (415 to 2,459) | 1,339 (1,339 to 1,339) | 920 |  |
| c-uniform | kvrocks | 3/3 | 10,000 (9,999 to 10,000) | 5,000 (4,999 to 5,000) | 48.78 (45.93 to 48.79) | 105 (101 to 106) | 293 (258 to 295) | 675 (543 to 717) | 3,107 (2,573 to 4,999) | 111 (111 to 111) | 132 (132 to 133) |  |
| c-uniform | pebble | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 60.18 (59.75 to 63.18) | 122 (119 to 138) | 616 (524 to 691) | 2,533 (2,335 to 6,351) | 10,615 (5,175 to 21,023) | 182 (180 to 183) | 70 (69 to 70) |  |
| absent-uniform | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 14.29 (12.86 to 15.13) | 31 (28 to 31) | 66 (44 to 68) | 137 (103 to 149) | 1,280 (1,175 to 3,811) | 172 | 79 (79 to 79) |  |
| absent-uniform | redis | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 12.31 (12.16 to 12.91) | 28 (27 to 28) | 60 (57 to 64) | 178 (168 to 202) | 1,522 (1,103 to 2,025) | 1,339 (1,339 to 1,339) | 920 |  |
| absent-uniform | kvrocks | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 19.78 (19.34 to 20.13) | 31 (31 to 32) | 103 (88 to 120) | 199 (160 to 216) | 3,265 (3,025 to 4,595) | 111 (111 to 111) | 132 (130 to 132) |  |
| absent-uniform | pebble | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 62.07 (61.86 to 62.52) | 129 (122 to 132) | 483 (479 to 680) | 1,914 (1,783 to 3,747) | 4,767 (4,743 to 10,215) | 191 (191 to 192) | 59 (59 to 59) |  |
| absent-nobloom | estrato | 3/3 | 10,000 (10,000 to 10,000) | 5,000 (5,000 to 5,000) | 68.14 (68.01 to 70.94) | 118 (115 to 118) | 702 (566 to 1,018) | 2,089 (2,015 to 2,211) | 3,749 (3,465 to 5,163) | 124 (122 to 125) | 129 (128 to 131) |  |

## Maximum throughput

| Scenario | Database | Runs | ops/s | ops/s per core | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | file MiB | Note |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| a-zipfian-max | estrato | 3/3 | 98,026 (84,800 to 98,948) | 49,013 (42,400 to 49,474) | 15.53 (15.03 to 17.40) | 608 (601 to 704) | 1,975 (1,916 to 2,333) | 4,687 (4,447 to 5,307) | 14,327 (10,231 to 23,055) | 145 (142 to 145) | 109 (106 to 120) |  |
| a-zipfian-max | redis | 3/3 | 84,781 (83,292 to 85,263) | 42,391 (41,646 to 42,632) | 7.16 (7.12 to 7.36) | 673 (624 to 688) | 1,497 (1,453 to 1,562) | 2,685 (2,505 to 2,689) | 5,623 (4,787 to 8,535) | 1,339 (1,339 to 1,339) | 711 (490 to 937) |  |
| a-zipfian-max | kvrocks | 3/3 | 33,675 (33,598 to 34,062) | 16,837 (16,799 to 17,031) | 35.93 (35.68 to 36.47) | 1,732 (1,644 to 1,780) | 5,171 (4,823 to 5,415) | 17,615 (17,311 to 17,679) | 54,463 (46,463 to 56,255) | 153 (149 to 158) | 110 (103 to 124) |  |
| a-zipfian-max | pebble | 3/3 | 46,687 (43,869 to 48,347) | 23,344 (21,934 to 24,174) | 21.07 (20.19 to 22.69) | 1,158 (1,122 to 1,232) | 4,499 (4,379 to 4,847) | 9,695 (8,943 to 9,727) | 35,103 (31,951 to 42,335) | 130 (122 to 135) | 128 (120 to 143) |  |
| a-uniform-max | estrato | 3/3 | 50,197 (49,543 to 52,082) | 25,098 (24,771 to 26,041) | 33.94 (32.62 to 34.21) | 1,159 (1,118 to 1,169) | 3,581 (3,309 to 3,681) | 6,439 (5,823 to 6,467) | 12,967 (11,351 to 19,535) | 162 (162 to 162) | 90 (90 to 93) |  |
| a-uniform-max | redis | 3/3 | 95,438 (85,826 to 97,921) | 47,719 (42,913 to 48,960) | 6.51 (6.46 to 13.26) | 547 (533 to 551) | 1,206 (1,188 to 3,143) | 2,034 (2,001 to 9,511) | 23,135 (3,907 to 311,295) | 1,339 (1,339 to 1,961) | 713 (460 to 1,119) |  |
| a-uniform-max | kvrocks | 3/3 | 28,656 (28,615 to 30,139) | 14,328 (14,308 to 15,070) | 44.87 (42.68 to 45.18) | 2,057 (1,989 to 2,063) | 6,603 (4,595 to 8,123) | 17,791 (15,311 to 19,711) | 67,967 (63,903 to 104,383) | 149 (145 to 149) | 112 (111 to 117) |  |
| a-uniform-max | pebble | 3/3 | 23,258 (22,869 to 23,670) | 11,629 (11,434 to 11,835) | 35.82 (35.06 to 37.41) | 2,429 (2,367 to 2,483) | 8,375 (8,231 to 8,431) | 16,895 (12,439 to 16,927) | 37,279 (30,015 to 39,935) | 153 (150 to 154) | 101 (98 to 110) |  |
| b-zipfian-max | estrato | 3/3 | 74,715 (67,536 to 74,848) | 37,357 (33,768 to 37,424) | 24.57 (24.49 to 27.45) | 785 (784 to 885) | 2,273 (2,175 to 2,275) | 4,487 (4,323 to 4,715) | 10,943 (10,719 to 12,847) | 162 (162 to 162) | 89 (89 to 89) |  |
| b-zipfian-max | redis | 3/3 | 113,025 (106,380 to 120,442) | 56,513 (53,190 to 60,221) | 6.17 (5.76 to 6.67) | 505 (463 to 538) | 1,160 (1,063 to 1,301) | 2,103 (2,057 to 2,115) | 6,551 (6,331 to 15,135) | 1,339 (1,339 to 1,339) | 791 (761 to 819) |  |
| b-zipfian-max | kvrocks | 3/3 | 91,127 (84,143 to 95,800) | 45,563 (42,072 to 47,900) | 20.17 (19.36 to 21.38) | 507 (490 to 537) | 2,991 (2,809 to 3,603) | 4,847 (4,255 to 7,567) | 21,439 (14,863 to 33,503) | 135 (131 to 139) | 120 (118 to 124) |  |
| b-zipfian-max | pebble | 3/3 | 45,812 (43,920 to 45,878) | 22,906 (21,960 to 22,939) | 21.25 (21.09 to 21.48) | 1,203 (1,194 to 1,251) | 4,091 (4,003 to 4,219) | 5,355 (4,923 to 5,579) | 9,815 (7,207 to 35,935) | 169 (164 to 173) | 86 (80 to 88) |  |
| b-uniform-max | estrato | 3/3 | 38,516 (36,919 to 39,933) | 19,258 (18,460 to 19,967) | 46.00 (43.16 to 48.37) | 1,578 (1,494 to 1,649) | 4,415 (4,263 to 4,419) | 7,327 (7,143 to 7,407) | 13,063 (12,559 to 13,895) | 169 (166 to 171) | 85 (82 to 89) |  |
| b-uniform-max | redis | 3/3 | 106,532 (105,105 to 107,714) | 53,266 (52,552 to 53,857) | 6.55 (6.53 to 6.64) | 532 (523 to 533) | 1,234 (1,196 to 1,271) | 2,271 (2,177 to 2,363) | 6,815 (4,363 to 12,791) | 1,339 (1,339 to 1,339) | 892 (864 to 920) |  |
| b-uniform-max | kvrocks | 3/3 | 50,611 (48,623 to 50,692) | 25,306 (24,312 to 25,346) | 34.52 (33.94 to 36.32) | 1,149 (1,116 to 1,157) | 3,249 (3,193 to 4,039) | 6,635 (5,287 to 8,207) | 17,647 (9,815 to 41,631) | 134 (127 to 134) | 125 (125 to 127) |  |
| b-uniform-max | pebble | 3/3 | 19,998 (19,578 to 20,155) | 9,999 (9,789 to 10,077) | 40.59 (39.77 to 42.82) | 2,733 (2,717 to 2,793) | 9,503 (9,047 to 9,511) | 13,375 (11,503 to 14,775) | 23,119 (20,559 to 37,439) | 180 (179 to 180) | 72 (71 to 74) |  |
| c-zipfian-max | estrato | 3/3 | 87,595 (82,272 to 88,342) | 43,797 (41,136 to 44,171) | 21.60 (21.40 to 23.18) | 686 (683 to 733) | 1,609 (1,546 to 1,689) | 2,629 (2,593 to 2,731) | 8,799 (7,247 to 9,023) | 171 (171 to 171) | 81 (80 to 81) |  |
| c-zipfian-max | redis | 3/3 | 223,086 (203,442 to 234,265) | 111,543 (101,721 to 117,132) | 4.48 (4.27 to 4.90) | 244 (230 to 267) | 496 (486 to 543) | 700 (664 to 732) | 2,079 (1,796 to 3,797) | 1,339 (1,339 to 1,339) | 920 |  |
| c-zipfian-max | kvrocks | 3/3 | 103,826 (103,578 to 107,384) | 51,913 (51,789 to 53,692) | 18.90 (18.20 to 18.91) | 563 (548 to 579) | 1,538 (1,535 to 1,660) | 2,279 (1,975 to 2,319) | 4,419 (3,477 to 6,663) | 111 (111 to 111) | 132 (132 to 132) |  |
| c-zipfian-max | pebble | 3/3 | 43,913 (40,403 to 44,522) | 21,956 (20,202 to 22,261) | 23.30 (22.91 to 24.72) | 1,258 (1,234 to 1,359) | 4,163 (4,159 to 4,595) | 5,299 (5,147 to 5,911) | 11,135 (10,391 to 11,271) | 181 (179 to 182) | 71 (69 to 72) |  |
| c-uniform-max | estrato | 3/3 | 43,300 (41,821 to 43,870) | 21,650 (20,911 to 21,935) | 42.55 (41.06 to 43.65) | 1,435 (1,393 to 1,475) | 3,437 (3,179 to 3,545) | 6,243 (5,791 to 6,275) | 10,319 (9,799 to 11,487) | 172 (172 to 172) | 81 (80 to 81) |  |
| c-uniform-max | redis | 3/3 | 198,156 (182,846 to 217,030) | 99,078 (91,423 to 108,515) | 5.04 (4.61 to 5.47) | 271 (244 to 287) | 563 (485 to 810) | 808 (624 to 1,250) | 2,973 (2,013 to 7,483) | 1,339 (1,339 to 1,339) | 920 |  |
| c-uniform-max | kvrocks | 3/3 | 58,817 (57,690 to 59,585) | 29,409 (28,845 to 29,792) | 29.82 (29.80 to 30.18) | 1,064 (1,035 to 1,078) | 2,295 (2,193 to 2,389) | 3,001 (2,859 to 3,613) | 4,831 (4,623 to 7,183) | 111 (111 to 113) | 132 (132 to 133) |  |
| c-uniform-max | pebble | 3/3 | 19,846 (19,736 to 20,547) | 9,923 (9,868 to 10,273) | 42.36 (40.64 to 42.39) | 2,755 (2,667 to 2,771) | 9,311 (8,927 to 9,487) | 13,167 (12,167 to 13,743) | 25,247 (23,135 to 40,223) | 191 (190 to 193) | 61 (60 to 67) |  |
| absent-uniform-max | estrato | 3/3 | 206,526 (202,745 to 206,621) | 103,263 (101,373 to 103,310) | 9.38 (9.37 to 9.53) | 281 (281 to 290) | 601 (601 to 605) | 936 (908 to 954) | 4,535 (3,731 to 5,703) | 172 (172 to 172) | 80 (80 to 80) |  |
| absent-uniform-max | redis | 3/3 | 234,851 (222,778 to 243,627) | 117,425 (111,389 to 121,814) | 4.26 (4.10 to 4.48) | 238 (222 to 239) | 493 (442 to 529) | 548 (510 to 780) | 1,941 (1,120 to 2,207) | 1,339 (1,339 to 1,339) | 920 |  |
| absent-uniform-max | kvrocks | 3/3 | 221,854 (202,915 to 225,301) | 110,927 (101,457 to 112,650) | 8.99 (8.85 to 9.78) | 57 (55 to 61) | 7,491 (5,355 to 8,223) | 14,711 (12,095 to 16,167) | 25,199 (24,143 to 28,095) | 111 (111 to 111) | 132 (132 to 132) |  |
| absent-uniform-max | pebble | 3/3 | 20,462 (19,789 to 20,662) | 10,231 (9,894 to 10,331) | 40.35 (39.64 to 40.61) | 2,663 (2,635 to 2,751) | 9,519 (8,935 to 9,583) | 13,759 (12,207 to 14,919) | 27,231 (27,231 to 29,087) | 192 (192 to 194) | 59 (57 to 59) |  |
| absent-nobloom-max | estrato | 3/3 | 51,481 (49,745 to 51,489) | 25,740 (24,873 to 25,744) | 34.40 (34.34 to 35.73) | 1,142 (1,130 to 1,193) | 3,481 (3,379 to 3,527) | 6,027 (6,019 to 6,055) | 13,567 (10,799 to 14,935) | 135 (133 to 135) | 120 (118 to 127) |  |

## Memory ladder (scenario B, maximum ops/s)

| Database | 128M | 256M | 512M | 1G |
| --- | --- | --- | --- | --- |
| estrato | 73,131 (71,667 to 74,088) | 78,213 (74,074 to 79,353) | 97,557 (97,262 to 97,586) | 113,921 (113,883 to 114,440) |
| kvrocks | 83,358 (81,727 to 84,611) | 91,965 (87,709 to 93,321) | 93,825 (87,497 to 97,093) | 103,844 (103,213 to 107,506) |
| pebble | 35,568 (34,871 to 43,545) | 45,060 (43,156 to 50,219) | 55,093 (52,890 to 56,246) | 63,310 (62,758 to 75,928) |

## Ramp (scenario B)

| Database | Highest rate held with p99 up to 10 ms | Rate where the ramp ended | Note |
| --- | --- | --- | --- |
| estrato | 74,712 | 130,746 |  |
| redis | 339,072 | 339,072 |  |
| kvrocks | 45,562 | 91,124 |  |
| pebble | 34,356 | 45,808 |  |

## Soak (scenario A at 70% of the maximum)

| Database | Hours | ops/s | p99 µs | anon MiB peak | Growth, minute 15 to 60 | Note |
| --- | --- | --- | --- | --- | --- | --- |
| estrato | 0.05 | 68,618 | 9,151 | 169 | - |  |
| redis | 0.05 | 59,347 | 26,623 | 1,670 | - |  |
| kvrocks | 0.05 | 23,572 | 534,527 | 152 | - |  |

## Cross-check with memtier_benchmark (reads of absent keys, closed loop)

| Database | loadgen ops/s | memtier ops/s | Difference |
| --- | --- | --- | --- |
| estrato | 206,526 (202,745 to 206,621) | 294,079 (293,637 to 312,605) | -29.8% (over the 10% allowed) |
| redis | 234,851 (222,778 to 243,627) | 226,304 (204,887 to 228,587) | +3.8% |
| kvrocks | 221,854 (202,915 to 225,301) | 166,478 (162,576 to 170,668) | +33.3% (over the 10% allowed) |
| pebble | 20,462 (19,789 to 20,662) | 128,845 (127,249 to 131,096) | -84.1% (over the 10% allowed) |

![Ingest throughput, ops/s](ingest.svg)
![Bytes written per byte of key and value](write-amplification.svg)
![Maximum throughput, ops/s](throughput.svg)
![CPU per operation at the target rate, µs](cpu.svg)
![p99 latency at the target rate, µs](p99.svg)
![Peak anonymous memory at the target rate, MiB](memory.svg)
![Throughput under a memory limit, scenario B](memory-ladder.svg)
![p99 latency as the offered rate grows, scenario B](ramp.svg)
![Anonymous memory during the soak](soak-memory.svg)
