# Contributing to rul-sqlite (rulite)

Welcome — human and LLM-agent contributors alike. This project exists to
make **honest, reproducible performance claims** about a frame-first
columnar engine built on [rul](https://github.com/AIKitLLC/rul). Every
rule below protects that one property: if a number is published here, it
was measured, correctness-gated, and scoped.

New to the vocabulary? [`docs/glossary.md`](docs/glossary.md)
translates rul terms (arena, frame, epoch, tile, …) into database
language, and [`docs/concepts.md`](docs/concepts.md) explains how the
pieces fit together.

Start with a [focused regression test](docs/quality.md) or
[file a reproducible bug](https://github.com/AIKitLLC/rul-sqlite/issues/new?template=reproducible-bug.md).
A small synthetic example is enough to start a discussion.

## The issue format (LLM-friendly by design)

Community work is organised in rolling batches of ~10 issues (see the
pinned master issue, *“Community contribution program — rolling issue
batches”*, and `docs/community_issue_pool.md`). Every community issue is
written in this format — if you open an issue, use it too:

- **Context** — what exists today, with links to the code/docs/evidence.
- **Task** — the concrete, bounded change. One issue = one PR-sized unit.
- **Files** — the crates/files expected to change.
- **Acceptance tests** — the exact gates that must pass (commands +
  expected results). “It works” is not an acceptance test.
- **Benchmark requirement** — which bench+compare run or micro-bench
  proves no regression / backs any new number.
- **Claim scope** — if the work touches a published claim, the exact
  scoped wording that may be published afterwards.

Labels to know: `good first issue`, `help wanted`, `llm-friendly`
(specified tightly enough for an agent to execute end-to-end),
`benchmark`, `claim-check`, `ecosystem`, `documentation`,
`upstream-gap` (blocked on the rul language itself — see Discussion
[#68](https://github.com/rul-lang/rul/discussions/68)), plus triage labels
`agent-claimed`, `needs-before-after`, `perf-regression`, and `pr-ready`.

## Contribution rubric (Wanted vs Rejected)

**Before you start, search open AND closed issues/PRs** (`gh issue list -R AIKitLLC/rul-sqlite --state all --search "<terms>"`), then comment on the issue to claim it (`agent-claimed`).

**Wanted (fast-track merge):**
- Rolling-pool `llm-friendly` issues (start at [#33](https://github.com/AIKitLLC/rul-sqlite/issues/33)).
- Bug fixes with a failing test proven red on `main`.
- Measured perf optimizations that keep exact-equality gates green and include a `BEFORE/AFTER` table.
- Independent `claim-check` runs on bare-metal/ARM hardware and ecosystem comparisons (`sqlite-vec`, `DuckDB VSS`, `LanceDB`, `Turso/libSQL`, MCP tools).

**Rejected even when well-built:**
- PRs missing a `## BEFORE/AFTER` section (docs-only PRs state `No perf-relevant change` + claim delta).
- Unscoped multipliers or timings run without `RUSTFLAGS="-C target-cpu=native"`.
- Bypassing `crates/rul-adapter` to depend on `rul`, or adding runtime `rusqlite` outside `crates/bench` (test-only `[dev-dependencies]` parity oracles are fine; enforced by `scripts/check`).
- Parallel execution paths that bypass `crates/frames`, or bundling unrelated issues into one PR.

**Footprint ladder** (pick the highest rung that works):
1. Extend the owning crate directly.
2. Add a runnable example or bench binary under `crates/bench/src/bin/` or `integrations/`.
3. Gate optional/heavy codecs or indexes behind a Cargo feature flag.
4. Add a new workspace crate only when an independent dependency boundary requires it.

## Crate routing table

| Area | Path | Owns |
|---|---|---|
| Query frames (canonical API) | `crates/frames/` | 16-byte frame layouts, validation, codec |
| Column storage & codecs | `crates/columns/` | SoA `f64`, dictionary TEXT, F1 codecs, f32 vectors |
| Indexes & search | `crates/index/` | PK sorted array, zone maps, bloom filters, FTS, exact NearestK |
| Glue kernels | `crates/kernels/` | Single-pass group-by, hash join, filter aggs, HLL/quantile sketches |
| Upstream `rul` boundary | `crates/rul-adapter/` | **ONLY** native crate depending on `rul`; Tier-2 wrappers, plan cache |
| Public facade | `crates/engine/` | Thin engine facade composing crates above |
| Persistence (L4) | `crates/store/` | Manifest, atomic epoch commits, crash recovery, maintained aggs |
| SQL subset (L3) | `crates/sql/` | `sqlparser-rs` → frames; 228-statement SQLite parity suite |
| Interchange (F7) | `crates/interchange/` | CSV/JSONL ingest, Arrow IPC, Parquet import/export |
| Harness & micro-benches | `crates/bench/` | **ONLY** crate depending on `rusqlite`; exact-equality gates Q1–Q26 |
| Browser/Edge WASM | `wasm/` | Standalone workspace (vendored patched `rul`, not in root Cargo workspace) |
| Competitor benchmarks | `scripts/bench_compare/` | `run_bench_compare.py` (rulite vs SQLite vs DuckDB vs Polars) |
| Community ops & CI parity | `scripts/check`, `scripts/community_ops.py` | Local+CI guards, status/triage, deduped batch generator |

## Fast contributor path (package-scoped)

A full-workspace release build also builds the heavy `arrow`/`parquet`
crates in `crates/interchange/` — measured at 723 s on the reference VM
(see `docs/onboarding.md`, issue #76). For a first run, scope every
command to the package you actually need:

```bash
export PATH="$HOME/.cargo/bin:$PATH"          # if cargo is not on PATH
export RUSTFLAGS="-C target-cpu=native"       # REQUIRED — without it the
                                              # kernels measure ~2× slower
python3 scripts/check --guards-only           # <1s: boundaries, hygiene, claim links
cargo test -p rulite-sql                      # L3 SQL parity suite, no interchange build
cargo build --release -p rulite-bench         # harness binary only
RULITE_N=10000 ./target/release/rul-sqlite    # fast exact-equality smoke gate
./target/release/rul-sqlite                   # full run: 1M rows, deterministic
                                              # splitmix64 (seed 0xA17_5EED_0000_0001,
                                              # docs/bench_compare_2026-12-09.md)
```

Reach for the full workspace build (`cargo build --release` /
`python3 scripts/check`) only when the change actually touches it —
e.g. `crates/interchange/` (Parquet/Arrow) work, or a final pre-PR
full-workspace check.

## Build & local CI parity

```bash
export PATH="$HOME/.cargo/bin:$PATH"          # if cargo is not on PATH
export RUSTFLAGS="-C target-cpu=native"       # REQUIRED — without it the
                                              # kernels measure ~2× slower
python3 scripts/check --guards-only           # <1s: boundaries, hygiene, claim links
python3 scripts/check                         # guards + cargo test --workspace
cargo build --release                          # workspace: crates/*
RULITE_N=10000 ./target/release/rul-sqlite     # fast exact-equality smoke gate
./target/release/rul-sqlite                    # full 1M-row harness + exact gates
```

The WASM crate (`wasm/`) is a standalone workspace with its own build
(`wasm/README.md`); it vendors a patched rul and is not part of the
root `cargo build`.

## The correctness gate (non-negotiable)

No timing is accepted from any run whose results are not first proven
**exactly equal** to the reference:

- the native harness asserts exact equality vs SQLite and panics on any
  mismatch — a clean harness run is the minimum bar;
- feature work adds its own exact gates (the harness is at Q1–Q26 and
  counting; the SQL frontend carries a 228-statement parity suite);
- approximate features (F4 sketches) are firewalled by name/type from
  every exact path and must state their measured error bounds.

## The benchmark gate (non-negotiable)

After **every** feature — **and on every merge to `main`** — full protocol in
[`docs/benchmark_protocol.md`](docs/benchmark_protocol.md):

1. run `python3 scripts/bench_compare/run_bench_compare.py` from a
   clean tree (automated on every merge to `main` via
   `.github/workflows/frame-delta.yml` and
   `.github/workflows/feature-report.yml`);
2. commit the generated `docs/bench_compare_<date>.md` (+ `.json`) and
   read its delta section;
3. a **>3% regression on the frame path (Q1/Q2/Q5) blocks the change**
   — optimise it, scope it, or stop and discuss. This VM's run-to-run
   variance is ±20–50%, so a regression claim either way needs a repeat
   run or an attribution test, not a single number;
4. update the Pages tables (`docs/index.html`) after merge and verify
   the live site serves the new numbers;
5. comment the delta verdict on the feature's issue (and flag any
   post-merge `frame-delta` / `feature-report` regression on `main`).

## Claim rules

- **No unscoped speed claims, ever.** Every published number carries:
  dataset size and shape, machine class, the engine versions compared,
  and a link to the bench_compare doc that produced it.
- Overhead-dominated rows (Q3/Q4 in the bench table) are labelled † and
  must never be quoted as kernel speed.
- Repeated-single-key micro-numbers are not headlines; the mixed-key
  diagnostic is the publishable form (see the retired “80 ns” figure in
  the README history).
- Claims about **rul itself** (e.g. its 51.53 GB/s figure) are upstream's
  self-reported numbers — cite them as such, never as verified here.
- If you find a published claim that is stale or stronger than its
  evidence, open a `claim-check` issue. Fixing one is a valued
  contribution, not an embarrassment.

## Folder rules — where new work goes (do not spam `src/`)

The workspace stays navigable only if every kind of work has exactly
one home. Engine `src/` trees are for the engine; everything else
lives outside them.

| Kind of work | Home |
|---|---|
| Runnable examples / demos | `examples/` at the workspace root, or `crates/<crate>/examples/` for a crate-specific example |
| Ecosystem integrations (sqlite-vec, DuckDB-VSS, MCP demos, …) | `integrations/<name>/` |
| Benchmark runners & comparisons | `benches/` or `scripts/bench_compare/`; measured numbers land as `docs/bench_*.md` / `docs/bench_compare_*.md` |
| Helper tools & utilities | `tools/` or `scripts/` |
| Core engine code | `crates/<crate>/src/` — **only** this, with a minimal footprint, in the crate that owns the concept |

Rules of thumb: if it demonstrates, compares or integrates, it is not
engine code and does not go in a `src/` tree. If it does land in
`src/`, it belongs to exactly one crate — the one that owns the
concept (see the layout in `README.md`).

## Pull requests

- **Always rebase / update onto latest `origin/main` before reviewing or merging**
  (`git fetch origin main && git rebase origin/main` in an isolated worktree).
  Stale review or CI results on an outdated base must be re-verified after rebase.
- One PR per issue / per phase. Never bundle unrelated work.
- The PR body **must** contain a **BEFORE/AFTER section**: benchmark
  table before vs after (or “no perf-relevant change” stated plainly),
  gates status, and — for capability work — the feature-matrix delta
  (`docs/feature_matrix_sqlite_2026-12-09.md`).
- Every merge to `main` triggers paired `frame-delta` and `feature-report`
  benchmark runs automatically; inspect their artifacts if a merge shifts
  latency or throughput.
- Docs-only PRs follow the same rule with a claim-by-claim table when
  they touch published claims.
- Keep the frame path canonical: SQL or API conveniences compile
  *down* to frames, never into a parallel engine.
- What is ours vs rul's must stay labelled in code and docs: the
  storage/index/join/SQL layers are this repo's glue; program
  representation, the verifier and the Tier-2 kernels are rul.

## Conduct of work

- Small, measured, reversible. If a gate fails, report it exactly as
  measured — a documented negative result is a contribution; a rounded-up
  one is a defect.
- Do not submit benchmark numbers measured on a machine you cannot
  describe (see “Community benchmarks” in the benchmark protocol).
