"""Score saved rankings. Pass --luna to include all recorded model outputs."""

import json, sys, csv, statistics
from pathlib import Path
from luna_pr import permutation, prompt


def score(paths, gold):
    pos = [j for j, p in enumerate(paths, 1) if p in gold]
    return dict(
        hit1=int(1 in pos),
        hit5=int(any(j <= 5 for j in pos)),
        recall5=sum(j <= 5 for j in pos) / len(gold),
        mrr=1 / min(pos) if pos else 0,
    )


def collect(records, luna):
    rows = []
    for i, x in enumerate(records):
        gold = set(x["gold"])
        if not gold:
            print("excluded", x["repo"], x["number"])
            continue
        ranks = dict(x["ranks"])
        responses = {}
        if luna:
            for m in ("bm25", "hybrid"):
                r = json.loads(Path(f"pr-{i}-{m}.json").read_text())
                paths = ranks[m][:10]
                idx = permutation(r["answer"], len(paths))
                assert r["prompt"] == prompt(
                    x["title"],
                    [[j, p, x["names"].get(p, [])] for j, p in enumerate(paths, 1)],
                )
                assert r["valid"] == bool(idx) and r["paths"] == (
                    [paths[j - 1] for j in idx] if idx else paths
                )
                responses[m + "+luna"] = r
                ranks[m + "+luna"] = r["paths"]
        for m, paths in ranks.items():
            r = responses.get(m, {})
            rows.append(
                dict(
                    repo=x["repo"],
                    number=x["number"],
                    parent=x["parent"],
                    mode=m,
                    **score(paths, gold),
                    ms=r.get("ms"),
                    valid=r.get("valid"),
                    tokens=(
                        sum(
                            r.get("usage", {}).get(k, 0)
                            for k in ("input_tokens", "output_tokens")
                        )
                        if r
                        else None
                    ),
                    parser_errors=len(x["diagnostics"]["errors"]),
                    skipped=len(x["diagnostics"]["skipped"]),
                    gold="|".join(sorted(gold)),
                    top5="|".join(paths[:5]),
                )
            )
    return rows


if __name__ == "__main__":
    rows = collect(
        json.loads(Path("predictions.json").read_text()), "--luna" in sys.argv
    )
    with open("scores.csv", "w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=rows[0])
        w.writeheader()
        w.writerows(rows)
    for m in sorted(set(x["mode"] for x in rows)):
        a = [x for x in rows if x["mode"] == m]
        print(
            m,
            len(a),
            sum(x["hit1"] for x in a),
            sum(x["hit5"] for x in a),
            *[round(statistics.mean(x[k] for x in a), 4) for k in ("recall5", "mrr")],
        )
        if a[0]["ms"] is not None:
            print(
                "valid",
                sum(x["valid"] for x in a),
                "median ms",
                statistics.median(x["ms"] for x in a),
                "tokens",
                sum(x["tokens"] for x in a),
            )
