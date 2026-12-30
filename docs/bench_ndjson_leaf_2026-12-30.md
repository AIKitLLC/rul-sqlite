# Leaf Crate Benchmark — `rulite-ndjson` (`#499`)

Date: `2026-12-30`  
Base commit: `094415b`  
Branch: `feat/w3-leaf-ndjson`  
Reference: `https://github.com/AIKitLLC/lumilink-be/issues/8033`  
Algorithm reference: `alienlang/alien@914ab3b2` (zero-GC checked NDJSON + RFC 7464 `\x1e` framing) & Polars/DuckDB/ClickHouse/ChromaDB streaming ingest ergonomics

## Scope & Hygiene

Created pure-Rust, zero-external-dependency, `#![forbid(unsafe_code)]`, `wasm32-unknown-unknown`-safe leaf crate `crates/ndjson` (`rulite-ndjson`):

- `crates/ndjson/Cargo.toml`: `0` external dependencies; `version/edition/license/repository/homepage/rust-version.workspace = true`.
- `crates/ndjson/LICENSE-MIT` (SHA-256 `fcd5b6264c26700642b5354fd308ac664aee60c76cc352aba036d6ab69c82ed9`) and `crates/ndjson/LICENSE-APACHE` (SHA-256 `d600d4eb2f2ddb775d493f7ad45f293a1939d6ebeb7ae74a4843b61a5aeff980`): byte-identical copies of root licenses.
- `crates/ndjson/src/lib.rs`: `#![forbid(unsafe_code)]`, `Limits` (`DEFAULT_MAX_DEPTH = 64`, `DEFAULT_MAX_RECORD_BYTES = 16 MiB`, `DEFAULT_MAX_TOKENS = 1_000_000`), `ErrorKind`, `NdjsonError`, `RFC7464_RS = 0x1E`, `MAX_SAFE_F64_INT = 2^53`, crate-root re-exports.
- `crates/ndjson/src/parser.rs`:
  - Strict iterative RFC 8259 validator using a zero-allocation `u64` register stack (`DepthStack`) for depths `<= 64` (spilling to `Vec<u8>` only when a caller sets `max_depth > 64`), zero recursion.
  - Fail-closed on invalid UTF-8, unescaped control bytes (`0x00..=0x1F`), invalid backslash escapes, truncated `\uXXXX`, lone/broken UTF-16 surrogates, leading zeros, trailing commas, malformed exponents/fractions, BOM/NBSP/VT/FF, truncation, trailing garbage, nesting DoS, record-byte DoS, and token-count DoS.
  - Single-pass zero-copy [`for_each_flat_field`] delivering `FieldValue<'a>` (`Null`, `Bool(bool)`, `IntRaw(&'a str)` preserving integers `> 2^53` and `> i64::MAX` losslessly per `#361`, `NumRaw(&'a str)`, `StrRaw(&'a str)`, `Nested(&'a str)`), plus `safe_i64` (exact decimal `i64::MIN..=i64::MAX`, `-0 -> Ok(0)`, never touches `f64`), `unescape_str` (`Cow::Borrowed` fast path when no `\`), and reusable `unescape_into` (rolls back on error).
- `crates/ndjson/src/reader.rs`: `NdjsonReader` (LF/CRLF, skips strictly empty lines, rejects whitespace-only lines), `Rfc7464Reader` (requires leading `\x1e`, mandatory terminating `\n`, rejects unstripped trailing `\n`, empty frames, embedded `\x1e`, truncation), `Iterator` impls halting fail-closed on first error, `visit_next_object` single-pass API, and `validate_ndjson*` / `validate_rfc7464*`.
- `crates/ndjson/src/writer.rs`: `write_json_escaped_str` (escapes `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t`, and all `0x00..=0x1F` incl. `\x1e` -> `\u001e`), atomic `write_record_ndjson`, and atomic `write_record_rfc7464` (rejects raw `\x1e`, raw `\n`/`\r` incl. unstripped trailing `\n`, other raw controls except `\t`, and invalid RFC 8259 without mutating `out`).
- `crates/ndjson/tests/fuzz_and_redteam.rs`: `#![forbid(unsafe_code)]`, 5 test functions covering **110,000** randomized records (55,000 valid NDJSON+RFC 7464 round-trips + 55,000 corrupt fail-closed payloads), `>2^53` ETH wei / `u256::MAX` lossless preservation, lone/broken UTF-16 surrogates, invalid UTF-8, RFC 7464 framing & writer atomicity, depth `64/65/1000` DoS, `max_record_bytes`/`max_tokens` boundaries, CRLF/LF/empty-line handling, and halt-after-error iterators.
- `crates/ndjson/examples/ndjson_bench.rs`: BEFORE (naive line-split / RS-split + allocating `HashMap<String, String>` JSON DOM mirror) vs AFTER (zero-copy `rulite-ndjson` cursor with reusable escape scratch). `CountingAlloc` is confined strictly to this example (`0` `unsafe` in `src/` and `tests/`).
- `xtask`: added `ndjson` to `LAYERS[0]`.
- `Cargo.lock`: `+4 / -0` lines adding solely `rulite-ndjson 0.6.0` (0 dependencies).
- Untouched outside ownership: root `Cargo.toml`, `scripts/publish_crates.py`, `docs/vitals_lock.json`, and all other crates.

## Host & Contention Disclosure

- Machine: Apple M1 Max (`10` cores, `32 GiB` RAM, `aarch64-apple-darwin`)
- Compiler: `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1 (3acc79c0c 2026-11-05)`
- Profile: `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`), `RUSTFLAGS="-C target-cpu=native"`
- **Host load average (concurrent swarm contention):** start `{ 68.45 81.26 99.44 }`, end `{ 62.22 76.12 95.84 }`

