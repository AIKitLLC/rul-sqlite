# Bounded numeric reads

`Store::fold_raw_column` reads a single raw f64 column at a fixed
manifest epoch. Its input buffer contains at most 65,536 values (512 KiB).
Memory for metadata and the caller's accumulator is additional.
It checks file length before allocation, hashes the encoded bytes in order
and returns the epoch and accumulator only after verifying the checksum.
The callback can see corrupt bytes before verification. Keep intermediate
state private and avoid publishing partial results. Compressed, TEXT and
vector columns are rejected. Other columns are outside this check.

## BEFORE/AFTER

Apple M1, 16 GiB, macOS 26.7.3, rustc 1.100.1, locked native release.
[Five alternating pairs](times.json) after one warmup pair. Each process
reads the same immutable 128 MiB plus 144 byte file (16,777,233 values
and an 8-byte header). Both paths use the same prepared 65,536-row Rul
sum and a 17-row tail. All results match the integer oracle 8,581,546,120
for amount = row index modulo 1024, including epoch and count.

| Path | Median peak RSS | Median load + sum |
|---|---:|---:|
| Existing full projection | 130.03 MiB | 236.42 ms |
| Bounded fold | 2.48 MiB | 207.51 ms |

The speed result includes file cache, validation and program preparation
on a shared machine. The new API is opt-in. Chunked floating-point
reductions can round differently from a full scan. This fixture uses
exactly representable integers throughout. Creation and writes still
need room for the fixture. There is no general spill or mmap implementation.

The Linux CI job applies a 64 MiB virtual address limit to the stream
process only. It first requires a fallible reservation of the full input
to fail, then executes the same checked Rul query. The peak RSS budget
is 16 MiB. The control reads without the address limit.

[Frame log](confirm.log) for the five-session comparison on this host.
Each side uses 10,000 observations. The API is outside the frame hot path.

## Reproduce

```sh
RUSTFLAGS='-C target-cpu=native' cargo build --locked --release --example chunk_sum
python3 scripts/bench_compare/chunk_sum.py target/release/examples/chunk_sum
# Linux
python3 scripts/bench_compare/chunk_sum.py target/release/examples/chunk_sum --cap
```
