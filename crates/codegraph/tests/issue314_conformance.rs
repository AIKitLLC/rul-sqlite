//! Cross-language conformance suite for issue #314:
//! canonical `(module, fqn)` identity and zero false cross-type edges/SCCs across
//! Rust, TypeScript/JavaScript, Python, Go, JVM (Kotlin/Java), C/C++, PHP, and SCIP.

use std::collections::{BTreeMap, BTreeSet};

use rulite_codegraph::build_report;
use rulite_codegraph::delta::delta_json;
use rulite_codegraph::explore::{explore_graph, ExploreOptions};
use rulite_codegraph::ingest_c_cpp::ingest_c_cpp_files;
use rulite_codegraph::ingest_go::ingest_go_files;
use rulite_codegraph::ingest_jvm::ingest_jvm_files;
use rulite_codegraph::ingest_php::ingest_php_files;
use rulite_codegraph::ingest_py::ingest_py_files;
use rulite_codegraph::ingest_scip::ingest_scip_bytes;
#[cfg(feature = "ts-ast")]
use rulite_codegraph::ingest_ts::ingest_ts_files;
use rulite_codegraph::{ingest_rust_files, CodeGraph, EdgeKind, NodeKind};

// ---------------------------------------------------------------------------
// Minimal test-only JSON parser (crate has zero serde dependency).
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    fn as_obj(&self) -> &BTreeMap<String, Json> {
        match self {
            Json::Obj(m) => m,
            other => panic!("expected JSON object, got {other:?}"),
        }
    }
    fn as_arr(&self) -> &[Json] {
        match self {
            Json::Arr(a) => a,
            other => panic!("expected JSON array, got {other:?}"),
        }
    }
    fn as_str(&self) -> &str {
        match self {
            Json::Str(s) => s.as_str(),
            other => panic!("expected JSON string, got {other:?}"),
        }
    }
    fn get(&self, key: &str) -> Option<&Json> {
        self.as_obj().get(key)
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn parse_str(&mut self) -> String {
        assert_eq!(self.b[self.i], b'"');
        self.i += 1;
        let mut s = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            if c == b'"' {
                return s;
            }
            if c == b'\\' {
                let esc = self.b[self.i];
                self.i += 1;
                match esc {
                    b'"' => s.push('"'),
                    b'\\' => s.push('\\'),
                    b'/' => s.push('/'),
                    b'n' => s.push('\n'),
                    b'r' => s.push('\r'),
                    b't' => s.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(&self.b[self.i..self.i + 4]).unwrap();
                        self.i += 4;
                        s.push(char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap());
                    }
                    other => panic!("unknown escape: {other}"),
                }
            } else {
                let start = self.i - 1;
                let ch = std::str::from_utf8(&self.b[start..])
                    .ok()
                    .and_then(|t| t.chars().next())
                    .unwrap_or_else(|| {
                        let mut end = self.i;
                        while end < self.b.len() && (self.b[end] & 0xC0) == 0x80 {
                            end += 1;
                        }
                        self.i = end;
                        std::str::from_utf8(&self.b[start..end])
                            .unwrap()
                            .chars()
                            .next()
                            .unwrap()
                    });
                if ch.len_utf8() > 1 {
                    self.i = start + ch.len_utf8();
                }
                s.push(ch);
            }
        }
        panic!("unterminated JSON string");
    }
    fn parse_val(&mut self) -> Json {
        self.skip_ws();
        match self.b[self.i] {
            b'{' => {
                self.i += 1;
                let mut m = BTreeMap::new();
                self.skip_ws();
                if self.b[self.i] == b'}' {
                    self.i += 1;
                    return Json::Obj(m);
                }
                loop {
                    self.skip_ws();
                    let k = self.parse_str();
                    self.skip_ws();
                    assert_eq!(self.b[self.i], b':');
                    self.i += 1;
                    let v = self.parse_val();
                    m.insert(k, v);
                    self.skip_ws();
                    if self.b[self.i] == b',' {
                        self.i += 1;
                        continue;
                    }
                    assert_eq!(self.b[self.i], b'}');
                    self.i += 1;
                    return Json::Obj(m);
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                self.skip_ws();
                if self.b[self.i] == b']' {
                    self.i += 1;
                    return Json::Arr(a);
                }
                loop {
                    a.push(self.parse_val());
                    self.skip_ws();
                    if self.b[self.i] == b',' {
                        self.i += 1;
                        continue;
                    }
                    assert_eq!(self.b[self.i], b']');
                    self.i += 1;
                    return Json::Arr(a);
                }
            }
            b'"' => Json::Str(self.parse_str()),
            b't' => {
                assert!(self.b[self.i..].starts_with(b"true"));
                self.i += 4;
                Json::Bool(true)
            }
            b'f' => {
                assert!(self.b[self.i..].starts_with(b"false"));
                self.i += 5;
                Json::Bool(false)
            }
            b'n' => {
                assert!(self.b[self.i..].starts_with(b"null"));
                self.i += 4;
                Json::Null
            }
            _ => {
                let start = self.i;
                while self.i < self.b.len()
                    && (self.b[self.i].is_ascii_digit()
                        || matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E'))
                {
                    self.i += 1;
                }
                let s = std::str::from_utf8(&self.b[start..self.i]).unwrap();
                Json::Num(s.parse().unwrap())
            }
        }
    }
}

fn parse_json(s: &str) -> Json {
    Parser {
        b: s.as_bytes(),
        i: 0,
    }
    .parse_val()
}

fn assert_has_module_fqn(entry: &Json, ctx: &str) {
    let module = entry
        .get("module")
        .unwrap_or_else(|| panic!("{ctx}: missing module in {entry:?}"))
        .as_str();
    let fqn = entry
        .get("fqn")
        .unwrap_or_else(|| panic!("{ctx}: missing fqn in {entry:?}"))
        .as_str();
    assert!(!module.is_empty(), "{ctx}: empty module in {entry:?}");
    assert!(!fqn.is_empty(), "{ctx}: empty fqn in {entry:?}");
    assert!(
        fqn.contains("::"),
        "{ctx}: fqn must be qualified, got {fqn:?}"
    );
}

/// Shared invariant verifier for every language in the matrix:
/// - Expected 4 types * 3 methods (`sample`, `run`, `reset`) = 12 distinct `(module, fqn)` nodes.
/// - Zero cross-type `calls` edges between distinct types.
/// - Zero false function SCCs and zero false self-loops.
/// - `arcade_report` JSON exposes `module` + `fqn` on every item.
/// - `explore_graph` exposes `module` + `fqn` on matches, callers, callees, and blast preview.
fn verify_matrix_graph(
    lang: &str,
    g: &CodeGraph,
    method_names: [&str; 3],
    expected_self_calls: &[(&str, &str)],
    expected_explicit_calls: &[(&str, &str)],
) {
    let r = build_report(g);
    assert_eq!(
        r.summary.function_scc_count, 0,
        "{lang}: false function SCCs: {:?}",
        r.sccs
    );
    assert_eq!(
        r.summary.function_self_loop_count, 0,
        "{lang}: false self-loops: {:?}",
        r.self_loops
    );

    let mut seen_methods: BTreeSet<(String, String)> = BTreeSet::new();
    let mut id_by_fqn: BTreeMap<String, u32> = BTreeMap::new();
    for id in 0..g.node_count() as u32 {
        if g.kind_of(id) == NodeKind::Function {
            let nm = g.name_of(id);
            let bare = nm.rsplit('.').next().unwrap_or(nm);
            if method_names.contains(&bare) {
                let mod_name = g.module_of(id);
                let fqn = g.fqn_of(id);
                assert!(
                    seen_methods.insert((mod_name.clone(), fqn.clone())),
                    "{lang}: duplicate (module, fqn) = ({mod_name:?}, {fqn:?})"
                );
                id_by_fqn.insert(fqn, id);
            }
        }
    }
    assert_eq!(
        seen_methods.len(),
        12,
        "{lang}: expected 12 distinct (module, fqn) methods (2 types x 2 modules x 3 methods), got {seen_methods:?}"
    );

    // Every `calls` edge between two matrix methods must match an explicitly expected intra-type
    // or explicitly-qualified call (zero cross-type leakage!).
    let allowed: BTreeSet<(&str, &str)> = expected_self_calls
        .iter()
        .chain(expected_explicit_calls.iter())
        .copied()
        .collect();
    let calls_kind = EdgeKind::Calls as u32;
    let matrix_ids: BTreeMap<u32, String> = id_by_fqn
        .iter()
        .map(|(fqn, &id)| (id, fqn.clone()))
        .collect();
    let mut actual_edges: BTreeSet<(String, String)> = BTreeSet::new();
    for e in &g.edges {
        if e.kind == calls_kind {
            if let (Some(src_fqn), Some(dst_fqn)) = (matrix_ids.get(&e.src), matrix_ids.get(&e.dst))
            {
                actual_edges.insert((src_fqn.clone(), dst_fqn.clone()));
            }
        }
    }
    let expected_set: BTreeSet<(String, String)> = allowed
        .iter()
        .map(|(s, d)| ((*s).to_string(), (*d).to_string()))
        .collect();
    assert_eq!(
        actual_edges, expected_set,
        "{lang}: calls edges between matrix methods mismatch"
    );

    // Verify arcade_report JSON exposes `module` + `fqn` on every entry.
    let rep_json = parse_json(&r.to_json());
    for (idx, nf) in rep_json
        .get("node_fans")
        .unwrap()
        .as_arr()
        .iter()
        .enumerate()
    {
        assert_has_module_fqn(nf, &format!("{lang}.node_fans[{idx}]"));
    }
    for (idx, ph) in rep_json
        .get("perf_hotspots")
        .unwrap()
        .as_arr()
        .iter()
        .enumerate()
    {
        assert_has_module_fqn(ph, &format!("{lang}.perf_hotspots[{idx}]"));
    }
    for (si, scc) in rep_json.get("sccs").unwrap().as_arr().iter().enumerate() {
        for (mi, mem) in scc.get("members").unwrap().as_arr().iter().enumerate() {
            assert_has_module_fqn(mem, &format!("{lang}.sccs[{si}].members[{mi}]"));
        }
    }
    for (idx, sl) in rep_json
        .get("self_loop_symbols")
        .unwrap()
        .as_arr()
        .iter()
        .enumerate()
    {
        assert_has_module_fqn(sl, &format!("{lang}.self_loop_symbols[{idx}]"));
    }

    // Verify explore_graph JSON exposes `module` + `fqn` everywhere.
    let mut opts = ExploreOptions::new(method_names[0]);
    opts.depth = 2;
    opts.max_matches = 10;
    let ex = explore_graph(g, &opts, None);
    let ex_json = parse_json(&ex.json);
    let matches = ex_json.get("matches").unwrap().as_arr();
    assert!(!matches.is_empty(), "{lang}: explore returned no matches");
    for (i, m) in matches.iter().enumerate() {
        assert_has_module_fqn(m, &format!("{lang}.explore.matches[{i}]"));
        for (ci, c) in m.get("callers").unwrap().as_arr().iter().enumerate() {
            assert_has_module_fqn(c, &format!("{lang}.explore.matches[{i}].callers[{ci}]"));
        }
        for (ci, c) in m.get("callees").unwrap().as_arr().iter().enumerate() {
            assert_has_module_fqn(c, &format!("{lang}.explore.matches[{i}].callees[{ci}]"));
        }
        if let Some(bp) = m.get("blast_preview") {
            for (bi, b) in bp.as_arr().iter().enumerate() {
                assert_has_module_fqn(
                    b,
                    &format!("{lang}.explore.matches[{i}].blast_preview[{bi}]"),
                );
            }
        }
    }
}

#[test]
fn issue314_matrix_rust() {
    let g = ingest_rust_files(&[
        (
            "crates/mod_a/src/svc.rs".into(),
            r#"use mod_b::{Gamma, Delta};
pub struct Alpha;
impl Alpha {
    pub fn sample(&self) { other.sample(); }
    pub fn run(&self) { self.sample(); other.reset(); }
    pub fn reset(&self) { other.run(); }
}
pub struct Beta;
impl Beta {
    pub fn sample(&self) { other.sample(); }
    pub fn run(&self) { self.reset(); other.sample(); }
    pub fn reset(&self) { other.sample(); }
}
"#
            .into(),
        ),
        (
            "crates/mod_b/src/svc.rs".into(),
            r#"pub struct Gamma;
impl Gamma {
    pub fn sample(&self) { other.sample(); }
    pub fn run(&self) { self.sample(); }
    pub fn reset(&self) { other.run(); }
}
pub struct Delta;
impl Delta {
    pub fn sample(&self) { other.sample(); }
    pub fn run(&self) { self.reset(); }
    pub fn reset(&self) { other.sample(); }
}
pub fn trigger() { Delta::sample(&Delta); }
"#
            .into(),
        ),
    ]);
    verify_matrix_graph(
        "rust",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::svc::Alpha::run", "mod_a::svc::Alpha::sample"),
            ("mod_a::svc::Beta::run", "mod_a::svc::Beta::reset"),
            ("mod_b::svc::Gamma::run", "mod_b::svc::Gamma::sample"),
            ("mod_b::svc::Delta::run", "mod_b::svc::Delta::reset"),
        ],
        &[],
    );
    // Verify explicit `Delta::sample()` resolved strictly to `Delta::sample`, NOT `Gamma::sample`.
    let trigger = (0..g.node_count() as u32)
        .find(|&id| g.fqn_of(id) == "mod_b::svc::trigger")
        .unwrap();
    let targets: Vec<String> = g
        .outgoing(trigger)
        .iter()
        .filter(|&&(k, _)| k == EdgeKind::Calls as u32)
        .map(|&(_, dst)| g.fqn_of(dst))
        .collect();
    assert_eq!(targets, vec!["mod_b::svc::Delta::sample"]);
}

