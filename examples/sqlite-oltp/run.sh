#!/bin/sh
# Issue #61: one-command SQLite vs rulite L4 store mixed-OLTP comparison.
# No third-party prereqs: SQLite is Python's stdlib sqlite3; the rulite
# side is a small Rust binary in this directory driving rulite-store.
set -e
cd "$(dirname "$0")"
WORK=out
mkdir -p "$WORK"
export PATH="$HOME/.cargo/bin:$PATH"
cargo run --release --manifest-path Cargo.toml -- "$WORK"
python3 run_sqlite.py "$WORK"
python3 compare.py "$WORK"
