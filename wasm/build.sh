#!/usr/bin/env bash
# Build rul-sqlite-wasm for all consumption targets.
#
# Core tabular module (default features — keeps existing size budget untouched):
#   pkg-node/         wasm-bindgen --target nodejs   (smoke test, MCP hosts)
#   pkg-web/          wasm-bindgen --target web      (browser, Cloudflare Workers)
#   pkg-bundler/      wasm-bindgen --target bundler  (bundler toolchains)
#
# Vector-enabled module (--features vec — Engine + VectorIndex Sq8/Bq1):
#   pkg-vec-node/     wasm-bindgen --target nodejs
#   pkg-vec-web/      wasm-bindgen --target web
#   pkg-vec-bundler/  wasm-bindgen --target bundler
#
# Step 1 vendors rul: pristine rul-lang/rul @ 679fc624 (v1.3.3 + #132) compiles for
# wasm32-unknown-unknown as-is. Upstream rul-lang/rul #74 absorbed the
# old spike patch (../wasm-spike/rul-wasm.patch, kept as a historical
# artifact): engine.rs now ships its own monotonic_now() wasm clock
# shim, portable cfg fallbacks for Tier-0 OS/FFI code, and FFI-bridge
# stubs for non-unix/windows targets. No patch is applied any more.
# vendor/ is generated, never committed.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"

RUL_REV="679fc624e4b487a5e24461e8b01bf0b4336a0923"

# --- 1. vendor patched rul -------------------------------------------------
if [ ! -f vendor/rul-patched/src/engine.rs ]; then
  rm -rf vendor/rul-patched
  mkdir -p vendor
  if [ -d ../upstream-rul ]; then
    cp -r ../upstream-rul vendor/rul-patched
  else
    git clone --quiet https://github.com/rul-lang/rul vendor/rul-patched
    git -C vendor/rul-patched checkout --quiet "$RUL_REV"
  fi
  rm -rf vendor/rul-patched/.git
  echo "vendored rul @ $RUL_REV (unpatched; upstream #74)"
fi

WASM_BIN="target/wasm32-unknown-unknown/release/rul_sqlite_wasm.wasm"

# --- 2. compile & bindgen core tabular build (+simd128) --------------------
RUSTFLAGS="-C target-feature=+simd128" \
  cargo build --release --target wasm32-unknown-unknown

wasm-bindgen "$WASM_BIN" --out-dir pkg-node    --target nodejs  --remove-name-section
wasm-bindgen "$WASM_BIN" --out-dir pkg-web     --target web     --remove-name-section
wasm-bindgen "$WASM_BIN" --out-dir pkg-bundler --target bundler --remove-name-section

printf '{"type":"commonjs"}\n' > pkg-node/package.json
printf '{"type":"module"}\n'   > pkg-web/package.json
printf '{"type":"module"}\n'   > pkg-bundler/package.json

echo "--- sizes (core tabular bundler build) ---"
ls -l pkg-bundler/rul_sqlite_wasm_bg.wasm | awk '{print "raw:  " $5 " bytes"}'
gzip -c pkg-bundler/rul_sqlite_wasm_bg.wasm | wc -c | awk '{print "gzip: " $1 " bytes"}'

# --- 3. compile & bindgen vector build (--features vec, +simd128) ----------
RUSTFLAGS="-C target-feature=+simd128" \
  cargo build --release --features vec --target wasm32-unknown-unknown

wasm-bindgen "$WASM_BIN" --out-dir pkg-vec-node    --target nodejs  --remove-name-section
wasm-bindgen "$WASM_BIN" --out-dir pkg-vec-web     --target web     --remove-name-section
wasm-bindgen "$WASM_BIN" --out-dir pkg-vec-bundler --target bundler --remove-name-section

printf '{"type":"commonjs"}\n' > pkg-vec-node/package.json
printf '{"type":"module"}\n'   > pkg-vec-web/package.json
printf '{"type":"module"}\n'   > pkg-vec-bundler/package.json

echo "--- sizes (vec bundler build) ---"
ls -l pkg-vec-bundler/rul_sqlite_wasm_bg.wasm | awk '{print "raw:  " $5 " bytes"}'
gzip -c pkg-vec-bundler/rul_sqlite_wasm_bg.wasm | wc -c | awk '{print "gzip: " $1 " bytes"}'
echo "done: pkg-node/ pkg-web/ pkg-bundler/ pkg-vec-node/ pkg-vec-web/ pkg-vec-bundler/"
