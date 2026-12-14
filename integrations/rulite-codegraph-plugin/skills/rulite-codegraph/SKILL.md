---
name: rulite-codegraph
description: Use the persistent rulite-codegraph-mcp sidecar (AIKitLLC/rul-sqlite) for sub-second TypeScript/Rust/JVM codegraph ingestion, ARCADE coupling & SCC cycle reports, base..head PR deltas, semantic+BFS blast radius, and 3-way hybrid doc search. Use before refactoring modules, reviewing architecture, or auditing performance hotspots.
---

# Rulite Codegraph Sidecar (`rulite-codegraph-mcp`)

This skill drives the persistent `rulite-codegraph-mcp` sidecar server (backed by `AIKitLLC/rul-sqlite`). Because the server stays resident in memory, **ingest once per workspace/target and reuse the returned `handle`** so follow-up queries run in **1–26 ms** instead of re-ingesting on every command.

## Optimal Coding & Architecture Workflow

1. **Discover available operations (if needed):**
   - Call `rulite.search` with `{"query": ""}` to list all 14 operations across `core`, `sql`, `vector`, `graph`, and `doc` channels.
2. **Ingest once, query many times (`graph` channel):**
   - Call `rulite.execute` with `op: "graph_ingest"` and `arguments: {"path": "<abs-path-to-src>", "lang": "ts" | "rust" | "jvm"}`.
   - Save the returned `handle` (e.g. `"g1"`). Reuse it across all subsequent calls in the same session.
3. **Architecture & Coupling Audit:**
   - `op: "arcade_report"`, `arguments: {"handle": "g1", "mode": "summary"}` — returns `summary` (`nodes`, `edges`, `scc_count`, `largest_scc_size`), `modules` (afferent/efferent/instability), `coupling`, and `top_fans` in ~1–30 ms.
4. **Impact / Blast Radius Before Editing:**
   - `op: "graph_blast_radius"`, `arguments: {"handle": "g1", "query_text": "<symbol or concept>", "k": 5, "hops": 2}` — returns semantic `seeds` and BFS-reached `nodes`.
   - Resolve node IDs via `op: "graph_lookup"`, `arguments: {"handle": "g1", "id": <number>}` (read `nodes[0]`).
5. **Base..Head Architecture Delta:**
   - Ingest both `base` and `head` directories (`handle` `"g1"`, `"g2"`), then call `op: "arcade_delta"`, `arguments: {"base": "g1", "head": "g2"}` to inspect added/removed SCC cycles, fan movers, and coupling shifts.
6. **Hybrid Rules / Docs Search (`doc` channel):**
   - Ingest `CLAUDE.md`, `.claude/rules/*.md`, and `HARD-RULES.md` via `op: "doc_ingest"`, then query via `op: "doc_search"` (`mode: "hybrid"` — 3-way RRF combining BM25 + F9 FTS + F2 exact vector).

## Best-Practice Division of Labor (From A/B Benchmark)

- **Use `rulite-codegraph-mcp`** for structural architecture, coupling, SCC cycles, function/type fan-in hubs, semantic+BFS blast radius, and hybrid doc search (saves ~17% total tokens vs manual search scripts).
- **Pair with `rg` / `grep`** for exact literal string matches and exact line numbers when preparing targeted file edits.
- **Avoid cold CLI respawns** when the persistent MCP sidecar is active — reuse the in-memory `handle`!