Under concurrent host load `62–99`, wall-clock `p95`/`max` tails show preemption spikes; deterministic hardware counters (`instructions retired`, `cycles elapsed`) and allocation counts/bytes remain tight across all 10 subprocesses. Quiet-host rerun is recommended before locking strict wall-clock CI gates.

## Interleaved AB/BA Comparison (`5` pairs = `10` fresh subprocesses)

Schedule: `N, R, R, N, N, R, R, N, N, R` (`reps = 5` per subprocess; `N` = naive allocating `HashMap<String, String>` DOM mirror, `R` = zero-copy `rulite-ndjson` cursor).  
Every workload achieved **bit-identical checksums** across all 10 runs (`flat_100k`: `5638890`, `string_heavy`: `4576042`, `numeric_gt2p53`: `11278890`, `rfc7464_100k`: `5638890`, `hostile_invalid`: `1195872`).  
Note on `numeric_gt2p53`: `naive` parses numbers via `f64` (losing precision on `wei`, `nonce`, `fee`, and `big`), whereas `rulite-ndjson` preserves every integer token verbatim as `IntRaw(&'a str)` and runs exact `safe_i64` (returning `IntegerOverflow` cleanly on 34-digit `big`).

| Workload | Records / Bytes | BEFORE `naive` med / min / p95 / max (ms) | AFTER `rulite` med / min / p95 / max (ms) | `MiB/s` (N → R) | Speedup (med / min) | Allocs / B (N → R) |
|---|---:|---:|---:|---:|---:|---:|
| `flat_100k` | 100,000 / 7,838,890 | 202.902 / 83.495 / 402.604 / 402.604 | 27.567 / 16.107 / 158.575 / 158.575 | 36.8 → **271.2** | **7.36x** / 5.18x | `1,400,000` / `69,038,890 B` → **`0` / `0 B`** |
| `string_heavy` | 25,000 / 5,151,042 | 99.370 / 40.986 / 512.891 / 512.891 | 42.237 / 11.080 / 207.485 / 207.485 | 49.4 → **116.3** | **2.35x** / 3.70x | `475,000` / `26,613,890 B` → **`0` / `0 B`** |
| `numeric_gt2p53` | 100,000 / 12,978,890 | 202.453 / 147.396 / 576.462 / 576.462 | 135.481 / 64.418 / 248.422 / 248.422 | 61.1 → **91.4** | **1.49x** / 2.29x | `1,200,000` / `73,578,890 B` → **`0` / `0 B`** |
| `rfc7464_100k` | 100,000 / 7,938,890 | 187.333 / 104.456 / 554.060 / 554.060 | 50.114 / 22.524 / 163.082 / 163.082 | 40.4 → **151.1** | **3.74x** / 4.64x | `1,400,000` / `69,038,890 B` → **`0` / `0 B`** |
| `hostile_invalid` | 49,999 / 1,790,880 | 48.730 / 11.732 / 209.388 / 209.388 | 12.975 / 3.790 / 143.865 / 143.865 | 35.0 → **131.6** | **3.76x** / 3.10x | `349,993` / `12,288,644 B` → **`0` / `0 B`** |

