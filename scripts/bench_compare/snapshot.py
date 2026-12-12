"""Build the public snapshot from measured samples, never from console tables."""
import argparse
import datetime
import hashlib
import json
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from gen_dataset import SEED

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
OUT = ROOT / "docs/benchmark.json"
SQL = (ROOT / "crates/bench/compare.sql").read_text().splitlines()
ROWS = 1_000_000
KEYS = [(731947 + i * 104729) % ROWS for i in range(18)]


def run(*args, **kwargs):
    return subprocess.check_output(args, cwd=ROOT, text=True, **kwargs).strip()


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def measure(fn):
    samples, results = [], []
    for i, key in enumerate(KEYS):
        start = time.perf_counter_ns()
        rows = fn(key)
        ns = time.perf_counter_ns() - start
        if i >= 3:
            samples.append(ns)
            results.append([item for row in rows for item in row])
    return dict(ns=samples, results=results)


def polars_worker():
    import polars as pl
    lf = pl.scan_parquet('events.parquet')
    agg = [pl.len(), pl.col("amount").sum()]
    queries = [lf.select(*agg), lf.filter(pl.col("amount") > 9900).select(*agg),
               lf.filter((pl.col("id") >= 500000) & (pl.col("id") < 501000)).select(*agg),
               None, lf.group_by("category").agg(*agg).sort("category")]
    def point(key):
        return lf.filter(pl.col("id") == key).select("amount").collect().rows()
    rows = [measure(point if q is None else lambda _, q=q: q.collect().rows()) for q in queries]
    print(json.dumps([pl.__version__, pl.thread_pool_size(), rows]))


def checked(rows, expected):
    if len(rows) != 5:
        raise ValueError("incomplete query set")
    samples = {}
    for i, row in enumerate(rows, 1):
        q = f"Q{i}"
        want = [[v] for v in expected[q]] if i == 4 else [expected[q]] * 15
        if row["results"] != want:
            raise ValueError(f"{q} result mismatch")
        times = row["ns"]
        if len(times) != 15 or not all(type(t) is int and t > 0 for t in times):
            raise ValueError(f"{q} invalid timing")
        samples[q] = times
    return samples


def cpu_name():
    if sys.platform == "darwin":
        return run("sysctl", "-n", "machdep.cpu.brand_string")
    if sys.platform == "linux":
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    return platform.processor() or platform.machine()


def build(work):
    import duckdb
    run("cargo", "build", "--release", "--locked", "--bin", "compare_native")
    run(sys.executable, HERE / "gen_dataset.py", str(ROWS), work)
    ref = json.loads((work / "reference.json").read_text())
    expected = {q: [ref[q]["count"], ref[q]["sum"]] for q in ("Q1", "Q2", "Q3")}
    expected["Q5"] = [v for i in range(16) for v in (i, ref["Q5"]["counts"][i], ref["Q5"]["sums"][i])]
    points = set(KEYS[3:])
    values = {}
    with (work / "events.csv").open() as f:
        next(f)
        for i, line in enumerate(f):
            if i in points:
                values[i] = int(line.split(",")[2])
    expected["Q4"] = [values[k] for k in KEYS[3:]]
    load = os.getloadavg()[0]
    start = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")
    samples = {}
    native = list(map(json.loads, run(ROOT / "target/release/compare_native").splitlines()))
    samples["rul-sqlite"] = checked(native[6:], expected)
    samples["SQLite"] = checked(native[1:6], expected)
    with duckdb.connect() as db:
        db.execute("SET threads=1")
        db.execute("""CREATE TABLE source AS SELECT id::BIGINT id, category::INTEGER category,
                   amount::DOUBLE amount FROM read_csv(?, header=true)""", [str(work / "events.csv")])
        db.execute("COPY source TO ? (FORMAT PARQUET)", [str(work / "events.parquet")])
        for mode in ("memory", "Parquet"):
            if mode == "memory":
                db.execute("CREATE VIEW events AS SELECT * FROM source")
            else:
                db.read_parquet(str(work / "events.parquet")).create_view("events", replace=True)
            for threads in (1, 4):
                db.execute(f"SET threads={threads}")
                samples[f"DuckDB {mode} t{threads}"] = checked([
                    measure(lambda key, sql=sql: db.execute(sql, [key] if '?' in sql else []).fetchall())
                    for sql in SQL], expected)
    for threads in (1, 4):
        version, pool, rows = json.loads(subprocess.check_output(
            [sys.executable, __file__, "--polars"], cwd=work,
            env=dict(os.environ, POLARS_MAX_THREADS=str(threads))))
        if pool != threads:
            raise ValueError("unexpected Polars thread count")
        samples[f"Polars Parquet t{threads}"] = checked(rows, expected)
    wasm = json.loads(run("node", HERE / "wasm.mjs"))
    samples["WASM (Node.js)"] = checked(wasm, expected)
    return dict(schema=1, startedUTC=start, load1m=load, logicalCPUs=os.cpu_count(), machine=platform.machine(), os=platform.system(),
                cpu=cpu_name(),
                versions=dict(DuckDB=duckdb.__version__, Polars=version, SQLite=native[0]["sqlite"],
                              Node=run("node", "-v"), Rust=run("rustc", "--version"), Python=platform.python_version()),
                revision=run("git", "rev-parse", "HEAD"),
                rows=ROWS, seed=hex(SEED), csvSHA256=sha(work / "events.csv"),
                wasmSHA256=sha(ROOT / "docs/wasm/rul_sqlite_wasm_bg.wasm"),
                sql=SQL, keys=KEYS[3:], expected=expected, warmups=3, samplesNS=samples)


if __name__ == "__main__":
    if sys.argv[1:] == ["--polars"]:
        polars_worker()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("--verify", action="store_true", help="compare deterministic fields without publishing timings")
        args = parser.parse_args()
        with tempfile.TemporaryDirectory() as tmp:
            result = build(Path(tmp))
        for name, samples in result["samplesNS"].items():
            print(name, [statistics.median(x) / 1e6 for x in samples.values()])
        if args.verify:
            # Preserve the fresh, reference-checked samples for review when the
            # shipped module changed. Publication still requires every check below.
            candidate = ROOT / "target/candidate-benchmark.json"
            candidate.write_text(json.dumps(result, indent=2) + "\n")
            published = json.loads(OUT.read_text())
            for field in ("schema", "rows", "seed", "csvSHA256", "wasmSHA256", "sql", "keys", "expected", "warmups"):
                if result[field] != published[field]:
                    raise ValueError(f"published {field} differs from rerun")
            for engine, sample in result["samplesNS"].items():
                if engine != "WASM (Node.js)" and engine != "rul-sqlite":
                    name = engine.split()[0]
                    if published["versions"][name] != result["versions"][name]:
                        raise ValueError(f"{name} version mismatch")
                for query in sample:
                    times = published["samplesNS"][engine][query]
                    if len(times) != 15 or not all(type(t) is int and t > 0 for t in times):
                        raise ValueError(f"invalid published timings for {engine} {query}")
            candidate.replace(ROOT / "target/benchmark.json")
            sys.exit(0)
        OUT.with_suffix(".tmp").write_text(json.dumps(result, indent=2) + "\n")
        OUT.with_suffix(".tmp").replace(OUT)
