#!/usr/bin/env python3
"""Issue #40, step 2: DuckDB + VSS (HNSW) side of the comparison.

Loads the SAME data.bin / queries.bin the Rust side generated, builds
one HNSW index per metric (l2sq, cosine — DuckDB VSS fixes the metric
per index), runs the same k=10 queries, times them the same way as the
Rust side (warmup 3, median of 15, per-query averaged), and writes
results_duckdb_vss.json.

Fails loudly (exit 2, DuckDB version stated) if the VSS extension
cannot be loaded: first `INSTALL vss; LOAD vss;`, then a local
extension file from $DUCKDB_VSS_EXTENSION (see README for why a
proxied environment may need the local file).
"""
import json
import os
import statistics
import struct
import sys
import time

K = 10
N_QUERIES = 8
WARMUP = 3
TIMED_RUNS = 15


def fail(msg):
    import duckdb
    print(f"ERROR (duckdb {duckdb.__version__}): {msg}", file=sys.stderr)
    sys.exit(2)


def load_vss(con):
    try:
        con.execute("INSTALL vss; LOAD vss;")
        return "INSTALL vss"
    except Exception as e_install:
        path = os.environ.get("DUCKDB_VSS_EXTENSION")
        if path and os.path.exists(path):
            try:
                con.execute(f"LOAD '{path}';")
                return f"local extension file {path}"
            except Exception as e_local:
                fail(f"VSS failed via INSTALL ({e_install}) and via local file ({e_local})")
        fail(f"VSS extension could not be installed ({e_install}); "
             "set DUCKDB_VSS_EXTENSION to a downloaded vss.duckdb_extension (see README)")


def read_f32(path):
    with open(path, "rb") as f:
        raw = f.read()
    return struct.unpack(f"<{len(raw) // 4}f", raw)


def main():
    out_dir = sys.argv[1] if len(sys.argv) > 1 else "out"
    meta = json.load(open(os.path.join(out_dir, "results_rulite.json")))
    n, dim = meta["n"], meta["dim"]

    try:
        import duckdb
    except ImportError:
        fail("python package 'duckdb' is not installed (pip install duckdb)")

    data = read_f32(os.path.join(out_dir, "data.bin"))
    queries = read_f32(os.path.join(out_dir, "queries.bin"))
    assert len(data) == n * dim and len(queries) == N_QUERIES * dim

    db_path = os.path.join(out_dir, "vss.duckdb")
    if os.path.exists(db_path):
        os.remove(db_path)
    con = duckdb.connect(db_path)
    how = load_vss(con)
    con.execute("SET hnsw_enable_experimental_persistence = true;")

    results = {"duckdb_version": duckdb.__version__, "vss_load": how, "cases": []}
    for metric_name, vss_metric, dist_fn in [
        ("l2", "l2sq", "array_distance"),
        ("cosine", "cosine", "array_cosine_distance"),
    ]:
        table = f"emb_{metric_name}"
        t0 = time.perf_counter()
        con.execute(f"CREATE TABLE {table} (id INTEGER, v FLOAT[{dim}])")
        rows = [(i, list(data[i * dim:(i + 1) * dim])) for i in range(n)]
        con.executemany(f"INSERT INTO {table} VALUES (?, ?)", rows)
        insert_s = time.perf_counter() - t0
        t0 = time.perf_counter()
        con.execute(
            f"CREATE INDEX idx_{metric_name} ON {table} USING HNSW (v) "
            f"WITH (metric = '{vss_metric}')"
        )
        build_s = time.perf_counter() - t0

        def run_all():
            sets = []
            start = time.perf_counter()
            for qi in range(N_QUERIES):
                q = list(queries[qi * dim:(qi + 1) * dim])
                got = con.execute(
                    f"SELECT id FROM {table} ORDER BY {dist_fn}(v, ?::FLOAT[{dim}]) LIMIT {K}",
                    [q],
                ).fetchall()
                sets.append([r[0] for r in got])
            elapsed_ms = (time.perf_counter() - start) * 1000.0 / N_QUERIES
            return elapsed_ms, sets

        # Two HNSW search configurations: DuckDB defaults, and
        # hnsw_ef_search=200 (the documented recall/speed knob). Both
        # are printed; neither is cherry-picked.
        for ef_label, ef in [("default", None), ("ef_search=200", 200)]:
            if ef is None:
                con.execute("RESET hnsw_ef_search;")
            else:
                con.execute(f"SET hnsw_ef_search = {ef};")
            for _ in range(WARMUP):
                run_all()
            times, last_sets = [], None
            for _ in range(TIMED_RUNS):
                ms, last_sets = run_all()
                times.append(ms)
            results["cases"].append({
                "metric": metric_name,
                "variant": "unfiltered",
                "ef_search": ef_label,
                "duckdb_vss_median_ms_per_query": round(statistics.median(times), 4),
                "duckdb_vss_insert_s": round(insert_s, 4),
                "duckdb_vss_build_s": round(build_s, 4),
                "vss_top10": last_sets,
            })
            print(f"duckdb+vss {metric_name} ({ef_label}): insert={insert_s:.3}s "
                  f"index={build_s:.3}s median={statistics.median(times):.3f} ms/query")
        con.execute("RESET hnsw_ef_search;")

    con.execute("CHECKPOINT;")
    con.close()
    results["duckdb_file_bytes"] = os.path.getsize(db_path)
    with open(os.path.join(out_dir, "results_duckdb_vss.json"), "w") as f:
        json.dump(results, f, indent=2)
    print(f"duckdb side done: duckdb {duckdb.__version__}, VSS via {how}, "
          f"db file {results['duckdb_file_bytes']} bytes — results_duckdb_vss.json written")


if __name__ == "__main__":
    main()
