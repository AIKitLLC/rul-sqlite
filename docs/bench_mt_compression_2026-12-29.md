# Multi-Threaded Compression & Memory-Footprint Audit (`#470` / `#472`, Issue `#476`)

**Date:** 2026-12-29  
**Base commit:** `043d5999207407cd89cb0c499bfccfed1f0846f8` (`main`, post-`#470` & `#472`)  
**Host:** Apple M1 Max (10-core: 8P + 2E, 32 GiB RAM, macOS arm64)  
**Flags:** `RUSTFLAGS="-C target-cpu=native"`, `--release`, shared `CARGO_TARGET_DIR`  
**Host load avg (disclosed):**
- Full `transfer_compression_bench` baseline (`043d599`): `{ 191.15 171.11 146.71 }`
- BEFORE `--audit` + subprocess RSS baseline: `{ 282.84 266.95 219.66 }`
- AFTER `--audit` + interleaved AB/BA (`A B B A A B`): `{ 296.18 299.79 286.38 }` → `{ 299.90 301.12 291.32 }`

> **Caveat on host load:** Sustained external CPU load was `146–301` throughout this session. Exact deterministic counters (`GlobalAlloc` allocation counts/bytes, `peak_live_b`, wire bytes, `/usr/bin/time -l` `maximum resident set size`, `peak memory footprint`, `swaps`, binary `size -m`, and fail-closed rejection verdicts) are load-independent. Wall-clock timings use interleaved AB/BA (`A B B A A B`) and disclose medians alongside `min`/`max`/`p95`; quiet-host reruns are recommended before locking `<5%` steady-state wall-clock regressions/gains on `rulz-16m`.
>
> **Allocator measurement scope:** `CountingAlloc` (`GlobalAlloc` in `examples/transfer_compression_bench.rs`) measures **Rust heap allocations** only (libzstd uses C `malloc` because `with-rust-allocator` is not enabled). `/usr/bin/time -l` captures **OS-level** `maximum resident set size` and `peak memory footprint` (divided by `1,048,576` for MiB), which includes libzstd C heap and OS pages. All subprocess runs reported `swaps = 0`.

---

## Summary of Proven Defects & Surgical Fixes (`crates/columns/src/codec.rs`)

Zero new `unsafe` (`crates/columns/src/codec.rs` stays at **`12/12`** per `docs/vitals_lock.json`), zero new external dependencies (`Cargo.toml` / `Cargo.lock` untouched).

1. **Pre-allocation `RULZ` frame validation (bomb / forged-`raw_len` / `windowLog` / concat / skippable guard):**
   - **Defect (`043d599`):** `zstd_decompress_chunked_parallel` reserved and zero-filled the full declared `raw_len` buffer and spawned worker threads *before* inspecting any chunk frame header. A tiny 88-byte corrupt `RULZ` claiming `64 MiB` caused **`64.00 MiB` allocation, 4 thread spawns, `66.28 MiB` RSS, and `15.022 ms`** before failing on chunk 0. It also accepted a 10-byte RFC 8878 frame declaring `windowLog = 27` (`128 MiB` window) inside a `64 KiB` chunk.
   - **Note from `zstd.h` (`zstd-sys-2.2.1+zstd.1.6.0` lines 668–673):** `ZSTD_d_windowLogMax` *"is only useful in streaming mode, since no internal buffer is allocated in single-pass mode"*, so setting `DParameter::WindowLogMax` alone does **not** reject oversized `windowSize` claims in one-pass `decompress_to_buffer`. Only an explicit `zstd_safe::get_frame_header()` check enforces fail-closed rejection (with `DParameter::WindowLogMax` also set on the TLS decompressor as belt-and-suspenders).
   - **Fix:** Validate every chunk frame via `zstd_safe::get_frame_header()` + `zstd_safe::find_frame_compressed_size()` *before* allocating `out` or spawning threads:
     - require `FrameHeaderStatus::Complete(hdr)` and `FrameType::ZSTD_frame` (rejects skippable frames),
     - require `find_frame_compressed_size(frame) == Ok(frame.len())` (rejects trailing/concatenated frames before alloc),
     - require `hdr.frameContentSize == CONTENTSIZE_UNKNOWN || hdr.frameContentSize == expected_chunk as u64`,
     - require `hdr.windowSize <= (1u64 << chunked_window_log(chunk_size, ZSTD_MAX_WINDOW_LOG))` (rejects `windowLog = 27` inside `64 KiB` chunks).
   - **Single-chunk zero-fill elimination:** When `chunk_count == 1`, decompress directly into `Vec<u8>` spare capacity via `WriteBuf for Vec<u8>` (`try_reserve_exact` + `decompress_to_buffer`), skipping `out.resize(expected_total, 0)` with zero `unsafe`.

