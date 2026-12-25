//! Independent black-box specification conformance tests for `rulite-codegraph`.
//!
//! Written strictly against expected code-graph, lexical-hygiene, cross-language
//! extraction, architecture-recovery, and retrieval contracts without adapting
//! fixtures to current parser limitations. Failing tests in this suite document
//! genuine specification gaps rather than broken assertions.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rulite_codegraph::arcade::{build_report, module_of_path};
use rulite_codegraph::bm25::Bm25Index;
use rulite_codegraph::ingest_auto::{ingest_auto_dir, ingest_auto_files};
use rulite_codegraph::ingest_c_cpp::ingest_c_cpp_files;
use rulite_codegraph::ingest_go::ingest_go_files;
use rulite_codegraph::ingest_jvm::ingest_jvm_files;
use rulite_codegraph::ingest_php::ingest_php_files;
use rulite_codegraph::ingest_py::ingest_py_files;
use rulite_codegraph::ingest_scip::ingest_scip_bytes;
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::ingest_ts_files;
use rulite_codegraph::recover::{recover, RecoveryAlgorithm};
use rulite_codegraph::{ingest_rust_files, CodeGraph, EdgeKind, NodeKind};

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rulite-cg-spec-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn names_set(g: &CodeGraph) -> BTreeSet<&str> {
    (0..g.node_count() as u32).map(|i| g.name_of(i)).collect()
}

fn has_node(g: &CodeGraph, kind: NodeKind, name: &str) -> bool {
    (0..g.node_count() as u32).any(|i| g.kind_of(i) == kind && g.name_of(i) == name)
}

fn has_edge(g: &CodeGraph, src: &str, kind: EdgeKind, dst: &str) -> bool {
    g.edges
        .iter()
        .any(|e| g.name_of(e.src) == src && e.kind == kind as u32 && g.name_of(e.dst) == dst)
}

// ---------------------------------------------------------------------------
// Minimal protobuf helpers for SCIP black-box spec test
// ---------------------------------------------------------------------------

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn push_tag(out: &mut Vec<u8>, field: u32, wt: u8) {
    push_varint(out, ((field as u64) << 3) | (wt as u64));
}

fn push_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    push_tag(out, field, 2);
    push_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn push_str(out: &mut Vec<u8>, field: u32, s: &str) {
    push_bytes(out, field, s.as_bytes());
}

fn push_packed_i32(out: &mut Vec<u8>, field: u32, vals: &[i32]) {
    let mut sub = Vec::new();
    for &v in vals {
        push_varint(&mut sub, v as u64);
    }
    push_bytes(out, field, &sub);
}

fn enc_rel(symbol: &str, is_ref: bool, is_impl: bool, is_type_def: bool) -> Vec<u8> {
    let mut b = Vec::new();
    push_str(&mut b, 1, symbol);
    if is_ref {
        push_tag(&mut b, 2, 0);
        push_varint(&mut b, 1);
    }
    if is_impl {
        push_tag(&mut b, 3, 0);
        push_varint(&mut b, 1);
    }
    if is_type_def {
        push_tag(&mut b, 4, 0);
        push_varint(&mut b, 1);
    }
    b
}

fn enc_sym(symbol: &str, kind: i32, display_name: &str, rels: &[Vec<u8>]) -> Vec<u8> {
    let mut b = Vec::new();
    push_str(&mut b, 1, symbol);
    for r in rels {
        push_bytes(&mut b, 4, r);
    }
    if kind != 0 {
        push_tag(&mut b, 5, 0);
        push_varint(&mut b, kind as u64);
    }
    if !display_name.is_empty() {
        push_str(&mut b, 6, display_name);
    }
    b
}

fn enc_occ(range: &[i32], symbol: &str, roles: i32) -> Vec<u8> {
    let mut b = Vec::new();
    push_packed_i32(&mut b, 1, range);
    push_str(&mut b, 2, symbol);
    if roles != 0 {
        push_tag(&mut b, 3, 0);
        push_varint(&mut b, roles as u64);
    }
    b
}

