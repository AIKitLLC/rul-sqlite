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
[#68](https://github.com/rul-lang/rul/discussions/68)).

## Build

```bash
export PATH="$HOME/.cargo/bin:$PATH"          # if cargo is not on PATH
export RUSTFLAGS="-C target-cpu=native"       # REQUIRED — without it the
                                              # kernels measure ~2× slower
cargo build --release                          # workspace: crates/*
cargo test --release                           # all crate tests must pass
./target/release/rul-sqlite                    # harness: generates data/,
                                               # runs the exact-equality
                                               # gates vs SQLite, then benches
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

After **every** feature, before its issue may close — full protocol in
[`docs/benchmark_protocol.md`](docs/benchmark_protocol.md):

1. run `python3 scripts/bench_compare/run_bench_compare.py` from a
   clean tree;
2. commit the generated `docs/bench_compare_<date>.md` (+ `.json`) and
   read its delta section;
3. a **>3% regression on the frame path (Q1/Q2/Q5) blocks the change**
   — optimise it, scope it, or stop and discuss. This VM's run-to-run
   variance is ±20–50%, so a regression claim either way needs a repeat
   run or an attribution test, not a single number;
4. update the Pages tables (`docs/index.html`) after merge and verify
   the live site serves the new numbers;
5. comment the delta verdict on the feature's issue.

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

- One PR per issue / per phase. Never bundle unrelated work.
- The PR body **must** contain a **BEFORE/AFTER section**: benchmark
  table before vs after (or “no perf-relevant change” stated plainly),
  gates status, and — for capability work — the feature-matrix delta
  (`docs/feature_matrix_sqlite_2026-12-09.md`).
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
