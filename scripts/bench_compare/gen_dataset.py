#!/usr/bin/env python3
"""Regenerate the deterministic rul-sqlite benchmark dataset + reference results.

Mirrors the Rust generator (crates/columns, splitmix64) exactly:
  SEED = 0xA17_5EED_0000_0001
  per row i: id = i; category = next_u64() % 16; amount = 1 + next_u64() % 10000

Writes events.csv and a reference.json with the exact expected results for
Q1..Q5, computed in integer arithmetic while generating. Every engine in the
comparison is checked against this reference before its timings are accepted.

Usage: gen_dataset.py [n_rows] [out_dir]
"""
import json
import os
import sys

MASK = (1 << 64) - 1
SEED = 0xA17_5EED_0000_0001
Q4_ID = 731947
Q3_LO, Q3_HI = 500000, 501000  # [lo, hi)


def main() -> None:
    n = int(sys.argv[1]) if len(sys.argv) > 1 else 1_000_000
    out_dir = sys.argv[2] if len(sys.argv) > 2 else "."
    os.makedirs(out_dir, exist_ok=True)
    state = SEED

    def next_u64() -> int:
        nonlocal state
        state = (state + 0x9E37_79B9_7F4A_7C15) & MASK
        z = state
        z = ((z ^ (z >> 30)) * 0xBF58_476D_1CE4_E5B9) & MASK
        z = ((z ^ (z >> 27)) * 0x94D0_49BB_1331_11EB) & MASK
        return z ^ (z >> 31)

    q1_sum = 0
    q2_count = q2_sum = 0
    q3_count = q3_sum = 0
    q4_amount = None
    q5_counts = [0] * 16
    q5_sums = [0] * 16

    csv_path = os.path.join(out_dir, "events.csv")
    with open(csv_path, "w") as f:
        f.write("id,category,amount\n")
        lines = []
        for i in range(n):
            cat = next_u64() % 16
            amt = 1 + next_u64() % 10_000
            q1_sum += amt
            if amt > 9900:
                q2_count += 1
                q2_sum += amt
            if Q3_LO <= i < Q3_HI:
                q3_count += 1
                q3_sum += amt
            if i == Q4_ID:
                q4_amount = amt
            q5_counts[cat] += 1
            q5_sums[cat] += amt
            lines.append(f"{i},{cat},{amt}")
            if len(lines) >= 100_000:
                f.write("\n".join(lines) + "\n")
                lines.clear()
        if lines:
            f.write("\n".join(lines) + "\n")

    ref = {
        "rows": n,
        "Q1": {"count": n, "sum": q1_sum},
        "Q2": {"count": q2_count, "sum": q2_sum},
        "Q3": {"count": q3_count, "sum": q3_sum},
        "Q4": {"id": Q4_ID, "amount": q4_amount},
        "Q5": {"groups": 16, "counts": q5_counts, "sums": q5_sums},
    }
    with open(os.path.join(out_dir, "reference.json"), "w") as f:
        json.dump(ref, f, indent=2)
    print(json.dumps(ref), file=sys.stderr)


if __name__ == "__main__":
    main()
