# Store, scan and JOIN memory budgets

The sorted PK build checks nondecreasing IDs and copies the two columns
directly into the index. This saves one temporary row permutation. Other
inputs retain the stable sort. A test covers ties including signed zero.

## BEFORE/AFTER

Apple M1, macOS 26.7.3, rustc 1.100.1, release with target-cpu=native.
Five alternating pairs per cell. Each sample is a fresh process with its
own peak RSS measured by /usr/bin/time. [Raw bytes](rss.json). Baseline
cac5dbd, candidate adds the sorted PK shortcut. Values in MiB.

| Rows | Open | Rul scan including setup | JOIN |
|---:|---:|---:|---:|
| 16384 | 1.84 → 1.86 | 2.50 → 2.38 | 2.78 → 2.78 |
| 262144 | 3.72 → 3.72 | 13.80 → 11.77 | 19.48 → 19.48 |
| 1000000 | 9.38 → 9.38 | 47.70 → 40.02 | 63.72 → 63.72 |

Open validates every value in a one-column store written separately.
Scan includes the generated three-column dataset, PK index construction
and verified Rul sum, compared with direct integer-valued addition.
JOIN checks four matches per row, including every output row ID. It uses
1,024 distinct keys on the right and materializes all pairs.

Budget per process is 16 MiB fixed plus 16, 44 or 64 bytes per input row
for open, scan or JOIN respectively. This allows for startup and allocator
differences. CI checks every sample and rejects missing measurements or
one byte over budget. These budgets are regression checks on these shapes.
They do not provide a general memory limit or out-of-core execution.

Build with `cargo build --release --locked --bin rss_probe`. Run
`python3 scripts/bench_compare/rss.py target/release/rss_probe`.
For a comparison copy the probe to the baseline checkout, build with
identical flags, then pass its path via `--baseline PATH`.

The first frame probe saw Q1 +3.43%. The [five-session log](confirm.log)
keeps that run and four more, reversing process order every session.
Each session uses docs/checks/frame/compare.py. The pooled comparison
uses all 10,000 verified observations per side. Q1 +0.84%, Q2 +0.59% and
Q5 −0.20% are within 3%. Index construction is outside the frame timer.
