#!/usr/bin/env python3
"""Reproducible 10-competitor x 30 multi-level weighted axes scorecard for rul-sqlite (0.6.0+).

Tracks GitHub issue #478.
Every cell carries:
  - score (0..=100)
  - evidence_type (MEASURED_SAME_HOST | MEASURED_CI_SNAPSHOT | SPEC_VERIFIED | ESTIMATED_DOC)
  - source citation
  - concise rationale

Usage:
  python3 scripts/compare_10_competitors_30axes.py --validate
  python3 scripts/compare_10_competitors_30axes.py --validate --write
"""

from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
JSON_OUT = ROOT / "docs" / "competitor_matrix_30axes_2026-12-29.json"
MD_OUT = ROOT / "docs" / "competitor_matrix_30axes_2026-12-29.md"

EVIDENCE_TYPES: tuple[str, ...] = (
    "MEASURED_SAME_HOST",
    "MEASURED_CI_SNAPSHOT",
    "SPEC_VERIFIED",
    "ESTIMATED_DOC",
)

EVIDENCE_SHORT: dict[str, str] = {
    "MEASURED_SAME_HOST": "MH",
    "MEASURED_CI_SNAPSHOT": "CI",
    "SPEC_VERIFIED": "SV",
    "ESTIMATED_DOC": "ED",
}

TOL = 1e-9
GENERATED_DATE = "2026-12-29"
BASE_COMMIT = "043d599"

SUBJECT: dict[str, Any] = {
    "id": "rul_sqlite",
    "name": "rul-sqlite",
    "short": "rulite",
    "version": "0.6.0+ (main @ 043d599)",
    "category": "Embedded columnar + vector + codegraph/MCP engine (Rust)",
    "license": "MIT OR Apache-2.0",
    "mode_note": (
        "Measured in native Rust release (`-C target-cpu=native`), PyO3 `rulite-vec 0.3.0` "
        "(head-to-head), Node.js `v24.24.0` WASM, and `wasm/lite` `no_std`. "
        "8/14 crates live on crates.io (6 blocked by upstream `rul 0.1.0`); PyPI `rulite-vec` HTTP 404; "
        "npm `@aikitllc/rul-sqlite-wasm` recorded as `0.5.0` in `wasm/README.md` vs `0.4.0` in `docs/distribution_listing_pack.md`."
    ),
}

# Exactly 10 real competitors (subject `rul-sqlite` is tracked separately).
COMPETITORS: list[dict[str, Any]] = [
    {
        "id": "sqlite",
        "name": "SQLite",
        "short": "SQLite",
        "version": "3.55.0 (rusqlite 0.44; 3.54.1 in h2h)",
        "category": "Embedded OLTP RDBMS (C)",
        "license": "Public Domain",
        "mode_note": "Single-file ACID row store; SQLite AI joined Akamai (2026-12-23).",
    },
    {
        "id": "duckdb",
        "name": "DuckDB",
        "short": "DuckDB",
        "version": "2.0.1 LTS (+ VSS ext)",
        "category": "Embedded OLAP RDBMS (C++)",
        "license": "MIT",
        "mode_note": "Measured via Python API (native `:memory:`, Parquet, VSS HNSW); Quack server & DuckLake/Vortex in 2.0.",
    },
    {
        "id": "polars",
        "name": "Polars",
        "short": "Polars",
        "version": "2.2.0",
        "category": "DataFrame & streaming SQL engine (Rust/Arrow)",
        "license": "MIT",
        "mode_note": "Measured via lazy Parquet scan in CI snapshot (`147635d9`); streaming default + spill in 2.0-2.2.",
    },
    {
        "id": "datafusion",
        "name": "Apache DataFusion",
        "short": "DataFus",
        "version": "2026 line (Rust/Arrow)",
        "category": "Extensible SQL query engine library (Rust)",
        "license": "Apache-2.0",
        "mode_note": "Not benchmarked on same host/CI; scores use SPEC_VERIFIED / ESTIMATED_DOC only.",
    },
    {
        "id": "chdb",
        "name": "ClickHouse (chDB)",
        "short": "chDB",
        "version": "chDB embedded (ClickHouse kernel)",
        "category": "Embedded OLAP engine (C++)",
        "license": "Apache-2.0",
        "mode_note": "Not benchmarked on same host/CI; reflects embedded chDB with ClickHouse kernel context.",
    },
    {
        "id": "lancedb",
        "name": "LanceDB",
        "short": "LanceDB",
        "version": "0.42.1",
        "category": "Embedded/serverless multimodal vector DB (Rust/Lance)",
        "license": "Apache-2.0",
        "mode_note": "Measured via Python bindings (`flat_exact`, `IVF_PQ` default & tuned) on Apple M1 Max.",
    },
    {
        "id": "sqlite_vec",
        "name": "sqlite-vec",
        "short": "sq-vec",
        "version": "0.1.9 (on SQLite 3.54.1)",
        "category": "SQLite C vector extension",
        "license": "MIT OR Apache-2.0",
        "mode_note": "Measured via Python bindings (`vec0` unfiltered exact; scalar pre-filter exact).",
    },
    {
        "id": "qdrant",
        "name": "Qdrant",
        "short": "Qdrant",
        "version": "Rust server 1.21 line / qdrant-client 1.21.0 local",
        "category": "Vector search engine (Rust server; Python local mode)",
        "license": "Apache-2.0",
        "mode_note": (
            "CRITICAL MODE SPLIT: Only pure-Python local embedded `QdrantClient(path=...)` "
            "was measured locally (51-651 ms/q filtered; timed out at 900 s on 1M ingest; package warns >20k pts). "
            "Production Rust Qdrant server (HNSW/PiPNN, SQ/BQ/PQ, sparse+dense RRF, Raft sharding) was NOT run here "
            "and is scored from verified architectural specs (`SPEC_VERIFIED` / `ESTIMATED_DOC`), never `MEASURED_SAME_HOST`."
        ),
    },
    {
        "id": "turso_libsql",
        "name": "Turso / libSQL",
        "short": "Turso",
        "version": "libsql 0.1.11 measured; Turso Rust/Limbo line",
        "category": "SQLite fork & Rust async rewrite (C/Rust)",
        "license": "MIT",
        "mode_note": (
            "`libsql 0.1.11` (SQLite 3.45.1 core) measured in `examples/libsql-compare/results_2026-12-18.md`. "
            "Supabase acquired Turso (2026-10-02); Rust rewrite adds `io_uring`, MVCC `BEGIN CONCURRENT`, Antithesis DST."
        ),
    },
    {
        "id": "chromadb",
        "name": "ChromaDB",
        "short": "Chroma",
        "version": "2025-2026 Rust-core embedded/client-server",
        "category": "AI-native vector store (Rust core + SQLite metadata)",
        "license": "Apache-2.0",
        "mode_note": "Not benchmarked on same host/CI; scores use SPEC_VERIFIED / ESTIMATED_DOC only.",
    },
]

SYSTEMS: list[dict[str, Any]] = [SUBJECT] + COMPETITORS
SYSTEM_IDS: list[str] = [s["id"] for s in SYSTEMS]
COMPETITOR_IDS: list[str] = [c["id"] for c in COMPETITORS]

L1_CATEGORIES: list[dict[str, Any]] = [
    {"id": "L1-A", "name": "Core Query & Analytical Speed", "weight_pct": 25.0},
    {"id": "L1-B", "name": "Memory, Storage & Compression Footprint", "weight_pct": 15.0},
    {"id": "L1-C", "name": "Vector Search & Hybrid Retrieval", "weight_pct": 15.0},
    {"id": "L1-D", "name": "Safety, Determinism, Verification & Testing", "weight_pct": 15.0},
    {"id": "L1-E", "name": "Ecosystem, SQL/Interchange & Operability", "weight_pct": 15.0},
    {"id": "L1-F", "name": "Edge/WASM, Code Intelligence & AI-Agent Readiness", "weight_pct": 15.0},
]

# 6 L1 x 5 L2 = 30 axes. Each L2 group sums exactly to its L1 weight_pct.
AXES: list[dict[str, Any]] = [
    # L1-A (25.0%): 6 + 6 + 5 + 4 + 4
    {
        "id": "A1", "l1_id": "L1-A", "weight_pct": 6.0,
        "name": "1M-Row Scan & Filter-Agg Latency (Q1/Q2)",
        "rubric_100": "Sub-0.3 ms exact Q1/Q2 on 1M numeric rows on 4-core VM",
        "rubric_50": "2-15 ms scan/filter-agg on 1M rows",
        "rubric_0": "No columnar scan engine or >100 ms / inapplicable",
    },
    {
        "id": "A2", "l1_id": "L1-A", "weight_pct": 6.0,
        "name": "1M-Row Narrow GROUP BY Latency (Q5)",
        "rubric_100": "Sub-1 ms 16-group aggregation on 1M rows (exact)",
        "rubric_50": "5-40 ms (incl. SQLite covering-index best plan 35.1 ms)",
        "rubric_0": "No SQL/frame GROUP BY or >500 ms",
    },
    {
        "id": "A3", "l1_id": "L1-A", "weight_pct": 5.0,
        "name": "Scale Throughput (10M-100M+ & ClickBench-Scale)",
        "rubric_100": "Strong across 10M-100M in-RAM AND wide/multi-TB/ClickBench-scale",
        "rubric_50": "Fast at 10M-100M narrow in-RAM OR moderate out-of-core only",
        "rubric_0": "Single-node small-dataset or vector-only focus",
    },
    {
        "id": "A4", "l1_id": "L1-A", "weight_pct": 4.0,
        "name": "OLTP Point Lookup & In-Place Write/Update Latency",
        "rubric_100": "~10 us B-Tree PK lookup + fast in-place row INSERT/UPDATE/DELETE",
        "rubric_50": "Fast read lookups or batch upserts, slower row-by-row mutations",
        "rubric_0": "Snapshot rewrite / append-heavy OLAP with poor mixed OLTP writes",
    },
    {
        "id": "A5", "l1_id": "L1-A", "weight_pct": 4.0,
        "name": "Specialized Kernels (Joins, ASOF, Multi-Pred, Prepare Cost)",
        "rubric_100": "Fast multi-way joins, ASOF, rolling windows, zero ad-hoc prepare tax",
        "rubric_50": "Excels in subset (e.g. ASOF/OHLCV) but weaker on general joins/multi-pred",
        "rubric_0": "No general relational join or analytical kernel layer",
    },
    # L1-B (15.0%): 3.5 + 3.5 + 3.0 + 2.5 + 2.5
    {
        "id": "B1", "l1_id": "L1-B", "weight_pct": 3.5,
        "name": "Small/Medium Process Peak RSS (1M Rows & Idle)",
        "rubric_100": "<=30 MiB peak RSS at 1M rows (or minimal C/Rust idle footprint)",
        "rubric_50": "80-150 MiB typical process RSS (e.g. Python+Arrow runtime)",
        "rubric_0": ">500 MiB baseline daemon/runtime footprint",
    },
    {
        "id": "B2", "l1_id": "L1-B", "weight_pct": 3.5,
        "name": "Large-Scale Peak RSS (100M Rows / 1M Vectors)",
        "rubric_100": "Tight compressed in-RAM RSS (<1.8 GiB @ 100M) or lean 1M vector RSS",
        "rubric_50": "2.0-2.5 GiB @ 100M or moderate vector build RSS",
        "rubric_0": "Unbounded RAM blowup, timeout, or >3 GiB @ 1M vectors",
    },
    {
        "id": "B3", "l1_id": "L1-B", "weight_pct": 3.0,
        "name": "On-Disk Size & Columnar/Bundle Compression",
        "rubric_100": "Multi-codec columnar (Delta/DoubleDelta/Gorilla/LZ4/Zstd) + compact files",
        "rubric_50": "Moderate page/bundle/vector compression",
        "rubric_0": "Uncompressed row/JSON bloat on disk",
    },
    {
        "id": "B4", "l1_id": "L1-B", "weight_pct": 2.5,
        "name": "Cold Open, Zero-Copy Mmap & HTTP Range Pruning",
        "rubric_100": "<1 ms mmap open + footer-first HTTP 206/S3 Range pruning (>50-90% saved)",
        "rubric_50": "Fast local file open or partial S3/Parquet pushdown",
        "rubric_0": "Full-file eager load or slow cold collection reopen",
    },
    {
        "id": "B5", "l1_id": "L1-B", "weight_pct": 2.5,
        "name": "Out-of-Core Disk Spilling & Bounded Streaming Memory",
        "rubric_100": "Mature streaming spill for sort, window, GROUP BY, and joins",
        "rubric_50": "Partial spill (e.g. Agg/Join with materialized output Vec)",
        "rubric_0": "RAM-only; OOMs when working set exceeds memory",
    },
    # L1-C (15.0%): 3.5 + 3.5 + 2.5 + 2.5 + 3.0
    {
        "id": "C1", "l1_id": "L1-C", "weight_pct": 3.5,
        "name": "Unfiltered Vector Latency & Recall@10 (Uniform + Clustered)",
        "rubric_100": "Sub-2 ms @ 1M with >=0.95-1.00 recall across uniform & clustered",
        "rubric_50": "Good clustered ANN or slow exact scan (>20 ms @ 1M)",
        "rubric_0": "No native vector search / extensionless",
    },
    {
        "id": "C2", "l1_id": "L1-C", "weight_pct": 3.5,
        "name": "Pre-Filtered Vector Search & Metadata Filter Speed",
        "rubric_100": "Sub-3 ms filtered @ 1M (or filterable HNSW + payload indexes) at high recall",
        "rubric_50": "SQL/bitmap pre-filter exact (10-70 ms @ 1M)",
        "rubric_0": "Scalar fallback (>500 ms @ 1M) or no vector filter pushdown",
    },
    {
        "id": "C3", "l1_id": "L1-C", "weight_pct": 2.5,
        "name": "Vector Ingest & Index Build Speed",
        "rubric_100": "Fast bulk Arrow ingest + fast quant/HNSW index build at 1M",
        "rubric_50": "Fast quantize OR fast ingest, slower HNSW graph build (>100 s @ 1M)",
        "rubric_0": "No vector index or >900 s ingest at 1M",
    },
    {
        "id": "C4", "l1_id": "L1-C", "weight_pct": 2.5,
        "name": "Quantization Breadth (SQ8/SQ4/BQ1/PQ/RaBitQ) & Sidecars",
        "rubric_100": "SQ+BQ+PQ(+RaBitQ), disk-backed rerank, persisted mmap sidecars",
        "rubric_50": "1-2 quantization modes or in-memory index only",
        "rubric_0": "Raw float32 only or no vector quantization",
    },
    {
        "id": "C5", "l1_id": "L1-C", "weight_pct": 3.0,
        "name": "Hybrid Search (FTS/BM25 + Sparse + Dense + RRF/Fusion)",
        "rubric_100": "Persisted dense + sparse/BM25 + FTS + RRF/DBSF fusion natively",
        "rubric_50": "RAM-only FTS or extension-composed FTS+vector",
        "rubric_0": "No vector or no FTS/BM25 hybrid story",
    },
    # L1-D (15.0%): 3.0 + 3.5 + 3.0 + 3.0 + 2.5
    {
        "id": "D1", "l1_id": "L1-D", "weight_pct": 3.0,
        "name": "Memory Safety & Minimal unsafe / FFI Surface",
        "rubric_100": "Pure Rust with audited/locked minimal unsafe (0 in compute crates)",
        "rubric_50": "Rust core with C/FFI boundaries (e.g. SQLite/C++ deps)",
        "rubric_0": "Large C/C++ memory-unsafe surface (mitigated by fuzzing only)",
    },
    {
        "id": "D2", "l1_id": "L1-D", "weight_pct": 3.5,
        "name": "ACID Transactions, Crash Recovery & Concurrency Integrity",
        "rubric_100": "Full multi-statement ACID, WAL/MVCC, rollback, battle-tested recovery",
        "rubric_50": "Versioned commits / single-table atomic epoch without rollback API",
        "rubric_0": "No transactions or durability guarantees",
    },
    {
        "id": "D3", "l1_id": "L1-D", "weight_pct": 3.0,
        "name": "Bit-Exact Determinism & Reproducibility",
        "rubric_100": "Canonical -0.0/+0.0, thread-count bit-exact folds, exact default oracle",
        "rubric_50": "Deterministic single-node SQL; minor nondeterminism in parallel/order",
        "rubric_0": "Unbounded ordering drift or non-reproducible ANN defaults",
    },
    {
        "id": "D4", "l1_id": "L1-D", "weight_pct": 3.0,
        "name": "Verification Depth (TH3/DST/Fuzz/SLT/Lean/Parity)",
        "rubric_100": "TH3/100% branch cov OR Antithesis DST OR massive SQLLogicTest + continuous fuzz",
        "rubric_50": "Strong parity/red-team/CI locks, smaller external test corpus",
        "rubric_0": "Minimal automated correctness testing",
    },
    {
        "id": "D5", "l1_id": "L1-D", "weight_pct": 2.5,
        "name": "Cryptographic Integrity, Supply-Chain & Input Hardening",
        "rubric_100": "Verify-before-decode SHA-256, CRC32C, zip-bomb/mem caps, SQLi-safe render",
        "rubric_50": "Page checksums, parameterized SQL, active CVE patching",
        "rubric_0": "Weak/missing integrity checksums or unhardened untrusted-input path",
    },
    # L1-E (15.0%): 3.5 + 3.0 + 3.0 + 2.5 + 3.0
    {
        "id": "E1", "l1_id": "L1-E", "weight_pct": 3.5,
        "name": "SQL Dialect Completeness & Type System",
        "rubric_100": "Full ANSI/rich SQL: CTEs, windows, outer joins, NULL, i64, JSON/VARIANT, UDFs",
        "rubric_50": "Substantial SQL subset or DataFrame-first + partial SQL",
        "rubric_0": "Narrow SQL subset (no CTE/window/NULL/i64) or no SQL interface",
    },
    {
        "id": "E2", "l1_id": "L1-E", "weight_pct": 3.0,
        "name": "Interchange & Format Compat (.db, Parquet, Arrow, Iceberg, Vortex)",
        "rubric_100": "Native `.db` OR multi-format lakehouse (Parquet/Arrow/Iceberg/Vortex/70+)",
        "rubric_50": "Parquet + Arrow + CSV/JSONL without native `.db`/Iceberg/Vortex",
        "rubric_0": "Proprietary format only with minimal interchange",
    },
    {
        "id": "E3", "l1_id": "L1-E", "weight_pct": 3.0,
        "name": "Adoption, Maturity & Multi-Language SDKs",
        "rubric_100": "Decade+ or massive production adoption + 5-15+ official SDKs",
        "rubric_50": "Growing niche ecosystem with Rust/Python/JS SDKs",
        "rubric_0": "Very early v0.x niche adoption, minimal external users",
    },
    {
        "id": "E4", "l1_id": "L1-E", "weight_pct": 2.5,
        "name": "Packaging & Registry Completeness (crates.io, PyPI, npm, etc.)",
        "rubric_100": "All flagship packages live & version-synced across primary registries",
        "rubric_50": "Partial registry coverage (e.g. missing wheel or extension packaging)",
        "rubric_0": "Blocked/incomplete (e.g. 6/14 crates blocked, PyPI 404, MCP Registry blocked)",
    },
    {
        "id": "E5", "l1_id": "L1-E", "weight_pct": 3.0,
        "name": "Client-Server, Replication, Clustering & Operability",
        "rubric_100": "Distributed Raft/sharding, HA replication, cloud control plane, backup/vacuum",
        "rubric_50": "Optional server mode (Quack/local HTTP) or object-store serverless scaling",
        "rubric_0": "Embedded single-node only; no replication, clustering, or vacuum/backup",
    },
    # L1-F (15.0%): 3.5 + 3.0 + 3.0 + 3.0 + 2.5
    {
        "id": "F1", "l1_id": "L1-F", "weight_pct": 3.5,
        "name": "WASM / Browser / Edge Binary Footprint",
        "rubric_100": "Sub-10 KiB `no_std` core + <500 KiB full WASM on npm/OPFS/edge",
        "rubric_50": "500 KiB-2 MiB WASM or partial experimental WASM target",
        "rubric_0": "10-30+ MB WASM bundle or no usable browser/edge WASM build",
    },
    {
        "id": "F2", "l1_id": "L1-F", "weight_pct": 3.0,
        "name": "Zero-Daemon Local-First Portability & Cold-Start Embed",
        "rubric_100": "Single static binary, 0 Docker, sub-5 ms cold start, <20 MiB idle RSS",
        "rubric_50": "Embedded library with heavier runtime or multi-second cold open",
        "rubric_0": "Requires external daemon/Docker/cluster (or local mode breaks >20k pts)",
    },
    {
        "id": "F3", "l1_id": "L1-F", "weight_pct": 3.0,
        "name": "Native AI-Agent / MCP Integration & Token Efficiency",
        "rubric_100": "Built-in MCP server, search->execute catalog, frame output avoiding row dumps",
        "rubric_50": "Agent mode / official RAG integrations / strong 3rd-party MCP ecosystem",
        "rubric_0": "No agent/MCP tooling story",
    },
    {
        "id": "F4", "l1_id": "L1-F", "weight_pct": 3.0,
        "name": "Built-In Code Intelligence / Polyglot AST / SCIP Graph",
        "rubric_100": "Built-in polyglot AST+SCIP+SCC+hotspot+blast_radius at <20 MiB RSS",
        "rubric_50": "Generic graph/SQL storage capable of backing external code tools",
        "rubric_0": "No built-in code intelligence or AST/SCIP graph capabilities",
    },
    {
        "id": "F5", "l1_id": "L1-F", "weight_pct": 2.5,
        "name": "Deterministic Verifiable Agent Execution & Sandboxing",
        "rubric_100": "CAP_NONE IR, verify-once handles, fail-closed typed errors, isolation CI guard",
        "rubric_50": "Read-only URI / external-access toggle / strict tenant filter",
        "rubric_0": "Broad un-sandboxed host/extension execution surface",
    },
]

