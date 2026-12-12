#!/usr/bin/env bash
# Run after build.sh has prepared the pinned vendor tree.
set -euo pipefail
cd "$(dirname "$0")"
RUSTFLAGS="-C target-feature=+simd128" cargo build --locked --release --features corpus --target wasm32-unknown-unknown
wasm-bindgen target/wasm32-unknown-unknown/release/rul_sqlite_wasm.wasm --out-dir target/corpus --target nodejs
node corpus.test.mjs
