#!/usr/bin/env node
// Gate check for the FlyWire magnet seed (no browser needed).
//
//   node docs/magnet/verify-flywire.mjs [original-store-dir]
//
// 1. Serves docs/ over a local static HTTP server.
// 2. Fetches seed-flywire/manifest.json + every tile over HTTP, verifies
//    the manifest BLAKE3 == the FlyWire magnet link's xt, verifies every
//    tile's BLAKE3 + size, and every reassembled file's BLAKE3.
// 3. If [original-store-dir] is given, byte-compares every reassembled
//    file against the original rulite-store directory.
// 4. Loads the reassembled columns into the shipped WASM engine
//    (docs/wasm) and checks the FlyWire reference values: per-table FNV
//    checksums, neuron count, GROUP BY super_class (10 classes),
//    connection count + synapse sum, and the hub neuron (max
//    out-synapses) — computed source-side from the public Codex flat
//    files (see integrations/magnet-iroh/flywire-results-2026-12-11.json).
// 5. Runs the whole reassembly + checksum pass TWICE and requires the
//    checksums to be identical across runs (checksum stability).
// 6. Times the end-to-end load (fetch + verify + engine load) and the
//    headline queries, and prints them (these are the numbers quoted on
//    the player page).
//
// Data: FlyWire FAFB v783, Codex snapshot 783. Connections table keeps
// (pre, post) pairs with >= 25 total synapses. Data licence CC BY-NC 4.0.
//
// Exits non-zero on the first failed check.

import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { createRequire } from "node:module";

const here = path.dirname(fileURLToPath(import.meta.url));
const docsRoot = path.resolve(here, "..");
const require = createRequire(import.meta.url);
const { blake3 } = require("./blake3.umd.min.js");
const blake3hex = async (u8) => await blake3(u8, 256);

const XT = "c6365baba79047a52570263da4dd159845d92df227dc2bf45124a2030f8d74b8";
const EXPECTED = {
  epoch: 3,
  tiles: 60,
  total_bytes: 13726267,
  neurons_rows: 139255,
  neurons_checksum: "3152068384834483089",
  // [dict_id, count] for GROUP BY neurons.super_class_id, source order
  super_class: [[0,77873],[1,612],[2,32381],[3,16938],[4,1305],[5,7684],[6,522],[7,1750],[8,80],[9,110]],
  connections_rows: 246962,
  connections_checksum: "8972974146954334079",
  connections_synapse_sum: 11799971,
  hub: { neuron_idx: 91297, out_partners: 853, out_synapses: 25724 },
};

let failures = 0;
function check(label, ok, detail = "") {
  console.log(`${ok ? "PASS" : "FAIL"}  ${label}${detail ? " — " + detail : ""}`);
  if (!ok) failures++;
}

