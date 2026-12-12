"""Alternating fresh processes, retaining all attempts. Timings are descriptive."""
import argparse
from collections import Counter
import json
import math
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile


def percentile(hist, fraction):
    rank = math.ceil(sum(hist.values()) * fraction)
    for value in sorted(hist):
        rank -= hist[value]
        if rank <= 0:
            return value
    raise ValueError("empty distribution")


def summarize(samples):
    hist = Counter()
    rates = []
    for s in samples:
        k = len(s["commit_ns"])
        readers = s["readers"]
        n = sum(s["counts"])
        if not (len(s["counts"]) == len(s["interval_ns"]) == k
                and len(s["ingest_ns"]) == len(s["visibility_ns"]) == readers * k
                and n + readers == sum(v for _, v in s["hist_ns"]) and n > 0):
            raise ValueError("missing samples")
        hist.update(dict(s["hist_ns"]))
        rates.append(n * 1e9 / sum(s["interval_ns"]))
    result = dict(reads=sum(hist.values()), median_rps=round(statistics.median(rates)),
                  stalls=sum(s["stalls"] for s in samples), max_ns=max(s["max_ns"] for s in samples),
                  skipped=sum(s["skipped"] for s in samples))
    for name in ("read_ns", "commit_ns", "visibility_ns", "ingest_ns"):
        bins = hist if name == "read_ns" else Counter(x for s in samples for x in s[name])
        result[name] = [percentile(bins, q) for q in (.5, .95, .99, .999)]
    return result


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("candidate", type=Path)
    p.add_argument("--baseline", type=Path)
    p.add_argument("--pairs", type=int, default=4)
    p.add_argument("--batches", type=int, default=40)
    p.add_argument("--period-ms", type=int, default=60)
    p.add_argument("--wait-ms", type=int, default=0)
    p.add_argument("--burst", type=int, default=0)
    p.add_argument("--readers", type=int, nargs="+", default=[1, 4, 8, 16])
    args = p.parse_args()
    if args.burst < 0 or (args.burst and args.wait_ms):
        p.error("use a nonnegative burst or --wait-ms, never both")
    if any(n < 1 or n > 64 for n in args.readers):
        p.error("readers must be in 1..64")
    if args.pairs < 1:
        p.error("pairs must be positive")
    builds = [("after", args.candidate)]
    if args.baseline:
        builds.insert(0, ("before", args.baseline))
    rows = {level: {k: [] for k, _ in builds} for level in args.readers}
    for i in range(args.pairs):
        for j, (n, sides) in enumerate(rows.items()):
            for label, binary in builds[::(-1 if (i + j) % 2 else 1)]:
                with tempfile.TemporaryDirectory() as d:
                    cmd = [binary.resolve(), Path(d) / "db", str(n), str(args.batches),
                           str(args.period_ms), str(args.wait_ms)]
                    if label == "after" and args.burst:
                        cmd.append(str(args.burst))
                    data = subprocess.check_output(cmd)
                    s = json.loads(data)
                    if s.get("burst", 0) != (args.burst if label == "after" else 0):
                        raise ValueError("wrong burst")
                    if s["wait_ms"] != args.wait_ms:
                        raise ValueError("wrong wait")
                    if (s["readers"], len(s["commit_ns"]), s["period_ms"]) != (n, args.batches, args.period_ms):
                        raise ValueError("wrong settings")
                    sides[label].append(s)
    summary = {n: {k: summarize(v) for k, v in sides.items()} for n, sides in rows.items()}
    print(json.dumps(dict(host=platform.platform(), summary=summary, samples=rows)))


if __name__ == "__main__":
    main()
