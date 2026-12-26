//! C and C++ ingest frontend for `rulite-codegraph`.
//!
//! Pure-Rust, zero-dependency, WASM-safe single-pass extractor over
//! `.c`, `.h`, `.cpp`, `.cc`, `.cxx`, `.c++`, `.hpp`, `.hh`, `.hxx`,
//! `.h++`, `.cu`, and `.cuh` sources:
//!
//! - per file, a `NodeKind::File` node (`line = 0`);
//! - `namespace Foo` -> `NodeKind::Module` (1-based line);
//! - `class` / `struct` / `union` / `enum [class]` / `typedef` / `using Name =`
//!   -> `NodeKind::Type` (1-based line);
//! - C/C++ free functions and class methods -> `NodeKind::Function` (1-based line);
//! - `#include "header.h"` and `#include <header.h>` -> `EdgeKind::Imports`
//!   resolved to matching project headers (relative path, include path, or
//!   unambiguous basename);
//! - C++ inheritance (`class Derived : public Base`) -> `EdgeKind::Inherits`;
//! - function calls inside function bodies -> `EdgeKind::Calls`.
//!
//! Both in-memory (`ingest_c_cpp_files`, WASM-friendly) and directory
//! (`ingest_c_dir`, `ingest_cpp_dir`, `ingest_c_cpp_dir`) entry points are
//! deterministic and feed [`crate::assemble_graph`].

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::complexity::{CStyleFnTracker, LangFlavor};
use crate::{
    assemble_graph_with_resolution, tokenize, CodeGraph, EdgeKind, FnComplexity, NodeKey, NodeKind,
    RawNode, ResolvedCall,
};

const C_EXTS: &[&str] = &["c", "h"];
const CPP_EXTS: &[&str] = &[
    "c", "h", "cpp", "cc", "cxx", "c++", "hpp", "hh", "hxx", "h++", "cu", "cuh",
];

const NOT_CALLS: &[&str] = &[
    "if",
    "else",
    "for",
    "while",
    "do",
    "switch",
    "case",
    "catch",
    "return",
    "sizeof",
    "alignof",
    "decltype",
    "typeid",
    "static_assert",
    "static_cast",
    "dynamic_cast",
    "reinterpret_cast",
    "const_cast",
    "new",
    "delete",
    "throw",
    "noexcept",
    "co_await",
    "co_return",
    "co_yield",
    "assert",
    "printf",
    "fprintf",
    "snprintf",
    "sprintf",
    "malloc",
    "calloc",
    "realloc",
    "free",
    "memcpy",
    "memmove",
    "memset",
    "strlen",
    "strcmp",
    "strncmp",
    "exit",
    "abort",
    "defined",
    "__attribute__",
];

const SKIP_DIRS: &[&str] = &[
    "target",
    "build",
    "cmake-build-debug",
    "cmake-build-release",
    "node_modules",
    "vendor",
    "third_party",
    "3rdparty",
    "external",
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

fn collect_files(root: &Path, exts: &[&str]) -> std::io::Result<Vec<PathBuf>> {
    crate::walk_files(
        root,
        |d| SKIP_DIRS.contains(&d),
        |p| {
            p.extension()
                .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
        },
    )
}

/// Strip comments and string/char/raw-string literals while preserving exact line count
/// and leaving `#include` directives intact on their lines.
fn strip_line_comments_and_strings(
    line: &str,
    in_block_comment: &mut bool,
    raw_string_end: &mut Option<String>,
) -> (String, Vec<String>) {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut doc_tokens = Vec::new();
    let mut i = 0usize;
    let mut in_str: Option<u8> = None;

    // Preserve `#include` lines verbatim before stripping quotes so include paths remain readable.
    if !*in_block_comment && raw_string_end.is_none() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') && trimmed[1..].trim_start().starts_with("include") {
            let code_part = trimmed.split("//").next().unwrap_or(trimmed);
            return (code_part.to_string(), doc_tokens);
        }
    }

    while i < bytes.len() {
        if let Some(ref end_pat) = *raw_string_end {
            if let Some(pos) = line[i..].find(end_pat.as_str()) {
                i += pos + end_pat.len();
                *raw_string_end = None;
                out.push(' ');
                continue;
            } else {
                break;
            }
        }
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
                    doc_tokens.extend(tokenize(s));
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
                doc_tokens.extend(tokenize(s));
            }
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block_comment = true;
            out.push(' ');
            i += 2;
            continue;
        }
        // C++ raw string literal: `R"delim(...)delim"`
        if bytes[i] == b'R'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'"'
            && (i == 0 || !is_ident_char(bytes[i - 1]))
        {
            if let Some(open_paren) = line[i + 2..].find('(') {
                let delim = &line[i + 2..i + 2 + open_paren];
                if delim.len() <= 16
                    && !delim.contains(|c: char| c.is_whitespace() || c == ')' || c == '\\')
                {
                    let end_pat = format!("){delim}\"");
                    i += 2 + open_paren + 1;
                    out.push(' ');
                    if let Some(pos) = line[i..].find(end_pat.as_str()) {
                        i += pos + end_pat.len();
                    } else {
                        *raw_string_end = Some(end_pat);
                        break;
                    }
                    continue;
                }
            }
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            in_str = Some(bytes[i]);
            out.push(' ');
            i += 1;
            continue;
        }
        // Copy valid UTF-8 char
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, doc_tokens)
}

