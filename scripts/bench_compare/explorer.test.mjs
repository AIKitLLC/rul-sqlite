import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { stat, vsBest, validate, csv, fmtRatio, time } from "../../docs/benchmark.mjs";

const source = (name) => readFileSync(new URL("../../docs/" + name, import.meta.url));
const snapshot = () => JSON.parse(source("benchmark.json"));

test("quantiles use nearest rank, with conventional even medians", () => {
  const v = [4, 1, 2, 9];
  assert.equal(stat(v), 3);
  assert.equal(stat(v, "mean"), 4);
  assert.equal(stat(v, "min"), 1);
  assert.equal(stat(v, "max"), 9);
  assert.equal(stat(v, "p95"), 9);
  assert.equal(
    stat(
      Array.from({ length: 20 }, (_, i) => i),
      "p95",
    ),
    18,
  );
  assert.deepEqual(v, [4, 1, 2, 9]);
  assert.equal(fmtRatio(Infinity), "—");
  assert.equal(time(0), "Below timer resolution");
});
test("ranking changes with statistic and excludes WebAssembly", () => {
  const d = {
    "rul-sqlite": { Q1: [4, 4, 4] },
    a: { Q1: [2, 2, 99] },
    b: { Q1: [5, 5, 5] },
    "WASM (Node.js)": { Q1: [1, 1, 1] },
  };
  assert.deepEqual(vsBest(d, "Q1"), { names: ["a"], ratio: 0.5 });
  assert.deepEqual(vsBest(d, "Q1", "p95"), { names: ["b"], ratio: 1.25 });
});
test("CSV preserves all 675 samples and the corresponding process metrics", () => {
  const d = validate(snapshot());
  const rows = csv(d).split("\r\n");
  assert.equal(rows.length, 46);
  for (const row of rows.slice(1)) {
    const fields = row.slice(1, -1).split('","');
    const [rev, , , name, q] = fields;
    assert.equal(rev, d.revision);
    assert.deepEqual(fields.slice(10, 25).map(Number), d.samplesNS[name][q]);
    assert.equal(+fields[25], d.resources[name].avgRSSBytes);
  }
});
test("reject incomplete or corrupt measurements before display", () => {
  for (const change of [
    (d) => d.samplesNS.SQLite.Q3.pop(),
    (d) => (d.samplesNS.SQLite.Q4[3] = 0),
    (d) => (d.resources.SQLite.diskBytes = -1),
    (d) => d.keys.pop(),
    (d) => d.expected.Q5.pop(),
    (d) => (d.revision = "unverified"),
  ]) {
    const d = snapshot();
    change(d);
    assert.throws(() => validate(d));
  }
});
test("reference revision and WASM digest match the published run", () => {
  const d = validate(snapshot());
  assert.equal(JSON.parse(source("reference.json")).revision, d.revision);
  assert.equal(
    createHash("sha256").update(source("wasm/rul_sqlite_wasm_bg.wasm")).digest("hex"),
    d.wasmSHA256,
  );
});
