#!/usr/bin/env python3
"""Benchmark harness. Standard library only; `run` also needs Docker.

`bench.py run` compares estrato with Redis, Kvrocks and Pebble, each in a
container with the same limits, and draws the charts (`make bench`).
`bench.py report` redraws them from the files of a run.
`bench.py gate` compares the CPU per operation of two server binaries (CI).

Settings come from environment variables, so `make bench KEYS=100000` works.
"""

import argparse
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

from benchlib import databases, machine, report
from benchlib.databases import parse_size
from benchlib.servers import (Container, Died, Process, Sampler, ServerError, docker, free_port,
                              fresh_directory)

ROOT = Path(__file__).resolve().parent.parent
GATE_LIMIT = 1.20
SCENARIOS = "load,a,b,c,absent,memtier,ladder,ramp,soak"
# A step with a p99 above this ends the ramp.
RAMP_BROKEN_US = 100_000
MEMTIER_IMAGE = "redislabs/memtier_benchmark:2.2.0"
# The gate writes through flushes, compactions and filters with small memtables.
GATE_MEMTABLE_MB = 2


def setting(name, default, quick=None):
    """An environment variable, typed like its default."""
    if quick is not None and os.environ.get("QUICK") == "1":
        default = quick
    value = os.environ.get(name)
    return default if value in (None, "") else type(default)(value)


def memtier_keys(keys):
    """What memtier reads: its --key-prefix, --key-minimum and --key-maximum.

    A key of the dataset is `key:`, the index in 11 digits and a `0`. memtier
    appends its number with no padding, so only numbers of one length give keys
    of one length: 11 digits, one short of a key of the dataset, so never one of
    them, and sorting just before the key of that index."""
    digits = len(str(max(1, keys - 1)))
    low = 10 ** (digits - 1)
    return "key:" + "0" * (11 - digits), low, max(low, keys - 1)


def fail(message):
    sys.exit(f"bench: {message}")


def say(message):
    print(f"bench: {message}", flush=True)


# Measurement


def loadgen(binary, cpus, server, out, *args):
    command = [str(binary), *map(str, args), "--addr", f"127.0.0.1:{server.port}", "--out", str(out)]
    result = subprocess.run(machine.pinned(cpus, command), capture_output=True, text=True)
    if not server.alive():
        raise Died(f"{server.death()} during the load\n{server.log_tail()}")
    if result.returncode:
        raise ServerError(f"loadgen failed: {result.stderr.strip()[-2000:]}")
    return json.loads(Path(out).read_text())


def measure(binary, cpus, server, out, *args, interval=1):
    """One loadgen execution and what the server used during it."""
    sampler = Sampler(server, interval)
    cpu, written = server.cpu_usec(), server.written_bytes()
    throttled = machine.throttle_count(server.cpus)
    sampler.start()
    try:
        result = loadgen(binary, cpus, server, out, *args)
        cpu = server.cpu_usec() - cpu
        written = server.written_bytes() - written
        peak = server.peak()
    finally:
        samples = sampler.finish()
    resources = {
        "source": server.source,
        "cpu_usec": cpu,
        "cpu_usec_per_op": cpu / result["operations"] if result["operations"] else None,
        "anon_max": max((s["anon"] for s in samples), default=0),
        "file_max": max((s["file"] for s in samples), default=0),
        "memory_peak": peak,
        "write_bytes": written,
        "thermal_throttle_events": machine.throttle_count(server.cpus) - throttled,
        "samples": samples,
    }
    Path(out).with_suffix(".resources.json").write_text(json.dumps(resources, indent=1))
    return result, resources


# make bench


