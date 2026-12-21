#!/usr/bin/env bash
# One-command installer & self-updater for the Rulite Codegraph Sidecar plugin
# Usage:
#   ./install.sh                  # Install plugin into ~/.gemini/config/plugins/rulite-codegraph
#   ./install.sh --print-mcp-json # Print portable MCP config snippet for Claude Code / Cursor / aikit-bridge
#   ./install.sh --check          # Check installed rulite-mcp SHA vs origin/main (exit 0 current, 2 update available)
#   ./install.sh --upgrade        # Fetch latest main, incremental release rebuild, atomic swap, and re-sync plugin
#   ./install.sh --force          # Force rebuild + plugin re-sync even if SHA already matches
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_URL="${RULITE_REPO_URL:-https://github.com/AIKitLLC/rul-sqlite.git}"
BRANCH="${RULITE_BRANCH:-main}"
CACHE_DIR="${RULITE_CACHE_DIR:-$HOME/.cache/rul-sqlite-src}"
BIN_DIR="${RULITE_BIN_DIR:-$HOME/.local/bin}"
BIN_PATH="$BIN_DIR/rulite-mcp"
REV_FILE="$BIN_DIR/.rulite-mcp-rev"

MODE="install"
case "${1:-}" in
  "" ) ;;
  --print-mcp-json) MODE="print-mcp-json" ;;
  --check) MODE="check" ;;
  --upgrade) MODE="upgrade" ;;
  --force) MODE="force" ;;
  -h|--help)
    sed -n '2,8p' "$0"
    exit 0
    ;;
  *)
    echo "Unknown flag: $1 (expected --print-mcp-json, --check, --upgrade, --force, or --help)" >&2
    exit 1
    ;;
esac

if [[ "$MODE" == "check" || "$MODE" == "upgrade" || "$MODE" == "force" ]]; then
  REMOTE_SHA="$(git ls-remote "$REPO_URL" "refs/heads/$BRANCH" | awk '{print $1}')"
  if [[ -z "$REMOTE_SHA" ]]; then
    echo "ERROR: failed to resolve refs/heads/$BRANCH from $REPO_URL" >&2
    exit 1
  fi
  LOCAL_SHA=""
  if [[ -f "$REV_FILE" ]]; then
    LOCAL_SHA="$(awk '{print $1}' "$REV_FILE")"
  fi
  if [[ "$MODE" == "check" ]]; then
    echo "local : ${LOCAL_SHA:-unknown} ($BIN_PATH)"
    echo "remote: $REMOTE_SHA ($REPO_URL#$BRANCH)"
    if [[ "$LOCAL_SHA" == "$REMOTE_SHA" && -x "$BIN_PATH" ]]; then
      echo "status: up-to-date"
      exit 0
    else
      echo "status: update-available"
      exit 2
    fi
  fi
  if [[ "$MODE" != "force" && "$LOCAL_SHA" == "$REMOTE_SHA" && -x "$BIN_PATH" ]]; then
    echo "rulite-mcp is already at latest $BRANCH (${REMOTE_SHA:0:8}). Use --force to rebuild."
    exit 0
  fi
  mkdir -p "$(dirname "$CACHE_DIR")" "$BIN_DIR"
  if [[ -d "$CACHE_DIR/.git" ]]; then
    git -C "$CACHE_DIR" fetch origin "$BRANCH" --depth=1
    git -C "$CACHE_DIR" reset --hard "origin/$BRANCH"
  else
    git clone --depth=1 --branch "$BRANCH" "$REPO_URL" "$CACHE_DIR"
  fi
  HEAD_SHA="$(git -C "$CACHE_DIR" rev-parse HEAD)"
  HEAD_DATE="$(git -C "$CACHE_DIR" log -1 --format='%cI')"
  HEAD_MSG="$(git -C "$CACHE_DIR" log -1 --format='%s')"
  echo "Building rulite-mcp @ ${HEAD_SHA:0:8} ($HEAD_MSG)..."
  cargo build --manifest-path "$CACHE_DIR/Cargo.toml" --locked --release -p rulite-mcp --bin rulite-mcp
  cp "$CACHE_DIR/target/release/rulite-mcp" "$BIN_DIR/.rulite-mcp.new"
  chmod +x "$BIN_DIR/.rulite-mcp.new"
  mv -f "$BIN_DIR/.rulite-mcp.new" "$BIN_PATH"
  printf '%s %s\n' "$HEAD_SHA" "$HEAD_DATE" > "$REV_FILE"
  SCRIPT_DIR="$CACHE_DIR/integrations/rulite-codegraph-plugin"
  RULITE_MCP_BIN="$BIN_PATH"
  echo "Upgraded rulite-mcp -> ${HEAD_SHA:0:8} ($HEAD_DATE)"
fi

RULITE_BIN="${RULITE_MCP_BIN:-}"

if [[ -z "$RULITE_BIN" ]]; then
  if [[ -x "$BIN_PATH" ]]; then
    RULITE_BIN="$BIN_PATH"
  elif command -v rulite-mcp >/dev/null 2>&1; then
    RULITE_BIN="$(command -v rulite-mcp)"
  else
    RULITE_BIN="rulite-mcp"
    echo "WARN: rulite-mcp not found in ~/.local/bin or PATH." >&2
    echo "Run ./install.sh --upgrade to build from source, or download from: https://github.com/AIKitLLC/rul-sqlite/actions/workflows/packages.yml" >&2
  fi
fi

if [[ "$MODE" == "print-mcp-json" ]]; then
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
cp "$SCRIPT_DIR/best-practices.template.json" "$TARGET_DIR/best-practices.template.json"

BP_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/rulite-mcp"
BP_FILE="$BP_DIR/best-practices.json"
mkdir -p "$BP_DIR"
if [[ ! -f "$BP_FILE" ]]; then
  cp "$SCRIPT_DIR/best-practices.template.json" "$BP_FILE"
  echo "Initialized external best-practices overlay -> $BP_FILE"
else
  echo "Preserved existing external best-practices overlay -> $BP_FILE"
fi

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