# 4 sensitivity profiles; each sums strictly to 100.0%.
PROFILES: dict[str, dict[str, Any]] = {
    "balanced": {
        "label": "Balanced (Default)",
        "weights": {
            "L1-A": 25.0, "L1-B": 15.0, "L1-C": 15.0,
            "L1-D": 15.0, "L1-E": 15.0, "L1-F": 15.0,
        },
    },
    "embedded_olap": {
        "label": "Embedded OLAP",
        "weights": {
            "L1-A": 35.0, "L1-B": 20.0, "L1-C": 5.0,
            "L1-D": 15.0, "L1-E": 20.0, "L1-F": 5.0,
        },
    },
    "edge_ai_agent": {
        "label": "Edge / AI-Agent MCP",
        "weights": {
            "L1-A": 10.0, "L1-B": 20.0, "L1-C": 15.0,
            "L1-D": 15.0, "L1-E": 10.0, "L1-F": 30.0,
        },
    },
    "vector_search": {
        "label": "Vector Search",
        "weights": {
            "L1-A": 10.0, "L1-B": 15.0, "L1-C": 40.0,
            "L1-D": 10.0, "L1-E": 15.0, "L1-F": 10.0,
        },
    },
}

QDRANT_MODE_COMPARISON: list[dict[str, Any]] = [
    {
        "dimension": "Engine core",
        "local_python": "`qdrant-client 1.21.0` pure-Python/NumPy `LocalCollection` exact scan",
        "rust_server": "Rust Qdrant server (HNSW / PiPNN, SIMD, Raft consensus)",
    },
    {
        "dimension": "10k x 128 filtered (12.5%)",
        "local_python": "76.6 ms L2 / 51.1 ms Cos uniform; 112.6 / 184.0 ms clustered (MEASURED_SAME_HOST)",
        "rust_server": "Not run here (no local binary/Docker image); expected sub-ms-to-few-ms (ESTIMATED_DOC)",
    },
    {
        "dimension": "100k x 128 filtered (12.5%)",
        "local_python": "510.6-651.4 ms/q, 1.38 GiB peak RSS (MEASURED_SAME_HOST; warns >20k pts)",
        "rust_server": "Not run here; filterable HNSW + payload indexes (SPEC_VERIFIED)",
    },
    {
        "dimension": "1M x 128 ingest & query",
        "local_python": "TIMEOUT at 900 s during L2 ingest (MEASURED_SAME_HOST)",
        "rust_server": "Not run here; production-grade scale + SQ/BQ/PQ + sharding (SPEC_VERIFIED)",
    },
    {
        "dimension": "Scorecard policy",
        "local_python": "Explicitly disclosed in footnotes & losses table; never extrapolated to server",
        "rust_server": "Scored via SPEC_VERIFIED / ESTIMATED_DOC only; zero MEASURED_SAME_HOST claims on server",
    },
]

# Short helper for compact cell definitions.
def _c(score: int, ev: str, source: str, rationale: str) -> dict[str, Any]:
    return {
        "score": score,
        "evidence_type": ev,
        "source": source,
        "rationale": rationale,
    }


SRC_CI = "docs/benchmark.json (147635d9, AMD EPYC 7763, 4 vCPU, 1M rows)"
SRC_BC25 = "docs/bench_compare_2026-12-25.md (Linux x86_64 4 vCPU, 1M rows)"
SRC_BC25_JSON = "docs/bench_compare_2026-12-25.json (Linux x86_64 4 vCPU, Q1-Q23/Q9)"
SRC_SCALE = "docs/bench_scale_matrix_2026-12-21.md (Apple M1 Max, 1M/10M/100M)"
SRC_H2H22 = "docs/bench_head2head_2026-12-22.md (Apple M1 Max, Python 3.12, 10k/100k/1M)"
SRC_H2H21 = "docs/bench_head2head_2026-12-21.md (Apple M1 Max, 100k x 128)"
SRC_TRAD = "docs/bench_trading_2026-12-21.md (Apple M1 Max, 1M x 768 + ASOF/OHLCV)"
SRC_DICT = "docs/bench_bundle_dict_364.md (Apple M1 Max, RULB1/RULP2/CRC32C)"
SRC_RANGE = "docs/bench_range_reader_229.md (Apple M1 Max, Parquet 60.2 HTTP 206)"
SRC_SPILL = "docs/bench_spill_420.md (Apple M1 Max, 1M rows disk spill)"
SRC_FEAT = "docs/feature_matrix_sqlite_2026-12-09.md (refreshed 2026-12-24)"
SRC_VIT = "docs/vitals_lock.json (CI-enforced unsafe/deps/anchors)"
SRC_DIST = "docs/distribution_listing_pack.md (crates.io/npm/PyPI status)"
SRC_CHG = "CHANGELOG.md (v0.6.0, 2026-12-28)"
SRC_LIBSQL = "examples/libsql-compare/results_2026-12-18.md (Linux 4 vCPU, 1M rows)"
SRC_OLTP = "examples/sqlite-oltp/results_2026-12-18.md (Linux 4 vCPU, 2k seed + 1.5k ops)"
SRC_GRP = "docs/sqlite_upstream_groupby_2026-12-18.md (SQLite 3.55.0 covering index)"
SRC_MCP = "docs/mcp_codegraph_proof_2026-12-18.md (Darwin arm64, real repos)"
SRC_WASM = "wasm/README.md (refreshed 2026-12-27; @aikitllc/rul-sqlite-wasm@0.5.0)"
SRC_INTEL = "competitor_intel_2026-12-25.md (Q4 2026 intel & HN signals)"
SRC_HON = "docs/benchmarks_honestly.md (claim discipline & caveats)"

