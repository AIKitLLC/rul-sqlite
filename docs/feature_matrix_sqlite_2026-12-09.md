# rulite vs SQLite — feature matrix (2026-12-09; refreshed 2026-12-24)

**Last checked 2026-12-24** against `main` @ `147635d` (**Rul v1.3.3** @ `e63c76b5`, official `rul-lang/rul`, `arrow-*/parquet 60.2.0`, `sqlparser 0.64.0`, `oxc 0.164.0`, `zstd 0.14.6`, `lz4_flex 0.14.2`, SQLite 3.55.0 / `rusqlite 0.44`). See [`bench_compare_2026-12-25.md`](bench_compare_2026-12-25.md), [`benchmark.json`](benchmark.json), **1M/10M/100M scale matrix** ([`bench_scale_matrix_2026-12-21.md`](bench_scale_matrix_2026-12-21.md)), F2 ANN report ([`bench_compare_2026-12-21_ann.md`](bench_compare_2026-12-21_ann.md)), Quality+Speed trading report ([`bench_trading_2026-12-21.md`](bench_trading_2026-12-21.md)), 4-engine head-to-head ([`bench_head2head_2026-12-21.md`](bench_head2head_2026-12-21.md)), `RULB1` zstd/`SplitBlockBloom`/CRC32C ([`bench_bundle_dict_364.md`](bench_bundle_dict_364.md)), Parquet Range `PAR1` coalesce ([`bench_range_reader_229.md`](bench_range_reader_229.md)), and disk-spilling HashAgg/Grace Join ([`bench_spill_420.md`](bench_spill_420.md)).

Status key: ✅ shipped & measured · 🟡 partial / by composition · 📐 designed, not built · ❌ absent.

