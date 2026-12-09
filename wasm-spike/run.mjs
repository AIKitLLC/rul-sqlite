// Node host for the rul-sqlite WASM spike: instantiate, verify exact
// results against the known native references, and time Q1/Q5.
// Usage: node run.mjs <path-to-wasm> [rows]
import { readFileSync } from "node:fs";

const path = process.argv[2];
const n = Number(process.argv[3] ?? 1_000_000);
const bytes = readFileSync(path);
const mod = await WebAssembly.compile(bytes);
console.log("imports:", JSON.stringify(WebAssembly.Module.imports(mod).map(i => `${i.module}.${i.name}`)));
console.log("exports:", JSON.stringify(WebAssembly.Module.exports(mod).map(e => e.name)));
const { instance } = await WebAssembly.instantiate(bytes, {});
const ex = instance.exports;

const t0 = performance.now();
const got = ex.spike_init(n);
console.log(`init(${n}) -> ${got} in ${(performance.now() - t0).toFixed(1)} ms`);

const sum = ex.spike_q1_sum();
console.log(`Q1 sum = ${sum} (expected for 1M rows: 5005159729)`);
const c_rul = ex.spike_q5_rul();
const c_glue = ex.spike_q5_glue();
console.log(`Q5 checksum rul = ${c_rul}, glue = ${c_glue}, equal = ${c_rul === c_glue}`);
console.log(`mc marker = ${ex.spike_mc_policy_marker()}`);

function median(fn, reps) {
  for (let i = 0; i < 3; i++) fn();
  const ts = [];
  for (let i = 0; i < reps; i++) {
    const t = performance.now();
    fn();
    ts.push(performance.now() - t);
  }
  ts.sort((a, b) => a - b);
  return ts[Math.floor(ts.length / 2)];
}

console.log(`Q1 sum median: ${median(() => ex.spike_q1_sum(), 31).toFixed(3)} ms`);
console.log(`Q5 glue median: ${median(() => ex.spike_q5_glue(), 15).toFixed(3)} ms`);
console.log(`Q5 rul (32 prog) median: ${median(() => ex.spike_q5_rul(), 7).toFixed(3)} ms`);
