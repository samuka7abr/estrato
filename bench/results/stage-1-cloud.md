# Stage 1: durable base (cloud, provisional)

WAL, memtable and recovery. Numbers from a cloud VM (4 shared vCPU Intel Xeon, ext4 mounted `nobarrier`): `fsync` is not representative, and nothing here is an official result.

## Before and after

Before this stage the engine kept everything in memory and a restart lost it. Now every write is in the log before it is acknowledged.

## Acceptance

Measured on commit `a4ef626`, 500 `kill -9` cycles per row, every acknowledged batch present afterwards:

| Killed process | `fsync` | Kills | Acknowledged batches | Lost |
| --- | --- | --- | --- | --- |
| Engine | `always` | 500 | 46,535 | 0 |
| Engine | `interval` 100 ms | 500 | 60,717 | 0 |
| Server | `always` | 500 | 48,589 | 0 |
| Server | `interval` 100 ms | 500 | 58,568 | 0 |

The torn record test (`a_torn_last_record_is_dropped_wherever_it_was_cut`) cuts the last record at every byte and gets the earlier ones back. None of this proves anything about power failure.

## Cost of durability

Engine only, 512-byte values, median of three runs, measured when the log was merged ([pull request 7](https://github.com/samuka7abr/estrato/pull/7), 2.10 GHz VM):

| Case | Before (memory only) | After |
| --- | --- | --- |
| `always`, batch of 1 | 1.7 M puts/s, not durable | 8.5 k puts/s |
| `always`, batch of 64 | 1.6 M puts/s, not durable | 180 k puts/s |
| `interval` 100 ms, batch of 1 | 2.4 M puts/s, not durable | 678 k puts/s |
| Recovery of 104 MiB | none | 123 ms |
