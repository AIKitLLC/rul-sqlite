// Booking-app collection analytics: BASELINE (agent pages JSON docs) vs
// INTEGRATED (materialise docs -> columns -> rul-sqlite WASM frame calls).
//
// Simulates the LP-17 doc store as a JSONL file of 100,000 booking docs
// (deterministic splitmix64 generator, same family as the native harness).
//
// Baseline path (what an agent does TODAY via a Dynamic App's doc tools):
// for EACH question it pages through the whole collection
// (PAGE=100 docs per call), parses every JSON doc, and aggregates in JS.
// Measured: calls, bytes transferred (the JSON payload the agent must
// read), wall time. Token proxy = bytes/4 (labelled ESTIMATE).
//
// Integrated path (the #7950 aggregate-tool shape): a materialiser
// (single writer per collection table) projects the docs ONCE into
// columns — numbers -> f64, strings -> dictionary codes, timestamps ->
// f64 epoch — plus generated columns (created_month, service*12+month
// composite key, amount_completed). Questions are then frame calls on
// the pkg-node WASM build of rul-sqlite (the production shape for
// Workers/browser hosting). Measured: materialisation time (one-time,
// reported separately), per-question latency (median of 20), bytes
// returned to the agent (the aggregates only), exact-equality of all
// three answers vs the baseline.
//
// Run:  node bench.mjs   (writes data/bookings.jsonl + results.json)
// All money is integer cents, so every f64 sum is exact.

