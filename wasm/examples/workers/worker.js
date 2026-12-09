// Cloudflare Workers example for rul-sqlite-wasm.
//
// Build first (from ../../):  ./build.sh
//
// This example deliberately uses the `--target web` bindgen output with
// an explicit init() call passing the compiled wasm module — NOT the
// `--target bundler` output. Reason, found by actually running both
// under wrangler 4.172.1 / workerd (2026-12-09): the bundler glue does
// `import * as wasm from "..._bg.wasm"; wasm.__wbindgen_start()`, but
// in the bundled worker the wasm's own imports (from
// "./rul_sqlite_wasm_bg.js", the JS shim) cannot be resolved by
// workerd, instantiation never completes, and every request fails with
// "__wbindgen_start is not a function". With the web target, the JS
// glue instantiates the module itself via WebAssembly.instantiate
// with the shim as the imports object, which workerd supports.
// Verified locally: `wrangler dev` serves all three routes below.
//
// The demo generates a small deterministic table in the Worker (no fs,
// no storage bindings in this minimal example) and answers aggregate
// frames over fetch. A real deployment would load columns from an
// ArrayBuffer fetched from KV/R2/a URL instead of generating them.
import init, { Engine } from "../../pkg-web/rul_sqlite_wasm.js";
import wasmModule from "../../pkg-web/rul_sqlite_wasm_bg.wasm";

let ready = null;
function ensureInit() {
  if (!ready) ready = init(wasmModule);
  return ready;
}

const N = 100_000;

function buildEngine() {
  // Simple deterministic LCG — demo data only, NOT the benchmark dataset.
  let s = 0x12345678;
  const rnd = () => {
    s = (Math.imul(s, 1664525) + 1013904223) >>> 0;
    return s / 2 ** 32;
  };
  const id = new Float64Array(N);
  const category = new Float64Array(N);
  const amount = new Float64Array(N);
  for (let i = 0; i < N; i++) {
    id[i] = i;
    category[i] = Math.floor(rnd() * 16);
    amount[i] = 1 + Math.floor(rnd() * 10000);
  }
  const e = new Engine();
  e.create_table("events");
  e.add_column("events", id);
  e.add_column("events", category);
  e.add_column("events", amount);
  e.build_pk_index("events", 0);
  return e;
}

export default {
  async fetch(request) {
    await ensureInit();
    const url = new URL(request.url);
    const t0 = Date.now();
    const e = buildEngine();
    const buildMs = Date.now() - t0;

    if (url.pathname === "/point") {
      const key = Number(url.searchParams.get("id") ?? 42000);
      const v = e.point("events", key, 2);
      return Response.json({ id: key, amount: Number.isNaN(v) ? null : v, buildMs });
    }
    if (url.pathname === "/groupby") {
      const g = e.group_by("events", 1, 2);
      return Response.json({
        keys: Array.from(g.keys),
        counts: Array.from(g.counts),
        sums: Array.from(g.sums),
        buildMs,
      });
    }
    // default: Q1 + Q2 aggregates
    const [count, sum] = e.count_sum("events", 2);
    const [fcount, fsum] = e.filter_count_sum("events", 2, "gt", 9900, 2);
    return Response.json({ rows: count, sumAmount: sum, filterGt9900: { count: fcount, sum: fsum }, buildMs });
  },
};
