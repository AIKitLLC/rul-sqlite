"""Compare two resident rulite-mcp binaries over stdio on one machine.

Build both with the same toolchain and flags (cargo build --locked --release
-p rulite-mcp). Run python3 scripts/bench_compare/mcp_pairs.py BEFORE AFTER
--output pairs.json. Each sample includes transport and JSON serialization.
Process startup, snapshot construction and client validation are excluded.
"""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import time

SKILL = Path(__file__).resolve().parents[2] / "crates/mcp/SKILL.md"
WARMUP = 40


def cases():
    source = SKILL.read_text(encoding="utf8").split("```rul\n")[1].split("```")[0]

    def run(text, column="amount"):
        return {"source": text, "columns": [column]}

    yield "describe", "describe", {}, None
    yield "sum8", "run_rul", run(source), None
    yield "reject", "run_rul", run(source.replace("cap 0x0", "cap 0x1")), "RUL-H001"
    yield "token", "run_rul", run(source.replace("read(0,1)", "read(0,2)")), "RUL-E022"
    yield "column", "run_rul", run(source, 'cột "x"'), "RUL-H009"
    yield "missing", "run_rul", {}, "RUL-H014"


def check(row, name, code):
    response = json.loads(row)
    result = response["result"]
    payload = result["structuredContent"]
    text = result["content"][0]["text"]
    valid = (response["id"] == 1 and response["jsonrpc"] == "2.0"
             and result["isError"] is (code is not None))
    if code:
        # The text is the message, then one "name: value" line per recovery field.
        advice = "".join(
            f"\n{key}: " + (value if isinstance(value, str) else json.dumps(
                value, ensure_ascii=False, separators=(",", ":")))
            for key, value in payload.get("recovery", {}).items())
        valid = valid and payload["code"] == code and payload["message"] + advice == text
        if name == "missing":
            valid = valid and "source" in payload["recovery"]["expected"]
        if name == "reject":
            valid = valid and "CAP_NONE" in text
    else:
        field, expected = ("rows", 8) if name == "describe" else ("value", 42668)
        valid = valid and json.loads(text) == payload and payload[field] == expected
    if not valid:
        raise ValueError(f"unexpected {name} response: {row!r}")


def session(binaries, index, count, references):
    samples = {}
    env = os.environ.copy()
    env.pop("RULITE_MCP_PACKS", None)
    with contextlib.ExitStack() as stack:
        servers = {}
        for j in (index % 2, 1 - index % 2):
            servers[j] = stack.enter_context(subprocess.Popen(
                [binaries[j], "--rows", "8"], env=env, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, text=True, encoding="utf8"))
        for name, op, args, code in cases():
            params = {"name": "rulite.execute", "arguments": {"op": op, "arguments": args}}
            cmd = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": params}) + "\n"
            samples[name] = [[], []]
            for i in range(-WARMUP, count):
                first = (i + index) % 2
                for j in (first, 1 - first):
                    server = servers[j]
                    start = time.perf_counter_ns()
                    server.stdin.write(cmd)
                    server.stdin.flush()
                    row = server.stdout.readline()
                    ns = time.perf_counter_ns() - start
                    check(row, name, code)
                    if row != references.setdefault(name, row):
                        raise ValueError(f"{name} response changed on binary {j}")
                    if i >= 0:
                        samples[name][j].append(ns)
        for server in servers.values():
            server.stdin.close()
            if server.wait(timeout=10):
                raise RuntimeError("MCP exited unsuccessfully")
    return samples


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--sessions", type=int, default=5)
    parser.add_argument("--pairs", type=int, default=2000)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if min(args.sessions, args.pairs) < 1:
        parser.error("sessions and pairs must be positive")
    binaries = [args.before.resolve(), args.after.resolve()]
    references = {}
    raw = [session(binaries, n, args.pairs, references) for n in range(args.sessions)]
    summary = {}
    for name in references:
        pooled = [sorted(x for data in raw for x in data[name][j]) for j in range(2)]
        a, b = map(statistics.median, pooled)
        p95 = [values[(95 * len(values) - 1) // 100] for values in pooled]
        delta = 100 * (b / a - 1)
        summary[name] = dict(median_ns=[a, b], p95_ns=p95, median_change_pct=delta)
        print(f"{name:10} median {a} -> {b} ns ({delta:+.2f}%)  p95 {p95} ns")
    hashes = [hashlib.sha256(p.read_bytes()).hexdigest() for p in binaries]
    report = dict(platform=platform.platform(), python=platform.python_version(),
                  sha256_before_after=hashes, warmup=WARMUP, pairs_per_session=args.pairs,
                  responses=references, summary=summary, samples_ns_before_after=raw)
    args.output.write_text(json.dumps(report) + "\n", encoding="utf8")


if __name__ == "__main__":
    main()
