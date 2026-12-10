#!/usr/bin/env python3
"""Deterministic community velocity ops for rul-sqlite (zero LLM burn).

Commands:
  python3 scripts/community_ops.py status
  python3 scripts/community_ops.py triage
  python3 scripts/community_ops.py next-batch --count 10 [--open]
  python3 scripts/community_ops.py --self-test
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
POOL_PATH = ROOT / "docs" / "community_issue_pool.md"
DEFAULT_REPO = "AIKitLLC/rul-sqlite"
MASTER_ISSUE = 33

SECTION_LABELS = {
    "Performance": ["good first issue", "help wanted", "benchmark", "llm-friendly"],
    "Ecosystem examples": ["good first issue", "help wanted", "ecosystem", "llm-friendly"],
    "Benchmarks": ["help wanted", "benchmark", "llm-friendly"],
    "Claim verification": ["help wanted", "claim-check", "llm-friendly"],
    "Documentation": ["good first issue", "documentation", "llm-friendly"],
    "WASM / edge": ["help wanted", "enhancement", "llm-friendly"],
    "Integrations": ["help wanted", "ecosystem", "llm-friendly"],
}


@dataclass(frozen=True)
class PoolItem:
    number: int
    section: str
    text: str
    used: bool


def parse_pool(markdown: str) -> list[PoolItem]:
    items: list[PoolItem] = []
    section = "General"
    for line in markdown.splitlines():
        h = re.match(r"^##\s+(.+?)\s*$", line)
        if h:
            section = h.group(1)
            continue
        m = re.match(r"^(\d+)\.\s+(.+?)\s*$", line)
        if not m:
            continue
        num = int(m.group(1))
        text = m.group(2)
        used = bool(re.search(r"\*\(batch\s+\d+", text, re.I)) or text.startswith("~~")
        items.append(PoolItem(number=num, section=section, text=text, used=used))
    return items


def tokenize(text: str) -> set[str]:
    stop = {
        "the", "and", "for", "with", "from", "that", "this", "into", "over",
        "only", "same", "example", "bench", "new", "relates", "closed", "open",
        "vs", "on", "to", "in", "of", "a", "an", "is", "at", "by", "as",
    }
    words = re.findall(r"[a-z0-9]{3,}", text.lower())
    return {w for w in words if w not in stop}


def find_duplicate(item: PoolItem, existing_titles: list[tuple[int, str]]) -> int | None:
    # ponytail: simple token overlap heuristic; upgrade to embedding/manual override if pool > 200 items
    itoks = tokenize(item.text)
    if not itoks:
        return None
    for num, title in existing_titles:
        ttoks = tokenize(title)
        overlap = itoks & ttoks
        if len(overlap) >= 3 or (len(overlap) >= 2 and len(overlap) / max(1, min(len(itoks), len(ttoks))) >= 0.5):
            return num
    return None


def gh_json(args: list[str]) -> list[dict[str, Any]]:
    out = subprocess.check_output(["gh", *args], text=True)
    return json.loads(out)


def format_issue_body(item: PoolItem) -> str:
    return (
        f"## Context\n"
        f"Drawn from [`docs/community_issue_pool.md`](https://github.com/{DEFAULT_REPO}/blob/main/docs/community_issue_pool.md) "
        f"(theme #{item.number}, section **{item.section}**) as part of master issue #{MASTER_ISSUE}.\n\n"
        f"## Task\n"
        f"{item.text}\n\n"
        f"## Files\n"
        f"See crate routing table in [`CONTRIBUTING.md`](https://github.com/{DEFAULT_REPO}/blob/main/CONTRIBUTING.md#crate-routing-table) for the owning crate/directory.\n\n"
        f"## Acceptance tests\n"
        f"- `python3 scripts/check --guards-only` passes.\n"
        f"- `RUSTFLAGS=\"-C target-cpu=native\" cargo test --workspace` passes.\n"
        f"- Exact-equality gates pass against SQLite or an independent reference (no unverified timings).\n\n"
        f"## Benchmark requirement\n"
        f"- Include a `## BEFORE/AFTER` section in the PR body (or `No perf-relevant change` if docs-only).\n"
        f"- For perf/feature work, run `python3 scripts/bench_compare/run_bench_compare.py` and verify <=3% frame-path regression.\n\n"
        f"## Claim scope\n"
        f"- Follow `CONTRIBUTING.md` claim rules (dataset, machine class, versions, `RUSTFLAGS=\"-C target-cpu=native\"`, `†` caveats intact).\n"
    )


def cmd_status(repo: str) -> int:
    issues = gh_json(["issue", "list", "-R", repo, "--state", "open", "--limit", "100", "--json", "number,title,labels"])
    prs = gh_json(["pr", "list", "-R", repo, "--state", "open", "--limit", "50", "--json", "number,title,labels,body"])
    pool = parse_pool(POOL_PATH.read_text(encoding="utf-8"))
    unused = [p for p in pool if not p.used]

    llm_open = [i for i in issues if any(l["name"] == "llm-friendly" for l in i["labels"])]
    claimed = [i for i in llm_open if any(l["name"] == "agent-claimed" for l in i["labels"])]
    missing_ba = [p for p in prs if not re.search(r"(?im)before\s*/\s*after", p.get("body") or "")]

    print(f"Repo: {repo}")
    print(f"Open issues: {len(issues)} (llm-friendly: {len(llm_open)}, agent-claimed: {len(claimed)}, unclaimed: {len(llm_open) - len(claimed)})")
    print(f"Open PRs: {len(prs)} (missing BEFORE/AFTER: {len(missing_ba)})")
    print(f"Issue pool: {len(pool)} total, {len(pool) - len(unused)} marked used, {len(unused)} remaining")
    return 0


def cmd_triage(repo: str) -> int:
    prs = gh_json(["pr", "list", "-R", repo, "--state", "open", "--limit", "50", "--json", "number,title,body,labels,url"])
    if not prs:
        print("No open PRs.")
        return 0
    for pr in prs:
        has_ba = bool(re.search(r"(?im)before\s*/\s*after", pr.get("body") or ""))
        labels = [l["name"] for l in pr["labels"]]
        status = "OK" if has_ba else "NEEDS-BEFORE-AFTER"
        print(f"PR #{pr['number']} [{status}] labels={labels} :: {pr['title']}")
    return 0


def cmd_next_batch(repo: str, count: int, do_open: bool) -> int:
    pool = parse_pool(POOL_PATH.read_text(encoding="utf-8"))
    all_issues = gh_json(["issue", "list", "-R", repo, "--state", "all", "--limit", "200", "--json", "number,title"])
    existing = [(i["number"], i["title"]) for i in all_issues]

    candidates: list[PoolItem] = []
    skipped_dupes: list[tuple[PoolItem, int]] = []
    for item in pool:
        if item.used:
            continue
        dup = find_duplicate(item, existing)
        if dup is not None:
            skipped_dupes.append((item, dup))
            continue
        candidates.append(item)
        if len(candidates) >= count:
            break

    print(f"Deduped against {len(existing)} existing issues; skipped {len(skipped_dupes)} probable duplicates:")
    for item, dup in skipped_dupes:
        print(f"  - pool #{item.number} overlaps existing issue #{dup}: {item.text[:70]}")

    print(f"\nNext batch ({len(candidates)} issues, mode={'OPEN' if do_open else 'DRY-RUN'}):")
    opened_refs: list[str] = []
    for item in candidates:
        title_clean = re.sub(r"\s+—\s+(?:new|relates .*?)\.?$", "", item.text).strip()
        title = f"{item.section}: {title_clean[:100]}"
        labels = SECTION_LABELS.get(item.section, ["help wanted", "llm-friendly"])
        if not do_open:
            print(f"  [pool #{item.number}] {title}  labels={labels}")
            continue
        cmd = ["gh", "issue", "create", "-R", repo, "--title", title, "--body", format_issue_body(item)]
        for lbl in labels:
            cmd.extend(["--label", lbl])
        url = subprocess.check_output(cmd, text=True).strip()
        opened_refs.append(f"- [pool #{item.number}] {url}")
        print(f"  opened: {url}")

    if do_open and opened_refs:
        comment = "### New rolling batch opened via `scripts/community_ops.py`\n\n" + "\n".join(opened_refs)
        subprocess.check_call(["gh", "issue", "comment", str(MASTER_ISSUE), "-R", repo, "--body", comment])
    return 0


def run_self_test() -> int:
    sample = """
