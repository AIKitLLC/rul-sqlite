// Smoke + parity test for the standalone rul-sqlite-wasm-lite C-ABI module.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const wasmPath = path.join(here, "rul_sqlite_lite.wasm");
const bytes = fs.readFileSync(wasmPath);
const mod = new WebAssembly.Module(bytes);
const inst = new WebAssembly.Instance(mod, {});
const ex = inst.exports;

const PRED_EQ = 0;
const PRED_NE = 1;
const PRED_LT = 2;
const PRED_LE = 3;
const PRED_GT = 4;
const PRED_GE = 5;
const PRED_BETWEEN = 6;

const scratchPtr = ex.rul_lite_scratch_ptr();
const scratchLen = ex.rul_lite_scratch_len();
assert.ok(scratchLen >= 4096, "scratch buffer must be at least 4 KiB");

function memBytes() {
  return new Uint8Array(ex.memory.buffer);
}

function writeBytes(offset, data) {
  memBytes().set(data, offset);
  return offset;
}

// 1. Zone-map pruning (NaN-safe, all predicate kinds, unknown pred conservative)
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_EQ, 10, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_EQ, 20, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_EQ, 9.9, 0), 0);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_EQ, NaN, 0), 0);
assert.equal(ex.rul_lite_interval_may_match(5, 5, PRED_NE, 5, 0), 0);
assert.equal(ex.rul_lite_interval_may_match(5, 6, PRED_NE, 5, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(5, 5, PRED_NE, NaN, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_GT, 20, 0), 0);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_GE, 20, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_LT, 10, 0), 0);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_LE, 10, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_BETWEEN, 15, 25), 1);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_BETWEEN, 21, 30), 0);
assert.equal(ex.rul_lite_interval_may_match(10, 20, PRED_BETWEEN, NaN, 15), 0);
assert.equal(ex.rul_lite_interval_may_match(NaN, 20, PRED_EQ, 15, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(10, NaN, PRED_GT, 99, 0), 1);
assert.equal(ex.rul_lite_interval_may_match(10, 20, 99, 0, 0), 1);

// 2. Parquet-compatible 256-bit Split-Block Bloom Filter
const sbbfLen = 4 * 32; // 4 blocks = 128 bytes
const sbbfPtr = scratchPtr;
memBytes().fill(0, sbbfPtr, sbbfPtr + sbbfLen);
const keyPtr = scratchPtr + sbbfLen;
const enc = new TextEncoder();
const present = ["alpha", "beta", "row-42", "Đà Nẵng"];
for (const k of present) {
  const kb = enc.encode(k);
  writeBytes(keyPtr, kb);
  assert.equal(ex.rul_lite_sbbf_insert_bytes(sbbfPtr, sbbfLen, keyPtr, kb.length), 1);
}
for (const k of present) {
  const kb = enc.encode(k);
  writeBytes(keyPtr, kb);
  assert.equal(ex.rul_lite_sbbf_may_contain_bytes(sbbfPtr, sbbfLen, keyPtr, kb.length), 1);
}
const missing = enc.encode("definitely-absent-key-xyz-999");
writeBytes(keyPtr, missing);
assert.equal(ex.rul_lite_sbbf_may_contain_bytes(sbbfPtr, sbbfLen, keyPtr, missing.length), 0);

// Exact Parquet SBBF_SALT bit placement check for a single-block filter
const singlePtr = scratchPtr;
memBytes().fill(0, singlePtr, singlePtr + 32);
const testHash = 0x0123456789abcdefn;
assert.equal(ex.rul_lite_sbbf_insert_hash(singlePtr, 32, testHash), 1);
assert.equal(ex.rul_lite_sbbf_may_contain_hash(singlePtr, 32, testHash), 1);
const SBBF_SALT = [
  0x47b6137b, 0x44974d91, 0x8824ad5b, 0xa2b7289d,
  0x705495c7, 0x2df1424b, 0x9efc4947, 0x5c6bfb31,
];
const view = new DataView(ex.memory.buffer, singlePtr, 32);
const key32 = Number(testHash & 0xffffffffn) >>> 0;
for (let i = 0; i < 8; i++) {
  const bit = Math.imul(key32, SBBF_SALT[i]) >>> 27;
  assert.equal(view.getUint32(i * 4, true), (1 << bit) >>> 0);
}

// Invalid buffer lengths rejected fail-closed
assert.equal(ex.rul_lite_sbbf_insert_hash(singlePtr, 0, testHash), 0);
assert.equal(ex.rul_lite_sbbf_insert_hash(singlePtr, 31, testHash), 0);
assert.equal(ex.rul_lite_sbbf_insert_hash(singlePtr, 96, testHash), 0);
assert.equal(ex.rul_lite_sbbf_may_contain_hash(singlePtr, 33, testHash), 2);

// 3. Filtered aggregate kernel (count / sum / min / max)
const dataVals = [-0.0, 1.0, 5.0, 10.0, NaN, -3.0];
const dataPtr = scratchPtr;
const outPtr = scratchPtr + 1024;
new Float64Array(ex.memory.buffer, dataPtr, dataVals.length).set(dataVals);

assert.equal(ex.rul_lite_filter_agg_f64(dataPtr, dataVals.length, PRED_BETWEEN, 0, 5, outPtr), 0);
let out = new Float64Array(ex.memory.buffer, outPtr, 4);
assert.equal(out[0], 3);
assert.ok(Object.is(out[1], 6));
assert.ok(out[2] === 0 && Object.is(out[2], -0)); // first matched element is IEEE-754 -0.0
assert.equal(out[3], 5);

// Empty slice
assert.equal(ex.rul_lite_filter_agg_f64(dataPtr, 0, PRED_GE, 0, 0, outPtr), 0);
out = new Float64Array(ex.memory.buffer, outPtr, 4);
assert.equal(out[0], 0);
assert.equal(out[1], 0);
assert.ok(Number.isNaN(out[2]));
assert.ok(Number.isNaN(out[3]));

// -0.0 equality (sum is +0.0 via IEEE-754 0.0 + -0.0)
assert.equal(ex.rul_lite_filter_agg_f64(dataPtr, dataVals.length, PRED_EQ, 0, 0, outPtr), 0);
out = new Float64Array(ex.memory.buffer, outPtr, 4);
assert.equal(out[0], 1);
assert.ok(Object.is(out[1], 0));
assert.ok(out[2] === 0 && Object.is(out[2], -0));
assert.ok(out[3] === 0 && Object.is(out[3], -0));

// PRED_NE includes NaN in count/sum while keeping finite min/max
assert.equal(ex.rul_lite_filter_agg_f64(dataPtr, dataVals.length, PRED_NE, 5, 0, outPtr), 0);
out = new Float64Array(ex.memory.buffer, outPtr, 4);
assert.equal(out[0], 5);
assert.ok(Number.isNaN(out[1]));
assert.equal(out[2], -3);
assert.equal(out[3], 10);

// Unknown predicate fails cleanly
assert.equal(ex.rul_lite_filter_agg_f64(dataPtr, dataVals.length, 42, 0, 0, outPtr), 1);

// 4. Castagnoli CRC32C (RFC 3720 vectors + incremental + empty/null)
assert.equal(ex.rul_lite_crc32c_bytes(0, 0) >>> 0, 0x00000000);
const digits = enc.encode("123456789");
writeBytes(scratchPtr, digits);
assert.equal(ex.rul_lite_crc32c_bytes(scratchPtr, digits.length) >>> 0, 0xe3069283);
const c1 = ex.rul_lite_crc32c_update(0, scratchPtr, 4) >>> 0;
const c2 = ex.rul_lite_crc32c_update(c1, scratchPtr + 4, 5) >>> 0;
assert.equal(c2, 0xe3069283);

memBytes().fill(0x00, scratchPtr, scratchPtr + 32);
assert.equal(ex.rul_lite_crc32c_bytes(scratchPtr, 32) >>> 0, 0x8a9136aa);
memBytes().fill(0xff, scratchPtr, scratchPtr + 32);
assert.equal(ex.rul_lite_crc32c_bytes(scratchPtr, 32) >>> 0, 0x62a8ab43);

console.log(`PASS wasm/lite/smoke.mjs (${bytes.length} raw bytes, ${Object.keys(ex).length} exports)`);
