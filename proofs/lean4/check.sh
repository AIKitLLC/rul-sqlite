#!/usr/bin/env bash
# Offline Lean 4 verification script for proofs/lean4/.
# - Always runs the static forbidden-token guard (fails non-zero if any
#   sorry / sorryAx / admit / axiom / native_decide / partial / unsafe /
#   implemented_by / extern / opaque token appears in *.lean code after
#   stripping `--` line comments, nested `/- ... -/` block comments, and
#   string literals).
# - Runs `lake build` (or `lean RuliteProofs.lean`) when installed.
# - Cleanly prints [SKIP] and exits 0 if lean/lake are absent on the host.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

shopt -s nullglob
LEAN_FILES=(./*.lean)
if [ "${#LEAN_FILES[@]}" -eq 0 ]; then
  echo "[FAIL] No *.lean files found in $SCRIPT_DIR" >&2
  exit 1
fi

echo "[check] Scanning proofs/lean4/*.lean for forbidden proof/escape tokens..."
FORBIDDEN_TOKENS='sorry|sorryAx|admit|axiom|native_decide|partial|unsafe|implemented_by|extern|opaque'
MATCHES="$(
  awk -v pat="(^|[^A-Za-z0-9_'])($FORBIDDEN_TOKENS)([^A-Za-z0-9_']|$)" '
    FNR == 1 {
      block_depth = 0
      in_str = 0
    }
    {
      line = $0
      out = ""
      n = length(line)
      i = 1
      while (i <= n) {
        c = substr(line, i, 1)
        c2 = (i < n) ? substr(line, i, 2) : ""
        if (block_depth > 0) {
          if (c2 == "/-") {
            block_depth++
            i += 2
          } else if (c2 == "-/") {
            block_depth--
            i += 2
          } else {
            i++
          }
        } else if (in_str) {
          if (c == "\\" && i < n) {
            i += 2
          } else if (c == "\"") {
            in_str = 0
            out = out " "
            i++
          } else {
            i++
          }
        } else {
          if (c2 == "--") {
            break
          } else if (c2 == "/-") {
            block_depth = 1
            out = out " "
            i += 2
          } else if (c == "\"") {
            in_str = 1
            out = out " "
            i++
          } else {
            out = out c
            i++
          }
        }
      }
      if (out ~ pat) {
        printf "%s:%d:%s\n", FILENAME, FNR, $0
      }
    }
  ' "${LEAN_FILES[@]}"
)"
if [ -n "$MATCHES" ]; then
  printf "%s\n" "$MATCHES"
  echo "[FAIL] Forbidden token found in proofs/lean4/*.lean" >&2
  exit 1
fi
echo "[PASS] Static guard: 0 sorry, 0 sorryAx, 0 admit, 0 axiom, 0 native_decide, 0 partial, 0 unsafe, 0 implemented_by, 0 extern, 0 opaque tokens."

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
