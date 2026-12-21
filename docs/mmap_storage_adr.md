# ADR: Memory-Mapped Column & Vector Storage (`#111` Slices 2–3)

- **Status:** Accepted (2026-12-21)
- **Tracking:** `AIKitLLC/rul-sqlite#111` (Slices 2–3), unblocking `AIKitLLC/rul-sqlite#102` (`1M × 768` disk-resident `rulite-vec`)

## Context

`rulite-store` Slice 1 (`#291`) introduced streaming column writes/reads so commits and opens no longer double-buffer whole files in RAM. However, `Store::open` still materializes every column into heap `Vec<f64>` / `Vec<f32>` buffers (`1M × 768 × 4 B = 3.07 GiB` per vector column), causing O(dataset) open latency and resident memory even when a query touches only 1% of rows (e.g., filtered `rulite-vec` search).

## Decision

1. **External dependency: `memmap2 = "0.9"`** gated under `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]` in `crates/store/Cargo.toml`.
   - **Why `memmap2`:** MIT/Apache-2.0 licensed, zero transitive bloat beyond `libc` (Unix) / `windows-sys` (Windows), battle-tested across Rust databases, and supports both Unix (`mmap`) and Windows (`MapViewOfFile`).
   - **Alternatives considered:**
     - *Hand-rolled `libc::mmap`*: still pulls `libc`, duplicates platform safety edge cases, and breaks Windows portability (`Verify MCP on windows-latest`).
     - *`std`-only*: Rust `std` has no portable memory-mapping API.
2. **Explicit opt-in read-only open path (`Store::open_mmap`, `VecStore::open_mmap`):**
   - Existing `Store::open`, `Store::open_compressed`, and Q1/Q2/Q5 frame paths remain **100% unchanged** (zero regression risk).
   - `Store::open_mmap` parses `MANIFEST`, maps immutable committed column files (`.col` and `.vec`, `enc == 0`), and validates headers and exact byte lengths in **O(columns)** without faulting payload pages.
   - `MmapSnapshot::verify_checksums(&self)` provides explicit full FNV-1a verification matching `Store::open` bit-for-bit.
   - Compressed columns (`.ccol` / `.cvec`, `enc == 1`) transparently decode on open so mixed stores open cleanly through `Store::open_mmap`.
3. **Alignment & zero-`unsafe` slice access:**
   - **`.col` (`f64`):** 8-byte `u64` row-count header followed by `n × 8` little-endian bytes. Since `mmap` bases are page-aligned (4 KiB / 16 KiB) and `8 % align_of::<f64>() == 0`, `&mmap[8..]` is guaranteed 8-byte aligned on little-endian targets and exposed as `&[f64]` via `zerocopy::FromBytes::ref_from_bytes` with **zero `unsafe` cast**.
   - **`.vec` (`RULV1` `f32`):** 17-byte header (`"RULV1"` + `u64` rows + `u32` dim). Because `17 % 4 != 0`, casting `&mmap[17..]` to `&[f32]` would be undefined behavior. To stay **100% byte-compatible with existing `RULV1` files** and keep zero `unsafe` casts, `MmapVecColumn::read_row_into` decodes only the requested row slice `[17 + row * dim * 4 ..]` into a caller-provided scratch buffer (`f32::from_le_bytes`), faulting only the OS pages of touched rows.
4. **Safety boundary & residual risk (honest contract):**
   - `unsafe { memmap2::Mmap::map(&file) }` is confined to one private helper (`map_readonly_file`) in `crates/store/src/mmap.rs`.
   - **Immutability invariant:** `rulite-store` never modifies committed epoch files in place; every mutation writes new immutable `t<table>_c<col>_e<epoch>.*` files and atomically swaps `MANIFEST`.
   - **Residual risk:** As with SQLite mmap, LMDB, and DuckDB, an *external* process truncating or overwriting an open store file out-of-band can trigger `SIGBUS` or inconsistent reads. Callers sharing a directory with untrusted external writers should use `Store::open` (materialized + verified).
