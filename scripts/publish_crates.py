#!/usr/bin/env python3
"""Ordered crates.io release helper for the rul-sqlite workspace.

Defaults to dry-run (`cargo package --locked --list` / plan display).
Pass `--execute` ONLY when ready to actually publish to crates.io.
"""
from __future__ import annotations

import argparse
import subprocess
import sys

# Strictly ordered by workspace dependency layers (see ./xtask check-dag).
READY_WAVES: list[tuple[str, list[str]]] = [
    ("Wave 0 (leaf, no internal deps)", ["rulite-columns", "rulite-frames", "rulite-kernels"]),
    ("Wave 1 (depends on Wave 0)", ["rulite-index", "rulite-sql", "rulite-store", "rulite-test-xray"]),
    ("Wave 2 (depends on Wave 0+1)", ["rulite-interchange"]),
]

# Blocked until `rul` is published to crates.io (currently a git dependency).
BLOCKED_BY_RUL: list[str] = [
    "rulite-rul",
    "rulite-codegraph",
    "rulite-engine",
    "rulite-vec",
    "rulite-bench",
    "rulite-mcp",
]


def run(cmd: list[str]) -> None:
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--execute",
        action="store_true",
        help="Actually run `cargo publish` for Waves 0-2 (requires crates.io login).",
    )
    parser.add_argument(
        "--verify-wave0",
        action="store_true",
        help="Run full `cargo package --locked` build verification for Wave 0 crates.",
    )
    parser.add_argument(
        "--allow-dirty",
        action="store_true",
        help="Pass --allow-dirty during local packaging checks.",
    )
    args = parser.parse_args()

    extra = ["--allow-dirty"] if args.allow_dirty else []

    run([sys.executable, "./xtask", "check-dag"])

    for label, crates in READY_WAVES:
        print(f"\n=== {label} ===")
        for crate in crates:
            if args.execute:
                run(["cargo", "publish", "--locked", "-p", crate, *extra])
            elif args.verify_wave0 and label.startswith("Wave 0"):
                run(["cargo", "package", "--locked", "-p", crate, *extra])
            else:
                # Waves 1-2 reference Wave 0/1 crates by version, which only exist
                # in crates.io after Wave 0 is published; use `--list` in dry-run.
                run(["cargo", "package", "--locked", "--list", "-p", crate, *extra])

    print("\n=== Blocked until `rul` is published to crates.io ===")
    for crate in BLOCKED_BY_RUL:
        print(f"  - {crate}")

    if not args.execute:
        print("\nDry-run complete. Re-run with `--execute` to publish Waves 0-2 to crates.io.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
