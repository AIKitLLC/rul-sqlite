# Bench — rul-test X-Ray Slice 1 (issue #100)

Date: 2026-12-10. Tool: `crates/test-xray/examples/xray_bench.rs`
(`cargo run --release -p rulite-test-xray --example xray_bench`).

## Conditions (read before quoting any number)

- Shared sandbox VM, cgroup-limited to ~1.5 vCPU, 8 GB RAM —
  absolute numbers carry this VM's usual ±20–50% noise; ratios
  within one run are the meaningful signal.
- rustc/cargo 1.100.1, release profile (workspace: opt-level 3,
  thin LTO, codegen-units 1).
- Every figure is the **median of 7 runs** after one warm-up.
- Dataset: synthetic trace, deterministic seed — 42 runs × 25 tests
  × 200 events = **210,000 events**, 1,000 result rows, 37.7 MB of
  JSONL. `run-b` is an exact copy of `run-0`'s streams; `run-c` is
  a copy with one planted payload divergence in test 0 at event 100.
- **Correctness cross-check runs before any timing is trusted:**
  the bench asserts frame == reference == SQLite on the D2 and F1
  outputs. It printed `cross-check: OK` on this run.

## Results

### Load (once per snapshot — reported, not hidden)

| step | time |
|---|---|
| JSONL parse (hand-written parser) | 2,031 ms |
| Snapshot build from parsed trace | 182 ms |
| SQLite insert (same rows, in-memory) | 487 ms |

The parser is the slowest load step (~18 MB/s) — a known Slice 1
limit, documented in the design doc. Snapshot-based analysis only
pays off when the snapshot serves repeated queries; nothing in
this bench claims a win for a single one-shot query over raw JSONL.

### D1 — first-divergence, identical streams (worst case: full walk)

| engine | median | vs frame |
|---|---|---|
| **frame (rullite snapshot)** | **0.472 ms** | — |
| reference (naive rows + sort) | 2.639 ms | 5.6× slower |
| SQLite (self-join on seq) | 81.539 ms | 173× slower |

### D2 — first-divergence, planted at the middle event (position 100 of 200)

| engine | median | vs frame |
|---|---|---|
| **frame (rullite snapshot)** | **0.488 ms** | — |
| reference (naive rows + sort) | 4.485 ms | 9.2× slower |
| SQLite (self-join on seq) | 82.549 ms | 169× slower |

Note the frame path is *not* faster on D2 than D1: extracting the
two streams currently filters the full 210k-row `order` index, so
extraction dominates and the early exit at position 100 saves
little. Documented as the Slice 2 optimisation (per-stream row
ranges at load), not hidden.

### F1 — flake statistics over all results (1,000 result rows)

| engine | median | vs frame |
|---|---|---|
| **frame (group-by over dense codes)** | **0.005 ms** | — |
| reference (naive HashMap) | 0.036 ms | 7.2× slower |
| SQLite (GROUP BY) | 0.271 ms | 54× slower |

F1's dataset is small (1,000 rows): these numbers demonstrate the
shape, not a scale result. The scale claim of this slice rests on
D1/D2.

## Scoped claim for Slice 1

On a 210k-event trace snapshot held in RAM, the frame path finds
the first divergence between two runs of a test **5.6–9.2× faster
than a naive row implementation and ~170× faster than the same
question asked of SQLite as a self-join**, with outputs verified
exact-equal across all three engines before timing. Load-time
costs (parse 2.0 s, snapshot 0.18 s) are paid once per snapshot
and are reported above, not amortised away in the claim.
