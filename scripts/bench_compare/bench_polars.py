#!/usr/bin/env python3
"""Polars head-to-head on the exact rul-sqlite dataset/queries (Parquet scan).

Correctness is asserted in-process against reference.json before timing;
any mismatch aborts with a nonzero exit. Timings: medians of 15 collects
after 3 warmups, run once with the default thread pool and once with
POLARS_MAX_THREADS=1 (set by the driver via env for the second invocation —
this script simply reports the pool size it ran with).

Usage: bench_polars.py <work_dir>
Prints one JSON object on stdout.
"""
import json
import os
import statistics
import sys
import time


def main() -> None:
    work = sys.argv[1]
    try:
        import polars as pl
    except ImportError:
        print(json.dumps({"engine": "polars", "status": "SKIP",
                          "reason": "polars not importable in this python"}))
        return
    ref = json.load(open(os.path.join(work, "reference.json")))
    parquet = os.path.join(work, "events.parquet")
    if not os.path.exists(parquet):
        print(json.dumps({"engine": "polars", "status": "SKIP",
                          "reason": "events.parquet missing (needs DuckDB or polars to create it)"}))
        return
    lf = pl.scan_parquet(parquet)
    qs = {
        "Q1": lf.select(pl.len(), pl.col("amount").sum()),
        "Q2": lf.filter(pl.col("amount") > 9900).select(pl.len(), pl.col("amount").sum()),
        "Q3": lf.filter((pl.col("id") >= 500000) & (pl.col("id") < 501000)).select(pl.len(), pl.col("amount").sum()),
        "Q4": lf.filter(pl.col("id") == 731947).select("amount"),
        "Q5": lf.group_by("category").agg(pl.len(), pl.col("amount").sum()).sort("category"),
    }
    # correctness first — exact equality
    r1 = qs["Q1"].collect()
    assert int(r1["len"][0]) == ref["Q1"]["count"] and float(r1["amount"][0]) == float(ref["Q1"]["sum"]), "polars Q1 mismatch"
    r2 = qs["Q2"].collect()
    assert int(r2["len"][0]) == ref["Q2"]["count"] and float(r2["amount"][0]) == float(ref["Q2"]["sum"]), "polars Q2 mismatch"
    r3 = qs["Q3"].collect()
    assert int(r3["len"][0]) == ref["Q3"]["count"] and float(r3["amount"][0]) == float(ref["Q3"]["sum"]), "polars Q3 mismatch"
    r4 = qs["Q4"].collect()
    assert float(r4["amount"][0]) == float(ref["Q4"]["amount"]), "polars Q4 mismatch"
    r5 = qs["Q5"].collect()
    assert r5.height == 16, "polars Q5 groups"
    for cat in range(16):
        row = r5.filter(pl.col("category") == cat)
        assert int(row["len"][0]) == ref["Q5"]["counts"][cat], f"polars Q5 count cat {cat}"
        assert float(row["amount"][0]) == float(ref["Q5"]["sums"][cat]), f"polars Q5 sum cat {cat}"

    out = {}
    for name, q in qs.items():
        for _ in range(3):
            q.collect()
        ts = []
        for _ in range(15):
            t = time.perf_counter()
            q.collect()
            ts.append((time.perf_counter() - t) * 1000)
        out[name] = round(statistics.median(ts), 3)
    print(json.dumps({"engine": "polars", "status": "OK",
                      "version": pl.__version__,
                      "threads": pl.thread_pool_size(), "timings_ms": out}))


if __name__ == "__main__":
    main()
