//! PHP ingest frontend for `rulite-codegraph`.
//!
//! Pure-Rust, zero-dependency, WASM-safe single-pass extractor over `.php`
//! sources (Laravel, Symfony, Composer, WordPress, vanilla PHP 8+):
//!
//! - per file, a `NodeKind::File` node (`line = 0`);
//! - `namespace App\Http\Controllers;` -> `NodeKind::Module` (1-based line);
//! - `class` / `abstract class` / `final class` / `readonly class` / `enum`
//!   -> `NodeKind::Type` (1-based line);
//! - `interface` / `trait` -> `NodeKind::Trait` (1-based line);
//! - `function foo(...)` and class/trait methods -> `NodeKind::Function` (1-based line);
//! - PSR-4 `use Foo\Bar\Baz;`, grouped `use Foo\Bar\{A, B};`, and
//!   `require`/`require_once`/`include`/`include_once` -> `EdgeKind::Imports`;
//! - `extends`, `implements`, and in-class trait `use TraitName;` -> `EdgeKind::Inherits`;
//! - `new ClassName(...)` -> `EdgeKind::Uses`;
//! - `foo(...)`, `$this->bar(...)`, `Foo::bar(...)` -> `EdgeKind::Calls`.
//!
//! Both in-memory (`ingest_php_files`, WASM-friendly) and directory
//! (`ingest_php_dir`) entry points are deterministic and feed
//! [`crate::assemble_graph`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::complexity::{CStyleFnTracker, LangFlavor};
use crate::{
    assemble_graph_with_resolution, tokenize, CallTarget, CodeGraph, EdgeKind, FnComplexity,
    NodeKey, NodeKind, RawNode, ResolvedCall,
};

const NOT_CALLS: &[&str] = &[
    "if",
    "elseif",
    "else",
    "for",
    "foreach",
    "while",
    "switch",
    "match",
    "catch",
    "return",
    "function",
    "fn",
    "class",
    "interface",
    "trait",
    "enum",
    "array",
    "list",
    "isset",
    "unset",
    "empty",
    "echo",
    "print",
    "die",
    "exit",
    "eval",
    "include",
    "include_once",
    "require",
    "require_once",
    "clone",
    "throw",
    "yield",
    "new",
    "count",
    "strlen",
    "sprintf",
    "implode",
    "explode",
    "in_array",
    "is_array",
    "is_string",
    "is_null",
    "array_map",
    "array_filter",
    "array_merge",
];

const SKIP_DIRS: &[&str] = &[
    "vendor",
    "node_modules",
    "storage",
    "bootstrap",
    "cache",
    "build",
    "dist",
    "target",
];

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_valid_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty() && is_ident_start(bytes[0]) && bytes.iter().all(|&b| is_ident_char(b))
}

fn collect_php_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    crate::walk_files(
        root,
        |d| SKIP_DIRS.contains(&d),
        |p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("php")),
    )
}

fn normalize_rel_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Strip PHP comments (`/* */`, `//`, `#` excluding PHP 8 `#[Attribute]`) and
/// string literals while keeping `require`/`include` lines readable.
fn strip_php_line(
    line: &str,
    in_block_comment: &mut bool,
) -> (String, Vec<String>, Option<String>) {
    let mut req_path = None;
    if !*in_block_comment {
        req_path = extract_require_path(line);
    }

    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut doc = Vec::new();
    let mut i = 0usize;
    let mut in_str: Option<u8> = None;

    while i < bytes.len() {
        if *in_block_comment {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                out.push(' ');
                i += 2;
            } else {
                let start = i;
                while i < bytes.len()
                    && !(i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/')
                {
                    i += 1;
                }
                if let Ok(s) = std::str::from_utf8(&bytes[start..i]) {
                    doc.extend(tokenize(s));
                }
            }
            continue;
        }
        if let Some(q) = in_str {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            if let Ok(s) = std::str::from_utf8(&bytes[i + 2..]) {
                doc.extend(tokenize(s));
            }
            break;
        }
        if bytes[i] == b'#' && !(i + 1 < bytes.len() && bytes[i + 1] == b'[') {
            if let Ok(s) = std::str::from_utf8(&bytes[i + 1..]) {
                doc.extend(tokenize(s));
            }
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block_comment = true;
            out.push(' ');
            i += 2;
            continue;
        }
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            in_str = Some(bytes[i]);
            out.push(' ');
            i += 1;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, doc, req_path)
}

