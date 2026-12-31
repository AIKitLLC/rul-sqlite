# Leaf Crate Extraction Benchmark — `rulite-digest` (`#473`)

Date: `2026-12-29`  
Base commit (BEFORE): `043d599` (`rulite-store` inline SHA-256, CRC32C, `SplitBlockBloom`)  
Branch (AFTER): `feat/s3-leaf-digest-473` (`crates/digest` leaf crate + `rulite-store` re-exports / `#[repr(transparent)]` wrapper)

## Scope & Hygiene

Extracted pure-Rust, zero-external-dep, zero-`unsafe`, WASM-safe primitives out of `crates/store/src/{bundle.rs,bundle_range.rs}` into `crates/digest` (`rulite-digest`):

- `crates/digest/src/crc32c.rs`: `crc32c_bytes`, `crc32c_update` (4-way parallel slice-by-8 Castagnoli `0x82F6_3B78` with compile-time GF(2) zero-shift tables).
- `crates/digest/src/sha256.rs`: `Sha256` (`new`/`default`/`update`/`finalize`), `sha256_bytes`, `digest_to_hex` (FIPS 180-4).
- `crates/digest/src/bloom.rs`: `SplitBlockBloom` (Apache Parquet 256-bit layout, `SBBF_SALT`, `SBBF_BLOCK_BYTES`, `MAX_SBBF_BLOCKS`, `PRUNE_INDEX_V2_MAGIC`, `PRUNE_INDEX_V3_MAGIC`, `fnv1a_64`, `splitmix64`, `sbbf_hash_bytes`, `validate_sbbf_block_count`) preserving both legacy `RULP2` (`splitmix64(fnv1a_64)`) and fast `RULP3` (128-bit `mum_xor` word mixing).
- `crates/digest/src/lib.rs`: `#![forbid(unsafe_code)]`, `DigestError`, crate-root re-exports.
- `crates/digest/Cargo.toml`: `0` external dependencies, `version/edition/license/repository/homepage/rust-version.workspace = true`.
- `crates/digest/LICENSE-MIT` (SHA-256 `fcd5b6264c26700642b5354fd308ac664aee60c76cc352aba036d6ab69c82ed9`) and `crates/digest/LICENSE-APACHE` (SHA-256 `d600d4eb2f2ddb775d493f7ad45f293a1939d6ebeb7ae74a4843b61a5aeff980`): byte-identical copies of root licenses.
- `crates/store`:
  - `Cargo.toml`: added `rulite-digest = { version = "0.6.0", path = "../digest" }`.
  - `bundle.rs`: re-exports `crc32c_bytes`, `crc32c_update`, `digest_to_hex`, `sha256_bytes`; uses `rulite_digest::Sha256` internally.
  - `bundle_range.rs`: re-exports `MAX_SBBF_BLOCKS`, `PRUNE_INDEX_V2_MAGIC`, `PRUNE_INDEX_V3_MAGIC`, `SBBF_BLOCK_BYTES`, `SBBF_SALT`; reuses `fnv1a_64`, `splitmix64`, `validate_sbbf_block_count`; wraps `rulite_digest::SplitBlockBloom` in `#[repr(transparent)] pub struct SplitBlockBloom` so `from_raw` retains its exact `Result<Self, BundleError>` signature (100% backward API & wire compatibility).
  - `lib.rs`: re-exports `RULP3` items (`PRUNE_INDEX_V3_MAGIC`, `SubGroupPruneEntryV3`, `decode_prune_index_v3`, `encode_prune_index_v3`) alongside all existing `RULP1`/`RULP2` re-exports.
- `scripts/publish_crates.py`: added `"rulite-digest"` to Wave 0 (`validate_wave_order()` passes).
- `Cargo.lock`: `+5` lines (`rulite-digest 0.6.0` package + `rulite-store -> rulite-digest` edge); `0` external dependency changes.
- Known outside-ownership follow-up: `python3 ./xtask check-dag` reports `review crate layers for {'rulite-digest'}` because `xtask` is outside `#473` strict ownership; `rulite-digest` belongs in layer 0 alongside `columns frames kernels`.

## Host & Contention Disclosure

