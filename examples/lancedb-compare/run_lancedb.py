#!/usr/bin/env python3
"""Issue #53, step 2: LanceDB side of the comparison.

Loads the SAME data.bin / queries.bin the Rust side generated into
LanceDB tables with a metadata column (`segment = row_id % 8`, derived
deterministically from the row id — the dataset generator provides no
metadata; the SAME definition is used on both sides), and runs the
same k=10 queries under two configurations per metric:

  - `flat`: no index. LanceDB search without an index is an exact
    brute-force scan — this configuration is exact by construction,
    and its results (filtered and unfiltered) are cross-checked for
    equality against the exact rulite/reference side in compare.py.
  - `ivf_pq`: an IVF_PQ approximate index (LanceDB defaults for
    partitions/sub-vectors are NOT used silently: num_partitions=64,
    num_sub_vectors=16 are set explicitly here and printed). Recall@10
    of this side against the exact side is computed in compare.py,
    never assumed.

The filtered variant applies `where segment = 3` with prefilter=True
(filter applied before the vector search, matching rulite's
filter-then-search semantics). Timing is the same protocol as the
Rust side: warmup 3, median of 15, per-query averaged, same session.

Fails loudly (exit 2, lancedb version stated) if the lancedb package
cannot be imported — never a silent fallback to another engine.
"""
import json
import os
import platform
import statistics
import sys
import time

K = 10
N_QUERIES = 8
WARMUP = 3
TIMED_RUNS = 15
FILTER_SEGMENT = 3
IVF_PARTITIONS = 64
IVF_SUB_VECTORS = 16


def fail(msg):
    try:
        import lancedb
        ver = lancedb.__version__
    except Exception:
        ver = "not importable"
    print(f"ERROR (lancedb {ver}): {msg}", file=sys.stderr)
    sys.exit(2)


def dir_bytes(path):
    total = 0
    for root, _dirs, files in os.walk(path):
        for f in files:
            total += os.path.getsize(os.path.join(root, f))
    return total


def main():
    out_dir = sys.argv[1] if len(sys.argv) > 1 else "out"
    meta = json.load(open(os.path.join(out_dir, "results_rulite.json")))
    n, dim = meta["n"], meta["dim"]

    try:
        import lancedb
        import numpy as np
        import pyarrow as pa
    except ImportError as e:
        fail(f"required python package is not installed ({e}); pip install lancedb")

    data = np.fromfile(os.path.join(out_dir, "data.bin"), dtype="<f4")
    queries = np.fromfile(os.path.join(out_dir, "queries.bin"), dtype="<f4")
    assert data.size == n * dim and queries.size == N_QUERIES * dim
    data = data.reshape(n, dim)
    queries = queries.reshape(N_QUERIES, dim)

    ids = np.arange(n, dtype=np.int64)
    segments = (ids % 8).astype(np.int64)
    flat = pa.array(data.ravel(), type=pa.float32())
    arrow = pa.table({
        "id": pa.array(ids, pa.int64()),
        "vector": pa.FixedSizeListArray.from_arrays(flat, dim),
        "segment": pa.array(segments, pa.int64()),
    })

    db_dir = os.path.join(out_dir, "lancedb")
    db = lancedb.connect(db_dir)

    results = {
        "lancedb_version": lancedb.__version__,
        "python_version": platform.python_version(),
        "ivf_pq": {"num_partitions": IVF_PARTITIONS, "num_sub_vectors": IVF_SUB_VECTORS},
        "cases": [],
    }
    for metric_name in ["l2", "cosine"]:
        table_name = f"emb_{metric_name}"
        t0 = time.perf_counter()
        tbl = db.create_table(table_name, data=arrow, mode="overwrite")
        insert_s = time.perf_counter() - t0

        def run_all(config, variant):
            sets = []
            start = time.perf_counter()
            for qi in range(N_QUERIES):
                q = tbl.search(queries[qi]).metric(metric_name).limit(K)
                if variant == "filtered":
                    q = q.where(f"segment = {FILTER_SEGMENT}", prefilter=True)
                rows = q.to_list()
                sets.append([r["id"] for r in rows])
            elapsed_ms = (time.perf_counter() - start) * 1000.0 / N_QUERIES
            return elapsed_ms, sets

        def measure(config, variant, insert_s, build_s):
            for _ in range(WARMUP):
                run_all(config, variant)
            times, last_sets = [], None
            for _ in range(TIMED_RUNS):
                ms, last_sets = run_all(config, variant)
                times.append(ms)
            med = round(statistics.median(times), 4)
            results["cases"].append({
                "metric": metric_name,
                "variant": variant,
                "config": config,
                "lancedb_median_ms_per_query": med,
                "lancedb_insert_s": round(insert_s, 4),
                "lancedb_index_build_s": None if build_s is None else round(build_s, 4),
                "lancedb_top10": last_sets,
            })
            print(f"lancedb {metric_name}/{variant} ({config}): insert={insert_s:.3f}s "
                  f"index={'n/a' if build_s is None else f'{build_s:.3f}s'} median={med:.3f} ms/query")
            return last_sets

        # Configuration 1: no index — LanceDB's flat search is an exact
        # scan, so these results must equal the exact side (checked in
        # compare.py, both variants).
        for variant in ["unfiltered", "filtered"]:
            measure("flat", variant, insert_s, None)

        # Configuration 2: IVF_PQ approximate index on the same table.
        t0 = time.perf_counter()
        try:
            from lancedb.index import IvfPq
            tbl.create_index(
                "vector",
                config=IvfPq(distance_type=metric_name,
                             num_partitions=IVF_PARTITIONS,
                             num_sub_vectors=IVF_SUB_VECTORS),
            )
        except Exception as e:
            fail(f"IVF_PQ index creation failed for metric {metric_name}: {e}")
        build_s = time.perf_counter() - t0
        for variant in ["unfiltered", "filtered"]:
            measure("ivf_pq", variant, insert_s, build_s)

        results[f"lancedb_table_bytes_{metric_name}"] = dir_bytes(
            os.path.join(db_dir, f"{table_name}.lance"))

    with open(os.path.join(out_dir, "results_lancedb.json"), "w") as f:
        json.dump(results, f, indent=2)
    print(f"lancedb side done: lancedb {lancedb.__version__} — results_lancedb.json written")


if __name__ == "__main__":
    main()
