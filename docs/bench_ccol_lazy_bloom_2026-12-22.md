# In-Memory `.ccol` Tile-Decode + ZoneMap / Bloom Benchmark

- **Date:** 2026-12-22 (re-measured after independent review: 3 warmups, 25 rotated iterations)
- **Branch:** `feat/ccol-lazy-bloom-helper-and-bench` (rebased onto `main` @ `997629f`)
- **Harness:** `crates/engine/examples/ccol_lazy_bloom_bench.rs`
- **Command:** `cargo run --locked --release -p rulite-engine --example ccol_lazy_bloom_bench`
- **Dataset:** `262,144` rows (`256` tiles × `1,024` rows = `2.0 MiB` raw `f64`), encoded atomically with `CcolTileIndex::write_f64_file` and loaded into RAM via `CcolTileIndex::open_file` (`std::fs::read` — **not** measuring disk I/O / `pread` / `mmap`)
- **Machine:** `Apple M1 Max`, 32 GiB RAM, `Darwin 27.2.0 arm64`, `rustc 1.100.1`

## Results (3 warmups, 25 rotated iterations, median µs, lower is better)

| Shape | `.ccol` size (ratio) | Eager full decode | Plain ZM + lazy (tiles) | Bloom ZM + lazy (tiles) | Eager / Bloom | Parity |
|---|---:|---:|---:|---:|---:|---|
| Range-clustered `Gt` (`2/256` match, Bloom not consulted) | `5,653 B` (`370.98×`) | `195.6 µs` | **`3.2 µs`** (`2/256`) | **`2.1 µs`** (`2/256`) | **`93.85×`** | PASS |
| Low-card `Eq` (wide `[0,10k]`, `1/256` hit + 1 FP) | `18,277 B` (`114.74×`) | `480.4 µs` | `455.6 µs` (`256/256`) | **`6.8 µs`** (`2/256`) | **`71.17×`** | PASS |
| High-card `Eq` (`1024` uniq/tile, Bloom saturates) | `227,764 B` (`9.21×`) | `3,298.7 µs` | `3,255.9 µs` (`256/256`) | `3,243.7 µs` (`256/256`) | **`1.02×`** | PASS |

### One-Time Zone-Map Build Cost (excluded from query medians above)

| Shape | `build_zone_map` | `build_zone_map_with_bloom` |
|---|---:|---:|
| Range-clustered `Gt` | `373.9 µs` | `565.3 µs` |
| Low-card `Eq` | `522.2 µs` | `591.8 µs` |
| High-card `Eq` | `351.6 µs` | `553.9 µs` |

## Key Findings & Scope

1. **Scope honesty:** Timing covers **in-memory `Vec<u8>` tile decompression + execution** only (`open_file` reads the compressed file into `raw: Vec<u8>` upfront). It eliminates the *decoded* full-column `f64` RAM buffer (`2.0 MiB`), not the compressed buffer (`5.6–227.8 KiB`). `build_zone_map*` currently require the uncompressed `&[f64]` slice once at build time.
2. **Range-clustered `Gt`:** `rul`'s `fast_predicated` path skips `254/256` tiles (`99.2%`) without consulting Bloom (**`61×–94×`** faster than eager decode; `2.1 µs` vs `3.2 µs` is sub-5 µs scheduling jitter between identical paths). Only `Gt` was measured here (not `Lt`/range).
3. **Low-cardinality `Eq` with wide `[min, max]`:** Plain zone map prunes `0/256` tiles (`455.6 µs`). `build_zone_map_with_bloom` prunes `254/256` tiles (`1` true hit + `1` Bloom false positive, zero false negatives) for **`6.8 µs`** (**`71.17×`** vs eager, **`67.0×`** vs plain).
4. **High-cardinality `Eq` (`1,024` uniq/tile):** The 256-bit (`[u64; 4]`) partitioned Bloom filter **saturates** (`0/256` pruned, zero false negatives), yielding **no pruning speedup** (`3,243.7 µs` vs `3,255.9 µs` plain — the earlier un-warmed fixed-order run's `0.88×` / `+23%` gap disappeared once warmed and rotated), while paying ~`+200 µs` one-time Bloom build cost. Keep Bloom opt-in for low-cardinality columns.
5. **1:1 alignment locked:** `crates/engine/src/ccol_provider.rs` enforces `const _: () = assert!(rulite_columns::codec::TILE == rulite_rul::L1_TILE_LEN)` (`1,024`).
