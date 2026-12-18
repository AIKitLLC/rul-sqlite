#!/usr/bin/env python3
"""Step 2 of issue #39's comparison: sqlite-vec side.

Loads the SAME data.bin / queries.bin the Rust binary generated into
SQLite + sqlite-vec (vec0 virtual tables, one per metric, configured
as sqlite-vec's docs recommend), runs the same k=10 queries, times
them the same way (warmup 3, median of 15, per-query average), and
writes results_sqlite_vec.json.

Filtered variant: vec0 KNN cannot pre-filter an arbitrary row-id set,
so — as the issue instructs — the filtered case uses sqlite-vec's
scalar vec_distance_l2 / vec_distance_cosine functions over the
pre-filtered subset (row_id % 10 < 3) and that difference is part of
the printed record, not hidden.

Requires: pip install sqlite-vec   (tested with sqlite-vec 0.1.9)
Usage: python3 run_sqlite_vec.py [workdir]
"""
import json
import sqlite3
import statistics
import struct
import sys
import time

import sqlite_vec

WORKDIR = sys.argv[1] if len(sys.argv) > 1 else "."
DIM = 128
K = 10
TIMED_RUNS = 15


def load_f32(path):
    with open(path, "rb") as f:
        raw = f.read()
    return list(struct.unpack(f"<{len(raw) // 4}f", raw))


def blob(vec):
    return struct.pack(f"<{len(vec)}f", *vec)


def main():
    meta = json.load(open(f"{WORKDIR}/results_rulite.json"))
    n, nq = meta["n"], meta["n_queries"]
    data = load_f32(f"{WORKDIR}/data.bin")
    queries = load_f32(f"{WORKDIR}/queries.bin")
    rows = [data[i * DIM:(i + 1) * DIM] for i in range(n)]
    qs = [queries[i * DIM:(i + 1) * DIM] for i in range(nq)]

    db = sqlite3.connect(":memory:")
    db.enable_load_extension(True)
    sqlite_vec.load(db)
    db.enable_load_extension(False)
    vec_version = db.execute("select vec_version()").fetchone()[0]
    sqlite_version = db.execute("select sqlite_version()").fetchone()[0]

    t0 = time.perf_counter()
    db.execute(f"create virtual table items_l2 using vec0(embedding float[{DIM}])")
    db.execute(
        f"create virtual table items_cos using vec0(embedding float[{DIM}] distance_metric=cosine)"
    )
    with db:
        for i, v in enumerate(rows):
            b = blob(v)
            db.execute("insert into items_l2(rowid, embedding) values (?, ?)", (i, b))
            db.execute("insert into items_cos(rowid, embedding) values (?, ?)", (i, b))
    build_s = time.perf_counter() - t0
    # In-memory DB size proxy: page_count * page_size.
    db_bytes = db.execute("pragma page_count").fetchone()[0] * db.execute(
        "pragma page_size"
    ).fetchone()[0]

    def knn(table, q):
        cur = db.execute(
            f"select rowid from {table} where embedding match ? and k = ? order by distance",
            (blob(q), K),
        )
        return [r[0] for r in cur.fetchall()]

    def filtered(metric, q):
        fn = "vec_distance_l2" if metric == "l2" else "vec_distance_cosine"
        table = "items_l2"
        cur = db.execute(
            f"select rowid from {table} where rowid % 10 < 3 "
            f"order by {fn}(embedding, ?) asc, rowid asc limit ?",
            (blob(q), K),
        )
        return [r[0] for r in cur.fetchall()]

    def run_case(metric, variant):
        fn = (
            (lambda q: knn("items_l2" if metric == "l2" else "items_cos", q))
            if variant == "unfiltered"
            else (lambda q: filtered(metric, q))
        )
        sets = [fn(q) for q in qs]
        for _ in range(3):
            for q in qs:
                fn(q)
        times = []
        for _ in range(TIMED_RUNS):
            t = time.perf_counter()
            for q in qs:
                fn(q)
            times.append((time.perf_counter() - t) * 1000.0 / nq)
        return sets, statistics.median(times)

    cases = []
    for metric in ("l2", "cosine"):
        for variant in ("unfiltered", "filtered"):
            sets, med = run_case(metric, variant)
            cases.append(
                {
                    "metric": metric,
                    "variant": variant,
                    "sqlite_vec_median_ms_per_query": round(med, 4),
                    "top10": sets,
                }
            )
            print(f"sqlite-vec {metric}/{variant}: median {med:.3f} ms/query")

    out = {
        "sqlite_version": sqlite_version,
        "sqlite_vec_version": vec_version,
        "sqlite_vec_build_s": round(build_s, 4),
        "sqlite_vec_db_bytes": db_bytes,
        "cases": cases,
    }
    with open(f"{WORKDIR}/results_sqlite_vec.json", "w") as f:
        json.dump(out, f, indent=2)
    print(f"sqlite-vec side done: build={build_s:.3f}s db_bytes={db_bytes}")


if __name__ == "__main__":
    main()
