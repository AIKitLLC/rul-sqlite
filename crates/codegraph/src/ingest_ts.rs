//! TypeScript ingest — issue #108 P4a.
//!
//! A second ingest FRONTEND for the code graph, mirroring the
//! Rust frontend's schema and rules exactly, over `.ts` /
//! `.tsx` sources:
//!
//! - per file, a file node;
//! - `function name(…)` and `const name = (…) =>` /
//!   `const name = function` → function nodes;
//! - `class` / `interface` / `type` / `enum` declarations →
//!   type nodes;
//! - `import { a, b } from "…"` / `import name from "…"` →
//!   imports edges from the file node to the node named by
//!   each imported binding (when it resolves);
//! - `class A extends B` / `class A implements B` → inherits
//!   edges A→B (B resolved among type nodes);
//! - call-shaped identifiers inside a function body → calls
//!   edges, resolved exactly like the Rust path (same-file
//!   candidate wins, else lowest node id).
//!
//! HONESTY LABEL (same as the Rust frontend): extraction is
//! line/token based, NOT an AST; call and inheritance
//! resolution is **name-based** — a call to `foo()` links to
//! the node named `foo` by the rules above, with no type
//! checking, no scope analysis, and no re-export chasing.
//! Graph assembly (ids, dictionaries, edge resolution,
//! adjacency) is the shared [`crate::assemble_graph`], so a
//! TS graph is indistinguishable in shape from a Rust one and
//! every downstream metric/report applies unchanged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::{assemble_graph, tokenize, CodeGraph, EdgeKind, NodeKey, NodeKind, RawNode};

