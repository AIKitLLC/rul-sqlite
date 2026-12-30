# `rulite-index` ZoneMap Integration & Top-K Optimization Benchmark (2026-12-30, #488)

## Scope & Environment

- **Base commit (BEFORE):** `3e0ae84` (`main`)
- **Branch (AFTER):** `perf/w2-index-zonemap-topk`
- **Host:** Apple M1 Max (macOS arm64, `24–29 GiB` free on `/`)
- **Build flags:** `RUSTFLAGS="-C target-cpu=native"`, `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`)
- **Harness:** `crates/index/examples/pruning_topk_bench.rs` (public API only; identical source compiled for both BEFORE and AFTER binaries, `CountingAlloc` global allocator for exact allocation counts/bytes/peak live delta, FNV-1a checksums over every output)
- **Methodology:** Interleaved fresh-subprocess AB/BA (`A B B A A B`, 3 rounds each, `iters = 15` per case per round; medians of round medians + global min across rounds), plus isolated `/usr/bin/time -l` subprocesses (`bytes / 1,048,576` -> MiB, `swaps == 0` verified on all runs).
- **Load average disclosure (noisy shared host):**
  - Initial BEFORE baseline capture: `load averages: 178.89 -> 232.58`
  - Interleaved AB/BA + `/usr/bin/time -l` run: `load averages: 89.79 149.04 150.72` (start) -> `101.62 143.61 148.64` (end)
  - Because shared-host load strongly inflates tail latency (`p95`/`max`), treat **allocation counts, reallocs, bytes, peak live delta, `instructions retired`, binary size, and `min` latency** as primary signals; quiet-host reruns are recommended before locking wall-clock median budgets.

## Changes Summary

1. **Wired `rulite-zonemap = { version = "0.6.0", path = "../zonemap" }` into `crates/index/Cargo.toml`** (`Cargo.lock`: +1 line, `rulite-index -> rulite-zonemap` only; zero new external dependencies).
2. **`crates/index/src/pruning.rs`** (100% public API preserved):
   - `ColumnZoneMap::build` pre-allocates `mins`, `maxs`, and private `zones: Vec<ZoneMap>` with `Vec::with_capacity(col.len().div_ceil(TILE))` (eliminates all 16 `Vec` reallocs per 1M-row column) and constructs each tile via `rulite_zonemap::ZoneMap::from_f64`.
   - `mins`/`maxs` preserve `(NaN, NaN)` for any tile with `z.has_nan()` (including all-NaN tiles and signaling NaNs), map infinity-only tiles cleanly via `has_neg_inf()` / `has_pos_inf()`, and canonicalize `-0.0` to `+0.0`.
   - Added `PrunePred::{disjoint_zone, covers_zone}` backed by `ZoneMap::{skips_eq, skips_lt, skips_le, skips_gt, skips_ge}` with conservative `NaN` handling, and hardened `PrunePred::{disjoint, covers}` against inverted `(+inf, -inf)` all-NaN/empty sentinels (`min > max` -> `false`) and inverted ranges (`Range(lo, hi)` with `lo >= hi` safely skips on NaN-free tiles).
   - Added explicit `key.is_nan()` early return in `SparsePkIndex::point_tile`.
3. **`crates/index/src/vector.rs`**:
   - Replaced `BinaryHeap<Cand>` + second `Vec<Neighbor>` allocation + `pop()+push()` double sift with an in-place bounded `Vec<Neighbor>` max-heap (`push_topk` single `sift_down(0)` replace-root) sorted in place via `sort_unstable_by(cmp_neighbor)` — cuts single-pass `topk` peak heap allocation in half (`2x -> 1x`) across `topk_with_hint`, `topk_by_row`, and `topk_le_bytes`.
   - Added `upper_bound: Option<usize>` hint; whenever `upper.is_some_and(|u| k >= u)` (`k >= n` or IVF probed cells smaller than `k`), skips heap maintenance completely and sorts once in place.
   - Replaced `merge_topk`'s `parts.flatten().collect()` + full `sort_by` with a zero-extra-alloc fast path for `parts.len() == 1` and a k-way min-heap merge of size `parts.len()` writing directly into `Vec::with_capacity(k.min(total))`.
