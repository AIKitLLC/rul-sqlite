# rul-sqlite benchmark
rows: 1000000
v2 PK index built in 12.690518ms (one-time, sorted SoA, 1000000 rows)
v3 u8 category array built in 969.087µs (one-time, for single-pass group-by)
v3 MultiCore policy for this run: mc_allowed(n=1000000) = false (gate: n>=4,000,000 and >=4 cores)
sqlite db ready in 101.292642ms (includes one-time insert if db was absent)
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
Q5-v3 PASS (single-pass glue group-by) 16 groups exact

## timings (median; warmup 3; rul includes per-run verify)

## Q4 mixed-key diagnostic (10,000 random keys, per-lookup average)
rul-sqlite v2 index: 352 ns per lookup | SQLite prepared: 18 µs per lookup

## sqlite query plans (proof the index/scan labels are real)
Q3 indexed: SEARCH events_pk USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)
Q3 scan: SCAN events_clustered
Q4 indexed: SEARCH events_pk USING INTEGER PRIMARY KEY (rowid=?)
Q4 scan: SCAN events_clustered

| query | engine | median |
|---|---|---:|
| Q1 full-scan agg | SQLite (row store, warm cache) | 66.580 ms |
| Q1 full-scan agg | rul Tier2 single-core | 423 µs |
| Q1 full-scan agg | rul Tier2 multicore | 433 µs |
| Q2 filter agg ~1% | SQLite (full scan) | 53.698 ms |
| Q2 filter agg ~1% | rul Tier2 single-core (2 programs) | 804 µs |
| Q2 filter agg ~1% | rul Tier2 single-core + zonemap | 773 µs |
| Q2 filter agg ~1% | rul Tier2 multicore (2 programs) | 1.020 ms |
| Q2c filter agg, clustered | SQLite (scan, no index) | 54.289 ms |
| Q2c filter agg, clustered | rul Tier2 single-core (2 programs) | 789 µs |
| Q2c filter agg, clustered | rul Tier2 single-core + zonemap | 587 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core | 213 µs |
| Q2-diag SUM only, random layout | rul Tier2 single-core + zonemap | 209 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core | 218 µs |
| Q2c-diag SUM only, clustered | rul Tier2 single-core + zonemap | 4 µs |
| Q3 PK range 1000 rows | SQLite (B-tree index) | 134 µs |
| Q3 PK range 1000 rows | SQLite full scan (no-index table) | 53.514 ms |
| Q3 PK range 1000 rows | rul Tier2 single-core (2 programs, full scan) | 1.981 ms |
| Q3 PK range 1000 rows | rul-sqlite v2 (PK index bounds + rul slice sum) | 2 µs |
| Q4 point lookup | SQLite (B-tree index) | 12 µs |
| Q4 point lookup | SQLite full scan (no-index table) | 27.313 ms |
| Q4 point lookup | rul Tier2 single-core (full scan, no index exists) | 1.048 ms |
| Q4 point lookup | rul-sqlite v2 (PK index binary search) | 60 ns |
| Q5 group-by 16 groups | SQLite (single pass) | 501.140 ms |
| Q5 group-by 16 groups | rul Tier2 single-core (32 programs = 32 passes) | 28.130 ms |
| Q5 group-by 16 groups | rul Tier2 multicore (32 programs) | 32.350 ms |
| Q5 group-by 16 groups | rul-sqlite v3 (single-pass glue group-by, u8 category) | 2.189 ms |
| Q4-diag mixed keys (per lookup) | rul-sqlite v2 (PK index binary search) | 352 ns |
| Q4-diag mixed keys (per lookup) | SQLite (prepared, B-tree) | 18 µs |
