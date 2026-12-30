# Stage 4, read path: bloom filter and block cache (cloud, provisional)

Machine: cloud VM, 4 cores of an Intel Xeon at 2.1 GHz, 16 GB, virtio disk, Linux 6.18. Server on 2 cores, load generator on the other 2, 64 connections, closed loop. 2,000,000 keys of 16 bytes with 512-byte values, `fsync = interval` (the runs only read). Median of 3 runs of 15 s after 10 s of warmup. Before is `f369b76` (no filter, no cache); after uses a 64 MiB block cache and 10 bits per key unless said otherwise. All on the same data directory.

These numbers come from a one-off script, not from `make bench`, and are for comparing versions only.

## Under a 256 MiB cgroup, page cache dropped

Right after the load (40 tables, key ranges that barely overlap):

| Reads | Config | ops/s | CPU µs/op | p99 µs |
| --- | --- | ---: | ---: | ---: |
| uniform | before | 16,068 | 42.8 | 7,811 |
| uniform | filter off | 15,717 | 48.1 | 8,295 |
| uniform | filter on | 21,128 | 36.7 | 6,231 |
| zipfian | before | 35,368 | 25.7 | 4,159 |
| zipfian | filter off | 32,327 | 28.0 | 4,519 |
| zipfian | filter on | 47,543 | 20.5 | 3,183 |
| absent key | before | 12,931 | 56.4 | 9,831 |
| absent key | filter off | 11,365 | 65.3 | 11,143 |
| absent key | filter on | 168,125 | 10.7 | 761 |

After 40 s of uniform updates on top (53 tables, many overlapping; no compaction yet):

| Reads | Config | ops/s | CPU µs/op | p99 µs |
| --- | --- | ---: | ---: | ---: |
| uniform | before | 4,275 | 170.6 | 26,799 |
| uniform | filter off | 3,215 | 216.3 | 35,615 |
| uniform | filter on | 19,710 | 45.2 | 6,451 |
| zipfian | before | 6,359 | 124.6 | 19,663 |
| zipfian | filter off | 5,058 | 146.7 | 23,711 |
| zipfian | filter on | 33,729 | 32.8 | 4,011 |
| absent key | before | 2,860 | 234.6 | 39,935 |
| absent key | filter off | 1,959 | 326.4 | 65,151 |
| absent key | filter on | 63,495 | 24.1 | 2,129 |

## Every block already in the page cache (CPU alone)

Same 53 tables, no memory limit.

| Reads | Config | ops/s | CPU µs/op | p99 µs |
| --- | --- | ---: | ---: | ---: |
| uniform | before | 62,803 | 31.5 | 1,749 |
| uniform | filter off, cache 64 | 28,538 | 65.2 | 3,803 |
| uniform | filter on, cache 64 | 96,566 | 20.2 | 1,152 |
| uniform | filter on, cache 0 | 116,951 | 16.7 | 1,001 |
| zipfian | before | 60,848 | 32.6 | 1,758 |
| zipfian | filter off, cache 64 | 37,746 | 50.6 | 2,939 |
| zipfian | filter on, cache 64 | 112,144 | 17.4 | 1,002 |
| zipfian | filter on, cache 0 | 119,852 | 16.3 | 914 |
| absent key | before | 44,810 | 44.3 | 2,419 |
| absent key | filter off, cache 64 | 22,304 | 83.5 | 4,755 |
| absent key | filter on, cache 64 | 100,774 | 19.4 | 1,110 |

## What this says

- The filter is the gain: an absent key over 53 tables reads 0.12 blocks instead of 11.7.
- **The block cache does not pay on this machine.** Without the filter it makes reads slower than before, and with the filter a cache of 0 is as fast or faster than 64 MiB, at a 58% hit rate (zipfian) and at 10% (uniform). The same blocks are already in the page cache, the memory the cache takes comes out of the page cache under the cgroup, and a miss costs more than the `pread` it follows (a new allocation, cold memory, an eviction).
- The default stays at 64 MiB, as the memory budget of the requirements says, until the local machine decides. To try: admit a block on its second read, `O_DIRECT`, or a smaller cache.
- Under the limit, throughput is bound by the disk: reads run on the runtime threads of the server, which a blocking read holds.
- Anonymous memory goes from 22-40 MiB to 92-112 MiB with the cache full.
