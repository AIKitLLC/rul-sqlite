#!/bin/bash
# DRAFT — runs the expressible ClickBench queries 3 times each via
# query frames and prints "[r1, r2, r3]," lines; unsupported queries
# print "[null, null, null],".
#
# NOT IMPLEMENTED: depends on the F7 hits loader (see ./load) and a
# hits-shaped frame driver in the rul-sqlite harness. The mapping
# from query number to frame shapes is specified in queries.sql
# annotations and docs/public_benchmarks_2026-12-09.md.
echo "run.sh: draft only - see README.md in this directory" >&2
exit 1