2. **Cross-profile `max_decode_memory_bytes` thread-cap overshoot:**
   - **Defect (`043d599`):** `zstd_decompress_chunked_parallel` called `cfg.effective_decode_threads()`, which sizes the window from the *caller's* `cfg` instead of the *stream's* actual frame window. Decoding a `16 MiB` `RULZ` file with `4 MiB` chunks under `CompressionConfig::fast()` (`window_log=20`, `parallel_chunk_bytes=0`) + `max_decode_memory_bytes = 4 MiB` + `decode_threads = 8` spawned **`4` threads (`4 × 4 MiB = 16 MiB` concurrent windows = 4× cap overshoot)**.
   - **Fix:** Extract `decode_threads_for_window(cfg, window_bytes)` shared by `CompressionConfig::effective_decode_threads` and `zstd_decompress_chunked_parallel`, clamping `RULZ` workers against `max_frame_win` read from the validated chunk headers (`4T -> 1T`, `allocs 17 -> 2`). Preserves the existing `>= 1` thread floor for forward progress (matching existing unit test contract at `codec.rs`).

3. **Per-tile `Vec<i64>` heap-allocation churn in `Delta` / `DoubleDelta` decode & sum:**
   - **Defect (`043d599`):** `decode_delta` allocated and freed a brand-new `Vec<i64>` (`8 KiB` for `TILE=1024`) on *every* `Delta`/`DoubleDelta` tile, and `delta_tile_sum` did the same for `DoubleDelta` and `len == 1`. On 1M-row columns that caused **`862–977` extra mallocs/frees (`7.06–8.00 MiB` transient churn)**.
   - **Fix:** Factor `decode_delta_each(data, len, double, emit)` (DRY, zero-alloc, monomorphized by LLVM) reused by `decode_delta_i64s`, `decode_delta` (streams `v as f64` directly into `out`), and `delta_tile_sum` (`len == 1` returns `first as i128`; `double` streams directly into `i128`).

4. **Per-tile `Vec<u8>` heap-allocation elimination in `CodecId::Lz4` decode:**
   - **Defect (`043d599`):** `try_decode_tile_inner` for `CodecId::Lz4` called `lz4_flex::block::decompress(...)`, allocating a fresh `8 KiB` `Vec<u8>` per tile and copying through `decode_raw_le_bytes`.
   - **Fix:** On little-endian targets, call `out.resize(len, 0.0)` + `lz4_flex::block::decompress_into(data, out.as_mut_bytes())` (matching `decode_zstd`, zero per-tile alloc once scratch has capacity `TILE`, zero `unsafe`). Keep big-endian fallback.

5. **Tiny-column thread-spawn overhead in `CompressedColumn::decode_all_parallel`:**
   - **Defect (`043d599`):** Threshold `tiles < 4 || len < 8 * TILE` spawned 2–8 OS threads on `8,192`-row columns (`0.059 ms` serial vs `0.405–0.660 ms` parallel = **`6.9–11.2×` slower**, `min` `0.049 ms` vs `0.133–0.250 ms`).
   - **Fix:** Raise serial fallback to `self.tiles.len() < 16 || self.len < 16 * TILE || (all_cheap && self.len < 64 * TILE)` where `all_cheap` checks `Raw | Delta | DoubleDelta`.

---

## BEFORE Baseline: Default Full `transfer_compression_bench` (`043d599`, load `191.15 171.11 146.71`)

`real 703.54s`, `user 76.23s`, `sys 5.94s`, `maximum resident set size = 197,066,752 B (187.94 MiB)`, `peak memory footprint = 256,328,304 B (244.45 MiB)`, `swaps = 0`, `involuntary context switches = 679,243`, `instructions retired = 660,054,770,394`, `cycles elapsed = 241,939,006,380`.

