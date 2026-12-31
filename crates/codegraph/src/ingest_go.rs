//! Go ingest frontend for `rulite-codegraph` (issue #237).
//!
//! Pure-Rust, zero-unsafe, WASM-safe, deterministic frontend over `.go` sources:
//! - per file: `NodeKind::File` (line 1);
//! - `package <name>` -> `NodeKind::Module`;
//! - `func Name(...)` / `func (r *Recv) Name(...)` -> `NodeKind::Function` (exact 1-based line);
//! - `type Name struct` / `type Name ...` -> `NodeKind::Type`;
//! - `type Name interface` -> `NodeKind::Trait`;
//! - single & grouped `import` -> `EdgeKind::Imports`;
//! - embedded struct/interface types -> `EdgeKind::Inherits`;
//! - call-shaped identifiers inside function bodies -> `EdgeKind::Calls`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::complexity::{CStyleFnTracker, LangFlavor};
use crate::lexical::{is_ident, leading_ident, param_list, split_top_level, Binding, BraceScopes};
use crate::{
    assemble_graph_with_resolution, tokenize, CallTarget, CodeGraph, EdgeKind, FnComplexity,
    NodeKey, NodeKind, RawNode, ResolvedCall,
};

const SKIP_DIRS: &[&str] = &["vendor", "node_modules", "target", "dist", "build"];

const NOT_CALLS: &[&str] = &[
    "if",
    "for",
    "switch",
    "select",
    "case",
    "return",
    "func",
    "go",
    "defer",
    "range",
    "type",
    "struct",
    "interface",
    "map",
    "chan",
    "make",
    "new",
    "len",
    "cap",
    "append",
    "copy",
    "delete",
    "close",
    "panic",
    "recover",
    "print",
    "println",
    "min",
    "max",
    "clear",
    "string",
    "int",
    "int64",
    "uint",
    "uint64",
    "float64",
    "bool",
    "byte",
    "rune",
    "error",
    "any",
];

fn collect_go_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    crate::walk_files(
        root,
        |d| SKIP_DIRS.contains(&d),
        |p| p.extension().is_some_and(|e| e == "go"),
    )
}

fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

