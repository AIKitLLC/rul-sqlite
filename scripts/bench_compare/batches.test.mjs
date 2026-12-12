import {test} from "node:test";
import assert from "node:assert/strict";
import {timeBatches} from "../../docs/workload.mjs";

test("coarse clock, complete point cycles and per-call normalization", () => {
  let clock = 0;
  const keys = [12, 4, 9];
  const result = timeBatches(key => { clock += 1000; return key; },
    () => Math.floor(clock / 100000) * 100000, keys, 15, 3, (row,i) => row === keys[i]);
  assert.equal(result.calls % keys.length, 0);
  assert.ok(result.calls > 100);
  assert.deepEqual(result.first, Array.from({length:15}, (_,i) => keys[i%3]));
  assert.deepEqual(result.ns, result.elapsedNS.map(t => t/result.calls));
  assert.ok(result.ns.every(n => n > 900 && n < 1100));
});

test("a frozen clock stays unresolved and terminates", () => {
  const result = timeBatches(() => 1, () => 0, [0], 1, 0);
  assert.equal(result.calls, 4096);
  assert.deepEqual(result.ns, [0]);
});

test("a mismatch inside a batch fails even if the first result matches", () => {
  assert.throws(() => timeBatches(key => key, () => 0, [1, 2], 1, 0,
    row => row === 1), /mismatch/);
});
