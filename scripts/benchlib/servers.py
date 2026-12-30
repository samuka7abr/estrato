"""A server under test, as a plain process (the CI gate) or as a container with
its own CPU and memory limits (`make bench`)."""

import os
import re
import shutil
import socket
import subprocess
import threading
import time
from pathlib import Path

from . import machine
from .machine import read

CGROUP = Path("/sys/fs/cgroup")


class ServerError(Exception):
    pass


class Died(ServerError):
    """The server is gone: out of memory, or a crash."""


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


def thread_work(pid, name):
    """CPU ticks and disk bytes so far of the thread of `pid` with this name, or
    None if it has none."""
    for task in Path(f"/proc/{pid}/task").glob("*"):
        if read(task / "comm") != name:
            continue
        fields = read(task / "stat").rpartition(")")[2].split()
        if not fields:
            continue
        ticks = int(fields[11]) + int(fields[12])
        io = re.findall(r"(?m)^(?:read|write)_bytes: (\d+)", read(task / "io"))
        return [ticks, sum(map(int, io))]
    return None


class Server:
    """What a measurement reads from a running server."""

    port = 0
    pid = 0
    metrics_port = 0
    data = None
    cpus = ()

    def wait_until_ready(self, seconds):
        # Recovery counts: a restart over a large log answers late.
        deadline = time.monotonic() + seconds
        while not ping(self.port):
            if not self.alive() or time.monotonic() > deadline:
                reason = self.death() or "no answer"
                tail = self.log_tail()
                self.stop()
                raise Died(f"{reason}: the server did not answer PING\n{tail}")
            time.sleep(0.05)

    def data_bytes(self):
        total = 0
        for file in self.data.rglob("*"):
            try:
                if file.is_file():
                    total += file.stat().st_size
            except FileNotFoundError:
                pass  # a compaction removed it meanwhile
        return total

    def compaction_work(self):
        """What estrato's compaction thread did so far; None for another server."""
        return thread_work(self.pid, "estrato-compact") if self.pid else None


class Process(Server):
    """One process with no limit, read through /proc."""

    source = "proc"

    def __init__(self, argv, port, data, log, cpus=()):
        self.port, self.data, self.cpus = port, Path(data), list(cpus)
        self.log = Path(log)
        with self.log.open("ab") as out:
            self.process = subprocess.Popen(machine.pinned(self.cpus, argv),
                                            stdout=out, stderr=out)
        # `taskset` replaces itself with the server, which keeps the pid.
        self.pid = self.process.pid
        self.wait_until_ready(20)

    def _status(self, field):
        match = re.search(rf"(?m)^{field}:\s+(\d+) kB", read(f"/proc/{self.process.pid}/status"))
        return int(match.group(1)) * 1024 if match else 0

    def cpu_usec(self):
        fields = read(f"/proc/{self.process.pid}/stat").rpartition(")")[2].split()
        return (int(fields[11]) + int(fields[12])) * 1_000_000 // os.sysconf("SC_CLK_TCK")

    def memory(self):
        """Anonymous and file bytes, never added together."""
        return self._status("RssAnon"), self._status("RssFile")

    def peak(self):
        return self._status("VmHWM")

    def written_bytes(self):
        return process_written(self.process.pid)

    def alive(self):
        return self.process.poll() is None

    def death(self):
        code = self.process.poll()
        return None if code is None else f"exit status {code}"

    def log_tail(self):
        return self.log.read_text(errors="replace")[-2000:]

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()


def process_written(pid):
    match = re.search(r"(?m)^write_bytes: (\d+)", read(f"/proc/{pid}/io"))
    return int(match.group(1)) if match else 0


def docker(*args, check=True):
    result = subprocess.run(["docker", *map(str, args)], capture_output=True, text=True)
    if check and result.returncode:
        raise ServerError(f"docker {args[0]} failed: {result.stderr.strip()[-2000:]}")
    return result.stdout.strip()


def cgroup_dirs(pid):
    """The directories of a process for memory and CPU accounting, v2 or v1."""
    paths = {}
    for line in read(f"/proc/{pid}/cgroup").splitlines():
        _, controllers, path = line.split(":", 2)
        for controller in controllers.split(","):
            paths[controller] = path.lstrip("/")
    if (CGROUP / "cgroup.controllers").exists():
        directory = CGROUP / paths.get("", "")
        return 2, directory, directory
    return 1, CGROUP / "memory" / paths["memory"], CGROUP / "cpuacct" / paths["cpuacct"]


