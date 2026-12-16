import init, { Engine } from "./wasm/rul_sqlite_wasm.js";

import { genColumns, timeBatches } from "./workload.mjs";

// ---------------- state ---------------------------------------------------
let engine = null; // wasm Engine with table "events" loaded
let cols = null; // {id, category, amount} Float64Arrays in JS memory
let curN = 0;
const $ = (s) => document.querySelector(s);
const status = (s) => {
  $("#status").textContent = s;
};
const sstatus = (s) => {
  $("#storage-status").textContent = s;
};
const fmt = (x) => x.toLocaleString("en-US");

function medianMs(fn) {
  fn(); // warmup
  const ts = [];
  for (let i = 0; i < 5; i++) {
    const t = performance.now();
    fn();
    ts.push(performance.now() - t);
  }
  ts.sort((a, b) => a - b);
  return ts[2];
}
function timedLookup(fn) {
  const { first, ns, calls } = timeBatches(fn, () => Math.round(performance.now() * 1e6), [0], 5, 1);
  const median = ns.sort((a, b) => a - b)[2];
  const value =
    median === 0
      ? "Below timer resolution"
      : median < 1000
        ? median.toFixed(1) + " ns"
        : (median / 1000).toFixed(2) + " µs";
  return [first[0], value + " per call (median of 5 batches × " + calls + " repeats)"];
}
function setQueryButtons(on) {
  document.querySelectorAll("[data-q]").forEach((b) => (b.disabled = !on));
  $("#btn-save").disabled = !on;
}
function rangeFor(n) {
  const lo = Math.floor(n / 2);
  return [lo, lo + Math.max(100, Math.floor(n / 1000))];
}

function loadIntoEngine(c, label) {
  engine?.free();
  engine = new Engine();
  engine.create_table("events");
  let t = performance.now();
  engine.add_column("events", c.id);
  engine.add_column("events", c.category);
  engine.add_column("events", c.amount);
  const loadMs = performance.now() - t;
  t = performance.now();
  engine.build_pk_index("events", 0);
  const idxMs = performance.now() - t;
  cols = c;
  curN = c.id.length;
  $("#rowsel").value = String(curN);
  const [lo, hi] = rangeFor(curN);
  $("#q3-lo").textContent = fmt(lo);
  $("#q3-hi").textContent = fmt(hi);
  $("#q4-id").value = Math.floor(curN * 0.731947);
  setQueryButtons(true);
  status(
    `${label}: ${fmt(curN)} rows loaded into WASM engine in ${loadMs.toFixed(1)} ms; ` +
      `PK index built in ${idxMs.toFixed(1)} ms. Ready — run the queries below.`,
  );
  checkQ1 = checkQ5 = null;
  for (let i = 1; i <= 5; i++) $("#r-q" + i).textContent = "—";
  $("#r-q5js").textContent = "";
  $("#q5-chart").innerHTML = "";
  $("#r-check").textContent = "Run Q1 and Q5 to verify";
}

// ---------------- IndexedDB storage ---------------------------------------
// DB "rul-sqlite-demo", store "kv": keys id/category/amount hold the raw
// ArrayBuffers of the Float64Array columns; key "meta" holds
// {n, bytes, savedAt}. Load reconstructs the arrays from the buffers —
// no regeneration anywhere on the load path.
function idbOpen() {
  return new Promise((res, rej) => {
    const rq = indexedDB.open("rul-sqlite-demo", 1);
    rq.onupgradeneeded = () => rq.result.createObjectStore("kv");
    rq.onsuccess = () => res(rq.result);
    rq.onerror = () => rej(rq.error);
  });
}

// Store all three buffers and metadata in the same transaction.
// A failed write must leave the previous dataset readable.
const keys = ["id", "category", "amount", "meta"];
async function storage(op, values) {
  const db = await idbOpen();
  try {
    return await new Promise((resolve, reject) => {
      const tx = db.transaction("kv", op === "get" || op === "meta" ? "readonly" : "readwrite");
      tx.onabort = () => reject(tx.error || Error("Local transaction cancelled"));
      const store = tx.objectStore("kv");
      const requests = (op === "meta" ? ["meta"] : keys).map((key, i) =>
        op === "delete" ? store.delete(key) : op === "put" ? store.put(values[i], key) : store.get(key),
      );
      tx.oncomplete = () => resolve(requests.map((r) => r.result));
    });
  } finally {
    db.close();
  }
}

