# Changelog

All notable changes to `rul-sqlite` (`rulite`) are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and releases adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.6.0] - 2026-12-28

### Added
- **Flat Open-Addressed Spill Tables & In-Place MSB Radix Sort (#463):** Replaced `HashMap` with flat open-addressed `AggTable` (24 B/slot, depth-salted SplitMix64) and `JoinBuildTable` (16 B/slot inline + lazy `dup_lists`, `reset()` releases backing capacity to prevent cross-partition budget poisoning), direct emit, in-place American Flag MSB radix sort, and packed byte-buffer I/O (`0 unsafe`, `0` new deps) plus standalone `crates/kernels/tests/redteam_spill.rs` (7/7). On 1M-row Apple M1 Max (`load avg 111–140` caveat): `agg-inmem` `1.28–1.33×`, `agg-spill-4m` `2.46–3.73×` (`-10.2 MiB` RSS), `agg-spill-1m` `1.69–2.39×` (`-13.4 MiB` RSS), `join-inmem` `1.77–1.78×`, `join-spill-1m` `3.06–5.23×` (`-2.8 MiB` RSS); `join-spill-4m` `1.75–1.97×` (`+3.1–4.8 MiB` RSS).
- **`RULP3` Fast `SplitBlockBloom`, 4-Way Safe `CRC32C` & Streaming Bundle Pack (#464):** Kept `RULP2` (`splitmix64(fnv1a_64)`) 100% compatible with `v0.5.0` (branchless `may_contain_hash` still cuts `100k` neg probe `156.1 → 25.6–57.0 ns`), added opt-in `RULP3` (`sbbf_hash_bytes` 128-bit `mum_xor`, `2.6–3.5 ns` @ `100k`, `1.062%` FPR vs Parquet Poisson mean `1.0192%`), 4-way slice-by-8 Castagnoli `crc32c_bytes` (`0 unsafe`, `4.9–5.9 GiB/s`, `4.4×–9.4×`), streaming two-pass `pack_store_dir_inner` (`TempFileGuard` + zero-alloc streaming SHA-256), and `crates/store/tests/redteam_bloom_bundle.rs` (7/7).
- **Atomic `Collection::insert_batch`, `UnitCos` HNSW Pool & Zero-Alloc Pre-Sorted `quant` (#465):** Added `Collection::insert_batch` (single-pass validation, atomic rollback, single locked append), `BuildData::UnitCos` + L1D `BuildVisitedBitset` + persistent `Barrier` worker pool (`1T == 4T == 8T` bit-exact, `RULH1` layout unchanged), zero-alloc inline filter path in `quant.rs` for strictly ascending slices, and `redteam_hnsw_quant.rs` (3/3) + `redteam_vec_batch.rs` (3/3).
- **Parallel Branchless `Q2 AmountGt::prepare` & `u32` Group Lanes (#466):** Added NEON `2d` branchless `inspect_tile` + exact fallback, work-stealing `inspect_workers` (auto-enabled `>= 4M` rows), and `AmountGt::{prepare_workers, with_threshold, max_int}` (`100M / 10T prepare_ms`: `495.87 → 36.07–83.06 ms`, `-2.61B` retired instructions, bit-exact `1T == 10T`; standalone pure-inspect microbench `8.37 ms` min / `10.67 ms` med), narrowed per-lane counts to `[u32; 16]` in `groups.rs`, and added `redteam_q2_prepare.rs` (5/5).
- **16-PR Hardening & Feature-Gate Wave (#431, #432, #434, #435, #438–#441, #444–#451):** Added optional `arrow-parquet` (`#431`) and `ts-ast` (`#434`) Cargo feature gates, spill collision re-salting (`#432`), zero-copy SCIP wire decoder & external-symbol dedupe (`#435`), canonical frame `try_encode` & layout/arena optimizations (`#438`), manifest/bundle/cvec hardening + FK `ref_table`/`ref_column` check (`#439`), `vec` corrupt-dict/`k=0` guards + pairwise bottom-up `TagPostingIndex` union + symmetric tombstone filtering (`#440`), Alien hardening + 3-state `ImpHit` & `BTreeSet` import dedupe (`#441`), `rul-adapter`/`sql`/`engine`/`columns`/`kernels`/`index`/`test-xray`/`mcp` hardening + adversarial suites (`#444`–`#451`), and Alien self-recursion / `QuadraticAccumulator` perf rules (`#456`).
- **Release & CI Improvements (#428, #430, #437, #442):** Bumped workspace MSRV to `1.98.0` (`#428`), hardened `proofs/lean4/check.sh` & adversarial spill tests (`#430`), made `macos-15` release/wheel jobs non-blocking (`#437`), and wired `CARGO_REGISTRY_TOKEN` from `crates-io-auth-action` output (`#442`).

### Fixed
- **Foreign-Key `ref_column` & SCIP Pass 1 Tokenization (#459, #460):** Aligned `check_fks` with `parse_manifest` to require `ColKind::F64` on `fk.ref_column` (`#459`), and gated SCIP Pass 1 definition token appends on `is_new` with a colliding-symbol regression test (`#460`).
- **Codegraph Call/Super Resolution & MCP `graph_explore` (#455, #457):** `graph_explore` `structuredContent` now carries `matches` (`#454`/`#455`), bare calls never resolve to own-type methods (`#452`), and `super`/`parent` calls never self-loop (`#453`/`#457`).

### Docs
- Refreshed Cloudflare Workers local-`workerd` verification for `v0.5.0` (`#80`/`#461`, `wrangler 4.170.0`, no live deploy), flagged the `2026-12-09` parallel/WASM matrix as stale pending `#65` (`#458`), and added the 2-line `onboard.md` pointer in `README.md` (`#462`).

## [0.5.0] - 2026-12-25

### Added
- **Alien (`.aln`) Language Codegraph Ingest Frontend (#429):** Added pure-Rust, zero-unsafe, WASM-safe iterative S-expression frontend (`crates/codegraph/src/ingest_alien.rs`, `MAX_SEXP_DEPTH = 256`) supporting `module`, `import` (`:as` / `:only`), `export`, `def`/`def-`/`defun`/`defun-local`/`defmacro`/`extern-c`/`export-c`, `struct`/`defstruct`/`data`/`type`/`newtype`, `trait`/`impl` (`:super` & `Target::Trait` scopes), AST-level `FnComplexity`, pipeline `->>`/`->`, and strict visibility resolution; wired across `lang: "alien"` / `"aln"` / `"auto"`, `atlas_export`, disk-cached incremental ingest, `dep_impact`, and `rulite-mcp`.
- **OIDC Trusted Publishing CI Workflows (#409):** Added `.github/workflows/publish-crates.yml`, `.github/workflows/publish-npm.yml`, and `publish-pypi` job in `.github/workflows/python-wheels.yml` (8/14 crates live on `crates.io` and `@aikitllc/rul-sqlite-wasm@0.4.0` live on `npm`).
- **Direct Columnar SQL Bridge, Bounded AST Cache & SQLite Boundary Guard (#415):** Added `SqlDb::load_table_f64` (100k-row `channel_bench` bridge build `159 ms → 1 ms`), 64-entry LRU `Statement::Query` AST cache (≤ 4 KiB), and CI `cargo tree` guard barring `rusqlite`/`libsqlite3-sys` from core/wasm `normal,build` graphs (with native positive control).
- **Size-Gated Zstd `RULB1` Bundle Entries (#416):** Added `DictionaryZstd`/`ColumnDataZstd`/`VectorDataZstd`, verify-before-decode SHA-256, `256 MiB` zip-bomb cap, and `wasm32`-safe error handling (`bundle_dict_bench`: raw `.dict` `-49.8%`, `FSB+U256` `-53.4%` vs raw `.dict`).
- **Parquet `PAR1` Header Coalesce & Safe Waker (#417):** Coalesced `(0, 4)` header magic read into `coalesce_ranges` (`scenario_A` `22→21` reqs, `scenario_C` `4→3` reqs, `0` extra bytes) and replaced `unsafe Waker::from_raw` with `std::task::Waker::noop()` (ratcheted `range_reader.rs` `unsafe_budget` `1 → 0` in `docs/vitals_lock.json`).
- **Parquet `SplitBlockBloom` (`RULP2`) & Pure-Rust Castagnoli `CRC32C` (#418 / #424):** Added 256-bit `SplitBlockBloom` (`SBBF_SALT`, `0.983%` FPR at 100k keys vs legacy `BundleBloom` `11.88%` at 65 KiB cap), backward-compatible `RULP2`, and slice-by-8 `crc32c_bytes` (`9.3×–17.7×` faster than `sha256_bytes` for local checks; SHA-256 kept mandatory on remote `RULB1`).
- **Standalone `rul-sqlite-wasm-lite` Profile (#419 / #427):** Added zero-dep `no_std` C-ABI `wasm/lite/` (`2,801 B` raw / `2,188 B` gzip-9, CI ratchet `8,192 / 4,096 B`), Node smoke test, and additive CI job step.
- **External Disk-Spilling HashAgg & Grace Hash Join (#420 / #425):** Added `rulite_kernels::spill` (`#[cfg(not(target_arch = "wasm32"))]`, RAII `TempSpillDir`, canonical `-0.0 == 0.0`, fail-closed skew guard). At 1M rows (`1 MiB` budget): `-49.6%` Agg RSS / `-70.3%` Join RSS (`1.69×–2.07×` SSD I/O overhead).
- **Parameterized SQLi-Immune `sql_render` (#421 / #423):** Added `crates/sql/src/render.rs` (`RenderDialect::{Postgres, DuckDb, Sqlite}`, `$1..$N` / `?1..?N`, ANSI double-quote escaping, NUL/empty identifier rejection, live `rusqlite` parity suite).
- **Offline Lean 4 Soundness Certificates (#422 / #426):** Added `proofs/lean4/` (`Init` only, zero Mathlib, zero Cargo/runtime dep) covering `RangePred`/`interval_may_match`, `i64_to_f64_floor`/`ceil`, and `SafeInt53` (`check.sh`: `0 sorry`/`0 sorryAx`/`0 admit`/`0 axiom`; local Lean kernel typecheck `[SKIP]` when `lean`/`lake` absent).

### Changed
- **Third-Party Crate Upgrades (#410–#414):** Bumped `lz4_flex 0.12 → 0.14.2` (#410), `zstd 0.13 → 0.14.6` (#411), `sqlparser 0.59 → 0.64.0` (#412), `oxc_* 0.158 → 0.164.0` (#413), and `arrow-*/parquet 57 → 60.2.0` with full lockfile deduplication to 1 copy each of `lz4_flex`/`zstd`/`zstd-safe` (#414).
- **Benchmarks & Docs Refresh:** Published verified CI snapshot from `147635d` (`docs/benchmark.json`, `docs/reference.json`, `docs/bench_compare_2026-12-25.{md,json}`, `docs/run-index.json`), added `docs/bench_spill_420.md`, refreshed `docs/bench_bundle_dict_364.md`, `docs/bench_range_reader_229.md`, `docs/benchmarks_honestly.md`, `docs/feature_matrix_sqlite_2026-12-09.md`, `docs/quality.md`, `docs/distribution_listing_pack.md`, `docs/vitals_lock.json`, `wasm/README.md`, and `README.md`.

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