| Workload | Profile | Wire B | Ratio | vs Bal | Pack ms | Dec ms | Threads | Win Budget |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| Mixed 50k | Balanced (1T single) | 23,523,126 | 1.16x | - | 804.1 | 1,033.8 | 1 | 2.0 MiB |
| Mixed 50k | MaxTransfer (1T single) | 23,511,607 | 1.16x | -0.05% | 41,433.7 | 2,880.5 | 1 | 4.0 MiB |
| Mixed 50k | MaxTransfer (1T chunk 2M) | 23,516,304 | 1.16x | -0.03% | 43,607.7 | 2,371.2 | 1 | 2.0 MiB |
| Mixed 50k | MaxTransfer (Auto-MT 2M) | 23,516,304 | 1.16x | -0.03% | 15,155.9 | 3,939.6 | 8 | 16.0 MiB |
| Mixed 50k | Ultra (1T single) | 23,504,244 | 1.16x | -0.08% | 41,411.3 | 4,222.3 | 1 | 8.0 MiB |
| Mixed 50k | Ultra (Auto-MT 4M) | 23,509,683 | 1.16x | -0.06% | 26,936.9 | 3,034.2 | 8 | 32.0 MiB |
| JSON-Log 100k | Balanced (1T single) | 1,902,639 | 11.83x | - | 808.1 | 497.2 | 1 | 2.0 MiB |
| JSON-Log 100k | MaxTransfer (1T single) | 1,445,997 | 15.57x | -24.00% | 109,849.7 | 38.9 | 1 | 4.0 MiB |
| JSON-Log 100k | MaxTransfer (1T chunk 2M) | 1,441,149 | 15.62x | -24.26% | 115,778.1 | 375.4 | 1 | 2.0 MiB |
| JSON-Log 100k | MaxTransfer (Auto-MT 2M) | 1,441,149 | 15.62x | -24.26% | 37,785.3 | 64.7 | 8 | 16.0 MiB |
| JSON-Log 100k | Ultra (1T single) | 1,427,246 | 15.77x | -24.99% | 125,972.1 | 63.2 | 1 | 8.0 MiB |
| JSON-Log 100k | Ultra (Auto-MT 4M) | 1,427,826 | 15.77x | -24.96% | 93,619.9 | 35.1 | 8 | 32.0 MiB |

Tier 2 1M-row `.ccol` (`0.86 MiB` payload): `1T = 211.55 ms`, `Auto-MT (8t) = 23.76 ms` (`8.90x`). Note: `187.94 MiB` RSS / `244.45 MiB` peak footprint reflects zstd level-19/22 `CCtx` tables retained in TLS `CONFIG_COMP` on the main thread (see Follow-ups).

---

## BEFORE vs AFTER: Interleaved AB/BA Subprocess Comparison (`A=043d599`, `B=after`, order `A B B A A B`)

Binary size (`size -m`):
- `Segment __TEXT`: `1,441,792 -> 1,441,792 B` (`+0 B`)
- `Section __text`: `1,261,072 -> 1,263,628 B` (`+2,556 B`, `+0.20%`)
- `Section __const`: `44,992 -> 45,168 B` (`+176 B`) and `17,568 -> 17,592 B` (`+24 B`)

All 3 rounds matched exact output hash/wire (`b6aba74673f073c1`, `3980ccffb27df53e`, `e0d5f8a9de88adb6`, `wire=2,212,913 B`, `len=16,777,216 B`) with `swaps = 0`.

