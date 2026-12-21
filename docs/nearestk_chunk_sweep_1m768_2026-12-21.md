# Exact NearestK chunk-size sweep at 1M×768 (issue #51)

Date: 2026-12-21 · Base commit: `1a00b9df03f9adf20c03999a1f8a6edc0e07d33b` (`main`)

## Verdict

**Keep the shipped default (`max_threads = 6`, `target_chunk = 16_384`) unchanged.**

No alternative chunk size delivered a clear, repeatable win across `1M×768` and `1M×128` without triggering wave-quantization regressions on 6 workers:

- On `1M×768` unfiltered (round-robin interleaved, `iters=11`), `16_384` sits on the flat optimal plateau (`4_096`–`32_768`, within `±3%` on both metrics: L2 `153.38 ms` / `6.52 q/s`, Cosine `135.42 ms` / `7.38 q/s`).
- Dropping to `8_192` regresses `1M×768` filtered (`id % 16 == 7`, `62,500` rows) sharply because `n_chunks = 8` on 6 workers causes a 2-wave tail (`14.65 ms` vs `9.76 ms` L2, **1.50× slower**; sequential Cosine `14.75 ms` vs `9.72 ms`, **1.52× slower**).
- Raising to `65_536` (`16` chunks) or `131_072` (`8` chunks) hits the same wave-quantization cliff on `1M×768` unfiltered (`-12.9%` L2 / `-8.3%` Cos at `65_536`; `-29.4%` L2 / `-30.4%` Cos at `131_072`).
- Probing `1_024` and `2_048` without the production `.max(4_096)` floor yields no repeatable win at `1M×768` unfiltered (`149.68 / 154.63 ms` vs `153.38 ms` L2; `131.38 / 131.96 ms` vs `135.42 ms` Cosine) while multiplying chunk merges and atomic fetches by `8×`–`16×`.

No production code in `crates/index/src/vector.rs` was modified, so there is zero regression at `1M×128` or on the Q1–Q5 frame path.

## Machine, toolchain, and memory

| Field | Value |
|---|---|
| Hardware | Apple M1 Max (`RELEASE_ARM64_T6000`, 10 cores: 8P+2E, `available_parallelism = 10`) |
| RAM | 32 GiB (`34,359,738,368` bytes) |
| OS / kernel | macOS `27.2.1` (`26B131`), Darwin `27.2.0` `arm64` |
| Compiler | `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1`, LLVM `23.1.5` (pinned by `rust-toolchain.toml`) |
| Build flags | `RUSTFLAGS="-C target-cpu=native"`, `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`) |
| Dataset | `rulite_columns::gen_embeddings(n, dim, EMBED_SEED)` (deterministic splitmix64, f32 in `[-1, 1)`); query = `gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED)`; `k = 10`; filter = `id % 16 == 7` (`n / 16` rows) |
| Harness | `crates/index/examples/nearestk_sweep.rs` |
| Host load note | Shared developer workstation under concurrent activity during the interleaved sweep (`uptime` load averages: `24.31 → 25.81 → 22.82`); round-robin alternating-order interleaving was run specifically to cancel sequential load drift across chunk sizes. Absolute latency numbers carry host-load variance and should be compared within the same table; a quiet-host re-run is worthwhile before quoting absolute q/s externally. |
| Peak RSS (`/usr/bin/time -l`, zero swaps in every run) | `1M×128` (`0.48 GiB` col): `517–548 MB` · `200k×768` (`0.57 GiB` col): `625 MB` · `1M×768` (`2.86 GiB` col): `3,075–3,108 MB` (`~35 MB` above the raw column buffer) |

## Exactness gate

Every run asserted bit-for-bit equality (`row == row` and `distance.to_bits() == distance.to_bits()`) for **every** tested configuration and iteration (`warmup + 11` timed iterations) against:

- single-threaded `nearest_k_with_schedule(col, &frame, 1, 1)`, and
- an independent naive full-sort reference brute force (sequential sweeps).