async function refreshStorageStatus() {
  const [meta] = await storage("meta");
  sstatus(
    meta
      ? fmt(meta.n) +
          " rows saved locally · " +
          fmt(meta.bytes) +
          " bytes · " +
          new Date(meta.savedAt).toLocaleString()
      : "No data saved. Use Save locally to keep these columns in IndexedDB.",
  );
  $("#btn-load").disabled = $("#btn-clear").disabled = !meta;
}
let ready;
function prepare() {
  ready ??= init()
    .then(() => {
      $("#btn-gen").disabled = false;
      status("Ready. Generate data or restore a saved dataset.");
      return refreshStorageStatus().catch((e) => sstatus("Local storage unavailable. " + e.message));
    })
    .catch((e) => {
      status("WASM unavailable. Reload to retry. " + e.message);
      ready = null;
    });
}
$("#demo").addEventListener("toggle", () => {
  if ($("#demo").open) prepare();
});
if ($("#demo").open) prepare();
async function action(fn) {
  const buttons = [...document.querySelectorAll("#demo button")];
  const controls = buttons.map((b) => b.disabled);
  buttons.forEach((b) => (b.disabled = true));
  try {
    await fn();
  } catch (error) {
    status("Could not complete the operation. " + error.message);
    buttons.forEach((b, i) => (b.disabled = controls[i]));
    return;
  }
  $("#btn-gen").disabled = false;
  setQueryButtons(!!cols);
  await refreshStorageStatus().catch((e) => sstatus("Local storage unavailable. " + e.message));
}
$("#btn-gen").onclick = () =>
  action(async () => {
    const n = Number($("#rowsel").value);
    status("Generating " + fmt(n) + " rows…");
    await new Promise((resolve) => setTimeout(resolve, 30));
    loadIntoEngine(genColumns(n), "Generated");
  });
$("#btn-save").onclick = () =>
  action(async () => {
    const bytes = cols.id.byteLength + cols.category.byteLength + cols.amount.byteLength;
    await storage("put", [
      cols.id.buffer,
      cols.category.buffer,
      cols.amount.buffer,
      { n: curN, bytes, savedAt: Date.now() },
    ]);
    status("Saved " + fmt(curN) + " rows to IndexedDB.");
  });
$("#btn-load").onclick = () =>
  action(async () => {
    const [id, category, amount, meta] = await storage("get");
    if (
      !meta ||
      ![100000, 1000000].includes(meta.n) ||
      ![id, category, amount].every((x) => x instanceof ArrayBuffer && x.byteLength === meta.n * 8)
    )
      throw Error("Saved data is incomplete. Generate a fresh dataset.");
    $("#rowsel").value = String(meta.n);
    loadIntoEngine(
      { id: new Float64Array(id), category: new Float64Array(category), amount: new Float64Array(amount) },
      "Restored from IndexedDB",
    );
  });
$("#btn-clear").onclick = () => {
  if (confirm("Delete the saved copy in this browser?"))
    action(async () => {
      await storage("delete");
      status("Deleted the saved copy.");
    });
};
// ---------------- queries ---------------------------------------------------
function jsRef() {
  // independent plain-JS references over the same arrays
  let sum = 0;
  for (let i = 0; i < curN; i++) sum += cols.amount[i];
  return sum;
}
function jsGroups() {
  const counts = new Float64Array(16),
    sums = new Float64Array(16);
  for (let i = 0; i < curN; i++) {
    const c = cols.category[i];
    counts[c]++;
    sums[c] += cols.amount[i];
  }
  return { counts, sums };
}

function groupsMatch(groups, ref) {
  return (
    groups.length === ref.counts.length &&
    new Set(groups.map((g) => g.k)).size === groups.length &&
    groups.every(({ k, c, s }) => Number.isInteger(k) && c === ref.counts[k] && s === ref.sums[k])
  );
}

let checkQ1 = null,
  checkQ5 = null;
function updateCheck() {
  if (checkQ1 === null || checkQ5 === null) return;
  const parts = [];
  parts.push(`Q1 sum vs JS reference: ${checkQ1 ? "PASS" : "FAIL"}`);
  parts.push(`Q5 count and sum for each category vs JS reference: ${checkQ5 ? "PASS" : "FAIL"}`);
  $("#r-check").innerHTML = parts
    .map((p) => `<span class="${p.includes("PASS") ? "pass" : "fail"}">${p}</span>`)
    .join("\n");
}

