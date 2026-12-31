"""Tests of the benchmark harness that need neither Docker nor a server."""

import argparse
import json
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import bench  # noqa: E402
from benchlib import databases, report, servers  # noqa: E402

MIB = 2**20


def existing_key(index):
    """As the load generator writes it (crates/loadgen/src/keys.rs)."""
    return f"key:{index:011}0"


class MemtierKeys(unittest.TestCase):
    def named(self, keys):
        """The lowest, a middle and the highest key memtier reads."""
        prefix, low, high = bench.memtier_keys(keys)
        # memtier appends the number with no padding.
        return [prefix + str(number) for number in (low, (low + high) // 2, high)]

    def test_never_name_a_key_of_the_dataset(self):
        for keys in (10, 10_000, 2_000_000, 10_000_000):
            for key in self.named(keys):
                self.assertNotEqual(len(key), len(existing_key(0)), key)

    def test_fall_inside_the_key_range_of_a_table(self):
        # Otherwise a table rules them out by its range and no filter is read.
        for key in self.named(10_000):
            self.assertTrue(existing_key(0) < key < existing_key(9_999), key)

    def test_spread_over_the_dataset_like_the_load_generator(self):
        # Keys that all sort at one place are answered from one block.
        low, _, high = self.named(10_000_000)
        self.assertLess(low, existing_key(1_000_001))
        self.assertGreater(high, existing_key(9_999_998))


class ComparatorCache(unittest.TestCase):
    def test_holds_what_estrato_keeps_outside_its_cache(self):
        metadata = databases.table_metadata(10_000_000, 512, bloom_bits=10)
        # The requirements' budget: about 52 MB of index and 13 MB of filters.
        self.assertTrue(45e6 < metadata < 60e6, metadata)
        cache = databases.comparator_cache(256 * MIB, metadata)
        self.assertEqual(cache, 64 + -(-metadata // MIB))

    def test_counts_no_more_than_estrato_may_hold_outside_its_cache(self):
        metadata = databases.table_metadata(100_000_000, 512, bloom_bits=10)
        self.assertEqual(databases.comparator_cache(256 * MIB, metadata), 64 + 64)
        estrato = databases.all_databases("estrato.toml", 10_000_000, 512)["estrato"]
        config = estrato.files(1, "always", 128 * MIB, 10, [], 2)["estrato.toml"]
        self.assertIn("table_memory_mb = 32", config)

    def test_leaves_room_for_the_memtables_at_a_small_limit(self):
        metadata = databases.table_metadata(10_000_000, 512, bloom_bits=10)
        self.assertEqual(databases.comparator_cache(64 * MIB, metadata), 64 - 2 * 8 - 30)

    def test_of_estrato_can_be_set_without_changing_theirs(self):
        all_databases = databases.all_databases("estrato.toml", 10_000_000, 512)
        all_databases["estrato"].cache_mb = 16
        args = (1, "always", 256 * MIB, 10, [], 2)
        self.assertIn("block_cache_mb = 16\n", all_databases["estrato"].files(*args)["estrato.toml"])
        cache = databases.comparator_cache(
            256 * MIB, databases.table_metadata(10_000_000, 512, bloom_bits=10))
        self.assertIn(f"rocksdb.block_cache_size {cache}\n",
                      all_databases["kvrocks"].files(*args)["kvrocks.conf"])

    def test_reaches_both_comparators(self):
        all_databases = databases.all_databases("estrato.toml", 10_000_000, 512)
        args = (1, "always", 256 * MIB, 10, [], 2)
        cache = databases.comparator_cache(
            256 * MIB, databases.table_metadata(10_000_000, 512, bloom_bits=10))
        kvrocks = all_databases["kvrocks"].files(*args)["kvrocks.conf"]
        self.assertIn(f"rocksdb.block_cache_size {cache}\n", kvrocks)
        self.assertIn(f"-cache-mb={cache}", all_databases["pebble"].argv(*args[:5]))


class Gate(unittest.TestCase):
    def test_fails_when_the_base_server_does_not_start(self):
        args = argparse.Namespace(base="/bin/false", head="/bin/false", loadgen="/bin/false",
                                  base_config=None)
        with mock.patch.dict("os.environ", {"GATE_RUNS": "1"}), self.assertRaises(SystemExit):
            bench.gate(args)

    def test_runs_the_base_with_its_own_configuration(self):
        seen = {}

        def start(binary, work, config, cpus=()):
            seen[binary] = Path(config).name
            if len(seen) == 2:
                raise servers.ServerError("enough")
            raise_after = mock.Mock()
            raise_after.stop = lambda: None
            return raise_after

        args = argparse.Namespace(base="base", head="head", loadgen="x", base_config="old.toml")
        result = {"errors": 0, "operations": 1}
        with mock.patch.object(bench, "start_process", start), \
                mock.patch.object(bench, "loadgen", return_value=result), \
                mock.patch.object(bench, "measure", return_value=(result, {"cpu_usec_per_op": 1})), \
                mock.patch.object(bench, "exercised"), \
                self.assertRaises(SystemExit):
            bench.gate(args)
        self.assertEqual(seen, {"base": "old.toml", "head": "estrato.toml"})


class DataBytes(unittest.TestCase):
    def test_a_file_removed_while_counting_is_skipped(self):
        with tempfile.TemporaryDirectory() as tmp:
            for name in ("kept", "gone"):
                (Path(tmp) / name).write_bytes(b"12345")
            server = servers.Server()
            server.data = Path(tmp)
            is_file = Path.is_file

            def compaction_removes(path):
                found = is_file(path)
                if path.name == "gone":
                    path.unlink()
                return found

            with mock.patch.object(Path, "is_file", compaction_removes):
                self.assertEqual(server.data_bytes(), 5)


class CompactionThread(unittest.TestCase):
    def test_reads_the_work_of_the_thread_with_its_name(self):
        ready, done = threading.Event(), threading.Event()

        def compact():
            Path(f"/proc/self/task/{threading.get_native_id()}/comm").write_text("estrato-compact")
            ready.set()
            done.wait()

        thread = threading.Thread(target=compact)
        thread.start()
        try:
            ready.wait()
            work = servers.thread_work(__import__("os").getpid(), "estrato-compact")
            self.assertEqual(len(work), 2)
            self.assertIsNone(servers.thread_work(__import__("os").getpid(), "no-such-thread"))
        finally:
            done.set()
            thread.join()


class Targets(unittest.TestCase):
    """The pass or fail lines of summary.md, from the files of a made-up run."""

    def summary(self, soak_secs=3600, peak=200, late_anon=100, compacting_p99=2_000,
                send_delay=10, died=None, keys=10_000_000):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            settings = {"machine": "local", "keys": keys, "value_size": 512, "connections": 64,
                        "fsync": "always", "rate": 20_000, "memory": "256M",
                        "redis_memory": "16G", "ladder": [], "server_cpus": [0, 1]}
            (out / "settings.json").write_text(json.dumps(settings))
            # Compaction works in the first half of each 200 s.
            timeline = [{"second": s, "operations": 100,
                         "p99_us": compacting_p99 if s % 200 < 100 else 1_000}
                        for s in range(soak_secs)]
            start = 1_000_000
            work, samples = 0, []
            for second in range(soak_secs + 1):
                work += 0 < second % 200 <= 100
                anon = peak if second == 30 else late_anon if second >= soak_secs - 300 else 100
                samples.append({"second": second, "unix": start + second, "anon": anon * MIB,
                                "file": 0, "compaction_work": [work, 0]})
            runs = []

            def add(scenario, rate, throughput, extra_report={}, resource_samples=()):
                name = f"estrato-{scenario}-run1"
                (out / f"{name}.json").write_text(json.dumps({
                    "errors": 0, "operations": 1, "throughput_ops_s": throughput,
                    "duration_secs": soak_secs, "sample_secs": 1, "timeline": [],
                    "latency_us": {"p50": 1, "p99": 1, "p999": 1, "max": 1},
                    "send_delay_us": {"p99": send_delay, "max": send_delay},
                    "generator_busy": 0.5, **extra_report}))
                (out / f"{name}.resources.json").write_text(json.dumps({
                    "cpu_usec_per_op": 1, "write_bytes": 1, "thermal_throttle_events": 0,
                    "anon_max": max((s["anon"] for s in resource_samples), default=MIB),
                    "file_max": 0, "samples": list(resource_samples)}))
                runs.append({"db": "estrato", "scenario": scenario, "run": 1, "rate": rate,
                             "file": name, "died": None, "extra": {}})

            add("load-1-connection", 0, 100)
            add("load", 0, 2_400)
            add("soak", 5_000, 5_000,
                {"timeline": timeline, "window_start_unix_ms": start * 1000}, samples)
            if died:
                runs.append({"db": "estrato", "scenario": "soak", "run": 1, "rate": 0,
                             "file": None, "died": died, "extra": {}})
            (out / "runs.jsonl").write_text("".join(json.dumps(r) + "\n" for r in runs))
            text = report.Report(out).write().read_text()
        rows = [line.split("|") for line in text.splitlines() if line.startswith("| M")]
        return {row[1].strip(): (row[3].strip(), row[4].strip()) for row in rows}, text

    def test_all_met(self):
        targets, _ = self.summary()
        self.assertEqual({name: result for name, (_, result) in targets.items()},
                         {"M1": "pass", "M2": "pass", "M5": "pass", "M6": "pass"})
        self.assertIn("2.0x", targets["M5"][0])

    def test_missed(self):
        targets, _ = self.summary(peak=240, compacting_p99=4_000, died="out of memory")
        self.assertEqual(targets["M1"][1], "fail")
        self.assertEqual(targets["M2"][1], "fail")
        self.assertEqual(targets["M5"][1], "fail")

    def test_memory_that_keeps_growing_fails_m2(self):
        targets, _ = self.summary(late_anon=110)
        self.assertEqual(targets["M2"][1], "fail")
        self.assertIn("+10.0%", targets["M2"][0])

    def test_a_short_or_small_run_is_not_a_measurement(self):
        targets, _ = self.summary(soak_secs=600, keys=100_000)
        self.assertEqual(targets["M1"][1], "not measured")
        self.assertEqual(targets["M2"][1], "not measured")

    def test_says_when_the_generator_was_late(self):
        _, text = self.summary(send_delay=5_000)
        self.assertIn("generator late", text)

    def test_says_when_a_generator_thread_was_saturated(self):
        records = [{"report": {"errors": 0, "generator_busy": 0.97}, "rate": 100}]
        self.assertEqual(report.generator_notes(records), ["generator 97% busy"])


class Comparisons(unittest.TestCase):
    """M3, M4 and what summary.md says about each comparator."""

    # Per database: CPU per operation, p99, anonymous MiB, maximum ops/s.
    DATABASES = {"estrato": (10, 900, 200, 80_000), "redis": (8, 300, 5_000, 200_000),
                 "kvrocks": (8, 800, 210, 100_000), "pebble": (20, 1_800, 190, 40_000)}

    def summary(self, databases=DATABASES, saturated=(), died=(), extra_settings={}):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            settings = {"machine": "cloud", "keys": 1_000_000, "value_size": 512,
                        "connections": 64, "fsync": "always", "rate": 20_000, "memory": "256M",
                        "redis_memory": "16G", "ladder": [], "server_cpus": [0, 1],
                        **extra_settings}
            (out / "settings.json").write_text(json.dumps(settings))
            runs = []
            for db, (cpu, p99, anon, maximum) in databases.items():
                for scenario, rate, throughput in (("a-zipfian", 20_000, 20_000),
                                                   ("a-zipfian-max", 0, maximum)):
                    if db in saturated and rate:
                        throughput = rate / 2
                    name = f"{db}-{scenario}-run1"
                    (out / f"{name}.json").write_text(json.dumps({
                        "errors": 0, "operations": 1, "throughput_ops_s": throughput,
                        "latency_us": {"p50": 1, "p99": p99, "p999": p99, "max": p99}}))
                    (out / f"{name}.resources.json").write_text(json.dumps({
                        "cpu_usec_per_op": cpu, "thermal_throttle_events": 0,
                        "anon_max": anon * MIB, "file_max": 0, "write_bytes": 1, "samples": []}))
                    runs.append({"db": db, "scenario": scenario, "run": 1, "rate": rate,
                                 "file": name, "died": None, "extra": {}})
            for db in died:
                runs.append({"db": db, "scenario": "a-zipfian", "run": 1, "rate": 0,
                             "file": None, "died": "out of memory", "extra": {}})
            (out / "runs.jsonl").write_text("".join(json.dumps(r) + "\n" for r in runs))
            text = report.Report(out).write().read_text()
        rows = [line.split("|") for line in text.splitlines() if line.startswith("| M")]
        return {row[1].strip(): (row[3].strip(), row[4].strip()) for row in rows}, text

    def section(self, text, title):
        return text.split(f"## {title}\n")[1].split("\n## ")[0]

    def test_cpu_per_operation_against_pebble_and_kvrocks(self):
        targets, _ = self.summary()
        self.assertEqual(targets["M3"], ("0.50x (a-zipfian)", "pass"))
        self.assertEqual(targets["M4"], ("1.25x (a-zipfian)", "pass"))

    def test_more_cpu_than_the_target_allows_fails(self):
        databases = dict(self.DATABASES, estrato=(21, 900, 200, 80_000))
        targets, _ = self.summary(databases)
        self.assertEqual((targets["M3"][1], targets["M4"][1]), ("fail", "fail"))

    def test_a_saturated_or_missing_server_is_not_a_measurement(self):
        targets, _ = self.summary(saturated=("pebble",))
        self.assertEqual(targets["M3"][1], "not measured")
        without = {name: value for name, value in self.DATABASES.items() if name != "kvrocks"}
        targets, _ = self.summary(without, died=("kvrocks",))
        self.assertEqual(targets["M4"][1], "not measured")

    def test_each_comparison_says_what_it_allows_to_claim(self):
        _, text = self.summary()
        redis = self.section(text, "estrato against Redis")
        self.assertIn("keeps the whole dataset in RAM", redis)
        self.assertIn("| a-zipfian | 200 / 5,000 (0.04x) | 10.00 / 8.00 (1.25x) | "
                      "900 / 300 (3.00x) | 80,000 / 200,000 (0.40x) |", redis)
        self.assertIn("mature engine", self.section(text, "estrato against Kvrocks"))
        pebble = self.section(text, "estrato against Pebble")
        self.assertIn("never that Rust is some times better than Go", pebble)

    def test_the_note_on_the_caches_says_what_estrato_ran_with(self):
        _, text = self.summary()
        self.assertIn("estrato has 64 MiB", text)
        _, text = self.summary(extra_settings={"estrato_cache_mb": 16})
        self.assertIn("estrato has 16 MiB", text)

    def test_a_comparator_that_was_not_run_has_no_section(self):
        _, text = self.summary({"estrato": self.DATABASES["estrato"]})
        self.assertNotIn("estrato against", text)


if __name__ == "__main__":
    unittest.main()
