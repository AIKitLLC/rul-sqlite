# Head-to-Head Vector Search Benchmark: `rulite` vs `sqlite-vec` vs `LanceDB` vs `DuckDB VSS` (2026-12-21)

**Scope & claim discipline (per [`benchmark_protocol.md`](benchmark_protocol.md)):** All four engines were timed back-to-back in the same session on the **exact same `data.bin` / `queries.bin`** (`100,000 × 128`, `k = 10`, `16` queries, `warmup = 3`, **median of 15 timed runs**). Exact-search agreement against `rulite` exact (`NearestK` / `MmapCollection::search`) was verified (`eq=True`, identical ordered top-10 IDs) across every exact mode of all four engines before timing.

## Machine & Versions

- **Host:** Apple M1 Max (10-core: 8P + 2E, 32 GiB RAM, macOS arm64)
- **Rust (`rulite`):** `rustc 1.100.1 (20ddd0171 2026-11-25)` (via `rust-toolchain.toml`), `--release`, `RUSTFLAGS="-C target-cpu=native"`, `rulite 0.2.0` (`head2head_bench`)
- **Competitors (isolated Python `3.12.16` venv):**
  - **`sqlite-vec`**: `v0.1.9` on SQLite `3.54.1` (`vec0` virtual table for unfiltered KNN; scalar `vec_distance_*` for filtered because `vec0` cannot pre-filter arbitrary row-id sets)
  - **`LanceDB`**: `0.42.1` (`pyarrow 27.0.0`, `numpy 2.5.5`; `flat` exact scan, `IVF_PQ` default `num_partitions=64, num_sub_vectors=16`, and tuned `IVF_PQ` with `nprobes=20, refine_factor=10`; filtered uses `where("segment = 3", prefilter=True)`)
  - **`DuckDB + VSS`**: DuckDB `2.0.1` + official `vss` extension (Arrow bulk ingest, persisted HNSW `default` and `hnsw_ef_search = 200`; filtered uses exact SQL `WHERE segment = 3 ORDER BY array_*_distance(...) LIMIT 10`)
- **Filter definition (identical on all 4 engines):** `segment = row_id % 8`, filtered variant keeps `segment == 3` (`12,500` of `100,000` rows = `12.5%` selectivity).

> **Important FFI / Language Caveat (disclosed upfront):** `rulite` runs in-process in Rust; `sqlite-vec`, `LanceDB`, and `DuckDB VSS` were driven via their official Python bindings (backing C / Rust-PyO3 / C++ cores), which add roughly `~0.1–0.3 ms/query` of Python call/marshaling overhead. Numbers below are reported as measured, not adjusted.

---

## 1. Uniform `100,000 × 128` (`gen_embeddings`, exact `#39/#40/#53` hard worst-case)

Worst-case high-intrinsic-dimensionality i.i.d. uniform `[-1, 1)^128` vectors (distance concentration breaks graph/PQ indexes while Direct-SIMD `Sq8` + exact `f64` rerank preserves `1.0000` recall).

