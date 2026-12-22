#!/usr/bin/env python3
"""Issue #42 Scale-Matrix Harness: 1M / 10M / 100M rows vs DuckDB 2.0.1 & SQLite.

Runs every (scale, engine, thread-count) in its own isolated OS subprocess
wrapped by `/usr/bin/time -l` (macOS, bytes) or `/usr/bin/time -v` (Linux, KiB)
so Peak RSS (`ru_maxrss`) is measured cleanly with zero cross-engine memory
contamination.

Every engine verifies exact equality against `reference.json` BEFORE timing:
  - Q1: SELECT COUNT(*), SUM(amount) FROM events
  - Q2: SELECT COUNT(*), SUM(amount) FROM events WHERE amount > 9900
  - Q5: SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category

Usage:
  /tmp/rulite-scale-venv/bin/python scripts/bench_compare/scale_matrix.py \\
      --bin target/release/scale_matrix \\
      --scales 1000000,10000000,100000000 \\
      --out-json docs/bench_compare_scale_2026-12-21.json
"""

from __future__ import annotations

import argparse
import gc
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

QUERIES = {
    "Q1": "SELECT COUNT(*), SUM(amount) FROM events",
    "Q2": "SELECT COUNT(*), SUM(amount) FROM events WHERE amount > 9900",
    "Q5": "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category",
}

CHUNK_ROWS = 2_000_000


def parse_maxrss_mib(stderr: str) -> float | None:
    if sys.platform == "darwin":
        m = re.search(r"(\d+)\s+maximum resident set size", stderr)
        if m:
            return round(int(m.group(1)) / (1024.0 * 1024.0), 2)
    else:
        m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr)
        if m:
            return round(int(m.group(1)) / 1024.0, 2)
    return None