class Target:
    """One database going through the scenarios."""

    def __init__(self, bench, db):
        self.bench, self.db = bench, db
        self.data = bench.work / db.name / "data"
        self.memory = bench.redis_memory if db.in_memory else bench.memory
        self.server = None
        self.loaded = False
        self.maximum = {}

    def start(self, memory=None, bloom_bits=10, fresh=False):
        """A new container over the data on disk, with nothing of it cached."""
        self.stop()
        b, memory = self.bench, memory or self.memory
        if fresh:
            fresh_directory(self.data)
        else:
            machine.evict_page_cache(self.data)
        b.drop_caches()
        port, metrics_port = free_port(), free_port()
        args = (port, b.fsync, parse_size(memory), bloom_bits, b.server_cpus)
        conf = fresh_directory(b.out / "conf" / f"{self.db.name}-{memory}-bloom{bloom_bits}")
        for name, text in self.db.files(*args, metrics_port).items():
            (conf / name).write_text(text)
        argv = self.db.argv(*args)
        (conf / "command.txt").write_text(" ".join(argv) + "\n")
        self.server = Container(f"estrato-bench-{self.db.name}", self.db.image, argv, port,
                                self.data, conf, b.out / f"{self.db.name}.log", b.server_cpus,
                                memory)
        return self.server

    def running(self):
        """The server at the standard limit, started again if it is gone."""
        if not (self.server and self.server.alive()):
            self.start()
        return self.server

    def stop(self):
        if self.server:
            self.server.stop()
            self.server = None

    def record(self, scenario, run, rate=0, file=None, died=None, **extra):
        line = {"db": self.db.name, "scenario": scenario, "run": run, "rate": rate,
                "file": file, "died": died, "extra": extra}
        with (self.bench.out / "runs.jsonl").open("a") as out:
            out.write(json.dumps(line) + "\n")

    def measure(self, server, scenario, run, rate, *args, interval=1, extra=None):
        say(f"{self.db.name} {scenario} run {run}")
        stem = f"{self.db.name}-{scenario}-run{run}"
        result, _ = measure(self.bench.loadgen, self.bench.load_cpus, server,
                            self.bench.out / f"{stem}.json", *args, interval=interval)
        extra = dict(extra or {})
        if scenario == "load":
            extra["data_bytes"] = server.data_bytes()
        self.record(scenario, run, rate, stem, **extra)
        if scenario.endswith("-max"):
            self.maximum.setdefault(scenario, []).append(result["throughput_ops_s"])
        return result

    def mix(self, scenario, distribution):
        b = self.bench
        return ["run", "--scenario", scenario, "--distribution", distribution,
                "--keys", b.keys, "--value-size", b.value_size, "--connections", b.connections]

    def warm_up(self, server, mix, *rate):
        if self.bench.warmup:
            say(f"{self.db.name} warm-up, {self.bench.warmup} s")
            loadgen(self.bench.loadgen, self.bench.load_cpus, server,
                    self.bench.work / "warmup.json", *mix, *rate, "--duration", self.bench.warmup)

    def max_throughput(self, scenario):
        """The maximum of a mix, measured now if no scenario did before."""
        name = f"{scenario}-zipfian-max"
        if name not in self.maximum:
            server = self.running()
            self.warm_up(server, self.mix(scenario, "zipfian"))
            probe = loadgen(self.bench.loadgen, self.bench.load_cpus, server,
                            self.bench.work / "probe.json", *self.mix(scenario, "zipfian"),
                            "--duration", self.bench.max_duration)
            self.maximum[name] = [probe["throughput_ops_s"]]
        return statistics.median(self.maximum[name])

    # Scenarios

    def guarded(self, scenario, step):
        """A server that dies is a result, and the next scenario goes on."""
        try:
            step()
        except Died as death:
            say(f"{self.db.name} {scenario}: died, {str(death).splitlines()[0]}")
            self.record(scenario, 1, died=str(death))
            self.stop()

    def ingest(self, recorded):
        b = self.bench
        common = ["load", "--keys", b.keys, "--value-size", b.value_size]
        if recorded and b.fsync == "always":
            def single():
                for run in range(1, b.runs + 1):
                    self.measure(self.start(fresh=True), "load-1-connection", run, 0, "load",
                                 "--keys", b.m6_keys, "--value-size", b.value_size,
                                 "--connections", 1)
            self.guarded("load-1-connection", single)

        def load():
            for run in range(1, (b.runs if recorded else 1) + 1):
                server = self.start(fresh=True)
                args = [*common, "--connections", b.connections]
                if recorded:
                    result = self.measure(server, "load", run, 0, *args)
                else:
                    result = loadgen(b.loadgen, b.load_cpus, server, b.work / "load.json", *args)
                if result["errors"]:
                    raise ServerError(f"the ingest had {result['errors']} errors")
            self.loaded = True
        self.guarded("load", load)

    def steady(self, scenario, distribution, label):
        """At the target rate, then in closed loop."""
        b = self.bench
        name = f"{label}-{distribution}"

        def step():
            server = self.running()
            mix = self.mix(scenario, distribution)
            self.warm_up(server, mix, "--rate", b.rate)
            for run in range(1, b.runs + 1):
                self.measure(server, name, run, b.rate, *mix, "--rate", b.rate,
                             "--duration", b.duration)
            for run in range(1, b.runs + 1):
                self.measure(server, f"{name}-max", run, 0, *mix, "--duration", b.max_duration)
        self.guarded(name, step)

    def memtier(self):
        b = self.bench

        def step():
            server = self.running()
            mix = self.mix("absent", "uniform")
            self.warm_up(server, mix)
            if "absent-uniform-max" not in self.maximum:
                self.measure(server, "absent-uniform-max", 1, 0, *mix,
                             "--duration", b.max_duration)
            threads = max(1, min(len(b.load_cpus) or os.cpu_count(), b.connections))
            cpus = ["--cpuset-cpus", ",".join(map(str, b.load_cpus))] if b.load_cpus else []
            prefix, low, high = memtier_keys(b.keys)
            for run in range(1, b.runs + 1):
                say(f"{self.db.name} memtier run {run}")
                out = f"memtier-{self.db.name}-run{run}.json"
                docker("run", "--rm", "--network", "host", *cpus,
                       "--user", f"{os.getuid()}:{os.getgid()}", "-v", f"{b.out}:/out:Z",
                       MEMTIER_IMAGE, "-s", "127.0.0.1", "-p", server.port, "--protocol", "redis",
                       "-t", threads, "-c", max(1, b.connections // threads), "--ratio", "0:1",
                       "--key-prefix", prefix, "--key-minimum", low, "--key-maximum", high,
                       "--key-pattern", "R:R", "--distinct-client-seed", "--test-time", b.max_duration,
                       "--hide-histogram",
                       "--json-out-file", f"/out/{out}")
                if not server.alive():
                    raise Died(f"{server.death()} during memtier")
                totals = json.loads((b.out / out).read_text())["ALL STATS"]["Totals"]
                self.record("memtier", run, ops=totals["Ops/sec"], misses=totals.get("Misses/sec"),
                            hits=totals.get("Hits/sec"))
        self.guarded("memtier", step)

    def ladder(self):
        b = self.bench
        mix = self.mix("b", "zipfian")
        for limit in b.ladder:
            def step():
                server = self.start(memory=limit)
                self.warm_up(server, mix)
                for run in range(1, b.runs + 1):
                    self.measure(server, f"ladder-{limit}", run, 0, *mix,
                                 "--duration", b.max_duration)
            self.guarded(f"ladder-{limit}", step)
        self.stop()

    def ramp(self):
        """One fixed rate after another, until the server cannot keep up."""
        b = self.bench

        def step():
            increase = max(1, int(self.max_throughput("b") / b.ramp_steps))
            server = self.start()
            mix = self.mix("b", "zipfian")
            self.warm_up(server, mix)
            # The maximum of the closed loop is not the limit: a pipeline batches
            # better, so the rate goes on up to three times it.
            for number in range(1, 3 * b.ramp_steps + 1):
                rate = number * increase
                result = self.measure(server, "ramp", number, rate, *mix, "--rate", rate,
                                      "--duration", b.ramp_every)
                if (result["throughput_ops_s"] < 0.95 * rate
                        or result["latency_us"]["p99"] > RAMP_BROKEN_US):
                    break
        self.guarded("ramp", step)

    def soak(self):
        b = self.bench

        def step():
            rate = max(1, int(self.max_throughput("a") * 0.7))
            server = self.start()
            mix = self.mix("a", "zipfian")
            self.warm_up(server, mix, "--rate", rate)
            # Sampled each second, to tell the seconds with compaction apart.
            self.measure(server, "soak", 1, rate, *mix, "--rate", rate,
                         "--duration", b.soak_duration, "--sample-secs", 1)
        self.guarded("soak", step)

    def without_bloom(self):
        """Reads of absent keys over a dataset written with no filter."""
        b = self.bench

        def step():
            server = self.start(bloom_bits=0, fresh=True)
            loadgen(b.loadgen, b.load_cpus, server, b.work / "load.json", "load", "--keys", b.keys,
                    "--value-size", b.value_size, "--connections", b.connections)
            mix = self.mix("absent", "uniform")
            self.warm_up(server, mix, "--rate", b.rate)
            for run in range(1, b.runs + 1):
                self.measure(server, "absent-nobloom", run, b.rate, *mix, "--rate", b.rate,
                             "--duration", b.duration)
            for run in range(1, b.runs + 1):
                self.measure(server, "absent-nobloom-max", run, 0, *mix,
                             "--duration", b.max_duration)
        self.guarded("absent-nobloom", step)

    def run(self):
        wanted = self.bench.scenarios
        try:
            self.ingest("load" in wanted)
            if self.loaded:
                for scenario in ("a", "b", "c"):
                    if scenario in wanted:
                        for distribution in self.bench.distributions:
                            self.steady(scenario, distribution, scenario)
                if "absent" in wanted:
                    self.steady("absent", "uniform", "absent")
                if "memtier" in wanted:
                    self.memtier()
                # The ladder restarts the server, so it runs before the two
                # scenarios that pile up overwrites.
                if "ladder" in wanted and not self.db.in_memory:
                    self.ladder()
                if "ramp" in wanted:
                    self.ramp()
                if "soak" in wanted:
                    self.soak()
            if "absent" in wanted and self.db.bloom_switch:
                self.without_bloom()
        finally:
            self.stop()
            shutil.rmtree(self.data, ignore_errors=True)


class Bench:
    """The settings of one `make bench`."""

    def __init__(self, args):
        self.machine = args.machine
        self.config = args.config
        self.out = Path(args.out).resolve()
        self.keys = setting("KEYS", 10_000_000, quick=100_000)
        self.value_size = setting("VALUE_SIZE", 512)
        self.connections = setting("CONNECTIONS", 64)
        self.rate = setting("RATE", 20_000, quick=5_000)
        self.runs = setting("RUNS", 5, quick=1)
        self.duration = setting("DURATION", 60, quick=5)
        self.max_duration = setting("MAX_DURATION", 30, quick=5)
        self.warmup = setting("WARMUP", 300, quick=2)
        self.fsync = setting("FSYNC", "always")
        self.memory = setting("MEMORY", "256M")
        self.estrato_cache_mb = setting("ESTRATO_CACHE_MB", -1)
        self.redis_memory = setting("REDIS_MEMORY", "16G", quick="2G")
        self.ladder = setting("LADDER", "1G,512M,256M,128M").split(",")
        self.ramp_steps = setting("RAMP_STEPS", 8, quick=4)
        self.ramp_every = setting("RAMP_EVERY", 30, quick=2)
        self.soak_duration = setting("SOAK_DURATION", 6 * 3600, quick=20)
        self.m6_keys = setting("M6_KEYS", 5_000, quick=500)
        self.scenarios = setting("SCENARIOS", SCENARIOS).split(",")
        self.distributions = setting("DISTRIBUTIONS", "zipfian,uniform", quick="zipfian").split(",")
        self.databases = setting("DBS", "estrato,redis,kvrocks,pebble").split(",")
        self.loadgen = setting("LOADGEN", str(ROOT / "target/release/loadgen"))
        self.work = Path(setting("BENCH_DATA", str(ROOT / "target/bench-data"))).resolve()
        server_cpus, load_cpus = machine.default_pinning()
        self.server_cpus = machine.parse_cpus(setting("SERVER_CPUS", "")) or server_cpus
        self.load_cpus = machine.parse_cpus(setting("LOAD_CPUS", "")) or load_cpus
        self.can_drop_caches = os.access("/proc/sys/vm/drop_caches", os.W_OK)

    def drop_caches(self):
        if self.can_drop_caches:
            try:
                os.sync()
                Path("/proc/sys/vm/drop_caches").write_text("3")
            except OSError:
                self.can_drop_caches = False

    def check(self):
        """Numbers from the local machine are the official ones: refuse to
        produce them under conditions that would make them wrong."""
        unknown = set(self.scenarios) - set(SCENARIOS.split(","))
        if unknown:
            fail(f"unknown scenarios: {', '.join(sorted(unknown))}. They are {SCENARIOS}.")
        if not shutil.which("docker"):
            fail("Docker is not installed. Every server of the comparison runs in a container.")
        info = subprocess.run(["docker", "info", "-f", "{{.CgroupVersion}}"],
                              capture_output=True, text=True)
        if info.returncode:
            fail(f"the Docker daemon does not answer: {info.stderr.strip()}")
        if self.machine != "local" or os.environ.get("QUICK") == "1":
            return
        governors = machine.governors(self.server_cpus)
        if governors != ["performance"] and not setting("ANY_GOVERNOR", 0):
            fail(f"the CPU governor is {', '.join(governors)}, not performance.\n"
                 "Run `sudo cpupower frequency-set -g performance` "
                 "(or `powerprofilesctl set performance`), or pass ANY_GOVERNOR=1.")
        if info.stdout.strip() != "2":
            fail("Docker is not on cgroup v2, which the memory numbers are read from.")
        filesystem = subprocess.run(["df", "--output=fstype", str(self.work)],
                                    capture_output=True, text=True).stdout.split()[-1]
        if filesystem in ("tmpfs", "ramfs"):
            fail(f"{self.work} is in RAM ({filesystem}). Point BENCH_DATA at a disk.")


def run(args):
    bench = Bench(args)
    bench.out.mkdir(parents=True, exist_ok=True)
    bench.work.mkdir(parents=True, exist_ok=True)
    bench.check()
    all_databases = databases.all_databases(bench.config, bench.keys, bench.value_size)
    if set(bench.databases) - set(all_databases):
        fail(f"DBS takes {', '.join(all_databases)}")
    all_databases["estrato"].cache_mb = bench.estrato_cache_mb
    chosen = [all_databases[name] for name in bench.databases]

    env = json.loads(subprocess.run([str(ROOT / "scripts/bench-env.sh"), str(bench.work)],
                                    check=True, capture_output=True, text=True).stdout)
    env["docker"] = docker("version", "-f", "{{.Server.Version}}")
    try:
        for db in chosen:
            say(f"preparing {db.name}")
            db.prepare()
        if "memtier" in bench.scenarios:
            docker("pull", "-q", MEMTIER_IMAGE)
        env["databases"] = {db.name: db.describe() for db in chosen}
        (bench.out / "env.json").write_text(json.dumps(env, indent=1))
        settings = {key: value for key, value in vars(bench).items()
                    if key not in ("out", "work", "loadgen", "config")}
        settings |= {"governors": machine.governors(bench.server_cpus),
                     "estrato_config": Path(bench.config).read_text()}
        (bench.out / "settings.json").write_text(json.dumps(settings, indent=1))
        (bench.out / "runs.jsonl").write_text("")

        started = time.monotonic()
        for db in chosen:
            Target(bench, db).run()
            # A partial report after each database: a full run takes many hours.
            report.Report(bench.out).write()
    except ServerError as error:
        fail(str(error))
    finally:
        shutil.rmtree(bench.work, ignore_errors=True)
    say(f"{(time.monotonic() - started) / 60:.0f} min, {bench.out / 'summary.md'}")


def redraw(args):
    say(report.Report(args.dir).write())


# CI gate


def override(config, values):
    """The text of a configuration with some keys replaced."""
    text = Path(config).read_text()
    for key, value in values.items():
        text, found = re.subn(rf"(?m)^{key}\s*=.*$", lambda _: f"{key} = {value}", text)
        if not found:
            text += f"\n{key} = {value}\n"
    return text


def start_process(binary, work, config, cpus=()):
    """One estrato process on a fresh data directory, with no limit."""
    work = Path(work)
    data = fresh_directory(work / "data")
    port, metrics_port = free_port(), free_port()
    (work / "server.toml").write_text(override(config, {
        "listen": f'"127.0.0.1:{port}"',
        "metrics_listen": f'"127.0.0.1:{metrics_port}"',
        "data_dir": json.dumps(str(data)),
        # `interval`: the disk of a shared runner would set the size of each
        # group commit, and with it the CPU per write.
        "fsync": '"interval"',
        "memtable_mb": setting("GATE_MEMTABLE_MB", GATE_MEMTABLE_MB),
    }))
    argv = [str(Path(binary).resolve()), "--config", str(work / "server.toml")]
    server = Process(argv, port, data, work / "server.log", cpus)
    server.metrics_port = metrics_port
    return server


def exercised(server):
    """Fails a gate whose load never reached the parts of the store it guards."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    url = f"http://127.0.0.1:{server.metrics_port}/metrics"
    with opener.open(url, timeout=10) as response:
        text = response.read().decode()
    for name in ("estrato_compactions_total", "estrato_bloom_negatives_total"):
        match = re.search(rf"(?m)^{name}(?:\{{.*\}})? (\S+)", text)
        if not match or float(match.group(1)) == 0:
            raise ServerError(f"the load of the gate left {name} at zero")


def gate(args):
    keys = setting("GATE_KEYS", 50_000)
    rate = setting("GATE_RATE", 10_000)
    runs = setting("GATE_RUNS", 5)
    duration = setting("GATE_DURATION", 8)
    scenarios = setting("GATE_SCENARIOS", "a,c,absent").split(",")
    server_cpus, load_cpus = machine.default_pinning()
    # Each side reads its own file: a key that only one of them knows would keep
    # the other from starting.
    configs = {"head": ROOT / "estrato.toml",
               "base": Path(args.base_config or ROOT / "estrato.toml")}

    def cpu_per_op(side, work):
        binary = getattr(args, side)
        server = start_process(binary, work, configs[side], server_cpus)
        try:
            common = ["--keys", keys, "--connections", 32]
            result = loadgen(args.loadgen, load_cpus, server, work / "load.json", "load", *common)
            errors = result["errors"]
            costs = {}
            for scenario in scenarios:
                mix = ["run", "--scenario", scenario, *common, "--rate", rate]
                loadgen(args.loadgen, load_cpus, server, work / "w.json", *mix, "--duration", 2)
                result, resources = measure(args.loadgen, load_cpus, server,
                                            work / f"{scenario}.json", *mix,
                                            "--duration", duration)
                errors += result["errors"]
                costs[scenario] = resources["cpu_usec_per_op"]
            if errors:
                raise ServerError(f"{errors} errors from {binary}")
            if side == "head":
                exercised(server)
            return costs
        finally:
            server.stop()

    def publish(text):
        print(text)
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary:
            with open(summary, "a") as out:
                out.write(text + "\n")

    (ROOT / "target").mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as tmp:
        work = Path(tmp)
        costs = {"base": [], "head": []}
        try:
            for k in range(runs):
                # Alternate the order, so a drifting runner hits both alike.
                for side in ("base", "head") if k % 2 == 0 else ("head", "base"):
                    say(f"{side} run {k + 1}")
                    costs[side].append(cpu_per_op(side, work))
        except (ServerError, OSError) as error:
            fail(str(error))

    lines = ["| Scenario | Base CPU µs/op | Head CPU µs/op | Head / base |", "| --- | --- | --- | --- |"]
    worse = []
    for scenario in scenarios:
        base = statistics.median(c[scenario] for c in costs["base"])
        head = statistics.median(c[scenario] for c in costs["head"])
        ratio = head / base
        lines.append(f"| {scenario} | {base:.2f} | {head:.2f} | {ratio:.2f} |")
        if ratio > GATE_LIMIT:
            worse.append(scenario)
    publish("\n".join(lines))
    if worse:
        fail(f"CPU per operation grew more than {GATE_LIMIT - 1:.0%} in: {', '.join(worse)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(required=True)
    command = commands.add_parser("run")
    command.add_argument("--out", required=True)
    command.add_argument("--machine", choices=["local", "cloud"], required=True)
    command.add_argument("--config", default=str(ROOT / "estrato.toml"))
    command.set_defaults(action=run)
    command = commands.add_parser("report")
    command.add_argument("dir", help="directory of a run, under bench/results/raw/")
    command.set_defaults(action=redraw)
    command = commands.add_parser("gate")
    command.add_argument("--base", required=True, help="server binary of the base commit")
    command.add_argument("--head", required=True, help="server binary of this commit")
    command.add_argument("--base-config", help="estrato.toml of the base commit")
    command.add_argument("--loadgen", default=str(ROOT / "target/release/loadgen"))
    command.set_defaults(action=gate)
    args = parser.parse_args()
    args.action(args)


if __name__ == "__main__":
    main()
