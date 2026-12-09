#!/usr/bin/env bash
# Build rul-sqlite-wasm for all three consumption targets.
#
#   pkg-node/     wasm-bindgen --target nodejs   (smoke test, MCP hosts)
#   pkg-web/      wasm-bindgen --target web      (browser example)
#   pkg-bundler/  wasm-bindgen --target bundler  (Cloudflare Workers example)
#
# Step 1 vendors a patched rul: pristine AIKitLLC/rul @ ca578a4 does NOT
# compile for wasm32-unknown-unknown (15 errors, all Tier-0 OS code in
# engine.rs — see ../docs/parallel_and_wasm_2026-12-09.md). The patch
# (../wasm-spike/rul-wasm.patch, ~82 lines, engine.rs only) adds cfg
# fallbacks for non-unix/windows targets and a wasm clock shim for the
# telemetry Instant::now() calls. vendor/ is generated, never committed.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"

RUL_REV="ca578a4deca5d844305157a21fc932b7d67da54b"
PATCH_FILE="../wasm-spike/rul-wasm.patch"

# --- 1. vendor patched rul -------------------------------------------------
if [ ! -f vendor/rul-patched/src/engine.rs ]; then
  rm -rf vendor/rul-patched
  mkdir -p vendor
  if [ -d ../upstream-rul ]; then
    cp -r ../upstream-rul vendor/rul-patched
  else
    git clone --quiet https://github.com/AIKitLLC/rul vendor/rul-patched
    git -C vendor/rul-patched checkout --quiet "$RUL_REV"
  fi
  rm -rf vendor/rul-patched/.git
  patch -d vendor/rul-patched -p1 < "$PATCH_FILE"
  echo "vendored patched rul @ $RUL_REV"
fi

# --- 2. compile (+simd128: the kernel has no intrinsics; LLVM
#        auto-vectorises its 8 scalar accumulators — measured ~10% on Q1)
RUSTFLAGS="-C target-feature=+simd128" \
  cargo build --release --target wasm32-unknown-unknown

WASM_BIN="target/wasm32-unknown-unknown/release/rul_sqlite_wasm.wasm"

# --- 3. bindgen for the three targets --------------------------------------
wasm-bindgen "$WASM_BIN" --out-dir pkg-node    --target nodejs
wasm-bindgen "$WASM_BIN" --out-dir pkg-web     --target web
wasm-bindgen "$WASM_BIN" --out-dir pkg-bundler --target bundler

echo "--- sizes (bundler build) ---"
ls -l pkg-bundler/rul_sqlite_wasm_bg.wasm | awk '{print "raw:  " $5 " bytes"}'
gzip -c pkg-bundler/rul_sqlite_wasm_bg.wasm | wc -c | awk '{print "gzip: " $1 " bytes"}'
echo "done: pkg-node/ pkg-web/ pkg-bundler/"
