"""Build the public snapshot from measured samples, never from console tables."""
import argparse
import datetime
import hashlib
import json
import math
import os
import platform
import re
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from gen_dataset import SEED

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
OUT = ROOT / "docs/benchmark.json"
SQL = (ROOT / "crates/bench/compare.sql").read_text().splitlines()
ROWS = 1_000_000
KEYS = [(731947 + i * 104729) % ROWS for i in range(18)]
RSS_POLL_SECONDS = 0.02

DISK_KINDS = {
    "rul-sqlite": "L4 F1 compressed store",
    "SQLite": "SQLite .db file",
    "DuckDB memory t1": "DuckDB .duckdb file",
    "DuckDB memory t4": "DuckDB .duckdb file",
    "DuckDB Parquet t1": "Parquet file",
    "DuckDB Parquet t4": "Parquet file",
    "Polars Parquet t1": "Parquet file",
    "Polars Parquet t4": "Parquet file",
    "WASM (Node.js)": "IndexedDB 3×f64 buffers",
}


def run(*args, **kwargs):
    return subprocess.check_output(args, cwd=ROOT, text=True, **kwargs).strip()


def resolve_snapshot_revision(env=None, cwd=ROOT):
    """Return the commit SHA to record for this snapshot.

    On pull_request CI runs, GitHub checks out an ephemeral refs/pull/N/merge
    commit that is never an ancestor of the PR branch (#270). Passing
    RUL_SNAPSHOT_REVISION lets CI record the real PR head commit instead while
    still verifying it resolves to a commit in HEAD's ancestry.
    """
    source = os.environ if env is None else env
    override = (source.get("RUL_SNAPSHOT_REVISION") or "").strip()
    if not override:
        return subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=cwd, text=True
        ).strip()
    if not re.fullmatch(r"[0-9a-fA-F]{7,64}", override):
        raise ValueError(f"invalid RUL_SNAPSHOT_REVISION {override!r}")
    resolved = subprocess.run(
        ["git", "rev-parse", "--verify", f"{override}^{{commit}}"],
        cwd=cwd,
        text=True,
        capture_output=True,
    )
    if resolved.returncode != 0:
        raise ValueError(f"RUL_SNAPSHOT_REVISION {override} is not a valid commit")
    commit = resolved.stdout.strip()
    ancestor = subprocess.run(
        ["git", "merge-base", "--is-ancestor", commit, "HEAD"],
        cwd=cwd,
    ).returncode
    if ancestor != 0:
        raise ValueError(
            f"RUL_SNAPSHOT_REVISION {commit} is not an ancestor of HEAD"
        )
    return commit


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sample_mem_bytes(pid):
    """Return `(rss_bytes, hwm_bytes)` for `pid`, or `(None, None)` if unavailable."""
    if sys.platform == "linux":
        rss = hwm = None
        try:
            with open(f"/proc/{pid}/status", encoding="utf-8") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        rss = int(line.split()[1]) * 1024
                    elif line.startswith("VmHWM:"):
                        hwm = int(line.split()[1]) * 1024
                    if rss is not None and hwm is not None:
                        break
        except OSError:
            return None, None
        return rss, hwm
    if sys.platform == "darwin":
        try:
            out = subprocess.check_output(
                ["ps", "-o", "rss=", "-p", str(pid)],
                stderr=subprocess.DEVNULL,
                text=True,
            ).strip()
            return (int(out) * 1024, None) if out else (None, None)
        except (OSError, subprocess.SubprocessError, ValueError):
            return None, None
    return None, None


def summarize_resource(
    rss_samples, ru_maxrss, cpu_s, wall_s, disk_bytes, disk_kind, hwm_samples=None
):
    """Summarize OS resource usage from an isolated engine subprocess."""
    valid_samples = [int(x) for x in rss_samples if isinstance(x, (int, float)) and x > 0]
    valid_hwm = [int(x) for x in (hwm_samples or []) if isinstance(x, (int, float)) and x > 0]
    if valid_hwm:
        # Linux /proc/<pid>/status VmHWM belongs strictly to the exec'd child mm_struct
        # and avoids inheriting the parent's RSS floor across vfork/fork.
        peak_rss = max(max(valid_hwm), max(valid_samples, default=0))
    else:
        peak_from_os = int(ru_maxrss * (1 if sys.platform == "darwin" else 1024))
        peak_rss = max(peak_from_os, max(valid_samples, default=0))
    if not valid_samples:
        valid_samples = [peak_rss]
    avg_rss = min(peak_rss, int(round(statistics.mean(valid_samples))))
    wall_s = max(float(wall_s), 1e-9)
    cpu_s = max(float(cpu_s), 0.0)
    return dict(
        avgRSSBytes=avg_rss,
        peakRSSBytes=peak_rss,
        avgCPUPct=round((cpu_s / wall_s) * 100.0, 1),
        cpuMS=round(cpu_s * 1000.0, 2),
        wallMS=round(wall_s * 1000.0, 2),
        rssSamples=len(valid_samples),
        diskBytes=int(disk_bytes),
        diskKind=str(disk_kind),
    )


