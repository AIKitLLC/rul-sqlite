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
