"""Alternate two release builds of crates/store/examples/readers.rs."""
import argparse
import json
import math
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile


def summarize(samples):
    commits = sorted(t for s in samples for t in s["commit_ns"])
    rates = [sum(n * 1e9 / t for n, t in zip(s["read_counts"], s["reader_ns"]))
             for s in samples]
    return dict(median_reads_s=round(statistics.median(rates)),
                total_reads=sum(sum(s["read_counts"]) for s in samples),
                commits=len(commits), commit_p50_ns=statistics.median(commits),
                commit_p95_ns=commits[math.ceil(.95 * len(commits)) - 1],
                reads_ge_100ms=sum(sum(s["reads_ge_100ms"]) for s in samples),
                max_read_ns=max(max(s["max_read_ns"]) for s in samples))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--baseline", type=Path, required=True)
    p.add_argument("--candidate", type=Path, default=Path("target/release/examples/readers"))
    p.add_argument("--seconds", type=int, default=4)
    p.add_argument("--pairs", type=int, default=3)
    args = p.parse_args()
    if args.seconds < 1 or args.pairs < 1:
        p.error("duration and pairs must be positive")
    builds = [("before", args.baseline), ("after", args.candidate)]
    levels = (1, 4, 8, 16)
    rows = {n: {label: [] for label, _ in builds} for n in levels}
    for i in range(args.pairs):
        for j, n in enumerate(levels):
            for label, binary in builds[::(-1 if (i + j) % 2 else 1)]:
                with tempfile.TemporaryDirectory() as d:
                    out = subprocess.check_output([binary.resolve(), Path(d) / "db",
                                                   str(n), str(args.seconds), "0"])
                sample = json.loads(out)
                if sample["readers"] != n or sample["seconds"] != args.seconds:
                    raise ValueError("incorrect test configuration")
                rows[n][label].append(sample)
    summary = {n: {k: summarize(v) for k, v in sides.items()} for n, sides in rows.items()}
    print(json.dumps(dict(platform=platform.platform(), summary=summary, samples=rows)))


if __name__ == "__main__":
    main()
