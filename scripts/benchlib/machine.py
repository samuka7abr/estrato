"""What the benchmark reads from the machine: CPUs, governor, temperature."""

import os
import shutil
from pathlib import Path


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


def governors(cpus):
    return sorted({
        read(f"/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor", "unknown")
        for cpu in cpus or os.sched_getaffinity(0)
    })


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


def evict_page_cache(directory):
    """Flushes and drops the cached pages of every file, so that a restarted
    server reads them from the disk and under its own memory limit. Needs no
    privilege, unlike dropping the cache of the whole machine."""
    for path in Path(directory).rglob("*"):
        if path.is_file():
            fd = os.open(path, os.O_RDONLY)
            try:
                os.fsync(fd)
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            finally:
                os.close(fd)