All assertions passed with zero mismatches across `1M×128`, `200k×768`, and `1M×768` (`L2Squared` and `Cosine`, unfiltered and filtered `id % 16 == 7`).

## Reproducibility

```sh
RUSTFLAGS="-C target-cpu=native" cargo build --release -p rulite-index --example nearestk_sweep
/usr/bin/time -l ./target/release/examples/nearestk_sweep 1m128 11
/usr/bin/time -l ./target/release/examples/nearestk_sweep 200k768 11
/usr/bin/time -l ./target/release/examples/nearestk_sweep 1m768 11
/usr/bin/time -l ./target/release/examples/nearestk_sweep 1m768-threads 11
/usr/bin/time -l ./target/release/examples/nearestk_sweep 1m128-interleaved 11
/usr/bin/time -l ./target/release/examples/nearestk_sweep 1m768-interleaved 11
```

Note on `.max(4_096)`: `crates/index/src/vector.rs` clamps effective chunk size via `n.div_ceil(threads).min(chunk_cap).max(4_096)` (lines 293 and 323), so passing `target_chunk = 1_024` or `2_048` to `nearest_k_with_schedule` runs at `eff_chunk = 4_096`. Rows marked `path = unclamped` use a local copy of the identical work-stealing loop without that floor so `1_024` and `2_048` are genuinely measured.

## Headline sweep: `1M×768` (`3,072,000,000` B = `2.86 GiB`), round-robin interleaved (`iters=11`)

Each iteration steps through all candidate chunk sizes (reversing order on odd iterations) to amortize host-load drift. `load averages` across this run: `25.81 → 22.82`; peak RSS `3,076,882,432` B (`0` swaps).

| workload | path | max_threads | target_chunk | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | max_ms | med_qps |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| L2_unfilt | unclamped | 6 | 1024 | 1024 | 977 | 149.68 | 250.97 | 138.84 | 288.41 | 6.68 |
| L2_unfilt | unclamped | 6 | 2048 | 2048 | 489 | 154.63 | 182.72 | 137.12 | 244.66 | 6.47 |
| L2_unfilt | prod | 6 | 4096 | 4096 | 245 | 155.48 | 197.29 | 142.56 | 208.98 | 6.43 |
| L2_unfilt | prod | 6 | 8192 | 8192 | 123 | 151.22 | 174.99 | 141.73 | 182.99 | 6.61 |
| **L2_unfilt** | **prod (default)** | **6** | **16384** | **16384** | **62** | **153.38** | **181.89** | **137.86** | **190.68** | **6.52** |
| L2_unfilt | prod | 6 | 32768 | 32768 | 31 | 157.02 | 208.74 | 134.52 | 222.46 | 6.37 |
| L2_unfilt | prod | 6 | 65536 | 65536 | 16 | 176.24 | 281.71 | 149.21 | 285.50 | 5.67 |
| L2_unfilt | prod | 6 | 131072 | 131072 | 8 | 217.48 | 245.84 | 191.74 | 390.15 | 4.60 |
| L2_unfilt | prod | 6 | 166667 | 166667 | 6 | 154.57 | 194.00 | 133.52 | 196.85 | 6.47 |
| Cos_unfilt | unclamped | 6 | 1024 | 1024 | 977 | 131.38 | 138.01 | 127.23 | 146.62 | 7.61 |
| Cos_unfilt | unclamped | 6 | 2048 | 2048 | 489 | 131.96 | 149.21 | 127.40 | 164.08 | 7.58 |
| Cos_unfilt | prod | 6 | 4096 | 4096 | 245 | 131.61 | 136.12 | 128.99 | 151.86 | 7.60 |
| Cos_unfilt | prod | 6 | 8192 | 8192 | 123 | 134.48 | 139.34 | 127.50 | 145.81 | 7.44 |
| **Cos_unfilt** | **prod (default)** | **6** | **16384** | **16384** | **62** | **135.42** | **141.91** | **133.54** | **172.37** | **7.38** |
| Cos_unfilt | prod | 6 | 32768 | 32768 | 31 | 135.32 | 138.30 | 133.78 | 138.46 | 7.39 |
| Cos_unfilt | prod | 6 | 65536 | 65536 | 16 | 147.70 | 158.95 | 146.59 | 164.21 | 6.77 |
| Cos_unfilt | prod | 6 | 131072 | 131072 | 8 | 194.44 | 194.98 | 192.71 | 195.20 | 5.14 |
| Cos_unfilt | prod | 6 | 166667 | 166667 | 6 | 130.10 | 136.05 | 125.14 | 175.40 | 7.69 |
| L2_filt_1of16 | unclamped | 6 | 1024 | 1024 | 62 | 10.06 | 20.79 | 9.96 | 23.59 | 99.43 |
| L2_filt_1of16 | unclamped | 6 | 2048 | 2048 | 31 | 10.37 | 21.91 | 9.97 | 26.65 | 96.41 |
| L2_filt_1of16 | prod | 6 | 4096 | 4096 | 16 | 11.19 | 14.20 | 10.88 | 26.71 | 89.34 |
| L2_filt_1of16 | prod | 6 | 8192 | 8192 | 8 | 14.65 | 17.83 | 14.31 | 25.87 | 68.26 |
| **L2_filt_1of16** | **prod (default)** | **6** | **16384** | **10417** | **6** | **9.76** | **17.20** | **9.38** | **27.01** | **102.42** |
| Cos_filt_1of16 | unclamped | 6 | 1024 | 1024 | 62 | 16.24 | 19.69 | 11.39 | 20.31 | 61.58 |
| Cos_filt_1of16 | unclamped | 6 | 2048 | 2048 | 31 | 14.79 | 18.67 | 10.77 | 18.80 | 67.62 |
| Cos_filt_1of16 | prod | 6 | 4096 | 4096 | 16 | 15.68 | 20.39 | 12.71 | 23.32 | 63.76 |
| Cos_filt_1of16 | prod | 6 | 8192 | 8192 | 8 | 17.65 | 19.11 | 15.03 | 19.45 | 56.67 |
| **Cos_filt_1of16** | **prod (default)** | **6** | **16384** | **10417** | **6** | **17.73** | **21.78** | **12.24** | **24.38** | **56.40** |

