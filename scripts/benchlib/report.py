"""summary.md and the charts, from the files a run left behind. It reads only
the directory, so an interrupted benchmark can still be reported."""

import json
import statistics
from pathlib import Path

from . import charts

MIB = 2**20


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
    if any(valid(r) and r["rate"] and throughput(r) < 0.99 * r["rate"] for r in records):
        notes.append("saturated: latency is not at the target rate")
    return ", ".join(notes)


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
                         cell(metric(records, memory("anon_max"))), note(records)])
        self.section("Ingest", ["Database", "Runs", "ops/s", "CPU µs/op", "p99 µs",
                                "Bytes written per byte", "Bytes on disk per byte",
                                "anon MiB", "Note"], rows)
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
        head = ["Scenario", "Database", "Runs", "ops/s", "CPU µs/op", "p50 µs", "p99 µs",
                "p99.9 µs", "Max µs", "anon MiB", "file MiB", "Note"]
        at_rate = self.scenarios(lambda s: s.startswith(("a-", "b-", "c-", "absent-"))
                                 and not s.endswith("-max"))
        closed = self.scenarios(lambda s: s.startswith(("a-", "b-", "c-", "absent-"))
                                and s.endswith("-max"))
        for title, scenarios in (("At the target rate", at_rate), ("Maximum throughput", closed)):
            rows = []
            for scenario in scenarios:
                for db, records in self.of(scenario).items():
                    rows.append([
                        scenario, db, f"{sum(map(valid, records))}/{len(records)}",
                        cell(metric(records, throughput)), cell(metric(records, cpu), 2),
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
            rows.append([db, f"{max(calm):,}" if calm else "-", f"{steps[-1]['rate']:,}",
                         note(died)])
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
                end = samples[-1]["second"] if samples else 0
                # M2: growth between the first quarter and the end of the run.
                early = max((s["anon"] for s in samples if end / 4 <= s["second"] <= end / 2),
                            default=0)
                late = max((s["anon"] for s in samples if s["second"] > end / 2), default=0)
                rows.append([db, f"{r['report']['duration_secs'] / 3600:.2f}", f"{r['rate']:,}",
                             cell(spread([latency('p99')(r)])),
                             f"{r['resources']['anon_max'] / MIB:,.0f}",
                             f"{(late / early - 1):+.1%}" if early else "-", note(records)])
        self.section("Soak (scenario A at 70% of the maximum)",
                     ["Database", "Hours", "ops/s", "p99 µs", "anon MiB peak",
                      "Growth after the first quarter", "Note"], rows)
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

    def write(self):
        s = self.settings
        cloud = " (provisional)" if s["machine"] != "local" else ""
        header = (f"Machine: **{s['machine']}**{cloud}. {s['keys']:,} keys of 16 bytes with "
                  f"{s['value_size']}-byte values, {s['connections']} connections, fsync "
                  f"`{s['fsync']}`, target rate {s['rate']:,}/s, memory limit {s['memory']} "
                  f"(Redis: {s['redis_memory']}).")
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
                *self.lines, *self.drawn]
        (self.out / "summary.md").write_text("\n".join(text) + "\n")
        return self.out / "summary.md"
