"""Guard that `import-sqlite` / SQLite / heavy codecs never leak into the WASM edge bundle (#229 AC2)."""
from __future__ import annotations

import argparse
import re
from pathlib import Path

WASM_MAGIC = b"\0asm\x01\0\0\0"

FORBIDDEN_WASM_MANIFEST_TOKENS = (
    "import-sqlite",
    "rusqlite",
    "libsqlite3-sys",
    "rulite-interchange",
    "parquet",
)

FORBIDDEN_WASM_LOCK_PACKAGES = (
    "rusqlite",
    "libsqlite3-sys",
    "rulite-interchange",
    "parquet",
)

FORBIDDEN_WASM_BINARY_MARKERS = (
    b"sqlite3_open",
    b"sqlite3_prepare",
    b"sqlite3_step",
    b"libsqlite3",
    b"rusqlite",
    b"import_sqlite",
    b"sqlite_import",
)


def strip_toml_comments(text: str) -> str:
    return "\n".join(line.split("#", 1)[0] for line in text.splitlines())


def check_wasm_manifest(text: str) -> None:
    clean = strip_toml_comments(text)
    leaks = [tok for tok in FORBIDDEN_WASM_MANIFEST_TOKENS if re.search(rf"\b{re.escape(tok)}\b", clean)]
    if leaks:
        raise ValueError(
            f"wasm/Cargo.toml leaks forbidden non-edge dependency/feature(s): {', '.join(leaks)}"
        )


def check_wasm_lock(text: str) -> None:
    packages = set(re.findall(r'^name\s*=\s*"([^"]+)"', text, flags=re.MULTILINE))
    leaks = [pkg for pkg in FORBIDDEN_WASM_LOCK_PACKAGES if pkg in packages]
    if leaks:
        raise ValueError(
            f"wasm/Cargo.lock contains forbidden non-edge package(s): {', '.join(leaks)}"
        )


def check_interchange_manifest(text: str) -> None:
    clean = strip_toml_comments(text)
    default_match = re.search(r"^\s*default\s*=\s*\[([^\]]*)\]", clean, flags=re.MULTILINE)
    if not default_match:
        raise ValueError("crates/interchange/Cargo.toml missing explicit `default = [...]` feature list")
    if "import-sqlite" in default_match.group(1):
        raise ValueError("crates/interchange/Cargo.toml must not enable `import-sqlite` in default features")

    # Ensure rusqlite is ONLY declared under a non-wasm32 target (or dev-dependencies), never in [dependencies].
    section = ""
    found_non_wasm_rusqlite = False
    for line in clean.splitlines():
        sec_m = re.match(r"^\s*\[([^\]]+)\]\s*$", line)
        if sec_m:
            section = sec_m.group(1).strip()
            continue
        if re.match(r"^\s*rusqlite\s*=", line):
            if 'not(target_arch = "wasm32")' in section and section.endswith(".dependencies"):
                found_non_wasm_rusqlite = True
            elif not section.endswith("dev-dependencies"):
                raise ValueError(
                    "crates/interchange/Cargo.toml must gate `rusqlite` under target.'cfg(not(target_arch = \"wasm32\"))'.dependencies"
                )
    if not found_non_wasm_rusqlite:
        raise ValueError(
            "crates/interchange/Cargo.toml missing non-wasm32 target gate for optional `rusqlite`"
        )


def check_wasm_binary(data: bytes, label: str = "wasm") -> None:
    if not data.startswith(WASM_MAGIC):
        raise ValueError(f"{label}: expected a WebAssembly v1 module")
    leaks = [m.decode("ascii") for m in FORBIDDEN_WASM_BINARY_MARKERS if m in data]
    if leaks:
        raise ValueError(f"{label}: leaked forbidden SQLite/importer marker(s): {', '.join(leaks)}")


def check_repo(repo_root: Path, wasm_paths: list[Path]) -> None:
    check_wasm_manifest((repo_root / "wasm" / "Cargo.toml").read_text(encoding="utf-8"))
    check_wasm_lock((repo_root / "wasm" / "Cargo.lock").read_text(encoding="utf-8"))
    check_interchange_manifest(
        (repo_root / "crates" / "interchange" / "Cargo.toml").read_text(encoding="utf-8")
    )
    for wasm_path in wasm_paths:
        check_wasm_binary(wasm_path.read_bytes(), label=str(wasm_path))
    print(
        f"Edge leakage guard PASS: wasm/Cargo.toml, wasm/Cargo.lock, "
        f"crates/interchange/Cargo.toml, and {len(wasm_paths)} wasm artifact(s) clean."
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root directory",
    )
    parser.add_argument(
        "--wasm",
        type=Path,
        action="append",
        default=[],
        help="Compiled .wasm edge artifact(s) to scan for forbidden SQLite/importer markers",
    )
    args = parser.parse_args()
    wasm_files = args.wasm or [args.repo_root / "docs" / "wasm" / "rul_sqlite_wasm_bg.wasm"]
    try:
        check_repo(args.repo_root, wasm_files)
    except (OSError, ValueError) as exc:
        raise SystemExit(str(exc)) from exc
