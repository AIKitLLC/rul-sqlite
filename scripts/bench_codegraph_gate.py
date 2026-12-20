#!/usr/bin/env python3
"""Aggressive multi-axis benchmark & regression gate for `rulite-mcp` / `rulite-codegraph` (#303).

Runs 4 isolated parallel `rulite-mcp` stdio worker suites simultaneously via
`ProcessPoolExecutor` so each axis has exact, uncontaminated process-level
`ru_maxrss` (Peak RSS) and `ru_utime + ru_stime` (CPU time):

  1. Ingest, Persistence & Disk Size Gate:
     - Cold `graph_ingest(lang="auto")` wall ms, CPU ms, Peak RSS MiB, nodes/sec
     - `graph_save` ms, on-disk `rulite-store` KiB & bytes/node
     - Cold fresh-process `graph_load` ms, reload speedup, SHA-256 `arcade_report` parity

  2. Speed, CPU & Wire/Token Efficiency Gate (BEFORE vs AFTER):
     - BEFORE (legacy 3-call chain): `graph_lookup` + `graph_expand` + `arcade_report(summary)`
     - AFTER  (SpannerCG-inspired 1-call): `graph_explore(depth=2, budget_bytes=8192)`
     - Measures p50/p95/p99 us, CPU user+sys ms, Peak RSS MiB, total wire bytes,
       estimated tokens (bytes/4), round-trip reduction %, and token reduction %

  3. Retrieval Quality (Recall@1, Recall@5, MRR) & Order-Invariance Determinism Gate:
     - 16 deterministic symbol + architectural natural-language queries over the target repo
     - Compares `graph_lookup` vs `vector_search` vs `graph_explore` on Recall@1, Recall@5, MRR
     - Runs queries in forward vs reversed order in two fresh processes and asserts
       100% SHA-256 byte-exact equality on every response (zero order-dependent drift)

  4. SCIP Hybrid Overlay Precision Gate (#301):
     - Polyglot fixture with ambiguous `UserRepo.save` vs `OrderRepo.save` + uncovered `.py`
     - Measures heuristic-only vs SCIP-overlaid `lang="auto"` precision, phantom-edge count,
       and uncovered polyglot retention

Exit 0 = ALL GATES PASS; Exit 1 = regression/invariant failure.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ProcessPoolExecutor
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


def _rss_mib_from_ru_maxrss(ru_maxrss: int) -> float:
    """Convert POSIX rusage.ru_maxrss to MiB (bytes on macOS, KiB on Linux)."""
    if sys.platform == "darwin":
        return round(ru_maxrss / (1024.0 * 1024.0), 3)
    return round(ru_maxrss / 1024.0, 3)


def _pct(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 3)


def _dir_size_bytes(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            total += (Path(root) / f).stat().st_size
    return total


def _sha256(s: str) -> str:
    return hashlib.sha256(s.encode("utf-8")).hexdigest()


class MeteredMcpClient:
    """Persistent stdio JSON-RPC client capturing exact child CPU time & Peak RSS via os.wait4."""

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
        self.cpu_user_ms = 0.0
        self.cpu_sys_ms = 0.0
        self.peak_rss_mib = 0.0
        self._rpc(
            "initialize",
            {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "rulite-multi-axis-gate", "version": "1.0.0"},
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
        elapsed_us = (time.perf_counter() - t0) * 1_000_000.0
        if not resp_line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"MCP server exited unexpectedly: {err}")
        parsed = json.loads(resp_line)
        if "error" in parsed:
            raise RuntimeError(f"JSON-RPC error: {parsed['error']}")
        result = parsed["result"]
        if result.get("isError"):
            raise RuntimeError(f"MCP tool error: {result}")
        return result, elapsed_us, len(resp_line.encode("utf-8"))

    def execute(self, op: str, arguments: dict) -> tuple[dict, float, int]:
        return self._rpc(
            "tools/call",
            {"name": "rulite.execute", "arguments": {"op": op, "arguments": arguments}},
        )

    def close(self) -> dict:
        if self.proc.stdin:
            try:
                self.proc.stdin.close()
            except Exception:
                pass
        pid = self.proc.pid
        try:
            _, _, rusage = os.wait4(pid, 0)
            self.cpu_user_ms = round(rusage.ru_utime * 1000.0, 3)
            self.cpu_sys_ms = round(rusage.ru_stime * 1000.0, 3)
            self.peak_rss_mib = _rss_mib_from_ru_maxrss(rusage.ru_maxrss)
            self.proc.returncode = 0
        except ChildProcessError:
            self.proc.wait(timeout=5)
        return {
            "cpu_user_ms": self.cpu_user_ms,
            "cpu_sys_ms": self.cpu_sys_ms,
            "cpu_total_ms": round(self.cpu_user_ms + self.cpu_sys_ms, 3),
            "peak_rss_mib": self.peak_rss_mib,
        }


# ---------------------------------------------------------------------------
# Worker 1: Ingest, Persistence & Size Gate
# ---------------------------------------------------------------------------

def worker_ingest_persistence(bin_str: str, repo_str: str) -> dict:
    bin_path = Path(bin_str)
    repo_path = Path(repo_str)
    tmp = Path(tempfile.mkdtemp(prefix="rulite-gate-store-"))
    try:
        store_dir = tmp / "store"
        c1 = MeteredMcpClient(bin_path)
        ing_res, ingest_us, _ = c1.execute("graph_ingest", {"path": str(repo_path), "lang": "auto"})
        sc1 = ing_res["structuredContent"]
        h1 = sc1["handle"]
        nodes = int(sc1["nodes"])
        edges = int(sc1["edges"])
        rep1, rep1_us, rep1_bytes = c1.execute("arcade_report", {"handle": h1, "mode": "full"})
        rep1_sha = _sha256(rep1["content"][0]["text"])
        _, save_us, _ = c1.execute("graph_save", {"handle": h1, "store_path": str(store_dir)})
        # Verify atomic multi-generation swap (#304): second save advances epoch cleanly.
        save2_res, save2_us, _ = c1.execute("graph_save", {"handle": h1, "store_path": str(store_dir)})
        save2_epoch = int(save2_res["structuredContent"]["store_epoch"])
        r1 = c1.close()

        # Measure ONLY active generation files referenced by MANIFEST + MANIFEST itself
        # Format: `col <tid> <ci> <kind> <file> <dict_or_dash> <rows> <checksum> <enc>`
        manifest_text = (store_dir / "MANIFEST").read_text(encoding="utf-8")
        active_files = {"MANIFEST"}
        for line in manifest_text.splitlines():
            parts = line.split()
            if len(parts) >= 6 and parts[0] == "col":
                active_files.add(parts[4])
                if parts[5] != "-":
                    active_files.add(parts[5])
            elif len(parts) >= 5 and parts[0] == "agg":
                active_files.add(parts[3])
        active_disk_bytes = sum(
            (store_dir / f).stat().st_size for f in active_files if (store_dir / f).is_file()
        )
        total_disk_bytes = _dir_size_bytes(store_dir)

        c2 = MeteredMcpClient(bin_path)
        load_res, load_us, _ = c2.execute("graph_load", {"store_path": str(store_dir)})
        sc2 = load_res["structuredContent"]
        h2 = sc2["handle"]
        rep2, rep2_us, _ = c2.execute("arcade_report", {"handle": h2, "mode": "full"})
        rep2_sha = _sha256(rep2["content"][0]["text"])
        r2 = c2.close()

        ingest_ms = round(ingest_us / 1000.0, 3)
        load_ms = round(load_us / 1000.0, 3)
        return {
            "nodes": nodes,
            "edges": edges,
            "ingest_ms": ingest_ms,
            "nodes_per_sec": int(nodes / max(ingest_us / 1_000_000.0, 1e-6)),
            "save_ms": round(save_us / 1000.0, 3),
            "atomic_replace_ms": round(save2_us / 1000.0, 3),
            "atomic_replace_epoch": save2_epoch,
            "cold_load_ms": load_ms,
            "reload_speedup_x": round(ingest_ms / max(load_ms, 1e-6), 2),
            "report_ms": round(rep1_us / 1000.0, 3),
            "report_after_load_ms": round(rep2_us / 1000.0, 3),
            "report_wire_bytes": rep1_bytes,
            "store_disk_kib": round(active_disk_bytes / 1024.0, 2),
            "store_total_with_history_kib": round(total_disk_bytes / 1024.0, 2),
            "store_bytes_per_node": round(active_disk_bytes / max(nodes, 1), 1),
            "parity_sha256_exact": (
                rep1_sha == rep2_sha
                and nodes == int(sc2["nodes"])
                and edges == int(sc2["edges"])
                and save2_epoch >= 2
            ),
            "ingest_worker_rusage": r1,
            "reload_worker_rusage": r2,
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


# ---------------------------------------------------------------------------
# Worker 2: Speed, CPU & Wire/Token Efficiency (Legacy 3-call vs graph_explore)
# ---------------------------------------------------------------------------

EXPLORE_WORKLOAD_QUERIES = [
    "ingest_scip_bytes",
    "overlay_scip",
    "explore_graph",
    "save_graph",
    "load_graph",
    "build_report_rul_fast",
    "expand_rul",
    "semantic_blast_radius_rul",
    "perf_hotspot_score",
    "analyze_architecture",
    "check_architecture",
    "context_for_task_json",
    "delta_json",
    "merge_graphs",
    "ingest_auto_dir",
]


def worker_speed_and_wire_efficiency(bin_str: str, repo_str: str, rounds: int = 3) -> dict:
    bin_path = Path(bin_str)
    repo_path = Path(repo_str)

    # BEFORE worker: legacy 3-call workflow (graph_lookup + graph_expand + arcade_report summary)
    c_before = MeteredMcpClient(bin_path)
    ing_b, _, _ = c_before.execute("graph_ingest", {"path": str(repo_path), "lang": "auto"})
    hb = ing_b["structuredContent"]["handle"]
    before_lat_us: list[float] = []
    before_total_bytes = 0
    before_calls = 0
    for _ in range(rounds):
        for q in EXPLORE_WORKLOAD_QUERIES:
            t_us = 0.0
            lk, us1, b1 = c_before.execute("graph_lookup", {"handle": hb, "name": q, "exact": False})
            t_us += us1
            before_total_bytes += b1
            before_calls += 1
            nodes = lk["structuredContent"].get("nodes", [])
            if nodes:
                seed = int(nodes[0]["id"])
                _, us2, b2 = c_before.execute("graph_expand", {"handle": hb, "seeds": [seed], "hops": 2})
                t_us += us2
                before_total_bytes += b2
                before_calls += 1
            _, us3, b3 = c_before.execute("arcade_report", {"handle": hb, "mode": "summary"})
            t_us += us3
            before_total_bytes += b3
            before_calls += 1
            before_lat_us.append(t_us)
    ru_before = c_before.close()

    # AFTER worker: single-call graph_explore(depth=2, budget_bytes=8192)
    c_after = MeteredMcpClient(bin_path)
    ing_a, _, _ = c_after.execute("graph_ingest", {"path": str(repo_path), "lang": "auto"})
    ha = ing_a["structuredContent"]["handle"]
    after_lat_us: list[float] = []
    after_total_bytes = 0
    after_calls = 0
    max_wire_bytes = 0
    budget_respected = True
    for _ in range(rounds):
        for q in EXPLORE_WORKLOAD_QUERIES:
            res, us1, b1 = c_after.execute(
                "graph_explore",
                {
                    "handle": ha,
                    "query": q,
                    "depth": 2,
                    "max_matches": 5,
                    "max_neighbors": 8,
                    "budget_bytes": 8192,
                },
            )
            after_lat_us.append(us1)
            after_total_bytes += b1
            after_calls += 1
            wb = int(res["structuredContent"]["wire_bytes"])
            max_wire_bytes = max(max_wire_bytes, wb)
            if wb > 8192:
                budget_respected = False
    ru_after = c_after.close()

    before_per_q_bytes = before_total_bytes / max(len(before_lat_us), 1)
    after_per_q_bytes = after_total_bytes / max(len(after_lat_us), 1)
    token_reduction_pct = round((1.0 - after_per_q_bytes / max(before_per_q_bytes, 1.0)) * 100.0, 2)
    before_p50 = _pct(before_lat_us, 50)
    after_p50 = _pct(after_lat_us, 50)
    speedup_x = round(before_p50 / max(after_p50, 1e-6), 2)

    return {
        "queries_per_round": len(EXPLORE_WORKLOAD_QUERIES),
        "rounds": rounds,
        "before_legacy_3call": {
            "total_calls": before_calls,
            "p50_us": before_p50,
            "p95_us": _pct(before_lat_us, 95),
            "p99_us": _pct(before_lat_us, 99),
            "avg_wire_bytes_per_query": round(before_per_q_bytes, 1),
            "est_tokens_per_query": round(before_per_q_bytes / 4.0, 1),
            "rusage": ru_before,
        },
        "after_graph_explore_1call": {
            "total_calls": after_calls,
            "p50_us": after_p50,
            "p95_us": _pct(after_lat_us, 95),
            "p99_us": _pct(after_lat_us, 99),
            "avg_wire_bytes_per_query": round(after_per_q_bytes, 1),
            "est_tokens_per_query": round(after_per_q_bytes / 4.0, 1),
            "max_explore_payload_bytes": max_wire_bytes,
            "budget_strictly_respected": budget_respected,
            "rusage": ru_after,
        },
        "round_trip_reduction_pct": round((1.0 - after_calls / max(before_calls, 1)) * 100.0, 2),
        "wire_token_reduction_pct": token_reduction_pct,
        "latency_speedup_x": speedup_x,
    }


# ---------------------------------------------------------------------------
# Worker 3: Quality (Recall@1, Recall@5, MRR) + Order-Invariance Determinism
# ---------------------------------------------------------------------------

# Ground-truth (query, expected_path_substring) over AIKitLLC/rul-sqlite
QUALITY_CORPUS = [
    # Exact / partial symbol queries
    ("ingest_scip_bytes", "ingest_scip.rs"),
    ("overlay_scip", "ingest_auto.rs"),
    ("explore_graph", "explore.rs"),
    ("save_graph", "store_bridge.rs"),
    ("build_report_rul_fast", "rul_host.rs"),
    ("perf_hotspot_score", "arcade.rs"),
    ("analyze_architecture", "metrics.rs"),
    ("check_architecture", "conformance.rs"),
    # Natural-language / architectural multi-word queries
    ("protobuf scip wire", "ingest_scip.rs"),
    ("tarjan scc membership", "explore.rs"),
    ("save load graph store bridge", "store_bridge.rs"),
    ("architectural smell recovery", "smells.rs"),
    ("polyglot auto detect languages", "ingest_auto.rs"),
    ("typescript ts dir ingest", "ingest_ts.rs"),
    ("cyclomatic cognitive loop complexity", "complexity.rs"),
    ("bm25 frozen index search", "bm25.rs"),
]


def _score_ranks(ranks: list[int | None]) -> dict:
    n = len(ranks)
    r1 = sum(1 for r in ranks if r == 1) / max(n, 1)
    r5 = sum(1 for r in ranks if r is not None and r <= 5) / max(n, 1)
    mrr = sum((1.0 / r) for r in ranks if r is not None) / max(n, 1)
    return {
        "queries": n,
        "recall_at_1": round(r1, 4),
        "recall_at_5": round(r5, 4),
        "mrr": round(mrr, 4),
    }


def worker_quality_and_determinism(bin_str: str, repo_str: str) -> dict:
    bin_path = Path(bin_str)
    repo_path = Path(repo_str)

    # Process A: forward order
    c1 = MeteredMcpClient(bin_path)
    ing1, _, _ = c1.execute("graph_ingest", {"path": str(repo_path), "lang": "auto"})
    h1 = ing1["structuredContent"]["handle"]

    lookup_ranks: list[int | None] = []
    vec_ranks: list[int | None] = []
    explore_ranks: list[int | None] = []
    fwd_hashes: dict[str, str] = {}

    for query, want_path in QUALITY_CORPUS:
        # 1. Baseline graph_lookup
        lk, _, _ = c1.execute("graph_lookup", {"handle": h1, "name": query, "exact": False})
        lk_nodes = lk["structuredContent"].get("nodes", [])
        lk_rank = next((i + 1 for i, n in enumerate(lk_nodes[:5]) if want_path in n.get("path", "")), None)
        lookup_ranks.append(lk_rank)

        # 2. Baseline vector_search
        vs, _, _ = c1.execute("vector_search", {"handle": h1, "query_text": query, "k": 5})
        vs_nodes = vs["structuredContent"].get("neighbors", [])
        vs_rank = next((i + 1 for i, n in enumerate(vs_nodes[:5]) if want_path in n.get("path", "")), None)
        vec_ranks.append(vs_rank)

        # 3. Unified graph_explore
        ex, _, _ = c1.execute(
            "graph_explore",
            {"handle": h1, "query": query, "depth": 1, "max_matches": 5, "budget_bytes": 8192},
        )
        ex_text = ex["content"][0]["text"]
        fwd_hashes[query] = _sha256(ex_text)
        ex_matches = json.loads(ex_text).get("matches", [])
        ex_rank = next((i + 1 for i, m in enumerate(ex_matches[:5]) if want_path in m.get("path", "")), None)
        explore_ranks.append(ex_rank)

    ru1 = c1.close()

    # Process B: reversed query order to verify strict order-invariance determinism
    c2 = MeteredMcpClient(bin_path)
    ing2, _, _ = c2.execute("graph_ingest", {"path": str(repo_path), "lang": "auto"})
    h2 = ing2["structuredContent"]["handle"]
    rev_hashes: dict[str, str] = {}
    for query, _ in reversed(QUALITY_CORPUS):
        ex, _, _ = c2.execute(
            "graph_explore",
            {"handle": h2, "query": query, "depth": 1, "max_matches": 5, "budget_bytes": 8192},
        )
        rev_hashes[query] = _sha256(ex["content"][0]["text"])
    ru2 = c2.close()

    mismatches = [q for q in fwd_hashes if fwd_hashes[q] != rev_hashes.get(q)]
    return {
        "baseline_graph_lookup": _score_ranks(lookup_ranks),
        "baseline_vector_search": _score_ranks(vec_ranks),
        "after_graph_explore": _score_ranks(explore_ranks),
        "order_invariance_exact": len(mismatches) == 0,
        "order_mismatches": mismatches,
        "rusage_forward": ru1,
        "rusage_reversed": ru2,
    }


# ---------------------------------------------------------------------------
# Worker 4: SCIP Hybrid Overlay Precision Gate (#301)
# ---------------------------------------------------------------------------

def _push_varint(buf: bytearray, v: int) -> None:
    while True:
        b = v & 0x7F
        v >>= 7
        if v:
            b |= 0x80
        buf.append(b)
        if not v:
            break


def _encode_ld(field: int, payload: bytes, out: bytearray) -> None:
    _push_varint(out, (field << 3) | 2)
    _push_varint(out, len(payload))
    out.extend(payload)


def _encode_occ(symbol: str, roles: int, line: int) -> bytes:
    occ = bytearray()
    rng = bytearray()
    for x in (line, 0, 10):
        _push_varint(rng, x)
    _encode_ld(1, bytes(rng), occ)
    _encode_ld(2, symbol.encode("utf-8"), occ)
    if roles:
        _push_varint(occ, (3 << 3) | 0)
        _push_varint(occ, roles)
    return bytes(occ)


def _encode_doc(path: str, occs: list[bytes]) -> bytes:
    doc = bytearray()
    _encode_ld(1, path.encode("utf-8"), doc)
    for o in occs:
        _encode_ld(2, o, doc)
    return bytes(doc)


def worker_scip_precision_gate(bin_str: str) -> dict:
    bin_path = Path(bin_str)
    tmp = Path(tempfile.mkdtemp(prefix="rulite-gate-scip-"))
    try:
        src = tmp / "src"
        src.mkdir(parents=True)
        (src / "user_repo.rs").write_text("pub fn save(x: u64) -> u64 { if x > 0 { x } else { 0 } }\n")
        (src / "order_repo.rs").write_text("pub fn save(x: u64) -> u64 { x + 1 }\n")
        (src / "app.rs").write_text(
            "use crate::user_repo::save;\npub fn run_user(x: u64) -> u64 { save(x) }\n"
        )
        (src / "worker.py").write_text("def py_helper(x):\n    return x * 2\n")

        # 1. Heuristic-only (no index.scip)
        c1 = MeteredMcpClient(bin_path)
        ing_h, _, _ = c1.execute("graph_ingest", {"path": str(tmp), "lang": "auto"})
        hh = ing_h["structuredContent"]["handle"]
        ex_h, _, _ = c1.execute("graph_explore", {"handle": hh, "query": "run_user", "depth": 1})
        h_match = json.loads(ex_h["content"][0]["text"])["matches"][0]
        h_callees = [(e["path"], e["name"]) for e in h_match["callees"] if e["name"] == "save"]
        c1.close()

        # 2. Drop compiler-verified index.scip (covers only Rust files)
        sym_u = "rust-analyzer cargo app 0.1.0 src/`user_repo.rs`/save()."
        sym_o = "rust-analyzer cargo app 0.1.0 src/`order_repo.rs`/save()."
        sym_r = "rust-analyzer cargo app 0.1.0 src/`app.rs`/run_user()."
        scip_bytes = bytearray()
        _encode_ld(2, _encode_doc("src/user_repo.rs", [_encode_occ(sym_u, 1, 0)]), scip_bytes)
        _encode_ld(2, _encode_doc("src/order_repo.rs", [_encode_occ(sym_o, 1, 0)]), scip_bytes)
        _encode_ld(
            2,
            _encode_doc("src/app.rs", [_encode_occ(sym_r, 1, 1), _encode_occ(sym_u, 0, 1)]),
            scip_bytes,
        )
        (tmp / "index.scip").write_bytes(bytes(scip_bytes))

        c2 = MeteredMcpClient(bin_path)
        ing_s, _, _ = c2.execute("graph_ingest", {"path": str(tmp), "lang": "auto"})
        hs = ing_s["structuredContent"]["handle"]
        ex_s, _, _ = c2.execute("graph_explore", {"handle": hs, "query": "run_user", "depth": 1})
        s_match = json.loads(ex_s["content"][0]["text"])["matches"][0]
        s_callees = [(e["path"], e["name"]) for e in s_match["callees"] if e["name"] == "save"]
        py_ex, _, _ = c2.execute("graph_explore", {"handle": hs, "query": "py_helper", "depth": 1})
        py_retained = any(
            m["name"] == "py_helper" for m in json.loads(py_ex["content"][0]["text"])["matches"]
        )
        ru_s = c2.close()

        def prec(callees: list[tuple[str, str]]) -> float:
            if not callees:
                return 0.0
            tp = sum(1 for p, n in callees if p == "src/user_repo.rs" and n == "save")
            return round(tp / len(callees), 4)

        return {
            "heuristic_only_save_targets": h_callees,
            "heuristic_precision": prec(h_callees),
            "scip_overlay_save_targets": s_callees,
            "scip_overlay_precision": prec(s_callees),
            "scip_phantom_edges": sum(1 for p, _ in s_callees if p != "src/user_repo.rs"),
            "uncovered_polyglot_retained": py_retained,
            "rusage": ru_s,
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


# ---------------------------------------------------------------------------
# Worker 5: Cross-Repo Federation Gate (#305)
# ---------------------------------------------------------------------------

def worker_federation_gate(bin_str: str) -> dict:
    bin_path = Path(bin_str)
    tmp = Path(tempfile.mkdtemp(prefix="rulite-gate-fed-"))
    try:
        r_auth = tmp / "repos" / "core-auth" / "src"
        r_api = tmp / "repos" / "api-gateway" / "src"
        r_auth.mkdir(parents=True)
        r_api.mkdir(parents=True)
        (r_auth / "token.rs").write_text(
            "pub fn verify_session_token(x: u64) -> u64 {\n    if x > 0 { x ^ 0x55 } else { 0 }\n}\n"
        )
        (r_api / "login.rs").write_text(
            "pub fn verify_session_token(x: u64) -> u64 { x }\n"
            "pub fn handle_login(v: u64) -> u64 { verify_session_token(v) }\n"
        )

        # Persist each repo into a compressed store v3 first
        c_build = MeteredMcpClient(bin_path)
        s_auth = tmp / "stores" / "core-auth"
        s_api = tmp / "stores" / "api-gateway"
        h_a = c_build.execute("graph_ingest", {"path": str(tmp / "repos" / "core-auth"), "lang": "rust"})[0]["structuredContent"]["handle"]
        c_build.execute("graph_save", {"handle": h_a, "store_path": str(s_auth)})
        h_b = c_build.execute("graph_ingest", {"path": str(tmp / "repos" / "api-gateway"), "lang": "rust"})[0]["structuredContent"]["handle"]
        c_build.execute("graph_save", {"handle": h_b, "store_path": str(s_api)})
        c_build.close()

        auth_sha = hashlib.sha256((s_auth / "MANIFEST").read_bytes()).hexdigest()
        manifest_path = tmp / "rulite-codegraph.json"
        manifest_path.write_text(
            json.dumps(
                {
                    "version": 1,
                    "workspace": "aikit-federated",
                    "repos": [
                        {
                            "name": "core-auth",
                            "store_path": "stores/core-auth",
                            "commit": "aaa1111",
                            "manifest_sha256": auth_sha,
                        },
                        {
                            "name": "api-gateway",
                            "store_path": "stores/api-gateway",
                            "commit": "bbb2222",
                        },
                    ],
                },
                indent=2,
            ),
            encoding="utf-8",
        )

        c_fed = MeteredMcpClient(bin_path)
        fed_res, fed_us, _ = c_fed.execute("graph_federate", {"manifest_path": str(manifest_path)})
        sc = fed_res["structuredContent"]
        hf = sc["handle"]
        ex_res, ex_us, _ = c_fed.execute(
            "graph_explore", {"handle": hf, "query": "verify_session_token", "depth": 2}
        )
        ex_matches = json.loads(ex_res["content"][0]["text"])["matches"]
        ru = c_fed.close()

        paths_seen = {m["path"] for m in ex_matches}
        both_repos_navigable = any(p.startswith("core-auth/") for p in paths_seen) and any(
            p.startswith("api-gateway/") for p in paths_seen
        )
        sha_verified = any(
            r["name"] == "core-auth" and r["sha256_verified"] for r in sc.get("repos", [])
        )
        return {
            "federate_ms": round(fed_us / 1000.0, 3),
            "explore_cross_repo_us": round(ex_us, 3),
            "repo_count": int(sc["repo_count"]),
            "nodes": int(sc["nodes"]),
            "cross_repo_edges": int(sc["cross_repo_edges"]),
            "sha256_verified": sha_verified,
            "both_repos_navigable": both_repos_navigable,
            "rusage": ru,
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def evaluate_gates(
    report: dict,
    max_reload_rss_mib: float,
    max_ingest_rss_mib: float,
    min_recall5: float,
) -> list[str]:
    failures: list[str] = []
    ip = report["ingest_and_persistence"]
    sw = report["speed_and_wire_efficiency"]
    qd = report["quality_and_determinism"]
    sc = report["scip_hybrid_precision"]
    fd = report["cross_repo_federation"]

    if not ip["parity_sha256_exact"]:
        failures.append("persistence SHA-256 parity or atomic replace failed")
    if ip["store_bytes_per_node"] > 300.0:
        failures.append(
            f"store_bytes_per_node {ip['store_bytes_per_node']} > compressed v3 gate 300.0 B/node"
        )

    if ip["reload_worker_rusage"]["peak_rss_mib"] > max_reload_rss_mib:
        failures.append(
            f"reload_worker peak RSS {ip['reload_worker_rusage']['peak_rss_mib']} MiB > gate {max_reload_rss_mib} MiB"
        )
    for label, rss in [
        ("ingest_worker", ip["ingest_worker_rusage"]["peak_rss_mib"]),
        ("explore_worker", sw["after_graph_explore_1call"]["rusage"]["peak_rss_mib"]),
        ("quality_worker", qd["rusage_forward"]["peak_rss_mib"]),
    ]:
        if rss > max_ingest_rss_mib:
            failures.append(f"{label} peak RSS {rss} MiB > gate {max_ingest_rss_mib} MiB")

    if not sw["after_graph_explore_1call"]["budget_strictly_respected"]:
        failures.append("graph_explore exceeded requested budget_bytes")
    if sw["wire_token_reduction_pct"] <= 0.0:
        failures.append(f"graph_explore did not reduce wire tokens ({sw['wire_token_reduction_pct']}%)")

    if not qd["order_invariance_exact"]:
        failures.append(f"order-invariance determinism failed on {qd['order_mismatches']}")
    if qd["after_graph_explore"]["recall_at_5"] < min_recall5:
        failures.append(
            f"graph_explore recall@5 {qd['after_graph_explore']['recall_at_5']} < gate {min_recall5}"
        )
    if qd["after_graph_explore"]["mrr"] < qd["baseline_graph_lookup"]["mrr"]:
        failures.append("graph_explore MRR regressed below baseline graph_lookup")

    if sc["scip_overlay_precision"] < 1.0 or sc["scip_phantom_edges"] != 0:
        failures.append(f"SCIP hybrid overlay precision gate failed: {sc}")
    if not sc["uncovered_polyglot_retained"]:
        failures.append("SCIP hybrid overlay dropped uncovered polyglot file")

    if fd["cross_repo_edges"] < 1 or not fd["sha256_verified"] or not fd["both_repos_navigable"]:
        failures.append(f"cross-repo federation gate failed: {fd}")
    if fd["rusage"]["peak_rss_mib"] > max_reload_rss_mib:
        failures.append(
            f"federation_worker peak RSS {fd['rusage']['peak_rss_mib']} MiB > gate {max_reload_rss_mib} MiB"
        )

    return failures


def format_markdown(report: dict, failures: list[str]) -> str:
    ip = report["ingest_and_persistence"]
    sw = report["speed_and_wire_efficiency"]
    qd = report["quality_and_determinism"]
    sc = report["scip_hybrid_precision"]
    fd = report["cross_repo_federation"]
    verdict = "PASS" if not failures else f"FAIL ({len(failures)} failures)"
    lines = [
        f"# rulite-codegraph Multi-Axis Benchmark & Gate ({verdict})",
        "",
        f"- **Timestamp (UTC):** `{report['timestamp_utc']}`",
        f"- **Host:** `{report['machine']}`",
        f"- **Target Repo:** `{report['repo']}` (`{ip['nodes']}` nodes, `{ip['edges']}` edges)",
        f"- **Parallel Wall Time:** `{report['parallel_wall_ms']} ms` (5 isolated workers)",
        "",
        "## 1. Speed, CPU Time, Peak RSS & Compact Store v3 (#304)",
        "| Metric | Value |",
        "|---|---:|",
        f"| Cold `graph_ingest(auto)` | {ip['ingest_ms']} ms ({ip['nodes_per_sec']:,} nodes/s) |",
        f"| `graph_save` (compressed v3) -> active disk | {ip['save_ms']} ms (**{ip['store_disk_kib']} KiB**, **{ip['store_bytes_per_node']} B/node**) |",
        f"| Atomic replace `graph_save` (gen 2) | {ip['atomic_replace_ms']} ms (epoch=`{ip['atomic_replace_epoch']}`) |",
        f"| Cold `graph_load` (fresh proc) | {ip['cold_load_ms']} ms (**{ip['reload_speedup_x']}x** faster than ingest) |",
        f"| Ingest worker CPU (user+sys) / Peak RSS | {ip['ingest_worker_rusage']['cpu_total_ms']} ms / **{ip['ingest_worker_rusage']['peak_rss_mib']} MiB** |",
        f"| Reload worker CPU (user+sys) / Peak RSS | {ip['reload_worker_rusage']['cpu_total_ms']} ms / **{ip['reload_worker_rusage']['peak_rss_mib']} MiB** |",
        f"| Reload `arcade_report` SHA-256 parity | `{ip['parity_sha256_exact']}` |",
        "",
        "## 2. Agent Workflow BEFORE (3-call chain) vs AFTER (1-call `graph_explore`)",
        "| Axis | BEFORE (`lookup`+`expand`+`report`) | AFTER (`graph_explore`) | Delta |",
        "|---|---:|---:|---:|",
        f"| Round-trips / query | 3 | 1 | **-{sw['round_trip_reduction_pct']}%** |",
        f"| Latency p50 / p95 | {sw['before_legacy_3call']['p50_us']} / {sw['before_legacy_3call']['p95_us']} us | {sw['after_graph_explore_1call']['p50_us']} / {sw['after_graph_explore_1call']['p95_us']} us | **{sw['latency_speedup_x']}x faster** |",
        f"| Wire bytes / query | {sw['before_legacy_3call']['avg_wire_bytes_per_query']} B | {sw['after_graph_explore_1call']['avg_wire_bytes_per_query']} B | **-{sw['wire_token_reduction_pct']}%** |",
        f"| Est. tokens / query | {sw['before_legacy_3call']['est_tokens_per_query']} | {sw['after_graph_explore_1call']['est_tokens_per_query']} | **-{sw['wire_token_reduction_pct']}%** |",
        f"| Worker CPU (user+sys) | {sw['before_legacy_3call']['rusage']['cpu_total_ms']} ms | {sw['after_graph_explore_1call']['rusage']['cpu_total_ms']} ms | — |",
        f"| Worker Peak RSS | {sw['before_legacy_3call']['rusage']['peak_rss_mib']} MiB | **{sw['after_graph_explore_1call']['rusage']['peak_rss_mib']} MiB** | — |",
        "",
        "## 3. Retrieval Quality (16-Query Corpus) & Determinism",
        "| Method | Recall@1 | Recall@5 | MRR |",
        "|---|---:|---:|---:|",
        f"| Baseline `graph_lookup` | {qd['baseline_graph_lookup']['recall_at_1']:.4f} | {qd['baseline_graph_lookup']['recall_at_5']:.4f} | {qd['baseline_graph_lookup']['mrr']:.4f} |",
        f"| Baseline `vector_search` | {qd['baseline_vector_search']['recall_at_1']:.4f} | {qd['baseline_vector_search']['recall_at_5']:.4f} | {qd['baseline_vector_search']['mrr']:.4f} |",
        f"| **AFTER `graph_explore`** | **{qd['after_graph_explore']['recall_at_1']:.4f}** | **{qd['after_graph_explore']['recall_at_5']:.4f}** | **{qd['after_graph_explore']['mrr']:.4f}** |",
        "",
        f"- **Order-invariance SHA-256 (forward vs reversed):** `{qd['order_invariance_exact']}`",
        f"- **SCIP hybrid overlay precision (#301):** `{sc['heuristic_precision']:.4f}` (heuristic) -> **`{sc['scip_overlay_precision']:.4f}`** (SCIP overlay, phantom edges=`{sc['scip_phantom_edges']}`, polyglot retained=`{sc['uncovered_polyglot_retained']}`)",
        f"- **Cross-repo federation (#305):** `{fd['repo_count']}` repos loaded in `{fd['federate_ms']} ms`, `graph_explore` across repos in `{fd['explore_cross_repo_us']} us`, cross-repo edges=`{fd['cross_repo_edges']}`, SHA-256 pin verified=`{fd['sha256_verified']}`, Peak RSS=`{fd['rusage']['peak_rss_mib']} MiB`",
    ]
    if failures:
        lines.append("\n## Gate Failures")
        for f in failures:
            lines.append(f"- FAIL: {f}")
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description="Multi-axis parallel benchmark & regression gate for rulite-codegraph")
    ap.add_argument("--bin", type=Path, default=Path("target/release/rulite-mcp"), help="Path to release rulite-mcp binary")
    ap.add_argument("--repo", type=Path, default=Path("."), help="Target repository to benchmark")
    ap.add_argument("--rounds", type=int, default=3, help="Query workload rounds")
    ap.add_argument("--max-reload-rss-mib", type=float, default=20.0, help="Hard cold-reload Peak RSS gate in MiB")
    ap.add_argument("--max-ingest-rss-mib", type=float, default=42.0, help="Hard full-ingest Peak RSS gate in MiB")
    ap.add_argument("--min-recall5", type=float, default=0.90, help="Hard graph_explore Recall@5 floor")
    ap.add_argument("--json-out", type=Path, help="Optional path to write JSON report")
    ap.add_argument("--md-out", type=Path, help="Optional path to write Markdown report")
    args = ap.parse_args()

    bin_path = args.bin.resolve()
    repo_path = args.repo.resolve()
    if not bin_path.is_file():
        print(f"error: binary not found: {bin_path} (build with `cargo build --release -p rulite-mcp`)", file=sys.stderr)
        return 2

    t0 = time.perf_counter()
    with ProcessPoolExecutor(max_workers=5) as ex:
        f_ip = ex.submit(worker_ingest_persistence, str(bin_path), str(repo_path))
        f_sw = ex.submit(worker_speed_and_wire_efficiency, str(bin_path), str(repo_path), args.rounds)
        f_qd = ex.submit(worker_quality_and_determinism, str(bin_path), str(repo_path))
        f_sc = ex.submit(worker_scip_precision_gate, str(bin_path))
        f_fd = ex.submit(worker_federation_gate, str(bin_path))

        report = {
            "timestamp_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "machine": f"{platform.system()} {platform.machine()} (Python {platform.python_version()})",
            "repo": str(repo_path),
            "parallel_wall_ms": round((time.perf_counter() - t0) * 1000.0, 2),
            "ingest_and_persistence": f_ip.result(),
            "speed_and_wire_efficiency": f_sw.result(),
            "quality_and_determinism": f_qd.result(),
            "scip_hybrid_precision": f_sc.result(),
            "cross_repo_federation": f_fd.result(),
        }
    report["parallel_wall_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

    failures = evaluate_gates(
        report, args.max_reload_rss_mib, args.max_ingest_rss_mib, args.min_recall5
    )
    report["gate_pass"] = len(failures) == 0
    report["gate_failures"] = failures

    md = format_markdown(report, failures)
    print(md)

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")

    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