fn extract_require_path(line: &str) -> Option<String> {
    let trimmed = line.trim();
    for kw in ["require_once", "require", "include_once", "include"] {
        if let Some(rest) = trimmed.strip_prefix(kw) {
            let next = rest.as_bytes().first().copied()?;
            if !next.is_ascii_whitespace() && next != b'(' {
                continue;
            }
            let q = if let Some(s) = rest.find('\'') {
                ('\'', s)
            } else {
                ('"', rest.find('"')?)
            };
            let tail = &rest[q.1 + 1..];
            let end = tail.find(q.0)?;
            let p = tail[..end].trim();
            if !p.is_empty() && p.ends_with(".php") {
                return Some(p.trim_start_matches('/').replace('\\', "/"));
            }
        }
    }
    None
}

/// Extract imported symbol names from top-level PHP `use Foo\Bar\Baz [as Alias];`
/// or grouped `use Foo\Bar\{A, B as C};`.
fn parse_php_use(trimmed: &str) -> Vec<String> {
    let Some(rest) = trimmed.strip_prefix("use ") else {
        return Vec::new();
    };
    let rest = rest.trim().trim_end_matches(';').trim();
    let rest = rest
        .strip_prefix("function ")
        .or_else(|| rest.strip_prefix("const "))
        .unwrap_or(rest)
        .trim();
    if let (Some(open), Some(close)) = (rest.find('{'), rest.find('}')) {
        let mut out = Vec::new();
        for item in rest[open + 1..close].split(',') {
            let base = item.split(" as ").next().unwrap_or(item).trim();
            let sym = base.rsplit('\\').next().unwrap_or(base).trim();
            if is_valid_ident(sym) {
                out.push(sym.to_string());
            }
        }
        return out;
    }
    let mut out = Vec::new();
    for item in rest.split(',') {
        let base = item.split(" as ").next().unwrap_or(item).trim();
        let sym = base.rsplit('\\').next().unwrap_or(base).trim();
        if is_valid_ident(sym) {
            out.push(sym.to_string());
        }
    }
    out
}

fn ident_after_kw(trimmed: &str, kw: &str) -> Option<String> {
    let words: Vec<&str> = trimmed
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, &w) in words.iter().enumerate() {
        if w == kw {
            return words
                .get(i + 1)
                .map(|s| (*s).to_string())
                .filter(|s| is_valid_ident(s));
        }
    }
    None
}

fn extract_php_supers(trimmed: &str) -> Vec<String> {
    let head = trimmed.split('{').next().unwrap_or(trimmed);
    let mut out = Vec::new();
    for kw in [" extends ", " implements "] {
        if let Some(pos) = head.find(kw) {
            let after = &head[pos + kw.len()..];
            let segment = after.split(" implements ").next().unwrap_or(after);
            for item in segment.split(',') {
                let raw = item.trim();
                let sym = raw.rsplit('\\').next().unwrap_or(raw).trim();
                let sym = sym
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()
                    .unwrap_or("");
                if is_valid_ident(sym) {
                    out.push(sym.to_string());
                }
            }
        }
    }
    out
}

