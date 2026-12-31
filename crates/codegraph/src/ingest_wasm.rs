//! WebAssembly Component Model (`.wit`) and Text Format (`.wat`) ingest frontend
//! for `rulite-codegraph`.
//!
//! Pure-Rust, zero-unsafe, WASM-safe, deterministic frontend:
//! - `.wit` (WebAssembly Interface Types):
//!   - per file: `NodeKind::File` (line 1);
//!   - `package ns:name[@ver];` -> `NodeKind::Module`;
//!   - `interface foo { ... }` -> `NodeKind::Trait`;
//!   - `world bar { ... }`, `resource`, `record`, `variant`, `enum`, `flags` -> `NodeKind::Type`;
//!   - `name: func(...)` / `name: static func(...)` / `constructor(...)` -> `NodeKind::Function`
//!     scoped strictly by enclosing `interface`/`world`/`resource` (preserves `(module, fqn)`);
//!   - `use path.{a, b};`, `import iface;`, `export iface;` -> `EdgeKind::Imports` / `EdgeKind::Uses`.
//! - `.wat` (WebAssembly Text Format):
//!   - per file: `NodeKind::File` (line 1);
//!   - `(type $name ...)` -> `NodeKind::Type`;
//!   - `(func $name ...)` -> `NodeKind::Function` with nesting complexity (`if`/`loop`/`block`);
//!   - `(import "mod" "name" ...)` -> `EdgeKind::Imports`;
//!   - `(call $target)` inside `(func $caller ...)` -> `EdgeKind::Calls` (same-file scoped).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::{
    assemble_graph_with_resolution, tokenize, CodeGraph, EdgeKind, FnComplexity, NodeKey, NodeKind,
    RawNode, ResolvedCall,
};

const SKIP_DIRS: &[&str] = &["target", "node_modules", "vendor", "build", "dist", ".git"];

fn collect_wasm_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    crate::walk_files(
        root,
        |d| SKIP_DIRS.contains(&d),
        |p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("wit") || e.eq_ignore_ascii_case("wat"))
        },
    )
}

fn is_wit_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '%' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        }
        _ => false,
    }
}

fn is_wat_ident(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('$') else {
        return false;
    };
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '$'))
}