SCORES: dict[str, dict[str, dict[str, Any]]] = {
    # ---------------- L1-A: Core Query & Analytical Speed ----------------
    "A1": {
        "rul_sqlite": _c(96, "MEASURED_CI_SNAPSHOT", SRC_CI + " + " + SRC_BC25 + " + " + SRC_SCALE, "1M Q1 0.153 ms, Q2 0.246 ms (0.142 ms Azure); M1 Max 0.117/0.183 ms; ~5.7-6.4x vs DuckDB t4."),
        "sqlite": _c(18, "MEASURED_CI_SNAPSHOT", SRC_CI, "1M Q1 44.62 ms (~292x slower), Q2 35.76 ms (~145x slower) row-store full scan."),
        "duckdb": _c(78, "MEASURED_CI_SNAPSHOT", SRC_CI, "1M memory t4 Q1 0.871 ms, Q2 1.580 ms; Parquet t4 2.17/2.30 ms."),
        "polars": _c(70, "MEASURED_CI_SNAPSHOT", SRC_CI, "1M Parquet t4 Q1 1.861 ms, Q2 1.748 ms (lazy Arrow scan)."),
        "datafusion": _c(68, "ESTIMATED_DOC", SRC_INTEL, "Vectorized Rust/Arrow execution; not benchmarked in CI/same-host matrix."),
        "chdb": _c(80, "ESTIMATED_DOC", SRC_INTEL, "Embedded ClickHouse SIMD kernel; not benchmarked on same host/CI."),
        "lancedb": _c(35, "ESTIMATED_DOC", SRC_H2H22, "Vector/multimodal lakehouse; SQL scan-agg Q1/Q2 not benchmarked."),
        "sqlite_vec": _c(16, "ESTIMATED_DOC", SRC_FEAT, "SQLite C extension; inherits SQLite row-store scan cost."),
        "qdrant": _c(10, "ESTIMATED_DOC", SRC_INTEL, "Vector engine (Rust server / local Python); not an analytical SQL scan engine."),
        "turso_libsql": _c(16, "MEASURED_SAME_HOST", SRC_LIBSQL, "libsql 0.1.11 1M Q1 56.61 ms, Q2 51.20 ms (row-store fork)."),
        "chromadb": _c(8, "ESTIMATED_DOC", SRC_INTEL, "Metadata/vector store (SQLite+HNSW); not a columnar scan-agg engine."),
    },
    "A2": {
        "rul_sqlite": _c(95, "MEASURED_CI_SNAPSHOT", SRC_CI + " + " + SRC_SCALE, "1M Q5 0.759 ms (~4.5x vs DuckDB t4); M1 Max 0.295 ms 4T (direct u8/u32 lanes)."),
        "sqlite": _c(24, "MEASURED_CI_SNAPSHOT", SRC_CI + " + " + SRC_GRP, "Unindexed sorter 312.53 ms, but covering index (category,amount) hits 35.1 ms (SQLite 3.55.0)."),
        "duckdb": _c(76, "MEASURED_CI_SNAPSHOT", SRC_CI, "1M memory t4 Q5 3.413 ms (general hash aggregation); Parquet t4 5.42 ms."),
        "polars": _c(68, "MEASURED_CI_SNAPSHOT", SRC_CI, "1M Parquet t4 Q5 6.032 ms (5.877 ms Azure)."),
        "datafusion": _c(66, "ESTIMATED_DOC", SRC_INTEL, "Strong vectorized Arrow hash aggregation; unmeasured here."),
        "chdb": _c(82, "ESTIMATED_DOC", SRC_INTEL, "ClickHouse specialized group-by hash tables; unmeasured here."),
        "lancedb": _c(32, "ESTIMATED_DOC", SRC_INTEL, "DataFusion-backed queries exist, no Q5 measurement here."),
        "sqlite_vec": _c(16, "ESTIMATED_DOC", SRC_FEAT, "Inherits SQLite row-store GROUP BY latency."),
        "qdrant": _c(12, "ESTIMATED_DOC", SRC_INTEL, "Facet/count APIs only, not general SQL GROUP BY SUM."),
        "turso_libsql": _c(10, "MEASURED_SAME_HOST", SRC_LIBSQL, "libsql 0.1.11 Q5 1,673.4 ms via Python client (weakest measured row)."),
        "chromadb": _c(8, "ESTIMATED_DOC", SRC_INTEL, "No analytical GROUP BY aggregation engine."),
    },
    "A3": {
        "rul_sqlite": _c(62, "MEASURED_SAME_HOST", SRC_SCALE, "Strong 10M-100M narrow in-RAM (8.83/8.27/14.44 ms @ 100M 10T), but loses on wide/multi-TB/ClickBench-scale & distributed queries."),
        "sqlite": _c(14, "MEASURED_SAME_HOST", SRC_SCALE, "100M Q1 3,716 ms, Q2 3,474 ms, Q5 39,759 ms unindexed (1T only)."),
        "duckdb": _c(88, "MEASURED_SAME_HOST", SRC_SCALE, "100M 10T 29.4/35.8/103.5 ms; scales 128-192 vCPU, wide tables & ClickBench."),
        "polars": _c(80, "SPEC_VERIFIED", SRC_INTEL, "Polars 2.0-2.2 streaming engine + Polars Cloud; strong 100M+ ETL."),
        "datafusion": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Modular multi-threaded Arrow engine powering distributed systems (Ballista/Greptime/etc.)."),
        "chdb": _c(94, "SPEC_VERIFIED", SRC_INTEL, "ClickHouse kernel dominates wide-table, ClickBench & TB-scale OLAP."),
        "lancedb": _c(58, "SPEC_VERIFIED", SRC_INTEL, "Scales multimodal vector/table scans on S3/Ray/Spark; not general ClickBench OLAP."),
        "sqlite_vec": _c(12, "ESTIMATED_DOC", SRC_H2H22, "Single-thread C exact scan; degrades sharply above 100k vectors/rows."),
        "qdrant": _c(50, "SPEC_VERIFIED", SRC_INTEL, "Rust server scales horizontally via Raft sharding for billion-vector search, not SQL OLAP."),
        "turso_libsql": _c(20, "SPEC_VERIFIED", SRC_INTEL, "OLTP-first; HN reports ClickBench bugs/speed gaps vs SQLite on Rust rewrite."),
        "chromadb": _c(28, "SPEC_VERIFIED", SRC_INTEL, "Single-node/cloud vector retrieval focus; not wide analytical scale."),
    },
    "A4": {
        "rul_sqlite": _c(24, "MEASURED_SAME_HOST", SRC_OLTP, "LOSES HONESTLY: 1,500 mixed OLTP ops hit 91.61/91.41 ms INSERT/UPDATE vs SQLite 78.19/78.64 ms & 38.55 MB disk (epoch 1,052) vs 36.86 KB (~1,046x bloat); Q3/Q4† are overhead-dominated read-only frame lookups, NOT OLTP."),
        "sqlite": _c(96, "MEASURED_SAME_HOST", SRC_RANGE + " + " + SRC_OLTP, "10.1 us warm B-Tree PK lookup; 36.86 KB on-disk & ~1.2x faster fsynced single-row writes vs rulite L4 (O(log n) in-place ACID)."),
        "duckdb": _c(52, "SPEC_VERIFIED", SRC_INTEL, "Columnar row-group updates improved in 2.0 (+triggers), still OLAP-oriented vs SQLite OLTP."),
        "polars": _c(28, "SPEC_VERIFIED", SRC_INTEL, "DataFrame/batch DML added in 2.2; not built for low-latency row OLTP."),
        "datafusion": _c(22, "SPEC_VERIFIED", SRC_INTEL, "Analytical query library; delegates OLTP storage to TableProvider."),
        "chdb": _c(26, "SPEC_VERIFIED", SRC_INTEL, "MergeTree/append-batch OLAP; weak at single-row point updates."),
        "lancedb": _c(36, "SPEC_VERIFIED", SRC_INTEL, "Append/versioned updates + compaction; oriented around batches/vectors."),
        "sqlite_vec": _c(74, "SPEC_VERIFIED", SRC_FEAT, "Co-resides in SQLite with full SQLite B-Tree PK & OLTP writes (vector updates slower)."),
        "qdrant": _c(58, "SPEC_VERIFIED", SRC_INTEL, "Rust server supports fast point get/upsert by ID with payload updates; local Python slow."),
        "turso_libsql": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Async io_uring + BEGIN CONCURRENT MVCC targets concurrent OLTP writes."),
        "chromadb": _c(48, "SPEC_VERIFIED", SRC_INTEL, "Document/embedding get & upsert API; backed by SQLite metadata."),
    },
    "A5": {
        "rul_sqlite": _c(64, "MEASURED_SAME_HOST", SRC_TRAD + " + " + SRC_BC25_JSON + " + " + SRC_CHG, "Strong ASOF (408-567 M rows/s) & OHLCV (198 M ticks/s) + #466 Q2 prepare (36-83 ms @ 100M); LOSES on Q9 multi-pred AND (8.991 vs 5.879 ms SQLite), one-shot Q2 prepare & multi-way joins."),
        "sqlite": _c(46, "MEASURED_CI_SNAPSHOT", SRC_BC25_JSON, "Beats rul-sqlite on Q9 multi-pred AND (5.879 vs 8.991 ms) & supports general joins, no ASOF."),
        "duckdb": _c(92, "SPEC_VERIFIED", SRC_INTEL, "Fast multi-way hash/ASOF/range joins, window functions, zero threshold-specific prepare."),
        "polars": _c(88, "SPEC_VERIFIED", SRC_INTEL, "First-class ASOF JOIN, rolling windows, expressions & cudf-polars GPU option."),
        "datafusion": _c(80, "SPEC_VERIFIED", SRC_INTEL, "Extensible planner, full join/window suite, custom UDFs & TableProviders."),
        "chdb": _c(86, "SPEC_VERIFIED", SRC_INTEL, "ASOF JOIN, window functions, array/bitmap/sketch analytical functions."),
        "lancedb": _c(40, "SPEC_VERIFIED", SRC_INTEL, "Limited relational join surface compared to SQL OLAP engines."),
        "sqlite_vec": _c(20, "SPEC_VERIFIED", SRC_FEAT, "Vector UDFs only; relational joins fall back to SQLite."),
        "qdrant": _c(18, "SPEC_VERIFIED", SRC_INTEL, "No relational SQL joins or ASOF/OHLCV analytics."),
        "turso_libsql": _c(44, "SPEC_VERIFIED", SRC_INTEL, "SQLite-compatible join planner; no columnar ASOF kernels."),
        "chromadb": _c(15, "SPEC_VERIFIED", SRC_INTEL, "No relational join or analytical kernel surface."),
    },
    # ---------------- L1-B: Memory, Storage & Compression Footprint ----------------
    "B1": {
        "rul_sqlite": _c(90, "MEASURED_SAME_HOST", SRC_SCALE + " + " + SRC_CI, "26.4 MiB peak RSS @ 1M (M1 Max); 42.8 MiB CI (147635d9)."),
        "sqlite": _c(94, "MEASURED_SAME_HOST", SRC_SCALE, "23.4 MiB peak RSS @ 1M (M1 Max) — lowest table RSS across all scales; 43.2 MiB CI."),
        "duckdb": _c(58, "MEASURED_CI_SNAPSHOT", SRC_CI, "114-124 MiB peak RSS @ 1M (includes Python/NumPy/PyArrow baseline)."),
        "polars": _c(56, "MEASURED_CI_SNAPSHOT", SRC_CI, "115-135 MiB peak RSS @ 1M Parquet (Python/Arrow worker process)."),
        "datafusion": _c(64, "ESTIMATED_DOC", SRC_INTEL, "Embeddable Rust crate without Python overhead; Arrow batch pools larger than bare slice."),
        "chdb": _c(42, "ESTIMATED_DOC", SRC_INTEL, "ClickHouse C++ kernel carries materially higher idle/runtime RSS than SQLite/rulite."),
        "lancedb": _c(48, "MEASURED_SAME_HOST", SRC_H2H22, "232.1 MiB peak RSS @ 10k x 128 Python harness (incl. Arrow/Lance runtime)."),
        "sqlite_vec": _c(88, "MEASURED_SAME_HOST", SRC_H2H22, "60.4 MiB peak RSS @ 10k x 128 — lowest vector harness RSS."),
        "qdrant": _c(45, "ESTIMATED_DOC", SRC_H2H22, "Local Python 214 MiB @ 10k; Rust server lighter per-point but runs standalone daemon."),
        "turso_libsql": _c(84, "ESTIMATED_DOC", SRC_LIBSQL, "Embedded SQLite-class RSS footprint (low tens of MiB)."),
        "chromadb": _c(44, "ESTIMATED_DOC", SRC_INTEL, "Rust core + SQLite reduces Python overhead vs v0.x, still heavier than bare C/Rust."),
    },
    "B2": {
        "rul_sqlite": _c(52, "MEASURED_SAME_HOST", SRC_SCALE, "LOSES @ 100M table RSS (2,386 MiB uncompressed 3xf64+u8 vs DuckDB 1,833-2,196 / SQLite 1,717) & 1M vec build RSS (2,037 vs sqlite-vec 543); wins persisted .rulq dirty heap (3.57 MiB on 2.86 GiB .vec)."),
        "sqlite": _c(92, "MEASURED_SAME_HOST", SRC_SCALE, "1,717.4 MiB @ 100M rows — lowest measured RSS at 1M, 10M, and 100M (varint records)."),
        "duckdb": _c(80, "MEASURED_SAME_HOST", SRC_SCALE, "1,833.4 MiB (1T) / 2,195.9 MiB (10T) @ 100M — beats rul-sqlite via row-group compression; 2,641-2,939 MiB @ 1M vec."),
        "polars": _c(74, "ESTIMATED_DOC", SRC_INTEL, "Streaming Arrow + dictionary/chunked execution keeps peak RSS bounded below naive materialization."),
        "datafusion": _c(72, "ESTIMATED_DOC", SRC_INTEL, "Streaming Arrow RecordBatches avoid full-table materialization."),
        "chdb": _c(78, "ESTIMATED_DOC", SRC_INTEL, "Compressed columnar blocks + jemalloc keep large analytical RSS lean."),
        "lancedb": _c(54, "MEASURED_SAME_HOST", SRC_H2H22, "3,061.8 MiB peak RSS @ 1M x 128 build+query in Python harness (higher than rulite 2,036.5 MiB)."),
        "sqlite_vec": _c(90, "MEASURED_SAME_HOST", SRC_H2H22, "543.0 MiB peak RSS @ 1M x 128 — lowest vector RSS across all 3 scales."),
        "qdrant": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Rust server SQ/BQ/PQ cuts RAM 4x-32x + disk-backed vectors (local Python timed out at 1M!)."),
        "turso_libsql": _c(78, "ESTIMATED_DOC", SRC_INTEL, "Row-store varint paging like SQLite; strong RSS profile."),
        "chromadb": _c(50, "ESTIMATED_DOC", SRC_INTEL, "In-memory HNSW graph dominates RAM on large collections."),
    },
    "B3": {
        "rul_sqlite": _c(76, "MEASURED_SAME_HOST", SRC_DICT + " + " + SRC_CI + " + " + SRC_H2H21, "2.92 MiB L4 F1 @ 1M CI; per-tile Raw/Delta/DoubleDelta/Gorilla/LZ4/Zstd + RULB1 zstd (-49.8%..-53.4% @ 4,292-row bundle, 147635d); #470/#472 MT codecs present at 043d599 (not measured in bundle_dict_364). Loses @ 100k vec disk vs LanceDB (66.4 vs 53.4 MB)."),
        "sqlite": _c(48, "MEASURED_CI_SNAPSHOT", SRC_CI, "12.33 MiB .db @ 1M CI (4.2x larger than rulite/DuckDB); no native columnar compression."),
        "duckdb": _c(86, "MEASURED_CI_SNAPSHOT", SRC_CI + " + " + SRC_H2H22, "3.01 MiB .duckdb @ 1M CI; FSST, ALP, bit-packing, dict, RLE, Zstd; 2.20 GB @ 1M vec (both metrics)."),
        "polars": _c(78, "MEASURED_CI_SNAPSHOT", SRC_CI, "Relies on Parquet (6.46 MiB @ 1M CI) / Arrow IPC compression."),
        "datafusion": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Parquet/Vortex/Iceberg ecosystem with FastLanes/ALP/FSST via Vortex provider."),
        "chdb": _c(95, "SPEC_VERIFIED", SRC_INTEL, "Industry-leading MergeTree codecs: Delta, DoubleDelta, Gorilla, T64, LZ4, Zstd, GCD."),
        "lancedb": _c(84, "MEASURED_SAME_HOST", SRC_H2H22, "Smallest 1M x 128 on-disk footprint per metric table: 533.6 MB incl. IVF_PQ (vs rulite 744.0 MB raw+3 sidecars)."),
        "sqlite_vec": _c(46, "MEASURED_SAME_HOST", SRC_H2H22, "1,072.3 MB @ 1M x 128 (both metrics, uncompressed float32 vec0)."),
        "qdrant": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Rust server SQ/BQ/PQ compression (4x-32x); local Python SQLite store was 417 MB @ 100k."),
        "turso_libsql": _c(50, "MEASURED_SAME_HOST", SRC_LIBSQL, "12.33 MiB .db @ 1M (same as SQLite); optional page compression not columnar."),
        "chromadb": _c(52, "SPEC_VERIFIED", SRC_INTEL, "SQLite metadata + HNSW segment files without advanced columnar codecs."),
    },
    "B4": {
        "rul_sqlite": _c(90, "MEASURED_SAME_HOST", SRC_TRAD + " + " + SRC_RANGE + " + " + SRC_DICT, "0.27-0.39 ms cold mmap open on 2.86 GiB 1M x 768 .rulq [bench_trading]; Parquet HTTP 206 51.8%-93.8% bytes saved + PAR1 coalesce (#417) [bench_range_reader]; RULB1 Bloom negative prune 98.3% saved [bench_bundle_dict]."),
        "sqlite": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Fast local file open (in-memory rusqlite bulk load 40.1 ms @ 100k); no native HTTP 206 Parquet/object-store pruning."),
        "duckdb": _c(86, "SPEC_VERIFIED", SRC_INTEL, "2.0 adds async S3/Parquet/CSV I/O (~3x ext.), Vortex ext, HTTP Range pushdown; VSS cold open 72.9 ms @ 1M."),
        "polars": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Lazy Parquet/Iceberg scan pushdown + projection pruning over object storage."),
        "datafusion": _c(82, "SPEC_VERIFIED", SRC_INTEL, "ObjectStore trait + Parquet metadata/page pruning for cloud-native range reads."),
        "chdb": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Reads remote S3 Parquet directly with granule/skip-index pruning."),
        "lancedb": _c(84, "MEASURED_SAME_HOST", SRC_H2H22, "3.61-11.38 ms cold open @ 1M x 128; native S3 zero-copy Lance format."),
        "sqlite_vec": _c(48, "MEASURED_SAME_HOST", SRC_H2H22, "230.15 ms cold open @ 1M x 128 (in-file SQLite scan); no remote Range reader."),
        "qdrant": _c(62, "SPEC_VERIFIED", SRC_INTEL, "Rust server mmap segments & on-disk vectors; local Python cold open 3.3-4.8 s @ 100k."),
        "turso_libsql": _c(66, "SPEC_VERIFIED", SRC_INTEL, "Embedded replica / async io_uring page reads; not Parquet HTTP 206 pruning."),
        "chromadb": _c(50, "ESTIMATED_DOC", SRC_INTEL, "Local segment reload + HNSW load; no Parquet HTTP Range pruning."),
    },
    "B5": {
        "rul_sqlite": _c(56, "MEASURED_SAME_HOST", SRC_SPILL, "#420/#463 disk-spilling HashAgg (-49.6% RSS) & Grace Join (-70.3% RSS) at 1.69-2.07x SSD cost; output Vec stays in RAM; 100M/SQL spill not fully streaming."),
        "sqlite": _c(62, "SPEC_VERIFIED", SRC_INTEL, "Temp-file B-Tree sorter/spooling for large ORDER BY/GROUP BY on disk."),
        "duckdb": _c(94, "SPEC_VERIFIED", SRC_INTEL, "Mature buffer manager & out-of-core spilling across joins, agg, sorts, windows."),
        "polars": _c(92, "SPEC_VERIFIED", SRC_INTEL, "Polars 2.0-2.2 streaming default + disk spill for sorts, windows, group-by & joins (memory grant system)."),
        "datafusion": _c(88, "SPEC_VERIFIED", SRC_INTEL, "MemoryPool + DiskManager spill for external sort, join, and aggregation."),
        "chdb": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Mature external sort/group-by spilling inherited from ClickHouse."),
        "lancedb": _c(66, "SPEC_VERIFIED", SRC_INTEL, "Disk-backed Lance fragments + streaming batches; compaction handles fragmentation."),
        "sqlite_vec": _c(40, "SPEC_VERIFIED", SRC_FEAT, "Relies on SQLite pager; no ANN disk-spill planner."),
        "qdrant": _c(72, "SPEC_VERIFIED", SRC_INTEL, "Rust server supports on-disk payloads/vectors/HNSW with mmap OS paging."),
        "turso_libsql": _c(60, "SPEC_VERIFIED", SRC_INTEL, "Pager-backed disk footprint; not an out-of-core OLAP executor."),
        "chromadb": _c(50, "SPEC_VERIFIED", SRC_INTEL, "Segment paging in Rust core; less mature out-of-core controls than OLAP/Qdrant."),
    },
    # ---------------- L1-C: Vector Search & Hybrid Retrieval ----------------
    "C1": {
        "rul_sqlite": _c(82, "MEASURED_SAME_HOST", SRC_H2H22, "1M uniform L2 sq8 1.696 ms (recall 1.000); 10k clustered HNSW 0.023 ms; 1M clustered sq8 4.61-6.76 ms (1.000) & HNSW ef=64 0.562-0.828 ms (0.744-0.769 vs DuckDB ef=200 0.919-0.931). Honest: misses rubric-100 sub-2 ms & >=0.95 across both; bq1/sq4 drop recall on clustered 1M."),
        "sqlite": _c(5, "SPEC_VERIFIED", SRC_FEAT, "No built-in vector similarity search in core SQLite (requires extension like sqlite-vec)."),
        "duckdb": _c(72, "MEASURED_SAME_HOST", SRC_H2H22, "VSS 1M clustered HNSW ef=200 hits 0.919-0.931 recall @ 2.50-2.99 ms; uniform collapses to 0.05-0.26 recall."),
        "polars": _c(10, "ESTIMATED_DOC", SRC_INTEL, "No built-in ANN index; manual array math only."),
        "datafusion": _c(35, "SPEC_VERIFIED", SRC_INTEL, "No core ANN index; downstream engines (LanceDB/Hotdata) add USearch/Lance."),
        "chdb": _c(58, "SPEC_VERIFIED", SRC_INTEL, "Array(Float32) cosineDistance/L2Distance + experimental HNSW/vector skip indexes; unmeasured here."),
        "lancedb": _c(68, "MEASURED_SAME_HOST", SRC_H2H22, "1M flat exact 50.5-122.0 ms; IVF_PQ fast (1.7-7.7 ms) but recall drops to 0.13-0.51 at tested params."),
        "sqlite_vec": _c(38, "MEASURED_SAME_HOST", SRC_H2H22, "Exact recall 1.000, but 1M vec0 unfiltered takes 133.5-254.4 ms/q."),
        "qdrant": _c(88, "ESTIMATED_DOC", SRC_INTEL, "Rust server HNSW/PiPNN achieves sub-ms-to-few-ms high recall (NOT measured here; local Python timed out at 1M!)."),
        "turso_libsql": _c(46, "SPEC_VERIFIED", SRC_INTEL, "Built-in vector/DiskANN-style SQL support in Turso/libSQL ecosystem; unmeasured at 1M."),
        "chromadb": _c(72, "ESTIMATED_DOC", SRC_INTEL, "Rust-backed HNSW delivers fast clustered ANN; unmeasured on same host."),
    },
    "C2": {
        "rul_sqlite": _c(92, "MEASURED_SAME_HOST", SRC_H2H22 + " + " + SRC_H2H21, "1M uniform filtered 2.41 ms L2 / 2.25 ms Cos (recall 1.000); 100k hot 0-alloc 0.183-0.210 ms (~288-323x vs sqlite-vec in h2h21)."),
        "sqlite": _c(5, "SPEC_VERIFIED", SRC_FEAT, "No native vector search or vector pre-filtering."),
        "duckdb": _c(58, "MEASURED_SAME_HOST", SRC_H2H22, "VSS SQL pre-filter exact: 26.4-34.4 ms @ 1M (recall 1.000); 14.0-17.6 ms @ 100k."),
        "polars": _c(10, "ESTIMATED_DOC", SRC_INTEL, "No built-in pre-filtered ANN index."),
        "datafusion": _c(35, "SPEC_VERIFIED", SRC_INTEL, "Predicate pushdown exists; no core vector index to pre-filter."),
        "chdb": _c(52, "SPEC_VERIFIED", SRC_INTEL, "SQL WHERE + vector distance / granule pruning; unmeasured here."),
        "lancedb": _c(64, "MEASURED_SAME_HOST", SRC_H2H22, "1M prefilter flat 62.5-112.3 ms; IVF_PQ 12.0 ms @ 0.18-0.34 recall (prefilter=True)."),
        "sqlite_vec": _c(18, "MEASURED_SAME_HOST", SRC_H2H22, "vec0 lacks arbitrary pre-filter; scalar fallback 718-921 ms @ 1M (246-397 ms @ 100k)."),
        "qdrant": _c(94, "SPEC_VERIFIED", SRC_INTEL, "Rust server filterable HNSW + keyword/int/geo/tenant payload indexes (local Python was 511-651 ms @ 100k!)."),
        "turso_libsql": _c(40, "ESTIMATED_DOC", SRC_INTEL, "SQL WHERE + core vector index; no 1M filtered benchmark here."),
        "chromadb": _c(66, "SPEC_VERIFIED", SRC_INTEL, "Metadata `where` filtering with Rust core + SQLite; unmeasured @ 1M here."),
    },
    "C3": {
        "rul_sqlite": _c(74, "MEASURED_SAME_HOST", SRC_H2H22 + " + " + SRC_H2H21, "WINS quantize+persist (0.95-1.03 s for all 3 codecs @ 1M); LOSES bulk Arrow ingest vs LanceDB (0.185-0.237 vs 0.040-0.112 s @ 100k) & 1M clustered HNSW build (139.5-186.5 s vs DuckDB 94.3-146.7 s)."),
        "sqlite": _c(5, "SPEC_VERIFIED", SRC_FEAT, "No vector index."),
        "duckdb": _c(68, "MEASURED_SAME_HOST", SRC_H2H22, "Fast 1M ingest (0.77-1.45 s) & faster 1M clustered HNSW (94.3/146.7 s C++ USearch), uniform HNSW 182-192 s."),
        "polars": _c(10, "ESTIMATED_DOC", SRC_INTEL, "No vector index build."),
        "datafusion": _c(25, "ESTIMATED_DOC", SRC_INTEL, "No core vector index build."),
        "chdb": _c(54, "ESTIMATED_DOC", SRC_INTEL, "Fast bulk ingest, slower/experimental vector graph build."),
        "lancedb": _c(88, "MEASURED_SAME_HOST", SRC_H2H21 + " + " + SRC_H2H22, "Fastest bulk Arrow ingest: 0.040-0.112 s @ 100k (h2h21; 0.130/0.979 s h2h22), 1.30-1.82 s @ 1M (h2h22); IVF_PQ build 11.0-16.9 s @ 1M."),
        "sqlite_vec": _c(52, "MEASURED_SAME_HOST", SRC_H2H22, "0 s index build (flat vec0); 6.69-6.84 s ingest @ 1M."),
        "qdrant": _c(80, "SPEC_VERIFIED", SRC_INTEL, "Rust server PiPNN/effort controls cut HNSW build times sharply; local Python TIMED OUT at 900 s on 1M ingest."),
        "turso_libsql": _c(42, "ESTIMATED_DOC", SRC_INTEL, "No measured 1M ingest/build here."),
        "chromadb": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Rust rewrite yielded 3x-5x faster writes vs legacy Python Chroma."),
    },
    "C4": {
        "rul_sqlite": _c(76, "MEASURED_SAME_HOST", SRC_H2H22 + " + " + SRC_H2H21, "SQ8, SQ4, BQ1 + persisted .rulq/.rulh mmap sidecars (100k SQ8-only h2h21: 0 B L2 / 12.2 KiB Cos dirty heap; 1M h2h22: 512 B L2 / 367 KiB Cos sidecar heap); lacks PQ/RaBitQ."),
        "sqlite": _c(5, "SPEC_VERIFIED", SRC_FEAT, "No built-in vector quantization."),
        "duckdb": _c(48, "SPEC_VERIFIED", SRC_INTEL, "VSS HNSW float32; quantization breadth narrower than Qdrant/LanceDB."),
        "polars": _c(10, "ESTIMATED_DOC", SRC_INTEL, "No vector quantization sidecars."),
        "datafusion": _c(25, "SPEC_VERIFIED", SRC_INTEL, "Delegates vector encoding to storage provider (e.g. Lance)."),
        "chdb": _c(58, "SPEC_VERIFIED", SRC_INTEL, "ClickHouse supports quantized vector codecs/binary quantization (emerging)."),
        "lancedb": _c(92, "SPEC_VERIFIED", SRC_INTEL, "IVF_PQ, SQ, BQ, and RaBitQ quantization directly in open Lance format."),
        "sqlite_vec": _c(44, "SPEC_VERIFIED", SRC_INTEL, "Supports int8/binary quantization storage modes in vec0, no mmap ANN sidecar."),
        "qdrant": _c(94, "SPEC_VERIFIED", SRC_INTEL, "SQ, BQ, PQ with RAM-quantized + disk-exact reranking & mmap segments."),
        "turso_libsql": _c(46, "SPEC_VERIFIED", SRC_INTEL, "DiskANN/compressed vector types in Turso line; narrower than Qdrant/LanceDB."),
        "chromadb": _c(56, "SPEC_VERIFIED", SRC_INTEL, "HNSW with evolving compression in Rust core; narrower than Qdrant/LanceDB."),
    },
    "C5": {
        "rul_sqlite": _c(58, "SPEC_VERIFIED", SRC_FEAT, "F9 RAM-only token inverted index (not persisted in snapshots!) + doc RRF; trails Qdrant/LanceDB persisted BM25+sparse."),
        "sqlite": _c(56, "SPEC_VERIFIED", SRC_FEAT, "World-class persisted FTS5 (BM25), but requires extension (sqlite-vec) for hybrid vector."),
        "duckdb": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Persisted FTS extension + VSS extension composable in SQL."),
        "polars": _c(16, "ESTIMATED_DOC", SRC_INTEL, "String ops only; no FTS/BM25 inverted index or sparse+dense fusion."),
        "datafusion": _c(32, "ESTIMATED_DOC", SRC_INTEL, "Requires external FTS/vector providers."),
        "chdb": _c(60, "SPEC_VERIFIED", SRC_INTEL, "Full-text inverted indexes + vector distance + SQL scoring."),
        "lancedb": _c(88, "SPEC_VERIFIED", SRC_INTEL, "Native persisted FTS (BM25) + vector + RRFReranker hybrid search."),
        "sqlite_vec": _c(52, "SPEC_VERIFIED", SRC_INTEL, "Commonly composed with SQLite FTS5 + RRF in SQL CTEs (no built-in fusion API)."),
        "qdrant": _c(95, "SPEC_VERIFIED", SRC_INTEL, "Best-in-class native dense + sparse (BM25/SPLADE) + prefetch + RRF/DBSF fusion."),
        "turso_libsql": _c(62, "SPEC_VERIFIED", SRC_INTEL, "Turso Rust engine adds tantivy FTS alongside built-in vector search."),
        "chromadb": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Dense + document/regex/FTS filtering + hybrid search APIs in Rust core."),
    },
    # ---------------- L1-D: Safety, Determinism, Verification & Testing ----------------
    "D1": {
        "rul_sqlite": _c(94, "SPEC_VERIFIED", SRC_VIT, "CI-locked unsafe_budget: 0 unsafe in kernels/frames/index/vec/engine/sql/codegraph/mcp; mmap.rs=1, codec.rs=12."),
        "sqlite": _c(46, "SPEC_VERIFIED", SRC_INTEL, "C codebase (memory-unsafe language, heavily mitigated by fuzzing/TH3/3.55.0 AI bugfixes)."),
        "duckdb": _c(52, "SPEC_VERIFIED", SRC_INTEL, "C++ core with modern smart pointers & sanitizers, still non-memory-safe."),
        "polars": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Rust core with selective Arrow/SIMD unsafe blocks."),
        "datafusion": _c(84, "SPEC_VERIFIED", SRC_INTEL, "Pure Rust core atop Apache Arrow (small audited unsafe core in Arrow)."),
        "chdb": _c(48, "SPEC_VERIFIED", SRC_INTEL, "Large C++ ClickHouse kernel with Python C-API bridge."),
        "lancedb": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Rust/Arrow core with PyO3/Node FFI."),
        "sqlite_vec": _c(44, "SPEC_VERIFIED", SRC_INTEL, "Small zero-dep C extension (minimal code reduces attack surface, still C)."),
        "qdrant": _c(84, "SPEC_VERIFIED", SRC_INTEL, "Memory-safe Rust server with zero GC pauses."),
        "turso_libsql": _c(76, "SPEC_VERIFIED", SRC_INTEL, "libSQL is C fork; new Turso/Limbo rewrite is memory-safe Rust."),
        "chromadb": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Rust core reduces memory/GIL risks, still wraps C SQLite metadata."),
    },
    "D2": {
        "rul_sqlite": _c(36, "SPEC_VERIFIED", SRC_FEAT, "LOSES SEVERELY: immutable epoch commits, 1 writer/table, NO rollback/abort API, NO WAL, snapshot-rebuild UPDATE/DELETE."),
        "sqlite": _c(96, "SPEC_VERIFIED", SRC_FEAT, "Gold-standard ACID, WAL, savepoints, rollback, fsync, multi-decade crash safety."),
        "duckdb": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Full single-file ACID MVCC transactions & WAL."),
        "polars": _c(40, "SPEC_VERIFIED", SRC_INTEL, "DataFrame/DML on files or Iceberg; not a general ACID OLTP store."),
        "datafusion": _c(34, "SPEC_VERIFIED", SRC_INTEL, "Query engine only; ACID depends on Delta/Iceberg TableProvider."),
        "chdb": _c(54, "SPEC_VERIFIED", SRC_INTEL, "Atomic MergeTree parts; not full multi-row ACID OLTP transactions."),
        "lancedb": _c(72, "SPEC_VERIFIED", SRC_INTEL, "ACID versioned commits & time-travel directly on Lance/S3."),
        "sqlite_vec": _c(88, "SPEC_VERIFIED", SRC_FEAT, "Inherits full SQLite ACID transactions and WAL for vector+relational rows."),
        "qdrant": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Rust server WAL, snapshots, Raft replication; not multi-statement relational ACID."),
        "turso_libsql": _c(88, "SPEC_VERIFIED", SRC_INTEL, "ACID + WAL + BEGIN CONCURRENT MVCC multi-writer in Rust rewrite."),
        "chromadb": _c(64, "SPEC_VERIFIED", SRC_INTEL, "SQLite-backed metadata ACID; segment sync weaker than full RDBMS."),
    },
    "D3": {
        "rul_sqlite": _c(94, "SPEC_VERIFIED", SRC_H2H21, "Bit-exact 1T==4T==8T==10T reductions & wave-parallel HNSW, -0.0==+0.0, exact default vector oracle, eq_oracle gated."),
        "sqlite": _c(86, "SPEC_VERIFIED", SRC_INTEL, "Deterministic single-threaded execution; strict round(-0.0) discipline (3.55.0)."),
        "duckdb": _c(72, "SPEC_VERIFIED", SRC_INTEL, "Deterministic SQL semantics; parallel floating-point/HNSW order may vary."),
        "polars": _c(60, "SPEC_VERIFIED", SRC_INTEL, "Polars 2.0+ streaming drops row order on joins/group-bys unless maintain_order=True."),
        "datafusion": _c(70, "SPEC_VERIFIED", SRC_INTEL, "Deterministic Arrow plans; unordered parallel hash outputs by default."),
        "chdb": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Parallel MergeTree execution; ORDER BY required for deterministic ties."),
        "lancedb": _c(66, "SPEC_VERIFIED", SRC_INTEL, "Exact flat scan deterministic; IVF_PQ approximate & training-sensitive."),
        "sqlite_vec": _c(80, "SPEC_VERIFIED", SRC_H2H22, "Deterministic exact vec0 KNN matching SQLite ordering."),
        "qdrant": _c(62, "SPEC_VERIFIED", SRC_INTEL, "ANN HNSW/PiPNN non-exact by default; exact flag available."),
        "turso_libsql": _c(82, "SPEC_VERIFIED", SRC_INTEL, "SQLite-aligned semantics; DST enforces deterministic simulator replay."),
        "chromadb": _c(58, "SPEC_VERIFIED", SRC_INTEL, "ANN HNSW approximate; no bit-exact multi-thread invariant."),
    },
    "D4": {
        "rul_sqlite": _c(68, "SPEC_VERIFIED", SRC_FEAT, "228-stmt SQL parity, 53 seed SLT (NO upstream SLT corpus claimed!), C99 oracle, red-team, vitals_lock.json. Honest: Lean 4 kernel check [SKIP] locally (0 sorry static only)."),
        "sqlite": _c(98, "SPEC_VERIFIED", SRC_INTEL, "TH3 (100% branch cov), billions of fuzz cases, AI fuzzing fixes in 3.55.0 — unmatched."),
        "duckdb": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Millions of SQLLogicTest queries, continuous fuzzing, rigorous optimizer checks."),
        "polars": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Huge property/hypothesis + integration test suite across Python & Rust."),
        "datafusion": _c(86, "SPEC_VERIFIED", SRC_INTEL, "Extensive sqllogictest suite (`.slt`), fuzzing, Apache ASF review gates."),
        "chdb": _c(84, "SPEC_VERIFIED", SRC_INTEL, "Inherits ClickHouse massive stateless/stateful SQL & fuzzing suites."),
        "lancedb": _c(70, "SPEC_VERIFIED", SRC_INTEL, "Rust/Python integration & recall test suites; smaller than SQLite/DuckDB."),
        "sqlite_vec": _c(62, "SPEC_VERIFIED", SRC_INTEL, "Focused C unit + Python test suite; benefits from SQLite core testing."),
        "qdrant": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Comprehensive Rust unit, consensus/chaos & ann-benchmarks CI tests."),
        "turso_libsql": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Partnered with Antithesis DST + custom syscall simulator for fault injection."),
        "chromadb": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Growing Rust/Python property & integration tests."),
    },
    "D5": {
        "rul_sqlite": _c(92, "SPEC_VERIFIED", SRC_DICT, "Mandatory SHA-256 verify-before-decode on RULB1, Castagnoli CRC32C, 256 MiB zip-bomb cap, sql_render SQLi-immune, rusqlite isolation guard."),
        "sqlite": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Optional page checksum VFS, parameterized bindings, rapid CVE fixes (3.55.0)."),
        "duckdb": _c(80, "SPEC_VERIFIED", SRC_INTEL, "Block checksums, parameterized SQL, external-access controls, signed extensions."),
        "polars": _c(72, "SPEC_VERIFIED", SRC_INTEL, "Rust safe parsing + Apache Arrow bounds checks; no bundle SHA-256-before-decode."),
        "datafusion": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Apache ASF governance, parameterized SQL, Rust bounds safety."),
        "chdb": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Checksums per MergeTree block, mature ClickHouse security track record."),
        "lancedb": _c(72, "SPEC_VERIFIED", SRC_INTEL, "Immutable manifest versions + Arrow validation; fewer cryptographic bundle proofs."),
        "sqlite_vec": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Minimal zero-dep C surface + SQLite bound parameters."),
        "qdrant": _c(82, "SPEC_VERIFIED", SRC_INTEL, "API key/RBAC/TLS, strict tenant isolation (`require_tenant_filter`), snapshots."),
        "turso_libsql": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Experimental encryption-at-rest layer + SQLite security posture."),
        "chromadb": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Auth/tenant options on server; standard OSS supply chain."),
    },
    # ---------------- L1-E: Ecosystem, SQL/Interchange & Operability ----------------
    "E1": {
        "rul_sqlite": _c(24, "SPEC_VERIFIED", SRC_FEAT, "LOSES MASSIVELY: f64+dict TEXT+f32 vec; NO native runtime i64/NULL/BLOB, NO CTE/subquery/window/outer-join/OR/LIKE/HAVING/IS NULL/scalar funcs/triggers/views."),
        "sqlite": _c(88, "SPEC_VERIFIED", SRC_FEAT, "Complete OLTP SQL: CTEs, windows, triggers, JSON, FTS5, NULL/BLOB/i64, strict tables."),
        "duckdb": _c(98, "SPEC_VERIFIED", SRC_INTEL, "Gold-standard analytical SQL: recursive CTEs (~90x in 2.0), windows, ASOF, VARIANT, triggers, macros."),
        "polars": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Strong DataFrame API + expanding SQL (2.2 adds INSERT/UPDATE/DELETE/COPY, WITH RECURSIVE, ASOF, PIVOT)."),
        "datafusion": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Rich PostgreSQL-flavored analytical SQL, windows, CTEs, ExprPlanner, UDFs."),
        "chdb": _c(96, "SPEC_VERIFIED", SRC_INTEL, "Full ClickHouse SQL: massive function library, arrays/maps/tuples, windows, CTEs."),
        "lancedb": _c(46, "SPEC_VERIFIED", SRC_INTEL, "Vector/search builder + SQL WHERE subset; richer DataFusion integration emerging."),
        "sqlite_vec": _c(68, "SPEC_VERIFIED", SRC_FEAT, "Full SQLite SQL around vec0 virtual tables (pre-filter limitations remain)."),
        "qdrant": _c(32, "SPEC_VERIFIED", SRC_INTEL, "JSON Query/Filter DSL (not SQL), rich nested payload types."),
        "turso_libsql": _c(84, "SPEC_VERIFIED", SRC_INTEL, "High SQLite dialect compat + experimental Postgres frontend in Turso Rust."),
        "chromadb": _c(28, "SPEC_VERIFIED", SRC_INTEL, "Metadata `where` dict DSL (no SQL)."),
    },
    "E2": {
        "rul_sqlite": _c(54, "SPEC_VERIFIED", SRC_FEAT, "Parquet 60.2, Arrow IPC, CSV/TSV (SafeInt53/U256/FSB), JSONL, RULB1; LOSES on NO native `.db` runtime compat (import-sqlite bulk only), no Iceberg/Vortex/DuckLake."),
        "sqlite": _c(82, "SPEC_VERIFIED", SRC_FEAT, "Universal `.db` format (billions of files); lacks native Parquet/Arrow/Iceberg core."),
        "duckdb": _c(98, "SPEC_VERIFIED", SRC_INTEL, "Parquet, Arrow, Iceberg, Delta, DuckLake, Vortex, CSV/JSON + direct SQLite `.db` attach!"),
        "polars": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Arrow-native; Parquet, Iceberg (2.2), Delta, CSV, JSON, Avro, Excel."),
        "datafusion": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Arrow-native; Parquet, CSV, JSON, Avro + Iceberg/Delta/Vortex providers."),
        "chdb": _c(94, "SPEC_VERIFIED", SRC_INTEL, "70+ formats (Parquet, ORC, Arrow, CSV, JSON, SQLite, S3, DuckDB/Iceberg)."),
        "lancedb": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Open Lance columnar format, zero-copy Arrow, Pandas/Polars/DuckDB interop."),
        "sqlite_vec": _c(66, "SPEC_VERIFIED", SRC_FEAT, "Lives inside standard `.sqlite` `.db` files; no Parquet/Arrow core."),
        "qdrant": _c(46, "SPEC_VERIFIED", SRC_INTEL, "Snapshot/REST/gRPC JSON/Protobuf; not a Parquet/Arrow/SQLite lakehouse reader."),
        "turso_libsql": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Native SQLite `.db` format compatibility."),
        "chromadb": _c(42, "SPEC_VERIFIED", SRC_INTEL, "Custom collection API over SQLite+segments; limited analytical format interop."),
    },
    "E3": {
        "rul_sqlite": _c(12, "SPEC_VERIFIED", SRC_DIST, "LOSES CATASTROPHICALLY: v0.6.0 early project, tiny external user base, 1 primary org."),
        "sqlite": _c(100, "SPEC_VERIFIED", SRC_INTEL, "Most deployed database in history; universal language bindings & tooling."),
        "duckdb": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Massive OLAP adoption across Python/R/Rust/JS/Go/Java; DuckDB 2.0 LTS."),
        "polars": _c(86, "SPEC_VERIFIED", SRC_INTEL, "Dominant Rust/Python DataFrame (Polars 2.0 HN 472 pts), strong quant/DS base."),
        "datafusion": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Apache Foundation cornerstone powering dozens of commercial/OSS DBs."),
        "chdb": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Backed by ClickHouse Inc., strong Python/C/Go embedded growth."),
        "lancedb": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Widely adopted multimodal AI/RAG lakehouse; Python/JS/Rust SDKs."),
        "sqlite_vec": _c(62, "SPEC_VERIFIED", SRC_INTEL, "Popular lightweight SQLite vector extension across hobby/local-first apps."),
        "qdrant": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Major production vector DB; broad official SDKs (Rust/Python/JS/Go/.NET/Java)."),
        "turso_libsql": _c(70, "SPEC_VERIFIED", SRC_INTEL, "Large SQLite-edge developer base; acquired by Supabase (2026-10-02)."),
        "chromadb": _c(80, "SPEC_VERIFIED", SRC_INTEL, "Huge LangChain/LlamaIndex/AI prototyping adoption; Python/JS/Rust."),
    },
    "E4": {
        "rul_sqlite": _c(28, "SPEC_VERIFIED", SRC_DIST + " + " + SRC_WASM, "LOSES HARD: only 8/14 crates on crates.io (6/14 blocked by upstream `rul 0.1.0`!), PyPI `rulite-vec` HTTP 404, MCP Registry blocked. Only npm `@aikitllc/rul-sqlite-wasm` (0.5.0 in wasm/README.md vs 0.4.0 in distribution_listing_pack.md) & GH Releases live."),
        "sqlite": _c(98, "SPEC_VERIFIED", SRC_INTEL, "Ships in stdlib (Python/OS/browsers), crates.io (`rusqlite`), npm, Maven, NuGet."),
        "duckdb": _c(94, "SPEC_VERIFIED", SRC_INTEL, "Live & synced on PyPI, npm, crates.io, CRAN, Maven, Go, C/C++, CLI."),
        "polars": _c(92, "SPEC_VERIFIED", SRC_INTEL, "Live on PyPI, crates.io, npm (Node), R, prebuilt wheels across platforms."),
        "datafusion": _c(88, "SPEC_VERIFIED", SRC_INTEL, "All crates live on crates.io + `datafusion` on PyPI."),
        "chdb": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Live on PyPI, Go, Node, C bindings; large binary wheels."),
        "lancedb": _c(86, "SPEC_VERIFIED", SRC_INTEL, "Live on PyPI, npm, crates.io (`lancedb`)."),
        "sqlite_vec": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Live on PyPI, npm, RubyGems, Go, loadable binaries; modest crate integration."),
        "qdrant": _c(90, "SPEC_VERIFIED", SRC_INTEL, "Docker, crates.io (`qdrant-client`), PyPI, npm, Go, Java, .NET, Cloud."),
        "turso_libsql": _c(82, "SPEC_VERIFIED", SRC_INTEL, "crates.io, PyPI (`libsql`), npm, Go, .NET."),
        "chromadb": _c(84, "SPEC_VERIFIED", SRC_INTEL, "PyPI, npm, Rust client/core, Docker, Cloud."),
    },
    "E5": {
        "rul_sqlite": _c(16, "SPEC_VERIFIED", SRC_FEAT, "LOSES SEVERELY: single-node embedded only; NO server clustering, NO Raft, NO replication, NO backup/vacuum/incremental blob I/O, NO cloud control plane."),
        "sqlite": _c(54, "SPEC_VERIFIED", SRC_FEAT, "Single-node by design; strong backup/VACUUM/incremental BLOB I/O (+Litestream ecosystem)."),
        "duckdb": _c(74, "SPEC_VERIFIED", SRC_INTEL, "2.0 introduces client-server Quack (`CALL quack_serve`, `CONNECT`/`ATTACH`), DuckLake, MotherDuck."),
        "polars": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Embedded + Polars Cloud distributed execution & GPU."),
        "datafusion": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Embedded library designed as core for distributed engines (Ballista/Comet/etc.)."),
        "chdb": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Embedded chDB seamlessly targets ClickHouse Server/Cloud clustering & replication."),
        "lancedb": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Serverless S3/GCS, compaction, time-travel, enterprise distributed search/cloud."),
        "sqlite_vec": _c(40, "SPEC_VERIFIED", SRC_FEAT, "Single-node SQLite extension; inherits backup/VACUUM but no clustering."),
        "qdrant": _c(94, "SPEC_VERIFIED", SRC_INTEL, "Rust server Raft consensus, sharding, replication, dynamic resharding, multi-tenancy, Cloud."),
        "turso_libsql": _c(86, "SPEC_VERIFIED", SRC_INTEL, "Hrana HTTP/WS, embedded replicas, Turso Cloud (now Supabase-backed)."),
        "chromadb": _c(70, "SPEC_VERIFIED", SRC_INTEL, "Embedded + client/server Docker + Chroma Cloud."),
    },
    # ---------------- L1-F: Edge/WASM, Code Intelligence & AI-Agent Readiness ----------------
    "F1": {
        "rul_sqlite": _c(96, "MEASURED_SAME_HOST", SRC_WASM + " + " + SRC_HON, "`wasm/lite` no_std C-ABI is 2,801 B raw / 2,188 B gz; `pkg-web` 381,372 B raw / 128,219 B gz, `pkg-vec-web` 426,723 B raw (measured 2026-12-24); npm 0.5.0 per wasm/README (0.4.0 in older listing pack); no L4 store in browser yet."),
        "sqlite": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Official `@sqlite.org/sqlite-wasm` ~500-900 KB raw (~150-400 KB gz) + mature OPFS."),
        "duckdb": _c(36, "SPEC_VERIFIED", SRC_INTEL, "DuckDB-WASM is ~10-30+ MB raw (9-15+ MB compressed w/ extensions)."),
        "polars": _c(24, "ESTIMATED_DOC", SRC_INTEL, "No tiny browser/edge WASM distribution matching SQLite/rul-sqlite."),
        "datafusion": _c(38, "SPEC_VERIFIED", SRC_INTEL, "Compiles to WASM (community playgrounds), multi-MB footprint."),
        "chdb": _c(28, "SPEC_VERIFIED", SRC_INTEL, "`chdb-wasm` runs ClickHouse in browser via SharedArrayBuffer, very heavy bundle."),
        "lancedb": _c(26, "ESTIMATED_DOC", SRC_INTEL, "Node/Python/Rust native focus; no tiny edge browser WASM core."),
        "sqlite_vec": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Small C extension compiles alongside sqlite-wasm (~hundreds KB combined)."),
        "qdrant": _c(18, "ESTIMATED_DOC", SRC_INTEL, "Server/container architecture; no browser WASM runtime."),
        "turso_libsql": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Turso Rust targets WASM/browser/edge runtimes cleanly."),
        "chromadb": _c(54, "SPEC_VERIFIED", SRC_INTEL, "Rust core targets WASM + OPFS client-side RAG; heavier than 2.8 KB lite."),
    },
    "F2": {
        "rul_sqlite": _c(95, "MEASURED_SAME_HOST", SRC_MCP + " + " + SRC_TRAD + " + " + SRC_INTEL, "Single static binary, 0 Docker; `graph_load` 1.50-5.59 ms [mcp_codegraph_proof], `RULQ1` 1M x 768 cold mmap 0.27-0.39 ms [bench_trading]; 4.5-17.5 MiB codegraph RSS cited in competitor_intel (not in mcp_codegraph_proof)."),
        "sqlite": _c(96, "SPEC_VERIFIED", SRC_INTEL, "Ubiquitous zero-daemon single-file embed, instant open."),
        "duckdb": _c(82, "SPEC_VERIFIED", SRC_INTEL, "Single embedded library, zero Docker; heavier binary/extensions than SQLite/rulite."),
        "polars": _c(74, "SPEC_VERIFIED", SRC_INTEL, "In-process Python/Rust library, zero daemon; larger wheel & runtime baseline."),
        "datafusion": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Pure Rust library crate, zero daemon."),
        "chdb": _c(64, "SPEC_VERIFIED", SRC_INTEL, "In-process ClickHouse without daemon, but very heavy binary footprint."),
        "lancedb": _c(78, "SPEC_VERIFIED", SRC_INTEL, "Embedded serverless library, zero daemon, fast cold open (3.6-11.4 ms @ 1M)."),
        "sqlite_vec": _c(84, "SPEC_VERIFIED", SRC_INTEL, "Zero-dep loadable C extension inside local SQLite."),
        "qdrant": _c(32, "SPEC_VERIFIED", SRC_INTEL + " + " + SRC_H2H22, "Rust server requires daemon/Docker (unmeasured locally); local Python warns >20k pts & timed out at 900 s @ 1M (measured in h2h22)."),
        "turso_libsql": _c(84, "SPEC_VERIFIED", SRC_INTEL, "Local-first file embed, zero daemon, async Rust core."),
        "chromadb": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Local embedded PersistentClient (Rust+SQLite), no Docker required for small-mid apps."),
    },
    "F3": {
        "rul_sqlite": _c(92, "MEASURED_SAME_HOST", SRC_MCP, "Built-in `rulite-mcp` stdio JSON-RPC (search->execute frames); 96.5-99.4% token reduction & 32.8-47.1x speedup vs naive grep."),
        "sqlite": _c(64, "SPEC_VERIFIED", SRC_INTEL, "No official core MCP, but massive 3rd-party MCP server ecosystem."),
        "duckdb": _c(72, "SPEC_VERIFIED", SRC_INTEL, "DuckDB 2.0 adds agent mode + popular community MCP/Text-to-SQL integrations."),
        "polars": _c(38, "ESTIMATED_DOC", SRC_INTEL, "Used inside Python agent code; no native MCP server."),
        "datafusion": _c(32, "ESTIMATED_DOC", SRC_INTEL, "Engine building block; no native MCP server."),
        "chdb": _c(58, "SPEC_VERIFIED", SRC_INTEL, "Positioned for local AI agent memory combining SQL+vector+FTS."),
        "lancedb": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Widely integrated in LangChain/LlamaIndex/agent memory & multimodal RAG."),
        "sqlite_vec": _c(58, "SPEC_VERIFIED", SRC_INTEL, "Popular embedded RAG/agent-memory building block."),
        "qdrant": _c(76, "SPEC_VERIFIED", SRC_INTEL, "Official `mcp-server-qdrant` + broad production RAG/agent memory adoption."),
        "turso_libsql": _c(56, "SPEC_VERIFIED", SRC_INTEL, "Edge/AI agent database positioning; community MCP servers."),
        "chromadb": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Official/popular MCP & RAG ecosystem; flagship AI prototyping store."),
    },
    "F4": {
        "rul_sqlite": _c(90, "MEASURED_SAME_HOST", SRC_MCP + " + " + SRC_INTEL, "Built-in polyglot AST (Rust/TS oxc/Py/Go/C/JVM/PHP/Alien) + SCIP + Kosaraju SCC + hotspots + blast_radius (1,793-2,858 nodes, 0.020-0.927 ms hot MCP queries [mcp_codegraph_proof]; 4.5-17.5 MiB RSS noted in competitor_intel)."),
        "sqlite": _c(28, "SPEC_VERIFIED", SRC_INTEL, "Storage backend only (e.g. `sqlitecg` fork of SpannerCG); no built-in AST/SCIP."),
        "duckdb": _c(20, "ESTIMATED_DOC", SRC_INTEL, "No built-in AST/SCIP codegraph analyzer (SQL backend only)."),
        "polars": _c(10, "ESTIMATED_DOC", SRC_INTEL, "No built-in code intelligence engine."),
        "datafusion": _c(15, "ESTIMATED_DOC", SRC_INTEL, "No built-in code intelligence engine."),
        "chdb": _c(15, "ESTIMATED_DOC", SRC_INTEL, "No built-in code intelligence engine."),
        "lancedb": _c(22, "ESTIMATED_DOC", SRC_INTEL, "Used for code-embedding RAG storage only; no AST/SCIP/SCC graph engine."),
        "sqlite_vec": _c(20, "ESTIMATED_DOC", SRC_INTEL, "Vector storage backend for code search; no AST/SCIP."),
        "qdrant": _c(22, "ESTIMATED_DOC", SRC_INTEL, "Semantic code-search vector backend only; no built-in AST/SCIP/SCC."),
        "turso_libsql": _c(20, "ESTIMATED_DOC", SRC_INTEL, "Storage backend only; no built-in code intelligence."),
        "chromadb": _c(22, "ESTIMATED_DOC", SRC_INTEL, "Embedding store for code RAG only; no AST/SCIP/SCC."),
    },
    "F5": {
        "rul_sqlite": _c(92, "SPEC_VERIFIED", SRC_HON, "CAP_NONE frame IR, verify-once handles, fail-closed typed UNSUPPORTED errors, sql_render SQLi-safe, rusqlite CI isolation guard."),
        "sqlite": _c(74, "SPEC_VERIFIED", SRC_INTEL, "Read-only URI, sqlite3_set_authorizer, deterministic PRAGMAs, bound params."),
        "duckdb": _c(70, "SPEC_VERIFIED", SRC_INTEL, "`enable_external_access=false`, safe/read-only mode, parameterized queries."),
        "polars": _c(46, "ESTIMATED_DOC", SRC_INTEL, "Typically executes inside general Python host without CAP_NONE IR sandbox."),
        "datafusion": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Rust extensible planner; host controls ObjectStore/UDF exposure."),
        "chdb": _c(54, "SPEC_VERIFIED", SRC_INTEL, "Read-only/file restrictions exist; large C++ function surface."),
        "lancedb": _c(52, "ESTIMATED_DOC", SRC_INTEL, "No CAP_NONE verifiable IR; relies on host/cloud IAM."),
        "sqlite_vec": _c(64, "SPEC_VERIFIED", SRC_INTEL, "Inherits SQLite authorizer & read-only controls."),
        "qdrant": _c(68, "SPEC_VERIFIED", SRC_INTEL, "Rust server strict mode / tenant filter enforcement / API RBAC."),
        "turso_libsql": _c(66, "SPEC_VERIFIED", SRC_INTEL, "SQLite-aligned read-only/authorizer + scoped token auth."),
        "chromadb": _c(50, "ESTIMATED_DOC", SRC_INTEL, "Standard API auth/tenant scoping; no verifiable IR sandbox."),
    },
}

