import {runWasm} from "./workload.mjs";

const labels = ["Q1 · Full scan", "Q2 · Filter", "Q3 · Range", "Q4 · Point", "Q5 · Group"];
const $ = selector => document.querySelector(selector);
const names = ["rul-sqlite", "SQLite", "DuckDB memory t1", "DuckDB memory t4",
  "DuckDB Parquet t1", "DuckDB Parquet t4", "Polars Parquet t1", "Polars Parquet t4", "WASM (Node.js)"];

const median = values => [...values].sort((a,b) => a-b)[7];

export function vsBest(native, query) {
  const rivals = Object.entries(native).filter(([name]) => name !== "rul-sqlite");
  const best = Math.min(...rivals.map(([, samples]) => median(samples[query])));
  const winners = rivals.filter(([, samples]) => median(samples[query]) === best);
  return {ratio: best / median(native["rul-sqlite"][query]), names: winners.map(([name]) => name)};
}

export function vsLowestResource(resources, metric) {
  const rivals = Object.entries(resources).filter(
    ([name]) => name !== "rul-sqlite" && name !== "WASM (Node.js)"
  );
  const best = Math.min(...rivals.map(([, r]) => r[metric]));
  const winners = rivals.filter(([, r]) => r[metric] === best);
  return {ratio: best / resources["rul-sqlite"][metric], names: winners.map(([name]) => name)};
}

function fmtRatio(ratio) {
  return (ratio === 1 ? "1.00" : ratio.toFixed(2) === "1.00" ?
    (ratio > 1 ? ">1.00" : "<1.00") : ratio.toFixed(2) === "0.00" ? "<0.01" : ratio.toFixed(2)) + "×";
}

function fmtBytes(bytes) {
  if (bytes >= 1024 * 1024) return (bytes / (1024 * 1024)).toFixed(2) + " MiB";
  if (bytes >= 1024) return (bytes / 1024).toFixed(1) + " KiB";
  return bytes + " B";
}

function fmtDurationMS(ms) {
  return ms >= 1000 ? (ms / 1000).toFixed(2) + " s" : ms.toFixed(1) + " ms";
}

function table(dataset, compare = false) {
  const table = document.createElement("table");
  const head = table.createTHead().insertRow();
  for (const label of ["Execution", ...labels]) {
    const th = document.createElement("th");
    th.textContent = label;
    head.append(th);
  }
  const body = table.createTBody();
  for (const [name, samples] of Object.entries(dataset)) {
    const row = body.insertRow();
    row.insertCell().textContent = name;
    for (let i = 1; i <= 5; i++) {
      const values = samples["Q"+i];
      const ns = median(values);
      const cell = row.insertCell();
      cell.className = "num";
      cell.textContent = ns === 0 ? "Below timer resolution" :
        ns < 1000 ? ns.toFixed(1)+" ns" : ns < 1e6 ? (ns/1e3).toFixed(2)+" µs" : (ns/1e6).toFixed(3)+" ms";
      cell.title = "Samples in ns: " + values.join(", ");
    }
  }
  if (compare) {
    const row = table.createTFoot().insertRow();
    const label = document.createElement("th");
    label.scope = "row";
    label.textContent = "rul-sqlite vs best";
    row.append(label);
    for (let i = 1; i <= labels.length; i++) {
      const {ratio, names} = vsBest(dataset, "Q"+i);
      const cell = row.insertCell();
      cell.className = "num";
      const value = document.createElement("strong");
      value.textContent = fmtRatio(ratio);
      const rival = document.createElement("small");
      rival.textContent = names.join(" / ");
      cell.append(value, document.createElement("br"), rival);
    }
  }
  return table;
}