/// Parse `#include "foo/bar.h"` or `#include <foo/bar.h>`.
fn parse_include(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix('#')?.trim_start();
    let rest = rest.strip_prefix("include")?.trim_start();
    let (open, close) = if rest.starts_with('"') {
        ('"', '"')
    } else if rest.starts_with('<') {
        ('<', '>')
    } else {
        return None;
    };
    let inner = rest.strip_prefix(open)?;
    let end = inner.find(close)?;
    let path = inner[..end].trim();
    if path.is_empty() || path.len() > 512 {
        return None;
    }
    Some(path.replace('\\', "/"))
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

fn resolve_include_target(
    from_file: &str,
    inc: &str,
    file_set: &HashMap<String, NodeKey>,
    suffix_index: &HashMap<String, Option<NodeKey>>,
) -> Option<NodeKey> {
    let folder = from_file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let rel = if folder.is_empty() {
        normalize_rel_path(inc)
    } else {
        normalize_rel_path(&format!("{folder}/{inc}"))
    };
    if let Some(k) = file_set.get(&rel) {
        return Some(k.clone());
    }
    let clean = normalize_rel_path(inc);
    if let Some(k) = file_set.get(&clean) {
        return Some(k.clone());
    }
    for prefix in ["include/", "src/", "inc/"] {
        let cand = format!("{prefix}{clean}");
        if let Some(k) = file_set.get(&cand) {
            return Some(k.clone());
        }
    }
    if let Some(Some(k)) = suffix_index.get(&clean) {
        return Some(k.clone());
    }
    let base = clean.rsplit('/').next().unwrap_or(&clean);
    if let Some(Some(k)) = suffix_index.get(base) {
        return Some(k.clone());
    }
    None
}

fn extract_type_decl(trimmed: &str) -> Option<(NodeKind, String)> {
    // Reject forward declarations ending in `;` unless `typedef` or `using Name =`
    let is_typedef = trimmed.starts_with("typedef ");
    let is_using_alias = trimmed.starts_with("using ") && trimmed.contains('=');
    if is_using_alias {
        let after = trimmed.strip_prefix("using ")?.trim_start();
        let name = after
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()?;
        if is_valid_ident(name) {
            return Some((NodeKind::Type, name.to_string()));
        }
        return None;
    }
    if is_typedef && trimmed.ends_with(';') {
        let before_semi = trimmed.trim_end_matches(';').trim();
        let name = before_semi
            .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()?;
        if is_valid_ident(name) && !NOT_CALLS.contains(&name) {
            return Some((NodeKind::Type, name.to_string()));
        }
        return None;
    }

    // namespace Foo
    if let Some(rest) = trimmed
        .strip_prefix("namespace ")
        .or_else(|| trimmed.strip_prefix("inline namespace "))
    {
        let name = rest
            .trim_start()
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()?;
        if is_valid_ident(name) {
            return Some((NodeKind::Module, name.to_string()));
        }
        return None;
    }

    // class / struct / union / enum [class|struct]
    if trimmed.ends_with(';') && !trimmed.contains('{') {
        return None;
    }
    let tokens: Vec<&str> = trimmed
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, &tok) in tokens.iter().enumerate() {
        if matches!(tok, "class" | "struct" | "union" | "enum") {
            let mut next_idx = i + 1;
            if tok == "enum"
                && tokens
                    .get(next_idx)
                    .is_some_and(|&w| w == "class" || w == "struct")
            {
                next_idx += 1;
            }
            // Skip visibility / export macros like `API_EXPORT` if followed by another ident before `{` or `:`
            while let Some(&cand) = tokens.get(next_idx) {
                if cand
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
                    && tokens.get(next_idx + 1).is_some_and(|w| is_valid_ident(w))
                {
                    next_idx += 1;
                } else {
                    break;
                }
            }
            if let Some(&name) = tokens.get(next_idx) {
                if is_valid_ident(name)
                    && !matches!(
                        name,
                        "final" | "override" | "public" | "private" | "protected"
                    )
                {
                    return Some((NodeKind::Type, name.to_string()));
                }
            }
        }
    }
    None
}

