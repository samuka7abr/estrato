#!/usr/bin/env python3
"""Benchmark harness. Standard library only.

`bench.py run` measures the server and draws the charts (`make bench`).
`bench.py gate` compares the CPU per operation of two server binaries (CI).

Settings come from environment variables, so `make bench KEYS=100000` works.
"""

import argparse
import json
import os
import random
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
KEY_BYTES = 16
GATE_LIMIT = 1.20


def setting(name, default, quick=None):
    """An environment variable, typed like its default."""
    if quick is not None and os.environ.get("QUICK") == "1":
        default = quick
    value = os.environ.get(name)
    return default if value in (None, "") else type(default)(value)


def fail(message):
    sys.exit(f"bench: {message}")


# Machine


def read(path, default=""):
    try:
        return Path(path).read_text().strip()
    except OSError:
        return default


def parse_cpus(text):
    """`0-3,8` as a list."""
    cpus = []
    for part in filter(None, text.split(",")):
        first, _, last = part.partition("-")
        cpus.extend(range(int(first), int(last or first) + 1))
    return cpus


def default_pinning():
    """Server and generator on separate physical cores; on a hybrid CPU the
    server takes the performance cores."""
    allowed = os.sched_getaffinity(0)
    fast = set(parse_cpus(read("/sys/devices/cpu_core/cpus"))) & allowed
    slow = set(parse_cpus(read("/sys/devices/cpu_atom/cpus"))) & allowed
    if fast and slow:
        return sorted(fast), sorted(slow)
    cores = {}
    for cpu in sorted(allowed):
        siblings = read(f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list")
        cores.setdefault(siblings or str(cpu), []).append(cpu)
    cores = list(cores.values())
    if len(cores) < 2:
        return [], []
    half = len(cores) // 2
    return sum(cores[:half], []), sum(cores[half:], [])


def pinned(cpus, command):
    if not cpus or not shutil.which("taskset"):
        return command
    return ["taskset", "-c", ",".join(map(str, cpus)), *command]


def throttle_count(cpus):
    return sum(
        int(read(f"/sys/devices/system/cpu/cpu{cpu}/thermal_throttle/core_throttle_count", "0"))
        for cpu in cpus
    )


def temperature_c():
    temps = [int(read(p, "0")) for p in Path("/sys/class/thermal").glob("thermal_zone*/temp")]
    return max(temps) / 1000 if temps else None


def frequency_mhz(cpus):
    paths = (f"/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq" for cpu in cpus)
    values = [int(v) for v in map(read, paths) if v]
    return sum(values) / len(values) / 1000 if values else None


def cgroup_prefix(memory_max):
    """The command that puts the server in its own cgroup, or why it cannot."""
    if not Path("/sys/fs/cgroup/cgroup.controllers").exists():
        return None, "cgroup v2 is not mounted at /sys/fs/cgroup"
    if not shutil.which("systemd-run"):
        return None, "systemd-run is not installed"
    for scope in ([["--user"], []] if os.geteuid() == 0 else [["--user"]]):
        command = ["systemd-run", *scope, "--scope", "--quiet",
                   "-p", f"MemoryMax={memory_max}", "-p", "MemorySwapMax=0"]
        probe = subprocess.run([*command, "--", "true"], capture_output=True, text=True)
        if probe.returncode == 0:
            return command, ""
    return None, f"systemd-run failed: {probe.stderr.strip()}"


# Server


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def ping(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=1) as s:
            s.sendall(b"*1\r\n$4\r\nPING\r\n")
            return s.recv(16).startswith(b"+PONG")
    except OSError:
        return False


class ServerError(Exception):
    pass


class Server:
    """One server process on a fresh data directory."""

    def __init__(self, binary, work, config, fsync, cpus=(), cgroup=None, log=None):
        self.work = Path(work)
        self.data = self.work / "data"
        self.cpus = list(cpus)
        self.port = free_port()
        shutil.rmtree(self.data, ignore_errors=True)
        self.data.mkdir(parents=True)

        text = Path(config).read_text()
        for key, value in {
            "listen": f'"127.0.0.1:{self.port}"',
            "metrics_listen": f'"127.0.0.1:{free_port()}"',
            "data_dir": json.dumps(str(self.data)),
            "fsync": f'"{fsync}"',
        }.items():
            text, found = re.subn(rf"(?m)^{key}\s*=.*$", lambda _: f"{key} = {value}", text)
            if not found:
                text += f"\n{key} = {value}\n"
        (self.work / "server.toml").write_text(text)

        command = pinned(self.cpus, [str(Path(binary).resolve()), "--config",
                                     str(self.work / "server.toml")])
        self.unit = None
        if cgroup:
            self.unit = f"estrato-bench-{os.getpid()}-{random.randrange(1 << 30)}"
            command = [*cgroup, f"--unit={self.unit}", "--", *command]
        self.log = Path(log or self.work / "server.log")
        with self.log.open("ab") as out:
            self.process = subprocess.Popen(command, stdout=out, stderr=out)
        self._wait_until_ready()
        self.cgroup = self._find_cgroup()

    def _wait_until_ready(self, seconds=20):
        deadline = time.monotonic() + seconds
        while not ping(self.port):
            if self.process.poll() is not None or time.monotonic() > deadline:
                self.stop()
                tail = self.log.read_text(errors="replace")[-2000:]
                raise ServerError(f"the server did not answer PING:\n{tail}")
            time.sleep(0.05)

    def _find_cgroup(self):
        if not self.unit:
            return None
        for line in read(f"/proc/{self.process.pid}/cgroup").splitlines():
            if line.startswith("0::") and self.unit in line:
                return Path("/sys/fs/cgroup" + line[3:])
        self.stop()
        raise ServerError("the server is not in the cgroup that was asked for")

    @property
    def source(self):
        return "cgroup" if self.cgroup else "proc"

    def _proc_status(self, field):
        match = re.search(rf"(?m)^{field}:\s+(\d+) kB", read(f"/proc/{self.process.pid}/status"))
        return int(match.group(1)) * 1024 if match else 0

    def _cgroup_stat(self, name):
        return dict(line.split() for line in read(self.cgroup / name).splitlines())

    def cpu_usec(self):
        if self.cgroup:
            return int(self._cgroup_stat("cpu.stat")["usage_usec"])
        fields = read(f"/proc/{self.process.pid}/stat").rpartition(")")[2].split()
        return (int(fields[11]) + int(fields[12])) * 1_000_000 // os.sysconf("SC_CLK_TCK")

    def memory(self):
        """Anonymous and file bytes, never added together."""
        if self.cgroup:
            stat = self._cgroup_stat("memory.stat")
            return int(stat["anon"]), int(stat["file"])
        return self._proc_status("RssAnon"), self._proc_status("RssFile")

    def peak(self):
        """Highest total since the server started."""
        if self.cgroup:
            return int(read(self.cgroup / "memory.peak", "0"))
        return self._proc_status("VmHWM")

    def written_bytes(self):
        """Bytes sent to the disk. `io.stat` needs a controller that user
        sessions do not get, so this is the process accounting."""
        match = re.search(r"(?m)^write_bytes: (\d+)", read(f"/proc/{self.process.pid}/io"))
        return int(match.group(1)) if match else None

    def data_bytes(self):
        return sum(f.stat().st_size for f in self.data.rglob("*") if f.is_file())

    def alive(self):
        return self.process.poll() is None

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()


class Sampler(threading.Thread):
    """Memory, temperature and clock, once a second."""

    def __init__(self, server):
        super().__init__(daemon=True)
        self.server = server
        self.samples = []
        self.done = threading.Event()

    def run(self):
        start = time.monotonic()
        last = False
        while not last:
            # One more sample after `finish`, so a short run has two.
            last = self.done.wait(1 if self.samples else 0)
            anon, file = self.server.memory()
            self.samples.append({
                "second": round(time.monotonic() - start),
                "anon": anon,
                "file": file,
                "temperature_c": temperature_c(),
                "frequency_mhz": frequency_mhz(self.server.cpus),
            })

    def finish(self):
        self.done.set()
        self.join()
        return self.samples


# Measurement


def loadgen(binary, cpus, server, out, *args):
    command = [str(binary), *map(str, args), "--addr", f"127.0.0.1:{server.port}", "--out", str(out)]
    result = subprocess.run(pinned(cpus, command), capture_output=True, text=True)
    if result.returncode or not server.alive():
        raise ServerError(f"loadgen or server failed: {result.stderr.strip()[-2000:]}")
    return json.loads(Path(out).read_text())


def measure(binary, cpus, server, out, *args):
    """One loadgen execution and what the server used during it."""
    sampler = Sampler(server)
    cpu, written = server.cpu_usec(), server.written_bytes()
    throttled = throttle_count(server.cpus)
    sampler.start()
    try:
        report = loadgen(binary, cpus, server, out, *args)
        cpu = server.cpu_usec() - cpu
    finally:
        samples = sampler.finish()
    now_written = server.written_bytes()
    resources = {
        "source": server.source,
        "cpu_usec": cpu,
        "cpu_usec_per_op": cpu / report["operations"] if report["operations"] else None,
        "anon_max": max(s["anon"] for s in samples),
        "file_max": max(s["file"] for s in samples),
        "memory_peak": server.peak(),
        "write_bytes": None if written is None else now_written - written,
        "thermal_throttle_events": throttle_count(server.cpus) - throttled,
        "samples": samples,
    }
    Path(out).with_suffix(".resources.json").write_text(json.dumps(resources, indent=1))
    return report, resources


# Summary and charts


def spread(values):
    values = [v for v in values if v is not None]
    if not values:
        return None
    return statistics.median(values), min(values), max(values)


def cell(value, digits=0):
    if value is None:
        return "-"
    median, low, high = value
    if low == high:
        return f"{median:,.{digits}f}"
    return f"{median:,.{digits}f} ({low:,.{digits}f} to {high:,.{digits}f})"


def chart(title, bars):
    """Horizontal bars of medians, with a line from minimum to maximum."""
    width, label, row = 760, 180, 26
    top = max(high for _, (_, _, high) in bars) or 1
    scale = (width - label - 100) / top
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" '
        f'height="{50 + row * len(bars)}" font-family="sans-serif" font-size="12">',
        '<rect width="100%" height="100%" fill="white"/>',
        f'<text x="10" y="22" font-size="15" font-weight="bold">{title}</text>',
    ]
    for i, (name, (median, low, high)) in enumerate(bars):
        y = 40 + i * row
        out += [
            f'<text x="{label - 8}" y="{y + 13}" text-anchor="end">{name}</text>',
            f'<rect x="{label}" y="{y}" width="{median * scale:.1f}" height="18" fill="#3b6ea8"/>',
            f'<line x1="{label + low * scale:.1f}" x2="{label + high * scale:.1f}" '
            f'y1="{y + 9}" y2="{y + 9}" stroke="#111" stroke-width="2"/>',
            f'<text x="{label + high * scale + 6:.1f}" y="{y + 13}">{median:,.1f}</text>',
        ]
    return "\n".join([*out, "</svg>\n"])


