"""summary.md and the charts, from the files a run left behind. It reads only
the directory, so an interrupted benchmark can still be reported."""

import bisect
import json
import statistics
from pathlib import Path

from . import charts
from .databases import budget, comparator_cache, outside_cache, parse_size, table_metadata

MIB = 2**20
# A fixed-rate run whose requests left later than this measures the generator.
LATE_US = 1_000
# A generator thread this busy may be what limits the throughput.
BUSY = 0.9
# Seconds of each kind that a p99 comparison needs.
M5_SECONDS = 10
MIXES = ("a-", "b-", "c-", "absent-")
# What a comparison with each database allows to be said (docs/REQUIREMENTS.md).
CLAIMS = {
    "redis": ("Redis", "Redis, with its AOF, keeps the whole dataset in RAM, under a limit of its "
              "own, and estrato keeps it on disk. This says how much RAM the design on disk saves "
              "and what it costs in latency. Using less memory than Redis proves nothing about "
              "Rust."),
    "kvrocks": ("Kvrocks", "The Redis protocol over RocksDB, a mature engine with the same design, "
                "under the same limits. This says how close estrato gets to it. Lower throughput "
                "than Kvrocks is expected."),
    "pebble": ("Pebble", "An LSM tree in Go behind the thin RESP server of this repository, under "
               "the same limits. The difference mixes language, algorithm and maturity: the claim "
               "is that estrato spends more or less on this load, never that Rust is some times "
               "better than Go. Pebble's Get does not use the bloom filters of its last level, "
               "so an absent key costs it a block read and the `absent` rows favour estrato."),
}


def load_records(out):
    """The index of runs, each with its loadgen report and resources."""
    records = []
    for line in (out / "runs.jsonl").read_text().splitlines():
        record = json.loads(line)
        if record.get("file"):
            record["report"] = json.loads((out / f"{record['file']}.json").read_text())
            resources = out / f"{record['file']}.resources.json"
            record["resources"] = json.loads(resources.read_text()) if resources.exists() else None
        records.append(record)
    return records


def valid(record):
    resources = record.get("resources")
    return ("report" in record and not record["report"]["errors"]
            and not (resources and resources["thermal_throttle_events"]))


def held_rate(record):
    """Whether the server kept up, so that CPU and latency compare."""
    return valid(record) and throughput(record) >= 0.99 * record["rate"]


def against(ours, theirs, digits=0):
    """`ours / theirs (ratio)` of two medians."""
    if not (ours and theirs and theirs[0]):
        return "-"
    return f"{ours[0]:,.{digits}f} / {theirs[0]:,.{digits}f} ({ours[0] / theirs[0]:.2f}x)"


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


def metric(records, pick):
    return spread(pick(r) for r in records if valid(r))


def throughput(r):
    return r["report"]["throughput_ops_s"]


def cpu(r):
    return r["resources"]["cpu_usec_per_op"] if r.get("resources") else None


def latency(quantile):
    return lambda r: r["report"]["latency_us"][quantile]


def memory(name):
    return lambda r: r["resources"][name] / MIB if r.get("resources") else None


def generator_notes(records):
    """What says that the load generator, not the server, may set the numbers."""
    reports = [r["report"] for r in records if valid(r)]
    notes = []
    late = [p["send_delay_us"]["p99"] for p in reports if p.get("send_delay_us")]
    if late and max(late) > LATE_US:
        notes.append(f"generator late (p99 {max(late):,} µs)")
    busy = max((p.get("generator_busy", 0) for p in reports), default=0)
    if busy > BUSY:
        notes.append(f"generator {busy:.0%} busy")
    return notes


def note(records):
    notes = []
    for died in sorted({r["died"] for r in records if r.get("died")}):
        notes.append(f"died: {died.splitlines()[0]}")
    errors = sum(r["report"]["errors"] for r in records if "report" in r)
    if errors:
        notes.append(f"{errors} errors")
    hot = sum(1 for r in records if r.get("resources") and r["resources"]["thermal_throttle_events"])
    if hot:
        notes.append(f"{hot} throttled")
    notes += generator_notes(records)
    if any(valid(r) and r["rate"] and throughput(r) < 0.99 * r["rate"] for r in records):
        notes.append("saturated: latency is not at the target rate")
    return ", ".join(notes)


