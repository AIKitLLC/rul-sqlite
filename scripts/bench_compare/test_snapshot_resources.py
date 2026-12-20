"""Unit tests for isolated resource measurement and validation in snapshot.py."""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import snapshot


class SnapshotResourceTests(unittest.TestCase):
    def test_summarize_resource_mean_and_cpu(self):
        ru_maxrss = 50_000 if sys.platform != "darwin" else 50_000 * 1024
        res = snapshot.summarize_resource(
            rss_samples=[20 * 1024 * 1024, 40 * 1024 * 1024],
            ru_maxrss=ru_maxrss,
            cpu_s=1.5,
            wall_s=1.0,
            disk_bytes=123456,
            disk_kind="SQLite .db file",
        )
        self.assertEqual(res["avgRSSBytes"], 30 * 1024 * 1024)
        self.assertEqual(res["peakRSSBytes"], 50_000 * 1024)
        self.assertEqual(res["avgCPUPct"], 150.0)
        self.assertEqual(res["cpuMS"], 1500.0)
        self.assertEqual(res["wallMS"], 1000.0)
        self.assertEqual(res["rssSamples"], 2)
        self.assertEqual(res["diskBytes"], 123456)
        self.assertEqual(res["diskKind"], "SQLite .db file")

    def test_summarize_resource_falls_back_to_peak_when_unpolled(self):
        ru_maxrss = 10_000 if sys.platform != "darwin" else 10_000 * 1024
        res = snapshot.summarize_resource([], ru_maxrss, 0.05, 0.1, 4096, "Parquet file")
        self.assertEqual(res["avgRSSBytes"], res["peakRSSBytes"])
        self.assertEqual(res["rssSamples"], 1)

    def test_summarize_resource_prefers_child_vmhwm(self):
        # Simulate a large parent-inherited ru_maxrss floor (200 MiB) vs child's own 42 MiB VmHWM.
        ru_maxrss = 200 * 1024 if sys.platform != "darwin" else 200 * 1024 * 1024
        res = snapshot.summarize_resource(
            rss_samples=[30 * 1024 * 1024, 40 * 1024 * 1024],
            ru_maxrss=ru_maxrss,
            cpu_s=0.4,
            wall_s=0.5,
            disk_bytes=4096,
            disk_kind="L4 F1 compressed store",
            hwm_samples=[35 * 1024 * 1024, 42 * 1024 * 1024],
        )
        self.assertEqual(res["peakRSSBytes"], 42 * 1024 * 1024)
        self.assertEqual(res["avgRSSBytes"], 35 * 1024 * 1024)

    def test_validate_resources_rejects_bad_entries(self):
        good = {
            "rul-sqlite": dict(
                avgRSSBytes=100,
                peakRSSBytes=200,
                avgCPUPct=95.0,
                cpuMS=100.0,
                wallMS=105.0,
                rssSamples=5,
                diskBytes=1024,
                diskKind="L4 F1 compressed store",
            )
        }
        snapshot.validate_resources(good, ["rul-sqlite"])

        bad_avg = {"rul-sqlite": dict(good["rul-sqlite"], avgRSSBytes=300)}
        with self.assertRaises(ValueError):
            snapshot.validate_resources(bad_avg, ["rul-sqlite"])

        bad_disk = {"rul-sqlite": dict(good["rul-sqlite"], diskBytes=0)}
        with self.assertRaises(ValueError):
            snapshot.validate_resources(bad_disk, ["rul-sqlite"])

        with self.assertRaises(ValueError):
            snapshot.validate_resources(good, ["rul-sqlite", "SQLite"])

    def test_run_measured_captures_real_subprocess_metrics(self):
        out, res = snapshot.run_measured(
            [sys.executable, "-c", "data = bytearray(4 * 1024 * 1024); print(len(data))"],
            disk_bytes=8192,
            disk_kind="test fixture",
            poll_s=0.005,
        )
        self.assertEqual(out, str(4 * 1024 * 1024))
        snapshot.validate_resources({"probe": res}, ["probe"])

    def _init_temp_git_repo(self, directory: Path):
        def git(*args):
            return subprocess.check_output(
                ["git", *args], cwd=directory, text=True
            ).strip()

        git("init", "-q")
        git("config", "user.email", "test@example.com")
        git("config", "user.name", "Test")
        (directory / "a.txt").write_text("one\n")
        git("add", "a.txt")
        git("commit", "-q", "-m", "first")
        first = git("rev-parse", "HEAD")

        git("checkout", "-q", "-b", "side")
        (directory / "side.txt").write_text("side\n")
        git("add", "side.txt")
        git("commit", "-q", "-m", "side")
        side = git("rev-parse", "HEAD")

        git("checkout", "-q", "-")
        (directory / "b.txt").write_text("two\n")
        git("add", "b.txt")
        git("commit", "-q", "-m", "second")
        head = git("rev-parse", "HEAD")
        return first, head, side

    def test_resolve_snapshot_revision_defaults_to_head(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _, head, _ = self._init_temp_git_repo(repo)
            self.assertEqual(snapshot.resolve_snapshot_revision(env={}, cwd=repo), head)
            self.assertEqual(
                snapshot.resolve_snapshot_revision(
                    env={"RUL_SNAPSHOT_REVISION": "   "}, cwd=repo
                ),
                head,
            )

    def test_resolve_snapshot_revision_accepts_ancestor(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            first, head, _ = self._init_temp_git_repo(repo)
            self.assertEqual(
                snapshot.resolve_snapshot_revision(
                    env={"RUL_SNAPSHOT_REVISION": first}, cwd=repo
                ),
                first,
            )
            self.assertEqual(
                snapshot.resolve_snapshot_revision(
                    env={"RUL_SNAPSHOT_REVISION": head[:12]}, cwd=repo
                ),
                head,
            )

    def test_resolve_snapshot_revision_rejects_foreign_or_invalid(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _, _, side = self._init_temp_git_repo(repo)
            with self.assertRaises(ValueError):
                snapshot.resolve_snapshot_revision(
                    env={"RUL_SNAPSHOT_REVISION": side}, cwd=repo
                )
            with self.assertRaises(ValueError):
                snapshot.resolve_snapshot_revision(
                    env={"RUL_SNAPSHOT_REVISION": "0" * 40}, cwd=repo
                )
            with self.assertRaises(ValueError):
                snapshot.resolve_snapshot_revision(
                    env={"RUL_SNAPSHOT_REVISION": "HEAD"}, cwd=repo
                )
            with self.assertRaises(ValueError):
                snapshot.resolve_snapshot_revision(
                    env={"RUL_SNAPSHOT_REVISION": "--all"}, cwd=repo
                )


if __name__ == "__main__":
    unittest.main()
