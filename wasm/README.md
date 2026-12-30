# rul-sqlite-wasm — the engine as WebAssembly

Production WASM build of the rul-sqlite engine core (rul Tier-2 fused
columnar engine + v2 PK index + v3 single-pass group-by glue), exposed
through a wasm-bindgen **frame API**. Built for two runtimes:

- **Cloudflare Workers / workerd** — agents reach a table through a
  fetch endpoint (see `examples/workers/`).
- **Web (browser)** — in-page analytics over columns the page already
  has (see `examples/web/`).
- Plus a **Node** build (`pkg-node/`) used by the smoke test and suited
  to MCP hosts / agent sidecars running Node.

Same rules as the native product: frames are the only execution path;
results on the benchmark dataset are exact-equal to the native engine.

## Build

Prereqs: Rust with the `wasm32-unknown-unknown` target, the
`wasm-bindgen` CLI **0.2.130** (must match the crate pin in
`Cargo.toml`), Node for the smoke test.

```sh
cd wasm/
./build.sh        # vendors rul, compiles +simd128, emits
                  # pkg-{node,web,bundler}/ (core tabular) and
                  # pkg-vec-{node,web,bundler}/ (--features vec)
node smoke.mjs    # exact-equality smoke test on the 1M-row dataset
node vec.test.mjs # exact-equality + recall test for Sq8/Bq1 vector search
```

`build.sh` step 1 reproduces the rul dependency from a pristine
checkout: it copies `../upstream-rul` (or clones
`https://github.com/rul-lang/rul` at the pinned rev
`679fc624e4b487a5e24461e8b01bf0b4336a0923`) into `vendor/rul-patched/`
(gitignored; directory name kept from the patched era). No patch is
applied: upstream rul-lang/rul #74 absorbed the old spike patch
(`../wasm-spike/rul-wasm.patch`, kept as a historical artifact) —
`engine.rs` now ships its own `monotonic_now()` wasm clock shim
(`Instant::now()` panics on wasm32-unknown-unknown) plus the Tier-0
OS/FFI cfg fallbacks. `vendor/` is generated, never committed.

Build flags: `RUSTFLAGS="-C target-feature=+simd128"`. The rul kernel
contains no SIMD intrinsics — it is scalar Rust with 8 accumulators
that LLVM auto-vectorises; simd128 bought ~10% on Q1 in the spike for
free (docs/parallel_and_wasm_2026-12-09.md).

## Browser module size budget

CI measures the packaged web binary and the copy shipped on Pages independently.
The budget covers the WASM binary only. JavaScript bindings and the Workers
bundle are separate artifacts.