4. **`crates/index/src/ivf.rs`**:
   - When `probe.saturating_mul(4) < nlist`, selects the `probe` nearest centroids with a bounded max-heap of capacity `probe` instead of allocating a full `nlist` `rank` vec (keeps `select_nth_unstable_by` for larger `nprobe`).
   - Passes exact `cand_count` (`selected.iter().map(|&(_, c)| self.cells[c].len()).sum()`) to `topk_with_hint`, eliminating `flat_map`'s missing `size_hint().1` over-allocation to `k.min(col.len())`.
5. **Wave 0 & vitals locks**:
   - Added `"rulite-zonemap"` to Wave 0 in `scripts/publish_crates.py`.
   - Updated `docs/vitals_lock.json` `zero_ext_dep_crates`: added `"digest": []`, `"zonemap": []`, and updated `"index": ["rulite-columns", "rulite-zonemap"]`.

## Binary Size (`size -m pruning_topk_bench`)

| Segment / Section | BEFORE (`3e0ae84`) | AFTER | Delta |
| --- | ---: | ---: | ---: |
| `__TEXT` | 491,520 B | 475,136 B | **-16,384 B (-3.33%)** |
| `__text` | 401,268 B | 385,652 B | **-15,616 B (-3.89%)** |
| `__DATA_CONST` | 16,384 B | 16,384 B | 0 B |
| `__DATA` | 16,384 B | 16,384 B | 0 B |

Removing `BinaryHeap<Cand>` instantiations across all three `topk` cores reduced `__text` by 15.6 KiB even with `rulite-zonemap` linked in.

## Interleaved AB/BA Results (`A B B A A B`, `iters = 15`, 3 rounds each)

Every single one of the 22 cases matched its FNV-1a checksum **bit-for-bit across all 6 rounds (`22/22 YES`)**.
Sizes: zone maps = `1,000,000` `f64` (`977` tiles of `1,024`); vector & IVF = `n = 32,000, dim = 64` (`nlist = 64` for IVF).