#[cfg(feature = "ts-ast")]
#[test]
fn issue314_matrix_typescript() {
    let g = ingest_ts_files(&[
        (
            "mod_a/svc.ts".into(),
            r#"import { Gamma, Delta } from '../mod_b/svc';
export class Alpha {
    sample(other: any) { other.sample(); }
    run(other: any) { this.sample(other); other.reset(); }
    reset(other: any) { other.run(); }
}
export class Beta {
    sample(other: any) { other.sample(); }
    run(other: any) { this.reset(other); other.sample(); }
    reset(other: any) { other.sample(); }
}
"#
            .into(),
        ),
        (
            "mod_b/svc.ts".into(),
            r#"export class Gamma {
    sample(other: any) { other.sample(); }
    run(other: any) { this.sample(other); }
    reset(other: any) { other.run(); }
}
export class Delta {
    sample(other: any) { other.sample(); }
    run(other: any) { this.reset(other); }
    reset(other: any) { other.sample(); }
}
"#
            .into(),
        ),
    ]);
    verify_matrix_graph(
        "typescript",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::svc::Alpha::run", "mod_a::svc::Alpha::sample"),
            ("mod_a::svc::Beta::run", "mod_a::svc::Beta::reset"),
            ("mod_b::svc::Gamma::run", "mod_b::svc::Gamma::sample"),
            ("mod_b::svc::Delta::run", "mod_b::svc::Delta::reset"),
        ],
        &[],
    );
}

