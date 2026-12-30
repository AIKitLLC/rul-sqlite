#!/usr/bin/env python3
"""Ordered, idempotent crates.io release helper for the rul-sqlite workspace.

Defaults to dry-run (`cargo package --locked --list` / plan display).
Pass `--execute` ONLY when ready to actually publish to crates.io.
"""
from __future__ import annotations

import argparse
import json
import pathlib
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent

# Strictly ordered by workspace non-dev dependency layers (verified against
# `cargo metadata` at runtime). Note: the 4 internal `[dev-dependencies]`
# (`bench->interchange`, `rul-adapter->kernels`, `store->index`, `vec->kernels`)
# intentionally remain path-only so Cargo strips them on publish and Wave 1
# (`rulite-index`, `rulite-store`) stays decoupled.
READY_WAVES: list[tuple[str, list[str]]] = [
    ("Wave 0 (leaf, no internal deps)", ["rulite-columns", "rulite-digest", "rulite-frames", "rulite-kernels", "rulite-sexp", "rulite-stats", "rulite-zonemap"]),
    ("Wave 1 (depends on Wave 0)", ["rulite-index", "rulite-sql", "rulite-store", "rulite-test-xray"]),
    ("Wave 2 (depends on Wave 0+1)", ["rulite-interchange"]),
]

# Directly or transitively depend on `rul` (git dep); blocked until `rul` is on crates.io.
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
    subprocess.run(cmd, cwd=REPO_ROOT, check=True)


def workspace_version() -> str:
    data = tomllib.loads((REPO_ROOT / "Cargo.toml").read_text())
    return str(data["workspace"]["package"]["version"])


def validate_wave_order() -> None:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"],
        cwd=REPO_ROOT,
        text=True,
    )
    meta = json.loads(raw)
    pkgs = {p["name"]: p for p in meta["packages"]}
    wave_idx = {name: i for i, (_, names) in enumerate(READY_WAVES) for name in names}
    expected = set(wave_idx) | set(BLOCKED_BY_RUL)
    if set(pkgs) != expected:
        sys.exit(f"ERROR: crate list drift vs Cargo metadata: {set(pkgs) ^ expected}")
    for name, w in wave_idx.items():
        for dep in pkgs[name]["dependencies"]:
            if dep.get("kind") not in (None, "normal", "build"):
                continue
            dname = dep["name"]
            if dname in BLOCKED_BY_RUL:
                sys.exit(f"ERROR: ready crate {name} depends on blocked crate {dname}")
            if dname in wave_idx and wave_idx[dname] >= w:
                sys.exit(
                    f"ERROR: wave order violation: {name} (wave {w}) depends on {dname} (wave {wave_idx[dname]})"
                )


def sparse_index_url(crate: str) -> str:
    low = crate.lower()
    if len(low) == 1:
        prefix = "1"
    elif len(low) == 2:
        prefix = "2"
    elif len(low) == 3:
        prefix = f"3/{low[0]}"
    else:
        prefix = f"{low[:2]}/{low[2:4]}"
    return f"https://index.crates.io/{prefix}/{low}"


def is_published(crate: str, version: str) -> bool:
    url = sparse_index_url(crate)
    req = urllib.request.Request(url, headers={"User-Agent": "rul-sqlite-publish/1"})
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            for line in resp.read().decode("utf-8", errors="replace").splitlines():
                if not line.strip():
                    continue
                if json.loads(line).get("vers") == version:
                    return True
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return False
        print(f"  warn: sparse-index check {crate}@{version} returned HTTP {exc.code}", flush=True)
    except Exception as exc:  # network jitter during propagation poll
        print(f"  warn: sparse-index check {crate}@{version} error: {exc}", flush=True)
    return False


def wait_for_wave(crates: list[str], version: str, timeout_s: int = 180) -> None:
    pending = [c for c in crates if not is_published(c, version)]
    deadline = time.monotonic() + timeout_s
    delay = 3.0
    while pending:
        if time.monotonic() >= deadline:
            sys.exit(
                f"ERROR: timed out waiting for crates.io index visibility of: {', '.join(f'{c}@{version}' for c in pending)}"
            )
        print(
            f"  waiting {delay:.0f}s for crates.io index: {', '.join(f'{c}@{version}' for c in pending)}",
            flush=True,
        )
        time.sleep(delay)
        delay = min(delay * 1.5, 15.0)
        pending = [c for c in pending if not is_published(c, version)]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--execute",
        action="store_true",
        help="Actually run `cargo publish` for Waves 0-2 (requires clean tree & crates.io login).",
    )
    parser.add_argument(
        "--from-wave",
        type=int,
        default=0,
        choices=[0, 1, 2],
        help="Start publishing/checking from this wave index (default: 0).",
    )
    parser.add_argument(
        "--verify-wave0",
        action="store_true",
        help="Run full `cargo package --locked` build verification for Wave 0 crates.",
    )
    parser.add_argument(
        "--allow-dirty",
        action="store_true",
        help="Pass --allow-dirty during local packaging checks only (rejected with --execute).",
    )
    args = parser.parse_args()

    if args.execute and args.allow_dirty:
        sys.exit("ERROR: --allow-dirty cannot be combined with --execute")
    if args.execute:
        dirty = subprocess.check_output(
            ["git", "status", "--porcelain"], cwd=REPO_ROOT, text=True
        ).strip()
        if dirty:
            sys.exit(f"ERROR: working tree is dirty; refusing --execute:\n{dirty}")

    version = workspace_version()
    print(f"workspace version: {version}")
    run([sys.executable, str(REPO_ROOT / "xtask"), "check-dag"])
    validate_wave_order()

    extra = ["--allow-dirty"] if args.allow_dirty else []

    for w_idx, (label, crates) in enumerate(READY_WAVES):
        if w_idx < args.from_wave:
            continue
        print(f"\n=== {label} ===")
        published_this_wave: list[str] = []
        for crate in crates:
            if args.execute:
                if is_published(crate, version):
                    print(f"  skip: {crate}@{version} is already on crates.io")
                    continue
                run(["cargo", "publish", "--locked", "-p", crate])
                published_this_wave.append(crate)
            elif args.verify_wave0 and w_idx == 0:
                run(["cargo", "package", "--locked", "-p", crate, *extra])
            else:
                # Waves 1-2 reference Wave 0/1 crates by version, which only exist
                # in crates.io after Wave 0 is published; use `--list` in dry-run.
                run(["cargo", "package", "--locked", "--list", "-p", crate, *extra])
        if args.execute and published_this_wave and w_idx < len(READY_WAVES) - 1:
            wait_for_wave(published_this_wave, version)

    print("\n=== Blocked until `rul` is published to crates.io ===")
    for crate in BLOCKED_BY_RUL:
        print(f"  - {crate}")

    if not args.execute:
        print(f"\nDry-run complete for v{version}. Re-run with `--execute` to publish Waves 0-2.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
