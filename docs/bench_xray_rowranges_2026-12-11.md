# Bench — rul-test X-Ray per-stream row ranges (issue #100)

Date: 2026-12-11. Tool: `crates/test-xray/examples/xray_bench.rs`
(`cargo run --release -p rulite-test-xray --example xray_bench`) —
the unchanged Slice 1 bench; the only code change under it is the
snapshot's stream-extraction path.

## What changed

Slice 1's `run_rows` extracted one (run, test) stream by filtering
the snapshot's full `order` index: O(total events) per divergence
query, and on the 210k-event bench dataset that scan dominated the
frame path's time. The snapshot now prebuilds **per-stream row
ranges** at load: the `order` sort key is
(run_code, test_code, logical_seq), so each stream is contiguous,
and one extra load-time walk records
`stream_ranges: Vec<StreamRange>` (run_code, test_code, start,
end — 16 bytes per stream). `run_rows` is now a binary search plus
a slice copy: O(stream length). Public API and behaviour are
unchanged; a new gate (`gate_stream_ranges_match_brute_force`)
pins `run_rows` output to a brute-force extraction from the raw
trace for every (run, test) pair.

## Conditions (read before quoting any number)

- Same bench protocol as Slice 1: shared sandbox VM (~1.5 vCPU),
  median of 7 runs after one warm-up, deterministic synthetic
  dataset — 42 runs × 25 tests × 200 events = **210,000 events**,
  1,000 result rows, 37.7 MB JSONL.
- BEFORE and AFTER were measured **in the same session on the same
  VM state**, two bench runs each, immediately before and after the
  change. (The VM was faster this session than on 2026-12-10 —
  e.g. JSONL parse 0.62–0.79 s vs 2.03 s — so compare within this
  table, not against the Slice 1 doc's absolutes.)
- The bench's cross-check (frame == reference == SQLite on D2/F1)
  printed OK on every run, BEFORE and AFTER.

## Results

### Load — the trade-off, stated

| step | BEFORE (2 runs) | AFTER (2 runs) |
|---|---|---|
| Snapshot build from parsed trace | 63.4 / 79.3 ms | 76.9 / 49.8 ms |

The ranges build (one O(rows) walk after the sort) is **inside the
run-to-run noise**: no measurable load regression on 210k rows.
Memory cost is exact, not measured: 16 bytes × number of streams
(1,050 streams on this dataset ≈ 17 KB). JSONL parse and SQLite
insert are untouched by the change.

### D1 — first-divergence, identical streams (full walk of both streams)

| path | BEFORE | AFTER |
|---|---|---|
| **frame (rullite snapshot)** | **0.504 / 0.469 ms** | **0.004 / 0.005 ms** |
| reference (naive rows + sort) | 3.030 / 2.218 ms | (unchanged code) |
| SQLite (self-join on seq) | 24.200 / 25.243 ms | (unchanged code) |

### D2 — first-divergence, planted at the middle event (position 100 of 200)

| path | BEFORE | AFTER |
|---|---|---|
| **frame (rullite snapshot)** | **0.534 / 0.507 ms** | **0.003 / 0.003 ms** |
| reference (naive rows + sort) | 2.845 / 2.690 ms | (unchanged code) |
| SQLite (self-join on seq) | 25.093 / 26.886 ms | (unchanged code) |

D1 ≈ D2 in Slice 1 because extraction dominated; AFTER, both are
the cost of copying two 200-row slices and walking ≤ 200 events.
Note the AFTER absolutes (3–5 µs) are near the bench timer's
practical resolution — the robust claim is the *complexity* change
and the ~100× same-session ratio, not the third significant digit.

### F1 — flake statistics (does not use stream extraction)

| path | BEFORE | AFTER |
|---|---|---|
| frame | 0.005 ms | 0.008 / 0.005 ms |

Unchanged, as expected — included so the table cannot be read as
cherry-picking the workloads that improved.

## Scoped claim for this change

On the 210k-event bench snapshot, first-divergence between two
runs of a test drops from ~0.5 ms to ~0.004 ms (**~100×,
same-session**) because stream extraction no longer scans all
210,000 index rows to reach a 200-event stream. The cost is 16
bytes of index per stream and a load-time walk that is not
measurable against snapshot-build noise at this scale. All 10
Slice 1 exact-equality gates pass unchanged, plus one new gate
pinning the ranges to brute-force extraction.
