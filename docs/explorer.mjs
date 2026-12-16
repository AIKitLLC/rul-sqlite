import {
  labels,
  names,
  stat,
  time,
  vsBest,
  vsLowestResource,
  fmtRatio,
  fmtBytes,
  fmtDurationMS,
  validate,
  csv,
} from "./benchmark.mjs";
import { showIndex, showStudies } from "./library.mjs";

const $ = (s) => document.querySelector(s);
const primary = names[0],
  node = names.at(-1),
  native = names.slice(0, -1);
const qids = labels.map((s) => s.slice(0, 2));
const params = new URLSearchParams(location.search);
const kind = $("#stat");
const rival = $("#rival");
const family = (n) => n.split(" ")[0];
const descriptions = [
  "Count all rows and sum the amount column.",
  "Count and sum amounts over 9,900. Rul uses a prepared integer reduction.",
  "Sum a sorted slice of 1,000 IDs from 500,000 up to 501,000. Includes API overhead.",
  "Look up 15 different keys. Dense IDs allow direct offsets in rul-sqlite. API overhead matters.",
  "Count and sum amounts for each of 16 categories.",
];
let data,
  q = qids.includes(params.get("q")) ? params.get("q") : "Q1";
const sort = { native: null, resource: null };
const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)");
const REPLAY_MS = 2200;
let replayAnimations = [];
let replayActive = false;
let lapCounters = [];
let lapFrame = 0;

function el(tag, text, cls) {
  const x = document.createElement(tag);
  if (text != null) x.textContent = text;
  if (cls) x.className = cls;
  return x;
}
function button(text, fn, cls) {
  const b = el("button", text, cls);
  b.onclick = fn;
  return b;
}
function badge(name) {
  const b = el("span", null, "config");
  b.dataset.engine = family(name);
  b.append(el("i"), name.replace(" memory", " RAM").replace(" t1", " · 1T").replace(" t4", " · 4T"));
  b.title = name;
  return b;
}
function openDetails(title, ...children) {
  $("#detail-title").textContent = title;
  $("#content").replaceChildren(...children);
  $("#detail").showModal();
  $("#detail").scrollTop = 0;
}
function spark(v) {
  const chart = el("div", null, "spark");
  chart.setAttribute("aria-hidden", "true");
  const peak = Math.max(...v);
  for (const item of v) {
    const bar = el("i");
    bar.style.height = (peak ? (item / peak) * 100 : 0) + "%";
    bar.title = time(item);
    chart.append(bar);
  }
  return chart;
}
function inspect(name, id, values) {
  const position = qids.indexOf(id);
  const sql = el("pre", data.sql[position]);
  sql.id = "query-sql";
  const stats = el("dl");
  for (const k of ["min", "median", "mean", "p95", "max"])
    stats.append(el("dt", k), el("dd", time(stat(values, k))));
  const expected = data.expected[id];
  const result =
    id === "Q4"
      ? data.keys.map((key, i) => [key, expected[i]])
      : id === "Q5"
        ? Array.from({ length: 16 }, (_, i) => expected.slice(3 * i, 3 * i + 3))
        : [expected];
  const header = id === "Q4" ? "id · amount" : id === "Q5" ? "category · count · sum" : "count · sum";
  openDetails(
    name + " / " + labels[position],
    el("p", descriptions[position]),
    stats,
    el("h3", "Reference SQL"),
    sql,
    button("Copy SQL", () => copy(sql.textContent)),
    el("h3", "Verified output · " + header),
    el("pre", result.map((row) => row.join("   ")).join("\n")),
    el("h3", "15 samples · ns"),
    spark(values),
    el("pre", values.join(", ")),
    el(
      "p",
      name === "WASM (this browser)"
        ? "Q3 and Q4 use batch averages per call. Zero means below timer resolution."
        : "Three warmups are excluded. P95 is the maximum with 15 calls.",
    ),
  );
}
function metric(n, id = q) {
  return stat(data.samplesNS[n][id], kind.value);
}
function sync() {
  const url = new URL(location.href);
  for (const [key, val] of Object.entries({
    q,
    stat: kind.value,
    vs: rival.value,
    all: $("#all").checked ? "1" : "",
  }))
    if (val) url.searchParams.set(key, val);
    else url.searchParams.delete(key);
  history.replaceState(null, "", url);
}
function setReplayControl(active) {
  replayActive = active;
  $("#play path").setAttribute(
    "d",
    active ? "M7 5h4v14H7zm6 0h4v14h-4z" : "m7 4 12 8-12 8z",
  );
  $("#play span").firstChild.textContent = active ? "Pause" : "Play";
  $("#play").setAttribute("aria-label", active ? "Pause comparison animation" : "Play comparison animation");
  $("#play").title = active ? "Pause comparison animation" : "Play comparison animation";
}

