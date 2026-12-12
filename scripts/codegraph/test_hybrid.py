"""Optional syntax and shadow scoring regression tests."""

from syntax import snapshot
from hybrid import resolve

g = snapshot(
    "fixture",
    "pin",
    {
        "a.rs": """struct A;
impl A {
 fn start(&self) { self.go(); Self::go(); B::go(); other.go(); plain(); }
 fn go(&self) {}
}
fn plain() {}
""",
        "b.rs": "struct B; impl B { fn go() {} }",
    },
)
assert not g["parse_errors"]
assert [(g["nodes"][b]["key"][1], kind) for a, b, kind in resolve(g)] == [
    ("a.rs", "owner"),
    ("a.rs", "owner"),
    ("b.rs", "owner"),
    ("a.rs", "bare"),
]
collision = snapshot(
    "fixture",
    "pin",
    {"a.rs": "impl A {fn x(){A::go();} fn go(){} }", "b.rs": "impl A { fn go(){} }"},
)
assert not list(resolve(collision))