# Brutal, honest per-competitor summary of where each beats rul-sqlite.
BEATS_RUL_SQLITE: list[dict[str, str]] = [
    {
        "competitor": "SQLite 3.55.0",
        "wins": (
            "10.1 us indexed PK point lookups & full in-place ACID OLTP writes (`examples/sqlite-oltp`: 36.86 KB vs rul-sqlite 38.55 MB / ~1,046x bloat at epoch 1,052; INSERT 78.19 vs 91.61 ms, UPDATE 78.64 vs 91.41 ms); "
            "lowest peak RSS across all scales (1,717 MiB @ 100M vs rul-sqlite 2,386 MiB); "
            "beats rul-sqlite on Q9 multi-predicate AND (5.879 vs 8.991 ms in `bench_compare_2026-12-25.json`); "
            "covering-index Q5 hits 35.1 ms; full SQL + FTS5 + JSON + universal `.db` compatibility; "
            "TH3/fuzzing maturity (3.55.0 AI bugfixes) & unmatched global adoption."
        ),
    },
    {
        "competitor": "DuckDB 2.0.1 LTS (+ VSS)",
        "wins": (
            "Full analytical SQL (recursive CTEs ~90x in 2.0, windows, outer joins, NULL, i64, VARIANT, triggers); "
            "lower peak RSS @ 100M rows (1,833-2,196 MiB vs 2,386 MiB); "
            "faster one-shot ad-hoc Q2 threshold queries (no 139-203 ms / #466 36-83 ms prepare tax); "
            "faster 1M clustered HNSW build (94.3/146.7 s vs 139.5/186.5 s) & higher clustered recall at ef=200 (0.919-0.931); "
            "mature out-of-core spilling, Quack client-server, Vortex/DuckLake/Iceberg/S3 async I/O, direct SQLite `.db` attach, and registry completeness."
        ),
    },
    {
        "competitor": "Polars 2.2.0",
        "wins": (
            "Best-in-class Python/Rust DataFrame UX & expression library; "
            "streaming default with out-of-core disk spilling across sorts, windows, group-by & joins (memory grant system); "
            "Polars 2.2 SQL DML (`INSERT`/`UPDATE`/`DELETE`/`COPY`) + Iceberg maintenance + `WITH RECURSIVE` + `ASOF JOIN`; "
            "optional GPU execution (`cudf-polars`); Polars Cloud & huge quant/data-science adoption."
        ),
    },
    {
        "competitor": "Apache DataFusion",
        "wins": (
            "Complete extensible PostgreSQL-flavored SQL planner/optimizer (`ExprPlanner`, `TableProvider`, `ObjectStore`, UDFs); "
            "foundation for distributed engines (Ballista/Comet/etc.); mature Apache sqllogictest suite, ASF governance, "
            "full Arrow/Parquet/Iceberg/Vortex interoperability, and complete crates.io + PyPI packaging."
        ),
    },
    {
        "competitor": "ClickHouse (chDB)",
        "wins": (
            "ClickBench-scale / wide-table / multi-TB OLAP dominance and 70+ input/output formats (Parquet/ORC/Arrow/S3/SQLite); "
            "industry-leading MergeTree compression codecs (Delta/DoubleDelta/Gorilla/T64/LZ4/Zstd/GCD); "
            "full ClickHouse SQL & function library; seamless path to distributed ClickHouse Server/Cloud clustering & replication."
        ),
    },
    {
        "competitor": "LanceDB 0.42.1",
        "wins": (
            "Fastest bulk Arrow ingest (0.040-0.112 s @ 100k in `bench_head2head_2026-12-21.md` vs rul-sqlite 0.185-0.237 s; `bench_head2head_2026-12-22.md`: 0.130/0.979 s @ 100k & 1.30-1.82 s @ 1M); "
            "smallest total 1M x 128 on-disk footprint per metric (533.6 MB incl. IVF_PQ vs rul-sqlite 744.0 MB raw+3 sidecars); "
            "broader quantization (IVF_PQ, SQ, BQ, RaBitQ); native persisted FTS (BM25) + hybrid RRF; "
            "open Lance format with S3/GCS ACID time-travel, compaction, enterprise distributed search, and live PyPI/npm/crates.io SDKs."
        ),
    },
    {
        "competitor": "sqlite-vec 0.1.9",
        "wins": (
            "Lowest peak RSS across all 3 measured vector scales (60.4 MiB @ 10k, 107.4 MiB @ 100k, 543.0 MiB @ 1M vs rul-sqlite 2,036.5 MiB build+persist); "
            "drop-in single-file `.sqlite` compatibility with full SQLite ACID/WAL/OLTP transactions; "
            "zero index build time (`vec0`) and easy composition with SQLite FTS5 across ubiquitous languages & live PyPI/npm wheels."
        ),
    },
    {
        "competitor": "Qdrant (Rust server; NOT local Python)",
        "wins": (
            "Production Rust server wins on filterable HNSW + PiPNN fast build + rich JSON keyword/int/geo/tenant payload indexes; "
            "native dense + sparse (BM25/SPLADE) + prefetch + RRF/DBSF hybrid fusion; SQ/BQ/PQ with RAM-quantized + disk-exact rerank; "
            "Raft consensus, horizontal sharding, dynamic resharding, RBAC/TLS, Qdrant Cloud, and official `mcp-server-qdrant` + broad SDKs. "
            "(Caveat: `qdrant-client 1.21.0` local Python mode LOST badly on M1 Max: 511-651 ms @ 100k filtered, timed out at 900 s on 1M ingest.)"
        ),
    },
    {
        "competitor": "Turso / libSQL",
        "wins": (
            "Native SQLite `.db` file compatibility, full ACID OLTP + `BEGIN CONCURRENT` MVCC multi-writer & `io_uring` async I/O in Rust rewrite; "
            "Antithesis Deterministic Simulation Testing (DST) + custom syscall fault-injection simulator; "
            "Hrana HTTP/WS, embedded replicas, tantivy FTS, experimental Postgres frontend, and Supabase-backed cloud ecosystem."
        ),
    },
    {
        "competitor": "ChromaDB",
        "wins": (
            "Massive AI/RAG developer adoption (LangChain/LlamaIndex), Rust-core embedded + Docker/Cloud deployment flexibility; "
            "simple document/metadata/embedding DX with SQLite-backed collection state; "
            "mature PyPI/npm/Rust packaging and Apache-2.0 OSS community."
        ),
    },
]

