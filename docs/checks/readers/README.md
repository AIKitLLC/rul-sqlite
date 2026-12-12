# Pinning readers during durable commits

Apple M1, 8 logical CPUs, 16 GiB, macOS 26.7.3, rustc 1.100.1.
Release with target-cpu=native. A synthetic eight-table store starts empty.
One writer appends increasing markers to table 1, one durable commit per row.
The [probe](../../../crates/store/examples/readers.rs) checks nondecreasing
epochs, the exact row count and, for nonempty tables, a varying row and
the final marker on each pin. Every reader must see a commit. The initial
snapshot stays empty and every final row is verified. Assertions abort
on failure. We observed no torn snapshot in these checks.

The original pin cloned a BTreeMap of table references. Sharing an immutable
map with epoch history moves that work off the read path. Publication still
takes a write lock. The writer still builds a new map and the store retains
session history. This does not bound memory or eliminate scheduling delays.

## BEFORE/AFTER

| Readers | Revision | Reads/s | Reads | Commits | Commit p50 ms | p95 ms | Reads ≥100 ms | Max read ms |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | before | 4,210,564 | 92,685,284 | 489 | 20.93 | 33.87 | 1 | 242.95 |
| 1 | after | 8,306,273 | 172,004,948 | 500 | 20.83 | 33.53 | 0 | 10.72 |
| 4 | before | 2,237,041 | 44,380,457 | 492 | 21.05 | 34.37 | 0 | 50.40 |
| 4 | after | 4,133,725 | 82,143,928 | 462 | 22.37 | 45.56 | 1 | 175.92 |
| 8 | before | 2,405,280 | 48,303,341 | 515 | 19.82 | 30.01 | 8 | 152.15 |
| 8 | after | 4,048,229 | 82,634,058 | 525 | 19.87 | 28.93 | 0 | 76.89 |
| 16 | before | 2,366,900 | 46,555,557 | 514 | 20.05 | 31.27 | 10 | 160.02 |
| 16 | after | 3,561,131 | 70,939,799 | 506 | 19.65 | 34.82 | 43 | 180.40 |

[Raw pairs](short.json). Four pairs per level, five seconds per process in
a fresh directory, alternating build order. Each row reports the median
of four sums of per-thread read rates. Reads, commits and stalls are totals.
Commit percentiles use pooled durations, with nearest rank for p95. A read
includes pin, lookup, checks and scheduling delays. It excludes pacing and
dropping the handle. The writer sleeps 15 ms after each append. A paced
eight-reader process ran concurrently on this shared host. Timing includes
filesystem sync and variable contention. The numbers describe this catalog
and machine only. No stalls were discarded or retried.

## Thirty-minute paced run

| Readers | Revision | Reads/s | Reads | Commits | Commit p50 ms | p95 ms | Reads ≥100 ms | Max read ms |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | [after](soak-1.json) | 2,985 | 1,343,296 | 831 | 26.81 | 73.10 | 0 | 55.07 |
| 4 | [after](soak-4.json) | 12,593 | 5,666,704 | 846 | 24.83 | 42.48 | 0 | 15.51 |
| 8 | [after](soak-8.json) | 25,214 | 11,346,544 | 841 | 26.94 | 48.87 | 1 | 150.85 |
| 16 | [after](soak-16.json) | 48,572 | 21,857,472 | 830 | 30.17 | 78.78 | 3 | 127.60 |

Four consecutive fresh stores, 450 seconds each, one per reader level.
Each worker sleeps 4 ms after 16 pins. The writer sleeps 500 ms after
each commit. Other builds and measurements on the host overlapped the
soak. These rates describe paced operation. A 100 ms threshold counts
long reads, including possible preemption. It does not prove absence of
shorter blocking or set a latency guarantee.

## Repeat with the atomic import change in both builds

