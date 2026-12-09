# Workers example

Minimal Cloudflare Worker answering rul-sqlite frame queries
(count/sum, filter, point lookup, group-by) from an in-memory table.

```sh
cd ../.. && ./build.sh          # produces pkg-bundler/
cd examples/workers
npx wrangler dev                # local workerd
#   GET /                 -> Q1 count+sum and Q2 filter aggregates
#   GET /point?id=731947  -> PK-index point lookup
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
- Verified 2026-12-09 with wrangler 4.172.1: `wrangler deploy
  --dry-run` bundles cleanly (408.92 KiB total upload) and
  `wrangler dev` (local workerd) served all three routes with correct
  results (`/` → rows 100000, sumAmount 500595222 for the demo data;
  `/point`, `/groupby` likewise). NOT verified: an actual deploy —
  no Cloudflare account access is authorised for this repo's
  automation.