RUL_SQLITE_HARD_LIMITS: list[str] = [
    "**Packaging blocker (`E4`):** Only `8/14` crates live on `crates.io`; `6/14` (`rulite-rul`, `rulite-codegraph`, `rulite-engine`, `rulite-vec`, `rulite-bench`, `rulite-mcp`) are blocked by upstream `rul` still being `0.1.0` on `crates.io`. PyPI `rulite-vec` is `HTTP 404`; MCP Registry waits on `crates.io`.",
    "**OLTP / ACID (`A4`, `D2`):** Immutable epoch commits with single-writer-per-table, NO WAL, NO rollback/abort API, NO triggers/views/UNIQUE/CHECK/NOT NULL enforcement; snapshot-rebuild `UPDATE`/`DELETE` loses plainly to SQLite.",
    "**SQL dialect & types (`E1`, `E2`):** Runtime executes `f64` + dict `TEXT` + `f32` vectors only (no native runtime `i64`, `NULL`, `BLOB`). No CTE, subquery, window, outer join, `OR`, `LIKE`, `HAVING`, `IS NULL`, or scalar function library. Zero `.db` runtime compatibility (`import-sqlite` is bulk-only).",
    "**100M RSS & ad-hoc Q2 (`B2`, `A5`):** Uncompressed `3 x f64 + u8` hits `2,386 MiB` @ 100M (behind DuckDB `1,833-2,196 MiB` & SQLite `1,717 MiB`). One-shot ad-hoc `Q2` pays `AmountGt::prepare` scan cost (`139-203 ms` pre-`#466`, `36-83 ms` after `#466`). `Q9` multi-pred `AND` loses to SQLite (`8.991 vs 5.879 ms`, `docs/bench_compare_2026-12-25.json`).",
    "**Clustering & operability (`E5`):** Single-node embedded only — no Raft, no sharding/replication, no backup/VACUUM/incremental blob I/O, no cloud control plane.",
    "**Formal verification caveat (`D4`):** Offline `proofs/lean4/` passes static checks (`0 sorry`/`0 axiom`), but Lean kernel typechecking is `[SKIP]` locally when `lean`/`lake`/`elan` are absent. No upstream SQLLogicTest corpus numbers are claimed (53 seed statements only).",
]


