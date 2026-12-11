# rul-sqlite

[![CI](https://github.com/AIKitLLC/rul-sqlite/actions/workflows/ci.yml/badge.svg)](https://github.com/AIKitLLC/rul-sqlite/actions/workflows/ci.yml)
[![Live Demo & Benchmarks](https://img.shields.io/badge/Live_Demo-GitHub_Pages-0969da)](https://aikitllc.github.io/rul-sqlite/)
[![LLM-Friendly Issues](https://img.shields.io/github/issues/AIKitLLC/rul-sqlite/llm-friendly?label=llm-friendly%20issues&color=0e8a16)](https://github.com/AIKitLLC/rul-sqlite/issues?q=is%3Aissue+is%3Aopen+label%3Allm-friendly)
[![Discussions](https://img.shields.io/github/discussions/AIKitLLC/rul-sqlite?label=Discussions)](https://github.com/AIKitLLC/rul-sqlite/discussions)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue)](LICENSE-MIT)
[![Open in Magnet Player](https://aikitllc.github.io/rul-sqlite/magnet/badge-flywire.svg)](https://aikitllc.github.io/rul-sqlite/magnet/?dataset=flywire)

A minimal, columnar, SQLite-*inspired* query engine built **on top of the real
[rul](https://github.com/AIKitLLC/rul) binary language** (AI Kit LLC fork of
`rul-lang/rul`, pinned at commit `ca578a4deca5d844305157a21fc932b7d67da54b`),
honestly benchmarked against **real SQLite** on the same dataset, same machine,
same process.

**Live site — benchmarks, module/ARCADE visibility, and a working in-browser WASM demo with IndexedDB persistence:** https://aikitllc.github.io/rul-sqlite/ (source: [`docs/index.html`](docs/index.html) in this repo, served by GitHub Pages from `/docs`)

> **Contribute (Humans & AI Agents):** Start with [`CONTRIBUTING.md`](CONTRIBUTING.md) (invariants, rubric & crate routing table) and the open [`llm-friendly` rolling issues](https://github.com/AIKitLLC/rul-sqlite/issues?q=is%3Aissue+is%3Aopen+label%3Allm-friendly) (master tracker: [#33](https://github.com/AIKitLLC/rul-sqlite/issues/33)). Run `python3 scripts/check --guards-only` for <1s local CI parity.

This is an independent check of rul's self-reported performance claims — not
marketing. Where SQLite wins, this README says so, with numbers.

## Current results — bench+compare 2026-12-19 (final program run)

Scope for every number in this section: **in-memory, single-table
`events(id, category, amount)`, 1,000,000 rows**, deterministic splitmix64
dataset, medians on a shared VM (AMD EPYC 9D25, ~1.5 effective vCPUs —
absolute numbers move ±20–50% between runs on this machine; compare
within a run). Every engine's results were checked for **exact equality**
against the generator reference before timing was accepted, and the
native harness's exact-equality gates vs SQLite PASS. Full table, method
notes and the delta-vs-previous-baseline section:
[`docs/bench_compare_2026-12-19.md`](docs/bench_compare_2026-12-19.md).

| query | SQLite 3.46 | DuckDB 2.0.1 (best) | Polars 2.2.0 (best) | rul-sqlite | vs SQLite | vs best competitor |
|---|---:|---:|---:|---:|---:|---:|
| Q1 full-scan `COUNT, SUM(amount)` | 59.85 ms | 1.00 ms | 2.12 ms | **0.399 ms** | ~150× | ~2.5× |
| Q2 `WHERE amount > 9900` count+sum (~1% selectivity) | 51.75 ms | 2.00 ms | 2.83 ms | **0.831 ms** | ~62× | ~2.4× |
| Q3 range on PK, 1,000 rows † | 0.068 ms | 0.836 ms | 2.20 ms | **2 µs** | ~34× | † |
| Q4 point lookup by PK † (mixed-key diagnostic, 10k random keys) | 0.016 ms | 0.516 ms | 2.06 ms | **0.334 µs** | ~48× | † |
| Q5 `GROUP BY category` (16 groups) count+sum | 427.0 ms | 5.00 ms | 5.82 ms | **1.23 ms** | ~347× | ~4.1× |

† Q3/Q4 are **overhead-dominated rows**: the DuckDB/Polars figures are
~entirely per-statement fixed cost, and the rul-sqlite/SQLite Q4 figures
are mixed-key diagnostic averages. They show the frame API's fixed-cost
advantage in a many-small-queries regime; they are **not** kernel-speed
comparisons and must not be quoted as such (the bench doc's footnote
says the same). An earlier version of this README headlined Q4 as
"80 ns ≈150×" from a single repeated warm key — that figure is retired;
the mixed-key diagnostic above is the trustworthy form of the claim.

Also measured in the final program (same evidence standard; details in
[`docs/compatibility_roadmap.md`](docs/compatibility_roadmap.md) and
[`docs/feature_matrix_sqlite_2026-12-09.md`](docs/feature_matrix_sqlite_2026-12-09.md)):

* **SQL subset parity:** 228/228 self-built statements exact vs SQLite,
  24/24 out-of-subset statements return typed UNSUPPORTED.
* **Crash safety:** kill -9 mid-commit recovery 20/20 rounds consistent
  (L4 store), 20/20 on the compressed format, 12/12 with maintained
  aggregates.
* **Compression:** per-tile codecs store the events columns at
  0.27–25.24% of raw size, at 1.00–1.08× uncompressed query cost.
* **Exact vector search:** 9.86 queries/s (squared-L2) and 8.44 q/s
  (cosine) at 1M × 128, bit-identical to a reference brute force. The
  ANN stage is **not built** (issue #9).

## Status — what exists now (SQLite-parity program, completed 2026-12-09)

The v1–v3 engine below has grown into **rulite**, a Cargo workspace of
small crates (`frames`, `columns`, `index`, `kernels`, `rul-adapter`,
`engine`, `store`, `sql`, `interchange`, `bench`) plus a standalone WASM
crate. Shipped and measured, each as its own PR with before/after
benchmarks: dictionary TEXT (L1), hash JOIN (L2), a SQL subset frontend
compiling down to the same frames (L3), persistence + single-writer-
per-table epoch transactions (L4), compression codecs (F1), maintained
aggregates (F3), approximate aggregates (F4), pruning/zone maps/bloom
filters (F5), CSV/JSONL/Arrow/Parquet interchange (F7), a pre-verified
plan cache (F8, partial — see below), full-text search (F9), and exact
vector search (F2 exact stage).

Still open, stated plainly: the F8 ≤1 µs slice-latency acceptance is
blocked on an upstream rul verify-once API (issue #8); the ANN stage of
F2 is not built (issue #9, with its measured acceptance bar recorded);
generated columns + snapshot TTL are not built (issue #13); SQLite
`.db` file-format compatibility is a separate decision, **not** implied
by L4. Full capability matrix vs SQLite:
[`docs/feature_matrix_sqlite_2026-12-09.md`](docs/feature_matrix_sqlite_2026-12-09.md).

## History — the v1 → v3 run records (kept on purpose)

Everything from here to "Run it yourself" is the original v1–v3
narrative, kept verbatim except where an annotation marked
*[updated]* corrects a statement that later work superseded. The
numbers in those sections are the runs they describe — the current
headline numbers are the bench+compare table above.

## The v2 upgrade — PK index layer, in detail

**Problem (v1):** rul's columnar engine has no index structure at all.
`WHERE id = ?` and `WHERE id BETWEEN ? AND ?` were executed as full scans
over 1M rows (1.2–2.0 ms), while SQLite's rowid B-tree answered in
12–69 µs. No amount of scan optimisation closes a 29–107× gap against an
index — the fix has to be structural, which is the first-principles move:
*an index is a sorted structure plus binary search; a B-tree is that idea
shaped for disk pages. In RAM, with SoA columns, the sorted array is the
simpler and faster form of the same idea.*

**Design (`PkIndex` in `src/main.rs`):**

```
build (once, O(n log n), measured: 65 ms / 1M rows)
  order  = argsort(id)                      -- permutation
  ids    = id[order]                        -- sorted ascending, unique
  amounts= amount[order]                    -- payload permuted to match
  memory = 2 × n × 8 B = 16 MB / 1M rows

point lookup (Q4):  O(log n)
  i = ids.binary_search(target)             -- ~20 probes over 1M rows
  return amounts[i]

range (Q3):         O(log n + k), k = rows in range
  start = ids.partition_point(< lo)
  end   = ids.partition_point(< hi)
  count = end - start
  sum   = rul Tier-2 ReduceSum(amounts[start..end])   -- genuine rul program,
          built for the slice length, verified by rul's verifier
```

**Why this is a fair comparison, not a trick:**

1. Both indexes are pre-built and both build costs are excluded from
   query timings — SQLite's by its own design (B-tree built at
   CREATE/INSERT), ours explicitly measured and printed by the harness
   (`v2 PK index built in 65.18 ms`).
2. Both engines answer the *same* query on the *same* rows, and the v2
   answers pass the same exact-equality gate against SQLite before any
   timing (`Q3-v2 PASS`, `Q4-v2 PASS` in the harness output).
3. The old v1 scan rows are kept in the full table below, so the size of
   the v1 loss — and exactly what the index fixed — stays visible.
4. What is ours vs rul's is labelled: the index, the sort and the binary
   search are **our Rust glue** (the storage/index layer rul doesn't
   have); the range SUM still executes inside rul's Tier-2 engine.

**Limits of v2 (stated, not hidden):** the index is read-only (rebuild on
bulk change; no incremental insert/delete), it indexes only the PK
column (no secondary indexes), ids must be unique, and everything is
RAM-resident — there is still no persistence, transaction, or crash-
recovery story. Beating SQLite's *query latency on these five workloads*
is not the same as replacing SQLite. *[Updated: the persistence /
transaction / crash-recovery gap was later closed by L4 (Phase 4) —
manifest + atomic epoch commits, kill -9 recovery tested 20/20. The
read-only, PK-only limits of this v2 index itself still stand.]*

## The v3 changes — the audit's four DO NOW items, implemented

A per-component performance audit (`docs/perf_audit_2026-12-09.md`)
ranked every remaining optimisation; its four DO NOW items are now
implemented and measured (v3 run, raw output in
`docs/bench_results_2026-12-09_v3.md`; absolute numbers move ±20–50%
between runs on this shared VM, so compare within the v3 run):

1. **Single-pass glue group-by (was Q5's 32 rul passes).**
   `group_by_single_pass` reads each row once over a one-time-built u8
   category array + the f64 amount column, accumulating all 16 groups'
   count+sum in a single pass. v3 run: **2.189 ms**, vs 28.130 ms for the
   rul 32-pass path and 501.140 ms for SQLite in the same run. It passes
   the same exact-equality gate (`Q5-v3 PASS`). The rul path is kept as
   the comparison row — this is glue doing what rul's DAG cannot express
   (no group-by node), not a rul speedup.
2. **Zero-copy query inputs.** `inputs_for` no longer clones columns
   (audit measured 304–374 µs and an 8 MB alloc per 1M-row column per
   call); it now returns borrowed slices passed straight to the engine.
   This removes ~72 MB of duplicate arrays at startup and a future
   +0.3–0.8 ms/query trap if inputs were ever prepared per query.
3. **MultiCore gate.** New policy `mc_allowed(n)`: multicore programs are
   only chosen when `n >= 4,000,000` and the machine reports >= 4-way
   parallelism (audit: rul's per-execute thread spawn made MultiCore
   +29–39% slower at 1M rows here). The harness prints the policy
   decision each run (`mc_allowed(n=1000000) = false` in the v3 run);
   raw multicore rows remain, labelled as diagnostics.
4. **Uniform `black_box` + the mixed-key Q4 diagnostic, built into the
   harness.** All timed closures now black-box their results uniformly.
   The headline Q4 (one repeated warm key, 60 ns in the v3 run — only
   ~1.2× the ~50 ns timer floor, treat accordingly) is now permanently
   paired with a mixed-key diagnostic cycling 10,000 pseudo-random keys:
   **352 ns/lookup (index) vs 18 µs/lookup (SQLite prepared)** in the
   v3 run, ~51× — the trustworthy form of the point-lookup claim.

## What was actually built

*[Updated: the v1–v3 harness was a single Rust binary (`src/main.rs`).
The current codebase is the Cargo workspace described under "Status"
above; the harness lives on as `crates/bench/src/bin/rul-sqlite.rs` and
still does exactly the three things below.]*

One Rust binary (the harness) that:

1. Generates a deterministic 1M-row dataset (splitmix64, fixed seed) and
   stores it two ways:
   * SQLite database (`events_pk` with `INTEGER PRIMARY KEY`, plus an
     index-less `events_clustered` table whose rows are inserted in
     amount order);
   * rul-side binary column files (`data/*.f64`: 8-byte row count + raw
     little-endian `f64` per row — a SoA layout, no text format).
2. Translates each query into a **genuine rul `.rl` program** using rul's own
   `SymbolicGraphBuilder` (`ArenaInput → CmpGt/CmpLt/CmpEq/MaskAnd →
   SelectZero → ReduceSum`), verifies it with rul's `verify_program`, and
   executes it with rul's Tier-2 fused engine
   (`execute_tier2_fused` / `execute_tier2_with_zonemap`).
   The resulting `.rl` programs are 112–176 bytes each.
3. Runs the identical workload in SQLite via rusqlite, asserts exact
   equality, then times both (median, warmup 3).

Queries are not SQL text on the rul side: a query is a typed value decoded
from a fixed 16-byte frame (byte 0 kind, byte 1 value column, byte 2 filter
column, byte 3 predicate, bytes 4–12 threshold `f64` LE; range queries are a
frame pair). That frame format is **our glue code**, not rul's format — the
rul program built from it is 100% real rul.

Table schema (both engines, same logical data):

```sql
CREATE TABLE events_pk(
  id       INTEGER PRIMARY KEY,   -- sequential 0..999999
  category INTEGER NOT NULL,      -- uniform 0..15
  amount   REAL    NOT NULL       -- integer cents 1..10000, stored as f64
);
```

Amounts/categories/ids are integer-valued on purpose: every SUM is an integer
< 2^53, exact in `f64` under any summation order in both engines, so the
correctness check can demand exact equality instead of a fuzzy tolerance.

## Where rul fell short (the honest part)

Building this required reading rul's source (`src/engine.rs`,
`src/bytecode.rs`, `src/cas.rs`, `stdlib/sqlite.rls` in the pinned fork).
Findings, all verified in code or by experiment:

1. **f64 columns only.** The columnar engines (Tier 0/1/2) take
   `&[&[f64]]` inputs. There is no i64/string columnar path; i64 exists only
   in scalar opcodes and in `src/cas.rs`. Our INTEGER columns are therefore
   f64-encoded integers. No TEXT columns, no NULLs.
2. **One scalar output per program.** SQL's `SELECT COUNT(*), SUM(x)` is one
   statement; in rul it is **two programs and two passes**. `GROUP BY` with
   16 groups is **32 programs / 32 passes** (we do exactly that in Q5 — and
   rul still wins, because each pass over an 8 MB cache-resident column is
   ~1 ms, but the design doesn't scale to high-cardinality group-by).
   There is no group-by or join node in the columnar DAG. (`cas.rs` has
   `exec_group_by_bucket_sum_i64` / `exec_hash_join_sum_i64`, but those are
   standalone Rust library functions, not composable `.rl` graph nodes, and
   we did not use them.)
3. **No index, no persistence, no transactions, no SQL** — in rul itself.
   In v1, point and range lookups were full scans (Q3/Q4). The v2 upgrade
   adds an index in *our* layer (see "The v2 upgrade" above); rul still
   has none. Persistence/transactions/SQL remain absent **in rul** in
   both versions. *[Updated: rul-sqlite's own layers have since added
   persistence + epoch transactions (L4) and a SQL subset frontend (L3)
   on top of the same rul kernel — see "Status". The gap in rul itself
   is unchanged, and is tracked upstream in Discussion #68.]*
4. **Zone maps are narrow.** From `execute_l1_tile_plan` in rul's engine
   source: the zone map is consulted only when the filtered column is
   **arena 0** and the DAG matches the single-column fast predicated kernel
   (`SelectZero(CmpGt(col, thr), expr(col))`). Cross-column predicates and
   COUNT programs (value input is a constant, not the filtered column) get
   no skipping — confirmed empirically (Q2 count+sum improves only
   886 µs → 615 µs with the zone map, while the SUM-only diagnostic improves
   204 µs → 4 µs).
5. **Upstream "sqlite in rul" is not a rewrite.** `stdlib/sqlite.rls` in rul
   is an FFI wrapper (`cap FFI`) around `libsqlite3` — it *calls* SQLite.
   This project deliberately does **not** use it; all rul-side compute runs
   in rul's columnar engine.
6. **What we substituted ourselves (our code, not rul):** the storage layer
   (binary column files), the query-frame decoding and translation to rul
   programs, group-by orchestration (one program per group), and the entire
   SQLite side. What is genuinely rul: program representation (real `.rl`
   bytes), the verifier, and the execution kernels for every aggregate
   number reported above.

## Benchmark methodology

* **Machine:** shared VM, AMD EPYC 9D25 (4 vCPUs visible, ~1.5 shared vCPUs
  effective), 7.8 GiB RAM, Linux x86_64, AVX2 + AVX-512 available.
* **Build:** `cargo build --release` (opt-level 3, LTO thin, codegen-units 1)
  with `RUSTFLAGS="-C target-cpu=native"`. SQLite is rusqlite 0.32.1's
  **bundled amalgamation, SQLite 3.46.0** (the system `sqlite3` CLI 3.45.1
  was not used for timings).
* **Dataset:** 1,000,000 rows, 24 MB of rul columns (3 × 8 MB), 28 MB SQLite
  DB file. Both engines warm: rul columns fully RAM-resident; SQLite page
  cache warmed by the warmup runs. This compares an in-memory columnar scan
  engine against a general row-store DBMS — that asymmetry *is* the
  architectural question, and it is also why the indexed-lookup rows matter.
* **Timing:** median of 21 reps (51 for indexed range, 201 for indexed
  point, 11 for group-by), 3 warmup reps, `std::time::Instant`, single
  process. rul timings **include** rul's per-run program verification.
  Across three full runs on this shared VM, scan medians varied by roughly
  ±20%; the 4 µs zone-map figure and the µs-scale SQLite index figures were
  stable.
* **Multicore note:** rul's `MultiCore` schedule hint never won on this VM
  (Q1: 500 µs vs 530 µs single-core — a wash; Q5: 68.6 ms vs 28.3 ms — much
  worse). Per-execution thread spawning on ~1.5 throttled shared vCPUs is
  the likely cause. Do not generalize this either way; on bare metal with
  real cores it may differ. We report it because we measured it.
* **v2 index:** built once per process (65.185 ms for 1M rows in the
  reported run; printed by the harness, excluded from query timings —
  the same treatment SQLite's insert-time B-tree build receives). Point
  lookup target is id 731947 (not the median element, avoiding a
  first-probe binary-search hit); the same fixed key is repeated for
  both engines, both fully warm.
* **Query-plan proof** (printed by the harness): Q3/Q4 on `events_pk` show
  `SEARCH events_pk USING INTEGER PRIMARY KEY`; on `events_clustered` they
  show `SCAN events_clustered`. (A `NOT INDEXED` hint does *not* force a
  scan for rowid lookups — the rowid B-tree is the table — so the scan
  numbers come from the genuinely index-less table.)

### Full results (v2 final run; raw output in `docs/bench_results_2026-12-09_v2.md`; v1 run kept in `docs/bench_results_2026-12-09.md`)

| query | engine | median |
|---|---|---:|
| Q1 full-scan agg | SQLite (row store, warm cache) | 113.461 ms |
| Q1 full-scan agg | rul Tier2 single-core | 376 µs |
| Q1 full-scan agg | rul Tier2 multicore | 813 µs |
| Q2 filter agg ~1% | SQLite (full scan) | 107.954 ms |
| Q2 filter agg ~1% | rul Tier2 single-core (2 programs) | 877 µs |
| Q2 filter agg ~1% | rul Tier2 single-core + zonemap | 879 µs |
| Q2 filter agg ~1% | rul Tier2 multicore (2 programs) | 1.234 ms |
| Q2c filter agg, clustered | SQLite (scan, no index) | 106.407 ms |
| Q2c filter agg, clustered | rul Tier2 single-core (2 programs) | 826 µs |
| Q2c filter agg, clustered | rul Tier2 single-core + zonemap | 639 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core | 222 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core + zonemap | 191 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core | 207 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core + zonemap | 3 µs |
| Q3 PK range 1000 rows | SQLite (B-tree index) | 69 µs |
| Q3 PK range 1000 rows | SQLite full scan (no-index table) | 106.581 ms |
| Q3 PK range 1000 rows | rul Tier2 single-core (2 programs, full scan) — v1 path | 2.044 ms |
| Q3 PK range 1000 rows | **rul-sqlite v2 (PK index bounds + rul slice sum)** | **2 µs** |
| Q4 point lookup | SQLite (B-tree index) | 12 µs |
| Q4 point lookup | SQLite full scan (no-index table) | 78.145 ms |
| Q4 point lookup | rul Tier2 single-core (full scan) — v1 path | 1.219 ms |
| Q4 point lookup | **rul-sqlite v2 (PK index binary search)** | **80 ns** |
| Q5 group-by 16 groups | SQLite (single pass) | 1019.604 ms |
| Q5 group-by 16 groups | rul Tier2 single-core (32 programs = 32 passes) | 77.864 ms |
| Q5 group-by 16 groups | rul Tier2 multicore (32 programs) | 88.613 ms |

Correctness (exact, from the same run): Q1 count=1000000 sum=5005159729;
Q2/Q2c count=10118 sum=100677934; Q3 count=1000 sum=4972290 (v2 index path
also exact); Q4 amount=6109 (target id 731947; v2 index path also exact);
Q5 all 16 groups exact. v2 index build: 65.185 ms one-time.

Note on run-to-run variance: this shared VM's absolute numbers moved
between the v1 and v2 days' runs (e.g. SQLite Q1 89.7 → 113.5 ms, Q5
626 → 1020 ms). All comparisons above are *within* the single v2 run,
same process, same machine state — the ratios, not the absolutes, are
the result.

## Verdict on rul's claims

rul's own headline workload (filter > threshold, square, sum over 10M f64)
claims 1.24× over hand-written C single-core and 51.53 GB/s "logical"
bandwidth with zone maps. Our independent, differently-shaped workloads are
consistent with the *mechanism* (fused SIMD columnar scans are very fast;
zone-map skipping on clustered data is dramatic — we measured a 51× SUM
improvement) and with the *caveat* (the 51 GB/s-style figure only appears
when tiles are skipped, i.e. it is not DRAM bandwidth; on random data the
zone map contributes nothing). We did not reproduce rul's exact benchmark
and do not claim to have verified its absolute numbers.
*[2026-12-11: the Tier-1 harness re-measured the claim's workload
shape — see `docs/bench_t1_harness_2026-12-11.md`. Verdict: the
figure is a skip-rate-dependent "logical" bandwidth (≈25–26 GB/s
logical at ≈51% tile skip on this project's shared VM, ≈119–125
GB/s at 90% skip, 1.3–2.8 GB/s effective with no skipping); it
stays UNVERIFIED as an absolute number, with the mechanism
confirmed.]*

Against SQLite specifically: v1 showed rul is not a database and doesn't
beat one at database things. v2 shows the gap was never the query kernel —
it was the missing index layer, and a ~65 ms sorted-array index (our code)
closes it on these workloads: with v2, rul-sqlite beats SQLite's best on
all five measured workloads, by ~13× (group-by) to ~300× (full-scan
aggregate). The fair conclusion stands, sharpened: rul's columnar core is
genuinely fast; a database is that core *plus* storage, indexes and
semantics — and the index part, rebuilt from first principles for
RAM-resident SoA data, is small. *[Updated: the parity program then
built scoped forms of the remaining layers — TEXT (L1), inner equi-join
(L2), a SQL subset (L3), persistence + transactions (L4). SQLite's full
generality (arbitrary SQL, `.db` file compatibility, out-of-core
disk-scale data, mature tooling) remains out of scope; the current
capability matrix is in
[`docs/feature_matrix_sqlite_2026-12-09.md`](docs/feature_matrix_sqlite_2026-12-09.md).]*

## Run it yourself

```bash
export RUSTFLAGS="-C target-cpu=native"
cargo build --release
./target/release/rul-sqlite        # generates data/ on first run, then benches
# RULITE_N=100000 ./target/release/rul-sqlite   # smaller dataset

# the full competitor comparison (rul-sqlite vs SQLite vs DuckDB vs Polars):
python3 scripts/bench_compare/run_bench_compare.py
```

**First 5 minutes — ask a CSV anything** (issue #90): ingest any CSV
through the F7 path and answer frame aggregates from CLI flags, using
the sample fixture shipped in the repo:

```bash
cargo run --release -p rulite-interchange --bin ask_csv -- \
  crates/interchange/tests/fixtures/sample_events.csv --count --sum amount --avg amount
cargo run --release -p rulite-interchange --bin ask_csv -- \
  crates/interchange/tests/fixtures/sample_events.csv --group-by city --sum amount
cargo run --release -p rulite-interchange --bin ask_csv -- \
  crates/interchange/tests/fixtures/sample_events.csv --min amount --max amount
```

Output is one stable line per aggregate (diffable against a
reference); aggregates the frame path cannot express fail with a
clear UNSUPPORTED error instead of a silent fallback.

First run inserts 2M rows into SQLite (~1.4 s here) and writes the column
files; later runs reuse them. The harness panics if any result differs from
SQLite — a clean run is itself the correctness proof.

## Layout

```
crates/                         the rulite workspace (see "Status"):
  frames/      typed 16-byte query frames + codec (canonical API)
  columns/     SoA f64 columns, dictionary TEXT, F1 codecs, vector columns
  index/       PK sorted-array index, zone maps, bloom filters, FTS,
               exact NearestK vector search
  kernels/     glue kernels: group-by, hash join, filter aggregates,
               approximate aggregates (HLL / quantile sketch)
  rul-adapter/ the only native crate that depends on rul (Tier-2 wrappers,
               plan cache)
  engine/      thin facade over the crates above
  store/       L4 persistence: manifest + crash-safe epoch commits
  sql/         L3 SQL subset frontend (sqlparser-rs → frames)
  interchange/ F7 CSV/JSONL ingest, Arrow IPC, Parquet
  bench/       harness binaries (the only crate with rusqlite)
wasm/                           standalone WASM crate (rul-sqlite-wasm)
docs/bench_compare_*.md         generated competitor comparisons (current
                                headline evidence — see benchmark_protocol.md)
docs/bench_results_2026-12-09*.md  raw harness outputs of the v1/v2/v3 runs
docs/perf_audit_2026-12-09.md        per-component performance audit
data/                           generated at runtime (gitignored)
```

## License

MIT OR Apache-2.0. rul itself is MIT OR Apache-2.0; SQLite is public domain.
