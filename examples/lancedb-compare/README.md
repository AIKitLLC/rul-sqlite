# LanceDB vs rulite — embedded vector search + filter (issue #53)

One runnable ecosystem comparison: the same deterministic embedding
workload (100k × 128 by default, `--million` for 1M × 128) run on
LanceDB (embedded, with a metadata column and a metadata filter) and
on rulite's exact NearestK + frame filter, with **the filtered
results cross-checked for equality between the two sides** and
**recall@10 of the approximate side computed against the exact
side**, printed next to the timings.

## Why a Rust/Python pair

Decided in the PR, as the issue allows (same rationale as #39/#40):
LanceDB is cleanest from Python (`pip install lancedb`, prebuilt
wheels; the table, index and search API live in one process), while
the rulite side reuses the exact NearestK frame and the independent
brute-force reference from the repo's Rust crates. The dataset is
generated once by the Rust side (`rulite_columns::gen_embeddings`,
fixed seed) and shared as raw little-endian f32 — neither side
generates its own copy.

## Run

```sh
pip install lancedb      # one-time; tested with lancedb 0.42.1 (python)
./run.sh                 # 100k x 128
# If the lancedb python is not your python3 (e.g. a venv on a
# PEP 668 externally-managed system python):
#   PYTHON=~/lancedb-venv/bin/python ./run.sh
# 1M x 128: run the Rust step with --million first, then the two
# python steps on the same out/ directory (see run.sh).
```

The Python step fails loudly (exit 2, lancedb version stated) if the
`lancedb` package cannot be imported or the IVF_PQ index cannot be
created — it never silently falls back to another engine or to a
different search configuration and calls it LanceDB.

## Rules of the comparison

- **Exact side is the oracle:** rulite's top-10 is asserted exactly
  equal to an independent brute-force reference (f64 accumulation,
  (distance, row id) ordering, no epsilon) in the Rust step.
- **Metadata / filter — one definition, both sides:** the dataset
  generator provides no metadata column, so the metadata field is
  derived deterministically from the row id: `segment = row_id % 8`.
  The filtered variant keeps exactly `segment == 3` (12.5% of rows).
  rulite expresses it as NearestK's filter-then-search row selection;
  LanceDB expresses it as `where segment = 3` with `prefilter=True`
  (filter applied before the vector search — the same semantics).
- **Filter equality is an acceptance check, not a printout:** for
  LanceDB's exact configuration, `compare.py` requires the top-10 to
  equal the exact side — ordered lists and sets, both metrics, both
  variants — and exits non-zero on any mismatch.
- **Two LanceDB configurations, both printed:** `flat` (no index —
  LanceDB search without an index is an exact brute-force scan, so
  this configuration is exact by construction and its recall@10 is
  1.000 by the equality check above, not by assumption) and `ivf_pq`
  (IVF_PQ ANN index, `num_partitions=64`, `num_sub_vectors=16`, set
  explicitly and printed — approximate by design, recall computed).
- **Recall is computed, never assumed:** recall@10 per query =
  |side top-10 ∩ exact top-10| / 10, averaged over the 8 queries and
  printed in the same table as q/s.
- **Timing:** same machine, same session, warmup 3 then median of 15
  timed runs, per query, both sides. Insert/index build time and
  on-disk size are printed for both.
- **Claim scope:** publishable is this example's own table — q/s
  **and** recall side by side, with dataset, machine and versions
  attached, plus the explicit statement of what LanceDB wins (or
  plainly, if it wins nothing measured). Do not reword the table
  into a win for either side beyond what it shows.
- This is an example only: the frame path is untouched. The PR still
  carries the repo's standing bench+compare gate numbers (Q1/Q2/Q5)
  per `docs/benchmark_protocol.md`, run from a clean checkout.

Latest measured table: `results_2026-12-18.md` in this directory.
