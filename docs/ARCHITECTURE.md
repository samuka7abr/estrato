# Architecture

The contracts shared by all modules. Change one here in the same pull request that changes the code. Goals and targets are in [REQUIREMENTS.md](REQUIREMENTS.md).

## Crates

| Crate | Owns | Depends on |
| --- | --- | --- |
| `engine` | WAL, memtable, SSTables, manifest, compaction, cache | no async, no network, no metrics library |
| `server` | RESP, connections, group commit, `/metrics` | `engine` |
| `loadgen` | Fixed-rate generator and histograms | nothing of the workspace: it is a RESP client |
| `crashtest` | `kill -9` cycles and the journal check | `engine` |

## Engine API

`Engine::open(dir, Options)`, `get`, `read` (which never waits for the disk), `write(&WriteBatch)`, `write_owned(&mut WriteBatch)`, `put`, `delete`, `sync`, `flush`, `wait_idle`, `stats`. All calls block and `Engine` is `Send + Sync`.

- A batch is atomic: one WAL record, applied entirely or not at all.
- `write` returns after the batch is durable (per `fsync` policy) and visible.
- `write` keeps copies of keys and values, so a caller may pass slices of a network buffer. `write_owned` takes them as they are: the server copies once, in the connection tasks, and not again in the commit thread.
- A directory has one engine at a time: `open` locks the directory itself (`flock`).
- `write` returns, for each delete, whether the key existed, so `DEL` needs no separate read.
- After a failed write or `fsync` the engine answers `Error::Poisoned` to every write. Retrying an `fsync` is not safe.
- When flush or compaction fall behind, `write` blocks (RF9): a memtable is not frozen while the previous one waits for its flush or while there are `stall_tables` tables. Nothing grows without a cap.
- Keys up to 1 KiB, values up to 1 MiB; empty keys and values are valid.

## Threads

- **Server runtime** (tokio, multi-thread): connections and parsing. A read is answered inline from the memtables, the block cache and the page cache (`Engine::read`, which uses `preadv2` with `RWF_NOWAIT`).
- **Read threads** (tokio blocking pool, `read_threads`): finish the reads that need the disk, so that one of them does not hold up the other connections of a worker.
- **Commit thread** (server): the only caller of `write`. Group commit is its queue ([ADR 0002](adr/0002-group-commit.md)).
- **Engine background threads:** interval `fsync`, flush, compaction (one).

A reader never waits for an `fsync`, and never holds a lock while it reads the disk: it takes the frozen memtable and the list of tables and lets go.

## Files

One directory, one counter for file numbers, names of six digits or more: `000001.wal`, `000002.sst`, `MANIFEST`. Integers are little-endian. Checksums are CRC-32C. Creating or renaming a file is followed by an `fsync` of the directory. Deleting an obsolete one is not: if it comes back after a power failure, the manifest does not count it and `open` deletes it. A log or table that is deleted while the engine runs is first truncated a few MiB at a time, because freeing a large file in one step stalls every `fsync` on the filesystem.

### WAL

```
file    = "ESTRWAL1" record*
record  = crc:u32  len:u32  payload[len]        crc covers len and payload
payload = count:u32  op{count}
op      = 1  key_len:u16  key  value_len:u32  value      put
        | 2  key_len:u16  key                            delete
```

- One record per `write` call. `len` is at most 64 MiB; a writer splits a larger group into several records, which gives up atomicity only above that size.
- There is one WAL per memtable. It is deleted after the flush of that memtable is in the manifest.
- A memtable is frozen when a write finds it at `memtable_mb`, or its log at four times that, which only happens when the same keys are written again and again. Only one frozen memtable waits: the next one waits for its flush (`write_stall`).
- **Rotation** syncs the old log before anything is written to the new one, so only the newest log can end torn.
- **Recovery** replays the logs that the manifest does not cover, in number order. Every one but the newest was a frozen memtable: it is written to a table during `open`, one at a time. In the newest, a record that is short or fails its checksum is the end of the log when nothing whole follows it: the file is truncated there and synced before anything is appended. If whole records do follow (two in a row, or one that ends the file), the damage is not a torn write and `open` answers `Error::Corrupted` without touching the file. The same damage in an older log is always `Error::Corrupted`. A newest file shorter than the header, or one of just the header's length filled with zeros, is empty.
- A failure of the log itself stops every write and sync. A failure of a flush, a compaction or the manifest stops writes, but the log is still synced; after it nothing rewrites the manifest.
- `open` syncs the newest log and the directory after the replay: what was recovered may still be only in the page cache.