fn extract_cpp_bases(trimmed: &str) -> Vec<String> {
    let head = trimmed.split('{').next().unwrap_or(trimmed);
    // Find inheritance `:` (not `::`)
    let bytes = head.as_bytes();
    let mut colon_pos = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            let prev_colon = i > 0 && bytes[i - 1] == b':';
            let next_colon = i + 1 < bytes.len() && bytes[i + 1] == b':';
            if !prev_colon && !next_colon {
                colon_pos = Some(i);
                break;
            }
        }
        i += 1;
    }
    let Some(pos) = colon_pos else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in head[pos + 1..].split(',') {
        let mut cleaned = part.trim();
        for kw in ["public ", "private ", "protected ", "virtual "] {
            while let Some(rest) = cleaned.strip_prefix(kw) {
                cleaned = rest.trim_start();
            }
        }
        let base = cleaned.split('<').next().unwrap_or(cleaned).trim();
        let sym = base.rsplit("::").next().unwrap_or(base).trim();
        if is_valid_ident(sym) {
            out.push(sym.to_string());
        }
    }
    out
}

/// Detect a C/C++ function, method, or inline constructor definition.
fn extract_fn_name(
    trimmed: &str,
    next_starts_with_brace: bool,
    in_type_scope: bool,
) -> Option<String> {
    if trimmed.starts_with('#')
        || trimmed.starts_with("typedef ")
        || trimmed.starts_with("return ")
        || trimmed.starts_with("if")
        || trimmed.starts_with("for")
        || trimmed.starts_with("while")
        || trimmed.starts_with("switch")
        || trimmed.starts_with("catch")
        || trimmed.starts_with("else")
        || trimmed.ends_with(';')
    {
        return None;
    }
    let open_paren = trimmed.find('(')?;
    let before = trimmed[..open_paren].trim_end();
    if before.is_empty() || before.contains('=') {
        return None;
    }
    let after_open = &trimmed[open_paren + 1..];
    let close_paren_rel = after_open.find(')')?;
    let after_params = after_open[close_paren_rel + 1..].trim();
    let has_body = after_params.contains('{')
        || (next_starts_with_brace
            && (after_params.is_empty()
                || after_params.starts_with("const")
                || after_params.starts_with("noexcept")
                || after_params.starts_with("override")
                || after_params.starts_with("final")));
    if !has_body {
        return None;
    }
    // Extract final identifier or qualified `Class::method` (supports `*foo`, `&foo`, `ns::Class::method`).
    let qstart = before
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
        .map_or(0, |idx| idx + 1);
    let candidate = before[qstart..].trim_start_matches(':');
    let leaf = candidate.rsplit("::").next().unwrap_or(candidate);
    if !is_valid_ident(leaf) || NOT_CALLS.contains(&leaf) {
        return None;
    }
    // Require a return type or qualifier token before the function name (or `Class::method`),
    // EXCEPT inside a class/struct body where constructors (`Widget() { ... }`) have no return type.
    let has_prefix = before.len() > candidate.len() || candidate.contains("::");
    if !has_prefix && !in_type_scope {
        return None;
    }
    Some(candidate.to_string())
}

