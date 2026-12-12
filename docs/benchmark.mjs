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
      value.textContent = (ratio === 1 ? "1.00" : ratio.toFixed(2) === "1.00" ?
        (ratio > 1 ? ">1.00" : "<1.00") : ratio.toFixed(2) === "0.00" ? "<0.01" : ratio.toFixed(2)) + "×";
      const rival = document.createElement("small");
      rival.textContent = names.join(" / ");
      cell.append(value, document.createElement("br"), rival);
    }
  }
  return table;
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
