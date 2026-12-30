# 0004: memtable as a `BTreeMap` behind a lock

**Status:** accepted
**Date:** 2026-12-30

## Context

The memtable needs order for flush and concurrent reads during writes.

## Decision

`std::collections::BTreeMap` in an `RwLock`, with one writer.

## Discarded

- **Concurrent skiplist:** more dependency or more `unsafe`, with no measurement asking for it.

## Consequences

Readers and the writer share a lock. The stage 2 profile decides whether that shows.