const handlers = {
  q1() {
    let out;
    const ms = medianMs(() => {
      out = engine.count_sum("events", 2);
    });
    $("#r-q1").textContent =
      `count = ${fmt(out[0])}\nsum(amount) = ${fmt(out[1])}\nmedian ${ms.toFixed(3)} ms`;
    checkQ1 = out[1] === jsRef() && out[0] === curN;
    updateCheck();
  },
  q1js() {
    let cnt = 0,
      sum = 0;
    const ms = medianMs(() => {
      cnt = 0;
      sum = 0;
      for (let i = 0; i < curN; i++) {
        cnt++;
        sum += cols.amount[i];
      }
    });
    $("#r-q1").textContent =
      `plain JS: count = ${fmt(cnt)}\nsum(amount) = ${fmt(sum)}\nmedian ${ms.toFixed(3)} ms`;
  },
  q2() {
    let out;
    const ms = medianMs(() => {
      out = engine.filter_count_sum("events", 2, "gt", 9900, 2);
    });
    $("#r-q2").textContent =
      `count = ${fmt(out[0])}\nsum(amount) = ${fmt(out[1])}\nmedian ${ms.toFixed(3)} ms`;
  },
  q3() {
    const [lo, hi] = rangeFor(curN);
    const [out, timing] = timedLookup(() => engine.range_count_sum("events", lo, hi, 2));
    $("#r-q3").textContent = `count = ${fmt(out[0])}\nsum(amount) = ${fmt(out[1])}\n${timing}`;
  },
  q4() {
    const idWanted = $("#q4-id").valueAsNumber;
    if (!Number.isSafeInteger(idWanted) || idWanted < 0 || idWanted >= curN) {
      $("#r-q4").textContent = "Enter a whole number from 0 to " + fmt(curN - 1) + ".";
      return;
    }
    const [v, timing] = timedLookup(() => engine.point("events", idWanted, 2));
    const ref = idWanted >= 0 && idWanted < curN ? cols.amount[idWanted] : NaN;
    const ok = (Number.isNaN(v) && Number.isNaN(ref)) || v === ref;
    $("#r-q4").innerHTML =
      `amount(id=${fmt(idWanted)}) = ${Number.isNaN(v) ? "not found (NaN)" : fmt(v)}\n${timing} · JS reference: ${Number.isNaN(ref) ? "not found" : fmt(ref)} · <span class="${ok ? "pass" : "fail"}">${ok ? "MATCH" : "MISMATCH"}</span>`;
  },
  q5() {
    let g;
    const ms = medianMs(() => {
      g = engine.group_by("events", 1, 2);
    });
    const rows = [];
    const groups = [];
    for (let i = 0; i < g.keys.length; i++) {
      if (!Number.isFinite(g.keys[i]) || !Number.isFinite(g.counts[i]) || !Number.isFinite(g.sums[i]))
        continue;
      groups.push({ k: g.keys[i], c: g.counts[i], s: g.sums[i] });
    }
    for (const gr of groups) {
      rows.push(`cat ${gr.k}: count=${fmt(gr.c)} sum=${fmt(gr.s)}`);
    }
    $("#r-q5").textContent =
      `WASM: ${groups.length} groups in median ${ms.toFixed(3)} ms\n` + rows.join("\n");
    const max = Math.max(...groups.map((gr) => gr.s));
    $("#q5-chart").innerHTML = groups
      .map(
        (gr) =>
          `<div class="bar-row"><span class="lab">cat ${gr.k} · ${fmt(gr.c)}</span>` +
          `<div class="bar" style="width:${Math.max(2, (gr.s / max) * 55)}%"></div>` +
          `<span class="val">${fmt(gr.s)}</span></div>`,
      )
      .join("");
    checkQ5 = groupsMatch(groups, jsGroups());
    updateCheck();
  },
  q5js() {
    let ref;
    const ms = medianMs(() => {
      ref = jsGroups();
    });
    const tot = ref.sums.reduce((sum, value) => sum + value, 0);
    $("#r-q5js").textContent = `plain JS: 16 groups, Σ sums = ${fmt(tot)}\nmedian ${ms.toFixed(3)} ms`;
  },
};
document.querySelectorAll("[data-q]").forEach((b) =>
  b.addEventListener("click", () => {
    try {
      handlers[b.dataset.q]();
    } catch (e) {
      status("error: " + e.message);
    }
  }),
);
