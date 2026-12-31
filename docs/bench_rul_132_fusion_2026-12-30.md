# `rul-lang/rul` Bump `e63c76b5 -> 679fc624` (`#132` Fused `>=`/`<=` & `CmpLt` in `L1TilePlan`)

Measured and verified on **2026-12-30** (`UTC 2026-12-30T08:30–08:47Z`) against `AIKitLLC/rul-sqlite` base `3e0ae84` (issue `#486`).

- **Upstream pin bump:** `rul-lang/rul` `e63c76b5af0c539a3f598c9ca81a812d28ad1fe4` (`v1.3.3`) → **`679fc624e4b487a5e24461e8b01bf0b4336a0923`** (`2026-12-30T03:56:17Z`, `perf(engine): fuse >=/<= comparisons and CmpLt in L1TilePlan (#132)`).
- **No `crates/rul-adapter/src/lib.rs` code changes required:** `emit_cmp` already emits canonical `CmpGt`, `CmpLt`, `MaskOr(CmpGt, CmpEq)`, and `MaskOr(CmpLt, CmpEq)` shapes matched by upstream `match_fast_cmp_mask`.
- **10 commits absorbed (`e63c76b5..679fc624`):** `#131`, `#130`, `#135`, `#137`, `#138`, `#140`, `#143`, `#144`, `#146` (audited in `bench_rul_latest_2026-12-29.md`), plus `#132` (`679fc624`). Upstream `Cargo.toml` package version remains **`1.3.3`**.
- **External `crates.io/rul` blocker (unchanged):** `https://crates.io/api/v1/crates/rul` still reports `max_version = "0.1.0"` (`updated_at = "2026-10-28T09:06:40.484836Z"`). Publishing `rulite-rul` and dependent crates on crates.io remains blocked until upstream publishes a newer crate version.

## Host, Toolchain & Contention Disclosure

- **Hardware / OS:** Apple M1 Max (`arm64`), macOS; `rustc 1.101.0 (4fe83d837 2026-12-22)`, `wasm-bindgen 0.2.130`.
- **Disk free on `/`:** `25–29 GiB` during builds and runs.
- **Host Load Average (heavy concurrent Wave 2 builds):**
  - Initial BEFORE baseline: `115.52 145.18 87.05` (and clean rebuild `258.20 182.55 114.94`)
  - Paired BEFORE (`e63c76b5`) -> AFTER (`679fc624`) run: `91.15 161.75 155.06` -> `90.42 160.43 154.63`
- **How to read results under load `90–162`:** Preemption inflates `p95`/`max` (and occasionally `median`, e.g. BEFORE `pass90` `Le` `2,507.6 µs` vs `696.8 µs` min). Every table pairs wall-clock **`med (min–max, p95)`** with **load-independent metrics**: `instructions retired`, `user` CPU time, `CountingAlloc` (`calls / bytes`), `maximum resident set size`, `peak memory footprint`, `size -m` Mach-O `__TEXT`/`__text`, and within-binary AB/BA ratio against the already-fused `Pred::Gt` control. **Re-run on a quiet host (`load avg < 2`) before locking wall-clock regression gates.**

## Load-Independent Summary (Paired Run, `n = 1,000,000`, `iters = 21`)

Command:

```bash
cargo build --locked --release -p rulite-rul --example rul_132_fusion_bench
/usr/bin/time -l <bin> --iters 21 --n 1000000 --label before-e63c76b5
/usr/bin/time -l <bin> --iters 21 --n 1000000 --label after-679fc624
```

