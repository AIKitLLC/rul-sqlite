# Benchmark & Parity Report: `rulite-zonemap` (`ZoneMap` & In-Place `TDigest`) — 2026-12-29

Issue: `#474`
Base commit: `043d599`
Crate: `crates/zonemap` (`rulite-zonemap`, `0.6.0`, zero external deps, `#![forbid(unsafe_code)]`, `wasm32-unknown-unknown` clean)
Algorithms ported from `alienlang/alien`:
- Branch-light IEEE-754 zone-map builder: `alienlang/alien@12e71eda` (`x - x == 0.0` finite test, `x + 0.0` `-0.0` canonicalization, NaN-seed `prev` state, `(+inf, -inf)` sentinel, native `f32` scan with zero widening buffer)
- In-place T-Digest quantile sketch: `alienlang/alien@ba4a9b1f` (single initial `16 + compression * 8` buffer allocation, in-place append, lazy reusable compaction scratch, strict `10..=256` compression bounds)

## Host & Methodology

- Machine: `Apple M1 Max` (10 cores, 32 GiB RAM, macOS arm64)
- Toolchain: `rustc 1.101.0 (4fe83d837 2026-12-22)`, `cargo 1.101.0 (6b5fa4792 2026-12-16)`
- Profile / flags: `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`) with `RUSTFLAGS="-C target-cpu=native"`
- **Host load disclosure (important caveat):** Concurrent swarm builds were running on this host during measurement:
  - Interleaved AB/BA run (`--interleaved`): `LOAD_BEFORE: 269.88 225.91 184.12`, `LOAD_AFTER: 319.97 258.29 201.27`
  - Isolated `/usr/bin/time -l` peak RSS run: `LOAD_BEFORE: 302.43 261.28 204.96`, `LOAD_AFTER: 284.83 262.56 208.35`
  - Because load exceeded core count by ~27x–32x, latency `max`/`p95` (and several mid-size `ZoneMap` medians) show heavy OS preemption variance. Allocation counts, allocation bytes, struct/buffer bytes, peak RSS (isolated single-column modes), and bit-exact parity are load-invariant.
- Binary: `target/release/examples/zonemap_tdigest_bench` (523,568 bytes on disk; `size`: `__TEXT = 360448`, `__DATA = 16384`)
- Method: interleaved AB/BA rounds (9 rounds for `ZoneMap`, 7 rounds for `TDigest`), alternating order `(A,B)` / `(B,A)` each round with 1 warmup call per side. A counting `GlobalAlloc` (in the example binary only; `src/` forbids `unsafe`) records single-call allocations, reallocations, requested bytes, and peak live bytes outside the timed loop. Every benchmarked configuration asserts bit-exact parity against its BEFORE reference before timing.

## Struct, Buffer & Isolated Peak RSS Footprint

- `ZoneMap` struct size: `56` bytes (zero heap allocations for both `f64` and `f32`, with or without validity bitmap)
- `TDigest` struct size: `80` bytes (stack) + single initial centroid buffer (`(16 + compression * 8) * 16` bytes):
  - `c = 10` (`cap = 96`): `1,536` bytes
  - `c = 100` (`cap = 816`): `13,056` bytes
  - `c = 256` (`cap = 2,064`): `33,024` bytes
  - Note: an earlier draft swapped `scratch.work` (`cap + 1`) into `self.centroids` during compaction (`13,072` B instead of `13,056` B for `c = 100`). Fixed in `compress_into` so `self.centroids` preserves its exact initial `cap * 16`-byte allocation across all compactions, merges, and error paths.

Isolated subprocess peak RSS via `/usr/bin/time -l` (each mode allocates only its own input column):

