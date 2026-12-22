# Issue #364 Benchmark — Proof-Carrying `RULB1` Single-File Bundle, HTTP Range Pruning & `.dict` Dominance

Measured honestly on **2026-12-22** against `AIKitLLC/rul-sqlite` (`main` @ `646fda4` + `#364` Range/Bloom/dict PR) on a deterministic 4,292-row Ethereum L1-shaped 3-partition dataset (`2026-10`, `2026-11`, `2026-12`).

## Machine & Reproducible Command

- **CPU / OS:** Apple M1 Max (`arm64`), macOS `27.2.1`
- **Rust:** `rustc 1.100.1 (20ddd0171 2026-11-25)`
- **Command:**
  ```bash
  cargo run --locked --release -p rulite-store --example bundle_dict_bench
  ```
- **Dataset:** `4,292` rows (`2026-10`: `1,400`, `2026-11`: `1,492`, `2026-12`: `1,400`), 6 columns (`block_num`, `gas_used`, `wei_value`, `from_addr`, `to_addr`, `tx_hash`; ~600 reused addresses + 100% unique 32-byte `tx_hash`).

## 1. `.dict` Size Dominance: Text Dictionary vs `FixedSizeBinary(20/32)` + `U256Column`

| Bundle Layout (`RULB1`, SHA-256 verified) | Total Bundle | `.dict` Bytes (% of Total) | `.ccol` Bytes | `FSB(20/32)` + `U256` Bytes | `__prune_meta.bin` (Bloom + Prefix) | Net Size Delta |
|---|---:|---:|---:|---:|---:|---:|
| **Baseline:** hex/wei strings in `ColKind::Text` (`.dict` + `.ccol`) | `589,858 B` | **`553,075 B` (`93.8%`)** | `30,818 B` | `0 B` | `0 B` | baseline |
| **Refined:** `FixedSizeBinary(20/32)` + `U256Column` + Bloom/prefix metadata | **`468,649 B`** | **`0 B` (`0.0%`)** | `14,276 B` | `446,530 B` | `6,378 B` | **`-20.5%`** |

### Honest Breakdown of the Trade-off (Why `-20.5%` and Not More Yet)
1. **High-cardinality `tx_hash` (100% unique) wins big:** `66 B` hex + `4 B` dict length + `.ccol` code drops to `32 B/row` raw binary (`>50%` smaller, zero dict lookup).
2. **Fixed-width `U256` (`32 B/row`) trades bytes for O(1) fixed-width indexing:** 18–20 digit decimal wei strings take ~`20 B` as ASCII, whereas uncompressed `U256` stores 32 bytes (with ~24 leading zero bytes per row). Compressing `U256` / `FSB` chunks (e.g., Zstd/LZ4 or leading-zero stripping) is the next natural size lever.
3. **Low-cardinality addresses (`from_addr`/`to_addr`, ~600 distinct addresses across 4,292 rows) favor dictionary coding:** flat `20 B/row` stores repeated addresses once per row (`85,840 B` per column), whereas dictionary-deduplicated binary IDs (`u16`/`u32` codes + compact 20-byte binary dict) would beat both hex `.dict` and flat `FSB(20)` when address reuse is high.

## 2. Selective HTTP/1.1 `206 Partial Content` Range Reads + SHA-256 Verification

| Range Query (`RangeBundleClient` over loopback HTTP/1.1 `206`, `15` iters) | Cold | Warm (Median) | Range Requests | Bytes Transferred (% Saved) | Verification |
|---|---:|---:|---:|---:|---|
| **Present `tx_hash` in `2026-11`** (Bloom + prefix prune skips `2026-10` & `2026-12`) | `1.71 ms` | **`1.15 ms`** | **`4`** *(trailer + footer + prune_meta + `2026-11`)* | `55,601 / 468,649 B` (**88.1% saved**) | Per-entry SHA-256 verified |
| **Absent `tx_hash`** (Bloom negative prune, **0 payload bytes**) | `0.68 ms` | **`0.62 ms`** | **`3`** *(trailer + footer + prune_meta)* | `7,843 / 468,649 B` (**98.3% saved**) | Index + prune_meta SHA-256 verified |

## Honest Caveats & Where SQLite / DuckDB Still Win
- **Loopback HTTP/1.1 `206` excludes WAN/R2 RTT:** real R2/S3 adds ~5–40 ms per sequential Range round-trip (so 3–4 requests take ~20–160 ms wall-clock over WAN unless trailer+footer or metadata are cached/coalesced).
- **SQLite wins on local indexed point lookups:** a local SQLite B-Tree index answers a `tx_hash` lookup in single-digit microseconds (`~7 µs`) with zero HTTP framing or SHA-256 hashing overhead.
- **DuckDB / Parquet wins on compressed multi-column local analytics:** dictionary + Zstd encoding in Parquet automatically compresses low-cardinality addresses and leading zeros in numeric columns better than uncompressed `FixedSizeBinary(20)`/`U256`.
- **`RULB1` + `__prune_meta.bin` fits:** immutable, single-file, tamper-evident distribution over stateless HTTP Range / R2 where clients must reject any 1-bit corruption before trusting selectively fetched partition slices.
