#!/usr/bin/env bash
# Build rul-sqlite-wasm for all three consumption targets.
#
#   pkg-node/     wasm-bindgen --target nodejs   (smoke test, MCP hosts)
#   pkg-web/      wasm-bindgen --target web      (browser example)
#   pkg-bundler/  wasm-bindgen --target bundler  (Cloudflare Workers example)
#
# Step 1 vendors rul: pristine AIKitLLC/rul @ 1044517 compiles for
# wasm32-unknown-unknown as-is. Upstream rul-lang/rul #74 absorbed the
# old spike patch (../wasm-spike/rul-wasm.patch, kept as a historical
# artifact): engine.rs now ships its own monotonic_now() wasm clock
# shim, portable cfg fallbacks for Tier-0 OS/FFI code, and FFI-bridge
# stubs for non-unix/windows targets. No patch is applied any more.
# vendor/ is generated, never committed.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"

RUL_REV="bd5af9906d32abcb6c21cfef3bcbdf03f9902278"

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
  echo "vendored rul @ $RUL_REV (unpatched; upstream #74)"
fi

# --- 2. compile (+simd128: the kernel has no intrinsics; LLVM
#        auto-vectorises its 8 scalar accumulators — measured ~10% on Q1)
RUSTFLAGS="-C target-feature=+simd128" \
  cargo build --release --target wasm32-unknown-unknown

WASM_BIN="target/wasm32-unknown-unknown/release/rul_sqlite_wasm.wasm"

# --- 3. bindgen for the three targets --------------------------------------
wasm-bindgen "$WASM_BIN" --out-dir pkg-node    --target nodejs  --remove-name-section
wasm-bindgen "$WASM_BIN" --out-dir pkg-web     --target web     --remove-name-section
wasm-bindgen "$WASM_BIN" --out-dir pkg-bundler --target bundler --remove-name-section

echo "--- sizes (bundler build) ---"
ls -l pkg-bundler/rul_sqlite_wasm_bg.wasm | awk '{print "raw:  " $5 " bytes"}'
gzip -c pkg-bundler/rul_sqlite_wasm_bg.wasm | wc -c | awk '{print "gzip: " $1 " bytes"}'
echo "done: pkg-node/ pkg-web/ pkg-bundler/"