def stat_file(path):
    return dict(line.split() for line in read(path).splitlines())


class Container(Server):
    """A container on the host network, limited like every other one: the same
    CPUs, the same memory, no swap, the data on a directory of this disk."""

    source = "cgroup"

    def __init__(self, name, image, argv, port, data, conf, log, cpus=(), memory=None,
                 ready_seconds=900):
        self.name, self.port, self.data, self.log = name, port, Path(data), Path(log)
        self.cpus = list(cpus)
        docker("rm", "-f", name, check=False)
        # Run as the caller: the data stays removable and /proc stays readable.
        options = ["--name", name, "--network", "host", "--user", f"{os.getuid()}:{os.getgid()}",
                   "-v", f"{self.data.resolve()}:/data:Z", "-v", f"{Path(conf).resolve()}:/conf:ro,Z"]
        if cpus:
            options += ["--cpuset-cpus", ",".join(map(str, cpus))]
        if memory:
            options += ["--memory", memory, "--memory-swap", memory]
        docker("run", "-d", *options, "--entrypoint", argv[0], image, *argv[1:])
        self.stopped = False
        self.pid = int(docker("inspect", "-f", "{{.State.Pid}}", name) or 0)
        self.version = 2
        self.memory_dir = self.cpu_dir = None
        if self.pid:
            try:
                self.version, self.memory_dir, self.cpu_dir = cgroup_dirs(self.pid)
            except (KeyError, ValueError):
                pass  # already dead: `wait_until_ready` says why
        self.wait_until_ready(ready_seconds)

    def cpu_usec(self):
        if self.version == 2:
            return int(stat_file(self.cpu_dir / "cpu.stat").get("usage_usec", 0))
        return int(read(self.cpu_dir / "cpuacct.usage", "0")) // 1000

    def memory(self):
        stat = stat_file(self.memory_dir / "memory.stat")
        anon, file = ("anon", "file") if self.version == 2 else ("total_rss", "total_cache")
        return int(stat.get(anon, 0)), int(stat.get(file, 0))

    def peak(self):
        name = "memory.peak" if self.version == 2 else "memory.max_usage_in_bytes"
        return int(read(self.memory_dir / name, "0"))

    def written_bytes(self):
        procs = read(self.cpu_dir / "cgroup.procs").split()
        return sum(process_written(pid) for pid in procs)

    def _state(self):
        text = docker("inspect", "-f", "{{.State.Running}} {{.State.OOMKilled}} {{.State.ExitCode}}",
                      self.name, check=False)
        return text.split() if text else ["false", "false", "?"]

    def alive(self):
        return self._state()[0] == "true"

    def death(self):
        running, oom, code = self._state()
        if running == "true":
            return None
        return "out of memory" if oom == "true" else f"exit status {code}"

    def log_tail(self):
        result = subprocess.run(["docker", "logs", "--tail", "40", self.name],
                                capture_output=True, text=True)
        return (result.stdout + result.stderr)[-2000:]

    def stop(self):
        if self.stopped:
            return
        self.stopped = True
        with self.log.open("a") as out:
            out.write(self.log_tail())
        docker("stop", "-t", "30", self.name, check=False)
        docker("rm", "-f", self.name, check=False)


class Sampler(threading.Thread):
    """Memory, temperature and clock, every `interval` seconds."""

    def __init__(self, server, interval=1):
        super().__init__(daemon=True)
        self.server = server
        self.interval = interval
        self.samples = []
        self.done = threading.Event()

    def run(self):
        start = time.monotonic()
        last = False
        while not last:
            # One more sample after `finish`, so a short run has two.
            last = self.done.wait(self.interval if self.samples else 0)
            anon, file = self.server.memory()
            if not anon and not file:
                continue  # the server died and took its counters with it
            self.samples.append({
                "second": round(time.monotonic() - start),
                "unix": time.time(),
                "compaction_work": self.server.compaction_work(),
                "anon": anon,
                "file": file,
                "temperature_c": machine.temperature_c(),
                "frequency_mhz": machine.frequency_mhz(self.server.cpus),
            })

    def finish(self):
        self.done.set()
        self.join()
        return self.samples


def fresh_directory(path):
    shutil.rmtree(path, ignore_errors=True)
    Path(path).mkdir(parents=True)
    return Path(path)
