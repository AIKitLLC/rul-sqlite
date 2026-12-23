# Rul program manifest — codegraph + ARCADE (issue #104)

> **File extension convention: `.rl` vs `.rul`**
> - **`.rl` (Rul text-assembly IR)** — the **28 files in this repo** (`crates/codegraph/rul/*.rl`, `crates/rul-adapter/rul/*.rl`, and `crates/rul-adapter/tests/corpus/*.rl`). They use the columnar DAG assembly syntax (`cap 0x0`, `arena ...`, `node $x = ...`, `output $out`) compiled by `rul::transpiler::assemble_rul` and run on Rul's Tier-2 fused columnar engine.
> - **`.rul` (Rul high-level stdlib / module source)** — the **17 modules shipped inside `rul`** (`stdlib/*.rul`: `group_by.rul`, `hashmap.rul`, `sha256.rul`, `base64.rul`, `hex.rul`, `json_tape.rul`, `sqlite.rul`, `sqlite_stmt.rul`, `vec.rul`, `string.rul`, `str_buf.rul`, `slab.rul`, `io.rul`, `http.rul`, `http_client.rul`, `tls.rul`, `ws_frame.rul`), which use exported regions, functions, and bounded loops linked via `rul::linker` (run on Tier 0 or AOT). `rul-sqlite` currently has **0 `.rul` files**; where appropriate it uses verified `rul::cas` twins (e.g. `exec_count_distinct_sorted_f64` and `exec_group_by_segmented_f64` for sorted columns — twin of `stdlib/group_by.rul`).

## Zoom-out: where Rul runs across `rul-sqlite`

| Layer / Crate | Format / Mechanism | Status |
|---|---|---|
| `crates/codegraph` | 15 `.rl` text-assembly files (`VerifiedHandle::assemble`) + `rul::cas::group_by_bucket_sum_i64` | Active (SCC/self-loops/lexer/parser remain Rust) |
| `crates/rul-adapter` | 1 prod `.rl` (`count_sum_gt.rl`), 12 corpus `.rl`, `build_program` DAG builder, `VerifiedHandle`, `ArenaZoneMap` (+ Bloom), `rul::cas` sorted fast-paths | Active (single native crate depending on `rul`) |
| `crates/engine` | Delegates through `rulite-rul`: `VerifiedHandle`, `CcolTileProvider`, sorted `count_distinct` / single-col `group_by_multi` CAS fast-paths | Active (fail-closed fallback to `rulite-kernels`) |
| `crates/vec` | `build_filter_mask_program` → `program_to_rul` → `VerifiedHandle::assemble` | Active |
| `wasm` | `rul::transpiler::SymbolicGraphBuilder` + `assemble_rul` | Active |
| `crates/store` | Pure Rust (`.ccol` lazy `CcolTileIndex`; `bundle::sha256_bytes` stays native Rust) | See `docs/bench_sha256_rul_ab_2026-12-22.md` |
| `crates/kernels`, `columns`, `frames`, `index`, `sql`, `interchange` | Pure Rust glue / storage / SQL parsing / approximate & trading kernels | Active (no `rul` dep per `./xtask check-dag`) |

