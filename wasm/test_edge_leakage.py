"""Unit tests for wasm/check_edge_leakage.py (#229 AC2)."""
from pathlib import Path
import unittest

from check_edge_leakage import (
    WASM_MAGIC,
    check_interchange_manifest,
    check_repo,
    check_wasm_binary,
    check_wasm_lock,
    check_wasm_manifest,
)

REPO_ROOT = Path(__file__).resolve().parent.parent


class EdgeLeakageGuardTest(unittest.TestCase):
    def test_current_repo_and_published_wasm_pass(self):
        check_repo(REPO_ROOT, [REPO_ROOT / "docs" / "wasm" / "rul_sqlite_wasm_bg.wasm"])

    def test_wasm_manifest_rejects_import_sqlite_or_rusqlite(self):
        with self.assertRaisesRegex(ValueError, "import-sqlite"):
            check_wasm_manifest(
                '[features]\ndefault = ["import-sqlite"]\n[dependencies]\nwasm-bindgen = "=0.2.130"\n'
            )
        with self.assertRaisesRegex(ValueError, "rusqlite"):
            check_wasm_manifest('[dependencies]\nrusqlite = "0.44"\n')

    def test_wasm_lock_rejects_sqlite_crates(self):
        with self.assertRaisesRegex(ValueError, "libsqlite3-sys"):
            check_wasm_lock('[[package]]\nname = "libsqlite3-sys"\nversion = "0.30.0"\n')

    def test_interchange_manifest_rejects_default_sqlite_or_ungated_wasm(self):
        with self.assertRaisesRegex(ValueError, "default features"):
            check_interchange_manifest(
                '[features]\ndefault = ["import-sqlite"]\n'
                '[target.\'cfg(not(target_arch = "wasm32"))\'.dependencies]\n'
                'rusqlite = { workspace = true, optional = true }\n'
            )
        with self.assertRaisesRegex(ValueError, "wasm32"):
            check_interchange_manifest(
                '[features]\ndefault = []\nimport-sqlite = ["dep:rusqlite"]\n'
                '[dependencies]\nrusqlite = { workspace = true, optional = true }\n'
            )

    def test_wasm_binary_rejects_leaked_sqlite_markers(self):
        check_wasm_binary(WASM_MAGIC + b"clean-edge-kernel-bytes")
        with self.assertRaisesRegex(ValueError, "sqlite3_open"):
            check_wasm_binary(WASM_MAGIC + b"\x00sqlite3_open_v2\x00")
        with self.assertRaisesRegex(ValueError, "WebAssembly"):
            check_wasm_binary(b"not-a-wasm-module")


if __name__ == "__main__":
    unittest.main()