#[test]
fn issue314_matrix_python() {
    let g = ingest_py_files(&[
        (
            "mod_a/svc.py".into(),
            r#"from mod_b.svc import Gamma, Delta

class Alpha:
    def sample(self, other):
        other.sample()
    def run(self, other):
        self.sample(other)
        other.reset()
    def reset(self, other):
        other.run()

class Beta:
    def sample(self, other):
        other.sample()
    def run(self, other):
        self.reset(other)
        other.sample()
    def reset(self, other):
        other.sample()
"#
            .into(),
        ),
        (
            "mod_b/svc.py".into(),
            r#"class Gamma:
    def sample(self, other):
        other.sample()
    def run(self, other):
        self.sample(other)
    def reset(self, other):
        other.run()

class Delta:
    def sample(self, other):
        other.sample()
    def run(self, other):
        self.reset(other)
    def reset(self, other):
        other.sample()
"#
            .into(),
        ),
    ]);
    verify_matrix_graph(
        "python",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::svc::Alpha::run", "mod_a::svc::Alpha::sample"),
            ("mod_a::svc::Beta::run", "mod_a::svc::Beta::reset"),
            ("mod_b::svc::Gamma::run", "mod_b::svc::Gamma::sample"),
            ("mod_b::svc::Delta::run", "mod_b::svc::Delta::reset"),
        ],
        &[],
    );
}

