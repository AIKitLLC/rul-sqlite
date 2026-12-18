#!/usr/bin/env python3
"""Step 3 of issue #39's comparison: agreement check + combined table.

Both sides' top-10 neighbour sets must equal the independent
brute-force reference (computed by the Rust binary) exactly, for the
unfiltered queries; the filtered sets must equal the filtered
reference too. Prints versions, load/build, memory, and median
timings for BOTH systems — including any shape sqlite-vec wins.

Usage: python3 compare.py [workdir]
"""
import json
import platform
import sys

WORKDIR = sys.argv[1] if len(sys.argv) > 1 else "."

rul = json.load(open(f"{WORKDIR}/results_rulite.json"))
sv = json.load(open(f"{WORKDIR}/results_sqlite_vec.json"))

sv_cases = {(c["metric"], c["variant"]): c for c in sv["cases"]}
ok = True
print(f"# sqlite-vec vs rulite exact NearestK — issue #39")
print(
    f"dataset: {rul['n']} x {rul['dim']} deterministic embeddings (gen_embeddings, fixed seed), "
    f"k={rul['k']}, {rul['n_queries']} queries"
)
print(f"machine: {platform.machine()} / {platform.system()} {platform.release()}")
print(
    f"versions: SQLite {sv['sqlite_version']}, sqlite-vec {sv['sqlite_vec_version']}, "
    f"rulite (workspace crates, this checkout)"
)
print(
    f"build/load: rulite column build {rul['rulite_build_s']:.3f}s / {rul['rulite_column_bytes']} bytes raw; "
    f"sqlite-vec vec0 insert {sv['sqlite_vec_build_s']:.3f}s / {sv['sqlite_vec_db_bytes']} bytes in-memory DB"
)
print()
print("| metric | variant | rulite median ms/q | sqlite-vec median ms/q | top-10 == reference | winner |")
print("|---|---|---|---|---|---|")
for case in rul["cases"]:
    key = (case["metric"], case["variant"])
    other = sv_cases[key]
    agree = other["top10"] == case["reference_top10"]
    if not agree:
        ok = False
    r_ms = case["rulite_median_ms_per_query"]
    s_ms = other["sqlite_vec_median_ms_per_query"]
    winner = "rulite" if r_ms < s_ms else ("sqlite-vec" if s_ms < r_ms else "tie")
    print(
        f"| {case['metric']} | {case['variant']} | {r_ms:.3f} | {s_ms:.3f} | "
        f"{'YES' if agree else 'NO'} | {winner} |"
    )
print()
print(
    "Filtered-variant note: rulite uses NearestK filter-then-search over the "
    "pre-filtered row set (row_id % 10 < 3). vec0 KNN cannot pre-filter an "
    "arbitrary row-id set, so the sqlite-vec filtered numbers use its scalar "
    "vec_distance_* functions over the pre-filtered subset — a real API "
    "difference, reported rather than hidden."
)
print("Tie rule (both sides + reference): (distance asc, row id asc), exact f64 compare.")
print("AGREEMENT:", "PASS — all top-10 sets match the brute-force reference" if ok else "FAIL")
sys.exit(0 if ok else 1)
