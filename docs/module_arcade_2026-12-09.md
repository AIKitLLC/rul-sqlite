# Module split + ARCADE evaluation — 2026-12-09

The monolith (one binary crate: `src/main.rs` 787 LOC + a
`src/bin/parallel_bench.rs` that carried ~250 lines of *copied*
machinery) is now a Cargo workspace of small, one-directional crates.
This doc is the module map, the measured coupling metrics, an
ARCADE-style architecture report (same categories as the lumilink-be
ARCADE reports: errors, cycles, unresolved, violations, smells,
unmapped, secrets), per-module scores with the rubric stated, and the
before/after comparison.

Everything below is measured from the tree, not asserted: dependency
graph from `cargo metadata --format-version 1` (workspace members,
normal dependencies only), LOC by `wc`-equivalent line counts of
`src/**/*.rs`, pub items by counting lines matching
`pub (fn|struct|enum|trait|type|const|static|use)` (a `pub use` line
counts once, however many names it re-exports), tests by `#[test]`
count. Build/test/perf were run in this session (see §6).

## 1. Module map

```
                        ┌──────────────┐
                        │ rulite-bench │  harness binaries (rul-sqlite,
                        └──────┬───────┘  parallel_bench) + shared helpers
                               │          ← ONLY crate with rusqlite
                        ┌──────▼───────┐
                        │ rulite-engine│  thin facade (Engine, inputs_for,
                        └──┬───┬───┬───┘  curated re-exports)
              ┌────────────┘   │   └────────────┐
        ┌─────▼─────┐   ┌──────▼─────┐   ┌──────▼─────┐
        │rulite-index│  │rulite-     │   │ rulite-rul │ ← ONLY native crate
        └─────┬─────┘   │  kernels   │   └──────┬─────┘   depending on `rul`
              │         └────────────┘          │
        ┌─────▼──────┐                   ┌──────▼─────┐
        │rulite-     │                   │ rulite-    │
        │  columns   │                   │  frames    │
        └────────────┘                   └────────────┘
         (depends on nothing)             (depends on nothing)
                        rulite-kernels also depends on nothing.

  Outside the workspace (own workspace, by design):
    rul-sqlite-wasm ──► vendored patched rul (wasm/vendor, generated)
    rul-wasm-spike  ──► upstream rul (spike artifact, see wasm-spike/)
```

