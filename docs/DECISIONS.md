# Decisions

Short record of what was decided and is not in the requirements. Architecture decisions have an [ADR](adr/). Add a row at the end.

## From the author

| Date | Decision |
| --- | --- |
| 2026-12-30 | Performance is the main focus: each stage closes with numbers before and after |
| 2026-12-30 | Commits use only the author's GitHub identity |
| 2026-12-30 | Agents decide what the requirements leave open and record it here |

## From the agents

| Date | Decision | Discarded | Why |
| --- | --- | --- | --- |
| 2026-12-30 | The project is named estrato | | Default for the open question |
| 2026-12-30 | Size-tiered compaction first ([ADR 0001](adr/0001-size-tiered-lsm.md)) | Levelled | Simpler |
| 2026-12-30 | `BTreeMap` memtable until the stage 2 profile ([ADR 0004](adr/0004-memtable.md)) | Skiplist | Nothing measured yet |
| 2026-12-30 | `bytes::Bytes` in the engine API | `Vec<u8>` | Values go from memtable or cache to the socket without a copy |
| 2026-12-30 | Merge with green CI | Waiting for review | The author audits afterwards |
| 2026-12-30 | `make bench` records the machine as `cloud` inside a virtual machine and `local` otherwise | A flag to remember | Cloud numbers cannot pass as official ones by accident |