This refresh supersedes the 2026-12-16 refresh (and the 2026-12-10 **Last verified** stamps, issue #78):
32/37 rows carry positive evidence; 5 are marked —.

This is a map, not the evidence. Each row's **source of truth** is a tracking
issue, a PR, or a **Data index** entry (`Qn` = Query checks in the
[Data index](https://aikitllc.github.io/rul-sqlite/#index); same data in
[`reference.json`](reference.json)). Scope, numbers, machine class and caveats
live there and are not copied here. **—** means no positive evidence: an
absent feature confirmed by code inspection on 2026-12-24, or an explicitly
out-of-scope boundary (`.db` file compatibility).

Roadmap refs: L1 TEXT-dict [#1] · L2 hash JOIN [#2] · L3 SQL frontend [#3] ·
L4 persistence/transactions [#4] · F1 compression [#5] · F2 vectors [#9] ·
F3 maintained aggregates [#10] · F4 approx aggregates [#6] · F5 pruning/bloom [#7] ·
F7 ingest/Arrow [#11] · F8 plan cache [#8] · F9 FTS [#12].
Pinned start-here roadmap and open gaps: [#143].

## Storage

| Capability | SQLite | rulite today | Source of truth |
|---|---|---|---|
| Durable on-disk database | ✅ single .db file, ACID | ✅ L4: per-table column files + MANIFEST (schema, row counts, epoch, checksums); crash-safe commit (temp → fsync → atomic manifest rename → dir fsync); recovery-on-open verifies every file; streaming `.ccol`/dict/agg I/O + 1 MiB chunked checksums + zero-copy append ([PR #291]); zero-copy read-only `Store::open_mmap` + `VecStore::open_mmap` (`memmap2` ADR in [mmap_storage_adr.md](mmap_storage_adr.md), [#111] closed via [PR #341], 2-way verified on `1M × 768` `2.9 GiB` store); atomic multi-generation swap via `commit_tables` ([#304]); F-small commit-time generated columns + snapshot/table TTL ([#13] closed via [PR #334], MANIFEST v5). Mixed OLTP write workloads honestly compared vs SQLite ([#61], where SQLite wins) | [#4] · [#13] · [#61] · [#111] · [#304] · [PR #341] · Q18 |
| Transactions / rollback | ✅ full ACID | 🟡 L4: atomic epoch commits (single- and multi-table), a failed commit is not published; no rollback/abort API | [#4] |
| WAL / crash recovery | ✅ | 🟡 no WAL — immutable epoch files + atomic manifest rename + pinned-reader snapshot isolation ([#304]); kill -9 recovery gate | [#4] · [#304] · [crash gate](issue_checks.md) |
| Data types | ✅ INTEGER/REAL/TEXT/BLOB/NULL + type affinity | 🟡 f64 numeric + dictionary-encoded TEXT + f32 vector columns + ingest refinement types (`SafeInt53`, `U256`, `FixedSizeBinary(20/32)`, #375/#378/#382); no native runtime i64, NULL or BLOB | [#1] · [#9] · [#375] |
| Indexes | ✅ B-tree, unique, partial, expression, multi-column | ✅ sorted-PK array index (stable LSD radix build, [PR #292]); per-column per-tile zone maps with metadata-only `COUNT` ([#48]); sparse PK index; per-tile bloom filters + Parquet-compatible 256-bit `SplitBlockBloom` (`RULP2`, backward-compatible with `RULP1`, [#418]). ❌ no general B-tree; no unique, partial, expression or multi-column indexes | [#7] · [#47] · [#48] · [#418] · Q21–Q23 |
| Constraints (PK/FK/UNIQUE/CHECK/NOT NULL) | ✅ enforced | 🟡 cross-table FK existence checked at commit (violation aborts the commit unpublished); PK/UNIQUE/CHECK/NOT NULL not enforced | [#4] |
| Compression | ❌ (page-level via extensions) | ✅ F1: per-tile codecs (Raw, Delta, DoubleDelta, Gorilla/XOR, LZ4 `0.14`, Zstd `0.14`) — smallest wins per 1024-row tile (`.ccol` sidecars); Compact Store v3 adds LZ4 `.cvec` (`RULV2`) vector files ([#304]); `RULB1` single-file bundles support size-gated zstd (`DictionaryZstd`/`ColumnDataZstd`/`VectorDataZstd`, SHA-256 verified before decode, [#416]) and pure-Rust Castagnoli `crc32c_bytes` for local checks ([#418]). Sizes and query cost are workload-dependent; read the [codec scope check](checks/codec/README.md) and [`bench_bundle_dict_364.md`](bench_bundle_dict_364.md) first | [#5] · [#304] · [#416] · [#418] |
| Backup / vacuum / incremental blob IO | ✅ | ❌ | — code inspection 2026-12-24 |
| Data interchange (ingest/export) | 🟡 (.import/.dump, no Arrow/Parquet core) | ✅ F7: lossless CSV/TSV (preserving integers > 2^53 as `Text`), JSONL, Arrow IPC & Parquet `60.2.0` import/export (`#414`) + `ask_parquet` / `ask_arrow` ([#315]); `AsyncRangeReader` footer-first Parquet projection, zone-map pruning, coalesced `PAR1` header read (`0 unsafe`, `#417`, [`bench_range_reader_229.md`](bench_range_reader_229.md)); feature-gated `import-sqlite` bulk importer (isolated from `wasm32`, `#229`/`#415`); real-data snapshot examples ([#84], [#85], [#86]); all ingest uses the normal store writer/epoch path | [#11] · [#130] · [#229] · [#315] · [#414] · [#417] |
| File-format compatibility (.db) | — | ❌ no native `.db` runtime reader/writer — explicitly out of scope ([#4], [#319]); feature-gated `import-sqlite` is a read-only bulk importer only (`#229`, barred from `wasm32`/core crates by CI `cargo tree` guard in `#415`) | — out of scope ([#4] · [#229] · [#319]) |
| In-browser storage | 🟡 via sqlite-wasm + OPFS | ✅ `@aikitllc/rul-sqlite-wasm@0.4.0` live on npm + IndexedDB column-buffer demo (rebuilt with `ge`/`le`/`ne` filters, exact NaN `!=`, canonical `group_by`, CI staleness guard) + opt-in `Sq8`/`Bq1` vector search (`#373`) + standalone `wasm/lite/` `no_std` C-ABI profile (`2,801 B` raw / `2,188 B` gz, `#419`, zone-map/SBBF/filter-agg/CRC32C); column buffers only — the L4 store format is not saved in the browser ([#83]) | [WASM lab](https://aikitllc.github.io/rul-sqlite/#wasm-live) · [#373] · [#419] |
| Concurrency model | ✅ 1 writer/DB (WAL: + parallel readers) | ✅ L4: 1 writer **per table** (same-table writers queue; different tables concurrent); readers pin an epoch (`Reader` / consumer-local `ReadCursor`) and never block ([#304]); multi-table commits lock in table-id order and publish one global epoch | [#4] · [#304] · [reader checks](checks/readers/README.md) · [stream check](checks/stream/README.md) |

## Compute

| Capability | SQLite | rulite today | Source of truth |
|---|---|---|---|
| Query interface | ✅ SQL | 🟡 frame API (canonical for agents) + L3 SQL subset (`rulite-sql`, `sqlparser 0.64.0`, `#412`) compiling to the same frames, with direct `SqlDb::load_table_f64` + 64-entry LRU AST cache (`#415`) and parameterized SQLi-immune `sql_render` (`$1`/`?1` for Postgres/DuckDB/SQLite, `#421`): SELECT aggregates/filters/GROUP BY/ORDER BY/LIMIT, one inner equi-join, CREATE TABLE/INSERT/UPDATE/DELETE; anything outside = typed UNSUPPORTED (verified by 228-statement parity, Non-TPC 8-shape suite [#317], L3 error-message matrix [#319], `sql_render_parity`, and sqllogictest-format runner with 53 SQLite-checked seed statements — no upstream corpus claimed [#36]) | [#3] · [#36] · [#317] · [#319] · [#412] · [#415] · [#421] |
| Row output (SELECT … rows) | ✅ | 🟡 SQL-subset rows (single-table, joined, grouped/aggregate); the frame API returns scalars / group arrays | [#3] |
| Prepared plans / plan cache | ✅ prepared statements | ✅ F8: plan cache + projection/predicate pushdown; verify-once on Rul v1.3.3 (`e63c76b5`, `VerifiedHandle` / `rul::engine::VerifiedProgram` + Gap E `TileDecodeProvider`/`CcolTileProvider`, `verify_ns == 0` across `PlanCache`, `Engine`, `AmountGt`, `RulHost`, BM25, `rulite-vec`, and WASM; [#8] & [#50] closed); the ≤1 µs target is met for the built-in `SumAll` handle only — no general sub-µs guarantee | [#8] · [#50] · [#395] · [#407] |
| Aggregates COUNT/SUM | ✅ | ✅ Q1 full-scan COUNT+SUM · Q2 block-packed `AmountGt::execute_workers` (single-pass up to 100M+ rows) · Q5 GROUP BY (zone-map metadata-only `COUNT` in [#48]; benchmarked at 1M/10M/100M vs DuckDB 2.0.1 & SQLite 3.55.0 in [scale matrix](bench_scale_matrix_2026-12-21.md) and vs libSQL [#54]) | Q1 · Q2 · Q5 · [#42] · [#48] · [#54] · [scale matrix](bench_scale_matrix_2026-12-21.md) |
| MIN/MAX | ✅ | ✅ | Q6 |
| AVG | ✅ | ✅ composed SUM+COUNT; empty selection → NULL | Q7 |
| GROUP BY | ✅ any columns | ✅ multi-column, numeric and dictionary-TEXT keys; 4-way unrolled counts + native `i32` category path ([PR #295]); sorted `rul::cas` fast-paths (`#393`); disk-spilling `spill_group_by_sum_count` / `spill_group_by_i64_sum_count` under hard `memory_limit_bytes` (`#420`, [`bench_spill_420.md`](bench_spill_420.md)); Q5 compared against SQLite 3.55.0 ([sorter bound note](sqlite_upstream_groupby_2026-12-18.md)) | Q10 · Q13 · [#46] · [#393] · [#420] |
| Filters | ✅ full expression language | ✅ comparisons, AND, IN, BETWEEN over numeric and TEXT; ❌ OR, NOT, LIKE, IS NULL, HAVING, collation, case-insensitive (typed UNSUPPORTED enforced by [#319] matrix) | Q9 · Q11 · Q12 · [#319] |
| JOIN | ✅ all types | ✅ one inner equi-join on one column pair (hash join; fan-out exact) + disk-spilling Grace Hash Join `spill_hash_join_pairs` (`#420`, [`bench_spill_420.md`](bench_spill_420.md)) + zero-lookahead point-in-time `ASOF JOIN` kernels (`asof_join_backward_single`, `asof_join_backward_interleaved`, `asof_join_backward_by_key_sorted` + checked `i128` TCA in `rulite-kernels`, [#357], `408–567 M combined rows/s`, 2-way verified bit-exact vs C99 oracle in [trading report](bench_trading_2026-12-21.md)); ❌ outer, cross, multi-way, general non-equality SQL joins | [#2] · [#357] · [#420] · Q15–Q17 · [trading report](bench_trading_2026-12-21.md) |
| Subqueries / CTE / set ops | ✅ | ❌ → post-L3 (typed UNSUPPORTED in [#319] matrix) | — [#143] · [#319] |
| ORDER BY / LIMIT on rows | ✅ | 🟡 SQL subset only (columns / aliases / ordinals, ASC/DESC, LIMIT/OFFSET); frame group arrays stay caller-sorted | [#3] |
| DISTINCT | ✅ | ✅ exact COUNT(DISTINCT) and SELECT DISTINCT; approximate distinct is a separate, explicitly named path | Q8 · [#6] |
| Approximate aggregates (distinct / quantiles) | ❌ (not in core SQLite) | ✅ F4: HyperLogLog approx-count-distinct + quantile sketch; SQL `APPROX_COUNT_DISTINCT`; firewalled by name/type from every exact gate | [#6] · Q24–Q25 |
| Window functions | ✅ | ❌ → post-L3 | — [#143] |
| Scalar/date/string functions | ✅ large library | ❌ no function library; TEXT equality/IN/GROUP BY/point only | [#1] · [#143] |
| Full-text search | ✅ FTS5 | ✅ F9: token inverted index over dictionary TEXT + `TextMatch` any/all/phrase composing with aggregates; fused Delta→u32 posting decode + tile skip metadata + linear merges ([PR #293]); build-at-load in RAM, not persisted in snapshots | [#12] · [#52] |
| JSON functions | ✅ | ❌ (JSON is an F7 ingest format, not a query type) | — [#143] |
| Vector search | ❌ (extension: sqlite-vec) | ✅ F2 exact `NearestK`: f32 vector columns (raw `.vec` & LZ4 `.cvec`), squared-L2 + cosine, filter-then-search, dimension-aware `~2–3 MiB` work-stealing parallel search + L2 early-out ([#51] closed via [PR #332]), zero-copy demand-paged `VecStore::open_mmap` ([#111] closed via [PR #341]), Slice 2 delta/tombstone/compaction ([PR #347]). ✅ Opt-in ANN, Adaptive Planner & Persisted `RULQ1`/`RULH1` Mmap Sidecars (`rulite-index` + `rulite-vec`, [PR #348], [PR #349], [PR #356], [PR #358], [PR #360], [PR #362], [PR #366], [#357]): Direct-SIMD `Sq8Index` (+`dim` B/vec) & Split-Nibble `Sq4Index` (+`ceil(dim/2)` B/vec) + wave-parallel deterministic `HnswIndex` (`~142 B/vec`, 100% bit-identical across thread counts, persisted `.rulh` `RULH1` sidecars with zero-copy `.vec` mmap search) behind `Collection::build_ann` / `MmapCollection::{build_ann, persist_ann, load_persisted_ann, open_or_build_ann, persist_hnsw, load_persisted_hnsw, search_with_policy, search_hot_with_scratch, search_hot_filtered_with_scratch, search_hot_rows_with_scratch}` with explicit `QualityTarget` (`Exact100` / `High99` / `Fast95`) and exact `f64` rerank (bit-identical `Hit.distance`). Measured on Apple M1 Max (`target-cpu=native`, [ANN report](bench_compare_2026-12-21_ann.md), [trading report](bench_trading_2026-12-21.md), [4-engine head-to-head](bench_head2head_2026-12-21.md)): clears `#9`'s `≥0.95 @ ≥5×` bar on `1M × 128` uniform (`SQ8`: `1.000` recall @ `8.33×` L2 / `12.24×` Cosine) AND `1M × 768` disk-resident mmap (`2,929.7 MiB` on disk: `SQ8` `1.000` recall @ `16.38×` L2 / `13.17×` Cosine); persisted `.rulq` sidecars reopen in **`0.040 ms` L2 / `0.101 ms` Cosine** with **`3.57 MiB` / `3.71 MiB` dirty heap** (`201×–208×` smaller than in-RAM build); persisted `.rulh` HNSW builds in **`3.68–3.94 s`** (`5.0×` faster than 1T, tying DuckDB VSS L2) and reloads in **`4.02–4.15 ms`** (warm shape; `0.119–0.159 ms` over mmap `.vec`); zero-alloc `QuantScratch` hot search achieves **`104.9 µs` p50 / `149.1 µs` p99** on `16k × 128` (`recall@10 = 1.0000`) and **`0.183–0.210 ms` (`4,765–5,461 q/s`)** pre-filtered (`12.5%`) on `100k × 128` (`recall@10 = 1.0000`, `0 B` growth). **Caveats:** exact `search` / `nearest_k` remain default; SIMD speedup depends on `-C target-cpu=native` | [#9] · [PR #30] · [#34] · [#35] · [#39] · [#40] · [#51] · [#53] · [#102] · [#111] · [#357] · [PR #332] · [PR #341] · [PR #347] · [PR #348] · [PR #349] · [PR #356] · [PR #358] · [PR #360] · [PR #362] · [PR #366] · [ANN report](bench_compare_2026-12-21_ann.md) · [trading report](bench_trading_2026-12-21.md) · [4-engine head-to-head](bench_head2head_2026-12-21.md) |
| Triggers / views | ✅ | ❌ triggers/views proper. 🟡 F3 maintained aggregates via the engine/store API only (no SQL surface) | [#10] |
| Intra-query parallelism | ❌ (single-thread per query) | ✅ measured at 1M / 10M / 100M rows ([#42], [scale matrix](bench_scale_matrix_2026-12-21.md)): flat `AtomicUsize` work-stealing `SumAll` (`Q1`: `8.83 ms` @ 100M), block-packed `AmountGt::execute_workers` (`Q2`: `8.27 ms` @ 100M), canonical bit-exact `group_by_parallel` (`Q5`: `14.44 ms` @ 100M); dimension-aware `~2–3 MiB` work-stealing parallel `NearestK` ([PR #294], [PR #332]); wave-parallel deterministic HNSW ([PR #366]); parallel `Store` column commit & incremental disk-cached `graph_ingest` ([PR #335], [PR #337], [PR #338]) | [scale matrix](bench_scale_matrix_2026-12-21.md) · [parallel + WASM](parallel_and_wasm_2026-12-09.md) · [#42] · [#51] · [#234] · [PR #366] |
| Multi-client read throughput | 🟡 degrades at 8 clients (measured) | ✅ multi-reader throughput measured; epoch-pinned readers during durable commits (no torn snapshot in the check) | [reader checks](checks/readers/README.md) · [stream check](checks/stream/README.md) · [parallel + WASM](parallel_and_wasm_2026-12-09.md) |

## CRUD verdict

| Op | SQLite | rulite today | Source of truth |
|---|---|---|---|
| **C**reate | ✅ CREATE TABLE + INSERT row-by-row, transactional | ✅ L4 `create_table` + per-table batch append (zero-copy streaming append in [PR #291]), epoch-committed; L3 SQL `CREATE TABLE` + `INSERT … VALUES` | [#4] · [#3] · [#111] |
| **R**ead | ✅ everything | ✅ the shipped aggregate/point/range shapes plus TEXT and inner-join reads; 🟡 general row retrieval only via the L3 SQL subset | [#3] · Q1–Q17 |
| **U**pdate | ✅ in-place, any predicate | ✅ L4 snapshot-rebuild UPDATE (predicate shapes, f64 assignments); SQL UPDATE via L3 (mixed OLTP write trade-offs documented in [#61]) | [#4] · [#61] · Q19 |
| **D**elete | ✅ any predicate + triggers/FK actions | ✅ L4 snapshot-rebuild DELETE (same predicate shapes); ❌ triggers/FK actions | [#4] · Q19 |

## Where the detail lives

- [compatibility_roadmap.md](compatibility_roadmap.md) — per-layer scope and bounds.
- [#143] — pinned roadmap, gates and the current hard gaps.
- [benchmarks_honestly.md](benchmarks_honestly.md) — what a number means, and the claim rules (current benchmark baseline: SQLite 3.55.0 in [`benchmark.json`](benchmark.json) / [`reference.json`](reference.json)).
- [test_suites_2026-12-09.md](test_suites_2026-12-09.md) — SQL parity coverage, Non-TPC analytical suite ([#317]), and sqllogictest-format runner harness ([#36]).
- [Data index](https://aikitllc.github.io/rul-sqlite/#index) — Q1–Q26 Query checks, data files, run history.
- [mmap_storage_adr.md](mmap_storage_adr.md) — `memmap2` ADR, safety boundary, and 2-way verified `1M × 768` (`2.9 GiB`) mmap benchmarks ([#111]).
- Shipped on `main` (2026-12-21): [#51] `NearestK` chunk sweep ([PR #332]), [#13] F-small generated columns + TTL ([PR #334]), [#234] P1 incremental cached `graph_ingest` + `--expose-direct-tools` ([PR #335], [PR #337], [PR #338], [PR #339]), [#111] mmap-backed `.col`/`.vec` storage ([PR #341]), [#229] Slice 1 `AsyncRangeReader` Parquet projection & zone-map pruning ([PR #344]), [#102] Slice 2 `rulite-vec` delta/tombstones/compaction ([PR #347]), [#35]/[#102] Slice 3 opt-in HNSW ([PR #348]), [#9] Direct-SIMD SQ8/SQ4 + Adaptive Vector Planner ([PR #349]), zero-copy `MmapCollection` ANN ([PR #356], [`bench_compare_2026-12-21_ann.md`](bench_compare_2026-12-21_ann.md)), persisted `RULQ1` mmap ANN sidecars + zero-alloc hot search + point-in-time `ASOF JOIN` ([PR #358], [#357]), fixed-point OHLCV / drift-free rolling VWAP / sliding-window `TickRingFrame` & `VectorRingFrame` + CI-enforced [`vitals_lock.json`](vitals_lock.json) ([PR #360], [#357], [`bench_trading_2026-12-21.md`](bench_trading_2026-12-21.md)), flat-u32 SIMD SQ8/SQ4 + zero-alloc pre-filtered `MmapCollection` hot search + 4-engine head-to-head comparison ([PR #362], [`bench_head2head_2026-12-21.md`](bench_head2head_2026-12-21.md)), wave-parallel deterministic HNSW + persisted `RULH1` binary sidecars ([PR #366]), and 1M/10M/100M scale matrix vs DuckDB 2.0.1 & SQLite 3.55.0 + block-packed `AmountGt` & work-stealing `Q1`/`Q5` ([#42], [`bench_scale_matrix_2026-12-21.md`](bench_scale_matrix_2026-12-21.md)).
- Shipped on `main` (2026-12-22 → 2026-12-24): `rul-lang/rul v1.3.3` (`e63c76b5`, `#400`/`#407`), `v0.4.0` release + 8/14 crates on `crates.io` + `@aikitllc/rul-sqlite-wasm@0.4.0` on npm + OIDC Trusted Publishing workflows (`#406`/`#409`), 5 major crate upgrades (`lz4_flex 0.14`, `zstd 0.14`, `sqlparser 0.64`, `oxc 0.164`, `arrow/parquet 60.2`, `#410`–`#414`), `SqlDb::load_table_f64` + AST cache + `rusqlite` CI guard (`#415`), size-gated `RULB1` zstd bundles (`#416`), Parquet `PAR1` coalesce + `Waker::noop()` (`#417`, `0 unsafe`), and Alien-inspired issues `#418`–`#422` (`SplitBlockBloom`/`RULP2` + `crc32c_bytes`, `wasm/lite/` `2,801 B` raw / `2,188 B` gz, disk-spilling HashAgg & Grace Join, parameterized `sql_render`, and offline `proofs/lean4/` — local Lean kernel check `[SKIP]`).
- Open gaps tracked today: `rul` crates.io publish (still `0.1.0`, blocks 6/14 crates + MCP Registry), PyPI `rulite-vec` (`HTTP 404`), `#102` Slice 4 browser WASM demo, `#357` external trading ecosystem adapters, `#83` browser L4 store persistence; the live list is in [#143].

[#373]: https://github.com/AIKitLLC/rul-sqlite/pull/373
[#375]: https://github.com/AIKitLLC/rul-sqlite/issues/375
[#393]: https://github.com/AIKitLLC/rul-sqlite/pull/393
[#395]: https://github.com/AIKitLLC/rul-sqlite/pull/395
[#407]: https://github.com/AIKitLLC/rul-sqlite/pull/407
[#412]: https://github.com/AIKitLLC/rul-sqlite/pull/412
[#414]: https://github.com/AIKitLLC/rul-sqlite/pull/414
[#415]: https://github.com/AIKitLLC/rul-sqlite/pull/415
[#416]: https://github.com/AIKitLLC/rul-sqlite/pull/416
[#417]: https://github.com/AIKitLLC/rul-sqlite/pull/417
[#418]: https://github.com/AIKitLLC/rul-sqlite/issues/418
[#419]: https://github.com/AIKitLLC/rul-sqlite/issues/419
[#420]: https://github.com/AIKitLLC/rul-sqlite/issues/420
[#421]: https://github.com/AIKitLLC/rul-sqlite/issues/421
[#422]: https://github.com/AIKitLLC/rul-sqlite/issues/422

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
[#36]: https://github.com/AIKitLLC/rul-sqlite/issues/36
[#39]: https://github.com/AIKitLLC/rul-sqlite/issues/39
[#40]: https://github.com/AIKitLLC/rul-sqlite/issues/40
[#42]: https://github.com/AIKitLLC/rul-sqlite/issues/42
[#46]: https://github.com/AIKitLLC/rul-sqlite/issues/46
[#47]: https://github.com/AIKitLLC/rul-sqlite/issues/47
[#48]: https://github.com/AIKitLLC/rul-sqlite/issues/48
[#50]: https://github.com/AIKitLLC/rul-sqlite/issues/50
[#51]: https://github.com/AIKitLLC/rul-sqlite/issues/51
[#52]: https://github.com/AIKitLLC/rul-sqlite/issues/52
[#53]: https://github.com/AIKitLLC/rul-sqlite/issues/53
[#54]: https://github.com/AIKitLLC/rul-sqlite/issues/54
[#61]: https://github.com/AIKitLLC/rul-sqlite/issues/61
[#83]: https://github.com/AIKitLLC/rul-sqlite/issues/83
[#84]: https://github.com/AIKitLLC/rul-sqlite/issues/84
[#85]: https://github.com/AIKitLLC/rul-sqlite/issues/85
[#86]: https://github.com/AIKitLLC/rul-sqlite/issues/86
[#102]: https://github.com/AIKitLLC/rul-sqlite/issues/102
[#111]: https://github.com/AIKitLLC/rul-sqlite/issues/111
[#130]: https://github.com/AIKitLLC/rul-sqlite/issues/130
[#143]: https://github.com/AIKitLLC/rul-sqlite/issues/143
[#229]: https://github.com/AIKitLLC/rul-sqlite/issues/229
[#234]: https://github.com/AIKitLLC/rul-sqlite/issues/234
[#304]: https://github.com/AIKitLLC/rul-sqlite/issues/304
[#315]: https://github.com/AIKitLLC/rul-sqlite/issues/315
[#317]: https://github.com/AIKitLLC/rul-sqlite/issues/317
[#319]: https://github.com/AIKitLLC/rul-sqlite/issues/319
[#357]: https://github.com/AIKitLLC/rul-sqlite/issues/357
[PR #30]: https://github.com/AIKitLLC/rul-sqlite/pull/30
[PR #291]: https://github.com/AIKitLLC/rul-sqlite/pull/291
[PR #292]: https://github.com/AIKitLLC/rul-sqlite/pull/292
[PR #293]: https://github.com/AIKitLLC/rul-sqlite/pull/293
[PR #294]: https://github.com/AIKitLLC/rul-sqlite/pull/294
[PR #295]: https://github.com/AIKitLLC/rul-sqlite/pull/295
[PR #332]: https://github.com/AIKitLLC/rul-sqlite/pull/332
[PR #334]: https://github.com/AIKitLLC/rul-sqlite/pull/334
[PR #335]: https://github.com/AIKitLLC/rul-sqlite/pull/335
[PR #337]: https://github.com/AIKitLLC/rul-sqlite/pull/337
[PR #338]: https://github.com/AIKitLLC/rul-sqlite/pull/338
[PR #339]: https://github.com/AIKitLLC/rul-sqlite/pull/339
[PR #341]: https://github.com/AIKitLLC/rul-sqlite/pull/341
[PR #344]: https://github.com/AIKitLLC/rul-sqlite/pull/344
[PR #347]: https://github.com/AIKitLLC/rul-sqlite/pull/347
[PR #348]: https://github.com/AIKitLLC/rul-sqlite/pull/348
[PR #349]: https://github.com/AIKitLLC/rul-sqlite/pull/349
[PR #356]: https://github.com/AIKitLLC/rul-sqlite/pull/356
[PR #358]: https://github.com/AIKitLLC/rul-sqlite/pull/358
[PR #360]: https://github.com/AIKitLLC/rul-sqlite/pull/360
[PR #362]: https://github.com/AIKitLLC/rul-sqlite/pull/362
[PR #366]: https://github.com/AIKitLLC/rul-sqlite/pull/366
