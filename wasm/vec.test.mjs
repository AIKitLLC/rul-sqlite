// Exact-equality & recall smoke test for rul-sqlite-wasm vector search
// (pkg-vec-node build: Engine + VectorIndex with Sq8/Bq1 + exact f64 rerank).
//
// Run after ./build.sh:   node wasm/vec.test.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const req = createRequire(import.meta.url);
const { Engine, VectorIndex } = req("./pkg-vec-node/rul_sqlite_wasm.js");

function f64Bits(x) {
  return new DataView(Float64Array.of(x).buffer).getBigUint64(0, true);
}

function makeRng(seed) {
  const MASK = (1n << 64n) - 1n;
  let state = BigInt(seed);
  return () => {
    state = (state + 0x9e3779b97f4a7c15n) & MASK;
    let z = state;
    z = ((z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n) & MASK;
    z = ((z ^ (z >> 27n)) * 0x94d049bb133111ebn) & MASK;
    z = z ^ (z >> 31n);
    return Number(z >> 11n) / 2 ** 53;
  };
}

function exactDistance(metric, data, row, dim, query) {
  const off = row * dim;
  if (metric === "l2") {
    let acc = 0;
    for (let d = 0; d < dim; d++) {
      const diff = data[off + d] - query[d];
      acc += diff * diff;
    }
    return acc;
  }
  let dot = 0;
  let na = 0;
  let nb = 0;
  for (let d = 0; d < dim; d++) {
    const a = data[off + d];
    const b = query[d];
    dot += a * b;
    na += a * a;
    nb += b * b;
  }
  if (na === 0 || nb === 0) return 1.0;
  return 1.0 - dot / (Math.sqrt(na) * Math.sqrt(nb));
}

function jsOracle(metric, data, n, dim, query, k, filterRows = null) {
  let rows;
  if (filterRows === null) {
    rows = Array.from({ length: n }, (_, i) => i);
  } else {
    rows = [...new Set(filterRows)].sort((a, b) => a - b);
  }
  const cands = rows.map((row) => ({
    row,
    distance: exactDistance(metric, data, row, dim, query),
  }));
  cands.sort((a, b) => {
    if (a.distance < b.distance) return -1;
    if (a.distance > b.distance) return 1;
    return a.row - b.row;
  });
  return cands.slice(0, k);
}

function assertExactMatches(label, got, want) {
  assert.equal(got.rows.length, want.length, `${label} len`);
  assert.equal(got.distances.length, want.length, `${label} dist len`);
  for (let i = 0; i < want.length; i++) {
    assert.equal(got.rows[i], want[i].row, `${label}[${i}] row`);
    assert.equal(
      f64Bits(got.distances[i]),
      f64Bits(want[i].distance),
      `${label}[${i}] distance bits`,
    );
  }
}

function assertDistancesExact(label, metric, data, dim, query, got, allowedSet = null) {
  for (let i = 0; i < got.rows.length; i++) {
    const row = got.rows[i];
    if (allowedSet) {
      assert.ok(allowedSet.has(row), `${label}[${i}] row ${row} escaped filter`);
    }
    const wantDist = exactDistance(metric, data, row, dim, query);
    assert.equal(
      f64Bits(got.distances[i]),
      f64Bits(wantDist),
      `${label}[${i}] rerank distance bits`,
    );
    if (i > 0) {
      assert.ok(
        got.distances[i - 1] < got.distances[i] ||
          (got.distances[i - 1] === got.distances[i] && got.rows[i - 1] < row),
        `${label} ordering invariant at ${i}`,
      );
    }
  }
}

function genClustered(n, dim, clusters, seed) {
  const rng = makeRng(seed);
  const centers = new Float32Array(clusters * dim);
  for (let i = 0; i < centers.length; i++) {
    centers[i] = rng() * 2 - 1;
  }
  const data = new Float32Array(n * dim);
  for (let r = 0; r < n; r++) {
    const c = (r % clusters) * dim;
    const off = r * dim;
    for (let d = 0; d < dim; d++) {
      data[off + d] = centers[c + d] + (rng() - 0.5) * 0.25;
    }
  }
  return data;
}

// 1. Odd/edge dims, filters (unsorted + dupes), zero-norm Cosine & tie-breaks.
const edgeDims = [1, 7, 13, 63, 64, 65, 128, 129, 384];
for (const dim of edgeDims) {
  const n = 200;
  const data = genClustered(n, dim, 8, 0x51eed000 + dim);
  // Inject a zero-norm vector and a duplicate vector to exercise edge paths.
  data.fill(0, 7 * dim, 8 * dim);
  data.copyWithin(19 * dim, 5 * dim, 6 * dim);
  const rng = makeRng(0xabc000 + dim);
  const query = new Float32Array(dim);
  for (let d = 0; d < dim; d++) query[d] = rng() * 2 - 1;
  const rawFilter = [];
  for (let r = 0; r < n; r++) {
    if (r % 4 === 1) rawFilter.push(r);
  }
  // Unsorted with duplicates.
  const messyFilter = Uint32Array.from([...rawFilter].reverse().concat(rawFilter.slice(0, 5)));
  const allowedSet = new Set(rawFilter);

  for (const metric of ["l2", "cosine"]) {
    const idx = new VectorIndex(dim, metric);
    idx.add_vectors(data);
    assert.equal(idx.len(), n);
    assert.equal(idx.dim(), dim);
    assert.equal(idx.metric(), metric);
    idx.build_sq8();
    idx.build_bq1();

    const wantSq8Bytes = n * dim + (metric === "cosine" ? Math.ceil(n / 64) * 8 : 0);
    const wantBq1Bytes =
      n * Math.ceil(dim / 64) * 8 + (metric === "cosine" ? Math.ceil(n / 64) * 8 : 0);
    assert.equal(idx.sq8_bytes(), wantSq8Bytes, `sq8_bytes dim=${dim} ${metric}`);
    assert.equal(idx.bq1_bytes(), wantBq1Bytes, `bq1_bytes dim=${dim} ${metric}`);

    // Unfiltered exact oracle check.
    const wantAll = jsOracle(metric, data, n, dim, query, 10);
    assertExactMatches(`exact dim=${dim} ${metric}`, idx.search_exact(query, 10), wantAll);

    // Filtered exact oracle check.
    const wantFilt = jsOracle(metric, data, n, dim, query, 10, rawFilter);
    assertExactMatches(
      `exact-filt dim=${dim} ${metric}`,
      idx.search_exact(query, 10, messyFilter),
      wantFilt,
    );

    // Sq8 & Bq1 exact f64 rerank + filter confinement.
    for (const codec of ["sq8", "bq1"]) {
      const got = idx.search(query, 10, codec, 64, messyFilter);
      assert.equal(got.rows.length, 10);
      assertDistancesExact(`${codec} dim=${dim} ${metric}`, metric, data, dim, query, got, allowedSet);
      // Full rerank (rerank_k >= n) must match exact oracle bit-for-bit.
      const gotFull = idx.search(query, 10, codec, n, messyFilter);
      assertExactMatches(`${codec}-full dim=${dim} ${metric}`, gotFull, wantFilt);
    }

    // Empty filter & k=0.
    assert.equal(idx.search_sq8(query, 10, 32, new Uint32Array(0)).rows.length, 0);
    assert.equal(idx.search_bq1(query, 0, 32).rows.length, 0);

    // Zero-norm query in Cosine must match exact (all distances 1.0, lowest row ids).
    if (metric === "cosine") {
      const zq = new Float32Array(dim);
      const wantZ = jsOracle("cosine", data, n, dim, zq, 8);
      assertExactMatches(`zero-q exact dim=${dim}`, idx.search_exact(zq, 8), wantZ);
      assertExactMatches(`zero-q sq8 dim=${dim}`, idx.search_sq8(zq, 8, 32), wantZ);
      assertExactMatches(`zero-q bq1 dim=${dim}`, idx.search_bq1(zq, 8, 32), wantZ);
      assert.ok(wantZ.every((x) => x.distance === 1.0));
    }

    idx.free();
  }
}
console.log(`PASS odd/edge dims (${edgeDims.join(",")}), filters, zero-norm Cosine & bit-exact rerank`);

// 2. Bq1 mean-query fallback (max_abs == 0.0 -> exact fallback) + tie-break.
{
  const dim = 16;
  const data = new Float32Array(4 * dim);
  for (let r = 0; r < 4; r++) {
    for (let d = 0; d < dim; d++) data[r * dim + d] = r < 2 ? 1.0 : -1.0;
  }
  const idx = new VectorIndex(dim, "l2");
  idx.add_vectors(data);
  idx.build_bq1();
  const meanQ = new Float32Array(dim); // exact mean of [+1, +1, -1, -1] is 0
  const want = jsOracle("l2", data, 4, dim, meanQ, 4);
  assertExactMatches("bq1 mean fallback", idx.search_bq1(meanQ, 4, 4), want);
  assert.deepEqual([...want.map((x) => x.row)], [0, 1, 2, 3]);
  idx.free();
}
console.log("PASS Bq1 zero-centered mean fallback & duplicate tie-break");

// 3. Clustered 2,000 x 128 recall@10 (L2 & Cosine) + compression ratio check.
{
  const n = 2_000;
  const dim = 128;
  const qCount = 20;
  const data = genClustered(n, dim, 32, 0xc105734);
  const qData = genClustered(qCount, dim, 32, 0xc105734);

  for (const metric of ["l2", "cosine"]) {
    const idx = new VectorIndex(dim, metric);
    idx.add_vectors(data);
    idx.build_sq8();
    idx.build_bq1();
    let hitsSq8 = 0;
    let hitsBq1 = 0;
    for (let qi = 0; qi < qCount; qi++) {
      const q = qData.subarray(qi * dim, (qi + 1) * dim);
      // Perturb slightly so queries aren't identical to stored vectors.
      const qp = Float32Array.from(q, (v, d) => v + (d % 2 === 0 ? 0.03 : -0.02));
      const exact = jsOracle(metric, data, n, dim, qp, 10);
      const wantSet = new Set(exact.map((x) => x.row));
      const r8 = idx.search_sq8(qp, 10, 64);
      const r1 = idx.search_bq1(qp, 10, 160);
      hitsSq8 += [...r8.rows].filter((r) => wantSet.has(r)).length;
      hitsBq1 += [...r1.rows].filter((r) => wantSet.has(r)).length;
      assertDistancesExact(`recall sq8 ${metric}`, metric, data, dim, qp, r8);
      assertDistancesExact(`recall bq1 ${metric}`, metric, data, dim, qp, r1);
    }
    const rec8 = hitsSq8 / (qCount * 10);
    const rec1 = hitsBq1 / (qCount * 10);
    console.log(
      `INFO 2k×128 clustered ${metric}: sq8 recall@10=${rec8.toFixed(3)} (${(idx.sq8_bytes() / n).toFixed(2)} B/vec), bq1 recall@10=${rec1.toFixed(3)} (${(idx.bq1_bytes() / n).toFixed(2)} B/vec)`,
    );
    assert.ok(rec8 >= 0.99, `sq8 ${metric} recall@10 too low: ${rec8}`);
    assert.ok(rec1 >= 0.90, `bq1 ${metric} recall@10 too low: ${rec1}`);
    idx.free();
  }
}

// 4. Validation errors & append invalidation.
{
  assert.throws(() => new VectorIndex(0, "l2"), /dim/);
  assert.throws(() => new VectorIndex(4, "dot"), /metric/);
  const idx = new VectorIndex(4, "l2");
  idx.add_vectors(Float32Array.of(1, 2, 3, 4));
  assert.throws(() => idx.add_vectors(Float32Array.of(1, 2, 3)), /multiple/);
  assert.throws(() => idx.add_vectors(Float32Array.of(1, NaN, 3, 4)), /non-finite/);
  assert.throws(() => idx.search_sq8(Float32Array.of(1, 2, 3, 4), 1, 1), /not built/);
  assert.throws(() => idx.search_bq1(Float32Array.of(1, 2, 3, 4), 1, 1), /not built/);
  idx.build_sq8();
  idx.build_bq1();
  assert.throws(() => idx.search(Float32Array.of(1, 2, 3, 4), 1, "hnsw", 1), /codec/);
  assert.throws(() => idx.search_exact(Float32Array.of(1, 2), 1), /dim/);
  assert.throws(() => idx.search_exact(Float32Array.of(1, 2, 3, 4), 1, Uint32Array.of(99)), /bounds/);
  // Appending invalidates built indexes.
  idx.add_vectors(Float32Array.of(5, 6, 7, 8));
  assert.equal(idx.sq8_bytes(), 0);
  assert.equal(idx.bq1_bytes(), 0);
  assert.throws(() => idx.search_sq8(Float32Array.of(1, 2, 3, 4), 1, 1), /not built/);
  assert.throws(() => idx.search_bq1(Float32Array.of(1, 2, 3, 4), 1, 1), /not built/);
  idx.free();
}
console.log("PASS validation errors and index invalidation on append");

// 5. Tabular Engine co-exists cleanly in pkg-vec-node.
{
  const e = new Engine();
  e.create_table("t");
  e.add_column("t", Float64Array.of(1, 2, 3, 4));
  assert.equal(e.sum("t", 0), 10);
  e.free();
}
console.log("PASS Engine co-exists in pkg-vec-node");

// 6. package.json conditional exports check + pkg-web / pkg-vec-web instantiation.
{
  const pkg = JSON.parse(readFileSync(join(here, "package.json"), "utf8"));
  for (const key of [".", "./vec"]) {
    const exp = pkg.exports[key];
    assert.ok(exp.workerd?.import, `${key} missing workerd export`);
    assert.ok(exp.browser?.import, `${key} missing browser export`);
    assert.ok(exp.node?.import && exp.node?.require, `${key} missing node exports`);
    assert.ok(exp.types, `${key} missing types export`);
  }
  const coreWeb = await import("./pkg-web/rul_sqlite_wasm.js");
  await coreWeb.default({
    module_or_path: readFileSync(join(here, "pkg-web", "rul_sqlite_wasm_bg.wasm")),
  });
  const ce = new coreWeb.Engine();
  ce.create_table("t");
  ce.add_column("t", Float64Array.of(10, 20));
  assert.equal(ce.sum("t", 0), 30);
  assert.equal(coreWeb.VectorIndex, undefined, "core build must not export VectorIndex");
  ce.free();

  const vecWeb = await import("./pkg-vec-web/rul_sqlite_wasm.js");
  await vecWeb.default({
    module_or_path: readFileSync(join(here, "pkg-vec-web", "rul_sqlite_wasm_bg.wasm")),
  });
  const vi = new vecWeb.VectorIndex(2, "l2");
  vi.add_vectors(Float32Array.of(0, 0, 3, 4));
  vi.build_sq8();
  vi.build_bq1();
  const r = vi.search_bq1(Float32Array.of(3, 4), 1, 2);
  assert.equal(r.rows[0], 1);
  assert.equal(r.distances[0], 0);
  vi.free();
}
console.log("PASS package.json exports and web target instantiation (core + vec)");
console.log("\nALL VEC SMOKE CHECKS PASS");