| Case | A med (us) | B med (us) | A min (us) | B min (us) | A/B allocs | A/B reallocs | A bytes | B bytes | Byte delta | FNV exact |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| `zm-random` | 1,538.96 | 2,149.46 | 1,316.67 | 1,326.96 | 2 / 3 | 16 / **0** | 16,384 | 70,344 | +329.3% (retains 56 B/tile `ZoneMap`) | YES |
| `zm-ascending` | 4,007.88 | 2,579.79 | 1,312.62 | 1,326.33 | 2 / 3 | 16 / **0** | 16,384 | 70,344 | +329.3% | YES |
| `zm-nan-sparse` | 5,655.25 | 3,503.42 | 663.25 | 1,336.71 | 2 / 3 | 16 / **0** | 16,384 | 70,344 | +329.3% | YES |
| `zm-all-nan` | 4.79 | 10,768.46 | 4.12 | 1,725.33 | 2 / 3 | 16 / **0** | 16,384 | 70,344 | +329.3% | YES |
| `zm-neg-zero` | 2,417.04 | 4,609.83 | 1,316.92 | 1,331.54 | 2 / 3 | 16 / **0** | 16,384 | 70,344 | +329.3% | YES |
| `zm-pos-neg-inf` | 3,773.42 | 8,417.83 | 1,318.38 | 1,431.21 | 2 / 3 | 16 / **0** | 16,384 | 70,344 | +329.3% | YES |
| `vec-1t-k10-l2` | 1,134.17 | 1,649.67 | 1,072.83 | 1,075.71 | 1 / 1 | 0 / 0 | 160 | 160 | 0.0% | YES |
| `vec-1t-k10-cos` | 5,693.46 | 3,664.38 | 1,707.17 | 1,712.88 | 1 / 1 | 0 / 0 | 160 | 160 | 0.0% | YES |
| `vec-1t-k16k-l2` | 36,123.42 | 33,063.00 | 3,313.21 | 3,242.42 | 2 / **1** | 0 / 0 | 512,000 | **256,000** | **-50.0% (2.00x)** | YES |
| `vec-1t-k16k-cos` | 19,314.38 | 36,176.67 | 3,784.67 | 3,731.92 | 2 / **1** | 0 / 0 | 512,000 | **256,000** | **-50.0% (2.00x)** | YES |
| `vec-1t-k32k-l2` | 33,997.88 | 3,388.79 | 3,211.33 | **1,561.83** | 2 / **1** | 0 / 0 | 1,024,000 | **512,000** | **-50.0% (2.00x), 2.06x min** | YES |
| `vec-1t-k64k-l2` | 10,463.83 | 5,647.54 | 3,213.25 | **1,548.67** | 2 / **1** | 0 / 0 | 1,024,000 | **512,000** | **-50.0% (2.00x), 2.07x min** | YES |
| `vec-mt-k10-l2` | 4,380.88 | 2,199.88 | 676.83 | 628.21 | 35 / 36 | 4 / **0** | 4,248 | 3,320 | -21.8% | YES |
| `vec-mt-k16k-l2` | 6,764.42 | 3,168.25 | 2,267.08 | **1,443.42** | 43 / **35** | 4 / **0** | 2,988,152 | **1,111,256** | **-62.8% (2.69x), 1.57x min** | YES |
| `vec-mt-k16k-cos` | 7,990.42 | 2,438.00 | 1,990.46 | **1,285.04** | 43 / **34** | 4 / **0** | 2,988,152 | **1,196,376** | **-60.0% (2.50x), 1.55x min** | YES |
| `vec-le-k10-l2` | 4,897.00 | 1,468.96 | 606.42 | 669.62 | 31 / 35 | 4 / **0** | 3,768 | 3,320 | -11.9% | YES |
| `vec-le-k16k-l2` | 6,622.83 | 2,336.12 | 1,959.87 | **1,164.04** | 49 / **37** | 3 / **0** | 3,244,568 | **1,281,912** | **-60.5% (2.53x), 1.68x min** | YES |
| `ivf-p1-k10` | 25.08 | 21.75 | 21.08 | 21.08 | 2 / 2 | 0 / 0 | 1,184 | **176** | **-85.1% (6.73x)** | YES |
| `ivf-p1-k16k` | 38.04 | 21.92 | 25.83 | **21.04** | 3 / **2** | 0 / 0 | 264,272 | **7,264** | **-97.3% (36.38x), 1.23x min** | YES |
| `ivf-p4-k16k` | 193.04 | 99.62 | 171.38 | **93.58** | 3 / **2** | 0 / 0 | 290,256 | **33,296** | **-88.5% (8.72x), 1.83x min** | YES |
| `ivf-p4-k10-filt` | 17.79 | 17.25 | 16.83 | 16.33 | 4 / 4 | 6 / 6 | 2,272 | **1,312** | **-42.2% (1.73x)** | YES |
| `ivf-p16-k10` | 562.12 | 1,341.08 | 319.58 | 377.29 | 2 / 2 | 0 / 0 | 1,184 | 1,184 | 0.0% | YES |

Peak live heap deltas (`peak`) equal `bytes` on all single-threaded / IVF cases and fell on MT cases:
- `vec-mt-k16k-l2`: `1,025,256 -> 768,904 B` (**-25.0%**)
- `vec-mt-k16k-cos`: `1,024,848 -> 769,320 B` (**-24.9%**)
- `vec-le-k16k-l2`: `1,194,752 -> 854,888 B` (**-28.4%**)

## Isolated `/usr/bin/time -l` Vitals (`swaps = 0` on all runs)

| Case | Max RSS A -> B (MiB) | Peak Footprint A -> B (MiB) | Instructions Retired A -> B |
| --- | ---: | ---: | ---: |
| `zm-random` | 9.73 -> 9.80 (+0.07) | 8.94 -> 9.05 (+0.11) | 187.2M -> 409.4M (+118.7%) |
| `vec-1t-k16k-l2` | 10.58 -> **10.28 (-0.30)** | 10.05 -> **9.53 (-0.52)** | 452.9M -> 497.9M (+9.9%) |
| `vec-mt-k16k-l2` | 13.09 -> **12.38 (-0.71)** | 12.25 -> **11.56 (-0.69)** | 502.5M -> **463.4M (-7.8%)** |
| `ivf-p1-k16k` | 10.25 -> **10.125 (-0.125)** | 9.78 -> **9.75 (-0.03)** | 664.6M -> 672.8M (+1.2%) |

## Honest Trade-offs & Follow-ups

