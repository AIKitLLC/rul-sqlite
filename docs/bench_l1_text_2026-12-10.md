# L1 text rows re-run — Q11 / Q13 bench doc — 2026-12-10

Purpose: give the two Phase 2 — L1 caption figures on the Pages site a
traceable source. The claims audit
(`docs/claim_audit_pages_2026-12-10.md`, issue #72) found the published
figures — text equality agg **4.78 ms vs SQLite 33.3 ms** and GROUP BY
city **18.7 ms vs 4571 ms** — in no repo bench doc. Per the owner's
decision (2026-12-10), the L1 harness rows were re-run and this doc is
now their source.

## Method

- Harness: the repo's native harness, `crates/bench/src/bin/rul-sqlite.rs`
  (package `rulite-bench`) — the same harness that produced the
  `bench_compare_*.json` series, whose Q11/Q13 rows are these queries.
- Build: `RUSTFLAGS="-C target-cpu=native" cargo build --release -p
  rulite-bench --bin rul-sqlite`.
- Code state: `main` @ `0cd575d82efda8dbcfa214c90bb2a0b550c02be6`
  (clean clone, 2026-12-10).
- Dataset: the harness's deterministic 1M-row dataset (splitmix64 seed
  `0xA17_5EED_0000_0001`), with the L1 text columns — `city` (~200
  distinct values incl. unicode and the empty string) and `status`
  (12 values).
- **Exact-equality gate first**: each invocation runs the harness's
  full gate suite before the timings are printed; the Q11 gate checks
  COUNT/SUM/MIN/MAX/AVG for the text-equality aggregate against SQLite
  exactly (city probe, unicode, empty-string, status and missing-value
  cases, rul + glue paths), and the Q13 gate checks the full GROUP BY
  result (string keys, all groups) against SQLite exactly. All 3
  invocations below exited 0 with every gate PASS (39 PASS lines,
  0 failures each) — a mismatch aborts the harness before any timing
  is reported.
- Timing: the harness reports medians after 3 warmups — Q11 median of
  21 reps, Q13 median of 11 reps (both above the protocol's ≥7
  minimum). The harness was invoked **3 times** end-to-end; the raw
  per-invocation medians and their median are both recorded below.
- Machine: shared dev VM, AMD EPYC 9D25, 4 vCPUs visible / ~1.5
  effective, 8 GB RAM, Linux 7.0.0-56. Absolute values on this VM move
  ±20–50% between runs — compare within this table. Invocation 1 ran
  in a visibly contended window (its SQLite Q13 is ~2.9× invocation
  2's); the median-of-3 is the headline for exactly that reason.
- SQLite side: rusqlite bundled SQLite 3.46.0, via the harness. Q11
  uses the index on `city` (index SEARCH); Q13's SQLite plan is the
  index-ordered scan per EXPLAIN (the index does not cover the
  payload).

## Raw results (per-invocation harness medians, ms)

| Invocation (UTC) | Q11 rul Tier2 | Q11 SQLite (index on city) | Q13 rul-sqlite glue | Q13 SQLite (index-ordered scan) |
|---|---:|---:|---:|---:|
| 1 — 2026-12-10 16:45–17:04 | 2.217 | 21.445 | 85.965 | 5792.351 |
| 2 — 2026-12-10 17:04–17:14 | 2.251 | 12.550 | 21.461 | 1968.573 |
| 3 — 2026-12-10 17:14–17:23 | 2.522 | 13.244 | 32.156 | 2269.152 |
| **Median of 3** | **2.251** | **13.244** | **32.156** | **2269.152** |

## Headline (median of 3 invocations)

| Query | rul-sqlite | SQLite | ratio |
|---|---:|---:|---:|
| Q11 text eq agg (city) | **2.251 ms** | **13.244 ms** | ~5.9× faster |
| Q13 text group-by city | **32.156 ms** | **2269.152 ms** | ~70.6× faster |

For reference, the closest previous traceable run
(`docs/bench_compare_2026-12-10_phase6-f5.json`) read Q11 2.536 vs 14.78 ms and
Q13 21.337 vs 2040.634 ms — same direction and magnitude family as
this re-run. The old untraceable caption figures (4.78 vs 33.3 ms;
18.7 vs 4571 ms) are retired and replaced by this doc's medians on
the Pages site.
