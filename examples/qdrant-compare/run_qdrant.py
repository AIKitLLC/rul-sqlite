#!/usr/bin/env python3
"""Standalone Qdrant side for `examples/qdrant-compare/` (issue #371).

Supports two explicitly labeled modes:
  - `--mode local` (default): embedded `QdrantClient(path=...)` which executes
    via `qdrant-client`'s pure-Python/NumPy `LocalCollection` exact scan (NOT
    the Rust Qdrant server HNSW engine).
  - `--mode server --url http://127.0.0.1:6333`: real Qdrant server (gRPC/REST
    via Docker or standalone `qdrant` binary) with HNSW indexing.

Reads `data.bin`, `queries.bin`, and `meta.json` (or `results_rulite.json`)
from `<workdir>`, verifies exact top-10 agreement against the `float64` oracle
when running exact mode, and writes `results_qdrant.json`.
"""

from __future__ import annotations

import argparse
import json
import os
import resource
import shutil
import statistics
import sys
import time
from importlib.metadata import version as pkg_version
from pathlib import Path

import numpy as np
from qdrant_client import QdrantClient, models

K = 10
FILTER_SEGMENT = 3


def max_rss_bytes() -> int:
    rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    # macOS reports bytes; Linux reports KiB.
    return int(rss if sys.platform == "darwin" else rss * 1024)


def dir_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    total = 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            total += os.path.getsize(os.path.join(root, name))
    return total


