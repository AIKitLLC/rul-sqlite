# fleet-telemetry — real CI telemetry answered by rulite frames

Runnable example for integration path 2 (see
`docs/integrations_2026-12-09.md`, issue #84): one real,
anonymised agent/fleet telemetry extract materialised into rulite,
with its standard aggregate questions answered by frame and checked
exact-equal against a SQLite oracle on the identical rows.

The data is **real**: the 759 completed GitHub Actions runs of
AIKitLLC/rul-sqlite itself between 2026-12-09 and 2026-12-18 — the
fleet's own CI telemetry. It is **anonymised before commit**: the
extract (`data/actions_extract_2026-12-18.csv`) keeps only workflow
name, triggering event, conclusion, whole-second duration, start
date and start hour (UTC). Run ids, actor, head SHA, branch and URLs
were stripped — no credentials and no personal data are committed.
Regenerate it with `./extract.sh` (needs `gh`).

Shape: 759 rows × 6 columns (12 workflows × 4 events × 3
conclusions; durations 2–1,346 s). Durations are whole seconds
(integers), so every aggregate is exact in f64 on both engines.

The 6 standard fleet questions:

1. Runs and total duration by workflow (where the CI minutes go)
2. Runs by conclusion (fleet reliability)
3. Failed runs by workflow
4. Runs and total duration by event
5. Runs by day (activity trend)
6. Slow runs (≥ 300 s) by workflow

Each question runs on rulite (`rulite-sql`) and on the SQLite
oracle over the identical extract; the program asserts **exact
equality** of all 6 answers (ordered comparison — every question
has `ORDER BY` on its group key) before printing timings, and it
prints which questions SQLite won on median, if any. At 759 rows
both engines are sub-millisecond and per-query setup dominates —
the example's point is the workflow (materialise a real extract
once, answer by frame, prove equality), not a speed claim.
Timings are medians of 15 on the machine that ran it and carry no
cross-machine claim (see `docs/benchmark_protocol.md`); measured
numbers are recorded in `results_2026-12-18.json`.

```bash
cargo run --release --manifest-path integrations/fleet-telemetry/Cargo.toml
# exit code 0 only if 6/6 answers are exact-equal
```

Standalone crate (detached workspace, like
`integrations/magnet-iroh`); not a member of the root workspace.
