# rul-sqlite on ClickBench — DRAFT, NOT SUBMITTED, NO RESULTS YET

This directory is a **prepared draft** of a ClickBench system entry,
kept in the rul-sqlite repo until it can be submitted honestly.
It is **not** a ClickBench result: no run on ClickBench hardware
with the ClickBench dataset has taken place yet.

## What rul-sqlite is

An embedded, frame-first columnar analytics engine in Rust, built
on the rul binary data language (AIKitLLC/rul). Queries are typed
binary frames executed over SoA f64 columns held in RAM — there is
no SQL parser, no TEXT type, and no join in the engine today. The
public roadmap adds, in order: dictionary-encoded TEXT (L1), hash
JOIN (L2), a SQL frontend that compiles down to frames (L3), and
persistence/transactions (L4).

## Scope of this entry (when submitted)

Of the 43 ClickBench queries, **8 are expressible** with the frame
shapes the engine ships today (Q1, Q2, Q3, Q4, Q8, Q16, Q30, Q36 —
see `queries.sql` annotations and the full per-query audit in
`docs/public_benchmarks_2026-12-09.md` in the rul-sqlite repo).
All other queries will be submitted as `null`, per ClickBench's
"Incomplete Results" rule. The entry starts in the `enthusiast`
category, like every new system.

Only the numeric `hits` columns needed by the expressible queries
are loaded (AdvEngineID, ResolutionWidth, UserID, ClientIP —
≈3.2 GB as f64 columns at 100M rows). The engine is RAM-resident
by design; there is no disk format to report beyond the loaded
columns, and `data_size` will report the in-RAM column footprint
plus index, as loaded by `benchmark.sh` at submission time.

## Why there are no numbers in this draft

ClickBench results must be produced by the automated
`benchmark.sh` on a fresh VM of one of the listed machine types
(c6a/c7a/c8g families). Producing them requires:

1. a `hits` CSV loader for the engine (roadmap item F7 — data
   interchange — not yet implemented; `benchmark.sh` here is a
   marked skeleton that calls it), and
2. an actual run on AWS.

Numbers measured on our development VM are **not** ClickBench
numbers and are not presented as such anywhere in this draft.

For orientation only — our current *local* indicative numbers on a
*different* workload (1M-row synthetic single-table dataset, shared
VM, medians; full methodology in the rul-sqlite repo,
`docs/bench_compare_2026-12-09.md`): full-scan COUNT+SUM 0.478 ms
vs SQLite 62.10 ms and DuckDB (4 threads) 1.00 ms on the same data;
GROUP BY 1.93 ms vs SQLite 514.9 ms and DuckDB 6.00 ms. These say
something about the engine's shape, nothing about ClickBench.

## Files

- `template.json` — as it would be submitted.
- `queries.sql` — the 43 canonical queries; expressible ones are
  marked `-- EXPRESSIBLE`, the rest carry their blocker as a
  comment and will be reported as `null`.
- `benchmark.sh`, `install`, `load`, `query`, `run.sh` — skeleton
  in ClickBench's layout, **not yet runnable** (see above).
- `results_FORMAT_EXAMPLE.json` — the exact results JSON shape
  with `null` values; a format example only, containing **no
  measured numbers**. Real results will land in
  `results/YYYYMMDD/<machine>.json` after a real run.
