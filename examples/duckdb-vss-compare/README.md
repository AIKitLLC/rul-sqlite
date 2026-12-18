# DuckDB VSS (HNSW) vs rulite exact NearestK (issue #40)

One runnable ecosystem comparison: the same deterministic embedding
workload (100k × 128 by default, `--million` for 1M × 128) run on
DuckDB with the VSS extension (HNSW, approximate) and on rulite's
exact NearestK frame, with **recall@10 of the ANN side computed
against the exact side** and printed next to the timings.

## Why a Rust/Python pair

Decided in the PR, as the issue allows: DuckDB + VSS is cleanest from
Python (`pip install duckdb`, prebuilt wheels; the extension loads
from the same process), while the rulite side reuses the exact
NearestK frame and the independent brute-force reference from the
repo's Rust crates. The dataset is generated once by the Rust side
(`rulite_columns::gen_embeddings`, fixed seed) and shared as raw
little-endian f32 — neither side generates its own copy.

## Run

```sh
pip install duckdb       # one-time; tested with duckdb 2.0.1 (python)
./run.sh                 # 100k x 128
# 1M x 128: run the Rust step with --million first, then the two
# python steps on the same out/ directory (see run.sh).
```

If `INSTALL vss` cannot download in your environment (observed on
this repo's VM: DuckDB's downloader fails to parse the egress proxy
URL, and direct egress is closed), download the extension once
through your normal HTTP client and point the runner at it:

```sh
curl -LO http://extensions.duckdb.org/v2.0.1/linux_amd64/vss.duckdb_extension.gz
gzip -d vss.duckdb_extension.gz
DUCKDB_VSS_EXTENSION=$PWD/vss.duckdb_extension ./run.sh
```

The runner fails loudly (exit 2, DuckDB version stated) if VSS can be
loaded neither way — it never silently falls back to an exact scan
and calls it HNSW.

## Rules of the comparison

- **Exact side is the oracle:** rulite's top-10 is asserted exactly
  equal to an independent brute-force reference (f64 accumulation,
  (distance, row id) ordering, no epsilon) in the Rust step.
- **Recall is computed, never assumed:** recall@10 per query =
  |VSS top-10 ∩ exact top-10| / 10, averaged over the 8 queries and
  printed in the same table as q/s.
- **HNSW configuration:** one index per metric (`l2sq`, `cosine` —
  DuckDB VSS fixes the metric per index), otherwise DuckDB defaults;
  `hnsw_enable_experimental_persistence` is set so the file-backed
  database size (tables + both indexes) can be reported. Each metric
  is measured under two search configurations — DuckDB defaults and
  `hnsw_ef_search = 200` — because on this random-vector dataset the
  default search width is exactly where the recall/speed trade-off
  bites; both rows are printed, neither is cherry-picked.
- **Timing:** same machine, same session, warmup 3 then median of 15
  timed runs, per query, both sides. Index/column build time and
  size are printed for both.
- **Claim scope:** publishable is this example's own table — q/s
  **and** recall side by side, with dataset, machine and versions
  attached. The expected honest headline is a trade-off (exact vs
  approximate); do not reword it into a win for either side beyond
  what the table shows.
- This is an example only: the frame path is untouched, so there is
  no bench+compare gate for this change (per the issue).

Latest measured table: `results_2026-12-18.md` in this directory.