#[test]
fn issue314_matrix_go() {
    let g = ingest_go_files(&[
        (
            "mod_a/svc.go".into(),
            "package mod_a\n\
             import \"example.com/mod_b\"\n\
             type Alpha struct{}\n\
             func (a *Alpha) sample(other *Alpha) { other.sample(other) }\n\
             func (a *Alpha) run(other *Alpha) { a.sample(other); other.reset(other) }\n\
             func (a *Alpha) reset(other *Alpha) { other.run(other) }\n\
             type Beta struct{}\n\
             func (b *Beta) sample(other *Beta) { other.sample(other) }\n\
             func (b *Beta) run(other *Beta) { b.reset(other); other.sample(other) }\n\
             func (b *Beta) reset(other *Beta) { other.sample(other) }\n"
                .into(),
        ),
        (
            "mod_b/svc.go".into(),
            "package mod_b\n\
             type Gamma struct{}\n\
             func (g *Gamma) sample(other *Gamma) { other.sample(other) }\n\
             func (g *Gamma) run(other *Gamma) { g.sample(other) }\n\
             func (g *Gamma) reset(other *Gamma) { other.run(other) }\n\
             type Delta struct{}\n\
             func (d *Delta) sample(other *Delta) { other.sample(other) }\n\
             func (d *Delta) run(other *Delta) { d.reset(other) }\n\
             func (d *Delta) reset(other *Delta) { other.sample(other) }\n"
                .into(),
        ),
    ]);
    verify_matrix_graph(
        "go",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::svc::Alpha::run", "mod_a::svc::Alpha::sample"),
            ("mod_a::svc::Beta::run", "mod_a::svc::Beta::reset"),
            ("mod_b::svc::Gamma::run", "mod_b::svc::Gamma::sample"),
            ("mod_b::svc::Delta::run", "mod_b::svc::Delta::reset"),
        ],
        &[],
    );
}

