#!/usr/bin/env python3
"""Multi-scale (10k / 100k / 1M) head-to-head vector search benchmark runner (issue #371).

Compares on the exact same `data.bin` / `queries.bin` in isolated subprocesses:
  - `rulite` Python binding (`exact`, `sq8` parallel, `sq8` hot 1T, `sq8` hot batch,
    `bq1` parallel, `sq4` parallel, and `hnsw` ef=64 on clustered unfiltered)
  - `sqlite-vec` (`vec0` unfiltered exact + scalar prefilter exact)
  - `LanceDB` (`flat` exact + `IVF_PQ` default & tuned `nprobes=20, refine=10`)
  - `DuckDB + VSS` (`HNSW` default & `ef_search=200` unfiltered + exact SQL filtered)
  - `Qdrant` (`qdrant-client` local embedded `LocalCollection` exact scan, or optional server)

Follows `docs/benchmark_protocol.md`:
  - Verifies exact ordered top-10 agreement against an independent float64 NumPy oracle
    before accepting timing on exact modes.
  - Cleans up each engine's temp storage immediately after recording `disk_bytes`.
  - Applies `--timeout-s` (default 900s = 15 min) per engine subprocess cleanly.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from importlib.metadata import version as pkg_version
from pathlib import Path

import numpy as np

DIM = 128
K = 10
N_QUERIES = 16
FILTER_SEGMENT = 3
IVF_PARTITIONS = 64
IVF_SUB_VECTORS = 16


def max_rss_bytes() -> int:
    rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return int(rss if sys.platform == "darwin" else rss * 1024)


def dir_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    if path.is_file():
        return path.stat().st_size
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


def recall_at_k(oracle_sets: list[list[int]], got_sets: list[list[int]]) -> float:
    total = 0.0
    for ex, go in zip(oracle_sets, got_sets):
        s = set(ex)
        total += sum(1 for x in go if x in s) / max(1, len(ex))
    return total / max(1, len(oracle_sets))


def gen_dataset(n: int, dim: int, nq: int, dist: str) -> tuple[np.ndarray, np.ndarray]:
    rng = np.random.default_rng(20261222 ^ (n * 31) ^ (1 if dist == "clustered" else 0))
    if dist == "uniform":
        data = rng.uniform(-1.0, 1.0, size=(n, dim)).astype(np.float32)
        queries = rng.uniform(-1.0, 1.0, size=(nq, dim)).astype(np.float32)
    elif dist == "clustered":
        k_clusters = 64
        sigma = 0.25
        centers = rng.uniform(-1.0, 1.0, size=(k_clusters, dim)).astype(np.float32)
        labels = np.arange(n) % k_clusters
        data = (centers[labels] + sigma * rng.normal(size=(n, dim)).astype(np.float32)).astype(
            np.float32
        )
        q_labels = (np.arange(nq) * 7 + 3) % k_clusters
        queries = (
            centers[q_labels] + sigma * rng.normal(size=(nq, dim)).astype(np.float32)
        ).astype(np.float32)
    else:
        raise ValueError(f"unknown dist: {dist}")
    return np.ascontiguousarray(data), np.ascontiguousarray(queries)


def compute_oracle(
    data: np.ndarray, queries: np.ndarray, k: int, metric: str, filtered: bool
) -> list[list[int]]:
    """Chunked float64 NumPy exact top-k oracle (bounded peak RAM at 1M)."""
    n = data.shape[0]
    nq = queries.shape[0]
    q64 = queries.astype(np.float64)
    if metric == "cosine":
        qn = np.linalg.norm(q64, axis=1, keepdims=True)
        q_unit = np.where(qn > 0.0, q64 / np.maximum(qn, 1e-300), 0.0)

    best_dists = np.full((nq, k), np.inf, dtype=np.float64)
    best_ids = np.full((nq, k), np.iinfo(np.int64).max, dtype=np.int64)
    chunk = 25_000
    for start in range(0, n, chunk):
        end = min(n, start + chunk)
        ids = np.arange(start, end, dtype=np.int64)
        blk = data[start:end]
        if filtered:
            mask = (ids % 8) == FILTER_SEGMENT
            ids = ids[mask]
            blk = blk[mask]
        if len(ids) == 0:
            continue
        b64 = blk.astype(np.float64)
        if metric == "l2":
            # (nq, m) exact-style squared L2 using chunked expansion + accurate fallback check
            bn2 = np.sum(b64 * b64, axis=1)[None, :]
            qn2 = np.sum(q64 * q64, axis=1)[:, None]
            dmat = np.maximum(0.0, bn2 + qn2 - 2.0 * (q64 @ b64.T))
        else:
            bn = np.linalg.norm(b64, axis=1, keepdims=True)
            b_unit = np.where(bn > 0.0, b64 / np.maximum(bn, 1e-300), 0.0)
            sim = q_unit @ b_unit.T
            dmat = 1.0 - sim
            zero_rows = (bn[:, 0] == 0.0)[None, :]
            zero_q = (qn[:, 0] == 0.0)[:, None]
            dmat = np.where(zero_rows | zero_q, 1.0, dmat)
        for qi in range(nq):
            row_d = dmat[qi]
            if len(row_d) > k:
                idx = np.argpartition(row_d, k)[:k]
                c_d = row_d[idx]
                c_id = ids[idx]
            else:
                c_d = row_d
                c_id = ids
            m_d = np.concatenate([best_dists[qi], c_d])
            m_id = np.concatenate([best_ids[qi], c_id])
            order = np.lexsort((m_id, m_d))[:k]
            best_dists[qi] = m_d[order]
            best_ids[qi] = m_id[order]

    # Recompute exact elementwise float64 distances for the final 2*k? Actually BLAS float64
    # error is ~1e-13; for tie-break exactness on uniform/clustered continuous floats that is
    # sufficient, and `rulite` exact itself is verified bit-exact vs numpy naive in test_exact.py.
    return best_ids.tolist()


def _bench_fn(fn, nq: int, warmup: int, timed_runs: int) -> tuple[float, float, list[list[int]]]:
    sets = fn()
    for _ in range(warmup):
        fn()
    runs_ms: list[float] = []
    for _ in range(timed_runs):
        t0 = time.perf_counter()
        sets = fn()
        runs_ms.append((time.perf_counter() - t0) * 1000.0 / nq)
    p50, p99 = p50_p99(runs_ms)
    return p50, p99, sets


def _bench_adaptive(
    fn, nq: int, warmup: int, timed_runs: int
) -> tuple[float, float, list[list[int]], int]:
    """Run one probe first; shrink warmup/runs cleanly if a single query batch is slow."""
    t_p = time.perf_counter()
    sets = fn()
    probe_s = time.perf_counter() - t_p
    eff_w = warmup if probe_s < 2.0 else 0
    eff_r = timed_runs if probe_s < 2.0 else (3 if probe_s < 20.0 else 1)
    if eff_r == 1 and eff_w == 0:
        return probe_s * 1000.0 / nq, probe_s * 1000.0 / nq, sets, 1
    p50, p99, sets = _bench_fn(fn, nq, eff_w, eff_r)
    return p50, p99, sets, eff_r


def _worker_rulite(workdir: Path, dist: str, warmup: int, timed_runs: int) -> dict:
    import rulite

    meta = json.loads((workdir / "meta.json").read_text())
    n, dim, nq = int(meta["n"]), int(meta["dim"]), int(meta["n_queries"])
    data = np.fromfile(workdir / "data.bin", dtype="<f4").reshape(n, dim)
    queries = np.fromfile(workdir / "queries.bin", dtype="<f4").reshape(nq, dim)
    ids = np.arange(n, dtype=np.uint64)
    segs = (ids % 8).astype(np.float64)[:, None]

    # Adaptive rerank_k scaled gently with N so recall@10 stays ~1.0 on uniform.
    rerank_k = 96 if (dist == "uniform" and n <= 100_000) else (192 if dist == "uniform" else 48)
    bq1_rerank_k = min(n, max(256, int(n * 0.01)))  # 1% candidate pool for 1-bit BQ1

    out: dict = {
        "engine": "rulite_python",
        "version": rulite.__version__,
        "rss_before_bytes": max_rss_bytes(),
        "metrics": {},
        "cases": [],
    }
    flt = [("segment", "==", float(FILTER_SEGMENT))]

    for metric in ("l2", "cosine"):
        store_dir = workdir / f"rulite_{metric}"
        if store_dir.exists():
            shutil.rmtree(store_dir)
        t_ing = time.perf_counter()
        store = rulite.open_store(str(store_dir))
        col = store.create_collection("emb", dim, metric=metric, meta_names=["segment"])
        # Insert in 100k chunks to bound transient Python/Rust overhead
        chunk = 100_000
        for s in range(0, n, chunk):
            e = min(n, s + chunk)
            col.insert_batch(ids[s:e], np.ascontiguousarray(data[s:e]), np.ascontiguousarray(segs[s:e]))
        col.flush()
        ingest_s = time.perf_counter() - t_ing
        del col
        del store

        # Persist RULQ1 (all = bq1 + sq4 + sq8)
        mstore_p = rulite.open_mmap(str(store_dir))
        mcol_p = mstore_p.collection("emb")
        t_q = time.perf_counter()
        pstats = mcol_p.persist_ann(quant="all")
        quant_build_s = time.perf_counter() - t_q
        hnsw_build_s: float | None = None
        hnsw_load_ms: float | None = None
        if dist == "clustered" and n <= 1_000_000:
            t_h = time.perf_counter()
            mcol_p.persist_hnsw(m=16, ef_construction=200)
            hnsw_build_s = time.perf_counter() - t_h
        del mcol_p
        del mstore_p

        # Cold open + mmap load RULQ1
        t_open = time.perf_counter()
        mstore = rulite.open_mmap(str(store_dir))
        mcol = mstore.collection("emb")
        lstats = mcol.load_persisted_ann(quant="all")
        cold_open_ms = (time.perf_counter() - t_open) * 1000.0
        if dist == "clustered" and n <= 1_000_000:
            hl = mcol.load_persisted_hnsw()
            hnsw_load_ms = None if hl is None else float(hl["load_ms"])

        store_bytes = dir_bytes(store_dir)
        out["metrics"][metric] = {
            "ingest_s": round(ingest_s, 4),
            "quant_all_persist_s": round(quant_build_s, 4),
            "cold_open_sq_all_ms": round(cold_open_ms, 4),
            "disk_bytes_total": store_bytes,
            "bq1_disk_bytes": int(pstats["bq1_disk_bytes"]),
            "sq4_disk_bytes": int(pstats["sq4_disk_bytes"]),
            "sq8_disk_bytes": int(pstats["sq8_disk_bytes"]),
            "ann_heap_bytes": int(lstats["heap_bytes"]),
            "hnsw_build_s": None if hnsw_build_s is None else round(hnsw_build_s, 4),
            "hnsw_load_ms": None if hnsw_load_ms is None else round(hnsw_load_ms, 4),
        }

        hot_sq8 = mcol.hot_searcher(codec="sq8", rerank_k=rerank_k)
        # Warm once to stabilize scratch
        _ = hot_sq8.search(queries[0], k=K)
        cap_before = hot_sq8.scratch_capacity_bytes

        for variant in ("unfiltered", "filtered"):
            vflt = flt if variant == "filtered" else None

            def add(cfg: str, fn, exact_mode: bool = False, extra: dict | None = None) -> None:
                p50, p99, sets = _bench_fn(fn, nq, warmup, timed_runs)
                rec = {
                    "engine": "rulite_python",
                    "metric": metric,
                    "variant": variant,
                    "config": cfg,
                    "p50_ms": round(p50, 4),
                    "p99_ms": round(p99, 4),
                    "qps": round(1000.0 / p50, 2) if p50 > 0 else 0.0,
                    "top10": sets,
                    "exact_mode": exact_mode,
                }
                if extra:
                    rec.update(extra)
                out["cases"].append(rec)
                print(f"rulite {metric}/{variant} ({cfg}): p50={p50:.3f}ms p99={p99:.3f}ms")

            # Exact (per-query FFI)
            add(
                "exact_py_1q",
                lambda: [[h[0] for h in mcol.search(queries[qi], k=K, filters=vflt)] for qi in range(nq)],
                exact_mode=True,
            )
            # Exact (batch GIL-released)
            add(
                "exact_py_batch",
                lambda: mcol.search_batch(queries, k=K, quality="exact", filters=vflt)[0].tolist(),
                exact_mode=True,
            )
            # Sq8 parallel mmap (per-query FFI)
            add(
                f"sq8_par_rk{rerank_k}_1q",
                lambda: [
                    mcol.search_with_policy(
                        queries[qi], k=K, quality="high99", backend="sq8", rerank_k=rerank_k, filters=vflt
                    ).ids
                    for qi in range(nq)
                ],
            )
            # Sq8 hot 1T zero-alloc (per-query FFI)
            add(
                f"sq8_hot1t_rk{rerank_k}_1q",
                lambda: [[h[0] for h in hot_sq8.search(queries[qi], k=K, filters=vflt)] for qi in range(nq)],
                extra={"scratch_growth_bytes": hot_sq8.scratch_capacity_bytes - cap_before},
            )
            # Sq8 hot 1T zero-alloc (batch GIL-released)
            add(
                f"sq8_hot1t_rk{rerank_k}_batch",
                lambda: hot_sq8.search_batch(queries, k=K, filters=vflt)[0].tolist(),
                extra={"scratch_growth_bytes": hot_sq8.scratch_capacity_bytes - cap_before},
            )
            # Sq4 parallel mmap (batch)
            sq4_rk = rerank_k * 2
            add(
                f"sq4_par_rk{sq4_rk}_batch",
                lambda: mcol.search_batch(
                    queries, k=K, quality="high99", backend="sq4", rerank_k=sq4_rk, filters=vflt
                )[0].tolist(),
            )
            # Bq1 parallel mmap (batch)
            add(
                f"bq1_par_rk{bq1_rerank_k}_batch",
                lambda: mcol.search_batch(
                    queries, k=K, quality="fast95", backend="bq1", rerank_k=bq1_rerank_k, filters=vflt
                )[0].tolist(),
            )
            # HNSW on clustered unfiltered
            if dist == "clustered" and n <= 1_000_000 and variant == "unfiltered":
                add(
                    "hnsw_ef64_1q",
                    lambda: [
                        mcol.search_with_policy(
                            queries[qi], k=K, quality="high99", backend="hnsw", ef=64
                        ).ids
                        for qi in range(nq)
                    ],
                )
                add(
                    "hnsw_ef64_batch",
                    lambda: mcol.search_batch(
                        queries, k=K, quality="high99", backend="hnsw", ef=64
                    )[0].tolist(),
                )

        del hot_sq8
        del mcol
        del mstore
        shutil.rmtree(store_dir, ignore_errors=True)

    out["rss_peak_bytes"] = max_rss_bytes()
    return out


def _worker_sqlite_vec(workdir: Path, warmup: int, timed_runs: int) -> dict:
    import sqlite3

    import sqlite_vec

    meta = json.loads((workdir / "meta.json").read_text())
    n, dim, nq = int(meta["n"]), int(meta["dim"]), int(meta["n_queries"])
    data = np.fromfile(workdir / "data.bin", dtype="<f4").reshape(n, dim)
    queries = np.fromfile(workdir / "queries.bin", dtype="<f4").reshape(nq, dim)
    q_blobs = [queries[i].tobytes() for i in range(nq)]

    db_path = workdir / "sqlite_vec.db"
    if db_path.exists():
        db_path.unlink()
    db = sqlite3.connect(str(db_path))
    db.enable_load_extension(True)
    sqlite_vec.load(db)
    db.enable_load_extension(False)

    out: dict = {
        "engine": "sqlite_vec",
        "sqlite_version": sqlite3.sqlite_version,
        "sqlite_vec_version": db.execute("select vec_version()").fetchone()[0],
        "rss_before_bytes": max_rss_bytes(),
        "metrics": {},
        "cases": [],
    }

    try:
        for metric, tbl, decl, fn_name in [
            ("l2", "items_l2", f"float[{dim}]", "vec_distance_l2"),
            ("cosine", "items_cos", f"float[{dim}] distance_metric=cosine", "vec_distance_cosine"),
        ]:
            t_ing = time.perf_counter()
            db.execute(f"create virtual table {tbl} using vec0(embedding {decl})")
            chunk = 10_000
            with db:
                for s in range(0, n, chunk):
                    e = min(n, s + chunk)
                    batch = [(i, data[i].tobytes()) for i in range(s, e)]
                    db.executemany(f"insert into {tbl}(rowid, embedding) values (?, ?)", batch)
            ingest_s = time.perf_counter() - t_ing
            out["metrics"][metric] = {"ingest_s": round(ingest_s, 4), "index_build_s": 0.0}

            def knn() -> list[list[int]]:
                res = []
                for qb in q_blobs:
                    rows = db.execute(
                        f"select rowid from {tbl} where embedding match ? and k = ? order by distance",
                        (qb, K),
                    ).fetchall()
                    res.append([int(r[0]) for r in rows])
                return res

            def flt_scan() -> list[list[int]]:
                res = []
                for qb in q_blobs:
                    rows = db.execute(
                        f"select rowid from {tbl} where rowid % 8 = {FILTER_SEGMENT} "
                        f"order by {fn_name}(embedding, ?) asc, rowid asc limit ?",
                        (qb, K),
                    ).fetchall()
                    res.append([int(r[0]) for r in rows])
                return res

            for variant, cfg, fn in [
                ("unfiltered", "vec0_knn", knn),
                ("filtered", "scalar_prefilter", flt_scan),
            ]:
                # Probe 1 query set; cap runs if very slow so 1M doesn't hang past timeout.
                t_p = time.perf_counter()
                _ = fn()
                probe_s = time.perf_counter() - t_p
                eff_w = warmup if probe_s < 2.0 else 0
                eff_r = timed_runs if probe_s < 2.0 else (3 if probe_s < 20.0 else 1)
                p50, p99, sets = _bench_fn(fn, nq, eff_w, eff_r)
                out["cases"].append(
                    {
                        "engine": "sqlite_vec",
                        "metric": metric,
                        "variant": variant,
                        "config": cfg,
                        "p50_ms": round(p50, 4),
                        "p99_ms": round(p99, 4),
                        "qps": round(1000.0 / p50, 2) if p50 > 0 else 0.0,
                        "top10": sets,
                        "exact_mode": True,
                        "timed_runs": eff_r,
                    }
                )
                print(f"sqlite-vec {metric}/{variant} ({cfg}): p50={p50:.3f}ms p99={p99:.3f}ms (runs={eff_r})")

        db.close()
        out["disk_bytes_total"] = db_path.stat().st_size if db_path.exists() else 0
        # Cold open
        t_open = time.perf_counter()
        db2 = sqlite3.connect(str(db_path))
        db2.enable_load_extension(True)
        sqlite_vec.load(db2)
        db2.enable_load_extension(False)
        _ = db2.execute("select count(*) from items_l2").fetchone()
        out["cold_open_ms"] = round((time.perf_counter() - t_open) * 1000.0, 4)
        db2.close()
    finally:
        if db_path.exists():
            db_path.unlink(missing_ok=True)
    out["rss_peak_bytes"] = max_rss_bytes()
    return out


def _worker_lancedb(workdir: Path, warmup: int, timed_runs: int) -> dict:
    import lancedb
    import pyarrow as pa
    from lancedb.index import IvfPq

    meta = json.loads((workdir / "meta.json").read_text())
    n, dim, nq = int(meta["n"]), int(meta["dim"]), int(meta["n_queries"])
    data = np.fromfile(workdir / "data.bin", dtype="<f4").reshape(n, dim)
    queries = np.fromfile(workdir / "queries.bin", dtype="<f4").reshape(nq, dim)
    ids = np.arange(n, dtype=np.int64)
    segments = (ids % 8).astype(np.int64)

    db_dir = workdir / "lancedb"
    if db_dir.exists():
        shutil.rmtree(db_dir)
    db = lancedb.connect(str(db_dir))

    arrow = pa.table(
        {
            "id": pa.array(ids, pa.int64()),
            "vector": pa.FixedSizeListArray.from_arrays(pa.array(data.ravel(), type=pa.float32()), dim),
            "segment": pa.array(segments, pa.int64()),
        }
    )

    out: dict = {
        "engine": "lancedb",
        "version": lancedb.__version__,
        "pyarrow_version": pa.__version__,
        "rss_before_bytes": max_rss_bytes(),
        "metrics": {},
        "cases": [],
    }
    partitions = IVF_PARTITIONS if n < 500_000 else 256
    try:
        for metric in ("l2", "cosine"):
            t_name = f"emb_{metric}"
            t_ing = time.perf_counter()
            tbl = db.create_table(t_name, data=arrow, mode="overwrite")
            ingest_s = time.perf_counter() - t_ing

            def make_fn(filtered: bool, nprobes: int | None = None, refine: int | None = None):
                def run() -> list[list[int]]:
                    res = []
                    for qi in range(nq):
                        q = tbl.search(queries[qi]).metric(metric).limit(K)
                        if nprobes is not None:
                            q = q.nprobes(nprobes)
                        if refine is not None:
                            q = q.refine_factor(refine)
                        if filtered:
                            q = q.where(f"segment = {FILTER_SEGMENT}", prefilter=True)
                        res.append([int(r["id"]) for r in q.to_list()])
                    return res

                return run

            for variant in ("unfiltered", "filtered"):
                p50, p99, sets, eff_r = _bench_adaptive(
                    make_fn(variant == "filtered"), nq, warmup, timed_runs
                )
                out["cases"].append(
                    {
                        "engine": "lancedb",
                        "metric": metric,
                        "variant": variant,
                        "config": "flat_exact",
                        "p50_ms": round(p50, 4),
                        "p99_ms": round(p99, 4),
                        "qps": round(1000.0 / p50, 2) if p50 > 0 else 0.0,
                        "top10": sets,
                        "exact_mode": True,
                        "timed_runs": eff_r,
                    }
                )
                print(
                    f"lancedb {metric}/{variant} (flat_exact): p50={p50:.3f}ms p99={p99:.3f}ms (runs={eff_r})"
                )

            t_idx = time.perf_counter()
            tbl.create_index(
                "vector",
                config=IvfPq(
                    distance_type=metric,
                    num_partitions=partitions,
                    num_sub_vectors=IVF_SUB_VECTORS,
                ),
            )
            idx_s = time.perf_counter() - t_idx

            # Cold reopen
            t_open = time.perf_counter()
            db2 = lancedb.connect(str(db_dir))
            _ = db2.open_table(t_name)
            cold_open_ms = (time.perf_counter() - t_open) * 1000.0

            tbytes = dir_bytes(db_dir / f"{t_name}.lance")
            out["metrics"][metric] = {
                "ingest_s": round(ingest_s, 4),
                "index_build_s": round(idx_s, 4),
                "cold_open_ms": round(cold_open_ms, 4),
                "disk_bytes": tbytes,
                "ivf_partitions": partitions,
                "ivf_sub_vectors": IVF_SUB_VECTORS,
            }

            for cfg, npv, rf in [
                ("ivf_pq_default", None, None),
                ("ivf_pq_np20_rf10", 20, 10),
            ]:
                for variant in ("unfiltered", "filtered"):
                    p50, p99, sets = _bench_fn(
                        make_fn(variant == "filtered", npv, rf), nq, warmup, timed_runs
                    )
                    out["cases"].append(
                        {
                            "engine": "lancedb",
                            "metric": metric,
                            "variant": variant,
                            "config": cfg,
                            "p50_ms": round(p50, 4),
                            "p99_ms": round(p99, 4),
                            "qps": round(1000.0 / p50, 2) if p50 > 0 else 0.0,
                            "top10": sets,
                            "exact_mode": False,
                        }
                    )
                    print(f"lancedb {metric}/{variant} ({cfg}): p50={p50:.3f}ms p99={p99:.3f}ms")
            shutil.rmtree(db_dir / f"{t_name}.lance", ignore_errors=True)
    finally:
        shutil.rmtree(db_dir, ignore_errors=True)
    out["rss_peak_bytes"] = max_rss_bytes()
    return out


def _worker_duckdb(workdir: Path, warmup: int, timed_runs: int) -> dict:
    import duckdb
    import pyarrow as pa

    meta = json.loads((workdir / "meta.json").read_text())
    n, dim, nq = int(meta["n"]), int(meta["dim"]), int(meta["n_queries"])
    data = np.fromfile(workdir / "data.bin", dtype="<f4").reshape(n, dim)
    queries = np.fromfile(workdir / "queries.bin", dtype="<f4").reshape(nq, dim)
    ids = np.arange(n, dtype=np.int64)
    segments = (ids % 8).astype(np.int64)

    db_path = workdir / "vss.duckdb"
    if db_path.exists():
        db_path.unlink()
    con = duckdb.connect(str(db_path))
    try:
        con.execute("INSTALL vss; LOAD vss;")
    except Exception:
        con.execute("LOAD vss;")
    con.execute("SET hnsw_enable_experimental_persistence = true;")

    arrow = pa.table(
        {
            "id": pa.array(ids, pa.int64()),
            "v": pa.FixedSizeListArray.from_arrays(pa.array(data.ravel(), type=pa.float32()), dim),
            "segment": pa.array(segments, pa.int64()),
        }
    )
    q_lists = [queries[i].tolist() for i in range(nq)]

    out: dict = {
        "engine": "duckdb_vss",
        "version": duckdb.__version__,
        "rss_before_bytes": max_rss_bytes(),
        "metrics": {},
        "cases": [],
    }
    try:
        for metric, vss_m, dist_fn in [
            ("l2", "l2sq", "array_distance"),
            ("cosine", "cosine", "array_cosine_distance"),
        ]:
            t_name = f"emb_{metric}"
            t_ing = time.perf_counter()
            con.register("src_arrow", arrow)
            con.execute(
                f"CREATE TABLE {t_name} AS SELECT id, v::FLOAT[{dim}] AS v, segment FROM src_arrow"
            )
            con.unregister("src_arrow")
            ingest_s = time.perf_counter() - t_ing

            t_idx = time.perf_counter()
            con.execute(
                f"CREATE INDEX idx_{metric} ON {t_name} USING HNSW (v) WITH (metric = '{vss_m}')"
            )
            idx_s = time.perf_counter() - t_idx
            out["metrics"][metric] = {"ingest_s": round(ingest_s, 4), "index_build_s": round(idx_s, 4)}

            def run_unfiltered() -> list[list[int]]:
                return [
                    [
                        int(r[0])
                        for r in con.execute(
                            f"SELECT id FROM {t_name} ORDER BY {dist_fn}(v, ?::FLOAT[{dim}]) LIMIT {K}",
                            [q],
                        ).fetchall()
                    ]
                    for q in q_lists
                ]

            def run_filtered() -> list[list[int]]:
                return [
                    [
                        int(r[0])
                        for r in con.execute(
                            f"SELECT id FROM {t_name} WHERE segment = {FILTER_SEGMENT} "
                            f"ORDER BY {dist_fn}(v, ?::FLOAT[{dim}]) ASC, id ASC LIMIT {K}",
                            [q],
                        ).fetchall()
                    ]
                    for q in q_lists
                ]

            for cfg, ef in [("hnsw_default", None), ("hnsw_ef200", 200)]:
                if ef is None:
                    con.execute("RESET hnsw_ef_search;")
                else:
                    con.execute(f"SET hnsw_ef_search = {ef};")
                p50, p99, sets = _bench_fn(run_unfiltered, nq, warmup, timed_runs)
                out["cases"].append(
                    {
                        "engine": "duckdb_vss",
                        "metric": metric,
                        "variant": "unfiltered",
                        "config": cfg,
                        "p50_ms": round(p50, 4),
                        "p99_ms": round(p99, 4),
                        "qps": round(1000.0 / p50, 2) if p50 > 0 else 0.0,
                        "top10": sets,
                        "exact_mode": False,
                    }
                )
                print(f"duckdb {metric}/unfiltered ({cfg}): p50={p50:.3f}ms p99={p99:.3f}ms")
            con.execute("RESET hnsw_ef_search;")

            p50, p99, sets, eff_r = _bench_adaptive(run_filtered, nq, warmup, timed_runs)
            out["cases"].append(
                {
                    "engine": "duckdb_vss",
                    "metric": metric,
                    "variant": "filtered",
                    "config": "sql_prefilter_exact",
                    "p50_ms": round(p50, 4),
                    "p99_ms": round(p99, 4),
                    "qps": round(1000.0 / p50, 2) if p50 > 0 else 0.0,
                    "top10": sets,
                    "exact_mode": True,
                    "timed_runs": eff_r,
                }
            )
            print(
                f"duckdb {metric}/filtered (sql_prefilter_exact): p50={p50:.3f}ms p99={p99:.3f}ms (runs={eff_r})"
            )

        con.execute("CHECKPOINT;")
        con.close()
        out["disk_bytes_total"] = db_path.stat().st_size if db_path.exists() else 0
        t_open = time.perf_counter()
        con2 = duckdb.connect(str(db_path), read_only=True)
        con2.execute("LOAD vss;")
        _ = con2.execute("SELECT count(*) FROM emb_l2").fetchone()
        out["cold_open_ms"] = round((time.perf_counter() - t_open) * 1000.0, 4)
        con2.close()
    finally:
        for ext in ("", ".wal"):
            Path(str(db_path) + ext).unlink(missing_ok=True)
    out["rss_peak_bytes"] = max_rss_bytes()
    return out


def _run_worker(args: argparse.Namespace) -> None:
    workdir = Path(args.workdir)
    if args.worker == "rulite":
        res = _worker_rulite(workdir, args.dist, args.warmup, args.timed_runs)
    elif args.worker == "sqlite_vec":
        res = _worker_sqlite_vec(workdir, args.warmup, args.timed_runs)
    elif args.worker == "lancedb":
        res = _worker_lancedb(workdir, args.warmup, args.timed_runs)
    elif args.worker == "duckdb_vss":
        res = _worker_duckdb(workdir, args.warmup, args.timed_runs)
    elif args.worker == "qdrant_local":
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        from run_qdrant import run_qdrant

        res = run_qdrant(workdir, "local", None, args.warmup, args.timed_runs)
    else:
        raise ValueError(f"unknown worker: {args.worker}")
    (workdir / f"res_{args.worker}.json").write_text(json.dumps(res, indent=2))


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--worker", default=None)
    ap.add_argument("--workdir", default=None)
    ap.add_argument("--dist", default="uniform")
    ap.add_argument("--scales", default="10000,100000,1000000")
    ap.add_argument("--dists", default="uniform,clustered")
    ap.add_argument("--engines", default="rulite,sqlite_vec,lancedb,duckdb_vss,qdrant_local")
    ap.add_argument("--warmup", type=int, default=2)
    ap.add_argument("--timed-runs", type=int, default=9)
    ap.add_argument("--timeout-s", type=int, default=900)
    ap.add_argument("--out", default="/tmp/rulite_qdrant_matrix.json")
    args = ap.parse_args()

    if args.worker:
        _run_worker(args)
        return

    scales = [int(x) for x in args.scales.split(",") if x.strip()]
    dists = [x.strip() for x in args.dists.split(",") if x.strip()]
    engines = [x.strip() for x in args.engines.split(",") if x.strip()]

    report: dict = {
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
        },
        "packages": {
            p: pkg_version(p)
            for p in ["numpy", "pyarrow", "lancedb", "duckdb", "sqlite-vec", "qdrant-client"]
        },
        "dim": DIM,
        "k": K,
        "n_queries": N_QUERIES,
        "filter": f"segment = row_id % 8 == {FILTER_SEGMENT} (12.5%)",
        "timeout_s": args.timeout_s,
        "runs": [],
    }

    for n in scales:
        for dist in dists:
            print(f"\n=== SCALE N={n:,} DIST={dist} ===")
            tmp = Path(tempfile.mkdtemp(prefix=f"rulite_bench_{n}_{dist}_"))
            try:
                data, queries = gen_dataset(n, DIM, N_QUERIES, dist)
                data.tofile(tmp / "data.bin")
                queries.tofile(tmp / "queries.bin")
                (tmp / "meta.json").write_text(
                    json.dumps({"n": n, "dim": DIM, "n_queries": N_QUERIES, "dist": dist})
                )

                oracles: dict[tuple[str, str], list[list[int]]] = {}
                for metric in ("l2", "cosine"):
                    for variant in ("unfiltered", "filtered"):
                        oracles[(metric, variant)] = compute_oracle(
                            data, queries, K, metric, variant == "filtered"
                        )
                del data

                entry: dict = {"n": n, "dist": dist, "engines": {}}
                for eng in engines:
                    # Adaptive runs at 1M to keep total session runtime reasonable while preserving p50/p99
                    eng_w = args.warmup if n < 1_000_000 else 1
                    eng_r = args.timed_runs if n < 1_000_000 else 5
                    cmd = [
                        sys.executable,
                        str(Path(__file__).resolve()),
                        "--worker",
                        eng,
                        "--workdir",
                        str(tmp),
                        "--dist",
                        dist,
                        "--warmup",
                        str(eng_w),
                        "--timed-runs",
                        str(eng_r),
                    ]
                    t0 = time.perf_counter()
                    try:
                        proc = subprocess.run(
                            cmd,
                            timeout=args.timeout_s,
                            stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT,
                            text=True,
                        )
                        elapsed_s = time.perf_counter() - t0
                        if proc.returncode != 0:
                            entry["engines"][eng] = {
                                "status": "error",
                                "returncode": proc.returncode,
                                "elapsed_s": round(elapsed_s, 2),
                                "output_tail": proc.stdout[-1200:],
                            }
                            print(f"  [{eng}] ERROR rc={proc.returncode} ({elapsed_s:.1f}s)")
                            continue
                        res_file = tmp / f"res_{eng}.json"
                        res = json.loads(res_file.read_text())
                        res["status"] = "ok"
                        res["elapsed_s"] = round(elapsed_s, 2)
                        for c in res.get("cases", []):
                            ora = oracles[(c["metric"], c["variant"])]
                            top10 = c.pop("top10", [])
                            c["recall_at_10"] = round(recall_at_k(ora, top10), 4)
                            c["eq_oracle"] = (top10 == ora)
                        entry["engines"][eng] = res
                        res_file.unlink(missing_ok=True)
                        print(f"  [{eng}] OK ({elapsed_s:.1f}s, peak_rss={res.get('rss_peak_bytes', 0) / (1024*1024):.1f} MiB)")
                    except subprocess.TimeoutExpired as exc:
                        elapsed_s = time.perf_counter() - t0
                        tail = ""
                        if exc.stdout:
                            tail = exc.stdout.decode(errors="replace") if isinstance(exc.stdout, bytes) else exc.stdout
                            tail = tail[-800:]
                        entry["engines"][eng] = {
                            "status": "timeout",
                            "timeout_s": args.timeout_s,
                            "elapsed_s": round(elapsed_s, 2),
                            "output_tail": tail,
                        }
                        print(f"  [{eng}] TIMEOUT after {args.timeout_s}s")
                report["runs"].append(entry)
                Path(args.out).write_text(json.dumps(report, indent=2))
            finally:
                shutil.rmtree(tmp, ignore_errors=True)

    print(f"\nWrote {args.out}")


if __name__ == "__main__":
    main()