fn strip_wit_comments(line: &str, in_block: &mut bool) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if *in_block {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block = true;
            i += 2;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn strip_wat_comments(line: &str, block_depth: &mut usize) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if *block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'(' && bytes[i + 1] == b';' {
                *block_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b';' && bytes[i + 1] == b')' {
                *block_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_str {
            out.push(bytes[i] as char);
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b';' && bytes[i + 1] == b';' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'(' && bytes[i + 1] == b';' {
            *block_depth += 1;
            i += 2;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn brace_delta(s: &str) -> (i32, i32) {
    let mut opens = 0i32;
    let mut closes = 0i32;
    for b in s.bytes() {
        if b == b'{' {
            opens += 1;
        } else if b == b'}' {
            closes += 1;
        }
    }
    (opens, closes)
}

fn paren_delta(s: &str) -> (i32, i32) {
    let mut opens = 0i32;
    let mut closes = 0i32;
    let mut in_str = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == b'(' {
            opens += 1;
        } else if b == b')' {
            closes += 1;
        }
        i += 1;
    }
    (opens, closes)
}

fn extract_wit_ref_leaf(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_end_matches(';')
        .trim_end_matches('{')
        .trim();
    // Strip `.{...}` or `@version` suffix and take final `/` or `:` segment.
    let before_brace = trimmed.split(".{").next().unwrap_or(trimmed);
    let before_ver = before_brace.split('@').next().unwrap_or(before_brace);
    let after_slash = before_ver.rsplit('/').next().unwrap_or(before_ver);
    let leaf = after_slash.rsplit(':').next().unwrap_or(after_slash).trim();
    if is_wit_ident(leaf) {
        Some(leaf.to_string())
    } else {
        None
    }
}

fn parse_wit_file(
    rel: &str,
    content: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    pending_imports: &mut Vec<(NodeKey, String)>,
    pending_refs: &mut Vec<(NodeKey, EdgeKind, String)>,
) {
    let file_key: NodeKey = (
        rel.to_string(),
        NodeKind::File,
        rel.to_string(),
        String::new(),
    );
    raw.entry(file_key.clone()).or_insert_with(|| RawNode {
        tokens: tokenize(rel),
        line: 1,
        complexity: FnComplexity::default(),
    });

    let mut in_block = false;
    let mut depth = 0i32;
    let mut stack: Vec<(NodeKey, String, i32)> = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = (idx + 1) as u32;
        let cleaned = strip_wit_comments(raw_line, &mut in_block);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }

        let (opens, closes) = brace_delta(trimmed);
        let current_scope = stack
            .last()
            .map(|(_, sc, _)| sc.clone())
            .unwrap_or_default();
        let current_owner = stack
            .last()
            .map(|(k, _, _)| k.clone())
            .unwrap_or_else(|| file_key.clone());

        if let Some(rest) = trimmed.strip_prefix("package ") {
            let pkg = rest
                .trim()
                .trim_end_matches(';')
                .split_whitespace()
                .next()
                .unwrap_or("");
            if !pkg.is_empty() {
                let key: NodeKey = (
                    rel.to_string(),
                    NodeKind::Module,
                    pkg.to_string(),
                    String::new(),
                );
                raw.entry(key).or_insert_with(|| RawNode {
                    tokens: tokenize(pkg),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
            }
        } else if let Some(rest) = trimmed.strip_prefix("interface ") {
            let name = rest
                .split(|c: char| c.is_whitespace() || c == '{')
                .next()
                .unwrap_or("");
            if is_wit_ident(name) {
                let key: NodeKey = (
                    rel.to_string(),
                    NodeKind::Trait,
                    name.to_string(),
                    current_scope.clone(),
                );
                raw.entry(key.clone()).or_insert_with(|| RawNode {
                    tokens: tokenize(name),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
                if opens > closes {
                    let next_scope = if current_scope.is_empty() {
                        name.to_string()
                    } else {
                        format!("{current_scope}::{name}")
                    };
                    stack.push((key, next_scope, depth + opens - closes));
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("world ") {
            let name = rest
                .split(|c: char| c.is_whitespace() || c == '{')
                .next()
                .unwrap_or("");
            if is_wit_ident(name) {
                let key: NodeKey = (
                    rel.to_string(),
                    NodeKind::Type,
                    name.to_string(),
                    current_scope.clone(),
                );
                raw.entry(key.clone()).or_insert_with(|| RawNode {
                    tokens: tokenize(name),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
                if opens > closes {
                    let next_scope = if current_scope.is_empty() {
                        name.to_string()
                    } else {
                        format!("{current_scope}::{name}")
                    };
                    stack.push((key, next_scope, depth + opens - closes));
                }
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("resource ")
            .or_else(|| trimmed.strip_prefix("record "))
            .or_else(|| trimmed.strip_prefix("variant "))
            .or_else(|| trimmed.strip_prefix("enum "))
            .or_else(|| trimmed.strip_prefix("flags "))
            .or_else(|| trimmed.strip_prefix("type "))
        {
            let name = rest
                .split(|c: char| c.is_whitespace() || c == '{' || c == '=' || c == ';')
                .next()
                .unwrap_or("");
            if is_wit_ident(name) {
                let key: NodeKey = (
                    rel.to_string(),
                    NodeKind::Type,
                    name.to_string(),
                    current_scope.clone(),
                );
                raw.entry(key.clone()).or_insert_with(|| RawNode {
                    tokens: tokenize(name),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
                if opens > closes {
                    let next_scope = if current_scope.is_empty() {
                        name.to_string()
                    } else {
                        format!("{current_scope}::{name}")
                    };
                    stack.push((key, next_scope, depth + opens - closes));
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("use ") {
            if let Some(target) = extract_wit_ref_leaf(rest) {
                pending_imports.push((current_owner.clone(), target.clone()));
                pending_refs.push((current_owner.clone(), EdgeKind::Imports, target));
            }
        } else if let Some(rest) = trimmed.strip_prefix("import ") {
            if let Some((lhs, rhs)) = rest.split_once(':') {
                let lhs_name = lhs.trim();
                let rhs_trim = rhs.trim();
                if rhs_trim.starts_with("func(") && is_wit_ident(lhs_name) {
                    let key: NodeKey = (
                        rel.to_string(),
                        NodeKind::Function,
                        lhs_name.to_string(),
                        current_scope.clone(),
                    );
                    raw.entry(key).or_insert_with(|| RawNode {
                        tokens: tokenize(trimmed),
                        line: line_no,
                        complexity: FnComplexity {
                            cyclomatic: 1,
                            cognitive: 0,
                            max_loop_depth: 0,
                            loc: 1,
                        },
                    });
                } else if let Some(target) = extract_wit_ref_leaf(rest) {
                    pending_imports.push((current_owner.clone(), target.clone()));
                    pending_refs.push((current_owner.clone(), EdgeKind::Imports, target));
                }
            } else if let Some(target) = extract_wit_ref_leaf(rest) {
                pending_imports.push((current_owner.clone(), target.clone()));
                pending_refs.push((current_owner.clone(), EdgeKind::Imports, target));
            }
        } else if let Some(rest) = trimmed.strip_prefix("export ") {
            if let Some((lhs, rhs)) = rest.split_once(':') {
                let lhs_name = lhs.trim();
                let rhs_trim = rhs.trim();
                if rhs_trim.starts_with("func(") && is_wit_ident(lhs_name) {
                    let key: NodeKey = (
                        rel.to_string(),
                        NodeKind::Function,
                        lhs_name.to_string(),
                        current_scope.clone(),
                    );
                    raw.entry(key).or_insert_with(|| RawNode {
                        tokens: tokenize(trimmed),
                        line: line_no,
                        complexity: FnComplexity {
                            cyclomatic: 1,
                            cognitive: 0,
                            max_loop_depth: 0,
                            loc: 1,
                        },
                    });
                } else if let Some(target) = extract_wit_ref_leaf(rest) {
                    pending_refs.push((current_owner.clone(), EdgeKind::Uses, target));
                }
            } else if let Some(target) = extract_wit_ref_leaf(rest) {
                pending_refs.push((current_owner.clone(), EdgeKind::Uses, target));
            }
        } else if let Some((lhs, rhs)) = trimmed.split_once(':') {
            let fn_name = lhs.trim();
            let rhs_trim = rhs.trim();
            if is_wit_ident(fn_name)
                && (rhs_trim.starts_with("func(") || rhs_trim.starts_with("static func("))
            {
                let key: NodeKey = (
                    rel.to_string(),
                    NodeKind::Function,
                    fn_name.to_string(),
                    current_scope.clone(),
                );
                raw.entry(key).or_insert_with(|| RawNode {
                    tokens: tokenize(trimmed),
                    line: line_no,
                    complexity: FnComplexity {
                        cyclomatic: 1,
                        cognitive: 0,
                        max_loop_depth: 0,
                        loc: 1,
                    },
                });
            }
        } else if trimmed.starts_with("constructor(") && !current_scope.is_empty() {
            let key: NodeKey = (
                rel.to_string(),
                NodeKind::Function,
                String::from("constructor"),
                current_scope.clone(),
            );
            raw.entry(key).or_insert_with(|| RawNode {
                tokens: tokenize(trimmed),
                line: line_no,
                complexity: FnComplexity {
                    cyclomatic: 1,
                    cognitive: 0,
                    max_loop_depth: 0,
                    loc: 1,
                },
            });
        }

        depth = (depth + opens - closes).max(0);
        while let Some(&(_, _, close_depth)) = stack.last() {
            if depth < close_depth {
                stack.pop();
            } else {
                break;
            }
        }
    }
}

fn parse_wat_file(
    rel: &str,
    content: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    pending_calls: &mut Vec<(NodeKey, ResolvedCall)>,
    pending_imports: &mut Vec<(NodeKey, String)>,
) {
    let file_key: NodeKey = (
        rel.to_string(),
        NodeKind::File,
        rel.to_string(),
        String::new(),
    );
    raw.entry(file_key.clone()).or_insert_with(|| RawNode {
        tokens: tokenize(rel),
        line: 1,
        complexity: FnComplexity::default(),
    });

    let mut block_comment_depth = 0usize;
    let mut paren_depth = 0i32;
    let mut active_fn: Option<(NodeKey, i32, u32, u16, u16, u8, u8)> = None; // (key, close_depth, start_line, cyc, cog, loop_depth, max_loop)
    let mut local_fns: BTreeSet<String> = BTreeSet::new();
    let mut raw_calls: Vec<(NodeKey, String)> = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = (idx + 1) as u32;
        let cleaned = strip_wat_comments(raw_line, &mut block_comment_depth);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (opens, closes) = paren_delta(trimmed);

        // Detect top-level / module-level `(type $name ...)`, `(import "mod" "name" ...)`, `(func $name ...)`
        if let Some(after_type) = trimmed.strip_prefix("(type ") {
            let ident = after_type
                .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
                .next()
                .unwrap_or("");
            if is_wat_ident(ident) {
                let key: NodeKey = (
                    rel.to_string(),
                    NodeKind::Type,
                    ident.to_string(),
                    String::new(),
                );
                raw.entry(key).or_insert_with(|| RawNode {
                    tokens: tokenize(ident),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
            }
        } else if let Some(after_imp) = trimmed.strip_prefix("(import ") {
            if let Some(q1) = after_imp.find('"') {
                let rest = &after_imp[q1 + 1..];
                if let Some(q2) = rest.find('"') {
                    let mod_name = &rest[..q2];
                    if !mod_name.is_empty() {
                        pending_imports.push((file_key.clone(), mod_name.to_string()));
                    }
                }
            }
        } else if active_fn.is_none() && trimmed.starts_with("(func ") {
            let after_func = &trimmed["(func ".len()..];
            let ident = after_func
                .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
                .next()
                .unwrap_or("");
            if is_wat_ident(ident) {
                let key: NodeKey = (
                    rel.to_string(),
                    NodeKind::Function,
                    ident.to_string(),
                    String::new(),
                );
                local_fns.insert(ident.to_string());
                raw.entry(key.clone()).or_insert_with(|| RawNode {
                    tokens: tokenize(trimmed),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
                if opens > closes {
                    active_fn = Some((key, paren_depth + opens - closes, line_no, 1, 0, 0, 0));
                } else {
                    if let Some(node) = raw.get_mut(&key) {
                        node.complexity = FnComplexity {
                            cyclomatic: 1,
                            cognitive: 0,
                            max_loop_depth: 0,
                            loc: 1,
                        };
                    }
                    // Scan single-line `(func $a (call $b))`
                    for part in trimmed.split("(call ").skip(1) {
                        let target = part
                            .split(|c: char| c.is_whitespace() || c == ')' || c == '(')
                            .next()
                            .unwrap_or("");
                        if is_wat_ident(target) {
                            raw_calls.push((key.clone(), target.to_string()));
                        }
                    }
                }
                paren_depth = (paren_depth + opens - closes).max(0);
                continue;
            }
        }

        if let Some((
            ref fkey,
            close_depth,
            start_line,
            ref mut cyc,
            ref mut cog,
            ref mut ldepth,
            ref mut max_l,
        )) = active_fn
        {
            if let Some(node) = raw.get_mut(fkey) {
                node.tokens.extend(tokenize(trimmed));
            }
            for tok in trimmed.split(|c: char| c.is_whitespace() || c == '(' || c == ')') {
                match tok {
                    "if" | "br_if" | "br_table" | "select" => {
                        *cyc = cyc.saturating_add(1);
                        *cog = cog.saturating_add(1 + u16::from(*ldepth));
                    }
                    "loop" => {
                        *cyc = cyc.saturating_add(1);
                        *ldepth = ldepth.saturating_add(1);
                        *cog = cog.saturating_add(1 + u16::from(*ldepth));
                        if *ldepth > *max_l {
                            *max_l = *ldepth;
                        }
                    }
                    "end" => {
                        *ldepth = ldepth.saturating_sub(1);
                    }
                    _ => {}
                }
            }
            // Match both `(call $foo)` and `call $foo`
            let tokens: Vec<&str> = trimmed
                .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
                .filter(|t| !t.is_empty())
                .collect();
            for win in tokens.windows(2) {
                if win[0] == "call" && is_wat_ident(win[1]) {
                    raw_calls.push((fkey.clone(), win[1].to_string()));
                }
            }
            paren_depth = (paren_depth + opens - closes).max(0);
            if paren_depth < close_depth {
                let loc = line_no.saturating_sub(start_line).saturating_add(1);
                if let Some(node) = raw.get_mut(fkey) {
                    node.complexity = FnComplexity {
                        cyclomatic: *cyc,
                        cognitive: *cog,
                        max_loop_depth: *max_l,
                        loc,
                    };
                }
                active_fn = None;
            }
            continue;
        }

        paren_depth = (paren_depth + opens - closes).max(0);
    }

    if let Some((fkey, _, _, cyc, cog, _, max_l)) = active_fn {
        if let Some(node) = raw.get_mut(&fkey) {
            node.complexity = FnComplexity {
                cyclomatic: cyc,
                cognitive: cog,
                max_loop_depth: max_l,
                loc: 1,
            };
        }
    }

    // Strictly resolve WAT `(call $target)` only to functions declared in the same WAT file
    // (preserving the `(module, fqn)` hard invariant — zero bare cross-file collisions).
    for (caller, target) in raw_calls {
        if local_fns.contains(&target) && caller.2 != target {
            pending_calls.push((
                caller,
                ResolvedCall {
                    name: target,
                    qualifier: None,
                    same_file_only: true,
                    same_scope_only: false,
                    is_other_receiver: false,
                    is_super_call: false,
                    no_implicit_receiver: false,
                },
            ));
        }
    }
}

/// Pure in-memory, `wasm32-unknown-unknown`-safe WebAssembly (`.wit` + `.wat`) ingest.
pub fn ingest_wasm_files(files: &[(String, String)]) -> CodeGraph {
    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut pending_calls: Vec<(NodeKey, ResolvedCall)> = Vec::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_refs: Vec<(NodeKey, EdgeKind, String)> = Vec::new();

    for (raw_path, content) in files {
        let rel = raw_path.replace('\\', "/");
        let ext = Path::new(&rel)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("wit") => parse_wit_file(
                &rel,
                content,
                &mut raw,
                &mut pending_imports,
                &mut pending_refs,
            ),
            Some("wat") => parse_wat_file(
                &rel,
                content,
                &mut raw,
                &mut pending_calls,
                &mut pending_imports,
            ),
            _ => {}
        }
    }

    // Resolve WIT `use`/`import`/`export` references to declared WIT interfaces/worlds/types.
    let mut by_name: BTreeMap<String, Vec<NodeKey>> = BTreeMap::new();
    for key in raw.keys() {
        if matches!(key.1, NodeKind::Trait | NodeKind::Type | NodeKind::Module) {
            by_name.entry(key.2.clone()).or_default().push(key.clone());
        }
    }
    let mut extra_edges = Vec::new();
    for (src_key, kind, target_name) in pending_refs {
        if let Some(cands) = by_name.get(&target_name) {
            if let Some(target) = cands
                .iter()
                .find(|k| k.0 == src_key.0)
                .or_else(|| cands.first())
            {
                if target != &src_key {
                    extra_edges.push((src_key, kind, target.clone()));
                }
            }
        }
    }

    assemble_graph_with_resolution(raw, pending_calls, pending_imports, extra_edges, None)
}

/// Ingest all `.wit` and `.wat` files under `root` deterministically.
pub fn ingest_wasm_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let paths = collect_wasm_files(root)?;
    let mut files = Vec::with_capacity(paths.len());
    for abs in paths {
        let rel = abs
            .strip_prefix(root)
            .unwrap_or(&abs)
            .to_string_lossy()
            .replace('\\', "/");
        if let Ok(content) = std::fs::read_to_string(&abs) {
            files.push((rel, content));
        }
    }
    Ok(ingest_wasm_files(&files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingests_wit_component_model_and_wat_module_deterministically() {
        let files = vec![
            (
                "wit/types.wit".to_string(),
                r#"package aikit:codegraph@0.2.0;

interface graph-types {
  record node-info {
    id: u32,
    name: string,
  }
  resource store {
    constructor(capacity: u32);
    query: func(term: string) -> list<node-info>;
  }
}
"#
                .to_string(),
            ),
            (
                "wit/world.wit".to_string(),
                r#"package aikit:codegraph@0.2.0;

world analyzer {
  use graph-types.{node-info};
  import graph-types;
  export run: func(payload: list<u8>) -> string;
}
"#
                .to_string(),
            ),
            (
                "kernels/dot.wat".to_string(),
                r#"(module
  (import "env" "memory" (memory 1))
  (type $vec_sig (func (param i32 i32) (result f64)))
  (func $dot_kernel (param $n i32) (result i32)
    (loop $l
      (if (i32.gt_s (local.get $n) (i32.const 0))
        (then
          (call $accum_step)
        )
      )
    )
    (i32.const 0)
  )
  (func $accum_step
    nop
  )
)
"#
                .to_string(),
            ),
        ];

        let g1 = ingest_wasm_files(&files);
        let g2 = ingest_wasm_files(&files);
        assert_eq!(g1.node_count(), g2.node_count());
        assert_eq!(g1.edge_count(), g2.edge_count());

        let has_node = |kind: NodeKind, name: &str| {
            (0..g1.node_count() as u32).any(|id| g1.kind_of(id) == kind && g1.name_of(id) == name)
        };
        assert!(has_node(NodeKind::Module, "aikit:codegraph@0.2.0"));
        assert!(has_node(NodeKind::Trait, "graph-types"));
        assert!(has_node(NodeKind::Type, "analyzer"));
        assert!(has_node(NodeKind::Type, "node-info"));
        assert!(has_node(NodeKind::Type, "store"));
        assert!(has_node(NodeKind::Function, "query"));
        assert!(has_node(NodeKind::Function, "run"));
        assert!(has_node(NodeKind::Type, "$vec_sig"));
        assert!(has_node(NodeKind::Function, "$dot_kernel"));
        assert!(has_node(NodeKind::Function, "$accum_step"));

        // Verify WIT `world analyzer` imports `interface graph-types`
        let has_edge = |src_name: &str, kind: EdgeKind, dst_name: &str| {
            g1.edges.iter().any(|e| {
                g1.name_of(e.src) == src_name
                    && e.kind == kind as u32
                    && g1.name_of(e.dst) == dst_name
            })
        };
        assert!(
            has_edge("analyzer", EdgeKind::Imports, "graph-types"),
            "WIT world must link import edge to interface graph-types"
        );
        assert!(
            has_edge("$dot_kernel", EdgeKind::Calls, "$accum_step"),
            "WAT function $dot_kernel must link call edge to $accum_step"
        );
        let dot_id = (0..g1.node_count() as u32)
            .find(|&id| g1.name_of(id) == "$dot_kernel")
            .unwrap();
        assert!(g1.complexity_of(dot_id).max_loop_depth >= 1);
        assert!(g1.complexity_of(dot_id).cyclomatic >= 3);
    }
}