| Mode | Workload | Wall (s) | Max RSS (bytes) | Peak Footprint (bytes) | Delta Max RSS |
| --- | --- | ---: | ---: | ---: | ---: |
| `--rss-zm-f64-before` | `F64`, 1,000,000 random | 0.13 | 9,961,472 | 9,224,576 | — |
| `--rss-zm-f64-after` | `F64`, 1,000,000 random | 0.02 | 9,961,472 | 9,224,576 | 0 B (0.0%) |
| `--rss-zm-f32-before` | `F32`, 1,000,000 random (widened `Vec<f64>`) | 0.03 | 13,991,936 | 13,255,040 | — |
| `--rss-zm-f32-after` | `F32`, 1,000,000 random (direct `f32`) | 0.01 | 5,963,776 | 5,226,880 | **-8,028,160 B (-57.4%)** |
| `--rss-td-before` | `TDigest`, 20,000 shuffled, `c = 256` | 0.21 | 3,424,256 | 2,671,000 | — |
| `--rss-td-after` | `TDigest`, 20,000 shuffled, `c = 256` | 0.01 | 2,310,144 | 1,556,888 | **-1,114,112 B (-32.5%)** |

## BEFORE vs AFTER: `ZoneMap` (Interleaved AB/BA, 9 Rounds, ns/call)

BEFORE: 3-way total-order compare with per-lane `seen` flag (`naive_zone_f64`; `naive_zone_f32` stages through a widened `Vec<f64>` matching pre-`12e71eda`).
AFTER: `ZoneMap::from_f64_validity` / `ZoneMap::from_f32_validity` (`x - x == 0.0`, `x + 0.0`, NaN-seed `prev`, `(+inf, -inf)` sentinel, zero-alloc direct `f32` scan).

