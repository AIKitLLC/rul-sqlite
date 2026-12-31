# Leaf Crate Benchmark — `rulite-stats` (`#487`)

Date: `2026-12-30`  
Base commit: `3e0ae84`  
Branch: `feat/w2-leaf-stats`  
Algorithm reference: `alienlang/alien@80169ab2` (Sterbenz-shift exact streaming central moments)

## Scope & Hygiene

Created pure-Rust, zero-external-dependency, `#![forbid(unsafe_code)]`, WASM-safe leaf crate `crates/stats` (`rulite-stats`):

- `crates/stats/Cargo.toml`: `0` external dependencies, `version/edition/license/repository/homepage/rust-version.workspace = true`.
- `crates/stats/LICENSE-MIT` (SHA-256 `fcd5b6264c26700642b5354fd308ac664aee60c76cc352aba036d6ab69c82ed9`) and `crates/stats/LICENSE-APACHE` (SHA-256 `d600d4eb2f2ddb775d493f7ad45f293a1939d6ebeb7ae74a4843b61a5aeff980`): byte-identical copies of root licenses.
- `crates/stats/src/lib.rs`: `#![forbid(unsafe_code)]`, `StatsError`, crate-root re-exports (`Moments`, `STERBENZ_FRAC`, `shift_origin`, `shift_origin_f32`).
- `crates/stats/src/moments.rs`:
  - `Moments { count, mean, m2, m3, m4 }` (40 B, `Copy`) with `empty`, `is_empty`, `validate`, `from_f64`, `from_f64_shifted`, `from_f64_validity` (`Option<&[u64]>` LSB-first bitmap), `from_f64_mask` (`Option<&[u8]>` byte mask: `0` = NULL, non-zero = valid), `from_f32`, `from_f32_shifted`, `from_f32_validity`, `from_f32_mask`, `add_batch*`, `merge` (Chan/Golub/LeVeque & Pébay parallel combine), `variance`, `sample_variance`, `variance_with_ddof`, `stddev`, `sample_stddev`, `skewness`, and `excess_kurtosis`.
  - `shift_origin` / `shift_origin_f32`: selects `x0` iff `len > 1`, `x0` is finite and non-zero, and every lane lies inside `(1 ± 2^-8) * x0` (finite-clamped near `±f64::MAX` so `NaN` and `±inf` are always rejected by `x >= lo && x <= hi`). Uses an O(1) quick-exit on element `1` and `as_chunks::<32>()` branch-light inner scan for auto-vectorization on in-band inputs.
  - Single Welford/Pébay loop body (`step_pebay`) taking `base` (`0.0` = unshifted, preserving exact `-0.0` mean bit patterns on unshifted singleton `[-0.0]`).
  - Fail-closed semantics for empty, all-NULL, `NaN`, `±inf`, moment overflow, negative forged accumulators, invalid `ddof >= count`, insufficient samples (`skewness < 3`, `excess_kurtosis < 4`), `ZeroVariance`, `CountOverflow`, short bitmaps, and mismatched masks.
  - Honest merge note: within a slice scan, `mu` stays shifted until finalization so `M2/M3/M4` are exact; merging separate already-materialized 40 B `Moments` chunks around `1e16` loses sub-ULP bits of `mean` because `ULP(1e16) = 2.0`.
- `crates/stats/tests/parity_100k.rs`: `#![forbid(unsafe_code)]`, 100,000-case randomized fuzz suite across 5 families (zero-centered, positive `1e9..1e16`, negative `-1e16..-1e9`, near-boundary/late-OOB/cancelling, widened `f32`) plus `10,000` bitmap/byte-mask parity checks (with `NaN`/`+inf` garbage in NULL slots) and `9,577` Chan/Pébay merge associativity + `add_batch` checks against a pure-Rust 106-bit double-double (`DD`) exact reference.
- `crates/stats/examples/stats_bench.rs`: BEFORE (naive unshifted Welford/Pébay) vs AFTER (Sterbenz-shift `rulite-stats`) benchmark; `CountingAlloc` `#[global_allocator]` is confined strictly to this example (`0` `unsafe` in `src/` and `tests/`).
- `xtask`: added `stats` to `LAYERS[0]` (`python3 ./xtask check-dag` passes: 17 crates, 67 edges).
- `Cargo.lock`: `+4 / -0` lines (`rulite-stats 0.6.0` with zero dependencies).
- Untouched outside ownership: root `Cargo.toml`, `scripts/publish_crates.py`, `docs/vitals_lock.json`, and all other crates.