fn enc_doc(rel_path: &str, occs: &[Vec<u8>], syms: &[Vec<u8>]) -> Vec<u8> {
    let mut b = Vec::new();
    push_str(&mut b, 1, rel_path);
    for o in occs {
        push_bytes(&mut b, 2, o);
    }
    for s in syms {
        push_bytes(&mut b, 3, s);
    }
    b
}

fn enc_index(docs: &[Vec<u8>], external_syms: &[Vec<u8>]) -> Vec<u8> {
    let mut b = Vec::new();
    for d in docs {
        push_bytes(&mut b, 2, d);
    }
    for s in external_syms {
        push_bytes(&mut b, 3, s);
    }
    b
}

// ===========================================================================
// Module & Architecture Recovery Specs
// ===========================================================================

#[test]
fn spec_module_of_path_ddd_and_src_subpackages() {
    assert_eq!(module_of_path("crates/engine/src/lib.rs"), "engine");
    assert_eq!(module_of_path("src/auth/guard.rs"), "auth");
    assert_eq!(module_of_path("src/modules/orders/service.ts"), "orders");
    assert_eq!(module_of_path("src/lib.rs"), "src");
    assert_eq!(module_of_path("crates\\auth\\src\\lib.rs"), "auth");
}

#[test]
fn spec_recover_arc_respects_target_k_on_identical_or_empty_embeddings() {
    let g = ingest_rust_files(&[
        ("a.rs".into(), "fn x() {}\n".into()),
        ("b.rs".into(), "fn y() {}\n".into()),
        ("c.rs".into(), "fn z() {}\n".into()),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Arc, Some(2));
    assert_eq!(
        arch.components.len(),
        2,
        "ARC must honor requested target_k=2 when >=2 file units exist"
    );
}

#[test]
fn spec_polyglot_file_node_line_convention_consistent() {
    let rs = ingest_rust_files(&[("a.rs".into(), "pub fn f() {}\n".into())]);
    #[cfg(feature = "ts-ast")]
    let ts = ingest_ts_files(&[("a.ts".into(), "export function f() {}\n".into())]);
    let go = ingest_go_files(&[("a.go".into(), "package a\nfunc F() {}\n".into())]);
    let py = ingest_py_files(&[("a.py".into(), "def f():\n    pass\n".into())]);
    let cpp = ingest_c_cpp_files(&[("a.cpp".into(), "void f() {\n}\n".into())]);
    let php = ingest_php_files(&[("a.php".into(), "<?php\nfunction f() {\n}\n".into())]);
    let jvm = ingest_jvm_files(&[("A.java".into(), "class A {\n  void f() {\n  }\n}\n".into())]);
    let alien = rulite_codegraph::ingest_alien::ingest_alien_files(&[(
        "a.aln".into(),
        "(def f () -> i64 1)\n".into(),
    )]);

    let file_line = |g: &CodeGraph| -> u32 {
        let id = (0..g.node_count() as u32)
            .find(|&i| g.kind_of(i) == NodeKind::File)
            .expect("file node");
        g.line_of(id)
    };
    let rs_line = file_line(&rs);
    let checks: Vec<(&str, &CodeGraph)> = vec![
        #[cfg(feature = "ts-ast")]
        ("ts", &ts),
        ("go", &go),
        ("py", &py),
        ("cpp", &cpp),
        ("php", &php),
        ("jvm", &jvm),
        ("alien", &alien),
    ];
    for (lang, g) in checks {
        assert_eq!(
            file_line(g),
            rs_line,
            "File node line convention must match across languages (mismatch on {lang})"
        );
    }
}

// ===========================================================================
// Rust Language Specs
// ===========================================================================

#[test]
fn spec_rust_single_line_function_calls_and_cycles() {
    let g = ingest_rust_files(&[
        (
            "src/x.rs".into(),
            "use crate::y::step_y;\npub fn step_x() { step_y(); }\n".into(),
        ),
        (
            "src/y.rs".into(),
            "use crate::x::step_x;\npub fn step_y() { step_x(); }\n".into(),
        ),
    ]);
    assert!(has_edge(&g, "step_x", EdgeKind::Calls, "step_y"));
    assert!(has_edge(&g, "step_y", EdgeKind::Calls, "step_x"));
    assert_eq!(build_report(&g).summary.scc_count, 1);
}

#[test]
fn spec_rust_single_line_impl_methods() {
    let g = ingest_rust_files(&[(
        "src/lib.rs".into(),
        "pub fn helper() {}\npub struct S; impl S { pub fn m(&self) { helper(); } }\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "m"));
    assert!(has_edge(&g, "m", EdgeKind::Calls, "helper"));
}

#[test]
fn spec_rust_multiline_impl_header() {
    let g = ingest_rust_files(&[(
        "src/lib.rs".into(),
        "pub trait Runner { fn run(&self); }\npub struct Job<T>(T);\nimpl<T>\n    Runner for Job<T>\n{\n    fn run(&self) {}\n}\n".into(),
    )]);
    assert!(has_edge(&g, "Job", EdgeKind::Inherits, "Runner"));
    assert!(has_node(&g, NodeKind::Function, "run"));
}

#[test]
fn spec_rust_pub_in_use_tree() {
    let g = ingest_rust_files(&[
        ("src/core.rs".into(), "pub fn shared_op() {}\n".into()),
        (
            "src/app.rs".into(),
            "pub(in crate::app) use crate::core::shared_op;\npub fn run() {\n    shared_op();\n}\n"
                .into(),
        ),
    ]);
    assert!(has_edge(&g, "src/app.rs", EdgeKind::Imports, "shared_op"));
}

#[test]
fn spec_rust_cfg_test_method_inside_impl_isolated() {
    let g = ingest_rust_files(&[(
        "src/lib.rs".into(),
        "pub struct S;\nimpl S {\n    pub fn prod(&self) {}\n    #[cfg(test)]\n    pub fn test_only(&self) {}\n}\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "prod"));
    assert!(
        !has_node(&g, NodeKind::Function, "test_only"),
        "#[cfg(test)] method inside impl must be excluded from production graph"
    );
}

#[test]
fn spec_rust_self_recursive_function_is_self_loop() {
    let g = ingest_rust_files(&[(
        "src/lib.rs".into(),
        "pub fn fact(n: u32) -> u32 {\n    if n == 0 {\n        1\n    } else {\n        n * fact(n - 1)\n    }\n}\n".into(),
    )]);
    let r = build_report(&g);
    assert_eq!(
        r.summary.self_loop_count, 1,
        "direct recursion must be recorded as a self-loop"
    );
}

// ===========================================================================
// TypeScript / JS / TSX Specs
// ===========================================================================

#[cfg(feature = "ts-ast")]
#[test]
fn spec_ts_export_default_arrow_and_class_and_export_all() {
    let g = ingest_ts_files(&[
        (
            "src/dep.ts".into(),
            "export function helper() { return 1; }\n".into(),
        ),
        (
            "src/arrow.ts".into(),
            "import { helper } from './dep';\nexport default () => helper();\n".into(),
        ),
        (
            "src/cls.ts".into(),
            "export default class DefaultSvc {}\n".into(),
        ),
        ("src/barrel.ts".into(), "export * from './dep';\n".into()),
    ]);
    assert!(
        has_edge(&g, "default", EdgeKind::Calls, "helper"),
        "export default arrow must expose default function calling helper"
    );
    assert!(
        has_node(&g, NodeKind::Type, "DefaultSvc") || has_node(&g, NodeKind::Type, "default"),
        "export default class must emit a Type node"
    );
    assert!(
        has_edge(&g, "src/barrel.ts", EdgeKind::Imports, "src/dep.ts")
            || has_edge(&g, "src/barrel.ts", EdgeKind::Imports, "helper"),
        "export * from './dep' must emit an Imports edge"
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn spec_ts_skip_declaration_files_in_memory_ingest() {
    let g = ingest_ts_files(&[
        (
            "src/types.d.ts".into(),
            "export declare function dtsFn(): void;\n".into(),
        ),
        (
            "src/types.d.mts".into(),
            "export declare function dmtsFn(): void;\n".into(),
        ),
        (
            "src/types.d.cts".into(),
            "export declare function dctsFn(): void;\n".into(),
        ),
        ("src/real.ts".into(), "export function realFn() {}\n".into()),
    ]);
    let ns = names_set(&g);
    assert!(ns.contains("realFn"));
    assert!(
        !ns.contains("dtsFn"),
        ".d.ts must be skipped in memory ingest"
    );
    assert!(
        !ns.contains("dmtsFn"),
        ".d.mts must be skipped in memory ingest"
    );
    assert!(
        !ns.contains("dctsFn"),
        ".d.cts must be skipped in memory ingest"
    );
}

#[cfg(feature = "ts-ast")]
#[test]
fn spec_ts_jsx_member_component_reference_captured() {
    let g = ingest_ts_files(&[(
        "src/panel.tsx".into(),
        "export const Ui = { Modal: () => null };\nexport function Screen() {\n    return <Ui.Modal />;\n}\n".into(),
    )]);
    assert!(
        has_edge(&g, "Screen", EdgeKind::Calls, "Modal")
            || has_edge(&g, "Screen", EdgeKind::Uses, "Ui"),
        "JSX member expression <Ui.Modal /> must record a dependency edge"
    );
}

// ===========================================================================
// C / C++ Specs
// ===========================================================================

#[test]
fn spec_cpp_single_line_functions_and_inline_constructors() {
    let g = ingest_c_cpp_files(&[(
        "src/widget.cpp".into(),
        "void helper() {}\nvoid caller() { helper(); }\nclass Widget {\npublic:\n    Widget() { helper(); }\n};\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "helper"));
    assert!(has_node(&g, NodeKind::Function, "caller"));
    assert!(has_edge(&g, "caller", EdgeKind::Calls, "helper"));
    assert!(has_edge(&g, "Widget", EdgeKind::Calls, "helper"));
}

#[test]
fn spec_cpp_default_argument_function_signature() {
    let g = ingest_c_cpp_files(&[(
        "src/net.cpp".into(),
        "void init_socket() {\n}\nvoid connect(int timeout = 30) {\n    init_socket();\n}\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "connect"));
    assert!(has_edge(&g, "connect", EdgeKind::Calls, "init_socket"));
}

#[test]
fn spec_cpp_raw_string_literal_does_not_leak_symbols() {
    let g = ingest_c_cpp_files(&[(
        "src/raw.cpp".into(),
        "const char* DOC = R\"(\nvoid fake_raw_fn() {\n}\nclass FakeRaw {};\n)\";\nvoid real_fn() {\n}\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "real_fn"));
    assert!(!has_node(&g, NodeKind::Function, "fake_raw_fn"));
    assert!(!has_node(&g, NodeKind::Type, "FakeRaw"));
}

#[test]
fn spec_cpp_multiline_typedef_struct_alias() {
    let g = ingest_c_cpp_files(&[(
        "src/geom.h".into(),
        "typedef struct {\n    int x;\n    int y;\n} Point2D;\n".into(),
    )]);
    assert!(
        has_node(&g, NodeKind::Type, "Point2D"),
        "multiline typedef struct alias Point2D must be extracted"
    );
}

// ===========================================================================
// Go Specs
// ===========================================================================

#[test]
fn spec_go_block_comment_and_multiline_raw_string_hygiene() {
    let g = ingest_go_files(&[(
        "pkg/hygiene.go".into(),
        "package pkg\n/*\nfunc FakeBlock() {\n}\n*/\nvar s = `\nfunc FakeRaw() {\n}\n`\nfunc RealFn() {\n}\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "RealFn"));
    assert!(!has_node(&g, NodeKind::Function, "FakeBlock"));
    assert!(!has_node(&g, NodeKind::Function, "FakeRaw"));
}

#[test]
fn spec_go_generic_interface_kind_is_trait() {
    let g = ingest_go_files(&[(
        "pkg/repo.go".into(),
        "package pkg\ntype Repository[T any] interface {\n    Get(id string) T\n}\n".into(),
    )]);
    assert!(
        has_node(&g, NodeKind::Trait, "Repository"),
        "generic Go interface Repository[T any] must be classified as Trait"
    );
}

#[test]
fn spec_go_single_line_func_captures_calls() {
    let g = ingest_go_files(&[(
        "pkg/single.go".into(),
        "package pkg\nfunc helper() {}\nfunc entry() { helper() }\n".into(),
    )]);
    assert!(has_edge(&g, "entry", EdgeKind::Calls, "helper"));
}

// ===========================================================================
// JVM (Java / Kotlin) Specs
// ===========================================================================

#[test]
fn spec_jvm_single_line_methods_and_expression_body_calls() {
    let g = ingest_jvm_files(&[
        (
            "src/Svc.java".into(),
            "public class Svc {\n    public void b() {}\n    public void a() { b(); }\n}\n".into(),
        ),
        (
            "src/KtSvc.kt".into(),
            "fun target(): Int = 1\nfun exprCaller(): Int = target()\nfun blockCaller() { target() }\n".into(),
        ),
    ]);
    assert!(has_edge(&g, "a", EdgeKind::Calls, "b"));
    assert!(has_edge(&g, "exprCaller", EdgeKind::Calls, "target"));
    assert!(has_edge(&g, "blockCaller", EdgeKind::Calls, "target"));
}

#[test]
fn spec_jvm_multiline_kotlin_signature_captures_body_calls() {
    let g = ingest_jvm_files(&[(
        "src/Proc.kt".into(),
        "fun validate(input: String): Boolean {\n    return input.isNotEmpty()\n}\nfun process(\n    input: String,\n    flag: Boolean\n) {\n    if (flag) {\n        validate(input)\n    }\n}\n".into(),
    )]);
    assert!(has_edge(&g, "process", EdgeKind::Calls, "validate"));
}

#[test]
fn spec_jvm_comments_and_strings_do_not_leak_symbols() {
    let g = ingest_jvm_files(&[(
        "src/Clean.kt".into(),
        "// fun fakeLine() {\n/* fun fakeBlock() { */\nfun realFn() {\n    val s = \"fun fakeStr() { }\"\n    println(s)\n}\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "realFn"));
    assert!(!has_node(&g, NodeKind::Function, "fakeLine"));
    assert!(!has_node(&g, NodeKind::Function, "fakeBlock"));
    assert!(!has_node(&g, NodeKind::Function, "fakeStr"));
}

#[test]
fn spec_jvm_kotlin_qualified_receiver_calls_captured() {
    let g = ingest_jvm_files(&[
        (
            "src/Auth.kt".into(),
            "class Auth {\n    fun check(token: String): Boolean {\n        return token.isNotEmpty()\n    }\n    fun apply(token: String): Boolean {\n        return check(token)\n    }\n}\n".into(),
        ),
        (
            "src/Bill.java".into(),
            "public class Bill {\n    private final Auth auth = new Auth();\n    public boolean charge(String token) {\n        return auth.check(token) && auth.apply(token);\n    }\n}\n".into(),
        ),
    ]);
    assert!(
        has_edge(&g, "charge", EdgeKind::Calls, "check"),
        "receiver-qualified auth.check(token) must not be dropped as stdlib"
    );
    assert!(
        has_edge(&g, "charge", EdgeKind::Calls, "apply"),
        "receiver-qualified auth.apply(token) must not be dropped as stdlib"
    );
}

// ===========================================================================
// PHP Specs
// ===========================================================================

#[test]
fn spec_php_single_line_methods_and_return_by_ref() {
    let g = ingest_php_files(&[(
        "src/job.php".into(),
        "<?php\ntrait Auditable { public function audit() {} }\nfunction helper() {}\nfunction entry() { helper(); }\nclass Job {\n    use Auditable;\n    public function &getRef() {\n        $this->audit();\n        return $this;\n    }\n}\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "audit"));
    assert!(has_edge(&g, "entry", EdgeKind::Calls, "helper"));
    assert!(has_edge(&g, "getRef", EdgeKind::Calls, "audit"));
}

#[test]
fn spec_php_multiline_signature_three_plus_lines_captures_calls() {
    let g = ingest_php_files(&[(
        "src/svc.php".into(),
        "<?php\nfunction validate($x) {\n    return $x;\n}\nfunction process(\n    $a,\n    $b,\n    $c\n) {\n    return validate($a);\n}\n".into(),
    )]);
    assert!(has_edge(&g, "process", EdgeKind::Calls, "validate"));
}

#[test]
fn spec_php_heredoc_does_not_leak_symbols() {
    let g = ingest_php_files(&[(
        "src/tpl.php".into(),
        "<?php\n$txt = <<<EOF\nclass FakeHeredoc {}\nfunction fake_heredoc_fn() {}\nEOF;\nfunction real_php_fn() {\n}\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "real_php_fn"));
    assert!(!has_node(&g, NodeKind::Type, "FakeHeredoc"));
    assert!(!has_node(&g, NodeKind::Function, "fake_heredoc_fn"));
}

// ===========================================================================
// Python Specs
// ===========================================================================

#[test]
fn spec_py_multiline_def_and_single_line_def_capture_calls() {
    let g = ingest_py_files(&[(
        "app/mod.py".into(),
        "def helper(x):\n    return x\ndef outer(\n    a: int,\n    b: int,\n):\n    return helper(a)\ndef quick(): return helper(1)\n".into(),
    )]);
    assert!(has_edge(&g, "outer", EdgeKind::Calls, "helper"));
    assert!(has_edge(&g, "quick", EdgeKind::Calls, "helper"));
}

#[test]
fn spec_py_multiline_parenthesized_from_import() {
    let g = ingest_py_files(&[
        (
            "pkg/mod.py".into(),
            "class Alpha:\n    pass\nclass Beta:\n    pass\n".into(),
        ),
        (
            "pkg/use.py".into(),
            "from pkg.mod import (\n    Alpha,\n    Beta as B,\n)\n".into(),
        ),
    ]);
    assert!(has_edge(&g, "pkg/use.py", EdgeKind::Imports, "Alpha"));
    assert!(has_edge(&g, "pkg/use.py", EdgeKind::Imports, "Beta"));
}

#[test]
fn spec_py_assigned_and_raw_triple_quoted_strings_do_not_leak() {
    let g = ingest_py_files(&[(
        "app/doc.py".into(),
        "DOC = \"\"\"\nclass FakeDoc:\n    pass\n\"\"\"\nRAW = r\"\"\"\ndef fake_raw_py():\n    pass\n\"\"\"\ndef real_py():\n    pass\n".into(),
    )]);
    assert!(has_node(&g, NodeKind::Function, "real_py"));
    assert!(!has_node(&g, NodeKind::Type, "FakeDoc"));
    assert!(!has_node(&g, NodeKind::Function, "fake_raw_py"));
}

// ===========================================================================
// SCIP Specs
// ===========================================================================

#[test]
fn spec_scip_external_symbol_relationship_creates_target_node_and_edge() {
    let s_sub = "scip-ts npm app 1.0 `types.ts`/Sub#";
    let s_ext = "scip-ts npm ext 1.0 `ext.ts`/ExternalContract#";
    let doc = enc_doc(
        "types.ts",
        &[enc_occ(&[0, 0, 3], s_sub, 1)],
        &[enc_sym(
            s_sub,
            7,
            "Sub",
            &[enc_rel(s_ext, false, true, false)],
        )],
    );
    let ext = enc_sym(s_ext, 21, "ExternalContract", &[]);
    let g = ingest_scip_bytes(&enc_index(&[doc], &[ext])).unwrap();
    assert!(
        has_edge(&g, "Sub", EdgeKind::Inherits, "ExternalContract"),
        "relationship to symbol declared in external_symbols must materialize target and edge"
    );
}

// ===========================================================================
// Auto / Polyglot Specs
// ===========================================================================

#[test]
fn spec_auto_dir_detects_uppercase_and_extended_ts_cpp_extensions() {
    #[cfg(feature = "ts-ast")]
    {
        let dir = unique_tmp("auto_ext");
        write_file(&dir, "src/a.mts", "export function mtsOnly() {}\n");
        let gm = ingest_auto_dir(&dir).unwrap();
        assert!(
            has_node(&gm, NodeKind::Function, "mtsOnly"),
            "ingest_auto_dir must detect .mts files even without .ts siblings"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    let dir2 = unique_tmp("auto_upper");
    write_file(&dir2, "src/b.CPP", "void upperCpp() {\n}\n");
    let gu = ingest_auto_dir(&dir2).unwrap();
    assert!(
        has_node(&gu, NodeKind::Function, "upperCpp"),
        "ingest_auto_dir must detect uppercase .CPP extension"
    );
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn spec_auto_dir_skips_declaration_files_dts_dmts_dcts() {
    let dir = unique_tmp("auto_dts");
    write_file(
        &dir,
        "src/a.d.ts",
        "export declare function dtsFn(): void;\n",
    );
    write_file(
        &dir,
        "src/b.d.mts",
        "export declare function dmtsFn(): void;\n",
    );
    write_file(
        &dir,
        "src/c.d.cts",
        "export declare function dctsFn(): void;\n",
    );
    write_file(&dir, "src/real.ts", "export function realTs() {}\n");
    let gd = ingest_auto_dir(&dir).unwrap();
    let ns_d = names_set(&gd);
    assert_eq!(ns_d.contains("realTs"), cfg!(feature = "ts-ast"));
    assert!(!ns_d.contains("dtsFn"));
    assert!(!ns_d.contains("dmtsFn"));
    assert!(!ns_d.contains("dctsFn"));

    let gm = ingest_auto_files(&[
        (
            "src/b.d.mts".into(),
            "export declare function dmtsFn(): void;\n".into(),
        ),
        (
            "src/c.d.cts".into(),
            "export declare function dctsFn(): void;\n".into(),
        ),
        ("src/real.ts".into(), "export function realTs() {}\n".into()),
    ]);
    let ns_m = names_set(&gm);
    assert_eq!(ns_m.contains("realTs"), cfg!(feature = "ts-ast"));
    assert!(!ns_m.contains("dmtsFn"));
    assert!(!ns_m.contains("dctsFn"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn spec_auto_dir_handles_invalid_utf8_uniformly_across_languages() {
    let d_py = unique_tmp("auto_utf8_uni_py");
    write_file(&d_py, "src/ok.py", "def ok_py():\n    return 1\n");
    fs::write(d_py.join("src/bad.py"), [0xff_u8, 0xfe, 0x0a]).unwrap();
    let py_is_ok = ingest_auto_dir(&d_py).is_ok();
    let _ = fs::remove_dir_all(&d_py);

    let d_rs = unique_tmp("auto_utf8_uni_rs");
    write_file(&d_rs, "src/ok.rs", "pub fn ok_rs() {}\n");
    fs::write(d_rs.join("src/bad.rs"), [0xff_u8, 0xfe, 0x0a]).unwrap();
    let rs_is_ok = ingest_auto_dir(&d_rs).is_ok();
    let _ = fs::remove_dir_all(&d_rs);

    assert_eq!(
        rs_is_ok, py_is_ok,
        "ingest_auto_dir must apply a consistent invalid-UTF-8 policy across languages"
    );
}

// ===========================================================================
// Retrieval (BM25) Specs
// ===========================================================================

#[test]
fn spec_bm25_unicode_word_boundary_no_spurious_ascii_prefix_match() {
    let mut idx = Bm25Index::new().unwrap();
    idx.push("src/vi.txt", "chào thế giới").unwrap();
    let hits = idx.search("ch", 5).unwrap();
    assert!(
        hits.is_empty(),
        "searching short ASCII 'ch' must not falsely match Unicode word 'chào'"
    );
}

#[test]
fn spec_bm25_splits_camel_case_identifiers_like_codegraph_tokenize() {
    let mut idx = Bm25Index::new().unwrap();
    let d0 = idx
        .push("src/auth.rs", "fn verifySessionToken() {}")
        .unwrap();
    let hits = idx.search("session", 5).unwrap();
    assert_eq!(
        hits.len(),
        1,
        "Bm25Index should split camelCase identifiers so 'session' matches 'verifySessionToken'"
    );
    assert_eq!(hits[0].0, d0);
}
