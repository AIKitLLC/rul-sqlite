# Concepts — one mental model for rulite

How frames, arenas, epochs and dictionaries fit together, and which
part is ours (glue) vs rul's. Terms are defined in
[`glossary.md`](glossary.md); this page is about how a query *flows*.

## The one-paragraph model

A query arrives as a **frame** — a fixed 16-byte typed value naming a
shape (aggregate kind, value column, filter column, predicate,
threshold). Glue decodes the frame and translates it into a **rul
program**: a small SSA DAG serialised into an **arena** (a flat binary
artifact: header + capability mask + arena descriptors + node frames).
rul's verifier checks the program in one pass; rul's Tier-2 fused
engine then executes it over **SoA f64 columns**, returning **one
scalar**. Anything a single rul program cannot express — GROUP BY,
JOIN, TEXT semantics, persistence — is composed by glue *around* that
kernel, never by forking it. Persistent tables live in the L4 store,
where every commit publishes one new **epoch**; readers pin an epoch
and run frames against that snapshot.

## The pieces, each tied to code

| Concept | Implemented in | Ours or rul's |
|---|---|---|
| Frame format + codec | `crates/frames` (`rulite-frames`) | ours |
| SoA f64 columns, dictionary TEXT, F1 codecs, vector columns | `crates/columns` (`rulite-columns`) | ours |
| PK sorted-array index, zone maps, bloom filters, FTS, exact NearestK | `crates/index` (`rulite-index`) | ours |
| Glue kernels: group-by, hash join, filter aggregates, sketches | `crates/kernels` (`rulite-kernels`) | ours |
| rul program build/verify/execute wrappers, plan cache | `crates/rul-adapter` (`rulite-rul`) — the only native crate that depends on rul | rul (via adapter) |
| `.rl` / `.rul` program representation, verifier, `VerifiedProgram`, Tier-2 fused kernels | the pinned rul fork (`AIKitLLC/rul @ 39bc11d8`, 1.3.1 GA + Phase 4 multi-column zone map) | rul |
| Engine facade tying the above together | `crates/engine` (`rulite-engine`) | ours |
| Epoch store: manifest, atomic commits, maintained aggregates | `crates/store` (`rulite-store`) | ours |
| SQL subset frontend (compiles down to frames) | `crates/sql` (`rulite-sql`) | ours |
| CSV/JSONL/Arrow/Parquet interchange | `crates/interchange` (`rulite-interchange`) | ours |

## A Q1-style query, traced end to end

`COUNT(*), SUM(amount)` over the 1M-row `events` table:

1. **Frame.** The caller builds a frame: kind = aggregate, value
   column = `amount`, no filter. (In the harness this is a `Query`
   value in `rulite-frames`; SQL callers reach the same frame via
   `rulite-sql`.)
2. **Translation.** `rulite-rul` builds *two* rul programs —
   one `ReduceSum`, one count — because a rul program returns exactly
   one scalar. The plan cache (F8) reuses verified programs for
   repeated shapes.
3. **Verification.** rul's verifier checks each program against its
   arena descriptors and capability mask. Cached paths (`PlanCache`,
   `Engine`, `AmountGt`, `RulHost`, `Bm25Index`/`FrozenBm25`, `rulite-vec`,
   and WASM) verify once into `VerifiedHandle` (`rul::engine::VerifiedProgram`
   in Rul v1.3.1) so repeated executions run with `telemetry.verify_ns == 0`
   while still checking runtime input slice bounds on every call.
4. **Execution.** The Tier-2 fused engine streams the `amount` column
   (an SoA `&[f64]` from `rulite-columns`) through the DAG and returns
   the scalar. No rows are materialised.
5. **Epoch discipline (stored tables).** If the table came from the
   store, the reader pinned an epoch first (`Store::reader`), so the
   columns read are one consistent snapshot even if a writer commits
   mid-query.

Where each neighbouring shape diverges:

- **GROUP BY** — rul has no group-by node, so glue runs the
  single-pass kernel in `rulite-kernels` over the key + value columns
  (labelled glue in every claim).
- **TEXT filters / GROUP BY** — TEXT columns are dictionary-encoded
  (L1): the column the engine sees is the f64 *code* column, and glue
  maps codes back to strings only for output.
- **Filters with pruning** — per-tile zone maps / bloom filters in
  `rulite-index` decide which tiles the scan touches; pruned and
  unpruned paths must agree exactly (the harness gates this).

## The boundary rule

If a number depends on it, the docs say whose it is: program
representation, verifier and Tier-2 kernels are **rul**; storage,
indexes, join, group-by composition, the SQL frontend and the epoch
store are **our glue**. rul itself has no index, no persistence, no
transactions and no SQL — those are this repo's layers, and their
limits are stated in the [feature matrix](feature_matrix_sqlite_2026-12-09.md).
