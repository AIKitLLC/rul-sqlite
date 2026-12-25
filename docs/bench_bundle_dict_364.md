# Issues #364, #416 & #418 Benchmark — `RULB1` Zstd Bundles, `SplitBlockBloom` (`RULP2`) & Castagnoli `CRC32C`

Measured honestly on **2026-12-24** against `AIKitLLC/rul-sqlite` (`main` @ `147635d`, includes `#364`, `#416`, and `#418`) on a deterministic 4,292-row Ethereum L1-shaped 3-partition dataset (`2026-10`, `2026-11`, `2026-12`).

## Machine & Reproducible Command

- **CPU / OS:** Apple M1 Max (`arm64`), macOS
- **Rust:** `rustc 1.100.1 (20ddd0171 2026-11-25)`
- **Command:**
  ```bash
  cargo run --locked --release -p rulite-store --example bundle_dict_bench
  ```
- **Dataset:** `4,292` rows (`2026-10`: `1,400`, `2026-11`: `1,492`, `2026-12`: `1,400`), 6 columns (`block_num`, `gas_used`, `wei_value`, `from_addr`, `to_addr`, `tx_hash`; ~600 reused addresses + 100% unique 32-byte `tx_hash`).

## 1. `.dict` Size Dominance & Size-Gated Zstd Compression (`#364`, `#416`)

| Bundle Layout (`RULB1`, SHA-256 verified before decode) | Total Bundle | `.dict` Bytes (% of Total) | `.ccol` Bytes | `FSB(20/32)` + `U256` | `__prune_meta.bin` | Delta vs Raw `.dict` |
|---|---:|---:|---:|---:|---:|---:|
| **Baseline (raw):** hex/wei strings in `ColKind::Text` | `589,858 B` | **`553,075 B` (`93.8%`)** | `30,818 B` | `0 B` | `0 B` | baseline |
| **Baseline + Zstd (`#416`):** size-gated `DictionaryZstd`/`ColumnDataZstd` | **`295,888 B`** | `261,013 B` (`88.2%`) | `28,910 B` | `0 B` | `0 B` | **`-49.8%`** |
| **Refined (raw):** `FSB(20/32)` + `U256Column` + Bloom/prefix metadata | `468,649 B` | `0 B` (`0.0%`) | `14,276 B` | `446,530 B` | `6,378 B` | `-20.5%` |
| **Refined + Zstd (`#416`):** `12` compressed, `6` kept raw (`tx_hash_kind=ColumnData`) | **`274,999 B`** | `0 B` (`0.0%`) | — | — | uncompressed | **`-53.4%`** (`-41.3%` vs refined raw) |

Size-gated compression only stores `*Zstd` when `8 + compressed.len() < raw.len()`, so high-entropy random `tx_hash` stays raw (`ColumnData`) with zero bloat. SHA-256 covers the **stored** bytes and is verified **before** `libzstd` runs, with a `256 MiB` uncompressed size cap (`MAX_DECOMPRESSED_ENTRY_BYTES`).

## 2. Selective HTTP/1.1 `206 Partial Content` Range Reads (`15` iters, loopback)

| Range Query (`RangeBundleClient` over loopback HTTP/1.1 `206`) | Cold | Warm (Median) | Range Requests | Bytes Transferred (% Saved) | Verification |
|---|---:|---:|---:|---:|---|
| **Present `tx_hash` (`refined` raw)** | `12.82 ms` | `2.49 ms` | `4` | `55,601 / 468,649 B` (**88.1% saved**) | Per-entry SHA-256 |
| **Present `tx_hash` (`refined + zstd`, decode path)** | `1.72 ms` | `1.40 ms` | `4` | `55,601 / 274,999 B` (**79.8% saved**) | SHA-256 before decode |
| **Absent `tx_hash`** (Bloom negative prune, `0` payload bytes) | `8.17 ms` | `1.36 ms` | `3` | `7,843 / 468,649 B` (**98.3% saved**) | Index + prune_meta SHA-256 |

