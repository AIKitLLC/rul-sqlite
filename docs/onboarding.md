# Onboarding — clone to first gated benchmark

The contributor path, executed verbatim from a clean checkout on
2026-12-10 and timed stage by stage (issue #76). Vocabulary:
[`glossary.md`](glossary.md); the mental model:
[`concepts.md`](concepts.md); the rules: [`../CONTRIBUTING.md`](../CONTRIBUTING.md).

## The path

```bash
git clone https://github.com/AIKitLLC/rul-sqlite && cd rul-sqlite
export PATH="$HOME/.cargo/bin:$PATH"        # friction 1: cargo is often not on PATH
export RUSTFLAGS="-C target-cpu=native"     # REQUIRED — without it kernels measure ~2× slower
cargo build --release
./target/release/rul-sqlite                 # generates data/, runs the exact-equality
                                            # gates vs SQLite (Q1–Q26), then benches
python3 scripts/bench_compare/run_bench_compare.py   # full competitor comparison;
                                            # writes docs/bench_compare_<date>.md (friction 4)
```

Prerequisites beyond a Rust toolchain: python3; ~1 GB of free disk
for `target/` + the generated `data/` (friction 3). DuckDB CLI and a
Polars python are **optional** — the compare script reports SKIP for
a missing competitor, never a silent drop (friction 2).

## Fast contributor path (package-scoped)

The full path above builds the whole workspace, including the heavy
`arrow`/`parquet` crates in `crates/interchange/` (the 723 s stage
below). For a first contribution, scope the run to the package you
need — every command below was executed verbatim from this checkout
(issue #318):

```bash
export PATH="$HOME/.cargo/bin:$PATH"        # friction 1
export RUSTFLAGS="-C target-cpu=native"     # REQUIRED (see friction 5)
python3 scripts/check --guards-only         # fast local guards (<1s)
cargo test -p rulite-sql                    # L3 SQL parity suite, no interchange build
cargo build --release -p rulite-bench       # harness binary only
RULITE_N=10000 ./target/release/rul-sqlite  # smoke: 10k rows, exact-equality gates
./target/release/rul-sqlite                 # full: 1M rows, deterministic splitmix64
                                            # (seed 0xA17_5EED_0000_0001, see
                                            # bench_compare_2026-12-09.md / glossary.md)
```

Use the full workspace build only when the change needs it — e.g.
`crates/interchange/` (Parquet/Arrow) work, or the final pre-PR
full-workspace check (`python3 scripts/check`).

## Timed verification run (2026-12-10, this project's shared VM)

Machine class: shared VM, AMD EPYC 9D25, ~1.5 effective vCPUs —
deliberately the slowest environment this project benchmarks on, and
the run shared it with several parallel builds. Read the *shape*,
not the absolutes.

| Stage | Time | Notes |
|---|---:|---|
| `git clone` | 3 s | |
| `cargo build --release` | 723 s (12m 02s) | **the slow stage**: full workspace incl. arrow/parquet, LTO-thin, codegen-units 1 |
| `./target/release/rul-sqlite` | 529 s | all exact-equality gates PASS (Q1–Q26, 39 PASS lines), then the bench tables; inflated by neighbour load — the same binary reached the join gates in ~17 s of CPU-visible progress before the friction-3 failure in the first attempt |
| `run_bench_compare.py` | 807 s | completed rc=0; exact equality held for every engine; emitted a dated bench doc |
| **Total** | **≈ 34 min** | |

**Honest verdict: on this machine class the path does NOT meet the
15-minute goal.** The build alone is ~12 minutes — 80% of the budget
— and no walkthrough wording can fix that; what would: a warm cargo
cache / prebuilt harness, a quieter or larger machine, or scoping the
first run to `-p rulite-bench` instead of the full workspace (the
arrow/parquet crates are most of the build). On a warm-cache rerun
the build collapses to seconds and the remaining stages are the
harness + compare runs. The 15-minute figure stays in this doc as
the *target*, with this run as the evidence of where it stands.

Frame-path check from the same verification run (vs the published
baseline, `bench_compare_2026-12-10_phase6-f2.md`): Q2 0.836 ms (+0.6%) and
Q5 1.24 ms (+0.8%) — unchanged. Q1 read 0.505 ms (+26.6%) in this
window while the run's own SQLite calibration row doubled
(59.85 → 123.7 ms), i.e. a throttled window, inside the protocol's
±30% single-run noise band; the run's bench doc was therefore *not*
committed to the dated series (the same discard-and-record practice
as earlier noisy runs).

## Friction found (all either documented above or already covered)

1. **cargo not on PATH** in a fresh shell — the export is in
   CONTRIBUTING's Build section; it is also step 1 above.
2. **DuckDB/Polars discovery is machine-specific** (the script looks
   in `~/.duckdb/cli/latest`, `$DUCKDB_BIN`, a bench venv,
   `$POLARS_PYTHON`). Behaviour when absent is correct (SKIP), and
   `scripts/bench_compare/README.md` documents the search order —
   the walkthrough now states the prerequisite up front.
3. **Disk**: `data/` + SQLite side files exceed what a small tmpfs
   (e.g. a 512 MB `/tmp`) holds; the harness then fails mid-run with
   `database or disk is full` at the join stage. Clone onto a real
   disk with ~1 GB free. (Found live during this verification: the
   first attempt died exactly there, after Q1–Q14 had passed; the
   rerun on disk completed all gates.)
4. **A first `run_bench_compare.py` run dirties the checkout** — it
   writes `docs/bench_compare_<date>.md/.json` by design (that file
   is the gate evidence for feature PRs). For a pure evaluation run,
   pass `--work` / expect the two new files in `git status`.
5. `RUSTFLAGS` is load-bearing and easy to lose when switching
   shells; every stage above must run with it set, or the numbers
   are the Phase-0 artifact (kernels ~2× slower), not a regression.
