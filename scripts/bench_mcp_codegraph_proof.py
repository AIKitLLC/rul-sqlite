#!/usr/bin/env python3
"""Clean-room, reproducible proof & A/B benchmark suite for `rulite-mcp` (rul-codegraph).

Measures the real release `rulite-mcp` binary over live stdio JSON-RPC across real
repositories (AIKitLLC/rul-sqlite + AIKitLLC/change-atlas):

1. Polyglot Ingest & Zero-Cold-Start Persistence (`graph_ingest` vs `graph_save` -> `graph_load`)
   with SHA-256 byte-exact `arcade_report` parity verification.
2. Persistent Sidecar Hot Query Latency (p50 / p95 / p99 ms) across all core graph MCP ops.
3. Real Git Commit Ground-Truth A/B Proof:
   - `rulite-mcp` (`arcade_context diff_impact` + `context_for_task` + `graph_blast_radius`)
   - vs Naive Baseline (reading files in the touched module/crate + `grep -rn` search)
   - Measures exact payload bytes, estimated tokens (bytes / 4), token reduction %,
     wall-clock latency, and co-changed file recall.
4. Real Hotspot & Structural Audit (`graph_hotspots`) across real production codebases.
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import tempfile
import time


class McpClient:
    """Persistent stdio JSON-RPC 2.0 client for `rulite-mcp`."""

    def __init__(self, bin_path: Path):
        self.bin_path = bin_path
        self.proc = subprocess.Popen(
            [str(bin_path)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self._id = 0
        self._rpc(
            "initialize",
            {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "rulite-mcp-proof", "version": "1.0.0"},
            },
        )

    def _rpc(self, method: str, params: dict) -> tuple[dict, float, int]:
        self._id += 1
        req = {"jsonrpc": "2.0", "id": self._id, "method": method, "params": params}
        line = json.dumps(req, separators=(",", ":")) + "\n"
        assert self.proc.stdin is not None and self.proc.stdout is not None
        t0 = time.perf_counter()
        self.proc.stdin.write(line)
        self.proc.stdin.flush()
        resp_line = self.proc.stdout.readline()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        if not resp_line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"MCP server exited unexpectedly: {err}")
        parsed = json.loads(resp_line)
        if "error" in parsed:
            raise RuntimeError(f"JSON-RPC error: {parsed['error']}")
        result = parsed["result"]
        if result.get("isError"):
            raise RuntimeError(f"MCP tool error: {result}")
        return result, elapsed_ms, len(resp_line.encode("utf-8"))

    def execute(self, op: str, arguments: dict) -> tuple[dict, float, int]:
        return self._rpc(
            "tools/call",
            {"name": "rulite.execute", "arguments": {"op": op, "arguments": arguments}},
        )

    def close(self) -> None:
        if self.proc.stdin:
            try:
                self.proc.stdin.close()
            except Exception:
                pass
        try:
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()


def pct(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 3)


def dir_size_bytes(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            total += (Path(root) / f).stat().st_size
    return total


def sha256_str(s: str) -> str:
    return hashlib.sha256(s.encode("utf-8")).hexdigest()


def collect_real_commits(repo_dir: Path, src_prefix: str, ext: str, limit: int = 15) -> list[dict]:
    """Deterministically collect recent non-merge commits touching 2..12 source files."""
    out = subprocess.check_output(
        [
            "git",
            "-C",
            str(repo_dir),
            "log",
            "--no-merges",
            "-n",
            "120",
            "--pretty=format:===COMMIT===%H%x09%s",
            "--name-only",
        ],
        text=True,
    )
    commits = []
    cur = None
    for raw in out.splitlines():
        line = raw.strip()
        if line.startswith("===COMMIT==="):
            if cur is not None:
                commits.append(cur)
            sha, subj = line[len("===COMMIT===") :].split("\t", 1)
            cur = {"sha": sha, "subject": subj, "files": []}
        elif line and cur is not None:
            cur["files"].append(line)
    if cur is not None:
        commits.append(cur)

    selected = []
    for c in commits:
        src_files = sorted(
            {
                f
                for f in c["files"]
                if f.startswith(src_prefix) and f.endswith(ext) and (repo_dir / f).is_file()
            }
        )
        if 2 <= len(src_files) <= 12:
            selected.append(
                {
                    "sha": c["sha"][:12],
                    "subject": c["subject"],
                    "files": src_files,
                }
            )
            if len(selected) >= limit:
                break
    return selected


def run_persistence_proof(bin_path: Path, targets: list[dict], tmp_root: Path) -> list[dict]:
    results = []
    for t in targets:
        name = t["name"]
        path = Path(t["path"])
        lang = t["lang"]
        store_dir = tmp_root / f"store_{name}"
        if store_dir.exists():
            shutil.rmtree(store_dir)

        c1 = McpClient(bin_path)
        try:
            ing_res, ingest_ms, _ = c1.execute("graph_ingest", {"path": str(path), "lang": lang})
            sc = ing_res["structuredContent"]
            handle = sc["handle"]
            nodes = int(sc["nodes"])
            edges = int(sc["edges"])

            rep1, rep1_ms, _ = c1.execute("arcade_report", {"handle": handle, "mode": "full"})
            rep1_text = rep1["content"][0]["text"]
            rep1_sha = sha256_str(rep1_text)

            _, save_ms, _ = c1.execute(
                "graph_save", {"handle": handle, "store_path": str(store_dir)}
            )
        finally:
            c1.close()

        store_bytes = dir_size_bytes(store_dir)

        # Fresh process cold reload from persisted rulite-store
        c2 = McpClient(bin_path)
        try:
            load_res, load_ms, _ = c2.execute("graph_load", {"store_path": str(store_dir)})
            sc2 = load_res["structuredContent"]
            h2 = sc2["handle"]
            nodes2 = int(sc2["nodes"])
            edges2 = int(sc2["edges"])

            rep2, rep2_ms, _ = c2.execute("arcade_report", {"handle": h2, "mode": "full"})
            rep2_text = rep2["content"][0]["text"]
            rep2_sha = sha256_str(rep2_text)
        finally:
            c2.close()

        assert nodes == nodes2 and edges == edges2, f"node/edge mismatch for {name}"
        assert rep1_sha == rep2_sha, f"arcade_report SHA-256 drift after graph_load for {name}"

        results.append(
            {
                "target": name,
                "lang": lang,
                "nodes": nodes,
                "edges": edges,
                "ingest_ms": round(ingest_ms, 3),
                "nodes_per_sec": int(nodes / max(ingest_ms / 1000.0, 1e-6)),
                "save_ms": round(save_ms, 3),
                "store_kib": round(store_bytes / 1024.0, 1),
                "cold_load_ms": round(load_ms, 3),
                "reload_speedup": round(ingest_ms / max(load_ms, 1e-6), 2),
                "report_first_ms": round(rep1_ms, 3),
                "report_after_load_ms": round(rep2_ms, 3),
                "report_sha256_parity": True,
                "report_sha256": rep1_sha[:16],
            }
        )
    return results


def run_hot_latency_proof(bin_path: Path, repo_path: Path, lang: str, rounds: int = 30) -> dict:
    client = McpClient(bin_path)
    try:
        ing_res, ingest_ms, _ = client.execute(
            "graph_ingest", {"path": str(repo_path), "lang": lang}
        )
        handle = ing_res["structuredContent"]["handle"]
        nodes = int(ing_res["structuredContent"]["nodes"])
        edges = int(ing_res["structuredContent"]["edges"])

        # Seed a real function node for graph_expand
        lk, _, _ = client.execute("graph_lookup", {"handle": handle, "name": "ingest", "exact": False})
        seed_id = int(lk["structuredContent"]["nodes"][0]["id"])
        sample_path = lk["structuredContent"]["nodes"][0]["path"]

        ops = [
            ("arcade_report_summary", "arcade_report", {"handle": handle, "mode": "summary"}),
            ("graph_hotspots_top20", "graph_hotspots", {"handle": handle, "min_cyclomatic": 5, "limit": 20}),
            ("graph_lookup_exact", "graph_lookup", {"handle": handle, "name": "CodeGraph", "exact": True}),
            ("graph_lookup_partial", "graph_lookup", {"handle": handle, "name": "blast_radius", "exact": False}),
            ("graph_expand_2hop", "graph_expand", {"handle": handle, "seeds": [seed_id], "hops": 2}),
            ("graph_blast_radius", "graph_blast_radius", {"handle": handle, "query_text": "arcade report scc coupling", "k": 5, "hops": 2}),
            ("arcade_context_diff_impact", "arcade_context", {"handle": handle, "action": "diff_impact", "paths": [sample_path]}),
            ("arcade_context_for_task", "arcade_context", {"handle": handle, "action": "context_for_task", "query_text": "codegraph persistence store snapshot", "max_files": 8}),
            ("arcade_guard_check", "arcade_guard", {"handle": handle, "action": "check", "style": "layered"}),
        ]

        # Warmup (3 calls per op)
        for _, op, args in ops:
            for _ in range(3):
                client.execute(op, args)

        metrics = {}
        for label, op, args in ops:
            times = []
            payload_bytes = 0
            for _ in range(rounds):
                _, ms, b = client.execute(op, args)
                times.append(ms)
                payload_bytes = b
            metrics[label] = {
                "p50_ms": pct(times, 50),
                "p95_ms": pct(times, 95),
                "p99_ms": pct(times, 99),
                "mean_ms": round(statistics.mean(times), 3),
                "payload_bytes": payload_bytes,
                "est_tokens": (payload_bytes + 3) // 4,
            }

        # Top 10 real hotspots from graph_hotspots
        hs_res, _, _ = client.execute(
            "graph_hotspots", {"handle": handle, "min_cyclomatic": 5, "limit": 10}
        )
        top_hotspots = hs_res["structuredContent"]["hotspots"]

        return {
            "repo": str(repo_path.name),
            "nodes": nodes,
            "edges": edges,
            "ingest_ms": round(ingest_ms, 3),
            "rounds": rounds,
            "ops": metrics,
            "top_hotspots": top_hotspots,
        }
    finally:
        client.close()


def run_ab_pr_proof(
    bin_path: Path, repo_dir: Path, ingest_subdir: str, lang: str, ext: str, limit: int = 12
) -> dict:
    """Compare rulite-mcp vs naive module scan + grep on real merged multi-file commits."""
    commits = collect_real_commits(repo_dir, f"{ingest_subdir}/", ext, limit=limit)
    ingest_root = repo_dir / ingest_subdir

    client = McpClient(bin_path)
    try:
        ing_res, _, _ = client.execute("graph_ingest", {"path": str(ingest_root), "lang": lang})
        handle = ing_res["structuredContent"]["handle"]

        cases = []
        for c in commits:
            rel_files = [f[len(ingest_subdir) + 1 :] for f in c["files"]]
            anchor = rel_files[0]
            targets = set(rel_files[1:])

            # 1) MCP path: diff_impact(anchor) + context_for_task(subject, max_files=10)
            res_di, ms_di, bytes_di = client.execute(
                "arcade_context",
                {"handle": handle, "action": "diff_impact", "paths": [anchor]},
            )
            res_ctx, ms_ctx, bytes_ctx = client.execute(
                "arcade_context",
                {
                    "handle": handle,
                    "action": "context_for_task",
                    "query_text": f"{c['subject']} {Path(anchor).stem}",
                    "max_files": 10,
                },
            )
            mcp_ms = ms_di + ms_ctx
            mcp_bytes = bytes_di + bytes_ctx

            # Extract predicted paths from MCP responses
            predicted = set()
            try:
                di_json = json.loads(res_di["content"][0]["text"])
                for key in ("impacted_files", "affected_files", "direct_dependents", "transitive_dependents"):
                    for item in di_json.get(key, []):
                        if isinstance(item, str):
                            predicted.add(item)
                        elif isinstance(item, dict) and item.get("path"):
                            predicted.add(item["path"])
            except Exception:
                pass
            try:
                ctx_json = json.loads(res_ctx["content"][0]["text"])
                for item in ctx_json.get("files", []) + ctx_json.get("ranked_files", []):
                    if isinstance(item, str):
                        predicted.add(item)
                    elif isinstance(item, dict) and item.get("path"):
                        predicted.add(item["path"])
            except Exception:
                pass

            hits = len(targets & predicted)
            recall = round(hits / max(1, len(targets)), 4)

            # 2) Naive baseline: read all source files in anchor's crate/top-dir + grep for anchor stem
            top_mod = Path(anchor).parts[0] if Path(anchor).parts else ""
            naive_dir = ingest_root / top_mod if top_mod else ingest_root
            t0 = time.perf_counter()
            naive_bytes = 0
            for p in naive_dir.rglob(f"*{ext}"):
                if p.is_file():
                    naive_bytes += p.stat().st_size
            # Also run grep -rn for anchor stem across ingest_root
            grep_proc = subprocess.run(
                ["grep", "-rn", Path(anchor).stem, str(ingest_root)],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
            naive_ms = (time.perf_counter() - t0) * 1000.0
            naive_total_bytes = naive_bytes + len(grep_proc.stdout)

            token_reduction = round(
                (1.0 - (mcp_bytes / max(1, naive_total_bytes))) * 100.0, 2
            )
            cases.append(
                {
                    "sha": c["sha"],
                    "subject": c["subject"][:90],
                    "anchor": anchor,
                    "co_changed_count": len(targets),
                    "mcp_hits": hits,
                    "mcp_recall": recall,
                    "mcp_ms": round(mcp_ms, 3),
                    "naive_ms": round(naive_ms, 3),
                    "speedup": round(naive_ms / max(mcp_ms, 1e-6), 2),
                    "mcp_tokens": (mcp_bytes + 3) // 4,
                    "naive_tokens": (naive_total_bytes + 3) // 4,
                    "token_reduction_pct": token_reduction,
                }
            )

        avg_recall = round(statistics.mean([x["mcp_recall"] for x in cases]), 4) if cases else 0.0
        med_reduction = round(statistics.median([x["token_reduction_pct"] for x in cases]), 2) if cases else 0.0
        med_speedup = round(statistics.median([x["speedup"] for x in cases]), 2) if cases else 0.0
        return {
            "repo": repo_dir.name,
            "commits_evaluated": len(cases),
            "mean_cochange_recall": avg_recall,
            "median_token_reduction_pct": med_reduction,
            "median_latency_speedup": med_speedup,
            "cases": cases,
        }
    finally:
        client.close()


def render_markdown(report: dict) -> str:
    lines = [
        "# `rulite-mcp` (rul-codegraph) Clean-Room Proof & A/B Benchmark Report",
        "",
        f"- **Generated UTC:** `{report['generated_utc']}`",
        f"- **Binary:** `{report['binary_version']}`",
        f"- **Host:** `{report['host']}`",
        "- **Methodology:** Live persistent stdio JSON-RPC 2.0 against release `rulite-mcp` binary on real production repositories (`AIKitLLC/rul-sqlite` and `AIKitLLC/change-atlas`). Zero mocked outputs, SHA-256 byte-exact parity checks.",
        "",
        "## 1. Polyglot Ingest & Zero-Cold-Start Persistence (`graph_ingest` vs `graph_load`)",
        "",
        "| Target | Lang | Nodes | Edges | Cold Ingest (ms) | Throughput (nodes/s) | `graph_save` (ms) | Store Size (KiB) | Cold `graph_load` (ms) | Reload Speedup | SHA-256 Parity |",
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |",
    ]
    for r in report["persistence_proof"]:
        lines.append(
            f"| `{r['target']}` | `{r['lang']}` | {r['nodes']:,} | {r['edges']:,} | {r['ingest_ms']:.2f} | {r['nodes_per_sec']:,} | {r['save_ms']:.2f} | {r['store_kib']:.1f} | **{r['cold_load_ms']:.2f}** | **{r['reload_speedup']:.2f}x** | PASS (`{r['report_sha256']}`) |"
        )

    hl = report["hot_latency_proof"]
    lines += [
        "",
        f"## 2. Persistent Sidecar Hot Query Latency (`{hl['repo']}`, {hl['nodes']:,} nodes / {hl['edges']:,} edges, {hl['rounds']} rounds)",
        "",
        "| MCP Operation | p50 (ms) | p95 (ms) | p99 (ms) | Payload (B) | Est. Tokens |",
        "| :--- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for op, m in hl["ops"].items():
        lines.append(
            f"| `{op}` | **{m['p50_ms']:.3f}** | {m['p95_ms']:.3f} | {m['p99_ms']:.3f} | {m['payload_bytes']:,} | {m['est_tokens']:,} |"
        )

    lines += [
        "",
        "## 3. Real Git Commit Ground-Truth A/B Proof (`rulite-mcp` vs Naive Module Scan + `grep`)",
        "",
        "| Repository | Commits Tested | Mean Co-Change Recall | Median Token Reduction | Median Latency Speedup |",
        "| :--- | ---: | ---: | ---: | ---: |",
    ]
    for ab in report["ab_pr_proof"]:
        lines.append(
            f"| `{ab['repo']}` | {ab['commits_evaluated']} | **{ab['mean_cochange_recall']*100:.1f}%** | **{ab['median_token_reduction_pct']:.2f}%** | **{ab['median_latency_speedup']:.2f}x** |"
        )

    lines += [
        "",
        "## 4. Top Real Performance & Complexity Hotspots (`graph_hotspots`)",
        "",
        "| Function | File:Line | Fan-In | Cyclomatic | Cognitive | Max Loop Depth | LOC | In SCC | Score |",
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | :--- | ---: |",
    ]
    for h in hl["top_hotspots"][:10]:
        lines.append(
            f"| `{h['name']}` | `{h['path']}:{int(h['line'])}` | {int(h['fan_in'])} | {int(h['cyclomatic'])} | {int(h['cognitive'])} | {int(h['max_loop_depth'])} | {int(h['loc'])} | `{h['in_scc']}` | **{int(h['score']):,}** |"
        )

    return "\n".join(lines) + "\n"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, help="Path to release rulite-mcp binary")
    parser.add_argument("--rul-sqlite", required=True, help="Path to AIKitLLC/rul-sqlite repo")
    parser.add_argument("--change-atlas", required=True, help="Path to AIKitLLC/change-atlas repo")
    parser.add_argument("--out-json", required=True, help="Output JSON report path")
    parser.add_argument("--out-md", required=True, help="Output Markdown report path")
    args = parser.parse_args()

    bin_path = Path(args.bin).resolve()
    rul_dir = Path(args.rul_sqlite).resolve()
    atlas_dir = Path(args.change_atlas).resolve()

    bin_ver = subprocess.check_output([str(bin_path), "--version"], text=True).strip()

    with tempfile.TemporaryDirectory(prefix="rulite_mcp_proof_") as td:
        tmp_root = Path(td)
        targets = [
            {"name": "rul-sqlite-crates", "path": rul_dir / "crates", "lang": "rust"},
            {"name": "change-atlas-rust", "path": atlas_dir / "src", "lang": "rust"},
            {"name": "change-atlas-cloud-js", "path": atlas_dir / "cloud", "lang": "ts"},
            {"name": "change-atlas-scripts-py", "path": atlas_dir / "scripts", "lang": "python"},
            {"name": "change-atlas-polyglot", "path": atlas_dir, "lang": "auto"},
        ]
        persistence = run_persistence_proof(bin_path, targets, tmp_root)

    hot_latency = run_hot_latency_proof(bin_path, rul_dir / "crates", "rust", rounds=30)
    ab_rul = run_ab_pr_proof(bin_path, rul_dir, "crates", "rust", ".rs", limit=15)
    ab_atlas = run_ab_pr_proof(bin_path, atlas_dir, "src", "rust", ".rs", limit=12)

    report = {
        "schema": 1,
        "generated_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "binary_version": bin_ver,
        "host": f"{platform.system()} {platform.machine()} ({platform.release()}), Python {platform.python_version()}",
        "persistence_proof": persistence,
        "hot_latency_proof": hot_latency,
        "ab_pr_proof": [ab_rul, ab_atlas],
    }

    Path(args.out_json).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out_json).write_text(json.dumps(report, indent=2) + "\n")
    Path(args.out_md).write_text(render_markdown(report))
    print(json.dumps({"ok": True, "out_json": args.out_json, "out_md": args.out_md}, indent=2))


if __name__ == "__main__":
    main()
