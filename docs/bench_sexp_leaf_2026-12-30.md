# Leaf Crate Extraction Benchmark — `rulite-sexp` (`#489`)

Date: `2026-12-30`  
Base commit (BEFORE): `3e0ae84` (`rulite-codegraph` inline S-expression reader inside `crates/codegraph/src/ingest_alien.rs`)  
Branch (AFTER): `refactor/w2-leaf-sexp` (`crates/sexp` zero-dep leaf crate + `rulite-codegraph` reuse + flat `items_buf` exact-fit list staging)

## Scope & Hygiene

Extracted the pure-Rust, zero-external-dependency, `#![forbid(unsafe_code)]`, `wasm32-unknown-unknown`-safe, iterative, depth-bounded `O(N)` S-expression lexer/parser out of `crates/codegraph/src/ingest_alien.rs` into `crates/sexp` (`rulite-sexp`):

- `crates/sexp/Cargo.toml`: `0` external dependencies, `version/edition/license/repository/homepage/rust-version.workspace = true`.
- `crates/sexp/LICENSE-MIT` (SHA-256 `fcd5b6264c26700642b5354fd308ac664aee60c76cc352aba036d6ab69c82ed9`) and `crates/sexp/LICENSE-APACHE` (SHA-256 `d600d4eb2f2ddb775d493f7ad45f293a1939d6ebeb7ae74a4843b61a5aeff980`): byte-identical copies of root licenses.
- `crates/sexp/src/lib.rs`: `#![forbid(unsafe_code)]`, `MAX_SEXP_DEPTH = 256`, `MAX_ESCAPED_SYM_BYTES = 256`, `Sexp<'a>` (`Atom`, `List`, `Quoted`, `Unquote`, `Vector` with `start_line`, `end_line`, `as_sym`, `as_list`), `parse_sexps`, `collect_unquote_exprs`, plus 4 targeted unit tests (including nesting `255`/`256`/`257`/`1_000`/`10_000`, deep quotes/vectors/unclosed inputs, UTF-8 char-boundary truncation, EOF/NUL/CRLF/FF edge cases, and 1,000-case deterministic PRNG fuzzing).
  - Exact zero-behavior-drift micro-optimization: replaced per-list `ParseFrame::List { items: Vec<Sexp<'a>>, .. }` (which grew `0 -> 4 -> 8 -> 16` per list and popped/re-pushed `ParseFrame::List` on every child) with a `Copy` `ParseFrame::List { start_idx, start_line }` plus a single file-local flat `items_buf: Vec<Sexp<'a>>` staging stack. Empty lists return `Vec::new()` (0 allocs); non-empty closed lists drain `items_buf[start_idx..]` once into an exact-capacity `Vec<Sexp<'a>>` (zero per-list reallocations, zero slack capacity). String literals remain interned as `Cow::Borrowed("")` with `is_string: true`. `size_of::<Sexp<'a>>()` remains `40 B` (`size_of::<Cow<'_, str>>()` = `24 B`).
- `crates/codegraph/Cargo.toml`: added `rulite-sexp = { version = "0.6.0", path = "../sexp" }`.
- `crates/codegraph/src/ingest_alien.rs`: deleted 488 lines of duplicate lexer/parser code; imports `collect_unquote_exprs`, `parse_sexps`, `Sexp` from `rulite_sexp` (Alien-specific scope/grammar helpers remain in `ingest_alien.rs`).
- `crates/codegraph/src/perf_rules.rs`: imports `collect_unquote_exprs`, `parse_sexps`, `Sexp` directly from `rulite_sexp`; updated doc comments.
- `xtask`: added `sexp` to `LAYERS[0]` (`columns digest frames kernels sexp zonemap`).
- `Cargo.lock`: `+5` lines only (`rulite-sexp 0.6.0` package entry and `rulite-codegraph -> rulite-sexp` edge); `0` external dependency changes.
- Outside-ownership notes: root `Cargo.toml`, `scripts/publish_crates.py`, `docs/vitals_lock.json`, and all other crates were left untouched.

## Host & Contention Disclosure

