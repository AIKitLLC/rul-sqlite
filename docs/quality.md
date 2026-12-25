# Product quality checks

Run from the repository root with Python 3 and the pinned Rust toolchain.
The first build fetches dependencies. These commands use synthetic data.

```sh
python3 scripts/smoke_mcp.py
cargo test --locked --workspace quality_
cargo test --locked --workspace
RULITE_HOME="$(mktemp -d)" RULITE_N=1000000 cargo run --locked --release --bin rul-sqlite -- --check-only
```

The smoke check starts a local server with 128 rows, calls search and execute
and verifies the returned table. To try a binary installed outside the
checkout, pass `--binary /path/to/rulite-mcp`. To build a standalone copy
in a fresh directory, run the following on macOS or Linux.

```sh
prefix=$(mktemp -d)
cargo install --locked --path crates/mcp --bin rulite-mcp --root "$prefix"
python3 scripts/smoke_mcp.py --binary "$prefix/bin/rulite-mcp"
```

## What a green run means

The focused tests use the names below. The native reference job runs
the benchmark assertions on fresh data and uploads the log with the
revision and compiler. Q24 and Q25 have error budgets. Q26 checks
100k vectors with 128 components. The native and WASM comparison job
covers Q1–Q5 separately. Shared runner timings are diagnostic.