def summarize(out, header, runs, notes):
    """`runs` maps a scenario name to its list of (report, resources, rate)."""
    lines = [
        "# Benchmark summary", "", header, "",
        "Median of the valid runs, with minimum and maximum. A run with errors or "
        "thermal throttling is left out.", "",
        "| Run | Runs | ops/s | CPU µs/op | p50 µs | p99 µs | p99.9 µs | Max µs | anon MiB | Note |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    charts = {"throughput": [], "cpu": [], "p99": []}
    for name, results in runs.items():
        valid = [(rep, res, rate) for rep, res, rate in results
                 if not rep["errors"] and not res["thermal_throttle_events"]]
        errors = sum(rep["errors"] for rep, _, _ in results)
        hot = sum(1 for _, res, _ in results if res["thermal_throttle_events"])
        note = []
        if errors:
            note.append(f"{errors} errors")
        if hot:
            note.append(f"{hot} throttled")
        if any(rate and rep["throughput_ops_s"] < 0.99 * rate for rep, _, rate in valid):
            note.append("saturated: latency is not at the target rate")
        ops = spread(rep["throughput_ops_s"] for rep, _, _ in valid)
        cpu = spread(res["cpu_usec_per_op"] for _, res, _ in valid)
        latency = {q: spread(rep["latency_us"][q] for rep, _, _ in valid)
                   for q in ("p50", "p99", "p999", "max")}
        anon = spread(res["anon_max"] / 2**20 for _, res, _ in valid)
        lines.append("| " + " | ".join([
            name, f"{len(valid)}/{len(results)}", cell(ops), cell(cpu, 2),
            *(cell(latency[q]) for q in latency), cell(anon), ", ".join(note),
        ]) + " |")
        fixed_rate = any(rate for _, _, rate in results)
        if ops and not fixed_rate:
            charts["throughput"].append((name, ops))
        if cpu and fixed_rate:
            charts["cpu"].append((name, cpu))
        if latency["p99"] and fixed_rate:
            charts["p99"].append((name, latency["p99"]))

    titles = {"throughput": "Maximum throughput, ops/s", "cpu": "CPU per operation, µs",
              "p99": "p99 latency at the target rate, µs"}
    drawn = []
    for key, bars in charts.items():
        if bars:
            (out / f"{key}.svg").write_text(chart(titles[key], bars))
            drawn.append(f"![{titles[key]}]({key}.svg)")
    (out / "summary.md").write_text("\n".join([*lines, "", *notes, "", *drawn]) + "\n")


# make bench


def run(args):
    keys = setting("KEYS", 1_000_000, quick=100_000)
    value_size = setting("VALUE_SIZE", 512)
    connections = setting("CONNECTIONS", 64)
    rate = setting("RATE", 20_000, quick=10_000)
    runs = setting("RUNS", 5, quick=1)
    duration = setting("DURATION", 60, quick=10)
    max_duration = setting("MAX_DURATION", 30, quick=10)
    warmup = setting("WARMUP", 300, quick=5)
    fsync = setting("FSYNC", "always")
    memory_max = setting("MEMORY_MAX", "2G")
    scenarios = setting("SCENARIOS", "a,b,c").split(",")
    distributions = setting("DISTRIBUTIONS", "zipfian,uniform").split(",")
    m6_single_keys = setting("M6_KEYS", 5_000, quick=1_000)
    server_bin = setting("SERVER", str(ROOT / "target/release/estrato-server"))
    loadgen_bin = setting("LOADGEN", str(ROOT / "target/release/loadgen"))
    work = Path(setting("BENCH_DATA", str(ROOT / "target/bench-data")))

    server_cpus, load_cpus = default_pinning()
    server_cpus = parse_cpus(setting("SERVER_CPUS", "")) or server_cpus
    load_cpus = parse_cpus(setting("LOAD_CPUS", "")) or load_cpus

    # Numbers from the local machine are the official ones: refuse to produce
    # them under conditions that would make them wrong.
    official = args.machine == "local" and os.environ.get("QUICK") != "1"
    governors = {read(f"/sys/devices/system/cpu/cpu{c}/cpufreq/scaling_governor", "unknown")
                 for c in server_cpus or os.sched_getaffinity(0)}
    if official and governors != {"performance"} and not setting("ANY_GOVERNOR", 0):
        fail(f"the CPU governor is {', '.join(sorted(governors))}, not performance.\n"
             "Run `sudo cpupower frequency-set -g performance` "
             "(or `powerprofilesctl set performance`), or pass ANY_GOVERNOR=1.")
    cgroup, problem = cgroup_prefix(memory_max)
    if not cgroup:
        if official and not setting("NO_CGROUP", 0):
            fail(f"cannot limit the server with a cgroup: {problem}. Pass NO_CGROUP=1 to "
                 "measure without a memory limit.")
        print(f"bench: no cgroup ({problem}); reading /proc and not limiting memory")

    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    work.mkdir(parents=True, exist_ok=True)
    env = subprocess.run([str(ROOT / "scripts/bench-env.sh"), str(work)],
                         check=True, capture_output=True, text=True).stdout
    (out / "env.json").write_text(env)
    settings = {
        "machine": args.machine, "keys": keys, "value_size": value_size,
        "connections": connections, "rate": rate, "runs": runs, "duration": duration,
        "max_duration": max_duration, "warmup": warmup, "fsync": fsync,
        "memory_max": memory_max if cgroup else None, "server_cpus": server_cpus,
        "load_cpus": load_cpus, "governors": sorted(governors),
        "cgroup": bool(cgroup), "config": Path(args.config).read_text(),
    }
    (out / "settings.json").write_text(json.dumps(settings, indent=1))

    def start(name):
        return Server(server_bin, work, args.config, fsync, server_cpus, cgroup,
                      log=out / f"{name}.log")

    def record(server, name, k, target, *lg_args):
        print(f"bench: {name} run {k}", flush=True)
        report, resources = measure(loadgen_bin, load_cpus, server,
                                    out / f"estrato-{name}-run{k}.json", *lg_args)
        results.setdefault(name, []).append((report, resources, target))
        return report, resources

    results, notes = {}, []
    dataset = ["--keys", keys, "--value-size", value_size]
    logical = keys * (KEY_BYTES + value_size)
    try:
        single = None
        if fsync == "always":
            server = start("m6")
            try:
                single, _ = record(server, "load-1-connection", 1, 0, "load", "--keys",
                                   m6_single_keys, "--value-size", value_size,
                                   "--connections", 1)
            finally:
                server.stop()

        server = start("server")
        try:
            load, resources = record(server, "load", 1, 0, "load", *dataset,
                                     "--connections", connections)
            if load["errors"]:
                fail(f"the ingest had {load['errors']} errors")
            if resources["write_bytes"]:
                notes.append(f"- Ingest wrote {resources['write_bytes'] / logical:.2f} bytes "
                             "to disk per byte of key and value.")
            notes.append(f"- Data directory after the ingest: {server.data_bytes() / logical:.2f} "
                         "bytes per live byte.")
            if single and single["throughput_ops_s"]:
                ratio = load["throughput_ops_s"] / single["throughput_ops_s"]
                notes.append(f"- M6: {connections} connections write {ratio:.1f}x as fast as one "
                             "(target: at least 5x).")

            for scenario in scenarios:
                for distribution in distributions:
                    name = f"{scenario}-{distribution}"
                    mix = ["run", "--scenario", scenario, "--distribution", distribution,
                           *dataset, "--connections", connections]
                    print(f"bench: {name} warmup, {warmup} s", flush=True)
                    if warmup:
                        loadgen(loadgen_bin, load_cpus, server, work / "warmup.json",
                                *mix, "--rate", rate, "--duration", warmup)
                    for k in range(1, runs + 1):
                        record(server, name, k, rate, *mix, "--rate", rate,
                               "--duration", duration)
                    for k in range(1, runs + 1):
                        record(server, f"{name}-max", k, 0, *mix, "--duration", max_duration)
        finally:
            server.stop()
    except ServerError as error:
        fail(str(error))

    header = (f"Machine: **{args.machine}**{' (provisional)' if args.machine != 'local' else ''}. "
              f"{keys:,} keys of {KEY_BYTES} bytes with {value_size}-byte values, "
              f"{connections} connections, fsync `{fsync}`, target rate {rate:,}/s, "
              + (f"memory limit {memory_max}." if cgroup else "no memory limit."))
    summarize(out, header, results, notes)
    shutil.rmtree(work, ignore_errors=True)
    print(f"bench: {out / 'summary.md'}")


# CI gate


def gate(args):
    keys = setting("GATE_KEYS", 50_000)
    rate = setting("GATE_RATE", 10_000)
    runs = setting("GATE_RUNS", 5)
    duration = setting("GATE_DURATION", 8)
    scenarios = setting("GATE_SCENARIOS", "a,c").split(",")
    server_cpus, load_cpus = default_pinning()
    config = ROOT / "estrato.toml"

    def cpu_per_op(binary, work):
        # `interval`: the disk of a shared runner would set the size of each
        # group commit, and with it the CPU per write.
        server = Server(binary, work, config, "interval", server_cpus)
        try:
            common = ["--keys", keys, "--connections", 32]
            report = loadgen(args.loadgen, load_cpus, server, work / "load.json", "load", *common)
            errors = report["errors"]
            costs = {}
            for scenario in scenarios:
                mix = ["run", "--scenario", scenario, *common, "--rate", rate]
                loadgen(args.loadgen, load_cpus, server, work / "w.json", *mix, "--duration", 2)
                report, resources = measure(args.loadgen, load_cpus, server,
                                            work / f"{scenario}.json", *mix,
                                            "--duration", duration)
                errors += report["errors"]
                costs[scenario] = resources["cpu_usec_per_op"]
            if errors:
                raise ServerError(f"{errors} errors from {binary}")
            return costs
        finally:
            server.stop()

    def report(text):
        print(text)
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary:
            with open(summary, "a") as out:
                out.write(text + "\n")

    with tempfile.TemporaryDirectory(dir=ROOT / "target") as tmp:
        work = Path(tmp)
        try:
            Server(args.base, work, config, "interval").stop()
        except (ServerError, OSError) as error:
            report("Performance gate skipped: the base commit has no server that answers.")
            print(error)
            return

        costs = {"base": [], "head": []}
        try:
            for k in range(runs):
                # Alternate the order, so a drifting runner hits both alike.
                for side in ("base", "head") if k % 2 == 0 else ("head", "base"):
                    print(f"bench: {side} run {k + 1}", flush=True)
                    costs[side].append(cpu_per_op(getattr(args, side), work))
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
    report("\n".join(lines))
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
    command = commands.add_parser("gate")
    command.add_argument("--base", required=True, help="server binary of the base commit")
    command.add_argument("--head", required=True, help="server binary of this commit")
    command.add_argument("--loadgen", default=str(ROOT / "target/release/loadgen"))
    command.set_defaults(action=gate)
    args = parser.parse_args()
    args.action(args)


if __name__ == "__main__":
    main()
