# Verification on 2026-12-12

Apple M1, macOS 26.7.3, 8 logical CPUs, 16 GiB, shared with other work.
Rust 1.100.1, SQLite 3.46.0, wasm-bindgen 0.2.130. Timings describe this
busy host only. The native code under test is f0c8bc6. The cross-runtime
runner and binding comments are in 6959be5. Baseline 0bfdc7b.

## Node, Deno and Bun (#45, #82)

Actual WebAssembly, pkg-node build. Deno initially failed with
`SyntaxError: The requested module './pkg-node/rul_sqlite_wasm.js' does not provide an export named 'Engine'`.
The generated wrapper is CommonJS. Both smoke scripts now use createRequire.
Deno needs read permission for the parent wasm directory during resolution.

Run `bash wasm/build.sh` then `python3 wasm/runtime_smoke.py`.
One check round followed by six fresh processes per runtime in rotating
order. [Raw timings](checks/runtimes.json). Medians in ms. The three-column
load excludes process startup, module import and dataset generation.
Each operation is a first call, including the group index build in Q5.
Q3 and Q4 include API overhead. These are compatibility checks under load,
unsuitable for ranking runtimes or predicting browser latency.

| Runtime | Load | Q1 | Q2 | PK build | Q3 | Q4 | Q5 |
|---|---:|---:|---:|---:|---:|---:|---:|
| Node 26.13.1 | 7.533 | 10.523 | 7.346 | 39.391 | 0.447 | 0.189 | 137.958 |
| Deno 2.9.9 | 8.545 | 12.746 | 8.570 | 47.592 | 0.431 | 0.149 | 117.914 |
| Bun 1.4.4 | 9.494 | 4.807 | 13.962 | 48.011 | 0.645 | 0.114 | 83.978 |

All 21 runs matched the same SplitMix64 million-event reference used by
the native/SQLite harness, including 16 group keys, counts and sums.
Q4 uses ID 731947. The cache test checks builds, eviction, fresh inputs,
schema invalidation, different literals, fractional groups and bad bounds.
In a separate 1,024-row check (id and value both 0..1023), 10 warmups
and 100 repeated calls built one sum program, two filter programs
(id > 511), and one indexed range sum program for [5,10). All executions
still pass through the verifier.

## Raw columns (#49)

The old path already read the file in bulk. It also allocated a second
large buffer and decoded each value. The new LE path reads an 8-byte count
and the payload directly into initialized f64 storage after validating file
length and manifest count. The writer uses two write_all calls on LE.
Short IO can require additional syscalls. The store still syncs before rename.

Run `cargo run --release --locked -p rulite-columns --example column_pairs`.
[Raw microseconds](checks/pairs.log) include round zero for warmup.
Nine alternating pairs, 16,000,000 deterministic f64 bit patterns, 128 MB
plus header. Each reader checked both writers byte for byte, including
NaN payloads. Medians for warm reads immediately after writing were
44.430 → 23.874 ms. Unsynced write medians were 121.706 → 84.375 ms.
These measurements exclude store fsync and cold disk reads.

## Process crash recovery (#68)

On Unix with the repository toolchain, run from a clean checkout

```sh
cargo test --locked -p rulite-store --lib crash_gate::publication_recovery -- --exact --nocapture
```

[Round log](checks/recovery.log). All 20 passed in one sequence. The earlier
pre-IO sequence also passed. Each child appends 50 rows to an existing
two-column table. The parent waits for the selected publication boundary,
checks signal 9, then opens the store and verifies the epoch, schema width,
lengths and every cell. Columns and staged manifest must retain the previous
epoch. Manifest rename and directory sync must show the new epoch.
This tests process termination on a running OS. Power loss remains untested.

## Approximate sketches (#70)

Run `cargo test --locked -p rulite-kernels --lib adversarial_f4 -- --nocapture`.
One million rows per fixture. Zipf samples ranks 1..10000 by inverse CDF
with exponent 1.1 and SplitMix64 seed 70. Seed 71 generates values starting
at 1.0 with offsets of 0..15 ULPs for 99% of rows and 16..8207 every
hundredth row. Rank error is distance to the exact sorted tie interval
divided by row count. Merged means two equal contiguous halves.

| Bound | Zipf | Near duplicates | Verdict on these fixtures |
|---|---|---|---|
| HLL relative error <2% | 10064.8 vs 9996 exact, 0.6884% | 5864.9 vs 5796 exact, 1.1891% | Holds |
| p50 rank ≤1%, single / merged | 0 / 0% | 0 / 0% | Holds |
| p90 rank ≤1%, single / merged | 0.0380 / 0.0135% | 0 / 0% | Holds |
| p99 rank ≤1%, single / merged | 0.0048 / 0.0041% | 0 / 0% | Holds |
| HLL state 16 KiB, equivalent merge | 16384 B, identical | 16384 B, identical | Holds |
| Quantile state ≤16 KiB, single / merged | 13360 / 12944 B | 13968 / 14400 B | Holds |

Zero observed rank error on tied samples does not guarantee an exact
quantile or a bound on other seeds.

## Paired native check

Wall-clock timings in the long full-harness runs vary with unrelated work.
To isolate the three frame paths, build [the same probe](checks/frame/frame_check.rs)
in two clean source trees at 0bfdc7b and f0c8bc6. Copy it into each
`crates/bench/src/bin/frame_check.rs` and run
`cargo build --release --locked --bin frame_check` with pinned Rust and
default release flags in each. Pass the two absolute binary paths, older
first, to `python3 docs/checks/frame/compare.py` from a writable checkout.

The processes each retain the generated 1M-event dataset. Eight warmup
pairs precede 400 alternating block pairs. Each block warms twice and
records five calls per query, with exact checks against the generated
reference. [Raw samples in ns](checks/frame/samples.json) are grouped
by revision, then call, then Q1/Q2/Q5. The 3% gate applies to medians.

| Prepared query | Before ns | After ns | Change |
|---|---:|---:|---:|
| Q1 SUM | 379583.5 | 372604 | −1.84% |
| Q2 COUNT + SUM with zone map | 1384854 | 1404000 | +1.38% |
| Q5 single pass | 1304020.5 | 1332708 | +2.20% |