function resourceTable(resources) {
  const tbl = document.createElement("table");
  const head = tbl.createTHead().insertRow();
  for (const [label, isNum] of [
    ["Execution", false],
    ["Avg RAM", true],
    ["Peak RAM", true],
    ["Avg CPU", true],
    ["CPU time", true],
    ["Disk (1M rows)", true],
  ]) {
    const th = document.createElement("th");
    if (isNum) th.className = "num";
    th.textContent = label;
    head.append(th);
  }
  const body = tbl.createTBody();
  for (const [name, r] of Object.entries(resources)) {
    const row = body.insertRow();
    row.insertCell().textContent = name;

    const avgRam = row.insertCell();
    avgRam.className = "num";
    avgRam.textContent = fmtBytes(r.avgRSSBytes);
    avgRam.title = `Mean of ${r.rssSamples} RSS sample(s): ${r.avgRSSBytes.toLocaleString("en-US")} bytes`;

    const peakRam = row.insertCell();
    peakRam.className = "num";
    peakRam.textContent = fmtBytes(r.peakRSSBytes);
    peakRam.title = `Kernel peak RSS: ${r.peakRSSBytes.toLocaleString("en-US")} bytes`;

    const avgCpu = row.insertCell();
    avgCpu.className = "num";
    avgCpu.textContent = r.avgCPUPct.toFixed(1) + "%";
    avgCpu.title = `CPU ${r.cpuMS.toFixed(2)} ms / wall ${r.wallMS.toFixed(2)} ms`;

    const cpuTime = row.insertCell();
    cpuTime.className = "num";
    cpuTime.textContent = fmtDurationMS(r.cpuMS);
    cpuTime.title = `User + system CPU time across isolated run (wall ${fmtDurationMS(r.wallMS)})`;

    const disk = row.insertCell();
    disk.className = "num";
    const diskVal = document.createElement("span");
    diskVal.textContent = fmtBytes(r.diskBytes);
    const kind = document.createElement("small");
    kind.style.color = "var(--mut)";
    kind.textContent = r.diskKind;
    disk.append(diskVal, document.createElement("br"), kind);
    disk.title = `${r.diskKind}: ${r.diskBytes.toLocaleString("en-US")} bytes`;
  }

  const foot = tbl.createTFoot();
  const addFoot = (labelText, ratioFor) => {
    const row = foot.insertRow();
    const label = document.createElement("th");
    label.scope = "row";
    label.textContent = labelText;
    row.append(label);
    for (const metric of ["avgRSSBytes", "peakRSSBytes", null, "cpuMS", "diskBytes"]) {
      const cell = row.insertCell();
      cell.className = "num";
      if (!metric) {
        cell.textContent = "—";
        continue;
      }
      const {ratio, sub} = ratioFor(metric);
      const strong = document.createElement("strong");
      strong.textContent = fmtRatio(ratio);
      cell.append(strong);
      if (sub) {
        const note = document.createElement("small");
        note.textContent = sub;
        cell.append(document.createElement("br"), note);
      }
    }
  };
  if (resources["rul-sqlite"] && resources["SQLite"]) {
    addFoot("rul-sqlite vs SQLite", metric => ({
      ratio: resources["SQLite"][metric] / resources["rul-sqlite"][metric],
      sub: "SQLite",
    }));
    addFoot("rul-sqlite vs best", metric => {
      const {ratio, names: winners} = vsLowestResource(resources, metric);
      return {ratio, sub: winners.join(" / ")};
    });
  }
  return tbl;
}

function validateResources(resources) {
  if (!resources || typeof resources !== "object") return null;
  const out = {};
  for (const name of names) {
    const r = resources[name];
    if (!r || typeof r !== "object") throw Error("Missing resource metrics for " + name);
    for (const k of ["avgRSSBytes", "peakRSSBytes", "rssSamples", "diskBytes"]) {
      if (!Number.isSafeInteger(r[k]) || r[k] <= 0) throw Error(`Invalid ${k} for ${name}`);
    }
    if (r.avgRSSBytes > r.peakRSSBytes) throw Error("avgRSSBytes exceeds peakRSSBytes for " + name);
    for (const k of ["avgCPUPct", "cpuMS", "wallMS"]) {
      if (typeof r[k] !== "number" || !Number.isFinite(r[k]) || r[k] < 0 || (k === "wallMS" && r[k] <= 0)) {
        throw Error(`Invalid ${k} for ${name}`);
      }
    }
    if (typeof r.diskKind !== "string" || !r.diskKind.trim()) throw Error("Invalid diskKind for " + name);
    out[name] = r;
  }
  return out;
}

