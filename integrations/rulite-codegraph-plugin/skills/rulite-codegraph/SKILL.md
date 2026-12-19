---
name: rulite-codegraph
description: Use the persistent rulite-codegraph-mcp sidecar (AIKitLLC/rul-sqlite v0.2.0+) for sub-second Rust/TypeScript/JVM/C/C++/PHP/SCIP codegraph ingestion, ARCADE coupling & SCC cycle reports, base..head PR deltas, semantic+BFS blast radius, and 3-way hybrid doc search. Use before refactoring modules, reviewing architecture, or auditing performance hotspots.
---

# Rulite Codegraph Sidecar (`rulite-codegraph-mcp`)

This skill drives the persistent `rulite-codegraph-mcp` sidecar server (backed by `AIKitLLC/rul-sqlite`). Because the server stays resident in memory, **ingest once per workspace/target and reuse the returned `handle`** so follow-up queries run in **1–26 ms** instead of re-ingesting on every command.

## Optimal Coding & Architecture Workflow

1. **Discover available operations (if needed):**
   - Call `rulite.search` with `{"query": ""}` to list every operation across the `core`, `sql`, `vector`, `graph`, and `doc` channels.
2. **Ingest once, query many times (`graph` channel):**
   - Call `rulite.execute` with `op: "graph_ingest"` and `arguments: {"path": "<abs-path-to-src>", "lang": "rust" | "ts" | "jvm" | "c" | "cpp" | "php" | "scip"}`.
   - `ts` uses pure-Rust WASM-safe `oxc_parser` AST; `scip` ingests compiler-exact `.scip` indexes; all frontends emit 1-based declaration `line` numbers in `node_json`.
   - Save the returned `handle` (e.g. `"g1"`). Reuse it across all subsequent calls in the same session.
3. **Architecture & Coupling Audit:**
   - `op: "arcade_report"`, `arguments: {"handle": "g1", "mode": "summary"}` — **always pass `"mode": "summary"`** for routine audits (12–21 ms on 20k+ nodes; omitting it streams full multi-megabyte node JSON over stdio). Returns `summary` (`nodes`, `edges`, `scc_count`, `largest_scc_size`), `modules` (afferent/efferent/instability), `coupling`, and `top_fans`.
4. **Impact / Blast Radius Before Editing:**
   - `op: "graph_blast_radius"`, `arguments: {"handle": "g1", "query_text": "<symbol or concept>", "k": 5, "hops": 2}` — returns semantic `seeds` and BFS-reached `nodes`.
   - Resolve node IDs via `op: "graph_lookup"`, `arguments: {"handle": "g1", "id": <number>}` (read `nodes[0]`).
   - **Dependency bump / removal / replacement:** `op: "graph_dep_impact"`, `arguments: {"handle": "g1", "name": "<package>", "hops": 2}` — exact `direct` lines (`path`, `line`, `text`) plus `dependents` (upstream files reaching them, with `hops`) and a per-`modules` rollup. Use this, not `graph_blast_radius`, for external packages: they are not graph nodes, so semantic seeds miss them.
5. **Base..Head Architecture Delta:**
   - Ingest both `base` and `head` directories (`handle` `"g1"`, `"g2"`), then call `op: "arcade_delta"`, `arguments: {"base": "g1", "head": "g2"}` to inspect added/removed SCC cycles, fan movers, and coupling shifts.
6. **Hybrid Rules / Docs Search (`doc` channel):**
   - Ingest `CLAUDE.md`, `.claude/rules/*.md`, and `HARD-RULES.md` via `op: "doc_ingest"`, then query via `op: "doc_search"` (`mode: "hybrid"` — 3-way RRF combining BM25 + F9 FTS + F2 exact vector).

## Best-Practice Division of Labor (From A/B Benchmark)

- **Use `rulite-codegraph-mcp`** for structural architecture, coupling, SCC cycles, function/type fan-in hubs, semantic+BFS blast radius, and hybrid doc search (saves ~17% total tokens vs manual search scripts).
- **Pair with `rg` / `grep`** for exact literal string matches and exact line numbers when preparing targeted file edits.
- **Avoid cold CLI respawns** when the persistent MCP sidecar is active — reuse the in-memory `handle`!

## Version & Upgrade Hygiene

- Check the active binary version via `~/.local/bin/rulite-mcp --version` (e.g. `rulite-mcp 0.2.0+<sha> (rul ecb786e2)`).
- Self-update cleanly from `AIKitLLC/rul-sqlite/main` via `~/.local/bin/rulite-upgrade` (supports `--check` and `--force`).
- When contributing to `AIKitLLC/rul-sqlite` locally on macOS, work in a clean cache clone (`~/.cache/rul-sqlite-src`) rather than dirty user branches, and run `~/.local/bin/python3.12 scripts/check --guards-only` (system `python3` may lack Python 3.12 syntax).