| Metric | BEFORE (`e63c76b5`) | AFTER (`679fc624`) | Delta |
|---|---:|---:|---:|
| `instructions retired` (full run) | `15,113,245,766` | **`4,167,661,475`** | **`3.63×` fewer (`-72.4%`)** |
| `user` CPU time (full run) | `1.27 s` | **`0.37 s`** | **`3.43×` faster** |
| `real` wall time (full run, load `~91`) | `7.01 s` | `2.49 s` | `2.82×` faster |
| `swaps` | `0` | `0` | `0` |
| `maximum resident set size` (`/usr/bin/time -l`) | `11,124,736 B` (`10.61 MiB`) | `10,813,440 B` (`10.31 MiB`) | `-311,296 B` (`-2.80%`) |
| `peak memory footprint` (`/usr/bin/time -l`) | `10,043,824 B` (`9.58 MiB`) | `10,043,824 B` (`9.58 MiB`) | `0 B` |
| Mach-O `__TEXT` segment (`size -m`) | `851,968 B` | `868,352 B` | `+16,384 B` (`+1.92%`) |
| Mach-O `__text` section (`size -m`) | `695,700 B` | `714,964 B` | `+19,264 B` (`+2.77%`) |
| `VH zm` allocs — `Gt` (control) | `2 calls / 48 B` | `2 calls / 48 B` | `0%` |
| `VH zm` allocs — **`Ge` / `Le`** | `7 calls / 64,642 B` | **`2 calls / 64 B`** | **`-99.90%` bytes (`-71.4%` calls)** |
| `VH zm` allocs — **`Lt`** | `7 calls / 46,174 B` | **`2 calls / 48 B`** | **`-99.90%` bytes (`-71.4%` calls)** |
| `Raw zm` allocs — `Ge` / `Le` | `16 calls / 65,655 B` | `7 calls / 685 B` | `-98.96%` bytes |
| `Raw zm` allocs — `Lt` | `16 calls / 46,973 B` | `7 calls / 519 B` | `-98.90%` bytes |
| `verify_ns` on `VerifiedHandle` execute | `0` | `0` | `0` (verify-once preserved) |

Note on `+19,264 B` (`+2.77%`) `__text`: caused by upstream `eval_predicated_slice_op<const OP: u8>` monomorphizing across `Gt`, `Ge`, `Lt`, and `Le`, plus `match_fast_cmp_mask`.

## BEFORE vs AFTER Per-Predicate Timings (`n = 1,000,000`, `iters = 21`, AB/BA, `µs`)

All rows passed exact parity (`0 (bit-exact)` for `zm vs nozm` and `zm vs naive ref` across all 4 distributions).

### `mixed` (977 tiles, `thr = 5000.5`, `0/977` pruned — pure predicate fusion)

| Pred | BEFORE `VH zm` med (min–max, p95) | AFTER `VH zm` med (min–max, p95) | Speedup (med / min) | BEFORE `VH nozm` med (min) | AFTER `VH nozm` med (min) | BEFORE `Raw zm` / `Tree zm` med | AFTER `Raw zm` / `Tree zm` med |
|---|---:|---:|---:|---:|---:|---:|---:|
| `Gt` (ctrl) | 374.8 (139.9–2460.3, p95=1558.7) | 154.8 (140.9–1963.7, p95=324.5) | 2.42× / 0.99× | 294.8 (140.0) | 150.0 (134.6) | 210.8 / 177.3 | 152.0 / 176.6 |
| **`Ge`** | 1147.0 (726.5–9092.4, p95=2744.0) | **150.8 (144.3–710.0, p95=516.8)** | **7.61× / 5.03×** | 729.4 (715.9) | **150.4 (140.3)** | 820.6 / 1481.2 | **150.7 / 163.0** |
| **`Lt`** | 679.5 (615.5–3477.5, p95=2179.8) | **148.6 (143.1–3295.3, p95=892.7)** | **4.57× / 4.30×** | 716.5 (609.7) | **144.9 (139.4)** | 689.7 / 1035.2 | **161.2 / 158.6** |
| **`Le`** | 975.6 (716.3–9733.7, p95=4248.9) | **270.2 (144.5–777.3, p95=557.0)** | **3.61× / 4.96×** | 1822.7 (714.5) | **203.8 (140.9)** | 1134.3 / 895.8 | **163.0 / 160.8** |

### Within-Binary AB/BA Control vs `Pred::Gt` (`mixed`, `VerifiedHandle`)

