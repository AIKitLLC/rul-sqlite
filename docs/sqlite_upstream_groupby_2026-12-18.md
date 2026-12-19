# Upstream proposal draft: hash aggregation for low-cardinality GROUP BY (SQLite)

Status: **draft, not posted.** Target channel: the SQLite forum
(sqlite.org/forum). SQLite does not take pull requests — its
[README](https://github.com/sqlite/sqlite/blob/master/README.md) says
"we do not normally accept pull requests" because of the public-domain
dedication — so the contribution is a reproducible measurement and a
design idea, for the SQLite developers to judge and, if they want it,
write themselves.

Read 2026-12-18 ~11:00 UTC: SQLite README (GitHub mirror, `master`);
rusqlite 0.44.0 bundles SQLite **3.55.0** (`libsqlite3-sys/sqlite3/sqlite3.h`
at tag `v0.44.0`). SQLite trunk after 3.55.0 was **not checked**.

## Why

On a plain unindexed `GROUP BY` with few groups, SQLite sorts every row
(`USE TEMP B-TREE FOR GROUP BY`) and then aggregates runs. With 16
groups and 1M rows, the sort is 82% of the query. Low-cardinality
`GROUP BY` without a matching index is a very common analytics shape
(status, country, category, day).

## Measurement (SQLite 3.55.0)

Repro: `cargo run --release -p rulite-bench --example sqlite_groupby_bound`
([source](../crates/bench/examples/sqlite_groupby_bound.rs)). 1,000,000
rows, 16 categories in random order (deterministic splitmix64), integer
amounts, in-memory database, median of 9 runs after 1 warmup. All three
GROUP BY shapes return **exactly** the same groups (asserted before timing).
Host: shared Linux VM, 4 vCPU — compare rows within this table only.

| shape | median | vs scan | plan |
|---|---:|---:|---|
| (a) `SELECT COUNT(*), SUM(amount)` | 28.2 ms | 1.0x | `SCAN t_rowid` |
| (b) `GROUP BY category` on a rowid table | 228.1 ms | 8.1x | `SCAN t_rowid ; USE TEMP B-TREE FOR GROUP BY` |
| (c) same, rows stored in `(category, id)` order (`WITHOUT ROWID`) | 41.9 ms | 1.5x | `SCAN t_sorted` |
| (d) same, covering index `(category, amount)` | 35.1 ms | 1.2x | `SCAN t_cover USING COVERING INDEX ix_cover` |

Sorter overhead, (b) − (c): **186 ms, 82% of (b)**.

Version trend, same harness and data, interleaved A/B (5 rounds each):
3.46.0 → 3.55.0 already cut this shape from 388.5 ms to 218.3 ms (−43.8%),
so recent releases improved the path, but the sorter is still in the plan.

## Idea

When the planner has no index that delivers rows in GROUP BY order and
`sqlite_stat1` (or a cheap estimate) suggests few distinct keys,
aggregate into a small in-memory hash table keyed by the GROUP BY
columns, then emit groups (sorting only the groups if `ORDER BY` asks).
If the table outgrows a threshold, spill to today's sorter path, so the
worst case equals the current plan.

Expected gain, bounded by (c): an unsorted single-pass aggregate pays a
hash probe per row instead of a sort, so it should land between (c) and
(b) — **plausibly ~4–5x on this shape. That number is an estimate, not a
measurement**; a prototype is the next step.

## Open questions for the SQLite developers

1. Is the sorter path kept on purpose (bounded memory, one code path
   for every collation / affinity case)?
2. Would a cardinality-gated hash path with sorter fallback fit the
   VDBE (new opcodes vs. reuse of ephemeral tables)?
3. Collation, NULL grouping and type affinity must match the sorter
   exactly — the hash key would need the same comparison semantics.

## Context: why a columnar engine cares

rul-sqlite uses SQLite as its correctness oracle and comparison target.
Its Q5 (same query shape, 1M rows, 16 groups) runs a single-pass grouped
scan over columns in 0.66 ms in the bench harness. Set against SQLite's
**best** plan here ((d), covering index, 35.1 ms) that is roughly 50x,
not the ~330x the sorter path suggests. **Indicative only:** the two
numbers come from different generator runs (harness: REAL amounts;
this example: INTEGER amounts) and the harness has no covering-index
SQLite row yet. The honest comparison is against the best plan, and
closing the sorter gap upstream helps every SQLite user.
