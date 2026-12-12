from ranking import rank
import tempfile
from pathlib import Path

with tempfile.TemporaryDirectory() as d:
    root = Path(d)
    src = root / "crates"
    src.mkdir()
    for n in "abc":
        (src / (n + ".rs")).write_text("fn " + n + "() {}")
    (src / "c.rs").write_text("fn target() {}")
    e = root / "edges"
    e.write_text("c.rs\ttarget\tb.rs\tb\n")
    args = root, "target", []
    base, graph, linked = rank(*args)
    assert (
        base == ["c.rs", "a.rs", "b.rs"]
        and graph == ["c.rs", "b.rs", "a.rs"]
        and linked == 2
    )
    assert rank(*args) == rank(*args)
    e.write_text("wrong.rs\ttarget\tb.rs\tb\n")
    try:
        rank(*args)
    except ValueError:
        pass
    else:
        raise AssertionError("bad path accepted")