| Pair | BEFORE Ratio (`target / Gt`) | AFTER Ratio (`target / Gt`) |
|---|---:|---:|
| `Gt` vs `Ge` (`zm`) | `6.07×` (`448.8` vs `2725.6 µs`) | **`1.01×`** (`147.1` vs `148.6 µs`) |
| `Gt` vs `Ge` (`nozm`) | `15.67×` (`349.8` vs `5482.4 µs`) | **`1.02×`** (`145.0` vs `148.0 µs`) |
| `Gt` vs `Lt` (`zm`) | `3.06×` (`299.9` vs `916.4 µs`) | **`1.01×`** (`149.3` vs `150.7 µs`) |
| `Gt` vs `Lt` (`nozm`) | `8.99×` (`273.9` vs `2461.6 µs`) | **`1.01×`** (`142.9` vs `144.6 µs`) |
| `Gt` vs `Le` (`zm`) | `4.71×` (`527.7` vs `2483.3 µs`) | **`1.00×`** (`157.0` vs `157.2 µs`) |
| `Gt` vs `Le` (`nozm`) | `5.53×` (`248.1` vs `1372.6 µs`) | **`0.99×`** (`152.7` vs `151.5 µs`) |

*(In the initial standalone BEFORE run at `load 115.5`, the same ratios were `4.24×`/`8.63×` for `Ge`, `3.79×`/`5.63×` for `Lt`, and `4.12×`/`4.34×` for `Le`.)*

### `sorted_skip90` (`878–879 / 977` tiles pruned)

| Pred | Prunable | BEFORE `VH zm` med (min) | AFTER `VH zm` med (min) | Speedup (med / min) |
|---|---:|---:|---:|---:|
| `Gt` (ctrl) | `878/977` | 12.5 (11.6) | 12.7 (12.4) | 0.98× / 0.94× |
| **`Ge`** | `878/977` | 151.1 (85.3) | **13.0 (12.0)** | **11.62× / 7.11×** |
| **`Lt`** | `879/977` | 73.9 (70.4) | **13.8 (11.8)** | **5.36× / 5.97×** |
| **`Le`** | `879/977` | 90.6 (84.1) | **13.6 (11.9)** | **6.66× / 7.07×** |

### `sorted_pass90` (`97–98 / 977` tiles pruned, ~90% `all_pass_tile`)

| Pred | Prunable | BEFORE `VH zm` med (min) | AFTER `VH zm` med (min) | Speedup (med / min) |
|---|---:|---:|---:|---:|
| `Gt` (ctrl) | `97/977` | 110.3 (105.6) | 109.8 (104.0) | 1.00× / 1.02× |
| **`Ge`** | `97/977` | 681.8 (645.9) | **158.9 (103.7)** | **4.29× / 6.23×** |
| **`Lt`** | `98/977` | 579.7 (554.8) | **119.3 (105.5)** | **4.86× / 5.26×** |
| **`Le`** | `98/977` | 2507.6 (696.8) | **128.2 (107.5)** | **19.56× / 6.48×** |

### `nan_allnan` (all-`NaN` tile 512 `(+inf, -inf)` sentinel + mixed-`NaN` tiles 10/950, `878–879 / 977` pruned)

| Pred | Prunable | BEFORE `VH zm` med (min) | AFTER `VH zm` med (min) | Speedup (med / min) |
|---|---:|---:|---:|---:|
| `Gt` (ctrl) | `878/977` | 11.8 (11.4) | 12.7 (12.3) | 0.93× / 0.93× |
| **`Ge`** | `878/977` | 89.1 (85.7) | **12.6 (12.2)** | **7.07× / 7.02×** |
| **`Lt`** | `879/977` | 72.2 (69.0) | **14.8 (12.5)** | **4.88× / 5.52×** |
| **`Le`** | `879/977` | 86.0 (83.9) | **14.8 (12.3)** | **5.81× / 6.82×** |

## IEEE-754 Edge Parity & `6 ULP` Re-Check

All 32 `(Pred, Threshold)` edge combinations (`Gt`/`Ge`/`Lt`/`Le` × `{0.0, -0.0, 100.0, -50.0, +inf, -inf, qNaN 0x7ff8000000000000, -qNaN 0xfff8000000000001}`) over 4 tiles (tile 0 all-`NaN` sentinel `(inf, -inf)`, tile 1 mixed `NaN`/`-qNaN`/`-0.0`/`+0.0`/`±inf`/`±1e10`, tile 2 clean `100.0`, tile 3 clean `-50.0`):

