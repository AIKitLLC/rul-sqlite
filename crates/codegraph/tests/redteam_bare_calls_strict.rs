//! Red team (#452): a bare `name(..)` call inside a method.
//!
//! In Rust, Python, Go, TypeScript/JavaScript and PHP a bare call can never
//! mean "the method `name` on my own type"; that needs `self.` / `this.` /
//! `Self::` / a receiver. Linking it to the method invents recursion and
//! drops the real edge, so impact queries under-report callers.
//!
//! Java, Kotlin and C++ do have an implicit receiver: the `control_*` tests
//! pin that, and genuine recursion, so a fix cannot over-correct.

mod redteam;

use redteam::{assert_cached_calls, assert_calls, files};
use rulite_codegraph::ingest_c_cpp::ingest_c_cpp_files;
use rulite_codegraph::ingest_go::ingest_go_files;
use rulite_codegraph::ingest_jvm::ingest_jvm_files;
use rulite_codegraph::ingest_php::ingest_php_files;
use rulite_codegraph::ingest_py::ingest_py_files;
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::ingest_ts_files;
use rulite_codegraph::{build_report, ingest_dir, ingest_rust_files};

const KERNELS: (&str, &str) = (
    "crates/kernels/src/lib.rs",
    "pub fn total(v: &[f64]) -> f64 { v[0] }\n",
);

// ---- Rust ----

#[test]
fn rust_method_delegating_to_imported_fn_of_same_name() {
    let g = ingest_rust_files(&files(&[
        KERNELS,
        (
            "crates/engine/src/lib.rs",
            "use kernels::total;\npub struct Engine;\nimpl Engine {\n    pub fn total(&self) -> f64 {\n        total(&[1.0])\n    }\n}\n",
        ),
    ]));
    assert_calls(
        &g,
        &["crates/engine/src/lib.rs#Engine.total -> crates/kernels/src/lib.rs#total"],
    );
}

#[test]
fn rust_bare_call_is_not_a_sibling_method() {
    let g = ingest_rust_files(&files(&[
        KERNELS,
        (
            "crates/engine/src/lib.rs",
            "use kernels::total;\npub struct Engine;\nimpl Engine {\n    pub fn run(&self) -> f64 {\n        total(&[1.0])\n    }\n    pub fn total(&self) -> f64 {\n        0.0\n    }\n}\n",
        ),
    ]));
    assert_calls(
        &g,
        &["crates/engine/src/lib.rs#Engine.run -> crates/kernels/src/lib.rs#total"],
    );
}

