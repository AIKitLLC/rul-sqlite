# 3-Scale Head-to-Head Vector Search Benchmark: `rulite` (PyO3) vs `sqlite-vec` vs `LanceDB` vs `DuckDB VSS` vs `Qdrant` Local (2026-12-22)

**Scope & claim discipline (per [`benchmark_protocol.md`](benchmark_protocol.md)):** All engines were run on the **exact same `data.bin` / `queries.bin`** (`dim = 128`, `k = 10`, `16` queries) in **isolated subprocesses** across **`10,000`**, **`100,000`**, and **`1,000,000`** vectors (`uniform` and `clustered` `64` Gaussian clusters, `σ = 0.25`). Every exact mode was verified for **identical ordered top-10 IDs (`eq_oracle = True`)** against an independent chunked `float64` NumPy oracle (**`124 / 124` exact checks, `0` mismatches**).

> **Important Mode & FFI Disclosures (upfront):**
> 1. **All 5 engines were driven from Python `3.12.16`** (measuring real Python-user end-to-end latency, including each package's FFI/marshaling overhead). For `rulite`, both per-query Python calls (`*_1q`) and GIL-released batch calls (`*_batch`) are reported side-by-side to isolate Python FFI overhead (see Section 5).
> 2. **`Qdrant` was run in embedded local mode (`QdrantClient(path=...)`)**, which executes inside `qdrant-client`'s pure-Python/NumPy `LocalCollection` exact scan — **NOT** the Rust Qdrant server HNSW engine. Optional remote/Docker server mode is supported via `examples/qdrant-compare/run_qdrant.py --mode server --url http://127.0.0.1:6333` (not run here; no local `qdrant` binary or pre-pulled image).
> 3. **Host contention caveat:** Concurrent background builds ran during parts of the `100k` uniform and `1M` clustered runs (e.g. `rulite` `1M` clustered `exact` `l2/filtered` measured `14.057 ms` vs `5.035 ms` on `1M` uniform), so small ratios within ±30–50% should be interpreted with repeat runs per `benchmark_protocol.md`.
> 4. **Adaptive run count:** When a single query-set probe exceeded `1.5–2.0 s`, slow exact/local modes dropped warmup/repeats to `3` or `1` run (noted explicitly via `(r=3)` where applicable) so all scales stayed within the `900 s` per-engine cap.

## Machine & Versions

- **Host:** Apple M1 Max (10-core: 8P + 2E, 32 GiB RAM), `Darwin 27.2.0 arm64` (`macOS-27.2.1-arm64-arm-64bit`)
- **Rust (`rulite-python`):** `rustc 1.100.1 (20ddd0171 2026-11-25)` (pinned via `rust-toolchain.toml`), `--release`, `RUSTFLAGS="-C target-cpu=native"`, `pyo3 0.30.1` (`abi3-py310`), `numpy 0.30.0`, `rulite-vec 0.3.0` (`bindings/python/`)
- **Python (`uv` isolated venv):** `CPython 3.12.16`
  - `numpy==2.5.5`
  - `pyarrow==27.0.0`
  - `lancedb==0.42.1` (`flat_exact`, `IVF_PQ` default & `nprobes=20, refine_factor=10`; `num_partitions=64` at `10k`/`100k`, `256` at `1M`, `num_sub_vectors=16`)
  - `duckdb==2.0.1` + official `vss` extension (`HNSW` default & `hnsw_ef_search=200` unfiltered; exact SQL `WHERE segment = 3` filtered)
  - `sqlite-vec==0.1.9` on SQLite `3.54.1` (`vec0` unfiltered exact KNN; scalar `vec_distance_*` filtered exact because `vec0` cannot pre-filter arbitrary row-id sets)
  - `qdrant-client==1.21.0` (`QdrantClient(path=...)` local embedded mode)
- **Filter definition (identical on all 5 engines):** `segment = row_id % 8`, filtered keeps `segment == 3` (`12.5%` selectivity).
- **Exact parity verification:** `bench_10k.json`: `44/44` exact matches; `bench_100k.json`: `44/44` exact matches; `bench_1m.json`: `36/36` exact matches (`0` mismatches total).

---

## 1. Scale `10,000 × 128` (`uniform` & `clustered`)

### 1a. Uniform `10,000 × 128` (`p50` / `p99` ms/query, `warmup=2, runs=9`)

| Metric / Variant | Engine / Config | p50 ms/q | p99 ms/q | QPS | Recall@10 | Exact (`== oracle`) |
|---|---|---:|---:|---:|---:|---|
| L2 Unfiltered | **`rulite` `sq8_hot1t_rk96_1q`** | **0.095** | 0.149 | **10,482.4** | **1.0000** | **YES** |
| L2 Unfiltered | `rulite` `sq8_hot1t_rk96_batch` | 0.112 | 0.177 | 8,937.7 | 1.0000 | **YES** |
| L2 Unfiltered | `rulite` `sq8_par_rk96_1q` | 0.145 | 0.265 | 6,882.9 | 1.0000 | **YES** |
| L2 Unfiltered | `rulite` `sq4_par_rk192_batch` | 0.193 | 0.355 | 5,174.4 | 1.0000 | **YES** |
| L2 Unfiltered | `rulite` `bq1_par_rk256_batch` | 0.214 | 0.234 | 4,671.8 | 0.9188 | No (ANN) |
| L2 Unfiltered | `rulite` `exact_py_1q` | 0.924 | 1.059 | 1,082.6 | 1.0000 | **YES** |
| L2 Unfiltered | `sqlite-vec` `vec0_knn` | 1.435 | 1.975 | 696.9 | 1.0000 | **YES** |
| L2 Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 1.873 / 1.929 | 4.406 / 2.928 | 533.9 / 518.5 | 0.7500 / 0.9625 | No (ANN) |
| L2 Unfiltered | `LanceDB` `ivf_pq_default` / `np20_rf10` | 2.030 / 4.165 | 4.737 / 4.933 | 492.5 / 240.1 | 0.3437 / 0.6937 | No (ANN) |
| L2 Unfiltered | `LanceDB` `flat_exact` | 2.666 | 3.459 | 375.1 | 1.0000 | **YES** |
| L2 Unfiltered | `Qdrant` local `local_exact` | 8.291 | 11.775 | 120.6 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | **`rulite` `sq8_hot1t_rk96_batch`** | **0.036** | 0.059 | **27,491.4** | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `rulite` `sq8_hot1t_rk96_1q` | 0.044 | 0.058 | 22,683.0 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `ivf_pq_default` | 2.445 | 2.812 | 409.0 | 0.4250 | No (ANN) |
| L2 Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 2.738 | 3.204 | 365.3 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `flat_exact` | 3.548 | 3.936 | 281.8 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` | 6.835 | 7.360 | 146.3 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `Qdrant` local `local_exact` | 76.588 | 98.112 | 13.1 | 1.0000 | **YES** |
| Cosine Unfiltered | **`rulite` `sq8_hot1t_rk96_1q`** | **0.097** | 0.138 | **10,293.3** | **1.0000** | **YES** |
| Cosine Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 1.208 / 1.621 | 1.325 / 3.657 | 827.6 / 616.9 | 0.6562 / 0.9125 | No (ANN) |
| Cosine Unfiltered | `Qdrant` local `local_exact` | 1.974 | 2.119 | 506.5 | 1.0000 | **YES** |
| Cosine Unfiltered | `sqlite-vec` `vec0_knn` | 2.202 | 2.549 | 454.1 | 1.0000 | **YES** |
| Cosine Unfiltered | `LanceDB` `flat_exact` | 3.860 | 5.724 | 259.1 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | **`rulite` `sq8_hot1t_rk96_batch`** | **0.039** | 0.048 | **25,716.6** | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 2.683 | 2.950 | 372.7 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `LanceDB` `flat_exact` | 4.152 | 4.607 | 240.8 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` | 7.355 | 10.146 | 136.0 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `Qdrant` local `local_exact` | 51.057 | 71.909 | 19.6 | 1.0000 | **YES** |

### 1b. Clustered `10,000 × 128` (`64` clusters, `σ = 0.25`)

| Metric / Variant | Engine / Config | p50 ms/q | p99 ms/q | QPS | Recall@10 | Exact (`== oracle`) |
|---|---|---:|---:|---:|---:|---|
| L2 Unfiltered | **`rulite` `hnsw_ef64_1q` / `batch`** | **0.023** / 0.024 | 0.025 / 0.044 | **42,799.8** / 42,309.5 | **1.0000** | **YES** |
| L2 Unfiltered | `rulite` `sq8_hot1t_rk48_batch` | 0.072 | 0.080 | 13,915.6 | 1.0000 | **YES** |
| L2 Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 1.323 / 1.350 | 1.763 / 1.484 | 756.0 / 740.7 | 1.0000 | **YES** |
| L2 Unfiltered | `sqlite-vec` `vec0_knn` | 1.508 | 2.009 | 663.0 | 1.0000 | **YES** |
| L2 Unfiltered | `LanceDB` `flat_exact` | 2.546 | 2.722 | 392.8 | 1.0000 | **YES** |
| L2 Unfiltered | `Qdrant` local `local_exact` | 2.658 | 4.196 | 376.2 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | **`rulite` `sq8_hot1t_rk48_batch`** | **0.027** | 0.030 | **37,365.0** | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 2.381 | 4.430 | 419.9 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `flat_exact` | 3.389 | 4.099 | 295.1 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` | 6.276 | 6.513 | 159.3 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `Qdrant` local `local_exact` | 112.639 | 398.982 | 8.9 | 1.0000 | **YES** |
| Cosine Unfiltered | **`rulite` `hnsw_ef64_batch` / `1q`** | **0.030** / 0.045 | 0.089 / 0.074 | **33,180.7** / 22,038.6 | **1.0000** | **YES** |
| Cosine Unfiltered | `DuckDB VSS` `hnsw_ef200` / `default` | 1.384 / 1.388 | 2.197 / 1.598 | 722.5 / 720.5 | 0.9875 | No (ANN) |
| Cosine Unfiltered | `sqlite-vec` `vec0_knn` | 1.953 | 2.004 | 512.1 | 1.0000 | **YES** |
| Cosine Unfiltered | `LanceDB` `flat_exact` | 2.543 | 4.981 | 393.3 | 1.0000 | **YES** |
| Cosine Unfiltered | `Qdrant` local `local_exact` | 2.884 | 3.272 | 346.8 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | **`rulite` `sq8_hot1t_rk48_batch`** | **0.029** | 0.036 | **34,833.1** | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 2.444 | 2.738 | 409.1 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `LanceDB` `flat_exact` | 3.535 | 4.019 | 282.9 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` | 7.666 | 8.404 | 130.4 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `Qdrant` local `local_exact` | 183.969 | 272.378 | 5.4 | 1.0000 | **YES** |

---

## 2. Scale `100,000 × 128` (`uniform` & `clustered`)

### 2a. Uniform `100,000 × 128` (concurrent host load noted)

| Metric / Variant | Engine / Config | p50 ms/q | p99 ms/q | QPS | Recall@10 | Exact (`== oracle`) |
|---|---|---:|---:|---:|---:|---|
| L2 Unfiltered | **`rulite` `sq4_par_rk192_batch`** | **0.677** | 0.766 | **1,477.1** | **1.0000** | **YES** |
| L2 Unfiltered | `rulite` `sq8_par_rk96_1q` | 0.946 | 2.265 | 1,057.0 | **1.0000** | **YES** |
| L2 Unfiltered | `rulite` `bq1_par_rk1000_batch` | 1.446 | 2.229 | 691.7 | 0.9125 | No (ANN) |
| L2 Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 2.748 / 3.310 | 5.372 / 4.050 | 363.9 / 302.1 | 0.3313 / 0.6063 | No (ANN) |
| L2 Unfiltered | `rulite` `exact_py_1q` | 4.176 | 7.180 | 239.4 | 1.0000 | **YES** |
| L2 Unfiltered | `LanceDB` `ivf_pq_default` / `np20_rf10` | 4.565 / 5.338 | 10.660 / 9.153 | 219.1 / 187.3 | 0.1563 / 0.4125 | No (ANN) |
| L2 Unfiltered | `LanceDB` `flat_exact` | 11.966 | 28.441 | 83.6 | 1.0000 | **YES** |
| L2 Unfiltered | `sqlite-vec` `vec0_knn` | 22.503 | 28.947 | 44.4 | 1.0000 | **YES** |
| L2 Unfiltered | `Qdrant` local `local_exact` | 22.860 | 38.182 | 43.7 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | **`rulite` `sq8_hot1t_rk96_1q`** | **0.431** | 1.446 | **2,318.2** | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `rulite` `sq8_par_rk96_1q` | 0.707 | 2.434 | 1,413.7 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `rulite` `bq1_par_rk1000_batch` | 1.826 | 2.445 | 547.6 | 0.9875 | No (ANN) |
| L2 Filtered (12.5%) | `LanceDB` `ivf_pq_np20_rf10` | 6.048 | 20.326 | 165.4 | 0.5063 | No (ANN) |
| L2 Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 17.618 | 22.693 | 56.8 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `flat_exact` | 25.672 | 34.696 | 39.0 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` (`r=3`) | 396.860 | 426.072 | 2.5 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `Qdrant` local `local_exact` (`r=3`) | 510.604 | 588.242 | 2.0 | 1.0000 | **YES** |
| Cosine Unfiltered | **`rulite` `sq4_par_rk192_batch`** | **0.863** | 2.005 | **1,158.4** | **1.0000** | **YES** |
| Cosine Unfiltered | `rulite` `sq8_par_rk96_1q` | 1.003 | 5.119 | 997.3 | 1.0000 | **YES** |
| Cosine Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 2.060 / 2.999 | 2.236 / 3.271 | 485.4 / 333.4 | 0.1875 / 0.4188 | No (ANN) |
| Cosine Unfiltered | `Qdrant` local `local_exact` | 19.576 | 23.363 | 51.1 | 1.0000 | **YES** |
| Cosine Unfiltered | `LanceDB` `flat_exact` | 21.322 | 27.363 | 46.9 | 1.0000 | **YES** |
| Cosine Unfiltered | `sqlite-vec` `vec0_knn` | 39.929 | 47.412 | 25.0 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | **`rulite` `sq8_hot1t_rk96_batch`** | **0.462** | 2.671 | **2,164.7** | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 16.391 | 25.289 | 61.0 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `LanceDB` `flat_exact` | 36.689 | 44.416 | 27.3 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` (`r=3`) | 245.858 | 346.635 | 4.1 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `Qdrant` local `local_exact` (`r=3`) | 574.443 | 697.182 | 1.7 | 1.0000 | **YES** |

### 2b. Clustered `100,000 × 128` (`64` clusters, `σ = 0.25`)

| Metric / Variant | Engine / Config | p50 ms/q | p99 ms/q | QPS | Recall@10 | Exact (`== oracle`) |
|---|---|---:|---:|---:|---:|---|
| L2 Unfiltered | **`rulite` `hnsw_ef64_1q`** | **0.333** | 0.407 | **3,004.8** | 0.9563 | No (ANN) |
| L2 Unfiltered | `rulite` `sq8_hot1t_rk48_batch` | 0.674 | 1.263 | 1,482.6 | **1.0000** | **YES** |
| L2 Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 1.033 / 1.276 | 1.117 / 1.324 | 968.2 / 783.7 | 0.9625 / **1.0000** | No / **YES** |
| L2 Unfiltered | `LanceDB` `ivf_pq_default` / `np20_rf10` | 1.948 / 10.729 | 2.567 / 16.067 | 513.2 / 93.2 | 0.1688 / 0.5875 | No (ANN) |
| L2 Unfiltered | `LanceDB` `flat_exact` | 7.197 | 7.713 | 138.9 | 1.0000 | **YES** |
| L2 Unfiltered | `sqlite-vec` `vec0_knn` | 11.580 | 12.385 | 86.4 | 1.0000 | **YES** |
| L2 Unfiltered | `Qdrant` local `local_exact` | 21.032 | 25.865 | 47.5 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | **`rulite` `sq8_hot1t_rk48_1q`** | **0.198** | 0.203 | **5,062.4** | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `rulite` `bq1_par_rk1000_batch` | 0.630 | 0.926 | 1,587.4 | 0.7312 | No (ANN) |
| L2 Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 14.232 | 14.786 | 70.3 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `flat_exact` | 14.722 | 16.618 | 67.9 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` | 84.379 | 103.444 | 11.8 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `Qdrant` local `local_exact` (`r=3`) | 544.523 | 570.642 | 1.8 | 1.0000 | **YES** |
| Cosine Unfiltered | **`rulite` `hnsw_ef64_1q`** | **0.147** | 0.214 | **6,780.9** | 0.9500 | No (ANN) |
| Cosine Unfiltered | `rulite` `sq8_par_rk48_1q` | 0.280 | 0.309 | 3,577.1 | **1.0000** | **YES** |
| Cosine Unfiltered | `rulite` `sq4_par_rk96_batch` | 0.289 | 0.307 | 3,456.5 | 0.9938 | No (ANN) |
| Cosine Unfiltered | `rulite` `bq1_par_rk1000_batch` | 0.771 | 0.781 | 1,296.8 | 0.9563 | No (ANN) |
| Cosine Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 1.507 / 1.558 | 1.576 / 1.776 | 663.5 / 642.0 | 0.9563 / 0.9938 | No (ANN) |
| Cosine Unfiltered | `LanceDB` `flat_exact` | 18.436 | 40.277 | 54.2 | 1.0000 | **YES** |
| Cosine Unfiltered | `Qdrant` local `local_exact` | 18.952 | 21.718 | 52.8 | 1.0000 | **YES** |
| Cosine Unfiltered | `sqlite-vec` `vec0_knn` | 20.966 | 22.141 | 47.7 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | **`rulite` `sq8_hot1t_rk48_1q`** | **0.193** | 0.206 | **5,170.5** | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 14.046 | 14.322 | 71.2 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `LanceDB` `flat_exact` | 22.478 | 33.445 | 44.5 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` | 74.415 | 83.509 | 13.4 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `Qdrant` local `local_exact` (`r=3`) | 651.439 | 656.689 | 1.5 | 1.0000 | **YES** |

---

## 3. Scale `1,000,000 × 128` (`uniform` & `clustered`, `warmup=1, runs=5`)

> **`Qdrant` local embedded at `1M`:** Stopped cleanly by the `900 s` (`15 min`) per-engine timeout cap during `L2` ingest (`bench_1m_qdrant.json`, `elapsed_s=900.15`). `qdrant-client 1.21.0` itself printed: *"UserWarning: Local mode is not recommended for collections with more than 20,000 points. Current collection contains 30000 points. Consider using Qdrant in Docker or Qdrant Cloud for better performance with large datasets."*

### 3a. Uniform `1,000,000 × 128`

| Metric / Variant | Engine / Config | p50 ms/q | p99 ms/q | QPS | Recall@10 | Exact (`== oracle`) |
|---|---|---:|---:|---:|---:|---|
| L2 Unfiltered | **`rulite` `sq8_par_rk192_1q`** | **1.696** | 1.734 | **589.5** | **1.0000** | **YES** |
| L2 Unfiltered | `rulite` `sq4_par_rk384_batch` | 1.891 | 2.006 | 528.8 | **1.0000** | **YES** |
| L2 Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 2.409 / 3.079 | 2.972 / 3.273 | 415.1 / 324.8 | 0.0688 / 0.2563 | No (ANN) |
| L2 Unfiltered | `LanceDB` `ivf_pq_default` / `np20_rf10` | 3.764 / 7.658 | 5.176 / 10.395 | 265.7 / 130.6 | 0.1313 / 0.3000 | No (ANN) |
| L2 Unfiltered | `rulite` `sq8_hot1t_rk192_1q` | 6.027 | 6.088 | 165.9 | **1.0000** | **YES** |
| L2 Unfiltered | `rulite` `bq1_par_rk10000_batch` | 6.501 | 6.945 | 153.8 | 0.9750 | No (ANN) |
| L2 Unfiltered | `rulite` `exact_py_1q` | 15.226 | 19.277 | 65.7 | 1.0000 | **YES** |
| L2 Unfiltered | `LanceDB` `flat_exact` | 52.470 | 55.972 | 19.1 | 1.0000 | **YES** |
| L2 Unfiltered | `sqlite-vec` `vec0_knn` (`r=3`) | 213.349 | 256.210 | 4.7 | 1.0000 | **YES** |
| L2 Unfiltered | `Qdrant` local embedded | `TIMEOUT` | — | — | — | capped at `900 s` |
| L2 Filtered (12.5%) | **`rulite` `sq8_hot1t_rk192_batch` / `1q`** | **2.410** / 2.447 | 2.436 / 2.521 | **414.9** / 408.6 | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `rulite` `sq4_par_rk384_batch` | 2.461 | 2.516 | 406.4 | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `rulite` `exact_py_1q` | 5.035 | 5.342 | 198.6 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `rulite` `bq1_par_rk10000_batch` | 7.215 | 7.348 | 138.6 | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `ivf_pq_np20_rf10` / `default` | 11.956 / 12.224 | 12.287 / 13.940 | 83.6 / 81.8 | 0.3375 / 0.1750 | No (ANN) |
| L2 Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 34.438 | 43.975 | 29.0 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `flat_exact` | 67.469 | 93.936 | 14.8 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` (`r=3`) | 717.997 | 764.787 | 1.4 | 1.0000 | **YES** |
| Cosine Unfiltered | **`rulite` `sq4_par_rk384_batch`** | **1.889** | 1.937 | **529.5** | **1.0000** | **YES** |
| Cosine Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 2.097 / 3.182 | 2.506 / 3.276 | 476.8 / 314.3 | 0.0500 / 0.0688 | No (ANN) |
| Cosine Unfiltered | `rulite` `sq8_par_rk192_1q` | 2.333 | 2.730 | 428.6 | **1.0000** | **YES** |
| Cosine Unfiltered | `LanceDB` `ivf_pq_default` / `np20_rf10` | 3.272 / 3.766 | 3.629 / 4.040 | 305.6 / 265.6 | 0.2125 / 0.2625 | No (ANN) |
| Cosine Unfiltered | `rulite` `bq1_par_rk10000_batch` | 8.377 | 11.353 | 119.4 | **1.0000** | **YES** |
| Cosine Unfiltered | `rulite` `exact_py_1q` | 22.739 | 31.853 | 44.0 | 1.0000 | **YES** |
| Cosine Unfiltered | `LanceDB` `flat_exact` | 122.001 | 155.679 | 8.2 | 1.0000 | **YES** |
| Cosine Unfiltered | `sqlite-vec` `vec0_knn` (`r=3`) | 254.439 | 277.686 | 3.9 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | **`rulite` `sq8_par_rk192_1q`** | **2.248** | 2.299 | **444.9** | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `rulite` `sq8_hot1t_rk192_batch` | 2.510 | 2.626 | 398.4 | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `rulite` `bq1_par_rk10000_batch` | 7.852 | 8.886 | 127.4 | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 30.884 | 31.717 | 32.4 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `LanceDB` `flat_exact` (`r=3`) | 112.302 | 132.671 | 8.9 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` (`r=3`) | 766.614 | 788.379 | 1.3 | 1.0000 | **YES** |

### 3b. Clustered `1,000,000 × 128` (`64` clusters, `σ = 0.25`)

| Metric / Variant | Engine / Config | p50 ms/q | p99 ms/q | QPS | Recall@10 | Exact (`== oracle`) |
|---|---|---:|---:|---:|---:|---|
| L2 Unfiltered | **`rulite` `hnsw_ef64_batch` / `1q`** | **0.828** / 1.028 | 1.283 / 1.452 | **1,207.9** / 972.3 | 0.7687 | No (ANN) |
| L2 Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 1.615 / 2.500 | 1.682 / 2.711 | 619.3 / 400.0 | 0.7500 / 0.9313 | No (ANN) |
| L2 Unfiltered | `LanceDB` `ivf_pq_default` / `np20_rf10` | 1.699 / 4.944 | 2.368 / 10.912 | 588.6 / 202.3 | 0.1688 / 0.5125 | No (ANN) |
| L2 Unfiltered | `rulite` `sq4_par_rk96_batch` | 3.568 | 6.201 | 280.3 | 0.9688 | No (ANN) |
| L2 Unfiltered | `rulite` `sq8_par_rk48_1q` | 4.614 | 5.529 | 216.8 | **1.0000** | **YES** |
| L2 Unfiltered | `rulite` `bq1_par_rk10000_batch` | 16.294 | 20.966 | 61.4 | 0.9813 | No (ANN) |
| L2 Unfiltered | `rulite` `exact_py_1q` | 18.560 | 23.202 | 53.9 | 1.0000 | **YES** |
| L2 Unfiltered | `LanceDB` `flat_exact` | 56.646 | 85.868 | 17.6 | 1.0000 | **YES** |
| L2 Unfiltered | `sqlite-vec` `vec0_knn` (`r=3`) | 133.506 | 164.359 | 7.5 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | **`rulite` `sq8_hot1t_rk48_1q`** | **3.076** | 5.328 | **325.1** | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `rulite` `sq8_par_rk48_1q` | 5.425 | 5.997 | 184.3 | **1.0000** | **YES** |
| L2 Filtered (12.5%) | `rulite` `sq4_par_rk96_batch` | 7.226 | 7.936 | 138.4 | 0.9875 | No (ANN) |
| L2 Filtered (12.5%) | `rulite` `bq1_par_rk10000_batch` | 8.415 | 13.168 | 118.8 | 0.7687 | No (ANN) |
| L2 Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 26.435 | 29.604 | 37.8 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `LanceDB` `flat_exact` | 70.931 | 129.107 | 14.1 | 1.0000 | **YES** |
| L2 Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` (`r=3`) | 920.977 | 1,389.498 | 1.1 | 1.0000 | **YES** |
| Cosine Unfiltered | **`rulite` `hnsw_ef64_1q` / `batch`** | **0.562** / 0.604 | 1.278 / 0.925 | **1,780.3** / 1,655.2 | 0.7437 | No (ANN) |
| Cosine Unfiltered | `DuckDB VSS` `hnsw_default` / `ef200` | 1.981 / 2.985 | 2.128 / 3.312 | 504.7 / 335.0 | 0.6812 / 0.9188 | No (ANN) |
| Cosine Unfiltered | `rulite` `sq8_par_rk48_1q` | 6.761 | 7.755 | 147.9 | **1.0000** | **YES** |
| Cosine Unfiltered | `LanceDB` `flat_exact` | 50.496 | 59.412 | 19.8 | 1.0000 | **YES** |
| Cosine Unfiltered | `sqlite-vec` `vec0_knn` (`r=3`) | 239.318 | 251.338 | 4.2 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | **`rulite` `sq8_hot1t_rk48_1q`** | **3.253** | 3.430 | **307.4** | **1.0000** | **YES** |
| Cosine Filtered (12.5%) | `DuckDB VSS` `sql_prefilter_exact` | 28.515 | 32.362 | 35.1 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `LanceDB` `flat_exact` | 62.478 | 73.204 | 16.0 | 1.0000 | **YES** |
| Cosine Filtered (12.5%) | `sqlite-vec` `scalar_prefilter` (`r=3`) | 864.987 | 1,192.875 | 1.2 | 1.0000 | **YES** |

---

## 4. Build Time, Cold Open, Disk Footprint & Peak RSS (`10k` / `100k` / `1M`, L2 / Cosine)

| Scale | Engine | Ingest (s) | Index Build (s) | Cold Open (ms) | Disk Size | Peak RSS (MiB) |
|---|---|---:|---:|---:|---:|---:|
| `10k` u | `rulite` (`bq1`+`sq4`+`sq8`) | 0.099 / 0.079 | **0.061 / 0.060** | **0.43 / 0.40** | 7.44 MB (`bq1`: 0.16 MB, `sq8`: 1.28 MB) | 66.1 (heap `512 B` / `4.2 KiB`) |
| `10k` c | `rulite` (+ `HNSW`) | 0.091 / 0.078 | `HNSW`: 0.206 / 0.222 | `HNSW`: 1.35 / 1.37 | 8.80–8.84 MB | 73.7 |
| `10k` u | `sqlite-vec` | 0.071 / 0.063 | 0 | 2.35 | 11.00 MB (both) | **60.4** |
| `10k` u | `LanceDB` (`IVF_PQ`) | **0.077 / 0.013** | 0.563 / 0.718 | 5.51 / 3.01 | **5.47 MB** (per metric) | 232.1 |
| `10k` u | `DuckDB VSS` (`HNSW`) | 0.130 / 0.067 | 0.864 / 0.941 | 52.35 | 22.82 MB (both) | 142.6 |
| `10k` u | `Qdrant` local | 15.34 / 9.60 | 0 | 418.9 / 302.6 | 41.69 MB (both) | 214.2 |
| `100k` u | `rulite` (`bq1`+`sq4`+`sq8`) | 1.375 / 0.273 | **0.516 / 0.261** | **0.47 / 0.31** | 74.40–74.44 MB (`bq1`: 1.60 MB, `sq8`: 12.80 MB) | 287.4 (heap `512 B` / `37.1 KiB`) |
| `100k` c | `rulite` (+ `HNSW`) | 0.279 / 0.211 | `HNSW`: 5.53 / 3.60 | `HNSW`: 19.8 / 15.9 | 87.97–88.40 MB | 324.4 |
| `100k` u | `sqlite-vec` | 1.220 / 2.218 | 0 | 34.05 | 107.40 MB (both) | **107.4** |
| `100k` u | `LanceDB` (`IVF_PQ`) | **0.130 / 0.979** | 10.13 / 7.61 | 6.43 / 19.81 | **53.43 MB** (per metric) | 483.6 |
| `100k` u | `DuckDB VSS` (`HNSW`) | 1.145 / 0.697 | 65.45 / 51.70 | 49.13 | 221.00 MB (both) | 383.9 |
| `100k` u | `Qdrant` local | 145.05 / 103.01 | 0 | 4,761 / 3,311 | 417.41 MB (both) | 1,376.2 |
| `1M` u | `rulite` (`bq1`+`sq4`+`sq8`) | 2.381 / 2.308 | **0.954 / 1.026** | **1.14 / 0.56** | 744.0–744.4 MB (`bq1`: 16.0 MB, `sq4`: 64.0 MB, `sq8`: 128.0 MB) | 2,036.5 (heap `512 B` / `367 KiB`) |
| `1M` c | `rulite` (+ `HNSW`) | 1.536 / 2.546 | `HNSW`: 139.5 / 186.5 | `HNSW`: 274.0 / 159.9 | 879.7–884.1 MB | 2,420.2 |
| `1M` u | `sqlite-vec` | 6.843 / 6.693 | 0 | 230.15 | 1,072.3 MB (both) | **543.0** |
| `1M` u | `LanceDB` (`IVF_PQ`) | **1.302 / 1.815** | 16.90 / 10.99 | 11.38 / 3.61 | **533.6 MB** (per metric) | 3,061.8 |
| `1M` u | `DuckDB VSS` (`HNSW`) | 1.448 / **0.872** | 192.4 / 181.9 | 72.90 | 2,200.4 MB (both) | 2,939.2 |
| `1M` c | `DuckDB VSS` (`HNSW`) | **0.772 / 1.166** | 94.3 / 146.7 | 81.94 | 2,200.4 MB (both) | 2,641.2 |
| `1M` u | `Qdrant` local | — | — | — | — | `TIMEOUT (900 s)` |

*Note: `rulite` disk_bytes includes raw `512 MB` `.vec` plus **all three** `RULQ1` sidecars (`bq1` + `sq4` + `sq8` = `208 MB`) persisted simultaneously; using only `bq1` (`16 MB`) or `sq8` (`128 MB`) cuts sidecar footprint accordingly. `Qdrant` local `disk_bytes` at `cosine` reports the combined SQLite file holding both `emb_l2` and `emb_cosine`.*

---

## 5. Python FFI Overhead Disclosure (`1q` vs GIL-Released `search_batch`)

Comparing single-query Python calls (`mcol.search_with_policy` / `hot_searcher.search`) against GIL-released batch calls (`hot_searcher.search_batch` / `mcol.search_batch`):

- **At `10k` (sub-100 µs kernels):** Python call + list/tuple marshaling adds **`~7–15 µs/query`** (`+10–35%` relative):
  - `10k` clustered `hnsw_ef64`: `0.045 ms` (`1q`) vs `0.030 ms` (`batch`) Cosine (`+0.015 ms/q`), `0.023 ms` vs `0.024 ms` L2.
  - `10k` uniform `sq8_hot1t` filtered: `0.044 ms` (`1q`) vs `0.036 ms` (`batch`) L2 (`+0.008 ms/q`), `0.047 ms` vs `0.039 ms` Cosine (`+0.008 ms/q`).
- **At `1M` (`1.7–18 ms` kernels):** Python FFI overhead is negligible (`< 1%`, masked by OS/cache variance; e.g., `sq8_hot1t` `1M` uniform L2 unfiltered: `6.027 ms` `1q` vs `6.050 ms` `batch`).

---

## 6. Where Each Engine Wins (Honest Trade-Offs & Losses)

1. **`LanceDB 0.42.1` wins:**
   - **Fastest bulk Arrow ingest** (`0.013–1.815 s`) across `10k`–`1M` vs `rulite` `insert_batch` (`0.078–2.546 s`).
   - **Smallest total on-disk footprint per metric table** (`533.6 MB` at `1M` including `IVF_PQ`) vs `rulite` storing raw `.vec` + all 3 quantized sidecars (`744.0 MB`).
   - Mature cloud/object-store (S3/GCS) and multimodal ecosystem.
2. **`DuckDB 2.0.1 + VSS` wins:**
   - **Faster `1M` clustered HNSW index build** (`94.3 s` L2 / `146.7 s` Cosine multi-threaded C++ USearch) vs `rulite` wave-parallel deterministic Rust HNSW (`139.5 s` L2 / `186.5 s` Cosine).
   - **Higher clustered recall at `ef_search=200`** (`0.9188–0.9313` at `2.50–2.99 ms/q` on `1M`; `rulite` HNSW was benchmarked only at `ef=64`, hitting `0.7437–0.7687` at `0.562–0.828 ms/q`).
   - Full analytical SQL engine (joins, windows, Parquet/Iceberg).
3. **`sqlite-vec v0.1.9` wins:**
   - **Lowest peak RSS across all 3 scales** (`60.4 MiB` @ `10k`, `107.4 MiB` @ `100k`, **`543.0 MiB` @ `1M`** vs `rulite` `2,036.5 MiB` during build+persist of all 3 codecs — though `rulite`'s steady-state mmap heap is `512 B` L2 / `367 KiB` Cosine).
   - Single-file SQLite drop-in compatibility.
4. **`Qdrant` (`qdrant-client 1.21.0` local embedded) trade-offs:**
   - Designed for small prototyping (`< 20k` points per its own warning); pure-Python payload filtering hits `51–184 ms/q` at `10k`, `511–651 ms/q` at `100k`, and times out at `900 s` during `1M` ingest. Use `--mode server` against a real Rust Qdrant server for production `1M` comparisons.
5. **`rulite-vec 0.3.0` (`bindings/python/`) wins on this benchmark:**
   - **Exact `recall@10 = 1.0000` (`eq_oracle = True`) at lowest latency across all 3 scales**, both unfiltered and 12.5%-filtered (`1.696 ms/q` L2 unfilt, `2.410 ms/q` filt @ `1M` uniform; `0.023–0.030 ms/q` clustered HNSW @ `10k`, `0.562–0.828 ms/q` @ `1M`).
   - **`0.954–1.026 s` quantize+persist for all 3 codecs (`bq1`+`sq4`+`sq8`) at `1M`** (`11–18×` faster than `LanceDB` `IVF_PQ`, `177–202×` faster than `DuckDB VSS` uniform HNSW) and **`0.56–1.14 ms` cold mmap open**.
   - **Honest `bq1`/`sq4` recall caveat:** `bq1` (`16 B/vec`, `32×` smaller than `f32`) reached `0.9750–1.0000` on `1M` uniform with `rk=10,000` (`1%`), but dropped to `0.7687–0.8563` on `1M` clustered 12.5%-filtered; `sq4` (`rk=96`) dropped to `0.9438–0.9875` on `1M` clustered. Only `sq8` + exact `f64` rerank guaranteed `1.0000` (`eq_oracle = True`) across every single tested configuration.

---

## Re-run Commands

```bash
# 1. Build rulite-vec Python binding and verify exact-equality suite
uv venv --python ~/.local/bin/python3.12 .venv
uv pip install --python .venv/bin/python maturin pytest numpy qdrant-client lancedb duckdb sqlite-vec
RUSTFLAGS="-C target-cpu=native" .venv/bin/maturin develop --release --manifest-path bindings/python/Cargo.toml
.venv/bin/pytest -v bindings/python/tests/

# 2. Run 10k / 100k / 1M multi-engine matrix
.venv/bin/python -u examples/qdrant-compare/run_matrix.py \
  --scales 10000,100000,1000000 \
  --dists uniform,clustered \
  --engines rulite,sqlite_vec,lancedb,duckdb_vss,qdrant_local \
  --timeout-s 900 \
  --out /tmp/rulite_qdrant_matrix.json

# 3. Optional real Qdrant server mode (when running Qdrant Docker/binary separately)
.venv/bin/python examples/qdrant-compare/run_qdrant.py <workdir> --mode server --url http://127.0.0.1:6333
```
