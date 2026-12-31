//! Acceptance suite for issue #453: `super.m()` / `super().m()` / `parent::m()`
//! with a parent class outside the ingested tree must not be reported as
//! self-recursion. When the parent is in the tree, the edge to the parent's
//! method must be produced; genuine `this` recursion must survive.
//! Authored from the reproduction in #453 (the file referenced by the issue
//! was never committed to main).

use rulite_codegraph::build_report;
use rulite_codegraph::ingest_jvm::ingest_jvm_files;
use rulite_codegraph::ingest_php::ingest_php_files;
use rulite_codegraph::ingest_py::ingest_py_files;
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::ingest_ts_files;
use rulite_codegraph::{CodeGraph, EdgeKind, NodeKind};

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

fn assert_no_calls(g: &CodeGraph, src: u32, ctx: &str) {
    let targets = call_targets(g, src);
    assert!(
        targets.is_empty(),
        "{ctx}: expected no calls edge, got {targets:?}"
    );
    assert_eq!(
        build_report(g).summary.function_self_loop_count,
        0,
        "{ctx}: phantom self-loop reported"
    );
}

// ---------------------------------------------------------------------------
// External parent: no edge at all
// ---------------------------------------------------------------------------

#[test]
fn java_super_external_parent_no_edge() {
    let g = ingest_jvm_files(&[(
        "Weave.java".into(),
        r#"import org.objectweb.asm.MethodVisitor;
public class Weave extends MethodVisitor {
    public void visitLine(int line) { super.visitLine(line); }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "Weave.java", "Weave", "visitLine");
    assert_no_calls(&g, m, "java super external");
}

#[test]
fn kotlin_super_external_parent_no_edge() {
    let g = ingest_jvm_files(&[(
        "Weave.kt".into(),
        r#"class Weave : MethodVisitor() {
    override fun visitLine(line: Int) {
        super.visitLine(line)
    }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "Weave.kt", "Weave", "visitLine");
    assert_no_calls(&g, m, "kotlin super external");
}

#[test]
fn python_super_external_parent_no_edge() {
    let g = ingest_py_files(&[(
        "weave.py".into(),
        r#"class Weave(ExternalBase):
    def visit_line(self, line):
        super().visit_line(line)
"#
        .into(),
    )]);
    let m = find_fn(&g, "weave.py", "Weave", "visit_line");
    assert_no_calls(&g, m, "python super external");
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_super_external_parent_no_edge() {
    let g = ingest_ts_files(&[(
        "weave.ts".into(),
        r#"export class Weave extends ExternalBase {
    visitLine(line: number) {
        super.visitLine(line);
    }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "weave.ts", "Weave", "visitLine");
    assert_no_calls(&g, m, "ts super external");
}

#[test]
fn php_parent_external_parent_no_edge() {
    let g = ingest_php_files(&[(
        "weave.php".into(),
        r#"<?php
class Weave extends ExternalBase {
    public function visitLine($line) {
        parent::visitLine($line);
    }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "weave.php", "Weave", "visitLine");
    assert_no_calls(&g, m, "php parent external");
}

// ---------------------------------------------------------------------------
// In-repo parent: edge to the parent's method
// ---------------------------------------------------------------------------

#[test]
fn java_super_inrepo_parent_edge() {
    let g = ingest_jvm_files(&[(
        "Svc.java".into(),
        r#"class Base {
    public void visitLine(int line) { }
}
public class Weave extends Base {
    public void visitLine(int line) { super.visitLine(line); }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "Svc.java", "Weave", "visitLine");
    let targets = call_targets(&g, m);
    assert!(
        targets
            .iter()
            .any(|(_, s, n)| s == "Base" && n == "visitLine"),
        "super must reach Base.visitLine, got {targets:?}"
    );
}

#[test]
fn python_super_inrepo_parent_edge() {
    let g = ingest_py_files(&[(
        "svc.py".into(),
        r#"class Base:
    def visit_line(self, line):
        pass

class Weave(Base):
    def visit_line(self, line):
        super().visit_line(line)
"#
        .into(),
    )]);
    let m = find_fn(&g, "svc.py", "Weave", "visit_line");
    let targets = call_targets(&g, m);
    assert!(
        targets
            .iter()
            .any(|(_, s, n)| s == "Base" && n == "visit_line"),
        "super must reach Base.visit_line, got {targets:?}"
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_super_inrepo_parent_edge() {
    let g = ingest_ts_files(&[(
        "svc.ts".into(),
        r#"export class Base {
    visitLine(line: number) { }
}
export class Weave extends Base {
    visitLine(line: number) {
        super.visitLine(line);
    }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "svc.ts", "Weave", "visitLine");
    let targets = call_targets(&g, m);
    assert!(
        targets
            .iter()
            .any(|(_, s, n)| s == "Base" && n == "visitLine"),
        "super must reach Base.visitLine, got {targets:?}"
    );
}

#[test]
fn php_parent_inrepo_parent_edge() {
    let g = ingest_php_files(&[(
        "svc.php".into(),
        r#"<?php
class Base {
    public function visitLine($line) { }
}
class Weave extends Base {
    public function visitLine($line) {
        parent::visitLine($line);
    }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "svc.php", "Weave", "visitLine");
    let targets = call_targets(&g, m);
    assert!(
        targets
            .iter()
            .any(|(_, s, n)| s == "Base" && n == "visitLine"),
        "parent:: must reach Base.visitLine, got {targets:?}"
    );
}

// ---------------------------------------------------------------------------
// Control: genuine this recursion survives
// ---------------------------------------------------------------------------

#[test]
fn control_java_this_recursion_survives() {
    let g = ingest_jvm_files(&[(
        "A.java".into(),
        r#"public class A {
    public void m() { this.m(); }
}
"#
        .into(),
    )]);
    let m = find_fn(&g, "A.java", "A", "m");
    assert!(
        g.edges
            .iter()
            .any(|e| e.kind == EdgeKind::Calls as u32 && e.src == m && e.dst == m),
        "genuine this.m() recursion must stay a self-loop"
    );
}
