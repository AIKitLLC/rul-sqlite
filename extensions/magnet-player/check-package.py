#!/usr/bin/env python3
"""Gate checks for the magnet-player extension package.

1. manifest.json parses and is MV3; name/version sane.
2. Every file referenced by the manifest (service worker, icons,
   action icons) and by player.html / player.js (scripts, engine
   assets) exists in the shipped zip.
3. Bundled assets are byte-identical (SHA-256) to the web player's
   shipped copies in docs/.
Exits non-zero on the first failure; prints PASS lines otherwise.
"""
import hashlib
import json
import pathlib
import re
import sys
import zipfile

ROOT = pathlib.Path(__file__).resolve().parent
REPO = ROOT.parent.parent
ZIP = REPO / "docs" / "magnet" / "magnet-player-extension.zip"


def sha(p: pathlib.Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def fail(msg: str) -> None:
    print(f"FAIL: {msg}")
    sys.exit(1)


manifest = json.loads((ROOT / "manifest.json").read_text())
if manifest.get("manifest_version") != 3:
    fail("manifest_version is not 3")
if manifest.get("name") != "Rulite Magnet Player":
    fail("unexpected extension name")
hp = manifest.get("host_permissions", [])
if hp != ["https://aikitllc.github.io/*"]:
    fail(f"host_permissions drifted: {hp}")
print("PASS manifest.json: valid MV3, host_permissions = seed origin only")

referenced = {"manifest.json", manifest["background"]["service_worker"]}
referenced |= set(manifest.get("icons", {}).values())
referenced |= set(manifest.get("action", {}).get("default_icon", {}).values())
bg = (ROOT / "background.js").read_text()
referenced |= set(re.findall(r'getURL\("([^"]+)"\)', bg))
html = (ROOT / "player.html").read_text()
referenced |= {m.lstrip("./") for m in re.findall(r'src="(\./[^"]+)"', html)}
js = (ROOT / "player.js").read_text()
referenced |= {m.lstrip("./") for m in re.findall(r'"(\./engine/[^"]+)"', js)}
referenced |= {m.lstrip("./") for m in re.findall(r'new URL\("(\./engine/[^"]+)"', js)}

if not ZIP.exists():
    fail(f"zip not found: {ZIP} (run build-zip.sh first)")
with zipfile.ZipFile(ZIP) as z:
    names = set(z.namelist())
missing = sorted(r for r in referenced if r not in names)
if missing:
    fail(f"referenced files missing from zip: {missing}")
extra = sorted(n for n in names if n not in referenced and n != "README.md")
if extra:
    fail(f"unexpected files in zip: {extra}")
print(f"PASS zip contents: all {len(referenced)} referenced files present, no extras")

pairs = [
    (ROOT / "blake3.umd.min.js", REPO / "docs" / "magnet" / "blake3.umd.min.js"),
    (ROOT / "engine" / "rul_sqlite_wasm.js", REPO / "docs" / "wasm" / "rul_sqlite_wasm.js"),
    (ROOT / "engine" / "rul_sqlite_wasm_bg.wasm", REPO / "docs" / "wasm" / "rul_sqlite_wasm_bg.wasm"),
]
for a, b in pairs:
    if sha(a) != sha(b):
        fail(f"asset mismatch: {a.relative_to(REPO)} != {b.relative_to(REPO)}")
    print(f"PASS asset identity: {a.relative_to(REPO)} == {b.relative_to(REPO)} ({sha(a)[:16]}…)")

print(f"ALL CHECKS PASS — zip is {ZIP.stat().st_size} B")
