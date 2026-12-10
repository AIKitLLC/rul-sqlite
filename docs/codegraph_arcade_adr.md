# ADR: Code graph on rulite — vector DB support + ARCADE integration

Status: Slice 1 implemented (crate `rulite-codegraph`), issue #92.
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

## What ARCADE consumes (Slice 3)

From the same graph, as a machine-readable report:

- fan-in / fan-out per node and per module,
- the module coupling matrix (aggregated `calls`/`imports` edges
  between modules),
- cycles: strongly connected components over the module graph,
- plus the hybrid query itself for review-time questions
  ("code like X" → blast radius → coupling of what it touches).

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
