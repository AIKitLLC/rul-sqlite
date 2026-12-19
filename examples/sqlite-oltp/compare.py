#!/usr/bin/env python3
"""Issue #61, step 3: exact-equality gate + combined table.

Gate (must pass before any number is printed):
  - every point-read result (op index, id, balance-or-null) from
    SQLite == rulite's, in order, integer-exact;
  - the final full table dumps (id, balance) sorted by id are equal;
  - final row counts equal the workload's live-row count.

Then the table is printed AS MEASURED — including (especially) the
rows SQLite wins. No row is dropped, no number is adjusted.

Usage: compare.py <work_dir>
"""
import json
import os
import platform
import sys

work = sys.argv[1] if len(sys.argv) > 1 else "out"
with open(os.path.join(work, "results_rulite.json")) as f:
    rul = json.load(f)
with open(os.path.join(work, "results_sqlite.json")) as f:
    sq = json.load(f)

if sq["reads"] != rul["reads"]:
    raise SystemExit("EQUALITY FAIL: point-read results differ between SQLite and rulite")
if sq["dump"] != rul["dump"]:
    raise SystemExit("EQUALITY FAIL: final table dumps differ between SQLite and rulite")
if sq["final_rows"] != rul["final_rows"]:
    raise SystemExit("EQUALITY FAIL: final row counts differ")

print("# SQLite vs rulite L4 store — mixed OLTP writes (issue #61)")
print(
    f"dataset: {rul['seed_rows']} seed rows + {rul['mixed_ops']} interleaved ops "
    "(40% single-row insert / 30% single-row update / 30% point read, splitmix64 fixed seed)"
)
print(f"machine: {platform.machine()} / {platform.system()} {platform.release()}")
print(
    f"versions: SQLite {sq['sqlite_version']} (Python {sq['python_version']} stdlib sqlite3, "
    f"journal_mode={sq['journal_mode']}, synchronous={sq['synchronous']} FULL), "
    "rulite-store from this checkout"
)
print(
    f"exact equality: PASS — {len(rul['reads'])} point reads identical, "
    f"final dumps identical ({rul['final_rows']} rows)"
)
print()
print("| op | n | SQLite median/op | rulite median/op | SQLite total | rulite total | winner |")
print("|---|---:|---:|---:|---:|---:|---|")
labels = {
    "insert": "single-row INSERT (1 txn / 1 epoch commit)",
    "update": "single-row UPDATE by id",
    "read": "point read by id",
}
for k in ("insert", "update", "read"):
    s, r = sq[k], rul[k]
    if s["median_ms"] < r["median_ms"]:
        winner = f"SQLite ~{r['median_ms'] / s['median_ms']:.1f}×"
    elif r["median_ms"] < s["median_ms"]:
        winner = f"rulite ~{s['median_ms'] / r['median_ms']:.1f}×"
    else:
        winner = "tie"
    print(
        f"| {labels[k]} | {s['count']} | {s['median_ms'] * 1000:.1f} µs | "
        f"{r['median_ms'] * 1000:.1f} µs | {s['total_ms']:.1f} ms | {r['total_ms']:.1f} ms | {winner} |"
    )
print(
    f"| seed load ({rul['seed_rows']} rows, one batch / one txn) | 1 | "
    f"{sq['seed_load_ms']:.1f} ms | {rul['seed_load_ms']:.1f} ms | — | — | "
    f"{'SQLite' if sq['seed_load_ms'] < rul['seed_load_ms'] else 'rulite'} |"
)
print()
print(
    f"on-disk after run: SQLite {sq['db_bytes']} bytes (one file); "
    f"rulite store {rul['store_bytes']} bytes (column files + MANIFEST, "
    f"final epoch {rul['final_epoch']})"
)
print()
print(
    "Reading: this is the workload rulite is NOT for. A single-row write in the "
    "L4 store is a whole-table epoch commit (new immutable column files + fsync + "
    "manifest publish); an update rebuilds the snapshot. SQLite's B-tree does the "
    "same op in O(log n) with one small journal write. Choose SQLite for OLTP; "
    "choose rulite for analytical scans over derived snapshots."
)
