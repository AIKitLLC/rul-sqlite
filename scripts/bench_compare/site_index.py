"""Index the checked-in archive and import Q1–Q26 from a matching native-reference artifact."""
import argparse
import json
from pathlib import Path
import re

DOCS = Path(__file__).resolve().parents[2] / "docs"


def reference(log, revision):
    lines = log.splitlines()
    if not lines or lines[0] != revision or any(" FAIL" in line for line in lines):
        raise ValueError("Check the native-reference revision and failures")
    checks = {}
    for line in lines:
        match = re.fullmatch(r"(Q\d+) PASS (.+)", line)
        if match:
            checks.setdefault(match[1], []).append(match[2])
    if any(not checks.get(f"Q{i}") for i in range(1, 27)):
        raise ValueError("Incomplete Q1–Q26 reference")
    return {"revision": revision, "checks": checks}


def index():
    entries = []
    for path in sorted(DOCS.glob("bench_compare_*.json"), reverse=True):
        data = json.loads(path.read_text())
        entries.append(dict(file=path.name, date=data["date"], host=data.get("host"),
                            rows=data["rows"], checks=data["native"]["gates_pass"],
                            measurements=len(data["native"]["rows"])))
    files = []
    for path in sorted((DOCS / "checks").rglob("*")):
        if path.is_file() and path.suffix in (".json", ".jsonl", ".gz", ".tsv"):
            files.append({"path": path.relative_to(DOCS).as_posix(), "bytes": path.stat().st_size})
    return {"runs": entries, "files": files}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", type=Path)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    snapshot = json.loads((DOCS / "benchmark.json").read_text())
    archive = DOCS / "run-index.json"
    checks = DOCS / "reference.json"
    if args.check:
        if index() != json.loads(archive.read_text()):
            parser.error("Update the archive with python3 scripts/bench_compare/site_index.py")
        doc = json.loads(checks.read_text())
        if doc["revision"] != snapshot["revision"] or any(not doc["checks"].get(f"Q{i}") for i in range(1, 27)):
            parser.error("Update --log using native-reference/reference.log from the same CI run")
    else:
        if args.log:
            doc = reference(args.log.read_text(), snapshot["revision"])
            checks.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
        archive.write_text(json.dumps(index(), indent=2) + "\n")