Aggregate heap allocation per full 5-workload pass: **`4,824,993` allocations / `250,559,204 B` (`238.95 MiB`) → `0` allocations / `0 B`**.

## Hardware Counters, Peak RSS & Memory Footprint (`/usr/bin/time -l`)

Median across 5 subprocesses per mode (`swaps = 0` on all 10 runs):

| Metric | BEFORE `naive` med (min–max) | AFTER `rulite` med (min–max) | Delta (med) |
|---|---:|---:|---:|
| `max_rss_bytes` | 32,505,856 B (30,572,544–33,013,760) | 32,178,176 B (32,178,176–32,702,464) | **`-1.01%`** |
| `peak_footprint_bytes` | 32,211,352 B (30,392,752–32,276,912) | 31,900,080 B (31,900,080–31,900,080) | **`-0.97%`** |
| `instructions_retired` | 20,518,031,513 (20,486,964,961–20,570,874,687) | 7,345,070,783 (7,339,642,742–7,356,863,794) | **`-64.20%`** |
| `cycles_elapsed` | 4,033,131,078 (3,996,983,308–4,125,536,476) | 1,459,235,363 (1,443,294,888–1,486,804,713) | **`-63.82%`** |
| `involuntary_ctx_sw` | 6,655 (4,893–10,669) | 2,366 (1,937–3,321) | **`-64.45%`** |

## Binary & `.text` / `.const` Size (`size -m`)

Minimal standalone callers compiled with `rustc 1.100.1 --edition=2021 -C opt-level=3 -C lto=thin -C codegen-units=1 -C target-cpu=native` (`ndjson_size_bin` links solely `librulite_ndjson-*.rlib`, `0` external deps):

| Artifact | File size | `__TEXT` segment | `__TEXT.__text` | `__TEXT.__const` |
|---|---:|---:|---:|---:|
| `librulite_ndjson-*.rlib` (`release`) | 232,536 B | — | — | — |
| `librulite_ndjson-*.rmeta` (`wasm32` `debug`) | 74,280 B | — | — | — |
| `empty_size_bin` (minimal `lines()` baseline) | 463,632 B | 278,528 B | 215,016 B | 11,608 B |
| `ndjson_size_bin` (links only `rulite-ndjson`) | 464,368 B (**+736 B**) | 278,528 B (**+0 B**) | 219,368 B (**+4,352 B / +2.02%**) | 11,624 B (**+16 B**) |
| `ndjson_bench` (example w/ `CountingAlloc` + both modes) | 523,168 B | 360,448 B | 270,856 B | 27,168 B |

## Verification

- `cargo fmt -p rulite-ndjson -- --check`: **PASS**
- `cargo clippy -p rulite-ndjson --all-targets -- -D warnings`: **PASS** (0 warnings)
- `cargo test -p rulite-ndjson --release -- --nocapture`: **5 passed, 0 failed, 0 ignored** (0.13s; incl. 55,000 valid + 55,000 corrupt = **110,000** randomized fuzz records)
- `cargo check --target wasm32-unknown-unknown -p rulite-ndjson`: **PASS** (emits benign `'apple-m1' is not a recognized processor for this target (ignoring processor)` notice from `RUSTFLAGS="-C target-cpu=native"`)
- `python3 ./xtask check-dag`: **PASS** (`checked 19 crates and 69 dependencies, rejected three invalid edges`)
- `python3 scripts/check --guards-only`: **PASS** (`boundaries, hygiene, claim-links, vitals-lock`)

## Re-run Commands

```bash
export RUSTFLAGS="-C target-cpu=native"

cargo fmt -p rulite-ndjson -- --check
cargo clippy -p rulite-ndjson --all-targets -- -D warnings
cargo test -p rulite-ndjson --release -- --nocapture
cargo build -p rulite-ndjson --example ndjson_bench --release
cargo check --target wasm32-unknown-unknown -p rulite-ndjson
python3 ./xtask check-dag
python3 scripts/check --guards-only
# Interleaved AB/BA: N,R,R,N,N,R,R,N,N,R via /usr/bin/time -l target/release/examples/ndjson_bench --mode {naive,rulite} --reps 5
```