#[test]
fn issue314_matrix_jvm() {
    let g = ingest_jvm_files(&[
        (
            "mod_a/Svc.kt".into(),
            r#"package mod_a
import mod_b.Gamma
import mod_b.Delta
class Alpha {
    fun sample(other: Any) { other.sample() }
    fun run(other: Any) { this.sample(other); other.reset() }
    fun reset(other: Any) { other.run() }
}
class Beta {
    fun sample(other: Any) { other.sample() }
    fun run(other: Any) { this.reset(other); other.sample() }
    fun reset(other: Any) { other.sample() }
}
"#
            .into(),
        ),
        (
            "mod_b/Svc.java".into(),
            r#"package mod_b;
public class Gamma {
    public void sample(Object other) { other.sample(); }
    public void run(Object other) { this.sample(other); }
    public void reset(Object other) { other.run(); }
}
class Delta {
    public void sample(Object other) { other.sample(); }
    public void run(Object other) { this.reset(other); }
    public void reset(Object other) { other.sample(); }
}
"#
            .into(),
        ),
    ]);
    verify_matrix_graph(
        "jvm",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::Svc::Alpha::run", "mod_a::Svc::Alpha::sample"),
            ("mod_a::Svc::Beta::run", "mod_a::Svc::Beta::reset"),
            ("mod_b::Svc::Gamma::run", "mod_b::Svc::Gamma::sample"),
            ("mod_b::Svc::Delta::run", "mod_b::Svc::Delta::reset"),
        ],
        &[],
    );
}

