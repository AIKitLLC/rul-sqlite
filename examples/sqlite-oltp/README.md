# SQLite vs rulite — "SQLite is enough": mixed OLTP writes (issue #61)

One runnable ecosystem comparison from the honesty series: a mixed
single-row OLTP workload — inserts, updates and point reads
interleaved, one durable transaction at a time — run against SQLite
and against rulite's L4 store, with exact-equality cross-checks on
every read before any timing is accepted. **SQLite plainly wins this
one, and rulite's losing numbers are printed unchanged.** That is the
point of the example: rulite is a frame-first analytics engine, not
an OLTP store, and the boundary should be documented with numbers,
not marketing.

## Why SQLite wins here (the mechanism, stated up front)

rulite's L4 write path is epoch commits over immutable column
snapshots:

- a single-row INSERT is one `Store::append` of a 1-row batch = one
  full epoch commit: new column files for the *whole table*, fsync,
  atomic manifest publish — O(table size) per inserted row;
- a single-row UPDATE is a snapshot-rebuild commit over the whole
  table;
- a point read scans the snapshot's id column — the L4 store has no
  per-row B-tree index; its reads are frame scans.

SQLite is a B-tree row store built for exactly this: each op is
O(log n), one small journal write per transaction. No tuning of this
example changes that structural difference, and none was applied.

## When to choose SQLite instead of rulite (plainly)

Choose SQLite when your workload is any of:

- single-row or few-row writes at interactive rates (the OLTP shape
  measured here);
- point reads/writes by key as the dominant operation;
- frequent small transactions that must each be durable;
- in-place updates/deletes of individual rows.

Choose rulite when the workload is analytical scans/aggregations
over a derived snapshot that is loaded or appended in batches — the
Q1–Q5 shapes in the sibling examples (`examples/libsql-compare/`,
`scripts/bench_compare/`), where the frame path is the faster one.
rulite keeps derived, reproducible snapshots only; the source of
truth stays in a real store — very often SQLite itself.

## Run

```sh
./run.sh    # builds the Rust driver, replays both sides, prints the table
```

No third-party packages: SQLite is Python's stdlib `sqlite3`; the
rulite side is the Rust binary in this directory (`src/main.rs`)
driving `rulite_store::Store` directly — the actual L4 store, not a
simulation.

## Rules of the comparison

- **Same workload, both engines:** the Rust binary generates the
  deterministic op stream (splitmix64, seed `0x061_5EED_0000_0001`;
  2,000 seed rows, then 1,500 interleaved ops ≈40% insert / 30%
  update / 30% point read) and writes it to `workload.json`;
  `run_sqlite.py` replays that exact file. A shadow model
  (id → balance) is maintained during generation; rulite's reads are
  asserted against it in-process, and balances are integer cents so
  exact equality is sound.
- **Exact equality first:** `compare.py` requires every point-read
  result (including misses) and the final full table dump to be
  identical between the engines, integer-exact, or it prints no
  table.
- **Durability is matched, not waived:** SQLite runs on a file
  database with defaults untouched (`journal_mode=DELETE`,
  `synchronous=FULL`), one transaction per write op — the durable
  counterpart of rulite's one fsynced epoch commit per op. Neither
  side gets an in-memory or fsync-off shortcut.
- **Driver asymmetry, disclosed:** SQLite is driven from Python
  (stdlib), rulite natively from Rust. The Python dispatch overhead
  handicaps SQLite, not rulite — and SQLite still wins the write
  rows by orders of magnitude.
- **Runtime:** every write op is a real durable commit (fsyncs
  included) on both sides, so a full run takes minutes, not
  seconds, on a slow-fsync host. That cost is the workload, not
  overhead of the example.
- **Seed load is reported separately** and is *not* an OLTP op:
  rulite loads via one batch append, SQLite via one `executemany`
  in one transaction — each engine's bulk path.
- **Claim scope:** publishable is this example's own table, with
  dataset, machine and versions attached, *including every row
  SQLite wins*. No general claim in either direction detached from
  that table.
- This is an example only: the frame path is untouched. The PR
  still carries the repo's standing bench+compare gate numbers
  (Q1/Q2/Q5) per `docs/benchmark_protocol.md`, run from a clean
  checkout.

Latest measured table: `results_2026-12-18.md` in this directory.