Owner directive (Tony, 2026-12-10): all logic authored in Rul
programs and run by the rul engine; Rust is a thin host
only. The Rust implementation in `../src/` (PR #95) is the
exact-equality **oracle** for these programs, not the
destination.

Every program below is hand-written `.rl` (Rul text-assembly) source in this
directory. The host (`../src/rul_host.rs` or `../src/bm25.rs`) assembles and
verifies each one once via `rulite_rul::VerifiedHandle::assemble` (assemble →
CAP_NONE gate → `VerifiedProgram::verify`) and executes it on the Tier-2 fused
columnar engine with `telemetry.verify_ns == 0`. The aggregate programs yield one scalar per group. BM25 yields an f64 column of updated scores.

**Placeholders.** Count programs contain `__N__` (arena
length = row count) and `__A__` / `__B__` / `__C__` (the group
constants compared against). The host substitutes these DATA
constants only — the same role thresholds play when
`rulite-rul`'s builder bakes them into generated programs. No
logic lives in the substitution. The row programs have no
placeholders: their arena length is `EMBED_DIM` (128), written
literally and asserted by the host.

Notation: V = node count, E = edge count, M = module count,
K = edge-kind count (4), D = embedding dim (128), F = BFS
frontier size, H = BFS hops.

## Programs

| Program | Computes (one run) | Inputs (arenas) | Time | Space |
|---|---|---|---:|---:|
| `bm25.rl` | BM25 score update per posting | 6 columns, len N | O(N) | O(N) |
| `count_eq1.rl` | count of rows where col == A | 1 column, len N | O(N) | O(N) |
| `expand.rl` | select endpoint + 1 by edge kind, zero for padding and rejected lanes | 2 columns, len 256 | O(256) | O(256) |
| `count_eq2.rl` | count of rows where col0 == A ∧ col1 == B | 2 columns, len N | O(N) | O(N) |
| `count_eq3.rl` | count of rows where col0 == A ∧ col1 == B ∧ col2 == C | 3 columns, len N | O(N) | O(N) |
| `dot8.rl` | ordered dot product or norm accumulator over 8 dimensions | accumulator and 16 columns | O(N) | O(N) |
| `l2_8.rl` | ordered squared distance over 8 dimensions | accumulator and 16 columns | O(N) | O(N) |

The scalar row programs remain as historical references. For the batch
programs N is a power of two from 8 to 512. A lane holds one candidate.
The first cosine block reserves one lane for the query norm. Unused
tail lanes are independent and excluded from selection. Ordering the
adds by dimension preserves the direct API's accumulation order.

## Program → metric mapping

| ARCADE / query metric | Program(s) | Host runs | Total time | Total space |
|---|---|---:|---:|---:|
| fan-in total per node | `count_eq1` over edge-dst column | V | O(V·E) | O(E) |
| fan-out total per node | `count_eq1` over edge-src column | V | O(V·E) | O(E) |
| fan-in/out per kind per node | `count_eq2` over (dst or src, kind) | 2·V·K | O(V·K·E) | O(E) |
| edges per kind (summary) | `count_eq1` over edge-kind column | K | O(K·E) | O(E) |
| module node counts | `count_eq1` over node-module column | M | O(M·V) | O(V) |
| coupling total per ordered module pair | `count_eq2` over (src-module, dst-module) | M·(M−1) | O(M²·E) | O(E) |
| coupling per kind per pair | `count_eq3` over (src-module, dst-module, kind) | ≤ M·(M−1)·K (only pairs with total > 0) | O(M²·K·E) | O(E) |
| afferent / efferent per module | host sums of the Rul coupling counts above | 0 | O(M²) | O(M²) |
| instability per module | host scalar division of Rul counts (same caller-side assembly as the frame engine's AVG) | 0 | O(M) | O(M) |
| NearestK, cosine | `dot8` for dots and squared norms, host scalar division and top-k | 32 per block | O(V·D + selection) | O(k + 512·D) |
| NearestK, L2² | `l2_8` plus host top-k | 16 per block | O(V·D + selection) | O(k + 512·D) |
| BFS expand, per hop | `expand.rl` over incident rows of frontier vertices (A rows) | ceil(A/256) | O(F + A) | O(V) |
| SCC / self-loops | **no program — GAP** (Rust oracle; see ADR) | — | O(V + E) (oracle) | O(V + E) |
| lexical embedding (FNV-1a + splitmix) | **no program — GAP** (host ingest glue; see ADR) | — | O(total tokens · token bytes) (host) | O(D) |

## Host steps (the ONLY Rust logic, per the directive)

1. Ingest / IO: parse sources, build the graph tables
   (explicitly host glue in issue #104). O(input bytes).
2. Column extraction: edge src/dst/kind and per-edge module
   ids as f64 columns; per-node module ids. O(E + V). The
   module-of-path rule itself is shared with the oracle
   (`arcade::module_of_path`) — string handling, host glue.
3. Program assembly + verification per distinct instantiated
   program; row programs are assembled once and reused.
4. Collecting scalars, sorting / top-k (NearestK), driving
   the BFS iteration (each step is Rul programs), and the
   scalar assembly of instability / cosine distance from Rul
   outputs.
5. JSON presentation: the report struct is filled with
   Rul-computed values and serialised by the oracle's
   deterministic writer; the additive `stats` / `complexity` /
   `provenance` blocks are appended by the host.

## Grouped counting

The table above describes the scalar reference path for counts.
The default path partitions dense IDs into segments of at most 65,536
buckets, then counts each nonempty segment with Rul's CAS intrinsic.
Counts are concatenated in key order, preserving empty ranges. Each
input contributes once per family, for 7·E + V intrinsic row visits
on graphs with edges. The call count depends on populated segments.
Module pairs are interned before counting and sorted by source and
destination for output. With P observed pairs this needs O(E + P·K)
scratch space and O(E + P log P) expected time for coupling. SCCs
and self-loops still come from the direct report.

## BM25 file search

Use `rulite_codegraph::bm25::Bm25Index::new()`, then `push(path, source)` for each document and `search(query, k)` to obtain up to k matching row IDs and scores. Insert paths in sorted order for deterministic path ties. IDs follow insertion order. Empty and unknown terms produce no hits. This optional index lives in memory. It does not change the existing graph store, SQL surface or retrieval defaults.

~~~sh
cargo test --locked -p rulite-codegraph --lib bm25
cargo run --locked --release -p rulite-codegraph --example bm25 -- crates 'parser error' 'manifest snapshot'
~~~

The example reads UTF-8 Rust files, skips symlinks and hidden or target directories, then prints the build time, 20 warm timings in milliseconds after three warmups and the top ten paths. Query timing includes gathering, engine verification and execution, scattering and top-k selection. It excludes printing and path conversion.

The tokenizer lowercases paths and source, then keeps ASCII alphanumeric runs of length at least two, matching the benchmark in scripts/codegraph/ranking.py. The host maintains one posting per term and document with its frequency. It sorts and deduplicates query terms. For each term the host fills six columns and discards unused lanes in the final block. The program is assembled once per index with __N__ set to 1024. Rul computes average length, ln((docs + 1)/(df + 0.5)), length normalization, term saturation and addition to the previous score. Constants k1 = 1.2 and b = 0.75 live in the program. No host scoring fallback.

Scoring visits one padded block per 1024 postings per matched term. The host also scans an O(document count) score buffer and partially selects the best k rows before sorting them. For sparse terms the fixed block and full score buffer can dominate. Tests compare against independent scalar arithmetic, including rare terms and a partial last block.

### Optional frozen index for repeated searches

Call `let frozen = index.freeze()?;` after inserting all files, then use
`frozen.search(query, k)`. This consumes the mutable index. Rebuild after
corpus changes because document frequencies and average length can change
for every term. For a single query or a changing corpus, keep the mutable path.

~~~sh
cargo run --locked --release -p rulite-codegraph --example bm25 -- --freeze crates 'parser error' 'manifest snapshot'
~~~

The example reports preparation time on stderr separately from ingestion.
Freezing runs `bm25.rl` with zero prior scores and a per-lane document
frequency. It packs short lists together. All impacts stay in f64. Terms with at most
two postings per group on average store u32 row IDs and compute group
maxima during search. Denser lists store a byte per row within its group
of 128 documents, a u32 offset and a byte for the maximum's local position
per group, plus a final u32 offset. Lists exceeding u32 offsets use row IDs.
No query results are cached.

The example prints `posting_bytes()` for retained posting arrays only.
Measure peak RSS separately to include ingestion, temporary buffers,
the vocabulary and runtime. The BM25 unit tests gate exact results,
payload size and verified sum calls on fixed fixtures. The dense four-term
fixture allows ten bytes per posting and requires two calls, one for bounds
and one for the winning batch. These limits apply to that fixture only.
Timing comparisons belong in paired release runs on the same machine.

For multiple matching terms, `bm25_add4.rl` adds three columns to the
accumulator per verified invocation. Remaining columns use `bm25_add.rl`.
Both group maxima and document scores use the same left-to-right lexical
order, 1024 lanes per call. For T matched terms, each block takes
floor((T-1)/3) four-input calls plus (T-1) mod 3 two-input calls.
A max-heap prioritizes groups by bound, then smaller group ID. Heap
construction is linear in the number of candidate groups, with logarithmic
cost for each group popped.
The host visits up to eight groups at once, in descending upper-bound order.
All impacts are positive, so summing maxima bounds every document's score.
Once the highest remaining bound drops strictly below the current kth score
the scan stops. Equal bounds stay eligible for the row-ID tie break.
One-batch corpora skip bound computation. Single-term lookups can reuse
the materialized Rul scores directly. With loose bounds or large k the
algorithm may visit every group and gain little from pruning.
