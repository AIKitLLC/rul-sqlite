# Compatibility roadmap — full SQLite compatibility, frame-first

Decision (Tony, 2026-12-09): **full compatibility is still required, but
the frame path for agents is always the preferred path.**

## The one architectural rule

There is exactly **one execution path**: typed query frames → rul
programs / glue kernels → results.

- The **frame API is canonical**. Agents and code call frames directly.
  It is the fastest path (no text, no parsing, no ambiguity) and the
  path all benchmarks in this repo measure.
- **SQL is a frontend, never an engine.** A SQL parser, when it lands,
  compiles SQL text *down to the same frames* and executes through the
  identical path. There will never be a second, SQL-only execution path
  to maintain or optimise.
- **No compatibility feature may slow the frame path.** Perf gate: any
  change that regresses the frame-path benchmarks (Q1–Q5, Q4-diag) by
  >3% in the harness does not merge. Compatibility lives in layers
  *around* the core, not inside its hot loops.

## Layers, in implementation order (value ÷ cost)

### L1 — TEXT via dictionary encoding
- String columns stored as dictionary (unique strings once) + a u32/u16
  code column (SoA, fixed width — SIMD layout preserved).
- Supports: equality / IN filters, GROUP BY, ORDER BY on codes,
  point/range lookups on the code column via the existing index layer.
- Explicitly out of scope for L1: LIKE/substring/regex, collation,
  case-insensitive compare (those break fixed-width layout; revisit
  only with a measured use case).
- Gate: sqllogictest/TCL statements using only equality on TEXT columns
  become runnable; coverage counted, not asserted.

### L2 — JOIN via hash join (glue)
- Inner equi-join first: build hash table on the smaller side's key
  column, probe with the larger side, emit joined row indices
  (gather), then run the usual frame aggregates over gathered columns.
- rul's own `cas.rs` hash-join helper is the reference; the join itself
  lives in glue (rul's DAG has no join node).
- Out of scope initially: outer/cross joins, multi-way joins,
  join on non-equality predicates.

### L3 — SQL parser subset (frontend)
- Use an existing parser (`sqlparser-rs`), do **not** write one.
- Supported grammar = exactly what L1+L2 + the existing frame shapes
  can execute: `SELECT` with COUNT/SUM/MIN/MAX, WHERE with
  comparisons/AND/IN/BETWEEN on one table (then joins after L2),
  GROUP BY, ORDER BY, LIMIT; `CREATE TABLE`, `INSERT` for loading.
- Anything outside the subset returns a clear `UNSUPPORTED` error —
  never a silent wrong result.
- DDL/DML beyond loading, subqueries, expressions/functions library:
  later, driven by test-suite coverage numbers.

### L4 — Persistence & transactions (largest, last)
- On-disk column format with a manifest (the current `data/*.f64`
  files formalised), crash-safe commit via write-new-manifest +
  atomic rename.
- **Write model (Tony decision 2026-12-09): single writer PER TABLE**
  — one step finer than SQLite's single-writer-per-database. Writers
  on different tables proceed concurrently; readers are never blocked
  (they read pinned immutable snapshots). Feasible here because each
  table is an independent set of SoA columns swapped by atomic
  pointer; SQLite cannot do this cheaply because all its tables share
  one B-tree file, page cache and journal.
- Three hard rules that come with per-table writers:
  1. **Lock ordering:** multi-table write transactions acquire table
     write locks in strictly increasing table-id order — no deadlock
     by construction.
  2. **Global commit epoch:** every commit bumps a global epoch;
     a multi-table commit publishes its epoch only after all its
     table swaps are done. Readers pin an epoch at start and only
     read snapshots ≤ that epoch (cheap: snapshots are immutable).
  3. **DDL takes a separate global lock** (rare; acceptable);
     cross-table foreign keys are checked at commit time against
     the commit epoch.
- Still out of scope: two writers on the SAME table (they queue,
  exactly like SQLite), partition/row-level write locks, conflict
  detection — revisit only with a measured workload demanding it.
- SQLite `.db` file-format compatibility is a *separate* decision —
  it is the most expensive item in the whole SQLite surface and is
  NOT implied by "full compatibility" of query behaviour. Escalate
  to Tony before starting it.

## Coverage gates (how "full" is proven, layer by layer)

- After each layer: re-run the suite assessment in
  `docs/test_suites_2026-12-09.md` — sqllogictest subset on the SQL
  frontend + the applicable-statement scan — and record
  total / applicable / passed counts in this file's table.
- Target progression (statements applicable to rul-sqlite):
  L0 (today) ~0% of general SQL → L1 TEXT-eq workloads → L2 join
  workloads → L3 the supported-grammar subset by construction.
- The internal exact-equality harness (9/9 gates) must stay green at
  every layer; frame-path numbers must stay within the perf gate.

| Layer | Status | Applicable coverage (measured) |
|---|---|---|
| L0 frame-only core (v3) | done | ~0% of general SQL suites (structural) |
| L1 dictionary TEXT | planned | — |
| L2 hash JOIN | planned | — |
| L3 SQL parser subset | planned | — |
| L4 persistence/transactions | planned (file-format compat = separate Tony decision) | — |