fn detect_php_heredoc_start(trimmed: &str) -> Option<String> {
    let pos = trimmed.find("<<<")?;
    let rest = trimmed[pos + 3..].trim_start();
    if let Some(q) = rest.strip_prefix('\'').or_else(|| rest.strip_prefix('"')) {
        let end = q.find(['\'', '"'])?;
        let label = &q[..end];
        if is_valid_ident(label) {
            return Some(label.to_string());
        }
        return None;
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let label = &rest[..end];
    if is_valid_ident(label) {
        Some(label.to_string())
    } else {
        None
    }
}

fn extract_php_function(trimmed: &str) -> Option<String> {
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 8 <= bytes.len() {
        if &bytes[i..i + 8] == b"function" {
            let left_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let right_ok =
                i + 8 < bytes.len() && (bytes[i + 8].is_ascii_whitespace() || bytes[i + 8] == b'&');
            if left_ok && right_ok {
                let rest = trimmed[i + 8..]
                    .trim_start()
                    .trim_start_matches('&')
                    .trim_start();
                let open = rest.find('(')?;
                let name = rest[..open].trim();
                if is_valid_ident(name) {
                    return Some(name.to_string());
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

fn extract_php_calls_and_news(line: &str) -> (Vec<ResolvedCall>, Vec<String>) {
    let mut calls = Vec::new();
    let mut uses = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let ident = &line[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if ident == "new" && j < bytes.len() {
                // `new Foo\Bar(` -> `Bar`
                let mut k = j;
                while k < bytes.len() && (is_ident_char(bytes[k]) || bytes[k] == b'\\') {
                    k += 1;
                }
                let raw = &line[j..k];
                let sym = raw.rsplit('\\').next().unwrap_or(raw);
                if is_valid_ident(sym) && !matches!(sym, "self" | "static" | "parent" | "class") {
                    uses.push(sym.to_string());
                }
                continue;
            }
            // `$f()` calls whatever the variable holds, not a function named `f`.
            let is_variable = start > 0 && bytes[start - 1] == b'$';
            if j < bytes.len() && bytes[j] == b'(' && !is_variable && !NOT_CALLS.contains(&ident) {
                let mut p = start;
                while p > 0 && bytes[p - 1].is_ascii_whitespace() {
                    p -= 1;
                }
                let call = if p >= 2 && bytes[p - 1] == b'>' && bytes[p - 2] == b'-' {
                    let mut r = p - 2;
                    if r > 0 && bytes[r - 1] == b'?' {
                        r -= 1;
                    }
                    while r > 0 && bytes[r - 1].is_ascii_whitespace() {
                        r -= 1;
                    }
                    let r_end = r;
                    while r > 0 && is_ident_char(bytes[r - 1]) {
                        r -= 1;
                    }
                    let has_dollar = r > 0 && bytes[r - 1] == b'$';
                    let r_tok = if has_dollar { r - 1 } else { r };
                    let recv = &line[r_tok..r_end];
                    let mut before_recv = r_tok;
                    while before_recv > 0 && bytes[before_recv - 1].is_ascii_whitespace() {
                        before_recv -= 1;
                    }
                    let chained = before_recv >= 2
                        && bytes[before_recv - 1] == b'>'
                        && bytes[before_recv - 2] == b'-';
                    if !chained && recv == "$this" {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: true,
                            is_other_receiver: false,
                            target: CallTarget::Any,
                        }
                    } else {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: true,
                            target: CallTarget::Any,
                        }
                    }
                } else if p >= 2 && bytes[p - 1] == b':' && bytes[p - 2] == b':' {
                    let mut r = p - 2;
                    while r > 0 && bytes[r - 1].is_ascii_whitespace() {
                        r -= 1;
                    }
                    let r_end = r;
                    while r > 0 && is_ident_char(bytes[r - 1]) {
                        r -= 1;
                    }
                    let qual = &line[r..r_end];
                    if matches!(qual, "self" | "static" | "parent") {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: true,
                            is_other_receiver: false,
                            target: if qual == "parent" {
                                CallTarget::Ancestor
                            } else {
                                CallTarget::Any
                            },
                        }
                    } else if is_valid_ident(qual) {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: Some(qual.to_string()),
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: true,
                            target: CallTarget::Any,
                        }
                    } else {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: false,
                            target: CallTarget::Any,
                        }
                    }
                } else {
                    ResolvedCall {
                        name: ident.to_string(),
                        qualifier: None,
                        same_file_only: false,
                        same_scope_only: false,
                        is_other_receiver: false,
                        target: CallTarget::FreeFunction,
                    }
                };
                calls.push(call);
            }
        } else {
            i += 1;
        }
    }
    (calls, uses)
}

