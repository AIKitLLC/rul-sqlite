"""Check the packaged web module with a reproducible, offline gzip measurement."""
import argparse
import gzip
from pathlib import Path

RAW_LIMIT = 419_000
GZIP_LIMIT = 133_000


def check(data):
    if not data.startswith(b"\0asm\x01\0\0\0"):
        raise ValueError("expected a WebAssembly v1 module")
    raw = len(data)
    packed = len(gzip.compress(data, compresslevel=9, mtime=0))
    print(f"WebAssembly bytes: raw {raw}/{RAW_LIMIT}, gzip -9 {packed}/{GZIP_LIMIT}")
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
