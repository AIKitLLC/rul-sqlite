import init, { Engine } from "./engine/rul_sqlite_wasm.js";

// Extension mode: the seed peer is the AI Kit Pages site (HTTPS).
const SEED_BASE = "https://aikitllc.github.io/rul-sqlite/magnet/";

const $ = id => document.getElementById(id);
const blake3hex = async (u8) => await window.hashwasm.blake3(u8, 256);

// Reference results, keyed by manifest xt hash (recorded 2026-12-09 run).
const REFERENCE = {
  "57c3ad1d80a7cd59603164605fd5cebb7dab837034bd2738f8d229b4a61e9d42": {
    rows: 100000, epoch: 2, tiles: 13,
    q1_count: 100000, q1_sum: 500508033,
    checksum: "14529752754679203314",
    q5: [[0,6159,31093838],[1,6147,30809827],[2,6186,30875704],[3,6285,31021894],
         [4,6367,31707667],[5,6314,31688293],[6,6202,31610090],[7,6319,31649181],
         [8,6345,31565654],[9,6242,31770852],[10,6252,31178898],[11,6236,30994024],
         [12,6155,30587483],[13,6244,31009307],[14,6340,31746130],[15,6207,31199191]],
  }
};

function status(msg) { $("status").textContent = msg; }
function setRes(id, ok) {
  const el = $(id);
  el.innerHTML = ok === null ? "—" : (ok ? '<span class="pass">PASS</span>' : '<span class="fail">FAIL</span>');
}
function pctDecode(s) {
  const out = [];
  for (let i = 0; i < s.length; i++) {
    if (s[i] === "%" && i + 2 < s.length) { out.push(parseInt(s.slice(i + 1, i + 3), 16)); i += 2; }
    else out.push(s.charCodeAt(i));
  }
  return new TextDecoder().decode(new Uint8Array(out));
}
function parseMagnet(link) {
  const q = link.trim().replace(/^magnet:\?/, "");
  const p = {};
  for (const pair of q.split("&")) {
    const i = pair.indexOf("=");
    if (i < 0) continue;
    p[pair.slice(0, i)] = pctDecode(pair.slice(i + 1));
  }
  if (!p.xt || !p.xt.startsWith("urn:blake3:")) throw new Error("link has no xt=urn:blake3: parameter");
  return { hash: p.xt.slice("urn:blake3:".length), dn: p.dn || "", epoch: p.epoch || "?",
           rows: p.rows || "?", bytes: p.bytes || "?", ticket: p.ticket || null };
}

// ---------------- IndexedDB tile/snapshot cache (keyed by xt) --------------
function idbOpen() {
  return new Promise((res, rej) => {
    const rq = indexedDB.open("rulite-magnet", 1);
    rq.onupgradeneeded = () => rq.result.createObjectStore("snapshots");
    rq.onsuccess = () => res(rq.result);
    rq.onerror = () => rej(rq.error);
  });
}
async function cacheGet(xt) {
  try {
    const db = await idbOpen();
    return await new Promise((res, rej) => {
      const rq = db.transaction("snapshots").objectStore("snapshots").get(xt);
      rq.onsuccess = () => res(rq.result || null);
      rq.onerror = () => rej(rq.error);
    });
  } catch { return null; }
}
async function cachePut(xt, record) {
  try {
    const db = await idbOpen();
    await new Promise((res, rej) => {
      const rq = db.transaction("snapshots", "readwrite").objectStore("snapshots").put(record, xt);
      rq.onsuccess = () => res();
      rq.onerror = () => rej(rq.error);
    });
  } catch { /* cache is best-effort */ }
}
async function cacheClear() {
  try {
    const db = await idbOpen();
    await new Promise((res, rej) => {
      const rq = db.transaction("snapshots", "readwrite").objectStore("snapshots").clear();
      rq.onsuccess = () => res();
      rq.onerror = () => rej(rq.error);
    });
  } catch { /* ignore */ }
}

// ---------------- snapshot parsing (rulite-store raw f64 columns) ----------
// Raw column file: u64 LE row count + rows * f64 LE. (enc flag 0 in MANIFEST.)
function parseRawColumn(u8) {
  const dv = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
  const rows = Number(dv.getBigUint64(0, true));
  if (u8.byteLength !== 8 + rows * 8) throw new Error(`column file size ${u8.byteLength} != 8 + ${rows}*8`);
  const out = new Float64Array(rows);
  for (let i = 0; i < rows; i++) out[i] = dv.getFloat64(8 + i * 8, true);
  return out;
}
// Store table checksum: FNV-1a 64 over, per column in order, each value's
// f64 bits as LE bytes (crates/store/src/lib.rs `Table::checksum`).
function tableChecksum(columns) {
  let h = 0xcbf29ce484222325n;
  const prime = 0x100000001b3n, mask = (1n << 64n) - 1n;
  const dv = new DataView(new ArrayBuffer(8));
  for (const col of columns) {
    for (let i = 0; i < col.length; i++) {
      dv.setFloat64(0, col[i], true);
      for (let b = 0; b < 8; b++) { h ^= BigInt(dv.getUint8(b)); h = (h * prime) & mask; }
    }
  }
  return h.toString();
}

