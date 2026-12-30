#!/usr/bin/env python3
# One-off harness for cgroup v1, where `make bench` cannot read memory. The paths are the ones used.
"""One-off M5 harness: server under a cgroup v1 memory limit, fixed-rate load,
per-second p99 split by whether a compaction was running."""
import argparse, json, os, shutil, signal, subprocess, time, urllib.request, statistics

ap = argparse.ArgumentParser()
ap.add_argument("--server", required=True)
ap.add_argument("--loadgen", default="/home/user/estrato/target/release/loadgen")
ap.add_argument("--keys", type=int, default=3_000_000)
ap.add_argument("--memory", default="256M", help="0 = no limit")
ap.add_argument("--rate", type=int, default=20000)
ap.add_argument("--duration", type=int, default=120)
ap.add_argument("--dist", default="zipfian")
ap.add_argument("--scenario", default="a")
ap.add_argument("--extra", default="", help="toml lines")
ap.add_argument("--data", default="/var/tmp/m5/data")
ap.add_argument("--seed-data", default="/var/tmp/m5/seed")
ap.add_argument("--label", default="run")
ap.add_argument("--server-cpus", default="0,1")
ap.add_argument("--load-cpus", default="2,3")
ap.add_argument("--out", default="/tmp/m5/out")
a = ap.parse_args()
os.makedirs(a.out, exist_ok=True)
CG = "/sys/fs/cgroup/memory/m5"

def toml(data):
    open("/tmp/m5/conf.toml", "w").write(
        f'listen="127.0.0.1:6390"\nmetrics_listen="127.0.0.1:9190"\ndata_dir="{data}"\n'
        + a.extra.replace(";", "\n") + "\n")

def cg(limit):
    os.makedirs(CG, exist_ok=True)
    try:
        open(CG + "/memory.force_empty", "w").write("0")
    except OSError:
        pass
    v = "-1" if limit == "0" else str(int(limit[:-1]) * (1 << 20))
    open(CG + "/memory.limit_in_bytes", "w").write(v)
    open(CG + "/memory.max_usage_in_bytes", "w").write("0")

def drop():
    os.sync()
    open("/proc/sys/vm/drop_caches", "w").write("3")

def start(data):
    toml(data)
    def enter():
        open(CG + "/cgroup.procs", "w").write(str(os.getpid()))
    p = subprocess.Popen(["taskset", "-c", a.server_cpus, a.server, "--config", "/tmp/m5/conf.toml"],
                         preexec_fn=enter, stderr=open(f"{a.out}/{a.label}.server.log", "w"))
    for _ in range(600):
        try:
            metrics(); return p
        except OSError:
            if p.poll() is not None: raise SystemExit("server died")
            time.sleep(0.05)
    raise SystemExit("no server")

def metrics():
    text = urllib.request.urlopen("http://127.0.0.1:9190/metrics", timeout=30).read().decode()
    out = {}
    for line in text.splitlines():
        if line and not line.startswith("#"):
            k, v = line.rsplit(" ", 1); out[k] = float(v)
    return out

def gen(*args, out):
    return ["taskset", "-c", a.load_cpus, a.loadgen, *args, "--addr", "127.0.0.1:6390",
            "--keys", str(a.keys), "--out", out]

cg("0")
if not os.path.exists(a.seed_data):
    os.makedirs(os.path.dirname(a.seed_data), exist_ok=True)
    p = start(a.seed_data)
    t = time.time()
    subprocess.run(gen("load", "--connections", "64", out=f"{a.out}/load.json"), check=True)
    print("load secs", round(time.time() - t))
    time.sleep(5)
    while True:
        m = metrics(); c = m["estrato_compactions_total"]
        time.sleep(15)
        if metrics()["estrato_compactions_total"] == c: break
    p.send_signal(signal.SIGTERM); p.wait()
shutil.rmtree(a.data, ignore_errors=True)
subprocess.run(["cp", "-a", a.seed_data, a.data], check=True)
drop()
cg(a.memory)
p = start(a.data)
lg = subprocess.Popen(gen("run", "--scenario", a.scenario, "--distribution", a.dist, "--rate", str(a.rate),
                          "--duration", str(a.duration), "--connections", "64", out=f"{a.out}/{a.label}.json"))
t0 = time.time()
polls = []
anon = 0
anon_series = []
while lg.poll() is None:
    try:
        m = metrics(); now = time.time() - t0
        polls.append((now, m))
        anon = max(anon, m.get('estrato_resident_memory_bytes{kind="anon"}', 0))
        anon_series.append((now, m.get('estrato_resident_memory_bytes{kind="anon"}', 0)))
    except OSError:
        pass
    time.sleep(0.25 if a.duration < 600 else 1.0)
first, last = polls[0][1], polls[-1][1]
peak = int(open(CG + "/memory.max_usage_in_bytes").read())
p.send_signal(signal.SIGTERM); p.wait()
json.dump(polls, open(f"{a.out}/{a.label}.polls.json", "w"))
r = json.load(open(f"{a.out}/{a.label}.json"))

def intervals(count, secs):
    out = []; prev = polls[0]
    for now, m in polls[1:]:
        if m[count] > prev[1][count]:
            out.append((now - (m[secs] - prev[1][secs]), now))
        prev = (now, m)
    return out

comp = intervals("estrato_compactions_total", "estrato_compaction_seconds_total")
flush = intervals("estrato_flushes_total", "estrato_flush_seconds_total")
during, outside = [], []
for s in r["timeline"][3:]:
    lo, hi = s["second"], s["second"] + 1
    inside = any(lo < e and hi > b for b, e in comp)
    (during if inside else outside).append(s["p99_us"])
def med(x): return round(statistics.median(x)) if x else None
def mean(x): return round(statistics.fmean(x)) if x else None
def d(k): return round(last[k] - first[k], 2)
L = r["latency_us"]
print(f'{a.label}: ops {r["operations"]} err {r["errors"]} p50 {L["p50"]} p99 {L["p99"]} p999 {L["p999"]} max {L["max"]}')
print(f'  compaction secs {d("estrato_compaction_seconds_total")} n={d("estrato_compactions_total")}  '
      f'flushes {d("estrato_flushes_total")}  stall_s {d("estrato_write_stall_seconds_total")} '
      f'anon_max {anon/2**20:.0f}MiB peak {peak/2**20:.0f}MiB tables {last["estrato_sstables"]:.0f}')
print(f'  per-second p99 during compaction: n={len(during)} median {med(during)} mean {mean(during)} | '
      f'outside: n={len(outside)} median {med(outside)} mean {mean(outside)}'
      + (f' | ratio {med(during)/med(outside):.1f}x' if during and outside else ""))
def window(lo, hi):
    v = [x for t, x in anon_series if lo * 60 <= t < hi * 60]
    return (statistics.median(v) / 2**20, max(v) / 2**20) if v else None
if a.duration >= 3600:
    print("  anon MiB (median, max) min 15-20:", window(15, 20), " min 55-60:", window(55, 60), " all 15-60:", window(15, 60))
    print("  disk bytes", subprocess.run(["du", "-sb", a.data], capture_output=True, text=True).stdout.split()[0],
          " oom_kill", open(CG + "/memory.oom_control").read().split()[-1], " misses", r["misses"], " ops/s", round(r["throughput_ops_s"]))
