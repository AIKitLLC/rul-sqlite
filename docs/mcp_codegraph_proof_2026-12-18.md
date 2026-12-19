# `rulite-mcp` (rul-codegraph) Clean-Room Proof & A/B Benchmark Report

- **Generated UTC:** `2026-12-19T02:34:09Z`
- **Binary:** `rulite-mcp 0.2.0+1c713970 (rul 39bc11d8)`
- **Host:** `Darwin arm64 (25.6.0), Python 3.9.6`
- **Methodology:** Live persistent stdio JSON-RPC 2.0 against release `rulite-mcp` binary on real production repositories (`AIKitLLC/rul-sqlite` and `AIKitLLC/change-atlas`). Zero mocked outputs, SHA-256 byte-exact parity checks.

## 1. Polyglot Ingest & Zero-Cold-Start Persistence (`graph_ingest` vs `graph_load`)

| Target | Lang | Nodes | Edges | Cold Ingest (ms) | Throughput (nodes/s) | `graph_save` (ms) | Store Size (KiB) | Cold `graph_load` (ms) | Reload Speedup | SHA-256 Parity |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `rul-sqlite-crates` | `rust` | 1,793 | 5,574 | 89.12 | 20,118 | 293.54 | 1187.0 | **3.77** | **23.64x** | PASS (`47288cd320b7232d`) |
| `change-atlas-rust` | `rust` | 212 | 619 | 16.90 | 12,545 | 282.14 | 141.1 | **1.50** | **11.28x** | PASS (`1c6b04ed20006192`) |
| `change-atlas-cloud-js` | `ts` | 1,519 | 4,975 | 59.36 | 25,590 | 277.26 | 1004.6 | **3.16** | **18.76x** | PASS (`a42af571faf917d8`) |
| `change-atlas-scripts-py` | `python` | 598 | 1,599 | 23.19 | 25,791 | 288.02 | 391.9 | **1.80** | **12.87x** | PASS (`9d0b61432016fd4e`) |
| `change-atlas-polyglot` | `auto` | 2,858 | 8,811 | 129.03 | 22,150 | 290.35 | 1883.0 | **5.59** | **23.08x** | PASS (`629805ec7ab1e741`) |

## 2. Persistent Sidecar Hot Query Latency (`crates`, 1,793 nodes / 5,574 edges, 30 rounds)

| MCP Operation | p50 (ms) | p95 (ms) | p99 (ms) | Payload (B) | Est. Tokens |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `arcade_report_summary` | **0.185** | 0.291 | 0.394 | 59,948 | 14,987 |
| `graph_hotspots_top20` | **0.122** | 0.273 | 0.278 | 9,540 | 2,385 |
| `graph_lookup_exact` | **0.020** | 0.084 | 0.119 | 505 | 127 |
| `graph_lookup_partial` | **0.047** | 0.170 | 0.170 | 1,861 | 466 |
| `graph_expand_2hop` | **0.221** | 0.467 | 0.596 | 31,571 | 7,893 |
| `graph_blast_radius` | **0.534** | 0.692 | 0.784 | 3,321 | 831 |
| `arcade_context_diff_impact` | **0.197** | 0.280 | 0.404 | 607 | 152 |
| `arcade_context_for_task` | **0.466** | 0.632 | 0.637 | 2,998 | 750 |
| `arcade_guard_check` | **0.927** | 1.146 | 1.164 | 376 | 94 |

## 3. Real Git Commit Ground-Truth A/B Proof (`rulite-mcp` vs Naive Module Scan + `grep`)

| Repository | Commits Tested | Mean Co-Change Recall | Median Token Reduction | Median Latency Speedup |
| :--- | ---: | ---: | ---: | ---: |
| `rul-sqlite` | 15 | **58.9%** | **99.38%** | **47.08x** |
| `change-atlas` | 6 | **70.8%** | **96.50%** | **32.75x** |

## 4. Top Real Performance & Complexity Hotspots (`graph_hotspots`)

| Function | File:Line | Fan-In | Cyclomatic | Cognitive | Max Loop Depth | LOC | In SCC | Score |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | :--- | ---: |
| `detect_smells` | `codegraph/src/smells.rs:78` | 11 | 38 | 81 | 3 | 237 | `False` | **2,292** |
| `ingest_php_files` | `codegraph/src/ingest_php.rs:388` | 4 | 83 | 237 | 3 | 285 | `False` | **1,960** |
| `ingest_rust_files_with_deps` | `codegraph/src/ingest_rust.rs:1120` | 3 | 100 | 308 | 3 | 386 | `False` | **1,920** |
| `ingest_jvm_files` | `codegraph/src/ingest_jvm.rs:449` | 4 | 67 | 186 | 3 | 215 | `False` | **1,625** |
| `ingest_go_files` | `codegraph/src/ingest_go.rs:253` | 4 | 51 | 151 | 3 | 197 | `False` | **1,370** |
| `ingest_c_cpp_files` | `codegraph/src/ingest_c_cpp.rs:472` | 4 | 49 | 147 | 3 | 207 | `False` | **1,340** |
| `ingest_py_files` | `codegraph/src/ingest_py.rs:323` | 4 | 43 | 127 | 3 | 183 | `False` | **1,210** |
| `build_report_rul` | `codegraph/src/rul_host.rs:219` | 8 | 18 | 41 | 3 | 142 | `False` | **1,179** |
| `nearest_rul` | `codegraph/src/rul_host.rs:874` | 4 | 23 | 46 | 4 | 104 | `False` | **985** |
| `scc_components` | `codegraph/src/arcade.rs:198` | 6 | 20 | 40 | 3 | 115 | `False` | **924** |
