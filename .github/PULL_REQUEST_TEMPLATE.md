## Summary

<!-- What changed and why? Keep it concrete and bounded to one issue. -->

Fixes #

## Type of Change

- [ ] Bug fix (with failing test proven red on `main`)
- [ ] Performance optimization
- [ ] Feature / crate work
- [ ] Benchmark or `claim-check` verification
- [ ] Ecosystem example / integration
- [ ] Docs / CI / WASM

## BEFORE/AFTER

<!-- REQUIRED by CONTRIBUTING.md (enforced by CI).
For perf/feature PRs: paste the before/after table from `scripts/bench_compare/run_bench_compare.py`
or micro-bench, plus machine spec + `RUSTFLAGS="-C target-cpu=native"`.
For docs/CI/non-perf PRs: state "No perf-relevant change" and summarize the exact before/after delta. -->

- **Perf / Bench delta:** No perf-relevant change *(or paste table + link `docs/bench_compare_YYYY-MM-DD.md`)*
- **Exact-equality gates:** `cargo test --workspace` / harness Q1–Q26 status
- **Feature-matrix / claim delta:** None *(or rows updated in `docs/feature_matrix_sqlite_2026-12-09.md`)*

## Checklist

- [ ] Read [`CONTRIBUTING.md`](CONTRIBUTING.md) (rubric, invariants & crate routing table)
- [ ] Rebased / updated onto latest `origin/main` before review & merge (`git fetch origin main && git rebase origin/main`)
- [ ] Searched open & closed issues/PRs to confirm no duplicate
- [ ] `python3 scripts/check --guards-only` passes
- [ ] Tests & exact-equality gates pass (`RUSTFLAGS="-C target-cpu=native"`)
- [ ] Benchmark delta captured (PR + automatic post-merge `frame-delta` & `feature-report` runs on `main`)
- [ ] No unscoped speed claims; overhead-dominated rows (Q3/Q4) stay labelled `†`
- [ ] Crate boundaries intact (`rul` only in `crates/rul-adapter`; runtime `rusqlite` only in `crates/bench`)
