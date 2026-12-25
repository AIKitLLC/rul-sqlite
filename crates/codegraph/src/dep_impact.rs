//! Dependency impact: "if I bump / remove / replace package `X`, what is
//! touched?" — direct reference lines plus the upstream dependents that
//! reach those files through the graph.
//!
//! Why: dogfooding on this repo (bumping `rusqlite`) showed that
//! `graph_blast_radius` cannot answer it: external packages are not
//! nodes (frontends drop them on purpose so they never bind to local
//! symbols), and the lexical embedding seeds landed on unrelated nodes
//! (1 of 9 real files). `rg` finds the direct lines but not who depends
//! on those files. This module does both in one call.
//!
//! Design: no schema change. External packages stay out of the
//! node/edge tables, so ARCADE metrics are unchanged. References are
//! found by one exact lexical rule per language (below), read from the
//! files of the ingested graph at query time; dependents come from a
//! reverse (incoming-only) BFS over the existing edges.
//!
//! Rules (a line counts once; `//` / `#` comment-only lines are skipped;
//! Rust matches on the sanitized source, so string literals never count):
//! - Rust `.rs`: path root `X::` not preceded by an identifier char or
//!   `:` (so `a::X::b` does not count), or `extern crate X`.
//! - TS/JS: module specifier `'X'` / `"X"` or `'X/...'` after `from`,
//!   `import`, `require(` or `import(`.
//! - Python `.py`: `import X[.…]` / `from X[.…] import`.
//! - Go `.go`: an import path string equal to `X`, starting `X/`, or
//!   ending `/X`, on an `import` line or inside an `import ( … )` block.
//! - Java/Kotlin: `import X.` / `import static X.`.
//! - C/C++: `#include <X…>` / `#include "X…"`.
//! - PHP: `use X\`.
//! - Alien `.aln`: unquoted `(import X[.…])` forms (including multiline,
//!   inline comments, and nested `(module … (import X))`), skipping comments,
//!   strings, vectors `#(…)`, and quoted forms.
//!
//! Complexity: O(total bytes of graph files) for the scan, plus
//! O(V + E) for the reverse BFS.

use crate::{module_of_path, CodeGraph, NodeKind};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

/// One direct reference line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepRef {
    pub path: String,
    pub line: u32,
    pub text: String,
}

/// A file that depends (transitively, through incoming edges) on a file
/// with a direct reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepDependent {
    pub path: String,
    pub module: String,
    /// Fewest edge hops from any direct-reference file.
    pub hops: u32,
}

/// Per-module rollup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepModule {
    pub module: String,
    pub direct_files: usize,
    pub dependent_files: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepImpact {
    pub name: String,
    pub files_scanned: usize,
    pub files_unreadable: usize,
    pub direct: Vec<DepRef>,
    pub direct_files: Vec<String>,
    pub dependents: Vec<DepDependent>,
    pub modules: Vec<DepModule>,
}

/// Validate a package name: non-empty, no whitespace or quotes.
pub fn valid_dep_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c == '\'' || c == '"')
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn ext_of(path: &str) -> &str {
    path.rsplit_once('.').map(|(_, e)| e).unwrap_or("")
}

fn rust_hit(line: &str, name: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with("//") {
        return false;
    }
    if let Some(rest) = t.strip_prefix("extern crate ") {
        let id: String = rest.chars().take_while(|c| is_ident(*c)).collect();
        if id == name {
            return true;
        }
    }
    let pat = format!("{name}::");
    let mut from = 0;
    while let Some(off) = line[from..].find(&pat) {
        let at = from + off;
        let prev = line[..at].chars().next_back();
        if !matches!(prev, Some(c) if is_ident(c) || c == ':') {
            return true;
        }
        from = at + pat.len();
    }
    false
}

