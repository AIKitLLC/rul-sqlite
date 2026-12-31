# 10 Competitors × 3 Best Strengths — 30 Concrete Add-Ons for `rul-sqlite`

**Issue:** `#502` · **Date:** `2026-12-30-w3` · **Base commit:** `094415b` · **Status:** `final_wave3_approved` · **Core Principles Ref:** [`AIKitLLC/lumilink-be#8033`](https://github.com/AIKitLLC/lumilink-be/issues/8033) (`v1.1`) · **Generated from:** `COMPETITOR_ADDONS` in `scripts/compare_10_competitors_30axes.py` (Single Source of Truth) · **Scorecard:** [`competitor_matrix_30axes_2026-12-30-w3.md`](competitor_matrix_30axes_2026-12-30-w3.md)

> **Core Principles `v1.1` (`#8033`) Framing:** Root WHY First · SKY (Living Truth / No Embellishment / Proof-Only) · 2 Layers / 3 Filters · Untrusted Tool Output · Score = I x C / E (1-5) · Multi-options · WIP Backpressure & Ship-First · Closed-Loop OODA · Show Proof Hide Secrets. Zero fabricated benchmarks, zero unmerged items marked `SHIPPED_W3`, zero host-path/secret leaks. Every add-on carries explicit `Root WHY`, integer `Impact` / `Confidence` / `Effort` (`1..=5`), exact `Score = I × C ÷ E`, reversible zero-bloat design note, honest status enum, and verified repo `ref`.

## 1. Status Rollup (`10 × 3 = 30` Add-Ons)

Total: **`30`** (`10` competitors × `3`) · `I×C÷E` range: **`1.80` – `25.00`** (mean **`9.53`**).

| Status | Count | Meaning |
|---|---:|---|
| `EXISTING` | **9** | Already present on `main` prior to Wave 1 (`043d599`) |
| `SHIPPED_W1_W2` | **5** | Merged in Wave 1/Wave 2 (`#469`–`#490`, `main @ 094415b`) |
| `SHIPPED_W3` | **7** | Merged & approved in Wave 3 (`#498`/PR `#505`, `#499`/PR `#504`, `#500`/PR `#503`, `#501`/PR `#506`) |
| `ISSUE_OPENED` | **5** | Tracked by an open GitHub issue (not yet merged on `main`) |
| `DECLINED_OUT_OF_SCOPE` | **4** | Explicitly declined with `#8033` Root WHY (protects lean local-first mission) |

## 2. Prioritized `I × C ÷ E` Ranking (Highest ROI First)

| Rank | ID | Competitor | Strength | I | C | E | Score | Status | Target Crate | Ref |
|---:|---|---|---|---:|---:|---:|---:|---|---|---|
| 1 | `CR-1` | Chroma | Zero-extra-turn AI/MCP runtime onboarding (instructions + MCP Resources #8033) | 5 | 5 | 1 | **25.00** | `SHIPPED_W3` | `crates/mcp` | #500 (PR #503, docs/mcp_8033_alignment_2026-12-30.md) |
| 2 | `DF-2` | DataFus | Publishable Wave 0 crate hygiene & lockfile parity across workspace/bindings | 4 | 5 | 1 | **20.00** | `SHIPPED_W3` | `scripts/publish_crates.py` | #501 (PR #506, docs/alien_pit_wave3_2026-12-30.md) |
| 3 | `SQ-1` | SQLite | Parameterized SQLi-immune bindings ($1/?1) & safe SQL rendering | 4 | 5 | 1 | **20.00** | `EXISTING` | `rulite-sql` | #421 (crates/sql/src/render.rs) |
| 4 | `TL-2` | Turso | Wave 3 leaf-crate mutation ratchet (sexp_spec.aln + stats/sexp Rust PITest) | 4 | 5 | 1 | **20.00** | `SHIPPED_W3` | `crates/{stats,sexp}/tests` | #501 (PR #506, docs/alien_pit_wave3_2026-12-30.md) |
| 5 | `DK-2` | DuckDB | Footer-first HTTP 206 / S3 Range-pruned Parquet reader with PAR1 coalescing | 5 | 5 | 2 | **12.50** | `EXISTING` | `rulite-interchange` | #229 / #417 (docs/bench_range_reader_229.md) |
| 6 | `LA-1` | LanceDB | Zero-copy mmap vector sidecars (RULQ1/RULH1) & lossless Arrow refinement types | 5 | 5 | 2 | **12.50** | `EXISTING` | `rulite-index` | #363 / #369 (docs/bench_trading_2026-12-21.md) |
| 7 | `SV-1` | sq-vec | Tiny zero-daemon no_std WASM/edge footprint (<50 KiB lite ratchet) | 5 | 5 | 2 | **12.50** | `EXISTING` | `wasm/lite` | #419 (wasm/README.md) |
| 8 | `CR-2` | Chroma | Zero-Docker local-first RAG/codegraph MCP & multi-language SDK DX | 5 | 4 | 2 | **10.00** | `EXISTING` | `rulite-mcp` | #93 / #371 (docs/mcp_codegraph_proof_2026-12-18.md) |
| 9 | `TL-1` | Turso | Mutation-testing & formal verification rigor (alien-pit v2.0.0 + Rust PITest + Lean 4) | 5 | 4 | 2 | **10.00** | `SHIPPED_W1_W2` | `tests/alien_pit` | #477 / #490 (PR #496) / #422 |
| 10 | `CH-2` | chDB | Approximate quantile SQL aggregate APPROX_QUANTILE(col, q) via T-Digest | 4 | 5 | 2 | **10.00** | `SHIPPED_W3` | `rulite-sql` | #498 (PR #505, reuses #480) |
| 11 | `CH-3` | chDB | Zero-lookahead backward ASOF JOIN & fixed-point OHLCV / rolling VWAP kernels | 4 | 5 | 2 | **10.00** | `EXISTING` | `rulite-kernels` | #357 (docs/bench_trading_2026-12-21.md) |
| 12 | `DF-1` | DataFus | Composable zero-dep #![forbid(unsafe_code)] Layer 0 leaf crates | 4 | 5 | 2 | **10.00** | `SHIPPED_W1_W2` | `rulite-{digest,zonemap,stats,sexp}` | #473 / #474 / #487 (PR #494) / #489 (PR #492) |
| 13 | `DK-1` | DuckDB | Built-in statistical SQL aggregates (STDDEV/VAR/SKEWNESS/KURTOSIS) | 4 | 5 | 2 | **10.00** | `SHIPPED_W3` | `rulite-sql` | #498 (PR #505, reuses #487 / PR #494) |
| 14 | `LA-2` | LanceDB | Tamper-evident single-file bundle (RULB1) with SHA-256, Bloom pruning & fsync durability | 4 | 5 | 2 | **10.00** | `SHIPPED_W1_W2` | `rulite-store` | #364 / #418 / #483 / #485 |
| 15 | `QD-2` | Qdrant | Bounded max-heap top-K/IVF centroid pruning & NaN/range fail-closed hardening | 4 | 5 | 2 | **10.00** | `SHIPPED_W1_W2` | `rulite-index` | #488 (PR #493) |
| 16 | `SQ-2` | SQLite | Deterministic EXPLAIN <SELECT ...> query plan inspection | 4 | 5 | 2 | **10.00** | `SHIPPED_W3` | `rulite-sql` | #498 (PR #505, docs/bench_sql_addons_2026-12-30.md) |
| 17 | `SV-2` | sq-vec | Exact zero-build quantized vector scan with fast pre-filtering | 4 | 5 | 2 | **10.00** | `EXISTING` | `rulite-index` | #369 (docs/bench_head2head_2026-12-22.md) |
| 18 | `CH-1` | chDB | Multi-codec columnar compression & memory-bounded MT decompression | 5 | 5 | 3 | **8.33** | `SHIPPED_W1_W2` | `rulite-columns` | #469 / #471 / #476 (#484) |
| 19 | `CR-3` | Chroma | Post-compaction paraphrase/correction recall & silent-backend/damaged-call guards | 4 | 4 | 2 | **8.00** | `ISSUE_OPENED` | `rulite-mcp` | #468 |
| 20 | `PL-2` | Polars | Streaming zero-copy NDJSON / RFC 7464 ingestion with lossless >2^53 ints | 4 | 4 | 2 | **8.00** | `SHIPPED_W3` | `rulite-ndjson` | #499 (PR #504, docs/bench_ndjson_leaf_2026-12-30.md) |
| 21 | `QD-1` | Qdrant | Filtered dictionary metadata + unified hybrid search (dense + BM25 + FTS + RRF) | 5 | 4 | 3 | **6.67** | `EXISTING` | `rulite-vec` | #370 (crates/vec/src/hybrid_api.rs) |
| 22 | `PL-1` | Polars | Bounded-memory out-of-core disk spilling (HashAgg & Grace Hash Join) | 4 | 5 | 3 | **6.67** | `EXISTING` | `rulite-kernels` | #420 (docs/bench_spill_420.md) |
| 23 | `DK-3` | DuckDB | Full analytical SQL dialect (CTEs, windows, outer joins, i64/NULL/BLOB) & .db/lakehouse attach | 5 | 4 | 5 | **4.00** | `ISSUE_OPENED` | `rulite-sql` | #59 (docs/compatibility_roadmap.md) |
| 24 | `SQ-3` | SQLite | In-place B-Tree ACID WAL OLTP mutations (BEGIN/ROLLBACK/triggers/multi-writer PK) | 5 | 4 | 5 | **4.00** | `DECLINED_OUT_OF_SCOPE` | `rulite-store` | examples/sqlite-oltp/results_2026-12-18.md |
| 25 | `SV-3` | sq-vec | Lower vector build/ingest peak RSS & browser IndexedDB/OPFS snapshot persistence | 4 | 3 | 3 | **4.00** | `ISSUE_OPENED` | `rulite-vec` | #83 (docs/bench_head2head_2026-12-22.md) |
| 26 | `LA-3` | LanceDB | PQ / RaBitQ quantization, disk-exact rerank sidecars & faster bulk Arrow ingest | 4 | 4 | 4 | **4.00** | `ISSUE_OPENED` | `rulite-index` | #357 (docs/bench_head2head_2026-12-22.md) |
| 27 | `DF-3` | DataFus | Wide-table / extensible multi-column planner & larger SQLLogicTest corpus | 4 | 3 | 4 | **3.00** | `ISSUE_OPENED` | `rulite-engine` | #62 (also #38 ClickBench audit) |
| 28 | `QD-3` | Qdrant | Distributed Raft consensus, horizontal sharding & multi-tenant cloud server | 4 | 3 | 5 | **2.40** | `DECLINED_OUT_OF_SCOPE` | `rulite-engine` | docs/competitor_matrix_30axes_2026-12-30.md |
| 29 | `TL-3` | Turso | io_uring multi-writer MVCC (BEGIN CONCURRENT) & Hrana HTTP/WS replica protocol | 4 | 3 | 5 | **2.40** | `DECLINED_OUT_OF_SCOPE` | `rulite-store` | docs/competitor_matrix_30axes_2026-12-30.md |
| 30 | `PL-3` | Polars | GPU DataFrame execution (cudf-polars) & managed cloud execution | 3 | 3 | 5 | **1.80** | `DECLINED_OUT_OF_SCOPE` | `rulite-engine` | docs/competitor_matrix_30axes_2026-12-30.md |

## 3. Full Catalog: 10 Competitors × 3 Best Strengths

### SQLite (`sqlite`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `SQ-1` | Parameterized SQLi-immune bindings ($1/?1) & safe SQL rendering | Prevent SQL injection and ambiguous literal interpolation when agents or hosts render queries targeting Postgres/DuckDB/SQLite. | 4×5÷1 = **20.00** | `rulite-sql` | Zero-bloat pure-Rust renderer (render_select_query, render_table_ddl) in crates/sql/src/render.rs; keeps hot frame path untouched. | `EXISTING` | #421 (crates/sql/src/render.rs) |
| `SQ-2` | Deterministic EXPLAIN <SELECT ...> query plan inspection | Make scan, pushdown, join, aggregate, GROUP BY, and fail-closed errors visible up front (SQLite EXPLAIN QUERY PLAN ergonomics) before burning latency. | 4×5÷2 = **10.00** | `rulite-sql` | Emit deterministic (step, detail) rows from existing SQL planner without adding a second executor or modifying frame hot loops (O(AST), 210/45,862 B). | `SHIPPED_W3` | #498 (PR #505, docs/bench_sql_addons_2026-12-30.md) |
| `SQ-3` | In-place B-Tree ACID WAL OLTP mutations (BEGIN/ROLLBACK/triggers/multi-writer PK) | Would close A4/D2 OLTP gap, but conflicts with Root WHY: immutable-epoch columnar+vector+codegraph engine cannot duplicate SQLite's row-level B-Tree without bloating RSS/disk & breaking frame simplicity. | 5×4÷5 = **4.00** | `rulite-store` | Declined; reversible alternative is bulk import_sqlite_table for analytics or running SQLite alongside rul-sqlite for OLTP writes (36.86 KB vs 38.55 MB @ epoch 1,052). | `DECLINED_OUT_OF_SCOPE` | examples/sqlite-oltp/results_2026-12-18.md |

### DuckDB (`duckdb`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `DK-1` | Built-in statistical SQL aggregates (STDDEV/VAR/SKEWNESS/KURTOSIS) | SQL callers cannot invoke the already-shipped Sterbenz-shift rulite-stats leaf crate (#487), losing numerical exactness on 1e16-offset analytics. | 4×5÷2 = **10.00** | `rulite-sql` | Wire existing zero-dep #![forbid(unsafe_code)] Layer 0 rulite-stats directly into rulite-sql (1e16 var_pop 4.323e-6->5.116e-14, skew 1.432e-5->5.188e-20, 37/1,387 B constant, 41/41 PASS). | `SHIPPED_W3` | #498 (PR #505, reuses #487 / PR #494) |
| `DK-2` | Footer-first HTTP 206 / S3 Range-pruned Parquet reader with PAR1 coalescing | Cut remote object-store egress by 51.8%-93.8% on edge/R2 reads without downloading full Parquet files. | 5×5÷2 = **12.50** | `rulite-interchange` | Safe Waker::noop() (0 unsafe in range_reader.rs), header coalescing (22->21 and 4->3 requests), row-group zone-map pruning, isolated from wasm-edge. | `EXISTING` | #229 / #417 (docs/bench_range_reader_229.md) |
| `DK-3` | Full analytical SQL dialect (CTEs, windows, outer joins, i64/NULL/BLOB) & .db/lakehouse attach | E1 (-2.590 Bal ROI) and E2 (-1.320 Bal ROI) are the #1 and #6 code-controllable gaps vs DuckDB 2.0.1 LTS. | 5×4÷5 = **4.00** | `rulite-sql` | Stage incrementally on top of typed frames (SQL stays a frontend, never a second engine); preserve <=3% frame-path perf gate per compatibility_roadmap.md. | `ISSUE_OPENED` | #59 (docs/compatibility_roadmap.md) |

### Polars (`polars`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `PL-1` | Bounded-memory out-of-core disk spilling (HashAgg & Grace Hash Join) | Prevent OOM when analytical working sets exceed RAM while preserving explicit memory_limit_bytes backpressure. | 4×5÷3 = **6.67** | `rulite-kernels` | External TempSpillDir spilling cuts HashAgg RSS -49.6% & Grace Join -70.3% at 1.69-2.07x SSD cost; output Vec stays in RAM today (honest limit). | `EXISTING` | #420 (docs/bench_spill_420.md) |
| `PL-2` | Streaming zero-copy NDJSON / RFC 7464 ingestion with lossless >2^53 ints | Avoid serde_json DOM heap bloat and silent f64 truncation on ETH-wei/snowflake IDs while rejecting untrusted malformed/deeply nested streams. | 4×4÷2 = **8.00** | `rulite-ndjson` | New zero-dep #![forbid(unsafe_code)] WASM-safe Layer 0 leaf crate (flat_100k 7.36x, 4.82M/250.6 MB->0/0 B, ins -64.20%, cyc -63.82%, RSS -1.01%, 110k fuzz). | `SHIPPED_W3` | #499 (PR #504, docs/bench_ndjson_leaf_2026-12-30.md) |
| `PL-3` | GPU DataFrame execution (cudf-polars) & managed cloud execution | Heavy CUDA/cloud runtime conflicts with zero-daemon, single static binary, WASM/edge portability (<20 MiB RSS) target. | 3×3÷5 = **1.80** | `rulite-engine` | Declined; users needing GPU/cluster ETL can read/write Parquet/Arrow directly via Polars while keeping rul-sqlite lean for local-first edge/MCP. | `DECLINED_OUT_OF_SCOPE` | docs/competitor_matrix_30axes_2026-12-30.md |

### Apache DataFusion (`datafusion`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `DF-1` | Composable zero-dep #![forbid(unsafe_code)] Layer 0 leaf crates | Mirror DataFusion's modular crate graph so hashing, zone maps, exact moments, and s-expr parsing stay independently auditable, WASM-safe, and reusable. | 4×5÷2 = **10.00** | `rulite-{digest,zonemap,stats,sexp}` | Extracted 4 pure-Rust 0-ext-dep leaf crates (xtask check-dag enforces 18 crates, 69 deps, strict DAG layering, 0 unsafe). | `SHIPPED_W1_W2` | #473 / #474 / #487 (PR #494) / #489 (PR #492) |
| `DF-2` | Publishable Wave 0 crate hygiene & lockfile parity across workspace/bindings | Close red publish_crates.validate_wave_order() and missing vitals_lock entries so leaf crates stay release-ready while upstream rul 0.1.0 remains blocked. | 4×5÷1 = **20.00** | `scripts/publish_crates.py` | Registered rulite-sexp & rulite-stats in Wave 0 (validate_wave_order() OK) + vitals_lock.json + synced bindings/python/Cargo.lock to rul@679fc624 (rulite-ndjson Wave 0 follow-up pending). | `SHIPPED_W3` | #501 (PR #506, docs/alien_pit_wave3_2026-12-30.md) |
| `DF-3` | Wide-table / extensible multi-column planner & larger SQLLogicTest corpus | Narrow frame-advantage gap on 30-100 column tables (#62) and grow SQL verification depth beyond 53 seed statements toward DataFusion-class .slt coverage. | 4×3÷4 = **3.00** | `rulite-engine` | Add wide-table benchmark & opt-in .slt corpus runner without inflating core crate deps or claiming unrun upstream corpus results. | `ISSUE_OPENED` | #62 (also #38 ClickBench audit) |

### ClickHouse (chDB) (`chdb`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `CH-1` | Multi-codec columnar compression & memory-bounded MT decompression | Keep storage compact while preventing parallel decode cap overshoot and forged zstd raw_len memory bombs on untrusted bundles. | 5×5÷3 = **8.33** | `rulite-columns` | Raw/Delta/DoubleDelta/Gorilla/LZ4/Zstd + CompressionConfig::for_link_mbps + decode_threads_for_window (4T->1T @ 4 MiB cap; 64 MiB bomb 66.28->2.03 MiB RSS). | `SHIPPED_W1_W2` | #469 / #471 / #476 (#484) |
| `CH-2` | Approximate quantile SQL aggregate APPROX_QUANTILE(col, q) via T-Digest | Expose ClickHouse quantileTDigest-style bounded-memory tail latency/distribution queries directly in SQL using existing rulite-zonemap::TDigest. | 4×5÷2 = **10.00** | `rulite-sql` | Reuse Layer 0 rulite-zonemap::TDigest (compression=100; 1M alloc 8 MB->44 KB -99.44%, RSS -12.99%, fp -15.81%, err <=9.223e-4; fail-closed q/NaN/empty). | `SHIPPED_W3` | #498 (PR #505, reuses #480) |
| `CH-3` | Zero-lookahead backward ASOF JOIN & fixed-point OHLCV / rolling VWAP kernels | Deliver tick/time-series analytical speed (408-567 M rows/s ASOF, 197.9 M ticks/s OHLCV) without Python/Arrow IPC overhead or i64 drift. | 4×5÷2 = **10.00** | `rulite-kernels` | Pre-allocated AsofScratch + checked i128 OHLCV aggregation verified bit-exact vs C99 oracle; fail closed on unsorted timestamps. | `EXISTING` | #357 (docs/bench_trading_2026-12-21.md) |

### LanceDB (`lancedb`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `LA-1` | Zero-copy mmap vector sidecars (RULQ1/RULH1) & lossless Arrow refinement types | Achieve 0.270-0.392 ms cold open on 2.86 GiB 1M x 768 stores (3.57-3.71 MiB dirty heap) while rejecting precision-losing SafeInt53/U256/FSB ingests. | 5×5÷2 = **12.50** | `rulite-index` | MmapVecStore + checksum-bound RULQ1/RULH1 sidecars + SafeInt53/U256/FixedSizeBinary validators; zero full-file RAM materialization. | `EXISTING` | #363 / #369 (docs/bench_trading_2026-12-21.md) |
| `LA-2` | Tamper-evident single-file bundle (RULB1) with SHA-256, Bloom pruning & fsync durability | Close torn-rename crash risk and untrusted-bundle tampering while skipping negative lookups via Split-Block Bloom (RULP2/RULP3). | 4×5÷2 = **10.00** | `rulite-store` | Mandatory SHA-256 verify-before-decode (rulite-digest), single-frame zstd pre-validation, and sync_all() + fsync_dir() on publish/unpack. | `SHIPPED_W1_W2` | #364 / #418 / #483 / #485 |
| `LA-3` | PQ / RaBitQ quantization, disk-exact rerank sidecars & faster bulk Arrow ingest | Close C4 (-3.000 L1-C ROI) and 1M disk gap (533.6 MB LanceDB IVF_PQ vs 744.0 MB rulite) plus 100k bulk ingest gap (0.040-0.112 s vs 0.185-0.237 s). | 4×4÷4 = **4.00** | `rulite-index` | Add optional PQ/RaBitQ sidecar format reusing existing checksum header + batch Arrow column ingest without slowing SQ8/BQ1 hot loops. | `ISSUE_OPENED` | #357 (docs/bench_head2head_2026-12-22.md) |

### sqlite-vec (`sqlite_vec`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `SV-1` | Tiny zero-daemon no_std WASM/edge footprint (<50 KiB lite ratchet) | Enable instant browser/edge/Worker deployment where 10-30+ MB DuckDB/chDB WASM bundles are prohibitive. | 5×5÷2 = **12.50** | `wasm/lite` | no_std C-ABI core is 2,801 B raw / 2,188 B gz; pkg-web 381,372 B raw / 128,219 B gz; size-ratcheted in CI. | `EXISTING` | #419 (wasm/README.md) |
| `SV-2` | Exact zero-build quantized vector scan with fast pre-filtering | Keep sqlite-vec's zero-graph-build determinism (1.000 recall oracle) while eliminating its 718-921 ms @ 1M scalar pre-filter fallback. | 4×5÷2 = **10.00** | `rulite-index` | SQ8/SQ4/BQ1 flat exact scan + bitmap pre-filter (0.183-0.210 ms @ 100k hot 0-alloc; 2.25-2.41 ms @ 1M uniform filtered, 1.000 recall). | `EXISTING` | #369 (docs/bench_head2head_2026-12-22.md) |
| `SV-3` | Lower vector build/ingest peak RSS & browser IndexedDB/OPFS snapshot persistence | Narrow 1M x 128 build RSS gap (2,036.5 MiB rulite vs 543.0 MiB sqlite-vec) and persist L4 store snapshots in browser demos. | 4×3÷3 = **4.00** | `rulite-vec` | Stream-quantize chunks during build to avoid holding 3 full codecs in RAM simultaneously; add opt-in IndexedDB snapshot adapter outside core crate. | `ISSUE_OPENED` | #83 (docs/bench_head2head_2026-12-22.md) |

### Qdrant (`qdrant`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `QD-1` | Filtered dictionary metadata + unified hybrid search (dense + BM25 + FTS + RRF) | C5 (-7.400 L1-C ROI) is the #1 vector gap vs Qdrant; combine metadata filters, BM25, FTS, and deterministic 3-way RRF in one API. | 5×4÷3 = **6.67** | `rulite-vec` | hybrid_search + fuse_rrf_3way exist in crates/vec/src/hybrid_api.rs & crates/index/src/rrf.rs (honest gap: F9 text inverted index is RAM-only today). | `EXISTING` | #370 (crates/vec/src/hybrid_api.rs) |
| `QD-2` | Bounded max-heap top-K/IVF centroid pruning & NaN/range fail-closed hardening | Eliminate unbounded flatten+full-sort transient buffers on large-k / filtered IVF queries and prevent corrupted NaN/inverted-range pruning. | 4×5÷2 = **10.00** | `rulite-index` | Wire rulite-zonemap into pruning.rs + bounded heaps (ivf-p1-k16k alloc -97.3%, ivf-p4-k16k -88.5% / 1.83x min, ivf-p4-k10-filt -42.2%); 0 new unsafe. | `SHIPPED_W1_W2` | #488 (PR #493) |
| `QD-3` | Distributed Raft consensus, horizontal sharding & multi-tenant cloud server | Would lift E5 (+1.740 Bal ROI vs DuckDB), but violates zero-daemon local-first embedded/edge scope and adds heavy ops/consensus complexity. | 4×3÷5 = **2.40** | `rulite-engine` | Declined; use Qdrant Rust server for distributed billion-vector clusters while keeping rul-sqlite a single-node static binary / WASM library. | `DECLINED_OUT_OF_SCOPE` | docs/competitor_matrix_30axes_2026-12-30.md |

### Turso / libSQL (`turso_libsql`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `TL-1` | Mutation-testing & formal verification rigor (alien-pit v2.0.0 + Rust PITest + Lean 4) | Move from 'tests pass' to proof-grade mutation kill rates (Antithesis DST inspiration) with strict Report v3 schema & SHA-256 attestations. | 5×4÷2 = **10.00** | `tests/alien_pit` | Zero runtime overhead; pure-Alien specs (zonemap 100%, stats 84/84=100%) + Rust PITest (bloom 9600, zonemap 9750, tdigest 6500, frames 9795 bps). Caveat: Lean [SKIP] locally. | `SHIPPED_W1_W2` | #477 / #490 (PR #496) / #422 |
| `TL-2` | Wave 3 leaf-crate mutation ratchet (sexp_spec.aln + stats/sexp Rust PITest) | Extend #490 mutation coverage and --max-drop-bps 0 ratchet to the two new Wave 2 leaf crates (rulite-stats, rulite-sexp) per Closed-Loop OODA. | 4×5÷1 = **20.00** | `crates/{stats,sexp}/tests` | Added pure-Alien sexp_spec.aln (10000 bps) + stats_rs (7142->9428 bps, +2286) + sexp_rs (7407->9259 bps, +1852) + non-tautological closed-form tests & Report v3 JSONs. | `SHIPPED_W3` | #501 (PR #506, docs/alien_pit_wave3_2026-12-30.md) |
| `TL-3` | io_uring multi-writer MVCC (BEGIN CONCURRENT) & Hrana HTTP/WS replica protocol | Requires OS-specific io_uring reactor, page-level MVCC, and network replication daemon incompatible with cross-platform no_std/WASM immutable epochs. | 4×3÷5 = **2.40** | `rulite-store` | Declined; keep single-writer immutable-epoch commits + deterministic RULB1 bundle replication outside core crate. | `DECLINED_OUT_OF_SCOPE` | docs/competitor_matrix_30axes_2026-12-30.md |

### ChromaDB (`chromadb`)

| ID | Strength | Root WHY (`#8033`) | I×C÷E | Target Crate | Reversible / Zero-Bloat Design Note | Status | Ref |
|---|---|---|---:|---|---|---|---|
| `CR-1` | Zero-extra-turn AI/MCP runtime onboarding (instructions + MCP Resources #8033) | Passive docs are not reliably read by connecting agents; inject Core Principles v1.1 Single Source of Truth and catalog summary straight into MCP initialize + resources. | 5×5÷1 = **25.00** | `crates/mcp` | Static principles.rs -> 436 B initialize/server/discover instructions + rulite://principles/core (6.23 us, real SHA-256 via rulite-digest) & rulite://catalog/summary (7.06 us); -32002/-32602 fail-closed, 73/73 PASS. | `SHIPPED_W3` | #500 (PR #503, docs/mcp_8033_alignment_2026-12-30.md) |
| `CR-2` | Zero-Docker local-first RAG/codegraph MCP & multi-language SDK DX | Ship fast local-first agent workflows (96.50%-99.38% token reduction, 32.75x-47.08x speedup vs grep) without Docker/daemon setup. | 5×4÷2 = **10.00** | `rulite-mcp` | Built-in stdio JSON-RPC rulite-mcp + npm WASM + PyO3 rulite-vec (honest gap: PyPI rulite-vec HTTP 404; 6 crates blocked on crates.io/rul 0.1.0). | `EXISTING` | #93 / #371 (docs/mcp_codegraph_proof_2026-12-18.md) |
| `CR-3` | Post-compaction paraphrase/correction recall & silent-backend/damaged-call guards | Prevent agent memory drift and silent failures across long MCP sessions (Chroma-class reliability for local AI/RAG memory). | 4×4÷2 = **8.00** | `rulite-mcp` | Add low-RAM tool-log notes, paraphrase/correction recall checks, and fail-closed damaged tool-call / silent-backend detection behind existing MCP interface. | `ISSUE_OPENED` | #468 |

## 4. Explicitly Declined (Out-of-Scope Boundaries)

Per `#8033` (**Yên tâm khi sự thật lên tiếng** & **Multi-options**), declining high-bloat features explicitly protects `rul-sqlite`'s zero-daemon, single-static-binary, `no_std`/WASM-edge mission:

- **`SQ-3` (SQLite) — In-place B-Tree ACID WAL OLTP mutations (BEGIN/ROLLBACK/triggers/multi-writer PK):** Would close A4/D2 OLTP gap, but conflicts with Root WHY: immutable-epoch columnar+vector+codegraph engine cannot duplicate SQLite's row-level B-Tree without bloating RSS/disk & breaking frame simplicity. *Alternative:* Declined; reversible alternative is bulk import_sqlite_table for analytics or running SQLite alongside rul-sqlite for OLTP writes (36.86 KB vs 38.55 MB @ epoch 1,052).
- **`PL-3` (Polars) — GPU DataFrame execution (cudf-polars) & managed cloud execution:** Heavy CUDA/cloud runtime conflicts with zero-daemon, single static binary, WASM/edge portability (<20 MiB RSS) target. *Alternative:* Declined; users needing GPU/cluster ETL can read/write Parquet/Arrow directly via Polars while keeping rul-sqlite lean for local-first edge/MCP.
- **`QD-3` (Qdrant) — Distributed Raft consensus, horizontal sharding & multi-tenant cloud server:** Would lift E5 (+1.740 Bal ROI vs DuckDB), but violates zero-daemon local-first embedded/edge scope and adds heavy ops/consensus complexity. *Alternative:* Declined; use Qdrant Rust server for distributed billion-vector clusters while keeping rul-sqlite a single-node static binary / WASM library.
- **`TL-3` (Turso / libSQL) — io_uring multi-writer MVCC (BEGIN CONCURRENT) & Hrana HTTP/WS replica protocol:** Requires OS-specific io_uring reactor, page-level MVCC, and network replication daemon incompatible with cross-platform no_std/WASM immutable epochs. *Alternative:* Declined; keep single-writer immutable-epoch commits + deterministic RULB1 bundle replication outside core crate.

## 5. Re-run & Verify Commands

```bash
python3 scripts/compare_10_competitors_30axes.py --validate --out-date 2026-12-30-w3
python3 scripts/compare_10_competitors_30axes.py --validate --out-date 2026-12-30-w3 --write
python3 scripts/compare_10_competitors_30axes.py --validate --out-date 2026-12-30
python3 scripts/compare_10_competitors_30axes.py --validate --out-date 2026-12-29
python3 scripts/check --guards-only
```
