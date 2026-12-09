#!/usr/bin/env python3
"""DuckDB head-to-head on the exact rul-sqlite dataset/queries.

Method (same as the 2026-12-09 market round):
- Correctness first: every query result is compared, exactly, against
  reference.json produced by gen_dataset.py. Any mismatch aborts.
- Timings: CLI `.timer` medians (15 reps, first 2 dropped) for the native
  in-memory table and a Parquet scan, at threads=1 and threads=4.
- Q1/Q3/Q4 are additionally refined with the batch method (K repetitions in
  one session, control session subtracted) because the CLI timer's 1 ms
  floor is too coarse at this scale. Batch values are reported separately
  and preferred for Q3/Q4.

Env: DUCKDB_BIN overrides the binary location.
Usage: bench_duckdb.py <work_dir>   (work_dir holds events.csv + reference.json)
Prints one JSON object on stdout.
"""
import json
import os
import re
import statistics
import subprocess
import sys
import time

REPS = 15

QUERIES = {
    "Q1": "SELECT COUNT(*), SUM(amount) FROM events",
    "Q2": "SELECT COUNT(*), SUM(amount) FROM events WHERE amount > 9900",
    "Q3": "SELECT COUNT(*), SUM(amount) FROM events WHERE id >= 500000 AND id < 501000",
    "Q4": "SELECT amount FROM events WHERE id = 731947",
    "Q5": "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category",
}

SETUP_NATIVE = (
    "CREATE TABLE events AS SELECT id::BIGINT AS id, category::INTEGER AS category, "
    "amount::DOUBLE AS amount FROM read_csv('{csv}', header=true);"
)
SETUP_PARQUET = "CREATE VIEW events AS SELECT * FROM read_parquet('{parquet}');"


def find_duckdb() -> str | None:
    cand = os.environ.get("DUCKDB_BIN")
    if cand and os.path.exists(cand):
        return cand
    default = os.path.expanduser("~/.duckdb/cli/latest/duckdb")
    if os.path.exists(default):
        return default
    p = subprocess.run(["which", "duckdb"], capture_output=True, text=True)
    return p.stdout.strip() or None


def run_cli(duck: str, sql: str) -> str:
    p = subprocess.run([duck, "-batch", "-noheader", "-list"],
                       input=sql, capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit(f"duckdb failed: {p.stderr}")
    return p.stdout


def check_correctness(duck: str, setup: str, ref: dict) -> None:
    sql = setup + "\n" + ";\n".join(QUERIES.values()) + ";\n"
    out = [ln for ln in run_cli(duck, sql).splitlines() if ln.strip()]
    exp = [
        f"{ref['Q1']['count']}|{float(ref['Q1']['sum'])}",
        f"{ref['Q2']['count']}|{float(ref['Q2']['sum'])}",
        f"{ref['Q3']['count']}|{float(ref['Q3']['sum'])}",
        f"{float(ref['Q4']['amount'])}",
    ]
    got = [ln.replace(".0|", "|") if False else ln for ln in out[:4]]
    # DuckDB prints integral doubles as e.g. 5005159729.0 — normalise numerically.
    def norm(s: str):
        return [float(x) for x in s.split("|")]
    for i, (g, e) in enumerate(zip(got, exp)):
        if norm(g) != norm(e):
            raise SystemExit(f"duckdb correctness mismatch on Q{i+1}: got {g}, want {e}")
    q5 = out[4:20]
    if len(q5) != 16:
        raise SystemExit(f"duckdb Q5: expected 16 rows, got {len(q5)}")
    for cat, ln in enumerate(q5):
        parts = norm(ln)
        if parts != [float(cat), float(ref["Q5"]["counts"][cat]), float(ref["Q5"]["sums"][cat])]:
            raise SystemExit(f"duckdb Q5 mismatch cat {cat}: got {ln}")


def timer_medians(duck: str, setup: str, threads: int) -> dict[str, float]:
    lines = [".timer on", f"PRAGMA threads={threads};", setup]
    order = []
    for name, q in QUERIES.items():
        for _ in range(REPS):
            lines.append(q + ";")
            order.append(name)
    out = run_cli(duck, "\n".join(lines) + "\n")
    times = [float(m) for m in re.findall(r"Run Time \(s\): real ([0-9.]+)", out)]
    # the PRAGMA and the setup statement also emit Run Time lines once
    # .timer is on — drop everything before the first query timing
    times = times[len(times) - len(order):]
    assert len(times) == len(order), (len(times), len(order))
    return {
        name: round(statistics.median([t for t, n in zip(times, order) if n == name][2:]) * 1000.0, 3)
        for name in QUERIES
    }


def session_time(duck: str, setup: str, stmts: list[str], threads: int) -> float:
    sql = f"PRAGMA threads={threads};\n" + setup + "\n" + "\n".join(stmts) + "\n"
    t = time.perf_counter()
    p = subprocess.run([duck], input=sql, capture_output=True, text=True)
    assert p.returncode == 0, p.stderr
    return time.perf_counter() - t


def batch_ms(duck: str, setup: str, q: str, k: int, threads: int) -> float:
    vals = []
    for _ in range(3):
        ctrl = session_time(duck, setup, ["SELECT 1;"] * k, threads)
        tot = session_time(duck, setup, [q + ";"] * k, threads)
        vals.append((tot - ctrl) / k * 1000.0)
    return round(statistics.median(vals), 3)


def main() -> None:
    work = sys.argv[1]
    duck = find_duckdb()
    if not duck:
        print(json.dumps({"engine": "duckdb", "status": "SKIP",
                          "reason": "duckdb CLI not found (set DUCKDB_BIN)"}))
        return
    ver = subprocess.run([duck, "--version"], capture_output=True, text=True).stdout.strip()
    ref = json.load(open(os.path.join(work, "reference.json")))
    csv_path = os.path.join(work, "events.csv")
    parquet_path = os.path.join(work, "events.parquet")
    native = SETUP_NATIVE.format(csv=csv_path)
    check_correctness(duck, native, ref)

    result = {"engine": "duckdb", "status": "OK", "version": ver, "configs": {}}
    result["configs"]["native_t1"] = timer_medians(duck, native, 1)
    result["configs"]["native_t4"] = timer_medians(duck, native, 4)
    result["configs"]["native_batch"] = {
        "Q1": batch_ms(duck, native, QUERIES["Q1"], 200, 1),
        "Q3": batch_ms(duck, native, QUERIES["Q3"], 300, 1),
        "Q4": batch_ms(duck, native, QUERIES["Q4"], 300, 1),
    }
    if os.path.exists(parquet_path):
        parquet = SETUP_PARQUET.format(parquet=parquet_path)
        check_correctness(duck, parquet, ref)
        result["configs"]["parquet_t1"] = timer_medians(duck, parquet, 1)
        result["configs"]["parquet_t4"] = timer_medians(duck, parquet, 4)
    print(json.dumps(result))


if __name__ == "__main__":
    main()