function updateLapCounters() {
  for (const { counter, animation, duration } of lapCounters) {
    const completed = Math.floor((animation.currentTime ?? 0) / (2 * duration));
    if (counter.textContent !== String(completed)) {
      counter.textContent = completed;
      counter.setAttribute(
        "aria-label",
        completed + (completed === 1 ? " completed lap" : " completed laps"),
      );
    }
  }
  lapFrame = requestAnimationFrame(updateLapCounters);
}

function draw(animate = true) {
  const position = qids.indexOf(q);
  const display = kind.selectedOptions[0].text;
  $("#plot-title").textContent = display + " query time";
  $("#scope").textContent =
    descriptions[position] + "  1T / 4T = one or four threads. Setup and loading are excluded.";
  for (const tab of $("#query-tabs").children) tab.setAttribute("aria-pressed", tab.dataset.qid === q);
  const other = rival.value;
  const best = vsBest(data.samplesNS, q, kind.value);
  const ratio = other ? metric(other) / metric(primary) : best.ratio;
  const selected = other || best.names.join(" / ");
  const sorted = native.slice().sort((a, b) => metric(a) - metric(b));
  const all = $("#all").checked;
  const list = sorted.filter(
    (n, i) => all || n === other || sorted.findIndex((x) => family(x) === family(n)) === i,
  );
  const min = metric(list[0]),
    max = metric(list.at(-1));
  const logScale = (n) => Math.log1p(n / min) / Math.log1p(max / min);
  const lanes = $("#lanes");
  cancelAnimationFrame(lapFrame);
  lapCounters = [];
  for (const animation of replayAnimations) animation.cancel();
  replayAnimations = [];
  lanes.replaceChildren();
  const motion = animate && !reduceMotion.matches;
  for (const name of list) {
    const value = metric(name),
      frac = logScale(value);
    const lane = button(null, () => inspect(name, q, data.samplesNS[name][q]), "lane");
    lane.dataset.engine = family(name);
    lane.title = "Inspect " + name + " · " + q;
    const track = el("span", null, "track");
    const ball = el("span", null, "ball");
    ball.style.left = 100 * frac + "%";
    const counter = el("span", "0", "lap-count");
    counter.title = "Completed laps";
    counter.setAttribute("aria-label", "0 completed laps");
    track.append(ball);
    const lap = el("span", null, "lap");
    lap.append(counter, el("span", "laps", "lap-unit"));
    const quote = el("span", null, "quote");
    const timing = el("span", time(value), "timing");
    quote.append(timing, lap);
    lane.append(badge(name), track, quote);
    lanes.append(lane);
    if (motion) {
      // Each data ball crosses the full track at the selected statistic's
      // pace (shorter time = faster), hits the right edge, then bounces back.
      const duration = REPLAY_MS * frac;
      const animation = ball.animate([{ left: "0%" }, { left: "100%" }], {
        duration,
        iterations: Infinity,
        direction: "alternate",
      });
      replayAnimations.push(animation);
      lapCounters.push({ counter, animation, duration });
    }
  }
  if (motion) {
    const start = document.timeline.currentTime;
    for (const animation of replayAnimations) animation.startTime = start;
    lapFrame = requestAnimationFrame(updateLapCounters);
  }
  setReplayControl(motion);
  $("#axis").textContent =
    (all
      ? "All eight native configurations."
      : "Fastest per engine" + (other ? " plus your selection." : ".")) +
    " Each data ball laps the full track and back; the number beside the speed counts " +
    "completed laps at the selected statistic's pace until paused.";
  const speed = ratio === 1 ? "Tied with " : ratio > 1 ? "Faster than " : "Slower than ";
  $("#headline").replaceChildren(
    el("strong", fmtRatio(ratio >= 1 ? ratio : 1 / ratio)),
    el("p", speed + selected),
  );
  const v = data.samplesNS[primary][q];
  const summary = el("div", null, "endpoints");
  summary.append(el("span", "Min " + time(Math.min(...v))), el("span", "Max " + time(Math.max(...v))));
  $("#spread").replaceChildren(el("small", "rul-sqlite · 15 samples"), spark(v), summary);
}

