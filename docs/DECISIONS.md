# Decisions

Short record of what was decided and is not in the requirements. Architecture decisions have an [ADR](adr/). Add a row at the end.

## From the author

| Date | Decision |
| --- | --- |
| 2026-12-30 | Performance is the main focus: each stage closes with numbers before and after |
| 2026-12-30 | Commits use only the author's GitHub identity |
| 2026-12-30 | Agents decide what the requirements leave open and record it here |

## From the agents

| Date | Decision | Discarded | Why |
| --- | --- | --- | --- |
| 2026-12-30 | The project is named estrato | | Default for the open question |
| 2026-12-30 | Size-tiered compaction first ([ADR 0001](adr/0001-size-tiered-lsm.md)) | Levelled | Simpler |
| 2026-12-30 | `BTreeMap` memtable until the stage 2 profile ([ADR 0004](adr/0004-memtable.md)) | Skiplist | Nothing measured yet |
| 2026-12-30 | `bytes::Bytes` in the engine API | `Vec<u8>` | Values go from memtable or cache to the socket without a copy |
| 2026-12-30 | Merge with green CI | Waiting for review | The author audits afterwards |
| 2026-12-30 | `make bench` records the machine as `cloud` inside a virtual machine and `local` otherwise | A flag to remember | Cloud numbers cannot pass as official ones by accident |
| 2026-12-30 | The engine copies the keys and values that enter the memtable | Keeping the caller's `Bytes` | A small slice keeps its whole buffer alive, outside the memory budget. Costs one copy per write |
| 2026-12-30 | The log is not preallocated | Writing into a zeroed file, so that `fdatasync` has no length to flush | About 30% faster `fsync` on the cloud disk, but sealed logs would need trimming. Measure on the local machine |
| 2026-12-30 | A `GET` of a key with no write pending in its pipeline is served before those writes commit; only its reply waits | Commit before every read | A mixed pipeline costs one commit, not one per write. The price: across clients, keys of one pipeline are not applied one by one in order |
| 2026-12-30 | `/metrics` is a few lines of HTTP over tokio | hyper or axum | One fixed route, no new dependency |
| 2026-12-30 | `worker_threads` defaults to one per core | 1 | One worker used less CPU per `GET` in the cloud (5.5 us against 8.7 us with four), but reads run inline and will wait for the disk from stage 3 on; measure again then |
| 2026-12-30 | The generator polls non-blocking sockets from a few threads | Tokio timers; one thread per connection | Tokio rounds departures to the millisecond; a thread per connection reached 84k ops/s against Redis on 4 shared cores, polling 250k |
| 2026-12-30 | `make bench` limits the server with a `systemd` user scope | Docker | No root and no image, and the same cgroup files |
| 2026-12-30 | The CI gate compares base and head in the same job, with `fsync = "interval"` | A stored baseline; `always` | Runners differ between jobs, and the disk would set the size of each group commit |
| 2026-12-30 | Fixed target of 20,000 ops/s, plus closed-loop runs for maximum throughput | Only one of them | CPU and latency compare at the same rate; throughput needs saturation |
| 2026-12-30 | A log at four times `memtable_mb` freezes the memtable even if it has room | Rotating by memtable size only | Overwrites of the same keys would grow the log without bound |
| 2026-12-30 | Recovery writes the older logs to tables inside `open` | Loading every log into memory | Recovery stays within the memory that writing used |
| 2026-12-30 | A failed flush poisons the engine, like a failed log write | Retrying the flush | What reached the disk is unknown; reopening recovers from the log |
| 2026-12-30 | A `DEL` looks its key up before the log is written | Answering from the memtables only | The reply says whether the key existed. It may read the disk in the commit thread until the bloom filter of stage 4 |
| 2026-12-30 | The server hands its copies to the engine (`write_owned`) | Dropping the server's copy | The copy stays in the parallel connection tasks, not in the single commit thread |
| 2026-12-30 | Blocked bloom filter, one 64-byte line per key | Standard filter over the whole array | One cache miss per probe instead of up to seven, for a slightly higher false positive rate |
| 2026-12-30 | Filter segments of about 64 Ki keys | One array per table, sized from an expected key count | The writer does not know the count, compaction only an upper bound, and keeping every hash until the end would cost 4 bytes per key |
| 2026-12-30 | Own hash: CRC-32C and a 64-bit mixer | A hashing crate | Hardware CRC, already a dependency; the hash is part of the file format |
| 2026-12-30 | Second-chance block cache in shards | Strict LRU | A hit only sets a flag; LRU reorders a list on every read |
| 2026-12-30 | The comparison runs every database, estrato included, in a Docker container; this replaces the `systemd` scope | Plain processes in scopes | Redis and Kvrocks come as official images, and all four must be limited the same way |
| 2026-12-30 | Pebble is compared through our own thin server, which commits a pipeline as one batch and follows estrato's read-your-writes rule | An existing Redis-compatible server over Pebble | The same protocol behaviour, so the difference left is the engine and the runtime |
| 2026-12-30 | Kvrocks keeps its 8 workers | One per core, or one per connection | Two workers made a group commit of two; 64 wrote about 20% more but cost more CPU per operation |
| 2026-12-30 | The page cache is dropped file by file (`posix_fadvise`) before each start | `drop_caches` | Needs no root; `drop_caches` is also used when allowed |
| 2026-12-30 | The ramp is one fixed-rate run per step and ends at saturation | One run whose rate grows | A saturated server would pile up a backlog that the next steps cannot drain |
| 2026-12-30 | Obsolete logs and tables are truncated in 4 MiB steps before being unlinked | One `unlink` | On the cloud disk (ext4, `discard`) unlinking a 128 MiB log held every `fsync` for 45 ms |
| 2026-12-30 | Compaction merges everything once the newer tables reach the size of the oldest, and otherwise neighbours of similar size | Tiers only | Without the first rule, overwritten and deleted data in the oldest table stays for ever (RF7) |
| 2026-12-30 | A merge writes one table, however large | Splitting the output into several | One index per sorted run and a simple list. The price: during a full merge both the old and the new indexes are in memory |
| 2026-12-30 | One compaction thread; `compaction_threads` other than 1 is refused | Silently ignoring the setting; parallel merges | Not measured as needed, and a setting that does nothing would be in the results |
| 2026-12-30 | Writes stop at `stall_tables` with no gradual slowdown | Delaying each write near the cap | Simpler; revisit if M5 needs it |
| 2026-12-30 | A table is synced each MiB while it is written | One `fsync` at the end | A backlog of dirty pages ahead of the log's `fsync` |
| 2026-12-30 | Kvrocks and Pebble get estrato's block cache plus the estimated index and filters it holds outside it, up to `table_memory_mb` | The same cache size for all three | Theirs hold index and filter inside the cache; estrato holds them outside, so equal caches gave it more memory |
| 2026-12-30 | M5 compares the median per-second p99 with and without compaction, read from the CPU and disk counters of the compaction thread | A metric with start and end of each compaction | No change to the server, and a compaction still running at the end of a run is seen |
| 2026-12-30 | A late or busy generator is flagged in the summary, and the run is kept | Dropping the run | On shared machines every run could be dropped; the reader needs to see the number and the warning |
| 2026-12-30 | Ramp and soak run once, as an exception to five runs | Five of each | A soak takes 6 hours per database, and the ramp is already a series of steps |
| 2026-12-30 | The crash test uses a 64 KiB memtable by default (1 MiB on the server) | 32 MiB, the server's default | With 32 MiB no write reached a table, so flush and compaction were never killed |
| 2026-12-30 | A damaged record with whole records after it refuses to open | Truncating there, as for a torn tail | It would silently drop acknowledged writes. The price: after a power failure in `interval` mode the disk may keep later pages and not earlier ones, and then the log has to be cut by hand |
| 2026-12-30 | A damaged table block still stops all writes | Stopping compaction only, or setting the table aside | Fail stop is simple and loses nothing; carrying on would need a cap on tables without compaction |
| 2026-12-30 | A `GET` that needs the disk moves to a pool of 16 threads; anything in memory or in the page cache is answered inline (`preadv2` with `RWF_NOWAIT`, through `rustix`) | Every read inline; every read in a pool; more runtime workers | Inline reads held whole workers: cloud p99 of scenario A, uniform, under 256 MiB fell from 43 ms to 3.8 ms. A hand-off per read costs CPU, and 16 workers ran out of memory in 256 MiB |
| 2026-12-30 | A client that does not take its replies is disconnected; large replies and unread pipelines come out of shared budgets | Buffering without limit, as Redis does by default | 260 clients asking for 1 MiB values killed the server at 256 MiB |
| 2026-12-30 | The index has two levels and the bloom filter is per partition; partitions are pinned up to `table_memory_mb` and go through the block cache past it (table format 2; replaces the filter segments) | One index and filter per table in memory; every partition through the cache | Index and filters had no cap: 500k keys of 1 KiB were killed at 256 MiB and could not be reopened. Under the cap a read costs what it did |
| 2026-12-31 | The block cache stays at 64 MiB | 0, no block cache | Off, uniform reads took 8% to 12% less CPU and memory fell 70 MiB, but the p99 of read-heavy loads grew 1.2x to 1.8x and M3 still failed ([measured](../bench/results/stage-5-block-cache-cloud.md), cloud). Decide again on the local machine |
