"""Experimental file ranking. No changed paths or patch text enter retrieval."""

from collections import defaultdict, Counter
from ranking import lexical, rerank, words
from syntax import snapshot
import subprocess, sys, json, re
from pathlib import Path


def owner(node):
    scope = node["key"][2]
    if "impl" in scope:
        t = scope[scope.index("impl") + 2]
        return t.split("<")[0].split("::")[-1]
    return None


def resolve(g):
    nodes = g["nodes"]
    methods = defaultdict(list)
    for i, n in enumerate(nodes):
        if owner(n):
            methods[owner(n), n["key"][-1]].append(i)
    for e in g["edges"]:
        src = e["src"]
        if e["status"] == "candidate":
            yield src, e["targets"][0], "bare"
            continue
        match = re.fullmatch(r"(self\.|Self::|[A-Z]\w*::)(\w+)", e["text"])
        if not match:
            continue
        prefix, name = match.groups()
        typ = owner(nodes[src]) if prefix in ("self.", "Self::") else prefix[:-2]
        targets = methods.get((typ, name), [])
        if len(targets) == 1:
            yield src, targets[0], "owner"


def retrieve(d, query, adapter):
    with (d / "edges").open("w") as out:
        r = subprocess.run(
            [adapter], cwd=d, stdout=out, stderr=subprocess.PIPE, text=True, check=True
        )
    skip = r.stderr.splitlines()
    scores = lexical(d, query, skip)
    files = {p: (d / "crates" / p).read_text(encoding="utf8") for p in scores}
    g = snapshot("fixture", d.name, files)
    terms = set(words(query))
    names = defaultdict(set)
    matched = defaultdict(set)
    for n in g["nodes"]:
        _, p, _, _, name = n["key"]
        overlap = terms.intersection(words(name))
        if overlap:
            names[p].add(name)
            matched[p].update(overlap)
    bonus = {
        p: 0.25 * max(scores.values()) * len(v) / len(terms) for p, v in matched.items()
    }
    extra = set()
    counts = Counter()
    for a, b, kind in resolve(g):
        extra.add((g["nodes"][a]["key"][1], g["nodes"][b]["key"][1]))
        counts[kind] += 1
    base, graph, _ = rerank(d, scores)
    _, combined, _ = rerank(d, scores, extra, bonus)
    return (
        dict(bm25=base, graph=graph, hybrid=combined),
        {p: sorted(v)[:8] for p, v in names.items()},
        dict(skipped=skip, errors=g["parse_errors"], edges=counts),
    )


def main():
    adapter = Path(sys.argv[1]).resolve()
    output = []
    for project in json.loads(Path(__file__).with_name("holdout.json").read_text()):
        for pair in project["pairs"]:
            d = Path(project["repo"].split("/")[-1] + "-" + str(pair["number"]))
            meta = json.loads((d / "meta.json").read_text())
            assert meta["merge"] == pair["merge"] and meta["repo"] == project["repo"]
            ranks, names, diag = retrieve(d, meta["title"], adapter)
            gold = sorted(set(meta.pop("changed")).intersection(ranks["bm25"]))
            print(d, len(gold), flush=True)
            output.append(
                dict(**meta, gold=gold, names=names, ranks=ranks, diagnostics=diag)
            )
    Path("predictions.json").write_text(json.dumps(output, indent=2))


if __name__ == "__main__":
    main()
