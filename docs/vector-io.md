# Vector snapshot memory

The RULV1 reader checks the header, row count, dimension and file length
before allocating its final f32 column. The writer borrows the payload
directly on little-endian hosts. Foreign-key validation and publication
share the same immutable tables. File sync, rename, directory sync and
manifest ordering remain unchanged.

## Paired store measurements

[Raw samples](checks/vector-io.json) from Apple M1, 16 GiB, macOS 26.7.3,
Rust 1.100.1, release with target-cpu=native, shared load. One 65,536 × 768
f32 column (192 MiB payload), gen_embeddings with EMBED_SEED. Seven pairs,
alternating order, separate processes. Version 0 is f31acb0 and version 1
is b183329. All 14 vector files had identical SHA-256 digests. Every reopen
returned the original table checksum.

| Median | Before | After |
|---|---:|---:|
| Commit peak RSS | 577.1 MiB | 193.6 MiB |
| Open peak RSS | 385.6 MiB | 193.6 MiB |
| Commit time | 1437.9 ms | 1129.0 ms |
| Warm open time | 1254.3 ms | 1255.5 ms |

Peak RSS covers the whole process, including generation for commit.
The commit timer begins after generation. Open runs immediately after
writing, including checksum and finite-value validation. The extra output
fingerprint is outside both timers. Concurrent work affected latency.
The evidence supports a memory reduction at this size. Warm open time
was effectively flat. Larger-than-RAM reads and mmap remain open in #111.

## Reproduce on macOS

Copy the same [example](../crates/store/examples/vector_io.rs) to
crates/store/examples in the baseline checkout. Build both revisions
with separate target directories. Run the [driver](checks/vector_io.py)
under Python 3.11 or newer from a scratch directory. It uses macOS
/usr/bin/time -l and writes vector-samples.json in that directory.

```sh
RUSTFLAGS="-C target-cpu=native" cargo build --locked --release -p rulite-store --example vector_io
python3 /path/to/docs/checks/vector_io.py /path/to/old/vector_io /path/to/new/vector_io 65536
```

## Product check at 1,000,000 × 768

The [vector snapshot workflow](../.github/workflows/vector-snapshot.yml)
runs the raw frame oracle, product ingest and reopened search in separate
processes. It compares top ten row IDs and exact distance bits with and
without the Rul metadata filter. The artifact includes the runner,
reference, query timings, vector file hash and per-process memory reports.
The reopen process includes searches. Its peak RSS covers both operations.
This check gates correctness. It does not enforce hardware-dependent times.
