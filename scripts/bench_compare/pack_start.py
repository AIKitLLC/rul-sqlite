"""Verify an external snapshot on every fresh start, including a refusal case."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile
import time


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("fixture_builder", type=Path)
    p.add_argument("mime_db", type=Path)
    p.add_argument("--before", type=Path)
    p.add_argument("--reps", type=int, default=50)
    args = p.parse_args()
    if args.reps < 20:
        p.error("use at least 20 fresh starts")
    db = json.loads(args.mime_db.read_bytes())
    if len(db) != 2522:
        raise ValueError("unexpected mime-db")
    builds = [("candidate", args.binary.resolve())]
    if args.before:
        builds.insert(0, ("before", args.before.resolve()))
    env = os.environ.copy()
    env.pop("RULITE_MCP_PACKS", None)
    timings = {k: [] for k, _ in builds}
    keys = sorted(db)
    with tempfile.TemporaryDirectory() as d:
        root = Path(d) / "snapshot"
        pack = root / "pack.json"
        subprocess.run([args.fixture_builder.resolve(), args.mime_db.resolve(), root],
                       check=True, cwd=d, timeout=60)
        for i in range(-1, args.reps):
            key = keys[(i * 701 + 37) % len(keys)]
            request = json.dumps(dict(op="mime.lookup", arguments=dict(
                table="types", column="name", value=key, version="1.54.0")))
            expected = dict(name=key, extensions=",".join(db[key].get("extensions", [])))
            for label, exe in builds[::(-1 if i % 2 else 1)]:
                cmd = [exe, "--pack", pack, "execute", request]
                start = time.perf_counter_ns()
                with subprocess.Popen(cmd, env=env, cwd=d, stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL) as proc:
                    line = proc.stdout.readline()
                    ns = time.perf_counter_ns() - start
                    if proc.wait(timeout=15) or proc.stdout.read():
                        raise ValueError("unexpected exit or output")
                response = json.loads(line)
                v = response["structuredContent"]
                if (response["isError"] or v["rows"] != [expected] or v["count"] != 1
                        or v["version"] != "1.54.0"):
                    raise ValueError((expected, response))
                if i >= 0:
                    timings[label].append(ns)
        manifest = json.loads(pack.read_text())
        manifest["manifest_sha256"] = "0" * 64
        pack.write_text(json.dumps(manifest))
        for _, exe in builds:
            bad = subprocess.run([exe, "--pack", pack, "execute", request], env=env, cwd=d,
                                 timeout=15, capture_output=True)
            if bad.returncode != 2 or bad.stdout or b"sha256" not in bad.stderr:
                raise ValueError("corrupt manifest did not fail closed")
    print(json.dumps(dict(platform=platform.platform(), rows=len(keys),
                          sha256=hashlib.sha256(args.mime_db.read_bytes()).hexdigest(),
                          samples_ns=timings, p50_p95_ns={k: [statistics.median(v),
                          sorted(v)[math.ceil(.95 * len(v)) - 1]] for k, v in timings.items()})))


if __name__ == "__main__":
    main()