| Readers | Revision | Reads/s | Reads | Commits | Commit p50 ms | p95 ms | Reads ≥100 ms | Max read ms |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | before | 4,614,584 | 92,213,316 | 424 | 23.14 | 58.98 | 0 | 94.82 |
| 1 | after | 6,443,947 | 129,133,783 | 470 | 22.05 | 41.75 | 0 | 89.44 |
| 4 | before | 2,093,258 | 42,301,285 | 404 | 24.20 | 64.97 | 5 | 186.06 |
| 4 | after | 4,227,998 | 81,956,700 | 433 | 23.40 | 54.51 | 3 | 116.84 |
| 8 | before | 2,194,161 | 43,959,638 | 428 | 21.49 | 68.26 | 5 | 240.13 |
| 8 | after | 3,798,257 | 76,147,985 | 450 | 21.01 | 50.32 | 25 | 212.45 |
| 16 | before | 2,300,554 | 46,173,912 | 482 | 20.58 | 40.75 | 17 | 143.43 |
| 16 | after | 3,835,610 | 77,396,015 | 493 | 20.71 | 36.16 | 36 | 239.23 |

[Repeat samples](replica.json), same host, four new pairs per level
with a paced 16-reader process active. The first run had 10 → 43 long
reads at 16 workers, or 0.215 → 0.606 per million. Commit p95 rose
from 34.37 to 45.56 ms at four workers and 31.27 to 34.82 ms at 16.
These results include scheduling delays and device contention.
Treat the rate and tail measures separately. No write latency improvement
is assumed.

## Frame checks

Five sessions of 2,000 observations per side with alternating process
order. The [session log](confirm.log) includes each session delta followed
by pooled medians in nanoseconds. The gate is ≤3% regression per query.

```
Q1 263062.5 266750.0 +1.40%
Q2 270771.0 276020.5 +1.94%
Q5 1271229.0 1264708.5 -0.51%
```

## Reproduce

Within each pair only the snapshot sharing change differs. Copy the
same example into the baseline before building. The first run and soak predate the separate atomic Parquet
import, which is unused by this probe. The repeat uses the PR base. Keep the baseline binary
at /tmp/readers-old and use an empty temporary directory for each level.

```sh
export RUSTFLAGS='-C target-cpu=native'
cargo build --release --locked -p rulite-store --example readers
python3 scripts/bench_compare/readers.py --baseline /tmp/readers-old --seconds 5 --pairs 4 > short.json
d=$(mktemp -d)
for n in 1 4 8 16; do
  target/release/examples/readers "$d/db-$n" "$n" 450 4000 > "soak-$n.json" || exit 1
done
```

CI runs a three-second four-reader smoke test. It checks assertions
and uploads timings without imposing a throughput target on a shared runner.

## Incremental GROUP BY during append

The separate [timing job](https://github.com/AIKitLLC/rul-sqlite/actions/runs/49028805790)
on ed7559d failed at 8.50 vs 8.22 ns per row, then passed on the same
revision at 10.18 vs 11.32. Both paths did one hash lookup per input row.
This PR seeds up to 16 categorical accumulators from the existing state for
batches of 128 or more. It preserves addition order and flushes before
falling back at the first other key, including negative zero. Tests use
fractional keys, distinct NaN payloads and cancellation across batches.

On the same M1, the [20 alternating pairs](maintenance.json) of the existing
release timing test show median maintenance cost of 9.105 → 1.250 ns/row.
Six original processes and zero new ones failed the unchanged requirement
that incremental cost not exceed the independent full scan. Each process
uses the best of seven samples per operation on 200,000 generated rows
with 16 categories. JSON triples contain maintenance ns/row, reference
scan ns/row and test exit code. A separate harness ran concurrently.
This does not measure end-to-end commit time or arbitrary key distributions.
The reader experiment has no registered aggregates.

```sh
RUSTFLAGS='-C target-cpu=native' cargo test --locked --release -p rulite-store --test maintained_tests incremental_cost_per_row_vs_scan_cost -- --ignored --exact --nocapture
```
