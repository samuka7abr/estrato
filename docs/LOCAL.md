# Running the official benchmark on the local machine

Cloud numbers are provisional. M1 to M6 and the stage 5 report are decided here (Core Ultra 9, 32 GB).

## Prerequisites

| Need | Check |
| --- | --- |
| Linux with cgroup v2 | `stat -fc %T /sys/fs/cgroup` prints `cgroup2fs` |
| Docker, usable without `sudo` | `docker info` |
| Rust through `rustup`, Python 3, `make`, `git`, `taskset` | `cargo --version && python3 --version && taskset --version` |
| About 40 GB free on a real disk, not `tmpfs` | `df -h .` |
| 16 GB of free RAM, for Redis to hold the dataset | `free -h` |

Plug the machine in, close what else runs on it and keep it from suspending. `make bench` pins the server to the performance cores and the load generator to the efficiency cores by itself, drops the page cache between databases and refuses to run without the `performance` governor:

```sh
sudo cpupower frequency-set -g performance   # or: powerprofilesctl set performance
```

## 1. Smoke run (about 5 minutes)

The suite has never run on Fedora, SELinux or a hybrid CPU. Find problems now, not at hour ten.

```sh
make lint test
make bench QUICK=1 KEYS=50000
```

## 2. Choose a run

Times come from the configured durations, so they leave out loading the data (minutes per load, more on Kvrocks).

**Reduced, about 5 hours.** Two commands: the comparison (M3, M4, M6, about 3 h), then the hour that decides M1, M2 and M5 (about 1.5 h).

```sh
make bench DISTRIBUTIONS=zipfian RUNS=3 WARMUP=60 SCENARIOS=load,a,b,c,absent,memtier,ladder,ramp
make bench DBS=estrato SCENARIOS=load,soak SOAK_DURATION=3600
```

**Full, as the requirements ask, about 35 hours.** Five runs of every scenario, zipfian and uniform, and a 6 hour soak of each database.

```sh
systemd-inhibit --what=sleep make bench
```

Either can be cut by database (`DBS=estrato,pebble`), and `summary.md` is rewritten after each database finishes, so an interrupted run keeps what it has: `make charts DIR=<run>`.

### Optional: a 16 MiB block cache

In the cloud, no block cache cost less CPU on uniform reads and lengthened the p99 ([measured](../bench/results/stage-5-block-cache-cloud.md)). A small one may keep both. It takes two runs of about 40 minutes each, the default first; compare CPU and p99 in the "At the target rate" tables of their `summary.md`:

```sh
make bench DBS=estrato SCENARIOS=load,a,b,c RUNS=3 WARMUP=60
make bench DBS=estrato SCENARIOS=load,a,b,c RUNS=3 WARMUP=60 ESTRATO_CACHE_MB=16
```

## 3. What to bring back

- The whole run directory, `bench/results/raw/local/<date>-<commit>/`, one per command. It holds `summary.md`, the charts, the raw measurements, the versions and every server's configuration. Commit it on a branch.
- The disk model and free space, if `env.json` says `unknown`: `lsblk -o NAME,MODEL,SIZE` and `df -h .`
- Any run that `summary.md` marks as `throttled`: it is left out of the medians, so cool the machine and repeat it.

## Optional: fuzzing

The parser, log replay and table reader have fuzz targets that need a nightly toolchain and `cargo-fuzz`. The table format changed after they were last run.

```sh
cargo +nightly fuzz run sstable --fuzz-dir crates/engine/fuzz -- -max_total_time=600
cargo +nightly fuzz run wal_replay --fuzz-dir crates/engine/fuzz -- -max_total_time=600
cargo +nightly fuzz run resp --fuzz-dir crates/server/fuzz -- -max_total_time=600
```