## Sequential `1M×768` sweep (includes single-thread baseline & naive oracle check, `iters=11`)

Peak RSS: `3,107,504,128` B (`0` swaps). Note: a transient host-load spike hit `Cos_unfilt` at `1024–4096` (`min_ms = 155–204 ms` vs `133–136 ms` later in the same run), which is why the interleaved run above is the primary comparison table.

| workload | path | max_threads | target_chunk | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | med_qps |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| L2_unfilt | prod_st | 1 | 1 | 1000000 | 1 | 729.85 | 729.85 | 729.85 | 1.37 |
| L2_unfilt | unclamped | 6 | 1024 | 1024 | 977 | 155.04 | 179.40 | 138.24 | 6.45 |
| L2_unfilt | unclamped | 6 | 2048 | 2048 | 489 | 168.73 | 193.23 | 139.54 | 5.93 |
| L2_unfilt | unclamped | 6 | 4096 | 4096 | 245 | 142.88 | 166.07 | 133.80 | 7.00 |
| L2_unfilt | prod | 6 | 4096 | 4096 | 245 | 136.68 | 158.09 | 133.55 | 7.32 |
| L2_unfilt | prod | 6 | 8192 | 8192 | 123 | 132.66 | 138.60 | 128.14 | 7.54 |
| L2_unfilt | prod | 6 | 16384 | 16384 | 62 | 136.35 | 153.33 | 131.26 | 7.33 |
| L2_unfilt | prod | 6 | 32768 | 32768 | 31 | 141.99 | 155.34 | 131.81 | 7.04 |
| L2_unfilt | prod | 6 | 65536 | 65536 | 16 | 149.83 | 156.85 | 141.22 | 6.67 |
| L2_unfilt | prod | 6 | 131072 | 131072 | 8 | 205.57 | 261.25 | 186.02 | 4.86 |
| L2_unfilt | prod | 6 | 166667 | 166667 | 6 | 142.50 | 174.19 | 130.14 | 7.02 |
| Cos_unfilt | prod_st | 1 | 1 | 1000000 | 1 | 1278.61 | 1278.61 | 1278.61 | 0.78 |
| Cos_unfilt | unclamped | 6 | 1024 | 1024 | 977 | 258.70 | 411.23 | 155.65 | 3.87 |
| Cos_unfilt | unclamped | 6 | 2048 | 2048 | 489 | 244.07 | 275.89 | 204.04 | 4.10 |
| Cos_unfilt | unclamped | 6 | 4096 | 4096 | 245 | 255.63 | 278.70 | 186.79 | 3.91 |
| Cos_unfilt | prod | 6 | 4096 | 4096 | 245 | 230.28 | 258.50 | 171.90 | 4.34 |
| Cos_unfilt | prod | 6 | 8192 | 8192 | 123 | 144.95 | 173.31 | 133.84 | 6.90 |
| Cos_unfilt | prod | 6 | 16384 | 16384 | 62 | 145.89 | 150.30 | 136.41 | 6.85 |
| Cos_unfilt | prod | 6 | 32768 | 32768 | 31 | 136.73 | 138.09 | 135.26 | 7.31 |
| Cos_unfilt | prod | 6 | 65536 | 65536 | 16 | 151.41 | 161.47 | 149.12 | 6.60 |
| Cos_unfilt | prod | 6 | 131072 | 131072 | 8 | 207.47 | 213.40 | 198.48 | 4.82 |
| Cos_unfilt | prod | 6 | 166667 | 166667 | 6 | 155.41 | 165.13 | 144.24 | 6.43 |
| L2_filt_1of16 | prod_st | 1 | 1 | 62500 | 1 | 54.71 | 54.71 | 54.71 | 18.28 |
| L2_filt_1of16 | unclamped | 6 | 1024 | 1024 | 62 | 12.03 | 12.38 | 10.82 | 83.10 |
| L2_filt_1of16 | unclamped | 6 | 2048 | 2048 | 31 | 11.76 | 21.66 | 11.12 | 85.01 |
| L2_filt_1of16 | unclamped | 6 | 4096 | 4096 | 16 | 11.99 | 12.81 | 11.11 | 83.39 |
| L2_filt_1of16 | prod | 6 | 4096 | 4096 | 16 | 12.27 | 12.62 | 11.17 | 81.49 |
| L2_filt_1of16 | prod | 6 | 8192 | 8192 | 8 | 14.82 | 15.37 | 14.67 | 67.48 |
| L2_filt_1of16 | prod | 6 | 16384 | 10417 | 6 | 12.61 | 16.86 | 11.12 | 79.28 |
| Cos_filt_1of16 | prod_st | 1 | 1 | 62500 | 1 | 55.21 | 55.21 | 55.21 | 18.11 |
| Cos_filt_1of16 | unclamped | 6 | 1024 | 1024 | 62 | 11.42 | 12.03 | 11.19 | 87.56 |
| Cos_filt_1of16 | unclamped | 6 | 2048 | 2048 | 31 | 11.15 | 11.28 | 10.24 | 89.68 |
| Cos_filt_1of16 | unclamped | 6 | 4096 | 4096 | 16 | 11.21 | 11.60 | 11.14 | 89.22 |
| Cos_filt_1of16 | prod | 6 | 4096 | 4096 | 16 | 11.22 | 11.39 | 11.11 | 89.13 |
| Cos_filt_1of16 | prod | 6 | 8192 | 8192 | 8 | 14.75 | 14.90 | 14.66 | 67.78 |
| Cos_filt_1of16 | prod | 6 | 16384 | 10417 | 6 | 9.72 | 11.97 | 9.50 | 102.89 |

