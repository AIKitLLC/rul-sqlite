# Reproducible floating frame reductions

Native and WebAssembly sum frames split their input into fixed 262,144-row
Rul leaves, with a short final leaf. Each leaf evaluates the original local
expression and reduction on one Rul worker. Split the leaf list at its
midpoint recursively. Merge left and right in that order. A worker budget
can change where a task runs but never the operands of an addition. Small
inputs keep one leaf. For a verified native ArenaInput → ReduceSum the
adapter passes each input tile directly to Rul's own f64x8 stencil,
skipping the temporary register copy. The tile order remains identical. Inside a leaf the pinned Rul implementation retains
its fixed SIMD and 1,024-row tile order. This is a balanced tree over
blocks. It does not promise correctly rounded sums or element-wise pairwise
summation.

The same sum feeds AVG, followed by division by the count. The tree accepts
only frame operations with no multiply or FMA and uses strict floating
addition. The packed Q2 integer path has a separate proof that every sum is
exact through 2^53. No unordered mode is enabled. The dense 16-bucket
frame splits the row interval at the midpoint until at most 65,536 rows
remain. Both builds use the same count and sum merge code.

Scope is the existing Rul scalar frame path and dense group frame.
There is no VAR frame in the current vocabulary. Arbitrary assembled
programs, direct telemetry calls, SQL and general hash grouping are
outside this contract. WebAssembly runs on one thread.

## Check the bit patterns

Build with the pinned wasm-bindgen CLI, then run these commands from the
repository root.

```sh
bash wasm/build.sh
cargo run --locked --release -p rulite-engine --example tree_parity > native-bits.txt
node wasm/tree.test.mjs < native-bits.txt
```

The input mixes large values, cancellation and fractional amounts across
4,194,307 rows. The native example requires identical bits with 1, 8 and
16 workers before it emits any results. Node compares each result with
the actual module. The 19 outputs cover sum, mean, a filtered sum and all
16 group sums.

## Measure an implementation change

The Frame delta workflow checks out the base and proposed merge on one
runner, builds the same [prepared Q1/Q2/Q5 probe](../../../scripts/bench_compare/frames/frame_check.rs)
against each revision with native CPU flags, and runs [compare.py](compare.py).
The probe validates every count and sum. Eight warmup blocks precede 400
alternating pairs of five measurements. Any median over 103% of its base
fails the job. Download the frame-delta artifact for both revisions, raw
samples and hardware. The parallel Feature report job runs the historical
competitor comparison on a separate runner. Compare measurements within each run.

## Paired release evidence

[The hosted gate](https://github.com/AIKitLLC/rul-sqlite/actions/runs/49021646225)
compared base `cacf954` and merge preview `44464d1` on the same Xeon Platinum
8573C. [Raw nanoseconds](rul-tree-samples.json) contain two arrays in
before/after order. Each row holds Q1, Q2 and Q5. The [gate output](rul-tree-delta.txt)
reports medians of the 2,000 validated rows per side. To recompute them
from the repository root, run the following command.

```sh
python3 - <<'PYTHON'
import json, statistics
with open("docs/checks/frame/rul-tree-samples.json") as f:
    samples = json.load(f)
for i, q in enumerate(("Q1", "Q2", "Q5")):
    old, new = [statistics.median(row[i] for row in run) for run in samples]
    print(q, old, new, f"{new / old - 1:+.2%}")
    assert new <= old * 1.03
PYTHON
```

The [feature comparison](../../bench_compare_2026-12-12_run0003.md) runs on another host.
Its historical delta includes machine and load differences. The public
[head-to-head](../../benchmark.json) comes from the integrated main build.
Use the paired run above to attribute a change to this implementation.