| Artifact | Raw bytes | gzip level 9 bytes |
|---|---:|---:|
| Web module at [430d002](https://github.com/AIKitLLC/rul-sqlite/commit/430d002) | 406,677 | 128,812 |
| Maximum (inclusive) | 419,000 | 133,000 |

The reference is a release build with Rust 1.100.1, SIMD128 and wasm-bindgen
0.2.130 on Apple M1. The ceilings allow about 3% for build and compression
variation. The check runs offline after toolchain setup and packaging.
Reproduce from the repository root with Python 3.9+ using a zero gzip timestamp.

```sh
bash wasm/build.sh
python3 wasm/test_size.py
python3 wasm/check_size.py wasm/pkg-web/rul_sqlite_wasm_bg.wasm
python3 wasm/check_size.py docs/wasm/rul_sqlite_wasm_bg.wasm
python3 wasm/check_vec_size.py wasm/pkg-vec-web/rul_sqlite_wasm_bg.wasm
```

## Vector module (`--features vec`, separate size budget)

Enabling the opt-in `vec` Cargo feature emits `pkg-vec-{node,web,bundler}/`
containing both `Engine` (tabular) and `VectorIndex` (`Sq8`, 4-bit asymmetric
`Bq1`, `filter_rows` pre-filtering, and exact `f64` rerank). The core tabular
binary (`pkg-web/`) and its budget above are completely unaffected.

| Artifact | Raw bytes | gzip level 9 bytes |
|---|---:|---:|
| Vector web module (`pkg-vec-web/rul_sqlite_wasm_bg.wasm`) | 415,930 | 141,784 |
| Maximum (inclusive, `wasm/check_vec_size.py`) | 430,000 | 148,000 |

`VectorIndex` methods (zero `unsafe`, zero external deps, single-threaded):
`new(dim, "l2"|"cosine")`, `add_vectors(Float32Array)`, `build_sq8()`,
`build_bq1()`, `search_exact(query, k, filter_rows?)`,
`search_sq8(query, k, rerank_k, filter_rows?)`,
`search_bq1(query, k, rerank_k, filter_rows?)`,
`search(query, k, "exact"|"sq8"|"bq1", rerank_k, filter_rows?)`,
`len()`, `is_empty()`, `dim()`, `metric()`, `sq8_bytes()`, `bq1_bytes()`.
All search methods return `{ rows: Uint32Array, distances: Float64Array }` with
bit-exact `f64` rerank distances and `(distance, row)` ascending tie-break.

## npm package metadata (`wasm/package.json`)

`wasm/package.json` defines conditional `exports` (`workerd`, `browser`, `node`,
`default`) and TypeScript declarations (`types/index.d.ts`, `types/vec.d.ts`) for
**`@aikitllc/rul-sqlite-wasm@0.5.0`** (published on npm):

```sh
npm install @aikitllc/rul-sqlite-wasm
```

```js
// Node (tabular core or vector-enabled)
import { Engine } from "@aikitllc/rul-sqlite-wasm";
import { VectorIndex } from "@aikitllc/rul-sqlite-wasm/vec";

// Browser / Cloudflare Workers & Durable Objects (--target web glue)
import init, { VectorIndex } from "@aikitllc/rul-sqlite-wasm/vec";
import wasmModule from "@aikitllc/rul-sqlite-wasm/vec/wasm";
await init(wasmModule); // or await init() in browsers served over HTTP
```

`build.sh` writes `{"type":"commonjs"}` into `pkg*-node/` and
`{"type":"module"}` into `pkg*-{web,bundler}/` so both ESM `import` and CJS
`require` resolve cleanly across Node, Deno, and Bun.

## Lite edge profile (`wasm/lite/`, #419)

Alongside the full `Engine` + `VectorIndex` modules above (`381,372 B` raw /
`128,219 B` gzip-9 measured on 2026-12-24 for `pkg-web/` and `426,723 B` raw
for `pkg-vec-web/`), `wasm/lite/` ships a standalone zero-dependency, `no_std`
C-ABI WebAssembly module (no `wasm-bindgen`, no `vendor/rul-patched`):

- **Exports (12):** 64 KiB aligned scratch buffer, NaN-safe zone-map
  `interval_may_match`, Parquet-compatible 256-bit `SplitBlockBloom`
  (`SBBF_SALT`, matching `#418`), exact `filter_agg_f64` (`count`/`sum`/`min`/`max`),
  and Castagnoli `CRC32C` (`0x82F6_3B78`).
- **Measured size (2026-12-24, `rustc 1.100.1`):** **`2,801 B` raw / `2,188 B` gzip-9**
  (CI ratchet: `8,192 B` raw / `4,096 B` gzip-9 via `wasm/check_lite_size.py`).
  *Scope note:* narrower than both full `rul-sqlite-wasm` and `AlienDW-Lite`
  (`42.1 KiB` raw / `16.2 KiB` gz) because it exposes core edge primitives only,
  without a SQL parser or query planner.

```sh
bash wasm/lite/build.sh
python3 wasm/check_lite_size.py wasm/lite/rul_sqlite_lite.wasm
node wasm/lite/smoke.mjs
```

## API surface (wasm-bindgen, class `Engine`)

| method | frame shape | engine path |
|---|---|---|
| `create_table(name)` | — | new empty snapshot |
| `add_column(table, Float64Array)` | — | appends a column (copied); invalidates index |
| `build_pk_index(table, key_col)` | — | v2 sorted-SoA index over all columns |
| `row_count(table)` / `column_count(table)` | — | metadata |
| `count(table)` | COUNT(*) | metadata |
| `sum(table, value_col)` | Q1 SUM | rul Tier-2 program |
| `count_sum(table, value_col)` | Q1 COUNT+SUM | rul program + count |
| `filter_count_sum(table, filter_col, "gt"\|"lt"\|"eq"\|"ge"\|"le"\|"ne", thr, value_col)` | Q2 filter agg | 2 rul programs; `"ne"` is exact `v != thr` (SQL semantics): NaN rows are selected and a NaN `thr` selects every row (#267) |
| `range_count_sum(table, lo, hi, value_col)` | Q3 range agg, `lo <= key < hi` | PK index bounds + rul slice sum, else scan programs |
| `point(table, key, value_col)` | Q4 point lookup | PK index binary search (NaN if absent), else unique-key scan |
| `group_by(table, group_col, value_col)` | Q5 GROUP BY | v3 single-pass glue; returns `{keys, counts, sums}` Float64Arrays; fractional keys are supported, both zeros compare equal and NaN keys return an error |

Programs are built and verified per call in this version — the
pre-verified plan cache is roadmap item F8. Cold first-call Q1 in Node
measured 16.5 ms end-to-end (build + verify + execute); warm medians
(Node, this VM, 1M rows): Q1 0.814 ms, Q2 3.015 ms, Q3 index range
0.009 ms, Q5 group-by 3.338 ms. The spike's prebuilt-program C-ABI path
measured Q1 at 0.481–0.490 ms, which is roughly the headroom F8
recovers.

## Runtime limits per target

**Cloudflare Workers (workerd)**
- 128 MB memory per isolate; CPU time per request is limited
  (plan-dependent) — a 1M-row full scan (~1 ms) is fine, a 100M-row
  scan is not a Workers workload.
- No filesystem, no threads, no SharedArrayBuffer: this build is
  in-memory and single-threaded by design. Columns must arrive over
  fetch/KV/R2 as ArrayBuffers and be handed in as `Float64Array`s.
- **Use the `--target web` output with explicit `init(wasmModule)`**,
  as `examples/workers/` does. The `--target bundler` output bundles
  under wrangler 4.172.1 but fails at runtime in workerd
  ("__wbindgen_start is not a function") because the wasm's shim
  imports cannot be resolved in the bundled layout. `pkg-bundler/` is
  still produced for toolchains that handle it.
- Verified 2026-12-27 (Apple M1 Max, `rul-sqlite-wasm 0.5.0`,
  `wasm-bindgen 0.2.130`, `wrangler 4.170.0`, `main` @ `d1a1b47`):
  `wrangler deploy --dry-run` bundles cleanly (393.24 KiB raw /
  131.27 KiB gzip), and `wrangler dev --local` (local workerd) served
  all example routes with exact equality vs a JS reference; see
  `examples/workers/README.md`. **Not verified: a real deploy** — no
  Cloudflare account access is authorised for this repo's automation.

**Browser (web target)**
- Runs on the main thread or in a Web Worker; no threads/SAB are used,
  so no COOP/COEP headers are required for this build.
- The page must be served over HTTP (file:// blocks module wasm);
  `examples/web/` expects the repo root as the server root.
- Memory is the tab's: 3 columns × 1M rows = 24 MB — comfortable;
  100M rows is not a browser workload either.

**Node (nodejs target)**
- For MCP hosts and agent sidecars: `import { Engine } from
  "./pkg-node/rul_sqlite_wasm.js"` — synchronous, no init call.
- Verified by `smoke.mjs` (all checks exact vs JS references and the
  native Q1 sum 5005159729).

## How an agent / MCP host calls it

The frame API *is* the agent interface — there is no SQL to generate
or parse. An MCP tool maps 1:1 onto a frame, e.g. a tool
`aggregate { table, op: "filter_count_sum", filter_col, pred, thr,
value_col }` dispatches straight to `engine.filter_count_sum(...)`.
Two hosting shapes:

1. **In-process (Node MCP server / agent sidecar):** load `pkg-node/`,
   keep one `Engine` per session, load columns once from
   Float64Arrays, answer frames in-process (~10 µs–3 ms at 1M rows).
2. **Remote (Workers):** the Worker holds the table (loaded from
   KV/R2 at init or per request), the MCP server calls the fetch
   endpoint per frame and returns the JSON result as the tool result —
   this is the shape AI Kit Studio's per-app dynamic MCP (#7950) would
   use, with the app's collection schema generating the tool list.

## Layout

```
wasm/
  Cargo.toml / Cargo.lock   crate: rul-sqlite-wasm (cdylib), own workspace
  build.sh                  vendor patch + build + bindgen x3
  src/lib.rs                the frame API + trimmed program builders
  smoke.mjs                 Node exact-equality smoke test (1M rows)
  examples/workers/         wrangler.toml + worker.js (web target + init)
  examples/web/             index.html browser demo (Q1 + Q5, timed)
  vendor/ pkg-*/ target/    generated — gitignored
```

### Plan reuse and correctness

Each table keeps up to 16 successful Rul programs in FIFO order. Programs
capture layout and literals, never column contents. Adding a column clears
the entries and replacing the table resets its cumulative `plan_builds(name)`
counter. Execution still verifies each program. Indexed point lookups use
binary search directly. NaN keys are rejected when building an index.
After building, run `node wasm/cache.test.mjs` and `node wasm/smoke.mjs`
from the repository root. Both execute WebAssembly under Node.

### Deno and Bun smoke

From the repository root with Node, Deno, Bun and Python 3 on PATH, run
`python3 wasm/runtime_smoke.py` after `bash wasm/build.sh`. Each fresh process
loads the same CommonJS package through `createRequire`. The wrapper gives
Deno read access to `wasm/` for module resolution and the binary. It checks
all cache tests and compares all five outputs with the generated reference
before reporting [the three-runtime measurements](../docs/issue_checks.md).
