# Working on estrato

For people and agents. estrato is a persistent key-value store in Rust that must serve 5 GB of data in a 256 MB container without losing an acknowledged write. Before touching code, read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). If code and documents disagree, fix the one that is wrong in the same pull request and say so.

## Workflow

1. One change per branch (`feat/...`, `perf/...`, `fix/...`) and per pull request. Never push to `main`.
2. Tests of the cases first, then the implementation.
3. Run `make lint test`.
4. The pull request says: what changed, the most debatable decision with the discarded alternative, how to test, what was left out. A change on a hot path brings numbers before and after, with the machine.
5. Merge with green CI.
6. Commits follow Conventional Commits and use only the repository owner's GitHub identity, with the `noreply` address, as author and committer. No co-author trailers or tool footers.

A choice the requirements do not cover goes to [docs/DECISIONS.md](docs/DECISIONS.md); one that changes the architecture gets an ADR.

## Layout

```
crates/engine/      storage engine: synchronous, no network
crates/server/      RESP, group commit, metrics
crates/loadgen/     fixed-rate load generator
crates/crashtest/   kill -9 cycles
scripts/  bench/    benchmark harness and results
docs/
```

## Rules

- Simplest code that meets the requirement. Performance is the focus, but a speedup is claimed only after it is measured.
- Every large allocation has a configured cap (the memory budget is in the requirements).
- The storage engine and the RESP parser are our own. Ready-made libraries are fine for async, checksums, metrics and tooling.
- No `unsafe` without a written reason and a benchmark.
- No `unwrap` or panic on data from disk or network: return an error.
- Test against a real directory and real sockets. Do not wait with `sleep`: wait for the condition.
- Properties are checked against a `BTreeMap` with random operations, restarts included.
- Do not change or delete a test to make it pass.
- Results in `bench/results/` carry the machine; cloud and local never share a graph.