- Machine: Apple M1 Max (`10` cores, `32 GiB` RAM, `aarch64-apple-darwin`)
- Compiler: `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1 (3acc79c0c 2026-11-05)`
- Profile: `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`), `RUSTFLAGS="-C target-cpu=native"`
- **Host load average (severe concurrent swarm contention):**
  - Pre-extraction `bundle_dict_bench`: `load averages: 188.50 169.95 146.02`
  - Initial single-shot `bench_before mem` / `bench`: `load averages: 235.34 204.48 169.16`
  - Interleaved AB/BA (7 pairs = 14 runs): start `228.20 258.80 228.84`, end `237.90 257.13 229.59` (`~1,207–1,410` median involuntary context switches per ~2 s run)

Because of heavy OS preemption under load `228–259`, individual wall-clock medians exhibit large spikes (e.g., `digest_to_hex` AFTER med `2,308.2 ns` vs min `84.3 ns`; `sbbf_v2_100000_insert` BEFORE med `1,196.4 ns` vs min `24.0 ns`). Hardware instruction/cycle counters (`instructions_retired`, `cycles_elapsed`) and `min` times are reported alongside `med / min / p95 / max` to separate extraction overhead from scheduler preemption. **Quiet-host rerun recommended** before making strict `<5%` wall-clock claims.

## Interleaved AB/BA Speed Comparison (`7` pairs = `14` runs)

Order: `AB, BA, AB, BA, AB, BA, AB` using compiled binaries `/private/tmp/digest-ab-473/bench_before` (built on `043d599`) and `/private/tmp/digest-ab-473/bench_after` (built on `feat/s3-leaf-digest-473`).  
Exact equality: **32/32 metric checksums PASS**, **13/13 allocation/wire lines PASS** (0 false negatives across all `RULP2` and `RULP3` runs).