def anon_growth(samples):
    """M2: how much higher anonymous memory peaks in minutes 55 to 60 than in
    minutes 15 to 20. None for a shorter run."""
    def peak(first, last):
        return max((s["anon"] for s in samples if first * 60 <= s["second"] <= last * 60),
                   default=0)
    early, late = peak(15, 20), peak(55, 60)
    if not early or not late or samples[-1]["second"] < 3600 - 60:
        return None
    return late / early - 1


def compaction_split(report, samples):
    """The p99 of each second of a run, apart for those with compaction work."""
    start = report["window_start_unix_ms"] / 1000
    intervals = [(a["unix"], b["unix"],
                  any(now > before for now, before in zip(b["compaction_work"],
                                                          a["compaction_work"])))
                 for a, b in zip(samples, samples[1:])
                 if a.get("compaction_work") and b.get("compaction_work")]
    starts = [interval[0] for interval in intervals]
    during, outside = [], []
    for sample in report["timeline"]:
        middle = start + sample["second"] + report["sample_secs"] / 2
        at = bisect.bisect_left(starts, middle) - 1
        if sample["operations"] and at >= 0 and middle <= intervals[at][1]:
            (during if intervals[at][2] else outside).append(sample["p99_us"])
    return during, outside


def table(head, rows):
    return ["| " + " | ".join(head) + " |", "|" + " --- |" * len(head),
            *("| " + " | ".join(row) + " |" for row in rows), ""]