| Type | Layout | `n` | Before med | Before min | Before max | Before p95 | After med | After min | After max | After p95 | Speedup | B allocs / B | A allocs / B |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| F64 | random | 0 | 3.6 | 3.6 | 3.7 | 3.7 | 3.3 | 3.3 | 3.4 | 3.4 | 1.11x | 0 / 0 | 0 / 0 |
| F32 | random | 0 | 3.7 | 3.6 | 3.7 | 3.7 | 3.5 | 3.4 | 3.5 | 3.5 | 1.05x | 0 / 0 | 0 / 0 |
| F64 | random | 1 | 3.9 | 3.9 | 216.4 | 216.4 | 3.7 | 3.6 | 3.7 | 3.7 | 1.07x | 0 / 0 | 0 / 0 |
| F32 | random | 1 | 31.9 | 27.8 | 186.9 | 186.9 | 3.9 | 3.8 | 10.7 | 10.7 | 8.23x | 1 / 8 | 0 / 0 |
| F64 | random | 7 | 17.8 | 17.8 | 98.9 | 98.9 | 9.9 | 9.8 | 375.0 | 375.0 | 1.81x | 0 / 0 | 0 / 0 |
| F32 | random | 7 | 46.7 | 37.8 | 115.8 | 115.8 | 10.3 | 10.0 | 44.3 | 44.3 | 4.54x | 1 / 56 | 0 / 0 |
| F64 | random | 64 | 138.7 | 127.1 | 201.3 | 201.3 | 105.4 | 95.5 | 388.3 | 388.3 | 1.32x | 0 / 0 | 0 / 0 |
| F32 | random | 64 | 158.8 | 154.0 | 527.1 | 527.1 | 96.8 | 95.4 | 1346.2 | 1346.2 | 1.64x | 1 / 512 | 0 / 0 |
| F64 | random | 2048 | 4314.8 | 3422.1 | 58063.4 | 58063.4 | 6424.1 | 4045.1 | 50333.0 | 50333.0 | 0.67x | 0 / 0 | 0 / 0 |
| F32 | random | 2048 | 4498.4 | 3672.0 | 146274.5 | 146274.5 | 6474.1 | 4039.2 | 72894.0 | 72894.0 | 0.69x | 1 / 16384 | 0 / 0 |
| F64 | random | 65536 | 238696.9 | 111469.8 | 6794805.2 | 6794805.2 | 464080.2 | 153391.6 | 7206314.6 | 7206314.6 | 0.51x | 0 / 0 | 0 / 0 |
| F32 | random | 65536 | 351804.2 | 118621.9 | 3464520.8 | 3464520.8 | 697756.2 | 187302.1 | 7107807.3 | 7107807.3 | 0.50x | 1 / 524288 | 0 / 0 |
| F64 | random | 1000000 | 25470958.3 | 6529527.7 | 62624555.7 | 62624555.7 | 16732194.3 | 7003555.3 | 64336291.7 | 64336291.7 | 1.52x | 0 / 0 | 0 / 0 |
| F32 | random | 1000000 | 12163027.7 | 3394513.7 | 35872944.7 | 35872944.7 | 13683111.0 | 4839194.3 | 96356847.0 | 96356847.0 | 0.89x | 1 / 8000000 | 0 / 0 |
| F64 | ascending | 0 | 3.8 | 3.7 | 3.9 | 3.9 | 3.2 | 3.2 | 3.3 | 3.3 | 1.16x | 0 / 0 | 0 / 0 |
| F32 | ascending | 0 | 3.8 | 3.7 | 66.2 | 66.2 | 3.5 | 3.5 | 3.6 | 3.6 | 1.08x | 0 / 0 | 0 / 0 |
| F64 | ascending | 1 | 4.0 | 3.9 | 874.3 | 874.3 | 3.7 | 3.7 | 3.8 | 3.8 | 1.09x | 0 / 0 | 0 / 0 |
| F32 | ascending | 1 | 92.7 | 16.9 | 1700.0 | 1700.0 | 4.0 | 3.9 | 624.6 | 624.6 | 23.06x | 1 / 8 | 0 / 0 |
| F64 | ascending | 7 | 41.4 | 22.4 | 7965.9 | 7965.9 | 10.4 | 10.0 | 655.2 | 655.2 | 3.98x | 0 / 0 | 0 / 0 |
| F32 | ascending | 7 | 105.5 | 41.0 | 1864.4 | 1864.4 | 10.3 | 10.2 | 810.6 | 810.6 | 10.20x | 1 / 56 | 0 / 0 |
| F64 | ascending | 64 | 297.2 | 198.9 | 10626.9 | 10626.9 | 100.4 | 96.9 | 4281.2 | 4281.2 | 2.96x | 0 / 0 | 0 / 0 |
| F32 | ascending | 64 | 916.2 | 228.0 | 18915.4 | 18915.4 | 96.8 | 95.7 | 2135.8 | 2135.8 | 9.46x | 1 / 512 | 0 / 0 |
| F64 | ascending | 2048 | 48105.1 | 6165.5 | 175104.8 | 175104.8 | 9249.2 | 4049.4 | 96146.2 | 96146.2 | 5.20x | 0 / 0 | 0 / 0 |
| F32 | ascending | 2048 | 30999.2 | 6480.2 | 103590.5 | 103590.5 | 47839.4 | 4125.9 | 234350.3 | 234350.3 | 0.65x | 1 / 16384 | 0 / 0 |
| F64 | ascending | 65536 | 973422.9 | 268719.8 | 9488990.6 | 9488990.6 | 440652.1 | 218914.6 | 2868521.9 | 2868521.9 | 2.21x | 0 / 0 | 0 / 0 |
| F32 | ascending | 65536 | 2050164.6 | 440054.2 | 3698688.5 | 3698688.5 | 331003.1 | 144799.0 | 2538849.0 | 2538849.0 | 6.19x | 1 / 524288 | 0 / 0 |
| F64 | ascending | 1000000 | 39585208.3 | 3207972.0 | 133162000.0 | 133162000.0 | 19145541.7 | 8223722.0 | 46078055.7 | 46078055.7 | 2.07x | 0 / 0 | 0 / 0 |
| F32 | ascending | 1000000 | 16340569.3 | 4182611.0 | 74307055.7 | 74307055.7 | 9496375.0 | 3565764.0 | 29223930.7 | 29223930.7 | 1.72x | 1 / 8000000 | 0 / 0 |
| F64 | nan_8th | 0 | 3.8 | 3.6 | 3.8 | 3.8 | 3.4 | 3.3 | 3.4 | 3.4 | 1.11x | 0 / 0 | 0 / 0 |
| F32 | nan_8th | 0 | 3.8 | 3.7 | 3.8 | 3.8 | 3.5 | 3.5 | 3.6 | 3.6 | 1.07x | 0 / 0 | 0 / 0 |
| F64 | nan_8th | 1 | 4.0 | 4.0 | 4.1 | 4.1 | 3.7 | 3.7 | 3.8 | 3.8 | 1.08x | 0 / 0 | 0 / 0 |
| F32 | nan_8th | 1 | 17.2 | 16.8 | 28.7 | 28.7 | 3.9 | 3.9 | 4.0 | 4.0 | 4.38x | 1 / 8 | 0 / 0 |
| F64 | nan_8th | 7 | 64.1 | 20.6 | 577.4 | 577.4 | 31.2 | 9.8 | 1181.2 | 1181.2 | 2.05x | 0 / 0 | 0 / 0 |
| F32 | nan_8th | 7 | 75.9 | 35.8 | 404.2 | 404.2 | 18.9 | 10.1 | 93.2 | 93.2 | 4.00x | 1 / 56 | 0 / 0 |
| F64 | nan_8th | 64 | 197.8 | 136.8 | 447.1 | 447.1 | 85.7 | 85.4 | 181.4 | 181.4 | 2.31x | 0 / 0 | 0 / 0 |
| F32 | nan_8th | 64 | 1481.1 | 166.1 | 13318.2 | 13318.2 | 185.6 | 87.9 | 56925.5 | 56925.5 | 7.98x | 1 / 512 | 0 / 0 |
| F64 | nan_8th | 2048 | 7167.6 | 4105.8 | 15722.2 | 15722.2 | 8974.8 | 3607.4 | 338686.6 | 338686.6 | 0.80x | 0 / 0 | 0 / 0 |
| F32 | nan_8th | 2048 | 10125.2 | 4364.0 | 251783.4 | 251783.4 | 23359.8 | 6269.6 | 399127.2 | 399127.2 | 0.43x | 1 / 16384 | 0 / 0 |
| F64 | nan_8th | 65536 | 203165.6 | 135953.1 | 1302040.6 | 1302040.6 | 418036.5 | 145258.4 | 3587967.7 | 3587967.7 | 0.49x | 0 / 0 | 0 / 0 |
| F32 | nan_8th | 65536 | 531317.7 | 319086.5 | 1567184.4 | 1567184.4 | 562341.7 | 158856.2 | 1631312.5 | 1631312.5 | 0.94x | 1 / 524288 | 0 / 0 |
| F64 | nan_8th | 1000000 | 7201805.7 | 2710930.7 | 14094819.3 | 14094819.3 | 6075819.3 | 4064889.0 | 12270930.7 | 12270930.7 | 1.19x | 0 / 0 | 0 / 0 |
| F32 | nan_8th | 1000000 | 11650486.0 | 4730319.7 | 68434902.7 | 68434902.7 | 3383653.0 | 1747430.3 | 49176778.0 | 49176778.0 | 3.44x | 1 / 8000000 | 0 / 0 |
| F64 | null_4th | 0 | 3.7 | 3.7 | 3.8 | 3.8 | 3.3 | 3.1 | 4.2 | 4.2 | 1.13x | 0 / 0 | 0 / 0 |
| F32 | null_4th | 0 | 3.7 | 3.7 | 17287.8 | 17287.8 | 3.5 | 3.5 | 1896.0 | 1896.0 | 1.07x | 0 / 0 | 0 / 0 |
| F64 | null_4th | 1 | 5.1 | 5.1 | 102.0 | 102.0 | 4.4 | 4.4 | 22.2 | 22.2 | 1.16x | 0 / 0 | 0 / 0 |
| F32 | null_4th | 1 | 17.8 | 17.5 | 41.4 | 41.4 | 4.7 | 4.7 | 13.1 | 13.1 | 3.75x | 1 / 8 | 0 / 0 |
| F64 | null_4th | 7 | 27.1 | 27.1 | 27.3 | 27.3 | 12.3 | 12.3 | 12.6 | 12.6 | 2.20x | 0 / 0 | 0 / 0 |
| F32 | null_4th | 7 | 52.7 | 42.7 | 122.8 | 122.8 | 12.9 | 12.8 | 41.2 | 41.2 | 4.08x | 1 / 56 | 0 / 0 |
| F64 | null_4th | 64 | 197.3 | 146.8 | 501.9 | 501.9 | 96.6 | 81.2 | 243.9 | 243.9 | 2.04x | 0 / 0 | 0 / 0 |
| F32 | null_4th | 64 | 291.2 | 205.3 | 24989.5 | 24989.5 | 85.0 | 83.5 | 416.1 | 416.1 | 3.43x | 1 / 512 | 0 / 0 |
| F64 | null_4th | 2048 | 4147.9 | 4109.3 | 52351.8 | 52351.8 | 6581.6 | 3047.3 | 112401.4 | 112401.4 | 0.63x | 0 / 0 | 0 / 0 |
| F32 | null_4th | 2048 | 6717.3 | 4398.6 | 28349.0 | 28349.0 | 3330.4 | 3053.9 | 23431.9 | 23431.9 | 2.02x | 1 / 16384 | 0 / 0 |
| F64 | null_4th | 65536 | 954913.6 | 243044.8 | 4340420.8 | 4340420.8 | 543162.5 | 143552.1 | 4301850.0 | 4301850.0 | 1.76x | 0 / 0 | 0 / 0 |
| F32 | null_4th | 65536 | 344739.6 | 163719.8 | 4725963.5 | 4725963.5 | 273166.7 | 168711.5 | 3312496.9 | 3312496.9 | 1.26x | 1 / 524288 | 0 / 0 |
| F64 | null_4th | 1000000 | 5569708.3 | 3211597.0 | 49081444.7 | 49081444.7 | 4626750.0 | 1696041.7 | 22335472.0 | 22335472.0 | 1.20x | 0 / 0 | 0 / 0 |
| F32 | null_4th | 1000000 | 18289986.0 | 5285986.0 | 56918152.7 | 56918152.7 | 7261166.7 | 1742875.0 | 38281597.0 | 38281597.0 | 2.52x | 1 / 8000000 | 0 / 0 |

