# Parallel Exact `NearestK` Chunk-Size Sweep at `1M × 768` (#51)

Reproducible command:

```bash
RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-bench --bin vector_bench -- sweep-51
```

## Scope & Machine

- **Host:** Apple M1 Max (10 cores: 8P + 2E), 32 GiB RAM, macOS arm64
- **Toolchain:** `rustc 1.100.1`, `--release`, `RUSTFLAGS="-C target-cpu=native"`
- **Dataset:** deterministic `gen_embeddings(n, dim, EMBED_SEED)` (`splitmix64`), query `gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED)`, `k = 10`
  - Control: `1,000,000 × 128 f32` (`0.48 GiB`), 3 warmups, median of 15 reps
  - Headline (#51): `1,000,000 × 768 f32` (`2.86 GiB`), 2 warmups, median of 9 reps
- **Exactness gate:** every `(threads, target_chunk)` configuration is asserted bit-identical (`row` and `distance.to_bits()`) against single-threaded (`threads = 1`) exact search before timing is recorded. All 64 swept points passed.

## Findings & Default Selection

Previously, `nearest_k` fixed `target_chunk = 16,384` rows regardless of embedding dimension (`8 MiB` at `dim = 128`, but **`48 MiB`** at `dim = 768` — exceeding per-core cache and amplifying tail imbalance).

Switching to a dimension-aware byte budget — `default_target_chunk(dim) = (524_288 / dim.max(1)).clamp(1_024, 16_384)` (~2–3 MiB of `f32` per work-stealing chunk, `4,096` rows at `dim = 128` and `1,024` rows at `dim = 768`, keeping `max_threads = 6` to preserve heterogeneous-core tail safety on 4P+4E machines) — improves throughput across both scales with zero regression at `1M × 128`:

| Scale & Metric (`threads = 6`) | BEFORE (`chunk = 16,384`) | AFTER (`default_target_chunk`) | Delta |
|---|---:|---:|---:|
| `1M × 128` `L2Squared` | `14.68 ms` (`68.12 q/s`) | **`14.49 ms` (`69.03 q/s`)** (`chunk = 4,096`) | **+1.3% q/s** (`-0.19 ms`) |
| `1M × 128` `Cosine` | `19.55 ms` (`51.14 q/s`) | **`18.85 ms` (`53.04 q/s`)** (`chunk = 4,096`) | **+3.7% q/s** (`-0.70 ms`) |
| `1M × 768` `L2Squared` | `134.55 ms` (`7.43 q/s`) | **`127.72 ms` (`7.83 q/s`)** (`chunk = 1,024`) | **+5.4% q/s** (`-6.83 ms`) |
| `1M × 768` `Cosine` | `135.58 ms` (`7.38 q/s`) | **`127.15 ms` (`7.86 q/s`)** (`chunk = 1,024`) | **+6.5% q/s** (`-8.43 ms`) |

## Full Sweep Tables

### `1,000,000 × 128` `L2Squared` (`threads = 6`, oracle top row `668162`, dist `52.105845`)

| threads | target_chunk | chunk_MiB | median_ms | q/s | exact |
|---:|---:|---:|---:|---:|:---:|
| 6 | 1024 | 0.50 | 14.72 | 67.94 | PASS |
| 6 | 2048 | 1.00 | 15.14 | 66.06 | PASS |
| 6 | **4096** | **2.00** | **14.49** | **69.03** | PASS |
| 6 | 8192 | 4.00 | 14.69 | 68.06 | PASS |
| 6 | 16384 | 8.00 | 14.68 | 68.12 | PASS |
| 6 | 32768 | 16.00 | 14.62 | 68.42 | PASS |
| 6 | 65536 | 32.00 | 15.97 | 62.60 | PASS |
| 6 | 131072 | 64.00 | 20.89 | 47.88 | PASS |

### `1,000,000 × 128` `Cosine` (`threads = 6`, oracle top row `199170`, dist `0.592922`)

| threads | target_chunk | chunk_MiB | median_ms | q/s | exact |
|---:|---:|---:|---:|---:|:---:|
| 6 | 1024 | 0.50 | 20.14 | 49.65 | PASS |
| 6 | 2048 | 1.00 | 19.13 | 52.26 | PASS |
| 6 | **4096** | **2.00** | **18.85** | **53.04** | PASS |
| 6 | 8192 | 4.00 | 19.03 | 52.54 | PASS |
| 6 | 16384 | 8.00 | 19.55 | 51.14 | PASS |
| 6 | 32768 | 16.00 | 19.98 | 50.06 | PASS |
| 6 | 65536 | 32.00 | 21.44 | 46.64 | PASS |
| 6 | 131072 | 64.00 | 27.90 | 35.85 | PASS |

### `1,000,000 × 768` `L2Squared` (`threads = 6`, oracle top row `428296`, dist `409.312655`)

| threads | target_chunk | chunk_MiB | median_ms | q/s | exact |
|---:|---:|---:|---:|---:|:---:|
| 6 | **1024** | **3.00** | **127.72** | **7.83** | PASS |
| 6 | 2048 | 6.00 | 127.48 | 7.84 | PASS |
| 6 | 4096 | 12.00 | 127.56 | 7.84 | PASS |
| 6 | 8192 | 24.00 | 128.91 | 7.76 | PASS |
| 6 | 16384 | 48.00 | 134.55 | 7.43 | PASS |
| 6 | 32768 | 96.00 | 132.83 | 7.53 | PASS |
| 6 | 65536 | 192.00 | 141.61 | 7.06 | PASS |
| 6 | 131072 | 384.00 | 186.06 | 5.37 | PASS |

### `1,000,000 × 768` `Cosine` (`threads = 6`, oracle top row `991294`, dist `0.828706`)

| threads | target_chunk | chunk_MiB | median_ms | q/s | exact |
|---:|---:|---:|---:|---:|:---:|
| 6 | **1024** | **3.00** | **127.15** | **7.86** | PASS |
| 6 | 2048 | 6.00 | 128.51 | 7.78 | PASS |
| 6 | 4096 | 12.00 | 130.24 | 7.68 | PASS |
| 6 | 8192 | 24.00 | 132.70 | 7.54 | PASS |
| 6 | 16384 | 48.00 | 135.58 | 7.38 | PASS |
| 6 | 32768 | 96.00 | 135.19 | 7.40 | PASS |
| 6 | 65536 | 192.00 | 146.57 | 6.82 | PASS |
| 6 | 131072 | 384.00 | 193.80 | 5.16 | PASS |

### Thread Scaling Reference (Apple M1 Max, 10 cores)

| Scale & Metric | 1T | 4T | 6T (default) | 8T | 10T |
|---|---:|---:|---:|---:|---:|
| `1M × 128` `L2Squared` (`chunk = 4,096`) | `12.84 q/s` | `48.49 q/s` | `70.64 q/s` | `85.17 q/s` | `89.65 q/s` |
| `1M × 128` `Cosine` (`chunk = 4,096`) | `9.67 q/s` | `36.57 q/s` | `53.29 q/s` | `65.76 q/s` | `69.52 q/s` |
| `1M × 768` `L2Squared` (`chunk = 2,048`) | `1.47 q/s` | `5.25 q/s` | `7.80 q/s` | `9.39 q/s` | `10.45 q/s` |
| `1M × 768` `Cosine` (`chunk = 1,024`) | `1.36 q/s` | `5.30 q/s` | `7.71 q/s` | `9.16 q/s` | `9.69 q/s` |