| Module | Responsibility (one line) | LOC | Files |
|---|---|---:|---|
| rulite-frames | Query shapes (`Query`/`Pred`), the 16-byte frame codec (encode/decode), arena layout rules | 294 | crates/frames/src/lib.rs |
| rulite-columns | SoA storage: splitmix64 dataset generation, `Dataset`, on-demand clustered layout, binary column-file IO | 152 | crates/columns/src/lib.rs |
| rulite-index | v2 PK sorted-array index: build, binary-search point, range bounds | 104 | crates/index/src/lib.rs |
| rulite-kernels | Glue compute on raw slices: single-pass group-by + threaded chunk variant, u8 category codes | 117 | crates/kernels/src/lib.rs |
| rulite-rul | The rul boundary: frame→rul program translation, verify wrapper, Tier-2 execute wrappers, zone maps, `mc_allowed` gate | 210 | crates/rul-adapter/src/lib.rs |
| rulite-engine | Thin facade: `Engine` (dataset + PK index), `inputs_for`, curated re-exports of the five crates below it | 146 | crates/engine/src/lib.rs |
| rulite-bench | Harness: the `rul-sqlite` and `parallel_bench` binaries, shared timing/format helpers; SQLite lives here only | 796 | crates/bench/src/{lib.rs, bin/rul-sqlite.rs, bin/parallel_bench.rs} |
| rul-sqlite-wasm *(standalone)* | wasm-bindgen frame API for Workers/web (production WASM job's crate; own workspace, vendored patched rul) | 354 | wasm/src/lib.rs |

Two deliberate deviations from the originally suggested map, both
*reductions* in coupling found by reading the code: **kernels needs no
dependency at all** (its kernels take raw slices, not column types),
and **rul-adapter needs frames only** (program building never touches
column storage). The map above is what the code actually supports.

One structural change the split forced, for the better: `Dataset` no
longer carries the clustered layout as fields — it is built on demand
via `Dataset::clustered()`. parallel_bench's 16M-row datasets no
longer pay for a clustered copy they never used.

## 2. Coupling metrics (measured)

Ca = afferent coupling (workspace modules depending on it),
Ce = efferent coupling (workspace modules it depends on),
I = instability = Ce/(Ca+Ce). External crates (`rul`, `rusqlite`,
`wasm-bindgen`) are not counted in Ce/Ca — they are boundary
dependencies, governed by the layering rules in §4 instead.

| Module | LOC | pub items | tests | Ce | Ca | I |
|---|---:|---:|---:|---:|---:|---:|
| rulite-frames | 294 | 19 | 4 | 0 | 2 | 0.00 |
| rulite-columns | 152 | 10 | 3 | 0 | 2 | 0.00 |
| rulite-kernels | 117 | 3 | 3 | 0 | 1 | 0.00 |
| rulite-index | 104 | 4 | 3 | 1 | 1 | 0.50 |
| rulite-rul | 210 | 9 | 3 | 1 | 1 | 0.50 |
| rulite-engine | 146 | 17 | 3 | 5 | 1 | 0.83 |
| rulite-bench | 796 | 2 | 2 | 1 | 0 | 1.00 |
| rul-sqlite-wasm *(standalone)* | 354 | 15 | 0 | 0* | 0 | — |

\* wasm Ce counts workspace modules only; it depends on the vendored
patched rul + wasm-bindgen/js-sys outside the workspace.

### Linkage matrix (row depends on column)

|  | frames | columns | index | kernels | rul | engine | bench |
|---|:-:|:-:|:-:|:-:|:-:|:-:|:-:|
| **frames** | – | | | | | | |
| **columns** | | – | | | | | |
| **index** | | ✕ | – | | | | |
| **kernels** | | | | – | | | |
| **rul-adapter** | ✕ | | | | – | | |
| **engine** | ✕ | ✕ | ✕ | ✕ | ✕ | – | |
| **bench** | | | | | | ✕ | – |

8 internal edges. The two foundation modules (frames, columns) are
maximally stable (I = 0.00, depend on nothing) and the most depended
upon (Ca = 2) — the direction a layered design wants. Instability
increases monotonically toward the harness (bench I = 1.00), and every
dependency points at a module *at least as stable* as its dependent
(no Stable-Dependencies-Principle violations; checked pairwise).

## 3. Scores

Rubric (0–100 per module, applied uniformly):

- **Independence (30):** 30 − 4 × Ce_internal, floor 0.
- **Size / cohesion (20):** LOC ≤ 200 → 20; 201–400 → 17; 401–700 → 13; > 700 → 9.
- **Coupling direction (20):** −10 per SDP violation (depending on a
  less stable module, I_dep > I_self + 0.05).
- **API surface (15):** pub items ≤ 5 → 15; 6–10 → 13; 11–15 → 11; 16–20 → 9; > 20 → 6.
- **Tests (15):** ≥ 3 `#[test]` → 15; 2 → 11; 1 → 7; 0 → 0.

| Module | Indep. /30 | Size /20 | Direction /20 | API /15 | Tests /15 | **Score** |
|---|---:|---:|---:|---:|---:|---:|
| rulite-kernels | 30 | 20 | 20 | 15 | 15 | **100** |
| rulite-columns | 30 | 20 | 20 | 13 | 15 | **98** |
| rulite-index | 26 | 20 | 20 | 15 | 15 | **96** |
| rulite-frames | 30 | 17 | 20 | 9 | 15 | **91** |
| rulite-rul | 26 | 17 | 20 | 13 | 15 | **91** |
| rulite-bench | 26 | 9 | 20 | 15 | 11 | **81** |
| rulite-engine | 10 | 20 | 20 | 9 | 15 | **74** |
| rul-sqlite-wasm *(standalone, for reference)* | 30\* | 17 | 20\* | 11 | 0 | **78** |

\* wasm's independence/direction points are *vacuous* — it scores them
by sharing nothing with the workspace, which is exactly its problem
(see smell S1). Read its 78 with that footnote, not as a pass.

**Workspace linkage score: 83.7** — defined as the LOC-weighted mean
of the seven workspace module scores (86.7) minus 3 per workspace-level
ARCADE smell (§4: one, S1) minus 10 per layering violation (zero).
Unweighted mean of module scores: 90.1.

Reading the two low scores honestly:

- **engine (74)** is the rubric taxing a facade for its job: Ce = 5 and
  a re-export-heavy API are what a composition layer *is*. The score
  flags it as the module to watch (any logic that lands here instead
  of its owning crate degrades it fast), not as a defect to fix by
  merging crates.
- **bench (81)** is one big driver file: 796 LOC of which the shared
  library surface is 2 pub items. It is a benchmark driver, not a god
  module — but see smell S2.

## 4. ARCADE-style counts

| Category | Count | Detail |
|---|---:|---|
| Errors | **0** | `cargo build --release` clean (no errors, no warnings); 21/21 unit tests pass; harness exact-equality gates 9/9 in 3 consecutive runs (§6) |
| Dependency cycles | **0** | DFS over the `cargo metadata` graph; cargo itself also rejects normal-dependency cycles at resolve time |
| Unresolved / broken refs | **0** | Workspace resolves and builds from a clean checkout layout; no path dep points outside the repo except the pinned `rul` git rev |
| Architecture violations | **0** | Layering rules verified mechanically (grep over all Cargo.tomls + the metadata graph): (1) `rul` is a dependency of rul-adapter only; (2) `rusqlite` is a dependency of bench only; (3) nothing depends on bench (Ca = 0); (4) every internal edge points downward in the map; (5) no SDP violations |
| Exceptions (documented, not violations) | **2** | (a) rul-sqlite-wasm depends on `rul` directly — vendored *patched* rul in its own workspace, because pristine rul does not compile for wasm32-unknown-unknown (see docs/parallel_and_wasm_2026-12-09.md); the "only rul-adapter" rule is stated for the native workspace. (b) The realised map has *fewer* edges than the suggested map in two places (kernels → nothing; rul-adapter → frames only) |
| Architecture smells | **2** | **S1 (main): cross-workspace duplication** — wasm/src/lib.rs (354 LOC) re-implements the frame→program builders, a generalised PK index, and group-by instead of consuming rulite-frames / rulite-kernels / rulite-index / rulite-rul; two implementations of the same translation must be kept in sync by hand. **S2 (minor): bench size outlier** — 796 LOC vs a 260-LOC workspace mean, concentrated in one ~430-line `main()` driver |
| Unmapped files | **0** | All 11 project `.rs` files belong to a module: 9 in the workspace, wasm/src/lib.rs → rul-sqlite-wasm, wasm-spike/src/lib.rs → the spike module. Vendored/generated trees (`upstream-rul/`, `wasm-spike/rul-patched/`, `wasm/vendor/`) are copies of upstream rul, gitignored, excluded from the workspace by design |
| Secrets | **0** | grep scan of `crates/**/*.rs` for password/secret/api-key/bearer/token patterns: no hits |

## 5. Before / after vs the monolith baseline

Baseline = commit `796e8d4` (the tree this refactor started from),
measured with the same methods:

| | Before (monolith) | After (workspace) |
|---|---|---|
| Modules | **1** package (`rul-sqlite`), 2 bin targets | 7 workspace crates + 1 standalone wasm crate |
| LOC | 1,349 (787 + 562) | 1,819 workspace + 354 wasm |
| Library API surface | **0 pub items** — a binary crate; nothing could depend on it | 64 pub items across 6 library crates |
| Unit tests | **0** | 21 (every crate ≥ 2; every engine crate ≥ 3) |
| Internal dependency edges | **unmeasurable** — all coupling inside one crate | 8, acyclic, direction-checked |
| `rul` and `rusqlite` placement | **same crate** — the engine code and the SQLite harness shared one dependency list | `rul` only in rul-adapter; `rusqlite` only in bench |
| Duplicated machinery | parallel_bench carried its own copies of SplitMix64, dataset gen, Query, program builder, PK index, group-by (~250 LOC) | zero copies in the native tree; the one remaining duplication is the wasm boundary (S1) |
| Cycles / violations / smells | **not measurable at module granularity** — with one module there is no structure to violate; that absence of measurability is itself the baseline finding | cycles 0, violations 0, smells 2 (1 main, 1 minor) |

LOC grew (1,349 → 1,819) — the honest accounting: ~294 LOC is the
frame codec + tests in frames (the codec existed before only as a
doc comment), ~200 LOC is the 21 unit tests, the rest is crate
boilerplate and doc comments that moved with the code. No production
logic was added.

A monolith "score" under the §3 rubric is deliberately **not**
computed: the rubric measures inter-module properties, and with one
module they are vacuous (independence would score 30/30 *because*
there is nothing to depend on). The structural numbers above are the
honest comparison.

## 6. Behaviour & performance gates (this session)

- **Correctness:** `cargo test --release` — 21/21 pass. Full harness —
  **9/9 exact-equality gates PASS** (Q1, Q2, Q2c, Q3, Q3-v2, Q4, Q4-v2,
  Q5, Q5-v3) in each of 3 consecutive runs, against the same SQLite
  reference as before. parallel_bench Part A also ran to completion
  (exit 0; all its internal exact-equality assertions hold).
- **Perf gate (roadmap rule: frame-path regression > 3% blocks):**
  harness medians, same VM, `RUSTFLAGS="-C target-cpu=native"`,
  baseline = 2 runs at `796e8d4` immediately before the refactor,
  after = 3 runs of the workspace build:
  - Q1 rul Tier-2 single-core: **400 µs → 386 µs** (median of run
    medians 403/396 → 409/383/386) — no regression (within noise, nominally −3.5%)
  - Q5 v3 glue group-by: **1.69 ms → 1.61 ms** (1.739/1.632 → 1.606/1.630/1.612) — no regression
  - Q4 mixed-key diagnostic: 352 ns/lookup (v3 doc) vs 329–354 ns across the post-refactor runs — unchanged
- One methodology footnote: the shared `median_time` now warms up 3×
  for both binaries (parallel_bench's private copy warmed up 2×).
  Warmup count only; measurement semantics unchanged.

## 7. Recommendations

1. **Close smell S1 incrementally:** rulite-frames and rulite-kernels
   are dependency-free and wasm-clean today — the wasm crate can
   depend on both with no patch work. rulite-index next (pure
   columns). rulite-rul last: it needs a wasm configuration of the
   adapter (the vendored patch made a *de facto* wasm variant of rul;
   a `rul` cargo feature for the Tier-0 fallbacks would let one
   adapter serve both targets). Until then, any change to program
   builders must be mirrored in wasm/src/lib.rs by hand — treat
   builder changes as two-crate changes in review.
2. **Keep the layering rules as-is; add one:** "engine may not grow
   logic — a function lands in the smallest crate that can own it;
   bench may not grow engine logic at all." The current rules were
   sufficient to produce a 0-violation split; no rule change is
   recommended beyond this addition.
3. **Do not chase engine's 74 or bench's 81** by restructuring — both
   are explained by role (facade tax, driver size). Re-score after the
   next feature lands instead; a falling engine score over time is the
   signal that logic is leaking into the facade.