## Host & Contention Disclosure

- Machine: Apple M1 Max (`10` cores, `32 GiB` RAM, `aarch64-apple-darwin`)
- Compiler: `rustc 1.101.0 (4fe83d837 2026-12-22)`, `cargo 1.101.0 (6b5fa4792 2026-12-16)`
- Profile: `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`), `RUSTFLAGS="-C target-cpu=native"`
- **Host load average (concurrent swarm contention):** start `{ 93.88 105.28 112.12 }`, end `{ 169.88 150.35 131.72 }`

Because of OS preemption under load `94–170` (`~30,536–32,871` involuntary context switches per full-matrix subprocess), individual wall-clock medians show spikes (e.g., `null_4th n=64` med `26.03x` while `min` is `1.27x`). Hardware counters (`instructions_retired`, `cycles_elapsed`) and `min` times are reported alongside `med / min / p95 / max` (`med` = median of 5 subprocess medians; `min` = global min; `p95`/`max` = worst subprocess p95/max). **Quiet-host rerun recommended** before locking strict wall-clock regressions.

## Headline Accuracy Gate (`parity_100k` & `2,000`-lane Alien `80169ab2` Case)

On the canonical 2,000-lane `1e16`-offset sample `x[i] = 1e16 + 2 * ((i * 7919 + 123) % 500)`:
- Unshifted exact: `M2 = 166,666,000.000000`, `skew = 1.08e-17`
- Naive unshifted Welford @ `1e16`: `M2 = 166,546,129.263379` (**`M2` abs error `119,870.74`**), `skew = -1.483e-03`
- `rulite-stats` Sterbenz-shift: matches both unshifted `y` and 106-bit `DD` oracle (`M2` err `<= 1e-6`, `M3` err `<= 1e-6`, `M4` err `<= 1.0`, `skew` err `<= 1e-12`, `excess_kurtosis` err `<= 1e-12`)

`parity_100k_randomized_fuzz_and_merge_associativity` (100,000 cases, `10,000` masked, `9,577` merge associativity):
- `max_m2_rel = 7.475e-16`
- `max_m3_norm = 3.263e-16`
- `max_m4_rel = 9.411e-16`
- `max_merge_m2_rel = 4.167e-13`

Key edge gates verified in `parity_100k`:
- Negative `1e16` offset (`[-1e16, -1.0000000000000002e16, -1.0000000000000004e16, -1.0000000000000006e16]` -> `M2 = 20.0`, `|skew| <= 1e-12`) and 2,000-lane `-1e16` offset.
- `[1e16, -1e16, 1, 1, 1, 1]` cancellation (`mean` within `1e-14` of `4/6`, `M2` rel err `<= 1e-14`).
- Late out-of-band rejection `[1e16, 1e16, -2e16, 1, 1, 1, 1]` (`shift_origin == 0.0`, `mean` within `1e-14` of `4/7`).
- Exact `-0.0` mean preservation on `[-0.0]` across slice, bitmap, byte mask, widened `f32`, and merge with `Moments::empty()`.
- Subnormals (`[5e-324 * 2000..2006]`), `f64::MAX` clamping (rejects `+inf`), `[1e150, -1e150, 3, 4, 5]` / `[-1e308, 0, 1e308]` overflow fail-closed, `NaN`/`±inf`/empty/singleton/zero-variance/`CountOverflow` fail-closed.

## Interleaved AB/BA Comparison (`5` pairs = `10` fresh subprocesses)

Schedule: `N, S, S, N, N, S, S, N, N, S` (`reps=5` per subprocess; `N` = naive Welford, `S` = `rulite-stats` Sterbenz-shift).  
Note on `f32`: at `1.0e6_f32 + 0..499`, `f64` widening already leaves 29 spare mantissa bits so naive `f64` Welford stays accurate (`~1e-14..9.59e-13`), while Sterbenz-shift tightens `skew_err` further (`4.20e-14 -> 2.78e-17` at `n=15`, `9.52e-16 -> 5.19e-20` at `n=1M`). At `1e16_f32`, `f32`'s own ULP is `~1.07e9`.