#[test]
fn issue314_matrix_cpp_inline_and_out_of_line() {
    let g = ingest_c_cpp_files(&[
        (
            "mod_a/svc.cpp".into(),
            "class Alpha {\n\
             public:\n\
                 void sample(Alpha* other) { other->sample(other); }\n\
                 void run(Alpha* other) { this->sample(other); other->reset(other); }\n\
                 void reset(Alpha* other) { other->run(other); }\n\
             };\n\
             class Beta {\n\
             public:\n\
                 void sample(Beta* other);\n\
                 void run(Beta* other);\n\
                 void reset(Beta* other);\n\
             };\n\
             void Beta::sample(Beta* other) { other->sample(other); }\n\
             void Beta::run(Beta* other) { this->reset(other); other->sample(other); }\n\
             void Beta::reset(Beta* other) { other->sample(other); }\n"
                .into(),
        ),
        (
            "mod_b/svc.cpp".into(),
            "class Gamma {\n\
             public:\n\
                 void sample(Gamma* other) { other->sample(other); }\n\
                 void run(Gamma* other) { this->sample(other); }\n\
                 void reset(Gamma* other) { other->run(other); }\n\
             };\n\
             class Delta {\n\
             public:\n\
                 void sample(Delta* other) { other->sample(other); }\n\
                 void run(Delta* other) { this->reset(other); }\n\
                 void reset(Delta* other) { other->sample(other); }\n\
             };\n\
             void trigger() { Delta::sample(nullptr); }\n"
                .into(),
        ),
    ]);
    verify_matrix_graph(
        "cpp",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::svc::Alpha::run", "mod_a::svc::Alpha::sample"),
            ("mod_a::svc::Beta::run", "mod_a::svc::Beta::reset"),
            ("mod_b::svc::Gamma::run", "mod_b::svc::Gamma::sample"),
            ("mod_b::svc::Delta::run", "mod_b::svc::Delta::reset"),
        ],
        &[],
    );
    let trigger = (0..g.node_count() as u32)
        .find(|&id| g.fqn_of(id) == "mod_b::svc::trigger")
        .unwrap();
    let targets: Vec<String> = g
        .outgoing(trigger)
        .iter()
        .filter(|&&(k, _)| k == EdgeKind::Calls as u32)
        .map(|&(_, dst)| g.fqn_of(dst))
        .collect();
    assert_eq!(targets, vec!["mod_b::svc::Delta::sample"]);
}

#[test]
fn issue314_matrix_php() {
    let g = ingest_php_files(&[
        (
            "mod_a/svc.php".into(),
            r#"<?php
use ModB\{Gamma, Delta};
class Alpha {
    public function sample($other) { $other->sample(); }
    public function run($other) { $this->sample($other); $other->reset(); }
    public function reset($other) { $other->run(); }
}
class Beta {
    public function sample($other) { $other->sample(); }
    public function run($other) { $this->reset($other); $other->sample(); }
    public function reset($other) { $other->sample(); }
}
"#
            .into(),
        ),
        (
            "mod_b/svc.php".into(),
            r#"<?php
class Gamma {
    public function sample($other) { $other->sample(); }
    public function run($other) { $this->sample($other); }
    public function reset($other) { $other->run(); }
}
class Delta {
    public function sample($other) { $other->sample(); }
    public function run($other) { $this->reset($other); }
    public function reset($other) { $other->sample(); }
}
"#
            .into(),
        ),
    ]);
    verify_matrix_graph(
        "php",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::svc::Alpha::run", "mod_a::svc::Alpha::sample"),
            ("mod_a::svc::Beta::run", "mod_a::svc::Beta::reset"),
            ("mod_b::svc::Gamma::run", "mod_b::svc::Gamma::sample"),
            ("mod_b::svc::Delta::run", "mod_b::svc::Delta::reset"),
        ],
        &[],
    );
}