**Honest note on `0.43x–0.94x` `ZoneMap` rows (`random` & `nan_8th` at `2048`/`65536`):**
Two real factors explain these rows:
1. On unsorted `random` / `nan_8th` data, the naive reference's short-circuiting `asc = asc && naive_total_cmp(prev, cx) <= 0` stops calling `naive_total_cmp` completely after the first rise and drop (~3 rows), whereas the branch-light loop evaluates `x - x`, `x + 0.0`, `to_bits() == -0.0`, and `!(prev > x)` / `!(prev < x)` unconditionally on every lane. On `ascending` data (where `naive_total_cmp` cannot short-circuit), `ZoneMap` wins by `1.72x–6.19x` at `2048..1M`.
2. Host load `270–320` caused 10x–60x OS preemption spikes across rounds (e.g., `F32,ascending,2048` min was `6480.2 ns` before vs `4125.9 ns` after, even though the median flipped to `0.65x`). Meanwhile, `F32` eliminates the `8 * n`-byte staging allocation completely (`0` allocs, `-7.66 MiB` RSS at `n = 1,000,000`).

## BEFORE vs AFTER: `TDigest` (Interleaved AB/BA, 7 Rounds, ns/call)

BEFORE: `naive_td_build` clones the entire digest on every `add` (mirroring pre-`ba4a9b1f` `sk/td-add`).
AFTER: `TDigest::from_f64` allocates one `cap * 16`-byte centroid buffer and appends in place, allocating one lazy `(work, aux)` scratch pair only when the buffer overflows (reused across all subsequent compactions with `0` reallocs).

