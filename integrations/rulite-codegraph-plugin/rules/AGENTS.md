# Rulite Codegraph Sidecar Rules

- When auditing module architecture, coupling, SCC cycles, high-fan hubs, or refactor blast radius in a TypeScript, Rust, or JVM repository, prefer the persistent `rulite-codegraph-mcp` server (`graph_ingest` once -> reuse `handle` for `arcade_report`, `graph_blast_radius`, `graph_lookup`, `arcade_delta`).
- Never re-ingest the same unchanged directory repeatedly in one session; keep and reuse the returned graph `handle` so queries stay in the 1–26 ms range.
- Combine `rulite-codegraph-mcp` (structural & semantic graph) with `rg` (exact literal line numbers) before making multi-file refactors.