- Machine: Apple M1 Max (`10` cores, `32 GiB` RAM, `aarch64-apple-darwin`)
- Compiler: `rustc 1.101.0 (4fe83d837 2026-12-22)`, `cargo 1.101.0 (6b5fa4792 2026-12-16)`
- Profile: `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`); `rulite-codegraph` benchmarked with `default-features = false` (`ts-ast` off) to isolate Alien graph/perf costs without `oxc_parser`.
- Fixtures:
  - Synthetic: `small` (`325 B`, `12` lines), `medium` (`27,379 B`, `871` lines, `1 × 72` fns), `deep_nested` (`93,451 B`, `167` lines, depths `200..4_000` + `160 × 240`-deep forms), `comment_heavy` (`137,588 B`, `1,260` lines), `string_heavy` (`66,690 B`, `800` lines), `escaped_sym` (`62,760 B`, `800` lines), `large_50k` (`1,386,430 B`, `43,550` lines, `50 × 72` fns).
  - Real external read-only fixture: `pit_core.aln` (`311,982 B`, `5,942` lines), passed via CLI argument (no absolute host paths committed).
- **Host load average (concurrent swarm contention):**
  - BEFORE single-shot capture: start `379.99 229.87 137.11`, end `370.08 235.00 140.56`
  - Interleaved AB/BA (`7` pairs = `14` runs for parser, `5` pairs = `10` runs for codegraph): start `63.74 93.59 123.17`, end `83.82 93.22 120.52`

Because of OS preemption under concurrent load (`1,462–5,249` involuntary context switches per parser run), wall-clock medians carry substantial scheduler noise (e.g., `small` and `comment_heavy` BEFORE/AFTER swings, and `involuntary_ctx_sw` dropping `-47.6%` during the parser AB/BA batch). Hardware counters (`instructions_retired`, `cycles_elapsed`), `CountingAlloc` counts/bytes, and peak RSS/footprint are reported alongside wall-clock `med / min / p95 / max`. **Quiet-host rerun recommended** before making strict wall-clock claims.

## Exact Parity Check (100% Bit-Exact)

Measured via iterative structural FNV-1a over every `Sexp` variant/line/flag/text, `CodeGraph` node/edge/complexity digest, and `scan_source_perf` finding digest:

- `Sexp` AST digests: **8/8 exact matches** (`small` `0x9b26eae375f1dae4`, `medium` `0x6edd201ff83a5e99`, `pit_core` `0x4b40a2c12dc59984`, `deep_nested` `0xa07f51e06d838dde`, `comment_heavy` `0xd8b0c951531d6e91`, `string_heavy` `0xaa6f47a39fb5d403`, `escaped_sym` `0x5058ed29e427a13c`, `large_50k` `0x3562be9c97258018`).
- `CodeGraph` digests (`ingest_alien_files`): **4/4 exact matches** (`small` `0xa925d69e83004306`, `medium` `0xaab3f3d299c7ba46`, `pit_core` `0x5d58da3ad111aa83` w/ `390` nodes / `1,491` edges, `large_50k` `0x60abc7375b4c94ba` w/ `3,750` nodes / `14,550` edges).
- `perf_rules::scan_source_perf` digests: **4/4 exact matches** (`pit_core` `0x8fc3e81f7b386f34` w/ `3` findings; `small`/`medium`/`large_50k` `0xa8c7f832281a39c5` w/ `0` findings).

## Heap Allocations (`CountingAlloc` in External Benchmark Harness)

Zero `unsafe` exists in `crates/sexp` or `crates/codegraph`; `CountingAlloc` lives solely in the external AB/BA harness. Note: `peak_live` includes the `~2.44 MiB` fixture corpus held resident in the benchmark process before `reset_alloc_stats()`.

### Standalone `parse_sexps`

| Fixture | Nodes / Forms | Allocs (A -> B) | Reallocs (A -> B, Δ) | Alloc Bytes (A -> B, Δ) |
|---|---:|---:|---:|---:|
| `small` | 83 / 1 | 30 -> 31 | 4 -> 4 (+0.0%) | 5,376 -> 4,848 B (-9.8%) |
| `medium` | 6,789 / 1 | 2,528 -> 2,529 | 79 -> 7 (-91.1%) | 421,312 -> 277,056 B (-34.2%) |
| `pit_core` | 43,322 / 1 | 13,895 -> 13,896 | 2,113 -> 10 (-99.5%) | 2,670,624 -> 1,753,992 B (-34.3%) |
| `deep_nested` | 41,445 / 167 | 40,459 -> 40,460 | 12 -> 13 (+8.3%) | 6,491,552 -> 1,665,776 B (-74.3%) |
| `comment_heavy` | 1,140 / 60 | 422 -> 423 | 65 -> 7 (-89.2%) | 79,616 -> 46,528 B (-41.6%) |
| `string_heavy` | 3,200 / 400 | 802 -> 803 | 7 -> 8 (+14.3%) | 148,608 -> 132,864 B (-10.6%) |
| `escaped_sym` | 8,800 / 800 | 4,802 -> 4,803 | 8 -> 9 (+12.5%) | 565,888 -> 374,144 B (-33.9%) |
| `large_50k` | 339,450 / 50 | 126,400 -> 126,450 | 3,950 -> 350 (-91.1%) | 21,065,600 -> 13,852,800 B (-34.2%) |

