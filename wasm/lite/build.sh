#!/usr/bin/env bash
# Build the standalone zero-dependency rul-sqlite-wasm-lite edge module.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"

TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

cargo build --release --target wasm32-unknown-unknown --manifest-path Cargo.toml \
  --target-dir "$TARGET_DIR"

cp "$TARGET_DIR/wasm32-unknown-unknown/release/rul_sqlite_wasm_lite.wasm" \
  "$PWD/rul_sqlite_lite.wasm"

echo "--- sizes (rul-sqlite-wasm-lite) ---"
ls -l "$PWD/rul_sqlite_lite.wasm" | awk '{print "raw:  " $5 " bytes"}'
gzip -9 -n -c "$PWD/rul_sqlite_lite.wasm" | wc -c | awk '{print "gzip: " $1 " bytes"}'