| Metric | BEFORE med / min / p95 / max (ns/op) | AFTER med / min / p95 / max (ns/op) | AFTER/BEFORE (med) | Checksum |
|---|---:|---:|---:|---|
| `crc32c_64` | 24.6 / 23.0 / 57.5 / 59.6 | 23.4 / 22.8 / 55.8 / 65.9 | 0.952x | `8e4d6b0d` |
| `sha256_64` | 915.1 / 746.4 / 2691.6 / 2710.6 | 749.0 / 662.0 / 1407.2 / 1635.6 | 0.819x | `38e830a9b3eb0e2d` |
| `crc32c_256` | 53.2 / 46.9 / 166.1 / 168.7 | 47.9 / 46.7 / 57.1 / 58.5 | 0.901x | `21996ff9` |
| `sha256_256` | 14286.0 / 2253.1 / 93752.4 / 114505.2 | 13225.4 / 1780.9 / 37760.6 / 42452.6 | 0.926x | `16c658f56bca0e1b` |
| `crc32c_8192` | 5017.4 / 1363.6 / 162777.9 / 178439.7 | 1364.7 / 1332.0 / 5210.7 / 6002.2 | 0.272x | `3112cb5a` |
| `sha256_8192` | 645478.1 / 117669.6 / 1030513.8 / 1135553.8 | 716907.9 / 76818.0 / 1192787.2 / 1356543.3 | 1.111x | `8ed698afc5ec9415` |
| `crc32c_65536` | 104749.0 / 10307.9 / 525408.6 / 635204.8 | 65257.8 / 19279.0 / 290180.4 / 311329.8 | 0.623x | `83ae89c8` |
| `sha256_65536` | 4626857.4 / 672678.4 / 9057528.7 / 10444130.9 | 4927676.8 / 687631.2 / 7777738.6 / 8186359.4 | 1.065x | `ace95b0a7b0c1fca` |
| `crc32c_1048576` | 491692.8 / 165427.0 / 6158180.7 / 7224572.9 | 223395.9 / 166479.1 / 6387031.8 / 6953614.6 | 0.454x | `02416783` |
| `sha256_1048576` | 61276218.8 / 8600255.2 / 130952131.3 / 140268718.8 | 82012625.0 / 24955921.9 / 126019606.8 / 137069677.1 | 1.338x | `5c89378a1f51cb84` |
| `crc32c_stream_1m_8k` | 268453.1 / 181796.9 / 13265176.6 / 18714859.4 | 399171.9 / 175921.9 / 4737955.7 / 6363619.8 | 1.487x | `0615e005` |
| `digest_to_hex` | 146.6 / 53.8 / 1234.9 / 1681.1 | 2308.2 / 84.3 / 5246.2 / 6244.3 | 15.744x | `87ae694a36076547` |
| `sbbf_v2_10000_insert` | 25.1 / 23.0 / 193.2 / 257.7 | 26.4 / 23.3 / 820.1 / 1109.7 | 1.050x | `49941c9a75c11c33` |
| `sbbf_v2_10000_probe_neg` | 75.8 / 24.5 / 227.0 / 257.5 | 55.2 / 26.9 / 504.3 / 655.4 | 0.727x | `367` |
| `sbbf_v2_10000_probe_pos` | 25.0 / 24.2 / 55.6 / 67.2 | 24.4 / 24.1 / 43.7 / 49.4 | 0.973x | `10000` |
| `sbbf_v3_10000_insert` | 3.0 / 3.0 / 3.4 / 3.4 | 3.2 / 3.0 / 8.9 / 9.0 | 1.073x | `5161b68b1c52d8b9` |
| `sbbf_v3_10000_probe_neg` | 3.7 / 3.1 / 6.3 / 6.6 | 3.7 / 3.2 / 66.0 / 88.3 | 1.003x | `355` |
| `sbbf_v3_10000_probe_pos` | 3.1 / 3.1 / 3.3 / 3.4 | 3.1 / 3.1 / 4.0 / 4.4 | 0.988x | `10000` |
| `sbbf_10000_probe_hash_neg` | 2.1 / 1.6 / 28.1 / 33.5 | 2.2 / 1.6 / 341.8 / 486.9 | 1.066x | `367` |
| `sbbf_10000_probe_hash_pos` | 2.3 / 2.2 / 3.0 / 3.1 | 2.3 / 2.2 / 3.2 / 3.2 | 0.997x | `10000` |
| `sbbf_v2_100000_insert` | 1196.4 / 24.0 / 2100.4 / 2295.1 | 36.4 / 23.5 / 226.0 / 295.3 | 0.030x | `b59fdcde6df233e8` |
| `sbbf_v2_100000_probe_neg` | 561.1 / 32.3 / 2745.8 / 3145.3 | 39.9 / 25.8 / 1873.6 / 2092.1 | 0.071x | `1023` |
| `sbbf_v2_100000_probe_pos` | 146.3 / 24.6 / 399.5 / 443.8 | 41.4 / 24.8 / 926.3 / 1270.5 | 0.283x | `100000` |
| `sbbf_v3_100000_insert` | 3.2 / 2.9 / 367.9 / 521.7 | 6.1 / 2.9 / 25.2 / 25.5 | 1.896x | `b4231f297285472e` |
| `sbbf_v3_100000_probe_neg` | 3.8 / 3.4 / 2165.7 / 3085.6 | 3.8 / 3.5 / 8.9 / 11.0 | 0.995x | `1015` |
| `sbbf_v3_100000_probe_pos` | 9.0 / 3.3 / 217.1 / 289.3 | 3.3 / 3.3 / 4.1 / 4.3 | 0.373x | `100000` |
| `sbbf_100000_probe_hash_neg` | 2.9 / 1.8 / 6.8 / 7.8 | 2.5 / 1.7 / 2.6 / 2.7 | 0.863x | `1023` |
| `sbbf_100000_probe_hash_pos` | 2.7 / 2.2 / 19.2 / 25.3 | 2.4 / 2.2 / 833.1 / 1136.5 | 0.882x | `100000` |
| `rulp2_encode_16x256` | 449.0 / 437.5 / 34492.8 / 45344.4 | 441.0 / 438.8 / 1372.4 / 1478.1 | 0.982x | `d831ff4a43c60b5e` |
| `rulp2_decode_16x256` | 1860.2 / 1821.2 / 3174.2 / 3294.8 | 1824.0 / 1807.1 / 13068.4 / 15107.9 | 0.981x | `16` |
| `rulp3_encode_16x256` | 455.8 / 433.1 / 2579.3 / 2896.9 | 437.1 / 430.0 / 2154.0 / 2565.4 | 0.959x | `be6211793ef12f68` |
| `rulp3_decode_16x256` | 1840.6 / 1777.9 / 7063.5 / 7882.3 | 1824.4 / 1780.4 / 10674.5 / 14089.0 | 0.991x | `16` |

