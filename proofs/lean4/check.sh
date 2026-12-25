#!/usr/bin/env bash
# Offline Lean 4 verification script for proofs/lean4/.
# - Always runs the static forbidden-token guard (fails non-zero if any
#   sorry / sorryAx / admit / axiom token appears in *.lean).
# - Runs `lake build` (or `lean RuliteProofs.lean`) when installed.
# - Cleanly prints [SKIP] and exits 0 if lean/lake are absent on the host.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

echo "[check] Scanning proofs/lean4/*.lean for forbidden proof placeholders..."
FORBIDDEN_REGEX='\b(sorry|sorryAx|admit|axiom)\b'
if grep -En "$FORBIDDEN_REGEX" ./*.lean; then
  echo "[FAIL] Forbidden token found in proofs/lean4/*.lean" >&2
  exit 1
fi
echo "[PASS] Static guard: 0 sorry, 0 sorryAx, 0 admit, 0 axiom tokens."

if command -v lake >/dev/null 2>&1; then
  echo "[check] Running lake build..."
  lake build
  echo "[PASS] Lean 4 kernel typecheck succeeded via lake."
elif command -v lean >/dev/null 2>&1; then
  echo "[check] lake not found; running lean RuliteProofs.lean..."
  lean RuliteProofs.lean
  echo "[PASS] Lean 4 kernel typecheck succeeded via lean."
else
  echo "[SKIP] lean/lake not found on host; Lean 4 kernel typechecking was NOT executed locally."
  echo "[SKIP] Install elan (https://github.com/leanprover/elan) and re-run: bash proofs/lean4/check.sh"
fi
