import { fmtBytes, stat, time } from "./benchmark.mjs";

const queryNames = [
  "Full scan",
  "Filter",
  "Range",
  "Point",
  "Group",
  "Minimum & maximum",
  "Average",
  "Count distinct",
  "Multiple predicates",
  "Multiple grouping keys",
  "Text equality",
  "Text membership",
  "Text grouping",
  "Text lookup",
  "Dimension join",
  "Fan-out join",
  "Grouped join",
  "Store round trip",
  "Update, delete, append",
  "Pinned snapshots",
  "Zone maps",
  "Sparse primary key",
  "Bloom filter",
  "Approximate distinct",
  "Approximate quantile",
  "Exact nearest neighbors",
];
const suites = {
  bounded: ["Bounded reads", "checks/bounded/README.md"],
  cold: ["Process startup", "checks/cold/README.md"],
  codec: ["Compression by distribution", "checks/codec/README.md"],
  frame: ["Paired reductions", "checks/frame/reduction.md"],
  ivf: ["IVF prototype", "checks/ivf/README.md"],
  q2: ["Filter performance", "q2.md"],
  readers: ["Concurrent readers", "checks/readers/README.md"],
  rss: ["Peak memory", "checks/rss/README.md"],
  runtimes: ["Runtime comparison", "benchmarks.md"],
  stream: ["Streaming ingest", "checks/stream/README.md"],
  tile: ["Short Rul reductions", "checks/tile/README.md"],
  tlc: ["NYC Green Taxi", "bench_realdata_2026-12-12.md"],
  vector: ["Vector I/O", "vector-io.md"],
};
const docs = "https://github.com/AIKitLLC/rul-sqlite/blob/main/docs/";
function link(label, href) {
  const a = document.createElement("a");
  a.textContent = label;
  a.href = href;
  return a;
}
function detail(summary, values) {
  const d = document.createElement("details");
  const title = document.createElement("summary");
  title.textContent = summary;
  d.append(title);
  for (const text of values) {
    const item = document.createElement("p");
    item.textContent = text;
    d.append(item);
  }
  return d;
}
async function load(file) {
  const result = await fetch("./" + file, { cache: "no-cache" });
  if (!result.ok) throw Error(file);
  return result.json();
}
export async function showIndex(revision) {
  const search = document.querySelector("#search"),
    records = document.querySelector("#records");
  const groups = document.querySelector("#collections"),
    note = document.querySelector("#index-note");
  const sources = [
    ["events", "seed"],
    ["flywire", "seed-flywire"],
  ];
  const [ref, archive, ...manifests] = await Promise.allSettled([
    load("reference.json"),
    load("run-index.json"),
    ...sources.map(([, dir]) => load("magnet/" + dir + "/manifest.json")),
  ]);
  const snapshots = manifests.flatMap(({ value: d }, i) => {
    if (d?.format !== "rulite-magnet/1") return [];
    const [id, dir] = sources[i];
    return [
      [
        id === "flywire" ? "FlyWire" : "Events",
        d.table_name,
        d.rows.toLocaleString("en-US"),
        fmtBytes(d.total_bytes),
        String(d.snapshot_epoch),
        link("Open in Magnet ↗", "./magnet/?dataset=" + id),
        link("JSON", "./magnet/" + dir + "/manifest.json"),
      ],
    ];
  });
  const checks =
    revision && ref.value?.revision === revision && ref.value.checks ? Object.entries(ref.value.checks) : [];
  const files = archive.value?.files ?? [],
    runs = archive.value?.runs ?? [];
  const data = [
    {
      name: "Query checks",
      headers: ["ID", "Operation", "Reference checks", "Evidence"],
      note: "Correctness checks from the native harness. Expand a row for the actual output. Only Q1–Q5 have comparable timing samples above.",
      rows: checks.map(([id, items]) => [
        id,
        queryNames[Number(id.slice(1)) - 1],
        detail(items.length + " passed", items),
        link("Results ↗", "./reference.json"),
      ]),
    },
    {
      name: "Data files",
      headers: ["Study", "Dataset", "Size", "Source"],
      note: "Separate studies with different machines and protocols. Open the study for its assumptions and the file for raw data.",
      rows: files.map(({ path, bytes }) => {
        const key = path.split("/")[1].split(/[.-]/)[0];
        const [name, doc] = suites[key] ?? [key, "benchmarks.md"];
        return [
          link(name, docs + doc),
          link(path.slice(7), "./" + path),
          fmtBytes(bytes),
          link("GitHub ↗", docs + path),
        ];
      }),
    },
    {
      name: "Run history",
      headers: ["Date", "Run", "Rows", "Native timings", "Host", "Report", "Raw"],
      note: "Historical CLI reports have different protocols. Compare engines within one run only.",
      rows: runs.map((v) => [
        v.date,
        v.file
          .replace("bench_compare_" + v.date, "")
          .replace(/^[ _]/, "")
          .replace(/\.json$/, "") || "baseline",
        v.rows.toLocaleString("en-US"),
        String(v.measurements),
        v.host || "Unrecorded",
        link("Read ↗", docs + v.file.replace(/json$/, "md")),
        link("JSON", "./" + v.file),
      ]),
    },
    {
      name: "Snapshots",
      headers: ["Dataset", "Table", "Rows", "Size", "Epoch", "Explore", "Manifest"],
      note: "Open a bundled snapshot in the Magnet player. The Events snapshot is smaller than the one-million-row speed benchmark.",
      rows: snapshots,
    },
  ];
  let active = 0;
  function render() {
    const { rows, headers, note: description } = data[active];
    for (const [i, b] of [...groups.children].entries()) b.setAttribute("aria-pressed", active === i);
    note.textContent = description;
    if (!rows.length) {
      records.replaceChildren(
        "Matching data unavailable. ",
        link("Open the source archive ↗", "https://github.com/AIKitLLC/rul-sqlite/tree/main/docs"),
      );
      return;
    }
    const table = document.createElement("table"),
      head = table.createTHead().insertRow(),
      body = table.createTBody();
    for (const title of headers) {
      const th = document.createElement("th");
      th.scope = "col";
      th.textContent = title;
      head.append(th);
    }
    const filter = search.value.trim().toLowerCase();
    for (const values of rows) {
      const byID = active === 0 && /^q\d+$/.test(filter);
      if (
        byID
          ? values[0].toLowerCase() !== filter
          : !values
              .map((x) => x.textContent ?? x)
              .join(" ")
              .toLowerCase()
              .includes(filter)
      )
        continue;
      const row = body.insertRow();
      for (const value of values) row.insertCell().append(value);
    }
    records.replaceChildren(body.rows.length ? table : "No results. Try another term or clear the search.");
    records.scrollTop = 0;
  }
  data.forEach((group, i) => {
    const b = document.createElement("button");
    b.textContent = group.name + " · " + group.rows.length;
    b.onclick = () => {
      active = i;
      search.value = "";
      render();
    };
    groups.append(b);
  });
  search.oninput = render;
  render();
}

