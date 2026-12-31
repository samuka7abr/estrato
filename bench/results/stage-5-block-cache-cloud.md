# Block cache on and off (cloud, provisional)

Does the 64 MiB block cache cost more CPU than it saves on reads that miss it? [Stage 5](stage-5-cloud.md) left estrato above Pebble in CPU per operation with uniform access, and [the read path](stage-4-read-path-cloud.md) had already measured a cache of 0 as fast or faster.

**It does, by a little, and the p99 pays for it. The default stays at 64 MiB.**

## The run

Commit `a238cf0`, 4 shared vCPU cloud VM, cgroup v1, 256 MiB, 2,000,000 keys, 10,000 ops/s for the fixed rate, 3 runs of 15 s, one VM for all of it. The cache was set to 0 by changing `block_cache_mb` in `scripts/benchlib/databases.py` for one run; `conf/` in each run has the value used. Kvrocks and Pebble kept their cache.

Runs: [cache 64](raw/cloud/20261231T073137Z-a238cf0/summary.md), [cache 0](raw/cloud/20261231T074524Z-a238cf0/summary.md) (the note on the block cache at the top of that file is wrong, it is computed and not read from `conf/`), [Kvrocks and Pebble](raw/cloud/20261231T075908Z-a238cf0/summary.md).

## Cache 64 MiB against 0

| Scenario | CPU µs/op | p99 µs | Maximum ops/s | CPU against Pebble | CPU against Kvrocks |
| --- | --- | --- | --- | --- | --- |
| A zipfian | 58.7 → 55.3 | 2,167 → 1,374 | 85k → 88k | 0.79x → 0.75x | 0.90x → 0.85x |
| A uniform | 76.1 → 74.5 | 1,576 → 1,652 | 48k → 47k | 0.99x → 0.97x | 1.10x → 1.08x |
| B zipfian | 43.5 → 44.6 | 627 → **1,009** | 73k → 73k | 0.74x → 0.76x | 1.06x → 1.08x |
| B uniform | 84.5 → 74.4 | 1,218 → **1,755** | 37k → 44k | 1.18x → 1.03x | 1.37x → 1.21x |
| C zipfian | 35.7 → 32.7 | 283 → **505** | 85k → 86k | 0.62x → 0.56x | 0.87x → 0.80x |
| C uniform | 79.9 → 73.8 | 1,064 → 1,262 | 39k → 47k | 1.22x → 1.13x | 1.38x → 1.27x |

- **For:** 8% to 12% less CPU on uniform reads, 17% to 21% more maximum throughput there, and about 70 MiB less anonymous memory (peak 170 → 101 MiB).
- **Against:** the p99 of the read-heavy loads at the target rate is 1.2x to 1.8x as long.
- **M3 still fails** with the cache off (B and C uniform above 1x). M5 did not move (5.2x → 5.1x).
- **Noise:** between VMs the same build moved about 15% in CPU against Pebble, and in this one M4 held with the cache on too. Read the table as before and after on one machine.

## Not verified

- 10,000,000 keys, where not all index and filter partitions are pinned and a cache of 0 would read them again each time.
- A small cache, such as 16 MiB, which might keep the hot blocks of zipfian access.
- The local machine.