#[test]
fn rust_external_fn_of_same_name_adds_no_edge() {
    let g = ingest_rust_files(&files(&[(
        "crates/engine/src/lib.rs",
        "use external_crate::flush;\npub struct Engine;\nimpl Engine {\n    pub fn flush(&self) {\n        flush()\n    }\n}\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
fn rust_delegation_does_not_invent_a_cycle() {
    let g = ingest_rust_files(&files(&[
        (
            "crates/kernels/src/lib.rs",
            "pub fn ping() {}\npub fn pong() {}\n",
        ),
        (
            "crates/engine/src/lib.rs",
            "use kernels::{ping, pong};\npub struct Engine;\nimpl Engine {\n    pub fn ping(&self) {\n        pong()\n    }\n    pub fn pong(&self) {\n        ping()\n    }\n}\n",
        ),
    ]));
    assert!(
        build_report(&g).sccs.is_empty(),
        "phantom cycle: {:?}",
        redteam::calls(&g)
    );
}

#[test]
fn rust_trait_impl_delegating_to_imported_fn() {
    let g = ingest_rust_files(&files(&[
        KERNELS,
        (
            "crates/engine/src/lib.rs",
            "use kernels::total;\npub trait Sum {\n    fn total(&self) -> f64;\n}\npub struct Engine;\nimpl Sum for Engine {\n    fn total(&self) -> f64 {\n        total(&[1.0])\n    }\n}\n",
        ),
    ]));
    let got = redteam::calls(&g);
    assert!(
        got.iter()
            .any(|e| e.ends_with("-> crates/kernels/src/lib.rs#total")),
        "real edge lost: {got:?}"
    );
}

/// Same shape as `Engine::group_by_multi` in this repo, through the real
/// directory walk and `Cargo.toml` crate names.
#[test]
fn rust_cargo_workspace_on_disk_keeps_the_cross_crate_edge() {
    let root = std::env::temp_dir().join(format!("rulite-redteam-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let write = |p: &str, s: &str| {
        let p = root.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    };
    write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    write(
        "crates/kernels/Cargo.toml",
        "[package]\nname = \"acme-kernels\"\nversion = \"0.1.0\"\n",
    );
    write(KERNELS.0, KERNELS.1);
    write(
        "crates/engine/Cargo.toml",
        "[package]\nname = \"acme-engine\"\nversion = \"0.1.0\"\n[dependencies]\nacme-kernels = { path = \"../kernels\" }\n",
    );
    write(
        "crates/engine/src/lib.rs",
        "use acme_kernels::total;\npub struct Engine;\nimpl Engine {\n    pub fn total(&self) -> f64 {\n        total(&[1.0])\n    }\n}\n",
    );
    let g = ingest_dir(&root);
    let _ = std::fs::remove_dir_all(&root);
    assert_calls(
        &g.unwrap(),
        &["crates/engine/src/lib.rs#Engine.total -> crates/kernels/src/lib.rs#total"],
    );
}

#[test]
fn control_rust_same_file_free_fn_wins_over_method() {
    let g = ingest_rust_files(&files(&[(
        "crates/a/src/lib.rs",
        "pub fn go() {}\npub struct A;\nimpl A {\n    pub fn go(&self) {\n        go()\n    }\n}\n",
    )]));
    assert_calls(&g, &["crates/a/src/lib.rs#A.go -> crates/a/src/lib.rs#go"]);
}

#[test]
fn control_rust_genuine_recursion_survives() {
    let g = ingest_rust_files(&files(&[(
        "crates/a/src/lib.rs",
        "pub fn down(n: u32) {\n    down(n - 1)\n}\npub struct A;\nimpl A {\n    pub fn walk(&self) {\n        self.walk()\n    }\n    pub fn make() {\n        Self::make()\n    }\n}\n",
    )]));
    assert_calls(
        &g,
        &[
            "crates/a/src/lib.rs#down -> crates/a/src/lib.rs#down",
            "crates/a/src/lib.rs#A.walk -> crates/a/src/lib.rs#A.walk",
            "crates/a/src/lib.rs#A.make -> crates/a/src/lib.rs#A.make",
        ],
    );
}

#[test]
fn rust_bare_call_is_not_another_types_method() {
    let g = ingest_rust_files(&files(&[
        (
            "crates/a/src/cache.rs",
            "pub struct Cache;\nimpl Cache {\n    pub fn evict_all(&self) {}\n}\n",
        ),
        (
            "crates/a/src/lib.rs",
            "use external_crate::evict_all;\npub fn run() {\n    evict_all()\n}\n",
        ),
    ]));
    assert_calls(&g, &[]);
}

/// A nested `fn` carries the impl's scope in the graph but is called bare, from
/// its enclosing function, from itself and from functions nested beside it.
#[test]
fn control_rust_fn_nested_in_method_is_called_bare() {
    let g = ingest_rust_files(&files(&[(
        "crates/a/src/lib.rs",
        "pub struct A;\nimpl A {\n    pub fn run(&self) {\n        step(3);\n        fn step(n: u32) {\n            step(n - 1);\n            leaf();\n        }\n        fn leaf() {\n        }\n    }\n}\n",
    )]));
    assert_calls(
        &g,
        &[
            "crates/a/src/lib.rs#A.run -> crates/a/src/lib.rs#A.step",
            "crates/a/src/lib.rs#A.step -> crates/a/src/lib.rs#A.step",
            "crates/a/src/lib.rs#A.step -> crates/a/src/lib.rs#A.leaf",
        ],
    );
}

#[test]
fn rust_nested_fn_is_not_visible_from_a_sibling_method() {
    let g = ingest_rust_files(&files(&[
        KERNELS,
        (
            "crates/engine/src/lib.rs",
            "use kernels::total;\npub struct Engine;\nimpl Engine {\n    pub fn a(&self) -> f64 {\n        fn total(n: u32) -> f64 {\n            0.0\n        }\n        total(1)\n    }\n    pub fn b(&self) -> f64 {\n        total(&[1.0])\n    }\n}\n",
        ),
    ]));
    assert_calls(
        &g,
        &[
            "crates/engine/src/lib.rs#Engine.a -> crates/engine/src/lib.rs#Engine.total",
            "crates/engine/src/lib.rs#Engine.b -> crates/kernels/src/lib.rs#total",
        ],
    );
}

#[test]
fn control_rust_fns_in_mod_blocks_are_called_bare() {
    let g = ingest_rust_files(&files(&[(
        "crates/a/src/lib.rs",
        "pub fn base() {}\nmod inner {\n    pub fn one() {\n        two();\n        super::base();\n    }\n    fn two() {\n    }\n}\n",
    )]));
    assert_calls(
        &g,
        &[
            "crates/a/src/lib.rs#one -> crates/a/src/lib.rs#two",
            "crates/a/src/lib.rs#one -> crates/a/src/lib.rs#base",
        ],
    );
}

/// `crate::`, `super::` and `self::` name a module item, never a method.
#[test]
fn rust_module_path_call_is_not_the_own_method() {
    let g = ingest_rust_files(&files(&[
        ("crates/a/src/lib.rs", "pub fn total() -> f64 { 0.0 }\n"),
        (
            "crates/a/src/engine.rs",
            "pub struct Engine;\nimpl Engine {\n    pub fn total(&self) -> f64 {\n        crate::total()\n    }\n}\n",
        ),
    ]));
    assert_calls(
        &g,
        &["crates/a/src/engine.rs#Engine.total -> crates/a/src/lib.rs#total"],
    );
}

// ---- Python ----

#[test]
fn python_method_delegating_to_imported_fn_of_same_name() {
    let g = ingest_py_files(&files(&[
        ("app/store.py", "def save(row):\n    return row\n"),
        (
            "app/model.py",
            "from app.store import save\n\nclass Model:\n    def save(self):\n        return save(self)\n",
        ),
    ]));
    assert_calls(&g, &["app/model.py#Model.save -> app/store.py#save"]);
}

#[test]
fn python_bare_call_is_not_a_sibling_method() {
    let g = ingest_py_files(&files(&[
        ("app/store.py", "def save(row):\n    return row\n"),
        (
            "app/model.py",
            "from app.store import save\n\nclass Model:\n    def run(self):\n        return save(self)\n\n    def save(self):\n        return 1\n",
        ),
    ]));
    assert_calls(&g, &["app/model.py#Model.run -> app/store.py#save"]);
}

#[test]
fn control_python_nested_def_in_method_is_called_bare() {
    let g = ingest_py_files(&files(&[(
        "app/model.py",
        "class Model:\n    def run(self):\n        def step(n):\n            leaf()\n            return step(n - 1)\n        def leaf():\n            return 1\n        return step(3)\n",
    )]));
    assert_calls(
        &g,
        &[
            "app/model.py#Model.run -> app/model.py#Model.step",
            "app/model.py#Model.step -> app/model.py#Model.step",
            "app/model.py#Model.step -> app/model.py#Model.leaf",
        ],
    );
}

/// The method of a class nested in a function is still a method.
#[test]
fn python_method_of_a_local_class_is_not_called_bare() {
    let g = ingest_py_files(&files(&[(
        "app/model.py",
        "from vendor import save\n\ndef build():\n    class Model:\n        def save(self):\n            return save(self)\n    return Model\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
fn python_bare_call_is_not_an_inherited_method() {
    let g = ingest_py_files(&files(&[(
        "app/model.py",
        "from vendor import save\n\nclass Base:\n    def save(self):\n        return 1\n\nclass Model(Base):\n    def run(self):\n        return save(self)\n",
    )]));
    assert_calls(&g, &[]);
}

// ---- Go ----

#[test]
fn go_method_delegating_to_package_fn_of_same_name() {
    let g = ingest_go_files(&files(&[
        (
            "calc/sum.go",
            "package calc\n\nfunc Total(v []int) int {\n\treturn v[0]\n}\n",
        ),
        (
            "calc/engine.go",
            "package calc\n\ntype Engine struct{}\n\nfunc (e *Engine) Total() int {\n\treturn Total([]int{1})\n}\n",
        ),
    ]));
    assert_calls(&g, &["calc/engine.go#Engine.Total -> calc/sum.go#Total"]);
}

#[test]
fn go_bare_call_is_not_another_types_method() {
    let g = ingest_go_files(&files(&[(
        "calc/engine.go",
        "package calc\n\ntype Engine struct{}\n\nfunc (e *Engine) Total() int {\n\treturn 1\n}\n\nfunc Run() int {\n\treturn Total()\n}\n",
    )]));
    assert_calls(&g, &[]);
}

// ---- TypeScript ----

#[cfg(feature = "ts-ast")]
#[test]
fn ts_method_delegating_to_imported_fn_of_same_name() {
    let g = ingest_ts_files(&files(&[
        (
            "src/store.ts",
            "export function save(x: number): number { return x; }\n",
        ),
        (
            "src/model.ts",
            "import { save } from './store';\nexport class Model {\n  save(): number {\n    return save(1);\n  }\n}\n",
        ),
    ]));
    assert_calls(&g, &["src/model.ts#Model.save -> src/store.ts#save"]);
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_bare_call_is_not_a_sibling_method() {
    let g = ingest_ts_files(&files(&[
        (
            "src/store.ts",
            "export function save(x: number): number { return x; }\n",
        ),
        (
            "src/model.ts",
            "import { save } from './store';\nexport class Model {\n  run(): number {\n    return save(1);\n  }\n  save(): number {\n    return 0;\n  }\n}\n",
        ),
    ]));
    assert_calls(&g, &["src/model.ts#Model.run -> src/store.ts#save"]);
}

#[cfg(feature = "ts-ast")]
#[test]
fn control_ts_function_nested_in_method_is_called_bare() {
    let g = ingest_ts_files(&files(&[(
        "src/model.ts",
        "export class Model {\n  run(): number {\n    const leaf = () => 1;\n    function step(n: number): number {\n      leaf();\n      return step(n - 1);\n    }\n    return step(3);\n  }\n}\n",
    )]));
    assert_calls(
        &g,
        &[
            "src/model.ts#Model.run -> src/model.ts#Model.step",
            "src/model.ts#Model.step -> src/model.ts#Model.step",
            "src/model.ts#Model.step -> src/model.ts#leaf",
        ],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_bare_call_is_not_an_object_literal_method() {
    let g = ingest_ts_files(&files(&[(
        "src/api.ts",
        "import { save } from 'vendor';\nexport const api = {\n  save: (x: number) => save(x),\n};\nexport function run() {\n  save(1);\n}\n",
    )]));
    assert_calls(&g, &[]);
}

/// Destructuring is the one way to call an object's method bare.
#[cfg(feature = "ts-ast")]
#[test]
fn control_ts_destructured_object_method_is_called_bare() {
    let g = ingest_ts_files(&files(&[(
        "src/api.ts",
        "const api = {\n  save: (x: number) => x,\n};\nexport function run() {\n  const { save } = api;\n  save(1);\n}\n",
    )]));
    assert_calls(&g, &["src/api.ts#run -> src/api.ts#api.save"]);
}

#[cfg(feature = "ts-ast")]
#[test]
fn js_method_delegating_to_a_required_fn_of_same_name() {
    let g = ingest_ts_files(&files(&[
        (
            "src/store.js",
            "function save(x) { return x; }\nmodule.exports = { save };\n",
        ),
        (
            "src/model.js",
            "const { save } = require('./store');\nclass Model {\n  save() {\n    return save(1);\n  }\n}\nmodule.exports = Model;\n",
        ),
    ]));
    assert_calls(&g, &["src/model.js#Model.save -> src/store.js#save"]);
}

// ---- PHP ----

#[test]
fn php_method_delegating_to_global_fn_of_same_name() {
    let g = ingest_php_files(&files(&[
        (
            "src/helpers.php",
            "<?php\nfunction render_page($x) {\n    return $x;\n}\n",
        ),
        (
            "src/View.php",
            "<?php\nclass View {\n    public function render_page() {\n        return render_page(1);\n    }\n}\n",
        ),
    ]));
    assert_calls(
        &g,
        &["src/View.php#View.render_page -> src/helpers.php#render_page"],
    );
}

/// A named function declared in a method body is global once the method has run.
#[test]
fn control_php_function_nested_in_method_is_called_bare() {
    let g = ingest_php_files(&files(&[(
        "src/View.php",
        "<?php\nclass View {\n    public function boot() {\n        function render_row($x) {\n            return $x;\n        }\n        return render_row(1);\n    }\n    public function later() {\n        return render_row(2);\n    }\n}\n",
    )]));
    assert_calls(
        &g,
        &[
            "src/View.php#View.boot -> src/View.php#View.render_row",
            "src/View.php#View.later -> src/View.php#View.render_row",
        ],
    );
}

// ---- Implicit-receiver languages: must keep working ----

#[test]
fn control_java_bare_call_is_the_own_method() {
    let g = ingest_jvm_files(&files(&[(
        "src/main/java/acme/A.java",
        "package acme;\npublic class A {\n    void walk(int n) {\n        walk(n - 1);\n        step();\n    }\n    void step() {\n    }\n}\n",
    )]));
    assert_calls(
        &g,
        &[
            "src/main/java/acme/A.java#A.walk -> src/main/java/acme/A.java#A.walk",
            "src/main/java/acme/A.java#A.walk -> src/main/java/acme/A.java#A.step",
        ],
    );
}

#[test]
fn control_cpp_bare_call_is_the_own_method() {
    let g = ingest_c_cpp_files(&files(&[(
        "src/a.cpp",
        "class A {\npublic:\n    void walk(int n) {\n        walk(n - 1);\n        step();\n    }\n    void step() {\n    }\n};\n",
    )]));
    assert_calls(
        &g,
        &[
            "src/a.cpp#A.walk -> src/a.cpp#A.walk",
            "src/a.cpp#A.walk -> src/a.cpp#A.step",
        ],
    );
}

// ---- Per-file unit cache ----

#[test]
fn cached_rust_ingest_resolves_bare_calls_like_uncached() {
    assert_cached_calls(
        "rs-cache",
        "rust",
        &[
            ("lib.rs", KERNELS.1),
            (
                "engine.rs",
                "use crate::total;\npub struct Engine;\nimpl Engine {\n    pub fn total(&self) -> f64 {\n        fn step() {}\n        step();\n        total(&[1.0])\n    }\n}\n",
            ),
        ],
        &[
            "engine.rs#Engine.total -> engine.rs#Engine.step",
            "engine.rs#Engine.total -> lib.rs#total",
        ],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn cached_ts_ingest_resolves_bare_calls_like_uncached() {
    assert_cached_calls(
        "ts-cache",
        "ts",
        &[
            ("store.ts", "export function save(x: number): number { return x; }\n"),
            (
                "model.ts",
                "import { save } from './store';\nexport class Model {\n  save(): number {\n    function step() { return 1; }\n    step();\n    return save(1);\n  }\n}\n",
            ),
        ],
        &[
            "model.ts#Model.save -> model.ts#Model.step",
            "model.ts#Model.save -> store.ts#save",
        ],
    );
}

// ---- Functions declared around the caller ----

const PY_DECOY: (&str, &str) = (
    "lib/other.py",
    "def step(x):\n    return x\n\ndef log(x):\n    return x\n",
);
#[cfg(feature = "ts-ast")]
const TS_DECOY: (&str, &str) = (
    "lib/other.ts",
    "export function step() {}\nexport function save(x) { return x; }\nexport function Row() { return null; }\n",
);
const RS_DECOY: (&str, &str) = (
    "crates/other/src/lib.rs",
    "pub fn step(x: u8) -> u8 { x }\n",
);

/// Each `src` is ingested next to a free function of the called name in an unrelated
/// file; the calls must be exactly `want`.
#[cfg(feature = "ts-ast")]
#[track_caller]
fn assert_ts(src: &str, want: &[&str]) {
    assert_calls(
        &ingest_ts_files(&files(&[TS_DECOY, ("src/a.tsx", src)])),
        want,
    );
}

#[track_caller]
fn assert_py(src: &str, want: &[&str]) {
    assert_calls(
        &ingest_py_files(&files(&[PY_DECOY, ("app/a.py", src)])),
        want,
    );
}

#[track_caller]
fn assert_rs(src: &str, want: &[&str]) {
    assert_calls(
        &ingest_rust_files(&files(&[RS_DECOY, ("crates/a/src/lib.rs", src)])),
        want,
    );
}

#[track_caller]
fn assert_go(src: &str, want: &[&str]) {
    let decoy = (
        "other/b.go",
        "package other\n\nfunc step(x int) int {\n\treturn x\n}\n",
    );
    assert_calls(&ingest_go_files(&files(&[decoy, ("calc/a.go", src)])), want);
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_closures_reach_a_function_nested_in_the_method() {
    // An arrow const, declared above the function it calls.
    assert_ts(
        "export class A {\n  run() {\n    const go = () => { step(); };\n    function step() {}\n    go();\n  }\n}\n",
        &[
            "src/a.tsx#A.run -> src/a.tsx#go",
            "src/a.tsx#go -> src/a.tsx#A.step",
        ],
    );
    // An object-literal handler.
    assert_ts(
        "export class A {\n  run() {\n    function step() {}\n    const h = { click: () => step() };\n    return h;\n  }\n}\n",
        &["src/a.tsx#h.click -> src/a.tsx#A.step"],
    );
    // A method of a local class.
    assert_ts(
        "export class A {\n  run() {\n    function step() {}\n    class H { go() { step(); } }\n    return new H();\n  }\n}\n",
        &["src/a.tsx#H.go -> src/a.tsx#A.step"],
    );
    // JSX in an arrow component.
    assert_ts(
        "export class Page {\n  render() {\n    function Row() { return null; }\n    const Table = () => <Row />;\n    return <Table />;\n  }\n}\n",
        &[
            "src/a.tsx#Page.render -> src/a.tsx#Table",
            "src/a.tsx#Table -> src/a.tsx#Page.Row",
        ],
    );
}

#[test]
fn python_local_class_method_reaches_a_nested_def() {
    assert_py(
        "class T:\n    def test_it(self):\n        def log(x):\n            return x\n        class H:\n            def do_GET(self):\n                log(1)\n        return H\n",
        &["app/a.py#H.do_GET -> app/a.py#T.log"],
    );
}

#[test]
fn rust_local_trait_and_mod_reach_a_nested_fn() {
    assert_rs(
        "pub struct A;\nimpl A {\n    pub fn go(&self) {\n        fn step(x: u8) -> u8 {\n            x\n        }\n        trait T {\n            fn hop(&self) {\n                step(1);\n            }\n        }\n    }\n}\n",
        &["crates/a/src/lib.rs#A.hop -> crates/a/src/lib.rs#A.step"],
    );
    assert_rs(
        "pub struct A;\nimpl A {\n    pub fn go(&self) {\n        mod m {\n            pub fn hop() {\n                step(1);\n            }\n            fn step(x: u8) -> u8 {\n                x\n            }\n        }\n        m::hop();\n    }\n}\n",
        &[
            "crates/a/src/lib.rs#A.go -> crates/a/src/lib.rs#A.hop",
            "crates/a/src/lib.rs#A.hop -> crates/a/src/lib.rs#A.step",
        ],
    );
}

// ---- Local names for a function ----

#[test]
fn a_local_alias_of_an_own_method_is_that_method() {
    assert_py(
        "class A:\n    def run(self):\n        step = self.step\n        for i in range(3):\n            step(i)\n    def step(self, i):\n        return i\n",
        &["app/a.py#A.run -> app/a.py#A.step"],
    );
    assert_go(
        "package calc\n\ntype E struct{}\n\nfunc (e *E) Run() int {\n\tstep := e.step\n\treturn step(1)\n}\n\nfunc (e *E) step(x int) int {\n\treturn x\n}\n",
        &["calc/a.go#E.Run -> calc/a.go#E.step"],
    );
    assert_rs(
        "pub struct A;\nimpl A {\n    pub fn run(&self) -> u8 {\n        let step = Self::step;\n        step(1)\n    }\n    fn step(x: u8) -> u8 {\n        x\n    }\n}\n",
        &["crates/a/src/lib.rs#A.run -> crates/a/src/lib.rs#A.step"],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_local_alias_of_an_own_method_is_that_method() {
    for bind in [
        "const step = this.step;",
        "const step = this.step.bind(this);",
        "const { step } = this;",
        "const { step: other, step } = this;",
    ] {
        assert_ts(
            &format!("export class A {{\n  run() {{ {bind} step(); }}\n  step() {{}}\n}}\n"),
            &["src/a.tsx#A.run -> src/a.tsx#A.step"],
        );
    }
    // Inherited, and under another name.
    assert_ts(
        "class B { step() {} }\nexport class A extends B {\n  run() { const { step: next } = this; next(); }\n}\n",
        &["src/a.tsx#A.run -> src/a.tsx#B.step"],
    );
}

#[test]
fn python_local_value_is_not_a_free_function_of_that_name() {
    for body in [
        "def run(step):\n    step(1)\n",
        "def run(a, *, step=None):\n    step(1)\n",
        "def run(\n    a,\n    step,\n):\n    step(1)\n",
        "def run(xs):\n    for step in xs:\n        step(1)\n",
        "def run(xs):\n    for i, step in xs:\n        step(1)\n",
        "def run(xs):\n    with xs as step:\n        step(1)\n",
        "def run(xs):\n    step = xs.pop()\n    step(1)\n",
        "def run(xs):\n    step, rest = xs\n    step(1)\n",
        "def run(xs):\n    return [step(1) for step in xs]\n",
        "def run(step):\n    def inner():\n        step(1)\n    return inner\n",
    ] {
        assert_py(body, &[]);
    }
}

#[test]
fn control_python_free_function_is_still_called() {
    let edge = &["app/a.py#run -> lib/other.py#step"][..];
    for body in [
        // Not bindings of `step`.
        "from lib.other import step\ndef run(x):\n    y = step(x)\n    return y\n",
        "from lib.other import step\ndef run(x):\n    return step(\n        step = x,\n    )\n",
        "from lib.other import step\ndef run(x):\n    x.step = 1\n    return step(x)\n",
        "from lib.other import step\ndef other(step):\n    return 1\ndef run(x):\n    return step(x)\n",
        // The same function under its own name.
        "from lib import other\ndef run(x, step=other.step):\n    return step(x)\n",
    ] {
        assert_py(body, edge);
    }
}

#[test]
fn rust_local_value_is_not_a_free_function_of_that_name() {
    for body in [
        "pub fn run(step: impl Fn(u8) -> u8) {\n    step(1);\n}\n",
        "pub fn run<F: Fn(u8) -> u8>(step: F) {\n    step(1);\n}\n",
        "pub fn run() {\n    let step = |x: u8| x;\n    step(1);\n}\n",
        "pub fn run() {\n    let step = |x: u8| {\n        x\n    };\n    step(1);\n}\n",
        "pub fn run(fs: Vec<fn(u8) -> u8>) {\n    for step in fs {\n        step(1);\n    }\n}\n",
        "pub fn run(f: Option<fn(u8) -> u8>) {\n    if let Some(step) = f {\n        step(1);\n    }\n}\n",
        "pub fn run(f: Option<fn(u8) -> u8>) {\n    let Some(step) = f else {\n        return;\n    };\n    step(1);\n}\n",
    ] {
        assert_rs(body, &[]);
    }
}

#[test]
fn control_rust_free_function_is_still_called() {
    let edge = &["crates/a/src/lib.rs#run -> crates/other/src/lib.rs#step"][..];
    for body in [
        // The initialiser runs before the name is bound.
        "use other::step;\npub fn run() -> u8 {\n    let step = step(1);\n    step\n}\n",
        "use other::step;\npub fn run() -> u8 {\n    let step = [1]\n        .iter()\n        .map(|x| step(*x))\n        .sum();\n    step\n}\n",
        // The binding ended with its block.
        "use other::step;\npub fn run(ok: bool) {\n    if ok {\n        let step = 1;\n        drop(step);\n    }\n    step(1);\n}\n",
        "use other::step;\npub fn run() {\n    let brace = \"}\";\n    step(1);\n}\n",
        "pub fn run() {\n    let step = other::step;\n    step(1);\n}\n",
    ] {
        assert_rs(body, edge);
    }
}

#[test]
fn go_local_value_is_not_a_package_function_of_that_name() {
    for body in [
        "func Run(step func(int) int) {\n\tstep(1)\n}\n",
        "func Run(a int, step func(int) int) {\n\tstep(1)\n}\n",
        "func Run() {\n\tstep := func(x int) int { return x }\n\tstep(1)\n}\n",
        "func Run() {\n\tvar step func(int) int\n\tstep(1)\n}\n",
        "func Run(fs []func(int) int) {\n\tfor _, step := range fs {\n\t\tstep(1)\n\t}\n}\n",
        "func Run() {\n\tif step, ok := get(); ok {\n\t\tstep(1)\n\t}\n}\n",
    ] {
        assert_go(&format!("package calc\n\n{body}"), &[]);
        // Also next to a function of that name in the same file.
        let own = format!("package calc\n\n{body}\nfunc step(x int) int {{\n\treturn x\n}}\n");
        assert_go(&own, &[]);
    }
}

#[test]
fn control_go_package_function_is_still_called() {
    for body in [
        "func Run() {\n\tstep := step(1)\n\t_ = step\n}\n",
        "func Run(ok bool) {\n\tif ok {\n\t\tstep := 1\n\t\t_ = step\n\t}\n\tstep(1)\n}\n",
    ] {
        assert_go(
            &format!("package calc\n\n{body}\nfunc step(x int) int {{\n\treturn x\n}}\n"),
            &["calc/a.go#Run -> calc/a.go#step"],
        );
    }
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_local_value_is_not_a_free_function_of_that_name() {
    for body in [
        "export function run(save) { save(1); }\n",
        "export function run({ save }) { save(1); }\n",
        "export const run = (save) => save(1);\n",
        "export function run() { const save = make(); save(1); }\n",
        "export function run() { let save; save(1); }\n",
        "export function run(xs) { for (const save of xs) { save(1); } }\n",
        "export function run() { try { } catch (save) { save(1); } }\n",
        "export class A { run(save) { save(1); } }\n",
        "export class A { run(save) { return [1].map((x) => save(x)); } }\n",
    ] {
        assert_ts(body, &[]);
    }
}

#[cfg(feature = "ts-ast")]
#[test]
fn control_ts_free_function_is_still_called() {
    for body in [
        // The binding ended with its block, or was in another function.
        "import { save } from '../lib/other';\nexport function run(ok) { if (ok) { const save = 1; } save(1); }\n",
        "import { save } from '../lib/other';\nexport function other(save) {}\nexport function run() { save(1); }\n",
        // A function type binds nothing.
        "import { save } from '../lib/other';\nexport function run(f: (save: number) => void) { save(1); }\n",
    ] {
        assert_ts(body, &["src/a.tsx#run -> lib/other.ts#save"]);
    }
    // A closure is a function node of its own.
    assert_ts(
        "export function run() { const save = (x) => x; save(1); }\n",
        &["src/a.tsx#run -> src/a.tsx#save"],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_destructured_member_is_called_bare() {
    let api = "const api = { save: (x) => x };\n";
    for body in [
        "export function run() { const { save = null } = api; save(1); }\n",
        "export function run() { let save; ({ save } = api); save(1); }\n",
        "export function run() { const { save: put } = api; put(1); }\n",
        "export function run() { const save = api.save; save(1); }\n",
        "const { save } = api;\nexport function run() { save(1); }\n",
    ] {
        assert_ts(
            &format!("{api}{body}"),
            &["src/a.tsx#run -> src/a.tsx#api.save"],
        );
    }
}

#[cfg(feature = "ts-ast")]
#[test]
fn js_required_member_is_the_exported_one() {
    for (api, member) in [
        (
            "const api = { store: (x) => x };\nmodule.exports = api;\n",
            "api.store",
        ),
        (
            "class Api { static store(x) { return x; } }\nmodule.exports = Api;\n",
            "Api.store",
        ),
        (
            "function store(x) { return x; }\nmodule.exports = { store };\n",
            "store",
        ),
    ] {
        let g = ingest_ts_files(&files(&[
            ("src/api.js", api),
            (
                "src/run.js",
                "const { store } = require('./api');\nfunction run() { return store(1); }\n",
            ),
        ]));
        assert_calls(&g, &[&format!("src/run.js#run -> src/api.js#{member}")]);
    }
}

#[test]
fn php_function_nested_in_a_method_is_global() {
    let nested = (
        "a.php",
        "<?php\nclass V {\n    public function boot() {\n        function render_row($x) {\n            return $x;\n        }\n    }\n}\n",
    );
    let caller = ("b.php", "<?php\nfunction run() {\n    render_row(1);\n}\n");
    let g = ingest_php_files(&files(&[nested, caller]));
    assert_calls(&g, &["b.php#run -> a.php#V.render_row"]);

    // An unscoped function of that name comes first.
    let global = (
        "c.php",
        "<?php\nfunction render_row($x) {\n    return $x;\n}\n",
    );
    let g = ingest_php_files(&files(&[nested, caller, global]));
    assert_calls(&g, &["b.php#run -> c.php#render_row"]);

    // A variable function is not a function of the variable's name.
    let variable = (
        "b.php",
        "<?php\nfunction run($render_row) {\n    $render_row(1);\n}\n",
    );
    let g = ingest_php_files(&files(&[nested, variable, global]));
    assert_calls(&g, &[]);
}

#[test]
fn cached_rust_ingest_resolves_local_names_like_uncached() {
    assert_cached_calls(
        "rs-local-cache",
        "rust",
        &[
            ("lib.rs", RS_DECOY.1),
            (
                "engine.rs",
                "pub struct Engine;\nimpl Engine {\n    pub fn run(&self) {\n        let step = Self::step;\n        step(1);\n    }\n    pub fn go(&self, step: fn(u8) -> u8) {\n        step(1);\n    }\n    pub fn hop(&self) {\n        fn step() {}\n        step();\n    }\n    fn step(x: u8) -> u8 {\n        x\n    }\n}\npub fn free() {\n    step(1);\n}\n",
            ),
        ],
        &[
            "engine.rs#Engine.run -> engine.rs#Engine.step",
            "engine.rs#Engine.hop -> engine.rs#Engine.step",
            "engine.rs#free -> lib.rs#step",
        ],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn cached_ts_ingest_resolves_local_names_like_uncached() {
    assert_cached_calls(
        "ts-local-cache",
        "ts",
        &[
            ("other.ts", TS_DECOY.1),
            ("api.ts", "const api = { store: (x) => x };\nexport = api;\n"),
            (
                "a.ts",
                "const { store } = require('./api');\nexport class A {\n  run() {\n    const go = () => { hop(); };\n    function hop() {}\n    const { step } = this;\n    step();\n    store(1);\n    go();\n  }\n  step() {}\n  put(save) { save(1); }\n}\nexport function one(db) { const { load } = db; load(1); }\nexport class Db { load(x) {} }\n",
            ),
        ],
        &[
            "a.ts#A.run -> a.ts#A.step",
            "a.ts#A.run -> a.ts#go",
            "a.ts#A.run -> api.ts#api.store",
            "a.ts#go -> a.ts#A.hop",
            "a.ts#one -> a.ts#Db.load",
        ],
    );
}

// ---- What a member may be ----

/// A member of an object is a free function as often as a method.
#[cfg(feature = "ts-ast")]
#[test]
fn ts_member_of_an_object_may_be_a_free_function() {
    let api =
        "export function store(x) { return x; }\nmodule.exports = { store, iso: { store } };\n";
    let hook =
        "export function useApi() {\n  function store(x) { return x; }\n  return { store };\n}\n";
    let factory =
        "function store(x) { return x; }\nexport async function getApi() { return { store }; }\n";
    // A method of that name elsewhere is no match for a free function.
    let method = ("src/db.js", "export class Db { store() {} }\n");
    for (lib, run) in [
        (
            hook,
            "import { useApi } from './api';\nexport function run() { const { store } = useApi(); store(1); }\n",
        ),
        (
            factory,
            "import { getApi } from './api';\nexport async function run() { const { store } = await getApi(); store(1); }\n",
        ),
        (
            api,
            "import * as api from './api';\nexport function run() { const { store } = api; store(1); }\n",
        ),
        (
            api,
            "import * as api from './api';\nconst store = api.store;\nexport function run() { store(1); }\n",
        ),
        (
            api,
            "const api = require('./api');\nconst { store } = api;\nfunction run() { store(1); }\n",
        ),
        (
            api,
            "const { store } = require('./api').iso;\nfunction run() { store(1); }\n",
        ),
        // Under another name: the object is a file of this repo.
        (
            api,
            "const { store: put } = require('./api');\nfunction run() { put(1); }\n",
        ),
    ] {
        let g = ingest_ts_files(&files(&[
            ("src/api.js", lib),
            method,
            ("src/run.js", run),
        ]));
        let mut want = vec!["src/run.js#run -> src/api.js#store"];
        if run.contains("useApi()") {
            want.push("src/run.js#run -> src/api.js#useApi");
        }
        if run.contains("getApi()") {
            want.push("src/run.js#run -> src/api.js#getApi");
        }
        assert_calls(&g, &want);
    }
    // In the same file, also from a method of that name.
    assert_ts(
        "function save(x) { return x; }\nconst api = { save };\nexport function run() { const { save } = api; save(1); }\n",
        &["src/a.tsx#run -> src/a.tsx#save"],
    );
    assert_ts(
        "import * as api from '../lib/other';\nexport class A {\n  save() { const { save } = api; save(1); }\n}\n",
        &["src/a.tsx#A.save -> lib/other.ts#save"],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_member_that_is_not_known_adds_no_edge() {
    let class = "export class Q { defineProperty() {} save() {} }\n";
    for body in [
        // Members of a runtime global.
        "const def = Object.defineProperty;\nexport function run() { def({}, 'a', {}); }\n",
        "const { defineProperty } = Object;\nexport function run() { defineProperty({}, 'a', {}); }\n",
        // Renamed, and nothing is known about the object.
        "const { save: persist } = vendor;\nexport function run() { persist(1); }\n",
    ] {
        let g = ingest_ts_files(&files(&[("src/q.ts", class), ("src/a.ts", body)]));
        assert_calls(&g, &[]);
    }
    // Two equally near candidates.
    let g = ingest_ts_files(&files(&[
        ("src/a.ts", "export class A { load() {} }\n"),
        ("src/b.ts", "export class B { load() {} }\n"),
        (
            "src/run.ts",
            "export function run(db) { const { load } = db; load(1); }\n",
        ),
    ]));
    assert_calls(&g, &[]);
}

/// The object, or the file it is loaded from, decides between functions of one name.
#[cfg(feature = "ts-ast")]
#[test]
fn ts_member_is_looked_up_in_its_object_first() {
    let store = "export function store(x) { return x; }\n";
    let run = "const { store: put } = require('./api');\nconst { other } = require('./more');\nfunction run() { put(1); }\n";
    let g = ingest_ts_files(&files(&[
        ("src/api.js", store),
        (
            "src/more.js",
            &format!("{store}export function other() {{}}\n"),
        ),
        ("src/run.js", run),
    ]));
    assert_calls(&g, &["src/run.js#run -> src/api.js#store"]);

    let g = ingest_ts_files(&files(&[
        (
            "src/tpl.js",
            "export class Tpl { static pad(x) { return x; } }\n",
        ),
        ("src/pad.js", "export function pad(x) { return x; }\n"),
        (
            "src/run.js",
            "const Tpl = require('./tpl');\nconst { pad } = Tpl;\nfunction run() { pad(1); }\n",
        ),
    ]));
    assert_calls(&g, &["src/run.js#run -> src/tpl.js#Tpl.pad"]);
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_alias_of_an_own_method_reaches_an_arrow_const() {
    for body in [
        "const step = this.step; const go = () => { step(); }; go();",
        "const go = () => { const { step } = this; step(); }; go();",
    ] {
        assert_ts(
            &format!("export class A {{\n  run() {{ {body} }}\n  step() {{}}\n}}\n"),
            &[
                "src/a.tsx#A.run -> src/a.tsx#go",
                "src/a.tsx#go -> src/a.tsx#A.step",
            ],
        );
    }
}

/// An item cannot capture: it sees the functions around it, not the values.
#[test]
fn rust_item_does_not_see_the_values_around_it() {
    let step = "use other::step;\n";
    let edge = |from: &str| format!("crates/a/src/lib.rs#{from} -> crates/other/src/lib.rs#step");
    for outer in [
        "pub fn outer(step: u8) {",
        "pub fn outer() {\n    let step = 3;",
    ] {
        assert_rs(
            &format!("{step}{outer}\n    fn inner() {{\n        step(1);\n    }}\n}}\n"),
            &[&edge("inner")],
        );
        assert_rs(
            &format!(
                "{step}{outer}\n    struct S;\n    impl S {{\n        fn go(&self) {{\n            step(1);\n        }}\n    }}\n}}\n"
            ),
            &[&edge("go")],
        );
    }
    // Control: a function beside it is visible.
    assert_rs(
        "pub fn outer() {\n    fn step() {\n    }\n    fn inner() {\n        step();\n    }\n}\n",
        &["crates/a/src/lib.rs#inner -> crates/a/src/lib.rs#step"],
    );
}

#[test]
fn rust_struct_pattern_binds_the_new_name_only() {
    assert_rs(
        "use other::step;\npub fn run(c: Cfg) {\n    let Cfg { step: p, .. } = c;\n    step(p);\n}\n",
        &["crates/a/src/lib.rs#run -> crates/other/src/lib.rs#step"],
    );
    assert_rs(
        "pub fn run(c: Cfg) {\n    let Cfg { x: step, .. } = c;\n    step(1);\n}\n",
        &[],
    );
}

#[test]
fn python_text_that_only_looks_like_a_binding() {
    let import = "from lib.other import step\n";
    let edge = &["app/a.py#run -> lib/other.py#step"][..];
    for body in [
        "def run(xs):\n    print(\"looking for step in file\")\n    step(1)\n",
        "def run(xs):\n    ys = [step * 2 for step in xs]\n    return step(ys)\n",
        "def run(x, memo,\n        state=None, *, step=step):\n    return step(x)\n",
        "def run(xs):\n    conf(\n        a = 1,\n        step = 2\n    )\n    return step(xs)\n",
    ] {
        assert_py(&format!("{import}{body}"), edge);
    }
    for body in [
        "def run(xs):\n    try:\n        from lib.other import step\n    except ImportError:\n        step = None\n    return step(xs)\n",
        "import lib.other\ndef run(xs):\n    step = lib.other.step\n    return step(xs)\n",
    ] {
        assert_py(body, edge);
    }
    // A member of something that is not an imported module.
    for body in [
        "import os\ndef run(xs):\n    step = os.path.step\n    return step(xs)\n",
        "import re\ndef run(xs):\n    step = re.compile(xs).step\n    return step(xs)\n",
        "class B:\n    def step(self):\n        pass\ndef run(self):\n    step = self.step\n    return step(1)\n",
    ] {
        assert_py(body, &[]);
    }
}

#[test]
fn go_case_binding_ends_with_its_case() {
    assert_go(
        "package calc\n\nfunc Run(c chan int) {\n\tselect {\n\tcase step := <-c:\n\t\tstep(1)\n\tdefault:\n\t\tstep(2)\n\t}\n}\n\nfunc step(x int) int {\n\treturn x\n}\n",
        &["calc/a.go#Run -> calc/a.go#step"],
    );
    assert_go(
        "package calc\n\nfunc Run(c chan int) {\n\tselect {\n\tcase step := <-c:\n\t\tstep(1)\n\tdefault:\n\t}\n}\n\nfunc step(x int) int {\n\treturn x\n}\n",
        &[],
    );
}

#[test]
fn cached_rust_ingest_keeps_items_apart_like_uncached() {
    assert_cached_calls(
        "rs-item-cache",
        "rust",
        &[
            ("lib.rs", RS_DECOY.1),
            (
                "engine.rs",
                "pub fn outer(step: u8) {\n    fn inner() {\n        step(1);\n    }\n}\n",
            ),
        ],
        &["engine.rs#inner -> lib.rs#step"],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn cached_ts_ingest_resolves_members_like_uncached() {
    assert_cached_calls(
        "ts-member-cache",
        "ts",
        &[
            ("api.ts", "export function store(x) { return x; }\nexport function load() {}\n"),
            ("db.ts", "export class Db { load() {} keep() {} defineProperty() {} }\n"),
            (
                "a.ts",
                "import { store } from './api';\nconst { store: put } = require('./api');\nconst { defineProperty } = Object;\nexport class A {\n  run() {\n    const step = this.step;\n    const go = () => { step(); };\n    go();\n    put(1);\n    defineProperty({}, 'a', {});\n  }\n  step() {}\n}\nexport function one(db) { const { load, keep } = db; load(); keep(); }\n",
            ),
        ],
        &[
            "a.ts#A.run -> a.ts#go",
            "a.ts#A.run -> api.ts#store",
            "a.ts#go -> a.ts#A.step",
            "a.ts#one -> api.ts#load",
            "a.ts#one -> db.ts#Db.keep",
        ],
    );
}

// ---- Cost ----

/// Nested functions that share a name share a node; looking one up used to walk all of
/// them, for minutes at this size. The limit only has to tell seconds from minutes.
#[test]
fn many_nested_functions_of_one_name_stay_cheap() {
    let n = 6_000;
    let deco = |i| {
        format!("def deco_{i}(f):\n    def log():\n        return 1\n    def wrapper(*a):\n        log()\n        return f(*a)\n    return wrapper\n\n")
    };
    let nest = |i| {
        format!("pub fn t{i}() {{\n    fn log() {{\n    }}\n    fn check() {{\n        log();\n    }}\n    check();\n}}\n")
    };
    let py: String = (0..n).map(deco).collect();
    let rs: String = (0..n).map(nest).collect();
    let start = std::time::Instant::now();
    let g = ingest_py_files(&files(&[("deco.py", &py)]));
    assert_calls(&g, &["deco.py#wrapper -> deco.py#log"]);
    let g = ingest_rust_files(&files(&[("nest.rs", &rs)]));
    assert_eq!(redteam::calls(&g).len(), n + 1);
    let took = start.elapsed();
    assert!(took.as_secs() < 60, "took {took:?}");
}
