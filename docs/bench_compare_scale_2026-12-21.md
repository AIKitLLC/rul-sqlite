# Scale Matrix Benchmark: 1M / 10M / 100M Rows vs DuckDB 2.0.1 & SQLite 3.55.0 (2026-12-21)

**Closes [#42](https://github.com/AIKitLLC/rul-sqlite/issues/42)** — replaces the 10M / 100M `ESTIMATE` in [`market_and_studio_application_2026-12-09.md`](market_and_studio_application_2026-12-09.md) with same-host, correctness-gated measurements across **1,000,000**, **10,000,000**, and **100,000,000** rows, including isolated OS-level peak RSS (`ru_maxrss`) per engine and per thread count.

Raw machine-readable samples: [`bench_compare_scale_2026-12-21.json`](bench_compare_scale_2026-12-21.json).

---

## 1. Host, Versions, RAM Residency & Protocol

| Field | Value |
|---|---|
| **Machine** | Apple M1 Max (`10-core`: `8P + 2E`, `32 GiB` unified RAM, `macOS arm64`) |
| **Compiler / Flags** | `rustc 1.100.1 (20ddd0171 2026-11-25)`, `RUSTFLAGS="-C target-cpu=native"` |
| **Engines** | `rul-sqlite` (`v0.3.0` + block-packed `AmountGt` & work-stealing `Q1`/`Q5`), **DuckDB `2.0.1`** (Python native `:memory:` table, chunk-loaded via `numpy 2.5.5` / `pyarrow 27.0.0`), **SQLite `3.55.0`** (`rusqlite 0.44`, `:memory:` table) |
| **Dataset** | Synthetic 3-column `events(id BIGINT, category INTEGER, amount DOUBLE)`, `SplitMix64(0xA17_5EED_0000_0001)`: `id = i`, `category = next_u64() % 16`, `amount = 1 + next_u64() % 10000` |
| **Schedule** | **1M**: `3` warmup + `15` timed medians · **10M**: `2` warmup + `7` timed medians · **100M**: `1` warmup + `3` timed medians |
| **Isolation** | Every `(scale, engine, thread-count)` executes in its own fresh OS subprocess wrapped by `/usr/bin/time -l` (macOS `maximum resident set size` in bytes → MiB). Zero cross-engine memory contamination; DuckDB chunk-loads in 2M-row (`~40 MiB`) batches and SQLite streams directly from `SplitMix64` into `:memory:`. |
| **RAM Residency** | **All three engines are 100% RAM-resident at 100M rows** on this `32 GiB` host (`1.68–2.34 GiB` peak RSS, `< 7.5%` of host RAM). Out-of-core spilling (where DuckDB handles datasets exceeding RAM) is **not** exercised here. |
| **Exactness Gate** | Every engine asserts bit-exact equality against the independent `i128`/`u64` generator reference (`reference.json`) on `Q1`, `Q2`, and all 16 groups of `Q5` **before** any timed repetition starts. Even at `100M` rows, `SUM(amount) = 500,032,447,712 << 2^53 (9.007 × 10^15)`, so every IEEE-754 `f64` sum is 100% integer-exact. |
| **Setup / Dispatch Caveats** | `rulite` times pre-verified Rust handles (`prepare_ms` outside query timing: `1.6–2.6 ms` @ 1M, `15.7–23.5 ms` @ 10M, **`138.8–203.3 ms` @ 100M** — dominated by `AmountGt::prepare`'s one-time full-column integer/zone-map `inspect` pass, paid per distinct threshold for one-shot `Q2` queries and amortized across repeated queries); `SQLite` times pre-prepared `rusqlite::Statement`s without secondary indexes on `amount` (`Q2`) or `category` (`Q5`); `DuckDB` runs `con.execute(sql).fetchall()` (including SQL parse/plan and Python/C++ FFI overhead — negligible `<1%` at 10M/100M, material on sub-ms 1M queries). `Load (ms)` is informational only (in-RAM generation for `rulite` vs disk-file chunk-load via NumPy/PyArrow for DuckDB vs transactional SQLite `INSERT`). |

### Exact-Equality Reference Answers Verified on All 3 Engines

| Scale | `Q1` (`COUNT(*)`, `SUM(amount)`) | `Q2` (`WHERE amount > 9900`) | `Q5` (`GROUP BY category`, 16 groups) |
|---:|---|---|---|
| **1,000,000** | `1,000,000` / `5,005,159,729` | `10,118` / `100,677,934` (`1.01%`) | 16/16 exact |
| **10,000,000** | `10,000,000` / `50,014,181,525` | `100,265` / `997,692,454` (`1.00%`) | 16/16 exact |
| **100,000,000** | `100,000,000` / `500,032,447,712` | `998,524` / `9,935,790,930` (`1.00%`) | 16/16 exact |

---

## 2. Full Scale Matrix (Canonical Same-Session Run)

All timings are **medians in milliseconds (ms)**; `Peak RSS` is OS-measured `ru_maxrss` in **MiB**; `Load` is table generation/ingest time in ms (outside query timing). Every cell completed with **0 DNF / 0 SKIP**.

### 2.1 Scale: 1,000,000 Rows (Control — 3 warmup, 15 reps)

| Engine / Config | `Q1` full scan (ms) | `Q2` `amount > 9900` (ms) | `Q5` `GROUP BY` 16 (ms) | Peak RSS (MiB) | Load (ms) |
|---|---:|---:|---:|---:|---:|
| **`rulite` 1T** | **0.117** | **0.183** (`packed`) | 0.678 | 26.41 | 5.1 |
| **`rulite` 4T** | 0.123 | 0.233 (`packed`) | **0.295** | 26.80 | 5.3 |
| **`rulite` 8T** | 0.131 | 0.221 (`packed`) | 0.390 | 26.97 | 6.0 |
| **`rulite` 10T** | 0.297 | 0.249 (`packed`) | 0.462 | 27.03 | 9.3 |
| **DuckDB 2.0.1 1T** | 1.456 | 2.112 | 6.226 | 119.36 | 68.7 |
| **DuckDB 2.0.1 4T** | 0.749 | 1.044 | 2.554 | 120.86 | 20.4 |
| **DuckDB 2.0.1 8T** | 1.025 | 1.146 | 2.513 | 123.36 | 19.9 |
| **DuckDB 2.0.1 10T** | 0.686 | 0.938 | 1.848 | 123.45 | 17.4 |
| **SQLite 3.55.0 1T** | 34.666 | 32.577 | 267.117 | **23.39** | 236.9 |

- **1M Best-vs-Best ratios:** `rulite` leads DuckDB 2.0.1 by **5.86×** (`Q1`), **5.13×** (`Q2`), **6.26×** (`Q5`), and leads SQLite 3.55.0 by **296×** (`Q1`), **178×** (`Q2`), **905×** (`Q5`, unindexed sorter).
- **1M Threading Caveat:** At 1M rows (`8 MiB`/column, L2-resident), `rulite` **1T beats 4T/8T/10T** on `Q1` and `Q2` because thread-spawn latency (`~100–180 µs`) exceeds the sub-200 µs scan — empirically confirming `mc_allowed(n)`'s `n >= 4_000_000` gate.

### 2.2 Scale: 10,000,000 Rows (2 warmup, 7 reps)

| Engine / Config | `Q1` full scan (ms) | `Q2` `amount > 9900` (ms) | `Q5` `GROUP BY` 16 (ms) | Peak RSS (MiB) | Load (ms) |
|---|---:|---:|---:|---:|---:|
| **`rulite` 1T** | 1.601 | 2.224 (`packed`) | 7.287 | 241.31 | 49.9 |
| **`rulite` 4T** | 1.111 | 1.087 (`packed`) | 1.932 | 242.03 | 60.3 |
| **`rulite` 8T** | **0.961** | **0.961** (`packed`) | **1.501** | 242.17 | 50.3 |
| **`rulite` 10T** | 1.044 | 0.970 (`packed`) | 1.905 | 242.36 | 49.8 |
| **DuckDB 2.0.1 1T** | 12.470 | 17.945 | 55.396 | 324.83 | 233.8 |
| **DuckDB 2.0.1 4T** | 4.797 | 8.079 | 26.209 | 326.94 | 128.8 |
| **DuckDB 2.0.1 8T** | 3.400 | 4.694 | 13.063 | 329.23 | 93.3 |
| **DuckDB 2.0.1 10T** | 3.259 | 4.366 | 13.557 | 329.86 | 92.1 |
| **SQLite 3.55.0 1T** | 469.140 | 413.583 | 3,100.154 | **176.23** | 2,587.6 |

- **10M Best-vs-Best ratios:** `rulite` (8T) leads DuckDB 2.0.1 (best of 8T/10T) by **3.39×** (`Q1`), **4.54×** (`Q2`), **8.70×** (`Q5`), and leads SQLite 3.55.0 by **488×** (`Q1`), **430×** (`Q2`), **2,065×** (`Q5`).

### 2.3 Scale: 100,000,000 Rows (1 warmup, 3 reps)

| Engine / Config | `Q1` full scan (ms) | `Q2` `amount > 9900` (ms) | `Q5` `GROUP BY` 16 (ms) | Peak RSS (MiB) | Load (ms) |
|---|---:|---:|---:|---:|---:|
| **`rulite` 1T** | 45.654† | 19.752 (`packed`) | 82.576 | 2,387.50 | 591.5 |
| **`rulite` 4T** | 9.573 | 10.076 (`packed`) | 22.996 | 2,392.52 | 547.5 |
| **`rulite` 8T** | 9.339 | 9.590 (`packed`) | 15.390 | 2,314.31 | 621.3 |
| **`rulite` 10T** | **8.825** | **8.271** (`packed`) | **14.436** | 2,386.17 | 576.3 |
| **DuckDB 2.0.1 1T** | 127.264 | 181.889 | 596.953 | 1,833.39 | 2,322.3 |
| **DuckDB 2.0.1 4T** | 42.852 | 53.194 | 177.254 | 2,191.33 | 1,111.8 |
| **DuckDB 2.0.1 8T** | 29.494 | 38.217 | 115.668 | 2,194.89 | 893.1 |
| **DuckDB 2.0.1 10T** | 29.401 | 35.803 | 103.515 | 2,195.89 | 854.4 |
| **SQLite 3.55.0 1T** | 3,716.160 | 3,474.310 | 39,758.908 | **1,717.41** | 28,628.1 |

† **Honest variance note on `rulite` 1T `Q1` @ 100M:** In the canonical 3-rep run (`samples: [39.02, 55.07, 45.65] ms`), macOS scheduled the single-threaded `Q1` burst slower than in an adjacent 5-rep isolated run (`18.65 ms` median) and the pre-change baseline (`25.90 ms`), while `Q2` right after it in the same process measured `19.752 ms`. We publish the canonical run unaltered rather than re-rolling.

- **100M Best-vs-Best ratios:** `rulite` (10T) leads DuckDB 2.0.1 (10T) by **3.33×** (`Q1`: `8.825` vs `29.401 ms`, `90.7 GB/s`), **4.33×** (`Q2`: `8.271` vs `35.803 ms`, `96.7 GB/s`), and **7.17×** (`Q5`: `14.436` vs `103.515 ms`, `62.3 GB/s`), and leads SQLite 3.55.0 by **421×** (`Q1`), **420×** (`Q2`), and **2,754×** (`Q5`, unindexed sorter).

---

## 3. Scaling Trend & Optimization Discovery (BEFORE → AFTER)

Measuring 10M and 100M rows against `main` (`e9f8ac9`) exposed **two genuine scale bottlenecks** that did not exist at 1M rows:

1. **`Q2` (`AmountGt`) cliff above `~9.54M` rows:** `AmountGt::prepare` previously packed all `N` rows into a single global `f64` (`radix = N * span + 1`, bounded by `2^53`). At `10M` and `100M` rows (`span = 99`), global packing exceeded `2^53`, silently falling back to 2-pass single-threaded `Plan::Pair`. As a result, **BEFORE this PR, DuckDB 2.0.1 beat `rulite` on `Q2` by `1.61×` at 10M (`5.172` vs best `rulite` `8.305 ms` 1T) and `2.00×` at 100M (`45.448` vs best `rulite` `90.805 ms` 8T; `2.10×` vs `95.259 ms` 10T)**.
   - **Fix (`crates/rul-adapter/src/count_sum.rs`, 0 `unsafe`, 0 new deps):** Tile-aligned `Plan::BlockPacked` (`256 × L1_TILE_LEN = 262,144` rows/block, stepping down to `L1_TILE_LEN` for wider spans) + pre-sliced per-block `ArenaZoneMap`s + `AmountGt::execute_workers(workers)` using flat `AtomicUsize` work-stealing and exact `(u64, u128)` block accumulation (retaining the strict `max <= 2^53 / total_n` exactness proof).
2. **Heterogeneous-core stragglers on `Q1` (`tree.rs`) and `Q5` (`groups.rs`):** Static recursive `std::thread::scope` halving caused **8T to run slower than 4T** on Apple M1 Max (`8P + 2E`) whenever a fixed slice landed on an efficiency core (`31.320 ms` 8T vs `26.756 ms` 4T on 100M `Q5`).
   - **Fix (`crates/rul-adapter/src/tree.rs`, `crates/kernels/src/groups.rs`, 0 `unsafe`, 0 new deps):** Flat `AtomicUsize` dynamic work-stealing over the exact canonical leaf blocks, followed by shape-matched recursive folding so non-integer `f64` summation order remains **bit-for-bit identical** across `1T / 2T / 4T / 8T / 10T`.

### Measured BEFORE (`e9f8ac9`) → AFTER (This PR)

| Scale | Config | `Q1` BEFORE → AFTER | `Q2` BEFORE → AFTER | `Q5` BEFORE → AFTER |
|---:|---|---:|---:|---:|
| **1M** | `rulite` 1T | `0.115 → 0.117 ms` (`0.98×`) | `0.179 → 0.183 ms` (`0.98×`) | `0.663 → 0.678 ms` (`0.98×`) |
| **1M** | `rulite` 4T | `0.105 → 0.123 ms` (`0.85×`) | `0.180 → 0.233 ms` (`0.77×`) | `0.397 → 0.295 ms` (**`1.35×`**) |
| **10M** | `rulite` 1T | `1.805 → 1.601 ms` (**`1.13×`**) | `8.305 → 2.224 ms` (**`3.73×`**) | `7.201 → 7.287 ms` (`0.99×`) |
| **10M** | `rulite` 8T | `1.095 → 0.961 ms` (**`1.14×`**) | `9.025 → 0.961 ms` (**`9.39×`**) | `2.892 → 1.501 ms` (**`1.93×`**) |
| **100M** | `rulite` 1T | `25.901 → 45.654† ms` (`0.57×`) | `95.151 → 19.752 ms` (**`4.82×`**) | `74.257 → 82.576 ms` (`0.90×`) |
| **100M** | `rulite` 4T | `13.823 → 9.573 ms` (**`1.44×`**) | `93.305 → 10.076 ms` (**`9.26×`**) | `26.756 → 22.996 ms` (**`1.16×`**) |
| **100M** | `rulite` 8T | `13.989 → 9.339 ms` (**`1.50×`**) | `90.805 → 9.590 ms` (**`9.47×`**) | `31.320 → 15.390 ms` (**`2.04×`**) |
| **100M** | `rulite` 10T | `10.944 → 8.825 ms` (**`1.24×`**) | `95.259 → 8.271 ms` (**`11.52×`**) | `21.180 → 14.436 ms` (**`1.47×`**) |

### Did DuckDB Narrow the Gap at 100M?

| Query | 1M (`rulite` best vs DuckDB best) | 10M (`rulite` best vs DuckDB best) | 100M (`rulite` best vs DuckDB best) | Verdict |
|---|---:|---:|---:|---|
| **`Q1`** | **5.86×** (`0.117` vs `0.686 ms`) | **3.39×** (`0.961` vs `3.259 ms`) | **3.33×** (`8.825` vs `29.401 ms`) | **Narrowed** (fixed-cost advantage amortised; `rulite` retains ~3.3× bandwidth lead) |
| **`Q2`** | **5.13×** (`0.183` vs `0.938 ms`) | **4.54×** (`0.961` vs `4.366 ms`) | **4.33×** (`8.271` vs `35.803 ms`) | **Narrowed** after block-packing fix (**inverted** to DuckDB `2.00×` win before the fix!) |
| **`Q5`** | **6.26×** (`0.295` vs `1.848 ms`) | **8.70×** (`1.501` vs `13.063 ms`) | **7.17×** (`14.436` vs `103.515 ms`) | **Held ~6–9×** (direct 16-bucket `u8` array vs DuckDB general hash aggregation) |

---

## 4. Where Each Competitor Wins (Honest Scope)

- **Where SQLite 3.55.0 wins:**
  - **Lowest peak RSS at every single scale:** `23.39 MiB` (1M), `176.23 MiB` (10M), and **`1,717.41 MiB` (100M)** — beating both DuckDB (`2,195.89 MiB`) and `rulite` (`2,386.17 MiB`) via variable-length integer record encoding.
  - Full ACID OLTP transactions, point updates/inserts (`examples/sqlite-oltp`), indexed point lookups, single `.db` file portability, and full SQL surface.
- **Where DuckDB 2.0.1 wins:**
  - **Lower peak RSS than `rulite` at 100M rows:** `1,833.39 MiB` (1T) / `2,195.89 MiB` (10T) vs `rulite`'s `2,314–2,393 MiB`, thanks to native columnar row-group compression on `id: BIGINT` and `category: INTEGER` (whereas `rulite`'s in-memory `Dataset` holds uncompressed `3 × f64` + `u8`).
  - **Full general-purpose SQL OLAP:** arbitrary joins, wide tables (`30–100+` columns), strings, window functions, CTEs, and out-of-core spilling when tables exceed RAM (not stressed in this `2.3 GiB / 32 GiB` RAM-resident matrix).
  - **One-shot ad-hoc `Q2` thresholds & pre-fix inversion:** `AmountGt::prepare` scans the column once (`138.8–203.3 ms` at 100M) per distinct threshold; for a single one-shot threshold query (never repeated), DuckDB 10T (`35.8 ms` with zero threshold-specific prepare) beats `rulite`'s cold `prepare + execute` (`~147–212 ms`). Likewise, on unoptimized `main` (`e9f8ac9`), DuckDB beat `rulite` on `Q2` by `1.61×` at 10M and `2.00×` at 100M, and still beats `rulite` on non-integer/general `Q2` shapes that fall back to `Plan::Pair`.
- **Where `rul-sqlite` wins:**
  - **Repeated in-memory numeric scan & narrow-group frame queries (`Q1`, `Q2`, `Q5`) from 1M to 100M rows:** `3.33×–7.17×` faster than DuckDB 2.0.1 and `420×–2,754×` faster than unindexed SQLite 3.55.0 at 100M rows (`62–97 GB/s` sustained DRAM bandwidth on Apple M1 Max, 0 `unsafe`, bit-exact verified).
  - **Minimal embedded process footprint at 1M–10M:** `26.4 MiB` total process RSS at 1M vs `119.4 MiB` for the Python + DuckDB + NumPy + PyArrow worker process (`~95–100 MiB` of which is Python/library baseline rather than table storage).

---

## 5. Re-run Commands

```bash
# 1. Build the release benchmark binary with native SIMD
export RUSTFLAGS="-C target-cpu=native"
cargo build --release --bin scale_matrix

# 2. Create isolated Python venv with DuckDB 2.0.1, NumPy, PyArrow
uv venv /tmp/rulite-scale-venv --python 3.12
uv pip install --python /tmp/rulite-scale-venv/bin/python duckdb==2.0.1 numpy pyarrow

# 3. Run the full 1M / 10M / 100M isolated-subprocess scale matrix
/tmp/rulite-scale-venv/bin/python scripts/bench_compare/scale_matrix.py \
  --bin target/release/scale_matrix \
  --scales 1000000,10000000,100000000 \
  --out-json docs/bench_compare_scale_2026-12-21.json
```