fn extract_calls(line: &str) -> Vec<ResolvedCall> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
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
            if j < bytes.len() && bytes[j] == b'(' && !NOT_CALLS.contains(&ident) {
                let mut p = start;
                while p > 0 && bytes[p - 1].is_ascii_whitespace() {
                    p -= 1;
                }
                let call = if p > 0 && bytes[p - 1] == b'.'
                    || (p >= 2 && bytes[p - 1] == b'>' && bytes[p - 2] == b'-')
                {
                    let mut r = if bytes[p - 1] == b'.' { p - 1 } else { p - 2 };
                    while r > 0 && bytes[r - 1].is_ascii_whitespace() {
                        r -= 1;
                    }
                    let r_end = r;
                    while r > 0 && is_ident_char(bytes[r - 1]) {
                        r -= 1;
                    }
                    let recv = &line[r..r_end];
                    let mut before_recv = r;
                    while before_recv > 0 && bytes[before_recv - 1].is_ascii_whitespace() {
                        before_recv -= 1;
                    }
                    let chained = (before_recv > 0 && bytes[before_recv - 1] == b'.')
                        || (before_recv >= 2
                            && bytes[before_recv - 1] == b'>'
                            && bytes[before_recv - 2] == b'-');
                    if !chained && recv == "this" {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: true,
                            is_other_receiver: false,
                            is_super_call: false,
                            no_implicit_receiver: false,
                        }
                    } else {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: true,
                            is_super_call: false,
                            no_implicit_receiver: false,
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
                    if is_valid_ident(qual) {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: Some(qual.to_string()),
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: true,
                            is_super_call: false,
                            no_implicit_receiver: false,
                        }
                    } else {
                        ResolvedCall {
                            name: ident.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: false,
                            is_super_call: false,
                            no_implicit_receiver: false,
                        }
                    }
                } else {
                    ResolvedCall {
                        name: ident.to_string(),
                        qualifier: None,
                        same_file_only: false,
                        same_scope_only: false,
                        is_other_receiver: false,
                        is_super_call: false,
                        no_implicit_receiver: false,
                    }
                };
                out.push(call);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Ingest in-memory `(relative_path, source_text)` C/C++ files into a [`CodeGraph`].
