# wasm-spike — can the rul-sqlite engine core run as WASM?

Spike for `docs/parallel_and_wasm_2026-12-09.md`. Engine-only surface
(rul Tier-2 execute + SoA glue group-by) behind a tiny C ABI, driven by
`run.mjs` under Node. No rusqlite, no std::fs, no Instant in our code —
timing is done by the host.

## Reproduce

```sh
# 1. Pristine rul fails (the finding):
cargo build --release --target wasm32-unknown-unknown   # 15 errors, engine.rs Tier-0 code

# 2. Patched rul builds and runs:
cp -r ../upstream-rul rul-patched
cd rul-patched && patch -p1 < ../rul-wasm.patch && cd ..
#    then set the rul dependency in Cargo.toml to path = "rul-patched"
cargo build --release --target wasm32-unknown-unknown
node run.mjs target/wasm32-unknown-unknown/release/rul_wasm_spike.wasm 1000000

# 3. SIMD128 variant:
CARGO_TARGET_DIR=target-simd RUSTFLAGS="-C target-feature=+simd128" \
  cargo build --release --target wasm32-unknown-unknown
```

`rul-patched/`, `target/`, `target-simd/` are gitignored — the patch file
is the committed artifact.
