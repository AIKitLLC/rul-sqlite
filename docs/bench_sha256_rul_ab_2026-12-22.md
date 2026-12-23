# `stdlib/sha256.rul` (Tier 0 RLFX) vs pure-Rust SHA-256 — A/B Report

- **Date:** 2026-12-22
- **Pinned `rul`:** `AIKitLLC/rul@f42c773031bc4262c22e63131686c204289f114d` (embedded `stdlib/sha256.rul`, `CAP_NONE`)
- **Harness:** `crates/rul-adapter/examples/sha256_rul_ab.rs`
- **Command:** `cargo run --locked --release -p rulite-rul --example sha256_rul_ab`
- **Machine:** `Apple M1 Max`, 32 GiB RAM, `Darwin 27.2.0 arm64`, `rustc 1.100.1`

## Results (median µs, lower is better)

| Input size | iters | Rust native (`bundle::sha256_bytes` mirror) | `stdlib/sha256.rul` (Tier 0 RLFX) | Ratio (`rul / rust`) | Parity |
|---|---:|---:|---:|---:|---|
| 0 B (empty) | 15 | **0.292** | 172.6 | **591× slower** | PASS (exact 32 B) |
| 3 B (`"abc"`) | 15 | **0.291** | 164.6 | **566× slower** | PASS (exact 32 B) |
| 64 B (1 block) | 15 | **0.625** | 267.8 | **428× slower** | PASS (exact 32 B) |
| 4 KiB chunk | 5 | **20.833** | 6725.3 | **323× slower** | PASS (exact 32 B) |

## Decision

**Keep `crates/store/src/bundle.rs::sha256_bytes` (pure Rust, 0 external deps, 0 `unsafe`). Do NOT replace with `stdlib/sha256.rul`.**

Why:
1. On Tier 0 RLFX (`execute_tier0_export_call`), `stdlib/sha256.rul` is **323×–591× slower** than pure-Rust SHA-256 due to bytecode interpreter dispatch, per-call `verify_shared_library` overhead, and the byte-wise copy from `leased` `buf_ro` into `sha256.msg` (which `stdlib/sha256.rul` declares `owned`).
2. Per `./xtask check-dag`, `rulite-store` must not depend on `rul` (only `rulite-rul` does).
3. `stdlib/sha256.rul` is still the right choice for standalone pure-Rul / `CAP_NONE` modules that do not have a Rust host.

## Unverified / Limits

- Only **Tier 0** (`execute_tier0_export_call`) was benchmarked; **native AOT RLFX** was not benchmarked in this harness.
- 64 KiB+ chunks were omitted on Tier 0 to keep runtime short (already `6.7 ms` at 4 KiB).
