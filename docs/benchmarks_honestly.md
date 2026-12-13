# Benchmarks, honestly

The standalone statement of this project's claim discipline: what a
number on the [Pages site](index.html) means, what it does not mean,
and how to re-run the evidence yourself. The rules below are the same
ones enforced on contributors in
[`../CONTRIBUTING.md`](../CONTRIBUTING.md) and
[`benchmark_protocol.md`](benchmark_protocol.md) — this page exists so
a reader never has to take a headline on faith.

## What a scoped claim is

Every published number carries four things: the **dataset** (shape
and size), the **machine class**, the **versions** compared, and a
**link to the bench doc** that produced it. See the [current samples](benchmark.json) and
[reproduction instructions](../scripts/bench_compare/README.md).
The archived Phase 6 measurements below used in-memory,
single-table `events(id, category, amount)`, 1,000,000 rows,
deterministic splitmix64 dataset, medians on a shared VM (AMD EPYC
9D25, ~1.5 effective vCPUs), SQLite 3.46, DuckDB 2.0.1, Polars 2.2.0 —
evidence: [`bench_compare_2026-12-10_phase6-f2.md`](bench_compare_2026-12-10_phase6-f2.md).
A number quoted without that scope is not a claim this project makes.

## Historical Phase 6 comparison

| Query | rul-sqlite | vs SQLite | vs best competitor |
|---|---:|---:|---:|
| Q1 full-scan COUNT+SUM | 0.399 ms | ~150× | ~2.5× |
| Q2 filter agg (~1%) | 0.831 ms | ~62× | ~2.4× |
| Q5 GROUP BY 16 groups | 1.23 ms | ~347× | ~4.1× |

The historical SQLite ratios reflect scans against a row store. The
current comparison uses a different driver, API boundaries and lookup
sequence. Compare engines within one run.

## Why Q3/Q4 are marked †

Q3 (PK range) and Q4 (point lookup) are **overhead-dominated rows**:
the DuckDB/Polars figures are ~entirely per-statement fixed cost, and
the rul-sqlite/SQLite Q4 figures are mixed-key diagnostic averages.
They show the frame API's fixed-cost advantage in a many-small-queries
regime; they are **not kernel-speed comparisons** and must not be
quoted as such. The project's own history shows why the rule exists:
an earlier headline quoted Q4 as "80 ns ≈150×" from a single repeated
warm key — that figure is retired; the mixed-key diagnostic
(0.334 µs, ~48×) is the publishable form.

## Losses are printed next to wins

The same site that carries the table above also carries the v1 table
where SQLite beat the scan path by ~29× (Q3) and ~107× (Q4) before
the index layer existed, the admission that rul has no index,
persistence, transactions or SQL of its own, and the open items
(ANN not built, `.db` compatibility not implied; F8 ≤1 µs is met
only for the built-in verified SumAll handle — 972 ns paired median,
156 ns handle-only on the post-merge Linux run that closed #8 —
with no general sub-microsecond SQL, storage or WASM guarantee). A claim set that only shows wins is marketing; this
project's rule is that the caveats ship in the same table as the
numbers.

## The shared-VM caveat

The Phase 6 numbers were measured on a shared VM whose absolute
timings move ±20–50% between runs. Comparisons are therefore only
valid **within one run** (same process, same machine state), and the
regression gate is a *band*: a >3% frame-path regression blocks a
change, but a single-run delta inside ~±30% is treated as noise
unless it repeats or an attribution test isolates it. The bench docs
record discarded runs and why (e.g. a throttled window, a missing
`RUSTFLAGS=-C target-cpu=native` build) rather than silently
re-rolling.

## Correctness before speed

No timing is accepted from a run whose results were not first proven
**exactly equal** to the reference: the native harness asserts exact
equality vs SQLite and panics on mismatch, and the bench+compare
script checks every engine against the generator reference before
timing. Approximate features (F4 sketches) are firewalled by name and
type from every exact path and publish their measured error bounds
instead of exact figures.

## Re-run the evidence

```bash
export PATH="$HOME/.cargo/bin:$PATH"
export RUSTFLAGS="-C target-cpu=native"   # required; without it kernels measure ~2× slower
cargo build --release
./target/release/rul-sqlite               # exact-equality gates vs SQLite, then benches
python3 scripts/bench_compare/run_bench_compare.py   # legacy comparison
```

Upstream rul's own figures (e.g. its 51.53 GB/s "logical bandwidth")
are **rul's self-reported numbers**, cited as such wherever they
appear — this project verified the *mechanism* on differently-shaped
workloads, not rul's absolute numbers. The Tier-1 harness
re-measurement (2026-12-11, `docs/bench_t1_harness_2026-12-11.md`)
rebuilt the claim's own workload shape: the "logical" figure is a
function of the zone-map skip rate (≈25–26 GB/s at ≈51% skip,
≈119–125 GB/s at 90% skip, 1.3–2.8 GB/s effective unskipped, all on
this project's shared VM), so it must never be quoted without its
skip rate, data shape and machine attached.
