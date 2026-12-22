# Issue #229 AC3 Benchmark — Async Parquet HTTP Range Reader (100k Rows)

Measured honestly on **2026-12-22** against `AIKitLLC/rul-sqlite` (`main` @ `646fda4` + `#229` PR) to verify AC3 of [#229](https://github.com/AIKitLLC/rul-sqlite/issues/229): reading a 100k-row Parquet file with 2-column projection against the `<15 ms` compute latency target and single-digit HTTP Range requests.

## Machine & Toolchain

- **CPU / OS:** Apple M1 Max (`arm64`), macOS `27.2.1`
- **Rust:** `rustc 1.100.1 (20ddd0171 2026-11-25)` (`LLVM 23.1.5`)
- **Command (100% reproducible, release build):**
  ```bash
  cargo run --locked --release -p rulite-interchange --example parquet_range_bench
  ```
- **Fixture:** `100,000` rows × `6` columns (`id: i64`, `rg_key: f64`, `amount: f64`, `pad1: f64`, `pad2: f64`, `tag: Utf8`), `15` interleaved iterations (`cold` = iteration 0; `warm` = median of iterations `1..15`).
  - 10-RG layout (`10 × 10,000` rows): `4,183,808` bytes
  - 1-RG layout (`1 × 100,000` rows, standard Arrow/DuckDB default): `3,462,025` bytes

## Measured Results (Cold vs Warm)

| Scenario | Full Decode (Cold / Warm) | Range Compute In-Mem (Cold / Warm) | HTTP/1.1 `206` Loopback (Cold / Warm) | Range Reqs | Bytes Transferred (% Saved) | Parity |
|---|---:|---:|---:|---:|---:|---|
| **A:** 10 RGs × 10k, 2-col projection, all 100k rows | `2.86 ms` / `1.78 ms` | **`0.72 ms` / `0.46 ms`** | `6.34 ms` / `3.82 ms` | `22` *(note 1)* | `2,016,820 / 4,183,808` (**51.8%**) | Exact (`100,000`, `0x41bdcd6500000000`) |
| **B:** 10 RGs × 10k, 2-col + 1/10 RG zone-map prune (`9/10` pruned) | `1.75 ms` / `1.67 ms` | **`0.08 ms` / `0.07 ms`** | **`1.23 ms` / `1.08 ms`** | **`4`** | `260,668 / 4,183,808` (**93.8%**) | Exact (`10,000`, `0x4187d78400000000`) |
| **C:** 1 RG × 100k, 2-col projection (standard single-RG layout) | `1.60 ms` / `1.66 ms` | **`0.35 ms` / `0.36 ms`** | **`2.01 ms` / `2.07 ms`** | **`4`** | `1,323,480 / 3,462,025` (**61.8%**) | Exact (`100,000`, `0x41bdcd6500000000`) |

### Local SQLite Baseline (`rusqlite 0.44` in-memory B-Tree, same 100k rows)

| SQLite Operation (Local In-Memory) | Cold | Warm (Median) | Parity |
|---|---:|---:|---|
| Bulk `INSERT` 100k rows (single transaction) | `35.04 ms` | — | Exact |
| Full scan `SELECT COUNT(*), SUM(amount)` | `3.61 ms` | `3.54 ms` | Exact (`0x41bdcd6500000000`) |
| Unindexed filter `WHERE rg_key BETWEEN 4000 AND 4999` | `3.80 ms` | `3.31 ms` | Exact (`0x4187d78400000000`) |
| **Indexed PK point lookup `WHERE id = 42424`** | **`26.2 µs`** | **`7.2 µs`** | Exact (`2424.5`) |

## Honest Evaluation & Scope Caveats

1. **`<15 ms` compute target met across all 3 scenarios:** pure compute latency (`CountingRangeReader` over `Bytes`) is `0.07–0.72 ms` cold/warm, and local HTTP/1.1 `206 Partial Content` end-to-end latency is `1.08–6.34 ms` cold/warm.
2. **Loopback HTTP/1.1 `206` is NOT live WAN/R2 RTT:** this harness validates real HTTP/1.1 `Range: bytes=start-end` framing, exact server-side wire request/byte counts, and compute time without needing external cloud credentials. On real Cloudflare R2 / S3, network RTT (~5–40 ms per sequential round-trip) dominates wall-clock latency — so request count matters directly:
   - **Scenarios B & C achieve single-digit Range requests (`4` requests):** 8 B suffix length + Parquet footer + 2 projected column chunks.
   - **Note 1 (Scenario A — unpruned multi-RG):** reading 2 columns across 10 unpruned row groups currently issues `22` separate Range requests (`2` footer + `10 × 2` column chunks) because chunks are not yet coalesced across adjacent row groups. If WAN RTT is 20 ms/req and requests run sequentially, 22 requests would be dominated by network latency unless coalesced or pipelined.
3. **Where SQLite and DuckDB still win:**
   - **SQLite wins decisively on local indexed OLTP point lookups:** `7.2 µs` warm (`26.2 µs` cold) vs `70 µs` in-memory pruned Parquet (`~10×` faster) and `1.08 ms` HTTP Range (`~150×` faster). SQLite also supports transactional mutations and concurrent point lookups that read-only Parquet Range scans do not replace.
   - **DuckDB wins on local multi-threaded full-file Parquet / SQL analytics:** joins, window functions, complex SQL expressions, and multi-core vectorized Parquet pipelines over local NVMe remain faster and far richer in DuckDB than `rulite-interchange`'s single-threaded footer-first Range reader.
   - **`rulite-interchange`'s sweet spot:** stateless edge / remote-object-store reads (Cloudflare Workers + R2/S3, zero local disk, 128 MB RAM budget) where skipping 51.8%–93.8% of remote bytes and keeping compute `<1 ms` avoids downloading full Parquet objects.
