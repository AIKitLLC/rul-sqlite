#!/usr/bin/env node
// Gate check for the magnet player seed (no browser needed).
//
//   node docs/magnet/verify-seed.mjs [original-store-dir]
//
// 1. Serves docs/ over a local static HTTP server.
// 2. Fetches seed/manifest.json + every tile over HTTP, verifies the
//    manifest BLAKE3 == the magnet link's xt, verifies every tile's
//    BLAKE3 + size, and every reassembled file's BLAKE3.
// 3. If [original-store-dir] is given (the rulite-store directory the
//    seed was published from, e.g. the magnet-rulite publish --store-dir),
//    byte-compares every reassembled file against the original.
// 4. Loads the reassembled raw columns into the shipped WASM engine
//    (docs/wasm, web target initialised with the .wasm bytes) and checks
//    Q1 / Q5 / table checksum against the recorded reference values.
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

const XT = "57c3ad1d80a7cd59603164605fd5cebb7dab837034bd2738f8d229b4a61e9d42";
const EXPECTED = {
  q1_count: 100000, q1_sum: 500508033, checksum: "14529752754679203314",
  q5: [[0,6159,31093838],[1,6147,30809827],[2,6186,30875704],[3,6285,31021894],
       [4,6367,31707667],[5,6314,31688293],[6,6202,31610090],[7,6319,31649181],
       [8,6345,31565654],[9,6242,31770852],[10,6252,31178898],[11,6236,30994024],
       [12,6155,30587483],[13,6244,31009307],[14,6340,31746130],[15,6207,31199191]],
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

try {
  // ---- manifest + tiles ----------------------------------------------------
  const mbytes = await get("/magnet/seed/manifest.json");
  const mhash = await blake3hex(mbytes);
  check("manifest BLAKE3 == magnet xt", mhash === XT, mhash);
  const manifest = JSON.parse(Buffer.from(mbytes).toString("utf8"));
  check("manifest format", manifest.format === "rulite-magnet/1", manifest.format);

  const files = {};
  let tiles = 0;
  for (const f of manifest.files) {
    const parts = [];
    for (const t of f.tiles) {
      const tb = await get(`/magnet/seed/tiles/${t.hash}`);
      const th = await blake3hex(tb);
      if (th !== t.hash || tb.length !== t.size) {
        check(`tile ${t.hash.slice(0, 12)}…`, false, `hash=${th} size=${tb.length}`);
        throw new Error("tile verification failed");
      }
      tiles++; parts.push(tb);
    }
    const data = Buffer.concat(parts.map(p => Buffer.from(p)));
    const fh = await blake3hex(data);
    check(`file ${f.name} reassembled BLAKE3`, fh === f.blake3 && data.length === f.size,
          `${data.length} B`);
    files[f.name] = data;
  }
  check("all tiles verified", tiles === 13, `${tiles} tiles`);

  // ---- byte-compare against the prototype's original store -----------------
  const origDir = process.argv[2];
  if (origDir) {
    for (const name of Object.keys(files)) {
      const orig = fs.readFileSync(path.join(origDir, name));
      check(`byte-identical to original: ${name}`, Buffer.from(files[name]).equals(orig),
            `${orig.length} B`);
    }
  } else {
    console.log("SKIP  byte-compare (no original store dir argument given)");
  }

  // ---- WASM engine queries --------------------------------------------------
  const colFiles = {};
  for (const line of Buffer.from(files["MANIFEST"]).toString("utf8").split("\n")) {
    const p = line.split(/\s+/);
    if (p[0] === "col") colFiles[Number(p[2])] = { file: p[4], enc: Number(p[8]) };
  }
  const parseRaw = (u8) => {
    const dv = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
    const rows = Number(dv.getBigUint64(0, true));
    const out = new Float64Array(rows);
    for (let i = 0; i < rows; i++) out[i] = dv.getFloat64(8 + i * 8, true);
    return out;
  };
  const columns = Object.keys(colFiles).map(Number).sort((a, b) => a - b).map(ci => {
    if (colFiles[ci].enc !== 0) throw new Error(`column ${ci} enc=${colFiles[ci].enc}, expected raw (0)`);
    return parseRaw(files[colFiles[ci].file]);
  });

  // table checksum: FNV-1a 64 over f64 LE bit patterns, column by column
  let h = 0xcbf29ce484222325n;
  const dv = new DataView(new ArrayBuffer(8));
  for (const col of columns) for (let i = 0; i < col.length; i++) {
    dv.setFloat64(0, col[i], true);
    for (let b = 0; b < 8; b++) { h ^= BigInt(dv.getUint8(b)); h = (h * 0x100000001b3n) & ((1n << 64n) - 1n); }
  }
  check("table checksum", h.toString() === EXPECTED.checksum, h.toString());

  const wasmMod = await import(pathToFileURL(path.join(docsRoot, "wasm", "rul_sqlite_wasm.js")).href);
  await wasmMod.default(fs.readFileSync(path.join(docsRoot, "wasm", "rul_sqlite_wasm_bg.wasm")));
  const engine = new wasmMod.Engine();
  engine.create_table("events");
  for (const c of columns) engine.add_column("events", c);
  const [q1c, q1s] = engine.count_sum("events", 2);
  check("Q1 count", q1c === EXPECTED.q1_count, String(q1c));
  check("Q1 sum", q1s === EXPECTED.q1_sum, String(q1s));
  const g = engine.group_by("events", 1, 2);
  const q5 = [];
  for (let i = 0; i < g.keys.length; i++)
    if (Number.isFinite(g.keys[i])) q5.push([g.keys[i], g.counts[i], g.sums[i]]);
  check("Q5 group-by", JSON.stringify(q5) === JSON.stringify(EXPECTED.q5), `${q5.length} groups`);
} finally {
  server.close();
}

console.log(failures === 0 ? "\nALL CHECKS PASS" : `\n${failures} CHECK(S) FAILED`);
process.exit(failures === 0 ? 0 : 1);
