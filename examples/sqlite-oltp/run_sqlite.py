#!/usr/bin/env python3
"""Issue #61, SQLite side: replay the SAME workload.json the rulite
binary generated, against SQLite via the Python stdlib `sqlite3`.

Fairness rules (stated in the README, not hidden):
  - file database (not :memory:) — durability is the point of OLTP;
  - SQLite defaults untouched: journal_mode=DELETE,
    synchronous=FULL. One write op = one transaction (commit per op),
    the durable counterpart of rulite's one epoch commit per op;
  - seed load is one executemany in one transaction (SQLite's bulk
    path, mirroring rulite's one batch append);
  - point reads are `SELECT balance FROM accounts WHERE id = ?`
    against a PRIMARY KEY table — SQLite's home turf, used as-is.

Every point-read result and the final full table dump are written to
results_sqlite.json; compare.py requires them to equal rulite's
exactly before it prints any timing table.

Usage: run_sqlite.py <work_dir>
"""
import json
import os
import platform
import sqlite3
import statistics
import sys
import time

work = sys.argv[1] if len(sys.argv) > 1 else "out"
with open(os.path.join(work, "workload.json")) as f:
    wl = json.load(f)

db_path = os.path.join(work, "sqlite.db")
if os.path.exists(db_path):
    os.remove(db_path)

conn = sqlite3.connect(db_path)
cur = conn.cursor()
cur.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL)")

t0 = time.perf_counter()
cur.executemany("INSERT INTO accounts (id, balance) VALUES (?, ?)", wl["seed_rows"])
conn.commit()
seed_ms = (time.perf_counter() - t0) * 1e3

times = {"insert": [], "update": [], "read": []}
reads = []
for i, op in enumerate(wl["ops"]):
    k = op["k"]
    t0 = time.perf_counter()
    if k == "insert":
        cur.execute("INSERT INTO accounts (id, balance) VALUES (?, ?)", (op["id"], op["bal"]))
        conn.commit()
    elif k == "update":
        cur.execute("UPDATE accounts SET balance = ? WHERE id = ?", (op["bal"], op["id"]))
        conn.commit()
    else:
        cur.execute("SELECT balance FROM accounts WHERE id = ?", (op["id"],))
        row = cur.fetchone()
        got = row[0] if row else None
        # The workload carries the generation-time expected value for
        # every read (null = must miss); SQLite must agree exactly.
        assert got == op["bal"], f"sqlite read disagrees with model at op {i}"
        reads.append([i, op["id"], got])
    times[k].append((time.perf_counter() - t0) * 1e3)

dump = [[r[0], r[1]] for r in cur.execute("SELECT id, balance FROM accounts ORDER BY id")]
journal_mode = cur.execute("PRAGMA journal_mode").fetchone()[0]
synchronous = cur.execute("PRAGMA synchronous").fetchone()[0]
conn.close()
db_bytes = os.path.getsize(db_path)


def stats(ts):
    return {
        "count": len(ts),
        "total_ms": round(sum(ts), 3),
        "median_ms": round(statistics.median(ts), 6),
    }


out = {
    "engine": "SQLite (Python stdlib sqlite3, file DB, default journal/synchronous)",
    "sqlite_version": sqlite3.sqlite_version,
    "python_version": platform.python_version(),
    "journal_mode": journal_mode,
    "synchronous": synchronous,  # 2 == FULL
    "seed_rows": len(wl["seed_rows"]),
    "mixed_ops": len(wl["ops"]),
    "seed_load_ms": round(seed_ms, 3),
    "insert": stats(times["insert"]),
    "update": stats(times["update"]),
    "read": stats(times["read"]),
    "final_rows": len(dump),
    "db_bytes": db_bytes,
    "reads": reads,
    "dump": dump,
}
with open(os.path.join(work, "results_sqlite.json"), "w") as f:
    json.dump(out, f)
print(
    f"sqlite: seed {seed_ms:.1f} ms; insert n={out['insert']['count']} median "
    f"{out['insert']['median_ms']:.4f} ms; update n={out['update']['count']} median "
    f"{out['update']['median_ms']:.4f} ms; read n={out['read']['count']} median "
    f"{out['read']['median_ms']:.4f} ms; final {len(dump)} rows",
    file=sys.stderr,
)