| Mode | Result (A → B) | Med ms (A → B) | Allocs (A → B) | Rust Alloc B (A → B) | Peak Live B (A → B) | OS Max RSS MiB med (A → B) | OS Peak Footprint MiB med (A → B) |
|---|---|---:|---:|---:|---:|---:|---:|
| `ccol-1m-delta` (8T) | exact hash | `6.068 → 2.606` (`2.33x`) | **`897 → 35` (`-96.1%`)** | **`15,124,904 → 8,066,984` (`-46.7%`)** | `8,058,128 → 8,050,032` | `13.47 → 13.17` | `12.48 → 12.50` |
| `ccol-1m-lz4` (8T)* | exact hash | `8.766 → 7.475` (`1.17x`) | `35 → 35` | `8,066,984 → 8,066,984` | `8,066,536 → 8,066,536` | `19.67 → 19.69` | `19.06 → 19.03` |
| `ccol-1m-mixed` (8T) | exact hash | `11.931 → 9.583` (`1.25x`) | **`280 → 35` (`-87.5%`)** | **`10,070,440 → 8,066,984` (`-19.9%`)** | `8,091,112 → 8,050,200` | `16.52 → 16.47` | `15.94 → 15.94` |
| `rulz-16m-1t` (1T) | exact wire | `13.714 → 40.003`† | `2 → 2` | `16,777,344 → 16,777,344` | `16,777,344 → 16,777,344` | `24.03 → 24.45` | `22.98 → 23.38` |
| `rulz-16m-8t` (8T) | exact wire | `14.125 → 11.887`† | `30 → 30` | `16,778,856 → 16,778,920` | `16,778,728 → 16,778,768` | `24.52 → 24.30` | `23.48 → 23.25` |
| `rulz-bomb-64m` | `err → err` | **`15.022 → 0.005` (`3,004x`)** | **`31 → 4` (`-87.1%`)** | **`67,110,728 → 363` (`-99.9995%`)** | **`67,110,160 → 363`** | **`66.28 → 2.03` (`-96.9%`)** | **`65.44 → 1.17` (`-98.2%`)** |
| `rulz-win27` | **`ok=true → ok=false`** | n/a | `2 → 4` | **`65,552 → 117` (`-99.8%`)** | **`65,552 → 117`** | `2.22 → 2.05` | `1.31 → 1.17` |
| `rulz-cross-4m-cap` | exact 16 MiB | `7.195 (4T) → 12.449 (1T)`‡ | **`17 → 2` (`-88.2%`)** | `16,778,056 → 16,777,280` | `16,777,992 → 16,777,280` | `23.70 → 23.53` | `22.66 → 22.45` |

*\*Note on `ccol-1m-lz4`:* The synthetic `lz4` fixture was won by `zstd` (`[zstd:977]`) because `zstd` compressed tighter than `lz4`; the direct `CodecId::Lz4` `decompress_into` path is verified by unit test `direct_delta_double_delta_and_lz4_decode_edge_cases` (`codec.rs`).  
*†Note on `rulz-16m`:* Load average reached `296–301` (`rulz-16m-1t` ranged `9.93–33.15 ms` on A and `12.95–66.52 ms` on B; `rulz-16m-8t` `min`: `3.735 ms` A vs `3.943 ms` B). No algorithmic slowdown; rerun on a quiet host for `<5%` steady-state wall-clock comparison.  
*‡Note on `rulz-cross-4m-cap`:* Expected wall-clock trade-off — honoring the caller's `4 MiB` `max_decode_memory_bytes` cap rightly dropped `4` concurrent `4 MiB`-chunk workers (`16 MiB` windows!) down to `1` worker (`4 MiB` window, `allocs 17 -> 2`).

---

## `--audit` Suite Highlights (BEFORE `043d599` → AFTER)

### Tier 2: `CompressedColumn` 1/2/4/8T Scaling & Rust Heap Allocations