/// Ingest in-memory `(relative_path, source_text)` PHP files into a [`CodeGraph`].
/// 100% pure Rust with zero filesystem access — directly usable inside WASM.
pub fn ingest_php_files(files: &[(String, String)]) -> CodeGraph {
    let mut sorted_files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    sorted_files.sort_by(|a, b| a.0.cmp(b.0));

    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut pending_calls: Vec<(NodeKey, ResolvedCall)> = Vec::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_requires: Vec<(NodeKey, String, String)> = Vec::new();
    let mut pending_inherits: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_uses: Vec<(NodeKey, String)> = Vec::new();
    // Functions declared in a method body: PHP makes them global once the method has run.
    let mut nested_fns: BTreeMap<String, BTreeSet<NodeKey>> = BTreeMap::new();
    let mut file_set: HashMap<String, NodeKey> = HashMap::new();
    let mut suffix_index: HashMap<String, Option<NodeKey>> = HashMap::new();

    let ensure = |raw: &mut BTreeMap<NodeKey, RawNode>, key: NodeKey| {
        raw.entry(key).or_insert_with(|| RawNode {
            tokens: Vec::new(),
            line: 0,
            complexity: FnComplexity::default(),
        });
    };

    for (rel, _) in &sorted_files {
        let norm = normalize_rel_path(&rel.replace('\\', "/"));
        let fk: NodeKey = (norm.clone(), NodeKind::File, norm.clone(), String::new());
        file_set.insert(norm.clone(), fk.clone());
        let parts: Vec<&str> = norm.split('/').collect();
        for start in 0..parts.len() {
            let suffix = parts[start..].join("/");
            suffix_index
                .entry(suffix)
                .and_modify(|slot| {
                    if slot.as_ref() != Some(&fk) {
                        *slot = None;
                    }
                })
                .or_insert_with(|| Some(fk.clone()));
        }
    }

    for (raw_rel, text) in &sorted_files {
        let rel = normalize_rel_path(&raw_rel.replace('\\', "/"));
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone(), String::new());
        ensure(&mut raw, file_key.clone());

        let mut depth: i64 = 0;
        let mut stack: Vec<(NodeKey, i64)> = Vec::new();
        let mut fn_trackers: Vec<(NodeKey, CStyleFnTracker)> = Vec::new();
        let mut pending_decl: Option<(NodeKey, u32)> = None;
        let mut heredoc_label: Option<String> = None;
        let mut pending_doc: Vec<String> = Vec::new();
        let mut in_block_comment = false;

        for (idx, line) in text.lines().enumerate() {
            let line_no = (idx + 1) as u32;
            if let Some(ref label) = heredoc_label {
                let t = line.trim();
                if t == label.as_str()
                    || t.strip_prefix(label.as_str()).is_some_and(|r| {
                        r.starts_with(';') || r.starts_with(',') || r.starts_with(')')
                    })
                {
                    heredoc_label = None;
                }
                continue;
            }
            let (clean, doc, req_path) = strip_php_line(line, &mut in_block_comment);
            if let Some(rp) = req_path {
                pending_requires.push((file_key.clone(), rel.clone(), rp));
            }
            let trimmed = clean.trim();
            if trimmed.is_empty() || trimmed == "<?php" || trimmed == "?>" {
                pending_doc.extend(doc);
                continue;
            }
            if let Some(label) = detect_php_heredoc_start(trimmed) {
                heredoc_label = Some(label);
                continue;
            }

            let opens = trimmed.matches('{').count() as i64;
            let closes = trimmed.matches('}').count() as i64;

            let in_type = stack
                .last()
                .is_some_and(|(k, _)| k.1 == NodeKind::Type || k.1 == NodeKind::Trait);

            if trimmed.starts_with("use ") {
                let syms = parse_php_use(trimmed);
                if in_type {
                    if let Some((owner, _)) = stack.last() {
                        for s in syms {
                            pending_inherits.push((owner.clone(), s));
                        }
                    }
                } else {
                    for s in syms {
                        pending_imports.push((file_key.clone(), s));
                    }
                }
                pending_doc.clear();
                depth += opens - closes;
                continue;
            }

            let mut declared: Option<NodeKey> = None;
            if let Some(rest) = trimmed.strip_prefix("namespace ") {
                let ns = rest.trim_end_matches(';').trim_end_matches('{').trim();
                let leaf = ns.rsplit('\\').next().unwrap_or(ns).trim();
                if is_valid_ident(leaf) {
                    declared = Some((rel.clone(), NodeKind::Module, ns.to_string(), String::new()));
                }
            } else if trimmed.starts_with("interface ") || trimmed.contains(" interface ") {
                if let Some(name) = ident_after_kw(trimmed, "interface") {
                    declared = Some((rel.clone(), NodeKind::Trait, name, String::new()));
                }
            } else if trimmed.starts_with("trait ") || trimmed.contains(" trait ") {
                if let Some(name) = ident_after_kw(trimmed, "trait") {
                    declared = Some((rel.clone(), NodeKind::Trait, name, String::new()));
                }
            } else if trimmed.starts_with("class ") || trimmed.contains(" class ") {
                if let Some(name) = ident_after_kw(trimmed, "class") {
                    declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                }
            } else if trimmed.starts_with("enum ") || trimmed.contains(" enum ") {
                if let Some(name) = ident_after_kw(trimmed, "enum") {
                    declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                }
            } else if let Some(name) = extract_php_function(trimmed) {
                let scope = stack
                    .iter()
                    .rev()
                    .find(|(k, _)| k.1 == NodeKind::Type || k.1 == NodeKind::Trait)
                    .map(|(k, _)| k.2.clone())
                    .unwrap_or_default();
                let key = (rel.clone(), NodeKind::Function, name, scope);
                if trimmed.starts_with("function ")
                    && stack.last().is_some_and(|(k, _)| k.1 == NodeKind::Function)
                {
                    nested_fns
                        .entry(key.2.clone())
                        .or_default()
                        .insert(key.clone());
                }
                declared = Some(key);
            }

            let mut tracker_pushed_this_line = false;
            if let Some(src) = declared.clone() {
                if src.1 == NodeKind::Type || src.1 == NodeKind::Trait {
                    for parent in extract_php_supers(trimmed) {
                        pending_inherits.push((src.clone(), parent));
                    }
                    // Inline method on the same line as a single-line trait/class/interface:
                    // e.g. `trait Auditable { public function audit() {} }`
                    if let Some(brace_off) = trimmed.find('{') {
                        let inner = trimmed[brace_off + 1..].trim();
                        if let Some(mname) = extract_php_function(inner) {
                            let mkey: NodeKey =
                                (rel.clone(), NodeKind::Function, mname, src.2.clone());
                            ensure(&mut raw, mkey.clone());
                            if let Some(mnode) = raw.get_mut(&mkey) {
                                if mnode.line == 0 {
                                    mnode.line = line_no;
                                }
                                mnode.tokens.extend(tokenize(&mkey.2));
                            }
                            if let Some(mb_off) = inner.find('{') {
                                let mbody = &inner[mb_off + 1..];
                                let (mcalls, muses) = extract_php_calls_and_news(mbody);
                                for c in mcalls {
                                    pending_calls.push((mkey.clone(), c));
                                }
                                for u in muses {
                                    pending_uses.push((mkey.clone(), u));
                                }
                                if let Some(mnode) = raw.get_mut(&mkey) {
                                    mnode.tokens.extend(tokenize(mbody));
                                }
                            }
                        }
                    }
                }
                ensure(&mut raw, src.clone());
                if let Some(node) = raw.get_mut(&src) {
                    if node.line == 0 {
                        node.line = line_no;
                    }
                    node.tokens.append(&mut pending_doc);
                    node.tokens.extend(tokenize(&src.2));
                }
                if opens > closes {
                    let close_depth = depth + opens - closes;
                    if src.1 == NodeKind::Function {
                        let mut tracker = CStyleFnTracker::new(line_no, depth);
                        tracker.scan_line(trimmed, line_no, LangFlavor::Php, true);
                        fn_trackers.push((src.clone(), tracker));
                        tracker_pushed_this_line = true;
                    }
                    stack.push((src, close_depth));
                    pending_decl = None;
                } else if src.1 == NodeKind::Function && opens > 0 && opens == closes {
                    let mut tracker = CStyleFnTracker::new(line_no, depth);
                    tracker.scan_line(trimmed, line_no, LangFlavor::Php, true);
                    if let Some(node) = raw.get_mut(&src) {
                        if node.complexity.loc == 0 {
                            node.complexity = tracker.finish();
                        }
                    }
                    if let Some(body_off) = trimmed.find('{') {
                        let body = &trimmed[body_off + 1..];
                        let (bcalls, buses) = extract_php_calls_and_news(body);
                        for c in bcalls {
                            pending_calls.push((src.clone(), c));
                        }
                        for u in buses {
                            pending_uses.push((src.clone(), u));
                        }
                        if let Some(node) = raw.get_mut(&src) {
                            node.tokens.extend(tokenize(body));
                        }
                    }
                    pending_decl = None;
                } else if opens == 0 && !trimmed.ends_with(';') && src.1 != NodeKind::Module {
                    // Allman brace or multi-line signature: wait for `{` on a later line.
                    pending_decl = Some((src, line_no));
                } else {
                    pending_decl = None;
                }
            } else {
                pending_doc.clear();
                if let Some((src, decl_line)) = pending_decl.take() {
                    if opens > closes {
                        let close_depth = depth + opens - closes;
                        if src.1 == NodeKind::Function {
                            let mut tracker = CStyleFnTracker::new(decl_line, depth);
                            tracker.scan_line(trimmed, line_no, LangFlavor::Php, true);
                            fn_trackers.push((src.clone(), tracker));
                            tracker_pushed_this_line = true;
                        }
                        stack.push((src, close_depth));
                    } else if src.1 == NodeKind::Function && opens > 0 && opens == closes {
                        let mut tracker = CStyleFnTracker::new(decl_line, depth);
                        tracker.scan_line(trimmed, line_no, LangFlavor::Php, true);
                        if let Some(node) = raw.get_mut(&src) {
                            if node.complexity.loc == 0 {
                                node.complexity = tracker.finish();
                            }
                        }
                        if let Some(body_off) = trimmed.find('{') {
                            let body = &trimmed[body_off + 1..];
                            let (bcalls, buses) = extract_php_calls_and_news(body);
                            for c in bcalls {
                                pending_calls.push((src.clone(), c));
                            }
                            for u in buses {
                                pending_uses.push((src.clone(), u));
                            }
                        }
                    } else if !trimmed.ends_with(';') && !trimmed.starts_with('}') {
                        pending_decl = Some((src, decl_line));
                    }
                }
            }

            if !tracker_pushed_this_line {
                if let Some((_, tracker)) = fn_trackers.last_mut() {
                    tracker.scan_line(trimmed, line_no, LangFlavor::Php, true);
                }
            }

            let current_fn = stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Function)
                .map(|(k, _)| k.clone());
            let (calls, uses) = extract_php_calls_and_news(trimmed);
            if let Some(caller) = current_fn {
                if declared.as_ref() != Some(&caller) {
                    for c in calls {
                        pending_calls.push((caller.clone(), c));
                    }
                    for u in uses {
                        pending_uses.push((caller.clone(), u));
                    }
                }
                if let Some(node) = raw.get_mut(&caller) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else {
                for u in uses {
                    pending_uses.push((file_key.clone(), u));
                }
                if let Some((top, _)) = stack.last().cloned() {
                    if let Some(node) = raw.get_mut(&top) {
                        node.tokens.extend(tokenize(trimmed));
                    }
                } else if let Some(file_node) = raw.get_mut(&file_key) {
                    file_node.tokens.extend(tokenize(trimmed));
                }
            }

            depth += opens - closes;
            while let Some((_, close_depth)) = stack.last() {
                if depth < *close_depth {
                    let (popped_key, _) = stack.pop().expect("non-empty stack");
                    if fn_trackers.last().is_some_and(|(k, _)| k == &popped_key) {
                        let (fkey, tracker) = fn_trackers.pop().expect("non-empty fn_trackers");
                        if let Some(node) = raw.get_mut(&fkey) {
                            if node.complexity.loc == 0 {
                                node.complexity = tracker.finish();
                            }
                        }
                    }
                } else {
                    break;
                }
            }
        }
        while let Some((fkey, tracker)) = fn_trackers.pop() {
            if let Some(node) = raw.get_mut(&fkey) {
                if node.complexity.loc == 0 {
                    node.complexity = tracker.finish();
                }
            }
        }
    }

    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();
    let free_fns: BTreeSet<&str> = raw
        .keys()
        .filter(|k| k.1 == NodeKind::Function && k.3.is_empty())
        .map(|k| k.2.as_str())
        .collect();
    for (caller, call) in &mut pending_calls {
        let Some(nested) = nested_fns.get(&call.name) else {
            continue;
        };
        if call.target != CallTarget::FreeFunction {
            continue;
        }
        let from_file = (
            caller.0.clone(),
            NodeKind::File,
            String::new(),
            String::new(),
        );
        let same_file = nested.range(from_file..).next().filter(|k| k.0 == caller.0);
        if let Some(local) = same_file {
            call.qualifier = Some(local.3.clone());
            call.target = CallTarget::Local;
        } else if nested.len() == 1 && !free_fns.contains(call.name.as_str()) {
            extra_edges.extend(
                nested
                    .iter()
                    .map(|k| (caller.clone(), EdgeKind::Calls, k.clone())),
            );
        }
    }
    for (file_key, rel, rp) in &pending_requires {
        let folder = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let joined = if folder.is_empty() {
            normalize_rel_path(rp)
        } else {
            normalize_rel_path(&format!("{folder}/{rp}"))
        };
        let dst = file_set
            .get(&joined)
            .or_else(|| file_set.get(rp))
            .or_else(|| suffix_index.get(rp).and_then(|o| o.as_ref()))
            .or_else(|| {
                let base = rp.rsplit('/').next().unwrap_or(rp);
                suffix_index.get(base).and_then(|o| o.as_ref())
            });
        if let Some(dst) = dst {
            if dst != file_key {
                extra_edges.push((file_key.clone(), EdgeKind::Imports, dst.clone()));
            }
        }
    }
    for (src, parent) in &pending_inherits {
        let cands: Vec<&NodeKey> = raw
            .keys()
            .filter(|k| (k.1 == NodeKind::Type || k.1 == NodeKind::Trait) && k.2 == *parent)
            .collect();
        let dst = cands
            .iter()
            .find(|k| k.0 == src.0)
            .or_else(|| cands.first());
        if let Some(dst) = dst {
            if *dst != src {
                extra_edges.push((src.clone(), EdgeKind::Inherits, (*dst).clone()));
            }
        }
    }
    for (src, target) in &pending_uses {
        let cands: Vec<&NodeKey> = raw
            .keys()
            .filter(|k| (k.1 == NodeKind::Type || k.1 == NodeKind::Trait) && k.2 == *target)
            .collect();
        let dst = cands
            .iter()
            .find(|k| k.0 == src.0)
            .or_else(|| cands.first());
        if let Some(dst) = dst {
            if *dst != src {
                extra_edges.push((src.clone(), EdgeKind::Uses, (*dst).clone()));
            }
        }
    }

    assemble_graph_with_resolution(raw, pending_calls, pending_imports, extra_edges, None)
}

