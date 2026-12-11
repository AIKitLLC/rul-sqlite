# Group-by downstream prototype (#108 P2c) — what was built, what is still blocked

Companion to upstream RFC [rul-lang/rul Discussion #78](https://github.com/rul-lang/rul/discussions/78)
(segmented reduction over sorted keys as the semantic core). This document
records the downstream prototype built on the CURRENT pinned rul rev, the
measured result, and — precisely — what remains impossible until upstream
answers the RFC.

## What exists in rul today (verified at the pinned rev)

`rul::cas` ships a builtin intrinsic catalog. Relevant entries:

| intrinsic | signature | semantics |
|---|---|---|
| `std::group_by_bucket_sum_i64` | `(keys: i64x8, vals: i64x8, buckets: u32) -> i64x8` | one pass; bucket = `key.rem_euclid(bucket_count)`; `bucket_count` clamped to ≤ 65,536 |
| `std::sort_i64_asc` | `(col: i64x8) -> i64x8` | ascending sort |
| `std::hash_join_sum_i64` | `(keys_l, vals_l, keys_r) -> i64x1` | equi-join sum |

`exec_group_by_bucket_sum_i64` is an exact per-key group sum **iff** every key
satisfies `0 <= key < bucket_count` (the modulo mapping is then the identity).
Codegraph's grouping keys are dense by construction — node ids, module ids,
edge kinds, and packed pairs of them — so the precondition is checkable, and
the prototype checks it per family before every use.

## What was built

- `rulite_rul::group_by_bucket_sum_i64` (crates/rul-adapter): the single
  documented re-export of the CAS exec function, with the exactness contract
  in its doc comment.
- `RulHost::grouped_count` (crates/codegraph/src/rul_host.rs): precondition
  check (buckets in 1..=65,536, all keys in range) + diagnostics accounting
  in the same counters as program runs (1 run, `keys.len()` row-visits).
- `build_report_rul_grouped`: the ARCADE report with every count family as
  ONE grouped pass — edges-by-kind (1), fan totals (2), fan per-kind via
  packed keys `node*K + kind` (2), coupling totals via `smod*M + dmod` (1),
  coupling per-kind via `pair*K + kind` (1), module node counts (1) =
  **8 passes, 7·E + V row-visits total**.
- `build_report_rul_fast`: grouped first, automatic fallback to the
  per-group program path (`build_report_rul`) on any precondition failure.
  A report is never mixed from two paths. `report_json_rul` (and therefore
  the MCP `rulite.arcade_report` tool) uses the fast path; the report's
  `complexity`/`provenance` blocks state both paths honestly.

## Gate + measurement

- Gate test `grouped_report_exact_and_cheap`: grouped report ==
  per-group report == Rust oracle report (full struct equality), runs ≤ 8,
  row-visits == 7·E + V exactly.
- Dogfood measurement (rul-sqlite tree, 925 nodes / 3,059 edges, release,
  median of 3 / 15, `examples/grouped_bench.rs`):
  per-group programs **295.31 ms, 9,767 runs, 29,849,511 row-visits** →
  grouped **1.63 ms, 8 runs, 22,338 row-visits** (~181× wall-clock,
  ~1,336× fewer row-visits). The #108 scorecard line "Rul metrics ≤ 5 ms
  post-group-by" is met at this scale (projection, now measured).

## What is still blocked (the exact blockers)

1. **No program can invoke the intrinsic.** At the pinned rev there is no
   opcode, no `.rls` assembler syntax, and no executor dispatch for CAS
   intrinsics; the only consumers of the catalog are host Rust code and
   upstream's own MCP catalog listing. A `.rl` program therefore still
   cannot express group-by — RFC #78 Q1 (output model / invocation) is the
   unblock. Until then the grouped path is a **host-side stdlib call**, not
   a verified program; the ADR and the report provenance say so.
2. **The FFI route is barred by our own gate.** Declaring the intrinsic
   through a program's FFI import table would trip `check_cap_none`
   (non-empty `ffi_meta` is rejected). Relaxing CAP_NONE for CAS-verified
   intrinsics is a security-contract decision for upstream + the owner,
   not a downstream change.
3. **Scale ceiling.** Exactness needs ≤ 65,536 groups per family: fan
   per-kind packs `node*4 + kind`, so graphs past 16,384 nodes fall back
   to per-group programs for that family (whole report falls back —
   correctness first). Lifting this needs the RFC's segmented reduction
   (sorted keys, arbitrary group count) or a wider intrinsic.
4. **BFS expand is untouched.** Its groupings depend on the frontier at
   each hop, not on static columns; it stays O(H·F·V·E) per-group programs
   until a traversal/reachability primitive exists (gap G2).

## The day upstream answers RFC #78

Swap `grouped_count`'s host call for the RFC's program-level segmented
reduction behind the same `build_report_rul_fast` seam; the gate test and
the report bytes must not change. The fallback then becomes the grouped
intrinsic itself for the dense small case.