- **Bit-exact (`0 ULP`)** across `VerifiedHandle` (`zm` and `nozm`), raw `execute_tier2_with_zonemap`, and naive `f64` reference (`Ge(-inf)` and `Le(+inf)` correctly yield `NaN` because `has_nan == true` inhibits `all_pass_tile`; both `NaN` thresholds prune `4/4` tiles and yield `0.0`).
- **Signed-zero mask parity (`-0.0`/`+0.0` × `Gt`/`Ge`/`Lt`/`Le`):** EXACT.
- **Mismatched `MaskOr` non-fusion checks:** mismatched thresholds (`> 80.0 || == 10.0`) -> `prunable=0`, exact (`34,410.0`); mismatched arenas (`a < 10.0 || b == 10.0`) -> `prunable=0`, exact (`1,575.0`).

### Re-check of `crates/rul-adapter/tests/rul_adapter_adversarial.rs:724` (`6 ULP` Note, `n = 524,305`)

| Pred | thr | BEFORE `tree` (`zm vs nozm`) | AFTER `tree` (`zm vs nozm`) | BEFORE `direct` (`zm vs nozm`) | AFTER `direct` (`zm vs nozm`) |
|---|---:|---|---|---|---|
| `Gt` | `-10.0` | `6 ULP (rel=1.31e-15)` | `6 ULP (rel=1.31e-15)` | `3 ULP (rel=6.56e-16)` | `3 ULP (rel=6.56e-16)` |
| **`Ge`** | `-10.0` | `0 (bit-exact)` (generic path) | **`6 ULP (rel=1.31e-15)`** (fused) | `0 (bit-exact)` | **`3 ULP (rel=6.56e-16)`** |
| **`Lt`** | `10.0` | `0 (bit-exact)` (generic path) | **`6 ULP (rel=1.31e-15)`** (fused) | `0 (bit-exact)` | **`3 ULP (rel=6.56e-16)`** |
| **`Le`** | `10.0` | `0 (bit-exact)` (generic path) | **`6 ULP (rel=1.31e-15)`** (fused) | `0 (bit-exact)` | **`3 ULP (rel=6.56e-16)`** |

This independently confirms that `Ge`, `Lt`, and `Le` now execute through the exact same `run_fast_predicated_range` L1-tile-folded path as `Gt`; the comment at `crates/rul-adapter/tests/rul_adapter_adversarial.rs:724` was updated accordingly and covered by `rul_132_fused_ge_le_lt_ieee754_and_mismatched_threshold_parity`.

## WASM (`wasm32-unknown-unknown`) & Lockfile Honesty Notes

- **`wasm/vendor/rul-patched` is gitignored and generated by `wasm/build.sh`.** Rather than leaving generated sources in `wasm/`, `wasm/` was verified in an isolated scratch copy with `rul-lang/rul@679fc624e4b487a5e24461e8b01bf0b4336a0923` vendored at `vendor/rul-patched` and `RUSTFLAGS="-C target-feature=+simd128"`:
  - `cargo check --locked --target wasm32-unknown-unknown`: **PASS**
  - `cargo check --locked --features vec --target wasm32-unknown-unknown`: **PASS**
  - `cargo build --locked --release --target wasm32-unknown-unknown` + `wasm-bindgen 0.2.130 --target web --remove-name-section` + `python3 wasm/check_size.py`: **`raw 412,456 / 419,000 B` (`6,544 B` headroom), `gzip -9 131,448 / 133,000 B` (`1,552 B` headroom) -> PASS**
  - **`wasm/Cargo.lock` diff:** empty (`0` bytes) — `wasm/Cargo.toml` references `path = "vendor/rul-patched"` (no git rev in lockfile), and upstream `rul@679fc624` retains `version = "1.3.3"` with no added dependencies.
  - *Caveat:* `--features vec` was verified via `cargo check` (not release-built to `pkg-vec-web` in this run).
- **Out-of-scope follow-ups (outside `#486` file ownership):** `bindings/python/Cargo.lock` and older documentation references still mention `e63c76b5`.
- **Re-baseline note:** `crates/mcp/SKILL.md` line 3 was updated to `Schema 1 | Rul 1.3.3 | 679fc624e4b487a5e24461e8b01bf0b4336a0923` to match `Cargo.lock` (verified by `crates/mcp/tests/skill.rs`).
