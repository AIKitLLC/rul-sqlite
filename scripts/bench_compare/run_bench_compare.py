#!/usr/bin/env python3
"""bench+compare driver — the standing post-feature benchmark gate.

Runs, on the identical deterministic 1M-row dataset (splitmix64, seed
0xA17_5EED_0000_0001), with exact-equality correctness cross-checks BEFORE
any timing is accepted:

  (a) the native rul-sqlite harness (target/release/rul-sqlite; its own
      9/9 exact-equality gates vs its bundled SQLite must all PASS),
  (b) DuckDB CLI (native table + Parquet, threads 1/4, batch-refined Q1/Q3/Q4),
  (c) Polars (Parquet lazy scan, thread pool default and =1),
  (d) SQLite 3.46 via the harness's rusqlite side (parsed from its output).

Emits docs/bench_compare_<YYYY-MM-DD>.md (one comparison table + delta vs
the previous baseline) and docs/bench_compare_<YYYY-MM-DD>.json (raw results).
A competitor that is not installed is reported as SKIP, never silently
dropped. Any correctness mismatch aborts the whole run with a nonzero exit.

Prerequisites: cargo (builds the harness), python3. Optional: DuckDB CLI
(~/.duckdb/cli/latest/duckdb, PATH, or $DUCKDB_BIN) and a python with
polars ($POLARS_PYTHON, ~/workspace/duckdb-bench/.venv/bin/python, or
python3). See scripts/bench_compare/README.md.

Usage: run_bench_compare.py [--date YYYY-MM-DD] [--skip-build] [--work DIR]
"""
from __future__ import annotations
import argparse
import datetime
import glob
import json
import os
import re
import platform
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
ROWS = 1_000_000

# Previous published baseline (market round, docs/market_and_studio_application_2026-12-09.md,
# section A.2). Used for the delta section only when no earlier bench_compare_*.json exists.
MARKET_ROUND = {
    "label": "market round 2026-12-09 (docs/market_and_studio_application_2026-12-09.md)",
    "rul_ms": {"Q1": 0.423, "Q2": 0.773, "Q3": 0.002, "Q4": 0.000352, "Q5": 2.189},
    "sqlite_ms": {"Q1": 66.580, "Q2": 53.698, "Q3": 0.134, "Q4": 0.018, "Q5": 501.140},
    "duckdb_native_t4_ms": {"Q1": 1.450, "Q2": 2.0, "Q3": 0.717, "Q4": 0.587, "Q5": 6.0},
}


def parse_duration_ms(s: str) -> float:
    s = s.strip()
    m = re.match(r"([0-9.]+)\s*(ns|µs|us|ms|s)$", s)
    if not m:
        raise ValueError(f"unparsable duration: {s!r}")
    v, unit = float(m.group(1)), m.group(2)
    return v * {"ns": 1e-6, "µs": 1e-3, "us": 1e-3, "ms": 1.0, "s": 1000.0}[unit]


FRAME_GATES = {"Q1", "Q2", "Q2c", "Q3", "Q3-v2", "Q4", "Q4-v2", "Q5", "Q5-v3"}


def check_native_gates(out):
    seen = set(re.findall(r"^(\S+) PASS\b", out, re.M))
    missing = FRAME_GATES - seen
    if "FAIL" in out or missing:
        raise SystemExit(f"native correctness failure, missing gates {sorted(missing)}")
    return len(FRAME_GATES)


