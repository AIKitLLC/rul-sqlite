# Quality & Speed Report: Persisted Mmap ANN & High-Speed Trading Primitives — 2026-12-21

**Tracking:** [`#357`](https://github.com/AIKitLLC/rul-sqlite/issues/357) (High-Speed Quant & Trading Lane), [`#102`](https://github.com/AIKitLLC/rul-sqlite/issues/102) (Slice 4 persisted ANN sidecars), [`#111`](https://github.com/AIKitLLC/rul-sqlite/issues/111) (mmap-backed storage), [`#9`](https://github.com/AIKitLLC/rul-sqlite/issues/9) (F2 vector ANN).

- **Host:** Apple M1 Max (10-core: 8P + 2E, 32 GiB RAM, macOS arm64), `rustc 1.100.1`, `--release`, `RUSTFLAGS="-C target-cpu=native"`.
- **Doctrine:** **0 new `unsafe`** (`MmapBytes` reuses the single documented `map_readonly_file` boundary in `crates/store/src/mmap.rs`), **0 new external dependencies**, exact search remains default, every quality invariant verified **2-way** (Rust unit/integration gates + independent zero-shared-code `clang -O3` C99 oracle + kernel `/usr/bin/time -l`).
- **Honest Scope Boundary:**
  - **Designed for:** Quant research, tick/bar backtesting, market-regime analog search, intraday stat-arb, and pre-trade/post-trade TCA (`10 µs` – `25 ms` latency budget).
  - **Explicitly NOT designed for:** Sub-5 µs FPGA / kernel-bypass DPDK HFT order matching (which requires `mlockall` + hugepages + lock-free SPSC L3 order-book state machines).

---

## 1. Persisted Zero-Copy `RULQ1` Sidecar Mmap (`1M × 768`, `2.86 GiB` `.vec` on Disk)

`MmapCollection::{persist_ann, load_persisted_ann, open_or_build_ann, verify_ann_checksums}` persists deterministic 128-byte-aligned `RULQ1` sidecars (`ann_t<table>_e<epoch>_<codec>.rulq`) bound fail-closed to `(table, epoch, vec_checksum)`. On cold reopen, `load_persisted_ann` validates the 128-byte header FNV-1a checksum in **microseconds** without faulting `codes` pages and maps `codes` read-only from clean reclaimable OS page cache.

### Quality & Speed Matrix (Isolated `/usr/bin/time -l` per Process, `1,000,000 × 768` `f32`)

| Mode (`1M × 768`, `2,929.7 MiB` `.vec`) | Cold Open + ANN Ready | Kernel Dirty `peak memory footprint` | Kernel `ru_maxrss` | Cold-Mmap `p50` / `p95` / `p99` (`16` q) | Quality Gates |
|---|---:|---:|---:|---:|---|
| **BEFORE (materialized `VecStore::open`)** | seconds | `2,978 MiB` | `~2,978 MiB` | exact scan | 100% exact |
| **BEFORE (PR #356 `MmapCollection::build_ann(Sq8Only)`, L2)** | `0.17 + 26.2 + 199.5` = **`225.9 ms`** | `744.1 MiB` | `3,678 MiB` | `9.23 ms` (`108.39 q/s`) | `recall@10 = 1.000` (interleaved), `100%` `f64` bit-exact |
| **AFTER (`load_persisted_ann(Sq8Only)`, L2)** | `0.230 +` **`0.040 ms`** = **`0.270 ms`** (**`837×` faster cold-start**) | **`3.57 MiB`** (**`208×` smaller** vs build_ann; **`834×`** vs mat) | **`750.9 MiB`** (**`4.9×` smaller**) | `18.58` / `26.18` / `26.85 ms` (`53.82 p50_qps`, `0.38 s` wall) | `sidecar_heap = 0 B`, `160/160` `f64` rerank bit-exact, fail-closed header+payload FNV-1a |
| **AFTER (`load_persisted_ann(Sq4Only)`, L2)** | `0.320 +` **`0.045 ms`** = **`0.365 ms`** | **`3.36 MiB`** (**`112×` smaller** vs `377.7 MiB`) | **`395.2 MiB`** (**`8.4×` smaller**) | `68.57` / `80.45` / `96.06 ms` (`14.58 p50_qps`, `1.30 s` wall) | `sidecar_heap = 0 B`, `160/160` `f64` rerank bit-exact |
| **BEFORE (PR #356 `build_ann(Sq8Only)`, Cosine)** | `0.24 + 34.5 + 779.7` = **`814.4 ms`** | `744.1 MiB` | `3,678 MiB` | `13.66 ms` (`73.23 q/s`) | `recall@10 = 1.000` (interleaved), `100%` `f64` bit-exact |
| **AFTER (`load_persisted_ann(Sq8Only)`, Cosine)** | `0.291 +` **`0.101 ms`** = **`0.392 ms`** (**`2,078×` faster cold-start**) | **`3.71 MiB`** (**`201×` smaller**) | **`751.1 MiB`** (**`4.9×` smaller**) | `22.21` / `41.62` / `56.17 ms` (`45.02 p50_qps`, `0.52 s` wall) | `sidecar_heap = 125 KB` (`zbits`), `160/160` `f64` rerank bit-exact |

**Honest cold-mmap vs in-RAM throughput note:** In a fresh cold process, scanning the freshly mapped `732.4 MiB` `.sq8` file triggers `~48,148` macOS soft page reclaims (`0.13 s` kernel `sys` time across the 18 queries), so cold-process `p50` is `18.58 ms` L2 / `22.21 ms` Cosine vs warm in-RAM `9.23 ms` / `13.66 ms`, while whole-process wall time (`0.38 s` L2 / `0.52 s` Cosine) beats `build_ann` (`0.44 s` / `1.20 s`) AND cuts dirty heap by **`201×–208×`**. Note that `isolated_persisted` asserts `rerank_dist_bit_exact` (`160/160` exact `f64` distances against regenerated source rows) and uses the identical quantized codes verified at `recall@10 = 1.000` in [`bench_compare_2026-12-21_ann.md`](bench_compare_2026-12-21_ann.md).

---

## 2. Zero-Alloc Single-Thread Hot-Window Regime Search (`QuantScratch`)

For low-jitter intraday regime / microstructure analog search over sliding windows (`16,384 × 128` = `2 MiB` SQ8; `65,536 × 128` = `8 MiB` SQ8; 64 clustered regimes, `σ = 0.25`, `1,000` timed queries, `k = 10`, `rerank_k = 32`), `Sq8Index::search_hot_with_scratch` & `MmapCollection::search_hot_with_scratch` eliminate thread-pool wakeups and per-query buffer allocations.

### Quality & Tail-Latency Matrix (`1,000` Queries, Warmed)

| Window & Metric | Exact (`p50` / `p99`) | Parallel `SQ8` (`p50` / `p99` / `p99.9`) | **Zero-Alloc Hot `SQ8` (`p50` / `p95` / `p99` / `p99.9`)** | Quality & Stability |
|---|---:|---:|---:|---|
| **`16,384 × 128` L2** | `394.5` / `1,102.2 µs` | `138.7` / `783.7` / `8,967.4 µs` | **`127.2`** / `205.0` / **`376.5`** / **`783.7 µs`** (`7,859 p50_qps`) | `recall@10 = 1.0000`, `1000/1000` bit-exact `f64`, **`0 B` scratch growth**, **`11.4×` tighter `p99.9`** vs parallel |
| **`16,384 × 128` Cosine** | `803.7` / `2,895.5 µs` | `145.8` / `514.5` / `734.0 µs` | **`131.5`** / `227.6` / **`360.0`** / `925.8 µs` (`7,605 p50_qps`) | `recall@10 = 1.0000`, `1000/1000` bit-exact `f64`, **`0 B` scratch growth**, **`8.0×` tighter `p99`** vs exact |
| **`65,536 × 128` L2** | `1,011.6` / `2,309.4 µs` | **`296.3`** / `926.5` / `1,008.2 µs` | `480.4` / `641.3` / **`803.2`** / `1,087.9 µs` (`2,082 p50_qps`) | `recall@10 = 1.0000`, `1000/1000` bit-exact `f64`, **`0 B` scratch growth** |
| **`65,536 × 128` Cosine** | `2,359.7` / `5,385.6 µs` | **`297.8`** / `1,244.5` / `1,858.1 µs` | `492.5` / `746.5` / **`1,176.5`** / **`1,407.0 µs`** (`2,030 p50_qps`) | `recall@10 = 1.0000`, `1000/1000` bit-exact `f64`, **`0 B` scratch growth** |

**Honest Crossover Rule:**
- **`<= 32k × 128` (`<= 4 MiB` SQ8):** Use single-thread `search_hot_with_scratch` — wins on BOTH median (`~127–132 µs`) and tail (`p99 = 360–377 µs`, eliminating multi-ms thread-wakeup spikes).
- **`> 32k × 128`:** Use parallel `Sq8Index::search_filtered` for lowest `p50` (`~296 µs` @ 64k, `~9.2 ms` @ `1M × 768`), or `search_hot_with_scratch` only when dedicating a single pinned core per strategy to avoid cross-strategy core contention.

---

## 3. Zero-Lookahead Point-in-Time `ASOF JOIN` + Fixed-Point `i128` TCA (`rulite-kernels`)

Workload: **`1,000,000` trades × `5,000,000` quotes** (`6,000,000` combined events) across **`512` symbols**, `tolerance_ns = 1,000,000 ns` (`1 ms`), frequent exact timestamp ties (`0..999 ns` quote steps), `11` timed runs after warmup.

| Kernel (`crates/kernels/src/asof.rs`) | Latency (`p50` / `p95` / `p99`) | Combined Throughput | Quality & 2-Way Oracle Verification |
|---|---:|---:|---|
| **`asof_join_backward_interleaved`** (global `ts_ns`-sorted stream + L1 `AsofScratch`) | **`14.70 ms`** / `15.44 ms` / `15.44 ms` | **`408.2 M rows/s`** | **0 / 1,000,000** look-ahead violations; **0 B** scratch growth; fail-closed on unsorted timestamps / bad symbols |
| **`asof_join_backward_by_key_sorted`** (partitioned `(sym, ts_ns)` SoA) | **`10.59 ms`** / — / `12.92 ms` | **`566.8 M rows/s`** | **100.00% parity** (`0 / 1,000,000` mismatch vs interleaved); **0 heap allocations** |
| **`tca_half_tick_slippage`** (checked `i128` implementation shortfall) | **`11.89 ms`** (`1M` trades) | **`84.1 M trades/s`** | Fail-closed `trade_side ∈ {-1, +1}`, `trade_qty >= 0`, checked `i128` overflow; zero float drift |
| **Independent C99 (`clang -O3`) Oracle** | — | — | **Bit-exact 100% match:** `matched=249536`, `unmatched=750464`, `slip_sum=35475556`, `notional=1350286578734`, `fnv1a=0xeac1eddf2f5ff0ac` |

---

## 4. Slice 2: Fixed-Point `i64`/`i128` OHLCV Bars, Drift-Free Rolling VWAP & Sliding-Window Ring Frames

Workload: **`1,000,000` ticks** (balanced 50/50 buy/sell, `0..1,999 ns` timestamp steps with frequent exact ties, `bar_width_ns = 1 ms`, `window_ns = 5 ms`), `11` timed runs after warmup, plus `1,000` exact `f64` queries over a live `1,024 × 128` `VectorRingFrame`.

| Kernel (`crates/kernels/src/{ohlcv,ring}.rs`) | Latency (`p50` / `p99` / `p99.9`) | Throughput | Quality & 2-Way C99 Oracle Verification |
|---|---:|---:|---|
| **`aggregate_ohlcv_bars_into`** (`1M` ticks → `1,000` bars, Euclidean floor bucketing, checked `i128`) | **`5.05 ms`** / `6.47 ms` / — | **`197.9 M ticks/s`** | **100% C99 bit-exact:** `bars=1000`, `total_vol=98987232`, `total_vn=9898613064528`, `fnv1a=0xc20cfa50c97c195d`; **0 B** realloc |
| **`rolling_vwap_fixed_window`** (`1M` ticks, `5 ms` window, checked `i128`) | **`10.08 ms`** / `17.39 ms` / — | **`99.2 M ticks/s`** | **100% C99 bit-exact:** `last_vol=498877`, `last_vn=49887953293`, `last_ofi=3431`, `fnv1a=0xa948dd0af328f084`; **0** float drift |
| **`TickRingFrame::push`** (`cap = 4,096`, `1M` live pushes, `O(1)` running VWAP + OFI) | `12.99 ms` wall (`13.0 ns/tick`) | **`77.0 M pushes/s`** | **100% C99 bit-exact:** `vol=410648`, `vn=41064343704`, `ofi=5404`; **`drift = 0`**, **`0 B` alloc**, atomic overflow rollback |
| **`VectorRingFrame::nearest_k_exact_into`** (`cap = 1,024 × 128`, exact `f64` L2, `1,000` queries) | **`90.5 µs`** / **`161.2 µs`** / **`240.7 µs`** | **`11,045 p50_qps`** | `100%` exact `f64` distance parity, **`0 B` alloc** |

---

## 5. Machine-Enforced Vitals & Measurement Lock (`docs/vitals_lock.json`)

Every PR is now automatically gated in CI (`.github/workflows/ci.yml` → `scripts/check --self-test` + `scripts/check --guards-only` + `cargo test --workspace` running `crates/vec/tests/vitals_lock_gate.rs`) against [`docs/vitals_lock.json`](vitals_lock.json):
- **`unsafe_budget`:** exact per-file `unsafe` cap across `crates/*/src/**/*.rs` (default **`0`** for all unlisted files — strictly `0` in `kernels`, `frames`, `index`, `vec`, `engine`, `sql`, `codegraph`, `mcp`).
- **`zero_ext_dep_crates`:** blocks unapproved runtime dependencies in `kernels`, `frames`, `index`, and `vec`.
- **`required_bench_docs` & `bench_report_anchors`:** blocks deletion or un-scoping of published benchmark reports and headline numbers.
- **`golden_invariants` (`vitals_lock_gate.rs`):** enforces bit-for-bit `FNV-1a` & `i128` golden digests for `ASOF`, `TCA`, `OHLCV`, `rolling_vwap`, `TickRingFrame`, `VectorRingFrame`, `RULQ1` `heap_bytes == 0`, `recall@10 >= 0.99`, and `0 B` scratch growth on every test run.

---

## 6. Adoption Lane for High-Speed Trading & Quant Libraries

Downstream Rust trading / quant frameworks can embed `rulite-kernels`, `rulite-index`, and `rulite-vec` directly in-process (zero network/IPC hop, zero external DB daemon, zero `unsafe` in compute kernels):

| Target Library / Ecosystem | Integration Surface | Direct Value Delivered |
|---|---|---|
| **`nautilus_trader` (Rust core) / `barter-rs`** | `rulite_kernels::asof::{asof_join_backward_interleaved, asof_join_backward_by_key_sorted, tca_half_tick_slippage}` | `408–567 M rows/s` zero-lookahead trade-to-quote alignment + exact `i128` tick slippage for backtesting and post-trade TCA without Python/Polars IPC overhead. |
| **Intraday Stat-Arb / Market-Regime Engines** | `rulite_index::{Sq8Index, QuantScratch}` & `rulite_vec::MmapCollection::search_hot_with_scratch` | `~127 µs` `p50` / `~360 µs` `p99` zero-alloc regime analog lookup (`16k × 128`, `recall@10 = 1.0000`, bit-exact `f64`) on a pinned worker core. |
| **Multi-Year Tick / Embedding Research Stores** | `rulite_vec::MmapVecStore` + `MmapCollection::{open_or_build_ann, load_persisted_ann}` | `0.27 ms` cold open on `2.86 GiB` `1M × 768` stores with `3.57 MiB` dirty heap RAM (`834×` smaller than materialized) and fail-closed checksum binding. |
| **`AIKitLLC/rul-verifiable-pal-finqa` & `rul-inference-kit`** | `rulite_kernels::asof` + `rulite_vec::MmapCollection` | Deterministic, verifiable financial time-series alignment and low-RAM analog retrieval backing `CAP_NONE` agent financial reasoning. |

---

## Re-run Commands

```bash
export RUSTFLAGS="-C target-cpu=native"
cargo build --release -p rulite-vec --example trading_lane_bench

# 1. Hot-window tail-latency & recall@10 (16k/64k x 128, 1,000 queries)
./target/release/examples/trading_lane_bench hot-window

# 2. 1M trades x 5M quotes ASOF JOIN + checked i128 TCA
./target/release/examples/trading_lane_bench asof-bench 1000000 5000000 512 1000000

# 3. 1M ticks OHLCV bars + rolling VWAP + sliding-window ring frames
./target/release/examples/trading_lane_bench ohlcv-ring-bench 1000000 1000000 5000000

# 4. 1M x 768 (2.86 GiB) persisted RULQ1 mmap cold reopen under /usr/bin/time -l
./target/release/examples/trading_lane_bench persist-1m /tmp/rulite_t_1m768 1000000 768 l2 both
/usr/bin/time -l ./target/release/examples/trading_lane_bench isolated-persisted-sq8 /tmp/rulite_t_1m768 1000000 768 l2 16
/usr/bin/time -l ./target/release/examples/trading_lane_bench isolated-persisted-sq4 /tmp/rulite_t_1m768 1000000 768 l2 16
rm -rf /tmp/rulite_t_1m768
```
