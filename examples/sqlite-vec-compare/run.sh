#!/bin/sh
# Issue #39: one-command sqlite-vec vs rulite exact NearestK comparison.
# Prereq: python3 with sqlite-vec installed (`pip install sqlite-vec`).
set -e
cd "$(dirname "$0")"
WORK=out
mkdir -p "$WORK"
cargo run --release --manifest-path Cargo.toml -- "$WORK"
python3 run_sqlite_vec.py "$WORK"
python3 compare.py "$WORK"
