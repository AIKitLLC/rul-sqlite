# bench_compare — repeatable benchmark + competitor comparison

The tooling behind the project's standing benchmark gate
(`docs/benchmark_protocol.md`): after every L-series/F-series feature,
run this, commit the generated comparison doc, update the Pages site.

## Run it

```sh
export PATH="$HOME/.cargo/bin:$PATH"
python3 scripts/bench_compare/run_bench_compare.py            # full run
python3 scripts/bench_compare/run_bench_compare.py --skip-build  # reuse target/release
```

Outputs (dated, committed to git):

- `docs/bench_compare_<YYYY-MM-DD>.md` — the comparison table + delta
  vs the previous baseline
- `docs/bench_compare_<YYYY-MM-DD>.json` — raw results

## What it does

1. Builds and runs the native harness (`rulite-bench`); its 9/9
   exact-equality gates vs bundled SQLite 3.46 must PASS or the run
   aborts.
2. Regenerates the deterministic 1M-row dataset (`gen_dataset.py`,
   splitmix64 seed `0xA17_5EED_0000_0001` — the same generator as the
   Rust engine) and an integer-exact `reference.json`.
3. Cross-checks the harness's Q1–Q4 results against the reference.
4. Runs DuckDB (`bench_duckdb.py`: native + Parquet, threads 1/4,
   `.timer` medians, batch-refined Q1/Q3/Q4) and Polars
   (`bench_polars.py`: lazy Parquet scan, default and 1-thread pools).
   Both verify every query result against the reference *before*
   timing; a mismatch aborts the run loudly.
5. Emits the table. A competitor that is not installed is reported as
   **SKIP** with the reason — never silently dropped.

## Prerequisites

- Required: Rust toolchain (`cargo`), python3.
- Optional (SKIP if absent): DuckDB CLI — found via `$DUCKDB_BIN`,
  `~/.duckdb/cli/latest/duckdb`, or `PATH`.
- Optional (SKIP if absent): a python with `polars` — found via
  `$POLARS_PYTHON`, `~/workspace/duckdb-bench/.venv/bin/python`, or
  `python3`.

## Notes

- All timings are medians measured on the current machine; on the
  shared dev VM absolute values move ±20–50% between runs. Compare
  within one generated table, and read the delta section's verdict
  band (±3% = unchanged; single-run deltas within ~±30% are noise
  unless they repeat).
- Q3/Q4 rows are flagged † (overhead-dominated) in the output — see
  the footnote in any generated doc before quoting them.
