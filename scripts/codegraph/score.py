"""Replay recorded answers, no model or network required."""

from pathlib import Path
import re, json, statistics

data = json.loads(Path(__file__).with_name("luna.json").read_text(encoding="utf8"))
for source in ["contexts", "focused_contexts"]:
    for mode in ["rg", "graph"]:
        scores = []
        for group, i, question, ref, gold, pair in data:
            if group != source:
                continue
            evidence, y, ms, tin, tout = pair[mode]
            y = y.strip().strip("`").removesuffix("()")
            hit = bool(re.search(r"\b" + re.escape(gold) + r"\b", evidence))
            abstain = bool(
                re.search(
                    "insufficient|can’t determine|unavailable|supplied evidence does not",
                    y,
                    re.I,
                )
            )
            qualified = y.split("::")[-1] == gold
            scores.append(
                [
                    y == gold,
                    qualified,
                    hit,
                    abstain,
                    not qualified and not abstain,
                    pair["rg"][0] == pair["graph"][0],
                    tin,
                    tout,
                    ms,
                ]
            )
        totals = list(map(sum, zip(*scores)))
        print(
            source,
            mode,
            dict(
                zip(
                    "exact qualified present abstain wrong unchanged input output total_ms".split(),
                    totals,
                )
            ),
            "median_ms",
            statistics.median(r[-1] for r in scores),
        )
        expected = {
            ("contexts", "rg"): [4, 4, 5, 2, 6, 4],
            ("contexts", "graph"): [6, 7, 8, 2, 3, 4],
            ("focused_contexts", "rg"): [7, 7, 8, 3, 2, 6],
            ("focused_contexts", "graph"): [8, 8, 10, 1, 3, 6],
        }
        assert len(scores) == 12 and totals[:6] == expected[source, mode]
