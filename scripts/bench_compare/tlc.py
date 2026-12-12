"""NYC Green Taxi, January 2024. Raw input must match the pinned SHA-256."""
import argparse
import hashlib
import json
from pathlib import Path
import platform
import sqlite3
import statistics
import subprocess
import tempfile
import time
from decimal import Decimal

import duckdb
import pyarrow as pa
import pyarrow.parquet as pq

SHA = "1512a953bed564ac68dcb622827424dfb4f68ad93c2a4572e50ef6ab0b09c1ad"
URL = "https://d37ci6vzurychx.cloudfront.net/trip-data/green_tripdata_2024-01.parquet"
QUERIES = [
    "SELECT count(*),sum(cents) FROM rides",
    "SELECT count(*),sum(cents) FROM rides WHERE cents>7000",
    "SELECT min(cents),max(cents) FROM rides",
    "SELECT count(*),sum(cents) FROM rides WHERE cents>0",
    "SELECT payment,count(*),sum(cents) FROM rides GROUP BY payment ORDER BY payment",
]
now = time.perf_counter_ns


def normalize(raw, path):
    columns = pq.read_table(raw, columns=["fare_amount", "payment_type"])
    fares, payments = columns.columns
    cents = []
    for price in fares.to_pylist():
        value = Decimal(str(price)) * 100
        if value != int(value):
            raise ValueError("fractional cent")
        cents.append(int(value))
    groups = [0 if x is None else x for x in payments.to_pylist()]
    if not all(x in range(6) for x in groups) or groups.count(0) != payments.null_count:
        raise ValueError("payment sentinel collision")
    pq.write_table(pa.table({"cents": pa.array(cents, type=pa.int64()),
                             "payment": pa.array(groups, type=pa.int64())}), path)
    return cents, groups


def oracle(cents, groups):
    def totals(values):
        return [len(values), sum(values)]
    grouped = []
    for k in sorted(set(groups)):
        grouped.extend([k, *totals([v for v, g in zip(cents, groups) if g == k])])
    return [totals(cents), totals([v for v in cents if v > 7000]),
            [min(cents), max(cents)], totals([v for v in cents if v > 0]), grouped]


def sql(label, raw, cents, groups):
    start = now()
    if label == "SQLite":
        db = sqlite3.connect(":memory:")
        db.execute("CREATE TABLE rides(cents INTEGER, payment INTEGER)")
        db.executemany("INSERT INTO rides VALUES (?,?)", zip(cents, groups))
        db.commit()
    else:
        db = duckdb.connect(config={"threads": 1})
        db.read_parquet(str(raw)).create_view("src")
        db.execute("""CREATE VIEW rides AS SELECT CAST(round(fare_amount*100) AS BIGINT)
                      AS cents, coalesce(payment_type,0) AS payment FROM src""")
    load = now() - start
    size = (db.execute("PRAGMA page_count").fetchone()[0] *
            db.execute("PRAGMA page_size").fetchone()[0] if label == "SQLite"
            else raw.stat().st_size)
    answers, times = [], []
    for q in QUERIES:
        start = now()
        rows = db.execute(q).fetchall()
        times.append(now() - start)
        answers.append([v for row in rows for v in row])
    db.close()
    return answers, [load, 0, *times], size


def rust(binary, mode, projected):
    with tempfile.TemporaryDirectory() as tmp:
        rows = subprocess.check_output([binary, projected, tmp, mode], text=True).splitlines()
        times = list(map(int, rows[0].split()))
        answers = []
        for row in rows[1:]:
            ns, result = row.split(" ", 1)
            times.append(int(ns))
            answers.append(json.loads(result))
        size = sum(p.stat().st_size for p in Path(tmp).rglob("*") if p.is_file())
    return answers, times, size


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("parquet", type=Path)
    parser.add_argument("--binary", type=Path, default=Path("target/release/examples/tlc"))
    args = parser.parse_args()
    raw = args.parquet
    if hashlib.sha256(raw.read_bytes()).hexdigest() != SHA:
        raise ValueError("TLC input digest mismatch")
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "columns.parquet"
        cents, groups = normalize(raw, path)
        expected = oracle(cents, groups)
        engines = ["buffered", "file", "SQLite", "DuckDB"]
        samples = {key: [] for key in engines}
        sizes = {}
        projection = []
        for i in range(-2, 16):
            start = now()
            values = normalize(raw, path)
            duration = now() - start
            if values != (cents, groups):
                raise ValueError("input changed")
            if i >= 0:
                projection.append(duration)
            offset = i % len(engines)
            order = engines[offset:] + engines[:offset]
            if (i // len(engines)) % 2:
                order.reverse()
            for name in order:
                if name in ("file", "buffered"):
                    got, times, size = rust(args.binary, name, path)
                else:
                    got, times, size = sql(name, raw, cents, groups)
                if got != expected or len(times) != 7:
                    raise ValueError((name, got, expected))
                if i >= 0:
                    samples[name].append(times)
                sizes[name] = size
        print(json.dumps(dict(url=URL, sha256=SHA, host=platform.platform(),
                              python=platform.python_version(), duckdb=duckdb.__version__,
                              pyarrow=pa.__version__, sqlite=sqlite3.sqlite_version,
                              fare_distinct=len(set(cents)), payment_nulls=groups.count(0),
                              projection_ns=projection, projected_bytes=path.stat().st_size,
                              sizes=sizes, expected=expected, samples_ns=samples,
                              median_ns={k: list(map(statistics.median, zip(*v)))
                                         for k, v in samples.items()})))


if __name__ == "__main__":
    main()