def run_measured_subprocess(cmd: list[str], timeout: float = 600.0) -> tuple[dict, float | None]:
    time_cmd = ["/usr/bin/time", "-l"] if sys.platform == "darwin" else ["/usr/bin/time", "-v"]
    full_cmd = time_cmd + cmd
    p = subprocess.run(
        full_cmd,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    rss_mib = parse_maxrss_mib(p.stderr)
    if p.returncode != 0:
        raise RuntimeError(
            f"Command failed (rc={p.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{p.stdout}\nSTDERR:\n{p.stderr}"
        )
    lines = [ln.strip() for ln in p.stdout.splitlines() if ln.strip()]
    if not lines:
        raise RuntimeError(f"No JSON output from {' '.join(cmd)}\nSTDERR:\n{p.stderr}")
    payload = json.loads(lines[-1])
    payload["peak_rss_mib"] = rss_mib
    return payload, rss_mib


def duckdb_worker(work_dir: str, rows: int, threads: int, warmup: int, reps: int) -> None:
    """Isolated DuckDB subprocess: chunk-loads native table, checks exactness, times Q1/Q2/Q5."""
    import duckdb
    import numpy as np
    import pyarrow as pa

    wdir = Path(work_dir)
    ref = json.loads((wdir / "reference.json").read_text())
    assert ref["rows"] == rows, f"reference rows {ref['rows']} != {rows}"

    con = duckdb.connect(":memory:")
    con.execute(f"PRAGMA threads={threads};")
    con.execute("CREATE TABLE events(id BIGINT, category INTEGER, amount DOUBLE);")

    t_load = time.perf_counter()
    with (
        open(wdir / "id.i64", "rb") as f_id,
        open(wdir / "category.i32", "rb") as f_cat,
        open(wdir / "amount.f64", "rb") as f_amt,
    ):
        loaded = 0
        while loaded < rows:
            n = min(CHUNK_ROWS, rows - loaded)
            arr_id = np.fromfile(f_id, dtype="<i8", count=n)
            arr_cat = np.fromfile(f_cat, dtype="<i4", count=n)
            arr_amt = np.fromfile(f_amt, dtype="<f8", count=n)
            assert len(arr_id) == n and len(arr_cat) == n and len(arr_amt) == n
            tbl = pa.table(
                {
                    "id": pa.array(arr_id),
                    "category": pa.array(arr_cat),
                    "amount": pa.array(arr_amt),
                }
            )
            con.register("_chunk", tbl)
            con.execute("INSERT INTO events SELECT id, category, amount FROM _chunk;")
            con.unregister("_chunk")
            del tbl, arr_id, arr_cat, arr_amt
            loaded += n
    gc.collect()
    load_ms = (time.perf_counter() - t_load) * 1000.0

    # --- EXACT EQUALITY GATE BEFORE TIMING ---
    q1_res = con.execute(QUERIES["Q1"]).fetchall()
    assert len(q1_res) == 1, f"DuckDB Q1 row count {len(q1_res)}"
    q1_cnt, q1_sum = int(q1_res[0][0]), float(q1_res[0][1])
    assert q1_cnt == ref["Q1"]["count"], f"DuckDB Q1 count {q1_cnt} != {ref['Q1']['count']}"
    assert q1_sum.is_integer() and int(q1_sum) == ref["Q1"]["sum"], (
        f"DuckDB Q1 sum {q1_sum} != {ref['Q1']['sum']}"
    )

    q2_res = con.execute(QUERIES["Q2"]).fetchall()
    assert len(q2_res) == 1, f"DuckDB Q2 row count {len(q2_res)}"
    q2_cnt, q2_sum = int(q2_res[0][0]), float(q2_res[0][1])
    assert q2_cnt == ref["Q2"]["count"], f"DuckDB Q2 count {q2_cnt} != {ref['Q2']['count']}"
    assert q2_sum.is_integer() and int(q2_sum) == ref["Q2"]["sum"], (
        f"DuckDB Q2 sum {q2_sum} != {ref['Q2']['sum']}"
    )

    q5_res = con.execute(QUERIES["Q5"]).fetchall()
    assert len(q5_res) == 16, f"DuckDB Q5 group count {len(q5_res)}"
    for g, (cat, cnt, sm) in enumerate(q5_res):
        assert int(cat) == g, f"DuckDB Q5 order mismatch at {g}: {cat}"
        assert int(cnt) == ref["Q5"]["counts"][g], (
            f"DuckDB Q5 count mismatch {g}: {cnt} != {ref['Q5']['counts'][g]}"
        )
        assert float(sm).is_integer() and int(sm) == ref["Q5"]["sums"][g], (
            f"DuckDB Q5 sum mismatch {g}: {sm} != {ref['Q5']['sums'][g]}"
        )

    def measure(sql: str) -> dict:
        for _ in range(warmup):
            con.execute(sql).fetchall()
        samples = []
        for _ in range(reps):
            t0 = time.perf_counter_ns()
            con.execute(sql).fetchall()
            samples.append((time.perf_counter_ns() - t0) / 1_000_000.0)
        return {
            "median_ms": round(statistics.median(samples), 4),
            "min_ms": round(min(samples), 4),
            "max_ms": round(max(samples), 4),
            "samples_ms": [round(s, 4) for s in samples],
        }

    out = {
        "status": "OK",
        "engine": "duckdb",
        "version": duckdb.__version__,
        "rows": rows,
        "threads": threads,
        "warmup": warmup,
        "reps": reps,
        "load_ms": round(load_ms, 2),
        "Q1": measure(QUERIES["Q1"]),
        "Q2": measure(QUERIES["Q2"]),
        "Q5": measure(QUERIES["Q5"]),
        "verified": {
            "q1_count": q1_cnt,
            "q1_sum": int(q1_sum),
            "q2_count": q2_cnt,
            "q2_sum": int(q2_sum),
        },
    }
    print(json.dumps(out))


def host_info() -> dict:
    info: dict = {
        "platform": platform.platform(),
        "machine": platform.machine(),
        "ncpu": os.cpu_count() or 1,
        "python": platform.python_version(),
        "rustflags": os.environ.get("RUSTFLAGS", ""),
    }
    p_rustc = subprocess.run(["rustc", "--version"], capture_output=True, text=True)
    if p_rustc.returncode == 0 and p_rustc.stdout.strip():
        info["rustc"] = p_rustc.stdout.strip()
    if sys.platform == "darwin":
        for key, sysctl_key in [
            ("cpu_brand", "machdep.cpu.brand_string"),
            ("p_cores", "hw.perflevel0.logicalcpu"),
            ("e_cores", "hw.perflevel1.logicalcpu"),
            ("ram_bytes", "hw.memsize"),
        ]:
            p = subprocess.run(["sysctl", "-n", sysctl_key], capture_output=True, text=True)
            if p.returncode == 0 and p.stdout.strip():
                val = p.stdout.strip()
                info[key] = int(val) if val.isdigit() else val
        if "ram_bytes" in info:
            info["ram_gib"] = round(info["ram_bytes"] / (1024**3), 1)
    return info


def default_schedule(rows: int) -> tuple[int, int]:
    if rows <= 1_000_000:
        return (3, 15)
    if rows <= 10_000_000:
        return (2, 7)
    return (1, 3)


def main() -> None:
    parser = argparse.ArgumentParser(description="Issue #42 1M/10M/100M scale-matrix benchmark")
    parser.add_argument("--duckdb-worker", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--work-dir", default="/tmp/rulite-scale-work")
    parser.add_argument("--rows", type=int, default=0)
    parser.add_argument("--threads", type=int, default=1)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument("--bin", default="target/release/scale_matrix")
    parser.add_argument("--scales", default="1000000,10000000,100000000")
    parser.add_argument("--out-json", default="")
    parser.add_argument("--sqlite-max-secs", type=float, default=240.0)
    parser.add_argument("--keep-work", action="store_true")
    args = parser.parse_args()

    if args.duckdb_worker:
        duckdb_worker(args.work_dir, args.rows, args.threads, args.warmup, args.reps)
        return

    hinfo = host_info()
    ncpu = hinfo["ncpu"]
    scales = [int(s.strip()) for s in args.scales.split(",") if s.strip()]
    bin_path = str(Path(args.bin).resolve())
    script_path = str(Path(__file__).resolve())
    work_root = Path(args.work_dir)
    work_root.mkdir(parents=True, exist_ok=True)

    # Thread counts to sweep: 1, 4, 8, and all cores (filtered to <= ncpu)
    thread_counts = sorted({t for t in (1, 4, 8, ncpu) if t <= ncpu})

    report: dict = {
        "host": hinfo,
        "binary": bin_path,
        "thread_counts": thread_counts,
        "scales": {},
    }

    for n in scales:
        warmup, reps = default_schedule(n)
        scale_dir = work_root / str(n)
        print(f"\n=== SCALE N={n:,} (warmup={warmup}, reps={reps}) ===", file=sys.stderr, flush=True)

        # 1. Export binary columns + exact integer reference
        exp_payload, _ = run_measured_subprocess(
            [bin_path, "--export", str(scale_dir), "--rows", str(n)],
            timeout=600.0,
        )
        ref = json.loads((scale_dir / "reference.json").read_text())
        print(
            f"  [export] {exp_payload['export_ms']:.1f} ms  Q1.sum={ref['Q1']['sum']}  "
            f"Q2.cnt={ref['Q2']['count']}",
            file=sys.stderr,
            flush=True,
        )

        scale_entry: dict = {
            "rows": n,
            "warmup": warmup,
            "reps": reps,
            "reference": ref,
            "runs": {},
        }

        def verify_against_ref(label: str, payload: dict) -> None:
            if payload.get("status") != "OK":
                return
            v = payload["verified"]
            assert v["q1_count"] == ref["Q1"]["count"], f"{label} Q1 count mismatch"
            assert v["q1_sum"] == ref["Q1"]["sum"], f"{label} Q1 sum mismatch"
            assert v["q2_count"] == ref["Q2"]["count"], f"{label} Q2 count mismatch"
            assert v["q2_sum"] == ref["Q2"]["sum"], f"{label} Q2 sum mismatch"

        # 2. rulite runs (isolated process per thread count)
        for t in thread_counts:
            key = f"rulite_t{t}"
            res, rss = run_measured_subprocess(
                [
                    bin_path,
                    "--engine",
                    "rulite",
                    "--rows",
                    str(n),
                    "--threads",
                    str(t),
                    "--warmup",
                    str(warmup),
                    "--reps",
                    str(reps),
                ],
                timeout=600.0,
            )
            verify_against_ref(key, res)
            scale_entry["runs"][key] = res
            print(
                f"  [{key:11s}] Q1={res['Q1']['median_ms']:8.3f} ms  "
                f"Q2={res['Q2']['median_ms']:8.3f} ms (packed={res['q2_is_packed']})  "
                f"Q5={res['Q5']['median_ms']:8.3f} ms  RSS={rss} MiB",
                file=sys.stderr,
                flush=True,
            )

        # 3. DuckDB runs (isolated process per thread count)
        for t in thread_counts:
            key = f"duckdb_t{t}"
            res, rss = run_measured_subprocess(
                [
                    sys.executable,
                    script_path,
                    "--duckdb-worker",
                    "--work-dir",
                    str(scale_dir),
                    "--rows",
                    str(n),
                    "--threads",
                    str(t),
                    "--warmup",
                    str(warmup),
                    "--reps",
                    str(reps),
                ],
                timeout=600.0,
            )
            verify_against_ref(key, res)
            scale_entry["runs"][key] = res
            print(
                f"  [{key:11s}] Q1={res['Q1']['median_ms']:8.3f} ms  "
                f"Q2={res['Q2']['median_ms']:8.3f} ms  "
                f"Q5={res['Q5']['median_ms']:8.3f} ms  RSS={rss} MiB  (load={res['load_ms']:.0f} ms)",
                file=sys.stderr,
                flush=True,
            )

        # 4. SQLite run (isolated process, single-threaded)
        key = "sqlite_t1"
        res, rss = run_measured_subprocess(
            [
                bin_path,
                "--engine",
                "sqlite",
                "--rows",
                str(n),
                "--warmup",
                str(warmup),
                "--reps",
                str(reps),
                "--max-secs",
                str(args.sqlite_max_secs),
            ],
            timeout=max(600.0, args.sqlite_max_secs + 120.0),
        )
        verify_against_ref(key, res)
        scale_entry["runs"][key] = res
        if res["status"] == "OK":
            print(
                f"  [{key:11s}] Q1={res['Q1']['median_ms']:8.3f} ms  "
                f"Q2={res['Q2']['median_ms']:8.3f} ms  "
                f"Q5={res['Q5']['median_ms']:8.3f} ms  RSS={rss} MiB  (load={res['load_ms']:.0f} ms)",
                file=sys.stderr,
                flush=True,
            )
        else:
            print(
                f"  [{key:11s}] {res['status']}: {res.get('reason')}  RSS={rss} MiB",
                file=sys.stderr,
                flush=True,
            )

        report["scales"][str(n)] = scale_entry

        if not args.keep_work:
            shutil.rmtree(scale_dir, ignore_errors=True)

    out_text = json.dumps(report, indent=2)
    if args.out_json:
        Path(args.out_json).write_text(out_text + "\n")
        print(f"\nWrote {args.out_json}", file=sys.stderr)
    else:
        print(out_text)


if __name__ == "__main__":
    main()