*Note:* `tx_hash` is incompressible random 32-byte data, so its fetched payload stays `55,601 B` on both raw and zstd bundles; compressible `.dict`, repeated address, and `U256` entries shrink ~41–50%. Loopback timings exclude WAN/R2 RTT (~5–40 ms per sequential request).

## 3. `SplitBlockBloom` (`RULP2`) vs Legacy `BundleBloom` (`RULP1`) (`#418`)

| Keys | Filter | Bytes (bits/item) | FPR (100k probes) | Insert (ns/op) | Probe neg (ns/op) | Probe pos (ns/op) | Pre-hashed neg / pos (ns/op) |
|---:|---|---:|---:|---:|---:|---:|---:|
| `10,000` | `BundleBloom` (`k=7`) | `16,384 B` (`13.11`) | **`0.212%`** (`212/100k`) | `40.6` | `48.3` | `48.9` | — |
| `10,000` | `SplitBlockBloom` (`512` blocks) | `16,384 B` (`13.11`) | `0.373%` (`373/100k`) | **`17.1`** | `46.5` | **`28.2`** | `9.7` / `3.7` |
| `100,000` | `BundleBloom` (`65,536 B` cap, `k=7`) | `65,536 B` (`5.24`) | `11.876%` (`11,876/100k`) | `36.2` | **`72.8`** | `100.0` | — |
| `100,000` | `SplitBlockBloom` (`4,096` blocks) | `131,072 B` (`10.49`) | **`0.983%`** (`983/100k`) | **`17.2`** | `123.4` | **`37.2`** | `11.8` / `3.9` |

**Honest trade-off:** At equal byte size (`10k` keys), legacy `BundleBloom` achieves slightly lower FPR (`0.212%` vs `0.373%`). At `100k` keys, legacy `BundleBloom` hits its `65,536 B` cap and degrades to `11.88%` FPR, whereas Parquet-compatible `SplitBlockBloom` scales to `131,072 B` and holds `0.983%` FPR with `2.1×–2.7×` faster inserts/positive probes and `3.7–11.8 ns/op` pre-hashed probes. On unhashed negative probes at `100k`, `BundleBloom` (`72.8 ns/op`) was faster than `SplitBlockBloom` (`123.4 ns/op`) because the `131 KiB` filter spills more L1 cache than `65 KiB`.

## 4. Castagnoli `crc32c_bytes` vs `sha256_bytes` (`#418`)

| Payload Size | Iters | `crc32c_bytes` (ns/op, MiB/s) | `sha256_bytes` (ns/op, MiB/s) | Speedup |
|---:|---:|---:|---:|---:|
| `256 B` | `20,000` | `114.0 ns` (`2,141.1 MiB/s`) | `2,014.5 ns` (`121.2 MiB/s`) | **`17.67×`** |
| `8 KiB` | `4,000` | `5,250.6 ns` (`1,487.9 MiB/s`) | `53,649.4 ns` (`145.6 MiB/s`) | **`10.22×`** |
| `64 KiB` | `512` | `42,876.3 ns` (`1,457.7 MiB/s`) | `398,479.2 ns` (`156.8 MiB/s`) | **`9.29×`** |
| `1 MiB` | `32` | `636,364.6 ns` (`1,571.4 MiB/s`) | `5,919,130.2 ns` (`168.9 MiB/s`) | **`9.30×`** |

**Security boundary:** `crc32c_bytes` is strictly for **accidental corruption detection** on fast local tiles/entries. Remote `RULB1` bundle verification keeps **FIPS 180-4 SHA-256 mandatory**.

## Honest Caveats & Where SQLite / DuckDB Still Win
- **SQLite wins on local indexed point lookups** (`~10 µs` B-Tree vs HTTP framing + SHA-256).
- **DuckDB / Parquet wins on local multi-column analytics** with automatic dictionary + Zstd/RLE encodings.
- **Previous baseline (2026-12-22, `646fda4`):** raw `.dict` was `589,858 B`, refined raw was `468,649 B` (`-20.5%`), HTTP hit `1.15 ms` warm / miss `0.62 ms` warm on loopback.