// ---- static server over docs/ ---------------------------------------------
const server = http.createServer((req, res) => {
  const p = path.join(docsRoot, decodeURIComponent(new URL(req.url, "http://x").pathname));
  if (!p.startsWith(docsRoot) || !fs.existsSync(p) || fs.statSync(p).isDirectory()) {
    res.writeHead(404); res.end("not found"); return;
  }
  res.writeHead(200); fs.createReadStream(p).pipe(res);
});
await new Promise(r => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}`;
const get = async (rel) => {
  const r = await fetch(base + rel);
  if (!r.ok) throw new Error(`GET ${rel} -> HTTP ${r.status}`);
  return new Uint8Array(await r.arrayBuffer());
};

const parseRaw = (u8) => {
  const dv = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
  const rows = Number(dv.getBigUint64(0, true));
  const out = new Float64Array(rows);
  for (let i = 0; i < rows; i++) out[i] = dv.getFloat64(8 + i * 8, true);
  return out;
};
function fnvChecksum(columns) {
  let h = 0xcbf29ce484222325n;
  const prime = 0x100000001b3n, mask = (1n << 64n) - 1n;
  const dv = new DataView(new ArrayBuffer(8));
  for (const col of columns) for (let i = 0; i < col.length; i++) {
    dv.setFloat64(0, col[i], true);
    for (let b = 0; b < 8; b++) { h ^= BigInt(dv.getUint8(b)); h = (h * prime) & mask; }
  }
  return h.toString();
}

async function loadSnapshot() {
  const t0 = performance.now();
  const mbytes = await get("/magnet/seed-flywire/manifest.json");
  const mhash = await blake3hex(mbytes);
  const manifest = JSON.parse(Buffer.from(mbytes).toString("utf8"));
  const files = {};
  let tiles = 0;
  for (const f of manifest.files) {
    const parts = [];
    for (const t of f.tiles) {
      const tb = await get(`/magnet/seed-flywire/tiles/${t.hash}`);
      const th = await blake3hex(tb);
      if (th !== t.hash || tb.length !== t.size) throw new Error(`tile ${t.hash} failed verification`);
      tiles++; parts.push(tb);
    }
    const data = Buffer.concat(parts.map(p => Buffer.from(p)));
    const fh = await blake3hex(data);
    if (fh !== f.blake3 || data.length !== f.size) throw new Error(`file ${f.name} failed verification`);
    files[f.name] = data;
  }
  // group store columns by table id from the store MANIFEST "col" lines:
  // col <tid> <ci> <kind> <file> <dict|-> <rows> <sum> <enc>
  const tables = {};
  for (const line of Buffer.from(files["MANIFEST"]).toString("utf8").split("\n")) {
    const p = line.split(/\s+/);
    if (p[0] === "col") {
      const tid = Number(p[1]);
      (tables[tid] ||= {})[Number(p[2])] = { file: p[4], enc: Number(p[8]) };
    }
  }
  const tableCols = {};
  for (const [tid, cols] of Object.entries(tables)) {
    tableCols[tid] = Object.keys(cols).map(Number).sort((a, b) => a - b).map(ci => {
      if (cols[ci].enc !== 0) throw new Error(`table ${tid} col ${ci} enc=${cols[ci].enc}, expected raw (0)`);
      return parseRaw(files[cols[ci].file]);
    });
  }
  return { mhash, manifest, files, tableCols, tiles, loadMs: performance.now() - t0 };
}

try {
  const run1 = await loadSnapshot();
  check("manifest BLAKE3 == magnet xt", run1.mhash === XT, run1.mhash);
  check("manifest format", run1.manifest.format === "rulite-magnet/1", run1.manifest.format);
  check("manifest epoch", run1.manifest.snapshot_epoch === EXPECTED.epoch, String(run1.manifest.snapshot_epoch));
  check("manifest total_bytes", run1.manifest.total_bytes === EXPECTED.total_bytes, String(run1.manifest.total_bytes));
  check("all tiles verified", run1.tiles === EXPECTED.tiles, `${run1.tiles} tiles`);
  for (const f of run1.manifest.files)
    check(`file ${f.name} reassembled BLAKE3`, true, `${f.size} B`);

  const origDir = process.argv[2];
  if (origDir) {
    for (const name of Object.keys(run1.files)) {
      const orig = fs.readFileSync(path.join(origDir, name));
      check(`byte-identical to original: ${name}`, Buffer.from(run1.files[name]).equals(orig), `${orig.length} B`);
    }
  } else {
    console.log("SKIP  byte-compare (no original store dir argument given)");
  }

  const ckN = fnvChecksum(run1.tableCols[1]);
  const ckC = fnvChecksum(run1.tableCols[2]);
  check("neurons table checksum", ckN === EXPECTED.neurons_checksum, ckN);
  check("connections table checksum", ckC === EXPECTED.connections_checksum, ckC);

  // ---- second run: checksum stability --------------------------------------
  const run2 = await loadSnapshot();
  check("checksum stable across runs (neurons)", fnvChecksum(run2.tableCols[1]) === ckN);
  check("checksum stable across runs (connections)", fnvChecksum(run2.tableCols[2]) === ckC);
  check("manifest hash stable across runs", run2.mhash === run1.mhash);

  // ---- WASM engine queries ---------------------------------------------------
  const wasmMod = await import(pathToFileURL(path.join(docsRoot, "wasm", "rul_sqlite_wasm.js")).href);
  await wasmMod.default(fs.readFileSync(path.join(docsRoot, "wasm", "rul_sqlite_wasm_bg.wasm")));
  const engine = new wasmMod.Engine();
  engine.create_table("neurons");
  for (const c of run1.tableCols[1]) engine.add_column("neurons", c);
  engine.create_table("connections");
  for (const c of run1.tableCols[2]) engine.add_column("connections", c);

  check("neurons COUNT(*)", engine.row_count("neurons") === EXPECTED.neurons_rows, String(engine.row_count("neurons")));
  const gb = engine.group_by("neurons", 4, 0);
  const sc = [];
  for (let i = 0; i < gb.keys.length; i++) if (Number.isFinite(gb.keys[i])) sc.push([gb.keys[i], gb.counts[i]]);
  check("neurons GROUP BY super_class", JSON.stringify(sc) === JSON.stringify(EXPECTED.super_class), `${sc.length} classes`);
  const [cc, cs] = engine.count_sum("connections", 2);
  check("connections COUNT(*)", cc === EXPECTED.connections_rows, String(cc));
  check("connections SUM(synapses)", cs === EXPECTED.connections_synapse_sum, String(cs));
  const gc = engine.group_by("connections", 0, 2);
  let hub = -1, hubSum = -1, hubCount = 0;
  for (let i = 0; i < gc.keys.length; i++) if (gc.sums[i] > hubSum) { hubSum = gc.sums[i]; hub = gc.keys[i]; hubCount = gc.counts[i]; }
  check("hub neuron (max out-synapses)",
    hub === EXPECTED.hub.neuron_idx && hubSum === EXPECTED.hub.out_synapses && hubCount === EXPECTED.hub.out_partners,
    `idx ${hub}, ${hubCount} partners, ${hubSum} synapses`);

  // ---- timings (the numbers quoted on the player page) ----------------------
  const median = (xs) => { const s = [...xs].sort((a, b) => a - b); return s[Math.floor(s.length / 2)]; };
  const timeIt = (fn, runs = 15) => { fn(); const ts = []; for (let i = 0; i < runs; i++) { const t0 = performance.now(); fn(); ts.push(performance.now() - t0); } return +median(ts).toFixed(3); };
  console.log(`TIMING load+verify (HTTP, this machine): ${run1.loadMs.toFixed(0)} ms for ${run1.manifest.total_bytes.toLocaleString("en-US")} B snapshot (${run1.tiles} tiles)`);
  console.log(`TIMING group_by neurons.super_class: ${timeIt(() => engine.group_by("neurons", 4, 0))} ms (median of 15)`);
  console.log(`TIMING group_by connections.pre_idx (hub scan): ${timeIt(() => engine.group_by("connections", 0, 2))} ms (median of 15)`);
  engine.build_pk_index("connections", 0);
  console.log(`TIMING hub PK lookup (range_count_sum): ${timeIt(() => engine.range_count_sum("connections", EXPECTED.hub.neuron_idx, EXPECTED.hub.neuron_idx + 1, 2))} ms (median of 15)`);
} finally {
  server.close();
}

console.log(failures === 0 ? "\nALL CHECKS PASS" : `\n${failures} CHECK(S) FAILED`);
process.exit(failures === 0 ? 0 : 1);
