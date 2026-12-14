# Changelog

All notable changes to `rul-sqlite` (`rulite`) are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and releases adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2026-12-14

### Added
- **Tier 1 Pure-Rust TypeScript/JS/TSX AST (`rulite-codegraph`, #239):** Replaced the TS line scanner with `oxc_parser 0.158` (`default-features = false`, zero C FFI, `wasm32-unknown-unknown` compatible), capturing Prettier multi-line arrow functions, class methods, multi-line imports/re-exports, JSX components, generics, and `new` `Uses` edges with syntax-error fallback recovery.
- **Tier 2 Official Compiler Semantic Ingest (`lang="scip"`, #240):** Zero-dependency pure-Rust binary `.scip` protobuf wire decoder supporting native compiler indexes (`scip-typescript`/`tsgo`, `rust-analyzer scip`, `scip-java`, `scip-go`, `scip-python`, `scip-clang`) with compiler-exact symbol disambiguation.
- **1-based Declaration Line Spans (`rulite-codegraph` & `rulite-mcp`, #236):** Recorded 1-based declaration line numbers across Rust, TS/JS, JVM, and SCIP, persisted backward-compatibly in `store_bridge` (`cg_nodes.line`), and emitted in MCP `node_json` (`graph_lookup`, `graph_expand`, `graph_blast_radius`, `vector_search`).
- **Build & Version Provenance (`rulite-mcp`, #235):** Added `rulite-mcp --version` / `-V`, `+git_sha` build metadata in MCP `serverInfo.version`, `describe.build` (`version`, `git_sha`, `rul_rev`), expanded `.github/workflows/packages.yml` triggers across `crates/**`, and added `--check` / `--upgrade` / `--force` self-update flags to `integrations/rulite-codegraph-plugin/install.sh`.
- **Portable `rulite-codegraph` Sidecar Plugin (`integrations/rulite-codegraph-plugin/`, #230, #231):** One-command Antigravity / AI Kit Studio / Claude Code / Cursor sidecar bundle.
- **Dual-Transport `rulite-magnet/1` (`integrations/magnet-iroh/`, #233):** Added HTTP WebSeed (`&ws=`) fallback and Provenance metadata (`&src=`, `&rev=`, `&sig=`, `&quorum=`).
- **JVM Codegraph & Doc Hybrid FTS/Vector Channel (#225):** Added Kotlin/Java codegraph ingest and 3-way hybrid RRF `doc_ingest`/`doc_search`.
- **Release Automation (`.github/workflows/release.yml`):** Tag-triggered (`v*.*.*`) 4-target portable binary & plugin release workflow with `SHA256SUMS.txt` verification and workspace version SSOT (`[workspace.package]`).

### Changed
- **Upgraded pinned `AIKitLLC/rul` to `1.3.0 GA` (`ecb786e2`, #241):** Brings the `O(N)` SSA peephole optimizer and AOT bulk Region memory fast path across native and WASM builds.
- **Codegraph & MCP Zoom-Out Optimizations (#238):** CSR Kosaraju SCC, dense module IDs, bitset BFS, and immutable `GraphEntry` caches.
- **HNSW ANN Index (#226):** Algo 4 neighbor heuristic, flat layer-0 layout, `VisitedBitset`/Epoch, and 4-way f32 + exact f64 rerank.
- **Opt-in `VerifiedHandle` (`verify-once-prototype`, #224):** Eliminates redundant verification passes on cached Rul plans.

## [0.1.0] - 2026-12-09

- Initial frame-first columnar engine (`rulite-frames`, `rulite-columns`, `rulite-index`, `rulite-kernels`, `rulite-rul`, `rulite-engine`, `rulite-store`, `rulite-sql`, `rulite-interchange`, `rulite-codegraph`, `rulite-mcp`, `wasm/`), Q1–Q26 SQLite exact-equality gates, and MCP `rulite.search` / `rulite.execute` server.