function sortedRows(rows, group, get) {
  const rule = sort[group];
  return rule ? [...rows].sort((a, b) => rule.dir * (get(a, rule.key) - get(b, rule.key))) : rows;
}
function sortable(head, group, key, label, render) {
  const th = el("th");
  th.scope = "col";
  const rule = sort[group],
    active = rule?.key === key;
  const direction = active && rule.dir === 1 ? "ascending" : "descending";
  if (active) th.setAttribute("aria-sort", direction);
  th.append(
    button(label + (active ? (rule.dir === 1 ? " ↑" : " ↓") : " ↕"), () => {
      sort[group] = { key, dir: active ? -rule.dir : 1 };
      render();
      const mount = group === "native" ? "#native-table" : "#resource-table";
      $(mount + " [aria-sort] button").focus({ preventScroll: true });
    }),
  );
  head.append(th);
}
function comparisonCell(row, ratio, competitors) {
  const td = row.insertCell();
  td.append(el("b", fmtRatio(ratio)));
  if (competitors) td.append(el("small", competitors.join(" / ")));
  td.className = ratio > 1 ? "ahead" : ratio < 1 ? "behind" : "";
}
function timeTable(mount, dataset, compare = false) {
  const table = el("table"),
    head = table.createTHead().insertRow(),
    body = table.createTBody();
  table.setAttribute("aria-label", compare ? "Native " + kind.value + " query times" : "WASM medians");
  head.append(el("th", "Execution"));
  const render = () => timeTable(mount, dataset, true);
  labels.forEach((label, i) => {
    if (compare) sortable(head, "native", qids[i], label, render);
    else head.append(el("th", label));
  });
  const order = compare ? sortedRows(native, "native", metric) : Object.keys(dataset);
  for (const name of order) {
    const row = body.insertRow(),
      th = el("th");
    th.scope = "row";
    th.append(badge(name));
    row.append(th);
    for (const id of qids) {
      const v = dataset[name][id],
        value = stat(v, compare ? kind.value : "median");
      const cell = row.insertCell();
      const b = button(time(value), () => inspect(name, id, v));
      b.title = "Samples in ns · " + v.join(", ");
      b.setAttribute("aria-label", name + " " + id + " " + time(value) + " · View samples");
      cell.append(b);
      if (compare && value === Math.min(...native.map((n) => metric(n, id)))) cell.className = "winner";
    }
  }
  if (compare) {
    const foot = table.createTFoot();
    for (const n of ["", ...(rival.value ? [rival.value] : [])]) {
      const row = foot.insertRow();
      row.append(el("th", "rul-sqlite vs " + (n || "best")));
      for (const id of qids) {
        const best = vsBest(dataset, id, kind.value);
        comparisonCell(row, n ? metric(n, id) / metric(primary, id) : best.ratio, n ? null : best.names);
      }
    }
  }
  $(mount).replaceChildren(table);
}
const metrics = {
  avgRSSBytes: "Avg RAM",
  peakRSSBytes: "Peak RAM",
  avgCPUPct: "CPU",
  cpuMS: "CPU time",
  wallMS: "Wall time",
  diskBytes: "Disk",
};
function resources() {
  const r = data.resources;
  if (!r) {
    $("#resource-table").textContent = "No resource measurements in this run.";
    return;
  }
  const table = el("table"),
    head = table.createTHead().insertRow(),
    body = table.createTBody();
  head.append(el("th", "Execution"));
  for (const [key, label] of Object.entries(metrics)) sortable(head, "resource", key, label, resources);
  for (const name of sortedRows(names, "resource", (n, k) => r[n][k])) {
    const row = body.insertRow(),
      th = el("th");
    th.scope = "row";
    th.append(badge(name));
    row.append(th);
    const values = r[name];
    for (const k of Object.keys(metrics)) {
      const td = row.insertCell(),
        v = values[k];
      td.textContent = k.endsWith("Bytes")
        ? fmtBytes(v)
        : k === "avgCPUPct"
          ? v.toFixed(1) + "%"
          : fmtDurationMS(v);
      td.title = String(v) + (k.endsWith("Bytes") ? " bytes" : "");
      if (k === "avgRSSBytes") td.append(el("small", values.rssSamples + " polls"));
      if (k === "diskBytes") td.append(el("small", values.diskKind));
      if (k !== "avgCPUPct" && name !== node && v === Math.min(...native.map((n) => r[n][k])))
        td.className = "winner";
    }
  }
  const foot = table.createTFoot();
  for (const n of ["", rival.value || "SQLite"]) {
    const row = foot.insertRow();
    row.append(el("th", "rul-sqlite vs " + (n || "best")));
    for (const k of Object.keys(metrics)) {
      if (k === "avgCPUPct") {
        row.insertCell().textContent = "—";
        continue;
      }
      const best = vsLowestResource(r, k);
      comparisonCell(row, n ? r[n][k] / r[primary][k] : best.ratio, n ? null : best.names);
    }
  }
  $("#resource-table").replaceChildren(table);
}
let noticeTimer;
async function copy(text) {
  try {
    await navigator.clipboard.writeText(text);
    const message = $("#notice");
    ($("#detail").open ? $("#detail") : document.body).append(message);
    message.textContent = "Copied to clipboard";
    clearTimeout(noticeTimer);
    noticeTimer = setTimeout(() => ($("#notice").textContent = ""), 2000);
  } catch {
    const field = el("textarea");
    field.value = text;
    if ($("#detail").open) $("#detail").close();
    openDetails("Select and copy", field);
    field.select();
  }
}
function render() {
  timeTable("#native-table", data.samplesNS, true);
  resources();
  draw();
}
function enableLive() {
  let worker;
  const run = $("#run-all"),
    status = $("#live-status"),
    progress = $("#progress"),
    download = $("#download-run");
  run.disabled = false;
  $("#quick-run").onclick = (event) => {
    if (!event.ctrlKey && !event.metaKey && !event.shiftKey && !worker) run.click();
  };
  function finish(message) {
    worker?.terminate();
    worker = null;
    run.textContent = "Run Q1–Q5 in browser";
    progress.hidden = true;
    status.textContent = message;
  }
  run.onclick = () => {
    if (worker) {
      finish("Run cancelled. No results published.");
      return;
    }
    download.hidden = true;
    if (download.href) URL.revokeObjectURL(download.href);
    $("#browser-table").replaceChildren();
    run.textContent = "Cancel run";
    progress.hidden = false;
    progress.value = 0;
    status.textContent = "Loading WebAssembly and generating one million rows…";
    try {
      const job = new Worker(new URL("./runner.mjs", import.meta.url), { type: "module" });
      worker = job;
      job.onerror = () => finish("Could not start WebAssembly. Check your connection and retry.");
      job.onmessage = ({ data: message }) => {
        if (worker !== job) return;
        if (message.error) {
          finish("No results published. " + message.error);
          return;
        }
        if (message.index != null) {
          progress.value = message.index;
          status.textContent = "Running " + labels[message.index] + " in this browser…";
          return;
        }
        const report = message.report;
        timeTable("#browser-table", { "WASM (this browser)": report.samplesNS });
        download.href = URL.createObjectURL(
          new Blob([JSON.stringify(report, null, 2)], { type: "application/json" }),
        );
        download.hidden = false;
        finish(
          "All 75 results matched the reference. Measured locally at " +
            new Date(report.measuredUTC).toLocaleTimeString() +
            ". Calls per sample · Q3 × " +
            report.batches.Q3.callsPerSample +
            ", Q4 × " +
            report.batches.Q4.callsPerSample +
            ".",
        );
      };
      job.postMessage(data);
    } catch (error) {
      finish("No results published. " + error.message);
    }
  };
}

