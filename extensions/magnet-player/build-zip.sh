#!/bin/sh
# Build the distributable extension zip and place it where Pages serves
# it: docs/magnet/magnet-player-extension.zip
set -eu
cd "$(dirname "$0")"
OUT="../../docs/magnet/magnet-player-extension.zip"
rm -f "$OUT"
python3 - "$OUT" <<'PYEOF'
import sys, zipfile, pathlib
out = sys.argv[1]
files = [
    "manifest.json", "background.js", "player.html", "player.js",
    "blake3.umd.min.js", "README.md",
    "engine/rul_sqlite_wasm.js", "engine/rul_sqlite_wasm_bg.wasm",
    "icons/icon16.png", "icons/icon32.png", "icons/icon48.png", "icons/icon128.png",
]
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
    for f in files:
        z.write(pathlib.Path(f), f)
print(f"wrote {out} ({pathlib.Path(out).stat().st_size} B, {len(files)} files)")
PYEOF