## Performance
1. Plan-cache the WASM build — relates #8. *(batch 2, #45)*
2. Radix-partitioned PK index build — new.

## Benchmarks
3. Cold-start bench: process start to first query — new.
"""
    items = parse_pool(sample)
    assert len(items) == 3
    assert items[0].used is True
    assert items[1].used is False and items[1].section == "Performance"
    assert find_duplicate(items[1], [(47, "Perf: radix-partitioned PK index build")]) == 47
    assert find_duplicate(items[2], [(47, "Perf: radix-partitioned PK index build")]) is None
    print("scripts/community_ops.py --self-test: PASS")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Community velocity helper for rul-sqlite")
    ap.add_argument("--repo", default=DEFAULT_REPO)
    ap.add_argument("--self-test", action="store_true")
    sub = ap.add_subparsers(dest="cmd")
    sub.add_parser("status")
    sub.add_parser("triage")
    nb = sub.add_parser("next-batch")
    nb.add_argument("--count", type=int, default=10)
    nb.add_argument("--open", action="store_true", help="Actually create issues on GitHub (default: dry-run)")

    args = ap.parse_args()
    if args.self_test:
        return run_self_test()
    if args.cmd == "status":
        return cmd_status(args.repo)
    if args.cmd == "triage":
        return cmd_triage(args.repo)
    if args.cmd == "next-batch":
        return cmd_next_batch(args.repo, args.count, args.open)
    ap.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
