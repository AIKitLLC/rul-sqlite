"""Spawn to first checked output line. No handshake, connection reuse or cache flush."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import time

AMOUNTS = [8808, 3439, 17, 7266, 4247, 8499, 2069, 8323]
SQL = "WITH events(amount) AS (VALUES " + ",".join(
    f"({n})" for n in AMOUNTS
) + ") SELECT SUM(amount) FROM events;"
SKILL = Path(__file__).resolve().parents[2] / "crates/mcp/SKILL.md"


def query(rows):
    source = SKILL.read_text().split("```rls\n")[1].split("```")[0]
    return json.dumps({"op": "run_rul", "arguments": {
        "source": source.replace("len=8", f"len={rows}"), "columns": ["amount"]}})


def check(kind, line):
    if kind == "sql":
        got = int(line)
    else:
        response = json.loads(line)
        if response["isError"] is not False:
            raise ValueError(response)
        got = response["structuredContent"]["rows" if kind == "describe" else "value"]
    expected = {"describe": 1_000_000, "large": 5_005_159_729}.get(kind, sum(AMOUNTS))
    if got != expected:
        raise ValueError((kind, got, expected))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("after", type=Path)
    p.add_argument("--before", type=Path)
    p.add_argument("--duckdb", help="DuckDB CLI binary, version 2.0.1")
    p.add_argument("--reps", default=50, type=int)
    a = p.parse_args()
    if a.reps < 20:
        p.error("use at least 20 fresh processes")
    commands = {}
    for label, binary in [("before", a.before), ("after", a.after)]:
        if binary is None:
            continue
        for name, n, op in [("sum8", 8, query(8)), ("large", 1_000_000, query(1_000_000)),
                            ("describe", 1_000_000, '{"op":"describe"}')]:
            commands[f"{label}-{name}"] = (name, [str(binary.resolve()), "--rows", str(n),
                                                  "execute", op])
    versions = {}
    if a.duckdb:
        sqlite = shutil.which("sqlite3")
        if not sqlite:
            p.error("sqlite3 CLI required with --duckdb")
        commands["SQLite"] = ("sql", [sqlite, "-init", os.devnull, "-batch", ":memory:", SQL])
        commands["DuckDB"] = ("sql", [a.duckdb, "-no-agent", "-init", os.devnull, "-csv",
                                      "-noheader", ":memory:", "-c", SQL])
        for name in ("SQLite", "DuckDB"):
            versions[name] = subprocess.check_output([commands[name][1][0], "-version"],
                                                     text=True).strip()
    env = os.environ.copy()
    env.pop("RULITE_MCP_PACKS", None)
    samples = {k: [] for k in commands}
    names = list(commands)
    for i in range(a.reps):
        # Reverse each successive pair, then rotate the starting engine.
        offset = (i // 2) % len(names)
        order = names[offset:] + names[:offset]
        for key in reversed(order) if i % 2 else order:
            kind, cmd = commands[key]
            start = time.perf_counter_ns()
            with subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                  env=env) as proc:
                line = proc.stdout.readline()
                ns = time.perf_counter_ns() - start
                if proc.wait(timeout=30) or proc.stdout.read():
                    raise ValueError(f"bad exit or extra output from {key}")
            check(kind, line)
            samples[key].append(ns)
    summary = {k: [statistics.median(v), sorted(v)[math.ceil(.95 * len(v)) - 1]]
               for k, v in samples.items()}
    print(json.dumps(dict(host=platform.platform(), versions=versions, reps=a.reps,
                          sha256={label: hashlib.sha256(b.read_bytes()).hexdigest()
                                  for label, b in [('before', a.before), ('after', a.after)] if b},
                          median_p95_ns=summary, ns=samples)))


if __name__ == "__main__":
    main()
