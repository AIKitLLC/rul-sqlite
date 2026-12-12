# F1 compression scope check

Three consecutive runs on a shared Apple M1, 16 GiB, macOS 26.7.3,
rustc 1.100.1 release, target-cpu=native. One million rows per shape.
Events uses gen_dataset. Clustered sorts the same rows by amount.
Random uses a Fisher–Yates shuffle of IDs then independent 32-bit
unsigned amounts from SplitMix64 seed 0xC0DE0067. Categories stay
unchanged. All sums fit the exact f64 integer range.

Every reopened column must match the source bit for bit. Every timed
answer must match the integer count and sum. After three warmups the
benchmark rotates raw and compressed order for 21 samples per arm.
Q1 counts and sums amount. F1 Q2 filters category equal to 3. This differs
from the public Q2 threshold. These are raw slice and codec tile-loop
measurements. They exclude opening, encoding and writing. Rul kernels
still consume decoded input.

## BEFORE/AFTER

Each timing is the median of 21 calls in ms. Cost is compressed / raw.
Storage uses framed bytes including tile headers, divided by 8,000,000.

| Run | Shape | Query | Raw ms | Codec ms | Cost | ID | Category | Amount |
|---:|---|---|---:|---:|---:|---:|---:|---:|
| 1 | events | Q1 | 0.9778 | 0.7105 | 0.727 | 0.27% | 12.76% | 25.24% |
| 1 | events | Q2 | 1.6397 | 1.6374 | 0.999 | 0.27% | 12.76% | 25.24% |
| 1 | clustered | Q1 | 1.0068 | 5.4517 | 5.415 | 40.11% | 12.76% | 1.64% |
| 1 | clustered | Q2 | 1.7090 | 6.7491 | 3.949 | 40.11% | 12.76% | 1.64% |
| 1 | random | Q1 | 1.0520 | 27.6312 | 26.265 | 40.76% | 12.76% | 57.65% |
| 1 | random | Q2 | 1.7147 | 28.7863 | 16.788 | 40.76% | 12.76% | 57.65% |
| 2 | events | Q1 | 1.0128 | 0.7432 | 0.734 | 0.27% | 12.76% | 25.24% |
| 2 | events | Q2 | 1.7555 | 1.7252 | 0.983 | 0.27% | 12.76% | 25.24% |
| 2 | clustered | Q1 | 1.1598 | 7.3392 | 6.328 | 40.11% | 12.76% | 1.64% |
| 2 | clustered | Q2 | 1.8025 | 7.2700 | 4.033 | 40.11% | 12.76% | 1.64% |
| 2 | random | Q1 | 1.0063 | 26.9080 | 26.740 | 40.76% | 12.76% | 57.65% |
| 2 | random | Q2 | 1.6283 | 26.8799 | 16.508 | 40.76% | 12.76% | 57.65% |
| 3 | events | Q1 | 0.9782 | 0.7104 | 0.726 | 0.27% | 12.76% | 25.24% |
| 3 | events | Q2 | 1.6490 | 1.6441 | 0.997 | 0.27% | 12.76% | 25.24% |
| 3 | clustered | Q1 | 0.9760 | 5.2661 | 5.395 | 40.11% | 12.76% | 1.64% |
| 3 | clustered | Q2 | 1.6387 | 6.4039 | 3.908 | 40.11% | 12.76% | 1.64% |
| 3 | random | Q1 | 1.0051 | 26.3031 | 26.169 | 40.76% | 12.76% | 57.65% |
| 3 | random | Q2 | 1.6743 | 27.6043 | 16.488 | 40.76% | 12.76% | 57.65% |

## Verdicts on the Phase 6 claims

The previous machine's milliseconds are historical observations. The
portable tests below evaluate the bounds on the same host.

- events ID, 21,515 B (0.27%) — holds on this fixture (21,515 bytes).

- events category, 1,020,538 B (12.76%) — holds on this fixture (1,020,538 bytes).

- events amount, 2,019,561 B (25.24%) — holds on this fixture (2,019,561 bytes).

- clustered amount, 130,922 B (1.64%) — holds on this fixture (130,922 bytes).

- clustered ID, 40.11% — holds on this fixture (3,209,168 bytes).
- ID ≤50% raw — holds on all three shapes.
- amount ≤50% raw — holds with narrower scope. Fails on random.
- Q1 (1.078 vs 1.074 ms, 1.00×), ≤1.10× — fails as a general bound. 6/9 observations exceed it.
- Q2 (3.03 vs 2.86 ms, 1.06×), ≤1.10× — fails as a general bound. 6/9 observations exceed it.
- Bit-exact reopening — holds for all three shapes in all runs.

Use the following scope when quoting these results. Encoded size depends
on ordering and value range. Query cost depends on codec and predicate.
Report the individual shape, machine and timing distribution above.

Run `RUSTFLAGS="-C target-cpu=native" cargo run --release --locked --bin codec_shapes -- "$(mktemp -d)/store"`
three times. Each run writes a fresh store and prints JSONL.
