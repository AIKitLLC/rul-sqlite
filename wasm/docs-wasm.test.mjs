// Behavioural guard for the committed Pages module in docs/wasm (#266).
//
// docs/wasm is what GitHub Pages actually serves. It went stale once:
// the 2026-12-12 build kept rejecting ge/le/ne long after PR #262 merged
// them, because nothing compared the committed module against current
// source behaviour. A byte compare against a fresh build is NOT used:
// wasm binaries are not byte-reproducible across toolchains, so this test
// pins behaviour instead — the full predicate surface of
// filter_count_sum plus the exact-equality spot values from #266.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const here = dirname(fileURLToPath(import.meta.url));
const docsWasm = join(here, "..", "docs", "wasm");
const { default: init, Engine } = await import(
  join(docsWasm, "rul_sqlite_wasm.js")
);
await init({
  module_or_path: readFileSync(join(docsWasm, "rul_sqlite_wasm_bg.wasm")),
});

const e = new Engine();
e.create_table("t");
e.add_column("t", Float64Array.of(1, 2, 3, 4));
e.add_column("t", Float64Array.of(10, 20, 30, 40));

// filter_count_sum(table, filter_col, pred, thr, value_col) -> [count, sum]
const cases = [
  ["gt", [2, 70]],
  ["lt", [1, 10]],
  ["eq", [1, 20]],
  ["ge", [3, 90]], // #266 acceptance value
  ["le", [2, 30]],
  ["ne", [3, 80]],
];
for (const [pred, expected] of cases) {
  const got = Array.from(e.filter_count_sum("t", 0, pred, 2, 1));
  if (got[0] !== expected[0] || got[1] !== expected[1]) {
    throw new Error(
      `docs/wasm stale or wrong: filter_count_sum '${pred}' -> [${got}], expected [${expected}] — rebuild with bash wasm/build.sh and copy wasm/pkg-web/rul_sqlite_wasm* into docs/wasm/`,
    );
  }
}
console.log("PASS docs/wasm module serves the current predicate surface (#266)");