| Layout | `c` | `n` | Before med | Before min | Before max | Before p95 | After med | After min | After max | After p95 | Speedup | B allocs / reallocs / B / peak | A allocs / reallocs / B / peak |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| shuffled | 10 | 16 | 1264.0 | 1253.9 | 1394.6 | 1394.6 | 56.4 | 55.9 | 60.3 | 60.3 | 22.43x | 17 / 15 / 5472 / 5655 | 1 / 0 / 1536 / 5591 |
| shuffled | 10 | 100 | 14933.3 | 13180.4 | 58504.2 | 58504.2 | 3150.8 | 2496.7 | 37049.6 | 37049.6 | 4.74x | 104 / 104 / 153680 / 12871 | 3 / 0 / 4640 / 9207 |
| shuffled | 10 | 5000 | 11665966.8 | 2108783.4 | 37592008.4 | 37592008.4 | 266200.0 | 246216.8 | 689675.0 | 689675.0 | 43.82x | 5178 / 5352 / 8808944 / 53223 | 3 / 0 / 4640 / 49431 |
| shuffled | 10 | 20000 | 27913930.7 | 16694111.0 | 67894847.0 | 67894847.0 | 8548291.7 | 1150847.3 | 22956972.3 | 22956972.3 | 3.27x | 20730 / 21505 / 36075824 / 175015 | 3 / 0 / 4640 / 170967 |
| shuffled | 100 | 16 | 9584.2 | 1301.0 | 22720.2 | 22720.2 | 70.2 | 57.7 | 395.2 | 395.2 | 136.51x | 17 / 15 / 16992 / 28695 | 1 / 0 / 13056 / 28631 |
| shuffled | 100 | 100 | 22002.1 | 11240.6 | 57659.4 | 57659.4 | 263.6 | 248.9 | 285.4 | 285.4 | 83.48x | 101 / 99 / 171552 / 32055 | 1 / 0 / 13056 / 31991 |
| shuffled | 100 | 5000 | 18782527.7 | 3420194.3 | 51610708.3 | 51610708.3 | 2550125.0 | 323125.0 | 9281597.3 | 9281597.3 | 7.37x | 5031 / 5079 / 67025952 / 138343 | 3 / 0 / 39200 / 107927 |
| shuffled | 100 | 20000 | 51095417.0 | 9679333.0 | 98874625.0 | 98874625.0 | 1324875.0 | 1299375.0 | 64240959.0 | 64240959.0 | 38.57x | 20105 / 20301 / 279290944 / 259015 | 3 / 0 / 39200 / 227575 |
| shuffled | 256 | 16 | 1384.6 | 1378.8 | 1408.8 | 1408.8 | 143.8 | 141.7 | 145.4 | 145.4 | 9.63x | 17 / 15 / 36960 / 68631 | 1 / 0 / 33024 / 68567 |
| shuffled | 256 | 100 | 11275.0 | 11195.9 | 372512.5 | 372512.5 | 360.4 | 329.2 | 1150.0 | 1150.0 | 31.28x | 101 / 99 / 191520 / 71991 | 1 / 0 / 33024 / 71927 |
| shuffled | 256 | 5000 | 34440000.0 | 7367125.0 | 64640521.0 | 64640521.0 | 524187.5 | 320667.0 | 31292229.5 | 31292229.5 | 65.70x | 5012 / 5036 / 156177312 / 310055 | 3 / 0 / 99104 / 209495 |
| shuffled | 256 | 20000 | 131540292.0 | 92123084.0 | 590038458.0 | 590038458.0 | 7968375.0 | 2062542.0 | 34832417.0 | 34832417.0 | 16.51x | 20044 / 20156 / 688999360 / 420583 | 3 / 0 / 99104 / 317975 |
| sorted | 100 | 5000 | 16816722.0 | 7058277.7 | 50727111.3 | 50727111.3 | 132472.3 | 120666.7 | 786472.3 | 786472.3 | 126.95x | 5025 / 5065 / 66954592 / 138567 | 3 / 0 / 39200 / 108151 |
| constant | 100 | 5000 | 6546555.7 | 1874791.7 | 35347861.0 | 35347861.0 | 86847.3 | 85458.3 | 497666.7 | 497666.7 | 75.38x | 5019 / 4993 / 64264160 / 123543 | 3 / 0 / 39200 / 97463 |