def compute_rollups() -> dict[str, Any]:
    l1_axes: dict[str, list[dict[str, Any]]] = {c["id"]: [] for c in L1_CATEGORIES}
    for ax in AXES:
        l1_axes[ax["l1_id"]].append(ax)

    # Raw 0..100 score per (system, L1) using internal L2 weight proportions.
    l1_raw_scores: dict[str, dict[str, float]] = {}
    for sid in SYSTEM_IDS:
        l1_raw_scores[sid] = {}
        for cat in L1_CATEGORIES:
            cid = cat["id"]
            c_weight = cat["weight_pct"]
            axes_in_cat = l1_axes[cid]
            raw_sum = sum(SCORES[ax["id"]][sid]["score"] * ax["weight_pct"] for ax in axes_in_cat)
            l1_raw_scores[sid][cid] = raw_sum / c_weight

    profile_results: dict[str, dict[str, Any]] = {}
    for pid, pspec in PROFILES.items():
        pw = pspec["weights"]
        totals: dict[str, float] = {}
        totals_via_l2: dict[str, float] = {}
        for sid in SYSTEM_IDS:
            via_l1 = sum(l1_raw_scores[sid][cat["id"]] * (pw[cat["id"]] / 100.0) for cat in L1_CATEGORIES)
            via_l2 = 0.0
            for cat in L1_CATEGORIES:
                cid = cat["id"]
                scale = pw[cid] / cat["weight_pct"]
                for ax in l1_axes[cid]:
                    via_l2 += SCORES[ax["id"]][sid]["score"] * ((ax["weight_pct"] * scale) / 100.0)
            if abs(via_l1 - via_l2) > TOL:
                raise AssertionError(f"Rollup mismatch for {pid}/{sid}: {via_l1} vs {via_l2}")
            totals[sid] = via_l1
            totals_via_l2[sid] = via_l2
        ranking = sorted(SYSTEM_IDS, key=lambda s: (-totals[s], s))
        profile_results[pid] = {
            "label": pspec["label"],
            "weights": pw,
            "scores": {sid: totals[sid] for sid in ranking},
            "ranking": ranking,
        }

    # Evidence coverage counts
    all_counts = {ev: 0 for ev in EVIDENCE_TYPES}
    subj_counts = {ev: 0 for ev in EVIDENCE_TYPES}
    comp_counts = {ev: 0 for ev in EVIDENCE_TYPES}
    per_sys_counts: dict[str, dict[str, int]] = {sid: {ev: 0 for ev in EVIDENCE_TYPES} for sid in SYSTEM_IDS}
    per_l1_counts: dict[str, dict[str, int]] = {c["id"]: {ev: 0 for ev in EVIDENCE_TYPES} for c in L1_CATEGORIES}

    for ax in AXES:
        for sid in SYSTEM_IDS:
            ev = SCORES[ax["id"]][sid]["evidence_type"]
            all_counts[ev] += 1
            per_sys_counts[sid][ev] += 1
            per_l1_counts[ax["l1_id"]][ev] += 1
            if sid == SUBJECT["id"]:
                subj_counts[ev] += 1
            else:
                comp_counts[ev] += 1

    def pct_map(counts: dict[str, int]) -> dict[str, float]:
        tot = sum(counts.values())
        return {k: round((v / tot) * 100.0, 2) for k, v in counts.items()}

    return {
        "l1_raw_scores": l1_raw_scores,
        "profiles": profile_results,
        "evidence_coverage": {
            "total_cells": len(AXES) * len(SYSTEM_IDS),
            "all_counts": all_counts,
            "all_pct": pct_map(all_counts),
            "subject_counts": subj_counts,
            "subject_pct": pct_map(subj_counts),
            "competitors_counts": comp_counts,
            "competitors_pct": pct_map(comp_counts),
            "per_system_counts": per_sys_counts,
            "per_l1_counts": per_l1_counts,
        },
    }


