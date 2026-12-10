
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
