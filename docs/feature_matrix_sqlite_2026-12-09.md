# rulite vs SQLite — feature matrix (2026-12-09; updated same day for Phase 1, Phase 2/L1, Phase 3/L2, Phase 4/L4, Phase 5/L3, Phase 6/F7, Phase 6/F5, Phase 6/F4 and Phase 6/F2 exact stage)

Status key: ✅ shipped & measured · 🟡 partial / by composition · 📐 designed, not built · ❌ absent.

**Last verified** column (added 2026-12-10, issue #78): the date + evidence
(PR, harness gate, or bench doc) each row's status was last checked against.
Rows marked "—" carry no positive evidence: they are ❌-absent rows verified
by code inspection on 2026-12-10, or (the `.db` row) an owner decision that
is still pending. Count: 31/36 rows carry a PR/gate/bench-doc stamp; 5/36
are "—" rows. No stamp was guessed — a row without findable evidence says so.
Roadmap refs: L1 TEXT-dict, L2 hash JOIN, L3 SQL frontend, L4 persistence/transactions
(single-writer-per-table), F1 compression, F2 vectors, F3 maintained aggregates,
F4 approx aggregates, F5 pruning/bloom, F7 ingest/Arrow, F8 plan cache, F9 FTS.

## Storage

| Capability | SQLite | rulite today | Last verified |
|---|---|---|---|
| Durable on-disk database | ✅ single .db file, ACID | ✅ Phase 4 (L4): per-table column files + MANIFEST (tables/columns/row counts/epoch, per-column checksums), crash-safe commit (temp files → fsync → atomic manifest rename → dir fsync); kill -9 mid-commit recovery 20/20 rounds consistent | 2026-12-09 — PR #22 (L4); kill-9 20/20 in store tests |
| Transactions / rollback | ✅ full ACID | 🟡 Phase 4 (L4): atomic epoch commits (single- and multi-table, one epoch published after all swaps); no rollback/abort API beyond failed-commit-no-publish (incl. FK-check aborts) | 2026-12-09 — PR #22 (L4) |
| WAL / crash recovery | ✅ | 🟡 Phase 4 (L4): no WAL by design — immutable epoch files + atomic manifest rename; recovery = open latest manifest, checksums verified on open; kill -9 tested 20/20 | 2026-12-09 — PR #22 (L4); recovery-on-open in store tests |
| Data types | ✅ INTEGER/REAL/TEXT/BLOB/NULL + type affinity | 🟡 f64 + TEXT: Phase 2 (L1) dictionary-encoded TEXT (unique strings once + f64 code column, SoA/SIMD layout preserved); BLOB/NULL ❌; vectors ✅ Phase 6 (F2): fixed-dimension f32 vector columns beside the f64 columns (row-major, dim fixed at creation; see the Vector search row) | 2026-12-09 — PR #20 (L1 TEXT); PR #30 (F2 vectors) |
| Indexes | ✅ B-tree, unique, partial, expression, multi-column | ✅ Phase 6 (F5): one sorted-PK array index per table + generalised per-tile zone maps on ANY column (glue scan path, harness Q21) + sparse PK index (per-tile min/max over sorted PK, Q22) + per-tile bloom filters for equality membership (≥99% of missing-key checks at 1M rows answer with 0 column bytes read, Q23); the rul arena-0 zonemap fast path remains for its single-column DAG case | 2026-12-09 — PR #25 (F5); harness Q21–Q23 |
| Constraints (PK/FK/UNIQUE/CHECK/NOT NULL) | ✅ enforced | 🟡 Phase 4 (L4): cross-table FK existence checked at commit against the commit epoch, violation aborts the commit unpublished; PK/UNIQUE/CHECK/NOT NULL still ❌ (PK ordering only, by index construction) | 2026-12-09 — PR #22 (FK at commit) |
| Compression | ❌ (page-level via extensions) | ✅ Phase 6 (F1): per-tile codecs in `rulite-columns::codec` (Delta + DoubleDelta fixed-width FOR lanes, Gorilla/XOR, LZ4 via lz4_flex, Raw fallback; smallest encoding chosen per 1024-row tile at write time), persisted by `rulite-store` as `.ccol` sidecar files (per-tile codec ids in the sidecar header, manifest v2 references them via a per-column `enc` flag; checksums stay over decoded values); measured on the 1M-row events dataset: id 0.27% of raw, amount 25.24%, category 12.76%; Q1/Q2 tile-loop scans within 10% of uncompressed (Q1 1.00×, Q2 1.06–1.08×, same session) | 2026-12-09 — PR #27 (F1); sizes in bench_compare_2026-12-10_phase6-f2 series |
| Backup / vacuum / incremental blob IO | ✅ | ❌ | — absent; verified by code inspection 2026-12-10 |
| Data interchange (ingest/export) | 🟡 (.import/.dump, no Arrow/Parquet core) | ✅ Phase 6 (F7): `rulite-interchange` — CSV + JSONL ingest (row-numbered errors), Arrow IPC file-format import/export (1M-row round-trip bit-exact), Parquet import + export; all ingest via the normal store writer/epoch path; CSV ~517k rows/s, Arrow IPC ~2.43M rows/s ingest (1M rows, in-session) | 2026-12-09 — PR #24 (F7); interchange tests |
| File-format compatibility (.db) | — | ❌ separate Tony decision, not implied by L4 | — not built; owner decision pending (no evidence to verify) |
| In-browser storage | 🟡 via sqlite-wasm + OPFS | ✅ WASM + IndexedDB column buffers (demo verified live) | 2026-12-09 — WASM + IndexedDB demo verified live on Pages |
| Concurrency model | ✅ 1 writer/DB (WAL: + parallel readers) | ✅ Phase 4 (L4): 1 writer **per table** (same-table writers queue on the table mutex, different tables concurrent), readers pin an epoch and are never blocked; multi-table commits lock in increasing table-id order and publish one global epoch; tested (no lost appends, no torn cross-table reads) | 2026-12-09 — PR #22 (L4); store concurrency tests |

## Compute

| Capability | SQLite | rulite today | Last verified |
|---|---|---|---|
| Query interface | ✅ SQL | 🟡 frame API (canonical for agents) + Phase 5 (L3): SQL subset frontend (`rulite-sql`, sqlparser-rs) compiling down to the same frames/kernels — SELECT aggregates/filters/GROUP BY/ORDER BY/LIMIT, one inner equi-join, CREATE TABLE/INSERT/UPDATE/DELETE; everything outside the subset = typed UNSUPPORTED | 2026-12-09 — PR #23 (L3); 228-statement parity suite |
| Row output (SELECT … rows) | ✅ | 🟡 Phase 5 (L3): row output for the SQL subset (projected columns over filtered single-table and joined rows, plus grouped/aggregate rows); the frame API itself still returns scalars / group arrays | 2026-12-09 — PR #23 (L3) |
| Aggregates COUNT/SUM | ✅ | ✅ measured, ~150× (Q1 full-scan COUNT+SUM) and ~347× (Q5 GROUP BY) vs SQLite on 1M rows — bench+compare 2026-12-10 (Phase 6, F2) | 2026-12-09 — docs/bench_compare_2026-12-10_phase6-f2.md (final program run) |
| MIN/MAX | ✅ | ✅ Phase 1: genuine rul ReduceMin/ReduceMax programs; filtered MIN/MAX via masked-reduce programs (sentinel composition); empty selection → NULL, exact vs SQLite on 1M rows (harness Q6) | 2026-12-09 — PR #19; harness Q6 |
| AVG | ✅ | ✅ Phase 1: native composed frame — SUM+COUNT in one engine call, exact f64 semantics on integer-valued data; empty → NULL (harness Q7) | 2026-12-09 — PR #19; harness Q7 |
| GROUP BY | ✅ any columns | ✅ single numeric column glue single-pass (measured ~229× at v3); Phase 1: multi-column GROUP BY, single-pass glue, exact vs SQLite on (category, amount) and (category, bucket) (harness Q10); Phase 2 (L1): GROUP BY on a TEXT column returning string keys in BINARY order, exact vs SQLite on city (~200 distinct) and status (harness Q13) | 2026-12-09 — PR #19 (Q10); PR #20 (Q13, TEXT) |
| Filters | ✅ full expression language | ✅ comparison predicates on numeric columns (single-predicate fast paths); Phase 1: multi-predicate AND frames (incl. BETWEEN via Ge+Lt/Le) feeding COUNT/SUM/MIN/MAX/AVG, exact vs SQLite (harness Q9); Phase 2 (L1): TEXT equality + IN filters via dictionary codes feeding COUNT/SUM/MIN/MAX/AVG, exact vs SQLite (harness Q11/Q12); LIKE/substring/collation/case-insensitive ❌ by L1 design — clear UNSUPPORTED error, never a wrong result | 2026-12-09 — PR #19 (Q9); PR #20 (Q11/Q12, TEXT) |
| JOIN | ✅ all types | ✅ Phase 3 (L2): inner equi-join on one key column pair — glue hash join (build on the smaller side, joined row-index pairs, frame aggregates over gathered columns), exact vs SQLite on 1M rows incl. fan-out with duplicate keys on both sides and one-side-only keys dropped (harness Q15–Q17); outer/cross/multi-way/non-equality joins ❌ (out of L2 scope) | 2026-12-09 — PR #21 (L2); harness Q15–Q17 |
| Subqueries / CTE / set ops | ✅ | ❌ → post-L3 | — absent; verified by code inspection 2026-12-10 |
| ORDER BY / LIMIT on rows | ✅ | 🟡 Phase 5 (L3): ORDER BY (cols/aliases/ordinals, ASC/DESC) + LIMIT/OFFSET over row, grouped and aggregate SQL output; frame-API group arrays still caller-sorted | 2026-12-09 — PR #23 (L3) |
| DISTINCT | ✅ | ✅ Phase 1: exact COUNT DISTINCT, hash-set glue kernel, exact vs SQLite on category and amount (harness Q8); Phase 6 (F4): APPROXIMATE distinct via HyperLogLog as a separate, explicitly-named shape/function (see next row) — the exact path is unchanged | 2026-12-09 — PR #19 (Q8, exact); PR #26 (F4, approx) |
| Approximate aggregates (distinct / quantiles) | ❌ (not in core SQLite) | ✅ Phase 6 (F4): frame shapes `ApproxCountDistinct` (HyperLogLog, p=14, state exactly 16,384 B, merge = register max = union sketch byte-for-byte) and `ApproxQuantile` (t-digest-style centroid sketch, ≤1,000 centroids, state ≤16,016 B, mergeable), plus SQL `APPROX_COUNT_DISTINCT` (separate test, NOT in the 228-statement exact parity suite). Measured at 1M rows (harness Q24/Q25 + kernels tests over 5 distributions): count-distinct rel error ≤0.800% (bound <2%), quantile rank error p50 ≤0.171% / p99 ≤0.012% single-pass and ≤0.368% merged (bound ≤1%). Approximate results are type/name-firewalled from every exact gate | 2026-12-09 — PR #26 (F4); harness Q24/Q25 |
| Window functions | ✅ | ❌ deferred post-L3 | — absent; verified by code inspection 2026-12-10 |
| Scalar/date/string functions | ✅ large library | ❌ (TEXT equality/IN/GROUP BY/point only via L1 dictionary codes; no string function library) | 2026-12-09 — PR #20 (L1 scope: TEXT eq/IN/GROUP BY only, rest UNSUPPORTED) |
| Full-text search | ✅ FTS5 | ✅ F9: token inverted index over L1 text (Unicode-lowercase, alphanumeric-run tokens), postings F1-delta-compressed, TextMatch any/all/phrase composing with aggregates (search-then-sum); 1M-doc posting sets exact, phrase == brute force on 10k; build-at-load in-RAM v1 (not persisted in snapshots) | 2026-12-09 — PR #29 (F9); index FTS tests |
| JSON functions | ✅ | ❌ (JSON is an ingest format via F7, not a query type) | — absent as a query type; verified by code inspection 2026-12-10 |
| Vector search | ❌ (extension: sqlite-vec) | ✅ Phase 6 (F2, EXACT stage): fixed-dimension f32 vector columns (row-major SoA, dim fixed at creation, mismatched inserts/loads + non-finite components = hard errors) + `NearestK { vector_col, query, k, filter? }` exact brute-force search — squared-L2 + cosine, f64 accumulation, (distance, row-id) deterministic tie-break; filter-then-search composes with the predicate/F5-pruning selection paths (distances only over selected rows). Exactness == independent reference brute force at 100k × 128 (gated, harness Q26) and at the full 1M × 128 estimate scale (`vector_bench`, k=10 identical, both metrics); measured exact throughput @1M × 128: L2 9.86 q/s, cosine 8.44 q/s, filtered (62.5k candidates) 89.77 q/s. Persistence ✅ via the Phase-4 store (manifest v4, `.vec` files, round-trip bit-exact). ANN (IVF/HNSW) stage ❌ not built — roadmap builds it only when a measured workload needs it; its bar is recall@10 ≥0.95 at ≥49.3 q/s (5× the measured exact number); issue #9 stays open for it | 2026-12-09 — PR #30 (F2 exact stage); harness Q26 |
| Triggers / views | ✅ | ❌ triggers/views proper; 🟡 F3 maintained aggregates ✅ (Phase 6, 2026-12-09): store-level registry (whole-table COUNT+SUM, GROUP BY count/sum, F4 HLL approx-count-distinct) maintained incrementally on append and committed in the same epoch + same atomic manifest publish as the data; state versioned per epoch (pinned readers see their epoch's state), persisted in the manifest (v3) and per-epoch `.agg` state files; readers answer in O(groups) — measured 0.028 µs @100k rows / 0.043 µs @1M rows (bound <10 µs); maintained state after 1M appends == from-scratch exactly (incl. HLL register bytes); per-row incremental cost 13.3 ns ≤ scan cost 15.1–15.6 ns; kill-9 with aggregates registered 12/12 consistent; UPDATE/DELETE commits rebuild state from scratch (documented v1 behaviour); engine/store API only, no SQL surface | 2026-12-09 — PR #28 (F3 maintained aggregates); triggers/views absent by inspection |
| Intra-query parallelism | ❌ (single-thread per query) | ✅ measured: MultiCore ≥4M rows, threaded group-by ~2.95× @16M | 2026-12-09 — docs/parallel_and_wasm_2026-12-09.md |
| Multi-client read throughput | 🟡 degrades at 8 clients (measured) | ✅ measured ~4M point ops/s flat | 2026-12-09 — docs/parallel_and_wasm_2026-12-09.md |

## CRUD verdict

| Op | SQLite | rulite today | Last verified |
|---|---|---|---|
| **C**reate | ✅ CREATE TABLE + INSERT row-by-row, transactional | ✅ Phase 4 (L4): create_table DDL (global DDL lock) + row-batch append API per table, committed as a new epoch; bulk load still available; Phase 5 (L3): SQL CREATE TABLE + INSERT ... VALUES (multi-row) into the SQL frontend's catalog | 2026-12-09 — PR #22 (store DDL/append); PR #23 (SQL CREATE/INSERT) |
| **R**ead | ✅ everything | ✅ for the shipped aggregate/point/range shapes (the product's strength) + Phase 2 TEXT equality/IN/GROUP BY/point-by-key + Phase 3 inner equi-join aggregates/GROUP BY over joined rows; 🟡 general row retrieval only via the Phase 5 (L3) SQL subset | 2026-12-09 — PR #20/#21 (TEXT/JOIN reads); PR #23 (row output) |
| **U**pdate | ✅ in-place, any predicate | ✅ Phase 4 (L4): UPDATE via snapshot-rebuild commit — frame predicate shapes (single/multi-predicate AND) select rows, f64 assignments applied, new snapshot committed atomically as a new epoch; exact vs SQLite after every scripted step (bench tests) + harness Q19 | 2026-12-09 — PR #22; harness Q19 |
| **D**elete | ✅ any predicate + triggers/FK actions | ✅ Phase 4 (L4): DELETE via snapshot-rebuild commit with the same predicate shapes; exact vs SQLite after every scripted step + harness Q19; triggers/FK actions ❌ | 2026-12-09 — PR #22; harness Q19 |

## Coverage estimate (rough, labelled as estimate — not measured)

- Storage: ~45% of SQLite's surface (Phase 4/L4: durability stack shipped — manifest, crash-safe epoch commits, recovery-on-open; still no .db format, no WAL, no backup/vacuum).
- Compute: ~40% overall — but ~90% of the narrow agent-analytics shapes it targets
  (scan/filter/aggregate/group-by/point on numeric data, now incl. TEXT equality/IN/
  group-by/point via L1 dictionary codes and inner equi-join aggregates via L2).
- CRUD: C ~80% (DDL + batch append; no single-row INSERT API), R ~60% (aggregates yes, rows no), U ~70%, D ~70% (snapshot-rebuild semantics, predicate shapes only) → a read-optimised analytics kernel that now persists and supports epoch-committed C/U/D. It is not yet a general OLTP database (no SQL frontend — L3 — and no row output).
- The honest one-liner: **rulite already out-computes SQLite on its chosen terrain and
  cannot yet replace SQLite where full SQL or OLTP semantics are required — durability +
  C/U/D via epoch commits landed in Phase 4 (L4), and the L3 SQL subset frontend in
  Phase 5 (exact vs SQLite on a 228-statement self-built suite).** Remaining gaps are
  the post-L3 list (subqueries, OR, window functions, expressions, .db file format).