function setup() {
  const source = el("a", data.revision.slice(0, 8) + " ↗");
  source.href = "https://github.com/AIKitLLC/rul-sqlite/commit/" + data.revision;
  $("#snapshot").replaceChildren("1M rows · " + data.startedUTC.slice(0, 10) + " UTC · ", source);
  $("#measured").textContent = [
    data.cpu,
    data.os,
    data.machine,
    data.logicalCPUs + " logical CPUs",
    "1 min load " + data.load1m.toFixed(2),
    data.startedUTC,
    ...Object.entries(data.versions).map(([key, value]) => key + " " + value),
  ].join(" · ");
  $("#wasm-version").textContent =
    "Node.js " + data.versions.Node + " · " + data.cpu + " · SHA-256 " + data.wasmSHA256;
  timeTable("#node-table", { [node]: data.samplesNS[node] });
  for (const [i, id] of qids.entries()) {
    const tab = button(null, () => {
      q = id;
      sync();
      draw(true);
    });
    tab.dataset.qid = id;
    tab.append(el("span", id), labels[i].slice(5));
    $("#query-tabs").append(tab);
  }
  rival.options[0].value = "";
  native.slice(1).forEach((n) => rival.add(new Option(n, n)));
  if (native.slice(1).includes(params.get("vs"))) rival.value = params.get("vs");
  if ([...kind.options].some((o) => o.value === params.get("stat"))) kind.value = params.get("stat");
  $("#all").checked = params.get("all") === "1";
  for (const control of [kind, rival, $("#all")]) {
    control.disabled = false;
    control.onchange = () => {
      sync();
      render();
    };
  }
  for (const id of ["#export", "#play", "#inspect", "#share"]) $(id).disabled = false;
  $("#play").onclick = () => {
    if (reduceMotion.matches) {
      $("#notice").textContent = "Reduced motion enabled. Showing final times.";
      clearTimeout(noticeTimer);
      noticeTimer = setTimeout(() => ($("#notice").textContent = ""), 2600);
      return;
    }
    if (replayAnimations.length === 0) {
      draw(true);
      return;
    }
    if (replayActive) {
      for (const animation of replayAnimations) animation.pause();
      setReplayControl(false);
    } else {
      for (const animation of replayAnimations) animation.play();
      setReplayControl(true);
    }
  };
  $("#inspect").onclick = () => inspect(primary, q, data.samplesNS[primary][q]);
  $("#share").onclick = () => {
    sync();
    const url = new URL(location.href);
    url.hash = "benchmarks";
    copy(url.href);
  };
  $("#export").onclick = () => {
    const a = el("a");
    a.href = URL.createObjectURL(new Blob([csv(data)], { type: "text/csv;charset=utf-8" }));
    a.download = "rul-sqlite-" + data.revision.slice(0, 8) + ".csv";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 5000);
  };
  $("#command").textContent = $("#command").textContent.replace(
    "cd rul-sqlite\n",
    "cd rul-sqlite\ngit checkout --detach " + data.revision + "\n",
  );
  reduceMotion.addEventListener("change", () => draw());
  render();
  enableLive();
}
function navigate() {
  const hash =
    { "#top": "#benchmarks", "#studies": "#index" }[location.hash] || location.hash || "#benchmarks";
  document.querySelectorAll("nav a").forEach((a) => {
    if (a.hash === (hash === "#demo" ? "#wasm-live" : hash)) a.setAttribute("aria-current", "location");
    else a.removeAttribute("aria-current");
  });
  if (hash === "#demo") $("#demo").open = true;
}
const initialHash = location.hash;
let interacted = false;
for (const event of ["pointerdown", "keydown", "wheel", "touchstart"])
  window.addEventListener(
    event,
    () => {
      interacted = true;
    },
    { once: true, passive: true },
  );
