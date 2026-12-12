"""Run with python evaluate.py /path/to/syntax_baseline."""

import pathlib, json, tempfile, subprocess, sys
from collections import Counter
from syntax import dump, snapshot, lineage

files = {
    "lib.rs": """use crate::other::helper as alias;
fn helper<T>() {}
fn ghost() {}
struct A;
struct B;
impl A {
 fn run() {
  helper::<u8>();
  // ghost();
  let _ = "ghost()";
  invoke!(ghost());
 }
}
impl B {
 fn run() { alias(); }
}
fn outer() {
 fn nested() { ghost(); }
 nested();
 run();
}
""",
    "widget.ts": """function paint() {}
const draw = () => { paint(); };
""",
    "view.tsx": """function render() { return <span/>; }
function app() { render(); }
""",
}


def snap(data, rev="a"):
    return snapshot("fixture", rev, data)


def check():
    a = snap(files)
    assert not a["parse_errors"]
    assert dump(a) == dump(snap(dict(reversed(list(files.items())))))
    assert any(e["status"] == "ambiguous" and e["text"] == "run" for e in a["edges"])
    assert any(e["status"] == "unresolved" and e["text"] == "alias" for e in a["edges"])
    assert len({dump(n["key"]) for n in a["nodes"] if n["key"][-1] == "run"}) == 2
    assert snap({"bad.rs": "fn broken("})["parse_errors"] == ["bad.rs"]
    shifted = snap({"a.rs": "fn early(){let _ = 0;}", **files}, "b")
    assert lineage(json.loads(dump(a)), shifted) == lineage(a, shifted)
    assert [e[0] for e in lineage(a, shifted)] == ["added"]
    s = {"a.rs": "fn old(){go();}"}
    old = snap(s)
    for file, name, status in [
        ("b.rs", "old", "possible-move-or-rename"),
        ("a.rs", "new", "possible-move-or-rename"),
    ]:
        assert (
            lineage(old, snap({file: "fn " + name + "(){go();}"}, "b"))[-1][0] == status
        )
    assert lineage(old, snap({**s, "b.rs": s["a.rs"]}, "b"))[0][0] == "possible-copy"
    assert lineage(old, snap({}, "b"))[0][0] == "removed"
    assert lineage(snap({}, "b"), snap(s, "c"))[0][0] == "added"
    assert (
        lineage(old, snap({"a.rs": "fn x(){go();} fn y(){go();}"}, "b"))[-1][0]
        == "ambiguous"
    )
    assert all(n["collision"] for n in snap({"a.rs": "fn x(){} fn x(){}"})["nodes"])


def measure():
    # Hand-labelled function and call multisets projected to common path/name coordinates.
    expected = Counter(
        ("fn", p, n)
        for p, names in [
            ("lib.rs", "helper ghost run run outer nested"),
            ("widget.ts", "paint draw"),
            ("view.tsx", "render app"),
        ]
        for n in names.split()
    )
    for p, src, dst in [
        ("lib.rs", "run", "helper"),
        ("lib.rs", "nested", "ghost"),
        ("lib.rs", "outer", "nested"),
        ("widget.ts", "draw", "paint"),
        ("view.tsx", "app", "render"),
    ]:
        expected["call", p, src, p, dst] += 1
    with tempfile.TemporaryDirectory() as d:
        src = pathlib.Path(d) / "src"
        src.mkdir()
        for p, s in files.items():
            (src / p).write_text(s)
        out = subprocess.check_output(
            [str(pathlib.Path(sys.argv[1]).resolve())], cwd=d, text=True
        )
        baseline = Counter(tuple(line.split("\t")) for line in out.splitlines())
    graph = snap(files)
    keys = [(n["key"][1], n["key"][-1]) for n in graph["nodes"]]
    ast = Counter(("fn", *key) for key in keys)
    for e in graph["edges"]:
        if e["status"] == "candidate":
            ast["call", *keys[e["src"]], *keys[e["targets"][0]]] += 1
    for label, result in [("heuristic", baseline), ("syntax", ast)]:
        for kind in ["fn", "call"]:
            count = lambda c: sum(v for k, v in c.items() if k[0] == kind)
            tp = count(expected & result)
            print(
                label,
                kind,
                "matched/predicted/reference",
                tp,
                count(result),
                count(expected),
            )
    assert ast == expected, (ast - expected, expected - ast)


if __name__ == "__main__":
    check()
    measure()
