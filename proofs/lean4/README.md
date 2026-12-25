# Offline Lean 4 Soundness Certificates (`proofs/lean4/`)

Strictly offline formal verification artifacts for core `rul-sqlite` invariants
(issue #422).

> **Hard invariant:** Zero Lean 4 / Mathlib dependency exists anywhere in
> `Cargo.toml`, `crates/`, `wasm/`, or runtime/hot paths. All runtime static
> verification remains `O(N)`.

## Files
- `lean-toolchain` — pins `leanprover/lean4:v4.36.0` (no Mathlib).
- `lakefile.lean` — standalone Lake library definition (`RuliteProofs`).
- `RuliteProofs.lean` — pure Lean 4 core (`Init` only) proofs:
  1. **`RangePred` / `interval_may_match` soundness** (mirrors
     `crates/interchange/src/range_reader.rs`):
     - `intervalMayMatch_sound` (zero false negatives for `Eq`, `Gt`, `Ge`, `Lt`, `Le`, `Between`)
     - `intervalMayMatch_false_implies_no_match` (pruning safety contrapositive)
     - `intervalMayMatchOpt_sound` (`Option.none` models IEEE-754 `NaN` / absent Parquet stats; fail-open on missing bounds, never false-prunes)
  2. **`i64_to_f64_floor` / `i64_to_f64_ceil` enclosure** (mirrors
     `crates/interchange/src/range_reader.rs`):
     - `i64ToF64Floor_le`, `i64ToF64Ceil_ge`, `i64ToF64_enclosure`
     - `i64_stats_pruning_sound` (composed end-to-end `Statistics::Int64` pruning soundness)
  3. **`SafeInt53` range exactness** (mirrors
     `crates/columns/src/refinement.rs`):
     - `safeInt53Max_eq` (`2^53 = 9007199254740992`), `safeInt53Min_eq` (`-2^53 = -9007199254740992`)
     - `safeInt53Validate_iff` (accepts iff `min ≤ v ∧ v ≤ max`)
     - `safeInt53_accepts_max`, `safeInt53_accepts_min`, `safeInt53_rejects_above_max`, `safeInt53_rejects_below_min`, `safeInt53_rejects_outside`
     - `safeInt53_exact_roundtrip` (floor/ceil roundtrip identity for exact IEEE-754 safe integers)
- `check.sh` — runs static placeholder guard (rejects any `sorry` / `sorryAx` / `admit` / `axiom` token) and invokes `lake build` or `lean RuliteProofs.lean` if installed; prints `[SKIP]` cleanly and exits `0` when absent.

## Modeling Scope & Caveats
- The core interval theorems model totally ordered `Int`; IEEE-754 `NaN` / missing
  Parquet column statistics are modeled separately via `Option.none` in
  `intervalMayMatchOpt`.
- `i64ToF64Floor` / `i64ToF64Ceil` formalize the exact correction branches over
  an abstract `RoundingModel` (`round`, `prev`, `next`). Actual hardware / Rust
  IEEE-754 rounding conformance is tested directly by `cargo test` in
  `crates/interchange/src/range_reader.rs` and `crates/columns/src/refinement.rs`.

## Verification Status

| Check | Status | Notes |
|---|---|---|
| Static token guard (`bash proofs/lean4/check.sh`) | **PASS** | `0 sorry`, `0 sorryAx`, `0 admit`, `0 axiom` |
| Lean 4 kernel typecheck (`lean` / `lake`) | **UNVERIFIED / SKIPPED locally** | `lean`/`lake`/`elan` are not installed on this host; `check.sh` printed `[SKIP]` cleanly |
| Cargo / runtime dependency | **None** | Zero changes outside `proofs/lean4/` |

## Running Locally (with Lean 4 installed)
```bash
bash proofs/lean4/check.sh
```
