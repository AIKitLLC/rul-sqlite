# libSQL vs rulite — the Q1–Q5 shapes (issue #54)

One runnable ecosystem comparison: the bench harness's Q1–Q5 shapes
run against libSQL (Turso's SQLite fork, via the Python `libsql`
package in local-file mode) and against rulite (the repo's native
harness), on the same deterministic dataset, printed as the same
comparison table the harness prints — with exact-equality
cross-checks against the generator reference before any timing is
accepted.

## Why this shape

The dataset and the shape definitions are the harness's own, reused
not forked: the dataset comes from
`scripts/bench_compare/gen_dataset.py` (splitmix64, seed
`0xA17_5EED_0000_0001`, 1,000,000 rows) and the Q1–Q5 SQL strings are
imported verbatim from `scripts/bench_compare/bench_duckdb.py`
(`QUERIES`). The rulite side is the native harness binary
(`target/release/rul-sqlite`): its 9/9 exact-equality gates must PASS
and its Q1–Q4 reference values must equal the generator reference, or
`compare.py` refuses to print a table. libSQL is driven from Python
because the `libsql` package ships prebuilt wheels and runs a local
file database in-process.

## Run

```sh
python3 -m venv ~/libsql-venv && ~/libsql-venv/bin/pip install libsql  # one-time; tested with libsql 0.1.11
PYTHON=~/libsql-venv/bin/python ./run.sh    # 1M rows, Q1-Q5
# (or plain ./run.sh if your python3 already has the libsql package)
```

The Python step fails loudly (exit 2) if the `libsql` package cannot
be imported — it never silently falls back to stdlib sqlite3 and
calls it libSQL.

## Rules of the comparison

- **Exact equality first:** libSQL's Q1–Q5 results must equal the
  generator reference (`reference.json`, computed in integer
  arithmetic while generating) exactly — integer-exact, no epsilon —
  before timings are taken. Any mismatch aborts the run.
- **Timing:** same machine, same session, warmup 3 then median of 15
  timed runs per shape. Q4 is batched (1,000 single-key lookups per
  rep) and reported per lookup. Load time and on-disk DB size are
  printed for libSQL.
- **The † caveat is part of the table:** Q3/Q4 rows keep the harness's
  dagger and its footnote verbatim (see the results file). They are
  overhead-dominated and must not be quoted as kernel speed.
- **Claim scope:** publishable is this example's own table, with
  dataset, machine and versions attached, *including any shape
  libSQL wins*. No general "faster than libSQL" wording detached
  from that table.
- This is an example only: the frame path is untouched. The PR still
  carries the repo's standing bench+compare gate numbers (Q1/Q2/Q5)
  per `docs/benchmark_protocol.md`, run from a clean checkout.

Latest measured table: `results_2026-12-18.md` in this directory.
