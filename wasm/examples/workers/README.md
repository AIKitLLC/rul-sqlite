# Workers example

Minimal Cloudflare Worker answering rul-sqlite frame queries
(count/sum, filter, point lookup, group-by) from an in-memory table.

```sh
cd ../.. && ./build.sh          # produces pkg-{node,web,bundler}/ (Workers uses pkg-web/)
cd examples/workers
npx wrangler dev                # local workerd
#   GET /                 -> Q1 count+sum and Q2 filter aggregates
#   GET /point?id=42000   -> PK-index point lookup
#   GET /groupby          -> group-by over the category column
npx wrangler deploy             # only with a Cloudflare account (not
                                # done by this repo's automation)
```

Notes:
- The worker uses the `--target web` output with explicit
  `init(wasmModule)`. The `--target bundler` output bundles fine but
  **fails at runtime in workerd** ("__wbindgen_start is not a
  function" — the bundled wasm's shim imports cannot be resolved);
  see ../../README.md.
- The demo regenerates a 100k-row table per request so the example is
  self-contained; `buildMs` in each response shows that cost. A real
  deployment loads columns once from KV/R2/another fetch and caches
  the `Engine` in module scope.
- Verified **2026-12-27** on Apple M1 Max (macOS arm64, Node `v24.19.0`)
  against `main` @ `d1a1b47` with **`rul-sqlite-wasm 0.5.0`**,
  **`wasm-bindgen 0.2.130`** (`+simd128`), and **`wrangler 4.170.0`**:
  - Core web module (`pkg-web/rul_sqlite_wasm_bg.wasm`): **381,390 B raw /
    127,698 B gzip-9** (passes `wasm/check_size.py` 419,000 / 133,000 budget).
  - `wrangler deploy --dry-run` bundles cleanly: **393.24 KiB raw /
    131.27 KiB gzip** total upload (vs 408.92 KiB raw / 130.19 KiB gzip
    on 2026-12-09 with wrangler 4.172.1: raw `-15.68 KiB`, gzip `+1.08 KiB`).
  - `wrangler dev --local` (local workerd) served all routes with exact
    equality vs a Node JS reference running the same 100k LCG generator:
    - `GET /` → `rows: 100000`, `sumAmount: 500595222`,
      `filterGt9900: { count: 1069, sum: 10637528 }`, `buildMs: 4`
    - `GET /point?id=42000` → `amount: 2806`, `buildMs: 5`
    - `GET /point?id=999999` → `amount: null`, `buildMs: 4`
    - `GET /groupby` → 16 keys, `sum(counts): 100000`, `sum(sums): 500595222`
  - **Scope:** local workerd only. **NOT verified:** a live Cloudflare
    deployment — no Cloudflare account access is authorised for this
    repo's automation.