import { Engine } from "../../wasm/pkg-node/rul_sqlite_wasm.js";
import { writeFileSync, readFileSync, statSync, mkdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const HERE = dirname(fileURLToPath(import.meta.url));
const N = 100_000;
const PAGE = 100;
const DATA = join(HERE, "data", "bookings.jsonl");

// ---------- deterministic generator (splitmix64, BigInt) -----------------
const MASK = (1n << 64n) - 1n;
let state = 0xB0011E55EED0001n & MASK;
function nextU64() {
  state = (state + 0x9E3779B97F4A7C15n) & MASK;
  let z = state;
  z = ((z ^ (z >> 30n)) * 0xBF58476D1CE4E5B9n) & MASK;
  z = ((z ^ (z >> 27n)) * 0x94D049BB133111EBn) & MASK;
  return z ^ (z >> 31n);
}
const next = (m) => Number(nextU64() % BigInt(m));

const SERVICES = ["haircut", "coloring", "spa", "nails", "massage", "facial", "barber", "perm"];
const STATUSES = ["completed", "completed", "completed", "completed", "completed", "completed", "completed", "cancelled", "cancelled", "pending", "no_show"]; // ~64% completed via draw
const EPOCH_2026 = 1767225600; // 2026-01-01T00:00:00Z
const YEAR_SEC = 365 * 86400;

function genDocs() {
  const lines = new Array(N);
  for (let i = 0; i < N; i++) {
    const doc = {
      id: i + 1,
      service: SERVICES[next(SERVICES.length)],
      status: STATUSES[next(STATUSES.length)],
      amount_cents: 500 + next(20000),
      duration_min: 15 + next(105),
      created_at: EPOCH_2026 + next(YEAR_SEC),
    };
    lines[i] = JSON.stringify(doc);
  }
  return lines;
}

// ---------- helpers -------------------------------------------------------
const median = (xs) => { const s = [...xs].sort((a, b) => a - b); return s[s.length >> 1]; };
function timeRuns(fn, runs) {
  const ts = [];
  let out;
  for (let i = 0; i < runs; i++) { const t = performance.now(); out = fn(); ts.push(performance.now() - t); }
  return { ms: median(ts), out };
}
const monthOf = (epoch) => new Date(epoch * 1000).getUTCMonth();

// ---------- questions -----------------------------------------------------
// Q1 revenue (completed only) by service by month -> Map "svc|month" -> cents
// Q2 bookings by status -> Map status -> count
// Q3 avg amount_cents for status=completed -> {count, sum, avg}

// ---------- BASELINE: paged JSON reads, one full pass per question --------
function baseline(lines) {
  const fileBytes = Buffer.byteLength(lines.join("\n") + "\n");
  const pages = Math.ceil(N / PAGE);
  function pagedPass(aggregate) {
    let calls = 0;
    for (let p = 0; p < pages; p++) {
      calls++; // one doc-tool call per page
      const slice = lines.slice(p * PAGE, (p + 1) * PAGE);
      for (const line of slice) aggregate(JSON.parse(line));
    }
    return calls;
  }
  const runs = 3;
  const per = {};
  per.q1 = timeRuns(() => {
    const m = new Map();
    pagedPass((d) => { if (d.status === "completed") { const k = d.service + "|" + monthOf(d.created_at); m.set(k, (m.get(k) ?? 0) + d.amount_cents); } });
    return m;
  }, runs);
  per.q2 = timeRuns(() => {
    const m = new Map();
    pagedPass((d) => m.set(d.status, (m.get(d.status) ?? 0) + 1));
    return m;
  }, runs);
  per.q3 = timeRuns(() => {
    let c = 0, s = 0;
    pagedPass((d) => { if (d.status === "completed") { c++; s += d.amount_cents; } });
    return { count: c, sum: s, avg: s / c };
  }, runs);
  return { per, callsPerQuestion: pages, bytesPerQuestion: fileBytes };
}

// ---------- INTEGRATED: materialise once, then frame calls ----------------
function integrated(lines) {
  // Materialiser: single pass over the docs, projecting to columns.
  const t0 = performance.now();
  // Dictionaries are seeded in canonical order so code == index into
  // SERVICES / STATUS_LIST (decoders below rely on that identity).
  const STATUS_LIST = ["completed", "cancelled", "pending", "no_show"];
  const svcDict = new Map(SERVICES.map((s, i) => [s, i]));
  const stDict = new Map(STATUS_LIST.map((s, i) => [s, i]));
  const cols = {
    id: new Float64Array(N), service: new Float64Array(N), status: new Float64Array(N),
    amount: new Float64Array(N), duration: new Float64Array(N), created: new Float64Array(N),
    month: new Float64Array(N), svcMonth: new Float64Array(N), amountCompleted: new Float64Array(N),
  };
  const code = (dict, v) => { if (!dict.has(v)) dict.set(v, dict.size); return dict.get(v); };
  for (let i = 0; i < N; i++) {
    const d = JSON.parse(lines[i]);
    const svc = code(svcDict, d.service), st = code(stDict, d.status);
    const mo = monthOf(d.created_at);
    cols.id[i] = d.id; cols.service[i] = svc; cols.status[i] = st;
    cols.amount[i] = d.amount_cents; cols.duration[i] = d.duration_min; cols.created[i] = d.created_at;
    cols.month[i] = mo; cols.svcMonth[i] = svc * 12 + mo;
    cols.amountCompleted[i] = d.status === "completed" ? d.amount_cents : 0;
  }
  const completedCode = stDict.get("completed");
  const e = new Engine();
  e.create_table("bookings");
  for (const k of ["id", "service", "status", "amount", "duration", "created", "month", "svcMonth", "amountCompleted"])
    e.add_column("bookings", cols[k]);
  e.build_pk_index("bookings", 0);
  const materialiseMs = performance.now() - t0;
  // column layout: 0 id, 1 service, 2 status, 3 amount, 4 duration,
  //                5 created, 6 month, 7 svcMonth, 8 amountCompleted

  const q1 = timeRuns(() => {
    const g = e.group_by("bookings", 7, 8); // GROUP BY svcMonth, SUM(amountCompleted)
    const m = new Map();
    for (let i = 0; i < g.keys.length; i++) {
      if (g.sums[i] === 0) continue;
      const svc = Math.floor(g.keys[i] / 12), mo = g.keys[i] % 12;
      m.set(SERVICES[svc] + "|" + mo, g.sums[i]);
    }
    return m;
  }, 20);
  const q2 = timeRuns(() => {
    const g = e.group_by("bookings", 2, 3); // GROUP BY status (counts are what we need)
    const m = new Map();
    const inv = STATUS_LIST; // code == index (seeded above)
    for (let i = 0; i < g.keys.length; i++) m.set(inv[g.keys[i]], g.counts[i]);
    return m;
  }, 20);
  const q3 = timeRuns(() => {
    const [c, s] = e.filter_count_sum("bookings", 2, "eq", completedCode, 3);
    return { count: c, sum: s, avg: s / c };
  }, 20);
  return { materialiseMs, per: { q1, q2, q3 } };
}

// ---------- run ------------------------------------------------------------
mkdirSync(join(HERE, "data"), { recursive: true });
const genT = performance.now();
const lines = genDocs();
writeFileSync(DATA, lines.join("\n") + "\n");
const genMs = performance.now() - genT;
const fileBytes = statSync(DATA).size;
const readLines = readFileSync(DATA, "utf8").trimEnd().split("\n");

const base = baseline(readLines);
const intg = integrated(readLines);

// ---------- exact-equality gate -------------------------------------------
const mapEq = (a, b) => a.size === b.size && [...a].every(([k, v]) => b.get(k) === v);
const checks = {
  q1_exact: mapEq(base.per.q1.out, intg.per.q1.out),
  q2_exact: mapEq(base.per.q2.out, intg.per.q2.out),
  q3_exact: base.per.q3.out.count === intg.per.q3.out.count && base.per.q3.out.sum === intg.per.q3.out.sum && base.per.q3.out.avg === intg.per.q3.out.avg,
};
const allExact = Object.values(checks).every(Boolean);

// bytes the agent receives back per question on the integrated path
const retBytes = {
  q1: Buffer.byteLength(JSON.stringify(Object.fromEntries(intg.per.q1.out))),
  q2: Buffer.byteLength(JSON.stringify(Object.fromEntries(intg.per.q2.out))),
  q3: Buffer.byteLength(JSON.stringify(intg.per.q3.out)),
};

const results = {
  dataset: { docs: N, pageSize: PAGE, jsonlBytes: fileBytes, generatedMs: +genMs.toFixed(1) },
  baseline: {
    callsPerQuestion: base.callsPerQuestion,
    bytesPerQuestion: base.bytesPerQuestion,
    tokenProxyPerQuestion: Math.round(base.bytesPerQuestion / 4),
    latencyMs: { q1: +base.per.q1.ms.toFixed(2), q2: +base.per.q2.ms.toFixed(2), q3: +base.per.q3.ms.toFixed(2) },
  },
  integrated: {
    materialiseMs: +intg.materialiseMs.toFixed(1),
    callsPerQuestion: 1,
    bytesReturned: retBytes,
    latencyMs: { q1: +intg.per.q1.ms.toFixed(3), q2: +intg.per.q2.ms.toFixed(3), q3: +intg.per.q3.ms.toFixed(3) },
  },
  checks,
  allExact,
};
writeFileSync(join(HERE, "results_2026-12-09.json"), JSON.stringify(results, null, 2));
console.log(JSON.stringify(results, null, 2));
if (!allExact) { console.error("EXACT-EQUALITY GATE FAILED"); process.exit(1); }
console.log("ALL ANSWERS EXACT-EQUAL across paths");
