//! Acceptance suite for issue #452: a bare call `name(..)` inside a method must
//! not be linked to a method of the caller's own type in languages with no
//! implicit receiver (Rust, Python, Go, TypeScript/JavaScript, PHP). The real
//! edge — usually to an imported free function of the same name — must survive.
//! Java and C++ do have an implicit receiver and keep the old behaviour
//! (controls). Authored from the reproduction in #452 (the file referenced by
//! the issue was never committed to main).

use rulite_codegraph::ingest_c_cpp::ingest_c_cpp_files;
use rulite_codegraph::ingest_go::ingest_go_files;
use rulite_codegraph::ingest_jvm::ingest_jvm_files;
use rulite_codegraph::ingest_php::ingest_php_files;
use rulite_codegraph::ingest_py::ingest_py_files;
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::ingest_ts_files;
use rulite_codegraph::{ingest_rust_files, CodeGraph, EdgeKind, NodeKind};

/// (path, scope, name) of a function node.
type Sig = (String, String, String);

fn sig(g: &CodeGraph, id: u32) -> Sig {
    (
        g.path_of(id).to_string(),
        g.scope_of(id).to_string(),
        g.name_of(id).to_string(),
    )
}

fn find_fn(g: &CodeGraph, path_part: &str, scope: &str, name: &str) -> u32 {
    (0..g.node_count() as u32)
        .find(|&id| {
            g.kind_of(id) == NodeKind::Function
                && g.path_of(id).contains(path_part)
                && g.scope_of(id) == scope
                && g.name_of(id) == name
        })
        .unwrap_or_else(|| panic!("function not found: {path_part} scope={scope:?} name={name}"))
}

fn call_targets(g: &CodeGraph, src: u32) -> Vec<Sig> {
    g.outgoing(src)
        .iter()
        .filter(|&&(k, _)| k == EdgeKind::Calls as u32)
        .map(|&(_, dst)| sig(g, dst))
        .collect()
}

fn has_self_loop(g: &CodeGraph, src: u32) -> bool {
    g.edges
        .iter()
        .any(|e| e.kind == EdgeKind::Calls as u32 && e.src == src && e.dst == src)
}

// ---------------------------------------------------------------------------
// Rust (issue reproduction)
// ---------------------------------------------------------------------------

fn rust_graph() -> CodeGraph {
    ingest_rust_files(&[
        (
            "crates/kernels/src/lib.rs".into(),
            "pub fn total(v: &[f64]) -> f64 { v[0] }\n".into(),
        ),
        (
            "crates/engine/src/lib.rs".into(),
            r#"use kernels::total;
pub struct Engine;
impl Engine {
    pub fn total(&self) -> f64 { total(&[1.0]) }
    pub fn run(&self) -> f64 { total(&[2.0]) }
}
"#
            .into(),
        ),
    ])
}

#[test]
fn rust_method_bare_call_reaches_imported_free_fn_not_itself() {
    let g = rust_graph();
    let method = find_fn(&g, "engine", "Engine", "total");
    let targets = call_targets(&g, method);
    assert!(
        targets
            .iter()
            .any(|(p, s, n)| p.contains("kernels") && s.is_empty() && n == "total"),
        "Engine::total must call kernels::total, got {targets:?}"
    );
    assert!(
        !has_self_loop(&g, method),
        "Engine::total self-loop is phantom"
    );
}

#[test]
fn rust_sibling_method_bare_call_reaches_imported_free_fn() {
    let g = rust_graph();
    let run = find_fn(&g, "engine", "Engine", "run");
    let targets = call_targets(&g, run);
    assert!(
        targets
            .iter()
            .any(|(p, s, n)| p.contains("kernels") && s.is_empty() && n == "total"),
        "Engine::run must call kernels::total, got {targets:?}"
    );
    assert!(
        !targets
            .iter()
            .any(|(_, s, n)| s == "Engine" && n == "total"),
        "Engine::run must not be linked to sibling Engine::total, got {targets:?}"
    );
}

#[test]
fn control_rust_free_fn_genuine_recursion_survives() {
    let g = ingest_rust_files(&[(
        "src/lib.rs".into(),
        "pub fn fact(n: u64) -> u64 { if n == 0 { 1 } else { n * fact(n - 1) } }\n".into(),
    )]);
    let fact = find_fn(&g, "lib.rs", "", "fact");
    assert!(
        has_self_loop(&g, fact),
        "genuine free-fn recursion must stay"
    );
}

#[test]
fn control_rust_method_bare_call_to_same_file_free_fn() {
    let g = ingest_rust_files(&[(
        "src/lib.rs".into(),
        r#"pub fn helper() -> u32 { 7 }
pub struct S;
impl S {
    pub fn run(&self) -> u32 { helper() }
    pub fn helper(&self) -> u32 { 9 }
}
"#
        .into(),
    )]);
    let run = find_fn(&g, "lib.rs", "S", "run");
    let targets = call_targets(&g, run);
    assert!(
        targets
            .iter()
            .any(|(_, s, n)| s.is_empty() && n == "helper"),
        "S::run must call the free helper, got {targets:?}"
    );
    assert!(
        !targets.iter().any(|(_, s, n)| s == "S" && n == "helper"),
        "S::run must not be linked to sibling S::helper, got {targets:?}"
    );
}

// ---------------------------------------------------------------------------
// Python
// ---------------------------------------------------------------------------