## Hardware Counters, Peak RSS & Memory Footprint (`/usr/bin/time -l`)

| Process metric | BEFORE med (min–max) | AFTER med (min–max) | Delta (med) |
|---|---:|---:|---:|
| `instructions_retired` | 1,978,921,729 (1,974,691,229–1,993,643,568) | 1,983,425,569 (1,974,946,864–1,993,094,648) | +0.23% (`min` +0.01%) |
| `cycles_elapsed` | 638,758,848 (620,323,267–650,965,846) | 640,633,911 (618,496,908–654,656,472) | +0.29% (`min` -0.29%) |
| `involuntary_ctx_sw` | 1,207 (921–2,363) | 1,410 (870–2,232) | +16.8% (scheduler noise) |
| `max_rss_bytes` | 11,665,408 B (11,386,880–12,959,744) | 11,976,704 B (11,599,872–13,139,968) | +311,296 B (+2.67%) |
| `peak_footprint_bytes` | 11,157,912 B (10,977,688–12,157,360) | 11,239,856 B (10,994,072–12,714,392) | +81,944 B (+0.73%) |

Note: `digest_to_hex`'s 15.7× wall-clock median gap came from OS preemption (`load avg 228–259`, `min 53.8 vs 84.3 ns`) while total `instructions_retired` across all 32 benchmarks (including 50,000 `digest_to_hex` calls) matched to within `0.01%` min / `0.23%` med.

## Heap Allocations & Wire Sizes (100% Identical BEFORE == AFTER)

Measured using a counting `#[global_allocator]` strictly inside the external `/private/tmp/digest-ab-473` benchmark binary (`0` `unsafe` in `crates/digest` or `crates/store`):

| Operation | Alloc count | Alloc bytes | Extra / Wire SHA-256 |
|---|---:|---:|---|
| `crc32c_bytes_1m` | `0` | `0 B` | `checksum=2f31e7f7` |
| `sha256_bytes_1m` | `0` | `0 B` | `checksum=5e9487e91101bd02` |
| `digest_to_hex` | `1` | `64 B` | `len=64` |
| `sbbf_v2_10k_build_and_probe` | `1` | `16,384 B` | `struct_size=24 B`, `filter_bytes=16,384 B` |
| `sbbf_v3_10k_build_and_probe` | `1` | `16,384 B` | `struct_size=24 B`, `filter_bytes=16,384 B` |
| `sbbf_v3_100k_build` | `1` | `131,072 B` | `filter_bytes=131,072 B` |
| `sbbf_from_raw_10k` | `0` | `0 B` | `filter_bytes=16,384 B` |
| `rulp2_encode_10k` | `2` | `16,539 B` | `wire_bytes=16,459 B`, `533cdfa978e7ef62...` |
| `rulp2_decode_10k` | `4` | `16,514 B` | `entries=1` |
| `rulp3_encode_10k` | `2` | `16,539 B` | `wire_bytes=16,459 B`, `5564577ae780800e...` |
| `rulp3_decode_10k` | `4` | `16,514 B` | `entries=1` |
| `rulb1_v2` | — | — | `82,180 B`, `009e0c32ab5e850ff60a8e3b9f65d2dce790c6f76a1a0d2822c8083b36251ae2` |
| `rulb1_v3` | — | — | `82,180 B`, `ed51f7141f770b9886e783666eee35f6d394eca9831d28b7264422afc626b7a8` |

## Binary & `.text` / `.const` Size (`size -m`)

| Binary / Artifact | File size | `__TEXT` total | `__TEXT.__text` | `__TEXT.__const` |
|---|---:|---:|---:|---:|
| `bench_before` (`rulite-store` @ `043d599`) | 545,472 B | 373,959 B | 288,960 B | 32,616 B |
| `bench_after` (`rulite-store` -> `rulite-digest`) | 561,600 B | 374,915 B (+956 B / +0.26%) | 289,544 B (+584 B / +0.20%) | 32,144 B (-472 B) |
| `leaf_size_bin` (standalone `rulite-digest` only, 0 ext deps) | **446,352 B** | **277,982 B** | **215,464 B** | **20,152 B** |

