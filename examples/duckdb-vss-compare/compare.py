#!/usr/bin/env python3
"""Issue #40, step 3: combined table.

rulite is the recall oracle: its top-10 was already asserted exactly
equal to the independent brute-force reference by the Rust side.
Recall@10 of the DuckDB VSS/HNSW side = |VSS top-10 ∩ exact top-10| / 10
per query, averaged over the queries — computed here, never assumed.
The headline is a trade-off (exact vs approximate); the table prints
both q/s and recall side by side and is not reworded into a win.
"""
import json
import os
import sys

out_dir = sys.argv[1] if len(sys.argv) > 1 else "out"
rul = json.load(open(os.path.join(out_dir, "results_rulite.json")))
duck = json.load(open(os.path.join(out_dir, "results_duckdb_vss.json")))

print(f"dataset: {rul['n']} x {rul['dim']}, k={rul['k']}, queries={rul['n_queries']} "
      f"(deterministic, fixed seed)")
print(f"duckdb {duck['duckdb_version']}, VSS loaded via: {duck['vss_load']}")
print(f"build: rulite column {rul['rulite_build_s']:.3f}s / {rul['rulite_column_bytes']} bytes raw; "
      f"DuckDB file {duck['duckdb_file_bytes']} bytes (tables + 2 HNSW indexes)")
print()
print(f"{'metric':<8} {'side':<14} {'median ms/q':>12} {'q/s':>9} {'recall@10':>10}")
ok = True
for rc in rul["cases"]:
    r_ms = rc["rulite_median_ms_per_query"]
    print(f"{rc['metric']:<8} {'rulite exact':<14} {r_ms:>12.3f} {1000.0 / r_ms:>9.2f} {'1.000':>10}")
    for dc in [c for c in duck["cases"]
               if c["metric"] == rc["metric"] and c["variant"] == rc["variant"]]:
        recalls = []
        for qi in range(rul["n_queries"]):
            exact = set(rc["reference_top10"][qi])
            ann = set(dc["vss_top10"][qi])
            if len(ann) != rul["k"]:
                print(f"MISMATCH: VSS returned {len(ann)} neighbours for {rc['metric']}/q{qi}")
                ok = False
            recalls.append(len(exact & ann) / rul["k"])
        recall = sum(recalls) / len(recalls)
        d_ms = dc["duckdb_vss_median_ms_per_query"]
        print(f"{'':<8} {'vss ' + dc['ef_search']:<14} {d_ms:>12.3f} {1000.0 / d_ms:>9.2f} {recall:>10.3f} "
              f"(insert {dc['duckdb_vss_insert_s']:.3f}s, index {dc['duckdb_vss_build_s']:.3f}s)")
        print(f"  vss[{dc['ef_search']}] top10 q0: {dc['vss_top10'][0]}")
    print(f"  exact top10 q0: {rc['reference_top10'][0]}")
print()
print("AGREEMENT: rulite == brute-force reference (asserted in Rust); "
      "VSS recall@10 printed above — approximate by design.")
sys.exit(0 if ok else 1)
