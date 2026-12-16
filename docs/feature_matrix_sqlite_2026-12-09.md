# rulite vs SQLite — feature matrix (2026-12-09; refreshed 2026-12-16)

**Last checked 2026-12-16** against `main` @ `0bfaacc`.

Status key: ✅ shipped & measured · 🟡 partial / by composition · 📐 designed, not built · ❌ absent.

This refresh supersedes the 2026-12-10 **Last verified** stamps (issue #78):
32/37 rows carry positive evidence; 5 are marked —.

This is a map, not the evidence. Each row's **source of truth** is a tracking
issue or a **Data index** entry (`Qn` = Query checks in the
[Data index](https://aikitllc.github.io/rul-sqlite/#index); same data in
[`reference.json`](reference.json)). Scope, numbers, machine class and caveats
live there and are not copied here. **—** means no positive evidence: an
absent feature confirmed by code inspection on 2026-12-16, or the pending
`.db` owner decision.

Roadmap refs: L1 TEXT-dict [#1] · L2 hash JOIN [#2] · L3 SQL frontend [#3] ·
L4 persistence/transactions [#4] · F1 compression [#5] · F2 vectors [#9] ·
F3 maintained aggregates [#10] · F4 approx aggregates [#6] · F5 pruning/bloom [#7] ·
F7 ingest/Arrow [#11] · F8 plan cache [#8] · F9 FTS [#12].
Pinned start-here roadmap and open gaps: [#143].

## Storage

| Capability | SQLite | rulite today | Source of truth |
|---|---|---|---|
| Durable on-disk database | ✅ single .db file, ACID | ✅ L4: per-table column files + MANIFEST (schema, row counts, epoch, checksums); crash-safe commit (temp → fsync → atomic manifest rename → dir fsync); recovery-on-open verifies every file | [#4] · Q18 |
| Transactions / rollback | ✅ full ACID | 🟡 L4: atomic epoch commits (single- and multi-table), a failed commit is not published; no rollback/abort API | [#4] |
| WAL / crash recovery | ✅ | 🟡 no WAL — immutable epoch files + atomic manifest rename; kill -9 recovery gate | [#4] · [crash gate](issue_checks.md) |
| Data types | ✅ INTEGER/REAL/TEXT/BLOB/NULL + type affinity | 🟡 f64 numeric + dictionary-encoded TEXT + f32 vector columns; no i64, NULL or BLOB | [#1] · [#9] |
| Indexes | ✅ B-tree, unique, partial, expression, multi-column | ✅ sorted-PK array index; per-column per-tile zone maps; sparse PK index; per-tile bloom filters. ❌ no general B-tree; no unique, partial, expression or multi-column indexes | [#7] · Q21–Q23 |
| Constraints (PK/FK/UNIQUE/CHECK/NOT NULL) | ✅ enforced | 🟡 cross-table FK existence checked at commit (violation aborts the commit unpublished); PK/UNIQUE/CHECK/NOT NULL not enforced | [#4] |
| Compression | ❌ (page-level via extensions) | ✅ F1: per-tile codecs (Raw, Delta, DoubleDelta, Gorilla/XOR, LZ4) — smallest wins per 1024-row tile; `.ccol` sidecars. Sizes and query cost are workload-dependent; read the [codec scope check](checks/codec/README.md) first | [#5] |
| Backup / vacuum / incremental blob IO | ✅ | ❌ | — code inspection 2026-12-16 |
| Data interchange (ingest/export) | 🟡 (.import/.dump, no Arrow/Parquet core) | ✅ F7: CSV, JSONL and TSV ingest; Arrow IPC file format and Parquet import/export; all ingest uses the normal store writer/epoch path | [#11] · [#130] |
| File-format compatibility (.db) | — | ❌ no .db reader/writer (separate owner decision); [#229] is a proposed external-reader spec only | — pending owner |
| In-browser storage | 🟡 via sqlite-wasm + OPFS | ✅ WASM + IndexedDB column-buffer demo; column buffers only — the L4 store format is not saved in the browser ([#83]) | [WASM lab](https://aikitllc.github.io/rul-sqlite/#wasm-live) |
| Concurrency model | ✅ 1 writer/DB (WAL: + parallel readers) | ✅ L4: 1 writer **per table** (same-table writers queue; different tables concurrent); readers pin an epoch and never block; multi-table commits lock in table-id order and publish one global epoch | [#4] · [reader checks](checks/readers/README.md) |

## Compute

| Capability | SQLite | rulite today | Source of truth |
|---|---|---|---|
| Query interface | ✅ SQL | 🟡 frame API (canonical for agents) + L3 SQL subset (`rulite-sql`, sqlparser-rs) compiling to the same frames: SELECT aggregates/filters/GROUP BY/ORDER BY/LIMIT, one inner equi-join, CREATE TABLE/INSERT/UPDATE/DELETE; anything outside = typed UNSUPPORTED | [#3] |
| Row output (SELECT … rows) | ✅ | 🟡 SQL-subset rows (single-table, joined, grouped/aggregate); the frame API returns scalars / group arrays | [#3] |
| Prepared plans / plan cache | ✅ prepared statements | ✅ F8: plan cache + projection/predicate pushdown; verify-once on Rul v1.3.1; the ≤1 µs target is met for the built-in SumAll handle only (#8 closed) — no general sub-µs guarantee | [#8] · [#50] |
| Aggregates COUNT/SUM | ✅ | ✅ Q1 full-scan COUNT+SUM · Q5 GROUP BY | Q1 · Q5 |
| MIN/MAX | ✅ | ✅ | Q6 |
| AVG | ✅ | ✅ composed SUM+COUNT; empty selection → NULL | Q7 |
| GROUP BY | ✅ any columns | ✅ multi-column, numeric and dictionary-TEXT keys | Q10 · Q13 |
| Filters | ✅ full expression language | ✅ comparisons, AND, IN, BETWEEN over numeric and TEXT; ❌ OR, NOT, LIKE, IS NULL, collation, case-insensitive | Q9 · Q11 · Q12 |
| JOIN | ✅ all types | ✅ one inner equi-join on one column pair (hash join; fan-out exact); ❌ outer, cross, multi-way, non-equality joins | [#2] · Q15–Q17 |
| Subqueries / CTE / set ops | ✅ | ❌ → post-L3 | — [#143] |
| ORDER BY / LIMIT on rows | ✅ | 🟡 SQL subset only (columns / aliases / ordinals, ASC/DESC, LIMIT/OFFSET); frame group arrays stay caller-sorted | [#3] |
| DISTINCT | ✅ | ✅ exact COUNT(DISTINCT) and SELECT DISTINCT; approximate distinct is a separate, explicitly named path | Q8 · [#6] |
| Approximate aggregates (distinct / quantiles) | ❌ (not in core SQLite) | ✅ F4: HyperLogLog approx-count-distinct + quantile sketch; SQL `APPROX_COUNT_DISTINCT`; firewalled by name/type from every exact gate | [#6] · Q24–Q25 |
| Window functions | ✅ | ❌ → post-L3 | — [#143] |
| Scalar/date/string functions | ✅ large library | ❌ no function library; TEXT equality/IN/GROUP BY/point only | [#1] · [#143] |
| Full-text search | ✅ FTS5 | ✅ F9: token inverted index over dictionary TEXT + `TextMatch` any/all/phrase composing with aggregates; build-at-load in RAM, not persisted in snapshots | [#12] |
| JSON functions | ✅ | ❌ (JSON is an F7 ingest format, not a query type) | — [#143] |
| Vector search | ❌ (extension: sqlite-vec) | ✅ F2 exact `NearestK`: f32 vector columns, squared-L2 + cosine, filter-then-search, persisted. 🟡 IVF and HNSW prototypes exist but are unwired and miss the #9 bar — exact stays the default path | [#9] · [PR #30] · [#34] · [#35] · [IVF check](checks/ivf/README.md) |
| Triggers / views | ✅ | ❌ triggers/views proper. 🟡 F3 maintained aggregates via the engine/store API only (no SQL surface) | [#10] |
| Intra-query parallelism | ❌ (single-thread per query) | ✅ measured: multicore path for ≥4M rows; threaded group-by | [parallel + WASM](parallel_and_wasm_2026-12-09.md) |
| Multi-client read throughput | 🟡 degrades at 8 clients (measured) | ✅ multi-reader throughput measured; epoch-pinned readers during durable commits (no torn snapshot in the check) | [reader checks](checks/readers/README.md) · [parallel + WASM](parallel_and_wasm_2026-12-09.md) |

## CRUD verdict

| Op | SQLite | rulite today | Source of truth |
|---|---|---|---|
| **C**reate | ✅ CREATE TABLE + INSERT row-by-row, transactional | ✅ L4 create_table + per-table batch append, epoch-committed; L3 SQL CREATE TABLE + INSERT … VALUES | [#4] · [#3] |
| **R**ead | ✅ everything | ✅ the shipped aggregate/point/range shapes plus TEXT and inner-join reads; 🟡 general row retrieval only via the L3 SQL subset | [#3] · Q1–Q17 |
| **U**pdate | ✅ in-place, any predicate | ✅ L4 snapshot-rebuild UPDATE (predicate shapes, f64 assignments); SQL UPDATE via L3 | [#4] · Q19 |
| **D**elete | ✅ any predicate + triggers/FK actions | ✅ L4 snapshot-rebuild DELETE (same predicate shapes); ❌ triggers/FK actions | [#4] · Q19 |

## Where the detail lives

- [compatibility_roadmap.md](compatibility_roadmap.md) — per-layer scope and bounds.
- [#143] — pinned roadmap, gates and the current hard gaps.
- [benchmarks_honestly.md](benchmarks_honestly.md) — what a number means, and the claim rules.
- [Data index](https://aikitllc.github.io/rul-sqlite/#index) — Q1–Q26 Query checks, data files, run history.
- Open gaps tracked today: [#9] ANN, [#13] generated columns + snapshot TTL, [#111] disk-delegated store, [#50] verify-once; the live list is in [#143].

[#1]: https://github.com/AIKitLLC/rul-sqlite/issues/1
[#2]: https://github.com/AIKitLLC/rul-sqlite/issues/2
[#3]: https://github.com/AIKitLLC/rul-sqlite/issues/3
[#4]: https://github.com/AIKitLLC/rul-sqlite/issues/4
[#5]: https://github.com/AIKitLLC/rul-sqlite/issues/5
[#6]: https://github.com/AIKitLLC/rul-sqlite/issues/6
[#7]: https://github.com/AIKitLLC/rul-sqlite/issues/7
[#8]: https://github.com/AIKitLLC/rul-sqlite/issues/8
[#9]: https://github.com/AIKitLLC/rul-sqlite/issues/9
[#10]: https://github.com/AIKitLLC/rul-sqlite/issues/10
[#11]: https://github.com/AIKitLLC/rul-sqlite/issues/11
[#12]: https://github.com/AIKitLLC/rul-sqlite/issues/12
[#13]: https://github.com/AIKitLLC/rul-sqlite/issues/13
[#34]: https://github.com/AIKitLLC/rul-sqlite/issues/34
[#35]: https://github.com/AIKitLLC/rul-sqlite/issues/35
[#50]: https://github.com/AIKitLLC/rul-sqlite/issues/50
[#83]: https://github.com/AIKitLLC/rul-sqlite/issues/83
[#111]: https://github.com/AIKitLLC/rul-sqlite/issues/111
[#130]: https://github.com/AIKitLLC/rul-sqlite/issues/130
[#143]: https://github.com/AIKitLLC/rul-sqlite/issues/143
[#229]: https://github.com/AIKitLLC/rul-sqlite/issues/229
[PR #30]: https://github.com/AIKitLLC/rul-sqlite/pull/30