def run_native(skip_build: bool) -> dict:
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    if not skip_build:
        p = subprocess.run(["cargo", "build", "--release", "-p", "rulite-bench"],
                           cwd=REPO, env=env, capture_output=True, text=True)
        if p.returncode != 0:
            raise SystemExit(f"cargo build failed:\n{p.stderr[-3000:]}")
    binary = os.path.join(REPO, "target", "release", "rul-sqlite")
    p = subprocess.run([binary], cwd=REPO, capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit(
            f"native harness failed (rc={p.returncode}):\n{p.stdout[-2000:]}\n{p.stderr[-2000:]}"
        )
    out = p.stdout
    passes = check_native_gates(out)
    ref = {}
    for q in ("Q1", "Q2", "Q3"):
        m = re.search(rf"^{q} PASS count=(\d+) sum=(\d+)", out, re.M)
        ref[q] = {"count": int(m.group(1)), "sum": int(m.group(2))}
    m = re.search(r"^Q4 PASS amount=(\d+)", out, re.M)
    ref["Q4"] = {"id": 731947, "amount": int(m.group(1))}
    rows = {}
    for line in out.splitlines():
        m = re.match(r"\| (.+?) \| (.+?) \| (.+?) \|$", line.strip())
        if m and m.group(1) != "query":
            try:
                rows[(m.group(1), m.group(2))] = parse_duration_ms(m.group(3))
            except ValueError:
                pass
    diag = re.search(r"rul-sqlite v2 index: (\S+ \S+) per lookup \| SQLite prepared: (\S+ \S+) per lookup", out)
    ver = re.search(r"sqlite version \(rusqlite bundled amalgamation\): (\S+)", out)
    return {"passes": passes, "ref": ref, "rows": {f"{k[0]} :: {k[1]}": v for k, v in rows.items()},
            "diag_rul_ms": parse_duration_ms(diag.group(1)), "diag_sqlite_ms": parse_duration_ms(diag.group(2)),
            "sqlite_version": ver.group(1), "raw_stdout_tail": out[-1500:]}


# harness row-label -> (query, role)
RUL_ROWS = {
    "Q1": "rul Tier2 single-core",
    "Q2": "rul Tier2 prepared amount GT",
    "Q3": "rul-sqlite v2 (PK index bounds + rul slice sum)",
    "Q5": "rul-sqlite v3 (single-pass glue group-by, u8 category)",
}
SQLITE_ROWS = {
    "Q1": "SQLite (row store, warm cache)",
    "Q2": "SQLite (full scan)",
    "Q3": "SQLite (B-tree index)",
    "Q5": "SQLite (single pass)",
}
QUERY_LABEL = {
    "Q1": "Q1 COUNT+SUM full scan",
    "Q2": "Q2 filter agg (~1%)",
    "Q3": "Q3 PK range 1,000 rows †",
    "Q4": "Q4 point lookup, per lookup †",
    "Q5": "Q5 GROUP BY 16 groups",
}


def pick(rows: dict, q: str, label: str) -> float:
    for k, v in rows.items():
        qpart, _, engine = k.partition(" :: ")
        if qpart.startswith(q) and engine == label:
            return v
    raise KeyError(f"harness row not found: {q} / {label}")


def fmt_ms(v: float | None) -> str:
    if v is None:
        return "—"
    if v <= 0:
        return "unresolved"
    if v < 0.01:
        return f"{v * 1000:.3f} µs"
    if v < 1:
        return f"{v:.3f} ms"
    return f"{v:.2f} ms" if v < 100 else f"{v:.1f} ms"


def delta_word(old: float, new: float) -> str:
    if old == 0:
        return "n/a"
    pct = (new - old) / old * 100.0
    if abs(pct) <= 3.0:
        return f"unchanged ({pct:+.1f}%)"
    return f"{'improved' if pct < 0 else 'REGRESSED'} ({pct:+.1f}%)"


def report_paths(directory, date):
    """Reserve distinct labels for sequential runs on one date."""
    base = os.path.join(directory, f"bench_compare_{date}")
    for index in range(1, 10000):
        stem = base if index == 1 else f"{base}_run{index:04d}"
        paths = (stem + ".md", stem + ".json")
        if not any(map(os.path.exists, paths)):
            return paths
    raise SystemExit(f"no free report names for {date}")


def previous_run(directory, date):
    candidates = []
    for path in glob.glob(os.path.join(directory, "bench_compare_*.json")):
        with open(path) as f:
            run = json.load(f)
        if run["date"] <= date and "summary_rul_ms" in run:
            # Phase suffixes are feature numbers, not chronological order.
            candidates.append((run["date"], run.get("original_label", ""), path, run))
    return max(candidates)[-1] if candidates else None


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--date", default=datetime.date.today().isoformat())
    ap.add_argument("--skip-build", action="store_true")
    ap.add_argument("--work", default=None)
    args = ap.parse_args()

    # Date guard: a bench file's date is a claim about when the run happened.
    # The 2026-12-09/10 runs were filed under label dates up to 2026-12-19 to
    # keep same-day runs from overwriting each other, and the published series
    # ended up future-dated (corrected 2026-12-11 by renaming the files to
    # their actual run dates). Never label a run with a future date again:
    # fail fast, before any benchmarking, if --date is after today. To file
    # several runs on the same day, run them sequentially — each run's file
    # becomes the next run's delta baseline.
    try:
        run_date = datetime.date.fromisoformat(args.date)
    except ValueError:
        raise SystemExit(f"invalid --date {args.date!r}: expected YYYY-MM-DD")
    if run_date > datetime.date.today():
        raise SystemExit(
            f"refusing future --date {args.date}: bench files must be dated "
            f"with the actual run date (today is {datetime.date.today().isoformat()})")

    if args.date != run_date.isoformat():
        raise SystemExit("expected YYYY-MM-DD")
    directory = os.path.join(REPO, "docs")
    md_path, json_path = report_paths(directory, args.date)
    work = args.work or tempfile.mkdtemp(prefix="bench_compare_")
    os.makedirs(work, exist_ok=True)
    py = sys.executable

    print("[1/5] native harness (rul-sqlite + bundled SQLite) ...", flush=True)
    native = run_native(args.skip_build)

    print("[2/5] regenerating dataset + reference ...", flush=True)
    subprocess.run([py, os.path.join(HERE, "gen_dataset.py"), str(ROWS), work],
                   check=True, capture_output=True, text=True)
    ref = json.load(open(os.path.join(work, "reference.json")))
    for q in ("Q1", "Q2", "Q3"):
        if native["ref"][q] != ref[q]:
            raise SystemExit(f"CORRECTNESS MISMATCH native vs reference on {q}: {native['ref'][q]} vs {ref[q]}")
    if native["ref"]["Q4"]["amount"] != ref["Q4"]["amount"]:
        raise SystemExit("CORRECTNESS MISMATCH native vs reference on Q4")
    print("      native == reference on Q1..Q4 (Q5 gated inside the harness: 9/9 PASS)")

    host = f"{platform.system()} {platform.release()} {platform.machine()}, {os.cpu_count()} logical CPUs"
    results = {"host": host, "date": args.date, "rows": ROWS, "native": {
        "gates_pass": native["passes"], "sqlite_version": native["sqlite_version"],
        "diag_rul_ms": native["diag_rul_ms"], "diag_sqlite_ms": native["diag_sqlite_ms"],
        "rows": native["rows"]}}

    print("[3/5] DuckDB ...", flush=True)
    # parquet for duckdb/polars: create via duckdb if present, else via polars python
    parquet = os.path.join(work, "events.parquet")
    duck_env = dict(os.environ)
    p = subprocess.run([py, os.path.join(HERE, "bench_duckdb.py"), work],
                       capture_output=True, text=True)
    duck = json.loads(p.stdout.strip().splitlines()[-1]) if p.stdout.strip() else {
        "engine": "duckdb", "status": "SKIP", "reason": f"bench_duckdb.py crashed: {p.stderr[-300:]}"}
    results["duckdb"] = duck
    if duck.get("status") == "OK" and not os.path.exists(parquet):
        pass  # bench_duckdb creates nothing; parquet handled below

    # create parquet (needed by polars; also lets duckdb parquet configs run on rerun)
    if not os.path.exists(parquet):
        duckbin = os.environ.get("DUCKDB_BIN") or shutil.which("duckdb") or os.path.expanduser("~/.duckdb/cli/latest/duckdb")
        if os.path.exists(duckbin):
            subprocess.run([duckbin, "-batch", "-c",
                            f"COPY (SELECT * FROM read_csv('{work}/events.csv', header=true)) "
                            f"TO '{parquet}' (FORMAT PARQUET);"],
                           capture_output=True, text=True)
    if os.path.exists(parquet) and duck.get("status") == "OK" and "parquet_t4" not in duck.get("configs", {}):
        # first pass ran before parquet existed; rerun to include parquet configs
        p = subprocess.run([py, os.path.join(HERE, "bench_duckdb.py"), work],
                           capture_output=True, text=True)
        duck2 = json.loads(p.stdout.strip().splitlines()[-1])
        if duck2.get("status") == "OK":
            duck = duck2
            results["duckdb"] = duck

    print("[4/5] Polars ...", flush=True)
    polars_py = os.environ.get("POLARS_PYTHON")
    candidates = [polars_py,
                  os.path.expanduser("~/workspace/duckdb-bench/.venv/bin/python"),
                  shutil.which("python3")]
    polars = {"engine": "polars", "status": "SKIP", "reason": "no python with polars found"}
    for cand in candidates:
        if not cand or not os.path.exists(cand):
            continue
        runs = []
        ok = True
        for threads_env in ({}, {"POLARS_MAX_THREADS": "1"}):
            env = dict(os.environ)
            env.update(threads_env)
            p = subprocess.run([cand, os.path.join(HERE, "bench_polars.py"), work],
                               capture_output=True, text=True, env=env)
            line = p.stdout.strip().splitlines()[-1] if p.stdout.strip() else ""
            try:
                r = json.loads(line)
            except Exception:
                ok = False
                break
            if r.get("status") != "OK":
                polars = r
                ok = False
                break
            runs.append(r)
        if ok and len(runs) == 2:
            big = max(runs, key=lambda r: r["threads"])
            small = min(runs, key=lambda r: r["threads"])
            polars = {"engine": "polars", "status": "OK", "version": big["version"],
                      "configs": {f"t{big['threads']}": big["timings_ms"],
                                  f"t{small['threads']}": small["timings_ms"]}}
            break
    results["polars"] = polars

    print("[5/5] emitting docs ...", flush=True)
    rul = {q: pick(native["rows"], q, lbl) for q, lbl in RUL_ROWS.items()}
    rul["Q4"] = native["diag_rul_ms"]
    sqlite = {q: pick(native["rows"], q, lbl) for q, lbl in SQLITE_ROWS.items()}
    sqlite["Q4"] = native["diag_sqlite_ms"]
    results["summary_rul_ms"] = rul
    results["summary_sqlite_ms"] = sqlite

    dc = duck.get("configs", {}) if duck.get("status") == "OK" else {}
    pc = polars.get("configs", {}) if polars.get("status") == "OK" else {}
    polars_t_keys = sorted(pc.keys(), key=lambda k: int(k[1:]))
    polars_hi = polars_t_keys[-1] if polars_t_keys else None
    polars_lo = polars_t_keys[0] if polars_t_keys else None

    def duck_val(cfg, q):
        if cfg not in dc:
            return None
        if q in ("Q1", "Q3", "Q4") and cfg == "native_t1" and "native_batch" in dc:
            return dc["native_batch"][q]
        return dc[cfg].get(q)

    lines = []
    lines.append(f"# bench+compare — {args.date}")
    lines.append("")
    lines.append("Generated by `scripts/bench_compare/run_bench_compare.py` (see "
                 "`docs/benchmark_protocol.md`). Dataset: 1,000,000 rows, deterministic "
                 "splitmix64 (seed `0xA17_5EED_0000_0001`), single table "
                 "`events(id, category, amount)`. Every engine's results were checked for "
                 "**exact equality** against the generator reference before timing was "
                 "accepted; the native harness's own 9/9 gates vs SQLite also had to PASS.")
    lines.append("")
    lines.append(f"Engines: rul-sqlite (native harness, this repo) · SQLite {native['sqlite_version']} "
                 f"(rusqlite bundled, via harness) · "
                 + (f"DuckDB {duck['version']}" if duck.get("status") == "OK" else "DuckDB — SKIP: " + duck.get("reason", ""))
                 + " · "
                 + (f"Polars {polars['version']} (Parquet)" if polars.get("status") == "OK" else "Polars — SKIP: " + polars.get("reason", ""))
                 + f". Host {host}. Compare within this run.")
    lines.append("")
    lines.append("| Query | SQLite (rusqlite) | DuckDB native t1 | DuckDB native t4 | DuckDB Parquet t4 | "
                 f"Polars Parquet {polars_lo or 't1'} | Polars Parquet {polars_hi or 't4'} | **rul-sqlite** | rul vs best competitor |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    for q in ("Q1", "Q2", "Q3", "Q4", "Q5"):
        competitors = [v for v in (sqlite[q], duck_val("native_t1", q), duck_val("native_t4", q),
                                   duck_val("parquet_t4", q),
                                   pc.get(polars_lo, {}).get(q) if polars_lo else None,
                                   pc.get(polars_hi, {}).get(q) if polars_hi else None) if v is not None]
        best = min(competitors) if competitors and min(competitors) > 0 and rul[q] > 0 else None
        ratio = (f"**~{best / rul[q]:.1f}× faster**" if best and rul[q] < best
                 else (f"~{rul[q] / best:.1f}× slower" if best else "—"))
        lines.append(
            f"| {QUERY_LABEL[q]} | {fmt_ms(sqlite[q])} | {fmt_ms(duck_val('native_t1', q))} | "
            f"{fmt_ms(duck_val('native_t4', q))} | {fmt_ms(duck_val('parquet_t4', q))} | "
            f"{fmt_ms(pc.get(polars_lo, {}).get(q) if polars_lo else None)} | "
            f"{fmt_ms(pc.get(polars_hi, {}).get(q) if polars_hi else None)} | "
            f"**{fmt_ms(rul[q])}** | {ratio} |")
    lines.append("")
    lines.append("† Overhead-dominated rows: Q3/Q4 numbers for DuckDB/Polars are ~entirely "
                 "per-statement cost (SQL parse/plan or Python-API dispatch), and the "
                 "rul/SQLite Q4 figures are mixed-key diagnostic averages (10,000 random "
                 "keys) while DuckDB's Q4 is a batch-timed repeated single key (id=731947) "
                 "and Polars' is a full lazy collect per lookup. These rows show the frame "
                 "API's fixed-cost advantage in a many-small-queries regime; they are **not** "
                 "kernel-speed comparisons and must not be quoted as such.")
    lines.append("")
    lines.append("Method notes: DuckDB `.timer` medians (15 reps, first 2 dropped); Q3/Q4 "
                 "(and Q1 cross-check) refined by the batch method (200–300 reps/session, "
                 "control session subtracted) — the batch value is shown for native t1. "
                 "Polars: lazy Parquet scan, medians of 15 collects after 3 warmups. "
                 "rul-sqlite: harness medians (warmup 3), best published shape per query "
                 "(Q1 single-core Tier-2, Q2 prepared amount GT, Q3 v2 index, Q5 v3 single-pass glue).")
    lines.append("")

    # delta vs previous baseline
    prev = previous_run(directory, args.date) or MARKET_ROUND
    prev_label = prev.get("label", f"bench+compare {prev.get('date')}")
    prev_rul = prev.get("summary_rul_ms", MARKET_ROUND["rul_ms"])
    lines.append(f"## Delta vs previous baseline — {prev_label}")
    lines.append("")
    lines.append("| Query | previous rul-sqlite | this run | verdict |")
    lines.append("|---|---:|---:|---|")
    for q in ("Q1", "Q2", "Q3", "Q4", "Q5"):
        lines.append(f"| {q} | {fmt_ms(prev_rul[q])} | {fmt_ms(rul[q])} | {delta_word(prev_rul[q], rul[q])} |")
    lines.append("")
    lines.append("Verdict band: ±3% = unchanged (the roadmap's frame-path regression gate). "
                 "Cross-host deltas are descriptive only.")
    lines.append("")

    with open(md_path, "x") as f:
        f.write("\n".join(lines) + "\n")
    with open(json_path, "x") as f:
        json.dump(results, f, indent=2)
    print(f"wrote {md_path}\nwrote {json_path}")


if __name__ == "__main__":
    main()
