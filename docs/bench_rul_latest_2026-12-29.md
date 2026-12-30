# Audit & A/B Benchmark — `rul-lang/rul` `main` @ `9611a265`, PR `#132`, and `exec_hash_join_sum_i64` vs `JoinBuildTable` (`#475`)

Audited and measured on **2026-12-29** (UTC `2026-12-30T00:47–01:12Z`) against `AIKitLLC/rul-sqlite` `main` @ `043d599` (workspace `rul` pinned at `e63c76b5af0c539a3f598c9ca81a812d28ad1fe4`, tag `v1.3.3`).

## Host, Toolchain & Contention Disclosure

- **Hardware / OS:** Apple M1 Max (`arm64`, 10 cores: 8P + 2E, 32 GiB RAM), macOS
- **Disk free on `/`:** `11–15 GiB` during runs (workspace `CARGO_TARGET_DIR` reused; isolated probe in `/tmp/rul-latest-probe` totaled ~`50 MiB`: `15 MiB` shallow clone + `35 MiB` release target)
- **Host Load Average (SEVERE external contention):**
  - `sha256_rul_ab` & `rul_join_vs_spill_ab` (`task-107`): `190.73 -> 207.18 -> 216.75` (1-min load avg)
  - `rul@9611a265` AOT probe (`task-118`): `235.18 -> 336.65 -> 334.46`
  - In-dylib 1,024-block loop probe: `305.03`
- **How to read timings under load `191–337`:** Preemption spikes severely skew `median`/`p95`/`max` (e.g., identical code paths `flat_jbt_sum_l` and `flat_jbt_adaptive` on `left-small` varied `6.0 ms` vs `18.4 ms` median while `min` stayed tight at `2.65 ms` vs `2.82 ms`). Every table reports **`median (min–max, p95)`** alongside **load-independent metrics**: heap `alloc_calls`, `alloc_bytes`, `peak_live_bytes`, isolated `/usr/bin/time -l` `maximum resident set size` / `peak memory footprint` (divided by `1,048,576`, `swaps == 0`), Mach-O `__text` bytes, and `otool -tv` instruction counts. **Quiet-host re-run is required before locking wall-clock regression gates.**

---

## 1. Upstream `rul-lang/rul` Status Audit

