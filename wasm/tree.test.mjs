import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {createRequire} from "node:module";
const {Engine} = createRequire(import.meta.url)("./pkg-node/rul_sqlite_wasm.js");
const n = 4194307;
const pattern = [1e12,-0.1,-1e12,0.2,0.3,-0.7,0.4];
const db = new Engine();
db.create_table("t");
db.add_column("t", Float64Array.from({length:n}, (_,i) => pattern[i%7]));
db.add_column("t", Float64Array.from({length:n}, (_,i) => i%16));
const sum = db.sum("t",0);
const values = [sum, sum/n, db.filter_count_sum("t",0,"gt",0,0)[1], ...db.group_by("t",1,0).sums];
const bits = values.map(x => new DataView(Float64Array.of(x).buffer)
    .getBigUint64(0,true).toString(16).padStart(16,"0"));
assert.deepEqual(bits,readFileSync(0,"utf8").trim().split("\n"));
db.free();
console.log("PASS 19 floating results, native 1/8/16 workers and WASM");
