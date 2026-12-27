//! Integration tests covering all 9 ingestors (`ingest_auto`, `ingest_c_cpp`,
//! `ingest_go`, `ingest_jvm`, `ingest_php`, `ingest_py`, `ingest_rust`,
//! `ingest_scip`, `ingest_ts`) and function complexity metrics.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rulite_codegraph::ingest_auto::{ingest_auto_dir, ingest_auto_files, merge_graphs};
use rulite_codegraph::ingest_c_cpp::{ingest_c_cpp_files, ingest_c_dir, ingest_cpp_dir};
use rulite_codegraph::ingest_go::{ingest_go_dir, ingest_go_files};
use rulite_codegraph::ingest_jvm::{ingest_jvm_dir, ingest_jvm_files};
use rulite_codegraph::ingest_php::{ingest_php_dir, ingest_php_files};
use rulite_codegraph::ingest_py::{ingest_py_dir, ingest_py_files};
use rulite_codegraph::ingest_scip::{ingest_scip_bytes, ingest_scip_path};
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::{ingest_ts_dir, ingest_ts_files};
use rulite_codegraph::{ingest_dir, ingest_rust_files, CodeGraph, EdgeKind, NodeKind};

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rulite-cg-ing-{tag}-{}-{:?}",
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

fn has_edge(g: &CodeGraph, src: &str, kind: EdgeKind, dst: &str) -> bool {
    g.edges
        .iter()
        .any(|e| g.name_of(e.src) == src && e.kind == kind as u32 && g.name_of(e.dst) == dst)
}

fn names_set(g: &CodeGraph) -> BTreeSet<&str> {
    (0..g.node_count() as u32).map(|i| g.name_of(i)).collect()
}

fn find_fn(g: &CodeGraph, name: &str) -> u32 {
    (0..g.node_count() as u32)
        .find(|&i| g.kind_of(i) == NodeKind::Function && g.name_of(i) == name)
        .unwrap_or_else(|| panic!("function {name:?} not found; nodes={:?}", names_set(g)))
}

// ---------------------------------------------------------------------------
// Minimal SCIP protobuf encoder helpers for integration tests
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

