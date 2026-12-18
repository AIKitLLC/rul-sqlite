#!/bin/sh
# Issue #40: one-command DuckDB VSS (HNSW) vs rulite exact NearestK comparison.
# Prereq: python3 with duckdb installed (`pip install duckdb`).
# If `INSTALL vss` fails in your environment (e.g. a proxy DuckDB's
# downloader cannot parse), download the extension once and point
# DUCKDB_VSS_EXTENSION at it — see README.
set -e
cd "$(dirname "$0")"
WORK=out
mkdir -p "$WORK"
cargo run --release --manifest-path Cargo.toml -- "$WORK"
python3 run_duckdb_vss.py "$WORK"
python3 compare.py "$WORK"
