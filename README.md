# rul-sqlite

A minimal, columnar, SQLite-*inspired* query engine built **on top of the real
[rul](https://github.com/AIKitLLC/rul) binary language** (AI Kit LLC fork of
`rul-lang/rul`, pinned at commit `ca578a4deca5d844305157a21fc932b7d67da54b`),
honestly benchmarked against **real SQLite** on the same dataset, same machine,
same process.

This is an independent check of rul's self-reported performance claims — not
marketing. Where SQLite wins, this README says so, with numbers.

## TL;DR results (1,000,000 rows, medians, this VM)

| query | SQLite | rul (Tier 2, single-core) | winner |
|---|---:|---:|---|
| Q1 full-scan `COUNT, SUM(amount)` | 89.674 ms | **0.530 ms** (SUM program; COUNT is free) | rul ≈169× |
| Q2 `WHERE amount > 9900` count+sum (~1% selectivity) | 81.453 ms | **0.986 ms** (2 programs) | rul ≈83× |
| Q2c same, clustered-by-amount layout, + zone map | 82.505 ms | **0.615 ms** (2 programs) | rul ≈134× |
| Q2c-diag SUM only, clustered: zone map off → on | — | 204 µs → **4 µs** | zone map ≈51× |
| Q3 range on PK, 1,000 rows | **71 µs** (B-tree) | 2.066 ms (full scan) | **SQLite ≈29×** |
| Q4 point lookup by PK | **12 µs** (B-tree) | 1.288 ms (full scan) | **SQLite ≈107×** |
| Q5 `GROUP BY category` (16 groups) count+sum | 626.056 ms | **28.297 ms** (32 programs = 32 passes!) | rul ≈22× |

Full table, query plans and methodology below. Every rul result was checked
for **exact equality** against SQLite before timing (all 5 workloads PASS).

The pattern is exactly what the architectures predict:

* **Scans/aggregates:** a columnar SIMD engine reading one 8 MB `f64` column
  crushes a row-store that must decode every row.
* **Indexed lookups:** SQLite's B-tree answers in microseconds; rul's columnar
  engine has **no index at all**, so it scans everything. SQLite wins by
  1–2 orders of magnitude.
* **Zone maps:** on data physically clustered by the filtered column, rul's
  zone map skips ~99% of tiles (204 µs → 4 µs on a SUM). On randomly ordered
  data it does **nothing** (180 µs → 180 µs). Both facts are in the table.

## What was actually built

One Rust binary (`src/main.rs`, no other source files) that:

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
3. **No index, no persistence, no transactions, no SQL.** Point and range
   lookups are full scans (Q3/Q4). Our Q4 "lookup" is a scan whose SUM over a
   unique-id equality mask returns the row's amount — labelled as a scan
   everywhere, not dressed up as an index.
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
* **Query-plan proof** (printed by the harness): Q3/Q4 on `events_pk` show
  `SEARCH events_pk USING INTEGER PRIMARY KEY`; on `events_clustered` they
  show `SCAN events_clustered`. (A `NOT INDEXED` hint does *not* force a
  scan for rowid lookups — the rowid B-tree is the table — so the scan
  numbers come from the genuinely index-less table.)

### Full results (final run; raw output in `docs/bench_results_2026-12-09.md`)

| query | engine | median |
|---|---|---:|
| Q1 full-scan agg | SQLite (row store, warm cache) | 89.674 ms |
| Q1 full-scan agg | rul Tier2 single-core | 530 µs |
| Q1 full-scan agg | rul Tier2 multicore | 500 µs |
| Q2 filter agg ~1% | SQLite (full scan) | 81.453 ms |
| Q2 filter agg ~1% | rul Tier2 single-core (2 programs) | 986 µs |
| Q2 filter agg ~1% | rul Tier2 single-core + zonemap | 968 µs |
| Q2 filter agg ~1% | rul Tier2 multicore (2 programs) | 1.004 ms |
| Q2c filter agg, clustered | SQLite (scan, no index) | 82.505 ms |
| Q2c filter agg, clustered | rul Tier2 single-core (2 programs) | 886 µs |
| Q2c filter agg, clustered | rul Tier2 single-core + zonemap | 615 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core | 180 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core + zonemap | 180 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core | 204 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core + zonemap | 4 µs |
| Q3 PK range 1000 rows | SQLite (B-tree index) | 71 µs |
| Q3 PK range 1000 rows | SQLite full scan (no-index table) | 76.495 ms |
| Q3 PK range 1000 rows | rul Tier2 single-core (2 programs, full scan) | 2.066 ms |
| Q4 point lookup | SQLite (B-tree index) | 12 µs |
| Q4 point lookup | SQLite full scan (no-index table) | 41.492 ms |
| Q4 point lookup | rul Tier2 single-core (full scan, no index exists) | 1.288 ms |
| Q5 group-by 16 groups | SQLite (single pass) | 626.056 ms |
| Q5 group-by 16 groups | rul Tier2 single-core (32 programs = 32 passes) | 28.297 ms |
| Q5 group-by 16 groups | rul Tier2 multicore (32 programs) | 68.618 ms |

Correctness (exact, from the same run): Q1 count=1000000 sum=5005159729;
Q2/Q2c count=10118 sum=100677934; Q3 count=1000 sum=4972290; Q4 amount=6246;
Q5 all 16 groups exact.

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

Against SQLite specifically: rul is not a database and doesn't beat one at
database things (indexes, point lookups, generality). It beats SQLite's
*scan* by 1–2 orders of magnitude on narrow numeric aggregates — which is
precisely the niche columnar engines (DuckDB, Velox, Polars) also occupy,
with far more generality. The fair conclusion: rul's columnar core is
genuinely fast for what it is; it is a query *kernel*, not a SQLite
replacement.

## Run it yourself

```bash
export RUSTFLAGS="-C target-cpu=native"
cargo build --release
./target/release/rul-sqlite        # generates data/ on first run, then benches
# RULITE_N=100000 ./target/release/rul-sqlite   # smaller dataset
```

First run inserts 2M rows into SQLite (~1.4 s here) and writes the column
files; later runs reuse them. The harness panics if any result differs from
SQLite — a clean run is itself the correctness proof.

## Layout

```
src/main.rs                     everything: data gen, frame decode, rul
                                program builder, SQLite setup, bench driver
docs/bench_results_2026-12-09.md  raw harness output of the reported run
data/                           generated at runtime (gitignored)
```

## License

MIT OR Apache-2.0. rul itself is MIT OR Apache-2.0; SQLite is public domain.
