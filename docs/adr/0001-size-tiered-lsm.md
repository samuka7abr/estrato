# 0001: LSM tree with size-tiered compaction

**Status:** accepted
**Date:** 2026-12-30

## Context

The data is about twenty times the memory limit and writes must be sustained.

## Decision

An LSM tree written from scratch, compacting tables of similar size. Tables are ordered by age and only neighbours are merged.

## Discarded

- **Levelled compaction first:** fewer files to read, but more code and more rewriting. Bloom filters already hide most of the extra files from point reads.

## Consequences

Simpler, with lower write amplification and more disk used. If stage 4 shows that read latency or space amplification miss the targets, levels replace it.
