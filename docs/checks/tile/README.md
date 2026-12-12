# Short Rul reductions and publication latency

## BEFORE/AFTER

The old path runs a prepared SumAll through the generic Tier 2 executor.
TileSum prepares and verifies the built-in identity graph once and checks
the input length on every call. It uses Rul's own f64x8 reduction stencil
without a register copy. The handle accepts no user bytecode or schema.
It only applies to a single tile (1–1,024 f64 values). Larger queries
retain the general executor. Unit tests compare bits with Tier 2 for every
length using two different input windows.

Apple M1, 16 GiB, macOS 26.7.3, rustc 1.100.1, native release.
Both sides are based on the same source tree as PR #216. The machine
was shared. All timed stream reads check the same prepared 128-row sum
and full maintained aggregate as [the original workload](../stream/README.md).
One writer schedules 40 appends at 60 ms intervals. Times include
scheduling delays. Read p99 excludes idle time between reads. At this
timer granularity short reads occupy only a few clock ticks, so use
throughput to judge sustained performance.

### Saturation without a competing build

Four alternating pairs for each reader count, polling continuously.

| Readers | Run | M reads/s | Read p99 µs | Commit p99 ms | Visible p99 ms | Ingest p99 ms | Reads ≥100 ms | Skipped |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | poll before | 0.971 | 1.250 | 40.844 | 0.043 | 48.317 | 0 | 0 |
| 1 | poll after | 18.108 | 0.042 | 32.991 | 0.021 | 39.037 | 0 | 0 |
| 4 | poll before | 1.749 | 4.500 | 54.281 | 3.978 | 62.543 | 0 | 0 |
| 4 | poll after | 53.386 | 0.084 | 47.655 | 5.270 | 60.460 | 0 | 0 |
| 8 | poll before | 2.081 | 5.125 | 36.395 | 17.240 | 47.699 | 0 | 0 |
| 8 | poll after | 68.736 | 0.084 | 34.363 | 24.081 | 54.894 | 1 | 1 |
| 16 | poll before | 2.454 | 5.167 | 38.589 | 23.491 | 61.673 | 0 | 4 |
| 16 | poll after | 78.892 | 0.084 | 45.478 | 18.355 | 56.317 | 0 | 0 |

### With a simultaneous release build

Each pair runs the old generic poller and then the candidate, alternating
order on each round. At 16 readers, five pairs tested continuous polling.
Three exploratory sets of four pairs tested an optional pause after
128, 256 or 512 reads of the same version, waiting for publication or
a 100 µs timeout. Timeouts can overshoot. An additional eight pairs
checked the selected 256 setting. The build load changes over time.
Compare only the two arms of a given set.

| Readers | Run | M reads/s | Read p99 µs | Commit p99 ms | Visible p99 ms | Ingest p99 ms | Reads ≥100 ms | Skipped |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 16 | poll before | 1.755 | 5.083 | 34.342 | 43.417 | 74.382 | 4 | 12 |
| 16 | poll after | 42.530 | 0.084 | 33.089 | 49.497 | 82.183 | 3 | 18 |
| 16 | 128 before | 1.812 | 5.000 | 35.020 | 23.504 | 56.457 | 0 | 0 |
| 16 | 128 after | 8.158 | 0.084 | 38.501 | 0.641 | 43.861 | 0 | 0 |
| 16 | 256 before | 1.752 | 5.167 | 29.789 | 20.317 | 51.249 | 0 | 0 |
| 16 | 256 after | 15.382 | 0.084 | 36.390 | 0.477 | 40.556 | 0 | 0 |
| 16 | 512 before | 1.715 | 5.125 | 31.786 | 24.153 | 55.402 | 0 | 0 |
| 16 | 512 after | 27.735 | 0.084 | 32.078 | 2.844 | 39.185 | 0 | 1 |
| 16 | 256 repeat before | 1.788 | 4.875 | 66.326 | 33.813 | 92.478 | 0 | 10 |
| 16 | 256 repeat after | 14.283 | 0.084 | 35.907 | 1.518 | 41.175 | 0 | 0 |

The unpaced improvement in query throughput did not reliably improve
freshness. Readers may still skip intermediate commits. Sleeping trades
throughput for scheduling headroom. Continuous polling remains the
default. The historical schedules and per-read histograms are in the
adjacent gzip files. The publication metric starts at commit return and
ends at the first checked observation at or beyond the epoch. Ingest
starts at the scheduled arrival. Neither is a worst-case guarantee.

### Q3-v2 on dense IDs under load

The same M1 during compilation. For each of five fresh processes,
32 warmups then 1,000 rotating comparisons on a million rows with
different 1,000-row ranges. The two columns below both include dense
bounds and a Rul sum. The binary-search control is retained in the raw
files. The direct slice oracle checks each result outside timing.
These are API costs with hot data and a reused plan.

| Run | Generic p50 ns | p95 ns | Tile p50 ns | p95 ns |
|---:|---:|---:|---:|---:|
| 1 | 1333 | 3250 | 166 | 250 |
| 2 | 3042 | 3250 | 209 | 291 |
| 3 | 1500 | 3209 | 167 | 250 |
| 4 | 3125 | 3250 | 209 | 291 |
| 5 | 1292 | 3292 | 166 | 250 |

## Reproduction

Build the stream example in the parent revision and save it as /tmp/old-stream
before rebuilding in the candidate. Use the same Rust flags in both trees.
To reproduce CPU contention, run a clean release workspace build alongside
both arms in another checkout. Use 128, 256 or 512 with four pairs for the
exploratory waits. Omit the burst and use five pairs for the unpaced test.

```sh
export RUSTFLAGS="-C target-cpu=native"
cargo build --release --locked --example stream --bin range_pairs
python3 scripts/bench_compare/stream.py target/release/examples/stream --baseline /tmp/old-stream
python3 scripts/bench_compare/stream.py target/release/examples/stream --baseline /tmp/old-stream --readers 16 --burst 256 --pairs 8
target/release/range_pairs
```

[Frame comparison](confirm.log) on one million rows, 5 × 2,000 paired
samples, alternating order. Pooled median time changed by +1.55% (Q1),
+0.76% (Q2) and −0.02% (Q5). Two individual Q1 sessions exceeded 3%,
both when the candidate ran first. The hosted paired check remains
required. These measurements establish no full-scan speedup.