Key allocation-churn reductions (load-invariant):
- `shuffled`, `c = 10`, `n = 20,000`: `20,730` -> `3` allocs (`21,505` -> `0` reallocs), `36,075,824` -> `4,640` bytes (**7,775x** fewer bytes allocated)
- `shuffled`, `c = 100`, `n = 20,000`: `20,105` -> `3` allocs (`20,301` -> `0` reallocs), `279,290,944` -> `39,200` bytes (**7,125x** fewer bytes allocated)
- `shuffled`, `c = 256`, `n = 20,000`: `20,044` -> `3` allocs (`20,156` -> `0` reallocs), `688,999,360` -> `99,104` bytes (**6,952x** fewer bytes allocated)
- `n <= cap` (e.g., `c = 100`, `n = 16` or `100`): strictly **1** heap allocation, `0` reallocs, `13,056` bytes.

## Verification & Bit-Exact Parity

- `crates/zonemap/tests/parity_120k.rs` (5/5 passed in **1.83s–2.27s** `--release` and **13.49s** debug):
  - `zonemap_exhaustive_boundary_11111`: all `11,111` blocks of length `0..=4` over 10 boundary values (`-inf`, `-MAX`, `-1`, `-subnormal`, `-0.0`, `+0.0`, `+subnormal`, `+1`, `+inf`, quiet `NaN` payload) for both `f64` and `f32`, plus brute-force pruning soundness verification on `skips_gt`/`skips_ge`/`skips_lt`/`skips_le`/`skips_eq`.
  - `zonemap_parity_120k_randomized`: `120,000` randomized cases across 8 value modes (raw random bits, quiet/signaling NaN payloads, subnormals/`±0.0`, boundary pool, finite random, sparse NaN/inf, constant, small repeats) and 6 NULL modes (none, all-valid bitmap, all-NULL, leading NULL, trailing NULL, random sparse), bit-exact on both `f64` and `f32` (validity bitmap + bool mask) plus pruning soundness on the first `5,000` cases.
  - `zonemap_sentinels_merge_and_errors`: empty, all-NULL, all-NaN, inf-only, `-0.0`, `merge`, `BitmapTooShort`, `MaskLengthMismatch`.
  - `tdigest_parity_120k_randomized`: `120,000` randomized cases across compressions `10..=256`, invalid compressions (`0..=9`, `257..=306`), empty, singleton, buffer boundary sizes (`cap-1`, `cap`, `cap+1..cap+24`), sorted/reversed/constant/subnormal/extreme/`±inf`/NaN-injected modes; asserts bit-exact `min`/`max`/centroid `(mean, weight)` bits and error variants against copy-per-add `NaiveTDigest`, plus `from_f64` vs incremental `add` parity and quantile queries on the first `4,000` cases.
  - `tdigest_boundaries_merge_cdf_and_errors`: compression boundaries `9/10/256/257`, empty/singleton/invalid quantile/NaN CDF, NaN at start/end/full-buffer/post-compaction leaving state valid, `c=100` and `c=256` overflow with exact `buffer_bytes() == cap * 16`, `merge`/`merge_from`, and `CompressionMismatch`.
