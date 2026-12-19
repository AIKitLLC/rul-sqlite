#!/bin/sh
# Issue #54: one-command libSQL vs rulite Q1-Q5 comparison.
# Prereq: a python with the `libsql` package installed
# (`pip install libsql`); set PYTHON if that python is not python3
# (e.g. PYTHON=~/libsql-venv/bin/python). Dataset and shape definitions
# are reused from scripts/bench_compare/ — nothing is forked here.
set -e
cd "$(dirname "$0")"
REPO=$(cd ../.. && pwd)
WORK=out
mkdir -p "$WORK"
python3 "$REPO/scripts/bench_compare/gen_dataset.py" 1000000 "$WORK"
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --manifest-path "$REPO/Cargo.toml" -p rulite-bench
# The harness writes its scratch DBs under ./data relative to its cwd;
# run it inside $WORK and drop the scratch afterwards (rul_harness.txt
# is the only output this example keeps).
(cd "$WORK" && "$REPO/target/release/rul-sqlite" > rul_harness.txt)
rm -rf "$WORK/data"
${PYTHON:-python3} run_libsql.py "$WORK"
${PYTHON:-python3} compare.py "$WORK"
