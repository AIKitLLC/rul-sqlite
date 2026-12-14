#!/usr/bin/env bash
# One-command installer for the Rulite Codegraph Sidecar plugin
# Usage:
#   ./install.sh                  # Install into ~/.gemini/config/plugins/rulite-codegraph (Antigravity / AI Kit Studio)
#   ./install.sh --print-mcp-json # Print portable MCP config snippet for Claude Code / Cursor / aikit-bridge
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RULITE_BIN="${RULITE_MCP_BIN:-}"

if [[ -z "$RULITE_BIN" ]]; then
  if [[ -x "$HOME/.local/bin/rulite-mcp" ]]; then
    RULITE_BIN="$HOME/.local/bin/rulite-mcp"
  elif command -v rulite-mcp >/dev/null 2>&1; then
    RULITE_BIN="$(command -v rulite-mcp)"
  else
    RULITE_BIN="rulite-mcp"
    echo "WARN: rulite-mcp not found in ~/.local/bin or PATH." >&2
    echo "Download a portable package from: https://github.com/AIKitLLC/rul-sqlite/actions/workflows/packages.yml" >&2
  fi
fi

if [[ "${1:-}" == "--print-mcp-json" ]]; then
  cat <<JSON
{
  "mcpServers": {
    "rulite-codegraph-mcp": {
      "command": "$RULITE_BIN",
      "args": []
    }
  }
}
JSON
  exit 0
fi

TARGET_DIR="${AGY_PLUGINS_DIR:-$HOME/.gemini/config/plugins}/rulite-codegraph"
mkdir -p "$TARGET_DIR/skills/rulite-codegraph" "$TARGET_DIR/rules"

cp "$SCRIPT_DIR/plugin.json" "$TARGET_DIR/plugin.json"
cp "$SCRIPT_DIR/README.md" "$TARGET_DIR/README.md"
cp "$SCRIPT_DIR/skills/rulite-codegraph/SKILL.md" "$TARGET_DIR/skills/rulite-codegraph/SKILL.md"
cp "$SCRIPT_DIR/rules/AGENTS.md" "$TARGET_DIR/rules/AGENTS.md"

cat > "$TARGET_DIR/mcp_config.json" <<JSON
{
  "mcpServers": {
    "rulite-codegraph-mcp": {
      "command": "$RULITE_BIN",
      "args": []
    }
  }
}
JSON

echo "Installed rulite-codegraph sidecar plugin -> $TARGET_DIR"
echo "MCP binary: $RULITE_BIN"
echo "Antigravity loads plugins automatically; skills & MCP tools are active on the next turn."
