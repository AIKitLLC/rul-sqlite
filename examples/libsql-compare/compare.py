#!/usr/bin/env python3
"""Issue #54: merge the libSQL run and the native rul-sqlite harness run
into the same comparison table the bench harness prints.

Inputs (in <work_dir>):
  libsql_results.json  — from run_libsql.py (equality PASS required)
  rul_harness.txt      — stdout of the native harness binary
                         (target/release/rul-sqlite); its 9/9 frame gates
                         must PASS and its Q1-Q4 reference values must
                         equal the generator reference.json exactly.
  reference.json       — generator reference (gen_dataset.py)

The table uses the harness's own query labels and its dagger footnote,
copied verbatim from scripts/bench_compare/run_bench_compare.py.
Usage: compare.py <work_dir>
"""
import json
import os
import re
import sys

FRAME_GATES = {"Q1", "Q2", "Q2c", "Q3", "Q3-v2", "Q4", "Q4-v2", "Q5", "Q5-v3"}
QUERY_LABEL = {
    "Q1": "Q1 COUNT+SUM full scan",
    "Q2": "Q2 filter agg (~1%)",
    "Q3": "Q3 PK range 1,000 rows †",
    "Q4": "Q4 point lookup, per lookup †",
    "Q5": "Q5 GROUP BY 16 groups",
}
# harness table row label -> query, for the best published rul shape
RUL_ROWS = {
    "Q1": "rul Tier2 single-core",
    "Q2": "rul Tier2 prepared amount GT",
    "Q3": "rul-sqlite v2 (PK index bounds + rul slice sum)",
    "Q5": "rul-sqlite v3 (single-pass glue group-by, u8 category)",
}
DAGGER = ("† Overhead-dominated rows: Q3/Q4 numbers for DuckDB/Polars are ~entirely "
          "per-statement cost (SQL parse/plan or Python-API dispatch), and the "
          "rul/SQLite Q4 figures are mixed-key diagnostic averages (10,000 random "
          "keys) while DuckDB's Q4 is a batch-timed repeated single key (id=731947) "
          "and Polars' is a full lazy collect per lookup. These rows show the frame "
          "API's fixed-cost advantage in a many-small-queries regime; they are **not** "
          "kernel-speed comparisons and must not be quoted as such.")


def parse_duration_ms(s: str) -> float:
    m = re.match(r"([0-9.]+)\s*(ns|µs|us|ms|s)$", s.strip())
    if not m:
        raise ValueError(f"unparsable duration: {s!r}")
    v, unit = float(m.group(1)), m.group(2)
    return v * {"ns": 1e-6, "µs": 1e-3, "us": 1e-3, "ms": 1.0, "s": 1000.0}[unit]


def fmt_ms(v):
    if v is None:
        return "—"
    if v < 0.01:
        return f"{v * 1000:.3f} µs"
    if v < 1:
        return f"{v:.3f} ms"
    return f"{v:.2f} ms" if v < 100 else f"{v:.1f} ms"


def main() -> None:
    work = sys.argv[1] if len(sys.argv) > 1 else "out"
    with open(os.path.join(work, "libsql_results.json")) as f:
        lib = json.load(f)
    if lib.get("equality") != "PASS":
        raise SystemExit("libSQL equality did not PASS — no table")
    with open(os.path.join(work, "reference.json")) as f:
        ref = json.load(f)
    with open(os.path.join(work, "rul_harness.txt")) as f:
        out = f.read()

    seen = set(re.findall(r"^(\S+) PASS\b", out, re.M))
    missing = FRAME_GATES - seen
    if "FAIL" in out or missing:
        raise SystemExit(f"native harness gates not 9/9, missing {sorted(missing)}")
    # harness reference values must equal the independent generator reference
    for q in ("Q1", "Q2", "Q3"):
        m = re.search(rf"^{q} PASS count=(\d+) sum=(\d+)", out, re.M)
        if (int(m.group(1)), int(m.group(2))) != (ref[q]["count"], ref[q]["sum"]):
            raise SystemExit(f"harness {q} disagrees with generator reference")
    m = re.search(r"^Q4 PASS amount=(\d+)", out, re.M)
    if int(m.group(1)) != ref["Q4"]["amount"]:
        raise SystemExit("harness Q4 disagrees with generator reference")

    rows = {}
    for line in out.splitlines():
        mm = re.match(r"\| (.+?) \| (.+?) \| (.+?) \|$", line.strip())
        if mm and mm.group(1) != "query":
            try:
                rows[(mm.group(1), mm.group(2))] = parse_duration_ms(mm.group(3))
            except ValueError:
                pass
    rul = {}
    for q, label in RUL_ROWS.items():
        vals = [v for (qq, lab), v in rows.items() if lab == label]
        if not vals:
            raise SystemExit(f"rul row not found in harness output: {label}")
        rul[q] = vals[0]
    diag = re.search(r"rul-sqlite v2 index: (\S+ \S+) per lookup", out)
    rul["Q4"] = parse_duration_ms(diag.group(1))

    print("| Query | libSQL | **rul-sqlite** | rul vs libSQL |")
    print("|---|---:|---:|---:|")
    for q in ("Q1", "Q2", "Q3", "Q4", "Q5"):
        lv, rv = lib["timings_ms"][q], rul[q]
        ratio = (f"**~{lv / rv:.1f}× faster**" if rv < lv else f"~{rv / lv:.1f}× slower")
        print(f"| {QUERY_LABEL[q]} | {fmt_ms(lv)} | **{fmt_ms(rv)}** | {ratio} |")
    print()
    print(DAGGER)
    print()
    print("Exact equality: libSQL == generator reference on Q1–Q5 (integer-exact); "
          "rul-sqlite harness 9/9 gates PASS and its Q1–Q4 values == the same reference.")


if __name__ == "__main__":
    main()
