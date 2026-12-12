# Streaming into a pinned Rul query

The [follow-up](../tile/README.md) measures the single-tile Rul API
separately. The numbers below use the original generic executor from
[61288cf](https://github.com/AIKitLLC/rul-sqlite/tree/61288cf).

One writer, a 128-row seed and 40 more 128-row batches at fixed 60 ms
deadlines. Each reader repeatedly pins, sums the most recent 128 amounts
through a prepared Rul program, and checks both the sum and the maintained
all-row count and sum against integer triangular numbers **on every read**.
A held reader must retain the original epoch and row count. Afterward all
41 versions are reopened from session history and every value is checked.
A slow consumer can skip an intermediate epoch. The test checks its first
observed version at or beyond each commit and counts skipped epochs.

## BEFORE/AFTER

Base 817dcef compared with a consumer-local cursor and borrowed table.
Same Apple M1, 16 GiB, macOS 26.7.3, rustc 1.100.1, locked release with
target-cpu=native. Four alternating pairs per concurrency level. The host
was shared. These distributions include scheduling delays. The cursor is
opt-in and retains an immutable pin until the next call to current().
There is no change to durability, retention or the existing reader API.

| Readers | Pin | M reads/s | Read p50 µs | p95 µs | p99 µs | Commit p99 ms | Visible p99 ms | Ingest p99 ms | Reads ≥100 ms | Skipped |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | before | 0.629 | 1.000 | 2.708 | 2.834 | 37.215 | 4.979 | 49.074 | 0 | 0 |
| 1 | after | 0.740 | 0.959 | 2.625 | 2.750 | 42.421 | 0.439 | 51.398 | 0 | 0 |
| 4 | before | 1.442 | 1.667 | 4.542 | 5.500 | 40.518 | 5.695 | 47.051 | 0 | 0 |
| 4 | after | 1.515 | 1.625 | 4.333 | 5.125 | 49.375 | 8.699 | 62.883 | 0 | 0 |
| 8 | before | 1.493 | 1.792 | 4.791 | 5.833 | 69.349 | 54.229 | 112.114 | 3 | 16 |
| 8 | after | 1.837 | 1.708 | 4.542 | 5.333 | 38.770 | 35.170 | 74.387 | 1 | 5 |
| 16 | before | 1.819 | 1.917 | 4.875 | 5.916 | 42.549 | 33.504 | 66.616 | 1 | 4 |
| 16 | after | 2.129 | 1.666 | 4.542 | 5.333 | 33.439 | 50.869 | 79.858 | 8 | 12 |

[Summary](summary.json) and [all samples and histograms](samples.json.gz).
Rates are median per-process checked reads before observing the last epoch
divided by elapsed writer time. The counts by observed epoch and writer
intervals permit inspecting the curve and missed deadlines. Read latency
includes the pin, table access, query and checks through the last assertion,
excluding histogram bookkeeping and handle destruction. Read percentiles
pool all reads including the last poll per consumer. The final histogram
bin covers all durations ≥65,536 ns. Max and ≥100 ms counts are exact.

Commit measures append call duration. Visible measures time from append
return to each reader's first checked observation of that or a later epoch.
A read finishing before the writer returns contributes zero. Ingest starts
at the scheduled deadline and includes writer backlog. All are nearest-rank
percentiles. Lag arrays are reader-major, then in commit order. The table
reports ≥100 ms reads as counts, which depend on total work. No sample was
discarded. This is a bounded correctness and contention test. Sustained
operation still requires budgeting session history.

At 16 saturated readers, throughput rose 17.0% and read p99 fell 9.9%.
However, visibility p99 increased and all eight ≥100 ms reads on the
candidate occurred in one of the four runs. Deadline-to-observation p99
also rose at one and four readers. Use the notification option below
if the goal is to see changes promptly without keeping cores saturated.
A cursor can coalesce commits, so consumers needing every intermediate
version must use reader_at() for any gap.

## Consumers waiting for new data

An optional wait_for_change(timeout) sleeps until a publication or timeout.
It does not advance the pin. current() refreshes it. The notification
predicate is coordinated with wait entry. This avoids losing an early
wake and handles changes committed before the caller sleeps.

The baseline sleeps 10 ms after each read. The candidate waits up to 10 ms
and wakes on commit. Same workload and host with 24 batches, three pairs
per level. These rates describe paced reads. [Raw data](notify.json.gz).

| Readers | Pin | Reads/s | Read p50 µs | p95 µs | p99 µs | Commit p99 ms | Visible p99 ms | Ingest p99 ms | Reads ≥100 ms | Skipped |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | before | 77 | 23.208 | 45.208 | ≥65.536 | 55.831 | 13.860 | 70.457 | 0 | 0 |
| 1 | after | 83 | 18.333 | 43.042 | ≥65.536 | 50.951 | 1.352 | 57.881 | 0 | 0 |
| 4 | before | 297 | 14.417 | 38.542 | 54.542 | 61.409 | 14.346 | 79.320 | 0 | 0 |
| 4 | after | 333 | 13.958 | 36.833 | 51.500 | 42.066 | 1.592 | 49.987 | 0 | 0 |
| 8 | before | 605 | 11.709 | 34.167 | 51.417 | 67.818 | 14.476 | 71.395 | 0 | 0 |
| 8 | after | 667 | 9.458 | 31.042 | 45.458 | 37.578 | 0.404 | 44.744 | 0 | 0 |
| 16 | before | 1202 | 8.500 | 29.833 | 43.292 | 49.167 | 14.842 | 57.565 | 0 | 0 |
| 16 | after | 1361 | 7.750 | 26.833 | 41.167 | 42.971 | 1.838 | 48.443 | 0 | 0 |

The [first experiment](stream.json.gz) measured the cursor without
notifications in the saturated scenario. At 16 readers, read p99 was
6.083 → 5.750 µs, while scheduled-to-visible p99 rose from 73.279 to
84.760 ms. The first experiment retained a timeout-free polling loop.
Different runs have different scheduler pressure. No repeatable latency
guarantee is implied.

## Reproduce

Run in a checkout of 61288cf with a separate directory for the baseline.
The helper changes only the four API uses required to build the same
[example](../../../crates/engine/examples/stream.rs) on the older source.

```sh
export RUSTFLAGS='-C target-cpu=native'
old=$(mktemp -d)
git archive 817dcef | tar -x -C "$old"
python3 scripts/bench_compare/stream_baseline.py "$old"
(cd "$old" && cargo build --locked --release --example stream)
cargo build --locked --release --example stream
python3 scripts/bench_compare/stream.py target/release/examples/stream --baseline "$old/target/release/examples/stream" > stream.json
python3 scripts/bench_compare/stream.py target/release/examples/stream --baseline "$old/target/release/examples/stream" --wait-ms 10 --pairs 3 --batches 24 > notify.json
```

CI runs all four levels with 12 scheduled appends each and uploads the
results. Exactness is mandatory. Wall-clock values are diagnostic.