Tradeoff disclosure: the flat `items_buf` staging stack adds `+1` initial allocation per parsed file (`+50` across the `50`-file `large_50k` corpus) in exchange for eliminating `91.1%–99.5%` of reallocations on realistic files and cutting `alloc_bytes` by `34.2%–34.3%` on `medium`/`pit_core`/`large_50k` and `74.3%` (`3.90x`) on `deep_nested`.

### End-to-End `rulite-codegraph` (`ingest_alien_files` and `scan_source_perf`)

| Fixture / Path | Allocs (A -> B) | Reallocs (A -> B, Δ) | Alloc Bytes (A -> B, Δ) | Raw Peak Live (A -> B, Δ) |
|---|---:|---:|---:|---:|
| `small` `ingest` | 354 -> 355 | 11 -> 11 (+0.0%) | 37,318 -> 36,790 B (-1.4%) | 2,466,339 -> 2,466,338 B (-0.0%) |
| `small` `perf` | 57 -> 58 | 4 -> 4 (+0.0%) | 7,409 -> 6,881 B (-7.1%) | 2,447,331 -> 2,445,945 B (-0.1%) |
| `medium` `ingest` | 13,417 -> 13,418 | 414 -> 342 (-17.4%) | 1,059,772 -> 915,516 B (-13.6%) | 3,056,157 -> 2,907,036 B (-4.9%) |
| `medium` `perf` | 3,898 -> 3,899 | 156 -> 84 (-46.2%) | 508,625 -> 364,369 B (-28.4%) | 2,872,620 -> 2,723,499 B (-5.2%) |
| `pit_core` `ingest` | 102,615 -> 102,616 | 5,351 -> 3,248 (-39.3%) | 8,500,368 -> 7,583,736 B (-10.8%) | 7,076,146 -> 6,139,545 B (-13.2%) |
| `pit_core` `perf` | 34,999 -> 35,000 | 2,929 -> 826 (-71.8%) | 3,740,375 -> 2,823,743 B (-24.5%) | 5,214,579 -> 4,277,978 B (-18.0%) |
| `large_50k` `ingest` | 668,870 -> 668,920 | 23,250 -> 19,650 (-15.5%) | 53,723,454 -> 46,510,654 B (-13.4%) | 19,350,998 -> 19,350,997 B (-0.0%) |
| `large_50k` `perf` | 194,900 -> 194,950 | 7,800 -> 4,200 (-46.2%) | 25,434,130 -> 18,221,330 B (-28.4%) | 2,872,692 -> 2,723,571 B (-5.2%) |

`large_50k` `ingest` peak live stays at `~19.35 MB` because the assembled `CodeGraph` dominates peak memory; per-file `perf` peak live drops by `~149 KiB` (matching `medium`).

## Interleaved AB/BA Speed & Process Footprint (`/usr/bin/time -l`)

### Standalone `parse_sexps` (`7` pairs = `14` runs, `AB, BA, ...`, `ns/iter`)