### SSTable

Immutable, sorted by key, one entry per key.

```
file        = (data_block+  partition)+  top_index  footer
data_block  = entry+  crc:u32
entry       = key_len:u16  key  kind:u8 (1 put, 2 delete)  value_len:u32  value
partition   = filter_len:u32  filter  listed{n}  start:u32{n}  n:u32  crc:u32
filter      = line{lines}  k:u8                                    line = 64 bytes
listed      = last_key_len:u16  last_key  offset:u64  len:u32      one per data block
top_index   = (last_key_len:u16  last_key  offset:u64  len:u32)+  crc:u32    one per partition
footer      = top_off:u64 top_len:u32 entries:u64 version:u32 crc:u32 "ESTRSST1"
```

Every table of an engine is written and opened with the same `TableOptions` (block size, filter bits, block cache, table memory), so flush, recovery and compaction build identical ones. `Table::iter` walks a table in key order straight from the file, for compaction.

A block closes when it passes `block_bytes`, so a large value makes a large block. A partition follows the data blocks it lists and closes once its entries pass 4 KiB and it has at least 16 of them; `start` is where each entry begins, for a binary search without decoding. Every `len` counts the block's checksum, and `version` is 2. The writer holds one data block and one partition at a time.

#### Index, bloom filter and memory

Opening a table reads the top index, which stays in memory. Partitions are read when a key first needs them and stay in memory while all the indexes and filters of the engine fit in `table_memory_mb`; past that they come through the block cache and are evicted like data blocks. So index and filters are capped, at the price of one more read for a key whose partition is not held. The top index counts against the budget but is loaded regardless: it is about one sixteenth of the index or less.

The filter is blocked: all `k` bits of a key are in one 64-byte line, so a probe costs one cache miss. Each partition has one over the keys of its blocks. A key hashes to the CRC-32C of its bytes, spread over 64 bits by the splitmix64 mixer: the high half picks the line and the low half the bits. With `bloom_bits_per_key = 0` no filter is written (`filter_len` is 0) and one already in a file is not consulted.

The block cache holds verified data blocks, and the partitions that are not pinned, up to `block_cache_mb`, shared by all tables and sharded, with second-chance eviction. A value is copied out of its block, so evicting a block frees it. Blocks of tables that are gone age out like any other. `Table::iter`, which compaction uses, reads around the cache.

### Manifest

The whole list of live tables, rewritten on each change as `MANIFEST.tmp`, synced and renamed over `MANIFEST`.

```
"ESTRMAN1" next_file:u64 oldest_wal:u64 count:u32 table{count} crc:u32
table = number:u64 bytes:u64 entries:u64 smallest_len:u16 smallest largest_len:u16 largest
```

Tables are listed **newest first**, and reads search them in that order. Entries carry no sequence number, so a compaction may only merge tables that are neighbours in this list, its output takes their place, and it may drop tombstones only if it includes the oldest table. Tables not listed and logs below `oldest_wal` are leftovers and are deleted on open. A new store writes an empty manifest before anything else, so tables without a manifest are corruption and are not deleted.

### Compaction

Size-tiered ([ADR 0001](adr/0001-size-tiered-lsm.md)). The compaction thread looks at the list after each flush and merges for as long as one of these holds, with `count` the number of tables:

1. `count >= compaction_trigger` and the newer tables together are at least as large as the oldest: everything is merged.
2. Otherwise, the newest run of at least `compaction_trigger` neighbours in which none is more than twice the largest before it.
3. Otherwise, when `count >= stall_tables - 1`, the newest `count - compaction_trigger + 2`, so that a stalled write always gets room.