// Separate historical workloads must never participate in the current native ranking.
const studies = {
  taxi: {
    path: "tlc.json",
    doc: "bench_realdata_2026-12-12.md",
    note: "January 2024 NYC Green Taxi · 56,551 rides · 16 rounds. Medians exclude shared normalization. DuckDB reads the original file. The other paths use extracted columns.",
    columns: ["Path", "Size", "Load", "Prepare", "Sum", "Above $70", "Min/max", "Positive", "Group"],
    rows: (d) =>
      Object.entries(d.samples_ns).map(([key, rounds]) => [
        { file: "Rul file", buffered: "Rul buffered", SQLite: "SQLite RAM", DuckDB: "DuckDB Parquet · 1T" }[
          key
        ],
        fmtBytes(d.sizes[key]),
        ...Array.from({ length: 7 }, (_, i) =>
          i === 1 && ["SQLite", "DuckDB"].includes(key)
            ? "Included"
            : time(stat(rounds.map((row) => row[i]))),
        ),
      ]),
  },
  startup: {
    path: "cold/times.json",
    doc: "checks/cold/README.md",
    note: "Time from process creation to first output. Only the eight-row sums are comparable across engines. CLI setup differs.",
    columns: ["Path", "First result", "Starts", "Median", "P95"],
    rows: (d) =>
      Object.entries(d.ns).map(([key, v]) => {
        const [build, op] = key.split("-");
        return [
          op ? "Rul · " + build : key,
          op === "large" ? "Sum · 1M" : op === "describe" ? "Metadata" : "Sum · 8",
          v.length,
          time(stat(v)),
          time(stat(v, "p95")),
        ];
      }),
  },
  memory: {
    path: "rss/rss.json",
    doc: "checks/rss/README.md",
    note: "Peak process memory before and after the sorted primary-key build optimization. Medians of five alternating pairs.",
    columns: ["Rows", "Phase", "Before", "After", "Change"],
    rows: (d) =>
      d.samples.map((x) => {
        const before = stat(x.bytes.baseline),
          after = stat(x.bytes.candidate);
        return [
          x.rows.toLocaleString("en-US"),
          x.phase,
          fmtBytes(before),
          fmtBytes(after),
          ((after / before - 1) * 100).toFixed(1) + "%",
        ];
      }),
  },
  readers: {
    path: "stream/summary.json",
    doc: "checks/stream/README.md",
    note: "Original cursor experiment, continuous polling, one writer, 40 appends of 128 rows. Visible p99 starts when a commit returns. Readers can skip versions.",
    columns: ["Readers", "Cursor", "Reads/s", "Read p99", "Commit p99", "Visible p99", "Skipped"],
    rows: (d) =>
      Object.entries(d).flatMap(([n, group]) =>
        Object.entries(group).map(([stage, v]) => [
          n,
          stage,
          v.median_rps.toLocaleString("en-US"),
          time(v.read_ns[2]),
          time(v.commit_ns[2]),
          time(v.visibility_ns[2]),
          v.skipped,
        ]),
      ),
  },
};
export function showStudies() {
  const pick = document.querySelector("#study"),
    box = document.querySelector("#study-results"),
    note = document.querySelector("#study-note");
  async function update() {
    const study = studies[pick.value];
    box.textContent = "Loading study…";
    note.replaceChildren(
      study.note + " Apple M1 · macOS 26.7.3 · ",
      link("Method ↗", docs + study.doc),
      " · ",
      link("Data ↗", "./checks/" + study.path),
    );
    try {
      const d = await load("checks/" + study.path);
      if (study !== studies[pick.value]) return;
      const table = document.createElement("table"),
        head = table.createTHead().insertRow(),
        body = table.createTBody();
      for (const label of study.columns) {
        const th = document.createElement("th");
        th.scope = "col";
        th.textContent = label;
        head.append(th);
      }
      for (const [key, ...values] of study.rows(d)) {
        const row = body.insertRow(),
          th = document.createElement("th");
        th.scope = "row";
        th.textContent = key;
        row.append(th);
        values.forEach((v) => (row.insertCell().textContent = v));
      }
      box.replaceChildren(table);
    } catch {
      if (study === studies[pick.value]) box.textContent = "Study unavailable. Open the source data below.";
    }
  }
  pick.onchange = update;
  update();
}