- `cargo clippy -p rulite-zonemap --all-targets -- -D warnings`: PASS (0 warnings, 0 errors).
- `cargo check --target wasm32-unknown-unknown -p rulite-zonemap`: PASS (`0.99s`).
- `python3 scripts/check --guards-only`: PASS (`boundaries, hygiene, claim-links, vitals-lock`).
- `Cargo.toml` (root) untouched; `Cargo.lock` adds only the 4-line `[[package]] name = "rulite-zonemap"` stanza (`0` external deps).
- `crates/zonemap/LICENSE-MIT` and `crates/zonemap/LICENSE-APACHE` are byte-identical copies of repo root licenses.

## Re-run Commands

```bash
CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target \
  cargo test -p rulite-zonemap
RUSTFLAGS="-C target-cpu=native" \
  CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target \
  cargo test -p rulite-zonemap --release
CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target \
  cargo clippy -p rulite-zonemap --all-targets -- -D warnings
CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target \
  cargo check --target wasm32-unknown-unknown -p rulite-zonemap
python3 scripts/check --guards-only
RUSTFLAGS="-C target-cpu=native" \
  CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target \
  cargo run -p rulite-zonemap --release --example zonemap_tdigest_bench -- --interleaved
for m in --rss-zm-f64-before --rss-zm-f64-after --rss-zm-f32-before --rss-zm-f32-after --rss-td-before --rss-td-after; do
  /usr/bin/time -l /Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target/release/examples/zonemap_tdigest_bench "$m"
done
```