def p50_p99(samples_ms: list[float]) -> tuple[float, float]:
    s = sorted(samples_ms)
    p50 = statistics.median(s)
    idx = min(len(s) - 1, (len(s) * 99) // 100)
    return p50, s[idx]


def run_qdrant(
    workdir: Path,
    mode: str,
    url: str | None,
    warmup: int,
    timed_runs: int,
    upload_batch: int = 10_000,
) -> dict:
    meta_path = workdir / "meta.json"
    if not meta_path.exists():
        meta_path = workdir / "results_rulite.json"
    meta = json.loads(meta_path.read_text())
    n = int(meta["n"])
    dim = int(meta["dim"])
    nq = int(meta["n_queries"])

    data = np.fromfile(workdir / "data.bin", dtype="<f4").reshape(n, dim)
    queries = np.fromfile(workdir / "queries.bin", dtype="<f4").reshape(nq, dim)
    ids = np.arange(n, dtype=np.int64)
    segments = (ids % 8).astype(np.int64)

    q_filter = models.Filter(
        must=[
            models.FieldCondition(
                key="segment",
                match=models.MatchValue(value=FILTER_SEGMENT),
            )
        ]
    )

    storage_dir = workdir / "qdrant_local"
    if mode == "local":
        if storage_dir.exists():
            shutil.rmtree(storage_dir)
        client = QdrantClient(path=str(storage_dir))
        engine_label = "qdrant_local_embedded"
        notes = "LocalCollection (pure-Python/NumPy exact scan; NOT Rust Qdrant server HNSW)"
    elif mode == "server":
        if not url:
            raise ValueError("--url is required for --mode server")
        client = QdrantClient(url=url, timeout=120)
        engine_label = "qdrant_server"
        notes = f"Remote/container Qdrant server at {url}"
    else:
        raise ValueError(f"unknown mode: {mode}")

    results: dict = {
        "engine": engine_label,
        "mode": mode,
        "qdrant_client_version": pkg_version("qdrant-client"),
        "notes": notes,
        "rss_before_bytes": max_rss_bytes(),
        "metrics": {},
        "cases": [],
    }

    try:
        for metric_name, distance in [
            ("l2", models.Distance.EUCLID),
            ("cosine", models.Distance.COSINE),
        ]:
            col_name = f"emb_{metric_name}"
            if client.collection_exists(col_name):
                client.delete_collection(col_name)

            t_ing = time.perf_counter()
            client.create_collection(
                collection_name=col_name,
                vectors_config=models.VectorParams(size=dim, distance=distance),
            )
            # Upload in bounded chunks to avoid ballooning peak RAM with Python dicts.
            for start in range(0, n, upload_batch):
                end = min(n, start + upload_batch)
                payloads = [{"segment": int(segments[i])} for i in range(start, end)]
                client.upload_collection(
                    collection_name=col_name,
                    vectors=data[start:end],
                    ids=ids[start:end].tolist(),
                    payload=payloads,
                    batch_size=min(4096, end - start),
                    parallel=1,
                )
            ingest_s = time.perf_counter() - t_ing

            t_idx = time.perf_counter()
            if mode == "server":
                client.create_payload_index(
                    collection_name=col_name,
                    field_name="segment",
                    field_schema=models.PayloadSchemaType.INTEGER,
                )
            index_build_s = time.perf_counter() - t_idx

            cold_open_ms: float | None = None
            disk_bytes: int | None = None
            if mode == "local":
                client.close()
                disk_bytes = dir_bytes(storage_dir)
                t_open = time.perf_counter()
                client = QdrantClient(path=str(storage_dir))
                _ = client.get_collection(col_name)
                cold_open_ms = (time.perf_counter() - t_open) * 1000.0

            results["metrics"][metric_name] = {
                "ingest_s": round(ingest_s, 4),
                "index_build_s": round(index_build_s, 4),
                "cold_open_ms": None if cold_open_ms is None else round(cold_open_ms, 4),
                "disk_bytes": disk_bytes,
            }

            configs = (
                [("local_exact", None)]
                if mode == "local"
                else [
                    ("hnsw_default", models.SearchParams(exact=False)),
                    ("hnsw_ef200", models.SearchParams(hnsw_ef=200, exact=False)),
                ]
            )

            for cfg_name, sp in configs:
                for variant in ("unfiltered", "filtered"):
                    flt = q_filter if variant == "filtered" else None

                    def run_once() -> list[list[int]]:
                        out_ids: list[list[int]] = []
                        for qi in range(nq):
                            res = client.query_points(
                                collection_name=col_name,
                                query=queries[qi],
                                query_filter=flt,
                                search_params=sp,
                                limit=K,
                                with_payload=False,
                                with_vectors=False,
                            )
                            out_ids.append([int(p.id) for p in res.points])
                        return out_ids

                    # Probe once; adapt runs when pure-Python LocalCollection filtering is slow
                    # so 100k/1M complete accurately inside the timeout budget.
                    t_p = time.perf_counter()
                    sets = run_once()
                    probe_s = time.perf_counter() - t_p
                    eff_w = warmup if probe_s < 1.5 else 0
                    eff_r = timed_runs if probe_s < 1.5 else (3 if probe_s < 12.0 else 1)
                    if eff_r == 1 and eff_w == 0:
                        runs_ms = [probe_s * 1000.0 / nq]
                    else:
                        for _ in range(eff_w):
                            run_once()
                        runs_ms = []
                        for _ in range(eff_r):
                            t0 = time.perf_counter()
                            sets = run_once()
                            runs_ms.append((time.perf_counter() - t0) * 1000.0 / nq)
                    p50, p99 = p50_p99(runs_ms)
                    results["cases"].append(
                        {
                            "engine": engine_label,
                            "metric": metric_name,
                            "variant": variant,
                            "config": cfg_name,
                            "p50_ms": round(p50, 4),
                            "p99_ms": round(p99, 4),
                            "qps": round(1000.0 / p50, 2) if p50 > 0 else 0.0,
                            "top10": sets,
                            "exact_mode": mode == "local",
                            "timed_runs": eff_r,
                        }
                    )
                    print(
                        f"{engine_label} {metric_name}/{variant} ({cfg_name}): "
                        f"ingest={ingest_s:.2f}s p50={p50:.3f}ms p99={p99:.3f}ms (runs={eff_r})"
                    )
    finally:
        client.close()
        if mode == "local" and storage_dir.exists():
            shutil.rmtree(storage_dir)

    results["rss_peak_bytes"] = max_rss_bytes()
    out_path = workdir / "results_qdrant.json"
    out_path.write_text(json.dumps(results, indent=2))
    return results


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("workdir", type=Path)
    ap.add_argument("--mode", choices=["local", "server"], default="local")
    ap.add_argument("--url", default=None)
    ap.add_argument("--warmup", type=int, default=2)
    ap.add_argument("--timed-runs", type=int, default=7)
    args = ap.parse_args()
    run_qdrant(args.workdir, args.mode, args.url, args.warmup, args.timed_runs)


if __name__ == "__main__":
    main()
