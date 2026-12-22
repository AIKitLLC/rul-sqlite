# F2 Vector ANN & Disk-Resident Mmap Benchmark Report — 2026-12-21

**Scope:** Reproducible BEFORE/AFTER measurements for Direct-SIMD quantized ANN (`Sq8Index`, Split-Nibble `Sq4Index`), the adaptive vector search planner (`probe_data_shape` + `plan_vector_search`), and zero-copy disk-resident `MmapCollection` ANN (`VecStore::open_mmap`) across `#9`, `#35`, `#102`, and `#111`.

- **Host:** Apple M1 Max (10-core: 8P + 2E, 32 GiB RAM, macOS arm64), `rustc 1.100.1`, `--release`, `RUSTFLAGS="-C target-cpu=native"`.
- **Revision:** `main` @ `2a87691` (PR #349) + `MmapCollection` zero-copy ANN (this PR).
- **Zero `unsafe` in quantization/planner (`crates/index/src/quant.rs`, `planner.rs`); zero new external dependencies.**
- **Exact remains default:** `rulite_index::nearest_k`, `Collection::search`, and `MmapCollection::search` remain 100% exact by default; ANN is explicitly opt-in via `AnnPolicy`.

---

## 1. Exact `#9` Bar Verification (`1M × 128` In-RAM, Rotated-Interleaved)

Acceptance bar (`#9` / `docs/compatibility_roadmap.md`): **`recall@10 >= 0.95` at `>= 5×` same-session exact `nearest_k` throughput on `1,000,000 × 128` `f32`**.

**Methodology:** `RUSTFLAGS="-C target-cpu=native" cargo run --release --bin vector_bench -- quant` — 2 warmup queries + 32 measured queries (`16` for `6.25%` filtered), **cyclic per-query slot rotation** `[exact, sq4(64), sq8(32), sq4(128), sq8(64)]` rotated by `qi % 5` to eliminate back-to-back cache warming. All backends share identical 6-thread work-stealing scheduling. Every returned hit is asserted bit-exact against normative `f64` distance (`distance.to_bits()`) and strict `(distance, row)` order.

| Dataset & Metric (`raw f32` size) | BEFORE: Exact `nearest_k` (rotated-32 med) | AFTER: `SQ8 R=32` (recall@10 / QPS / speedup) | AFTER: `SQ4 R=128` (recall@10 / QPS / speedup) | `#9` Bar (`>=0.95 @ >=5×`) |
|---|---:|---:|---:|:---:|
| **`1M × 128` Uniform `[-1,1)^128` — L2Squared** (`488.3 MiB`) | `38.29 q/s` | **`1.000` / `319.0 q/s` (`8.33×`)** (`R=64`: `338.7`, `8.85×`) | **`1.000` / `276.0 q/s` (`7.21×`)** | **PASS (`SQ8` & `SQ4`)** |
| **`1M × 128` Uniform `[-1,1)^128` — Cosine** (`488.3 MiB`) | `35.34 q/s` | **`1.000` / `432.7 q/s` (`12.24×`)** | **`1.000` / `354.3 q/s` (`10.02×`)** | **PASS (`SQ8` & `SQ4`)** |
| **`1M × 128` Uniform `6.25%` filtered (`62.5k` cands) — L2 / Cosine** | `317.7` / `333.4 q/s` | `1.000` / `1,229.6` (`3.87×`) · `1,815.4 q/s` (`5.44×`) | `1.000` / `1,203.0` (`3.79×`) · `2,043.2 q/s` (`6.13×`) | — |
| **`1M × 128` 64-Cluster Gaussian (`σ=0.25`) — L2Squared** (`488.3 MiB`) | `80.10 q/s` | **`1.000` / `414.2 q/s` (`5.17×`)** | `0.975` / `354.6 q/s` (`4.43×`) | **PASS (`SQ8`; Clustered unfiltered routes to HNSW)** |
| **`1M × 128` 64-Cluster Gaussian (`σ=0.25`) — Cosine** (`488.3 MiB`) | `28.23 q/s` | **`1.000` / `352.2 q/s` (`12.47×`)** | **`0.978` / `288.9 q/s` (`10.23×`)** | **PASS (`SQ8` & `SQ4`)** |
| **`100k × 768` Uniform `[-1,1)^768` — L2 / Cosine** (`293.0 MiB`) | `39.92` / `56.77 q/s` | **`1.000` / `511.2` (`12.80×`) · `717.6 q/s` (`12.64×`)** | `1.000` / `124.0` (`3.11×`) · `189.4 q/s` (`3.34×`) | **PASS (`SQ8` beats `SQ4` by `3.8×–4.1×`)** |

**Build & sidecar overhead (`1M × 128`):**
- `SQ8`: `+122.1 MiB` (`128.0 B/vec`), build `31.6–54.9 ms` (L2) / `95.9–209.3 ms` (Cosine).
- `SQ4`: `+61.0 MiB` (`64.0 B/vec`), build `60.3–71.4 ms` (L2) / `117.3–286.1 ms` (Cosine).
- `probe_data_shape`: `15.6–41.1 ms` (`128d`), `50.1–60.5 ms` (`768d`).

**Independent 2-way verification (`1M × 128`):**
- A standalone **zero-shared-code C99 (`clang -O3`) full `1,000,000 × 128` brute-force oracle** verified `10/10` row IDs and `10/10` IEEE-754 `f64` hex distance bits against `SQ8 R=32` output in `0.148 s`.
- Kernel `/usr/bin/time -l` peak RSS for the full `vector_bench quant` process holding both `1M × 128` raw datasets + `SQ4` + `SQ8` simultaneously was `1,224 MiB` (matching exact theoretical footprint with zero leaks).

---

## 2. Disk-Resident `1M × 768` Mmap ANN (`2,929.7 MiB` / `2.86 GiB` `.vec` on Disk — `#102` + `#111`)

With `MmapCollection::build_ann(QuantBuildMode)` (`Sq8Index::build_from_le_bytes` / `Sq4Index::build_from_le_bytes` + `search_filtered_le_bytes`), `VecStore::open_mmap` scans compact quantized codes in RAM and **demand-pages only `<= rerank_k` rows (`~96 KiB`)** from the `2.86 GiB` `.vec` file for bit-exact `f64` reranking — **never materializing the `2.86 GiB` raw `VectorColumn` on the heap**.

**Methodology:** `RUSTFLAGS="-C target-cpu=native" cargo build --release -p rulite-vec --example mmap_ann_bench` on a `1,000,000 × 768` store (`2,929.7 MiB` raw `.vec` on disk, warm OS page cache):
1. **Rotated-interleaved (`16` measured queries + `2` warmups, cyclic order `[exact, sq8(32), sq4(64)]`):**
2. **Isolated fresh process per mode wrapped in `/usr/bin/time -l`:** measures `open`, `probe`, `build`, query QPS, whole-process wall time, kernel `ru_maxrss` (includes clean reclaimable mmap file pages), and kernel `peak memory footprint` (dirty anonymous heap RAM only).

| `1M × 768` Disk-Resident (`2,929.7 MiB` `.vec`) | Exact `MmapCollection::search` | `SQ8 R=32` (`MmapCollection::build_ann(Sq8Only)`) | `SQ4 R=64` (`MmapCollection::build_ann(Sq4Only)`) |
|---|---:|---:|---:|
| **L2Squared — Rotated-interleaved recall@10 / QPS / speedup** | `1.000` / `6.58 q/s` | **`1.000` / `107.88 q/s` (`16.38×`)** | `1.000` / `22.82 q/s` (`3.47×`) |
| **L2Squared — Isolated open / probe / build** | `0.22 ms` / — / — | `0.17 ms` / `26.2 ms` / **`199.5 ms`** | `0.16 ms` / `26.8 ms` / `269.8 ms` |
| **L2Squared — Isolated QPS & whole-process wall** (`10` / `18` queries) | `5.19 q/s` (`2.02 s`) | **`108.39 q/s` (`0.44 s`)** | `24.44 q/s` (`1.10 s`) |
| **L2Squared — Kernel dirty `peak memory footprint` / `ru_maxrss`** | `4.1 MiB` / `2,936 MiB` | **`744.1 MiB`** (`4.0×` vs `2,978 MiB` mat) / `3,678 MiB` | **`377.7 MiB`** (`7.9×` vs mat) / `3,311 MiB` |
| **Cosine — Rotated-interleaved recall@10 / QPS / speedup** | `1.000` / `5.86 q/s` | **`1.000` / `77.26 q/s` (`13.17×`)** | `1.000` / `20.48 q/s` (`3.49×`) |
| **Cosine — Isolated open / probe / build / QPS / wall** | `0.21 ms` / — / — / `2.53 q/s` (`4.22 s`) | `0.24 ms` / `34.5 ms` / **`779.7 ms`** / **`73.23 q/s` (`1.20 s`)** | — |
| **Cosine — Kernel dirty `peak memory footprint` / `ru_maxrss`** | `3.9 MiB` / `2,936 MiB` | **`744.1 MiB`** (`4.0×` vs mat) / `3,678 MiB` | — |

*(Every returned hit in `mmap_ann_bench` was asserted bit-exact `f64` against freshly regenerated source vectors.)*

---

## 3. Frame-Path Regression Gate & Honest Caveats

- **Frame-path gate (`Q1–Q26`):** `RULITE_N=100000 cargo run --release --bin rul-sqlite` exited `0` (all SQLite exact-equality gates PASS); no Q1–Q5 frame/kernel code paths were touched.
- **Honest caveats:**
  1. **Additive RAM on materialized `Collection`; dirty-heap reduction on `MmapCollection`:** On materialized `Collection`, `SQ8` (`+128 B/vec` @ 128d) and `SQ4` (`+64 B/vec`) are additive sidecars alongside the resident `f32` `VectorColumn`. On `MmapCollection`, raw `.vec` pages stay clean & reclaimable in OS page cache while dirty heap drops to `744.1 MiB` (`SQ8`) / `377.7 MiB` (`SQ4`) at `1M × 768` — note that building the quantized index in the same process touches all file-backed `.vec` pages once, so `ru_maxrss` includes clean page cache (`3,678 MiB`) even though dirty `peak memory footprint` is `744.1 MiB`.
  2. **Persisted on-disk `RULQ1` sidecars (`#102` Slice 4 / `#357`):** `MmapCollection::{persist_ann, load_persisted_ann, open_or_build_ann}` now persists 128-byte-aligned `.rulq` sidecars bound fail-closed to `(table, epoch, vec_checksum)`, cutting `1M × 768` cold open+ANN from `225.9 ms` / `814.4 ms` down to **`0.27 ms` / `0.39 ms`** and kernel dirty `peak memory footprint` from `744.1 MiB` down to **`3.57 MiB` (L2) / `3.71 MiB` (Cosine)** (see [`bench_trading_2026-12-21.md`](bench_trading_2026-12-21.md)). HNSW graphs remain in-RAM only.
  3. **ISA & `RUSTFLAGS` dependence:** Direct-SIMD `u8` throughput requires `RUSTFLAGS="-C target-cpu=native"` (ARMv8.2-A NEON `UABD + UDOT` or x86 AVX2); baseline SSE2 and WASM builds will have lower multipliers.
  4. **Normative `f64` exact baseline:** Speedups compare against production `rulite_index::nearest_k` / `nearest_k_le_bytes` (strict-order `f64` accumulation + 64-float L2 early-out), matching `#9`'s exact contract.
  5. **Global `[lo, hi]` bounds:** Strongly anisotropic per-dimension scales lose resolution compared to per-dimension quantization.

## Re-run Commands

```bash
export RUSTFLAGS="-C target-cpu=native"
# 1. 1M x 128 uniform + clustered + 100k x 768 rotated-interleaved bench
cargo run --release --bin vector_bench -- quant

# 2. 1M x 768 (2.86 GiB) disk-resident mmap ANN bench + kernel footprint
cargo build --release -p rulite-vec --example mmap_ann_bench
./target/release/examples/mmap_ann_bench --dir /tmp/rulite_1m768 --rows 1000000 --dim 768 --metric l2 --mode build
./target/release/examples/mmap_ann_bench --dir /tmp/rulite_1m768 --queries 16 --mode interleaved
/usr/bin/time -l ./target/release/examples/mmap_ann_bench --dir /tmp/rulite_1m768 --queries 16 --mode isolated-sq8
rm -rf /tmp/rulite_1m768
```
