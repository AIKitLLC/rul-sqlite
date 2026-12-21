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

## Measured Proof (`1,000,000 × 768`, `2.9 GiB` store)

Host: Apple M1 Max (10 cores), 32 GiB RAM, macOS arm64, `rustc 1.100.1`, `--release`, `RUSTFLAGS="-C target-cpu=native"`, `cargo run --release -p rulite-vec --example mmap_bench` (median of 7 queries, warm OS page cache, fresh process per mode/op). Exact top-10 `id:distance_bits` digests verified bit-identical on every query.

| Operation (`1M × 768`, `2.9 GiB` on disk) | Materialized (`VecStore::open`) | Memory-Mapped (`VecStore::open_mmap`) | Delta / Speedup |
|---|---:|---:|---:|
| `open` latency | `5,346.37 ms` | **`0.22 ms`** | **24,302× faster** |
| `open` RSS | `2,973.0 MiB` | **`2.2 MiB`** | **-99.93% RAM (1,351× less)** |
| 1%-selective Rul-filtered search (`query_med`) | `4.20 ms` (`5,522.6 ms` end-to-end) | **`3.81 ms`** (`3.99 ms` end-to-end) | **1.10× faster query / 1,384× end-to-end** |
| 1%-selective Rul-filtered search RSS | `2,977.8 MiB` | **`193.0 MiB`** (`6.5%` of store) | **-93.5% RAM (15.4× less)** |
| Full-scan warm search (`query_med`) | `175.85 ms` (`6,477.6 ms` end-to-end) | **`146.34 ms`** (`146.71 ms` end-to-end) | **-16.8% faster warm scan / 44.2× end-to-end** |

