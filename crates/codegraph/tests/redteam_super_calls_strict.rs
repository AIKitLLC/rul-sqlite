//! Red team (#453): `super.m()` / `super().m()` / `parent::m()` inside an override.
//!
//! The call targets the ancestor's method. It is never recursion into the
//! override itself: with the parent in the repo the edge must reach it, and
//! with an external parent there must be no edge at all.

mod redteam;

#[cfg(feature = "ts-ast")]
use redteam::assert_cached_calls;
use redteam::{assert_calls, files};
use rulite_codegraph::ingest_jvm::ingest_jvm_files;
use rulite_codegraph::ingest_php::ingest_php_files;
use rulite_codegraph::ingest_py::ingest_py_files;
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::ingest_ts_files;

#[test]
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
fn kotlin_super_with_external_parent_adds_no_edge() {
    let g = ingest_jvm_files(&files(&[(
        "src/main/kotlin/acme/Screen.kt",
        "package acme\n\nimport android.app.Activity\n\nclass Screen : Activity() {\n    override fun onResume() {\n        super.onResume()\n    }\n}\n",
    )]));
    assert_calls(&g, &[]);
}

#[test]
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

#[test]
fn java_super_is_not_a_sibling_method() {
    let g = ingest_jvm_files(&files(&[
        ("A.java", "package acme;\nimport vendor.Base;\npublic class A extends Base {\n    void open() {\n        super.shut();\n    }\n    void shut() {\n    }\n}\n"),
    ]));
    assert_calls(&g, &[]);
}

#[test]
fn java_super_is_not_an_unrelated_types_method() {
    let g = ingest_jvm_files(&files(&[
        ("A.java", "package acme;\nimport vendor.Base;\npublic class A extends Base {\n    void open() {\n        super.shut();\n    }\n}\nclass B {\n    void shut() {\n    }\n}\n"),
    ]));
    assert_calls(&g, &[]);
}

#[test]
fn java_super_reaches_the_grandparent() {
    let g = ingest_jvm_files(&files(&[
        ("Top.java", "package acme;\npublic class Top {\n    void open() {\n    }\n}\n"),
        ("Mid.java", "package acme;\npublic class Mid extends Top {\n}\n"),
        ("A.java", "package acme;\npublic class A extends Mid {\n    void open() {\n        super.open();\n    }\n}\n"),
    ]));
    assert_calls(&g, &["A.java#A.open -> Top.java#Top.open"]);
}

/// Plain `super` in Java names the superclass, not an implemented interface.
#[test]
fn java_super_skips_the_own_interface() {
    let g = ingest_jvm_files(&files(&[
        ("Openable.java", "package acme;\npublic interface Openable {\n    void open();\n}\n"),
        ("A.java", "package acme;\nimport vendor.Base;\npublic class A extends Base implements Openable {\n    public void open() {\n        super.open();\n    }\n}\n"),
    ]));
    assert_calls(&g, &[]);
}

#[test]
fn kotlin_super_reaches_an_interface_default() {
    let g = ingest_jvm_files(&files(&[
        ("A.kt", "package acme\n\ninterface Openable {\n    fun open() {\n    }\n}\n\nclass A : Openable {\n    override fun open() {\n        super.open()\n    }\n    fun again() {\n        super<Openable>.open()\n    }\n}\n"),
    ]));
    assert_calls(
        &g,
        &[
            "A.kt#A.open -> A.kt#Openable.open",
            "A.kt#A.again -> A.kt#Openable.open",
        ],
    );
}

#[test]
fn python_two_argument_super_is_a_super_call() {
    let g = ingest_py_files(&files(&[
        ("m.py", "from vendor import Ext\n\nclass Base:\n    def save_row(self):\n        return 1\n\nclass Model(Base):\n    def save_row(self):\n        return super(Model, self).save_row()\n\nclass Other(Ext):\n    def run(self):\n        return super(Other, self).save_all()\n\nclass Bulk:\n    def save_all(self):\n        return 1\n"),
    ]));
    assert_calls(&g, &["m.py#Model.save_row -> m.py#Base.save_row"]);
}

#[test]
fn php_parent_is_not_the_own_trait() {
    let g = ingest_php_files(&files(&[
        ("View.php", "<?php\nuse Vendor\\Base;\ntrait Renders {\n    public function renderRow() {\n        return 1;\n    }\n}\nclass View extends Base {\n    use Renders;\n    public function show() {\n        return parent::renderRow();\n    }\n}\n"),
    ]));
    assert_calls(&g, &[]);
}

/// `self::` and `static::` still mean the own type.
#[test]
fn php_self_and_static_calls_survive() {
    let g = ingest_php_files(&files(&[
        ("View.php", "<?php\nclass View {\n    public function show() {\n        self::one();\n        return static::show();\n    }\n    public static function one() {\n        return 1;\n    }\n}\n"),
    ]));
    assert_calls(
        &g,
        &[
            "View.php#View.show -> View.php#View.one",
            "View.php#View.show -> View.php#View.show",
        ],
    );
}

/// The per-file unit cache keeps `super` apart from `this`.
#[cfg(feature = "ts-ast")]
#[test]
fn cached_ts_ingest_resolves_super_like_uncached() {
    assert_cached_calls(
        "ts-super-cache",
        "ts",
        &[
            ("base.ts", "export class Base {\n  paint(): void {}\n}\n"),
            (
                "view.ts",
                "import { Base } from './base';\nimport { Ext } from 'vendor';\nexport class View extends Base {\n  paint(): void {\n    super.paint();\n    this.wipe();\n  }\n  wipe(): void {}\n}\nexport class Other extends Ext {\n  draw(): void {\n    super.draw();\n  }\n}\n",
            ),
        ],
        &[
            "view.ts#View.paint -> base.ts#Base.paint",
            "view.ts#View.paint -> view.ts#View.wipe",
        ],
    );
}

/// Looking for `super` before a call used to scan the line back to its start, for
/// minutes at this size. The limit only has to tell seconds from minutes.
#[test]
fn super_lookup_on_one_very_long_line_stays_cheap() {
    let n = 300_000;
    let start = std::time::Instant::now();
    let py = format!("def run():\n    return [{}1]\n", "mk().go(), ".repeat(n));
    assert_calls(&ingest_py_files(&files(&[("a.py", &py)])), &[]);
    let kt = format!(
        "class A : B() {{\n    fun run() {{\n        val x = listOf({}1)\n    }}\n}}\n",
        "f<T>.go(), ".repeat(n)
    );
    assert_calls(&ingest_jvm_files(&files(&[("A.kt", &kt)])), &[]);
    let took = start.elapsed();
    assert!(took.as_secs() < 60, "took {took:?}");
}
