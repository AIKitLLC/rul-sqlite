"""Opt-in localization only. Run from a fresh directory, with the release adapter as argv[1]."""

from concurrent.futures import ThreadPoolExecutor
import csv, json, re, pathlib, statistics, hashlib, subprocess, sys, tarfile
from ranking import rank

P = pathlib.Path
pins = json.loads(P(__file__).with_name("pins.json").read_text())


def digest(x):
    return hashlib.sha256(
        json.dumps(
            [x[k] for k in ["repo", "base_commit", "problem_statement", "patch"]]
        ).encode()
    ).hexdigest()


def tasks():
    for i in [0, 100, 200]:
        url = f"https://datasets-server.huggingface.co/rows?dataset=SWE-bench%2FSWE-bench_Multilingual&config=default&split=test&offset={i}&length=100"
        for record in json.loads(
            subprocess.check_output(["curl", "-fsSL", "--retry", "2", url])
        )["rows"]:
            x = record["row"]
            if x["instance_id"] in pins:
                if digest(x) != pins[x["instance_id"]]:
                    raise ValueError("dataset drift")
                yield x


def prepare(x):
    d = P(x["instance_id"])
    d.mkdir()
    url = "https://codeload.github.com/" + x["repo"] + "/tar.gz/" + x["base_commit"]
    subprocess.run(
        ["curl", "-fsSL", "--retry", "2", url, "-o", "src.tgz"], cwd=d, check=True
    )
    with tarfile.open(d / "src.tgz") as tar:
        for m in tar:
            if m.isfile() and m.name.endswith(".rs"):
                p = P(m.name)
                if (
                    p.is_absolute()
                    or ".." in p.parts
                    or any(c in m.name for c in "\t\r\n\\")
                ):
                    raise ValueError(m.name)
                dst = d / "crates" / P(*p.parts[1:])
                dst.parent.mkdir(exist_ok=True, parents=True)
                dst.write_bytes(tar.extractfile(m).read())
    (d / "src.tgz").unlink()
    return d


rows = []
data = list(tasks())
if sorted(x["instance_id"] for x in data) != sorted(pins):
    raise ValueError("incomplete dataset")
with ThreadPoolExecutor(3) as pool:
    prepared = list(pool.map(prepare, data))
for x, d in zip(data, prepared):
    with open(d / "edges", "w") as out:
        p = subprocess.run(
            [str(P(sys.argv[1]).resolve())],
            cwd=d,
            stdout=out,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
        )
    skipped = sorted(p.stderr.splitlines())
    b, g, n = rank(d, x["problem_statement"], skipped)
    if not n:
        raise ValueError("no cross-file links")
    if rank(d, x["problem_statement"], skipped) != (b, g, n):
        raise ValueError("non-repeatable rank")
    gold = set(re.findall(r"^--- a/(.+\.rs)$", x["patch"], re.M)) & set(b)
    for mode, order in [("bm25", b), ("graph", g)]:
        ranks = sorted(order.index(k) + 1 for k in gold)
        row = dict(
            id=str(d),
            repo=x["repo"],
            commit=x["base_commit"],
            mode=mode,
            files=len(b),
            linked=n,
            excluded="|".join(skipped),
            gold="|".join(sorted(gold)),
            top5="|".join(order[:5]),
            ranks=str(ranks),
        )
        if ranks:
            for k in [1, 3, 5, 10]:
                row["hit" + str(k)] = int(ranks[0] <= k)
                row["recall" + str(k)] = sum(i <= k for i in ranks) / len(ranks)
            row.update(
                mrr=1 / ranks[0],
                ap=statistics.mean(j / i for j, i in enumerate(ranks, 1)),
            )
        rows.append(row)
with open("public.csv", "w") as f:
    w = csv.DictWriter(f, fieldnames=list(dict.fromkeys(k for r in rows for k in r)))
    w.writeheader()
    w.writerows(rows)
for m in ["bm25", "graph"]:
    a = [r for r in rows if r["mode"] == m and r["gold"]]
    print(
        m,
        len(a),
        len(rows) // 2,
        {
            k: round(statistics.mean(r[k] for r in a), 5)
            for k in [
                "hit1",
                "hit3",
                "hit5",
                "hit10",
                "recall5",
                "recall10",
                "mrr",
                "ap",
            ]
        },
    )
print(
    "changed top5", sum(x["top5"] != y["top5"] for x, y in zip(rows[::2], rows[1::2]))
)

with open(P(__file__).with_name("reference.csv")) as f:
    expected = list(csv.DictReader(f))
with open("public.csv") as f:
    actual = list(csv.DictReader(f))
if actual != expected:
    raise ValueError("ranking changed, review public.csv against reference.csv")
for repo in sorted({r["repo"] for r in rows}):
    pairs = [
        (x, y) for x, y in zip(rows[::2], rows[1::2]) if x["repo"] == repo and x["gold"]
    ]
    print(
        repo,
        "paired graph minus baseline",
        {
            k: statistics.mean(y[k] - x[k] for x, y in pairs)
            for k in ("hit1", "hit5", "mrr", "ap")
        },
    )
print("complete snapshots", sum(not r["excluded"] for r in rows[::2]), "of", len(data))
