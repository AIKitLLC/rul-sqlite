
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

> **Historical.** These two prototypes missed the bar. Opt-in SQ8 and SQ4 indexes met it on 2026-12-21:
> [`bench_compare_2026-12-21_ann.md`](bench_compare_2026-12-21_ann.md). Exact search stays the default.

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

## Scale + dogfood results (#108 P5, 2026-12-10)

External-client dogfood (`crates/mcp/tests/stdio_dogfood.rs`,
spawns the real server binary): initialize → ingest this repo
→ vector_search / blast_radius / arcade_report → worktrees at
HEAD~6 and HEAD → arcade_delta. **Every step byte-/row-equal
to the direct APIs.** PASS (15.2 s in debug).

Synthetic scale dogfood (`examples/scale_bench.rs`, seeded;
medians not taken — single runs on a shared VM, treat as
orders of magnitude):

| metric | 10,200 nodes / 49,992 edges | 102,000 nodes / 499,991 edges |
|---|---|---|
| ingest | 233.8 ms | 2,210.9 ms |
| nearest direct / Rul | 1.95 / 74.28 ms | 14.77 / 999.10 ms |
| expand direct hops 1/2/3 | 0.01 / 0.03 / 0.16 ms | 0.02 / 0.03 / 0.19 ms |
| expand Rul hops=1 | 3,666 ms (1.02e9 row-visits) | not run (~5.1e10 projected) |
| blast direct k=5 h=1 | 1.85 ms | 10.00 ms |
| blast Rul k=5 h=1 | 18,020 ms | not run |
| report oracle | 41.9 ms | 377.1 ms |
| report Rul grouped | 20.8 ms (equal) | NOT AVAILABLE (see below) |
| full report JSON | 2.51 MB | 25.41 MB |
| summary report JSON | 20.5 KB | (summary mode added) |

Findings:
1. **Report size breaks at scale** → summary mode shipped
   (`arcade_report mode="summary"`: headline blocks + top-50
   fans; 122× smaller at 10k). Full mode stays the canonical
   byte-exact form.
2. **Grouped counting ceiling**: at V=102,000 the fan
   per-kind family needs 408,000 groups > the intrinsic's
   65,536 cap → the Rul report falls back to per-group
   programs (~1e11 row-visits, not run). The grouped path is
   exact up to 16,384 nodes. Lifting this needs RFC #78's
   segmented reduction.
3. **Rul BFS is the deepest remaining gap (G2)**: one hop at
   10k nodes = 1.02e9 row-visits / 3.7 s; blast radius 18 s
   vs 1.85 ms direct (adjacency). The MCP graph tools use the
   Rul path per the Rul-first directive — at repo scale
   (1,175 nodes) that is the 1.28 s measured in P1; at 10k+
   it is not viable until a traversal primitive exists.
4. Rul nearest is 38–68× the direct kernel (per-row program
   runs + per-execute re-verify, the F8 finding) — rows agree
   exactly; the direct kernel remains the hot path.

## Final scorecard vs #108

| line | target | measured | verdict |
|---|---|---|---|
| MCP overhead | ≤ 1.2× | 1.00× / 1.20× / 1.06× (P1) | MET (vector at ceiling) |
| Rul metrics post-group-by | ≤ 5 ms | 1.63 ms @925 nodes; 20.8 ms @10k; unavailable @100k (cap) | MET at dogfood scale; ceiling recorded |
| hybrid ≤ 1 ms @10k/50k | ≤ 1 ms | direct 1.85 ms; Rul path 18.0 s | MISSED (direct close; Rul BFS = gap G2) |
| ANN | recall ≥0.95 @ ≥49.3 q/s | IVF 0.431 / HNSW 0.897 max | MISSED (P3); met later by SQ8/SQ4, see [2026-12-21](bench_compare_2026-12-21_ann.md) |
| frame path regression | ≤ 3% | frame code untouched; Q gates bit-exact throughout | MET |
| workspace quality | green | 175 passed / 0 failed (full workspace, incl. stdio dogfood) | MET |