/// 100% pure Rust with zero filesystem access — directly usable inside WASM.
pub fn ingest_c_cpp_files(files: &[(String, String)]) -> CodeGraph {
    let mut sorted_files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    sorted_files.sort_by(|a, b| a.0.cmp(b.0));

    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut pending_calls: Vec<(NodeKey, ResolvedCall)> = Vec::new();
    let mut pending_includes: Vec<(NodeKey, String, String)> = Vec::new();
    let mut pending_inherits: Vec<(NodeKey, String)> = Vec::new();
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
        // Register unambiguous basename & tail suffixes for `#include` resolution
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

        let lines: Vec<&str> = text.lines().collect();
        let mut depth: i64 = 0;
        let mut stack: Vec<(NodeKey, i64)> = Vec::new();
        let mut fn_trackers: Vec<(NodeKey, CStyleFnTracker)> = Vec::new();
        let mut pending_doc: Vec<String> = Vec::new();
        let mut in_block_comment = false;
        let mut raw_string_end: Option<String> = None;
        let mut pending_typedef_depth: Option<i64> = None;

        for (idx, line) in lines.iter().enumerate() {
            let line_no = (idx + 1) as u32;
            let (clean, doc) =
                strip_line_comments_and_strings(line, &mut in_block_comment, &mut raw_string_end);
            let trimmed = clean.trim();
            if trimmed.is_empty() {
                pending_doc.extend(doc);
                continue;
            }
            if let Some(inc) = parse_include(trimmed) {
                pending_includes.push((file_key.clone(), rel.clone(), inc));
                pending_doc.clear();
                continue;
            }

            let opens = trimmed.matches('{').count() as i64;
            let closes = trimmed.matches('}').count() as i64;
            let next_starts_with_brace = lines
                .get(idx + 1)
                .is_some_and(|nl| nl.trim_start().starts_with('{'));

            // Track multiline `typedef struct { ... } AliasName;`
            if trimmed.starts_with("typedef ") && opens > closes && !trimmed.ends_with(';') {
                pending_typedef_depth = Some(depth);
            }

            let in_type_scope = stack.last().is_some_and(|(k, _)| k.1 == NodeKind::Type);

            let mut declared: Option<NodeKey> = None;
            if let Some(td_depth) = pending_typedef_depth {
                if depth + opens - closes == td_depth
                    && trimmed.contains('}')
                    && trimmed.ends_with(';')
                {
                    if let Some(after_brace) = trimmed.rsplit('}').next() {
                        let alias = after_brace.trim().trim_end_matches(';').trim();
                        if is_valid_ident(alias) && !NOT_CALLS.contains(&alias) {
                            declared = Some((
                                rel.clone(),
                                NodeKind::Type,
                                alias.to_string(),
                                String::new(),
                            ));
                        }
                    }
                    pending_typedef_depth = None;
                }
            }
            if declared.is_none() {
                if let Some((kind, name)) = extract_type_decl(trimmed) {
                    declared = Some((rel.clone(), kind, name, String::new()));
                } else if let Some(name) =
                    extract_fn_name(trimmed, next_starts_with_brace, in_type_scope)
                {
                    let (scope, bare_name) = if let Some((s, m)) = name.rsplit_once("::") {
                        let scope_leaf = s.rsplit("::").next().unwrap_or(s);
                        (scope_leaf.to_string(), m.to_string())
                    } else {
                        let s = stack
                            .iter()
                            .rev()
                            .find(|(k, _)| k.1 == NodeKind::Type)
                            .map(|(k, _)| k.2.clone())
                            .unwrap_or_default();
                        (s, name)
                    };
                    declared = Some((rel.clone(), NodeKind::Function, bare_name, scope));
                }
            }

            let mut tracker_pushed_this_line = false;
            if let Some(src) = declared.clone() {
                if src.1 == NodeKind::Type {
                    for base in extract_cpp_bases(trimmed) {
                        pending_inherits.push((src.clone(), base));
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
                        tracker.scan_line(trimmed, line_no, LangFlavor::CCpp, true);
                        fn_trackers.push((src.clone(), tracker));
                        tracker_pushed_this_line = true;
                    }
                    stack.push((src, close_depth));
                } else if src.1 == NodeKind::Function && opens > 0 && opens == closes {
                    let mut tracker = CStyleFnTracker::new(line_no, depth);
                    tracker.scan_line(trimmed, line_no, LangFlavor::CCpp, true);
                    if let Some(node) = raw.get_mut(&src) {
                        if node.complexity.loc == 0 {
                            node.complexity = tracker.finish();
                        }
                    }
                    if let Some(body_off) = trimmed.find('{') {
                        let body = &trimmed[body_off + 1..];
                        for callee in extract_calls(body) {
                            pending_calls.push((src.clone(), callee));
                        }
                        if let Some(node) = raw.get_mut(&src) {
                            node.tokens.extend(tokenize(body));
                        }
                    }
                } else if next_starts_with_brace {
                    let close_depth = depth + 1;
                    if src.1 == NodeKind::Function {
                        let mut tracker = CStyleFnTracker::new(line_no, depth);
                        tracker.scan_line(trimmed, line_no, LangFlavor::CCpp, true);
                        fn_trackers.push((src.clone(), tracker));
                        tracker_pushed_this_line = true;
                    }
                    stack.push((src, close_depth));
                }
            } else {
                pending_doc.clear();
            }

            if !tracker_pushed_this_line {
                if let Some((_, tracker)) = fn_trackers.last_mut() {
                    tracker.scan_line(trimmed, line_no, LangFlavor::CCpp, true);
                }
            }

            let current_fn = stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Function)
                .map(|(k, _)| k.clone());
            if let Some(caller) = current_fn {
                // Avoid self-call noise on the declaration line itself
                if declared.as_ref() != Some(&caller) {
                    for callee in extract_calls(trimmed) {
                        pending_calls.push((caller.clone(), callee));
                    }
                }
                if let Some(node) = raw.get_mut(&caller) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else if let Some((top, _)) = stack.last().cloned() {
                if let Some(node) = raw.get_mut(&top) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else if let Some(file_node) = raw.get_mut(&file_key) {
                file_node.tokens.extend(tokenize(trimmed));
            }

            depth += opens - closes;
            while let Some((_, close_depth)) = stack.last() {
                if depth < *close_depth && !next_starts_with_brace {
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
    for (file_key, rel, inc) in &pending_includes {
        if let Some(dst) = resolve_include_target(rel, inc, &file_set, &suffix_index) {
            if &dst != file_key {
                extra_edges.push((file_key.clone(), EdgeKind::Imports, dst));
            }
        }
    }
    for (src, base) in &pending_inherits {
        let cands: Vec<&NodeKey> = raw
            .keys()
            .filter(|k| k.1 == NodeKind::Type && k.2 == *base)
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

    assemble_graph_with_resolution(raw, pending_calls, Vec::new(), extra_edges, None)
}

fn ingest_with_exts(root: &Path, exts: &[&str]) -> std::io::Result<CodeGraph> {
    let paths = collect_files(root, exts)?;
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
    Ok(ingest_c_cpp_files(&files))
}

/// Ingest a directory tree of C (`.c`, `.h`) sources into a [`CodeGraph`].
pub fn ingest_c_dir(root: &Path) -> std::io::Result<CodeGraph> {
    ingest_with_exts(root, C_EXTS)
}

/// Ingest a directory tree of C and C++ sources into a [`CodeGraph`].
pub fn ingest_cpp_dir(root: &Path) -> std::io::Result<CodeGraph> {
    ingest_with_exts(root, CPP_EXTS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_report;

    #[test]
    fn c_and_cpp_fixture_extracts_includes_types_inheritance_calls_and_lines() {
        let files = vec![
            (
                "include/engine.h".to_string(),
                r#"#pragma once
struct EngineConfig {
    int threads;
};
typedef struct EngineConfig ConfigAlias;
int init_engine(EngineConfig* cfg);
"#
                .to_string(),
            ),
            (
                "src/engine.c".to_string(),
                r#"#include "engine.h"

/* helper comment mentioning fake_call() and struct FakeStruct */
static int warm_cache(int n) {
    return n * 2;
}

int init_engine(EngineConfig* cfg) {
    const char* msg = "not_a_call()";
    return warm_cache(cfg->threads);
}
"#
                .to_string(),
            ),
            (
                "src/runner.cpp".to_string(),
                r#"#include "engine.h"

namespace atlas {
class BaseRunner {
public:
    virtual void run() {}
};

class FastRunner : public BaseRunner {
public:
    void execute(EngineConfig* cfg) {
        init_engine(cfg);
    }
};
}
"#
                .to_string(),
            ),
        ];

        let g = ingest_c_cpp_files(&files);
        let g2 = ingest_c_cpp_files(&files);
        assert_eq!(g, g2, "C/C++ ingest must be deterministic");

        let find = |kind: NodeKind, name: &str| {
            (0..g.node_count() as u32).find(|&i| g.kind_of(i) == kind && g.name_of(i) == name)
        };
        let cfg = find(NodeKind::Type, "EngineConfig").expect("struct EngineConfig");
        assert_eq!(g.line_of(cfg), 2);
        let alias = find(NodeKind::Type, "ConfigAlias").expect("typedef ConfigAlias");
        assert_eq!(g.line_of(alias), 5);
        let init_fn = find(NodeKind::Function, "init_engine").expect("fn init_engine");
        assert_eq!(g.line_of(init_fn), 8);
        let warm_fn = find(NodeKind::Function, "warm_cache").expect("fn warm_cache");
        assert_eq!(g.line_of(warm_fn), 4);
        let ns = find(NodeKind::Module, "atlas").expect("namespace atlas");
        assert_eq!(g.line_of(ns), 3);
        let base = find(NodeKind::Type, "BaseRunner").expect("class BaseRunner");
        let fast = find(NodeKind::Type, "FastRunner").expect("class FastRunner");
        assert!(
            find(NodeKind::Type, "FakeStruct").is_none(),
            "comment must not leak"
        );

        let has_edge = |src: u32, kind: EdgeKind, dst: u32| {
            g.edges.iter().any(|e| {
                e.src == src
                    && g.edge_kind_dict.value(e.kind) == Some(kind.as_str())
                    && e.dst == dst
            })
        };
        let header = find(NodeKind::File, "include/engine.h").unwrap();
        let c_file = find(NodeKind::File, "src/engine.c").unwrap();
        let cpp_file = find(NodeKind::File, "src/runner.cpp").unwrap();
        assert!(has_edge(c_file, EdgeKind::Imports, header));
        assert!(has_edge(cpp_file, EdgeKind::Imports, header));
        assert!(has_edge(fast, EdgeKind::Inherits, base));
        assert!(has_edge(init_fn, EdgeKind::Calls, warm_fn));

        let report = build_report(&g);
        assert_eq!(report.summary.nodes, g.node_count());
    }

    #[test]
    fn adversarial_malformed_c_cpp_never_panics() {
        let files = vec![
            ("empty.c".to_string(), "".to_string()),
            (
                "broken.cpp".to_string(),
                "/* unterminated comment\nclass Ghost {}\n".to_string(),
            ),
            (
                "macros.h".to_string(),
                "#include \"\"\n#include <>\n#define FOO(x) ((x)+1)\nclass {{{{{{;\n".to_string(),
            ),
        ];
        let g = ingest_c_cpp_files(&files);
        assert_eq!(g.count_kind(NodeKind::File), 3);
        assert_eq!(g.count_kind(NodeKind::Type), 0);
    }
}