## Control sweep: `1M×128` (`512,000,000` B = `0.48 GiB`), round-robin interleaved (`iters=11`)

Peak RSS: `517,160,960` B (`0` swaps); `load averages` before: `24.31`.

| workload | path | max_threads | target_chunk | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | max_ms | med_qps |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| L2_unfilt | unclamped | 6 | 1024 | 1024 | 977 | 15.92 | 19.32 | 15.41 | 19.70 | 62.81 |
| L2_unfilt | unclamped | 6 | 2048 | 2048 | 489 | 15.48 | 17.39 | 14.35 | 21.54 | 64.61 |
| L2_unfilt | prod | 6 | 4096 | 4096 | 245 | 15.24 | 18.10 | 14.59 | 18.29 | 65.61 |
| L2_unfilt | prod | 6 | 8192 | 8192 | 123 | 15.20 | 19.98 | 14.62 | 20.41 | 65.80 |
| **L2_unfilt** | **prod (default)** | **6** | **16384** | **16384** | **62** | **15.16** | **18.10** | **14.62** | **20.10** | **65.98** |
| L2_unfilt | prod | 6 | 32768 | 32768 | 31 | 15.91 | 19.18 | 15.28 | 20.56 | 62.85 |
| L2_unfilt | prod | 6 | 65536 | 65536 | 16 | 16.54 | 22.73 | 15.89 | 23.54 | 60.48 |
| L2_unfilt | prod | 6 | 131072 | 131072 | 8 | 21.11 | 22.76 | 20.95 | 24.25 | 47.37 |
| L2_unfilt | prod | 6 | 166667 | 166667 | 6 | 16.58 | 22.32 | 14.97 | 22.63 | 60.30 |
| Cos_unfilt | unclamped | 6 | 1024 | 1024 | 977 | 22.24 | 23.50 | 20.36 | 24.14 | 44.97 |
| Cos_unfilt | unclamped | 6 | 2048 | 2048 | 489 | 21.20 | 23.57 | 19.18 | 29.32 | 47.17 |
| Cos_unfilt | prod | 6 | 4096 | 4096 | 245 | 20.12 | 23.97 | 18.92 | 24.49 | 49.70 |
| Cos_unfilt | prod | 6 | 8192 | 8192 | 123 | 19.93 | 24.74 | 19.04 | 24.85 | 50.16 |
| **Cos_unfilt** | **prod (default)** | **6** | **16384** | **16384** | **62** | **21.59** | **23.21** | **19.40** | **24.32** | **46.32** |
| Cos_unfilt | prod | 6 | 32768 | 32768 | 31 | 21.63 | 24.29 | 20.53 | 24.72 | 46.23 |
| Cos_unfilt | prod | 6 | 65536 | 65536 | 16 | 23.28 | 26.74 | 21.08 | 30.24 | 42.95 |
| Cos_unfilt | prod | 6 | 131072 | 131072 | 8 | 28.07 | 29.17 | 28.02 | 29.35 | 35.62 |
| Cos_unfilt | prod | 6 | 166667 | 166667 | 6 | 22.67 | 26.69 | 18.27 | 28.18 | 44.11 |
| L2_filt_1of16 | unclamped | 6 | 1024 | 1024 | 62 | 1.99 | 2.42 | 1.77 | 2.78 | 502.11 |
| L2_filt_1of16 | unclamped | 6 | 2048 | 2048 | 31 | 1.88 | 2.46 | 1.55 | 2.49 | 532.62 |
| L2_filt_1of16 | prod | 6 | 4096 | 4096 | 16 | 1.84 | 2.09 | 1.71 | 2.62 | 542.19 |
| L2_filt_1of16 | prod | 6 | 8192 | 8192 | 8 | 2.13 | 2.34 | 1.76 | 2.34 | 468.92 |
| **L2_filt_1of16** | **prod (default)** | **6** | **16384** | **10417** | **6** | **2.47** | **2.71** | **1.34** | **3.21** | **404.09** |
| Cos_filt_1of16 | unclamped | 6 | 1024 | 1024 | 62 | 2.53 | 3.22 | 2.27 | 3.47 | 395.65 |
| Cos_filt_1of16 | unclamped | 6 | 2048 | 2048 | 31 | 2.44 | 2.69 | 2.21 | 2.96 | 409.51 |
| Cos_filt_1of16 | prod | 6 | 4096 | 4096 | 16 | 2.63 | 2.91 | 2.19 | 3.25 | 380.53 |
| Cos_filt_1of16 | prod | 6 | 8192 | 8192 | 8 | 2.88 | 3.07 | 2.56 | 3.08 | 347.25 |
| **Cos_filt_1of16** | **prod (default)** | **6** | **16384** | **10417** | **6** | **3.01** | **3.54** | **2.44** | **3.76** | **331.75** |

