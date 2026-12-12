# rul-test X-Ray — Slice 1 design (issue #100)

Date: 2026-12-10. Status: implemented in `crates/test-xray`
(package `rulite-test-xray`), Draft PR, Refs #100. This is Slice 1
of 4 — **trace schema + exact processor core. No JVM agent yet.**

## What Slice 1 is

The spec's Layer 3 (exact processor) built and gated *before* any
capture machinery exists, so the analytics core is proven correct
against oracles while Slice 2's scheduler is still on paper:

- the trace event model (spec Layer 3 schema, unchanged),
- a JSONL → rullite snapshot loader (JSONL = source of truth,
  snapshot = derived and rebuildable, the project's standing rule),
- two frame analyses — **first-divergence diff** and **flake
  statistics** — each paired with a naive reference implementation
  written independently (row structs + HashMap, no shared code) as
  the correctness oracle,
- deterministic synthetic trace generation for gates and bench.

## Event schema

One row per event; streams are scoped to a **(run, test)** pair
(`logical_seq` restarts per test within a run, so a run alone does
not identify a stream — this scoping is the one deliberate
refinement of the spec text, which said "two runs"; every query
takes `test_id` explicitly).

| field | snapshot storage | notes |
|---|---|---|
| `run_id` | dictionary code (f64 SoA) | via `rulite-columns` `Dictionary` |
| `test_id` | dictionary code (f64 SoA) | |
| `thread_id` | i64 column | as reported by the monitor |
| `logical_seq` | u64 column | per-(run, test) sequence |
| `event_kind` | dictionary code (f64 SoA) | FIELD_READ/WRITE, MONITOR_*, WAIT, NOTIFY, TIME_READ, RANDOM_DRAW, ... |
| `object_id`, `field_id` | i64 columns | 0 = none |
| `location_id` | dictionary code (f64 SoA) | `File.java:line` |
| `vc_hash` | **u64 column** | see decision 1 |
| `payload_i64` | i64 column | kind-specific payload |

Outcomes are separate records (`{"type":"result", ...}` JSONL
lines) in a results table sharing the run/test dictionaries:
`(run_code, test_code, passed)`.

## Design decisions

1. **`vc_hash` is a u64 column, not an f64 code.** A vector-clock
   hash is a full 64-bit value; f64 cannot represent it exactly
   above 2^53. Exactness beats layout uniformity. (The loader's
   first version routed `vc` through i64/f64 parsing and clamped
   every large hash — the round-trip gate caught it; the parser now
   has a dedicated u64 path. Recorded here so the mistake is not
   repeated in Slice 2's writer.)
2. **The event signature excludes `run_id` and `test_id`.** Two
   runs being diffed differ in run id by definition, and the query
   is already scoped to one test. Everything else — thread, kind,
   object, field, location, vc_hash, payload, and `logical_seq`
   itself — must match.
3. **`flip_rate` is a defined ratio, not a sampled estimate:**
   `0.0` for single-outcome tests, else
   `2 * min(passes, fails) / runs`. A deterministic function of
   integer counts, computed by one fixed formula in both the frame
   path and the oracle, so the gate compares f64 bit-exactly.
4. **Malformed JSONL is a hard error with a line number.** A
   silently dropped event would corrupt every downstream exact
   gate; a monitor that cannot fill a field omits it (defaults
   apply) instead of the loader guessing.
5. **The snapshot prebuilds one `order` index** — row indices
   sorted by (run_code, test_code, logical_seq) — at load time;
   analyses walk it instead of re-sorting per query. (The sort key
   gained its `test_code` component in the row-ranges follow-up —
   see Known limits — so each (run, test) stream is one contiguous
   range of the index.)
6. **Zero new external dependencies.** The crate depends only on
   `rulite-columns`. JSONL is a flat object per line with a fixed
   key set, parsed by a hand-written minimal parser; `rusqlite`
   appears only as a dev-dependency (bench/test baseline).

## Known limits of Slice 1 (honest list)

- **Divergence queries are O(total events) per query** — RESOLVED
  by the row-ranges follow-up (2026-12-11, stacked on Slice 2).
  `run_rows` used to filter the full `order` index to extract one
  stream; the snapshot now stores per-(run, test) row ranges at
  load (`stream_ranges`, 16 bytes per stream) and extraction is a
  binary search + slice copy, O(stream length) per query. On the
  bench dataset the frame divergence path went from ~0.47–0.53 ms
  to ~0.003–0.005 ms (same-session BEFORE/AFTER in
  `docs/bench_xray_rowranges_2026-12-11.md`). The win reported in
  the Slice 1 bench doc existed *despite* this limit, not because
  it was hidden.
- **The hand-written JSONL parser is slow** (~18 MB/s on the bench
  VM; 2.0 s for the 37.7 MB bench trace). Parsing is a load-time,
  once-per-snapshot cost and the snapshot build itself is fast
  (0.18 s), but a production monitor writer should emit traces the
  loader streams faster — or Slice 2 should add a binary trace
  format beside JSONL. Not optimised in Slice 1 on purpose: the
  slice's claim is exactness of the processor, not ingest speed.
- **Flake statistics in the bench are over only 1,000 result rows**
  — the F1 numbers show the shape (group-by over dense codes), not
  a scale result. Event-side workloads (D1/D2) carry the scale
  claim of this slice.
- No race detection yet: `vc_hash` is captured and compared, but
  happens-before analysis is Slice 3, exactly as the spec orders.

## How Slice 2 plugs in

The JVM agent + deterministic scheduler (Slice 2) is a *writer*:
it must emit JSONL in exactly this crate's format (or call
`TraceSnapshot::from_trace` in-process), with `logical_seq` assigned
by the scheduler's grant order and `vc_hash` computed from the
scheduler's vector clocks. Nothing in this crate changes when the
scheduler arrives — that separation is the point of doing the
processor first. The scheduler spike's gate (1,000 byte-identical
replays) will be checked by feeding its traces through
`first_divergence` and requiring `Identical` for every same-seed
pair.

## Gates (all green at the Slice 1 PR)

10 exact-equality/integration gates in `crates/test-xray/tests/gates.rs`:
identical streams, planted divergence at positions 0/1/25/49,
length mismatch, empty trace, single event, exact flake counts
(generator pattern verified by hand: test *t* fails in run *r* iff
`(r+t) % 7 == 3`), no-flip stats, JSONL round-trip losslessness,
unknown-run semantics, malformed-line rejection. Frame == reference
in every gate; the bench binary additionally cross-checks
frame == reference == SQLite on its dataset before printing a
single timing.