| Area | Evidence | Remaining question |
|---|---|---|
| Distribution | Standalone binary smoke command | Registry availability and installs |
| Community | [Bug report template](../.github/ISSUE_TEMPLATE/reproducible-bug.md) | Independent reproductions and outside contributions |
| Onboarding | First command checks both MCP tools | First-run time on a clean machine |
| Verification | Native Q1–Q26 assertions and CI artifact | Independent runners |
| Maintenance | Locked workspace, focused regression tests | Additional maintainers |
| Scan and aggregation | Q1–Q10 and quality_skewed_groups_and_join | Wider tables |
| TEXT | Q11–Q14 and quality_dictionary_integrity | Larger vocabularies |
| Hash join | Q15–Q17 and skew with both build sides | Peak memory at high fan-out |
| SQL | quality_atomic_insert and quality_duplicate_targets | Statement-level INSERT only, no multi-statement rollback promise |
| Persistence | Q18–Q20 and quality_snapshot_integrity | Broader crash and concurrency testing |
| Full text | quality_repeated_phrase | High-frequency and multilingual workloads |
| Codecs | quality_checked_tiles checks truncated prefixes for five encodings | More input distributions |
| Sketches | Q24–Q25 and quality_sketch_integrity | Heavy-tail accuracy |
| Ingest | quality_duplicate_headers before publishing a table | Wider schemas and nested data |
| Exact vector | Q26 and quality_unbounded_topk | 768-dimensional workloads |
| ANN | `vitals_lock_gate`, `bench_compare_2026-12-21_ann.md` (#9 bar cleared with opt-in SIMD SQ8/SQ4 + wave-parallel HNSW) | Same-size mutations still require rebuild; exact search remains default |
| F8 | quality_empty_range, Q3, `plan_cache_verifies_once_and_keys_correctly` (#8 & #50 closed; `SumAll` handle ≤1 µs on controlled runs) | No general sub-µs SQL/storage/WASM guarantee |
| Bundle & Bloom (#416, #418) | `zstd_bundle_roundtrip_tamper_and_size_limit_guards`, `RULP1`+`RULP2` `SplitBlockBloom`, RFC 3720 `crc32c_bytes` (SHA-256 kept mandatory on remote `RULB1`) | Loopback HTTP tests exclude WAN/R2 RTT |
| Disk-spilling kernels (#420) | 11 spill parity/skew/RAII-cleanup tests in `rulite-kernels` + `spill_bench` (1M rows) | Output `Vec` stays materialized in RAM; 1.69×–2.07× SSD I/O overhead |
| Parameterized `sql_render` (#421) | `crates/sql/tests/sql_render_parity.rs` (SQLi suite, NUL rejection, live `rusqlite` roundtrip) | L3 SQL subset only |
| `wasm/lite` (#419) | `wasm/check_lite_size.py` (`2,801 B` raw / `2,188 B` gz, ratchet `8,192/4,096 B`) + `node wasm/lite/smoke.mjs` | Core edge primitives only (no SQL parser/planner) |
| Offline Lean 4 (#422) | `bash proofs/lean4/check.sh` (`0 sorry`, `0 sorryAx`, `0 admit`, `0 axiom`, zero Cargo/runtime dep) | Lean kernel typecheck `[SKIP]` locally when `lean`/`lake` absent |
| MCP | quality_query_precision, live stdio smoke, and `rusqlite`/`libsqlite3-sys` `cargo tree` isolation guard (#415) | Overhead on small inputs |
| Codegraph | quality_expand_multiple_blocks and rul_expand_exact_vs_oracle_fixture | Hybrid latency and peak memory |

## Graph reproduction

Run `cargo run --locked --release -p rulite-codegraph --example scale_bench`.
For each seeded graph, the example checks each of 15 timed expansions after
three warmups against the direct traversal, and prints nanoseconds. It also
checks the hybrid result. The Rul program filters both directions of the
frontier's adjacency rows, 256 at a time. The host maintains the seen set.
Traversal visits each reached vertex at most once, then sorts the output.
The older all-pairs BFS figures in [benchmarks](benchmarks.md) describe the
previous implementation. Vector ranking still runs before hybrid expansion.

To contribute a regression test, run one named test with
`cargo test --locked -p rulite-index quality_empty_range`. Include a
minimal fixture, the expected result from an independent calculation and
the failure on the parent revision. Test names and logs describe scoped
checks. They do not yield percentages of product readiness.

## Repeating the scale checks

The native reference job saves the following files alongside reference.log.
Check the revision before comparing numbers from two runs.

- `ranges.json` contains 1,000 alternating pairs after 32 warmup pairs.
  Both paths use the same verified Rul slice program at 1,000 changing
  offsets. The engine uses arithmetic bounds only after checking every
  ID at snapshot build or replacement. The binary-search baseline and
  the engine both have to match the expected slice and sum.
- `graph.log` checks distances, IDs, BFS and complete grouped reports on
  two synthetic graphs up to 102,000 nodes. It gates work counts. A
  single nearest or hybrid timing is a diagnostic, never a latency SLA.
- `recall.tsv` starts with the graph size, partition count and build time.
  Each following line has a query, probes, hits out of ten and two arrays
  of nanoseconds for exact and IVF search. The example uses deterministic
  lexical vectors from the given Rust tree. Full probe must equal exact.
  Partial recall describes that corpus and those 32 queries only.

```sh
cargo run --locked --release --bin range_pairs
cargo run --locked --release -p rulite-codegraph --example ann_recall -- crates
```

## Linux MCP artifact

For Linux x86-64, download `rulite-mcp-linux-x86_64` from a trusted green
main CI run. Unzip the Actions artifact in a fresh directory, change into
that directory and run the commands below. Check REVISION against the
commit you selected. This is a CI build for testing. The checksum detects
transfer errors and is not a publisher signature.

```sh
sha256sum -c SHA256SUMS
tar xzf rulite-mcp-linux-x86_64.tar.gz
cat REVISION
./rulite-mcp --rows 128
```

The last command listens for newline-delimited JSON-RPC on stdin.
CI runs the smoke test on a copy unpacked from the archive.

## Q4 point lookup

The native engine proves the sorted keys are exactly 0 through n−1
when it builds or replaces the immutable snapshot. Only that layout
can use the key as a direct offset. If the source is already in ID order
it reads the same amount column used by scans. Shuffled dense IDs use the
sorted payload. Other layouts retain binary search.
The published Q4 measurement calls Engine::point once per key on the
million-event dataset. It includes allocating the output row. The
other databases use their own adapters on the same key sequence.

For an isolated comparison run `cargo run --release --locked --bin point_pairs`.
The native CI artifact contains points.json. Both paths use the same
snapshot and alternating order. Each batch checks all 1,024 results
against the source column. After eight warmup pairs the harness records
100 pairs in nanoseconds per batch. Dividing by 1,024 gives amortized
lookup cost. Use the separate browser measurement for WebAssembly.