#[test]
fn issue314_matrix_scip() {
    fn varint(out: &mut Vec<u8>, mut v: u64) {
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
    fn tag(out: &mut Vec<u8>, field: u32, wt: u8) {
        varint(out, ((field as u64) << 3) | (wt as u64));
    }
    fn bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
        tag(out, field, 2);
        varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }
    fn packed(out: &mut Vec<u8>, field: u32, vals: &[i32]) {
        let mut sub = Vec::new();
        for &v in vals {
            varint(&mut sub, v as u64);
        }
        bytes(out, field, &sub);
    }
    fn occ(range: &[i32], sym: &str, roles: i32, enc: &[i32]) -> Vec<u8> {
        let mut b = Vec::new();
        packed(&mut b, 1, range);
        bytes(&mut b, 2, sym.as_bytes());
        if roles != 0 {
            tag(&mut b, 3, 0);
            varint(&mut b, roles as u64);
        }
        if !enc.is_empty() {
            packed(&mut b, 7, enc);
        }
        b
    }
    fn sym_info(sym: &str, kind: i32, display: &str) -> Vec<u8> {
        let mut b = Vec::new();
        bytes(&mut b, 1, sym.as_bytes());
        tag(&mut b, 5, 0);
        varint(&mut b, kind as u64);
        bytes(&mut b, 6, display.as_bytes());
        b
    }
    fn doc(path: &str, occs: &[Vec<u8>], syms: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        bytes(&mut b, 1, path.as_bytes());
        for o in occs {
            bytes(&mut b, 2, o);
        }
        for s in syms {
            bytes(&mut b, 3, s);
        }
        b
    }

    let make_doc = |path: &str, m1: &str, m2: &str| {
        let prefix = format!("scip-typescript npm app 1.0 `{path}`/");
        let a_s = format!("{prefix}{m1}#sample().");
        let a_r = format!("{prefix}{m1}#run().");
        let a_x = format!("{prefix}{m1}#reset().");
        let b_s = format!("{prefix}{m2}#sample().");
        let b_r = format!("{prefix}{m2}#run().");
        let b_x = format!("{prefix}{m2}#reset().");
        let want_target = if m1 == "Alpha" || m1 == "Gamma" {
            &a_s
        } else {
            &a_x
        };
        let _ = want_target;
        doc(
            path,
            &[
                occ(&[0, 0, 6], &a_s, 1, &[0, 0, 1, 1]),
                occ(&[2, 0, 3], &a_r, 1, &[2, 0, 4, 1]),
                occ(&[3, 2, 8], &a_s, 0, &[]),
                occ(&[5, 0, 5], &a_x, 1, &[5, 0, 6, 1]),
                occ(&[10, 0, 6], &b_s, 1, &[10, 0, 11, 1]),
                occ(&[12, 0, 3], &b_r, 1, &[12, 0, 14, 1]),
                occ(&[13, 2, 7], &b_x, 0, &[]),
                occ(&[15, 0, 5], &b_x, 1, &[15, 0, 16, 1]),
            ],
            &[
                sym_info(&a_s, 26, "sample"),
                sym_info(&a_r, 26, "run"),
                sym_info(&a_x, 26, "reset"),
                sym_info(&b_s, 26, "sample"),
                sym_info(&b_r, 26, "run"),
                sym_info(&b_x, 26, "reset"),
            ],
        )
    };
    let d1 = make_doc("mod_a/svc.ts", "Alpha", "Beta");
    let d2 = make_doc("mod_b/svc.ts", "Gamma", "Delta");
    let mut index = Vec::new();
    bytes(&mut index, 2, &d1);
    bytes(&mut index, 2, &d2);
    let g = ingest_scip_bytes(&index).unwrap();

    verify_matrix_graph(
        "scip",
        &g,
        ["sample", "run", "reset"],
        &[
            ("mod_a::svc::Alpha::run", "mod_a::svc::Alpha::sample"),
            ("mod_a::svc::Beta::run", "mod_a::svc::Beta::reset"),
            ("mod_b::svc::Gamma::run", "mod_b::svc::Gamma::sample"),
            ("mod_b::svc::Delta::run", "mod_b::svc::Delta::reset"),
        ],
        &[],
    );
}