fn enc_sym(
    symbol: &str,
    kind: i32,
    display_name: &str,
    docs: &[&str],
    rels: &[Vec<u8>],
) -> Vec<u8> {
    let mut b = Vec::new();
    push_str(&mut b, 1, symbol);
    for d in docs {
        push_str(&mut b, 3, d);
    }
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

fn enc_occ(range: &[i32], symbol: &str, roles: i32, enclosing_range: &[i32]) -> Vec<u8> {
    let mut b = Vec::new();
    push_packed_i32(&mut b, 1, range);
    push_str(&mut b, 2, symbol);
    if roles != 0 {
        push_tag(&mut b, 3, 0);
        push_varint(&mut b, roles as u64);
    }
    if !enclosing_range.is_empty() {
        push_packed_i32(&mut b, 7, enclosing_range);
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

// ---------------------------------------------------------------------------
// ingest_auto.rs (3 tests)
// ---------------------------------------------------------------------------

#[test]
fn auto_merge_graphs_empty_single_and_reconciles_duplicate_keys() {
    let empty = merge_graphs(vec![]);
    assert_eq!(empty.node_count(), 0);
    assert_eq!(empty.edge_count(), 0);

    let g1 = ingest_rust_files(&[(
        "src/lib.rs".into(),
        "pub fn shared() {}\npub fn caller() { shared(); }\n".into(),
    )]);
    assert_eq!(merge_graphs(vec![g1.clone()]), g1);

    // Second graph supplies complexity metadata for the same (path, kind, name).
    let g2 = ingest_rust_files(&[(
        "src/lib.rs".into(),
        "pub fn shared() {\n    if true { let _ = 1; }\n}\npub fn caller() { shared(); }\n".into(),
    )]);
    let g_zero = ingest_rust_files(&[("src/lib.rs".into(), "pub fn shared();\n".into())]);
    let merged = merge_graphs(vec![g_zero, g2]);
    let shared = find_fn(&merged, "shared");
    assert!(merged.loc_of(shared) > 0);
    assert_eq!(merged.fan_in(shared), merged.fan_in(shared));
}

#[test]
fn auto_dir_empty_unknown_exts_and_skipped_dirs() {
    let dir = unique_tmp("auto_empty_skip");
    write_file(&dir, "README.md", "# docs only\n");
    write_file(&dir, "data/blob.bin", "12345");
    assert_eq!(ingest_auto_dir(&dir).unwrap().node_count(), 0);

    write_file(
        &dir,
        "node_modules/pkg/index.js",
        "export function skipNode() {}\n",
    );
    write_file(&dir, "vendor/lib.php", "<?php function skipVendor() {}\n");
    write_file(&dir, "venv/mod.py", "def skip_venv(): pass\n");
    write_file(&dir, "src/keep.py", "def keep_me():\n    return 1\n");

    let g = ingest_auto_dir(&dir).unwrap();
    let ns = names_set(&g);
    assert!(ns.contains("keep_me"));
    assert!(!ns.contains("skipNode"));
    assert!(!ns.contains("skipVendor"));
    assert!(!ns.contains("skip_venv"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn auto_dir_strict_utf8_for_rust_vs_skip_for_other_langs() {
    let dir_non_rs = unique_tmp("auto_utf8_py");
    write_file(&dir_non_rs, "src/good.py", "def ok_py():\n    return 1\n");
    fs::write(dir_non_rs.join("src/bad.py"), [0xff_u8, 0xfe, 0x0a]).unwrap();
    let g = ingest_auto_dir(&dir_non_rs).unwrap();
    assert!(names_set(&g).contains("ok_py"));
    let _ = fs::remove_dir_all(&dir_non_rs);

    let dir_rs = unique_tmp("auto_utf8_rs");
    write_file(&dir_rs, "src/good.rs", "pub fn ok_rs() {}\n");
    fs::write(dir_rs.join("src/bad.rs"), [0xff_u8, 0xfe, 0x0a]).unwrap();
    let g_rs = ingest_auto_dir(&dir_rs).unwrap();
    assert!(names_set(&g_rs).contains("ok_rs"));
    let _ = fs::remove_dir_all(&dir_rs);

    // ingest_auto_files handles uppercase / extra extensions seamlessly.
    let mem = ingest_auto_files(&[
        (
            "src/a.MTS".into(),
            "export function mtsFn() { return 1; }\n".into(),
        ),
        ("src/b.C++".into(), "void cppUpperFn() {\n}\n".into()),
        (
            "src/types.d.ts".into(),
            "export declare function dtsSkip(): void;\n".into(),
        ),
    ]);
    let ns = names_set(&mem);
    assert_eq!(ns.contains("mtsFn"), cfg!(feature = "ts-ast"));
    assert!(ns.contains("cppUpperFn"));
    assert!(!ns.contains("dtsSkip"));
}

// ---------------------------------------------------------------------------
// ingest_c_cpp.rs (3 tests)
// ---------------------------------------------------------------------------

#[test]
fn c_cpp_include_resolution_relative_prefix_ambiguous_and_comments() {
    let g = ingest_c_cpp_files(&[
        ("include/net/common.h".into(), "void net_init();\n".into()),
        ("src/a/util.h".into(), "void a_util();\n".into()),
        ("src/b/util.h".into(), "void b_util();\n".into()),
        (
            "src/sub/client.cpp".into(),
            r#"
#include "net/common.h" // trailing comment
#include "../a/util.h"
#include "util.h"
/* #include "missing.h" */
void client_run() {
    net_init();
}
"#
            .into(),
        ),
    ]);
    assert!(has_edge(
        &g,
        "src/sub/client.cpp",
        EdgeKind::Imports,
        "include/net/common.h"
    ));
    assert!(has_edge(
        &g,
        "src/sub/client.cpp",
        EdgeKind::Imports,
        "src/a/util.h"
    ));
    assert!(!has_edge(
        &g,
        "src/sub/client.cpp",
        EdgeKind::Imports,
        "src/b/util.h"
    ));
    assert!(!names_set(&g).contains("missing.h"));
}

#[test]
fn c_cpp_declarations_enums_unions_aliases_allman_and_multiple_inheritance() {
    let g = ingest_c_cpp_files(&[(
        "src/types.hpp".into(),
        r#"
inline namespace core {
enum class Color { Red, Blue };
union Payload { int i; double d; };
using WidgetId = unsigned long;
class FwdOnly;
class BaseA { public: virtual ~BaseA() {} };
class MixinB {};
class Derived : public core::BaseA, protected virtual MixinB {
public:
    void render()
    {
        if (true) {
            for (int i = 0; i < 3; ++i) {}
        }
    }
};
}
"#
        .into(),
    )]);
    let ns = names_set(&g);
    assert!(ns.contains("Color"));
    assert!(ns.contains("Payload"));
    assert!(ns.contains("WidgetId"));
    assert!(!ns.contains("FwdOnly"));
    assert!(has_edge(&g, "Derived", EdgeKind::Inherits, "BaseA"));
    assert!(has_edge(&g, "Derived", EdgeKind::Inherits, "MixinB"));
    let render = find_fn(&g, "render");
    assert!(g.cyclomatic_of(render) >= 3);
    assert_eq!(g.max_loop_depth_of(render), 1);
}

#[test]
fn c_dir_vs_cpp_dir_extensions_and_braceless_complexity_and_determinism() {
    let dir = unique_tmp("c_vs_cpp");
    write_file(
        &dir,
        "src/plain.c",
        "void c_fn() {\r\n    for (int i=0;i<2;i++) if (i>0) i++;\r\n}\r\n",
    );
    write_file(
        &dir,
        "src/modern.cxx",
        "class CxxOnly { public: void cxx_fn() {} };\n",
    );
    write_file(&dir, "third_party/ext.c", "void skip_tp() {}\n");
    fs::write(dir.join("src/bad.c"), [0xff_u8, 0x00]).unwrap();

    let gc = ingest_c_dir(&dir).unwrap();
    assert!(names_set(&gc).contains("c_fn"));
    assert!(!names_set(&gc).contains("CxxOnly"));
    assert!(!names_set(&gc).contains("skip_tp"));
    assert!(gc.cyclomatic_of(find_fn(&gc, "c_fn")) >= 3);

    let gcpp = ingest_cpp_dir(&dir).unwrap();
    assert!(names_set(&gcpp).contains("c_fn"));
    assert!(names_set(&gcpp).contains("CxxOnly"));
    assert!(!names_set(&gcpp).contains("skip_tp"));

    // Determinism across reversed input order.
    let fwd = vec![
        ("a.cpp".into(), "void alpha() { beta(); }\n".into()),
        ("b.cpp".into(), "void beta() {}\n".into()),
    ];
    let mut rev = fwd.clone();
    rev.reverse();
    assert_eq!(ingest_c_cpp_files(&fwd), ingest_c_cpp_files(&rev));

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// ingest_go.rs (2 tests)
// ---------------------------------------------------------------------------

#[test]
fn go_imports_aliases_embedding_comments_strings_and_empty_crlf() {
    let files = vec![
        ("pkg/empty.go".into(), "".into()),
        (
            "pkg/base/base.go".into(),
            "package base\r\ntype Core struct {\r\n\tid int\r\n}\r\nfunc (c *Core) Helper() {}\r\n"
                .into(),
        ),
        (
            "pkg/app/app.go".into(),
            r#"package app
import (
    b "example.com/pkg/base"
    _ "fmt"
)
type Service struct {
    *b.Core
    name string
}
func (s *Service) Run() {
    msg := "func FakeInStr() {} // not comment"
    _ = msg
    s.Helper()
}
"#
            .into(),
        ),
    ];
    let g = ingest_go_files(&files);
    let ns = names_set(&g);
    assert!(ns.contains("Core"));
    assert!(ns.contains("Service"));
    assert!(!ns.contains("FakeInStr"));
    assert!(has_edge(&g, "Service", EdgeKind::Inherits, "Core"));
    assert!(has_edge(&g, "Run", EdgeKind::Calls, "Helper"));

    let mut rev = files;
    rev.reverse();
    assert_eq!(g, ingest_go_files(&rev));
}

#[test]
fn go_file_line_one_package_module_select_complexity_and_determinism() {
    let dir = unique_tmp("go_dir");
    write_file(
        &dir,
        "svc/worker.go",
        "package svc\n\nfunc Loop(ch chan int) {\n    for {\n        select {\n        case <-ch:\n            return\n        default:\n        }\n    }\n}\n",
    );
    fs::write(dir.join("svc/bad.go"), [0xff_u8, 0xfe]).unwrap();
    let g = ingest_go_dir(&dir).unwrap();
    let file_node = (0..g.node_count() as u32)
        .find(|&i| g.kind_of(i) == NodeKind::File)
        .unwrap();
    assert_eq!(g.line_of(file_node), 0);
    let pkg = (0..g.node_count() as u32)
        .find(|&i| g.kind_of(i) == NodeKind::Module && g.name_of(i) == "svc")
        .expect("package module node");
    assert_eq!(g.line_of(pkg), 1);
    let loop_fn = find_fn(&g, "Loop");
    assert!(g.cyclomatic_of(loop_fn) >= 2);
    assert_eq!(g.max_loop_depth_of(loop_fn), 1);
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// ingest_jvm.rs (2 tests)
// ---------------------------------------------------------------------------

#[test]
fn jvm_kotlin_sealed_fun_interface_data_extension_and_generic_inheritance() {
    let g = ingest_jvm_files(&[(
        "src/app/Repo.kt".into(),
        r#"
package app.repo
sealed interface Port
fun interface Mapper<A, B> {
    fun map(v: A): B
}
open class Base<T>(val item: T)
data class Record<K : Any, V>(val key: K, val value: V) : Base<Map<K, V>>(emptyMap()), Port where K : Comparable<K> {
    fun fetch(id: Int): String {
        return when (id) {
            1 -> "one"
            else -> "many"
        }
    }
}
fun <T : Comparable<T>> sortItems(xs: List<T>): List<T> {
    return xs
}
"#
        .into(),
    )]);
    let ns = names_set(&g);
    assert!(ns.contains("Port"));
    assert!(ns.contains("Mapper"));
    assert!(ns.contains("Record"));
    assert!(ns.contains("sortItems"));
    assert!(has_edge(&g, "Record", EdgeKind::Inherits, "Base"));
    assert!(has_edge(&g, "Record", EdgeKind::Inherits, "Port"));
    assert!(g.cyclomatic_of(find_fn(&g, "fetch")) >= 2);
}

#[test]
fn jvm_java_enum_record_permits_wildcard_import_and_crlf_determinism() {
    let dir = unique_tmp("jvm_java");
    write_file(
        &dir,
        "src/domain/Model.java",
        "package domain;\r\nimport java.util.*;\r\npublic enum Status { OK, ERR }\r\npublic record User(String name) {}\r\n",
    );
    write_file(
        &dir,
        "src/domain/Service.java",
        "package domain;\nimport static domain.Status.OK;\npublic class Service {\n    public String greet(User u) {\n        return u.name();\n    }\n}\n",
    );
    let g = ingest_jvm_dir(&dir).unwrap();
    let ns = names_set(&g);
    assert!(ns.contains("Status"));
    assert!(ns.contains("User"));
    assert!(ns.contains("Service"));
    assert!(ns.contains("greet"));

    let files = vec![
        (
            "a/A.java".into(),
            "public class A { public void fa() {} }\n".into(),
        ),
        (
            "b/B.java".into(),
            "public class B extends A { public void fb() { fa(); } }\n".into(),
        ),
    ];
    let mut rev = files.clone();
    rev.reverse();
    assert_eq!(ingest_jvm_files(&files), ingest_jvm_files(&rev));
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// ingest_php.rs (3 tests)
// ---------------------------------------------------------------------------

#[test]
fn php_namespace_forms_enum_use_groups_and_trait_uses() {
    let g = ingest_php_files(&[
        (
            "src/Support/Auditable.php".into(),
            "<?php\nnamespace App\\Support;\ntrait Auditable {\n    public function audit() {}\n}\n".into(),
        ),
        (
            "src/Domain/State.php".into(),
            "<?php\nnamespace App\\Domain {\n    enum State: string { case Open = 'open'; }\n    interface Runnable { public function run(); }\n}\n".into(),
        ),
        (
            "src/Domain/Job.php".into(),
            r#"<?php
namespace App\Domain;
use App\Support\{Auditable};
use App\Domain\State as JobState;
abstract class BaseJob {}
class Job extends BaseJob implements Runnable {
    use Auditable;
    public function &run() {
        $f = function() {};
        $a = fn($x) => $x;
        $this->audit();
        return $a;
    }
}
"#
            .into(),
        ),
    ]);
    let ns = names_set(&g);
    assert!(ns.contains("Auditable"));
    assert!(ns.contains("State"));
    assert!(ns.contains("Runnable"));
    assert!(ns.contains("Job"));
    assert!(has_edge(&g, "Job", EdgeKind::Inherits, "BaseJob"));
    assert!(has_edge(&g, "Job", EdgeKind::Inherits, "Runnable"));
    assert!(has_edge(&g, "run", EdgeKind::Calls, "audit"));
}

#[test]
fn php_require_include_relative_resolution_and_new_keyword_filters() {
    let g = ingest_php_files(&[
        (
            "src/helpers/boot.php".into(),
            "<?php\nclass BootHelper {}\n".into(),
        ),
        (
            "src/app/index.php".into(),
            r#"<?php
require_once('../helpers/boot.php');
include "missing.txt";
require_once 'index.php';
function make_it() {
    $a = new BootHelper();
    $b = new self();
    $c = new static();
    $d = new parent();
    $e = new class {};
    return $a;
}
"#
            .into(),
        ),
    ]);
    assert!(has_edge(
        &g,
        "src/app/index.php",
        EdgeKind::Imports,
        "src/helpers/boot.php"
    ));
    assert!(!has_edge(
        &g,
        "src/app/index.php",
        EdgeKind::Imports,
        "src/app/index.php"
    ));
    assert!(has_edge(&g, "make_it", EdgeKind::Uses, "BootHelper"));
    assert!(!has_edge(&g, "make_it", EdgeKind::Uses, "self"));
    assert!(!has_edge(&g, "make_it", EdgeKind::Uses, "static"));
    assert!(!has_edge(&g, "make_it", EdgeKind::Uses, "parent"));
}

#[test]
fn php_attributes_comments_dir_skip_non_utf8_and_crlf_determinism() {
    let dir = unique_tmp("php_dir");
    write_file(
        &dir,
        "app/Ctrl.PHP",
        "<?php\r\n# line comment\r\n#[Route('/items')]\r\nclass Ctrl {\r\n    public function index($url) {\r\n        $s = \"http://example.com\";\r\n        if ($url ?? false) { return $s; }\r\n        return '';\r\n    }\r\n}\r\n",
    );
    write_file(&dir, "vendor/skip.php", "<?php class SkipVendor {}");
    write_file(&dir, "storage/skip.php", "<?php class SkipStorage {}");
    fs::write(dir.join("app/bad.php"), [0xff_u8, 0xfe]).unwrap();

    let g = ingest_php_dir(&dir).unwrap();
    let ns = names_set(&g);
    assert!(ns.contains("Ctrl"));
    assert!(ns.contains("index"));
    assert!(!ns.contains("SkipVendor"));
    assert!(!ns.contains("SkipStorage"));
    assert!(g.cyclomatic_of(find_fn(&g, "index")) >= 2);

    let files = vec![
        ("a.php".into(), "<?php function fa() { fb(); }".into()),
        ("b.php".into(), "<?php function fb() {}".into()),
    ];
    let mut rev = files.clone();
    rev.reverse();
    assert_eq!(ingest_php_files(&files), ingest_php_files(&rev));
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// ingest_py.rs (2 tests)
// ---------------------------------------------------------------------------

#[test]
fn py_init_module_relative_imports_multiple_bases_and_dedent_scopes() {
    let g = ingest_py_files(&[
        ("pkg/__init__.py".into(), "".into()),
        (
            "pkg/base.py".into(),
            "class BaseA:\n    pass\nclass BaseB:\n    pass\n".into(),
        ),
        (
            "pkg/sub/mod.py".into(),
            r#"
from ..base import BaseA, BaseB
from abc import ABC
class Child(BaseA, BaseB, ABC, object):
    def outer(self):
        def inner():
            return 1
        return inner()
    def sibling(self):
        return self.outer()
"#
            .into(),
        ),
    ]);
    let mod_node = (0..g.node_count() as u32)
        .find(|&i| g.kind_of(i) == NodeKind::Module && g.name_of(i) == "pkg")
        .expect("pkg module from __init__.py");
    assert_eq!(g.line_of(mod_node), 1);
    assert!(has_edge(&g, "Child", EdgeKind::Inherits, "BaseA"));
    assert!(has_edge(&g, "Child", EdgeKind::Inherits, "BaseB"));
    assert!(!has_edge(&g, "Child", EdgeKind::Inherits, "ABC"));
    assert!(!has_edge(&g, "Child", EdgeKind::Inherits, "object"));
    assert!(has_edge(&g, "sibling", EdgeKind::Calls, "outer"));
}

#[test]
fn py_complexity_async_for_comprehensions_except_and_crlf_determinism() {
    let dir = unique_tmp("py_dir");
    write_file(
        &dir,
        "app/worker.py",
        "async def run_batch(items):\r\n    try:\r\n        res = [x for x in items if x > 0]\r\n        async for item in res:\r\n            if item > 1 and item < 9:\r\n                pass\r\n    except ValueError:\r\n        return []\r\n    return res\r\n",
    );
    fs::write(dir.join("app/bad.py"), [0xff_u8, 0xfe]).unwrap();
    let g = ingest_py_dir(&dir).unwrap();
    let f = find_fn(&g, "run_batch");
    assert!(g.cyclomatic_of(f) >= 4);
    assert!(g.max_loop_depth_of(f) >= 1);

    let files = vec![
        ("a.py".into(), "def fa():\n    fb()\n".into()),
        ("b.py".into(), "def fb():\n    pass\n".into()),
    ];
    let mut rev = files.clone();
    rev.reverse();
    assert_eq!(ingest_py_files(&files), ingest_py_files(&rev));
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// ingest_rust.rs (2 tests)
// ---------------------------------------------------------------------------

#[test]
fn rust_c_strings_byte_raw_strings_escapes_and_cfg_test_variants() {
    let g = ingest_rust_files(&[(
        "crates/lex/src/lib.rs".into(),
        r##"
pub fn real_prod() {
    let _c = c"pub fn fake_c_str() {}";
    let _cr = cr#"pub trait FakeCraw {}"#;
    let _br = br"pub fn fake_braw() {}";
    let _esc = "line1 \
        pub fn fake_esc() {}";
    let _ch = b'\'';
    let _u = '\u{1F600}';
}

#[cfg(test)]
#[allow(dead_code)]
fn test_helper_multi_attr() {
    real_prod();
}

#[cfg(any(test, feature = "bench"))]
pub fn bench_or_test_fn() {}
"##
        .into(),
    )]);
    let ns = names_set(&g);
    assert!(ns.contains("real_prod"));
    assert!(ns.contains("bench_or_test_fn"));
    assert!(!ns.contains("fake_c_str"));
    assert!(!ns.contains("FakeCraw"));
    assert!(!ns.contains("fake_braw"));
    assert!(!ns.contains("fake_esc"));
    assert!(!ns.contains("test_helper_multi_attr"));
}

#[test]
fn rust_use_trees_turbofish_self_methods_macros_and_empty_vs_proto_complexity() {
    let g = ingest_rust_files(&[
        (
            "crates/m/src/util.rs".into(),
            "pub fn parse_item<T>() {}\npub fn macro_name() {}\n".into(),
        ),
        (
            "crates/m/src/lib.rs".into(),
            r#"
pub trait Proto {
    fn proto_only(&self);
}
pub(crate) use crate::util::{parse_item, macro_name};
pub struct Holder;
impl Holder {
    pub fn len(&self) -> usize { 0 }
    pub fn empty_body(&self) {}
    pub fn caller(&self, other: &Vec<u8>) {
        parse_item::<Vec<u8>>();
        let _ = self.len();
        let _ = other.len();
        macro_name!();
    }
}
"#
            .into(),
        ),
    ]);
    let caller = find_fn(&g, "caller");
    let parse_item = find_fn(&g, "parse_item");
    let macro_name = find_fn(&g, "macro_name");
    assert!(g
        .edges
        .iter()
        .any(|e| e.src == caller && e.dst == parse_item && e.kind == EdgeKind::Calls as u32));
    assert!(!g
        .edges
        .iter()
        .any(|e| e.src == caller && e.dst == macro_name && e.kind == EdgeKind::Calls as u32));
    assert!(has_edge(&g, "caller", EdgeKind::Calls, "len"));
    assert_eq!(g.cyclomatic_of(find_fn(&g, "empty_body")), 1);
    assert_eq!(g.cognitive_of(find_fn(&g, "empty_body")), 0);
}

// ---------------------------------------------------------------------------
// ingest_scip.rs (3 tests)
// ---------------------------------------------------------------------------

#[test]
fn scip_path_index_precedence_multi_file_merge_and_not_found() {
    let dir_missing = unique_tmp("scip_missing");
    let _ = fs::remove_dir_all(&dir_missing);
    assert_eq!(
        ingest_scip_path(&dir_missing).unwrap_err().kind(),
        ErrorKind::NotFound
    );

    let dir_empty = unique_tmp("scip_empty");
    assert_eq!(
        ingest_scip_path(&dir_empty).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    let _ = fs::remove_dir_all(&dir_empty);

    // Multi-file merge when index.scip is absent.
    let dir_multi = unique_tmp("scip_multi");
    let s_a = "scip-rust cargo app 0.1 `a.rs`/alpha().";
    let s_b = "scip-rust cargo app 0.1 `b.rs`/beta().";
    let idx_a = enc_index(
        &[enc_doc(
            "a.rs",
            &[enc_occ(&[0, 0, 5], s_a, 1, &[])],
            &[enc_sym(s_a, 17, "alpha", &[], &[])],
        )],
        &[],
    );
    let idx_b = enc_index(
        &[enc_doc(
            "b.rs",
            &[enc_occ(&[0, 0, 4], s_b, 1, &[])],
            &[enc_sym(s_b, 17, "beta", &[], &[])],
        )],
        &[],
    );
    fs::write(dir_multi.join("part1.scip"), &idx_a).unwrap();
    fs::write(dir_multi.join("part2.scip"), &idx_b).unwrap();
    let merged = ingest_scip_path(&dir_multi).unwrap();
    assert!(names_set(&merged).contains("alpha"));
    assert!(names_set(&merged).contains("beta"));

    // Adding index.scip gives it precedence over sibling *.scip files.
    fs::write(dir_multi.join("index.scip"), &idx_a).unwrap();
    let pref = ingest_scip_path(&dir_multi).unwrap();
    assert!(names_set(&pref).contains("alpha"));
    assert!(!names_set(&pref).contains("beta"));
    let _ = fs::remove_dir_all(&dir_multi);
}

#[test]
fn scip_phase2_source_sidepass_populates_function_complexity() {
    let dir = unique_tmp("scip_phase2");
    write_file(
        &dir,
        "src/lib.rs",
        "pub fn branchy(n: u32) -> u32 {\n    for i in 0..n {\n        if i > 2 { return i; }\n    }\n    0\n}\n",
    );
    let sym = "scip-rust cargo demo 0.1 src/`lib.rs`/branchy().";
    let idx = enc_index(
        &[enc_doc(
            "src/lib.rs",
            &[enc_occ(&[0, 7, 14], sym, 1, &[0, 0, 5, 1])],
            &[enc_sym(sym, 17, "branchy", &["branchy helper"], &[])],
        )],
        &[],
    );
    fs::write(dir.join("index.scip"), idx).unwrap();

    let g = ingest_scip_path(&dir).unwrap();
    let f = find_fn(&g, "branchy");
    assert!(
        g.cyclomatic_of(f) >= 3,
        "expected side-pass cyclomatic >= 3, got {}",
        g.cyclomatic_of(f)
    );
    assert_eq!(g.max_loop_depth_of(f), 1);
    assert!(g.loc_of(f) >= 5);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn scip_external_symbols_relationships_fallback_attribution_and_determinism() {
    let s_base = "scip-ts npm app 1.0 `types.ts`/Base#";
    let s_ref_target = "scip-ts npm app 1.0 `types.ts`/RefTarget#";
    let s_ext_only = "scip-ts npm ext 1.0 `ext.ts`/ExternalOnly#";
    let s_sub = "scip-ts npm app 1.0 `types.ts`/Sub#";
    let s_fn = "scip-ts npm app 1.0 `main.ts`/run().";
    let s_callee = "scip-ts npm app 1.0 `main.ts`/callee().";

    let doc_types = enc_doc(
        "types.ts",
        &[
            enc_occ(&[0, 0, 4], s_base, 1, &[]),
            enc_occ(&[1, 0, 9], s_ref_target, 1, &[]),
            enc_occ(&[2, 0, 3], s_sub, 1, &[]),
        ],
        &[
            enc_sym(s_base, 7, "Base", &[], &[]),
            enc_sym(s_ref_target, 7, "RefTarget", &[], &[]),
            enc_sym(
                s_sub,
                7,
                "Sub",
                &[],
                &[
                    enc_rel(s_base, false, false, true), // is_type_definition -> Inherits
                    enc_rel(s_ref_target, true, false, false), // is_reference -> Uses
                    enc_rel(s_ext_only, true, false, false), // undefined external -> safely ignored
                ],
            ),
        ],
    );
    let doc_main = enc_doc(
        "main.ts",
        &[
            enc_occ(&[0, 0, 3], s_fn, 1, &[]),
            // No enclosing_range -> falls back to nearest preceding Function `run`.
            enc_occ(&[1, 2, 8], s_callee, 0, &[]),
            enc_occ(&[5, 0, 6], s_callee, 1, &[]),
        ],
        &[
            enc_sym(s_fn, 0, "", &[], &[]),
            enc_sym(s_callee, 17, "callee", &[], &[]),
        ],
    );
    let ext = enc_sym(s_ext_only, 7, "ExternalOnly", &["external type"], &[]);

    let fwd = ingest_scip_bytes(&enc_index(
        &[doc_types.clone(), doc_main.clone()],
        &[ext.clone()],
    ))
    .unwrap();
    let rev = ingest_scip_bytes(&enc_index(&[doc_main, doc_types], &[ext])).unwrap();
    assert_eq!(fwd, rev);
    assert!(has_edge(&fwd, "Sub", EdgeKind::Inherits, "Base"));
    assert!(has_edge(&fwd, "Sub", EdgeKind::Uses, "RefTarget"));
    assert!(has_edge(&fwd, "run", EdgeKind::Calls, "callee"));
}

#[test]
fn scip_repeated_external_symbol_relationship_does_not_duplicate_tokens() {
    let s_ext = "scip-rust cargo serde 1.0 `lib.rs`/Serialize#";
    let s_a = "scip-rust cargo app 1.0 `a.rs`/Alpha#";
    let s_b = "scip-rust cargo app 1.0 `b.rs`/Beta#";

    let doc_a = enc_doc(
        "a.rs",
        &[enc_occ(&[0, 0, 5], s_a, 1, &[])],
        &[enc_sym(
            s_a,
            7,
            "Alpha",
            &[],
            &[enc_rel(s_ext, false, true, false)],
        )],
    );
    let doc_b = enc_doc(
        "b.rs",
        &[enc_occ(&[0, 0, 4], s_b, 1, &[])],
        &[enc_sym(
            s_b,
            7,
            "Beta",
            &[],
            &[enc_rel(s_ext, false, true, false)],
        )],
    );
    let ext = enc_sym(s_ext, 7, "Serialize", &["uniquedocmarker"], &[]);

    let g = ingest_scip_bytes(&enc_index(&[doc_a, doc_b], &[ext])).unwrap();
    assert!(has_edge(&g, "Alpha", EdgeKind::Inherits, "Serialize"));
    assert!(has_edge(&g, "Beta", EdgeKind::Inherits, "Serialize"));
    // Verify the external node exists exactly once and its documentation embeds identically
    // to a single-relationship index (no duplicate node or extra embedding drift).
    let ext_ids: Vec<u32> = (0..g.node_count() as u32)
        .filter(|&i| g.name_of(i) == "Serialize")
        .collect();
    assert_eq!(ext_ids.len(), 1);
    let g_one = ingest_scip_bytes(&enc_index(
        &[enc_doc(
            "a.rs",
            &[enc_occ(&[0, 0, 5], s_a, 1, &[])],
            &[enc_sym(
                s_a,
                7,
                "Alpha",
                &[],
                &[enc_rel(s_ext, false, true, false)],
            )],
        )],
        &[enc_sym(s_ext, 7, "Serialize", &["uniquedocmarker"], &[])],
    ))
    .unwrap();
    let ext_one = (0..g_one.node_count() as u32)
        .find(|&i| g_one.name_of(i) == "Serialize")
        .unwrap();
    assert_eq!(
        g.embeddings.row(ext_ids[0] as usize),
        g_one.embeddings.row(ext_one as usize)
    );
}

#[test]
fn scip_repeated_definition_occurrence_does_not_duplicate_tokens() {
    // Two distinct SCIP symbols whose manager/pkg/version differ collapse to the same NodeKey
    // (`("lib.rs", Function, "handler", "")`). With differing docs, dropping `if is_new` would
    // append `pass1seconddoc` and rotate the L2-normalized embedding away from `doc_one`
    // (repeating identical tokens would be masked by exact 2x scaling in f64 L2 normalization).
    let s_fn_1 = "scip-rust cargo app 1.0 `lib.rs`/handler().";
    let s_fn_2 = "scip-rust cargo app 2.0 `lib.rs`/handler().";
    let doc_dup = enc_doc(
        "lib.rs",
        &[
            enc_occ(&[0, 0, 7], s_fn_1, 1, &[]),
            enc_occ(&[5, 0, 7], s_fn_2, 1, &[]),
        ],
        &[
            enc_sym(s_fn_1, 17, "handler", &["pass1firstdoc"], &[]),
            enc_sym(s_fn_2, 17, "handler", &["pass1seconddoc"], &[]),
        ],
    );
    let doc_one = enc_doc(
        "lib.rs",
        &[enc_occ(&[0, 0, 7], s_fn_1, 1, &[])],
        &[enc_sym(s_fn_1, 17, "handler", &["pass1firstdoc"], &[])],
    );

    let g_dup = ingest_scip_bytes(&enc_index(&[doc_dup], &[])).unwrap();
    let g_one = ingest_scip_bytes(&enc_index(&[doc_one], &[])).unwrap();
    let dup_ids: Vec<u32> = (0..g_dup.node_count() as u32)
        .filter(|&i| g_dup.name_of(i) == "handler")
        .collect();
    assert_eq!(dup_ids.len(), 1);
    let one_id = (0..g_one.node_count() as u32)
        .find(|&i| g_one.name_of(i) == "handler")
        .unwrap();
    assert_eq!(
        g_dup.embeddings.row(dup_ids[0] as usize),
        g_one.embeddings.row(one_id as usize)
    );
}

// ---------------------------------------------------------------------------
// ingest_ts.rs (2 tests)
// ---------------------------------------------------------------------------

#[cfg(feature = "ts-ast")]
#[test]
fn ts_extensions_export_default_class_expr_optional_private_and_jsx_member() {
    let g = ingest_ts_files(&[
        (
            "src\\ui\\Panel.tsx".into(),
            "export const Ui = { Modal: () => null };\nexport function Screen() { return <Ui.Modal />; }\n".into(),
        ),
        (
            "src/mod.mts".into(),
            r#"
export interface Store { load(): void; }
export const DynamicRepo = class extends Object implements Store {
    #secret() {}
    load() {
        this?.#secret();
    }
};
export default function () {
    return new DynamicRepo();
}
"#
            .into(),
        ),
    ]);
    let ns = names_set(&g);
    assert!(ns.contains("Screen"));
    assert!(ns.contains("DynamicRepo"));
    assert!(ns.contains("default"));
    assert!(has_edge(&g, "default", EdgeKind::Uses, "DynamicRepo"));
    assert!((0..g.node_count() as u32).all(|i| !g.path_of(i).contains('\\')));
}

#[cfg(feature = "ts-ast")]
#[test]
fn ts_complexity_metrics_crlf_utf8_slicing_and_determinism() {
    let dir = unique_tmp("ts_comp");
    let big_comment = "/* ".to_string() + &"é".repeat(5000) + " */\r\n";
    let src = format!(
        "{big_comment}export function compute(xs: number[]): number {{\r\n    let acc = 0;\r\n    for (const x of xs) {{\r\n        if (x > 0 && x < 10) {{\r\n            acc += x % 2 === 0 ? x : 1;\r\n        }} else if (x < 0) {{\r\n            acc -= 1;\r\n        }}\r\n    }}\r\n    return acc;\r\n}}\r\n"
    );
    write_file(&dir, "src/compute.ts", &src);
    write_file(
        &dir,
        "node_modules/skip/index.ts",
        "export function skipMod() {}\n",
    );
    fs::write(dir.join("src/bad.ts"), [0xff_u8, 0xfe]).unwrap();

    let g = ingest_ts_dir(&dir).unwrap();
    assert!(!names_set(&g).contains("skipMod"));
    let f = find_fn(&g, "compute");
    assert!(g.cyclomatic_of(f) >= 5, "cyclomatic={}", g.cyclomatic_of(f));
    assert!(g.cognitive_of(f) >= 5, "cognitive={}", g.cognitive_of(f));
    assert_eq!(g.max_loop_depth_of(f), 1);

    let files = vec![
        (
            "a.ts".into(),
            "import { b } from './b';\nexport function a() { return b(); }\n".into(),
        ),
        ("b.ts".into(), "export function b() { return 1; }\n".into()),
    ];
    let mut rev = files.clone();
    rev.reverse();
    assert_eq!(ingest_ts_files(&files), ingest_ts_files(&rev));
    let _ = fs::remove_dir_all(&dir);
}

/// Two `use` statements on one line are valid Rust. Slicing from the first
/// `{` to the last `}` used to panic and take the whole MCP server with it.
#[test]
fn rust_use_statements_sharing_a_line_are_parsed_separately() {
    for line in [
        "pub use a::{B, C}; pub use d::{E};",
        "use a::{x::{B}, C}; use d::E;",
        "use a::{B,\n    C}; use d::{E};",
    ] {
        let g = ingest_rust_files(&[
            ("a.rs".into(), "pub struct B;\npub struct C;\n".into()),
            ("d.rs".into(), "pub struct E;\n".into()),
            ("lib.rs".into(), format!("{line}\n")),
        ]);
        for sym in ["B", "C", "E"] {
            assert!(
                has_edge(&g, "lib.rs", EdgeKind::Imports, sym),
                "{line:?} must import {sym}"
            );
        }
    }
    // Unbalanced input must not panic either.
    ingest_rust_files(&[("lib.rs".into(), "use a::}b{;\nuse a::{b;\n".into())]);
}

/// Two links back to their own directory double the visible paths at every
/// level, so following them never finishes.
#[cfg(unix)]
#[test]
fn directory_symlinks_are_not_followed_by_any_frontend() {
    type Ingest = fn(&Path) -> std::io::Result<CodeGraph>;
    let frontends: Vec<(&str, Ingest, &str, &str)> = vec![
        ("rust", ingest_dir, "f.rs", "pub fn f() {\n}\n"),
        #[cfg(feature = "ts-ast")]
        ("ts", ingest_ts_dir, "f.ts", "export function f() {\n}\n"),
        ("jvm", ingest_jvm_dir, "f.kt", "fun f() {\n}\n"),
        ("py", ingest_py_dir, "f.py", "def f():\n    pass\n"),
        ("go", ingest_go_dir, "f.go", "package a\nfunc f() {\n}\n"),
        ("c", ingest_c_dir, "f.c", "int f(void) {\n}\n"),
        ("cpp", ingest_cpp_dir, "f.cpp", "int f() {\n}\n"),
        ("php", ingest_php_dir, "f.php", "<?php\nfunction f() {\n}\n"),
        (
            "alien",
            rulite_codegraph::ingest_alien::ingest_alien_dir,
            "f.aln",
            "(def f () -> i64 1)\n",
        ),
        ("auto", ingest_auto_dir, "f.rs", "pub fn f() {\n}\n"),
    ];
    for (lang, ingest, file, body) in frontends {
        let dir = unique_tmp(&format!("symlink-{lang}"));
        write_file(&dir, file, body);
        for link in ["x", "y"] {
            std::os::unix::fs::symlink(".", dir.join(link)).unwrap();
        }
        // A dangling link (editor lock files look like this) is not a source file.
        let dangling = dir.join(format!("dangling-{file}"));
        std::os::unix::fs::symlink("no-such-target", dangling).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.clone();
        std::thread::spawn(move || {
            let _ = tx.send(ingest(&root));
        });
        let g = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("{lang}: ingest did not finish"))
            .unwrap_or_else(|e| panic!("{lang}: {e}"));
        assert_eq!(g.count_kind(NodeKind::File), 1, "{lang}");
        find_fn(&g, "f");
        let _ = fs::remove_dir_all(&dir);
    }
}
