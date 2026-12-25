---
name: rulite-codegraph
description: Use the persistent rulite-codegraph-mcp sidecar (AIKitLLC/rul-sqlite v0.2.0+) for sub-second Rust/TypeScript/JVM/C/C++/PHP/SCIP codegraph ingestion, ARCADE coupling & SCC cycle reports, base..head PR deltas, semantic+BFS blast radius, and 3-way hybrid doc search. Use before refactoring modules, reviewing architecture, or auditing performance hotspots.
---

# Rulite Codegraph Sidecar (`rulite-codegraph-mcp`)

This skill drives the persistent `rulite-codegraph-mcp` sidecar server (backed by `AIKitLLC/rul-sqlite`). Because the server stays resident in memory, **ingest once per workspace/target and reuse the returned `handle`** so follow-up queries run in **1–26 ms** instead of re-ingesting on every command.

## Optimal Coding & Architecture Workflow

1. **Discover available operations (if needed):**
   - Call `rulite.search` with `{"query": ""}` to list all operations across the `core`, `sql`, `vector`, `graph`, and `doc` channels.
2. **Ingest once, query many times (`graph` channel):**
   - Single repo: `op: "graph_ingest"` with `{"path": "<abs-path-to-src>", "lang": "auto"}` (auto-detects Rust/TS/JVM/Python/Go/C/C++/PHP/Alien and automatically overlays top-level `index.scip` / `.scip/*.scip` compiler-verified edges when present).
   - Optional compiler-exact TS/JS `.scip` via Bun (no Node required): `scripts/codegraph/gen_scip_ts.sh --low-memory <abs-path-to-repo>` (uses `bun x` when Node is present for fastest wall-clock, automatically switches to `bun x --bun` when Node is absent or `--bun` is passed, and falls back to `npx` only if `bun` is absent).
   - Multi-repo workspace: `op: "graph_federate"` with `{"manifest_path": "<abs-path>/rulite-codegraph.json"}` to load persisted compressed stores / `.scip` indexes across repos into one handle with cross-repo symbol links (100% local/offline, `<30 MiB` RSS).
   - Persist / refresh: `op: "graph_save"` writes compressed `.cvec`/`.ccol` store v3 via atomic multi-generation swap; reload cold in ~5 ms via `op: "graph_load"`.
   - Save the returned `handle` (e.g. `"g1"`). Reuse it across all subsequent calls in the same session.
3. **Preferred Single-Call Exploration (`graph_explore`):**
   - **Default to `op: "graph_explore"`** (`{"handle": "g1", "query": "<symbol, path, or task>", "depth": 2, "budget_bytes": 8192}`) instead of chaining `graph_lookup` + `graph_expand` + `arcade_report`: returns ranked matches (exact/prefix/path/IDF+semantic), callers & callees with edge kinds, 2-hop blast preview, complexity, and SCC risk in **1 round-trip** (sub-millisecond, about `-93%` wire tokens vs the 3-call chain, counting text and `structuredContent`).
   - **Dependency bump / removal / replacement:** `op: "graph_dep_impact"`, `arguments: {"handle": "g1", "name": "<package>", "hops": 2}` — exact `direct` lines (`path`, `line`, `text`) plus `dependents` (upstream files reaching them, with `hops`) and a per-`modules` rollup. Use this, not `graph_blast_radius`, for external packages: they are not graph nodes, so semantic seeds miss them.
4. **Architecture, Coupling & Hotspot Audit:**
   - `op: "arcade_report"`, `arguments: {"handle": "g1", "mode": "summary"}` — **always pass `"mode": "summary"`** for routine audits. Returns `summary` (`nodes`, `edges`, `scc_count`, `largest_scc_size`), `modules`, `coupling`, `top_fans`, and `perf_hotspots`.
   - `op: "graph_hotspots"` filters functions by `min_cyclomatic`, `min_loop_depth`, `min_fan_in`, `in_scc_only`.
5. **Base..Head Architecture Delta:**
   - Ingest both `base` and `head` directories (`handle` `"g1"`, `"g2"`), then call `op: "arcade_delta"`, `arguments: {"base": "g1", "head": "g2"}` to inspect added/removed SCC cycles, fan movers, `complexity_movers`, and coupling shifts.
6. **Hybrid Rules / Docs Search (`doc` channel):**
   - Ingest `CLAUDE.md`, `.claude/rules/*.md`, and `HARD-RULES.md` via `op: "doc_ingest"`, then query via `op: "doc_search"` (`mode: "hybrid"` — 3-way RRF combining BM25 + F9 FTS + F2 exact vector).
7. **Vitals Best Practices & Continuous Learning Overlay (`bp_*` in `doc` channel):**
   - `rulite-mcp` embeds **15 built-in 20-vital 7-axis best practices** (`V01`–`V20`, `L1`–`L4`, `Arch`/`Goals`/`SKY`/`Gates`/`Rules`/`Sec`/`WHY`) and merges them with an **external user-editable JSON overlay** (default `~/.config/rulite-mcp/best-practices.json`, override via `--best-practices <path>` or `RULITE_BEST_PRACTICES`).
   - Query: `op: "bp_search"` with optional `query`, `level`, `axis`, `vital_id`, `tags`, `source` (`builtin|user|override`), `mode` (`hybrid|bm25|fts_all|fts_any|vector`). Hot-reloads automatically when the overlay file changes on disk.
   - Learn / extend: `op: "bp_upsert"` adds custom user rules, partially overrides built-ins (preserving unset fields), toggles `disabled`, or increments `applied_delta` / `success_delta` outcome counters — persisted atomically with fail-closed safety filtering (rejects gate-weakening or destructive rules).
   - Inspect / init template: `op: "bp_template"` with `{"init": true}` creates the clean starter overlay if absent without overwriting existing user changes.

## Best-Practice Division of Labor (From A/B Benchmark)

- **Use `rulite-codegraph-mcp`** for structural architecture, coupling, SCC cycles, function/type fan-in hubs, semantic+BFS blast radius, and hybrid doc search (saves ~17% total tokens vs manual search scripts).
- **Pair with `rg` / `grep`** for exact literal string matches and exact line numbers when preparing targeted file edits.
- **Avoid cold CLI respawns** when the persistent MCP sidecar is active — reuse the in-memory `handle`!

## Version & Upgrade Hygiene

- Check the active binary version via `~/.local/bin/rulite-mcp --version` (e.g. `rulite-mcp 0.2.0+<sha> (rul ecb786e2)`).
- Self-update cleanly from `AIKitLLC/rul-sqlite/main` via `~/.local/bin/rulite-upgrade` (supports `--check` and `--force`).
- When contributing to `AIKitLLC/rul-sqlite` locally on macOS, work in a clean cache clone (`~/.cache/rul-sqlite-src`) rather than dirty user branches, and run `~/.local/bin/python3.12 scripts/check --guards-only` (system `python3` may lack Python 3.12 syntax).
