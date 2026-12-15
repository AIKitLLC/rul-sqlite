# Compatibility roadmap — full SQLite compatibility, frame-first

Upstream (rul-lang) field reports: the original downstream plan is
[Discussion #68](https://github.com/rul-lang/rul/discussions/68); the
post-roadmap addendum (2026-12-09) — new language-level gaps A–G found
while shipping L1–L4 + F1–F9 (general `Select`, `CmpGe`/`CmpLe` +
column `MaskNot`, set-membership node, pair-emitting hash join,
codec-aware arena decode hook, mergeable-state approx reductions,
distance/dot-product reduction) plus refinements to the verify-once
and zone-map items — is
[comment #20279520](https://github.com/rul-lang/rul/discussions/68#discussioncomment-20279520).

Decision (Tony, 2026-12-09): **full compatibility is still required, but
the frame path for agents is always the preferred path.**

## The one architectural rule

There is exactly **one execution path**: typed query frames → rul
programs / glue kernels → results.

- The **frame API is canonical**. Agents and code call frames directly.
  It is the fastest path (no text, no parsing, no ambiguity) and the
  path all benchmarks in this repo measure.
- **SQL is a frontend, never an engine.** A SQL parser, when it lands,
  compiles SQL text *down to the same frames* and executes through the
  identical path. There will never be a second, SQL-only execution path
  to maintain or optimise.
- **No compatibility feature may slow the frame path.** Perf gate: any
  change that regresses the frame-path benchmarks (Q1–Q5, Q4-diag) by
  >3% in the harness does not merge. Compatibility lives in layers
  *around* the core, not inside its hot loops.
- **Benchmark gate (standing rule, Tony 2026-12-09):** after every
  L-series or F-series feature, the benchmark documentation and the
  competitor comparison are re-run and updated — comparison doc
  committed, Pages site tables refreshed, delta commented on the
  feature's issue — before the issue may be closed. The full
  procedure is `docs/benchmark_protocol.md`; the tooling is
  `scripts/bench_compare/`.

## Layers, in implementation order (value ÷ cost)

### L1 — TEXT via dictionary encoding
- String columns stored as dictionary (unique strings once) + a u32/u16
  code column (SoA, fixed width — SIMD layout preserved).
- Supports: equality / IN filters, GROUP BY, ORDER BY on codes,
  point/range lookups on the code column via the existing index layer.
- Explicitly out of scope for L1: LIKE/substring/regex, collation,
  case-insensitive compare (those break fixed-width layout; revisit
  only with a measured use case).
- Gate: sqllogictest/TCL statements using only equality on TEXT columns
  become runnable; coverage counted, not asserted.
- **Phase 2 status (2026-12-09): SHIPPED** — `Dictionary` + `TextColumn`
  (f64 code column, SoA) in rulite-columns; code index (sorted
  (code, row) runs) in rulite-index; frame shapes TextEqAgg (rul
  masked-reduce over the code column, plan-cached), TextInAgg /
  TextGroupBy (glue kernels), TextPoint (dictionary + code index) in
  rulite-frames, composed by `TextEngine` in rulite-engine. Exact vs
  SQLite on 1M rows (harness gates Q11–Q14: equality agg incl.
  unicode/empty-string/missing-value, IN incl. missing + empty list,
  GROUP BY city/status with string keys, point lookup + code range),
  plus edge-case integration tests vs rusqlite in the bench crate.
  LIKE/substring/collation/case-insensitive return a typed
  UNSUPPORTED error. The sqllogictest/TCL gate above stays a
  counted-coverage item for L3 (no SQL frontend exists yet to run
  the statements through).

### L2 — JOIN via hash join (glue)
- Inner equi-join first: build hash table on the smaller side's key
  column, probe with the larger side, emit joined row indices
  (gather), then run the usual frame aggregates over gathered columns.
- rul's own `cas.rs` hash-join helper is the reference; the join itself
  lives in glue (rul's DAG has no join node).
- Out of scope initially: outer/cross joins, multi-way joins,
  join on non-equality predicates.
- **Phase 3 status (2026-12-09): SHIPPED** — `hash_join_pairs`
  (build hash table on the smaller side's key column, probe with
  the larger, emit joined row-index pairs) plus `gather_f64` /
  `agg_over_indices` in rulite-kernels, composed by `JoinEngine`
  in rulite-engine over a deterministic two-join dataset
  (`JoinDataset` in rulite-columns: events ⋈ dim on category, and
  events ⋈ facts on bucket with duplicate keys on both sides).
  Exact vs SQLite on 1M rows (harness gates Q15–Q17: join
  COUNT/SUM/MIN/MAX/AVG over columns from either side, fan-out
  cross-product count 16,762,000 for the bucket join, GROUP BY a
  column from either side over joined rows), plus edge-case
  integration tests vs rusqlite in the bench crate (pair-multiset
  equality incl. cross product, one-side-only keys, empty sides).
  Outer/cross/multi-way/non-equality joins remain out of scope,
  as designed above.

### L3 — SQL parser subset (frontend)
- Use an existing parser (`sqlparser-rs`), do **not** write one.
- Supported grammar = exactly what L1+L2 + the existing frame shapes
  can execute: `SELECT` with COUNT/SUM/MIN/MAX, WHERE with
  comparisons/AND/IN/BETWEEN on one table (then joins after L2),
  GROUP BY, ORDER BY, LIMIT; `CREATE TABLE`, `INSERT` for loading.
- Anything outside the subset returns a clear `UNSUPPORTED` error —
  never a silent wrong result.
- DDL/DML beyond loading, subqueries, expressions/functions library:
  later, driven by test-suite coverage numbers.
- **Phase 5 status (2026-12-09): SHIPPED** — new crate `rulite-sql`
  (sqlparser-rs 0.59, SQLite dialect) compiles the subset DOWN to
  the existing machinery only: frame `Pred` types + Phase-1
  `filter_agg_multi` kernel for numeric AND predicates, L1
  dictionary codes + `filter_agg_in` for TEXT IN, `count_distinct`
  for COUNT DISTINCT, L2 `hash_join_pairs` + `gather_f64` /
  `agg_over_indices` for joins and grouped aggregates. Subset as
  built: SELECT with COUNT/SUM/MIN/MAX/AVG + COUNT DISTINCT, WHERE
  comparisons (=, !=, <, <=, >, >=) / AND / IN / BETWEEN on numeric
  and TEXT columns, GROUP BY (multi-column, numeric + TEXT),
  ORDER BY + LIMIT/OFFSET over row/grouped/aggregate output,
  SELECT DISTINCT, one two-table inner equi-join; CREATE TABLE +
  INSERT (VALUES rows) for loading; UPDATE/DELETE mapped to the
  Phase-4 snapshot-rebuild model with the same WHERE subset.
  Everything else returns a typed UNSUPPORTED error naming the
  construct. Correctness: a self-built statement suite executed
  against BOTH rulite-sql and real SQLite (rusqlite) on identical
  integer-valued data — 228/228 positive statements exact (ordered
  where ORDER BY present, multiset otherwise), 24/24 negative
  statements returning UNSUPPORTED, plus scripted UPDATE/DELETE and
  INSERT-variant parity tests (`cargo test -p rulite-sql`).
  Deferred sqllogictest counting, discharged for the subset: of
  the suite's 228 statements, 228 were applicable to the subset
  and 228 passed; the external sqllogictest corpus run itself
  remains separately gated on Tony's confirmation (no corpus
  numbers are claimed).

### L4 — Persistence & transactions (largest, last)
- On-disk column format with a manifest (the current `data/*.f64`
  files formalised), crash-safe commit via write-new-manifest +
  atomic rename.
- **Write model (Tony decision 2026-12-09): single writer PER TABLE**
  — one step finer than SQLite's single-writer-per-database. Writers
  on different tables proceed concurrently; readers are never blocked
  (they read pinned immutable snapshots). Feasible here because each
  table is an independent set of SoA columns swapped by atomic
  pointer; SQLite cannot do this cheaply because all its tables share
  one B-tree file, page cache and journal.
- Three hard rules that come with per-table writers:
  1. **Lock ordering:** multi-table write transactions acquire table
     write locks in strictly increasing table-id order — no deadlock
     by construction.
  2. **Global commit epoch:** every commit bumps a global epoch;
     a multi-table commit publishes its epoch only after all its
     table swaps are done. Readers pin an epoch at start and only
     read snapshots ≤ that epoch (cheap: snapshots are immutable).
  3. **DDL takes a separate global lock** (rare; acceptable);
     cross-table foreign keys are checked at commit time against
     the commit epoch.
- Still out of scope: two writers on the SAME table (they queue,
  exactly like SQLite), partition/row-level write locks, conflict
  detection — revisit only with a measured workload demanding it.
- SQLite `.db` file-format compatibility is a *separate* decision —
  it is the most expensive item in the whole SQLite surface and is
  NOT implied by "full compatibility" of query behaviour. Escalate
  to Tony before starting it.

- **Phase 4 status (2026-12-09): SHIPPED** — new crate
  `rulite-store`: per-table column files (existing raw f64 format;
  TEXT columns persist codes + dictionary file) plus a line-based
  MANIFEST (tables, columns, row counts, per-column FNV-1a
  checksums, global epoch). Crash-safe commit protocol, in order:
  write changed columns to temp files → fsync each → rename to
  immutable `t<id>_c<col>_e<epoch>` names → fsync directory → write
  MANIFEST temp → fsync → atomic rename over MANIFEST → fsync
  directory. The manifest rename is the single publish point; open
  verifies every referenced file's row count + checksum. Write
  path implements the decided model exactly: per-table writer
  mutex (same-table writers queue, different tables build
  concurrently; only the publish phase serialises on a commit
  mutex), multi-table commits lock in increasing table-id order
  and publish one epoch after all swaps, readers pin an epoch and
  read immutable snapshots, DDL takes a separate global lock,
  cross-table FK existence is checked at commit against the
  post-commit state (violation aborts unpublished). Append = row
  batches per table; UPDATE/DELETE = snapshot-rebuild commits over
  the existing frame predicate shapes. Tests: round-trip bit-exact
  (incl. TEXT) + harness Q18 (1M rows → disk → reload → Q1/Q5-shape
  aggregates exact vs SQLite), kill -9 mid-commit recovery 20/20
  rounds (either old or new manifest, checksums + sequential
  aggregates verified after every kill), concurrent-reader
  single-epoch consistency, single-writer tests (no lost appends:
  4 writers × 25 × 10 = exactly 1,000 rows on one table, concurrent
  writer on another table exact), U/D exactness vs rusqlite after
  every scripted step + final full row comparison (bench crate),
  harness gates Q18–Q20. FK *actions* (cascade etc.) and rollback
  API remain out of scope; FK enforcement shipped in the cheap
  existence-check form above, not deferred.

## Feature adoption (F-series) — big features from famous databases

Adopted 2026-12-09 (Tony's direction: add the big features of the
well-known databases, plus ship the WASM build). Every candidate was
scored Impact / Effort / Fit (1–5 each; priority score = I + F − E)
against THIS architecture — frame-first, columnar SoA, RAM-resident,
single-writer-per-table, agent-native. A feature is adopted only as a
mechanism that fits frames/SoA/snapshots, never as a copy of the
source database's internals, and the frame-path perf gate (>3%
regression blocks merge) applies to all of them.

### Adopted, in priority order

**F1 — Column compression codecs** (ClickHouse) — I5 E3 F5, score 7.

**12 December 2026.** See the [three-shape check](checks/codec/README.md)
before using the Phase 6 numbers below. Storage ratios and tile scan
costs are workload-specific.
Per-tile codec choice in the column store: Delta + DoubleDelta for
monotonic-ish integer columns (ids, timestamps), Gorilla/XOR for
general f64, LZ4/ZSTD as the general fallback; codec id stored per
tile in the manifest (L4). Decompression happens inside the scan
kernel's tile loop, so frames never see the encoding. Depends on: L4
manifest (interim: in-RAM compressed columns first).
Acceptance: on the 1M-row events dataset, storage ≤50% of raw f64 on
the amount/id columns; Q1/Q2 within 10% of uncompressed timings (or
faster); all 9 exact-equality gates unchanged.
**Phase 6 status (2026-12-09): SHIPPED** — `codec` module in
rulite-columns (pure Rust + `lz4_flex` for the LZ4 fallback; ZSTD
deferred — no second general codec is needed while LZ4 wins or
loses honestly per tile, and it would add a C dependency for the
fallback slot only). Per 1024-row tile, every candidate codec is
tried and the smallest kept, Raw included, so incompressible tiles
never grow beyond framing. (a) Delta: frame-of-reference
fixed-width lanes (first value + min delta as i64, lane size
0/1/2/4/8 bytes, `(delta − min)` unsigned lanes; lane 0 = constant
delta, header only). Two earlier designs were measured and
rejected on this dataset: zigzag varint (decode 4.5× slower than a
plain sum) and bit-packed deltas (2.5×) — byte-aligned lanes
decode at load speed for ≤6% more storage. (b) DoubleDelta: same
lanes over second differences; earns its keep when the delta
RANGE is wide but second differences are near-constant
(quadratic/accelerating series) — on constant-step series plain
Delta already collapses to lane 0, measured in the unit tests.
(c) Gorilla/XOR over raw f64 bits — bit-exact for every f64
including NaN payloads and ±0.0. (d) LZ4 block (lz4_flex) over the
tile's raw LE bytes as general fallback. Canonicalisation rule:
none — Delta/DoubleDelta are only selected when every value is
an integer in (−2^53, 2^53) and not −0.0, so every codec that can
win a tile reproduces its bit patterns exactly. Persistence:
`rulite-store` writes compressed columns as `.ccol` sidecar files
(magic + row count + per-tile codec id/length/payload) under the
SAME temp→fsync→rename commit ordering; the manifest (now v2,
v1 still parses) carries a per-column `enc` flag referencing the
sidecar, and its checksum remains over DECODED values, so
`Store::open` verification is unchanged. Read path, honestly per
path: the glue scan helpers in the codec module
(`CompressedColumn::count_sum`, `filter_count_sum`) decompress
inside the tile loop — COUNT/SUM over Delta tiles uses a
weighted-sum form that never reconstructs values, and the Q2
filter scan fuses both columns' reconstructions into the filter
loop; they never materialise a whole column. The rul Tier-2
kernel paths and the SQL path still consume raw slices, so
queries through them materialise the decoded column first (via
`Store::open`, which decodes sidecars at load). Acceptance
measured at 1M rows (`codec_bench`, same session, medians of 21):
storage framed bytes vs raw — id 21,515 B = 0.27% (delta),
category 1,020,538 B = 12.76% (delta), amount 2,019,561 B =
25.24% (delta), clustered-by-amount: amount 130,922 B = 1.64%
(lz4), id 40.11% (gorilla) — ≤50% on amount/id PASS; Q1
COUNT+SUM compressed 1.078 ms vs uncompressed slice scan 1.074 ms
(1.00×), Q2 category-filter 3.03 ms vs 2.86 ms (1.06×) — within
10% PASS; store round-trip through disk with compression on is
bit-exact vs the uncompressed store (checksum equality at 1M
rows). Upstream gap note: rul Tier-2 kernels read raw f64 slices
— compressed tiles cannot be consumed in-kernel without an
upstream decode hook (a per-tile decode callback or a
codec-aware arena source in `execute_tier2*`); until then the
in-kernel cost of compression is one full decode pass at load,
and the tile-loop scan savings live in glue, as here.

**F4 — Approximate aggregates** (ClickHouse approx_count / quantiles)
— I4 E2 F5, score 7. New frame shapes: `ApproxCountDistinct`
(HyperLogLog over a column, mergeable partial states) and
`ApproxQuantile` (t-digest-style sketch). Agents asking "roughly how
many / roughly p99" stop paying for exact scans; sketches are tiny
fixed-size values that travel inside frames and MCP results.
Depends on: nothing (pure glue kernels).
Acceptance: count-distinct relative error <2% at 1M rows vs the exact
gate; p50/p99 within 1% rank error on the benchmark dataset; sketch
state ≤16 KB per column.
**Phase 6 status (2026-12-09): SHIPPED** — `approx` module in
rulite-kernels (pure glue, no dependencies), re-exported via
rulite-engine, with frame shapes `ApproxCountDistinct` /
`ApproxQuantile` (frame kinds 16/17 — deliberately distinct from the
exact KIND_COUNT_DISTINCT) and an explicitly-named SQL function
`APPROX_COUNT_DISTINCT` (kept OUT of the 228-statement exact parity
suite; separate test). (a) `HyperLogLog`: p = 14, 16,384 one-byte
registers, serialised state **exactly 16,384 bytes**; splitmix64 over
canonical f64 bits (same `-0.0` canonicalisation as the exact
kernel), linear-counting small-range correction; merging is
register-wise max, so a merged sketch is byte-identical to the
sketch of the union. (b) `QuantileSketch`: t-digest-style centroid
sketch, at most 1,000 centroids, scale limit `4n/δ · q(1−q)`
(δ = 300, retried smaller until the cap fits), serialised state at
most **16,016 bytes** (9,696 B / 605 centroids on the benchmark
amount column); merging concatenates centroids and re-runs the
compression sweep. Acceptance measured at 1M rows (kernels tests +
harness Q24/Q25), deterministic (fixed hash): HLL relative error vs
the exact kernel/SQLite — benchmark amount 0.722%, all-distinct 1M
0.800%, only-16-distinct 0.049%, skewed (90% one value) 0.732%,
sorted runs 0.761% — all < 2%; quantile rank error (rank-interval
definition, see the module docs: a duplicated value occupies a rank
interval, and the error is the distance from q·n to that interval —
on duplicate-free data this is exactly |rank − q·n|/n) — worst
single-pass p50 0.171%, p99 0.012% across the five distributions;
merged-halves sketches meet the same bounds (worst merged p50
0.368%, all-distinct). Exactness firewall: approximate results are
produced only by `Approx*`-named types/functions/frame shapes, never
flow into the exact gates, and the SQL `AggSet` path refuses the
approx variant outright. Sketch build at 1M rows (harness,
informational): HLL 3.24 ms, quantile sketch 101.7 ms. Upstream gap
note: rul has no sketch/approx-reduction opcodes — an upstream
approx-reduction would look like a pair of mergeable-state
reductions (a fixed-size state arena per program, a per-element
update op and a state-merge op), so sketches could run inside
Tier-2 tiles and compose with masked/filtered programs; until then
approximate aggregates live in glue, as here.

**F5 — Pruning & membership structures** (ClickHouse partition pruning
+ sparse indexes; Redis-style bloom filters) — I4 E2 F5, score 7.
Generalise the existing zone map: per-tile min/max already exists for
the fast path only — extend to (a) zone maps on ANY column (not just
arena 0), (b) a sparse primary index (one min/max entry per tile over
the sorted PK), (c) per-tile bloom filters for equality membership so
`Eq` frames skip tiles without touching the column. All three are
snapshot metadata, rebuilt at commit, read-only at query time.
Depends on: nothing for (a)/(c) in-RAM; L4 for persistence.
Acceptance: Q2c-style clustered filter ≥ the current zonemap numbers
on non-arena-0 columns too; point-existence check on a missing key
answers from bloom filters alone (0 column bytes read) in ≥99% of
negative cases at 1M rows.
**Phase 6 status (2026-12-09): SHIPPED** — `pruning` module in
rulite-index, re-exported via rulite-engine: (a) `ColumnZoneMap` /
`TableZoneMaps` — per-tile (1024-row) min/max for EVERY column, used
by the glue filter-agg scan (`filter_agg_pruned`) regardless of arena
position; (b) `SparsePkIndex` — per-tile min/max over the sorted PK,
tile bounds by binary search over tile extrema, row bounds by binary
search inside edge tiles only; measured honestly: `PkIndex` binary
search still dominates it for point/range on the sorted array itself
(Q3-v2/Q4-v2 unchanged) — the sparse index's value is tile-granular
skipping for scan-shaped paths over PK-sorted data; (c) `TileBloom`
— per-tile bloom filters (65,536 bits/tile, k=7 double hashing,
~8 MiB per 1M rows) with `exists_via_bloom` returning an
`ExistenceResult` whose `column_bytes_read` counter ASSERTS the
0-bytes property. Acceptance measured at 1M rows (harness Q21–Q23):
(a) clustered-by-category filter (category = the filtered column,
NOT amount/arena-0): 915/977 tiles skipped, glue scan 1.167 ms →
82 µs (14.2×) same-session; the rul arena-0 zonemap diag remains
faster in absolute terms (213 µs → 4 µs) because it is a predicated
rul kernel over a ~1%-selective filter, while the glue path scans
the 62 surviving tiles row-by-row — skip behaviour generalises,
kernel speed is rul's; (c) 2,000/2,000 missing keys (in-domain
non-integers, verified absent in SQLite) answered with 0 column
bytes read = 100.00% ≥ 99% target, 0 false-positive tiles observed;
present keys never missed (no false negatives, by construction +
gate). Correctness: pruned == unpruned == SQLite in Q21/Q22/Q23,
plus crate-level adversarial tests (tile-boundary values, all-equal
tiles, single-row tiles, empty column, clustered + random layouts)
asserting metadata never changes results. Metadata is in-RAM,
built at load time by the caller (`TablePruning::build` over a
dataset's or snapshot's columns); persisting it in the L4 manifest
is NOT part of this phase. Upstream gap note: rul-lang #68 item 4
(zone-map generality) is CONFIRMED and extended — what the engine
would need to expose for the rul-kernel path to prune on any column
is per-column (not arena-0-only) tile min/max inputs to
`execute_tier2_with_zonemap`, i.e. a zone map keyed by arena index
plus a predicate-to-arena binding, so masked-reduce programs over
non-arena-0 filter columns can skip tiles inside rul itself; until
then generalised pruning lives in glue, as here.

