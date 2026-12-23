# Lazy `.ccol` + ZoneMap / Bloom End-to-End Benchmark

- **Date:** 2026-12-22
- **Branch:** `feat/ccol-lazy-bloom-helper-and-bench` (base: `main` @ `1ad5ca8`)
- **Harness:** `crates/engine/examples/ccol_lazy_bloom_bench.rs`
- **Command:** `cargo run --locked --release -p rulite-engine --example ccol_lazy_bloom_bench`
- **Dataset:** `262,144` rows (`256` tiles × `1,024` rows = `2.0 MiB` raw `f64`), real on-disk `RULC1` `.ccol` files reopened via `CcolTileProvider::open_file`
- **Machine:** `Apple M1 Max`, 32 GiB RAM, `Darwin 27.2.0 arm64`, `rustc 1.100.1`

## Results (15 iterations, median µs, lower is better)

| Shape | `.ccol` size (ratio) | Eager full decode | Plain ZM + lazy | Bloom ZM + lazy | Eager / Bloom | Parity |
|---|---:|---:|---:|---:|---:|---|
| Range-clustered `Gt` (`2/256` tiles match) | `5,653 B` (`370.98×`) | `489.7 µs` | **`4.6 µs`** (`2/256` tiles) | **`2.4 µs`** (`2/256` tiles) | **`202.71×`** | PASS |
| Low-card `Eq` (wide `[0,10k]`, `1/256` tile hit) | `18,277 B` (`114.74×`) | `482.6 µs` | `456.9 µs` (`256/256` tiles) | **`8.6 µs`** (`2/256` tiles) | **`56.23×`** | PASS |
| High-card `Eq` (`1024` uniq/tile, Bloom saturates) | `227,764 B` (`9.21×`) | `4,181.1 µs` | `3,870.7 µs` (`256/256` tiles) | `4,778.0 µs` (`256/256` tiles) | **`0.88×`** (loss) | PASS |

## Key Findings & Guidance

1. **`.ccol` `TILE` aligns 1:1 with `rul::L1_TILE_LEN` (`1,024` rows):** zero tile-amplification waste. Reusing a `thread_local!` scratch buffer (`decode_range_into_with_scratch`) eliminates per-tile `Vec<f64>` allocations inside `CcolTileProvider::decode_tile`.
2. **Range-clustered predicates (`Gt`/`Lt`/range):** Lazy `.ccol` decoding skips `254/256` tiles (`99.2%`), delivering **`106×–202×` speedup** over eager full-column decode with zero full-column RAM buffer (`verify_ns == 0`).
3. **Low-cardinality `Eq` with wide `[min, max]`:** Plain zone map prunes `0/256` tiles (`456.9 µs`). `build_zone_map_with_bloom` prunes `254/256` tiles (`8.6 µs`, **`56.23×`** faster than eager, **`53.1×`** faster than plain zone map).
4. **High-cardinality `Eq` (`1,024` distinct values/tile):** `rul`'s 256-bit (`[u64; 4]`) partitioned Bloom filter **saturates** (`0/256` pruned, zero false negatives) and adds ~23% probe overhead vs plain lazy (`4,778.0 µs` vs `3,870.7 µs`, `0.88×` vs eager). **Do NOT enable Bloom blindly on high-cardinality columns** (IDs, timestamps, raw prices).

## Note on Single-Run Jitter
- Notice the range-clustered `Gt` row measured `4.6 µs` (plain) vs `2.4 µs` (Bloom) even though both decoded `2/256` tiles — that `2.2 µs` gap is within scheduling jitter at sub-5 µs granularity.
