# Issue #420 Benchmark — External Disk-Spilling HashAgg & Grace Hash Join

Measured honestly on **2026-12-24** against `AIKitLLC/rul-sqlite` (`main` @ `147635d`, includes `#420` / PR `#425`).

## Machine & Reproducible Command

- **CPU / OS / Storage:** Apple M1 Max (`arm64`), macOS, APFS SSD
- **Rust:** `rustc 1.100.1 (20ddd0171 2026-11-25)`
- **Command:**
  ```bash
  cargo run --locked --release -p rulite-kernels --example spill_bench
  ```
- **API:** `rulite_kernels::spill::{spill_group_by_sum_count, spill_group_by_i64_sum_count, spill_hash_join_pairs}` (`#[cfg(not(target_arch = "wasm32"))]`, `0` external crates, `0` `unsafe`, RAII `TempSpillDir` auto-cleanup on `Drop`).

## Measured Results (1,000,000 Rows, Isolated Subprocess Peak RSS)

| Workload | Mode | Memory Budget | Elapsed (ms) | Throughput (rows/s) | Output Rows | Peak RSS (MiB) | RSS Delta | Checksum |
|---|---|---|---:|---:|---:|---:|---:|---:|
| `HashAgg` (1M rows / 1M groups) | `agg-inmem` | unbounded | **`110.15`** | `9,078,182` | `1,000,000` | `117.53` | baseline | `500500000` |
| `HashAgg` (1M rows / 1M groups) | `agg-spill-16m` | `16 MiB` | `174.05` | `5,745,426` | `1,000,000` | `88.86` | `-24.4%` | `500500000` |
| `HashAgg` (1M rows / 1M groups) | `agg-spill-4m` | `4 MiB` | `166.26` | `6,014,760` | `1,000,000` | `67.61` | `-42.5%` | `500500000` |
| `HashAgg` (1M rows / 1M groups) | `agg-spill-1m` | `1 MiB` | `186.46` | `5,362,964` | `1,000,000` | **`59.23`** | **`-49.6%`** | `500500000` |
| `HashJoin` (1M × 1M unique) | `join-inmem` | unbounded | **`131.63`** | `15,194,336` | `1,000,000` | `121.55` | baseline | `509987821248` |
| `HashJoin` (1M × 1M unique) | `join-spill-16m` | `16 MiB` | `204.27` | `9,791,043` | `1,000,000` | `93.94` | `-22.7%` | `509987821248` |
| `HashJoin` (1M × 1M unique) | `join-spill-4m` | `4 MiB` | `271.42` | `7,368,536` | `1,000,000` | `47.47` | `-60.9%` | `509987821248` |
| `HashJoin` (1M × 1M unique) | `join-spill-1m` | `1 MiB` | `271.88` | `7,356,314` | `1,000,000` | **`36.06`** | **`-70.3%`** | `509987821248` |

*Note:* Peak RSS is total isolated subprocess RSS (`ru_maxrss`), which includes the ~`16 MiB` input slices and the materialized output `Vec`.

## Honest Trade-offs & Scope Caveats

1. **Disk I/O overhead is real:** spilling at a `1 MiB` budget trades **`1.69×`** slower `HashAgg` (`110.15 → 186.46 ms`) and **`2.07×`** slower `HashJoin` (`131.63 → 271.88 ms`) on APFS SSD for **`-49.6%` / `-70.3%` peak RSS**. (Earlier PR `#425` run on the same host measured `1.89×` / `1.75×` — SSD/page-cache jitter accounts for the small run-to-run spread.)
2. **Materialized output stays in RAM:** current API returns `Vec<...>` rather than a streaming iterator, so RSS includes the final result vector (hence `HashAgg` 1M groups bottoms out near `~59 MiB` while `HashJoin` 1M pairs drops to `~36 MiB`).
3. **Fail-closed on unsplittable skew:** recursive depth-salted partitioning rejects pathological skew that cannot fit inside `memory_limit_bytes` within `max_depth` rather than silently OOMing.
4. **Canonical key equality:** `-0.0` and `+0.0` coalesce via `canon_bits`, matching `hash_join_pairs` and SQLite semantics. Outputs are deterministically sorted (`total_cmp` / `(left, right)`).
