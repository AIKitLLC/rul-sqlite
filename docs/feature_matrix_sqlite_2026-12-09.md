# rulite vs SQLite — feature matrix (2026-12-09; updated same day for Phase 1, Phase 2/L1 and Phase 3/L2)

Status key: ✅ shipped & measured · 🟡 partial / by composition · 📐 designed, not built · ❌ absent.
Roadmap refs: L1 TEXT-dict, L2 hash JOIN, L3 SQL frontend, L4 persistence/transactions
(single-writer-per-table), F1 compression, F2 vectors, F3 maintained aggregates,
F4 approx aggregates, F5 pruning/bloom, F7 ingest/Arrow, F8 plan cache, F9 FTS.

## Storage

| Capability | SQLite | rulite today |
|---|---|---|
| Durable on-disk database | ✅ single .db file, ACID | ❌ RAM-resident snapshots; raw .f64 column files only, no manifest/crash safety → L4 📐 |
| Transactions / rollback | ✅ full ACID | ❌ → L4 📐 (commit epoch design) |
| WAL / crash recovery | ✅ | ❌ → L4 |
| Data types | ✅ INTEGER/REAL/TEXT/BLOB/NULL + type affinity | 🟡 f64 + TEXT: Phase 2 (L1) dictionary-encoded TEXT (unique strings once + f64 code column, SoA/SIMD layout preserved); BLOB/NULL ❌, vectors → F2 |
| Indexes | ✅ B-tree, unique, partial, expression, multi-column | 🟡 one sorted-PK array index per table + zone maps (arena-0) → F5 generalises |
| Constraints (PK/FK/UNIQUE/CHECK/NOT NULL) | ✅ enforced | ❌ (PK ordering only, by index construction) |
| Compression | ❌ (page-level via extensions) | ❌ → F1 (codecs per tile) |
| Backup / vacuum / incremental blob IO | ✅ | ❌ |
| File-format compatibility (.db) | — | ❌ separate Tony decision, not implied by L4 |
| In-browser storage | 🟡 via sqlite-wasm + OPFS | ✅ WASM + IndexedDB column buffers (demo verified live) |
| Concurrency model | ✅ 1 writer/DB (WAL: + parallel readers) | 📐 designed 1 writer **per table** + lock-free snapshot readers (L4); today: read-only snapshots, parallel readers ✅ measured |

## Compute

| Capability | SQLite | rulite today |
|---|---|---|
| Query interface | ✅ SQL | 🟡 frame API only (canonical for agents); SQL → L3 📐 |
| Row output (SELECT … rows) | ✅ | ❌ results are scalars / group arrays only |
| Aggregates COUNT/SUM | ✅ | ✅ measured, ~130–270× SQLite on 1M-row scans |
| MIN/MAX | ✅ | ✅ Phase 1: genuine rul ReduceMin/ReduceMax programs; filtered MIN/MAX via masked-reduce programs (sentinel composition); empty selection → NULL, exact vs SQLite on 1M rows (harness Q6) |
| AVG | ✅ | ✅ Phase 1: native composed frame — SUM+COUNT in one engine call, exact f64 semantics on integer-valued data; empty → NULL (harness Q7) |
| GROUP BY | ✅ any columns | ✅ single numeric column glue single-pass (measured ~229× at v3); Phase 1: multi-column GROUP BY, single-pass glue, exact vs SQLite on (category, amount) and (category, bucket) (harness Q10); Phase 2 (L1): GROUP BY on a TEXT column returning string keys in BINARY order, exact vs SQLite on city (~200 distinct) and status (harness Q13) |
| Filters | ✅ full expression language | ✅ comparison predicates on numeric columns (single-predicate fast paths); Phase 1: multi-predicate AND frames (incl. BETWEEN via Ge+Lt/Le) feeding COUNT/SUM/MIN/MAX/AVG, exact vs SQLite (harness Q9); Phase 2 (L1): TEXT equality + IN filters via dictionary codes feeding COUNT/SUM/MIN/MAX/AVG, exact vs SQLite (harness Q11/Q12); LIKE/substring/collation/case-insensitive ❌ by L1 design — clear UNSUPPORTED error, never a wrong result |
| JOIN | ✅ all types | ✅ Phase 3 (L2): inner equi-join on one key column pair — glue hash join (build on the smaller side, joined row-index pairs, frame aggregates over gathered columns), exact vs SQLite on 1M rows incl. fan-out with duplicate keys on both sides and one-side-only keys dropped (harness Q15–Q17); outer/cross/multi-way/non-equality joins ❌ (out of L2 scope) |
| Subqueries / CTE / set ops | ✅ | ❌ → post-L3 |
| ORDER BY / LIMIT on rows | ✅ | ❌ (no row output); group arrays caller-sorted |
| DISTINCT | ✅ | ✅ Phase 1: exact COUNT DISTINCT, hash-set glue kernel, exact vs SQLite on category and amount (harness Q8); approx distinct → F4 |
| Window functions | ✅ | ❌ deferred post-L3 |
| Scalar/date/string functions | ✅ large library | ❌ (TEXT equality/IN/GROUP BY/point only via L1 dictionary codes; no string function library) |
| Full-text search | ✅ FTS5 | ❌ → F9 (after L1) |
| JSON functions | ✅ | ❌ (JSON is an ingest format via F7, not a query type) |
| Vector search | ❌ (extension: sqlite-vec) | ❌ → F2 (NearestK frame) |
| Triggers / views | ✅ | ❌ → F3 covers maintained aggregates only |
| Intra-query parallelism | ❌ (single-thread per query) | ✅ measured: MultiCore ≥4M rows, threaded group-by ~2.95× @16M |
| Multi-client read throughput | 🟡 degrades at 8 clients (measured) | ✅ measured ~4M point ops/s flat |

## CRUD verdict

| Op | SQLite | rulite today |
|---|---|---|
| **C**reate | ✅ CREATE TABLE + INSERT row-by-row, transactional | 🟡 bulk load only: build/load whole columns (native files, WASM add_column, JS materialiser); no row INSERT API, no schema DDL |
| **R**ead | ✅ everything | ✅ for the shipped aggregate/point/range shapes (the product's strength) + Phase 2 TEXT equality/IN/GROUP BY/point-by-key + Phase 3 inner equi-join aggregates/GROUP BY over joined rows; ❌ general row retrieval |
| **U**pdate | ✅ in-place, any predicate | ❌ snapshots are immutable — update = rebuild & swap a snapshot (works for derived data, not OLTP) → L4 epoch commits |
| **D**elete | ✅ any predicate + triggers/FK actions | ❌ same as Update: only whole-snapshot replacement |

## Coverage estimate (rough, labelled as estimate — not measured)

- Storage: ~20% of SQLite's surface (the read-side structures exist; durability stack is design-only).
- Compute: ~40% overall — but ~90% of the narrow agent-analytics shapes it targets
  (scan/filter/aggregate/group-by/point on numeric data, now incl. TEXT equality/IN/
  group-by/point via L1 dictionary codes and inner equi-join aggregates via L2).
- CRUD: C ~40% (bulk only), R ~60% (aggregates yes, rows no), U 0%, D 0% → not yet a
  general CRUD database. It is, today, a read-optimised analytics kernel with bulk load.
- The honest one-liner: **rulite already out-computes SQLite on its chosen terrain and
  cannot yet replace SQLite anywhere CRUD + durability are required.** Closing order:
  L4 (durability + U/D via epoch commits) → L1 (TEXT) → L2 (JOIN) → L3 (SQL) per roadmap.