| Fixture | BEFORE med / min / p95 / max | AFTER med / min / p95 / max | B/A (med) |
|---|---:|---:|---:|
| `small` | 2,886.8 / 1,810.8 / 5,577.9 / 5,577.9 | 4,220.3 / 3,105.9 / 4,804.2 / 4,804.2 | 1.462x |
| `medium` | 851,071.7 / 178,469.6 / 3,519,741.9 / 3,519,741.9 | 698,002.3 / 461,474.0 / 3,089,315.2 / 3,089,315.2 | 0.820x |
| `pit_core` | 17,670,345.8 / 4,895,268.1 / 49,519,850.0 / 49,519,850.0 | 15,930,300.0 / 4,235,354.2 / 26,585,075.0 / 26,585,075.0 | 0.902x |
| `deep_nested` | 33,830,311.7 / 23,581,641.7 / 113,949,366.7 / 113,949,366.7 | 13,701,919.2 / 6,970,120.8 / 26,635,330.8 / 26,635,330.8 | 0.405x |
| `comment_heavy` | 409,600.8 / 304,408.8 / 5,056,159.2 / 5,056,159.2 | 602,057.9 / 99,251.7 / 2,321,389.2 / 2,321,389.2 | 1.470x |
| `string_heavy` | 387,002.1 / 118,764.2 / 2,736,626.2 / 2,736,626.2 | 113,848.8 / 89,218.8 / 4,391,539.6 / 4,391,539.6 | 0.294x |
| `escaped_sym` | 3,633,137.9 / 465,215.4 / 7,866,839.2 / 7,866,839.2 | 3,695,871.2 / 822,844.2 / 5,620,475.8 / 5,620,475.8 | 1.017x |
| `large_50k` | 47,347,783.4 / 26,668,091.8 / 212,613,300.0 / 212,613,300.0 | 42,308,058.4 / 12,183,933.2 / 90,317,016.6 / 90,317,016.6 | 0.894x |

| Process Metric (`sexp` harness) | BEFORE med (min–max) | AFTER med (min–max) | Delta (med) |
|---|---:|---:|---:|
| `max_rss_bytes` | 11,714,560 (9,617,408–12,075,008) | 8,437,760 (7,372,800–8,880,128) | -27.97% |
| `peak_footprint_bytes` | 11,485,616 (11,436,464–11,518,384) | 8,241,584 (8,176,024–8,290,736) | -28.24% |
| `instructions_retired` | 3,670,604,079 (3,659,238,172–3,688,254,352) | 3,631,742,318 (3,624,498,168–3,643,085,862) | -1.06% |
| `cycles_elapsed` | 1,446,987,887 (1,405,393,884–1,556,340,381) | 886,832,540 (870,574,646–926,838,907) | -38.71% |
| `involuntary_ctx_sw` | 3,962 (3,196–5,249) | 2,075 (1,462–2,967) | -47.63% |

### End-to-End `rulite-codegraph` (`5` pairs = `10` runs, `AB, BA, ...`, `ms/iter`)

| Fixture / Metric | BEFORE med / min / p95 / max | AFTER med / min / p95 / max | B/A (med) |
|---|---:|---:|---:|
| `medium` `ingest_ms` | 3.585 / 1.703 / 7.884 / 7.884 | 2.217 / 1.019 / 6.609 / 6.609 | 0.618x |
| `medium` `perf_ms` | 3.296 / 0.511 / 7.630 / 7.630 | 1.578 / 0.543 / 4.841 / 4.841 | 0.479x |
| `pit_core` `ingest_ms` | 78.093 / 43.641 / 98.728 / 98.728 | 17.107 / 12.709 / 75.986 / 75.986 | 0.219x |
| `pit_core` `perf_ms` | 57.311 / 44.069 / 78.837 / 78.837 | 74.738 / 24.941 / 80.028 / 80.028 | 1.304x |
| `large_50k` `ingest_ms` | 338.639 / 203.704 / 452.879 / 452.879 | 330.796 / 278.334 / 346.792 / 346.792 | 0.977x |
| `large_50k` `perf_ms` | 154.319 / 112.086 / 258.287 / 258.287 | 166.871 / 121.230 / 281.102 / 281.102 | 1.081x |

| Process Metric (`codegraph` harness) | BEFORE med (min–max) | AFTER med (min–max) | Delta (med) |
|---|---:|---:|---:|
| `max_rss_bytes` | 35,897,344 (33,554,432–37,781,504) | 35,979,264 (33,259,520–36,028,416) | +0.23% |
| `peak_footprint_bytes` | 34,767,280 (33,292,720–37,601,712) | 35,602,864 (33,882,544–38,650,312) | +2.40% |
| `instructions_retired` | 3,365,070,177 (3,349,827,719–3,383,613,049) | 3,343,086,457 (3,336,609,396–3,384,321,032) | -0.65% |
| `cycles_elapsed` | 938,601,867 (920,207,004–1,013,183,028) | 933,398,708 (925,356,951–1,033,487,952) | -0.55% |
| `involuntary_ctx_sw` | 2,624 (1,639–3,480) | 2,112 (1,822–3,521) | -19.51% |

## Binary & `.text` / `.const` Size (`size -m`)

