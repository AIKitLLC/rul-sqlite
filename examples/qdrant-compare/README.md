# `qdrant-compare` — Multi-Scale (`10k` / `100k` / `1M`) Vector Search Benchmark

Reproducible same-host comparison following [`docs/benchmark_protocol.md`](../../docs/benchmark_protocol.md):

- **`rulite-vec`** (PyO3 binding over `rulite-vec` native Rust mmap/SIMD/HNSW/SQ8/SQ4/BQ1)
  - Discloses **Python per-query FFI overhead** by measuring both single-query calls and GIL-released `search_batch` calls alongside `HotSearcher` (0 B scratch growth).
- **`sqlite-vec`** (`vec0` unfiltered KNN + scalar `vec_distance_*` 12.5% filtered exact)
- **`LanceDB`** (`flat` exact + `IVF_PQ` default & tuned `nprobes=20, refine_factor=10` with `prefilter=True`)
- **`DuckDB + VSS`** (`HNSW` default & `ef_search=200` unfiltered + exact SQL 12.5% filtered)
- **`Qdrant`** (`qdrant-client`)
  - **Embedded local mode (default):** `QdrantClient(path=...)` — uses `qdrant-client`'s pure-Python/NumPy `LocalCollection` exact scan (NOT the Rust Qdrant server HNSW engine). Always labeled clearly in reports.
  - **Optional server mode:** pass `--qdrant-mode server --qdrant-url http://127.0.0.1:6333` to benchmark a real Rust Qdrant server container/process (`docker run -p 6333:6333 qdrant/qdrant`).

## Usage

```bash
# 1. Build rulite Python bindings in an isolated venv
uv venv --python python3.12 .venv
uv pip install --python .venv/bin/python maturin pytest numpy qdrant-client lancedb duckdb sqlite-vec
RUSTFLAGS="-C target-cpu=native" .venv/bin/maturin develop --release --manifest-path bindings/python/Cargo.toml

# 2. Run standalone Qdrant side against an existing data.bin / queries.bin dir
.venv/bin/python examples/qdrant-compare/run_qdrant.py <workdir> --mode local
# Optional server mode (requires running Qdrant server):
.venv/bin/python examples/qdrant-compare/run_qdrant.py <workdir> --mode server --url http://127.0.0.1:6333

# 3. Run the full 10k / 100k / 1M matrix (each engine runs in an isolated subprocess
#    and deletes its temp DB directory immediately after recording disk_bytes)
.venv/bin/python examples/qdrant-compare/run_matrix.py \
  --scales 10000,100000,1000000 \
  --dists uniform,clustered \
  --out /tmp/rulite_qdrant_matrix.json \
  --timeout-s 900
```

## Fairness & Safety Rules

- Every engine reads the **exact same `data.bin` and `queries.bin`** (`<f4`).
- Filter definition is identical everywhere: `segment = row_id % 8`, keeping `segment == 3` (`12.5%` selectivity).
- Exact modes are verified for **identical ordered top-10 IDs** against an independent `float64` NumPy oracle (tie-break `(distance, row_id)`) before timing is accepted.
- Engines that exceed `--timeout-s` (default `900 s` = 15 min) or hit RAM/disk errors stop cleanly and record the exact status/error rather than silently skipping or altering the dataset.
- Each engine runs in a separate subprocess so `ru_maxrss` and cold-open latency are never polluted by another engine.
