"""Keep Rul program expectations append-only, with an explicit PR exception."""
import json
import os
import subprocess
import sys

directory = "crates/rul-adapter/tests/corpus/"
event = json.load(open(os.environ["GITHUB_EVENT_PATH"]))
pr = event.get("pull_request", {})
base = pr.get("base", {}).get("sha") or event["before"]
if base == "0" * 40:
    sys.exit("missing base revision")
paths = subprocess.check_output(["git", "diff", "--no-renames", "--name-only",
                                 "-z", base, "HEAD"]).decode().strip("\0").split("\0")
old = set(subprocess.check_output(["git", "ls-tree", "-rz", "--name-only",
                                   base, directory]).decode().split("\0"))
changed = old.intersection(paths) - {""}
if changed:
    why = (pr.get("body") or "").partition("## WHY")[2].split("\n#")[0].strip()
    if not why or not all(path.startswith(directory) for path in paths):
        sys.exit(f"Existing corpus changed {sorted(changed)}. Use a corpus-only PR with ## WHY.")
print("corpus history checked")
