# Bench — Tier-1 kernel harness + re-measurement of rul's 51.53 GB/s claim

Date: 2026-12-11. Tool: `crates/bench/src/bin/t1_harness.rs` — one
command runs every Tier-1 (micro/kernel) measurement:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
export RUSTFLAGS="-C target-cpu=native"   # required; without it kernels measure ~2× slower
cargo build --release --bin t1_harness
./target/release/t1_harness               # sizes 1M + 10M, median of 7 reps
```

This is the Tier-1 harness called for in the multi-tier measurement
plan (Weeks 1–4): a single entry point, a frozen synthetic dataset
per size (fingerprinted below), an independent naive oracle per op,
and **exact-equality gates before any timing** — an op that fails
its gate prints FAIL and its timing is marked INVALID, never quoted.

## Conditions (read before quoting any number)

- Shared sandbox VM, cgroup-limited to ~1.5 vCPU effective (4 vCPUs
  visible), 7 GB RAM, AMD EPYC 9D25. Absolute numbers carry this
  VM's usual ±20–50% noise — and the two runs below show DRAM-bound
  rows swinging 2–3× between runs minutes apart. **Only comparisons
  within one run are meaningful** (standing rule,
  `docs/benchmarks_honestly.md`).
- rustc 1.100.1, release profile (workspace: opt-level 3, thin LTO,
  codegen-units 1), `target-cpu=native`.
- Every figure is the **median of 7 runs** after 3 warmups
  (`rulite_bench::median_time`).
- Datasets are deterministic (splitmix64, fixed seeds) and all
  values are integer-valued f64 (< 2^53), so every sum is exact in
  any accumulation order. Dataset fingerprints (FNV-1a over the
  filter+value columns): 1M rows `0xe1fa941557434e55`,
  10M rows `0xaecaf7b949c194a3`.
- 100M rows were **not** run: the full op set at 100M needs several
  × 800 MB of columns plus oracle copies, over the headroom of a
  7 GB shared VM that is also building the workspace. 1M/10M only;
  a 100M pass belongs on the fixed Tier-1 standard machine when one
  exists.

## Gates

**Exact-equality: ALL PASS, both runs** — every kernel result is
bit-identical to its independent oracle (linear scan, BTreeMap
accumulation, sort-merge join, linear-scan membership — different
algorithms, no shared code with the kernels).

## Results — run 1 (median of 7)

| op | shape | rows | median | ns/row | eff. GB/s | notes |
|---|---|---|---|---|---|---|
| scan+filter agg (`filter_agg_multi`) | filter > 5000, agg value col | 1M | 0.137 ms | 0.14 | 116.91 | count=500389; 16 MB working set — cache-resident, not DRAM |
| scan+filter agg | same | 10M | 13.949 ms | 1.39 | 11.47 | count=4998118 |
| group-by codes (`group_by_codes`) | 1024 codes, uniform | 1M | 21.167 ms | 21.17 | 0.76 | groups=1024 |
| group-by codes | 1024 codes, zipf | 1M | 76.813 ms | 76.81 | 0.21 | groups=1024 |
| group-by codes | 1024 codes, uniform | 10M | 598.448 ms | 59.84 | 0.27 | |
| group-by codes | 1024 codes, zipf | 10M | 506.609 ms | 50.66 | 0.32 | |
| group-by 16 (`group_by_single_pass`) | u8 categories | 1M | 1.898 ms | 1.90 | 4.74 | |
| group-by 16 | u8 categories | 10M | 68.714 ms | 6.87 | 1.31 | |
| hash join pairs (`hash_join_pairs`) | build 100k, probe 1M | 1M | 399.749 ms | 399.75 | — | pairs=1,999,460; GB/s not meaningful for pair emission (output-bound) |
| hash join pairs | build 1M, probe 10M | 10M | 9313.572 ms | 931.36 | — | pairs=20,008,107 |
| semi-join IN (`filter_agg_in`) | code IN (64 of 1024) | 1M | 94.510 ms | 94.51 | 0.17 | count=62262 |
| semi-join IN | same | 10M | 599.678 ms | 59.97 | 0.27 | count=625855 |
| zone-map scan (`filter_agg_pruned`) | uniform, pred > 9000 | 1M | 6.215 ms | 6.21 | 2.57 | tiles skipped 0.0% |
| zone-map scan | uniform, pred > 9000 | 10M | 32.831 ms | 3.28 | 4.87 | tiles skipped 0.0% |
| zone-map scan | clustered-sorted, pred > 9000 | 1M | 0.118 ms | 0.12 | 135.37 | tiles skipped 90.0% — GB/s is LOGICAL (skipped bytes counted) |
| zone-map scan | clustered-sorted, pred > 9000 | 10M | 1.342 ms | 0.13 | 119.21 | tiles skipped 90.0% — LOGICAL |

Honest readings:

- The hash-map-shaped kernels (group-by over 1024 codes, semi-join
  IN via `HashSet`, hash join pair emission) run at 20–930 ns/row —
  they are hash-table-bound, not bandwidth-bound, and the join's
  per-key `Vec` allocation dominates at 10M. These are today's real
  Tier-1 weak spots, now measured in one place.
- The 16-group single-pass group-by is 10–30× faster per row than
  the general code group-by — the specialisation gap is the number,
  not a surprise.
- Zone maps on uniform data skip 0% and the pruned scan is *slower*
  per row than the plain fused filter (tile checks, no skipping) —
  pruning only pays on clustered data, where it pays ~25–50×.

## Re-measurement of upstream rul's 51.53 GB/s claim

**What the claim is** (README, "Verdict on rul's claims"): rul's own
headline workload — *filter > threshold, square, sum over 10M f64* —
reported at **51.53 GB/s "logical" bandwidth with zone maps**.
"Logical" is the load-bearing word: bytes of tiles *skipped* by the
zone map count as processed. It is not a DRAM bandwidth figure.

**What could not be re-run:** rul's own benchmark program and dataset
are not in this repo (the upstream rul checkout is a gitignored,
absent directory here), and rul's bench machine is not this shared
VM. The exact upstream measurement therefore cannot be replayed —
element (c) of the verdict.

**What was measured instead** — the same workload shape, rebuilt
faithfully, on this VM (10M f64, values uniform in [0, 100),
threshold 50; two runs, median of 7 each):

| form | run 1 | run 2 | reading |
|---|---|---|---|
| Plain scan, no skipping (tight filter/square/sum loop) | 2.80 GB/s eff. | 1.29 GB/s eff. | the DRAM-side reality of the shape on this VM; swings 2× between runs |
| Zone-map scan over the sorted column, **logical** GB/s (skipped tiles counted), 51% of tiles skipped | 25.39 GB/s | 26.36 GB/s | stable across runs — skip-rate-bound, not DRAM-bound |
| Zone-map scan, clustered data, 90% of tiles skipped (pred > 9000 shape above) | 119.21 GB/s logical | 124.76 GB/s logical | the same machinery *exceeds* the claim at a higher skip rate |

**Verdict: (b) — lower under the claim's own shape, and the claim is
a skip-rate figure, not a machine constant.**

- Under the closest faithful reconstruction (≈51% skip), this VM
  measures **≈25–26 GB/s logical — about half of 51.53 GB/s**.
- At 90% skip the identical code path measures **≈119–125 GB/s
  logical**, i.e. the claim is *exceeded* by changing only the data
  shape. A figure that moves 5× with the skip rate cannot be
  verified or refuted as an absolute number; it can only be quoted
  with its skip rate and data shape attached.
- The non-skipping form of the same shape measures **1.3–2.8 GB/s**
  effective on this VM — two orders of magnitude below the headline
  figure, which is the honest distance between "logical bandwidth
  with zone maps" and bytes actually read.

So the claim **stays UNVERIFIED as an absolute number** (rul's exact
bench cannot be replayed from this repo), the **mechanism is
confirmed** (fused scans are fast; zone-map skipping produces very
large logical-bandwidth figures on clustered data), and any future
citation must carry the skip rate + data shape + machine, per the
repo's no-unscoped-claims rule. The README and
`docs/benchmarks_honestly.md` labels are updated to point here.

## Not covered (no such kernel exists — not measured, not implied)

- A standalone **set-intersection** kernel over dictionary-encoded
  columns. The columnar semi-join that exists is `filter_agg_in`
  (measured above); the FTS posting-list intersection in
  `rulite-index::fts` is a text-search path, out of Tier-1 columnar
  scope.
- 100M-row datasets (RAM headroom, see Conditions).
- Anything multicore: every kernel above is single-threaded as it
  exists in the tree today (`group_by_parallel` is exercised by the
  main harness, not repeated here).