A merge keeps the newest version of each key and, if the oldest table is among the inputs, drops the tombstones. The output is one table, synced each MiB while it is written so that it never piles up in front of an `fsync` of the log. It takes the place of its inputs in a new manifest, and the inputs are deleted once the last read that started before has finished with them. A crash at any point leaves either the inputs or the output listed; `open` deletes the other. Closing the engine gives up the merge under way. A failed merge poisons the engine like a failed flush.

## Configuration

[`estrato.toml`](../estrato.toml) holds everything that changes a benchmark result. Missing keys take the default and unknown keys are an error. `engine::Options` mirrors it; the engine reads no file.

## Protocol

RESP2 arrays of bulk strings, plus inline `PING`. Commands: `GET`, `SET key value`, `DEL key...`, `PING [message]`, `ECHO message` (which `redis-cli --pipe` ends with). Anything else, including `SET` options, gets an error reply and the connection stays open. So does an oversized key or value, which is discarded as it arrives. A stream that is not RESP, or an inline command other than `PING`, closes the connection. `DEL` takes at most 4096 keys. Replies leave in request order, and a client reads its own writes within a pipeline: a `GET` of a key with a write pending in the same pipeline waits for it. A `GET` of another key may be answered from the state before those writes commit.

Memory is capped, also against clients that misbehave:

| What | Cap |
| --- | --- |
| Buffers of a connection | requests up to 64 KiB, replies sent at 32 KiB; larger empty buffers are given back |
| Requests larger than that | 8 slots, shared |
| Values over 16 KiB being sent | 16 MiB, shared |
| Requests sent before their replies are read | 32 MiB, shared |
| Writes queued for the commit thread | 8 MiB |
| Clients | `max_connections` |

A client that takes a reply, or sends a large request, more slowly than 256 KiB/s is disconnected after 30 s. A client that writes its whole pipeline before reading is read while it is being answered, so neither side waits on the other until the backlog budget is full.

## Metrics

Served at `metrics_listen` on `/metrics`; names are in [`metrics::names`](../crates/server/src/metrics.rs).

| Metric | Type |
| --- | --- |
| `estrato_commands_total{command}`, `estrato_command_errors_total{command}` | counter |
| `estrato_command_duration_seconds{command}` | histogram of service time: the wait for the socket is not in it |
| `estrato_connections` | gauge |
| `estrato_group_commit_writes` | histogram |
| `estrato_resident_memory_bytes{kind="anon"\|"file"}` | gauge, from `/proc/self/status` |
| `estrato_memtable_bytes{state="active"\|"frozen"}`, `estrato_sstables`, `estrato_sstable_bytes`, `estrato_block_cache_bytes`, `estrato_table_memory_bytes` | gauge |
| `estrato_wal_{bytes,fsyncs,fsync_seconds}_total` | counter |
| `estrato_{flushes,flush_bytes,flush_seconds}_total` | counter |
| `estrato_{compactions,compaction_read_bytes,compaction_written_bytes,compaction_seconds}_total` | counter |
| `estrato_block_cache_{hits,misses}_total`, `estrato_bloom_{negatives,false_positives}_total` | counter |
| `estrato_write_stall_seconds_total` | counter |

Those from the engine come from `Engine::stats`, so the engine needs no metrics library.

## Load generator

```
loadgen load [--addr --keys --value-size --connections --rate --seed --out]
loadgen run  --scenario a|b|c|absent [--distribution zipfian|uniform --duration --warmup
             --ramp-step --ramp-every --sample-secs, and the options of load]
```

- `--rate 0` (default) is closed loop, for maximum throughput. With a rate, latency counts from when each request was due, and requests do not wait for earlier replies.
- Key `i` is `key:<i, 11 digits>0`; absent keys end in `1` (16 bytes). Values are pseudo-random from the seed.
- A few threads (`--threads`, one per core by default) poll non-blocking sockets and keep their cores busy, so the generator needs cores of its own.
- The report is the JSON of [`report.rs`](../crates/loadgen/src/report.rs), schema version 2. It carries the generator's own health: how late requests left (`send_delay_us`, not counting a full socket) and how busy its busiest thread was (`generator_busy`). `summary.md` flags a run that was late by more than 1 ms at p99 or busier than 90%.

