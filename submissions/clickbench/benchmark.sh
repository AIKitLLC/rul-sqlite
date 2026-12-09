#!/bin/bash
# rul-sqlite ClickBench driver — DRAFT SKELETON, NOT YET RUNNABLE.
#
# Blockers before this can produce a legitimate ClickBench run:
#   1. The hits CSV loader does not exist yet (rul-sqlite roadmap F7,
#      data interchange). ./load below calls it and will fail loudly.
#   2. The run must happen on a fresh Ubuntu 24.04 VM of a listed
#      ClickBench machine type (c6a/c7a/c8g families). Numbers from
#      any other machine must NOT be placed in results/.
#
# When both are resolved, this script follows the standard
# ClickBench contract (see lib/benchmark-common.sh upstream):
# it prints "Load time: <s>", "Data size: <bytes>", then 43 lines
# "[r1, r2, r3]," — seconds per query, null for unsupported ones
# (Q1,2,3,4,8,16,30,36 are the expressible set; see queries.sql).
#
# Single-process embedded engine: no shared server across queries,
# so the concurrent-QPS supplement is skipped per upstream guidance.
export BENCH_DOWNLOAD_SCRIPT="download-hits-csv"
export BENCH_RESTARTABLE=no
export BENCH_CONCURRENT_DURATION="${BENCH_CONCURRENT_DURATION:-0}"
echo "rul-sqlite ClickBench driver is a DRAFT: hits loader (F7) not implemented yet." >&2
exit 1
# exec ../lib/benchmark-common.sh   # <- enable at submission time