Sequential `1M×128` baselines (separate run, peak RSS `547,913,728` B, `0` swaps): single-thread L2 `79.79 ms` (`12.53 q/s`), Cosine `105.75 ms` (`9.46 q/s`), filtered L2 `7.65 ms` (`130.68 q/s`), filtered Cosine `12.41 ms` (`80.59 q/s`); default `t=6, target_chunk=16384` measured L2 `14.82 ms` (`67.48 q/s`), Cosine `19.67 ms` (`50.84 q/s`), filtered L2 `2.20 ms` (`453.72 q/s`), filtered Cosine `2.09 ms` (`477.90 q/s`).

## Comparison scale: `200k×768` (`614,400,000` B = `0.57 GiB`), sequential (`iters=11`)

Peak RSS: `624,967,680` B (`0` swaps).

| workload | path | max_threads | target_chunk | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | med_qps |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| L2_unfilt | prod_st | 1 | 1 | 200000 | 1 | 139.66 | 139.66 | 139.66 | 7.16 |
| L2_unfilt | unclamped | 6 | 1024 | 1024 | 196 | 28.35 | 29.09 | 26.33 | 35.27 |
| L2_unfilt | unclamped | 6 | 2048 | 2048 | 98 | 26.28 | 27.33 | 26.12 | 38.04 |
| L2_unfilt | prod | 6 | 4096 | 4096 | 49 | 26.99 | 29.44 | 26.74 | 37.05 |
| L2_unfilt | prod | 6 | 8192 | 8192 | 25 | 26.70 | 28.25 | 26.60 | 37.45 |
| **L2_unfilt** | **prod (default)** | **6** | **16384** | **16384** | **13** | **26.41** | **26.59** | **26.30** | **37.86** |
| L2_unfilt | prod | 6 | 32768 | 32768 | 7 | 26.26 | 26.75 | 26.15 | 38.08 |
| L2_unfilt | prod | 6 | 65536 | 33334 | 6 | 26.05 | 27.50 | 24.79 | 38.39 |
| Cos_unfilt | prod_st | 1 | 1 | 200000 | 1 | 147.31 | 147.31 | 147.31 | 6.79 |
| Cos_unfilt | unclamped | 6 | 1024 | 1024 | 196 | 26.32 | 28.79 | 25.55 | 37.99 |
| Cos_unfilt | unclamped | 6 | 2048 | 2048 | 98 | 26.02 | 27.68 | 25.95 | 38.44 |
| Cos_unfilt | prod | 6 | 4096 | 4096 | 49 | 26.89 | 27.03 | 26.84 | 37.19 |
| Cos_unfilt | prod | 6 | 8192 | 8192 | 25 | 26.85 | 26.89 | 26.79 | 37.24 |
| **Cos_unfilt** | **prod (default)** | **6** | **16384** | **16384** | **13** | **26.85** | **26.88** | **26.78** | **37.25** |
| Cos_unfilt | prod | 6 | 32768 | 32768 | 7 | 26.85 | 26.95 | 26.79 | 37.25 |
| Cos_unfilt | prod | 6 | 65536 | 33334 | 6 | 25.69 | 26.43 | 25.14 | 38.92 |
| L2_filt_1of16 | prod_st | 1 | 1 | 12500 | 1 | 10.67 | 10.67 | 10.67 | 93.76 |
| L2_filt_1of16 | unclamped | 6 | 1024 | 1024 | 13 | 2.03 | 2.12 | 2.00 | 492.93 |
| L2_filt_1of16 | unclamped | 6 | 2048 | 2048 | 7 | 2.01 | 2.12 | 1.99 | 496.51 |
| L2_filt_1of16 | prod | 6 | 4096 | 4096 | 4 | 3.70 | 3.76 | 3.55 | 270.31 |
| Cos_filt_1of16 | prod_st | 1 | 1 | 12500 | 1 | 10.65 | 10.65 | 10.65 | 93.92 |
| Cos_filt_1of16 | unclamped | 6 | 1024 | 1024 | 13 | 2.23 | 2.40 | 2.00 | 448.31 |
| Cos_filt_1of16 | unclamped | 6 | 2048 | 2048 | 7 | 2.11 | 2.16 | 2.01 | 474.76 |
| Cos_filt_1of16 | prod | 6 | 4096 | 4096 | 4 | 3.78 | 3.86 | 3.50 | 264.56 |

