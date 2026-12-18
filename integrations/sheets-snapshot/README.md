# sheets-snapshot — business-sheet questions answered by frame

Runnable example for integration path 4 (see
`docs/integrations_2026-12-09.md`, issue #85): instead of pulling a
whole sheet tab into an agent's context, a business-sheet-shaped
table is materialised once into a rulite snapshot and its standard
questions are answered by frame aggregates.

The table is **synthetic** — generated in-process by a fixed-seed
LCG in the shape of an ops/revenue sheet (month × channel × region,
revenue in integer cents, orders, payment status, due day). No real
business data is used or committed.

The 5 standard questions:

1. Revenue by channel (paid)
2. Monthly revenue trend (paid)
3. Overdue pipeline by region
4. Orders by region (all statuses)
5. Pending amounts due within 15 days, by channel

Each question runs on rulite (`rulite-sql`) and on real SQLite
(rusqlite, bundled) over the identical snapshot; the program asserts
**exact equality** of all 5 answers (ordered comparison — every
question has `ORDER BY` on its group key) before printing timings.
Timings are medians of 15 on the machine that ran it and carry no
cross-machine claim (see `docs/benchmark_protocol.md`).

```bash
cargo run --release --manifest-path integrations/sheets-snapshot/Cargo.toml
# exit code 0 only if 5/5 answers are exact-equal
```

Standalone crate (detached workspace, like `integrations/magnet-iroh`);
not a member of the root workspace.