| Metric / Variant | Engine / Config | Median ms/q | QPS | Recall@10 | Exact Top-10 Order (`== oracle`) |
|---|---|---:|---:|---:|---|
| **L2 Unfiltered** | **`rulite` RULQ1 Sq8 (parallel mmap, rk=96)** | **0.340** | **2,940.0** | **1.0000** | bit-exact `f64` rerank |
| L2 Unfiltered | **`rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=96)** | **0.645** | **1,549.7** | **1.0000** | bit-exact `f64` (`0 B` growth) |
| L2 Unfiltered | `DuckDB VSS` HNSW (default) | 1.173 | 852.3 | 0.4000 | No (ANN) |
| L2 Unfiltered | `LanceDB` IVF_PQ (default) | 1.663 | 601.2 | 0.1688 | No (ANN) |
| L2 Unfiltered | `DuckDB VSS` HNSW (`ef_search=200`) | 1.794 | 557.3 | 0.6187 | No (ANN) |
| L2 Unfiltered | `rulite` exact (`MmapCollection::search`) | 1.899 | 526.7 | 1.0000 | Oracle |
| L2 Unfiltered | `LanceDB` IVF_PQ (`nprobes=20, refine=10`) | 3.446 | 290.2 | 0.4063 | No (ANN) |
| L2 Unfiltered | `sqlite-vec` `vec0` KNN | 3.826 | 261.4 | 1.0000 | **YES** |
| L2 Unfiltered | `LanceDB` flat (exact) | 7.635 | 131.0 | 1.0000 | **YES** |
| **L2 Filtered (12.5%)** | **`rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=96)** | **0.207** | **4,826.0** | **1.0000** | bit-exact `f64` (`0 B` growth) |
| L2 Filtered (12.5%) | `rulite` RULQ1 Sq8 (parallel mmap, rk=96) | 0.334 | 2,997.5 | 1.0000 | bit-exact `f64` rerank |
| L2 Filtered (12.5%) | `rulite` exact (`MmapCollection::search`) | 1.557 | 642.3 | 1.0000 | Oracle |
| L2 Filtered (12.5%) | `LanceDB` IVF_PQ (default, prefilter) | 2.308 | 433.2 | 0.2500 | No (ANN) |
| L2 Filtered (12.5%) | `LanceDB` IVF_PQ (`np20, rf10`, prefilter) | 4.117 | 242.9 | 0.4250 | No (ANN) |
| L2 Filtered (12.5%) | `LanceDB` flat (exact, prefilter) | 8.693 | 115.0 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `DuckDB VSS` SQL prefilter (exact) | 14.256 | 70.15 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` scalar prefilter (exact) | 60.103 | 16.6 | 1.0000 | **YES** |
| **Cosine Unfiltered** | **`rulite` RULQ1 Sq8 (parallel mmap, rk=96)** | **0.287** | **3,483.2** | **1.0000** | bit-exact `f64` rerank |
| Cosine Unfiltered | **`rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=96)** | **0.637** | **1,569.1** | **1.0000** | bit-exact `f64` (`0 B` growth) |
| Cosine Unfiltered | `DuckDB VSS` HNSW (default) | 1.411 | 708.6 | 0.2500 | No (ANN) |
| Cosine Unfiltered | `LanceDB` IVF_PQ (default) | 1.920 | 520.9 | 0.2437 | No (ANN) |
| Cosine Unfiltered | `DuckDB VSS` HNSW (`ef_search=200`) | 2.026 | 493.6 | 0.5250 | No (ANN) |
| Cosine Unfiltered | `rulite` exact (`MmapCollection::search`) | 2.225 | 449.5 | 1.0000 | Oracle |
| Cosine Unfiltered | `LanceDB` IVF_PQ (`nprobes=20, refine=10`) | 3.468 | 288.3 | 0.5062 | No (ANN) |
| Cosine Unfiltered | `LanceDB` flat (exact) | 7.456 | 134.1 | 1.0000 | **YES** |
| Cosine Unfiltered | `sqlite-vec` `vec0` KNN | 12.068 | 82.9 | 1.0000 | **YES** |
| **Cosine Filtered (12.5%)** | **`rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=96)** | **0.210** | **4,764.7** | **1.0000** | bit-exact `f64` (`0 B` growth) |
| Cosine Filtered (12.5%) | `rulite` RULQ1 Sq8 (parallel mmap, rk=96) | 0.480 | 2,081.8 | 1.0000 | bit-exact `f64` rerank |
| Cosine Filtered (12.5%) | `rulite` exact (`MmapCollection::search`) | 2.190 | 456.6 | 1.0000 | Oracle |
| Cosine Filtered (12.5%) | `LanceDB` IVF_PQ (default, prefilter) | 2.789 | 358.6 | 0.3188 | No (ANN) |
| Cosine Filtered (12.5%) | `LanceDB` IVF_PQ (`np20, rf10`, prefilter) | 4.269 | 234.2 | 0.5625 | No (ANN) |
| Cosine Filtered (12.5%) | `LanceDB` flat (exact, prefilter) | 8.806 | 113.6 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` SQL prefilter (exact) | 13.893 | 72.0 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` scalar prefilter (exact) | 60.603 | 16.5 | 1.0000 | **YES** |

---

## 2. Clustered `100,000 × 128` (`64` Gaussian clusters, `σ = 0.25`, realistic embedding geometry)

Realistic clustered distribution so graph/partition ANN engines (`DuckDB VSS HNSW`, `LanceDB IVF_PQ`, and `rulite HNSW`) achieve high recall.

| Metric / Variant | Engine / Config | Median ms/q | QPS | Recall@10 | Exact Top-10 Order (`== oracle`) |
|---|---|---:|---:|---:|---|
| **L2 Unfiltered** | **`rulite` HNSW (`ef=64`, adaptive route)** | **0.088** | **11,420.1** | **0.9750** | No (ANN; bit-exact `f64` dist) |
| L2 Unfiltered | **`rulite` RULQ1 Sq8 (parallel mmap, rk=48)** | **0.363** | **2,752.0** | **1.0000** | bit-exact `f64` rerank |
| L2 Unfiltered | `rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=48) | 0.604 | 1,654.9 | 1.0000 | bit-exact `f64` (`0 B` growth) |
| L2 Unfiltered | `rulite` exact (`MmapCollection::search`) | 1.041 | 960.5 | 1.0000 | Oracle |
| L2 Unfiltered | `DuckDB VSS` HNSW (default) | 1.225 | 816.4 | 0.9625 | No (ANN) |
| L2 Unfiltered | `DuckDB VSS` HNSW (`ef_search=200`) | 1.320 | 757.7 | 1.0000 | **YES** |
| L2 Unfiltered | `LanceDB` IVF_PQ (default) | 1.729 | 578.4 | 0.2313 | No (ANN) |
| L2 Unfiltered | `LanceDB` IVF_PQ (`nprobes=20, refine=10`) | 3.701 | 270.2 | 0.7188 | No (ANN) |
| L2 Unfiltered | `sqlite-vec` `vec0` KNN | 3.815 | 262.1 | 1.0000 | **YES** |
| L2 Unfiltered | `LanceDB` flat (exact) | 7.137 | 140.1 | 1.0000 | **YES** |
| **L2 Filtered (12.5%)** | **`rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=48)** | **0.183** | **5,461.1** | **1.0000** | bit-exact `f64` (`0 B` growth) |
| L2 Filtered (12.5%) | `rulite` RULQ1 Sq8 (parallel mmap, rk=48) | 0.296 | 3,380.7 | 1.0000 | bit-exact `f64` rerank |
| L2 Filtered (12.5%) | `rulite` exact (`MmapCollection::search`) | 1.263 | 792.0 | 1.0000 | Oracle |
| L2 Filtered (12.5%) | `LanceDB` IVF_PQ (default, prefilter) | 2.319 | 431.1 | 0.0938 | No (ANN) |
| L2 Filtered (12.5%) | `LanceDB` IVF_PQ (`np20, rf10`, prefilter) | 4.074 | 245.5 | 0.6438 | No (ANN) |
| L2 Filtered (12.5%) | `LanceDB` flat (exact, prefilter) | 8.942 | 111.8 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `DuckDB VSS` SQL prefilter (exact) | 14.267 | 70.1 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` scalar prefilter (exact) | 58.699 | 17.0 | 1.0000 | **YES** |
| **Cosine Unfiltered** | **`rulite` HNSW (`ef=64`, adaptive route)** | **0.103** | **9,716.6** | **0.9688** | No (ANN; bit-exact `f64` dist) |
| Cosine Unfiltered | **`rulite` RULQ1 Sq8 (parallel mmap, rk=48)** | **0.254** | **3,934.8** | **1.0000** | bit-exact `f64` rerank |
| Cosine Unfiltered | `rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=48) | 0.606 | 1,650.0 | 1.0000 | bit-exact `f64` (`0 B` growth) |
| Cosine Unfiltered | `DuckDB VSS` HNSW (default) | 1.128 | 886.7 | 0.9563 | No (ANN) |
| Cosine Unfiltered | `DuckDB VSS` HNSW (`ef_search=200`) | 1.428 | 700.5 | 1.0000 | **YES** |
| Cosine Unfiltered | `LanceDB` IVF_PQ (default) | 1.811 | 552.1 | 0.2250 | No (ANN) |
| Cosine Unfiltered | `rulite` exact (`MmapCollection::search`) | 2.116 | 472.7 | 1.0000 | Oracle |
| Cosine Unfiltered | `LanceDB` IVF_PQ (`nprobes=20, refine=10`) | 3.634 | 275.2 | 0.7563 | No (ANN) |
| Cosine Unfiltered | `LanceDB` flat (exact) | 7.431 | 134.6 | 1.0000 | **YES** |
| Cosine Unfiltered | `sqlite-vec` `vec0` KNN | 12.031 | 83.1 | 1.0000 | **YES** |
| **Cosine Filtered (12.5%)** | **`rulite` RULQ1 Sq8 (hot 1T, 0-alloc, rk=48)** | **0.190** | **5,258.8** | **1.0000** | bit-exact `f64` (`0 B` growth) |
| Cosine Filtered (12.5%) | `rulite` RULQ1 Sq8 (parallel mmap, rk=48) | 0.317 | 3,159.1 | 1.0000 | bit-exact `f64` rerank |
| Cosine Filtered (12.5%) | `rulite` exact (`MmapCollection::search`) | 1.886 | 530.1 | 1.0000 | Oracle |
| Cosine Filtered (12.5%) | `LanceDB` IVF_PQ (default, prefilter) | 2.374 | 421.2 | 0.3125 | No (ANN) |
| Cosine Filtered (12.5%) | `LanceDB` IVF_PQ (`np20, rf10`, prefilter) | 3.540 | 282.5 | 0.6063 | No (ANN) |
| Cosine Filtered (12.5%) | `LanceDB` flat (exact, prefilter) | 9.101 | 109.9 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` SQL prefilter (exact) | 13.859 | 72.2 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` scalar prefilter (exact) | 60.445 | 16.5 | 1.0000 | **YES** |

---

## 3. Build Time, Cold Load & Storage Footprint (`100,000 × 128`, per metric)

| Engine | Ingest Time | ANN Index Build | Cold Open+Load | Disk / DB Size | Dirty Heap (`RULQ1`) |
|---|---:|---:|---:|---:|---:|
| **`rulite` (`RULQ1` SQ8 mmap)** | 0.185–0.237 s | **0.050–0.061 s** | **0.170–0.324 ms** | 66.40 MB (51.2 MB `.vec` + 12.8 MB `.rulq` + meta) | **0 B** (L2) / **12.2 KiB** (12,504 B, Cosine) |
| **`rulite` (`HnswIndex` + `RULH1` mmap, clustered)** | 0.194–0.231 s | **3.68–3.94 s** (wave-parallel deterministic, 0 `unsafe`, 5.0× faster than 1T) | **4.02–4.15 ms** (`.rulh` reload; warm `shape` from `.rulq`) | 67.2–67.6 MB total (51.2 MB `.vec` + 13.57–13.97 MB `.rulh` + meta) | `~14.2 MB` graph + 0 B `.vec` copy |
| **`LanceDB 0.42.1`** | **0.040–0.112 s** (Arrow) | 3.05–3.67 s (`IVF_PQ`) | — | **53.43 MB** (per metric table + index) | native Rust core |
| **`DuckDB 2.0.1 + VSS`** | 0.517–0.582 s (Arrow) | 3.14–8.45 s (`HNSW`) | — | 221.00 MB (both metrics combined) | native C++ core |
| **`sqlite-vec v0.1.9`** | 1.08–1.10 s (both tables) | none (flat `vec0`) | — | 107.40 MB (both tables, in-memory) | — |

---

## 4. Where Each Competitor Wins (Honest Trade-Offs)

1. **`LanceDB 0.42.1` wins:**
   - **Single-batch Arrow table ingest (`0.040–0.112 s`)** vs `rulite`'s row-by-row `Collection::insert` (`0.185–0.237 s`).
   - **Smaller on-disk footprint per metric table (`53.43 MB` incl. IVF_PQ index)** vs `rulite`'s `66.40 MB` (`51.2 MB` raw `.vec` + `12.8 MB` `RULQ1` SQ8 sidecar; using `Sq4` halves the sidecar to `6.4 MB` if disk/RAM is tight).
   - Richer ecosystem: object-store (S3/GCS) cloud datasets, hybrid FTS+vector pipelines, Python/JS/Rust SDKs.
2. **`DuckDB 2.0.1 + VSS` wins:**
   - **Slightly faster Cosine HNSW build (`3.14 s` multi-threaded C++ USearch)** vs `rulite`'s wave-parallel deterministic Rust build (`3.94 s` Cosine / `3.68 s` L2, where L2 ties DuckDB's `3.67 s`), while `rulite` HNSW query is `7×–13×` faster (`0.088–0.159 ms` vs `1.13–1.43 ms`) and now persists to `.rulh` (`RULH1`, `4.0–4.2 ms` cold reload).
   - Full analytical SQL engine (arbitrary multi-table joins, window functions, Parquet/Iceberg readers).
3. **`sqlite-vec v0.1.9` wins:**
   - **Drop-in single-file SQLite compatibility** across every language and existing `.sqlite` database with full SQLite ACID transactions.
4. **`rulite` wins on this benchmark:**
   - **Unfiltered & filtered high-recall query latency + zero-alloc determinism:** `0.287–0.340 ms` parallel / `0.183–0.210 ms` filtered single-thread zero-alloc (`4,765–5,461 q/s`, `0 B` heap growth) at **`recall@10 = 1.0000`** with **bit-exact `f64` distances**, **`50–61 ms`** SQ8 persist time (`50×–151×` faster index build), **`0.17–0.32 ms`** cold mmap load (`0 B` dirty heap for L2), and **`0.088–0.103 ms`** (`9,717–11,420 q/s`) clustered HNSW — with **0 `unsafe`** in `rulite-index` / `rulite-vec` and **0 external runtime dependencies**.

---

## 5. SIMD Micro-Optimization BEFORE → AFTER (`sq8_l2_u8` / `sq4_l2_u8`, 0 `unsafe`)

Eliminating the per-16-byte horizontal `ADDV` reduction inside `sq8_l2_u8` and `sq4_l2_u8` (flat `u32` accumulation for `dim <= 65,536`, mathematically overflow-free since `65,536 × 255² = 4.261e9 < u32::MAX`) yielded a `+14.7%` to `+20.6%` speedup on single-thread `QuantScratch` hot search (`trading_lane_bench hot-window`, 1,000 queries, Apple M1 Max, `-C target-cpu=native`, 100% bit-identical):

| Shape | BEFORE p50 / p99 | AFTER p50 / p99 | Speedup (p50) | Recall@10 / Growth |
|---|---:|---:|---:|---|
| `16,384 × 128` L2 | `122.4 µs` / `166.6 µs` | **`104.9 µs` / `149.1 µs`** (`9,531 p50 QPS`) | **+16.7%** | `1.0000` / `0 B` |
| `16,384 × 128` Cosine | `125.0 µs` / `178.8 µs` | **`106.9 µs` / `145.5 µs`** (`9,353 p50 QPS`) | **+16.9%** | `1.0000` / `0 B` |
| `65,536 × 128` L2 | `460.1 µs` / `554.7 µs` | **`401.0 µs` / `490.8 µs`** (`2,494 p50 QPS`) | **+14.7%** | `1.0000` / `0 B` |
| `65,536 × 128` Cosine | `473.5 µs` / `666.0 µs` | **`392.7 µs` / `482.2 µs`** (`2,546 p50 QPS`) | **+20.6%** | `1.0000` / `0 B` |

---

## 6. Wave-Parallel Deterministic HNSW & Persisted `RULH1` Sidecar BEFORE → AFTER (`100k × 128` Clustered)

Fixed-wave (`WAVE_SIZE = 512`) `AtomicUsize` work-stealing construction in `crates/index/src/hnsw.rs` (0 `unsafe`, 0 new deps, **100% bit-identical across `1T == 4T == 8T`**, verified by unit test) paired with persisted `RULH1` binary sidecars (`crates/index/src/hnsw_io.rs`, 128-byte aligned header, FNV-1a header+payload checksums bound to `vec_checksum`, zero-copy `.vec` mmap search):

| Metric | BEFORE (1T in-RAM HNSW) | AFTER (Wave-Parallel + `RULH1` mmap) | Improvement |
|---|---:|---:|---:|
| L2 HNSW Build + Persist (`100k × 128`) | `18.72 s` (build only, no persist) | **`3.68 s`** (build + atomic `13.57 MB` `.rulh` persist) | **5.09× faster** (ties DuckDB VSS `3.67 s`) |
| Cosine HNSW Build + Persist (`100k × 128`) | `19.48 s` (build only, no persist) | **`3.94 s`** (build + atomic `13.97 MB` `.rulh` persist) | **4.95× faster** |
| Cold Reopen (`load_persisted_hnsw`) | `18,720 ms` (full rebuild required) | **`4.02 ms`** (L2) / **`4.15 ms`** (Cosine; with `DataShapeProfile` already loaded from `.rulq`; standalone without `.rulq` adds ~7–15 ms shape probe) | **`~4,660×` faster** |
| Zero-Copy `.vec` Mmap HNSW Query (`ef=64`) | N/A (in-RAM `VectorColumn` only) | **`0.119 ms`** (`8,386 q/s`, `0.9750` L2) / **`0.159 ms`** (`6,287 q/s`, `0.9688` Cos) | **`7.1×–10.3×` faster than DuckDB VSS** |

---

## Re-run Commands

```bash
# 1. Run rulite side (uniform & clustered 100k x 128; exports data.bin + queries.bin + results_rulite.json)
RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example head2head_bench -- /tmp/rulite_h2h_uniform uniform
RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example head2head_bench -- /tmp/rulite_h2h_clustered clustered

# 2. Competitor harnesses (run in isolated venv with sqlite-vec==0.1.9, lancedb==0.42.1, duckdb==2.0.1, numpy, pyarrow)
#    Individual standalone competitor runners live in:
#      examples/sqlite-vec-compare/run_sqlite_vec.py
#      examples/lancedb-compare/run_lancedb.py
#      examples/duckdb-vss-compare/run_duckdb_vss.py

# 3. Verify SIMD hot-window trading bench
RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example trading_lane_bench -- hot-window

# 4. Verify CI vitals lock & filtered hot-search gates
python3 scripts/check --self-test
python3 scripts/check --guards-only
cargo test --release -p rulite-index --lib
cargo test --release -p rulite-vec --test persisted_ann_and_trading_gate --test vitals_lock_gate
```
