# ADR: Code graph on rulite — vector DB support + ARCADE integration

Status: Slices 1 + 3 implemented (crate `rulite-codegraph`), issue #92.
Date: 2026-12-10.

## Context

ARCADE scoring needs two kinds of facts about a codebase at once:

- **Graph facts** — who calls / imports / uses / inherits whom;
  from these come fan-in/fan-out, module coupling and cycles (SCC).
- **Semantic facts** — which code is *about* a given concept.

Today those live in different tools with ad-hoc parsing on the
ARCADE side, so a review cannot ask the one question that matters
— *"find code semantically like this, then show its blast radius /
cycle / coupling"* — against one consistent snapshot.

## Decision

Build the code-graph layer **on rulite itself** (new crate
`rulite-codegraph`, depending only on `rulite-columns` and
`rulite-index`), instead of bolting on an external vector DB plus
an external graph DB.

- Nodes are rows in a frame/SoA table: `kind`, `name`, `path` as
  dictionary ids; the embedding is an ordinary F2 `VectorColumn`
  (f32, row-major, dim 128) beside them.
- Edges are rows in a second table (`src`, `kind`, `dst`, sorted
  and deduplicated), with materialised adjacency for BFS.
- Semantic search is the existing F2 exact stage:
  `rulite_index::nearest_k`, composed filter-then-search (the kind
  filter becomes the F2 row selection). ANN (#34 IVF / #35 HNSW)
  plugs in behind the same `nearest` API only when it clears the
  #9 bar (recall@10 ≥ 0.95 at ≥ 5× exact throughput).
- The hybrid query is one call against one ingest epoch:
  `semantic_blast_radius(query, k, hops) = expand(nearest(query, k))`.
- Ingest v1 is deterministic and line/token based (no AST, no new
  dependencies): same tree → bit-identical nodes, edges and
  embeddings. The v1 embedding is a deterministic lexical hashing
  embedding over identifiers + doc comments — an honest
  placeholder, swappable for a model embedding behind the same
  column type with no API change.

## WHY rulite instead of an external vector DB + graph DB pair

1. **One epoch.** Graph and vectors are ingested together into one
   snapshot. A hybrid answer can never mix a vector index built
   from commit A with a graph built from commit B — the failure
   mode the two-store stack has by construction.
2. **Filter-then-search in one frame call.** Kind/module filters
   are row selections the F2 search consumes directly; there is
   no cross-system round trip and no post-filter recall loss.
3. **An exact-equality gate exists.** The exact NearestK path is
   gated bit-for-bit against an independent brute-force reference,
   and this crate gates the full hybrid path (kNN + BFS) against a
   naive in-test reference the same way. An external ANN service
   offers recall estimates, not equality.
4. **Zero new operational surface.** No server, no second storage
   engine, no sync job: the graph is a derived, rebuildable
   snapshot — the same seat rulite already occupies everywhere
   else in this project (source of truth stays in the repo).

## What ARCADE consumes (Slice 3 — implemented)

`rulite_codegraph::arcade` builds a deterministic,
machine-readable report (`Report::to_json()`, hand-rolled JSON —
no serde in this crate's dependency tree; fixed key order,
canonically sorted arrays, byte-identical for identical graphs):

- **summary** — node/edge counts with per-kind edge breakdown,
  module count, SCC count, largest SCC size and its share of all
  nodes (%), self-loop count. These are the headline numbers
  ARCADE scoring consumes.
- **node_fans** — fan-in / fan-out per node, totalled and broken
  down by edge kind.
- **modules** — per-module node count, afferent coupling (total
  incoming cross-module edges), efferent coupling (outgoing),
  and instability `efferent / (afferent + efferent)`.
- **coupling** — the module coupling matrix: cross-module edges
  aggregated per (from, to) pair, per edge kind plus total.
- **sccs / self_loops** — cycles: strongly connected components
  (Kosaraju) over the directed graph of `calls` + `imports`
  edges (the dependency-bearing kinds); components of size > 1,
  plus self-loop nodes listed separately.

Metric definitions:

- A node's **module** is derived from its path: under
  `crates/<name>/…` the module is `<name>` (the crate); otherwise
  the first path component (`wasm/src/…` → `wasm`); a root-level
  file is its own module. This follows the tree layout ingest
  already assumes (one crate per `crates/<name>` directory).
- Coupling counts ALL edge kinds (the per-kind breakdown is in
  the matrix, so a consumer can re-weight); afferent/efferent are
  the row/column totals over cross-module edges only.
- The report is a pure function of the published node/edge
  tables — equal tables, equal report, on any machine.

How ARCADE consumes it for lumilink-be scoring: run
`examples/arcade_report.rs` over the target repo, take the JSON
as the score input for that commit — fan/coupling/SCC deltas
between the merge-base report and the PR-head report are the
review signal (new SCC, coupling growth into a hot module,
fan-in spikes on a changed node), replacing ad-hoc parsing on
the ARCADE side with one ingest against one epoch.

Dogfood on this repo (release build, 2026-12-10, measured):
ingest 244.6 ms, metrics build 0.90 ms; 864 nodes, 2,845 edges,
13 modules; 4 SCCs (sizes 3, 2, 2, 2; largest 0.35% of nodes),
0 self-loops; strongest coupling `index → columns` (83 edges),
most depended-on module `columns` (afferent 379, instability
0.033), most efferent `bench` (280, instability 0.983); top
fan-in node `len` in `crates/columns` (128). One of the four
SCCs is this crate's own test-fixture text (in `arcade.rs`)
being read as code by the line-based ingest — a visible v1
ingest artifact, disclosed rather than filtered silently; the
other three are genuine mutual-recursion groups in
`columns`/`sql`/`store`.

**Honest limitation:** ingest v1 is Rust-only, so lumilink-be
(TypeScript) cannot be scored by this pipeline yet — ARCADE
consumption for lumilink-be waits on a TypeScript ingest slice
behind the same schema/report. The report format does not
change when that lands.

## Gaps found in the existing APIs (recorded, not worked around silently)

- ~~`rulite-columns` has no standalone reusable dictionary-column
  type usable outside the store/engine frame paths, so
  `rulite-codegraph` keeps its own small dictionaries~~ —
  **CLOSED by #108 P2**: `rulite_columns::Dictionary` already
  existed as the shared type; `rulite-codegraph` now uses it for
  all four dictionaries (`kind_dict` / `name_dict` / `path_dict` /
  `edge_kind_dict`). Migration oracle: on a fixed external tree,
  the ARCADE report (Rust path and Rul path) is byte-identical
  before and after the migration.
- `nearest_k` is otherwise sufficient as-is: the kind filter maps
  directly onto its `filter` row selection, and its (distance,
  row) total order is what makes the hybrid result canonical.

## Consequences

- ARCADE gets one ingest command and one snapshot to score.
- ANN work (#34/#35) is unaffected and remains gated by #9.
- Ingest v1 misses what a line-based extractor cannot see
  (macro-generated items, re-export resolution beyond name
  matching); call resolution is by name with a documented
  same-file preference. These are v1 limits, stated here rather
  than discovered later.

---

## Issue #104 — Port to hand-written Rul programs (owner directive)

Status: Slice 1 implemented (branch `feat/codegraph-rul`).
Date: 2026-12-10.

Owner directive (Tony, 2026-12-10): *"MÌNH CHỈ VIẾT TOÀN BỘ =
RUL thôi nhé — rust ko ưu tiên"* — all logic authored in the
Rul language and run by the rul engine; Rust is a thin host
(IO, column extraction, program assembly, scalar collection,
sort/top-k, driving iterations whose steps are Rul programs).
The Rust implementation above is now the **exact-equality
oracle**, not the destination. A second directive the same day
requires Big O annotation and per-node/edge statistics for
every operation — covered by the bottleneck analysis below
and by the report's new `stats` / `complexity` blocks.

The assemble-from-source path this port needs did not exist
on this branch (it was built for #93 in a separate, unmerged
clone); it is added here to `rulite-rul` on the same design:
`assemble_rul` (assemble → CAP_NONE gate → `verify_program`),
`run_assembled` / `run_assembled_value` (arena-checked,
panic-caught Tier-2 execution), `program_to_rls`. The pinned
`rul` crate already exports `rul::transpiler::assemble_rls`;
no dependency on the unmerged branch.

### Feasibility audit (every piece actually assembled and run)

| Piece | Verdict | Evidence / program shape |
|---|---|---|
| Fan-in / fan-out counts | **Expressible — ported** | `count_eq1.rl` (one equality mask + `SelectZero` + `ReduceSum`) for totals; `count_eq2.rl` (two masks, `MaskAnd`) per edge kind. Same shape as the frame engine's `GroupAgg` program. |
| Module coupling counts | **Expressible — ported** | `count_eq2.rl` over per-edge module-id columns (pair totals), `count_eq3.rl` (three masks) per kind. The join degenerates to equality on precomputed per-edge module ids — no relational join node is needed for counting. |
| Module node counts, edges-per-kind | **Expressible — ported** | `count_eq1.rl` over the node-module / edge-kind columns. |
| NearestK distance | **Expressible — ported, with a precision caveat** | Per candidate row: `dot_row.rl` + `sumsq_row.rl` (cosine; host combines into `1 − dot/(|a||b|)`, the frame engine's caller-side AVG precedent) and `dist_l2_row.rl` (L2², whole distance inside the program). A whole-graph vector-output variant also works — a program whose output node is the f64x8 distance vector returns `RuntimeValue::ColumnF64` (verified on a 3-dim prototype: `[0.0, 25.0]`) — but it needs one arena per dimension with per-query constants substituted, so the per-row scalar shape was ported in this slice. Precision caveat: see gap G3 below. |
| BFS expand step | **Expressible — ported** | One step = host-driven `count_eq2` runs per (frontier node, candidate) pair (`count_eq3` summed over allowed kinds when filtered); result > 0 means adjacent. The host drives levels and the seen-set; every reachability answer is a Rul program output. Cost is the problem, not expressibility: O(F·V) runs of O(E) per hop. |
| SCC | **GAP — not ported** | Kosaraju/Tarjan needs a sequential DFS with mutable visited/finishing-order state. The Tier-2 columnar kernel is a DAG of whole-column ops: no per-element stateful traversal, no stack, no data-dependent iteration. SCC is *derivable* from the ported BFS reachability primitive (u, v in one SCC iff reach(u,v) ∧ reach(v,u)) only at O(V) full BFS sweeps × O(F·V·E) per sweep — not a serious port. The report carries SCC from the Rust oracle, labelled in the `provenance` block. Wanted upstream: a reachability/transitive-closure or traversal primitive (gap G2). |
| Lexical embedding hashing (FNV-1a + splitmix64) | **GAP — not ported** | Concrete failing program (one FNV step, i64 lanes): assembly succeeds, the verifier rejects node 2 (`BitXor`) with `ShapeMismatch { left: Column(1), right: Scalar }` — arena inputs are columns, the scalar i64 ops (`BitXor`/`Shl`/`ShrU`/…) need scalar operands, and there is no scalar element load from a column arena on the Tier-2 path. Two further blockers behind that one: the recurrence is sequential per byte (u64 wrapping multiply — the columnar `Mul` is f64), and the input bytes never exist in the snapshot at all (tokens live only as dictionary ids; ingest tokenisation is host glue per issue #104). Embeddings stay host-computed at ingest; the gap is recorded, not worked around in the query path. |

### What now runs as Rul programs

Six hand-written programs in `crates/codegraph/rul/` (mapping
and Big O per program in `rul/MANIFEST.md`), executed by the
thin host in `src/rul_host.rs`:

- ARCADE report: fan-in/out (totals + per kind), coupling
  (totals + per kind), module node counts, edges-per-kind —
  **exact-equal to the Rust oracle on the fixture and on the
  dogfood graph** (full `Report` equality asserted in tests,
  including module instability, which is host scalar assembly
  of Rul counts by the oracle formula).
- Nearest: cosine and L2² top-k with exactly the oracle's
  top-k rows on fixture and dogfood; distances bit-identical
  on the fixture and on most dogfood rows — see G3 for the
  measured exception.
- BFS expand / semantic blast radius: exact-equal to the
  oracle on the fixture (hops 0–2, filtered and unfiltered)
  and on a bounded dogfood check (one seed, one hop).

The JSON report gains three additive blocks (the original
blocks are oracle-matched; the gate test asserts the
oracle-schema prefix is byte-identical):

- `stats` — degree distribution (fan-in / fan-out / total:
  min, max, mean) and directed density E / (V·(V−1)),
  aggregated by the host from Rul-computed values.
- `complexity` — the Big O cost model (time + space) of every
  report block, as data, so ARCADE consumers see the cost
  next to the numbers.
- `provenance` — which engine produced each block; SCC and
  self-loops are honestly labelled `rust-oracle (gap)`.

### Bottleneck analysis (the quadratic, quantified)

The kernel's one-scalar-per-program shape means every
per-group count is a full column scan. Measured on the
dogfood graph (this repo, release build of
`examples/arcade_report_rul.rs`, 2026-12-10): V = 925,
E = 3,059, M = 13 modules.

- The Rul metrics took **420 ms** vs the oracle's **0.99 ms**
  (~420× slower wall-clock at this size — per-run
  assemble/verify/execute overhead dominates: rul re-verifies
  inside every execute, the known F8 finding), across
  **9,767 program runs** and **29,849,511 row-visits**.
- Fan block alone: (2 totals + 2·K per-kind) runs per node =
  10·V runs × E rows ≈ **28.3M row-visits** = 10·V·E. One
  direction's totals are V·E = 2,829,575 row-visits.
- Coupling: M·(M−1) = 156 pair runs (+ per-kind runs for
  non-zero pairs) ≈ 1.5M row-visits here, O(M²·K·E) worst.
- Where it breaks: at V = 100,000 nodes / E = 1,000,000 edges
  (a mid-size monorepo), the fan block is 10·V·E = **10¹²
  row-visits** — hours at the measured ~71M row-visits/s, and
  ~8 TB of f64 column traffic at the pure-scan floor. The
  per-group Rul port is correct and gated, but it does NOT
  scale past small repos; the wall-clock on today's dogfood
  graph must not be read as evidence otherwise.
- Nearest is the exception: O(V·D) work, the same as the
  oracle's brute force (one-time assembly, programs reused).
- BFS expand is worse than the metrics: O(H·F·V·E) — fine
  for the fixture and 1-hop dogfood checks, not viable for
  multi-hop expansion on large graphs.

**The proper fix is a language gap, not a host optimisation:**
a single-pass group-by / count-per-group primitive (one scan
producing a vector of per-group counts) would make fan-in/out
O(E + V) and coupling O(E + M²). It is not expressible today —
the kernel has no group-by node, which is exactly why
`rulite-rul` already classifies `GroupMulti` / `CountDistinct`
/ `TextGroupBy` frame shapes as glue-only. Per the upstream
steer (Tymon, rul-lang/rul Discussion #68: language
extensions go RFC-first), this goes upstream as an RFC, not
as a silent Rust workaround:
https://github.com/rul-lang/rul/discussions/68

### Gap list (upstream, concrete)

- **G1 — group-by / count-per-group.** Wanted: one program
  that scans (group, value) columns once and outputs the
  per-group count vector (a `ColumnF64` output shape already
  exists). Today: O(V·E) per-group scalar runs. RFC-first per
  Discussion #68. **Status 2026-12-10 (#108 P2c): PARTIALLY
  CLOSED downstream.** RFC posted as Discussion #78. The
  program-level gap stands (at the pinned rul rev the CAS
  catalog has no opcode / assembler syntax / executor dispatch,
  and the FFI declaration route is barred by our own CAP_NONE
  gate), BUT the metrics path now uses rul's existing CAS
  builtin `std::group_by_bucket_sum_i64` directly from the
  host for every count family whose keys are dense
  (≤ 65,536 groups): `build_report_rul_fast` = grouped path
  with automatic fallback to the per-group programs. Measured
  on the same dogfood graph (925 / 3,059): **1.63 ms, 8
  passes, 22,338 row-visits** vs 295 ms / 9,767 runs /
  29.85M row-visits per-group in the same session — the
  report is byte-identical (gate test
  `grouped_report_exact_and_cheap`). Honest limits: the
  intrinsic is a host-side stdlib call, not a verified
  program — the RFC remains the proper fix; bucket-modulo
  semantics are exact only under the checked dense-key
  precondition; > 65,536 groups (e.g. fan families past
  16,384 nodes) fall back to the slow path. BFS expand still
  uses per-group programs (its keys are frontier-dependent,
  not a static grouping). Design + evidence:
  `docs/rfc_group_by_prototype.md`.
- **G2 — graph traversal / transitive closure.** Wanted: a
  reachability primitive so SCC (and multi-hop expansion
  without the O(F·V·E) blow-up) can be Rul programs. Today:
  SCC is oracle-carried; expansion is host-driven count
  programs.
- **G3 — reduction-order determinism.** The Tier-2
  `ReduceSum` association is not the sequential order and is
  not documented: measured on a ~930-node dogfood probe,
  dot products matched the oracle's sequential f64 sum on
  every row, but squared-norm sums diverged on ~1/3 of rows
  and final cosine distances on ~2% of rows (observed deltas
  ≤ 1 ulp; top-k rows and order unaffected on the standard
  query: cosine top-5 distances 4/5 bit-exact, L2² top-5
  5/5). Integer counts are unaffected (exact in f64). Wanted:
  a documented reduction order, or a sequential-association
  reduce mode, so bit-exact parity with a sequential
  reference is a guarantee rather than data-dependent luck.
- **G4 — scalar element access / integer scalar compute on
  the columnar path.** The FNV-1a failure above: no way to
  load one element of a column arena as a scalar, or to run
  the scalar i64 op family over arena data, on Tier-2. This
  blocks hashing (and any per-element integer recurrence)
  from being a Rul program over snapshot data.

### What remains host glue, and why (unchanged from #104)

Ingest text parsing and tokenisation (IO), the module-of-path
string rule (shared with the oracle), column extraction,
program assembly, scalar collection, sort/top-k, BFS level
driving, the instability/cosine scalar assembly, and JSON
presentation. Embeddings are computed at ingest by the host
(gap G4); SCC is computed by the oracle (gap G2) and labelled
as such in every report.

## Addendum 2026-12-10 (#108 P5): scale findings

Measured with `examples/scale_bench.rs` (synthetic seeded
trees; full table in `docs/benchmarks.md`):

- Full report JSON is 2.51 MB at 10,200 nodes and 25.41 MB
  at 102,000 — too large for an MCP text payload. A summary
  mode (`report_summary_json_rul`, MCP `mode="summary"`)
  ships: headline blocks + top-50 fans, 20.5 KB at 10k.
- The grouped counting path (P2c) is exact up to 16,384
  nodes; above that the fan per-kind family exceeds the
  intrinsic's 65,536-group cap and the report falls back to
  per-group programs. RFC #78's segmented reduction is the
  fix; the ceiling is checked, never silent.
- BFS over Rul count programs (expand / blast radius)
  remains gap G2 with hard numbers now: one hop at 10k
  nodes = 1.02e9 row-visits (3.7 s); blast radius 18.0 s vs
  1.85 ms for the adjacency path. A traversal primitive is
  the single highest-leverage upstream ask after group-by.