#[test]
fn python_method_bare_call_reaches_imported_free_fn() {
    let g = ingest_py_files(&[
        (
            "mod_b/svc.py".into(),
            "def total(values):\n    return values[0]\n".into(),
        ),
        (
            "mod_a/svc.py".into(),
            r#"from mod_b.svc import total

class Engine:
    def total(self):
        return total([1.0])
    def run(self):
        return total([2.0])
"#
            .into(),
        ),
    ]);
    for caller in ["total", "run"] {
        let m = find_fn(&g, "mod_a", "Engine", caller);
        let targets = call_targets(&g, m);
        assert!(
            targets
                .iter()
                .any(|(p, s, n)| p.contains("mod_b") && s.is_empty() && n == "total"),
            "Engine.{caller} must call mod_b total, got {targets:?}"
        );
        assert!(
            !targets.iter().any(|(_, s, _)| s == "Engine"),
            "Engine.{caller} must not link into Engine methods, got {targets:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Go
// ---------------------------------------------------------------------------

#[test]
fn go_method_bare_call_reaches_package_free_fn() {
    let g = ingest_go_files(&[
        (
            "mod_a/a.go".into(),
            "package mod_a\ntype Engine struct{}\nfunc (e *Engine) compute() float64 { return compute() }\nfunc (e *Engine) run() float64 { return compute() }\n".into(),
        ),
        (
            "mod_a/b.go".into(),
            "package mod_a\nfunc compute() float64 { return 1.0 }\n".into(),
        ),
    ]);
    for caller in ["compute", "run"] {
        let m = find_fn(&g, "a.go", "Engine", caller);
        let targets = call_targets(&g, m);
        assert!(
            targets
                .iter()
                .any(|(p, s, n)| p.contains("b.go") && s.is_empty() && n == "compute"),
            "Engine.{caller} must call the package free compute, got {targets:?}"
        );
        assert!(
            !has_self_loop(&g, m),
            "Engine.{caller} self-loop is phantom"
        );
    }
}

// ---------------------------------------------------------------------------
// TypeScript
// ---------------------------------------------------------------------------

#[cfg(feature = "ts-ast")]
#[test]
fn ts_method_bare_call_reaches_imported_free_fn() {
    let g = ingest_ts_files(&[
        (
            "mod_b/svc.ts".into(),
            "export function total(values: number[]): number { return values[0]; }\n".into(),
        ),
        (
            "mod_a/svc.ts".into(),
            r#"import { total } from '../mod_b/svc';
export class Engine {
    total(): number { return total([1.0]); }
    run(): number { return total([2.0]); }
}
"#
            .into(),
        ),
    ]);
    for caller in ["total", "run"] {
        let m = find_fn(&g, "mod_a", "Engine", caller);
        let targets = call_targets(&g, m);
        assert!(
            targets
                .iter()
                .any(|(p, s, n)| p.contains("mod_b") && s.is_empty() && n == "total"),
            "Engine.{caller} must call mod_b total, got {targets:?}"
        );
        assert!(
            !has_self_loop(&g, m),
            "Engine.{caller} self-loop is phantom"
        );
    }
}

// ---------------------------------------------------------------------------
// PHP
// ---------------------------------------------------------------------------

#[test]
fn php_method_bare_call_reaches_free_fn() {
    let g = ingest_php_files(&[
        (
            "mod_b/svc.php".into(),
            "<?php\nfunction total($values) { return $values[0]; }\n".into(),
        ),
        (
            "mod_a/svc.php".into(),
            r#"<?php
class Engine {
    public function total() { return total([1.0]); }
    public function run() { return total([2.0]); }
}
"#
            .into(),
        ),
    ]);
    for caller in ["total", "run"] {
        let m = find_fn(&g, "mod_a", "Engine", caller);
        let targets = call_targets(&g, m);
        assert!(
            targets
                .iter()
                .any(|(p, s, n)| p.contains("mod_b") && s.is_empty() && n == "total"),
            "Engine::{caller} must call the free total, got {targets:?}"
        );
        assert!(
            !has_self_loop(&g, m),
            "Engine::{caller} self-loop is phantom"
        );
    }
}

// ---------------------------------------------------------------------------
// Controls: implicit receiver languages keep the old behaviour
// ---------------------------------------------------------------------------

#[test]
fn control_java_bare_call_keeps_implicit_receiver() {
    let g = ingest_jvm_files(&[(
        "Svc.java".into(),
        r#"public class Alpha {
    public void sample() { }
    public void run() { sample(); }
}
"#
        .into(),
    )]);
    let run = find_fn(&g, "Svc.java", "Alpha", "run");
    let targets = call_targets(&g, run);
    assert!(
        targets
            .iter()
            .any(|(_, s, n)| s == "Alpha" && n == "sample"),
        "Java bare call must keep implicit this, got {targets:?}"
    );
}

#[test]
fn control_cpp_bare_call_keeps_implicit_receiver() {
    let g = ingest_c_cpp_files(&[(
        "svc.cpp".into(),
        "class Alpha {\npublic:\n    void sample() { }\n    void run() { sample(); }\n};\n".into(),
    )]);
    let run = find_fn(&g, "svc.cpp", "Alpha", "run");
    let targets = call_targets(&g, run);
    assert!(
        targets
            .iter()
            .any(|(_, s, n)| s == "Alpha" && n == "sample"),
        "C++ bare call must keep implicit this, got {targets:?}"
    );
}