- **Latest `main` commit:** `9611a26576a6ee128d1e6c8c4c97cd739b239136` (`2026-12-30T00:06:58Z`) — `perf(stdlib): optimize json_tape hot paths in pure Rul (#146)`.
- **Delta vs `rul-sqlite` pinned `e63c76b5` (`v1.3.3`):** `ahead_by: 9, behind_by: 0` (all 9 commits merged after `v1.3.3` release on `2026-12-24T08:00:18Z`; **no `v1.3.4`/`v1.4.0` tag or release published yet**).
- **Byte-identity check vs pinned `e63c76b5`:** `src/cas.rs` and `stdlib/sha256.rul` are **byte-identical** between `e63c76b5` and `9611a265`.
- **Open PR `rul#132` (`perf(engine): fuse >=/<= comparisons and CmpLt in L1TilePlan`):**
  - State: **`OPEN`** (`isDraft: false`, `mergeable: MERGEABLE`, head `perf/l1-tile-cmp-ge-le-lt-fusion`, updated `2026-12-29T14:25:55Z`).
  - CI: **8/8 checks `SUCCESS`** (Format/Clippy/Test/Diff, Kani bounded model checking, Native AArch64 Linux ELF64, Native Apple Silicon macOS Mach-O 64 & kqueue, Native Windows x64 PE32+, CLA, Contributor trust, Superagent Security Scan).
  - Relevance to `rul-sqlite`: **High (primary `rul` PR that directly accelerates Tier-2 `L1TilePlan` `>=`/`<=`/`<` queries)**; PR body reports `4.43×–7.38×` unzoned and `7.84×–9.90×` zoned on 1M-row `Square` (upstream author's M1 Max measurement — not independently re-run here).
- **`crates.io/rul` blocker status:**
  - `https://crates.io/api/v1/crates/rul` returns `max_version = "0.1.0"`, `max_stable_version = "0.1.0"`, `newest_version = "0.1.0"` (single published version, `2026-10-28T09:06:40.484836Z`, `yanked: false`).
  - **Still blocks** publishing `rulite-rul` and dependent crates on `crates.io` (`8/14` crates live, `6` blocked as recorded in `CHANGELOG.md` `v0.5.0`).

### Audit of All 9 PRs After `v1.3.3` (`e63c76b5..9611a265`)

| PR | SHA | Merged (UTC) | Summary | Direct Benefit to `rul-sqlite`? |
|---:|---|---|---|---|
| `#131` | `28ed0359` | `2026-12-28` | AOT 32-bit `ror` lowering (`x86_64`/`AArch64`) + Linux `MADV_NOHUGEPAGE` | Indirect only (`rul-sqlite` uses Tier-2 engine & `cas`, not AOT executables) |
| `#130` | `d83641ac` | `2026-12-28` | AOT SIMD `u8x1` byte-scan lowering & `u8->i64->u8` cast-pair peeling | Indirect only (AOT codegen) |
| `#135` | `b38d711e` | `2026-12-28` | Optimizer `O(N)` leaf/wrapper inlining & intra-block `LocalSet->LocalGet` forwarding | Minor / only for `rul link --optimize` / `rul build -O` executable/RLFX programs |
| `#137` | `2d2d9bbb` | `2026-12-29` | Linux `vDSO` fast path for `SysClockGettime` (`x86_64`/`AArch64`) | None (Linux syscall AOT only) |
| `#138` | `9cdadb8c` | `2026-12-29` | AOT `O(N)` hot-loop local register caching (`x86_64`/`AArch64`) | Indirect only (helps `stdlib/sha256.rul` AOT loops, not Tier-0/Tier-2) |
| `#140` | `67cda51e` | `2026-12-29` | AOT canonical **straight-line** SHA-256 block compress -> `SHA-NI` / `ARMv8 Crypto` | **NO for `stdlib/sha256.rul`** (see §3: `func 1` uses 3 `Loop`s -> `0` `sha256h` insns!); **YES** only for custom straight-line compress functions with amortized multi-block loops |
| `#143` | `e2e183b0` | `2026-12-29` | `--target-cpu=<profile>` (`native`, `armv8.2-a+crypto`, `x86-64-v3/v4[+sha]`) | Verified working on macOS ARM64 (`-480 B` `__text` on `#140` dylib); not used by `rulite-rul` Tier-2 |
| `#144` | `908eaa29` | `2026-12-29` | Linux `io_uring` batched/fixed-buffer backend w/ `epoll` fallback | None (Linux networking AOT only) |
| `#146` | `9611a265` | `2026-12-30` | Pure-Rul `stdlib/json_tape.rul` hot-path optimizations | None (`rul-sqlite` does not embed `json_tape.rul`) |

---

## 2. `rul::cas::exec_hash_join_sum_i64` vs `JoinBuildTable` / `#463` A/B Benchmark

Command (`CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target`, `RUSTFLAGS="-C target-cpu=native"`, `load avg 207.18 -> 216.75`):

```bash
RUSTFLAGS="-C target-cpu=native" cargo run --locked --release -p rulite-rul --example rul_join_vs_spill_ab -- --iters 15 --with-rss
```

Implementations compared (all verified for exact `i64` parity on every workload + edge keys `i64::MIN`/`i64::MAX`/`-1`/`0`/`1<<40` for `i64` paths):
- `rul_cas`: actual `rul::cas::exec_hash_join_sum_i64` (3 parallel Vecs `occupied`/`slot_keys`/`slot_sums` = `17 B/slot` @ `<=50%` load, always builds on `left`).
- `spill_jbt_pairs`: actual `rulite_kernels::spill_hash_join_pairs` (unbounded `512 MiB` budget -> `#463` `JoinBuildTable` in-memory fast path + MSB radix sort + sorted `Vec<(u32, u32)>` materialization, then sums `vals_left[l]`). Pre-converted `f64` key slices excluded from timing.
- `flat_jbt_sum_l`: AoS flat open-addressed join-sum mirror (`FlatJoinSlot = 24 B`, single `Vec`, `<=75%` load, SplitMix64 hash, builds on `left`).
- `flat_jbt_adaptive`: same AoS flat mirror, builds on the smaller side (`sum` on `left` when `|L| <= |R|`, multiplicity `count` on `right` then probe `left` when `|R| < |L|`).
- `std_hashmap`: `std::collections::HashMap<i64, i64>` (baseline from `rul_cas_ab.rs`).

| Case | Impl | median (min–max, p95) µs | vs `rul_cas` (med) | alloc calls | alloc bytes (MiB) | peak live (MiB) | subproc RSS / footprint (MiB) | Parity |
|---|---|---:|---:|---:|---:|---:|---:|---|
| balanced (`L=100k, R=100k, dom=50k`) | `rul_cas` | 6,915.2 (1,275.9–169,847.4, p95=169,847.4) | 1.00× | 3 | 4.250 | 4.250 | 10.03 / 9.30 | PASS (`1001475542`) |
| balanced (`L=100k, R=100k, dom=50k`) | `spill_jbt_pairs` | 223,357.4 (23,647.5–697,878.6, p95=697,878.6) | 0.03× | 30,658 | 5.215 | 4.217 | 10.06 / 9.30 | PASS (`1001475542`) |
| balanced (`L=100k, R=100k, dom=50k`) | `flat_jbt_sum_l` | 8,313.0 (1,561.1–56,735.8, p95=56,735.8) | 0.83× | 1 | 6.000 | 6.000 | 11.78 / 11.03 | PASS (`1001475542`) |
| balanced (`L=100k, R=100k, dom=50k`) | `flat_jbt_adaptive` | 7,232.6 (1,678.8–143,825.0, p95=143,825.0) | 0.96× | 1 | 6.000 | 6.000 | 11.78 / 11.03 | PASS (`1001475542`) |
| balanced (`L=100k, R=100k, dom=50k`) | `std_hashmap` | 18,907.6 (4,792.4–266,175.0, p95=266,175.0) | 0.37× | 1 | 2.125 | 2.125 | 7.91 / 7.17 | PASS (`1001475542`) |
| right-small (`L=200k, R=2k, dom=4k`) | `rul_cas` | 3,432.2 (612.0–119,437.2, p95=119,437.2) | 1.00× | 3 | 8.500 | 8.500 | 15.12 / 14.41 | PASS (`500393069`) |
| right-small (`L=200k, R=2k, dom=4k`) | `spill_jbt_pairs` | 38,410.6 (5,611.1–272,434.3, p95=272,434.3) | 0.09× | 388 | 1.140 | 1.080 | 8.08 / 7.30 | PASS (`500393069`) |
| right-small (`L=200k, R=2k, dom=4k`) | `flat_jbt_sum_l` | 614.3 (558.0–112,894.8, p95=112,894.8) | 5.59× | 1 | 12.000 | 12.000 | 18.59 / 17.86 | PASS (`500393069`) |
| right-small (`L=200k, R=2k, dom=4k`) | `flat_jbt_adaptive` | 11,899.7 (2,667.0–139,028.7, p95=139,028.7) | 0.29× | 1 | **0.094** | **0.094** | **6.66 / 5.92** | PASS (`500393069`) |
| right-small (`L=200k, R=2k, dom=4k`) | `std_hashmap` | 16,067.0 (3,789.5–144,489.3, p95=144,489.3) | 0.21× | 1 | 4.250 | 4.250 | 10.84 / 10.11 | PASS (`500393069`) |
| left-small (`L=2k, R=200k, dom=4k`) | `rul_cas` | 17,416.2 (2,356.2–211,382.4, p95=211,382.4) | 1.00× | 3 | **0.066** | **0.066** | **5.09 / 4.34** | PASS (`490204272`) |
| left-small (`L=2k, R=200k, dom=4k`) | `spill_jbt_pairs` | 104,321.3 (9,571.3–320,490.7, p95=320,490.7) | 0.17× | 400 | 1.140 | 1.080 | 6.59 / 5.81 | PASS (`490204272`) |
| left-small (`L=2k, R=200k, dom=4k`) | `flat_jbt_sum_l` | 6,012.3 (2,648.6–49,433.4, p95=49,433.4) | 2.90× | 1 | 0.094 | 0.094 | 5.12 / 4.39 | PASS (`490204272`) |
| left-small (`L=2k, R=200k, dom=4k`) | `flat_jbt_adaptive` | 18,391.6 (2,819.3–237,667.7, p95=237,667.7) | 0.95× | 1 | 0.094 | 0.094 | 5.16 / 4.42 | PASS (`490204272`) |
| left-small (`L=2k, R=200k, dom=4k`) | `std_hashmap` | 26,894.0 (4,595.8–268,465.9, p95=268,465.9) | 0.65× | 1 | 0.066 | 0.066 | 5.11 / 4.38 | PASS (`490204272`) |
| shifted `<<20` (`L=100k, R=100k, dom=50k`) | `rul_cas` | 1,457.2 (1,194.0–56,081.0, p95=56,081.0) | 1.00× | 3 | 4.250 | 4.250 | 10.03 / 9.30 | PASS (`997166485`) |
| shifted `<<20` (`L=100k, R=100k, dom=50k`) | `spill_jbt_pairs` | 173,203.2 (55,659.5–491,175.6, p95=491,175.6) | 0.01× | 30,599 | 5.214 | 4.216 | 10.08 / 9.31 | PASS (`997166485`) |
| shifted `<<20` (`L=100k, R=100k, dom=50k`) | `flat_jbt_sum_l` | 21,074.8 (1,432.5–201,008.5, p95=201,008.5) | 0.07× | 1 | 6.000 | 6.000 | 11.78 / 11.03 | PASS (`997166485`) |
| shifted `<<20` (`L=100k, R=100k, dom=50k`) | `flat_jbt_adaptive` | 16,240.0 (1,404.4–99,744.5, p95=99,744.5) | 0.09× | 1 | 6.000 | 6.000 | 11.78 / 11.03 | PASS (`997166485`) |
| shifted `<<20` (`L=100k, R=100k, dom=50k`) | `std_hashmap` | 67,376.5 (3,877.6–374,339.2, p95=374,339.2) | 0.02× | 1 | 2.125 | 2.125 | 7.94 / 7.20 | PASS (`997166485`) |

**Exact deterministic takeaways (load-independent):**
1. **`rul::cas::exec_hash_join_sum_i64` beats `spill_hash_join_pairs` by `~4×–47×` (by `min`) for fused join-sum**, because `spill_hash_join_pairs` must allocate `dup_lists` `Vec<Vec<u32>>` (**`30,599–30,658` allocations** on `100k × 100k` @ `dom=50k`), materialize `~200k` `(u32, u32)` pairs, and MSB-radix-sort them. Do **not** replace fused join-sum with `spill_hash_join_pairs` when the output fits in RAM.
2. **`rul_cas` SoA (`17 B/slot`, 3 allocs) uses `29%` less table heap than 24 B AoS `FlatJoinSlot`** (`4.250` vs `6.000 MiB` at `100k`, `0.066` vs `0.094 MiB` at `2k`) and preserves fast `min` latency on shifted `<<20` keys (`1,194.0 µs` vs `1,404.4 µs` AoS and `3,877.6 µs` `std::HashMap`), confirming `rul#113` SplitMix64 avalanche holds.
3. **Where `rul_cas` leaves real memory on the table:** `right-small (L=200k, R=2k)`. Because `exec_hash_join_sum_i64` always builds on `left`, it allocates **`8.500 MiB` (`15.12 MiB` RSS / `14.41 MiB` footprint)** vs **`0.094 MiB` (`6.66 MiB` RSS / `5.92 MiB` footprint)** when adaptively counting `keys_right` and probing `left` — a **`90.4×` table-heap reduction (`-8.46 MiB` RSS)**. *(Wall-clock comparison on `right-small` `flat_jbt_adaptive` vs `flat_jbt_sum_l` was confounded by load `207` P/E-core scheduling — note `min` `2,667` vs `558 µs` — and needs a quiet-host re-run.)*

---

## 3. SHA-256: Pure-Rust vs Tier-0 `stdlib/sha256.rul` vs `rul@9611a265` AOT (`#140` ARMv8 Crypto & `#143` `--target-cpu=native`)

### 3A. Workspace `sha256_rul_ab` (`rul@e63c76b5`, Tier-0 interpreted RLFX, `load avg 207.18`)

Command:
```bash
RUSTFLAGS="-C target-cpu=native" cargo run --locked --release -p rulite-rul --example sha256_rul_ab
```
(`/usr/bin/time -l`: `1.02 real`, `0.05 user`, `0.00 sys`, `4,308,992 B` = `4.11 MiB` max RSS, `2,851,248 B` = `2.72 MiB` peak footprint, `0` swaps, `794,170,731` instructions retired.)

| Input size | iters | Rust median (min–max, p95) µs | Rust MiB/s | `rul` Tier 0 median (min–max, p95) µs | `rul` MiB/s | ratio (`rul` / rust) | Peak RSS (MiB) | Parity |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `0 B` (empty) | 15 | 0.333 (0.250–0.500, p95=0.500) | — | 249.3 (181.0–1,150.8, p95=1,150.8) | — | 749× slower | 3.91 | PASS (32 B) |
| `3 B` (`"abc"`) | 15 | 0.334 (0.291–0.541, p95=0.541) | 8.57 | 282.6 (177.9–771.2, p95=771.2) | 0.01 | 846× slower | 3.98 | PASS (32 B) |
| `64 B` (1 block) | 15 | 0.667 (0.584–1.167, p95=1.167) | 91.51 | 844.9 (274.8–71,723.5, p95=71,723.5) | 0.07 | 1,267× slower | 4.06 | PASS (32 B) |
| `4 KiB` chunk | 5 | 20.958 (20.500–24.417, p95=24.417) | 186.38 | 75,795.8 (10,714.3–436,139.1, p95=436,139.1) | 0.05 | 3,617× slower | 4.08 | PASS (32 B) |

### 3B. Isolated `rul@9611a265` Native AOT Mach-O 64 Probe (`/tmp/rul-latest-probe`, `load avg 235–337`)

`rul` CLI (`9611a265`, 0 external deps) compiled cleanly on macOS ARM64 (`3.9 MiB` binary, `35 MiB` temp target) and built `MH_DYLIB` shared libraries natively with **both** `--target-cpu=baseline` and `--target-cpu=native` (`arm_crc,arm_lse,arm_neon,arm_sha2`).

#### Binary Code-Size & Disassembly Verification (`otool -l` & `otool -tv`)

| Artifact | Target CPU | File Size (B) | `__text` Size (B) | `sha256{h,h2,su0,su1}` insns | Key Finding |
|---|---|---:|---:|---:|---|
| `libstdlib_base.dylib` | `baseline` | 33,453 | 13,044 (`0x32f4`) | **0** | `#140` **does not trigger** on `stdlib/sha256.rul` (`func 1` has 3 `Loop`s) |
| `libstdlib_native.dylib` | `native` | 33,453 | 13,044 (`0x32f4`) | **0** | `otool -tv` disassembly **100% identical** to baseline (43 B file diff = UUID/codesign only) |
| `libstraight_base.dylib` | `baseline` | 33,421 | 2,700 (`0x0a8c`) | **56** | `#140` triggers on straight-line 64-round `compress` (incl. runtime check + scalar fallback) |
| `libstraight_native.dylib` | `native` | 33,421 | **2,220 (`0x08ac`)** | **56** | `#143` removes runtime dispatch + scalar fallback (**`-480 B` / `-17.8%` `__text`**) |
| `libstraight_loop_base.dylib` | `baseline` | 33,421 | 2,764 (`0x0acc`) | **56** | 1,024-block loop inside Rul amortizing `RLFX` entry trampoline |
| `libstraight_loop_native.dylib` | `native` | 33,421 | **2,284 (`0x08ec`)** | **56** | **`-480 B` / `-17.4%` `__text`** |

#### Throughput, Latency & Peak RSS (C `dlopen` Host vs Standalone Pure-Rust `sha256_bytes`)

| Size | Backend | med (min–max, p95) µs | thr med / min (MiB/s) | Peak RSS / footprint (MiB) | Notes |
|---:|---|---:|---:|---:|---|
| `64 B` | `rust_sha256` (`-C target-cpu=native`) | 0.666 (0.583–0.750, p95=0.750) | 91.64 / 104.70 | — | scalar Rust |
| `64 B` | `c-scalar` (`-O2`) | 0.000 (0.000–1.000, p95=1.000) | — | 1.66 / 1.13 | 1 µs `bench_aot.c` printf rounding |
| `64 B` | `libstdlib_base.dylib` | 12.0 (11.0–15.0, p95=15.0) | 5.09 / 5.55 | 1.75 / 1.19 | NIST `"abc"` + payload parity PASS |
| `64 B` | `libstdlib_native.dylib` | 175.0 (13.0–660.0, p95=660.0) | 0.35 / 4.69 | 1.75 / 1.19 | preemption spike (`min` 13 vs 11 µs) |
| `64 B` | `libstraight_{base,native}` (`straight` / `straight-pre`) | 0.0–1.0 (0.0–1.0) | ~61.0 | 1.72–1.73 / 1.16–1.17 | below 1 µs print resolution |
| `4 KiB` | `rust_sha256` (`-C target-cpu=native`) | 21.041 (20.542–70.792, p95=70.792) | **185.65 / 190.16** | — | scalar Rust |
| `4 KiB` | `c-scalar` (`-O2`) | 20.0 (20.0–21.0, p95=21.0) | **195.31 / 195.31** | 1.64 / 1.13 | `swaps=0` |
| `4 KiB` | `libstdlib_base.dylib` | 154.0 (61.0–4,736.0, p95=4,736.0) | 25.37 / 64.04 | 1.75 / 1.19 | **~176× faster than Tier-0 min**; `3.0×` slower than Rust |
| `4 KiB` | `libstdlib_native.dylib` | 60.0 (57.0–584.0, p95=584.0) | 65.10 / 68.53 | 1.75 / 1.19 | **~188× faster than Tier-0 min**; `2.8×` slower than Rust |
| `4 KiB` | `libstraight_base` (`straight` / `straight-pre`) | 29.0 / 30.0 (28.0–31.0 / 29.0–51.0) | 134.70 / 130.21 | 1.72–1.73 / 1.16–1.17 | **64 `c_export` calls** erase `#140` win |
| `4 KiB` | `libstraight_native` (`straight` / `straight-pre`) | 30.0 / 30.0 (28.0–2,395.0 / 29.0–134.0) | 130.21 / 130.21 | 1.73 / 1.17 | same RLFX trampoline bottleneck |
| `64 KiB` | `rust_sha256` (`-C target-cpu=native`) | 347.000 (337.000–1,128.083, p95=1,128.083) | **180.12 / 185.46** | — | scalar Rust |
| `1 MiB` | `rust_sha256` (`-C target-cpu=native`) | 18,946.9 (5,389.7–197,396.4, p95=197,396.4) | 52.78 / **185.54** | — | `min` matches `4 KiB`/`64 KiB` (~185–190 MiB/s) |
| `1 MiB` | `c-scalar` (`-O2`) | 40,813.0 (8,481.0–196,426.0, p95=196,426.0) | 24.50 / 117.91 | 2.64 / 2.14 | `swaps=0` |
| `1 MiB` | `libstraight_base` / `native` (`straight`, 16,384 calls) | 91,169 / 88,573 (min 34,826 / 16,073) | 10.97 / 11.29 | 2.73 / 2.17–2.19 | per-block `c_export` overhead dominates |
| `1 MiB` | `libstraight_base` / `native` (`straight-pre`, 16,384 calls) | 102,561 / 127,021 (min 12,262 / 16,178) | 9.75 / 7.87 | 2.73 / 2.19 | `ldaxr`/`stlxr` + `0xe18` zero per call |
| **`1 MiB`** | **`libstraight_loop_base.dylib` (16 calls × 1,024 blk)** | **726.0 (583.0–1,581.0, p95=1,581.0)** | **1,377.4 / 1,715.3** | **1.73** | **exact parity `h0=0x0c92c7c3`; `9.24×` faster than Rust `min`!** |
| **`1 MiB`** | **`libstraight_loop_native.dylib` (16 calls × 1,024 blk)** | **1,405.0 (606.0–5,322.0, p95=5,322.0)** | **711.7 / 1,650.2** | **1.73** | **exact parity `h0=0x0c92c7c3`; `8.89×` faster than Rust `min`!** |

**Critical Root-Cause Finding (`otool -tv` on `libstraight_native.dylib` at `0x330..0x39c`):**
Every `RLFX` `c_export` entry acquires a lock-free pooled context via `ldaxr`/`stlxr` atomic CAS and zeroes the entire `0xe18`-byte (~3.6 KiB) context page (`stp xzr, xzr, [x12], #0x10`). Crossing `c_export` once per 64-byte block costs `~300–450 ns` of trampoline overhead, dropping effective throughput from **`1,715 MiB/s` (`9.2×` faster than scalar Rust)** down to **`130 MiB/s` (`0.7×` scalar Rust)**! Amortizing the loop inside Rul (`1,024` blocks/call, `pre-packed` `i64` words) immediately unlocks the real M1 Max ARMv8 Crypto hardware ceiling (`~1.65–1.72 GiB/s`).

*(Honest caveat: `straight_loop` reuses pre-packed `i64` words `buf[8..24]` and omits per-block `u8 -> i64` big-endian unpacking; real streaming `u8` hashing will sit somewhat below `1.7 GiB/s`.)*

---

## 4. Honest Go / No-Go Recommendations

| Decision | Verdict | Concrete Rationale |
|---|---|---|
| Bump `rul-sqlite` pin from `e63c76b5` to `9611a265` **now** | **NO-GO (wait)** | `src/cas.rs` and `stdlib/sha256.rul` are byte-identical; all 9 merged PRs target AOT executables / Linux `vDSO` / `io_uring` / `json_tape.rul`. Zero Tier-2 columnar query gain, and no `v1.3.4`/`v1.4.0` release tag exists yet. |
| Track & adopt **`rul#132`** (`L1TilePlan` `>=`/`<=`/`<`) once merged | **GO** | Only active upstream change directly speeding up `rul-sqlite` Tier-2 queries (`8/8` CI green, `MERGEABLE`). Re-run `scale_matrix` / Q2 on a quiet host after merge and tag bump. |
| Replace `crates/store` / `rulite-digest` pure-Rust `sha256_bytes` with `stdlib/sha256.rul` (Tier-0 or AOT) | **NO-GO** | Tier-0 is `522×–3,617×` slower; even AOT `stdlib/sha256.rul` (`rul@9611a265`) emits **0** `sha256h` instructions and is `2.8×–3.0×` slower than scalar Rust (`65 vs 186 MiB/s`). Revisit only if upstream unrolls `stdlib/sha256.rul` `func 1` to straight-line **and** keeps the multi-block loop inside Rul (plus byte-level packing). |
| Replace `rul::cas::exec_hash_join_sum_i64` with `spill_hash_join_pairs` | **NO-GO** | `spill_hash_join_pairs` is for bounded-memory spill and pair materialization (`30.6k` allocs, `4×–47×` slower by `min` on `100k × 100k`). |
| Add optional adaptive build-side (`right`-small) path in `rulite-kernels` (or upstream `rul::cas`) | **CONDITIONAL GO** | Saves **`90.4×` table heap (`8.500 -> 0.094 MiB`, `-8.46 MiB` RSS)** when `|R| << |L|`. Re-benchmark on a quiet host (`load avg < 2`) before committing production code. |
| Resolve `crates.io/rul 0.1.0` blocker | **P0 EXTERNAL BLOCKER** | Still stuck at `0.1.0` (`2026-10-28`); blocks publishing `rulite-rul` and 5 dependent crates (`8/14` live). Coordinate release with `rul-lang/rul` maintainers. |
| Quiet-host follow-up for `vitals_lock.json` | **REQUIRED** | All timings in this report ran under `load avg 191–337`. Re-run `sha256_rul_ab`, `rul_join_vs_spill_ab`, and `bench_loop` when host load `< 2` before updating any measured baseline lock. |
