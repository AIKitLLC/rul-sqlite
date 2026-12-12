# Rul program manifest — codegraph + ARCADE (issue #104)

Owner directive (Tony, 2026-12-10): all logic authored in the
Rul language and run by the rul engine; Rust is a thin host
only. The Rust implementation in `../src/` (PR #95) is the
exact-equality **oracle** for these programs, not the
destination.

Every program below is hand-written `.rls` source in this
directory. The host (`../src/rul_host.rs` or `../src/bm25.rs`) assembles each one
through `rulite_rul::assemble_rul` (assemble → CAP_NONE gate →
`verify_program`) and executes it on the Tier-2 fused columnar
engine (`execute_tier2_fused`). The aggregate programs yield one scalar per group. BM25 yields an f64 column of updated scores.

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
| `dot_row.rl` | dot(row, query) over D dims | 2 rows, len D | O(D) | O(D) |
| `sumsq_row.rl` | Σ row_d² over D dims | 1 row, len D | O(D) | O(D) |
| `dist_l2_row.rl` | Σ (row_d − query_d)² over D dims | 2 rows, len D | O(D) | O(D) |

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
| NearestK, cosine | `dot_row` + `sumsq_row` per candidate row (+ `sumsq_row` once for the query); host combines into 1 − dot/(|a||b|) and sorts | 2·V + 1 | O(V·D) | O(V + D) |

> Nearest precision caveat: top-k rows are exact vs the
> oracle, but distances are not guaranteed bit-identical —
> the Tier-2 `ReduceSum` association differs from the
> oracle's sequential loop (squared-norm sums diverged on
> ~1/3 of dogfood rows, final cosine distances on ~2%,
> observed deltas ≤ 1 ulp). This is upstream gap G3 in the
> ADR. Integer counts (fan / coupling) are exact in f64 and
> carry no such caveat.
| NearestK, L2² | `dist_l2_row` per candidate row; host sorts / top-k | V | O(V·D) | O(V + D) |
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

## Bottleneck headline (full analysis in the ADR)

The per-group scalar shape makes fan-in/out **O(V·E)**: on the
dogfood graph (V = 864, E = 2,845) that is ≈ 2.46M row-visits
for one direction's totals, ≈ 24.6M for the full fan block
(totals + per-kind, both directions). It breaks at product
scale (V = 100k, E = 1M → 10¹¹ row-visits). The fix — a
single-pass group-by / count-per-group in the kernel — is not
expressible in Rul today and is recorded as an upstream gap
(RFC-first, per the Discussion #68 steer), NOT worked around
in Rust.

## Update 2026-12-10 (#108 P2c): grouped counting path

The count programs above remain the fallback and the semantic
reference. The default report path (`build_report_rul_fast`)
first tries ONE grouped pass per count family via rul's CAS
builtin `std::group_by_bucket_sum_i64` (dense keys, ≤ 65,536
groups, precondition checked per family): fan-in/out O(E) per
family, coupling O(E), module counts O(V) — 8 passes and
7·E + V row-visits total, report bytes identical. Design,
measurements and the remaining program-level blocker:
`docs/rfc_group_by_prototype.md`.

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
