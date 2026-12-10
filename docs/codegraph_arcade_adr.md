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

- `rulite-columns` has no standalone reusable dictionary-column
  type usable outside the store/engine frame paths, so
  `rulite-codegraph` keeps its own small dictionaries
  (`kind_dict` / `name_dict` / `path_dict`) following the L1
  dictionary idea. If a shared dictionary type is extracted later,
  this crate should adopt it.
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