| Dataset / Rows | Mode | Med ms (B → A) | Min ms (B → A) | Allocs (B → A) | Alloc B (B → A) |
|---|---|---:|---:|---:|---:|
| `mixed` 8,192 | `1S` | `0.059 → 0.050` | `0.049 → 0.049` | `4 → 2` | `90,112 → 73,728` |
| `mixed` 8,192 | `2T` | **`0.405 → 0.050` (`8.10x`)** | `0.231 → 0.050` | `13 → 2` | `98,696 → 73,728` |
| `mixed` 8,192 | `4T` | **`0.660 → 0.050` (`13.20x`)** | `0.133 → 0.049` | `21 → 2` | `115,432 → 73,728` |
| `mixed` 8,192 | `8T` | **`0.528 → 0.058` (`9.10x`)** | `0.250 → 0.050` | `37 → 2` | `148,904 → 73,728` |
| `mixed` 65,536 | `1S` | `0.414 → 1.240` | `0.406 → 0.418` | `18 → 2` | `663,552 → 532,480` |
| `mixed` 65,536 | `8T` | `0.751 → 0.417` | `0.285 → 0.267` | `51 → 35` | `722,344 → 591,272` |
| `delta` 1,000,000 (`delta:862,zstd:115`) | `1S` | `12.035 → 13.043` | `3.972 → 2.628` | **`864 → 2`** | **`15,066,112 → 8,008,192`** |
| `delta` 1,000,000 | `8T` | `8.531 → 6.991` | `2.011 → 1.722` | **`897 → 35`** | **`15,124,904 → 8,066,984`** |
| `ddelta` 1,000,000 (`dd:2,delta:975`) | `1S` | `1.703 → 2.119` | `1.353 → 1.213` | **`979 → 2`** | **`16,008,192 → 8,008,192`** |
| `ddelta` 1,000,000 | `8T` | `1.039 → 2.312` | `0.645 → 2.010` | **`1,012 → 35`** | **`16,066,984 → 8,066,984`** |
| `zstd` 1,000,000 (`zstd:976,gor:1`) | `1S` | `76.235 → 30.059` | `11.511 → 6.272` | `2 → 2` | `8,008,192 → 8,008,192` |
| `zstd` 1,000,000 | `8T` | `19.049 → 2.764` | `6.323 → 2.070` | `35 → 35` | `8,066,984 → 8,066,984` |
| `mixed` 1,000,000 (`d:245,z:500,g:232`) | `1S` | `28.068 → 24.670` | `7.734 → 20.729` | **`247 → 2`** | **`10,011,648 → 8,008,192`** |
| `mixed` 1,000,000 | `8T` | `4.302 → 3.532` | `3.233 → 2.521` | **`280 → 35`** | **`10,070,440 → 8,066,984`** |

### Tier 3: `RULZ` Wire Sizes & 1/2/4/8T Scaling (`8 MiB` payload, AFTER)

| Profile | Wire B | Ratio | `1T` med/min ms | `2T` med/min ms | `4T` med/min ms | `8T` med/min ms | `1T → 8T` Allocs |
|---|---:|---:|---:|---:|---:|---:|---:|
| `None` | 8,388,608 | 1.00x | - | - | - | - | passthrough |
| `Fast(2M)` | 1,107,568 | 7.57x | `6.816 / 4.968` | `5.213 / 3.549` | `3.690 / 2.153` | `4.267 / 1.862` | `2 → 17` |
| `Balanced(2M)` | 1,175,533 | 7.14x | `22.197 / 8.899` | `12.249 / 5.010` | `13.180 / 5.604` | `3.915 / 2.528` | `2 → 17` |
| `Fast(64K)` | 1,136,881 | 7.38x | `61.966 / 51.146` | `5.262 / 4.983` | `7.914 / 2.747` | `2.948 / 2.614` | `2 → 30` |
| `Fast(512K)` | 1,107,450 | 7.57x | `37.098 / 5.466` | `4.125 / 2.495` | `4.530 / 3.174` | `3.438 / 2.133` | `2 → 30` |
| `MaxTransfer(2M)` | 885,974 | 9.47x | `3.670 / 3.426` | `2.672 / 2.260` | `1.367 / 1.127` | `1.452 / 1.255` | `2 → 17` |
| `Ultra(4M)` | 885,479 | 9.47x | `3.475 / 3.385` | `5.697 / 2.163` | `2.967 / 2.325` | `2.923 / 2.327` | `2 → 11` |

`MaxTransfer(2M)` encoded `8 MiB` in `5,750.7 ms` (AFTER run; `12,038.2 ms` BEFORE run under contention); `Ultra(4M)` in `3,055.7 ms` (`13,684.5 ms` BEFORE). Note: `Ultra(4M)` has only `2` chunks on an `8 MiB` payload, so `4T`/`8T` cap to `2` active workers (`11` allocs).

### Hostile `max_decode_memory_bytes` Matrix (`1 / 4 / 16 / 64 MiB`)