5. **WASM consequence:**
   - `wasm32-unknown-unknown` has no OS `mmap`. On `wasm32`, `memmap2` is excluded at Cargo dependency resolution and `Store::open_mmap` falls back cleanly to the materialized reader, producing **bit-identical** column values and query results.

## Measured Proof (`1,000,000 × 768`, `2.9 GiB` store — 2-Way Independent Verification)

Host: Apple M1 Max (10 cores), 32 GiB RAM, macOS arm64, `rustc 1.100.1`, `--release`, `RUSTFLAGS="-C target-cpu=native"`, `cargo run --release -p rulite-vec --example mmap_bench` (fresh process per mode/op, warm OS page cache).

Verified via **two independent methods**:
1. **Way 1 (Interleaved A/B + OS kernel `/usr/bin/time -l`):** 3 interleaved rounds (`mat, mmap, mat, mmap, mat, mmap`) measuring wall time alongside kernel-reported `maximum resident set size` (`ru_maxrss`), `peak memory footprint` (dirty/private RAM excluding clean reclaimable page-cache pages), and `page reclaims` (soft page faults).
2. **Way 2 (Zero-shared-code raw-file Python oracle):** an independent Python script reading `t1_c0_e2.col`, `t1_c1_e2.col`, `t1_c2_e2.vec`, and `t1_c3_e2.col` directly from disk via `struct.unpack` verified **10/10 winning rows bit-exact** (`id`, `bucket == 7.0`, and `f64 distance.to_bits()`) for both 1%-selective filtered search and full-scan search.

| Operation (`1M × 768`, `2.9 GiB` on disk, interleaved median of 3 rounds) | Materialized (`VecStore::open`) | Memory-Mapped (`VecStore::open_mmap`) | Delta / Ratio |
|---|---:|---:|---:|
| `open` latency | `5,044.88 ms` | **`0.24 ms`** | **21,020× faster** |
| `open` kernel `ru_maxrss` / `peak memory footprint` | `2,977.8 MiB` / `2,977.7 MiB` (`190,614` reclaims) | **`2.3 MiB`** / **`1.2 MiB`** (`473` reclaims) | **1,295× less RSS / 2,481× smaller dirty footprint** |
| 1%-selective Rul-filtered search (`query` / end-to-end) | `3.75 ms` / `5,048.6 ms` | **`3.52 ms`** / **`3.77 ms`** | **6.1% faster query / 1,339× faster end-to-end** |
| 1%-selective kernel `ru_maxrss` / `peak memory footprint` | `2,977.8 MiB` / `2,977.7 MiB` (`190,965` reclaims) | **`192.0 MiB`** (`6.5%` of store) / **`6.0 MiB`** (`12,676` reclaims) | **15.5× less RSS / 496× smaller dirty footprint** |
| Full-scan search (`query` / end-to-end) | `190.58 ms` / `5,786.8 ms` | `201.45 ms` / **`201.70 ms`** | **+5.7% query (honest interleaved cost of fresh page-table mappings + scalar LE decode) / 28.7× faster end-to-end** |
| Full-scan kernel `ru_maxrss` / `peak memory footprint` | `2,974.2 MiB` / `2,974.6 MiB` | `2,933.6 MiB` (clean page cache) / **`4.0 MiB`** | **743× smaller dirty footprint** |

> **Honest caveat on full-scan:** An earlier non-interleaved run showed `mmap` slightly ahead on full-scan (`146.34 ms` vs `175.85 ms`). Under strict interleaved A/B fresh-process runs, `mmap` full-scan query is **+5.7% slower** than materialized (`201.45 ms` vs `190.58 ms`) because a fresh `mmap` faults page-table entries across the full `2.9 GiB` file on first scan and decodes unaligned `RULV1` `f32` bytes via `from_le_bytes`, whereas `VecStore::open` already paid `5.6 s` upfront to copy all rows into aligned heap RAM. End-to-end (`open + query`) is still **28.7× faster** and dirty memory footprint drops **743×** (`4.0 MiB` vs `2,974.6 MiB`).


