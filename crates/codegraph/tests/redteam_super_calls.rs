//! Red team (#453): `super.m()` / `super().m()` / `parent::m()` inside an override.
//!
//! The call targets the ancestor's method. It is never recursion into the
//! override itself: with the parent in the repo the edge must reach it, and
//! with an external parent there must be no edge at all.
//!
//! `#[ignore]`d probes fail today (run with `-- --include-ignored`). A fix drops
//! the marker, never the assertion.

mod redteam;

use redteam::{assert_calls, files};
use rulite_codegraph::ingest_jvm::ingest_jvm_files;
use rulite_codegraph::ingest_php::ingest_php_files;
use rulite_codegraph::ingest_py::ingest_py_files;
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::ingest_ts_files;

#[test]
#[ignore = "known gap #453: super call reported as self-recursion"]
fn java_super_with_external_parent_adds_no_edge() {
    let g = ingest_jvm_files(&files(&[(
        "src/main/java/acme/Weave.java",
        "package acme;\nimport org.objectweb.asm.MethodVisitor;\npublic class Weave extends MethodVisitor {\n    @Override\n    public void visitLine(int line) {\n        super.visitLine(line);\n    }\n}\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
fn java_super_reaches_the_in_repo_parent() {
    let g = ingest_jvm_files(&files(&[
        (
            "src/main/java/acme/Base.java",
            "package acme;\npublic class Base {\n    public void visitLine(int line) {\n    }\n}\n",
        ),
        (
            "src/main/java/acme/Weave.java",
            "package acme;\npublic class Weave extends Base {\n    @Override\n    public void visitLine(int line) {\n        super.visitLine(line);\n    }\n}\n",
        ),
    ]));
    assert_calls(
        &g,
        &["src/main/java/acme/Weave.java#Weave.visitLine -> src/main/java/acme/Base.java#Base.visitLine"],
    );
}

#[test]
#[ignore = "known gap #453: super call reported as self-recursion"]
fn kotlin_super_with_external_parent_adds_no_edge() {
    let g = ingest_jvm_files(&files(&[(
        "src/main/kotlin/acme/Screen.kt",
        "package acme\n\nimport android.app.Activity\n\nclass Screen : Activity() {\n    override fun onResume() {\n        super.onResume()\n    }\n}\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
#[ignore = "known gap #453: super call reported as self-recursion"]
fn python_super_with_external_parent_adds_no_edge() {
    let g = ingest_py_files(&files(&[(
        "app/model.py",
        "from django.db import models\n\nclass Model(models.Model):\n    def save_row(self):\n        return super().save_row()\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
fn python_super_reaches_the_in_repo_parent() {
    let g = ingest_py_files(&files(&[(
        "app/model.py",
        "class Base:\n    def save_row(self):\n        return 1\n\nclass Model(Base):\n    def save_row(self):\n        return super().save_row()\n",
    )]));
    assert_calls(
        &g,
        &["app/model.py#Model.save_row -> app/model.py#Base.save_row"],
    );
}

#[cfg(feature = "ts-ast")]
#[test]
#[ignore = "known gap #453: super call reported as self-recursion"]
fn ts_super_with_external_parent_adds_no_edge() {
    let g = ingest_ts_files(&files(&[(
        "src/view.ts",
        "import { LitElement } from 'lit';\nexport class View extends LitElement {\n  updatedRow(): void {\n    super.updatedRow();\n  }\n}\n",
    )]));
    assert_calls(&g, &[]);
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_super_reaches_the_in_repo_parent() {
    let g = ingest_ts_files(&files(&[(
        "src/view.ts",
        "class Base {\n  updatedRow(): void {}\n}\nexport class View extends Base {\n  updatedRow(): void {\n    super.updatedRow();\n  }\n}\n",
    )]));
    assert_calls(
        &g,
        &["src/view.ts#View.updatedRow -> src/view.ts#Base.updatedRow"],
    );
}

#[test]
#[ignore = "known gap #453: super call reported as self-recursion"]
fn php_parent_with_external_parent_adds_no_edge() {
    let g = ingest_php_files(&files(&[(
        "src/View.php",
        "<?php\nuse Vendor\\Base;\nclass View extends Base {\n    public function renderRow() {\n        return parent::renderRow();\n    }\n}\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
fn php_parent_reaches_the_in_repo_parent() {
    let g = ingest_php_files(&files(&[(
        "src/View.php",
        "<?php\nclass Base {\n    public function renderRow() {\n        return 1;\n    }\n}\nclass View extends Base {\n    public function renderRow() {\n        return parent::renderRow();\n    }\n}\n",
    )]));
    assert_calls(
        &g,
        &["src/View.php#View.renderRow -> src/View.php#Base.renderRow"],
    );
}

/// `this.m()` next to `super.m()` is still genuine recursion.
#[test]
fn control_java_this_recursion_survives() {
    let g = ingest_jvm_files(&files(&[(
        "src/main/java/acme/A.java",
        "package acme;\npublic class A {\n    void walk(int n) {\n        this.walk(n - 1);\n    }\n}\n",
    )]));
    assert_calls(
        &g,
        &["src/main/java/acme/A.java#A.walk -> src/main/java/acme/A.java#A.walk"],
    );
}
