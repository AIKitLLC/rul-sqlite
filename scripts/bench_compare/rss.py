"""Per-process high water marks for three release workloads. Linux and macOS."""
import argparse
import json
import platform
from pathlib import Path
import re
import statistics
import subprocess
import tempfile

SIZES = [16384, 262144, 1000000]
# Fixed process allowance plus bytes per input row, including fixture creation.
BYTES_PER_ROW = {"open": 16, "scan": 44, "join": 64}


def limit(phase, rows, measured):
    ceiling = 16 * 1024**2 + BYTES_PER_ROW[phase] * rows
    if not 0 < measured <= ceiling:
        raise ValueError(f"{phase} {rows}: RSS {measured} outside (0, {ceiling}]")


def peak(binary, directory, rows, phase):
    mac = platform.system() == "Darwin"
    opts = ["-l"] if mac else ["-f", "RSS=%M"]
    proc = subprocess.run(["/usr/bin/time", *opts, binary, directory, str(rows), phase],
                          check=True, stderr=subprocess.PIPE, text=True)
    pattern = r"(\d+)\s+maximum resident set size" if mac else r"RSS=(\d+)"
    match = re.search(pattern, proc.stderr)
    if match is None:
        raise ValueError(proc.stderr)
    return int(match[1]) * (1 if mac else 1024)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("candidate", type=Path)
    p.add_argument("--baseline", type=Path)
    p.add_argument("--pairs", default=5, type=int)
    args = p.parse_args()
    if args.pairs < 1:
        p.error("positive pair count required")
    bins = {"candidate": args.candidate.resolve()}
    if args.baseline:
        bins["baseline"] = args.baseline.resolve()
    results = []
    for rows in SIZES:
        with tempfile.TemporaryDirectory() as tmp:
            # Both readers open the same immutable files.
            subprocess.run([bins.get("baseline", bins["candidate"]), tmp,
                            str(rows), "write"], check=True)
            for phase in BYTES_PER_ROW:
                raw = {name: [] for name in bins}
                for i in range(args.pairs):
                    for name in list(bins)[::1 if i % 2 else -1]:
                        rss = peak(bins[name], tmp, rows, phase)
                        if name == "candidate":
                            limit(phase, rows, rss)
                        raw[name].append(rss)
                results.append(dict(rows=rows, phase=phase, bytes=raw,
                                    median_bytes={k: statistics.median(v) for k, v in raw.items()}))
    print(json.dumps(dict(host=platform.platform(), samples=results)))


if __name__ == "__main__":
    main()