def validate() -> dict[str, Any]:
    # 1. Exact counts
    if len(COMPETITORS) != 10:
        raise AssertionError(f"Expected exactly 10 competitors, got {len(COMPETITORS)}")
    comp_ids = [c["id"] for c in COMPETITORS]
    if len(set(comp_ids)) != 10:
        raise AssertionError("Duplicate competitor IDs")
    if SUBJECT["id"] in comp_ids:
        raise AssertionError("Subject must not be duplicated inside COMPETITORS")

    if len(L1_CATEGORIES) != 6:
        raise AssertionError(f"Expected 6 L1 categories, got {len(L1_CATEGORIES)}")
    l1_ids = [c["id"] for c in L1_CATEGORIES]
    if len(set(l1_ids)) != 6:
        raise AssertionError("Duplicate L1 IDs")

    if len(AXES) != 30:
        raise AssertionError(f"Expected 30 L2 axes, got {len(AXES)}")
    ax_ids = [a["id"] for a in AXES]
    if len(set(ax_ids)) != 30:
        raise AssertionError("Duplicate axis IDs")

    # 2. Exact weights
    l1_sum = sum(c["weight_pct"] for c in L1_CATEGORIES)
    if abs(l1_sum - 100.0) > TOL:
        raise AssertionError(f"L1 weights sum to {l1_sum}, expected 100.0")

    for cat in L1_CATEGORIES:
        cid = cat["id"]
        sub = [a for a in AXES if a["l1_id"] == cid]
        if len(sub) != 5:
            raise AssertionError(f"L1 {cid} has {len(sub)} L2 axes, expected 5")
        sub_sum = sum(a["weight_pct"] for a in sub)
        if abs(sub_sum - cat["weight_pct"]) > TOL:
            raise AssertionError(f"L1 {cid} L2 sum {sub_sum} != {cat['weight_pct']}")

    # 3. Sensitivity profiles
    if len(PROFILES) != 4:
        raise AssertionError(f"Expected 4 profiles (incl. Balanced), got {len(PROFILES)}")
    for pid, pspec in PROFILES.items():
        pw = pspec["weights"]
        if set(pw.keys()) != set(l1_ids):
            raise AssertionError(f"Profile {pid} L1 keys mismatch")
        if any(v < 0 for v in pw.values()):
            raise AssertionError(f"Profile {pid} has negative weight")
        psum = sum(pw.values())
        if abs(psum - 100.0) > TOL:
            raise AssertionError(f"Profile {pid} weights sum to {psum}, expected 100.0")

    # 4. Every cell present, valid score/evidence/source/rationale
    if set(SCORES.keys()) != set(ax_ids):
        raise AssertionError("SCORES axis keys do not exactly match AXES")
    for ax in AXES:
        aid = ax["id"]
        row = SCORES[aid]
        if set(row.keys()) != set(SYSTEM_IDS):
            raise AssertionError(f"Axis {aid} systems mismatch: {set(row.keys()) ^ set(SYSTEM_IDS)}")
        for sid, cell in row.items():
            sc = cell["score"]
            if isinstance(sc, bool) or not isinstance(sc, (int, float)) or not math.isfinite(sc):
                raise AssertionError(f"Invalid score type at {aid}/{sid}: {sc!r}")
            if not (0.0 <= float(sc) <= 100.0):
                raise AssertionError(f"Score out of [0,100] at {aid}/{sid}: {sc}")
            if cell["evidence_type"] not in EVIDENCE_TYPES:
                raise AssertionError(f"Invalid evidence_type at {aid}/{sid}: {cell['evidence_type']!r}")
            if not isinstance(cell["source"], str) or not cell["source"].strip():
                raise AssertionError(f"Empty source at {aid}/{sid}")
            if not isinstance(cell["rationale"], str) or not cell["rationale"].strip():
                raise AssertionError(f"Empty rationale at {aid}/{sid}")

    # 5. Honesty invariants (fail-closed against inflated self-scores or fake measurements)
    for aid, ceiling in [("A4", 40), ("D2", 45), ("E1", 35), ("E3", 25), ("E4", 40), ("E5", 25)]:
        sc = SCORES[aid]["rul_sqlite"]["score"]
        if sc > ceiling:
            raise AssertionError(f"Honesty check failed: rul-sqlite {aid}={sc} exceeds ceiling {ceiling}")
    for unmeasured_sid in ("datafusion", "chdb", "chromadb"):
        for aid in ax_ids:
            ev = SCORES[aid][unmeasured_sid]["evidence_type"]
            if ev in ("MEASURED_SAME_HOST", "MEASURED_CI_SNAPSHOT"):
                raise AssertionError(f"Honesty check failed: unmeasured {unmeasured_sid} {aid} marked {ev}")
    # Qdrant server-side vector/distributed axes must NOT claim MEASURED_SAME_HOST
    for aid in ("C1", "C2", "C3", "E5"):
        ev = SCORES[aid]["qdrant"]["evidence_type"]
        if ev == "MEASURED_SAME_HOST":
            raise AssertionError(f"Honesty check failed: Qdrant Rust-server axis {aid} marked MEASURED_SAME_HOST")

    # 6. Exact rollup computation (asserts L1 == L2 rollup within 1e-9)
    rollups = compute_rollups()
    # Confirm balanced profile matches base L1 weights exactly
    for cat in L1_CATEGORIES:
        if abs(PROFILES["balanced"]["weights"][cat["id"]] - cat["weight_pct"]) > TOL:
            raise AssertionError("Balanced profile diverges from base L1 weights")

    return rollups


def build_json_payload(rollups: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "issue": 478,
        "generated_date": GENERATED_DATE,
        "base_commit": BASE_COMMIT,
        "subject": SUBJECT,
        "competitors": COMPETITORS,
        "l1_categories": L1_CATEGORIES,
        "axes": AXES,
        "profiles": {
            pid: {
                "label": pdata["label"],
                "weights": pdata["weights"],
                "ranking": pdata["ranking"],
                "scores": {k: round(v, 6) for k, v in pdata["scores"].items()},
            }
            for pid, pdata in rollups["profiles"].items()
        },
        "l1_raw_scores": {
            sid: {cid: round(val, 6) for cid, val in cmap.items()}
            for sid, cmap in rollups["l1_raw_scores"].items()
        },
        "evidence_types": list(EVIDENCE_TYPES),
        "evidence_coverage": rollups["evidence_coverage"],
        "qdrant_mode_comparison": QDRANT_MODE_COMPARISON,
        "scores": SCORES,
        "where_competitors_beat_rul_sqlite": BEATS_RUL_SQLITE,
        "rul_sqlite_hard_limits": RUL_SQLITE_HARD_LIMITS,
    }