| Workload | `n` | BEFORE `naive` med / min / p95 / max (ns) | AFTER `sterbenz` med / min / p95 / max (ns) | S/N ratio | `M2` rel err (N → S) | `skew` err (N → S) | Allocs / B |
|---|---:|---:|---:|---:|---:|---:|---:|
| `random` | `0` | 1.68 / 1.66 / 26.57 / 26.57 | 2.02 / 1.98 / 51.97 / 51.97 | 1.20x (`min` 1.19x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `random` | `1` | 2.79 / 2.74 / 80.98 / 80.98 | 3.38 / 3.34 / 21.65 / 21.65 | 1.21x (`min` 1.22x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `random` | `15` | 102.94 / 56.14 / 275.23 / 275.23 | 92.96 / 60.52 / 220.75 / 220.75 | 0.90x (`min` 1.08x) | 0.00e+00 → 0.00e+00 | 1.11e-16 → 1.11e-16 | `0` / `0 B` |
| `random` | `16` | 135.79 / 61.95 / 4424.67 / 4424.67 | 70.83 / 66.44 / 376.74 / 376.74 | 0.52x (`min` 1.07x) | 1.45e-16 → 1.45e-16 | 2.50e-16 → 2.50e-16 | `0` / `0 B` |
| `random` | `64` | 479.94 / 333.21 / 50613.08 / 50613.08 | 423.67 / 339.29 / 40918.50 / 40918.50 | 0.88x (`min` 1.02x) | 1.13e-16 → 1.13e-16 | 2.15e-16 → 2.15e-16 | `0` / `0 B` |
| `random` | `1,024` | 39636.42 / 5774.25 / 219954.38 / 219954.38 | 23095.65 / 8173.71 / 252483.88 / 252483.88 | 0.58x (`min` 1.42x) | 1.88e-15 → 1.88e-15 | 2.50e-16 → 2.50e-16 | `0` / `0 B` |
| `random` | `65,536` | 4207394.17 / 2311405.42 / 8858419.58 / 8858419.58 | 2272873.96 / 542500.20 / 10108011.04 / 10108011.04 | 0.54x (`min` 0.23x) | 2.72e-16 → 2.72e-16 | 1.31e-16 → 1.31e-16 | `0` / `0 B` |
| `random` | `1,000,000` | 67025208.33 / 26218805.58 / 154554357.58 / 154554357.58 | 50971472.25 / 11044930.58 / 166488201.33 / 166488201.33 | 0.76x (`min` 0.42x) | 5.07e-14 → 5.07e-14 | 6.46e-17 → 6.46e-17 | `0` / `0 B` |
| `offset_1e16` | `0` | 1.66 / 1.65 / 39.50 / 39.50 | 2.03 / 1.99 / 524.42 / 524.42 | 1.22x (`min` 1.21x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `offset_1e16` | `1` | 2.88 / 2.74 / 12.82 / 12.82 | 3.46 / 3.32 / 1979.64 / 1979.64 | 1.20x (`min` 1.21x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `offset_1e16` | `15` | 308.10 / 56.32 / 5916.46 / 5916.46 | 839.12 / 79.51 / 3392.26 / 3392.26 | 2.72x (`min` 1.41x) | 1.99e-03 → 0.00e+00 | 1.28e-03 → 2.78e-17 | `0` / `0 B` |
| `offset_1e16` | `16` | 389.53 / 62.11 / 8249.32 / 8249.32 | 300.01 / 82.94 / 5612.79 / 5612.79 | 0.77x (`min` 1.34x) | 1.87e-03 → 0.00e+00 | 1.18e-03 → 4.95e-17 | `0` / `0 B` |
| `offset_1e16` | `64` | 336.40 / 334.02 / 27853.12 / 27853.12 | 1452.73 / 374.52 / 68908.08 / 68908.08 | 4.32x (`min` 1.12x) | 9.60e-04 → 5.13e-16 | 9.60e-05 → 6.94e-18 | `0` / `0 B` |
| `offset_1e16` | `1,024` | 81217.98 / 21418.75 / 231936.79 / 231936.79 | 33471.73 / 9936.52 / 253166.27 / 253166.27 | 0.41x (`min` 0.46x) | 7.67e-04 → 1.05e-15 | 1.72e-03 → 9.00e-18 | `0` / `0 B` |
| `offset_1e16` | `65,536` | 4344899.38 / 1247673.75 / 12062702.71 / 12062702.71 | 3717970.83 / 1512116.67 / 11658682.91 / 11658682.91 | 0.86x (`min` 1.21x) | 6.35e-05 → 9.73e-13 | 1.43e-04 → 3.34e-17 | `0` / `0 B` |
| `offset_1e16` | `1,000,000` | 49494520.83 / 11024437.50 / 133784260.42 / 133784260.42 | 77227104.17 / 16621486.08 / 180140704.92 / 180140704.92 | 1.56x (`min` 1.51x) | 4.32e-06 → 5.11e-14 | 1.43e-05 → 5.19e-20 | `0` / `0 B` |
| `neg_offset_1e16` | `0` | 1.66 / 1.65 / 21.30 / 21.30 | 2.04 / 2.00 / 808.40 / 808.40 | 1.23x (`min` 1.21x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `neg_offset_1e16` | `1` | 2.81 / 2.73 / 21.34 / 21.34 | 3.43 / 3.37 / 31.33 / 31.33 | 1.22x (`min` 1.23x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `neg_offset_1e16` | `15` | 63.06 / 56.43 / 189.25 / 189.25 | 146.38 / 76.17 / 5394.17 / 5394.17 | 2.32x (`min` 1.35x) | 1.99e-03 → 0.00e+00 | 1.28e-03 → 2.78e-17 | `0` / `0 B` |
| `neg_offset_1e16` | `16` | 132.51 / 62.16 / 3305.94 / 3305.94 | 234.59 / 85.78 / 10559.04 / 10559.04 | 1.77x (`min` 1.38x) | 1.87e-03 → 0.00e+00 | 1.18e-03 → 4.95e-17 | `0` / `0 B` |
| `neg_offset_1e16` | `64` | 338.62 / 335.12 / 62638.23 / 62638.23 | 506.65 / 374.75 / 33526.83 / 33526.83 | 1.50x (`min` 1.12x) | 9.60e-04 → 5.13e-16 | 9.60e-05 → 6.94e-18 | `0` / `0 B` |
| `neg_offset_1e16` | `1,024` | 49917.90 / 10383.31 / 161408.19 / 161408.19 | 13714.42 / 10067.31 / 218284.69 / 218284.69 | 0.27x (`min` 0.97x) | 7.67e-04 → 1.05e-15 | 1.72e-03 → 9.00e-18 | `0` / `0 B` |
| `neg_offset_1e16` | `65,536` | 2989698.96 / 614086.88 / 9093598.75 / 9093598.75 | 3777862.08 / 908215.00 / 11721710.62 / 11721710.62 | 1.26x (`min` 1.48x) | 6.35e-05 → 9.73e-13 | 1.43e-04 → 3.34e-17 | `0` / `0 B` |
| `neg_offset_1e16` | `1,000,000` | 57351843.75 / 30172895.83 / 133830024.33 / 133830024.33 | 71878076.42 / 14006527.75 / 154119885.42 / 154119885.42 | 1.25x (`min` 0.46x) | 4.32e-06 → 5.11e-14 | 1.43e-05 → 5.19e-20 | `0` / `0 B` |
| `null_4th` | `0` | 2.87 / 2.83 / 34.91 / 34.91 | 3.78 / 3.67 / 215.82 / 215.82 | 1.32x (`min` 1.30x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `null_4th` | `1` | 4.71 / 4.65 / 144.63 / 144.63 | 8.70 / 6.71 / 112.14 / 112.14 | 1.85x (`min` 1.44x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `null_4th` | `15` | 108.95 / 41.03 / 3184.46 / 3184.46 | 200.11 / 58.36 / 8202.67 / 8202.67 | 1.84x (`min` 1.42x) | 1.22e-03 → 0.00e+00 | 2.62e-03 → 2.78e-16 | `0` / `0 B` |
| `null_4th` | `16` | 44.46 / 41.27 / 1246.83 / 1246.83 | 137.55 / 58.02 / 8319.70 / 8319.70 | 3.09x (`min` 1.41x) | 1.22e-03 → 0.00e+00 | 2.62e-03 → 2.78e-16 | `0` / `0 B` |
| `null_4th` | `64` | 258.21 / 243.44 / 29859.77 / 29859.77 | 6721.15 / 310.25 / 53564.19 / 53564.19 | 26.03x (`min` 1.27x) | 7.91e-04 → 3.47e-16 | 1.03e-03 → 5.55e-17 | `0` / `0 B` |
| `null_4th` | `1,024` | 10672.35 / 5810.02 / 88127.79 / 88127.79 | 61921.67 / 8489.00 / 201127.98 / 201127.98 | 5.80x (`min` 1.46x) | 6.63e-04 → 3.14e-15 | 9.03e-04 → 2.27e-16 | `0` / `0 B` |
| `null_4th` | `65,536` | 4375221.25 / 919172.92 / 7449482.50 / 7449482.50 | 4235094.38 / 1007548.75 / 8291948.75 / 8291948.75 | 0.97x (`min` 1.10x) | 9.50e-05 → 1.36e-12 | 9.81e-05 → 7.47e-17 | `0` / `0 B` |
| `null_4th` | `1,000,000` | 43223871.58 / 12520687.50 / 109141104.17 / 109141104.17 | 62132243.08 / 15463392.42 / 137933923.58 / 137933923.58 | 1.44x (`min` 1.24x) | 9.86e-06 → 3.32e-14 | 1.01e-05 → 2.29e-20 | `0` / `0 B` |
| `f32` | `0` | 2.35 / 2.32 / 89.25 / 89.25 | 2.05 / 1.98 / 118.12 / 118.12 | 0.87x (`min` 0.85x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `f32` | `1` | 4.04 / 3.07 / 41.20 / 41.20 | 3.77 / 3.63 / 33.78 / 33.78 | 0.93x (`min` 1.18x) | 0.00e+00 → 0.00e+00 | 0.00e+00 → 0.00e+00 | `0` / `0 B` |
| `f32` | `15` | 102.51 / 58.55 / 3229.32 / 3229.32 | 229.70 / 77.30 / 6071.99 / 6071.99 | 2.24x (`min` 1.32x) | 1.15e-14 → 0.00e+00 | 4.20e-14 → 2.78e-17 | `0` / `0 B` |
| `f32` | `16` | 103.01 / 64.29 / 10708.33 / 10708.33 | 434.04 / 83.65 / 6756.26 / 6756.26 | 4.21x (`min` 1.30x) | 1.08e-14 → 0.00e+00 | 3.98e-14 → 4.95e-17 | `0` / `0 B` |
| `f32` | `64` | 342.65 / 336.10 / 9005.52 / 9005.52 | 1408.90 / 374.31 / 127849.52 / 127849.52 | 4.11x (`min` 1.11x) | 7.77e-14 → 5.13e-16 | 1.13e-13 → 6.94e-18 | `0` / `0 B` |
| `f32` | `1,024` | 68269.92 / 8427.96 / 333787.10 / 333787.10 | 43277.60 / 10632.31 / 182063.54 / 182063.54 | 0.63x (`min` 1.26x) | 1.68e-14 → 1.05e-15 | 3.52e-14 → 9.00e-18 | `0` / `0 B` |
| `f32` | `65,536` | 4754364.38 / 1312017.92 / 8772180.21 / 8772180.21 | 5108511.67 / 1128349.79 / 11541343.54 / 11541343.54 | 1.07x (`min` 0.86x) | 9.59e-13 → 9.73e-13 | 1.98e-16 → 3.34e-17 | `0` / `0 B` |
| `f32` | `1,000,000` | 52866361.17 / 11792229.17 / 139034680.58 / 139034680.58 | 104008680.58 / 33138937.50 / 167546159.75 / 167546159.75 | 1.97x (`min` 2.81x) | 2.38e-14 → 5.11e-14 | 9.52e-16 → 5.19e-20 | `0` / `0 B` |

## Hardware Counters, Peak RSS & Memory Footprint (`/usr/bin/time -l`)

Full matrix (median of 5 subprocesses per mode, `swaps = 0` on all 10 runs):

| Metric | BEFORE `naive` med (min–max) | AFTER `sterbenz` med (min–max) | Delta (med) |
|---|---:|---:|---:|
| `max_rss_bytes` | 18,022,400 B / 17.19 MiB (17,956,864–18,219,008) | 17,973,248 B / 17.14 MiB (17,924,096–18,006,016) | `-0.27%` |
| `peak_footprint_bytes` | 18,399,640 B / 17.55 MiB (18,383,256–18,432,408) | 18,416,024 B / 17.56 MiB (18,366,872–18,432,408) | `+0.09%` |
| `instructions_retired` | 22,426,843,868 (22,414,576,260–22,475,729,390) | 25,903,107,152 (25,785,839,249–25,940,110,608) | `+15.50%` |
| `cycles_elapsed` | 12,244,837,845 (12,232,383,256–12,330,066,482) | 12,974,950,940 (12,781,694,540–13,061,303,444) | `+5.96%` |
| `involuntary_ctx_sw` | 30,536 (28,947–33,757) | 32,871 (23,807–35,534) | `+7.65%` |

Isolated `1,000,000`-row `offset_1e16` subprocess (`--workload offset_1e16 --size 1000000 --reps 5`, `swaps = 0`):

| Metric | BEFORE `naive` | AFTER `sterbenz` | Delta |
|---|---:|---:|---:|
| `max_rss_bytes` | 17,973,248 B (17.14 MiB) | 17,973,248 B (17.14 MiB) | `+0.00%` |
| `peak_footprint_bytes` | 17,252,736 B (16.45 MiB) | 17,252,736 B (16.45 MiB) | `+0.00%` |
| `instructions_retired` | 1,928,487,375 | 2,162,675,643 | `+12.14%` |
| `cycles_elapsed` | 1,179,130,205 | 1,239,970,876 | `+5.16%` |
| `involuntary_ctx_sw` | 4,280 | 4,244 | `-0.84%` |

Trade-off summary: zero heap allocations (`0 / 0 B`) and identical RSS/footprint (`+0.00%` at 1M rows), with `+5.16%` cycles / `+12.14%` retired instructions on in-band `1M` shifted slices to run the Sterbenz admission pre-scan that eliminates `119,871` `M2` error and `-1.483e-03` false skewness.

## Binary & `.text` / `.const` Size (`size -m`)

Minimal standalone callers compiled with `rustc --edition=2021 -C opt-level=3 -C lto=thin -C codegen-units=1 -C target-cpu=native` (`stats_size_bin` links solely `librulite_stats-*.rlib`, `0` external deps):

| Artifact | File size | `__TEXT` segment | `__TEXT.__text` | `__TEXT.__const` |
|---|---:|---:|---:|---:|
| `librulite_stats-*.rlib` (`release`) | 130,144 B | — | — | — |
| `librulite_stats-*.rmeta` (`wasm32` `debug`) | 36 KiB | — | — | — |
| `naive_size_bin` (inline naive Welford only) | 482,528 B | 294,912 B | 226,664 B | 13,864 B |
| `stats_size_bin` (links only `rulite-stats`) | 482,768 B (**+240 B**) | 294,912 B (**+0 B**) | 228,968 B (**+2,304 B / +1.02%**) | 14,104 B (**+240 B**) |
| `stats_bench` (example with `CountingAlloc` + both modes) | 486,224 B | 327,680 B | 255,944 B | 14,304 B |

## Verification

- `cargo fmt -p rulite-stats -- --check`: **PASS**
- `cargo test -p rulite-stats --release -- --nocapture`: **6 passed, 0 failed, 0 ignored** (`lib` 3/3 + `parity_100k` 3/3 incl. 100,000 randomized cases, 10,000 masked, 9,577 merge associativity checks)
- `cargo clippy -p rulite-stats --all-targets -- -D warnings`: **PASS** (0 warnings)
- `cargo check --target wasm32-unknown-unknown -p rulite-stats`: **PASS** (emits benign `'apple-m1' is not a recognized processor for this target (ignoring processor)` notice from `RUSTFLAGS="-C target-cpu=native"`)
- `python3 ./xtask check-dag`: **PASS** (`checked 17 crates and 67 dependencies, rejected three invalid edges`)
- `python3 scripts/check --guards-only`: **PASS** (`boundaries, hygiene, claim-links, vitals-lock`)

## Re-run Commands

```bash
export RUSTFLAGS="-C target-cpu=native"

cargo fmt -p rulite-stats -- --check
cargo test -p rulite-stats --release -- --nocapture
cargo clippy -p rulite-stats --all-targets -- -D warnings
cargo check --target wasm32-unknown-unknown -p rulite-stats
cargo build -p rulite-stats --example stats_bench --release
python3 ./xtask check-dag
python3 scripts/check --guards-only
# Run AB/BA comparisons against target/release/examples/stats_bench --mode {naive,sterbenz} --reps 5
```
