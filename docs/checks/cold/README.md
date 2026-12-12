# Process startup and first result

Apple M1, macOS 26.7.3, rustc 1.100.1, release with target-cpu=native.
The [runner](../../../scripts/bench_compare/cold.py) checks each result
after timing from process launch to the first output line. It rotates the
starting process and reverses order on alternating rounds. OS caches are
warm. This shared host had substantial background work, including a paced
reader test. Do not infer a general engine ranking from these times.

## BEFORE/AFTER

Base 31cc08b versus deferred demo construction. All cells show median / p95
in milliseconds across [50 starts per case](times.json). SQLite 3.51.0
(system CLI) and DuckDB 2.0.1 (native CLI) run an in-memory SQL sum over
the same eight integer amounts that Rul generates. Each returns 42668.
The CLI interfaces and setup work differ. The Rul path still verifies its
program. A separate one-million-row Rul sum must equal 5005159729.
The describe probe reads metadata only.

| First output | Before | After |
|---|---:|---:|
| sum8 | 8.593 / 66.498 | 10.342 / 77.216 |
| large | 38.765 / 324.531 | 37.240 / 368.255 |
| describe | 34.895 / 252.549 | 10.075 / 39.736 |
| SQLite sum8 | 14.100 / 57.098 | unchanged binary |
| DuckDB sum8 | 96.373 / 873.548 | unchanged binary |

The metadata request avoids generating unused columns and an index. The
first data query still pays the full setup cost. The eight-row result was
slower in the first session. Keep the [second session](replica.json) of
100 starts per case alongside it to show variability.

| Repeat | Before | After |
|---|---:|---:|
| sum8 | 12.345 / 35.879 | 11.529 / 32.198 |
| large | 44.375 / 115.985 | 44.781 / 112.031 |
| describe | 42.228 / 119.204 | 12.518 / 35.041 |

Run the command in the [MCP guide](../../../crates/mcp/README.md#startup-and-first-data-access).
The Linux packaging job gates result accuracy on fresh processes and saves
the samples. Latencies depend on OS scheduling and page cache state.