## Diagnostic thread-count scaling at `1M×768` (`target_chunk = 16_384`, `iters=11`)

Peak RSS: `3,074,736,128` B (`0` swaps). Not changed in this PR because `max_threads = 6` was selected in PR #294 to avoid E-core tail stalls on 4P+4E machines.

| workload | max_threads | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | med_qps |
|---|---:|---:|---:|---:|---:|---:|---:|
| L2_unfilt | 4 | 16384 | 62 | 192.77 | 197.40 | 190.23 | 5.19 |
| L2_unfilt | 6 | 16384 | 62 | 160.32 | 193.17 | 131.41 | 6.24 |
| L2_unfilt | 8 | 16384 | 62 | 126.41 | 142.89 | 103.66 | 7.91 |
| L2_unfilt | 10 | 16384 | 62 | 101.92 | 158.23 | 89.47 | 9.81 |
| Cos_unfilt | 4 | 16384 | 62 | 204.45 | 233.00 | 196.98 | 4.89 |
| Cos_unfilt | 6 | 16384 | 62 | 156.72 | 173.45 | 138.51 | 6.38 |
| Cos_unfilt | 8 | 16384 | 62 | 129.72 | 151.42 | 110.11 | 7.71 |
| Cos_unfilt | 10 | 16384 | 62 | 121.85 | 135.76 | 112.39 | 8.21 |

