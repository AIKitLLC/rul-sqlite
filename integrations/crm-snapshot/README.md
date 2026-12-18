# crm-snapshot — CRM reporting answers from a read-only projection

Runnable example for integration path 6 (see
`docs/integrations_2026-12-09.md`, issue #86): a nexus-crm-shaped
reporting projection is built once from a source-shaped SQLite
database and answered by rulite frames. CRM OLTP state never moves —
only the derived reporting projection crosses over, and the source
database is the exact-equality oracle.

The data is **synthetic** — generated in-process by a fixed-seed
LCG in the shape of a CRM deals report (segment × region × stage,
amount in integer cents, close month, seats). No real CRM data is
used or committed.

Read-only, asserted not just claimed:

- the source database is re-opened with `SQLITE_OPEN_READ_ONLY`
  after it is built, and
- the example hashes the source file before and after the run and
  fails if a single byte changed.

The 6 standard reporting questions:

1. Won revenue by segment
2. Open pipeline by stage (written `stage != 'won' AND stage != 'lost'`
   — the L3 subset composes WHERE with AND only, no OR)
3. Won revenue by region
4. Monthly won revenue trend
5. Deal volume by segment (all stages)
6. Overdue open deals by region (close month < 7, not won/lost)

Each question runs on rulite (`rulite-sql`) and on the read-only
SQLite oracle over the identical projection; the program asserts
**exact equality** of all 6 answers (ordered comparison — every
question has `ORDER BY` on its group key) before printing timings.
Timings are medians of 15 on the machine that ran it and carry no
cross-machine claim (see `docs/benchmark_protocol.md`).

```bash
cargo run --release --manifest-path integrations/crm-snapshot/Cargo.toml
# exit code 0 only if 6/6 answers are exact-equal AND the source
# database file is byte-identical after the run
```

Standalone crate (detached workspace, like `integrations/magnet-iroh`);
not a member of the root workspace.