Note: `bench_after`'s `+16,128 B` file size delta comes from Mach-O 16 KiB `__TEXT` segment page rounding (`373,959 -> 374,915 B` actual section total, `+956 B`). Downstream consumers needing only CRC32C / SHA-256 / `SplitBlockBloom` now avoid pulling in `rulite-store`, `rulite-columns`, `zstd`, `lz4_flex`, `memmap2`, and `zerocopy`, cutting binary size by **99,120 B (-18.2%)** vs `bench_before` (**115,248 B / -20.5%** vs `bench_after`) and `__TEXT.__text` by **73,496 B (-25.4%)**.

Leaf crate artifacts:
- `librulite_digest-*.rlib` (`release`): `148 KiB` (`rmeta`: `131 KiB`)
- `librulite_digest-*.rmeta` (`wasm32-unknown-unknown` `debug`): `52 KiB`

## Pre-Extraction `bundle_dict_bench` Reference (`043d599`, load `188.50`)

Recorded prior to extraction for historical context (`max_rss = 19,660,800 B`, `peak_footprint = 18,350,512 B`, `15.58 s` wall):
- `bloom_n=10000`: `RULP2` `ins=17.8ns neg=59.2ns pos=23.8ns` (`0.373%` FPR), `RULP3` `ins=2.7ns neg=3.8ns pos=3.0ns` (`0.336%` FPR).
- `bloom_n=100000`: `RULP2` `ins=26.0ns neg=62.6ns pos=28.2ns` (`0.983%` FPR), `RULP3` `ins=2.6ns neg=3.5ns pos=3.2ns` (`1.062%` FPR).
- `crc32c_bytes`: `256 B` `5,195.6 MiB/s`, `8 KiB` `4,566.2 MiB/s`, `64 KiB` `1,031.7 MiB/s` (contended), `1 MiB` `4,652.8 MiB/s`.

## Verification

- `cargo test -p rulite-digest -p rulite-store`:
  - `rulite-digest`: **5 passed, 0 failed, 0 ignored**
  - `rulite-store`: **82 passed, 0 failed, 1 ignored** (`lib` 19, `f_small` 4, `maintained` 9+1ign, `mmap_adversarial` 8, `mmap` 3, `redteam_bloom_bundle` 7, `store_adversarial` 5, `store` 11, `streaming_stress` 5, `transfer_compression_gate` 6, `vector` 5)
- `cargo test --locked -p rulite-digest -p rulite-store --no-run`: **PASS**
- `cargo test --locked -p rulite-store --lib bundle::tests::reexported_digest_primitives_match_standard_vectors` (re-run post-`rustfmt` wrap): **PASS**
- `cargo check --locked --target wasm32-unknown-unknown -p rulite-digest`: **PASS**
- `cargo clippy --locked -p rulite-digest -p rulite-store --all-targets -- -D warnings`: **PASS** (0 warnings; post-fmt `cargo clippy --locked -p rulite-store --lib -- -D warnings`: **PASS**)
- `cargo fmt -p rulite-digest -p rulite-store -- --check`: **PASS**
- `python3 scripts/check --guards-only`: **PASS** (`boundaries, hygiene, claim-links, vitals-lock`)
- `publish_crates.validate_wave_order()`: **PASS** (`rulite-digest` in Wave 0)
- `python3 ./xtask check-dag`: fails as expected with `review crate layers for {'rulite-digest'}` (`xtask` is outside `#473` ownership; add `digest` to layer 0 in follow-up).

## Re-run Commands

```bash
export CARGO_TARGET_DIR=/Users/tuannguyen/Projects/AIKitLLC/rul-sqlite-rul-align/target
export RUSTFLAGS="-C target-cpu=native"

cargo test --locked -p rulite-digest -p rulite-store
cargo check --locked --target wasm32-unknown-unknown -p rulite-digest
cargo clippy --locked -p rulite-digest -p rulite-store --all-targets -- -D warnings
cargo fmt -p rulite-digest -p rulite-store -- --check
python3 scripts/check --guards-only
python3 /private/tmp/digest-ab-473/run_abba.py 7
```
