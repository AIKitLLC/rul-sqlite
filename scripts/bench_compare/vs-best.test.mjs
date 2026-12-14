import {test} from "node:test";
import assert from "node:assert/strict";
import {vsBest, vsLowestResource} from "../../docs/benchmark.mjs";

test("native comparison uses medians and handles losses, ties and new samples", () => {
  const samples = n => ({Q1: [1000, ...Array(13).fill(n), 1]});
  const native = {"rul-sqlite": samples(10), a: samples(20), b: samples(30)};
  assert.deepEqual(vsBest(native, "Q1"), {ratio: 2, names: ["a"]});
  native.b = samples(5);
  assert.deepEqual(vsBest(native, "Q1"), {ratio: 0.5, names: ["b"]});
  native.a = native.b = samples(10);
  assert.deepEqual(vsBest(native, "Q1"), {ratio: 1, names: ["a", "b"]});
});

test("resource comparison excludes WASM from native rivals and handles ties", () => {
  const res = {
    "rul-sqlite": {avgRSSBytes: 40, diskBytes: 10},
    SQLite: {avgRSSBytes: 20, diskBytes: 30},
    DuckDB: {avgRSSBytes: 80, diskBytes: 10},
    "WASM (Node.js)": {avgRSSBytes: 1, diskBytes: 1},
  };
  assert.deepEqual(vsLowestResource(res, "avgRSSBytes"), {ratio: 0.5, names: ["SQLite"]});
  assert.deepEqual(vsLowestResource(res, "diskBytes"), {ratio: 1, names: ["DuckDB"]});
  res.SQLite.diskBytes = 10;
  assert.deepEqual(vsLowestResource(res, "diskBytes"), {ratio: 1, names: ["SQLite", "DuckDB"]});
});