/// Collect `.ts` / `.tsx` files under `root`, recursively, in
/// sorted order. `node_modules`, `target` and hidden
/// directories are skipped.
fn collect_ts_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<_, _>>()?;
        entries.sort();
        for p in entries {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            if p.is_dir() {
                if name != "node_modules" && name != "target" && !name.starts_with('.') {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|e| e == "ts" || e == "tsx") {
                files.push(p);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Words that look call-shaped but are not calls in TS.
const NOT_CALLS: &[&str] = &[
    "if",
    "while",
    "for",
    "switch",
    "catch",
    "return",
    "function",
    "typeof",
    "instanceof",
    "new",
    "delete",
    "void",
    "in",
    "of",
    "await",
    "yield",
    "throw",
    "case",
    "super",
    "this",
    "console",
    "require",
    "parseInt",
    "parseFloat",
    "isNaN",
    "isFinite",
    "String",
    "Number",
    "Boolean",
    "Array",
    "Object",
    "Promise",
    "Error",
    "Date",
    "Math",
    "JSON",
    "Set",
    "Map",
];

/// Identifiers used as calls on a line: `name(` or `.name(`,
/// excluding TS keywords / control flow / common globals.
fn ts_call_names(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' || bytes[i] == b'$' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let word = &line[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' && !NOT_CALLS.contains(&word) {
                out.push(word.to_string());
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The identifier following the first occurrence of `kw` as a
/// whole word on the line.
fn ident_after_kw(line: &str, kw: &str) -> Option<String> {
    let words: Vec<&str> = line
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w) in words.iter().enumerate() {
        if *w == kw {
            return words.get(i + 1).map(|s| s.to_string());
        }
    }
    None
}

/// Parse an `import` line into imported binding names.
/// Handles `import { a, b as c } from` (the graph name is the
/// ORIGINAL `a` — the node in the exporting file) and
/// `import name from`; namespace and side-effect imports yield
/// no bindings.
fn import_bindings(trimmed: &str) -> Vec<String> {
    let rest = trimmed.strip_prefix("import ").unwrap_or("").trim();
    if rest.starts_with('{') {
        let inner = rest.trim_start_matches('{');
        let inner = inner.split('}').next().unwrap_or("");
        return inner
            .split(',')
            .map(|part| {
                let p = part.trim();
                p.split(" as ").next().unwrap_or(p).trim().to_string()
            })
            .filter(|s| !s.is_empty())
            .collect();
    }
    if rest.starts_with('*') || rest.starts_with('"') || rest.starts_with('\'') {
        return Vec::new();
    }
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    if name.is_empty() {
        Vec::new()
    } else {
        vec![name]
    }
}

/// Ingest a directory tree of TypeScript sources into a
/// [`CodeGraph`]. See the module docs for the extraction
/// contract and its honesty label.
pub fn ingest_ts_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let files = collect_ts_files(root)?;
    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut pending_calls: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    // (src type key, parent NAME) — resolved to keys below,
    // among type nodes, same-file first then lowest key order.
    let mut pending_extends: Vec<(NodeKey, String)> = Vec::new();

    let ensure = |raw: &mut BTreeMap<NodeKey, RawNode>, key: NodeKey| {
        raw.entry(key).or_insert_with(|| RawNode {
            tokens: Vec::new(),
            line: 0,
        });
    };

    for file in &files {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(file)?;
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone());
        ensure(&mut raw, file_key.clone());

        let mut depth: i64 = 0;
        let mut stack: Vec<(NodeKey, i64)> = Vec::new();
        let mut pending_doc: Vec<String> = Vec::new();
        let mut in_block_comment = false;

        for (line_idx, line) in text.lines().enumerate() {
            let line_no = (line_idx + 1) as u32;
            let trimmed = line.trim();
            // --- comments: `//` lines and `/* ... */` blocks
            // feed the NEXT declared node's tokens (the TS
            // analogue of the Rust path's `///` handling).
            if in_block_comment {
                if let Some(end) = trimmed.find("*/") {
                    pending_doc.extend(tokenize(&trimmed[..end]));
                    in_block_comment = false;
                } else {
                    pending_doc.extend(tokenize(trimmed));
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("/*") {
                if let Some(end) = rest.find("*/") {
                    pending_doc.extend(tokenize(&rest[..end]));
                } else {
                    pending_doc.extend(tokenize(rest));
                    in_block_comment = true;
                }
                continue;
            }
            if let Some(doc) = trimmed.strip_prefix("//") {
                pending_doc.extend(tokenize(doc));
                continue;
            }

            let opens = line.matches('{').count() as i64;
            let closes = line.matches('}').count() as i64;

            // --- imports
            if trimmed.starts_with("import ") {
                for name in import_bindings(trimmed) {
                    pending_imports.push((file_key.clone(), name));
                }
            }

            // --- declarations
            let mut declared: Option<NodeKey> = None;
            if let Some(name) = ident_after_kw(trimmed, "function") {
                declared = Some((rel.clone(), NodeKind::Function, name));
            } else if let Some(name) = ident_after_kw(trimmed, "class") {
                declared = Some((rel.clone(), NodeKind::Type, name));
            } else if let Some(name) = ident_after_kw(trimmed, "interface") {
                declared = Some((rel.clone(), NodeKind::Type, name));
            } else if let Some(name) = ident_after_kw(trimmed, "enum") {
                declared = Some((rel.clone(), NodeKind::Type, name));
            } else if (trimmed.starts_with("type ") || trimmed.contains(" type "))
                && trimmed.contains('=')
            {
                if let Some(name) = ident_after_kw(trimmed, "type") {
                    declared = Some((rel.clone(), NodeKind::Type, name));
                }
            }
            if declared.is_none()
                && (trimmed.starts_with("const ")
                    || trimmed.starts_with("export const ")
                    || trimmed.starts_with("let ")
                    || trimmed.starts_with("export let "))
                && (trimmed.contains("=>") || trimmed.contains("= function"))
            {
                // const name = (...) => / const name = function
                if let Some(eq) = trimmed.find('=') {
                    let lhs = trimmed[..eq].trim();
                    let name = lhs.rsplit(|c: char| c.is_whitespace()).next().unwrap_or("");
                    let name = name.split(':').next().unwrap_or(name).trim();
                    if !name.is_empty()
                        && name
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_alphabetic() || c == '_')
                    {
                        declared = Some((rel.clone(), NodeKind::Function, name.to_string()));
                    }
                }
            }

            // --- extends / implements on a type line
            if declared.as_ref().is_some_and(|k| k.1 == NodeKind::Type) {
                for kw in ["extends", "implements"] {
                    if let Some(parent) = ident_after_kw(trimmed, kw) {
                        if let Some(src) = declared.clone() {
                            pending_extends.push((src, parent));
                        }
                    }
                }
            }

            if let Some(key) = declared.clone() {
                ensure(&mut raw, key.clone());
                if let Some(node) = raw.get_mut(&key) {
                    if node.line == 0 {
                        node.line = line_no;
                    }
                    node.tokens.append(&mut pending_doc);
                    node.tokens.extend(tokenize(&key.2));
                }
                if opens > closes {
                    stack.push((key, depth + opens - closes));
                }
            } else {
                pending_doc.clear();
            }

            // --- calls inside the innermost function context
            let current_fn = stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Function)
                .map(|(k, _)| k.clone());
            if let Some(caller) = current_fn.clone() {
                for callee in ts_call_names(trimmed) {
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

            depth += opens - closes;
            while let Some((_, close_depth)) = stack.last() {
                if depth < *close_depth {
                    stack.pop();
                } else {
                    break;
                }
            }
        }
    }

    // Resolve extends/implements: parent among TYPE nodes,
    // same-file candidate wins, else the lowest key in sorted
    // order (raw is a BTreeMap — iteration is key order).
    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();
    for (src, parent) in &pending_extends {
        let cands: Vec<&NodeKey> = raw
            .keys()
            .filter(|k| k.1 == NodeKind::Type && k.2 == *parent)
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

    Ok(assemble_graph(
        raw,
        pending_calls,
        pending_imports,
        extra_edges,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_report, EdgeKind, NodeKind};
    use std::fs;

    fn write_ts_fixture(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rulite-codegraph-ts-fixture-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("a.ts"),
            r#"
// Greets the world.
export function greetWorld(): string {
    return formatGreeting();
}

export function formatGreeting(): string {
    return "hi";
}

export class Greeter extends BaseGreeter implements Speaker {
    speak(): string {
        return greetWorld();
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("b.ts"),
            r#"
import { greetWorld } from "./a";

export class BaseGreeter {
    baseHello(): string {
        return "base";
    }
}

export interface Speaker {
    speak(): string;
}

export const runAll = (): string => {
    return greetWorld();
};
"#,
        )
        .unwrap();
        dir
    }

    fn has_edge(g: &CodeGraph, src_name: &str, kind: EdgeKind, dst_name: &str) -> bool {
        g.edges.iter().any(|e| {
            g.name_of(e.src) == src_name && e.kind == kind as u32 && g.name_of(e.dst) == dst_name
        })
    }

    #[test]
    fn ts_fixture_nodes_and_edges() {
        let dir = write_ts_fixture("basic");
        let g = ingest_ts_dir(&dir).unwrap();

        assert!(g.node_count() > 0);
        let names: Vec<&str> = (0..g.node_count() as u32).map(|i| g.name_of(i)).collect();
        for want in [
            "greetWorld",
            "formatGreeting",
            "Greeter",
            "BaseGreeter",
            "Speaker",
            "runAll",
        ] {
            assert!(names.contains(&want), "missing node {want}: {names:?}");
        }
        let greeter = (0..g.node_count() as u32)
            .find(|&i| g.name_of(i) == "Greeter")
            .unwrap();
        assert_eq!(g.kind_of(greeter), NodeKind::Type);

        assert!(
            has_edge(&g, "greetWorld", EdgeKind::Calls, "formatGreeting"),
            "call edge"
        );
        assert!(
            has_edge(&g, "Greeter", EdgeKind::Inherits, "BaseGreeter"),
            "extends edge"
        );
        assert!(
            has_edge(&g, "Greeter", EdgeKind::Inherits, "Speaker"),
            "implements edge"
        );
        assert!(
            has_edge(&g, "b.ts", EdgeKind::Imports, "greetWorld"),
            "import edge"
        );
        assert!(
            has_edge(&g, "runAll", EdgeKind::Calls, "greetWorld"),
            "arrow fn call edge"
        );

        // The shared assembly gives the graph the full report
        // machinery: a report builds and is deterministic.
        let r1 = build_report(&g).to_json();
        let g2 = ingest_ts_dir(&dir).unwrap();
        let r2 = build_report(&g2).to_json();
        assert_eq!(r1, r2, "TS ingest must be deterministic");
        let _ = fs::remove_dir_all(&dir);
    }
}
