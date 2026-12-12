"""Run pkg-node in three runtimes and require exact frames before emitting timings."""
import json
from pathlib import Path
from statistics import median
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
COMMANDS = [["node"], ["deno", "run", "--allow-read=wasm"], ["bun"]]


def run(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def main():
    with tempfile.TemporaryDirectory() as tmp:
        run(sys.executable, "scripts/bench_compare/gen_dataset.py", "1000000", tmp)
        ref = json.loads((Path(tmp) / "reference.json").read_text())
    samples = {}
    for cmd in COMMANDS:
        run(*cmd, "wasm/cache.test.mjs")
        samples[cmd[0]] = dict(version=run(cmd[0], "--version").splitlines()[0], ms=[])
    # Rotate start order. Round zero checks all three before sampling.
    for i in range(7):
        start = i % len(COMMANDS)
        for cmd in COMMANDS[start:] + COMMANDS[:start]:
            output = run(*cmd, "wasm/smoke.mjs")
            row = json.loads(next(x for x in output.splitlines() if x.startswith("{")))
            if row["results"] != ref or "ALL SMOKE CHECKS PASS" not in output:
                raise ValueError(f"{cmd[0]} failed exact reference")
            if i:
                samples[cmd[0]]["ms"].append(row["timings"])
    for item in samples.values():
        item["median_ms"] = {k: median(x[k] for x in item["ms"]) for k in item["ms"][0]}
    print(json.dumps(samples, indent=2))


if __name__ == "__main__":
    main()
