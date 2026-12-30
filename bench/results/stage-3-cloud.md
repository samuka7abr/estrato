# Stage 3: data on disk (cloud, provisional)

Flush of the memtable to sorted tables, a sparse index and an atomic manifest, measured on commit `f369b76`.

## Before and after

Cloud VM, 4 shared vCPU Intel Xeon 2.10 GHz, ext4 mounted `nobarrier`, cgroup v1. Server on 2 cores under a 256 MiB cgroup, load generator on the other 2. Ingest of 10,000,000 keys of 16 bytes with 512-byte values (5.3 GB), 64 connections, `fsync = "always"`. One run each, on the same machine.

| | Before (`a4ef626`) | After (`f369b76`) |
| --- | --- | --- |
| Outcome | killed by the OOM killer near 400,000 keys | all 10,000,000 keys, no error |
| Time | 13 s until it died | 106 s |
| Peak anonymous memory | the whole 256 MiB | 82 MiB |
| Tables at the end | none | 204 |

This stage has no compaction, bloom filter or cache: a read may search all 204 tables. Stage 4 is about that.

## Acceptance

5.3 GB loaded under 256 MiB with no OOM: met here, to be repeated on the local machine.