| Binary / Artifact | File size | `__TEXT` seg | `__TEXT.__text` | `__TEXT.__const` |
|---|---:|---:|---:|---:|
| `leaf_size_before` (verbatim `3e0ae84` parser, 0 ext deps) | 449,936 B | 294,912 B | 224,224 B | 12,064 B |
| `leaf_size_after` (standalone `rulite-sexp`, 0 ext deps) | **450,704 B** | **294,912 B** | **225,632 B** (+1,408 B / +0.63%) | **12,064 B** |
| `cg_size_before` (`rulite-codegraph` @ `3e0ae84`, no `ts-ast`) | 844,416 B | 622,592 B | 519,672 B | 18,976 B |
| `cg_size_after` (`rulite-codegraph` -> `rulite-sexp`, no `ts-ast`) | 862,384 B | 638,976 B | 521,336 B (+1,664 B / +0.32%) | 18,976 B |
| `sexp_before` (benchmark harness) | 505,808 B | 344,064 B | 265,120 B | 16,216 B |
| `sexp_after` (benchmark harness) | 506,944 B | 344,064 B | 266,720 B | 16,216 B |
| `cg_before` (benchmark harness) | 933,920 B | 704,512 B | 595,040 B | 23,144 B |
| `cg_after` (benchmark harness) | 951,584 B | 720,896 B | 596,576 B | 23,144 B |

Consumers needing only S-expression parsing now avoid pulling in `rulite-codegraph`, `rulite-columns`, `rulite-index`, `rulite-store`, `rulite-rul`, `zstd`, `lz4_flex`, `memmap2`, and `zerocopy`, cutting minimal binary file size by **411,680 B (-47.7%)** and `__TEXT.__text` by **295,704 B (-56.7%)** relative to `cg_size_after`. `cg_size_after`'s `+17,968 B` file size delta reflects Mach-O `16 KiB` `__TEXT` segment page rounding (`+1,664 B` actual `__text` delta).

Leaf crate artifacts:
- `librulite_sexp-*.rlib` (`release`): `80–82 KiB` (`rmeta`: `34–37 KiB`)
- `librulite_sexp-*.rmeta` (`wasm32-unknown-unknown` `debug`): `22 KiB`

## Pre-Extraction Single-Shot Reference (`3e0ae84`, load `379.99 -> 370.08`)

Recorded before any worktree edits (`sexp_before speed`: `real_s = 8.38`, `max_rss = 10,649,600 B`, `peak_footprint = 11,502,000 B`, `instructions_retired = 3,668,923,818`; `cg_before speed`: `real_s = 3.05`, `max_rss = 35,520,512 B`, `peak_footprint = 34,783,688 B`, `instructions_retired = 3,353,304,633`).

## Verification

- `cargo fmt -p rulite-sexp -p rulite-codegraph -- --check`: **PASS**
- `cargo clippy -p rulite-sexp --all-targets -- -D warnings`: **PASS** (`0` warnings)
- `cargo clippy -p rulite-codegraph --lib -- -D warnings`: **PASS** (`0` warnings)
- `cargo clippy -p rulite-codegraph --all-targets -- -D warnings`: exits `101` solely due to 2 pre-existing lints in untouched integration tests outside `#489` ownership:
  - `crates/codegraph/tests/core_and_query.rs:210` (`clippy::unnecessary-cast` on `s.row as u32`)
  - `crates/codegraph/tests/ingestors_and_complexity.rs:927` (`clippy::cloned-ref-to-slice-refs` on `&[ext.clone()]`)
- `cargo test -p rulite-sexp -p rulite-codegraph --release`: **ALL PASS**
  - `rulite-sexp`: **4 passed, 0 failed, 0 ignored**
  - `rulite-codegraph`: **302 passed, 0 failed, 1 ignored** (`lib` 138, `alien_perf_rules` 5+1ign, `architecture_and_context` 24, `atlas_and_rul` 12, `core_and_query` 24, `decode` 1, `dep_impact` 1, `ingestors_and_complexity` 26, `issue314_conformance` 9, `precision_hardening` 7, `redteam_bare_calls` 10, `redteam_super_calls` 10, `spec_conformance` 35)
- `cargo check --target wasm32-unknown-unknown -p rulite-sexp`: **PASS**
- `python3 ./xtask check-dag`: **PASS** (`checked 17 crates and 68 dependencies, rejected three invalid edges`)
- `python3 scripts/check --guards-only`: **PASS** (`boundaries, hygiene, claim-links, vitals-lock`)
