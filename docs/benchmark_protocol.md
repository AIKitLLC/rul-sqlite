# Benchmark protocol — the standing post-feature gate

Rule (Tony, 2026-12-09): **after every feature — L-series
(compatibility) or F-series (adopted features) — the benchmark
documentation and the competitor comparison are updated. No exceptions,
no "docs later".**

## Published head-to-head

The live Q1–Q5 comparison uses [the snapshot runner](../scripts/bench_compare/README.md)
and [raw samples](benchmark.json). Run it in addition to the historical feature-delta
process below. For the live comparison all engines must run, including the actual
web module under Node.js. Pages derives the table directly from the JSON.
Never copy medians or ratios into the HTML. Browser timings are separate live runs.

## Standing process rule — phases land as PRs with BEFORE/AFTER (Tony, 2026-12-09)

Every phase / F-item lands as **its own pull request** (never direct
to main). The PR body MUST contain a **BEFORE/AFTER section**:

- the benchmark table **before** (previous baseline numbers) vs
  **after** (this phase's bench+compare run),
- the **gates status** (the 9/9 exact-equality harness gates plus any
  new feature gates/tests added by the phase),
- the **feature-matrix delta** (which rows of
  `docs/feature_matrix_sqlite_*.md` changed status).

If the body cannot carry it all, the bench delta also goes in as a PR
comment. **After the PR merges**, the Pages site (`docs/index.html`)
is updated on main with the latest status/numbers/roadmap status and
verified live (Pages build status + fetch the served page and confirm
the new numbers are present) — Pages updates do not ride inside the
feature PR.

## Close-out requirements for a feature issue

An L/F feature issue (issues #1–#13 and any future ones) may **not** be
closed until all four are done:

1. **Run the bench+compare tooling** from a clean state of the repo:

   ```sh
   export PATH="$HOME/.cargo/bin:$PATH"
   python3 scripts/bench_compare/run_bench_compare.py
   ```

   The run must complete with all correctness cross-checks passing
   (the native harness's 9/9 exact-equality gates, plus every
   competitor's results verified against the generator reference).
   A competitor reported as SKIP (not installed) is acceptable; a
   correctness failure is not — fix the feature or the tooling first.

2. **Commit the generated comparison doc** `docs/bench_compare_<date>.md`
   (plus its `.json` twin) and make sure its delta section is present
   and honest. Read the delta table before committing:
   - per query: improved / regressed / unchanged vs the previous
     baseline (the script computes this automatically against the
     latest earlier `bench_compare_*.json`, or the market-round
     numbers for the first entry);
   - the roadmap's frame-path gate still applies: a **>3% regression
     on the frame path blocks the feature** — unless the delta is
     shown to be this VM's run-to-run noise (±20–50% absolute; a
     regression claim either way needs a repeat run to be believed).
     If a regression is real and attributable to the feature, the
     feature is not done: optimise it, scope it behind the frame
     path, or take it back to Tony.

3. **Update the Pages site** (`docs/index.html`, benchmark section) to
   the newest comparison numbers, keeping the methodology/caveat
   captions attached to each table, push, and verify the live site
   serves the new numbers (https://aikitllc.github.io/rul-sqlite/).

4. **Comment on the feature's issue** linking the new
   `docs/bench_compare_<date>.md` and stating the per-query delta
   verdict in one or two lines.

## What the tooling measures

Same table every time: Q1 COUNT+SUM, Q2 filter agg, Q3 PK range †,
Q4 point lookup (mixed-key diagnostic) †, Q5 GROUP BY — for
rul-sqlite, SQLite (rusqlite bundled, via the harness), DuckDB
(native + Parquet, 1/4 threads) and Polars (Parquet). Dataset:
1M rows, deterministic splitmix64, regenerated and cross-checked on
every run. Details and prerequisites: `scripts/bench_compare/README.md`.

† Q3/Q4 are overhead-dominated rows (per-statement fixed costs) — the
footnote in every generated doc applies; never quote them as kernel
speed.

## Community benchmarks — how external contributors submit numbers

External benchmark results are welcome — from humans and from
LLM-agent contributors — under the same evidence standard as our own:

1. **Run the tooling, don't hand-roll a table.**
   `python3 scripts/bench_compare/run_bench_compare.py` from a clean
   checkout regenerates the dataset, verifies every engine's results
   for **exact equality** against the generator reference, and only
   then times. A submission whose correctness cross-checks did not
   pass is void — fix the setup, never publish the timing.
2. **Describe the machine, completely.** CPU model, vCPU count and
   whether the machine is shared/throttled, RAM, OS/kernel, storage
   class, and the build flags used (`RUSTFLAGS="-C target-cpu=native"`
   is required — a run without it measures ~2× slower kernels and is
   a known false-regression source). Numbers without a machine spec
   are not accepted, quoted, or linked.
3. **Submit the generated doc, not a summary.** Open a PR adding the
   generated `docs/bench_compare_<date>.md` (+ `.json`) — or, for a
   different workload, the equivalent generated file — with the
   machine spec in its header. Alternatively post the full generated
   output on the relevant `benchmark` / `claim-check` issue.
4. **No unscoped speed claims.** A community number may be quoted
   publicly only with its dataset, machine spec and engine versions
   attached, and only after a maintainer confirms the correctness
   gates passed. Overhead-dominated shapes stay labelled †.
5. **Variance is part of the result.** Report medians and, where a
   delta vs a published baseline matters, a repeat run. A single run
   inside the ±20–50% shared-VM band neither confirms nor refutes a
   published claim — say so plainly (the `claim-check` template has a
   verdict line for exactly this).

## Why this exists

The project's public claim is a performance claim. A claim that is
not re-measured after every change decays into marketing. This
protocol keeps the published numbers, the repo docs and the Pages
site as *outputs of the same run*, so they cannot drift apart.
