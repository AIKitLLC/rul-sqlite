"""Interleave the old and new Rul Q2 on one snapshot with four DuckDB configurations."""
import datetime
import json
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import duckdb
from snapshot import HERE, ROOT, ROWS, SEED, SQL, cpu_name, run, sha


def paired(work):
    run("cargo", "build", "--release", "--locked", "--bin", "q2_pairs")
    run(sys.executable, HERE / "gen_dataset.py", str(ROWS), work)
    ref = json.loads((work / "reference.json").read_text())["Q2"]
    expected = [ref["count"], ref["sum"]]
    csv = work / "events.csv"
    parquet = work / "events.parquet"
    sql = SQL[1]
    modes = ["before", "after", "memory t1", "memory t4", "Parquet t1", "Parquet t4"]
    samples = {name: [] for name in modes}
    started = datetime.datetime.now(datetime.timezone.utc).isoformat()
    load = os.getloadavg()[0]
    with duckdb.connect() as db1, duckdb.connect() as db4, subprocess.Popen(
        [ROOT / "target/release/q2_pairs"], text=True, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, cwd=ROOT
    ) as worker:
        setup = json.loads(worker.stdout.readline())
        # Independent pools. Changing thread counts inside a round would
        # repeatedly restart DuckDB workers and bias the first query.
        for db in (db1, db4):
            db.execute("SET threads=1")
            db.execute("""CREATE TABLE events AS SELECT id::BIGINT id, category::INTEGER category,
                       amount::DOUBLE amount FROM read_csv(?, header=true)""", [str(csv)])
        db1.execute("COPY events TO ? (FORMAT PARQUET)", [str(parquet)])
        db4.execute("SET threads=4")
        for db in (db1, db4):
            db.read_parquet(str(parquet)).create_view("on_disk")
        for i in range(-6, 60):
            # Each path occupies every position once every six rounds.
            start = i % len(modes)
            # Reverse every other cycle to balance which Rul plan goes first.
            order = modes[start:] + modes[:start]
            if (i // len(modes)) % 2:
                order.reverse()
            for mode in order:
                if mode in ("before", "after"):
                    worker.stdin.write(mode + "\n")
                    worker.stdin.flush()
                    result = json.loads(worker.stdout.readline())
                    elapsed, row = result["ns"], result["row"]
                else:
                    db = db1 if mode.endswith("t1") else db4
                    statement = sql if mode.startswith("memory") else sql.replace("events", "on_disk")
                    t = time.perf_counter_ns()
                    rows = db.execute(statement).fetchall()
                    elapsed = time.perf_counter_ns() - t
                    if len(rows) != 1:
                        raise ValueError(rows)
                    row = list(rows[0])
                if row != expected or elapsed <= 0:
                    raise ValueError((mode, row, elapsed, expected))
                if i >= 0:
                    samples[mode].append(elapsed)
        worker.stdin.close()
        if worker.wait():
            raise RuntimeError("native worker failed")
    return dict(startedUTC=started, load1m=load, logicalCPUs=os.cpu_count(),
                rustflags=os.environ.get("RUSTFLAGS", ""), revision=run("git", "rev-parse", "HEAD"), cpu=cpu_name(), os=platform.platform(),
                rust=run("rustc", "-V"), duckdb=duckdb.__version__, python=platform.python_version(),
                rows=ROWS, seed=hex(SEED), csvSHA256=sha(csv), sql=sql, expected=expected,
                warmups=6, setupNS=setup, samplesNS=samples,
                medianNS={k: statistics.median(v) for k, v in samples.items()},
                p95NS={k: sorted(v)[56] for k, v in samples.items()})


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        print(json.dumps(paired(Path(tmp)), indent=2))
