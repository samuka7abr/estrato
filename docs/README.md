# Documentation

| Document | What is in it |
| --- | --- |
| [Requirements](REQUIREMENTS.md) | The product, the requirements and the targets (in Portuguese, as written) |
| [Architecture](ARCHITECTURE.md) | Crates, engine API, file formats, protocol, metrics, load generator, results |
| [Decisions](DECISIONS.md) | Short record of choices made along the way |

## ADRs

| ADR | Decision |
| --- | --- |
| [0001](adr/0001-size-tiered-lsm.md) | LSM tree with size-tiered compaction |
| [0002](adr/0002-group-commit.md) | Synchronous engine, group commit in one server thread |
| [0003](adr/0003-wal.md) | One WAL record per batch |
| [0004](adr/0004-memtable.md) | `BTreeMap` memtable |

New ones follow the [template](adr/0000-template.md).
