"""Compare eager and bounded Rul scans of exactly the same on-disk column."""
import argparse
import json
import platform
from pathlib import Path
import re
import statistics
import subprocess
import tempfile


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("--pairs", type=int, default=5)
    p.add_argument("--cap", action="store_true", help="enforce 64 MiB address space on Linux")
    args = p.parse_args()
    mac = platform.system() == "Darwin"
    if args.pairs < 1 or (args.cap and platform.system() != "Linux"):
        p.error("use positive pairs and Linux for the address limit")
    n = 16_777_233
    with tempfile.TemporaryDirectory() as root:
        cmd = [args.binary.resolve(), Path(root) / "store", str(n)]
        subprocess.run([*cmd, "seed"], check=True)
        data = {"whole": [], "stream": []}
        for i in range(-1, args.pairs):
            for mode in list(data)[::(-1 if i % 2 else 1)]:
                opts = ["-l"] if mac else ["-f", "RSS=%M"]
                invocation = [*cmd, mode]
                if args.cap and mode == "stream":
                    invocation = ["bash", "-c", 'ulimit -v 65536 && exec "$@"', "scan", *invocation, "--cap-check"]
                proc = subprocess.run(["/usr/bin/time", *opts, *invocation], text=True,
                                      capture_output=True, check=True, timeout=60)
                m = re.search(r"(\d+)\s+maximum resident set size" if mac else r"RSS=(\d+)", proc.stderr)
                if not m:
                    raise ValueError(proc.stderr)
                peak = int(m[1]) * (1 if mac else 1024)
                ns, rows, value = map(int, proc.stdout.split())
                if (rows, value) != (n, (n//1024)*523776 + sum(range(n%1024))) or min(ns, peak) <= 0:
                    raise ValueError(proc.stdout)
                if mode == "stream" and peak > 16 * 1024**2:
                    raise ValueError("stream exceeded 16 MiB peak RSS")
                if i >= 0:
                    data[mode].append([ns, peak])
        print(json.dumps(dict(host=platform.platform(), rows=n, value=value, capped=args.cap,
                              samples_ns_bytes=data, medians={k: list(map(statistics.median, zip(*v)))
                                                              for k, v in data.items()})))


if __name__ == "__main__":
    main()