/// Ingest a directory tree of PHP (`.php`) sources into a [`CodeGraph`].
pub fn ingest_php_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let paths = collect_php_files(root)?;
    let mut files = Vec::with_capacity(paths.len());
    for file in paths {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(&file)?;
        if let Ok(text) = String::from_utf8(bytes) {
            files.push((rel, text));
        }
    }
    Ok(ingest_php_files(&files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_report;

    #[test]
    fn php_psr4_laravel_fixture_extracts_types_traits_imports_calls_uses_and_lines() {
        let files = vec![
            (
                "app/Contracts/Cacheable.php".to_string(),
                r#"<?php
namespace App\Contracts;

interface Cacheable
{
    public function cacheKey(): string;
}
"#
                .to_string(),
            ),
            (
                "app/Concerns/HasAudit.php".to_string(),
                r#"<?php
namespace App\Concerns;

trait HasAudit
{
    public function recordAudit(): void {}
}
"#
                .to_string(),
            ),
            (
                "app/Services/OrderService.php".to_string(),
                r#"<?php
namespace App\Services;

use App\Contracts\Cacheable;
use App\Concerns\{HasAudit};
require_once __DIR__ . '/helpers.php';

#[Route('/orders')]
final readonly class OrderService implements Cacheable
{
    use HasAudit;

    # comment mentioning class FakeClass and fake_call()
    public function cacheKey(): string
    {
        $msg = "new FakeObject()";
        $this->recordAudit();
        return formatOrderKey();
    }
}
"#
                .to_string(),
            ),
            (
                "app/Services/helpers.php".to_string(),
                r#"<?php
function formatOrderKey(): string {
    return 'order';
}
"#
                .to_string(),
            ),
        ];

        let g = ingest_php_files(&files);
        let g2 = ingest_php_files(&files);
        assert_eq!(g, g2, "PHP ingest must be deterministic");

        let find = |kind: NodeKind, name: &str| {
            (0..g.node_count() as u32).find(|&i| g.kind_of(i) == kind && g.name_of(i) == name)
        };
        let iface = find(NodeKind::Trait, "Cacheable").expect("interface Cacheable");
        assert_eq!(g.line_of(iface), 4);
        let tr = find(NodeKind::Trait, "HasAudit").expect("trait HasAudit");
        assert_eq!(g.line_of(tr), 4);
        let svc = find(NodeKind::Type, "OrderService").expect("class OrderService");
        assert_eq!(g.line_of(svc), 9);
        let fn_key = (0..g.node_count() as u32)
            .find(|&i| {
                g.kind_of(i) == NodeKind::Function
                    && g.name_of(i) == "cacheKey"
                    && g.path_of(i) == "app/Services/OrderService.php"
            })
            .expect("OrderService::cacheKey");
        assert_eq!(g.line_of(fn_key), 14);
        let helper = find(NodeKind::Function, "formatOrderKey").expect("formatOrderKey");
        let audit = find(NodeKind::Function, "recordAudit").expect("recordAudit");
        assert!(find(NodeKind::Type, "FakeClass").is_none());

        let has_edge = |src: u32, kind: EdgeKind, dst: u32| {
            g.edges.iter().any(|e| {
                e.src == src
                    && g.edge_kind_dict.value(e.kind) == Some(kind.as_str())
                    && e.dst == dst
            })
        };
        let svc_file = find(NodeKind::File, "app/Services/OrderService.php").unwrap();
        let helper_file = find(NodeKind::File, "app/Services/helpers.php").unwrap();
        assert!(has_edge(svc_file, EdgeKind::Imports, iface));
        assert!(has_edge(svc_file, EdgeKind::Imports, tr));
        assert!(has_edge(svc_file, EdgeKind::Imports, helper_file));
        assert!(has_edge(svc, EdgeKind::Inherits, iface));
        assert!(has_edge(svc, EdgeKind::Inherits, tr));
        assert!(has_edge(fn_key, EdgeKind::Calls, audit));
        assert!(has_edge(fn_key, EdgeKind::Calls, helper));

        let report = build_report(&g);
        assert_eq!(report.summary.nodes, g.node_count());
    }

    #[test]
    fn adversarial_malformed_php_never_panics() {
        let files = vec![
            ("empty.php".to_string(), "".to_string()),
            (
                "broken.php".to_string(),
                "<?php /* unclosed\nclass NeverParsed {}\n".to_string(),
            ),
            (
                "weird.php".to_string(),
                "<?php use ; require_once ''; function ( ) {}".to_string(),
            ),
        ];
        let g = ingest_php_files(&files);
        assert_eq!(g.count_kind(NodeKind::File), 3);
        assert_eq!(g.count_kind(NodeKind::Type), 0);
    }
}
