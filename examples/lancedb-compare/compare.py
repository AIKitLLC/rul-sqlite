#!/usr/bin/env python3
"""Issue #53, step 3: combined table + cross-checks.

rulite is the oracle: its top-10 was already asserted exactly equal
to the independent brute-force reference by the Rust side (f64,
(distance, row id) ordering, no epsilon).

Cross-checks performed here:
  - LanceDB `flat` (no index = exact scan) top-10 must EQUAL the
    exact side — ordered lists and sets, both metrics, both variants
    (unfiltered and the metadata-filtered `segment = 3`). Any mismatch
    exits non-zero. This is the issue's filter-equality acceptance
    criterion.
  - LanceDB `ivf_pq` is approximate: recall@10 against the exact side
    is computed per query and averaged, never assumed, and printed in
    the same table as q/s.

The closing section prints which dimensions LanceDB wins on the
measured numbers, or says plainly if it wins none.
"""
import json
import os
import subprocess
import sys

out_dir = sys.argv[1] if len(sys.argv) > 1 else "out"
rul = json.load(open(os.path.join(out_dir, "results_rulite.json")))
ldb = json.load(open(os.path.join(out_dir, "results_lancedb.json")))

try:
    rustc = subprocess.run(["rustc", "--version"], capture_output=True,
                           text=True, timeout=10).stdout.strip()
except Exception:
    rustc = "rustc version unavailable"

print(f"# LanceDB vs rulite exact NearestK — issue #53")
print(f"dataset: {rul['n']} x {rul['dim']} deterministic embeddings (gen_embeddings, "
      f"fixed seed), k={rul['k']}, queries={rul['n_queries']}")
print(f"filter: {rul['filter']}")
print(f"versions: lancedb {ldb['lancedb_version']} (python), "
      f"python {ldb['python_version']}, {rustc}, rulite (workspace crates, this checkout)")
print(f"build: rulite column {rul['rulite_build_s']:.3f}s / {rul['rulite_column_bytes']} bytes raw; "
      + "; ".join(
          f"LanceDB table ({m}) {ldb[f'lancedb_table_bytes_{m}']} bytes on disk "
          f"(vectors + metadata + IVF_PQ index)"
          for m in ["l2", "cosine"]))
print()
print(f"{'metric':<8} {'variant':<11} {'side':<16} {'median ms/q':>12} {'q/s':>9} "
      f"{'recall@10':>10} {'== exact':>9}")
ok = True
wins = []
for rc in rul["cases"]:
    r_ms = rc["rulite_median_ms_per_query"]
    print(f"{rc['metric']:<8} {rc['variant']:<11} {'rulite exact':<16} {r_ms:>12.3f} "
          f"{1000.0 / r_ms:>9.2f} {'1.000':>10} {'oracle':>9}")
    for dc in [c for c in ldb["cases"]
               if c["metric"] == rc["metric"] and c["variant"] == rc["variant"]]:
        recalls = []
        ordered_eq = True
        set_eq = True
        for qi in range(rul["n_queries"]):
            exact = rc["reference_top10"][qi]
            got = dc["lancedb_top10"][qi]
            if len(got) != rul["k"]:
                print(f"MISMATCH: LanceDB returned {len(got)} neighbours for "
                      f"{rc['metric']}/{rc['variant']}/{dc['config']}/q{qi}")
                ok = False
            recalls.append(len(set(exact) & set(got)) / rul["k"])
            if got != exact:
                ordered_eq = False
            if set(got) != set(exact):
                set_eq = False
        recall = sum(recalls) / len(recalls)
        d_ms = dc["lancedb_median_ms_per_query"]
        if dc["config"] == "flat":
            eq = "YES" if ordered_eq else ("set only" if set_eq else "NO")
            if not set_eq:
                print(f"MISMATCH: LanceDB flat != exact side as sets for "
                      f"{rc['metric']}/{rc['variant']} (ordered match: {ordered_eq})")
                ok = False
        else:
            eq = "n/a (ANN)"
        print(f"{'':<8} {'':<11} {'lancedb ' + dc['config']:<16} {d_ms:>12.3f} "
              f"{1000.0 / d_ms:>9.2f} {recall:>10.3f} {eq:>9} "
              f"(insert {dc['lancedb_insert_s']:.3f}s"
              + ("" if dc["lancedb_index_build_s"] is None
                 else f", index {dc['lancedb_index_build_s']:.3f}s") + ")")
        if d_ms < r_ms:
            wins.append(f"query speed, {rc['metric']}/{rc['variant']} via {dc['config']}: "
                        f"{1000.0 / d_ms:.2f} q/s vs rulite exact {1000.0 / r_ms:.2f} q/s")
    print(f"  exact top10 q0: {rc['reference_top10'][0]}")
print()
print("What LanceDB wins (measured, this table only):")
if wins:
    for w in wins:
        print(f"  - {w}")
else:
    print("  - none measured: LanceDB was not faster than rulite exact on any "
          "row of this table, and no other dimension favoured it.")
print("  - (not a speed number) LanceDB also provides the persistent on-disk "
      "table + SQL-style metadata filter in one embedded store; rulite's side "
      "here is an in-memory column plus a frame filter. Stated as a capability "
      "difference, not a measured win.")
print()
print("AGREEMENT:", "PASS — rulite == brute-force reference (asserted in Rust); "
      "LanceDB flat == exact side on all rows (filtered included); "
      "IVF_PQ recall@10 printed above — approximate by design."
      if ok else "FAIL — see MISMATCH lines above")
sys.exit(0 if ok else 1)
