# Rulite Codegraph Sidecar Plugin (`integrations/rulite-codegraph-plugin`)

Portable, zero-dependency sidecar plugin bundle wrapping `rulite-mcp` (`AIKitLLC/rul-sqlite`) for **AI Kit Studio**, **Antigravity**, **Claude Code**, **Cursor**, and **`aikit-bridge` Fleet Computers**.

## Why Sidecar?
Controlled A/B benchmarking on `AIKitLLC/lumilink-be` (387-file `organization` module) showed that using `rulite-mcp` for architecture, coupling, SCC cycles, blast radius, and hybrid doc search **cut total LLM token consumption by 17.2% (~126k tokens)** while surfacing function-level fan-in hubs and layer coupling matrices. Running `rulite-mcp` as a **persistent sidecar** keeps the ingested graph handle resident in RAM so follow-up queries execute in **1–26 ms** (eliminating CLI cold-spawn overhead).

## Quick Install

1. Install the `rulite-mcp` binary into `~/.local/bin/rulite-mcp` (or `PATH`) from [portable packages](https://github.com/AIKitLLC/rul-sqlite/actions/workflows/packages.yml) or build from source (`cargo build --release -p rulite-mcp`).
2. Run the installer:

```bash
# Antigravity / AI Kit Studio plugin (auto-discovered, live toggle)
./integrations/rulite-codegraph-plugin/install.sh

# Claude Code / Cursor / aikit-bridge (.mcp.json snippet)
./integrations/rulite-codegraph-plugin/install.sh --print-mcp-json
```

## Bundle Contents
- `plugin.json` — Plugin manifest (`name: "rulite-codegraph"`)
- `mcp_config.json` — Persistent `rulite-codegraph-mcp` stdio server entry
- `skills/rulite-codegraph/SKILL.md` — Agent workflow (1× `graph_ingest` → reuse handle → `arcade_report`, `graph_blast_radius`, `arcade_delta`, `doc_search`)
- `rules/AGENTS.md` — Always-on routing rules while enabled
- `install.sh` — One-command installer & `.mcp.json` exporter