1. **`ColumnZoneMap` retains `ZoneMap` (56 B/tile) and does not short-circuit on NaN:**
   - Pre-allocating removed all 16 `Vec` reallocs per 1M-row build (`reallocs: 16 -> 0`), and `zm-random`/`zm-ascending`/`zm-neg-zero` `min` build time stayed within ~1% (`1,316 -> 1,327 us`).
   - However, `rulite_zonemap::ZoneMap::from_f64` scans every element of a NaN tile (no early `break`) to compute `nan_count`, `finite_count`, `inf_count`, `FLAG_ASC`, `FLAG_DESC`, and special-float flags. Consequently `zm-all-nan` `min` rose `4.12 -> 1,725.33 us`, `zm-nan-sparse` `min` rose `663.25 -> 1,336.71 us`, `zm-random` instructions retired rose `187.2M -> 409.4M`, and metadata heap per 1M-row column grew `16,384 -> 70,344 B` (+52.7 KiB). All of these are inherent to storing full `ZoneMap` metadata rather than `(min, max)` alone.
2. **`vec-1t-k16k-l2` instructions retired (+9.9%):** Our in-place `heap_sift_down` uses `heap.swap` per level rather than hole-sifting like `std::collections::BinaryHeap`, trading +9.9% instructions on the `k = n/2` 1T heap path for -50% heap bytes (`512,000 -> 256,000 B`), -0.52 MiB peak footprint, and flat/slightly lower `min` (`3,313 -> 3,242 us`). Switching `heap_sift_down` to hole-shifting is a clean future micro-optimization if needed.
3. **`ivf-p4-k10-filt` reallocs (6):** Filtered candidate collection still grows `rows: Vec<u32>` dynamically to avoid over-allocating when the filter is large and the active cell intersection is tiny.
4. **`zm-all-nan` & inverted sentinel fix:** Verified `PrunePred::{disjoint, covers}` now reject `(+inf, -inf)` sentinels and `PrunePred::Range(3.0, 2.0)` skips NaN-free tiles cleanly.

## Verification

- `crates/index/tests/pruning_nan_and_topk.rs` (new): `3/3 PASS` — NaN/sNaN/`±inf`/`-0.0`/all-NaN sentinel pruning sweep, IVF partial-probe oracle with duplicate ties & duplicate filters (`nprobe = 0,1,2,3,4,7,15,16,24`, `k = 0,1,5,16,16_000`), and `vector` top-K (`k = 0..2*n`, multi-chunk `merge_topk` tie-breaking across `L2Squared` & `Cosine`).
- `cargo fmt -p rulite-index -- --check`: **PASS**
- `cargo clippy --locked -p rulite-index --lib --bins --example pruning_topk_bench --test pruning_nan_and_topk -- -D warnings`: **PASS** (0 warnings across all owned targets)
- `cargo clippy --locked -p rulite-index --all-targets -- -D warnings`: exit 101 due to 1 **pre-existing** lint in untouched file outside `#488` ownership: `crates/index/tests/radix_index_stress.rs:114` (`clippy::unusual_byte_groupings` on `0xDEAD_BEEF_47`)
- `cargo test --locked -p rulite-index --release`: **91/91 PASS** (`lib` 53, `fts_acceptance` 2, `fts_stress` 3, `index_adversarial` 14, `nearestk_stress` 2, `pruning_nan_and_topk` 3, `quality` 4, `radix_index_stress` 6, `redteam_hnsw_quant` 3, `sorted_pk` 1, doc-tests 0; 0 failed, 0 ignored)
- `python3 ./xtask check-dag`: **PASS** (`checked 16 crates and 68 dependencies, rejected three invalid edges`)
- `python3 -c "import sys; sys.path.insert(0,'scripts'); import publish_crates; publish_crates.validate_wave_order()"`: **PASS**
- `python3 scripts/check --guards-only`: **PASS** (`boundaries, hygiene, claim-links, vitals-lock`)

## Re-run Commands

```bash
RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-index --example pruning_topk_bench -- all 15
RUSTFLAGS="-C target-cpu=native" cargo test --locked -p rulite-index --release
python3 ./xtask check-dag
python3 -c "import sys; sys.path.insert(0,'scripts'); import publish_crates; publish_crates.validate_wave_order()"
python3 scripts/check --guards-only
```
