#!/bin/sh
# Issue #53: one-command LanceDB vs rulite (exact NearestK + frame
# filter) comparison. Prereq: a python with lancedb installed
# (`pip install lancedb`); set PYTHON if that python is not python3
# (e.g. PYTHON=~/lancedb-venv/bin/python).
set -e
cd "$(dirname "$0")"
WORK=out
mkdir -p "$WORK"
cargo run --release --manifest-path Cargo.toml -- "$WORK"
${PYTHON:-python3} run_lancedb.py "$WORK"
${PYTHON:-python3} compare.py "$WORK"
