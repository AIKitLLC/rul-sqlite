"""Build a locked checkout or exercise an installed MCP binary in isolation."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def smoke(binary):
    requests = [
        ("initialize", {"protocolVersion": "2024-11-05"}),
        ("tools/list", {}),
        ("tools/call", {"name": "rulite.search", "arguments": {"query": ""}}),
        ("tools/call", {"name": "rulite.execute", "arguments": {"op": "describe", "arguments": {}}}),
    ]
    wire = "".join(json.dumps(dict(jsonrpc="2.0", id=i, method=m, params=p)) + "\n"
                   for i, (m, p) in enumerate(requests, 1))
    env = os.environ.copy()
    env.pop("RULITE_MCP_PACKS", None)
    with tempfile.TemporaryDirectory() as tmp:
        result = subprocess.run([binary, "--rows", "128"], input=wire, text=True, cwd=tmp,
                                env=env, stdout=subprocess.PIPE, timeout=30, check=True)
    replies = [json.loads(line) for line in result.stdout.splitlines()]
    if [r.get("id") for r in replies] != [1, 2, 3, 4]:
        raise ValueError("unexpected response IDs")
    for r in replies:
        if r.get("jsonrpc") != "2.0" or "error" in r or r["result"].get("isError"):
            raise ValueError(f"RPC {r['id']} failed")
    init, tools, search, execute = [r["result"] for r in replies]
    if not init.get("serverInfo") or sorted(t["name"] for t in tools["tools"]) != ["rulite.execute", "rulite.search"]:
        raise ValueError("unexpected MCP identity or tools")
    if "describe" not in {r["name"] for r in search["structuredContent"]["results"]}:
        raise ValueError("missing describe operation")
    snapshot = execute["structuredContent"]
    if (snapshot["table"], snapshot["rows"]) != ("events", 128):
        raise ValueError("wrong demo snapshot")
    print("PASS  rulite.search + rulite.execute  events (128 rows)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="path to an existing rulite-mcp executable")
    args = parser.parse_args()
    binary = args.binary
    if binary is None:
        root = Path(__file__).resolve().parents[1]
        build = subprocess.run(["cargo", "build", "--locked", "--bin", "rulite-mcp",
                                "--message-format=json-render-diagnostics"], cwd=root,
                               text=True, stdout=subprocess.PIPE, check=True)
        binary, = [Path(item["executable"]) for item in map(json.loads, build.stdout.splitlines())
                   if item.get("executable") and item["target"]["name"] == "rulite-mcp"]
    smoke(binary.resolve())
