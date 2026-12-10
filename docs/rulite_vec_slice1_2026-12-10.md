# rulite-vec Slice 1 — design, gates, bench (issue #102)

Date: 2026-12-10. Branch `feat/rulite-vec-slice1`, stacked on
Draft PR #105 (`feat/rulite-mcp-frame`) because the rul-adapter
path this slice consumes (`assemble_rul` / `check_cap_none` /
`run_assembled`, plus this slice's additive `build_filter_mask_
program` / `run_assembled_mask`) lives there until #105 merges.
Design decisions and the bottleneck analysis live in
`crates/vec/ADR-001.md`; this doc is the measurement record.

## What shipped

- `crates/vec` (`rulite-vec`): collections over `rulite-store`
  snapshots — `open` / `create_collection(dim, metric, meta)` /
  `insert` / `flush` / `search(query, k, filter)`; u64 ids
  (exact hi/lo f64 split), L2 + cosine, named f64 metadata.
- Filter-then-search is Rul-first (Amendment 1 to #102): the
  filter is a CAP_NONE Rul mask program, gated through
  `assemble_rul` and run on the Rul engine; the distance/top-k
  kernel is `rulite_index::nearest_k` over the Rul-produced
  selection (the recorded kernel boundary — Rul has no f32
  vector arena and no top-k node).
- `crates/rul-adapter`: additive `build_filter_mask_program` +
  `run_assembled_mask` (no existing code changed).

## Gates

- **Exact-equality** (`crates/vec/tests/exact_gate.rs`, 6
  tests): unfiltered search vs a naive brute-force oracle, both
  metrics, k ∈ {1, 10, 100, 5000}; filtered search for every
  predicate (Gt/Ge/Lt/Le/Eq), multi-predicate AND, same-column
  ranges, empty selections; post-reopen bit-exactness across
  BOTH flush paths (bulk + append); cosine zero-vector rule;
  full-u64 id round-trip; duplicate-id and validation errors.
  Adapter gate: mask program bit-exact vs naive predicate
  evaluation, including the `.rls` roundtrip through
  `assemble_rul` (10/10 rulite-rul tests).
- **Kill -9** (`crates/vec/tests/kill_recovery.rs`): a worker
  process flushing 60k-row batches is SIGKILLed after its second
  committed epoch; the store reopens cleanly, holds a whole
  number of committed batches, and search (filtered and
  unfiltered) is bit-exact vs the naive reference over exactly
  the surviving rows.
- **Frame-path regression**: no frame-path code changed (the
  diff touches only `crates/rul-adapter` additively and adds
  `crates/vec`); `cargo test --workspace` green (see the PR for
  the tally). The full `scripts/bench_compare` harness run is
  the issue close-out requirement and is still owed, per the
  precedent PR #105 set for draft slices.

## Bench — BEFORE (raw NearestK frame) vs AFTER (rulite-vec)

Method (per `docs/benchmark_protocol.md`): dataset
`gen_embeddings` (splitmix64, EMBED_SEED), query = row 0 of a
differently-seeded generation, k = 10, medians of 11 rounds
after 2 warmups, and **every AFTER round asserted bit-exact
against BEFORE before its timing was accepted**. Machine: the
shared sandbox VM (~1.5 vCPU, 8 GB RAM, 6.4 GB shared cell) —
absolute numbers move with tenant load (BEFORE L2 at 1M×128
read 106–202 ms across the day's runs); the within-session
BEFORE→AFTER relationship is the signal. A quiet-VM re-run is
owed before quoting any absolute number, as with PR #105.

### 1M × 128 (two same-session runs, final code)

| path | run | BEFORE ms (q/s) | AFTER ms (q/s) | overhead |
|---|---|---:|---:|---:|
| L2 unfiltered | A | 121.4 (8.24) | 131.6 (7.60) | +8.4% |
| L2 unfiltered | B | 106.4 (9.40) | 111.2 (8.99) | +4.5% |
| L2 filtered, cat=3 (62,500 rows) | A | 12.0 (83.7) | 13.1 (76.1) | +9.9% |
| L2 filtered, cat=3 (62,500 rows) | B | 12.0 (83.7) | 11.6 (86.4) | −3.2% |
| Cosine unfiltered | A | 185.8 (5.38) | 159.6 (6.26) | −14.1% |
| Cosine unfiltered | B | 174.9 (5.72) | 131.8 (7.59) | −24.7% |

Verdict vs the spec target (≤10% overhead at 1M×128): **met on
both L2 paths in both runs** (+4.5…+8.4% unfiltered,
−3.2…+9.9% filtered — i.e. at the target's edge and inside VM
noise). The cosine rows are **not interpretable** on this VM:
BEFORE cosine medians for identical work swung 175–289 ms
across the day while AFTER stayed 132–209 ms, so no cosine
overhead claim is made either way.

Product-surface costs at 1M×128 (two collections, L2 + cosine):
ingest 1M rows ×2 + 2 flushes = 22.7 s (`vec_ingest`, the real
insert/flush path); store on disk 1,088,001,031 B; reopen
(verify + load) 5.8–8.9 s across runs.

### 1M × 768 — BEFORE measured; AFTER blocked by a store wall (measured)

BEFORE: L2 unfiltered **920.5 ms (1.09 q/s)**; L2 filtered
**81.8 ms**. AFTER at this scale could not be run on this VM:
ingesting through the product flush OOM-killed three times
inside `rulite-store`'s commit (its serialisation materialises
the whole vector column as one `Vec<u8>` beside the live
column: peak ≈ 2× the 2.93 GB column bytes), and opening a
materialised 1M×768 store OOM-killed repeatedly in the store's
read path (whole-file buffer + parsed column, same ~2× peak)
against the cell's 6.4 GB shared limit with ~1.8 GB of baseline
tenants. The store fixture for the attempt was built by
`vec_materialize`, a streaming writer emitting byte-identical
store formats (3,104,000,479 B); it is a bench fixture builder,
not a product path.

Substitute measurement at **500k × 768** (identical protocol;
store materialised the same way, 1,552,000,473 B; reopen 8.4 s):

| path | BEFORE ms (q/s) | AFTER ms (q/s) | overhead |
|---|---:|---:|---:|
| L2 unfiltered | 469.9 (2.13) | 423.2 (2.36) | −9.9% |
| L2 filtered, cat=3 (31,250 rows) | 47.6 (21.0) | 44.8 (22.3) | −5.8% |

So at dim 768 the product surface shows no measurable overhead
beyond noise at 500k rows, and the 1M row blocker is a
rulite-store memory-shape issue, quantified above — **follow-up
recorded: streaming commit writer + streaming read in
rulite-store** (chunked bounded buffers; on-disk formats
unchanged). It is also bottleneck #1 in ADR-001, where the
Slice 2 mitigation (delta segments) is noted.

### WASM

`cargo build -p rulite-vec --target wasm32-unknown-unknown`
fails inside the pinned `rul` (rev ca578a4) itself — host-path
code that does not compile for wasm32, the same reason the
production WASM crate vendors a patched rul; `rulite-store`'s
std::fs persistence is the second blocker. WASM parity is
Slice 4's deliverable per the spec; Slice 1 claims none.
