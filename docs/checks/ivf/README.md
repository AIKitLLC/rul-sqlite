# IVF prototype measurements, 12 December 2026

The prototype misses the #9 target on this workload. No measured
1M configuration achieved 95% recall at 49.3 queries/s and five
times same-session exact throughput. Search is unchanged. The change
groups eight centroids per block during training and assignment, keeping
the summation order within each distance. Build time covers training,
assignment and posting lists. It excludes generation of the vectors.

Apple M1, 16 GB, macOS 26.7.3, Rust 1.100.1, release, native CPU.
Two passes in opposite orders on the same shared machine. Each column
uses an independent process. Values are queries/s from the median of
21 timed calls with different queries and rotated probe order.
Recall counts exact top-ten row IDs recovered across all 32 queries.
All returned row IDs have matching ordered hashes across all four runs.
The full-probe result must equal exact including distances.
The two search passes show variability and do not establish a speedup.

The 128-dimensional embeddings use EMBED_SEED and the queries use
EMBED_SEED XOR 0x51EED. The filter keeps row IDs congruent to 7 modulo
16. Training uses 128 cells, at most 12 iterations and a sample of
16,384 rows with seed 0x1BF05EED. This is synthetic squared L2 only.

| Rows | Build before A (s) | After A | After B | Before B |
|---:|---:|---:|---:|---:|
| 100000 | 3.052 | 0.974 | 0.937 | 3.003 |
| 1000000 | 13.483 | 2.613 | 2.650 | 11.263 |

| Rows | Filter | Probes | Hits /320 | Recall | Before A | After A | After B | Before B |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 100000 | none | exact | 320 | 100.00% | 305.19 | 312.96 | 312.32 | 310.88 |
| 100000 | none | 1 | 14 | 4.38% | 5625.88 | 5736.12 | 6094.48 | 6182.38 |
| 100000 | none | 4 | 40 | 12.50% | 1810.23 | 1932.68 | 1989.55 | 1981.67 |
| 100000 | none | 16 | 110 | 34.38% | 436.91 | 498.73 | 486.69 | 498.95 |
| 100000 | none | 64 | 248 | 77.50% | 97.69 | 108.98 | 102.35 | 110.65 |
| 100000 | none | 128 | 320 | 100.00% | 303.23 | 311.81 | 305.73 | 312.51 |
| 100000 | 1/16 | exact | 320 | 100.00% | 1728.86 | 1463.33 | 1635.66 | 1821.22 |
| 100000 | 1/16 | 1 | 6 | 1.88% | 30612.87 | 31250.00 | 33195.02 | 34285.32 |
| 100000 | 1/16 | 4 | 32 | 10.00% | 19339.37 | 20887.73 | 21428.42 | 21938.00 |
| 100000 | 1/16 | 16 | 88 | 27.50% | 7418.84 | 7144.95 | 7774.54 | 8307.37 |
| 100000 | 1/16 | 64 | 241 | 75.31% | 1744.31 | 1871.49 | 1714.04 | 2133.33 |
| 100000 | 1/16 | 128 | 320 | 100.00% | 1532.37 | 1477.65 | 1588.67 | 1798.02 |
| 1000000 | none | exact | 320 | 100.00% | 38.09 | 37.08 | 35.20 | 37.64 |
| 1000000 | none | 1 | 19 | 5.94% | 560.60 | 542.45 | 496.96 | 550.17 |
| 1000000 | none | 4 | 46 | 14.38% | 157.54 | 148.71 | 140.59 | 161.80 |
| 1000000 | none | 16 | 120 | 37.50% | 37.29 | 38.29 | 35.62 | 38.75 |
| 1000000 | none | 64 | 272 | 85.00% | 9.36 | 9.67 | 8.77 | 9.79 |
| 1000000 | none | 128 | 320 | 100.00% | 38.34 | 38.50 | 34.54 | 37.66 |
| 1000000 | 1/16 | exact | 320 | 100.00% | 145.33 | 151.99 | 151.34 | 143.93 |
| 1000000 | 1/16 | 1 | 13 | 4.06% | 3963.02 | 3668.59 | 3786.69 | 3816.79 |
| 1000000 | 1/16 | 4 | 38 | 11.88% | 1842.19 | 1839.22 | 1787.97 | 1792.11 |
| 1000000 | 1/16 | 16 | 124 | 38.75% | 592.81 | 598.19 | 542.23 | 551.31 |
| 1000000 | 1/16 | 64 | 260 | 81.25% | 155.03 | 157.20 | 149.75 | 153.49 |
| 1000000 | 1/16 | 128 | 320 | 100.00% | 143.94 | 158.12 | 165.44 | 146.92 |

Run `RUSTFLAGS="-C target-cpu=native" cargo run --release --locked -p rulite-bench --bin ivf_curve`.
For the baseline, copy the same benchmark source into the parent
checkout before building. The JSONL files next to this report contain
the timings, hit counts and ordered row hashes. A probe value of zero
denotes exact. The frame comparison uses five alternating sets of
2,000 samples per side at one million rows. Pooled median deltas for
Q1, Q2 and Q5 were −1.23%, −0.83% and −0.11% respectively.
