# Issue #229 AC3, #414 & #417 Benchmark — Async Parquet HTTP Range Reader (100k Rows)

Measured honestly on **2026-12-24** against `AIKitLLC/rul-sqlite` (`main` @ `147635d`, includes `arrow-*/parquet 60.2.0` from `#414` and leading `PAR1` header coalescing + `Waker::noop()` from `#417`).

## Machine & Toolchain

- **CPU / OS:** Apple M1 Max (`arm64`), macOS
- **Rust:** `rustc 1.100.1 (20ddd0171 2026-11-25)`
- **Command (100% reproducible, release build):**
  ```bash
  cargo run --locked --release -p rulite-interchange --example parquet_range_bench
  ```
- **Fixture:** `100,000` rows × `6` columns (`id: i64`, `rg_key: f64`, `amount: f64`, `pad1: f64`, `pad2: f64`, `tag: Utf8`), `15` interleaved iterations (`cold` = iteration 0; `warm` = median of iterations `1..15`).
  - 10-RG layout (`10 × 10,000` rows): `4,183,148` bytes (`arrow/parquet 60.2.0`; was `4,183,808` bytes on `57.3.3`)
  - 1-RG layout (`1 × 100,000` rows, standard Arrow/DuckDB default): `3,461,975` bytes (was `3,462,025` bytes on `57.3.3`)

## Measured Results (Cold vs Warm)

| Scenario | Full Decode (Cold / Warm) | Range Compute In-Mem (Cold / Warm) | HTTP/1.1 `206` Loopback (Cold / Warm) | Range Reqs (`#417` vs pre-`#417`) | Bytes Transferred (% Saved) | Parity |
|---|---:|---:|---:|---:|---:|---|
| **A:** 10 RGs × 10k, 2-col projection, all 100k rows | `2.83 ms` / `1.53 ms` | **`0.56 ms` / `0.42 ms`** | `14.61 ms` / `7.89 ms` | **`21`** *(was `22`)* | `2,016,820 / 4,183,148` (**51.8%**) | Exact (`100,000`, `0x41bdcd6500000000`) |
| **B:** 10 RGs × 10k, 2-col + 1/10 RG zone-map prune (`9/10` pruned) | `1.39 ms` / `1.82 ms` | **`0.07 ms` / `0.09 ms`** | `1.62 ms` / `4.34 ms` | **`4`** *(unchanged)* | `260,668 / 4,183,148` (**93.8%**) | Exact (`10,000`, `0x4187d78400000000`) |
| **C:** 1 RG × 100k, 2-col projection (standard single-RG layout) | `2.53 ms` / `1.44 ms` | **`0.45 ms` / `0.38 ms`** | `3.35 ms` / `2.54 ms` | **`3`** *(was `4`, `-25%`)* | `1,323,480 / 3,461,975` (**61.8%**) | Exact (`100,000`, `0x41bdcd6500000000`) |

### Local SQLite Baseline (`rusqlite 0.44` in-memory B-Tree, same 100k rows)

| SQLite Operation (Local In-Memory) | Cold | Warm (Median) | Parity |
|---|---:|---:|---|
| Bulk `INSERT` 100k rows (single transaction) | `40.13 ms` | — | Exact |
| Full scan `SELECT COUNT(*), SUM(amount)` | `6.06 ms` | `3.80 ms` | Exact (`0x41bdcd6500000000`) |
| Unindexed filter `WHERE rg_key BETWEEN 4000 AND 4999` | `3.42 ms` | `3.45 ms` | Exact (`0x4187d78400000000`) |
| **Indexed PK point lookup `WHERE id = 42424`** | **`13.0 µs`** | **`10.1 µs`** | Exact (`2424.5`) |

## Honest Evaluation & What Changed in `#414` + `#417`

1. **Deterministic request-count improvement (`#417`):** coalescing the 4-byte leading `PAR1` magic read into `coalesce_ranges` drops `scenario_A` from `22 → 21` requests and `scenario_C` from `4 → 3` requests (`-25%`) with **`0` extra bytes transferred**, while keeping `scenario_B` (`4` reqs) and the standalone `read_parquet_metadata_async` API verifying `PAR1` fail-closed.
2. **Safety cleanup (`#417`):** replaced `unsafe { Waker::from_raw(...) }` with safe `std::task::Waker::noop()`, reducing `crates/interchange/src/range_reader.rs` to **`0 unsafe`** (ratcheted in `docs/vitals_lock.json`).
3. **Loopback ms variance:** loopback HTTP/1.1 `206` wall-clock timings swing substantially across runs (e.g., unchanged `scenario_B` ranged `1.01–5.35 ms` across runs on the same machine). Quote the **deterministic Range request & byte counts** and `<1 ms` in-memory compute time rather than loopback HTTP wall-clock jitter.
4. **Loopback is NOT live WAN/R2 RTT:** real R2/S3 adds ~5–40 ms per sequential round-trip, making `scenario_A`'s `21` unpruned multi-RG requests sensitive to sequential RTT unless coalesced or pipelined concurrently.
5. **Where SQLite & DuckDB still win:** SQLite wins local indexed OLTP point lookups (`10.1 µs` warm vs `90 µs` in-mem pruned Parquet / `4.34 ms` loopback HTTP). DuckDB wins multi-threaded local full-file Parquet / SQL analytics. `rulite-interchange`'s sweet spot is stateless edge/R2 reads where skipping `51.8%–93.8%` of remote bytes avoids downloading full objects.
