#!/usr/bin/env python3
"""Noise floor + interleaved A/B for the native harness (Q1-Q5, rul vs SQLite).

Why: the bench+compare delta gate is +-3%, but two published runs on the
same host with no engine commit in between (2026-12-16 -> 2026-12-17)
reported Q1 +21% and Q4 +16.7%. A gate below the run-to-run noise flags
noise, and hides real wins of the same size. This script measures that
noise, and compares two harness binaries fairly by alternating them
(A B A B ...) so host drift hits both equally.

Usage:
  python3 scripts/bench_compare/noise_floor.py [--runs 5] [--a BIN] [--b BIN]

  --a defaults to target/release/rul-sqlite (build it first:
  cargo build --release -p rulite-bench). With --b, rounds alternate A/B
  and the report shows the median delta B vs A next to each side's
  spread; a delta smaller than the spread is "within noise".

Correctness first: every run must pass the harness's 9/9 exact-equality
gates (same check as run_bench_compare.py) or the script aborts.
"""
import argparse
import os
import statistics
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from run_bench_compare import (  # noqa: E402  (reuse, do not fork, the parsing)
    REPO, RUL_ROWS, SQLITE_ROWS, check_native_gates, parse_duration_ms, pick,
)
import re  # noqa: E402

QUERIES = ("Q1", "Q2", "Q3", "Q5")


def run_once(binary: str) -> dict:
    p = subprocess.run([binary], cwd=REPO, capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit(f"harness failed ({binary}):\n{p.stderr[-1500:]}")
    out = p.stdout
    check_native_gates(out)
    rows = {}
    for line in out.splitlines():
        m = re.match(r"\| (.+?) \| (.+?) \| (.+?) \|$", line.strip())
        if m and m.group(1) != "query":
            try:
                rows[f"{m.group(1)} :: {m.group(2)}"] = parse_duration_ms(m.group(3))
            except ValueError:
                pass
    res = {}
    for q in QUERIES:
        res[("rul", q)] = pick(rows, q, RUL_ROWS[q])
        res[("sqlite", q)] = pick(rows, q, SQLITE_ROWS[q])
    diag = re.search(r"rul-sqlite v2 index: (\S+ \S+) per lookup \| SQLite prepared: (\S+ \S+) per lookup", out)
    res[("rul", "Q4")] = parse_duration_ms(diag.group(1))
    res[("sqlite", "Q4")] = parse_duration_ms(diag.group(2))
    ver = re.search(r"sqlite version \(rusqlite bundled amalgamation\): (\S+)", out)
    res["sqlite_version"] = ver.group(1) if ver else "?"
    return res


def spread_pct(xs):
    med = statistics.median(xs)
    return 100.0 * (max(xs) - min(xs)) / med if med else 0.0


def fmt(ms: float) -> str:
    return f"{ms * 1000:.3f} µs" if ms < 0.1 else f"{ms:.3f} ms"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--a", default=os.path.join(REPO, "target", "release", "rul-sqlite"))
    ap.add_argument("--b", default=None)
    args = ap.parse_args()
    sides = {"A": args.a} | ({"B": args.b} if args.b else {})
    samples = {s: [] for s in sides}
    for i in range(args.runs):
        for s, binary in sides.items():  # interleaved: A B A B ...
            samples[s].append(run_once(binary))
            print(f"round {i + 1}/{args.runs} {s} done", file=sys.stderr, flush=True)

    keys = [(e, q) for q in ("Q1", "Q2", "Q3", "Q4", "Q5") for e in ("rul", "sqlite")]
    print(f"Runs per side: {args.runs} (interleaved). SQLite: "
          + ", ".join(f"{s}={samples[s][0]['sqlite_version']}" for s in sides))
    head = "| query | engine |" + "".join(f" {s} median | {s} spread |" for s in sides)
    if args.b:
        head += " B vs A | verdict |"
    print(head)
    print("|" + "---|" * (head.count("|") - 1))
    for k in keys:
        cells = []
        meds, spr = {}, {}
        for s in sides:
            xs = [r[k] for r in samples[s]]
            meds[s], spr[s] = statistics.median(xs), spread_pct(xs)
            cells.append(f" {fmt(meds[s])} | ±{spr[s] / 2:.1f}% |")
        line = f"| {k[1]} | {k[0]} |" + "".join(cells)
        if args.b:
            d = 100.0 * (meds["B"] - meds["A"]) / meds["A"]
            noise = max(spr["A"], spr["B"]) / 2
            verdict = "within noise" if abs(d) <= noise else ("B faster" if d < 0 else "B slower")
            line += f" {d:+.1f}% | {verdict} |"
        print(line)
    print("\nspread = (max - min) / median, shown as ±half. A delta inside the spread is not evidence.")


if __name__ == "__main__":
    main()
