import assert from "node:assert/strict";
import { createRequire } from "node:module";
const { Engine } = createRequire(import.meta.url)("./pkg-node/rul_sqlite_wasm.js");

const db = new Engine();
const create = () => {
  db.create_table("t");
  db.add_column("t", Float64Array.of(1, 2, 3, 4));
  db.add_column("t", Float64Array.of(10, 20, 30, 40));
};
const builds = () => db.plan_builds("t");
function twice(fn, expected, cost) {
  const start = builds();
  for (let i = 0; i < 2; i++) {
    const actual = fn();
    assert.deepEqual(typeof actual === "number" ? actual : [...actual], expected);
    assert.equal(builds(), start + cost);
  }
}
create();
twice(() => db.sum("t", 1), 100, 1);
twice(() => db.sum("t", 0), 10, 0);
twice(() => db.filter_count_sum("t", 0, "gt", 2, 1), [2,70], 2);
twice(() => db.filter_count_sum("t", 0, "lt", 2, 1), [1,10], 2);
twice(() => db.filter_count_sum("t", 0, "lt", 3, 1), [2,30], 2);
twice(() => db.filter_count_sum("t", 0, "lt", 3, 0), [2,3], 2);
// #261: ge/le/ne — boundary-equal rows are the point of these operators.
twice(() => db.filter_count_sum("t", 0, "ge", 2, 1), [3,90], 2);
twice(() => db.filter_count_sum("t", 0, "ge", 4, 1), [1,40], 2);
twice(() => db.filter_count_sum("t", 0, "ge", 5, 1), [0,0], 2);
twice(() => db.filter_count_sum("t", 0, "le", 2, 1), [2,30], 2);
twice(() => db.filter_count_sum("t", 0, "le", 1, 1), [1,10], 2);
twice(() => db.filter_count_sum("t", 0, "ne", 2, 1), [3,80], 2);
twice(() => db.range_count_sum("t", 2, 4, 1), [2,50], 2);
// #268: fractional bounds — scan must give lo <= key < hi exactly,
// identical to the PK-index path (old lo-1.0 trick returned [3,60]).
twice(() => db.range_count_sum("t", 1.5, 3.5, 1), [2,50], 2);
twice(() => db.range_count_sum("t", 1.5, 3.5, 0), [2,5], 2);
// #268: empty-range guard on the scan path too (was index-only).
twice(() => db.range_count_sum("t", 3, 2.5, 1), [0,0], 0);
twice(() => db.range_count_sum("t", NaN, 3, 1), [0,0], 0);
twice(() => db.point("t", 3, 1), 30, 1);
twice(() => db.point("t", 4, 1), 40, 1);
assert.throws(() => db.filter_count_sum("t", 0, "bad", 2, 1), /predicate/);
db.build_pk_index("t", 0);
twice(() => db.range_count_sum("t", 1, 3, 1), [2,30], 1);
twice(() => db.range_count_sum("t", 3, 5, 1), [2,70], 0);
twice(() => db.range_count_sum("t", 2, 1, 1), [0,0], 0);
assert.throws(() => db.range_count_sum("t", 1, 4, 99), /column/);
assert.throws(() => db.point("t", 4, 99), /column/);
assert.ok(Number.isNaN(db.point("t", NaN, 1)));
db.add_column("t", Float64Array.of(0.1, 0.9, -0, 0));
twice(() => db.sum("t", 1), 100, 1);
const groups = db.group_by("t", 2, 1);
assert.deepEqual([...groups.counts], [2,1,1]);
assert.deepEqual([...groups.sums], [70,10,20]);
for (let i = 0; i < 17; ++i) db.point("t", i, 1);
twice(() => db.sum("t", 1), 100, 1); // eviction
create();
assert.equal(builds(), 0);
db.add_column("t", Float64Array.of(1, NaN, 3, 4));
assert.throws(() => db.build_pk_index("t", 2), /NaN/);
assert.throws(() => db.group_by("t", 2, 1), /NaN/);
twice(() => db.sum("t", 1), 100, 1);
db.free();
console.log("PASS WASM plan reuse, eviction, invalidation, indexed bounds and fractional groups");

// #268 parity: scan and PK-index paths must agree on fractional keys,
// empty ranges and lo >= 2^53 (where lo - 1.0 == lo).
const frac = new Engine();
frac.create_table("f");
frac.add_column("f", Float64Array.of(0.1, 0.2, 0.3, 1));
frac.add_column("f", Float64Array.of(10, 20, 30, 40));
assert.deepEqual([...frac.range_count_sum("f", 0.15, 0.35, 1)], [2,50]);
assert.deepEqual([...frac.range_count_sum("f", 0.3, 0.25, 1)], [0,0]);
frac.build_pk_index("f", 0);
assert.deepEqual([...frac.range_count_sum("f", 0.15, 0.35, 1)], [2,50]);
assert.deepEqual([...frac.range_count_sum("f", 0.3, 0.25, 1)], [0,0]);
frac.free();
const big = new Engine();
big.create_table("b");
const B = 2 ** 53;
big.add_column("b", Float64Array.of(B, B + 2));
big.add_column("b", Float64Array.of(1, 2));
assert.deepEqual([...big.range_count_sum("b", B, B + 4, 1)], [2,3]);
big.free();
console.log("PASS WASM range scan/index parity on fractional, empty and 2^53 bounds (#268)");

// #267: "ne" is exactly `v != thr` (SQL CmpOp::Ne), the complement of
// "eq" — NaN rows are selected, and a NaN threshold selects every row.
// The old MaskOr(CmpGt, CmpLt) composition returned [2,40] / [0,0].
const nanf = new Engine();
nanf.create_table("n");
nanf.add_column("n", Float64Array.of(1, NaN, 3));
nanf.add_column("n", Float64Array.of(10, 20, 30));
assert.deepEqual([...nanf.filter_count_sum("n", 0, "ne", 2, 1)], [3,60]);
assert.deepEqual([...nanf.filter_count_sum("n", 0, "ne", NaN, 1)], [3,60]);
assert.deepEqual([...nanf.filter_count_sum("n", 0, "eq", NaN, 1)], [0,0]);
assert.deepEqual([...nanf.filter_count_sum("n", 0, "eq", 2, 1)], [0,0]);
// Same-column: the NaN row is counted; its value makes the sum NaN, as SQL.
const nanSame = nanf.filter_count_sum("n", 0, "ne", 2, 0);
assert.equal(nanSame[0], 3);
assert.ok(Number.isNaN(nanSame[1]));
nanf.free();
console.log("PASS WASM ne NaN contract: complement of eq, SQL != semantics (#267)");

const empty = new Engine();
empty.create_table("empty");
empty.add_column("empty", new Float64Array());
assert.equal(empty.sum("empty", 0), 0);
assert.deepEqual([...empty.range_count_sum("empty", 1, 2, 0)], [0,0]);
assert.deepEqual([...empty.filter_count_sum("empty", 0, "gt", 1, 0)], [0,0]);
assert.deepEqual([...empty.filter_count_sum("empty", 0, "ge", 1, 0)], [0,0]);
assert.deepEqual([...empty.filter_count_sum("empty", 0, "ne", 1, 0)], [0,0]);
empty.free();