def run_measured(cmd, *, cwd=ROOT, env=None, disk_bytes, disk_kind, poll_s=RSS_POLL_SECONDS):
    """Run `cmd` in an isolated child process and return `(stdout, resource_dict)`."""
    proc = subprocess.Popen(
        [str(c) for c in cmd],
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    out_chunks, err_chunks = [], []
    t_out = threading.Thread(target=lambda: out_chunks.append(proc.stdout.read()))
    t_err = threading.Thread(target=lambda: err_chunks.append(proc.stderr.read()))
    t_out.start()
    t_err.start()

    rss_samples = []
    hwm_samples = []
    t0 = time.perf_counter()
    ru = None
    try:
        while True:
            rss, hwm = sample_mem_bytes(proc.pid)
            if rss:
                rss_samples.append(rss)
            if hwm:
                hwm_samples.append(hwm)
            pid, status, rusage = os.wait4(proc.pid, os.WNOHANG)
            if pid != 0:
                proc.returncode = os.waitstatus_to_exitcode(status)
                ru = rusage
                break
            time.sleep(poll_s)
    finally:
        if ru is None:
            proc.kill()
            _, status, ru = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
        t_out.join()
        t_err.join()
        proc.stdout.close()
        proc.stderr.close()

    wall_s = time.perf_counter() - t0
    stdout = "".join(out_chunks).strip()
    stderr = "".join(err_chunks).strip()
    if proc.returncode != 0:
        raise subprocess.CalledProcessError(proc.returncode, cmd, output=stdout, stderr=stderr)

    resource = summarize_resource(
        rss_samples,
        ru.ru_maxrss,
        ru.ru_utime + ru.ru_stime,
        wall_s,
        disk_bytes,
        disk_kind,
        hwm_samples=hwm_samples,
    )
    return stdout, resource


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


def prep_duckdb_worker(csv_path, duckdb_path, parquet_path):
    import duckdb

    with duckdb.connect(str(duckdb_path)) as db:
        db.execute("SET threads=1")
        db.execute(
            """CREATE TABLE events AS SELECT id::BIGINT id, category::INTEGER category,
               amount::DOUBLE amount FROM read_csv(?, header=true)""",
            [str(csv_path)],
        )
        db.execute("COPY events TO ? (FORMAT PARQUET)", [str(parquet_path)])
        db.execute("CHECKPOINT")
    print(
        json.dumps(
            dict(
                version=duckdb.__version__,
                parquetBytes=Path(parquet_path).stat().st_size,
                duckdbBytes=Path(duckdb_path).stat().st_size,
            )
        )
    )


def duckdb_worker(mode, threads):
    import duckdb

    threads = int(threads)
    with duckdb.connect() as db:
        db.execute(f"SET threads={threads}")
        if mode == "memory":
            db.execute(
                """CREATE TABLE events AS SELECT id::BIGINT id, category::INTEGER category,
                   amount::DOUBLE amount FROM read_parquet('events.parquet')"""
            )
        elif mode == "Parquet":
            db.read_parquet("events.parquet").create_view("events", replace=True)
        else:
            raise ValueError(f"unexpected DuckDB mode: {mode}")
        rows = [
            measure(lambda key, sql=sql: db.execute(sql, [key] if "?" in sql else []).fetchall())
            for sql in SQL
        ]
    print(json.dumps([duckdb.__version__, rows]))


def polars_worker():
    import polars as pl

    lf = pl.scan_parquet("events.parquet")
    agg = [pl.len(), pl.col("amount").sum()]
    queries = [
        lf.select(*agg),
        lf.filter(pl.col("amount") > 9900).select(*agg),
        lf.filter((pl.col("id") >= 500000) & (pl.col("id") < 501000)).select(*agg),
        None,
        lf.group_by("category").agg(*agg).sort("category"),
    ]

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


def validate_resources(resources, engines):
    """Validate that every engine carries well-formed RAM, CPU, and Disk resource metrics."""
    if not isinstance(resources, dict):
        raise ValueError("missing or invalid resources map")
    for engine in engines:
        r = resources.get(engine)
        if not isinstance(r, dict):
            raise ValueError(f"missing resources for {engine}")
        for int_key in ("avgRSSBytes", "peakRSSBytes", "rssSamples", "diskBytes"):
            val = r.get(int_key)
            if type(val) is not int or val <= 0:
                raise ValueError(f"invalid {int_key} for {engine}: {val!r}")
        if r["avgRSSBytes"] > r["peakRSSBytes"]:
            raise ValueError(f"avgRSSBytes > peakRSSBytes for {engine}")
        for num_key in ("avgCPUPct", "cpuMS", "wallMS"):
            val = r.get(num_key)
            if not isinstance(val, (int, float)) or isinstance(val, bool) or not math.isfinite(val):
                raise ValueError(f"invalid {num_key} for {engine}: {val!r}")
            if num_key == "wallMS" and val <= 0:
                raise ValueError(f"non-positive wallMS for {engine}: {val!r}")
            if val < 0:
                raise ValueError(f"negative {num_key} for {engine}: {val!r}")
        if not isinstance(r.get("diskKind"), str) or not r["diskKind"].strip():
            raise ValueError(f"invalid diskKind for {engine}")


def cpu_name():
    if sys.platform == "darwin":
        return run("sysctl", "-n", "machdep.cpu.brand_string")
    if sys.platform == "linux":
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    return platform.processor() or platform.machine()


def build(work):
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

    # Prepare deterministic on-disk footprints in a subprocess so the parent
    # stays lean and never imports DuckDB before measuring child processes.
    parquet_path = work / "events.parquet"
    duckdb_path = work / "events.duckdb"
    prep = json.loads(
        run(
            sys.executable,
            __file__,
            "--prep-duckdb",
            str(work / "events.csv"),
            str(duckdb_path),
            str(parquet_path),
        )
    )
    parquet_bytes = prep["parquetBytes"]
    duckdb_bytes = prep["duckdbBytes"]
    duck_version = prep["version"]

    native_bin = ROOT / "target/release/compare_native"
    native_disk = json.loads(run(native_bin, "--disk-footprint", str(work / "native-disk")))
    wasm_disk_bytes = ROWS * 3 * 8  # 3 Float64Array column buffers stored in IndexedDB

    load = os.getloadavg()[0]
    start = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")
    samples = {}
    resources = {}

    rul_out, resources["rul-sqlite"] = run_measured(
        [native_bin, "--only", "rul-sqlite"],
        disk_bytes=native_disk["rul-sqlite"],
        disk_kind=DISK_KINDS["rul-sqlite"],
    )
    samples["rul-sqlite"] = checked(list(map(json.loads, rul_out.splitlines())), expected)

    sql_out, resources["SQLite"] = run_measured(
        [native_bin, "--only", "sqlite"],
        disk_bytes=native_disk["SQLite"],
        disk_kind=DISK_KINDS["SQLite"],
    )
    sql_lines = list(map(json.loads, sql_out.splitlines()))
    sqlite_version = sql_lines[0]["sqlite"]
    samples["SQLite"] = checked(sql_lines[1:], expected)

    for mode in ("memory", "Parquet"):
        dbytes = duckdb_bytes if mode == "memory" else parquet_bytes
        for threads in (1, 4):
            eng = f"DuckDB {mode} t{threads}"
            out, resources[eng] = run_measured(
                [sys.executable, __file__, "--duckdb", mode, str(threads)],
                cwd=work,
                disk_bytes=dbytes,
                disk_kind=DISK_KINDS[eng],
            )
            duck_version, rows = json.loads(out)
            samples[eng] = checked(rows, expected)

    polars_version = None
    for threads in (1, 4):
        eng = f"Polars Parquet t{threads}"
        out, resources[eng] = run_measured(
            [sys.executable, __file__, "--polars"],
            cwd=work,
            env=dict(os.environ, POLARS_MAX_THREADS=str(threads)),
            disk_bytes=parquet_bytes,
            disk_kind=DISK_KINDS[eng],
        )
        polars_version, pool, rows = json.loads(out)
        if pool != threads:
            raise ValueError("unexpected Polars thread count")
        samples[eng] = checked(rows, expected)

    wasm_out, resources["WASM (Node.js)"] = run_measured(
        ["node", HERE / "wasm.mjs"],
        disk_bytes=wasm_disk_bytes,
        disk_kind=DISK_KINDS["WASM (Node.js)"],
    )
    samples["WASM (Node.js)"] = checked(json.loads(wasm_out), expected)

    validate_resources(resources, samples.keys())
    return dict(
        schema=1,
        startedUTC=start,
        load1m=load,
        logicalCPUs=os.cpu_count(),
        machine=platform.machine(),
        os=platform.system(),
        cpu=cpu_name(),
        versions=dict(
            DuckDB=duck_version,
            Polars=polars_version,
            SQLite=sqlite_version,
            Node=run("node", "-v"),
            Rust=run("rustc", "--version"),
            Python=platform.python_version(),
        ),
        revision=resolve_snapshot_revision(),
        rows=ROWS,
        seed=hex(SEED),
        csvSHA256=sha(work / "events.csv"),
        wasmSHA256=sha(ROOT / "docs/wasm/rul_sqlite_wasm_bg.wasm"),
        sql=SQL,
        keys=KEYS[3:],
        expected=expected,
        warmups=3,
        samplesNS=samples,
        resources=resources,
    )


if __name__ == "__main__":
    if sys.argv[1:] == ["--polars"]:
        polars_worker()
    elif len(sys.argv) == 4 and sys.argv[1] == "--duckdb":
        duckdb_worker(sys.argv[2], sys.argv[3])
    elif len(sys.argv) == 5 and sys.argv[1] == "--prep-duckdb":
        prep_duckdb_worker(sys.argv[2], sys.argv[3], sys.argv[4])
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument(
            "--verify",
            action="store_true",
            help="compare deterministic fields without publishing timings",
        )
        args = parser.parse_args()
        with tempfile.TemporaryDirectory() as tmp:
            result = build(Path(tmp))
        for name, samples in result["samplesNS"].items():
            res = result["resources"][name]
            print(
                name,
                [statistics.median(x) / 1e6 for x in samples.values()],
                f"avgRAM={res['avgRSSBytes'] / 1048576:.1f}MiB",
                f"peakRAM={res['peakRSSBytes'] / 1048576:.1f}MiB",
                f"avgCPU={res['avgCPUPct']:.1f}%",
                f"disk={res['diskBytes'] / 1048576:.2f}MiB",
            )
        if args.verify:
            # Preserve the fresh, reference-checked samples for review when the
            # shipped module changed. Publication still requires every check below.
            candidate = ROOT / "target/candidate-benchmark.json"
            candidate.write_text(json.dumps(result, indent=2) + "\n")
            published = json.loads(OUT.read_text())
            for field in (
                "schema",
                "rows",
                "seed",
                "csvSHA256",
                "wasmSHA256",
                "sql",
                "keys",
                "expected",
                "warmups",
            ):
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
            validate_resources(published.get("resources"), result["samplesNS"].keys())
            # The published snapshot must describe code in HEAD's history.
            # Strict equality with HEAD is impossible by construction (the
            # publishing commit necessarily follows the generating run), so
            # require ancestry and report the distance instead of letting a
            # stale or foreign revision stay silently green (#270).
            revision = published.get("revision")
            if not isinstance(revision, str) or not revision:
                raise ValueError("published revision missing")
            ancestor = subprocess.run(
                ["git", "merge-base", "--is-ancestor", revision, "HEAD"],
                cwd=ROOT,
            ).returncode
            if ancestor != 0:
                raise ValueError(
                    f"published revision {revision} is not an ancestor of HEAD"
                )
            behind = run("git", "rev-list", "--count", f"{revision}..HEAD")
            print(
                f"published snapshot revision {revision[:12]} "
                f"is {behind} commit(s) behind HEAD"
            )
            candidate.replace(ROOT / "target/benchmark.json")
            sys.exit(0)
        OUT.with_suffix(".tmp").write_text(json.dumps(result, indent=2) + "\n")
        OUT.with_suffix(".tmp").replace(OUT)