// ---------------- main flow -------------------------------------------------
let engineReady = null;
async function loadSnapshot() {
  const btn = $("btn-load");
  btn.disabled = true;
  $("verdict").textContent = "—";
  try {
    const mag = parseMagnet($("magnet").value);
    $("meta").textContent =
      `link: xt=${mag.hash}\n      dn=${mag.dn} epoch=${mag.epoch} rows=${mag.rows} bytes=${mag.bytes}\n` +
      `      ticket: ${mag.ticket ? "present — IGNORED in web mode (Iroh transport only)" : "absent (fine for web mode)"}`;
    const ref = REFERENCE[mag.hash] || null;

    // 1) snapshot bytes: local cache first, else HTTPS seed peer.
    let record = await cacheGet(mag.hash);
    let fromCache = !!record;
    if (!record) {
      status("fetching manifest from seed peer (AI Kit Pages, over HTTPS)…");
      const mresp = await fetch(SEED_BASE + "seed/manifest.json");
      if (!mresp.ok) throw new Error(`manifest fetch failed: HTTP ${mresp.status}`);
      const mbytes = new Uint8Array(await mresp.arrayBuffer());

      // 2) verify manifest hash BEFORE trusting its contents.
      const mhash = await blake3hex(mbytes);
      $("v-manifest-got").textContent = mhash.slice(0, 16) + "…";
      $("v-manifest-exp").textContent = mag.hash.slice(0, 16) + "…";
      const mok = mhash === mag.hash;
      setRes("v-manifest-res", mok);
      if (!mok) throw new Error(`manifest BLAKE3 ${mhash} != link xt ${mag.hash} — refusing to trust it`);
      const manifest = JSON.parse(new TextDecoder().decode(mbytes));
      if (manifest.format !== "rulite-magnet/1") throw new Error(`unknown format ${manifest.format}`);

      // 3) tiles: fetch by hash, verify EVERY tile, reassemble files.
      const totalTiles = manifest.files.reduce((n, f) => n + f.tiles.length, 0);
      const grid = $("tiles"); grid.innerHTML = "";
      const cells = [];
      for (let i = 0; i < totalTiles; i++) {
        const d = document.createElement("div"); d.className = "tile"; d.textContent = i + 1;
        grid.appendChild(d); cells.push(d);
      }
      let ti = 0, verifiedBytes = 0;
      const files = {}; // name -> Uint8Array, MANIFEST written last (store publish order)
      const ordered = [...manifest.files.filter(f => f.name !== "MANIFEST"),
                         ...manifest.files.filter(f => f.name === "MANIFEST")];
      for (const f of ordered) {
        const parts = [];
        for (const t of f.tiles) {
          const tresp = await fetch(SEED_BASE + `seed/tiles/${t.hash}`);
          if (!tresp.ok) throw new Error(`tile ${t.hash.slice(0, 12)}… fetch failed: HTTP ${tresp.status}`);
          const tb = new Uint8Array(await tresp.arrayBuffer());
          const th = await blake3hex(tb);
          if (th !== t.hash || tb.length !== t.size) {
            cells[ti].className = "tile bad";
            throw new Error(`tile ${ti + 1} verification FAILED (hash ${th.slice(0, 12)}…, ${tb.length} B)`);
          }
          cells[ti].className = "tile done";
          ti++; verifiedBytes += tb.length;
          status(`tiles verified: ${ti}/${totalTiles} — ${f.name} (${verifiedBytes.toLocaleString()} B so far)`);
          parts.push(tb);
        }
        const data = new Uint8Array(f.size);
        let off = 0; for (const p of parts) { data.set(p, off); off += p.length; }
        const fh = await blake3hex(data);
        if (fh !== f.blake3) throw new Error(`file ${f.name} BLAKE3 mismatch after reassembly`);
        files[f.name] = data;
      }
      $("v-tiles-got").textContent = `${totalTiles} tiles, all verified`;
      setRes("v-tiles-res", true);
      record = { manifest: mbytes, files };
      await cachePut(mag.hash, record);
      status(`snapshot reassembled & cached locally (${manifest.total_bytes.toLocaleString()} B, epoch ${manifest.snapshot_epoch}). running queries…`);
    } else {
      $("v-manifest-got").textContent = mag.hash.slice(0, 16) + "… (cached)";
      $("v-manifest-exp").textContent = mag.hash.slice(0, 16) + "…";
      setRes("v-manifest-res", true);
      $("v-tiles-got").textContent = "verified at first load, served from IndexedDB";
      setRes("v-tiles-res", true);
      status("loaded from local cache (IndexedDB, keyed by xt hash) — no downloads. running queries…");
    }

    // 4) parse the store MANIFEST + raw columns out of the reassembled files.
    const storeManifest = new TextDecoder().decode(record.files["MANIFEST"]);
    const colFiles = {}; // col index -> {file, enc} from the store MANIFEST "col" lines
    for (const line of storeManifest.split("\n")) {
      const p = line.split(/\s+/);
      if (p[0] === "col") colFiles[Number(p[2])] = { file: p[4], enc: Number(p[8]) };
    }
    const colIdx = Object.keys(colFiles).map(Number).sort((a, b) => a - b);
    const columns = colIdx.map(ci => {
      const cf = colFiles[ci];
      if (cf.enc !== 0) throw new Error(`column ${ci} uses enc=${cf.enc} (compressed) — web player v1 reads raw (enc 0) columns only`);
      return parseRawColumn(record.files[cf.file]);
    });

    // 5) checksum (same FNV-1a the store computes natively).
    const ck = tableChecksum(columns);
    $("v-ck-got").textContent = ck;
    if (ref) {
      $("v-ck-exp").textContent = ref.checksum;
      setRes("v-ck-res", ck === ref.checksum);
    } else { $("v-ck-exp").textContent = "no reference"; setRes("v-ck-res", null); }

    // 6) WASM engine queries: table "events", Q1 = count_sum(amount=col 2), Q5 = group_by(category=1, amount=2).
    if (!engineReady) {
      engineReady = (async () => {
        const wasmBytes = await (await fetch(new URL("./engine/rul_sqlite_wasm_bg.wasm", import.meta.url))).arrayBuffer();
        return init(wasmBytes);
      })();
    }
    await engineReady;
    const engine = new Engine();
    engine.create_table("events");
    for (const c of columns) engine.add_column("events", c);
    const [q1count, q1sum] = engine.count_sum("events", 2);
    $("v-q1c-got").textContent = q1count.toLocaleString();
    $("v-q1s-got").textContent = q1sum.toLocaleString();
    const g = engine.group_by("events", 1, 2);
    const q5 = [];
    for (let i = 0; i < g.keys.length; i++) {
      if (!Number.isFinite(g.keys[i])) continue;
      q5.push([g.keys[i], g.counts[i], g.sums[i]]);
    }
    $("v-q5-got").textContent = `${q5.length} groups`;
    $("q5-detail").textContent = "Q5 groups (key: count, sum):\n" +
      q5.map(([k, c, s]) => `${k}: ${c.toLocaleString()}, ${s.toLocaleString()}`).join("\n");

    let exact = null;
    if (ref) {
      const q5ok = q5.length === ref.q5.length &&
        q5.every((r, i) => r[0] === ref.q5[i][0] && r[1] === ref.q5[i][1] && r[2] === ref.q5[i][2]);
      $("v-q1c-exp").textContent = ref.q1_count.toLocaleString();
      $("v-q1s-exp").textContent = ref.q1_sum.toLocaleString();
      $("v-q5-exp").textContent = `${ref.q5.length} groups`;
      setRes("v-q1c-res", q1count === ref.q1_count);
      setRes("v-q1s-res", q1sum === ref.q1_sum);
      setRes("v-q5-res", q5ok);
      exact = q1count === ref.q1_count && q1sum === ref.q1_sum && q5ok && ck === ref.checksum;
      $("verdict").innerHTML = exact
        ? '<span class="pass">VERDICT: EXACT-EQUAL</span> — hash-verified snapshot, checksum &amp; queries match the source'
        : '<span class="fail">VERDICT: MISMATCH</span> — see per-check results above';
    } else {
      $("v-q1c-exp").textContent = $("v-q1s-exp").textContent = $("v-q5-exp").textContent = "no reference";
      $("verdict").innerHTML = '<span style="color:var(--warn)">Hash chain verified</span> — no reference values for this snapshot hash';
    }
    status(`done${fromCache ? " (from local cache)" : ""}. epoch and rows are in the manifest; queries ran in the WASM engine on this machine.`);
  } catch (e) {
    status("ERROR: " + e.message);
    $("verdict").innerHTML = '<span class="fail">LOAD FAILED</span> — ';
    $("verdict").append(e.message); // text, never HTML: may quote the link or a peer's reply
  } finally {
    btn.disabled = false;
  }
}

$("btn-load").addEventListener("click", loadSnapshot);
$("btn-clear-cache").addEventListener("click", async () => { await cacheClear(); status("local cache cleared."); });