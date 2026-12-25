//! Red team (#452): a bare `name(..)` call inside a method.
//!
//! In Rust, Python, Go, TypeScript/JavaScript and PHP a bare call can never
//! mean "the method `name` on my own type"; that needs `self.` / `this.` /
//! `Self::` / a receiver. Linking it to the method invents recursion and
//! drops the real edge, so impact queries under-report callers.
//!
//! Java, Kotlin and C++ do have an implicit receiver: the `control_*` tests
//! pin that, and genuine recursion, so a fix cannot over-correct.
//!
//! `#[ignore]`d probes fail today (run with `-- --include-ignored`). A fix drops
//! the marker, never the assertion.

mod redteam;

use redteam::{assert_calls, files};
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
#[ignore = "known gap #452: bare call linked to the own type's method"]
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
#[ignore = "known gap #452: bare call linked to the own type's method"]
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
#[ignore = "known gap #452: bare call linked to the own type's method"]
fn rust_external_fn_of_same_name_adds_no_edge() {
    let g = ingest_rust_files(&files(&[(
        "crates/engine/src/lib.rs",
        "use external_crate::flush;\npub struct Engine;\nimpl Engine {\n    pub fn flush(&self) {\n        flush()\n    }\n}\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
#[ignore = "known gap #452: bare call linked to the own type's method"]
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
#[ignore = "known gap #452: bare call linked to the own type's method"]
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
#[ignore = "known gap #452: bare call linked to the own type's method"]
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

// ---- Python ----

#[test]
#[ignore = "known gap #452: bare call linked to the own type's method"]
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
#[ignore = "known gap #452: bare call linked to the own type's method"]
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

// ---- Go ----

#[test]
#[ignore = "known gap #452: bare call linked to the own type's method"]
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

// ---- TypeScript ----

#[cfg(feature = "ts-ast")]
#[test]
#[ignore = "known gap #452: bare call linked to the own type's method"]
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
#[ignore = "known gap #452: bare call linked to the own type's method"]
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

// ---- PHP ----

#[test]
#[ignore = "known gap #452: bare call linked to the own type's method"]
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
