# Raw benchmark output — 2026-12-09

Host: shared VM, AMD EPYC 9D25, 4 vCPUs visible (~1.5 shared effective), 7.8 GiB RAM, Linux x86_64.
Build: cargo release (opt-level 3, LTO thin, codegen-units 1), RUSTFLAGS=-C target-cpu=native.
Command: ./target/release/rul-sqlite

```
# rul-sqlite benchmark
rows: 1000000
sqlite db ready in 7.282059ms (includes one-time insert if db was absent)
sqlite version (rusqlite bundled amalgamation): 3.46.0

## correctness (exact equality vs SQLite required)
Q1 rul .rl program size: 112 bytes
Q1 PASS count=1000000 sum=5005159729
Q2 rul .rl program size: 160 bytes (sum), 176 bytes (count)
Q2 PASS count=10118 sum=100677934 (selectivity 1.01%)
Q2c PASS count=10118 sum=100677934
Q3 PASS count=1000 sum=4972290
Q4 PASS amount=6246
Q5 PASS 16 groups, counts and sums exact

## timings (median; warmup 3; rul includes per-run verify)

## sqlite query plans (proof the index/scan labels are real)
Q3 indexed: SEARCH events_pk USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)
Q3 scan: SCAN events_clustered
Q4 indexed: SEARCH events_pk USING INTEGER PRIMARY KEY (rowid=?)
Q4 scan: SCAN events_clustered

| query | engine | median |
|---|---|---:|
| Q1 full-scan agg | SQLite (row store, warm cache) | 89.674 ms |
| Q1 full-scan agg | rul Tier2 single-core | 530 µs |
| Q1 full-scan agg | rul Tier2 multicore | 500 µs |
| Q2 filter agg ~1% | SQLite (full scan) | 81.453 ms |
| Q2 filter agg ~1% | rul Tier2 single-core (2 programs) | 986 µs |
| Q2 filter agg ~1% | rul Tier2 single-core + zonemap | 968 µs |
| Q2 filter agg ~1% | rul Tier2 multicore (2 programs) | 1.004 ms |
| Q2c filter agg, clustered | SQLite (scan, no index) | 82.505 ms |
| Q2c filter agg, clustered | rul Tier2 single-core (2 programs) | 886 µs |
| Q2c filter agg, clustered | rul Tier2 single-core + zonemap | 615 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core | 180 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core + zonemap | 180 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core | 204 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core + zonemap | 4 µs |
| Q3 PK range 1000 rows | SQLite (B-tree index) | 71 µs |
| Q3 PK range 1000 rows | SQLite full scan (no-index table) | 76.495 ms |
| Q3 PK range 1000 rows | rul Tier2 single-core (2 programs, full scan) | 2.066 ms |
| Q4 point lookup | SQLite (B-tree index) | 12 µs |
| Q4 point lookup | SQLite full scan (no-index table) | 41.492 ms |
| Q4 point lookup | rul Tier2 single-core (full scan, no index exists) | 1.288 ms |
| Q5 group-by 16 groups | SQLite (single pass) | 626.056 ms |
| Q5 group-by 16 groups | rul Tier2 single-core (32 programs = 32 passes) | 28.297 ms |
| Q5 group-by 16 groups | rul Tier2 multicore (32 programs) | 68.618 ms |
```