class Report:
    def __init__(self, out):
        self.out = Path(out)
        self.settings = json.loads((self.out / "settings.json").read_text())
        self.groups = {}
        for record in load_records(self.out):
            self.groups.setdefault((record["scenario"], record["db"]), []).append(record)
        self.lines = []
        self.drawn = []

    def scenarios(self, keep):
        return dict.fromkeys(s for s, _ in self.groups if keep(s))

    def of(self, scenario):
        return {db: records for (s, db), records in self.groups.items() if s == scenario}

    def draw(self, name, title, svg):
        (self.out / f"{name}.svg").write_text(svg)
        self.drawn.append(f"![{title}]({name}.svg)")

    def bar_chart(self, name, title, scenarios, pick):
        values = {}
        for scenario in scenarios:
            group = {db: metric(records, pick) for db, records in self.of(scenario).items()}
            group = {db: value for db, value in group.items() if value}
            if group:
                values[scenario] = group
        if values:
            self.draw(name, title, charts.bars(title, values))

    def section(self, title, head, rows):
        if rows:
            self.lines += [f"## {title}", "", *table(head, rows)]

    def at_rate(self):
        return self.scenarios(lambda s: s.startswith(MIXES) and not s.endswith("-max"))

    def held(self, scenario, db):
        return [r for r in self.of(scenario).get(db, []) if held_rate(r)]

    # Sections

    def ingest(self):
        keys = self.settings["keys"]
        logical = keys * (16 + self.settings["value_size"])

        def amplification(field):
            def pick(r):
                if field == "write_bytes":
                    return (r["resources"] or {}).get(field, 0) / logical or None
                return r.get("extra", {}).get(field, 0) / logical or None
            return pick

        rows = []
        for db, records in self.of("load").items():
            rows.append([db, f"{sum(map(valid, records))}/{len(records)}",
                         cell(metric(records, throughput)), cell(metric(records, cpu), 2),
                         cell(metric(records, latency("p99"))),
                         cell(metric(records, amplification("write_bytes")), 2),
                         cell(metric(records, amplification("data_bytes")), 2),
                         cell(metric(records, memory("anon_max"))),
                         cell(metric(records, memory("file_max"))), note(records)])
        self.section("Ingest", ["Database", "Runs", "ops/s", "CPU µs/op", "p99 µs",
                                "Bytes written per byte", "Bytes on disk per byte",
                                "anon MiB", "file MiB", "Note"], rows)
        self.bar_chart("ingest", "Ingest throughput, ops/s", ["load"], throughput)
        self.bar_chart("write-amplification", "Bytes written per byte of key and value",
                       ["load"], amplification("write_bytes"))

        rows = []
        for db, records in self.of("load-1-connection").items():
            single, many = metric(records, throughput), metric(self.of("load").get(db, []), throughput)
            if single and many:
                rows.append([db, cell(single), cell(many), f"{many[0] / single[0]:.1f}x"])
        self.section("Group commit (M6, target: at least 5x)",
                     ["Database", "1 connection ops/s",
                      f"{self.settings['connections']} connections ops/s", "Ratio"], rows)

    def mixes(self):
        cores = len(self.settings.get("server_cpus") or [])

        def per_core(r):
            return throughput(r) / cores if cores else None

        head = ["Scenario", "Database", "Runs", "ops/s", "ops/s per core", "CPU µs/op", "p50 µs", "p99 µs",
                "p99.9 µs", "Max µs", "anon MiB", "file MiB", "Note"]
        at_rate = self.at_rate()
        closed = self.scenarios(lambda s: s.startswith(MIXES) and s.endswith("-max"))
        for title, scenarios in (("At the target rate", at_rate), ("Maximum throughput", closed)):
            rows = []
            for scenario in scenarios:
                for db, records in self.of(scenario).items():
                    rows.append([
                        scenario, db, f"{sum(map(valid, records))}/{len(records)}",
                        cell(metric(records, throughput)), cell(metric(records, per_core)),
                        cell(metric(records, cpu), 2),
                        *(cell(metric(records, latency(q))) for q in ("p50", "p99", "p999", "max")),
                        cell(metric(records, memory("anon_max"))),
                        cell(metric(records, memory("file_max"))), note(records),
                    ])
            self.section(title, head, rows)
        self.bar_chart("throughput", "Maximum throughput, ops/s", closed, throughput)
        self.bar_chart("cpu", "CPU per operation at the target rate, µs", at_rate, cpu)
        self.bar_chart("p99", "p99 latency at the target rate, µs", at_rate, latency("p99"))
        self.bar_chart("memory", "Peak anonymous memory at the target rate, MiB", at_rate,
                       memory("anon_max"))

    def ladder(self):
        limits = [s for s in self.settings["ladder"] if self.of(f"ladder-{s}")]
        if not limits:
            return
        # From the smallest limit to the largest, left to right.
        limits.sort(key=lambda s: int(s[:-1]) * 1024 ** "KMG".index(s[-1].upper()))
        series, deaths, rows = {}, [], {}
        for position, limit in enumerate(limits):
            for db, records in self.of(f"ladder-{limit}").items():
                value = metric(records, throughput)
                rows.setdefault(db, {})[limit] = cell(value) if value else note(records)
                if value:
                    series.setdefault(db, []).append((position, value[0]))
                elif any(r.get("died") for r in records):
                    deaths.append((db, position))
        self.section("Memory ladder (scenario B, maximum ops/s)", ["Database", *limits],
                     [[db, *(cells.get(limit, "-") for limit in limits)]
                      for db, cells in rows.items()])
        title = "Throughput under a memory limit, scenario B"
        self.draw("memory-ladder", title, charts.lines(
            title, "memory limit of the container", "ops/s", series, ticks=limits, deaths=deaths))

    def ramp(self):
        series, rows = {}, []
        for db, records in self.of("ramp").items():
            steps = sorted((r for r in records if "report" in r), key=lambda r: r["rate"])
            if not steps:
                rows.append([db, "-", "-", note(records)])
                continue
            series[db] = [(r["rate"], latency("p99")(r)) for r in steps]
            calm = [r["rate"] for r in steps
                    if valid(r) and throughput(r) >= 0.99 * r["rate"] and latency("p99")(r) <= 10_000]
            died = [r for r in records if r.get("died")]
            why = ", ".join(filter(None, [note(died), *generator_notes(steps)]))
            rows.append([db, f"{max(calm):,}" if calm else "-", f"{steps[-1]['rate']:,}", why])
        self.section("Ramp (scenario B)",
                     ["Database", "Highest rate held with p99 up to 10 ms",
                      "Rate where the ramp ended", "Note"], rows)
        if series:
            title = "p99 latency as the offered rate grows, scenario B"
            self.draw("ramp", title, charts.lines(title, "offered ops/s", "p99 µs (log)",
                                                  series, log_y=True))

    def soak(self):
        series, rows = {}, []
        for db, records in self.of("soak").items():
            for r in records:
                if "report" not in r or not r.get("resources"):
                    rows.append([db, "-", "-", "-", "-", "-", note(records)])
                    continue
                samples = r["resources"]["samples"]
                series[db] = [(s["second"] / 60, s["anon"] / MIB) for s in samples]
                growth = anon_growth(samples)
                rows.append([db, f"{r['report']['duration_secs'] / 3600:.2f}", f"{r['rate']:,}",
                             cell(spread([latency('p99')(r)])),
                             f"{r['resources']['anon_max'] / MIB:,.0f}",
                             "-" if growth is None else f"{growth:+.1%}", note(records)])
        self.section("Soak (scenario A at 70% of the maximum)",
                     ["Database", "Hours", "ops/s", "p99 µs", "anon MiB peak",
                      "Growth, minute 15 to 60", "Note"], rows)
        if series:
            title = "Anonymous memory during the soak"
            self.draw("soak-memory", title,
                      charts.lines(title, "minutes", "anon MiB", series))

    def memtier(self):
        rows = []
        for db, records in self.of("memtier").items():
            ours = metric(self.of("absent-uniform-max").get(db, []), throughput)
            theirs = spread(r.get("extra", {}).get("ops") for r in records)
            if not (ours and theirs):
                rows.append([db, "-", "-", "-"])
                continue
            difference = ours[0] / theirs[0] - 1
            warning = "" if abs(difference) < 0.10 else " (over the 10% allowed)"
            rows.append([db, cell(ours), cell(theirs), f"{difference:+.1%}{warning}"])
        self.section("Cross-check with memtier_benchmark (reads of absent keys, closed loop)",
                     ["Database", "loadgen ops/s", "memtier ops/s", "Difference"], rows)

    def comparisons(self):
        databases = {db for _, db in self.groups}
        if "estrato" not in databases:
            return
        # The dataset without filters is a diagnosis of estrato and Pebble.
        scenarios = [s for s in self.at_rate() if s != "absent-nobloom"]
        for other, (title, claim) in CLAIMS.items():
            if other not in databases:
                continue
            rows = []
            for scenario in scenarios:
                pair = ("estrato", other)
                anon = [metric(self.of(scenario).get(db, []), memory("anon_max")) for db in pair]
                cost = [metric(self.held(scenario, db), cpu) for db in pair]
                p99 = [metric(self.held(scenario, db), latency("p99")) for db in pair]
                top = [metric(self.of(f"{scenario}-max").get(db, []), throughput) for db in pair]
                rows.append([scenario, against(*anon), against(*cost, 2), against(*p99),
                             against(*top)])
            if rows:
                self.lines += [f"## estrato against {title}", "", claim, "",
                               f"Each cell is estrato / {title} (ratio). `-` is not measured, or "
                               "a server that did not hold the target rate.", "",
                               *table(["Scenario", "anon MiB", "CPU µs/op", "p99 µs",
                                       "Maximum ops/s"], rows)]

    # Targets of docs/REQUIREMENTS.md.

    def estrato(self, scenario):
        return self.of(scenario).get("estrato", [])

    def m1(self):
        records = self.estrato("load") + self.estrato("soak")
        if not records:
            return "no load or soak", "not measured"
        died = [r for r in records if r.get("died")]
        errors = sum(r["report"]["errors"] for r in records if "report" in r)
        if died or errors:
            measured = died[0]["died"].splitlines()[0] if died else f"{errors} errors"
            return measured, "fail"
        keys, size = self.settings["keys"], self.settings["value_size"]
        data = keys * (16 + size)
        seconds = max((r["report"]["duration_secs"] for r in self.estrato("soak")), default=0)
        measured = f"{data / 1e9:.1f} GB, {self.settings['memory']}, {seconds / 60:.0f} min of soak"
        met = data >= 5e9 and parse_size(self.settings["memory"]) <= 256 * MIB and seconds >= 3600
        return measured, "pass" if met else "not measured"

    def m2(self):
        records = [r for r in self.estrato("load") + self.estrato("soak") if r.get("resources")]
        soaks = [r for r in self.estrato("soak") if r.get("resources")]
        if not soaks:
            return "no soak", "not measured"
        peak = max(r["resources"]["anon_max"] for r in records) / MIB
        growth = anon_growth(soaks[0]["resources"]["samples"])
        if growth is None:
            return f"peak {peak:,.0f} MiB, under an hour", "fail" if peak > 230 else "not measured"
        met = peak <= 230 and growth <= 0.05
        return f"peak {peak:,.0f} MiB, growth {growth:+.1%}", "pass" if met else "fail"

    def cpu_target(self, other, met):
        """CPU per operation against another database, at the same rate and limit."""
        ratios, left_out = {}, []
        for scenario in self.at_rate():
            if scenario == "absent-nobloom":
                continue
            ours, theirs = (metric(self.held(scenario, db), cpu) for db in ("estrato", other))
            if ours and theirs and theirs[0]:
                ratios[scenario] = ours[0] / theirs[0]
            else:
                left_out.append(scenario)
        if not ratios:
            return f"no run where estrato and {other} both held the rate", "not measured"
        measured = ", ".join(f"{ratio:.2f}x ({scenario})" for scenario, ratio in ratios.items())
        if left_out:
            measured += f"; not compared: {', '.join(left_out)}"
        return measured, "pass" if all(map(met, ratios.values())) else "fail"

    def m3(self):
        return self.cpu_target("pebble", lambda ratio: ratio < 1)

    def m4(self):
        return self.cpu_target("kvrocks", lambda ratio: ratio <= 1.5)

    def m5(self):
        for r in self.estrato("soak"):
            if "report" not in r or not r.get("resources"):
                continue
            during, outside = compaction_split(r["report"], r["resources"]["samples"])
            if min(len(during), len(outside)) < M5_SECONDS:
                return (f"{len(during)} s with compaction and {len(outside)} s without",
                        "not measured")
            busy, calm = statistics.median(during), statistics.median(outside)
            ratio = busy / max(calm, 1)
            measured = (f"{ratio:.1f}x: {busy:,.0f} µs over {len(during):,} s, "
                        f"{calm:,.0f} µs over {len(outside):,} s")
            return measured, "pass" if ratio <= 3 else "fail"
        return "no soak", "not measured"

    def m6(self):
        single = metric(self.estrato("load-1-connection"), throughput)
        many = metric(self.estrato("load"), throughput)
        if not (single and many):
            return "no ingest with `fsync = always`", "not measured"
        ratio = many[0] / single[0]
        return f"{ratio:.1f}x", "pass" if ratio >= 5 else "fail"

    def targets(self):
        databases = {db for _, db in self.groups}
        if "estrato" not in databases:
            return
        # M3 and M4 are about another database: listed when it is in the run.
        others = {"M3": "pebble", "M4": "kvrocks"}
        rows = [[name, needs, *check()] for name, needs, check in (
            ("M1", "5 GB in 256 MiB for an hour, no OOM and no error", self.m1),
            ("M2", "anon up to 230 MiB, growth up to 5% from minute 15 to 60", self.m2),
            ("M3", "less CPU per operation than Pebble, same rate and limit", self.m3),
            ("M4", "CPU per operation up to 1.5x Kvrocks's, same rate and limit", self.m4),
            ("M5", "p99 with compaction up to 3x the p99 without", self.m5),
            ("M6", "64 connections at least 5x one connection", self.m6),
        ) if name not in others or others[name] in databases]
        self.section("Targets (estrato)", ["Target", "Needs", "Measured", "Result"], rows)
        self.lines += ["M5 compares the median of the p99 of each second of the soak, split by "
                       "whether estrato's compaction thread worked during it.", ""]

    def notes(self):
        """What makes the databases differ besides their code."""
        s, lines = self.settings, []
        databases = {db for _, db in self.groups}
        if databases & {"kvrocks", "pebble"}:
            limit = parse_size(s["memory"])
            metadata = table_metadata(s["keys"], s["value_size"], bloom_bits=10)
            estrato = s.get("estrato_cache_mb", -1)
            lines.append(
                f"Block cache at {s['memory']}: estrato has "
                f"{budget(limit)[1] if estrato < 0 else estrato} MiB and holds about "
                f"{outside_cache(limit, metadata)} MiB of index and filter outside it. Kvrocks "
                f"and Pebble keep those inside the cache and get "
                f"{comparator_cache(limit, metadata)} MiB.")
        if s["fsync"] == "interval":
            lines.append("`interval` is not the same policy everywhere: estrato and Pebble sync "
                         "every 100 ms, Redis every second (`everysec`), and Kvrocks never on a "
                         "timer.")
        return [line for text in lines for line in (text, "")]

    def write(self):
        s = self.settings
        cloud = " (provisional)" if s["machine"] != "local" else ""
        header = (f"Machine: **{s['machine']}**{cloud}. {s['keys']:,} keys of 16 bytes with "
                  f"{s['value_size']}-byte values, {s['connections']} connections, fsync "
                  f"`{s['fsync']}`, target rate {s['rate']:,}/s, memory limit {s['memory']} "
                  f"(Redis: {s['redis_memory']}).")
        self.targets()
        self.comparisons()
        self.ingest()
        self.mixes()
        self.ladder()
        self.ramp()
        self.soak()
        self.memtier()
        text = ["# Benchmark summary", "", header, "",
                "Median of the valid runs, with minimum and maximum. A run with errors or "
                "thermal throttling is left out. Versions are in `env.json`, the settings in "
                "`settings.json` and the configuration of each server under `conf/`.", "",
                *self.notes(), *self.lines, *self.drawn]
        (self.out / "summary.md").write_text("\n".join(text) + "\n")
        return self.out / "summary.md"
