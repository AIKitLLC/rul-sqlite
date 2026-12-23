# `rul::cas` (`f42c7730`) vs `rulite-kernels` — Parity & A/B Benchmark

- **Date:** 2026-12-22
- **Branch:** `bench/rul-cas-parity-and-ab` (base: `chore/align-rul-f42c7730` / PR `#387`)
- **Pinned `rul`:** `AIKitLLC/rul@f42c773031bc4262c22e63131686c204289f114d` (identical to `rul-lang/rul@f42c7730`)
- **Harness:** `crates/rul-adapter/examples/rul_cas_ab.rs` (interleaved AB/BA, 15 iterations, `black_box`)
- **Parity tests:** `crates/rul-adapter/tests/cas_parity.rs` (`5/5` passed)
- **Command:** `cargo run --locked --release -p rulite-rul --example rul_cas_ab -- --iters 15`

## Machine Spec

- **OS / Arch:** `Darwin 27.2.0 arm64`
- **CPU:** `Apple M1 Max`
- **RAM:** `34359738368` bytes (32 GiB)
- **Compiler:** `rustc 1.100.1 (20ddd0171 2026-11-25)`

## Results (µs, lower is better)

| Workload | `rul::cas` cold | `rul::cas` median (min–max) | Baseline cold | Baseline median (min–max) | Speedup (`base / cas`) | Parity |
|---|---:|---:|---:|---:|---:|---|
| `hash_join_pairs` balanced (`L=20k, R=20k, dom=10k`) | 586.3 | 586.0 (556.5–835.7) | 925.1 | 869.5 (833.3–987.7) | **1.48×** | PASS (exact pairs) |
| `hash_join_pairs` right-small (`L=50k, R=1k, dom=2k`) | 828.4 | 757.7 (731.5–955.2) | 686.9 | 599.8 (567.2–1970.7) | **0.79×** | PASS (exact pairs) |
| `hash_join_pairs` left-small (`L=1k, R=50k, dom=2k`) | 449.1 | 449.1 (388.6–561.2) | 648.1 | 612.8 (567.9–955.9) | **1.36×** | PASS (exact pairs) |
| `set_membership+agg` (100k, `\|S\|=64`, cold build) | 1659.6 | 1491.1 (1438.9–1659.6) | 1066.9 | 1066.9 (921.0–1353.7) | **0.72×** | PASS (bit-exact) |
| `set_membership+agg` (100k, `\|S\|=64`, prebuilt `HashSet`) | 1502.2 | 1499.8 (1438.0–1728.5) | 1152.4 | 1135.3 (1098.3–1234.8) | **0.76×** | PASS (bit-exact) |
| `count_distinct` (100k sorted, 4k distinct) | 66.3 | 66.2 (63.3–67.9) | 1218.5 | 1120.6 (1019.6–1218.5) | **16.91×** | PASS (exact) |
| `group_by` 16 groups (100k sorted vs `group_by_single_pass` `u8`) | 183.6 | 165.7 (159.9–183.6) | 441.4 | 367.3 (350.0–605.2) | **2.22×** | PASS (bit-exact) |
| `group_by` 1024 groups (100k sorted vs `group_by_codes`) | 174.0 | 169.0 (167.5–437.7) | 1370.0 | 1252.2 (1002.0–2391.3) | **7.41×** | PASS (bit-exact) |
| `hash_join_sum_i64` shifted `<<20` (`50k × 50k` vs `std::HashMap`) | 634.3 | 637.5 (566.3–899.1) | 3297.9 | 2982.0 (2588.6–4885.2) | **4.68×** | PASS (exact `i64`) |

> Note on `set_membership+agg`: building a 64-element `HashSet<u32>` takes ~1–2 µs, so the difference between the cold-build (`1066.9 µs`) and prebuilt (`1135.3 µs`) baseline medians is within run-to-run jitter (~6%). In both cases, fused `rulite_kernels::filter_agg_in` beats the two-pass `rul::cas::exec_set_membership_f64` + aggregate loop because it never writes an intermediate `Vec<i64>` index buffer.

## Adoption Recommendation (No Unverified Wiring)

This PR **does not replace** any default path in `rulite-kernels` or `rulite-engine`. Based on the measurements:

1. **Strong candidates (only behind a sortedness precondition / zone-map check):**
   - `exec_count_distinct_sorted_f64`: **16.91×** faster and `O(1)` extra space on pre-sorted columns (fail-closed `-1` on unsorted, `-3` on `NaN`). Unsorted columns must stay on `rulite_kernels::count_distinct`.
   - `exec_group_by_segmented_f64`: **2.22×** (16 groups, also returns `min`/`max`) and **7.41×** (1024 groups) faster on pre-sorted keys with `O(1)` extra space (fail-closed `-1`/`-2`/`-3`). Unsorted columns must stay on `group_by_single_pass` / `group_by_codes`.
   - `exec_hash_join_sum_i64`: **4.68×** faster than `std::collections::HashMap` (SipHash) on shifted `<<20` keys; SplitMix64 (`rul#113`) prevents power-of-two bucket collapse. Useful for fused `i64` join-sum queries when no row pairs need to be materialized.
2. **Mixed — do NOT blindly replace `rulite_kernels::hash_join_pairs`:**
   - `exec_hash_join_pairs_f64` wins on balanced (`1.48×`) and left-small (`1.36×`), **but loses on right-small (`0.79×`)**, writes `2×` wider `i64` output buffers, and requires a caller-sized buffer (returns `HASH_JOIN_ERR_OVERFLOW = -2` on overflow).
3. **Keep `rulite-kernels`:**
   - `exec_set_membership_f64` + separate aggregation loses (**0.72×–0.76×**) to fused `rulite_kernels::filter_agg_in`. Only worth considering when a caller explicitly needs a materialized row-index list with canonical `NaN`/`-0.0` semantics.

## Scope & Unverified / Skipped Checks

- **SQLite / DuckDB NOT compared here:** Per `./xtask check-dag`, `rusqlite` is confined to `rulite-bench` and `rul` is confined to `rulite-rul`. This harness strictly compares `rul::cas` against `rulite-kernels` (and `std::collections::HashMap` for `exec_hash_join_sum_i64`).
- **Pre-existing base PR blocker:** Base PR `#387` (`chore/align-rul-f42c7730`) has a failing `Same-host frame delta` CI gate (`Q1 +8.75%`, `Q2 +8.55%`) traced to upstream `rul-lang/rul#115`. Do not merge this stack until upstream addresses it or the repo owner accepts the delta.
- **No `unsafe`, no Lean 4/Mathlib** added anywhere in this PR.
