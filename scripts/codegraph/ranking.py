import collections, math, re


def words(s):
    return re.findall("[a-z0-9]{2,}", s.lower())


def lexical(d, q, skipped):
    query = set(words(q))
    docs = {}
    df = collections.Counter()
    for f in sorted((d / "crates").rglob("*.rs")):
        k = str(f.relative_to(d / "crates"))
        if k in skipped:
            continue
        w = words(k + " " + f.read_text(encoding="utf8"))
        tf = collections.Counter(t for t in w if t in query)
        docs[k] = (len(w), tf)
        df.update(tf.keys())
    n = len(docs)
    avg = sum(l for l, _ in docs.values()) / n
    s = {
        k: sum(
            math.log((n + 1) / (df[t] + 0.5))
            * v
            * 2.2
            / (v + 1.2 * (0.25 + 0.75 * l / avg))
            for t, v in sorted(tf.items())
        )
        for k, (l, tf) in docs.items()
    }
    return s


def rerank(d, s, extra=(), bonus=None):
    adj = collections.defaultdict(set)
    for line in (d / "edges").read_text().splitlines():
        a, _, b, _ = line.split("\t")
        if a not in s or b not in s:
            raise ValueError((a, b))
        if a != b:
            adj[a].add(b)
            adj[b].add(a)
    for a, b in extra:
        if a != b:
            adj[a].add(b)
            adj[b].add(a)
    order = lambda score: sorted(score, key=lambda k: (-score[k], k))
    base = order(s)
    g = s.copy()
    for a in base[:10]:
        for b in sorted(adj.get(a, ())):
            g[b] += 0.25 * s[a] / len(adj[a])
    for k, v in (bonus or {}).items():
        g[k] += v
    return base, order(g), len(adj)


def rank(d, q, skipped):
    return rerank(d, lexical(d, q, skipped))
