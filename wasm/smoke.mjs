// Node smoke test for rul-sqlite-wasm (pkg-node build).
//
// Generates the SAME deterministic 1M-row dataset as the native harness
// (splitmix64, seed 0xA17_5EED_0000_0001; per row: id = row index (no RNG
// draw), category = next % 16, amount = 1 + next % 10000), loads it as
// columns, and checks every frame shape for EXACT equality against
// references computed independently in plain JS over the same arrays.
// The Q1 sum is additionally pinned to the native engine's result,
// 5005159729 (docs/parallel_and_wasm_2026-12-09.md).
//
// Run after ./build.sh:   node smoke.mjs
import { createRequire } from "node:module";
const { Engine } = createRequire(import.meta.url)("./pkg-node/rul_sqlite_wasm.js");

const N = 1_000_000;
const MASK = (1n << 64n) - 1n;
let state = 0xA175EED00000001n; // 0xA17_5EED_0000_0001
function nextU64() {
  state = (state + 0x9E3779B97F4A7C15n) & MASK;
  let z = state;
  z = ((z ^ (z >> 30n)) * 0xBF58476D1CE4E5B9n) & MASK;
  z = ((z ^ (z >> 27n)) * 0x94D049BB133111EBn) & MASK;
  return z ^ (z >> 31n);
}

const id = new Float64Array(N);
const category = new Float64Array(N);
const amount = new Float64Array(N);
for (let i = 0; i < N; i++) {
  id[i] = i;
  category[i] = Number(nextU64() % 16n);
  amount[i] = Number(1n + (nextU64() % 10000n));
}

// --- independent JS references -------------------------------------------
const refSum = amount.reduce((a, b) => a + b, 0);
let refFCnt = 0, refFSum = 0;
for (let i = 0; i < N; i++) if (amount[i] > 9900) { refFCnt++; refFSum += amount[i]; }
const LO = 500000, HI = 501000;
let refRSum = 0;
for (let i = LO; i < HI; i++) refRSum += amount[i];
const refGroups = new Map();
for (let i = 0; i < N; i++) {
  const g = refGroups.get(category[i]) ?? [0, 0];
  g[0]++; g[1] += amount[i];
  refGroups.set(category[i], g);
}

let failures = 0;
const timings = {};
function check(name, got, want) {
  const ok = got === want;
  if (!ok) failures++;
  console.log(`${ok ? "PASS" : "FAIL"} ${name}: got ${got}, want ${want}`);
}
function timed(label, fn) {
  const t = performance.now();
  const r = fn();
  timings[label.split(" ")[0]] = performance.now() - t;
  return r;
}

// --- engine ---------------------------------------------------------------
const e = new Engine();
e.create_table("events");
timed("load 3 x 1M columns", () => {
  e.add_column("events", id);
  e.add_column("events", category);
  e.add_column("events", amount);
});
check("row_count", e.row_count("events"), N);

const q1 = timed("Q1 sum (rul)", () => e.sum("events", 2));
check("Q1 sum == native 5005159729", q1, 5005159729);
check("Q1 sum == JS reference", q1, refSum);

const q2 = timed("Q2 filter amount>9900 count+sum (rul)", () =>
  e.filter_count_sum("events", 2, "gt", 9900, 2));
check("Q2 count", q2[0], refFCnt);
check("Q2 sum", q2[1], refFSum);

timed("build_pk_index(id)", () => e.build_pk_index("events", 0));
const q3 = timed("Q3 range [500000,501000) via index", () =>
  e.range_count_sum("events", LO, HI, 2));
check("Q3 count", q3[0], HI - LO);
check("Q3 sum", q3[1], refRSum);

const q4 = timed("Q4 point id=731947 via index", () => e.point("events", 731947, 2));
check("Q4 amount", q4, amount[731947]);
check("Q4 missing key is NaN", Number.isNaN(e.point("events", N + 5, 2)), true);

const q5 = timed("Q5 group_by category (glue single-pass)", () =>
  e.group_by("events", 1, 2));
check("Q5 group count", q5.keys.length, 16);
for (let g = 0; g < 16; g++) {
  const [c, s] = refGroups.get(g);
  if (q5.keys[g] !== g || q5.counts[g] !== c || q5.sums[g] !== s) {
    failures++;
    console.log(`FAIL Q5 group ${g}: got ${q5.counts[g]}/${q5.sums[g]}, want ${c}/${s}`);
  }
}
if (!failures) {
  console.log("PASS Q5 all 16 groups exact (keys + counts + sums)");
  const results = {
    rows: N, Q1: {count: N, sum: q1}, Q2: {count: q2[0], sum: q2[1]},
    Q3: {count: q3[0], sum: q3[1]}, Q4: {id: 731947, amount: q4},
    Q5: {groups: q5.keys.length, counts: [...q5.counts], sums: [...q5.sums]},
  };
  console.log(JSON.stringify({results, timings}));
}

console.log(failures === 0 ? "\nALL SMOKE CHECKS PASS" : `\n${failures} CHECK(S) FAILED`);
process.exitCode = failures === 0 ? 0 : 1;