def _name_by_id(sid: str) -> str:
    for s in SYSTEMS:
        if s["id"] == sid:
            return s["name"]
    raise KeyError(sid)


def _short_by_id(sid: str) -> str:
    for s in SYSTEMS:
        if s["id"] == sid:
            return s["short"]
    raise KeyError(sid)


def build_markdown(rollups: dict[str, Any]) -> str:
    lines: list[str] = []
    ev = rollups["evidence_coverage"]
    bal_order = rollups["profiles"]["balanced"]["ranking"]

    lines.append("# 10-Competitor x 30 Multi-Level Weighted Axes Scorecard — `rul-sqlite` (0.6.0+)")
    lines.append("")
    lines.append(
        f"**Issue:** `#478` · **Date:** `{GENERATED_DATE}` · **Base commit:** `{BASE_COMMIT}` (`0.6.0+` post-`#470`/`#472`) · "
        "**Generated by:** `python3 scripts/compare_10_competitors_30axes.py --validate --write` · "
        "**Raw JSON:** [`competitor_matrix_30axes_2026-12-29.json`](competitor_matrix_30axes_2026-12-29.json)"
    )
    lines.append("")
    lines.append(
        "> **Honesty & Scope Notice (per [`benchmarks_honestly.md`](benchmarks_honestly.md)):** "
        "No benchmark numbers were fabricated. Unmeasured engines (`Apache DataFusion`, `chDB`, `ChromaDB`, "
        "and `Qdrant` Rust server) carry **zero** `MEASURED_SAME_HOST` / `MEASURED_CI_SNAPSHOT` labels. "
        "`Q3`/`Q4` are overhead-dominated (`†`) and never scored as OLTP kernel wins. "
        "`rul-sqlite` is scored strictly against its real gaps: `8/14` crates live on `crates.io` (`6/14` blocked by upstream `rul 0.1.0`), "
        "PyPI `rulite-vec` `HTTP 404`, no WAL/rollback/ACID OLTP, narrow SQL subset without native runtime `i64`/`NULL`/`BLOB`, "
        "no `.db` runtime compatibility, no server clustering, higher `100M` peak RSS (`2,386 MiB`), and offline `proofs/lean4/` "
        "kernel check `[SKIP]` locally."
    )
    lines.append("")

    # Section 1: Ranking across all 4 weight profiles
    lines.append("## 1. Overall Ranking Across All 4 Sensitivity Weight Profiles")
    lines.append("")
    lines.append(
        "| Profile | L1 Weights (A / B / C / D / E / F) | #1 | #2 | #3 | #4 | #5 | `rul-sqlite` Rank & Score |"
    )
    lines.append("|---|---|---|---|---|---|---|---|")
    for pid in ("balanced", "embedded_olap", "edge_ai_agent", "vector_search"):
        p = rollups["profiles"][pid]
        w = p["weights"]
        wstr = f"{w['L1-A']:.0f}/{w['L1-B']:.0f}/{w['L1-C']:.0f}/{w['L1-D']:.0f}/{w['L1-E']:.0f}/{w['L1-F']:.0f}"
        rk = p["ranking"]
        sc = p["scores"]
        top5 = [f"{_short_by_id(rk[i])} ({sc[rk[i]]:.1f})" for i in range(5)]
        rul_rank = rk.index("rul_sqlite") + 1
        lines.append(
            f"| **{p['label']}** | `{wstr}` | {top5[0]} | {top5[1]} | {top5[2]} | {top5[3]} | {top5[4]} | **#{rul_rank}** ({sc['rul_sqlite']:.2f}) |"
        )
    lines.append("")
    l1c_top = sorted(SYSTEM_IDS, key=lambda s: (-rollups["l1_raw_scores"][s]["L1-C"], s))[:5]
    l1c_leader = l1c_top[0]
    l1c_rest = ", ".join(
        f"`{_name_by_id(s)}` (`{rollups['l1_raw_scores'][s]['L1-C']:.1f}`)" for s in l1c_top[1:]
    )
    lines.append(
        "> **Why DuckDB edges Qdrant in `Vector Search`:** This profile sets `L1-C = 40%` while keeping "
        "`60%` on OLAP/memory/safety/ecosystem/edge (`A=10, B=15, D=10, E=15, F=10`). "
        f"On raw `L1-C` vector capability alone, **{_name_by_id(l1c_leader)} (Rust server) is #1 "
        f"(`{rollups['l1_raw_scores'][l1c_leader]['L1-C']:.1f}`)**, ahead of {l1c_rest}."
    )
    lines.append("")

    # Full 11-system rank table across all 4 profiles
    lines.append("### Full 11-System Score & Rank Table (All 4 Profiles)")
    lines.append("")
    lines.append("| System | Balanced (Rk) | Embedded OLAP (Rk) | Edge / AI-Agent (Rk) | Vector Search (Rk) |")
    lines.append("|---|---:|---:|---:|---:|")
    for sid in bal_order:
        cells = []
        for pid in ("balanced", "embedded_olap", "edge_ai_agent", "vector_search"):
            p = rollups["profiles"][pid]
            r = p["ranking"].index(sid) + 1
            cells.append(f"{p['scores'][sid]:.2f} (#{r})")
        name = f"**{_name_by_id(sid)}**" if sid == "rul_sqlite" else _name_by_id(sid)
        lines.append(f"| {name} | {cells[0]} | {cells[1]} | {cells[2]} | {cells[3]} |")
    lines.append("")

    # Section 2: L1 Category Summary
    lines.append("## 2. Level-1 Category Summary (0-100 Raw Category Score, Balanced Order)")
    lines.append("")
    hdr = "| L1 Category (Balanced Wt) | " + " | ".join(_short_by_id(s) for s in bal_order) + " |"
    sep = "|---|" + "|".join("---:" for _ in bal_order) + "|"
    lines.append(hdr)
    lines.append(sep)
    for cat in L1_CATEGORIES:
        cid = cat["id"]
        vals = []
        for sid in bal_order:
            v = rollups["l1_raw_scores"][sid][cid]
            vals.append(f"**{v:.1f}**" if sid == "rul_sqlite" else f"{v:.1f}")
        lines.append(f"| **{cid}** {cat['name']} (`{cat['weight_pct']:.0f}%`) | " + " | ".join(vals) + " |")
    # Weighted total row
    tot_vals = [
        f"**{rollups['profiles']['balanced']['scores'][sid]:.2f}**"
        if sid == "rul_sqlite"
        else f"{rollups['profiles']['balanced']['scores'][sid]:.2f}"
        for sid in bal_order
    ]
    lines.append("| **Weighted Total (Balanced `100.0%`)** | " + " | ".join(tot_vals) + " |")
    lines.append("")

    # Section 3: Qdrant Mode Split Disclosure
    lines.append("## 3. Critical Mode Split: `Qdrant` Local Python vs Rust Server")
    lines.append("")
    lines.append("| Dimension | `qdrant-client 1.21.0` Local Python (MEASURED) | Qdrant Rust Server (NOT run here) |")
    lines.append("|---|---|---|")
    for row in QDRANT_MODE_COMPARISON:
        lines.append(f"| **{row['dimension']}** | {row['local_python']} | {row['rust_server']} |")
    lines.append("")

    # Section 4: Evidence Coverage Breakdown %
    lines.append("## 4. Evidence Coverage Breakdown")
    lines.append("")
    lines.append(
        "Legend: **`MH`** = `MEASURED_SAME_HOST` · **`CI`** = `MEASURED_CI_SNAPSHOT` · "
        "**`SV`** = `SPEC_VERIFIED` · **`ED`** = `ESTIMATED_DOC`."
    )
    lines.append("")
    lines.append("| Slice | Total Cells | `MEASURED_SAME_HOST` | `MEASURED_CI_SNAPSHOT` | `SPEC_VERIFIED` | `ESTIMATED_DOC` |")
    lines.append("|---|---:|---:|---:|---:|---:|")
    for label, cnt, pct in [
        ("**All 11 systems**", ev["all_counts"], ev["all_pct"]),
        ("`rul-sqlite` (subject)", ev["subject_counts"], ev["subject_pct"]),
        ("10 competitors combined", ev["competitors_counts"], ev["competitors_pct"]),
    ]:
        tot = sum(cnt.values())
        lines.append(
            f"| {label} | {tot} | "
            f"{cnt['MEASURED_SAME_HOST']} ({pct['MEASURED_SAME_HOST']:.1f}%) | "
            f"{cnt['MEASURED_CI_SNAPSHOT']} ({pct['MEASURED_CI_SNAPSHOT']:.1f}%) | "
            f"{cnt['SPEC_VERIFIED']} ({pct['SPEC_VERIFIED']:.1f}%) | "
            f"{cnt['ESTIMATED_DOC']} ({pct['ESTIMATED_DOC']:.1f}%) |"
        )
    lines.append("")
    lines.append("| System | `MH` | `CI` | `SV` | `ED` | Empirical (`MH+CI`) % |")
    lines.append("|---|---:|---:|---:|---:|---:|")
    for sid in bal_order:
        c = ev["per_system_counts"][sid]
        emp = (c["MEASURED_SAME_HOST"] + c["MEASURED_CI_SNAPSHOT"]) / len(AXES) * 100.0
        lines.append(
            f"| {_name_by_id(sid)} | {c['MEASURED_SAME_HOST']} | {c['MEASURED_CI_SNAPSHOT']} | "
            f"{c['SPEC_VERIFIED']} | {c['ESTIMATED_DOC']} | {emp:.1f}% |"
        )
    lines.append("")

    # Section 5: Full 30-Axis Matrix
    lines.append("## 5. Full 30-Axis Matrix (Score `0-100` + Evidence Tag)")
    lines.append("")
    lines.append(
        "Balanced column order. Format: `score(TAG)` where `TAG` is `MH`/`CI`/`SV`/`ED`. "
        "Every single cell rationale and source citation lives in [`competitor_matrix_30axes_2026-12-29.json`](competitor_matrix_30axes_2026-12-29.json)."
    )
    lines.append("")
    hdr30 = "| Axis (Wt) | " + " | ".join(_short_by_id(s) for s in bal_order) + " |"
    sep30 = "|---|" + "|".join("---:" for _ in bal_order) + "|"
    for cat in L1_CATEGORIES:
        lines.append(f"### {cat['id']}: {cat['name']} (`{cat['weight_pct']:.1f}%`)")
        lines.append("")
        lines.append(hdr30)
        lines.append(sep30)
        for ax in AXES:
            if ax["l1_id"] != cat["id"]:
                continue
            row_cells = []
            for sid in bal_order:
                cell = SCORES[ax["id"]][sid]
                tag = EVIDENCE_SHORT[cell["evidence_type"]]
                s_txt = f"{cell['score']}({tag})"
                row_cells.append(f"**{s_txt}**" if sid == "rul_sqlite" else s_txt)
            lines.append(f"| **{ax['id']}** {ax['name']} (`{ax['weight_pct']:.1f}%`) | " + " | ".join(row_cells) + " |")
        lines.append("")

    # Section 6: Brutal honesty section
    lines.append("## 6. Where Each of the 10 Competitors Beats `rul-sqlite` (Brutally Honest)")
    lines.append("")
    for item in BEATS_RUL_SQLITE:
        lines.append(f"- **{item['competitor']}:** {item['wins']}")
    lines.append("")
    lines.append("### `rul-sqlite` Hard Limits Reflected Directly in Scores")
    lines.append("")
    for limit in RUL_SQLITE_HARD_LIMITS:
        lines.append(f"- {limit}")
    lines.append("")

    # Section 7: Reproducibility & local tool notes
    lines.append("## 7. Competitors & Sources Evaluated")
    lines.append("")
    lines.append("| System | Version / Scope | License | Mode / Benchmark Disclosure |")
    lines.append("|---|---|---|---|")
    for s in SYSTEMS:
        lines.append(f"| **{s['name']}** | {s['version']} | {s['license']} | {s['mode_note']} |")
    lines.append("")
    lines.append("### Re-run & Verify Commands")
    lines.append("")
    lines.append("```bash")
    lines.append("python3 scripts/compare_10_competitors_30axes.py --validate")
    lines.append("python3 scripts/compare_10_competitors_30axes.py --validate --write")
    lines.append("python3 scripts/check --guards-only")
    lines.append("```")
    lines.append("")
    lines.append(
        "**Host tool snapshot (local macOS check, 2026-12-29):** system `sqlite3 3.44.4` "
        "(benchmarks cited use bundled `SQLite 3.55.0` / `3.54.1`), `node v24.19.0` "
        "(CI snapshot used `v24.24.0`), `python3 3.13.18` (h2h/CI Python used `3.12.16`)."
    )
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser(description="Validate and generate 10-competitor x 30-axis scorecard (#478)")
    ap.add_argument("--validate", action="store_true", help="Run strict schema, weight, honesty, and rollup assertions")
    ap.add_argument("--write", action="store_true", help="Write JSON and Markdown outputs under docs/")
    args = ap.parse_args()

    if not args.validate and not args.write:
        ap.error("Specify --validate and/or --write")

    rollups = validate()
    if args.validate:
        ev = rollups["evidence_coverage"]
        print(
            f"validate: PASS (10 competitors + rul-sqlite, 6 L1 x 5 L2 = 30 axes, "
            f"sum=100.0%, {ev['total_cells']} cells, tol={TOL}, 4 profiles)"
        )
        print(
            "evidence (all 330 cells): "
            + ", ".join(f"{k}={ev['all_counts'][k]} ({ev['all_pct'][k]:.2f}%)" for k in EVIDENCE_TYPES)
        )
        print(
            "evidence (rul-sqlite 30): "
            + ", ".join(f"{k}={ev['subject_counts'][k]} ({ev['subject_pct'][k]:.2f}%)" for k in EVIDENCE_TYPES)
        )
        for pid in ("balanced", "embedded_olap", "edge_ai_agent", "vector_search"):
            p = rollups["profiles"][pid]
            top3 = ", ".join(f"{_short_by_id(s)}={p['scores'][s]:.2f}" for s in p["ranking"][:3])
            rr = p["ranking"].index("rul_sqlite") + 1
            print(f"profile[{pid:13s}]: top3=[{top3}] | rul-sqlite=#{rr} ({p['scores']['rul_sqlite']:.2f})")

    if args.write:
        payload = build_json_payload(rollups)
        JSON_OUT.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        MD_OUT.write_text(build_markdown(rollups), encoding="utf-8")
        print(f"wrote: {JSON_OUT.relative_to(ROOT)} ({JSON_OUT.stat().st_size} B)")
        print(f"wrote: {MD_OUT.relative_to(ROOT)} ({MD_OUT.stat().st_size} B)")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
