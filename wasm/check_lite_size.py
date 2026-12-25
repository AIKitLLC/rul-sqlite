"""Check the rul-sqlite-wasm-lite module with a reproducible offline gzip-9 measurement."""
import argparse
import gzip
from pathlib import Path

# Issue #419 target was <50 KiB raw (51,200 B) / <20 KiB gzip-9 (20,480 B).
# Measured initial build is 2,801 B raw / 2,188 B gzip-9, so the ratchet is
# tightened to 8 KiB raw / 4 KiB gzip-9 while leaving ~2x-3x headroom.
RAW_LIMIT = 8_192
GZIP_LIMIT = 4_096


def check(data):
    if not data.startswith(b"\0asm\x01\0\0\0"):
        raise ValueError("expected a WebAssembly v1 module")
    raw = len(data)
    packed = len(gzip.compress(data, compresslevel=9, mtime=0))
    print(f"WebAssembly lite bytes: raw {raw}/{RAW_LIMIT}, gzip -9 {packed}/{GZIP_LIMIT}")
    failures = []
    if raw > RAW_LIMIT:
        failures.append(f"raw exceeds budget by {raw - RAW_LIMIT} bytes")
    if packed > GZIP_LIMIT:
        failures.append(f"gzip exceeds budget by {packed - GZIP_LIMIT} bytes")
    if failures:
        raise ValueError(", ".join(failures))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("module", type=Path)
    try:
        check(parser.parse_args().module.read_bytes())
    except (OSError, ValueError) as exc:
        raise SystemExit(str(exc)) from exc
