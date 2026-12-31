"""The four servers of the comparison: image, configuration and command line.

Every setting that departs from the factory default is here, and each run saves
the file it used next to its results."""

import json
import math
import re
from pathlib import Path

from .servers import docker

ROOT = Path(__file__).resolve().parent.parent.parent
MIB = 2**20
BLOCK_BYTES = 4096
# Left of the limit for connections, compaction and the runtime.
RUNTIME_MIB = 30


def parse_size(text):
    """`256M` or `1G` in bytes."""
    match = re.fullmatch(r"(\d+)([KMG]?)", text.strip(), re.IGNORECASE)
    if not match:
        raise ValueError(f"not a size: {text!r}")
    return int(match.group(1)) * 1024 ** " KMG".index(match.group(2).upper() or " ")


def budget(limit):
    """Memtable and block cache, in MiB, for a memory limit: the proportions of
    estrato's defaults at 256 MiB, applied to the three disk databases."""
    mib = limit // MIB
    return max(4, min(mib // 8, 256)), max(8, min(mib // 4, 1024))


def table_metadata(keys, value_size, bloom_bits, block_bytes=BLOCK_BYTES):
    """Bytes of index and bloom filter of estrato's tables for the dataset loaded
    once: per block the last key, 14 bytes of position and 4 of its place in the
    partition, per key the bits of the filter."""
    entry = 2 + 16 + 1 + 4 + value_size  # lengths, key, kind, value
    blocks = math.ceil(keys / math.ceil(block_bytes / entry))
    return blocks * (16 + 14 + 4) + keys * bloom_bits // 8


def table_budget(limit):
    """estrato's `table_memory_mb` for a memory limit: a quarter, as its default
    is at 256 MiB."""
    return budget(limit)[1]


def outside_cache(limit, metadata):
    """MiB of index and filter that estrato holds apart from its block cache.
    Past `table_memory_mb` they go through the cache, like everyone else's."""
    return min(math.ceil(metadata / MIB), table_budget(limit))


def comparator_cache(limit, metadata):
    """MiB of block cache for Kvrocks and Pebble. Their index and filter blocks
    live in the cache, so they get estrato's cache plus what estrato holds
    outside its own, as far as the limit has room after two memtables."""
    memtable, cache = budget(limit)
    room = limit // MIB - 2 * memtable - RUNTIME_MIB
    return max(cache, min(cache + outside_cache(limit, metadata), room))


class Database:
    """`files` and `argv` describe one start of the server inside its container,
    where the data is in /data and the configuration in /conf."""

    name = ""
    image = ""
    # Keeps the whole dataset in RAM: no memory ladder, and a limit of its own.
    in_memory = False
    # The bloom filter can be turned off.
    bloom_switch = True
    # The dataset of the run, which sizes the cache of the comparators.
    keys = 0
    value_size = 0

    def block_cache(self, limit, bloom_bits):
        metadata = table_metadata(self.keys, self.value_size, bloom_bits)
        return comparator_cache(limit, metadata)

    def prepare(self):
        docker("pull", "-q", self.image)

    def describe(self):
        digests = docker("image", "inspect", "-f", "{{json .RepoDigests}}", self.image, check=False)
        return {"image": self.image, "digests": json.loads(digests or "[]")}


class Estrato(Database):
    name = "estrato"
    image = "estrato-bench:local"
    # In MiB, to try another block cache; -1 follows the memory limit.
    cache_mb = -1

    def __init__(self, config):
        self.config = Path(config)

    def prepare(self):
        docker("build", "-q", "-t", self.image, ROOT)

    def files(self, port, fsync, limit, bloom_bits, cpus, metrics_port):
        memtable, cache = budget(limit)
        text = self.config.read_text()
        for key, value in {
            "listen": f'"127.0.0.1:{port}"',
            "metrics_listen": f'"127.0.0.1:{metrics_port}"',
            "data_dir": '"/data"',
            "fsync": f'"{fsync}"',
            "memtable_mb": memtable,
            "block_cache_mb": cache if self.cache_mb < 0 else self.cache_mb,
            "table_memory_mb": table_budget(limit),
            "bloom_bits_per_key": bloom_bits,
        }.items():
            text, found = re.subn(rf"(?m)^{key}\s*=.*$", lambda _: f"{key} = {value}", text)
            if not found:
                text += f"\n{key} = {value}\n"
        return {"estrato.toml": text}

    def argv(self, port, fsync, limit, bloom_bits, cpus):
        return ["estrato-server", "--config", "/conf/estrato.toml"]


class Redis(Database):
    name = "redis"
    image = "redis:8.4"
    in_memory = True
    bloom_switch = False

    def files(self, port, fsync, limit, bloom_bits, cpus, metrics_port):
        return {"redis.conf": "\n".join([
            f"port {port}",
            "bind 127.0.0.1",
            "dir /data",
            "appendonly yes",
            # `everysec` is the closest Redis has to `interval` (100 ms).
            f"appendfsync {'always' if fsync == 'always' else 'everysec'}",
            # No RDB snapshots: the AOF is the durability being compared.
            'save ""',
        ]) + "\n"}

    def argv(self, port, fsync, limit, bloom_bits, cpus):
        return ["redis-server", "/conf/redis.conf"]


class Kvrocks(Database):
    name = "kvrocks"
    image = "apache/kvrocks:2.14.0"
    # RocksDB's filter is fixed at 10 bits per key in Kvrocks.
    bloom_switch = False

    def files(self, port, fsync, limit, bloom_bits, cpus, metrics_port):
        memtable, _ = budget(limit)
        cache = self.block_cache(limit, bloom_bits)
        return {"kvrocks.conf": "\n".join([
            f"port {port}",
            "bind 127.0.0.1",
            "dir /data",
            "pidfile /data/kvrocks.pid",
            "log-dir stdout",
            # The factory default, which also bounds a group commit of `always`.
            "workers 8",
            f"rocksdb.write_options.sync {'yes' if fsync == 'always' else 'no'}",
            f"rocksdb.write_buffer_size {memtable}",
            "rocksdb.max_write_buffer_number 2",
            f"rocksdb.block_cache_size {cache}",
            "rocksdb.cache_index_and_filter_blocks yes",
            "rocksdb.block_size 4096",
            "rocksdb.compression no",
            # No replica: archived logs would only take disk space.
            "rocksdb.wal_ttl_seconds 0",
            "rocksdb.wal_size_limit_mb 0",
        ]) + "\n"}

    def argv(self, port, fsync, limit, bloom_bits, cpus):
        return ["kvrocks", "-c", "/conf/kvrocks.conf"]


class Pebble(Database):
    name = "pebble"
    image = "estrato-pebble-bench:local"

    def prepare(self):
        docker("build", "-q", "-t", self.image, ROOT / "bench/comparators/pebble")

    def _flags(self, port, fsync, limit, bloom_bits):
        memtable, _ = budget(limit)
        cache = self.block_cache(limit, bloom_bits)
        return [f"-addr=127.0.0.1:{port}", "-dir=/data", f"-fsync={fsync}",
                f"-memtable-mb={memtable}", f"-cache-mb={cache}", "-block-kb=4",
                f"-bloom-bits={bloom_bits}"]

    def files(self, port, fsync, limit, bloom_bits, cpus, metrics_port):
        return {"flags.txt": "\n".join(self._flags(port, fsync, limit, bloom_bits)) + "\n"}

    def argv(self, port, fsync, limit, bloom_bits, cpus):
        # The garbage collector learns the limit of its container. The cache is
        # outside the Go heap, so it is taken out first.
        heap = max(32, (limit // MIB - self.block_cache(limit, bloom_bits)) * 8 // 10)
        return ["/usr/bin/env", f"GOMEMLIMIT={heap}MiB", "pebble-resp",
                *self._flags(port, fsync, limit, bloom_bits)]


def all_databases(config, keys, value_size):
    databases = (Estrato(config), Redis(), Kvrocks(), Pebble())
    for db in databases:
        db.keys, db.value_size = keys, value_size
    return {db.name: db for db in databases}