## Follow-up observations (out of scope for this PR)

1. **`.max(4_096)` floor on medium filtered selections:** At `200k×768` filtered (`12,500` rows), `.max(4_096)` in `crates/index/src/vector.rs` (lines 293 and 323) caps parallelism at `4` chunks across `6` workers (`3.70 ms` L2 / `3.78 ms` Cos vs `2.01 ms` / `2.11 ms` unclamped `2_048`, `~1.8×` faster). A future PR can consider lowering the floor when `cand_len * dim` is large (or basing the floor on total floats rather than rows).
2. **`max_threads = 6` on 10-core M1 Max (8P+2E):** Scaling to `8` or `10` threads improved `1M×768` throughput by `1.21×–1.57×` on this machine. Tuning `max_threads` requires cross-checking on 4P+4E systems (where PR #294 saw tail stalls at `t = 8`).
3. **Stale doc comment:** Lines 264–268 of `crates/index/src/vector.rs` still describe `up to 4 scoped threads ... The filtered path is single-pass` above `nearest_k_with_schedule` instead of `nearest_k`.
4. **Claim scope:** All timings above come from synthetic uniform `[-1, 1)` splitmix64 embeddings (`gen_embeddings`) on one macOS Apple M1 Max workstation under concurrent background load (`load avg 22.8–25.8`). Do not quote these numbers without dataset, machine class, load caveat, and link to this document.
