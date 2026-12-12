import assert from "node:assert/strict";
import {readdirSync, readFileSync} from "node:fs";
import {createRequire} from "node:module";
const load = createRequire(import.meta.url);
const {Engine} = load("./pkg-node/rul_sqlite_wasm.js");
const {corpus_eval} = load("./target/corpus/rul_sqlite_wasm.js");

const dir = new URL("../crates/rul-adapter/tests/corpus/", import.meta.url);
const files = readdirSync(dir).filter(f => f.endsWith(".rl")).sort();
assert.ok(files.length >= 12);
for (const file of files) {
  const source = readFileSync(new URL(file, dir), "utf8");
  const [, op, input, expected] = source.split("\n")[0].split(" ");
  const x = Float64Array.from(input === "-" ? [] : input.split(",").map(Number));
  if (expected.startsWith("RUL-")) {
    assert.throws(() => corpus_eval(source, x), err => err.message === expected, file);
    continue;
  }
  assert.ok(["sum","gt","eq"].includes(op));
  const oracle = x.reduce((s,v) => s + ((op === "sum" || (op === "gt" ? v > 1 : v === 1)) ? v : 0), 0);
  assert.equal(oracle, Number(expected), file);
  assert.equal(corpus_eval(source,x), oracle, file);
  const db = new Engine();
  db.create_table("t");
  db.add_column("t",x);
  for (let i=0; i<2; i++) {
    const value = op === "sum" ? db.sum("t",0) : db.filter_count_sum("t",0,op,1,0)[1];
    assert.equal(value,oracle,file);
  }
  if (file === "verify-once.rl") assert.equal(db.plan_builds("t"),1);
  db.free();
}
console.log("PASS", files.length, "Rul corpus cases in WASM");
