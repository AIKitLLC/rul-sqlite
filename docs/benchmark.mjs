export const labels = ["Q1 · Full scan", "Q2 · Filter", "Q3 · Range", "Q4 · Point", "Q5 · Group"];

export const names = [
  "rul-sqlite",
  "SQLite",
  "DuckDB memory t1",
  "DuckDB memory t4",
  "DuckDB Parquet t1",
  "DuckDB Parquet t4",
  "Polars Parquet t1",
  "Polars Parquet t4",
  "WASM (Node.js)",
];

export function stat(values, kind = "median") {
  if (kind === "mean") return values.reduce((a, b) => a + b, 0) / values.length;
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  if (kind === "median") return (sorted[mid] + sorted[sorted.length - mid - 1]) / 2;
  if (kind === "min") return sorted[0];
  if (kind === "max") return sorted.at(-1);
  if (kind === "p95") return sorted[Math.ceil(sorted.length * 0.95) - 1];
  throw Error("Unknown statistic");
}

export function time(ns) {
  if (ns === 0) return "Below timer resolution";
  if (ns < 1000) return ns.toFixed(1) + " ns";
  if (ns < 1e6) return (ns / 1e3).toFixed(2) + " µs";
  return (ns / 1e6).toFixed(3) + " ms";
}

export function vsBest(native, query, kind = "median") {
  const rivals = Object.entries(native).filter(
    ([name]) => name !== "rul-sqlite" && name !== "WASM (Node.js)",
  );
  const best = Math.min(...rivals.map(([, samples]) => stat(samples[query], kind)));
  const winners = rivals.filter(([, samples]) => stat(samples[query], kind) === best);
  return { ratio: best / stat(native["rul-sqlite"][query], kind), names: winners.map(([name]) => name) };
}

export function vsLowestResource(resources, metric) {
  const rivals = Object.entries(resources).filter(
    ([name]) => name !== "rul-sqlite" && name !== "WASM (Node.js)",
  );
  const best = Math.min(...rivals.map(([, r]) => r[metric]));
  const winners = rivals.filter(([, r]) => r[metric] === best);
  return { ratio: best / resources["rul-sqlite"][metric], names: winners.map(([name]) => name) };
}

export function fmtRatio(ratio) {
  if (!Number.isFinite(ratio)) return "—";
  return (
    (ratio === 1
      ? "1.00"
      : ratio.toFixed(2) === "1.00"
        ? ratio > 1
          ? ">1.00"
          : "<1.00"
        : ratio.toFixed(2) === "0.00"
          ? "<0.01"
          : ratio.toFixed(2)) + "×"
  );
}

export function fmtBytes(bytes) {
  if (bytes >= 1024 * 1024) return (bytes / (1024 * 1024)).toFixed(2) + " MiB";
  if (bytes >= 1024) return (bytes / 1024).toFixed(1) + " KiB";
  return bytes + " B";
}

export function fmtDurationMS(ms) {
  return ms >= 1000 ? (ms / 1000).toFixed(2) + " s" : ms.toFixed(1) + " ms";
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

export function validate(data) {
  if (data.schema !== 1 || data.rows !== 1e6 || data.warmups !== 3) throw Error("Unknown benchmark protocol");

  for (const name of names) {
    const samples = data.samplesNS[name];
    for (let i = 1; i <= 5; i++) {
      const values = samples["Q" + i];
      if (
        !Array.isArray(values) ||
        values.length !== 15 ||
        !values.every((x) => Number.isSafeInteger(x) && x > 0)
      )
        throw Error("Incomplete samples for " + name);
    }
  }
  validateResources(data.resources);

  for (let i = 0; i < 5; i++) {
    const expected = data.expected["Q" + (i + 1)];
    if (
      typeof data.sql[i] !== "string" ||
      expected.length !== [2, 2, 2, 15, 48][i] ||
      !expected.every(Number.isSafeInteger)
    )
      throw Error("Invalid reference");
  }
  if (
    data.keys.length !== 15 ||
    !data.keys.every(Number.isSafeInteger) ||
    !/^[a-f0-9]{40}$/.test(data.revision) ||
    !/^[a-f0-9]{64}$/.test(data.wasmSHA256)
  )
    throw Error("Invalid benchmark metadata");
  return data;
}

export function csv(data) {
  const header = [
    "source_revision",
    "started_utc",
    "rows",
    "execution",
    "query",
    "median_ns",
    "mean_ns",
    "p95_ns",
    "min_ns",
    "max_ns",
    ...Array.from({ length: 15 }, (_, i) => "sample_" + (i + 1) + "_ns"),
  ];
  const fields = [
    "avgRSSBytes",
    "peakRSSBytes",
    "avgCPUPct",
    "cpuMS",
    "wallMS",
    "diskBytes",
    "rssSamples",
    "diskKind",
  ];
  const rows = [[...header, ...fields]];
  for (const name of names) {
    for (let i = 1; i <= 5; i++) {
      const q = "Q" + i,
        v = data.samplesNS[name][q];
      rows.push([
        data.revision,
        data.startedUTC,
        data.rows,
        name,
        q,
        ...["median", "mean", "p95", "min", "max"].map((k) => stat(v, k)),
        ...v,
        ...fields.map((k) => data.resources?.[name]?.[k] ?? ""),
      ]);
    }
  }
  return rows
    .map((row) => row.map((value) => '"' + String(value).replaceAll('"', '""') + '"').join(","))
    .join("\r\n");
}
