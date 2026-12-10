
## ARCADE Rul metrics — grouped path (#108 P2c, 2026-12-10)

Same dogfood graph (925 nodes / 3,059 edges), release, medians
(per-group n=3, grouped n=15), `examples/grouped_bench.rs`:

| path | median | runs/passes | row-visits |
|---|---|---|---|
| per-group Rul programs | 295.31 ms | 9,767 | 29,849,511 |
| grouped CAS intrinsic | 1.63 ms | 8 | 22,338 |

Report output is byte-identical between the paths (gate test).
Scorecard line "Rul metrics ≤ 5 ms post-group-by": MET at this
scale. Caveats: grouped path is exact only for ≤ 65,536 dense
groups per family (checked; fallback is automatic); absolute
numbers from a shared 1.5-vCPU VM.

## ANN prototypes vs the #9 bar (#108 P3, 2026-12-10)

Bar (#9/#34/#35): recall@10 ≥ 0.95 at ≥ 49.3 q/s, 1M × 128,
dataset `gen_embeddings` (uniform in [-1,1)^128 — NO cluster
structure; the known worst case for ANN). Bench modes:
`vector_bench ivf` / `vector_bench hnsw`; medians of 21;
recall over 32 queries. Session VM was loaded (same-session
exact L2: 73.2 q/s @100k, 2.50 q/s @1M vs 9.86 recorded in a
quiet session) — ratios are the signal, absolutes are not.

IVF (nlist 256 @100k / 1024 @1M, k-means++ seed 0x1BF05EED):

| scale | nprobe | recall@10 | q/s |
|---|---|---|---|
| 100k | 1 / 4 / 16 / 64 | 0.041 / 0.128 / 0.287 / 0.625 | 8817 / 1965 / 644 / 110 |
| 1M | 1 / 4 / 16 / 64 | 0.006 / 0.056 / 0.159 / 0.431 | 2806 / 99 / 10.8 / 4.6 |
| 100k+1M filtered (id%16==7, nprobe 16) | | 0.150 | |

Build: 40.7 s @100k, 571 s @1M. Filtered recall is WORSE than
unfiltered (0.150) — probed cells hold ~1/16 selected rows.

HNSW (M=16, efC=200, 100k only — build 759.8 s extrapolates
to ~127 min @1M, not run):

| ef | recall@10 | q/s | × exact (same session) |
|---|---|---|---|
| 50 | 0.359 | 676.7 | 11.1× |
| 200 | 0.650 | 358.3 | 5.9× |
| 800 | 0.897 | 91.7 | 1.5× |
| filtered ef 200 | 0.950 | | |

Verdict: **the bar is MISSED by both prototypes.** Recall 0.95
needs probing/visiting most of the data on uniform 128-dim
vectors (ef ≳ 2000 → ratio < 1×). Per #34 claim scope the only
publishable wording is "ANN prototypes exist; measured
recall/throughput are in PR #113". **No wiring**: ANN stays
out of vector_search and codegraph nearest; exact remains the
only path. #9's ANN stage stays open; a future attempt should
start from a clustered/real-embedding dataset, where these
same prototypes would behave completely differently.