#[test]
fn issue314_delta_same_file_methods_sccs_and_self_loops_have_canonical_symbols() {
    let base_g = ingest_rust_files(&[(
        "crates/alpha/src/svc.rs".into(),
        "pub struct A;\n\
         impl A {\n\
             pub fn sample(&self) {}\n\
         }\n\
         pub struct B;\n\
         impl B {\n\
             pub fn sample(&self) {}\n\
         }\n"
        .into(),
    )]);
    let head_g = ingest_rust_files(&[(
        "crates/alpha/src/svc.rs".into(),
        "pub struct A;\n\
         impl A {\n\
             pub fn sample(&self) { self.sample(); }\n\
             pub fn ping(&self) { self.pong(); }\n\
             pub fn pong(&self) { self.ping(); }\n\
         }\n\
         pub struct B;\n\
         impl B {\n\
             pub fn sample(&self) { if true { self.reset(); } }\n\
             pub fn reset(&self) {}\n\
         }\n"
        .into(),
    )]);
    let base_r = build_report(&base_g);
    let head_r = build_report(&head_g);

    // Check report JSON emits module+fqn on non-empty sccs[].members and self_loop_symbols.
    let head_json = parse_json(&head_r.to_json());
    let sccs = head_json.get("sccs").unwrap().as_arr();
    assert_eq!(sccs.len(), 1);
    let members = sccs[0].get("members").unwrap().as_arr();
    assert_eq!(members.len(), 2);
    for mem in members {
        assert_has_module_fqn(mem, "head.sccs[0].members");
    }
    let sls = head_json.get("self_loop_symbols").unwrap().as_arr();
    assert_eq!(sls.len(), 1);
    assert_eq!(sls[0].get("fqn").unwrap().as_str(), "alpha::svc::A::sample");
    assert_has_module_fqn(&sls[0], "head.self_loop_symbols[0]");

    // Check delta distinguishes A::sample vs B::sample with zero collisions.
    let delta = parse_json(&delta_json(&base_r, &head_r));
    let added_syms = delta
        .get("nodes")
        .unwrap()
        .get("added_symbols")
        .unwrap()
        .as_arr();
    let added_fqns: BTreeSet<&str> = added_syms
        .iter()
        .map(|s| {
            assert_has_module_fqn(s, "delta.nodes.added_symbols");
            s.get("fqn").unwrap().as_str()
        })
        .collect();
    assert!(added_fqns.contains("alpha::svc::A::ping"));
    assert!(added_fqns.contains("alpha::svc::A::pong"));
    assert!(added_fqns.contains("alpha::svc::B::reset"));
    assert!(!added_fqns.contains("alpha::svc::A::sample"));
    assert!(!added_fqns.contains("alpha::svc::B::sample"));

    let fan_movers = delta.get("fan_movers").unwrap().as_arr();
    let mover_fqns: BTreeSet<&str> = fan_movers
        .iter()
        .map(|m| {
            assert_has_module_fqn(m, "delta.fan_movers");
            m.get("fqn").unwrap().as_str()
        })
        .collect();
    assert!(mover_fqns.contains("alpha::svc::A::sample"));
    assert!(mover_fqns.contains("alpha::svc::B::sample"));

    let scc_added_syms = delta
        .get("sccs")
        .unwrap()
        .get("added_symbols")
        .unwrap()
        .as_arr();
    assert_eq!(scc_added_syms.len(), 1);
    let scc_fqns: BTreeSet<&str> = scc_added_syms[0]
        .as_arr()
        .iter()
        .map(|s| {
            assert_has_module_fqn(s, "delta.sccs.added_symbols[0]");
            s.get("fqn").unwrap().as_str()
        })
        .collect();
    assert_eq!(
        scc_fqns,
        BTreeSet::from(["alpha::svc::A::ping", "alpha::svc::A::pong"])
    );

    let sl_added = delta
        .get("self_loops")
        .unwrap()
        .get("added_symbols")
        .unwrap()
        .as_arr();
    assert_eq!(sl_added.len(), 1);
    assert_eq!(
        sl_added[0].get("fqn").unwrap().as_str(),
        "alpha::svc::A::sample"
    );
    assert_has_module_fqn(&sl_added[0], "delta.self_loops.added_symbols[0]");

    let comp_movers = delta.get("complexity_movers").unwrap().as_arr();
    assert!(
        comp_movers
            .iter()
            .any(|m| m.get("fqn").unwrap().as_str() == "alpha::svc::B::sample"),
        "expected B::sample complexity mover, got {comp_movers:?}"
    );
    for m in comp_movers {
        assert_has_module_fqn(m, "delta.complexity_movers");
    }
}