/// Quoted string literals on a line (single or double quotes).
fn quoted(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let q = b[i];
        if q == b'\'' || q == b'"' || q == b'`' {
            if let Some(end) = line[i + 1..].find(q as char) {
                out.push(&line[i + 1..i + 1 + end]);
                i += end + 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn spec_matches(spec: &str, name: &str) -> bool {
    spec == name || spec.starts_with(&format!("{name}/"))
}

fn ts_hit(line: &str, name: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with("//") || t.starts_with('*') || t.starts_with("/*") {
        return false;
    }
    let has_kw = t.starts_with("import")
        || t.starts_with("export")
        || line.contains(" from ")
        || line.contains("require(")
        || line.contains("import(");
    has_kw && quoted(line).iter().any(|s| spec_matches(s, name))
}

fn py_hit(line: &str, name: &str) -> bool {
    let t = line.trim_start();
    let root = |s: &str| -> bool {
        let id: String = s.chars().take_while(|c| is_ident(*c)).collect();
        id == name
    };
    if let Some(rest) = t.strip_prefix("from ") {
        return root(rest.trim_start()) && rest.contains(" import");
    }
    if let Some(rest) = t.strip_prefix("import ") {
        return rest.split(',').any(|part| root(part.trim()));
    }
    false
}

fn go_hit(line: &str, name: &str, in_block: bool) -> bool {
    let t = line.trim_start();
    if t.starts_with("//") {
        return false;
    }
    if !(in_block || t.starts_with("import ")) {
        return false;
    }
    quoted(line).iter().any(|s| {
        *s == name || s.starts_with(&format!("{name}/")) || s.ends_with(&format!("/{name}"))
    })
}

fn jvm_hit(line: &str, name: &str) -> bool {
    let t = line.trim_start();
    let rest = t
        .strip_prefix("import static ")
        .or_else(|| t.strip_prefix("import "));
    matches!(rest, Some(r) if r.trim_start().starts_with(&format!("{name}.")))
}

fn c_hit(line: &str, name: &str) -> bool {
    let t = line.trim_start();
    let Some(rest) = t.strip_prefix('#') else {
        return false;
    };
    let Some(rest) = rest.trim_start().strip_prefix("include") else {
        return false;
    };
    let r = rest.trim_start();
    let inner = r.strip_prefix('<').or_else(|| r.strip_prefix('"'));
    matches!(inner, Some(s) if s.starts_with(name))
}

fn php_hit(line: &str, name: &str) -> bool {
    let t = line.trim_start();
    matches!(t.strip_prefix("use "), Some(r) if r.trim_start().trim_start_matches('\\').starts_with(&format!("{name}\\")))
}

fn utf8_char_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else {
        4
    }
}

fn line_slice_trimmed(src: &str, line_start: usize) -> String {
    let bytes = src.as_bytes();
    let mut end = line_start;
    while end < bytes.len() && bytes[end] != b'\n' {
        end += 1;
    }
    src[line_start..end]
        .trim_end_matches('\r')
        .trim()
        .to_string()
}

/// Iterative, UTF-8-safe Alien `.aln` `(import <mod> ...)` scanner handling
/// multiline forms, inline `;` comments, and nested `(module ... (import ...))`
/// while ignoring comments, string literals, `#(...)` vectors, and quoted forms.
fn alien_import_hits(text: &str, name: &str) -> Vec<(u32, String)> {
    let bytes = text.as_bytes();
    let name_lower = name.to_ascii_lowercase();
    let name_prefix = format!("{name_lower}.");

    let mut out = Vec::new();
    let mut last_hit_line: Option<u32> = None;
    let mut pos: usize = 0;
    let mut line: u32 = 1;
    let mut line_start: usize = 0;
    let mut depth: usize = 0;
    let mut skip_depth: Option<usize> = None;
    let mut quote_pending = false;
    let mut expect_head = false;
    let mut expect_import_mod = false;
    let mut import_depth: usize = 0;

    while pos < bytes.len() {
        let ch = bytes[pos];
        match ch {
            b' ' | b'\t' | b'\r' | 0x0c => {
                pos += 1;
            }
            b'\n' => {
                pos += 1;
                line = line.saturating_add(1);
                line_start = pos;
            }
            b';' => {
                while pos < bytes.len() && bytes[pos] != b'\n' {
                    pos += 1;
                }
            }
            b'"' => {
                quote_pending = false;
                expect_head = false;
                expect_import_mod = false;
                pos += 1;
                while pos < bytes.len() {
                    let sc = bytes[pos];
                    pos += 1;
                    match sc {
                        b'"' => break,
                        b'\\' => {
                            if pos < bytes.len() {
                                let esc = bytes[pos];
                                if esc == b'\n' {
                                    pos += 1;
                                    line = line.saturating_add(1);
                                    line_start = pos;
                                } else if esc < 0x80 {
                                    pos += 1;
                                } else {
                                    pos = (pos + utf8_char_len(esc)).min(bytes.len());
                                }
                            }
                        }
                        b'\n' => {
                            line = line.saturating_add(1);
                            line_start = pos;
                        }
                        _ => {}
                    }
                }
            }
            b'|' => {
                quote_pending = false;
                expect_head = false;
                expect_import_mod = false;
                pos += 1;
                while pos < bytes.len() {
                    let sc = bytes[pos];
                    match sc {
                        b'|' => {
                            pos += 1;
                            break;
                        }
                        b'\\' => {
                            pos += 1;
                            if pos < bytes.len() {
                                let esc = bytes[pos];
                                if esc == b'\n' {
                                    pos += 1;
                                    line = line.saturating_add(1);
                                    line_start = pos;
                                } else if esc < 0x80 {
                                    pos += 1;
                                } else {
                                    pos = (pos + utf8_char_len(esc)).min(bytes.len());
                                }
                            }
                        }
                        b'\n' => {
                            pos += 1;
                            line = line.saturating_add(1);
                            line_start = pos;
                        }
                        _ => {
                            pos = (pos + utf8_char_len(sc)).min(bytes.len());
                        }
                    }
                }
            }
            b'#' if pos + 1 < bytes.len() && bytes[pos + 1] == b'(' => {
                quote_pending = false;
                expect_head = false;
                expect_import_mod = false;
                if skip_depth.is_none() {
                    skip_depth = Some(depth);
                }
                depth = depth.saturating_add(1);
                pos += 2;
            }
            b'\'' | b'`' => {
                quote_pending = true;
                expect_head = false;
                expect_import_mod = false;
                pos += 1;
            }
            b',' => {
                quote_pending = false;
                expect_head = false;
                expect_import_mod = false;
                pos += 1;
                if pos < bytes.len() && bytes[pos] == b'@' {
                    pos += 1;
                }
            }
            b'(' => {
                let was_quoted = quote_pending;
                quote_pending = false;
                expect_import_mod = false;
                if skip_depth.is_none() && was_quoted {
                    skip_depth = Some(depth);
                }
                expect_head = skip_depth.is_none();
                depth = depth.saturating_add(1);
                pos += 1;
            }
            b')' => {
                quote_pending = false;
                expect_head = false;
                depth = depth.saturating_sub(1);
                if expect_import_mod && depth < import_depth {
                    expect_import_mod = false;
                }
                if skip_depth == Some(depth) {
                    skip_depth = None;
                }
                pos += 1;
            }
            _ => {
                let start = pos;
                let tok_line = line;
                let tok_line_start = line_start;
                while pos < bytes.len()
                    && !matches!(
                        bytes[pos],
                        b' ' | b'\t'
                            | b'\n'
                            | b'\r'
                            | 0x0c
                            | b'('
                            | b')'
                            | b';'
                            | b'"'
                            | b'\''
                            | b'`'
                            | b','
                            | b'|'
                    )
                {
                    pos += 1;
                }
                let tok = &text[start..pos];
                let was_quoted = quote_pending;
                quote_pending = false;
                if skip_depth.is_none() && !was_quoted {
                    if expect_head {
                        expect_head = false;
                        if tok.eq_ignore_ascii_case("import") {
                            expect_import_mod = true;
                            import_depth = depth;
                        }
                    } else if expect_import_mod && depth == import_depth {
                        expect_import_mod = false;
                        if !tok.starts_with(':') {
                            let mod_lower = tok.to_ascii_lowercase();
                            if (mod_lower == name_lower || mod_lower.starts_with(&name_prefix))
                                && last_hit_line != Some(tok_line)
                            {
                                last_hit_line = Some(tok_line);
                                out.push((tok_line, line_slice_trimmed(text, tok_line_start)));
                            }
                        }
                    }
                } else {
                    expect_head = false;
                    expect_import_mod = false;
                }
            }
        }
    }
    out
}

/// Direct reference lines of package `name` in one file (1-based lines).
/// Pure: no IO, so every language rule is unit-testable.
pub fn find_refs(path: &str, text: &str, name: &str) -> Vec<(u32, String)> {
    let ext = ext_of(path);
    if ext.eq_ignore_ascii_case("aln") {
        return alien_import_hits(text, name);
    }
    let mut out = Vec::new();
    let mut go_block = false;
    // Rust: match on the frontend's sanitized source (comments, string and
    // char literals blanked, line count preserved 1:1) so text inside
    // literals or comments never counts as a use.
    let rust_code = (ext == "rs").then(|| crate::ingest_rust::sanitize_rust_source(text).code);
    let mut rust_lines = rust_code.as_deref().map(str::lines);
    for (i, line) in text.lines().enumerate() {
        let rust_line = rust_lines.as_mut().and_then(Iterator::next);
        let hit = match ext {
            "rs" => rust_hit(rust_line.unwrap_or(""), name),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => ts_hit(line, name),
            "py" => py_hit(line, name),
            "go" => {
                let t = line.trim();
                let hit = go_hit(line, name, go_block);
                if t.starts_with("import (") {
                    go_block = true;
                } else if go_block && t.starts_with(')') {
                    go_block = false;
                }
                hit
            }
            "java" | "kt" | "kts" | "scala" => jvm_hit(line, name),
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => c_hit(line, name),
            "php" => php_hit(line, name),
            _ => false,
        };
        if hit {
            out.push(((i + 1) as u32, line.trim().to_string()));
        }
    }
    out
}

/// Direct references to `name` in the graph's files under `root`, plus
/// every file that reaches them through incoming edges within `hops`.
pub fn dep_impact(graph: &CodeGraph, root: &Path, name: &str, hops: u32) -> DepImpact {
    // Distinct file paths of the graph, sorted (deterministic order).
    let files: BTreeSet<&str> = (0..graph.node_count() as u32)
        .filter(|&n| graph.kind_of(n) == NodeKind::File)
        .map(|n| graph.path_of(n))
        .collect();
    let mut direct = Vec::new();
    let mut direct_files = BTreeSet::new();
    let mut unreadable = 0usize;
    for &rel in &files {
        match std::fs::read_to_string(root.join(rel)) {
            Ok(text) => {
                for (line, t) in find_refs(rel, &text, name) {
                    direct_files.insert(rel.to_string());
                    direct.push(DepRef {
                        path: rel.to_string(),
                        line,
                        text: t,
                    });
                }
            }
            Err(_) => unreadable += 1,
        }
    }

    // Reverse BFS: seeds = every node located in a direct file.
    let n_nodes = graph.node_count();
    let mut dist = vec![u32::MAX; n_nodes];
    let mut q = VecDeque::new();
    for n in 0..n_nodes as u32 {
        if direct_files.contains(graph.path_of(n)) {
            dist[n as usize] = 0;
            q.push_back(n);
        }
    }
    while let Some(n) = q.pop_front() {
        let d = dist[n as usize];
        if d >= hops {
            continue;
        }
        for &(_, src) in &graph.in_adj[n as usize] {
            if dist[src as usize] == u32::MAX {
                dist[src as usize] = d + 1;
                q.push_back(src);
            }
        }
    }
    let mut dep_hops: BTreeMap<String, u32> = BTreeMap::new();
    for n in 0..n_nodes as u32 {
        let d = dist[n as usize];
        if d == u32::MAX || d == 0 {
            continue;
        }
        let p = graph.path_of(n);
        if direct_files.contains(p) {
            continue;
        }
        let e = dep_hops.entry(p.to_string()).or_insert(d);
        *e = (*e).min(d);
    }
    let dependents: Vec<DepDependent> = dep_hops
        .into_iter()
        .map(|(path, hops)| DepDependent {
            module: module_of_path(&path),
            path,
            hops,
        })
        .collect();

    let mut mods: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for f in &direct_files {
        mods.entry(module_of_path(f)).or_default().0 += 1;
    }
    for d in &dependents {
        mods.entry(d.module.clone()).or_default().1 += 1;
    }
    DepImpact {
        name: name.to_string(),
        files_scanned: files.len() - unreadable,
        files_unreadable: unreadable,
        direct,
        direct_files: direct_files.into_iter().collect(),
        dependents,
        modules: mods
            .into_iter()
            .map(|(module, (direct_files, dependent_files))| DepModule {
                module,
                direct_files,
                dependent_files,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_rules() {
        let src = "use rusqlite::Connection;\n// rusqlite::x\nlet c = rusqlite::Connection::open(p);\nfoo::rusqlite::bar();\nextern crate rusqlite;\nlet s = \"rusqlitex::y\";\nlet t = \"use rusqlite::Connection;\";\n/* rusqlite::a */\n";
        let hits: Vec<u32> = find_refs("a.rs", src, "rusqlite")
            .into_iter()
            .map(|h| h.0)
            .collect();
        assert_eq!(hits, vec![1, 3, 5]);
    }

    #[test]
    fn ts_rules() {
        let src = "import { z } from 'zod';\nimport x from \"zod/v4\";\nconst a = require('zod');\nconst b = await import(`zod`);\nimport y from 'zodiac';\n// import q from 'zod'\nconst s = 'zod';\n";
        let hits: Vec<u32> = find_refs("a.ts", src, "zod")
            .into_iter()
            .map(|h| h.0)
            .collect();
        assert_eq!(hits, vec![1, 2, 3, 4]);
    }

    #[test]
    fn py_go_jvm_c_php_rules() {
        let py = "import numpy as np\nfrom numpy.linalg import norm\nimport os, numpy\nimport numpyx\nfrom numpyx import a\n";
        assert_eq!(
            find_refs("a.py", py, "numpy")
                .iter()
                .map(|h| h.0)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let go = "import \"github.com/x/zap\"\nimport (\n  \"fmt\"\n  \"go.uber.org/zap/zapcore\"\n)\nvar s = \"zap\"\n";
        assert_eq!(
            find_refs("a.go", go, "zap")
                .iter()
                .map(|h| h.0)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            find_refs("a.go", go, "go.uber.org/zap")
                .iter()
                .map(|h| h.0)
                .collect::<Vec<_>>(),
            vec![4]
        );
        let java =
            "import com.google.common.base.X;\nimport static com.google.Y.z;\nimport comx.A;\n";
        assert_eq!(
            find_refs("A.java", java, "com")
                .iter()
                .map(|h| h.0)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        let c = "#include <sqlite3.h>\n# include \"sqlite3ext.h\"\n#include <stdio.h>\n";
        assert_eq!(
            find_refs("a.c", c, "sqlite3")
                .iter()
                .map(|h| h.0)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        let php = "use Monolog\\Logger;\nuse \\Monolog\\Handler;\nuse MonologX\\A;\n";
        assert_eq!(
            find_refs("a.php", php, "Monolog")
                .iter()
                .map(|h| h.0)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn names_validated() {
        assert!(valid_dep_name("rusqlite"));
        assert!(valid_dep_name("@scope/pkg"));
        assert!(!valid_dep_name(""));
        assert!(!valid_dep_name("a b"));
        assert!(!valid_dep_name("a'b"));
    }

    #[test]
    fn alien_rules_multiline_comments_nested_quotes_and_strings() {
        let src = concat!(
            ";; (import core)\n",
            "(module app\n",
            "  (import core :as c)\n",
            "  (import\n",
            "    ; (import core)\n",
            "    core.sub\n",
            "    :as cs)\n",
            "  (import corex)\n",
            "  (import core-util)\n",
            "  (import core) (import core.extra)\n",
            "  (def s () \"(import core)\")\n",
            "  (def esc () \"a\\\" (import core)\")\n",
            "  (def after-esc () \"a\\\\\" (IMPORT Core :as C2))\n",
            "  (def quoted () '(import core))\n",
            "  (def qquoted () `(import core))\n",
            "  (def vec () #(import core))\n",
            "  (def bar () |(import core)|)\n",
            "  (def nested () (let ((x 'a)) (import core)))\n",
            "  (def bad-eof () \"unclosed\\🚀\n",
            "  (import core)\n",
        );
        let hits: Vec<u32> = find_refs("app/main.ALN", src, "core")
            .into_iter()
            .map(|h| h.0)
            .collect();
        // Lines:
        //  3: (import core :as c)
        //  6: core.sub
        // 10: (import core) (import core.extra) -> counted once
        // 13: (def after-esc () "a\\" (IMPORT Core :as C2))
        // 18: (def nested () (let ((x 'a)) (import core)))
        // 20 is inside the unclosed string starting on line 19 -> ignored!
        assert_eq!(hits, vec![3, 6, 10, 13, 18]);

        // Inline comment right after `import` and nested same-line `(module ... (import ...))`.
        let inline = "(module m (import;cmt (import fake)\ncore :as c))\n";
        let hits2 = find_refs("m.aln", inline, "core");
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].0, 2);
        assert_eq!(hits2[0].1, "core :as c))");

        // Unclosed paren / trailing backslash / NUL / emoji must never panic.
        for edge in [
            "(import core\\",
            "(import\0core",
            "(import core",
            "' (import core)",
            "|import| core",
        ] {
            let _ = find_refs("e.aln", edge, "core");
        }
        assert!(find_refs("e.aln", "' (import core)", "core").is_empty());
        assert!(find_refs("e.aln", "|import| core", "core").is_empty());
    }
}