fn strip_go_comments_and_strings(
    line: &str,
    in_block_comment: &mut bool,
    in_raw_string: &mut bool,
) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut in_dq = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if *in_block_comment {
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                out.push(' ');
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if *in_raw_string {
            if b == b'`' {
                *in_raw_string = false;
                out.push(' ');
            }
            i += 1;
            continue;
        }
        if in_dq {
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if b == b'\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                out.push('"');
                i += 1;
                continue;
            }
            let ch = line[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            *in_block_comment = true;
            out.push(' ');
            i += 2;
            continue;
        }
        if b == b'`' {
            *in_raw_string = true;
            out.push(' ');
            i += 1;
            continue;
        }
        if b == b'"' {
            in_dq = true;
            out.push('"');
            i += 1;
            continue;
        }
        out.push(line[i..].chars().next().unwrap_or(' '));
        i += line[i..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

fn brace_delta(line: &str) -> (i32, i32) {
    let bytes = line.as_bytes();
    let mut opens = 0i32;
    let mut closes = 0i32;
    let mut in_dq = false;
    let mut in_bt = false;
    let mut escaped = false;
    for &b in bytes {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' && in_dq {
            escaped = true;
            continue;
        }
        if b == b'"' && !in_bt {
            in_dq = !in_dq;
        } else if b == b'`' && !in_dq {
            in_bt = !in_bt;
        } else if !in_dq && !in_bt {
            if b == b'{' {
                opens += 1;
            } else if b == b'}' {
                closes += 1;
            }
        }
    }
    (opens, closes)
}

fn go_calls(line: &str, recv_var: &str, imported_pkgs: &BTreeSet<String>) -> Vec<ResolvedCall> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' && !NOT_CALLS.contains(&word) {
                let mut p = start;
                while p > 0 && bytes[p - 1] == b' ' {
                    p -= 1;
                }
                let call = if p > 0 && bytes[p - 1] == b'.' {
                    let mut r = p - 1;
                    while r > 0 && bytes[r - 1] == b' ' {
                        r -= 1;
                    }
                    let r_end = r;
                    while r > 0 && (bytes[r - 1].is_ascii_alphanumeric() || bytes[r - 1] == b'_') {
                        r -= 1;
                    }
                    let recv = &line[r..r_end];
                    let mut before_recv = r;
                    while before_recv > 0 && bytes[before_recv - 1] == b' ' {
                        before_recv -= 1;
                    }
                    let chained = before_recv > 0 && bytes[before_recv - 1] == b'.';
                    if !chained && !recv_var.is_empty() && recv == recv_var {
                        ResolvedCall {
                            name: word.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: true,
                            is_other_receiver: false,
                            target: CallTarget::Any,
                        }
                    } else if !chained
                        && (imported_pkgs.contains(recv)
                            || recv.chars().next().is_some_and(char::is_uppercase))
                    {
                        ResolvedCall {
                            name: word.to_string(),
                            qualifier: Some(recv.to_string()),
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: true,
                            target: CallTarget::Any,
                        }
                    } else {
                        ResolvedCall {
                            name: word.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: false,
                            is_other_receiver: true,
                            target: CallTarget::Any,
                        }
                    }
                } else {
                    ResolvedCall {
                        name: word.to_string(),
                        qualifier: None,
                        same_file_only: false,
                        same_scope_only: false,
                        is_other_receiver: false,
                        target: CallTarget::Bare,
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

/// Parameter names of a `func` declaration or literal.
fn go_params(sig: &str) -> Vec<String> {
    // Skip the receiver of a method.
    let sig = match sig.strip_prefix("func (") {
        Some(rest) => rest.split_once(')').map_or("", |(_, after)| after),
        None => sig,
    };
    split_top_level(param_list(sig))
        .into_iter()
        .map(leading_ident)
        .filter(|name| is_ident(name))
        .map(str::to_string)
        .collect()
}

type GoBindings = Vec<(String, Binding)>;

/// The names a line binds: for the statements after it (`:=`, `var`), and for the block
/// it opens (the header of `if` / `for` / `switch`, parameters of a `func` literal).
fn go_bindings(
    line: &str,
    recv_var: &str,
    scope: &str,
    imported_pkgs: &BTreeSet<String>,
) -> (GoBindings, GoBindings) {
    if !line.contains(":=") && !line.starts_with("var ") && !line.contains("func(") {
        return (Vec::new(), Vec::new());
    }
    let head = line.strip_prefix("} else ").unwrap_or(line);
    let header = ["if ", "for ", "switch ", "select "]
        .iter()
        .find_map(|kw| head.strip_prefix(kw));
    let (left, value) = if let Some(rest) = head.strip_prefix("var ") {
        // One name only; `var a, b T` is left alone.
        let (left, value) = rest.split_once('=').unwrap_or((rest, ""));
        (leading_ident(left), value)
    } else {
        let rest = header.unwrap_or(head);
        let rest = rest.strip_prefix("case ").unwrap_or(rest);
        rest.split_once(":=").unwrap_or(("", ""))
    };
    let names: Vec<&str> = left.split(',').map(str::trim).collect();
    let mut bound: GoBindings = Vec::new();
    if names.iter().all(|n| is_ident(n)) {
        let member = value.trim().split_once('.').filter(|(_, m)| is_ident(m));
        let binding = match member {
            Some((obj, m)) if obj == recv_var => Some(Binding::OwnMethod {
                scope: scope.to_string(),
                name: m.to_string(),
            }),
            // `Total := calc.Total` is still that function.
            Some((obj, m)) if m == names[0] && imported_pkgs.contains(obj) => None,
            _ => Some(Binding::Opaque),
        };
        if let Some(binding) = binding.filter(|_| names.len() == 1) {
            bound.push((names[0].to_string(), binding));
        } else if names.len() > 1 {
            bound.extend(names.iter().map(|n| (n.to_string(), Binding::Opaque)));
        }
    }
    let mut block: GoBindings = Vec::new();
    if let Some(at) = line.find("func(") {
        let params = go_params(&line[at..]).into_iter();
        block.extend(params.map(|n| (n, Binding::Opaque)));
    }
    if header.is_some() {
        block.append(&mut bound);
    }
    (bound, block)
}

fn parse_go_func(trimmed: &str) -> Option<(String, String, String)> {
    let mut rest = trimmed.strip_prefix("func ")?.trim();
    let mut recv_var = String::new();
    let mut recv_scope = String::new();
    // Extract optional receiver `(r *Receiver)` -> recv_var "r", scope "Receiver"
    if let Some(after_lparen) = rest.strip_prefix('(') {
        let close = after_lparen.find(')')?;
        let recv_spec = after_lparen[..close].trim();
        let parts: Vec<&str> = recv_spec.split_whitespace().collect();
        if parts.len() >= 2 && is_valid_ident(parts[0]) {
            recv_var = parts[0].to_string();
        }
        if let Some(raw_ty) = parts.last() {
            let cleaned = raw_ty
                .trim_start_matches('*')
                .split('[')
                .next()
                .unwrap_or("")
                .trim();
            if is_valid_ident(cleaned) {
                recv_scope = cleaned.to_string();
            }
        }
        rest = after_lparen[close + 1..].trim();
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if is_valid_ident(name) {
        Some((recv_var, recv_scope, name.to_string()))
    } else {
        None
    }
}

fn parse_go_type(trimmed: &str) -> Option<(String, NodeKind)> {
    let rest = trimmed.strip_prefix("type ")?.trim();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if !is_valid_ident(name) {
        return None;
    }
    let mut after = rest[end..].trim_start();
    // Skip optional generic type parameter list `[T any, K comparable]`
    if after.starts_with('[') {
        let mut depth = 0usize;
        let mut close_idx = None;
        for (idx, ch) in after.char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close_idx = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(ci) = close_idx {
            after = after[ci + 1..].trim_start();
        }
    }
    let kind_tok = after.split_whitespace().next().unwrap_or("");
    let kind = if kind_tok == "interface" || kind_tok.starts_with("interface{") {
        NodeKind::Trait
    } else {
        NodeKind::Type
    };
    Some((name.to_string(), kind))
}

fn extract_quoted_import(s: &str) -> Option<String> {
    let q1 = s.find('"')?;
    let rest = &s[q1 + 1..];
    let q2 = rest.find('"')?;
    let path = &rest[..q2];
    let leaf = path.rsplit('/').next().unwrap_or("");
    if is_valid_ident(leaf) {
        Some(leaf.to_string())
    } else {
        None
    }
}

/// Ingest all `.go` files under `root` into a deterministic [`CodeGraph`].
pub fn ingest_go_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let files = collect_go_files(root)?;
    let mut loaded: Vec<(String, String)> = Vec::with_capacity(files.len());
    for file in &files {
        let Ok(src) = std::fs::read_to_string(file) else {
            continue;
        };
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        loaded.push((rel, src));
    }
    Ok(ingest_go_files(&loaded))
}

/// Pure in-memory, WASM-safe Go ingest over `(relative_path, source_text)` pairs.
pub fn ingest_go_files(files: &[(String, String)]) -> CodeGraph {
    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut pending_calls: Vec<(NodeKey, ResolvedCall)> = Vec::new();
    let mut fn_recv_vars: BTreeMap<NodeKey, String> = BTreeMap::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_inherits: Vec<(NodeKey, String)> = Vec::new();

    let mut ordered: Vec<(String, &str)> = files
        .iter()
        .map(|(p, text)| (p.replace('\\', "/"), text.as_str()))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    for (rel, src) in ordered {
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone(), String::new());
        raw.entry(file_key.clone()).or_insert_with(|| RawNode {
            tokens: tokenize(&rel),
            line: 0,
            complexity: FnComplexity::default(),
        });

        let mut in_import_block = false;
        let mut in_block_comment = false;
        let mut in_raw_string = false;
        let mut depth = 0i32;
        let mut stack: Vec<(NodeKey, i32)> = Vec::new();
        let mut fn_trackers: Vec<(NodeKey, CStyleFnTracker)> = Vec::new();
        let mut imported_pkgs: BTreeSet<String> = BTreeSet::new();
        let mut scopes = BraceScopes::default();
        let first_call = pending_calls.len();

        for (line_idx, raw_line) in src.lines().enumerate() {
            let line_no = (line_idx + 1) as u32;
            let code_owned =
                strip_go_comments_and_strings(raw_line, &mut in_block_comment, &mut in_raw_string);
            let trimmed = code_owned.trim();
            if trimmed.is_empty() {
                continue;
            }

            if in_import_block {
                if trimmed.starts_with(')') {
                    in_import_block = false;
                } else if let Some(pkg) = extract_quoted_import(trimmed) {
                    imported_pkgs.insert(pkg.clone());
                    pending_imports.push((file_key.clone(), pkg));
                }
                continue;
            }

            if trimmed.starts_with("import (") || trimmed == "import(" {
                in_import_block = true;
                continue;
            }
            if trimmed.starts_with("import ") {
                if let Some(pkg) = extract_quoted_import(trimmed) {
                    imported_pkgs.insert(pkg.clone());
                    pending_imports.push((file_key.clone(), pkg));
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("package ") {
                let pkg = rest.split_whitespace().next().unwrap_or("");
                if is_valid_ident(pkg) {
                    let mod_key: NodeKey = (
                        rel.clone(),
                        NodeKind::Module,
                        pkg.to_string(),
                        String::new(),
                    );
                    raw.entry(mod_key).or_insert_with(|| RawNode {
                        tokens: tokenize(pkg),
                        line: line_no,
                        complexity: FnComplexity::default(),
                    });
                }
                continue;
            }

            let (opens, closes) = brace_delta(trimmed);

            if depth == 0 {
                if let Some((recv_var, scope, fn_name)) = parse_go_func(trimmed) {
                    let key: NodeKey = (rel.clone(), NodeKind::Function, fn_name.clone(), scope);
                    if !recv_var.is_empty() {
                        fn_recv_vars.insert(key.clone(), recv_var.clone());
                    }
                    raw.entry(key.clone()).or_insert_with(|| RawNode {
                        tokens: tokenize(&fn_name),
                        line: line_no,
                        complexity: FnComplexity::default(),
                    });
                    if opens > closes {
                        let close_depth = depth + opens - closes;
                        let mut tracker = CStyleFnTracker::new(line_no, i64::from(depth));
                        tracker.scan_line(raw_line, line_no, LangFlavor::Go, false);
                        fn_trackers.push((key.clone(), tracker));
                        let params = go_params(trimmed);
                        scopes.enter_fn(pending_calls.len(), i64::from(close_depth), &params);
                        stack.push((key, close_depth));
                    } else if opens > 0 && opens == closes {
                        let mut tracker = CStyleFnTracker::new(line_no, i64::from(depth));
                        tracker.scan_line(raw_line, line_no, LangFlavor::Go, false);
                        if let Some(node) = raw.get_mut(&key) {
                            if node.complexity.loc == 0 {
                                node.complexity = tracker.finish();
                            }
                        }
                        if let Some(body_off) = trimmed.find('{') {
                            let body = &trimmed[body_off + 1..];
                            scopes.enter_fn(pending_calls.len(), 0, &go_params(trimmed));
                            for callee in go_calls(body, &recv_var, &imported_pkgs) {
                                pending_calls.push((key.clone(), callee));
                            }
                            scopes.leave_fn(pending_calls.len());
                            if let Some(node) = raw.get_mut(&key) {
                                node.tokens.extend(tokenize(body));
                            }
                        }
                    }
                    depth += opens - closes;
                    continue;
                }
                if let Some((ty_name, kind)) = parse_go_type(trimmed) {
                    let key: NodeKey = (rel.clone(), kind, ty_name.clone(), String::new());
                    raw.entry(key.clone()).or_insert_with(|| RawNode {
                        tokens: tokenize(&ty_name),
                        line: line_no,
                        complexity: FnComplexity::default(),
                    });
                    if opens > closes {
                        stack.push((key, depth + opens - closes));
                    }
                    depth += opens - closes;
                    continue;
                }
            }

            if let Some((_, tracker)) = fn_trackers.last_mut() {
                tracker.scan_line(raw_line, line_no, LangFlavor::Go, false);
            }

            // Inside struct/interface body: embedded single-token type name -> Inherits
            if let Some((top, _)) = stack.last() {
                if (top.1 == NodeKind::Type || top.1 == NodeKind::Trait)
                    && !trimmed.contains('(')
                    && !trimmed.contains('{')
                    && !trimmed.contains('}')
                {
                    let embed = trimmed.trim_start_matches('*');
                    let leaf = embed.rsplit('.').next().unwrap_or("");
                    if embed.split_whitespace().count() == 1 && is_valid_ident(leaf) {
                        pending_inherits.push((top.clone(), leaf.to_string()));
                    }
                }
            }

            let current_fn = stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Function)
                .map(|(k, _)| k.clone());
            let mut bound = (Vec::new(), Vec::new());
            if let Some(caller) = current_fn {
                let rv = fn_recv_vars.get(&caller).map_or("", String::as_str);
                bound = go_bindings(trimmed, rv, &caller.3, &imported_pkgs);
                for callee in go_calls(trimmed, rv, &imported_pkgs) {
                    pending_calls.push((caller.clone(), callee));
                }
                if let Some(node) = raw.get_mut(&caller) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else if let Some((top, _)) = stack.last().cloned() {
                if let Some(node) = raw.get_mut(&top) {
                    node.tokens.extend(tokenize(trimmed));
                }
            }

            let (statement, block) = bound;
            let calls = pending_calls.len();
            let ends_stmt = !trimmed.ends_with([',', '.', '=', '+', '&', '|']);
            scopes.end_line(calls, trimmed, i64::from(depth), statement, ends_stmt);
            if opens > closes {
                scopes.open_block(calls, i64::from(depth + opens - closes), block);
            }

            depth = (depth + opens - closes).max(0);
            while let Some(&(_, close_depth)) = stack.last() {
                if depth < close_depth {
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
        scopes
            .lexical
            .resolve(&mut pending_calls, first_call, &raw, |(caller, call)| {
                (caller, call)
            });
        while let Some((fkey, tracker)) = fn_trackers.pop() {
            if let Some(node) = raw.get_mut(&fkey) {
                if node.complexity.loc == 0 {
                    node.complexity = tracker.finish();
                }
            }
        }
    }

    let mut type_by_name: BTreeMap<String, Vec<NodeKey>> = BTreeMap::new();
    for key in raw.keys() {
        if key.1 == NodeKind::Type || key.1 == NodeKind::Trait {
            type_by_name
                .entry(key.2.clone())
                .or_default()
                .push(key.clone());
        }
    }
    let mut extra_edges = Vec::new();
    for (sub_key, base_name) in pending_inherits {
        if let Some(cands) = type_by_name.get(&base_name) {
            if let Some(target) = cands
                .iter()
                .find(|k| k.0 == sub_key.0)
                .or_else(|| cands.first())
            {
                if target != &sub_key {
                    extra_edges.push((sub_key, EdgeKind::Inherits, target.clone()));
                }
            }
        }
    }

    assemble_graph_with_resolution(raw, pending_calls, pending_imports, extra_edges, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn go_fixture_nodes_edges_lines_and_determinism() {
        let dir = std::env::temp_dir().join(format!("rulite-go-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("svc")).unwrap();
        fs::write(
            dir.join("svc/server.go"),
            r#"package svc

import (
    "fmt"
)

type Runner interface {
    Start()
}

type Server struct {
    Runner
}

func helper() int {
    return 42
}

func (s *Server) Start() {
    _ = helper()
}
"#,
        )
        .unwrap();

        let g1 = ingest_go_dir(&dir).unwrap();
        let g2 = ingest_go_dir(&dir).unwrap();
        assert_eq!(g1, g2, "Go ingest must be deterministic");

        let find = |kind: NodeKind, name: &str| -> u32 {
            (0..g1.node_count() as u32)
                .find(|&id| g1.kind_of(id) == kind && g1.name_of(id) == name)
                .unwrap_or_else(|| panic!("missing {kind:?} {name}"))
        };
        let runner_id = find(NodeKind::Trait, "Runner");
        let server_id = find(NodeKind::Type, "Server");
        let helper_id = find(NodeKind::Function, "helper");
        let start_id = find(NodeKind::Function, "Start");

        assert_eq!(g1.line_of(runner_id), 7);
        assert_eq!(g1.line_of(server_id), 11);
        assert_eq!(g1.line_of(helper_id), 15);
        assert_eq!(g1.line_of(start_id), 19);

        let has_edge = |src: u32, kind: EdgeKind, dst: u32| {
            g1.edges
                .iter()
                .any(|e| e.src == src && e.kind == kind as u32 && e.dst == dst)
        };
        assert!(has_edge(server_id, EdgeKind::Inherits, runner_id));
        assert!(has_edge(start_id, EdgeKind::Calls, helper_id));

        let _ = fs::remove_dir_all(&dir);
    }
}
