# sqlite-vec vs rulite exact NearestK (issue #39)

One runnable ecosystem comparison: the same deterministic embedding
workload (100k × 128 by default, `--million` for 1M × 128) run on
SQLite + sqlite-vec and on rulite's exact NearestK frame, with both
sides' top-10 sets checked against an independent brute-force
reference.

## Why a Rust/Python pair

The issue allows deciding this in the PR: sqlite-vec ships a prebuilt
loadable extension via `pip install sqlite-vec`, while the Rust route
would need a vendored C build of the extension. So step 1 (dataset +
rulite + reference) is a Rust binary, step 2 (sqlite-vec) is Python
over the *same* generated dataset files, and step 3 compares. The
dataset is generated once by the Rust side
(`rulite_columns::gen_embeddings`, fixed seed) and shared as raw
little-endian f32 — neither side generates its own copy.

## Run

```sh
pip install sqlite-vec   # one-time; tested with sqlite-vec 0.1.9
./run.sh                 # 100k x 128
# 1M x 128: run the Rust step with --million first, then the two
# python steps on the same out/ directory (see run.sh).
```

## Rules of the comparison

- **Tie rule (both sides + reference):** neighbours ordered by
  (distance ascending, row id ascending); distances compared as exact
  f64 values, never with an epsilon.
- **Timing:** same machine, same session, warmup 3 then median of 15
  timed runs, reported per query. Load/build time and memory (raw
  column bytes vs in-memory DB bytes) are printed for both.
- **Filtered variant:** the pre-filtered subset is `row_id % 10 < 3`.
  rulite expresses it as NearestK filter-then-search. vec0 KNN cannot
  pre-filter an arbitrary row-id set, so sqlite-vec uses its scalar
  `vec_distance_l2` / `vec_distance_cosine` functions over the
  pre-filtered subset — the difference is reported in the output, not
  hidden.
- **Claim scope:** publishable is this example's own table, with
  dataset, machine and versions attached, *including any shape
  sqlite-vec wins*. No general "faster than sqlite-vec" wording
  detached from that table.
- This is an example only: the frame path is untouched, so there is
  no bench+compare gate for this change.

Latest measured table: `results_2026-12-18.md` in this directory.
