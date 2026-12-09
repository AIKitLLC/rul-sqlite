# rul-sqlite benchmark
rows: 1000000
v2 PK index built in 65.184873ms (one-time, sorted SoA, 1000000 rows)
sqlite db ready in 7.144031ms (includes one-time insert if db was absent)
sqlite version (rusqlite bundled amalgamation): 3.46.0

## correctness (exact equality vs SQLite required)
Q1 rul .rl program size: 112 bytes
Q1 PASS count=1000000 sum=5005159729
Q2 rul .rl program size: 160 bytes (sum), 176 bytes (count)
Q2 PASS count=10118 sum=100677934 (selectivity 1.01%)
Q2c PASS count=10118 sum=100677934
Q3 PASS count=1000 sum=4972290
Q3-v2 PASS (index range) count=1000 sum=4972290
Q4 PASS amount=6109
Q4-v2 PASS (index point lookup) amount=6109
Q5 PASS 16 groups, counts and sums exact

## timings (median; warmup 3; rul includes per-run verify)

## sqlite query plans (proof the index/scan labels are real)
Q3 indexed: SEARCH events_pk USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)
Q3 scan: SCAN events_clustered
Q4 indexed: SEARCH events_pk USING INTEGER PRIMARY KEY (rowid=?)
Q4 scan: SCAN events_clustered

| query | engine | median |
|---|---|---:|
| Q1 full-scan agg | SQLite (row store, warm cache) | 113.461 ms |
| Q1 full-scan agg | rul Tier2 single-core | 376 µs |
| Q1 full-scan agg | rul Tier2 multicore | 813 µs |
| Q2 filter agg ~1% | SQLite (full scan) | 107.954 ms |
| Q2 filter agg ~1% | rul Tier2 single-core (2 programs) | 877 µs |
| Q2 filter agg ~1% | rul Tier2 single-core + zonemap | 879 µs |
| Q2 filter agg ~1% | rul Tier2 multicore (2 programs) | 1.234 ms |
| Q2c filter agg, clustered | SQLite (scan, no index) | 106.407 ms |
| Q2c filter agg, clustered | rul Tier2 single-core (2 programs) | 826 µs |
| Q2c filter agg, clustered | rul Tier2 single-core + zonemap | 639 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core | 222 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core + zonemap | 191 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core | 207 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core + zonemap | 3 µs |
| Q3 PK range 1000 rows | SQLite (B-tree index) | 69 µs |
| Q3 PK range 1000 rows | SQLite full scan (no-index table) | 106.581 ms |
| Q3 PK range 1000 rows | rul Tier2 single-core (2 programs, full scan) | 2.044 ms |
| Q3 PK range 1000 rows | rul-sqlite v2 (PK index bounds + rul slice sum) | 2 µs |
| Q4 point lookup | SQLite (B-tree index) | 12 µs |
| Q4 point lookup | SQLite full scan (no-index table) | 78.145 ms |
| Q4 point lookup | rul Tier2 single-core (full scan, no index exists) | 1.219 ms |
| Q4 point lookup | rul-sqlite v2 (PK index binary search) | 80 ns |
| Q5 group-by 16 groups | SQLite (single pass) | 1019.604 ms |
| Q5 group-by 16 groups | rul Tier2 single-core (32 programs = 32 passes) | 77.864 ms |
| Q5 group-by 16 groups | rul Tier2 multicore (32 programs) | 88.613 ms |