## Results

```
bench/results/
  stage-<n>-<cloud|local>.md                    one summary per stage: before and after
  raw/<cloud|local>/<utc>-<git sha>/
    env.json                                    versions, image digests, kernel, CPU, governor, disk model
    settings.json                               parameters and CPU pinning
    conf/<db>-<limit>-bloom<bits>/              configuration and command of each server
    runs.jsonl                                  one line per measurement, deaths included
    <db>-<scenario>-run<k>.json                 loadgen report
    <db>-<scenario>-run<k>.resources.json       anon, file, peak, cpu_usec, bytes written
    summary.md  *.svg                           medians and charts
```

`<scenario>` is `load`, `load-1-connection` (for M6), `<a|b|c>-<distribution>`, `absent-uniform`, `absent-nobloom` (dataset written with the filter off), each also with `-max` for closed loop, `ladder-<limit>`, `ramp`, `soak` or `memtier`.

`make bench` ([`scripts/bench.py`](../scripts/bench.py)) runs estrato, Redis with AOF, Kvrocks and a [RESP server over Pebble](../bench/comparators/pebble) one after another, each in a Docker container on the host network with the same CPUs, the same memory limit, no swap and the same `fsync` policy; the generator is pinned to other cores. The data directory is flushed and dropped from the page cache before every start. Redis keeps the dataset in RAM, so it has a limit of its own and no memory ladder. A server that dies is recorded as a result and the run goes on. The configuration of each server is in [`databases.py`](../scripts/benchlib/databases.py): memtables follow the proportions of estrato's defaults at each limit, and no database compresses. estrato's `table_memory_mb` follows the same proportion as its block cache. Kvrocks and Pebble keep index and filter blocks inside their block cache and estrato holds up to `table_memory_mb` of them outside its own, so they get estrato's cache plus that much, as far as two memtables and 30 MiB of the limit leave room.

Ramp, soak and memtier each start on a restarted server after their own warm-up. `summary.md` opens with a pass or fail line for M1, M2, M5 and M6. M1 and M2 need the soak to last an hour or more (`SCENARIOS=load,soak SOAK_DURATION=3600 DBS=estrato` is enough). M5 compares the median of the per-second p99 of the soak, split by whether estrato's compaction thread used CPU or disk in that second. memtier reads keys one digit short of those of the dataset, which never exist and spread over its range (from the index 10^(d-1) up, with d the digits of the last one).

On the local machine it refuses to run without cgroup v2 or the `performance` governor, or with the data in RAM. Settings are variables: `DBS`, `SCENARIOS`, `KEYS`, `RATE`, `RUNS`, `DURATION`, `WARMUP`, `MEMORY`, `REDIS_MEMORY`, `LADDER`, `SOAK_DURATION`, `FSYNC`, `SERVER_CPUS`, `LOAD_CPUS`, `BENCH_DATA`, `QUICK=1`. The full run takes more than a day, most of it in the four soaks; `make charts DIR=<run>` redraws a partial one.

On pull requests CI builds the base and the head, runs both as plain processes on the same runner (`make perf-gate`), each with its own `estrato.toml`, and fails when the median CPU per operation grows more than 20% in scenario A, C or absent. The gate uses 2 MiB memtables and fails if its load never compacted or used a filter. CI also runs 500 `kill -9` cycles on the engine and on the server (`make crash`), each of which must reach compaction. A short `make bench` also runs when the suite changes.

Cloud numbers are provisional and never share a graph with local ones. `make bench` records the machine, disk model included, with every run.

## Unsafe code

Denied for the workspace. An exception is an `#[allow]` on the smallest item, with the reason in a `SAFETY:` comment and the benchmark that justifies it in the pull request.