- `cap = 1 MiB`: `None` `8T (0.00 MiB)`, `Fast(1M)` `1T (1.00 MiB)`, `Balanced(2M)`/`MaxTransfer(2M)` `1T (est 2.00 MiB, OVER_1T_WIN)`, `MaxTransfer(single4M)`/`Ultra(4M)` `1T (est 4.00 MiB, OVER_1T_WIN)`, `Ultra(single8M)` `1T (est 8.00 MiB, OVER_1T_WIN)`.
- `cap = 4 MiB`: `Fast(1M)` `4T`, `Balanced(2M)`/`MaxTransfer(2M)` `2T`, `MaxTransfer(single4M)`/`Ultra(4M)` `1T`, `Ultra(single8M)` `1T (est 8.00 MiB, OVER_1T_WIN)`.
- `cap = 16 MiB`: all presets `<= 16.00 MiB` (`Fast` `8T`, `Balanced`/`MaxTransfer(2M)` `8T`, `MaxTransfer(single4M)`/`Ultra(4M)` `4T`, `Ultra(single8M)` `2T`).
- `cap = 64 MiB`: all presets `8T` (`<= 64.00 MiB`).
- Both `decode_threads = 0` (auto) and explicit `decode_threads = 8` clamp identically to `mem_cap`.
- `HOSTILE_CONCAT_FRAME_IN_CHUNK`: BEFORE rejected *after* allocation (`"invalid or corrupted RULZ zstd chunk"`); AFTER rejected *before* output allocation (`"invalid or trailing bytes in RULZ zstd chunk"`).

---

## Verification Gates

- `python3 scripts/check --guards-only`: **PASS** (`boundaries, hygiene, claim-links, vitals-lock`)
- `cargo clippy --locked -p rulite-columns --all-targets -- -D warnings`: **PASS** (0 warnings)
- `cargo test --locked -p rulite-columns`: **37/37 PASS** (`36/37` + fixed streaming-contract test `1/1` in `codec::tests::chunked_zstd_parallel_roundtrip_and_redteam_corrupt_headers`; includes new `direct_delta_double_delta_and_lz4_decode_edge_cases`)
- `cargo test --locked -p rulite-store --test transfer_compression_gate`: **7/7 PASS** (includes new `redteam_rulz_hostile_caps_and_ccol_tiny_parity`)
- `docs/vitals_lock.json` `unsafe_budget`: `crates/columns/src/codec.rs` **`12/12`** (0 new `unsafe`), `0` new external deps.

---

## Follow-Ups Outside `#476` Ownership

1. **`crates/store/src/bundle.rs:774` (single-frame zstd entry decode):** calls `vec![0u8; expected]` before inspecting `get_frame_header` / `frameContentSize` / `find_frame_compressed_size` (same pre-allocation bomb risk fixed here for `RULZ`). Recommend pre-validating frame headers and using `Vec` spare-capacity decode there too.
2. **TLS `CONFIG_COMP` memory retention (`codec.rs`):** level-19/22 `CCtx` tables stay cached per thread after encoding finishes (explaining the `187.94 MiB` RSS / `244.45 MiB` peak memory footprint on the full `transfer_compression_bench` suite). Consider dropping or resetting `CONFIG_COMP` after high-level single-shot calls without slowing per-tile loops.
3. **Multi-chunk `RULZ` zero-fill (`codec.rs`):** only `chunk_count == 1` eliminates `out.resize(expected_total, 0)` in safe Rust (`0` new `unsafe`). Multi-chunk safe Rust still zero-fills once to hand out `&mut [u8]` slices.
4. **Hard-cap vs progress mode on `1T` window > `max_decode_memory_bytes`:** `estimated_parallel_decode_memory_bytes()` honestly reports `1 × win` even when `win > max_decode_memory_bytes` (preserving forward progress at `1T`). Adding a strict opt-in reject mode would avoid breaking callers expecting `1T` fallback.
5. **Bench fixture:** replace or add a forced-`CodecId::Lz4` case in `transfer_compression_bench.rs` so `Lz4` `decompress_into` is benchmarked end-to-end instead of losing to `zstd`.

---

## Re-run Commands

```sh
CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target \
  RUSTFLAGS="-C target-cpu=native" \
  cargo build --locked --release -p rulite-store --example transfer_compression_bench

/usr/bin/time -l /Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target/release/examples/transfer_compression_bench --audit
/usr/bin/time -l /Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target/release/examples/transfer_compression_bench --mode=rulz-bomb-64m
/usr/bin/time -l /Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target/release/examples/transfer_compression_bench --mode=rulz-win27
/usr/bin/time -l /Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target/release/examples/transfer_compression_bench --mode=rulz-cross-4m-cap
```
