# Changelog

All notable changes to `rul-sqlite` (`rulite`) are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and releases adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-23

> Tag `v0.3.0` already exists at `e9f8ac9` (2026-12-21); this release bumps to `0.4.0` so crates.io and GitHub tags align cleanly.

### Added
- **Rul `v1.3.3` (`e63c76b5`) Official Upstream Alignment:** Switched dependency and active docs from fork `AIKitLLC/rul` to official `rul-lang/rul` (#400) and bumped pin `459e1d69` → `e63c76b5af0c539a3f598c9ca81a812d28ad1fe4` (`rul` v1.3.3: `#126` x86_64 bulk u8 copy trap parity, `#127` verifier inherited-lease write check).
- **Rul `v1.3.2` (`459e1d69`) Alignment & Gap E Lazy Tile Decoding (#387, #395):** Updated `rul` pin from `bd5af990` → `f42c7730` → `459e1d695916e6b9d739f84e286f37c6e7943651` (`rul` v1.3.2: `#114`, `#115`, `#117`, `#118`, `#120`, `#121`, `#123`), added append-only `RUL-R017`/`RUL-R018` diagnostics, exposed `TileDecodeProvider` on `VerifiedHandle`, multi-column `zonemaps` + `count_prunable_tiles`, `CcolTileIndex` (`rulite-store`) + `CcolTileProvider` (`rulite-engine`), and `build_zone_map_with_bloom` (`rul#108`).
- **`rul::cas` Parity Harness & Sorted Fast-Paths (#387, #393):** Added `tests/cas_parity.rs`, `examples/rul_cas_ab.rs` (`docs/bench_rul_cas_ab_2026-12-22.md`), and fail-closed `count_distinct_sorted_f64` / `group_by_segmented_sorted_f64` fast-paths wired into `Engine::count_distinct` and single-column `Engine::group_by_multi` (zero heap allocation when `keys[0] > keys[1]`, `-0.0` → `+0.0` canonicalization).
- **`stdlib/sha256.rul` A/B Report & `.rl` vs `.rul` Convention (#393):** Added `examples/sha256_rul_ab.rs` (`docs/bench_sha256_rul_ab_2026-12-22.md`) confirming Tier 0 RLFX is `323×–591×` slower than pure-Rust `bundle::sha256_bytes` (kept native Rust), and clarified `.rl` vs `.rul` naming in `crates/codegraph/rul/MANIFEST.md`.
- **Single-File Proof-Carrying Bundle `RULB1` (#380, #383):** Added per-chunk SHA-256 footer index, Bloom/prefix pruning metadata, HTTP Range client (`bundle_range.rs`), and `.dict` dominance benchmark (`docs/bench_bundle_dict_364.md`).
- **Lossless Ingestion & Refinement Types (#375, #378, #382, #386):** Preserved CSV/TSV integer tokens outside `[-2^53, 2^53]` as `Text`, added `SafeInt53`/`U256`/`FixedSizeBinary(20/32)` enforced at CSV ingest boundaries (`ingest_csv_*_with_refinements`), plus #382 boundary tests and trailing quoted empty CSV row fix (#386).
- **Codegraph Static Hygiene & `Memory` Category (#377, #384):** Added `RuleCategory::{Arch, Perf, ErrorHygiene, Memory}`, banned silent `.catch()` swallowing and bare `#[ignore]` bypasses.
- **WASM `Sq8`/`Bq1` & Edge Isolation Guard (#373, #381):** Added feature-gated `Sq8`/`Bq1` vector search + npm metadata (`wasm/package.json`), CI/test guard preventing `import-sqlite` leakage into `rul-sqlite-wasm`, and `docs/bench_range_reader_229.md`.
- **1-Bit Quantization, Metadata Filters & Hybrid RRF (#372, #374):** Added `Bq1Index` (4-bit asymmetric scoring) and dictionary String/UUID/Tag metadata filters with unified `hybrid_search` RRF.
- **PyO3/Maturin `rulite-vec` Package & Scale Matrix (#368, #379):** Added Python bindings, 10k/100k/1M 5-engine benchmark, 1M/10M/100M scale matrix vs DuckDB & SQLite, block-packed Q2, and work-stealing Q1/Q5.
- **Hardened Adversarial Suite (#376):** Promoted 12 fixed adversarial probes from `#[ignore]` to blocking.
- **Post-Merge Benchmarks, Review Rebase Rule & CI Speedups (#396):** Enabled `push: branches: [main]` on `frame-delta.yml` and `feature-report.yml`, added pre-review/merge rebase rules in `CONTRIBUTING.md` and PR template, `CARGO_INCREMENTAL=0`, `line-tables-only`, concurrency cancellation on PRs, and `pip`/`npm`/`wasm-bindgen` caches.
- **Dual License Parity with `rul`:** Added root `LICENSE-APACHE` alongside `LICENSE-MIT` matching `license = "MIT OR Apache-2.0"`.

### Fixed
- **Codegraph Receiver & Test-Script Resolution (#385):** Blocked generic/unimported receiver fallbacks and non-Rust test-script call targets.
- **Packaged `rulite-columns` Test Self-Containment:** Moved `dictionary.rl` test fixture into `crates/columns/tests/fixtures/dictionary.rl` so packaged `.crate` tests do not read outside the crate root.
- **Codegraph Workspace Dependency Inheritance:** Updated `discover_cargo_workspace_deps` (`crates/codegraph/src/ingest_rust.rs`) and `precision_hardening.rs` to resolve `{ workspace = true }` dependencies from root `[workspace.dependencies]` (fixes self-dogfooding when workspace manifests inherit deps).
- **Feature Report CI Stability (#387):** Removed `Swatinem/rust-cache` from `feature-report.yml` where `RUSTFLAGS='-C target-cpu=native'` caused cross-CPU SIGILL, and logged child `returncode` in `scripts/bench_compare/run_bench_compare.py`.

### Packaging Note
- Centralized all **39/43** non-dev internal workspace dependencies in root `Cargo.toml` `[workspace.dependencies]` (`version = "0.4.0"`); the 4 `[dev-dependencies]` (`bench->interchange`, `rul-adapter->kernels`, `store->index`, `vec->kernels`) intentionally stay path-only (stripped on publish, keeping Wave 1 decoupled).
- **8/14 crates** (`rulite-columns`, `rulite-frames`, `rulite-kernels`, `rulite-index`, `rulite-sql`, `rulite-store`, `rulite-test-xray`, `rulite-interchange`) have zero git dependencies and are ready for `crates.io` via `scripts/publish_crates.py` (with clean-tree enforcement, sparse-index propagation wait, and idempotent skip/resume).
- **6/14 crates** (`rulite-rul`, `rulite-codegraph`, `rulite-engine`, `rulite-vec`, `rulite-bench`, `rulite-mcp`) directly or transitively depend on `rul` (git dep) until `rul` is published on `crates.io`.
- Extended `.github/workflows/release.yml` to verify `bindings/python/*`, `wasm/package.json`, `CHANGELOG.md`, `[workspace.dependencies]`, and dry-run `scripts/publish_crates.py`.

## [0.3.0] - 2026-12-21

> Tagged `v0.3.0` at `e9f8ac9` (175 commits after `v0.2.0`). Key highlights from git history:

- **Vector & Quantization:** Wave-parallel deterministic HNSW & `RULH1` sidecars (#366), flat-`u32` SIMD SQ8/SQ4 (#362), persisted `RULQ1` mmap ANN (#358), mmap-backed `.col`/`.vec` readers (#341), Store v3 `.cvec` LZ4 & atomic multi-generation swap (#304).
- **Quant & Streaming Primitives:** Fixed-point OHLCV, rolling VWAP, ring frames & CI vitals lock (#360), ASOF JOIN (#358), generated columns & snapshot/table TTL (#334).
- **Interchange & Storage:** `AsyncRangeReader` with footer-first Parquet projection & row-group pruning (#344).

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