export async function showMeasurements() {
  try {
    const response = await fetch("./benchmark.json", {cache:"no-cache"});
    if (!response.ok) throw Error("Missing measurement file");
    const data = await response.json();
    if (data.schema !== 1 || data.rows !== 1e6 || data.warmups !== 3) throw Error("Unknown benchmark protocol");
    const native = {}, wasm = {};
    for (const name of names) {
      const samples = data.samplesNS[name];
      for (let i = 1; i <= 5; i++) {
        const values = samples["Q"+i];
        if (!Array.isArray(values) || values.length !== 15 ||
            !values.every(x => Number.isSafeInteger(x) && x > 0)) throw Error("Incomplete samples for " + name);
      }
      (name === "WASM (Node.js)" ? wasm : native)[name] = samples;
    }
    const resources = validateResources(data.resources);
    const v = data.versions;
    $("#measured").textContent = [data.startedUTC, data.cpu, data.os, "1 min load "+data.load1m.toFixed(1)+" / "+data.logicalCPUs+" logical CPUs", v.Rust,
      "SQLite "+v.SQLite, "DuckDB "+v.DuckDB, "Polars "+v.Polars, "Python "+v.Python].join(" · ");
    if (/^[a-f0-9]{40}$/.test(data.revision)) {
      const source = document.createElement("a");
      source.href = "https://github.com/AIKitLLC/rul-sqlite/commit/"+data.revision;
      source.textContent = data.revision.slice(0, 8);
      $("#measured").append(" · Source ", source);
    }
    $("#native-table").replaceChildren(table(native, true));
    const resMount = $("#resource-table");
    if (resMount) {
      if (resources) {
        resMount.replaceChildren(resourceTable(resources));
      } else {
        resMount.textContent = "Resource metrics not recorded in this snapshot.";
      }
    }
    $("#wasm-version").textContent = "Recorded with Node.js "+v.Node+" on the same machine. Module SHA-256 "+data.wasmSHA256;
    $("#node-table").replaceChildren(table(wasm));
    return data;
  } catch (err) {
    $("#measured").textContent = "Benchmark unavailable. " + err.message;
    return null;
  }
}

export function enableLive(Engine, data) {
  if (!data) return;
  const button = $("#run-all");
  const status = $("#live-status");
  button.disabled = false;
  button.onclick = async () => {
    button.disabled = true;
    const download = $("#download-run");
    if (download.href) URL.revokeObjectURL(download.href);
    download.hidden = true;
    status.textContent = "Generating one million rows and running WebAssembly…";
    $("#browser-table").replaceChildren();
    try {
      await new Promise(resolve => setTimeout(resolve, 50));
      const rows = runWasm(Engine, () => Math.round(performance.now()*1e6), data);
      const samples = {}, batches = {};
      rows.forEach(({ns,results}, i) => {
        const q = "Q"+(i+1), want = data.expected[q];
        if (results.length !== 15 || results.some((result,j) =>
          JSON.stringify(result) !== JSON.stringify(i === 3 ? [want[j]] : want))) {
          throw Error(q+" result mismatch");
        }
        samples[q] = ns;
        const {calls, elapsedNS} = rows[i];
        if (calls) batches[q] = {callsPerSample:calls, elapsedNS};
      });
      const report = {
        runtime: "WebAssembly in browser", measuredUTC: new Date().toISOString(),
        rows: data.rows, seed: data.seed, keys: data.keys, warmups: data.warmups,
        expected: data.expected, samplesNS: samples, batches,
        method: "Q3 and Q4 use elapsedNS / callsPerSample. Q4 cycles all 15 keys, rotating by one key per sample.",
        timer: "performance.now() rounded to ns. Zero means below clock resolution."
      };
      download.href = URL.createObjectURL(new Blob([JSON.stringify(report, null, 2)], {type:"application/json"}));
      download.hidden = false;
      $("#browser-table").replaceChildren(table({"WASM (this browser)":samples}));
      status.textContent = "All 75 results matched the reference. Measured locally at "+new Date().toLocaleTimeString()+
        ". Calls per sample: Q3 × "+batches.Q3.callsPerSample+", Q4 × "+batches.Q4.callsPerSample+".";
    } catch (err) {
      status.textContent = "No results published. "+err.message;
    } finally {
      button.disabled = false;
    }
  };
}