**F8 — Frame optimiser: pushdown + pre-verified plan cache**
(Polars/DataFusion predicate & projection pushdown; Postgres planner,
frame edition) — I4 E3 F5, score 6. Frames are already plans, so the
"optimiser" is a frame rewriter, not a SQL planner: (a) projection
pushdown — frames declare only the columns they read, loader never
materialises the rest; (b) predicate pushdown into the index/zone-map
layer (range frames become index bounds before any scan, as Q3-v2
does by hand today); (c) plan cache — rul re-verifies inside every
execute (1.4–1.9 µs measured in the audit, most of a 2 µs slice
query), so verified programs are cached by frame hash and re-verified
only when the schema epoch changes. Depends on: nothing.
Acceptance: Q3-v2 slice query ≤1 µs median (from ~2 µs); loading a
10-column table and running a 1-column frame reads only that column's
bytes (asserted by instrumented loader); 9/9 gates green.
**12 December 2026.** The fixed-size [TileSum path](checks/tile/README.md)
uses a verified Rul SumAll and a checked length. On one million events,
dense Q3-v2 (1,000 rows including bounds) reached a median of 160 ns
over 1,000 changing ranges on the [Linux PR runner](https://github.com/AIKitLLC/rul-sqlite/actions/runs/49037323775).
The M1 measurements include CPU contention. Both cover a reused plan and
resident data. The [one-of-ten projection test](../crates/engine/tests/projection.rs)
also checks raw and compressed storage. General programs still pay the
execution costs discussed below.

**Phase 1 status (2026-12-09): plan cache (c) SHIPPED** — pre-verified
program cache keyed by frame hash + arena length + schedule flag +
schema epoch + dataset version, verify-once at insert, invalidated on
epoch bump / dataset swap (crates rul-adapter `PlanCache`, engine
`prepare_cached`). Measured same-session: naive repeated slice query
3.03 µs → cached 2.17 µs median; repeated Q5 group-by prepare
62 µs → 4.9 µs per 32-program round. The generic executor missed the ≤1 µs target in this test: the execute-only floor
is ~1.9 µs because rul re-verifies inside every public execute entry
point (0.65 µs by rul's own telemetry) and rebuilds its L1 tile plan
per execute (~1.06 µs exec telemetry) — at the time of that measurement there
was no public skip-verify or pre-planned-handle API. The later single-tile path
addressed the SumAll case separately, and Rul v1.3.1 GA (`VerifiedProgram` /
`VerifiedHandle`) subsequently landed official verify-once + pre-planned Tier-2
execution (`telemetry.verify_ns == 0`) across `PlanCache` and general cached
paths.

**F2 — Vector columns + ANN similarity search** (LanceDB / Turso)
— I5 E4 F5, score 6. A fixed-dimension f32 vector column type beside
the f64 columns (embeddings are the agent-native data type: memory,
RAG, tool traces). Frame shape `NearestK { vector_col, query, k,
filter? }`: brute-force SIMD distance over SoA vectors first
(exact, honest), then an IVF/HNSW-style index as a snapshot structure
when a measured workload needs it. Filter-then-search composes with
F5 pruning. Depends on: L1-era column-type machinery; index stage
depends on L4 snapshots.
Acceptance: exact k-NN (k=10, 1M × 128-dim, ESTIMATE dataset) returns
results identical to a reference brute force; ANN stage (when built)
recall@10 ≥0.95 at ≥5× the brute-force throughput.
**12 December 2026.** An IVF prototype exists. The
[recall and throughput measurements](checks/ivf/README.md) cover both
scales with and without a filter. The prototype misses the #9 bar.
The Phase 6 account below is historical.

**Phase 6 status (2026-12-09): EXACT STAGE SHIPPED; ANN STAGE NOT
BUILT (issue #9 stays open for it)** — `vector` module in
rulite-columns (`VectorColumn`: fixed-dimension f32, dimension set
at column creation, mismatched-dimension inserts/loads and
non-finite components are hard errors) + `vector` module in
rulite-index (the `NearestK { vector_col, query, k, filter? }`
frame and the exact search), composed by `VectorEngine` in
rulite-engine. Storage layout: ROW-major (one row's dim f32
components contiguous) — the distance scan computes a full
distance per row before moving on, so row-contiguous storage is
the unit-stride layout; dimension-major would stride every per-row
read and only helps single-dimension queries NearestK never
issues. Metrics shipped: squared-L2 (the L2 neighbour order) AND
cosine (1 − cos similarity; zero-norm vectors defined as distance
1.0), both accumulated in f64 in dimension order — the normative
definition the reference implements. Ordering contract: results
sorted by (distance, row id); ties (duplicate vectors, query equal
to a stored vector) resolve to ascending row id in both the search
and the reference. Search method: one pass with a bounded top-k
heap (chunked over ≤4 threads when unfiltered and ≥16,384 rows;
chunk merge is exact by the total order, so threaded ==
single-pass bit-for-bit). Filter-then-search: `NearestK.filter`
carries a row selection from the existing predicate/pruning paths
(new glue helper `select_indices` exposes the multi-predicate
selection; F5 pruning produces the same kind of selection) and
distances are computed only over selected rows. Persistence:
SHIPPED — the Phase-4 store carries vector columns through
manifest v4 (v1–v3 still parse) as `.vec` files ("RULV1" + u64
rows + u32 dim + f32 LE row-major) under the same
temp→fsync→rename commit ordering, checksums over dim + f32 bits;
round-trip is bit-exact and a reopened snapshot searches
identically; DELETE snapshot-rebuilds keep vectors aligned with
their rows; vector columns are never F1-compressed in v1 and have
no f64 view (aggregates/predicates/FK over them are schema
errors, Arrow/Parquet export of a vector column is a hard error
in the interchange crate). Acceptance measured: exactness vs an
independent reference brute force (full distance vec + full sort,
written separately in the tests/harness/bench) — gated tests at
100k × 128 (k=1/10/100, both metrics, duplicates + query-equal
cases, filtered == reference over the subset; harness gate Q26)
and the FULL 1M × 128 estimate scale run once in `vector_bench`:
k=10 results IDENTICAL to the reference for both metrics.
Throughput (median of 21, this VM, informational — the number the
ANN stage must beat): exact L2Squared k=10 at 1M × 128 = 9.86
queries/s (~101 ms/query), Cosine 8.44 q/s, filtered to a
62,500-row selection 89.77 q/s, at 100k × 128 = 225.67 q/s; the
ANN bar derived from the roadmap rule is therefore recall@10
≥ 0.95 at ≥ 49.3 q/s at 1M × 128. ANN NOT built: the roadmap
builds it "when a measured workload needs it" — no workload
measurement demands it yet, and the exact stage's throughput is
now the recorded baseline. Upstream gap note: rul lanes are f64 —
f32 vector storage and distance reductions are glue here; a
dot-product / squared-distance reduction opcode (f32 lanes in,
f64 accumulation, masked variant for filter composition) would
let NearestK run inside Tier-2 tiles like the other frames;
until then exact search lives in glue, as here.

**F3 — Maintained aggregates & materialised views** (Kafka streaming
aggregation; ClickHouse materialised views) — I4 E3 F5, score 6.
Because writes are append-mostly under single-writer-per-table, a
registered aggregate frame (count/sum/group-by, and F4 sketches) can
be maintained incrementally: the writer updates the aggregate state
for appended rows only, commits it in the same epoch as the data
(L4), and readers query the maintained state in O(groups) instead of
O(rows). This is the streaming model with the log replaced by our
own append path. Depends on: L4 epochs; sketches from F4.
Acceptance: maintained Q5 group-by state after 1M appends equals the
from-scratch single-pass result exactly; query latency for the
maintained aggregate <10 µs regardless of table size; incremental
update cost per appended row ≤ the per-row scan cost.
**Phase 6 status (2026-12-09): SHIPPED** — maintained-aggregate
registry in `rulite-store`: `Store::register_aggregate` with
`AggSpec::{CountSum, GroupBy, ApproxDistinct}` (the last reuses the
F4 HyperLogLog, merge-on-append). Registrations persist in the
manifest (v3; v1/v2 still parse); each commit writes the updated
states to immutable per-epoch `.agg` files (fsynced, checksummed)
referenced by the SAME atomic manifest publish as the data, so no
published epoch pairs new data with stale aggregates. States live
in the snapshot (`TableData`), hence are versioned by epoch exactly
like the data: a pinned reader sees its epoch's state. Appends fold
only the appended tail, per row in row order, so maintained sums
are bit-identical to a from-scratch single pass. UPDATE/DELETE
snapshot-rebuild commits REBUILD the state from scratch for that
commit (documented v1 behaviour; incremental applies to appends).
Acceptance (store tests, release, this VM): exactness after 1M
appends in mixed batches == from-scratch exactly for GROUP BY
(16 groups, cross-checked against an independent in-test scan),
COUNT/SUM and HLL (register-byte equality); maintained-query
latency 0.028 µs at 100k rows and 0.043 µs at 1M rows (bound
<10 µs, size-independent); per-row incremental cost 13.3 ns/row vs
15.1–15.6 ns/row from-scratch scan (ratio 0.85–0.96 across runs,
bound ≤); kill-9 mid-commit with aggregates registered 12/12
rounds recovered with state == from-scratch of recovered data;
reopen persistence exact. Engine/store API only — no SQL surface
added, SQL parity suite untouched.

**F7 — Data interchange: ingest/export + Arrow IPC** (DuckDB
Parquet/CSV/JSON; Polars/DataFusion Arrow) — I5 E3 F4, score 6.
Our columns are already Arrow-shaped SoA buffers. (a) Arrow IPC as
the bulk load/export format for frames hosts (zero-copy where the
host allows); (b) CSV/JSON-lines ingest for human/tool-produced data;
(c) Parquet ingest/export for dataset compatibility (ClickBench /
TPC-H files arrive as Parquet). Ingest lands as a new snapshot via
the normal writer path — never a side door around epochs.
Depends on: nothing for Arrow/CSV; Parquet via the `parquet` crate.
Acceptance: round-trip the 1M-row dataset rul-sqlite → Arrow IPC →
rul-sqlite with exact equality; load a published Parquet dataset
(e.g. a ClickBench partition) and reproduce its reference aggregate
for one query exactly.
**Phase 6 status (2026-12-09): SHIPPED** — new crate
`rulite-interchange` (arrow/arrow-ipc/parquet 57.3): CSV ingest
(header row, whole-column f64-vs-TEXT inference, malformed-row
errors naming the 1-based row), JSONL ingest (flat numeric/string
objects; missing field = error with line number, documented),
Arrow IPC **file format** export/import (f64 = Float64, TEXT =
Dictionary(UInt32, Utf8)), Parquet import AND export via the
parquet crate's Arrow bridge. Every ingest lands via the normal
Phase-4 writer path (`create_table` + `append`, epoch commits) —
no side door. Acceptance (crate tests): (a) 1M-row events dataset
rulite → Arrow IPC → rulite round-trip exact — table checksum
(f64 bits + TEXT dictionaries), aggregates and spot rows;
(b) CSV and JSONL loads of the same logical dataset reproduce
rusqlite reference aggregates exactly; (c) Parquet fixture
(written with the Rust parquet crate's Arrow writer — no pyarrow
on this machine) aggregate exact vs rusqlite + export/import
round-trip exact. Ingest throughput (1M rows, in-session, context
not gated): CSV ~517k rows/s, Arrow IPC ~2.43M rows/s. The
"published Parquet dataset" acceptance variant was met with a
locally generated fixture instead of a downloaded ClickBench
partition; no external dataset was fetched.

**F9 — Full-text search over dictionary text** (SQLite FTS5) — I4 E3
F4, score 5. L1 stores text as dictionary + codes; FTS adds an
inverted index over TOKENS: token → posting list of row ids (itself
stored as compressed SoA, F1 applies). Frame shape `TextMatch {
text_col, terms, mode: any|all|phrase }` returning matching row ids
that compose with the existing aggregate frames (search-then-sum).
Depends on: L1. Acceptance: on a 1M-doc synthetic corpus, term lookup
returns exactly the reference posting set; phrase mode matches a
brute-force scan's results on a 10k-doc sample.

**F-small — Generated columns + snapshot TTL** (SQLite generated
columns; Redis TTL) — I3 E1–2 F4, score 5. (a) A column may be defined
as a frame over sibling columns, materialised by the writer at
append/commit time (never computed at read time — frame path stays
pure scans). (b) Snapshots and tables carry an optional TTL; the
commit path drops expired snapshots (retention for telemetry/agent
trace tables, the Redis expiry idea at snapshot granularity).
Depends on: L4 manifest/commit path. Acceptance: generated column
values equal the same frame computed ad hoc, on every gate dataset;
an expired snapshot is unreachable by any reader pinning a later
epoch (test asserts).

### Already core / covered elsewhere (no new workstream)

- **Vectorised batch execution** (DuckDB) — already the engine's
  model: rul Tier-2 executes fused programs over 1,024-element tiles.
  No adoption needed; batch behaviour is tuned, not added.
- **MVCC snapshots** (Postgres) — already the L4 design: immutable
  snapshots + global commit epoch + pinned-epoch readers IS our MVCC,
  deliberately simpler than Postgres's in-place version chains
  because our columns are immutable. Tracked by the L4 issue.

### Deferred / rejected — with reasons (no silent drops)

- **Cost-based optimiser** (Postgres) — DEFER until L3 lands: the
  frame path has no optimiser by design (the caller/agent supplies
  the plan); a CBO only earns its complexity once a SQL frontend
  must choose plans itself.
- **Window functions** (DuckDB/SQLite) — DEFER: ordering-sensitive
  operators don't fit any current frame shape; revisit after L3
  with sqllogictest window coverage counted.
- **Pivot** (DuckDB) — DEFER: presentation sugar over group-by;
  agents consume long-form results natively.
- **Embedded replicas / sync** (Turso libSQL) — DEFER: replication
  is a distributed-systems product of its own; single-node snapshots
  first (L4), sync only with a measured multi-machine need.
- **Out-of-core spilling** (DuckDB) — REJECT for now: contradicts
  the RAM-resident premise that makes the frame path fast; a
  spill-to-disk engine is a different product. Revisit only if a
  real workload exceeds RAM.
- **Extensible/pluggable index types** (Postgres) — REJECT: we have
  two index structures (sorted PK, zone map) plus F5/F2 additions;
  a plugin API for indexes is complexity with no second customer.

## Coverage gates (how "full" is proven, layer by layer)

- After each layer: re-run the suite assessment in
  `docs/test_suites_2026-12-09.md` — sqllogictest subset on the SQL
  frontend + the applicable-statement scan — and record
  total / applicable / passed counts in this file's table.
- Target progression (statements applicable to rul-sqlite):
  L0 (today) ~0% of general SQL → L1 TEXT-eq workloads → L2 join
  workloads → L3 the supported-grammar subset by construction.
- The internal exact-equality harness (9/9 gates) must stay green at
  every layer; frame-path numbers must stay within the perf gate.

| Layer | Status | Applicable coverage (measured) |
|---|---|---|
| Phase 1 quick kernels + F8 plan cache | [F8 dense Q3-v2 measurements](checks/tile/README.md), see scope above | MIN/MAX ✅, AVG ✅, exact COUNT DISTINCT ✅, multi-predicate AND ✅, multi-column GROUP BY ✅ — harness gates Q6–Q10 exact vs SQLite on 1M rows; 9/9 original gates green |
| L0 frame-only core (v3) | done | ~0% of general SQL suites (structural) |
| L1 dictionary TEXT | done (Phase 2, 2026-12-09) | TEXT equality/IN/GROUP BY/point ✅ exact vs SQLite on 1M rows (harness Q11–Q14) + bench-crate edge tests (empty string, unicode, duplicate-heavy, missing values); LIKE/substring/collation/case-insensitive = typed UNSUPPORTED; sqllogictest statement counting deferred to L3 (no SQL frontend yet) |
| L2 hash JOIN | done (Phase 3, 2026-12-09) | Inner equi-join (one key pair) ✅ exact vs SQLite on 1M rows (harness Q15–Q17) + bench-crate edge tests (cross-product pair multiset, one-side-only keys, empty sides); aggregates COUNT/SUM/MIN/MAX/AVG + GROUP BY over joined rows from either side ✅; outer/cross/multi-way/non-equality = out of scope by design |
| L3 SQL parser subset | done (Phase 5, 2026-12-09) | SQL subset ✅ exact vs SQLite: self-built suite 228/228 positive statements (aggregates, numeric+TEXT filters, GROUP BY numeric/TEXT/multi-column, inner equi-join incl. fan-out, ORDER BY/LIMIT, DISTINCT, empty-table/empty-selection edges) + 24/24 out-of-subset statements returning typed UNSUPPORTED; sqllogictest corpus run still separately gated on Tony's confirmation (subset-applicable counting discharged: 228 applicable / 228 passed) |
| F1 column compression | done (Phase 6, 2026-12-09) | Per-tile codecs ✅ (Delta/DoubleDelta FOR lanes, Gorilla/XOR, LZ4 fallback, Raw; smallest-per-tile selection): 1M-row events storage id 0.27% / amount 25.24% of raw (bound ≤50%), clustered amount 1.64%; Q1 1.00× / Q2 1.06× vs uncompressed same-session (bound ≤1.10×); compressed store round-trip bit-exact; codec unit tests incl. NaN/±0.0 bit-exactness |
| F4 approximate aggregates | done (Phase 6, 2026-12-09) | HyperLogLog approx-count-distinct ✅ (p=14, state exactly 16,384 B; rel error ≤0.800% across 5 distributions at 1M rows vs exact kernel/SQLite, bound <2%; merged sketch byte-identical to union sketch) + t-digest-style quantile sketch ✅ (≤1,000 centroids, state ≤16,016 B; p50/p99 rank error ≤0.171%/0.012% single-pass, ≤0.368% merged, bound ≤1%; harness Q24/Q25); SQL `APPROX_COUNT_DISTINCT` ✅ explicitly-named, separate from the 228-statement exact parity suite |
| F5 pruning & membership | done (Phase 6, 2026-12-09) | Generalised zone maps on any column ✅ (harness Q21: clustered-by-category 915/977 tiles skipped, 1.167 ms → 82 µs glue), sparse PK index ✅ (Q22: bounds identical to binary-search bounds, exact vs SQLite), per-tile bloom filters ✅ (Q23: 2000/2000 missing keys at 1M rows answered with 0 column bytes read, 100% ≥ 99% target; no false negatives); pruned == unpruned == SQLite on all gates + adversarial crate tests |
| F9 full-text search | done (Phase 6, 2026-12-09) | Token inverted index over L1 dictionary text ✅ (tokenisation: Unicode lowercase, maximal `is_alphanumeric` runs); posting lists stored as F1-compressed delta series; `TextMatch { text_col, terms, mode: any|all|phrase }` returns sorted row ids composing with `agg_over_indices` (search-then-sum/count exact vs brute force over raw text); acceptance: 1M-doc synthetic corpus posting sets == reference exactly (rare/common/absent + unicode terms), phrase/ANY/ALL == brute-force scan on 10k docs; measured at 1M docs (bench corpus, 512-token vocab, ~20 tokens/doc): build 3.78 s, index 112.3 MB vs 99.0 MB raw text (113.4%; F1 posting payload 28.2 MB, rest = flat per-doc token-id sequences for phrase positions), term lookup median 1.1 µs (df 242) / 282 µs (df 73,810, decode-bound); lifecycle v1: build-at-load in-RAM over an immutable snapshot, not persisted in store snapshots (follow-up) |
| F2 vector columns + exact NearestK | exact stage done (Phase 6, 2026-12-09); [IVF (#34)](checks/ivf/README.md) & HNSW (#35) prototypes measured (ANN unwired on default path), #9 remains open | Fixed-dim f32 vector column ✅ (row-major SoA, dim fixed at creation, mismatched inserts/loads + non-finite = hard errors); NearestK frame ✅ exact brute force (squared-L2 + cosine, f64 accumulation, (distance, row-id) tie-break, bounded top-k heap, chunked threads with exact merge); filter-then-search ✅ (row selection from predicate/pruning paths, distances only over selected rows); exactness == independent reference brute force at 100k × 128 gated (harness Q26, k=1/10/100, both metrics, duplicates/query-equal, filtered subset) AND at the full 1M × 128 estimate scale in `vector_bench` (k=10 identical, both metrics); throughput @1M × 128: L2 9.86 q/s, cosine 8.44 q/s, filtered (62.5k candidates) 89.77 q/s — the ANN bar is recall@10 ≥0.95 at ≥49.3 q/s; HNSW (#35, Algo 4 heuristic + flat L0 + VisitedBitset/Epoch + 4-way f32 traversal + exact f64 rerank) measured @100k × 128 (Apple M1 Max): uniform worst-case ef=800 0.887 recall@10 at 403.5 q/s (1.0× exact), clustered (64 clusters, σ=0.25) ef=800 0.944 recall@10 at 1489.8 q/s (4.6× exact, build 38.6 s), filtered ef=200 0.975 recall@10 — stays unwired on default path; persistence ✅ store manifest v4 `.vec` files, round-trip bit-exact, reopened snapshot searches identically |
| F3 maintained aggregates | done (Phase 6, 2026-12-09) | Store-level registry ✅ (COUNT+SUM, GROUP BY count/sum, F4 HLL approx-count-distinct) maintained incrementally on append, committed in the same epoch + same manifest publish as the data; per-epoch state files + manifest v3 registrations survive reopen; pinned-epoch readers see their epoch's state; 1M-append state == from-scratch exactly; query 0.028 µs @100k / 0.043 µs @1M (bound <10 µs); incremental 13.3 ns/row ≤ scan 15.1–15.6 ns/row; kill-9 12/12 consistent; U/D commits rebuild from scratch (documented v1) |
| F7 data interchange | done (Phase 6, 2026-12-09) | CSV/JSONL ingest ✅ (row-numbered errors; JSONL missing field = error), Arrow IPC file-format import/export ✅ 1M-row round-trip bit-exact incl. TEXT dictionaries, Parquet import+export ✅ fixture aggregate exact vs SQLite; ingest via normal store writer path only |
| L4 persistence/transactions | done (Phase 4, 2026-12-09) (file-format compat = separate Tony decision, still not implied) | Persistence ✅ (manifest + crash-safe epoch commits, kill -9 20/20), transactions 🟡 atomic epoch commits (no rollback API), CRUD C ✅ (DDL + batch append), U/D ✅ via snapshot-rebuild commits exact vs SQLite (harness Q18–Q20 + bench-crate scripted tests); FK existence checked at commit |