window.addEventListener("hashchange", navigate);
navigate();
document
  .querySelectorAll("[data-copy]")
  .forEach((b) => (b.onclick = () => copy($("#" + b.dataset.copy).textContent)));
for (const id of ["#share", "#stat", "#all"]) $(id).disabled = true;
try {
  const response = await fetch("./benchmark.json", { cache: "no-cache" });
  if (!response.ok) throw Error("Missing measurement file");
  data = validate(await response.json());
  setup();
} catch (error) {
  $("#snapshot").replaceChildren(
    "Benchmark unavailable. " + error.message + " ",
    button("Retry", () => location.reload()),
  );
  $("#live-status").textContent = "A valid reference is required. Reload to retry.";
}
showStudies();
await showIndex(data?.revision);
const target = document.getElementById(location.hash.slice(1));
if (target && location.hash === initialHash && !interacted) target.scrollIntoView();
const navLinks = [...document.querySelectorAll("nav a")];
const sections = navLinks.map((a) => $(a.hash));
let scheduled = false;
window.addEventListener(
  "scroll",
  () => {
    if (scheduled) return;
    scheduled = true;
    requestAnimationFrame(() => {
      scheduled = false;
      const last = window.scrollY + innerHeight >= document.documentElement.scrollHeight - 2;
      const index = last
        ? sections.length - 1
        : Math.max(
            0,
            sections.findLastIndex((s) => s.getBoundingClientRect().top < 140),
          );
      navLinks.forEach((a, i) =>
        i === index ? a.setAttribute("aria-current", "location") : a.removeAttribute("aria-current"),
      );
    });
  },
  { passive: true },
);
