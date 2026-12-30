# 0002: synchronous engine, group commit in one thread of the server

**Status:** accepted
**Date:** 2026-12-30

## Context

`fsync` costs far more than a write. In `always` mode, concurrent clients have to share it (target M6).

## Decision

The engine is synchronous and `write` takes a batch. One thread of the server owns writes: what queued during an `fsync` becomes the next batch.

## Discarded

- **Leader election inside the engine:** the same effect with condition variables in the hottest path.
- **An async engine:** ties the library to a runtime, and file I/O would go to a thread pool anyway.

## Consequences

No timer and no added latency when idle: the batch grows with the load. Memtable inserts are single threaded, which the stage 2 profile must show is not the limit.
