//! Precision Rust ingestion frontend for [`crate::CodeGraph`].
//!
//! Pure-Rust, zero-`unsafe`, WASM-safe, deterministic lexical scanner that:
//! - strips line comments (`//`), nested block comments (`/* /* */ */`),
//!   normal/byte/C strings (`"..."`, `b"..."`, `c"..."`), raw strings
//!   (`r#"..."#`, `br#"..."#`, `cr#"..."#`), and char/byte literals (`'{'`,
//!   `b'}'`) while preserving lifetimes (`'a`, `'static`) and exact 1-based
//!   line numbers;
//! - captures doc comments (`///`, `//!`) per line for semantic embeddings;
//! - excludes inline `#[cfg(test)]` blocks so test fixtures and test-only
//!   cycles never pollute production architecture metrics or smell reports;
//! - resolves `#[path = "..."]` module includes to explicit file-to-file
//!   `EdgeKind::Imports` edges;
//! - parses multi-line grouped `use foo::{A, B as C, sub::{D, self}};`
//!   declarations;
//! - resolves cross-file `impl<T> Trait<T> for Type<T>` edges (`EdgeKind::Inherits`);
//! - distinguishes bare calls, `self.method()`, non-`self` method calls, and
//!   path-qualified calls (`Prefix::func()`), rejecting ubiquitous stdlib/external
//!   calls and ambiguous cross-crate fallbacks, and enforcing workspace
//!   `Cargo.toml` crate-dependency boundaries when manifests are present.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::arcade::module_of_path;
use crate::complexity::{CStyleFnTracker, LangFlavor};
use crate::lexical::{is_ident, leading_ident, param_list, split_top_level, Binding, BraceScopes};
use crate::{
    assemble_graph_from_parts, assemble_graph_with_resolution, embed_tokens_into, tokenize,
    CallTarget, CodeGraph, EdgeKind, FnComplexity, NodeKey, NodeKind, RawNode, ResolutionContext,
    ResolvedCall, UnitNode, EMBED_DIM,
};

/// Result of lexically sanitizing one Rust source file.
pub(crate) struct SanitizedRust {
    /// Source with comments, string literals, and char literals replaced by spaces.
    /// Line count and `\n` positions match the original source 1-for-1.
    pub(crate) code: String,
    /// Doc comment tokens (`///` / `//!`) captured on each 0-based line.
    pub(crate) doc_tokens: Vec<Vec<String>>,
    /// Raw `#[path = "..."]` attribute targets captured on each 0-based line.
    pub(crate) path_attrs: Vec<Option<String>>,
}

/// Strip Rust comments, string literals (including raw/byte/C strings), and
/// char/byte literals while preserving exact newlines, lifetimes, and doc tokens.
pub(crate) fn sanitize_rust_source(src: &str) -> SanitizedRust {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let line_count = bytes.iter().filter(|&&b| b == b'\n').count() + 1;
    let mut out = vec![b' '; len];
    let mut doc_tokens: Vec<Vec<String>> = vec![Vec::new(); line_count];
    let mut path_attrs: Vec<Option<String>> = vec![None; line_count];

    // Pre-scan raw lines for doc comments and `#[path = "..."]` attributes.
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        if let Some(doc) = trimmed
            .strip_prefix("///")
            .or_else(|| trimmed.strip_prefix("//!"))
        {
            if !doc.starts_with('/') && idx < doc_tokens.len() {
                doc_tokens[idx] = tokenize(doc);
            }
        }
        if let Some(target) = extract_path_attr(trimmed) {
            if idx < path_attrs.len() {
                path_attrs[idx] = Some(target);
            }
        }
    }

    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            out[i] = b'\n';
            i += 1;
            continue;
        }
        // Line comment: `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment: `/* ... /* ... */ ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    out[i] = b'\n';
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw strings: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`
        if let Some((content_start, hashes)) = match_raw_string_start(bytes, i) {
            let mut j = content_start;
            while j < len {
                if bytes[j] == b'\n' {
                    out[j] = b'\n';
                    j += 1;
                } else if bytes[j] == b'"' && j + hashes < len {
                    let mut all_hash = true;
                    for k in 1..=hashes {
                        if bytes[j + k] != b'#' {
                            all_hash = false;
                            break;
                        }
                    }
                    if all_hash {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                } else {
                    j += 1;
                }
            }
            i = j;
            continue;
        }
        // Normal / byte / C string: `"..."`, `b"..."`, `c"..."`
        let is_prefixed_str = (b == b'b' || b == b'c')
            && i + 1 < len
            && bytes[i + 1] == b'"'
            && (i == 0 || !is_ident_char(bytes[i - 1]));
        if b == b'"' || is_prefixed_str {
            let mut j = if is_prefixed_str { i + 2 } else { i + 1 };
            while j < len {
                if bytes[j] == b'\n' {
                    out[j] = b'\n';
                    j += 1;
                } else if bytes[j] == b'\\' {
                    if j + 1 < len && bytes[j + 1] == b'\n' {
                        out[j + 1] = b'\n';
                    }
                    j = (j + 2).min(len);
                } else if bytes[j] == b'"' {
                    j += 1;
                    break;
                } else {
                    j += 1;
                }
            }
            i = j;
            continue;
        }
        // Char or byte literal: `'a'`, `'\''`, `'\u{1234}'`, `b'{'` — NOT lifetimes `'a`!
        let is_byte_char = b == b'b'
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && (i == 0 || !is_ident_char(bytes[i - 1]));
        if b == b'\'' || is_byte_char {
            let quote_pos = if is_byte_char { i + 1 } else { i };
            if let Some(end_pos) = match_char_literal_end(bytes, quote_pos) {
                i = end_pos;
                continue;
            }
        }

        out[i] = b;
        i += 1;
    }

    // Because we only copied ASCII/UTF-8 bytes from `src` or replaced full valid
    // comments/strings/char-literals with ASCII spaces (never splitting a multi-byte
    // UTF-8 sequence), `out` is always valid UTF-8.
    let code = String::from_utf8(out).unwrap_or_else(|_| src.to_string());
    SanitizedRust {
        code,
        doc_tokens,
        path_attrs,
    }
}

#[inline]
fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn match_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    if i > 0 && is_ident_char(bytes[i - 1]) {
        return None;
    }
    let r_pos = if bytes[i] == b'r' {
        i
    } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
        i + 1
    } else {
        return None;
    };
    let mut j = r_pos + 1;
    let mut hashes = 0usize;
    while j < len && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j < len && bytes[j] == b'"' {
        Some((j + 1, hashes))
    } else {
        None
    }
}

fn match_char_literal_end(bytes: &[u8], quote_pos: usize) -> Option<usize> {
    let len = bytes.len();
    if quote_pos + 2 >= len || bytes[quote_pos] != b'\'' {
        return None;
    }
    let next = bytes[quote_pos + 1];
    if next == b'\'' || next == b'\n' || next == b'\r' {
        return None;
    }
    if next == b'\\' {
        // Escaped char literal: `\n`, `\'`, `\\`, `\x7f`, `\u{...}` (bounded scan).
        let mut j = quote_pos + 2;
        if j >= len {
            return None;
        }
        if bytes[j] == b'u' && j + 1 < len && bytes[j + 1] == b'{' {
            j += 2;
            let limit = (j + 10).min(len);
            while j < limit && bytes[j] != b'}' {
                j += 1;
            }
            if j < len && bytes[j] == b'}' && j + 1 < len && bytes[j + 1] == b'\'' {
                return Some(j + 2);
            }
            return None;
        }
        if bytes[j] == b'x' {
            if j + 3 < len && bytes[j + 3] == b'\'' {
                return Some(j + 4);
            }
            return None;
        }
        if j + 1 < len && bytes[j + 1] == b'\'' {
            return Some(j + 2);
        }
        return None;
    }
    // Single scalar UTF-8 character followed immediately by closing `'`.
    let char_len = if next < 0x80 {
        1
    } else if next & 0xE0 == 0xC0 {
        2
    } else if next & 0xF0 == 0xE0 {
        3
    } else if next & 0xF8 == 0xF0 {
        4
    } else {
        return None;
    };
    let close = quote_pos + 1 + char_len;
    if close < len && bytes[close] == b'\'' {
        Some(close + 1)
    } else {
        None
    }
}

fn extract_path_attr(trimmed: &str) -> Option<String> {
    if !trimmed.starts_with("#[") {
        return None;
    }
    let inner = trimmed.strip_prefix("#[")?.trim_start();
    let rest = inner.strip_prefix("path")?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let target = &rest[..end];
    if target.is_empty() {
        None
    } else {
        Some(target.to_string())
    }
}

fn normalize_relative_path(from_file: &str, rel_target: &str) -> String {
    let mut parts: Vec<&str> = from_file.split('/').collect();
    // Drop filename to get parent directory.
    parts.pop();
    let normalized = rel_target.replace('\\', "/");
    for seg in normalized.split('/') {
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

/// Workspace dependency metadata parsed from `Cargo.toml` manifests under `root`.
#[derive(Clone, Debug, Default)]
pub(crate) struct CargoWorkspaceDeps {
    /// module name (as returned by `module_of_path`) -> allowed direct dependency modules.
    pub(crate) allowed_deps: BTreeMap<String, BTreeSet<String>>,
    /// Rust crate identifier (e.g. `rulite_columns`) -> module name (e.g. `columns`).
    pub(crate) crate_ident_to_module: BTreeMap<String, String>,
}

/// Scan `Cargo.toml` files under `root` to build the workspace crate DAG.
pub(crate) fn discover_cargo_workspace_deps(root: &Path) -> CargoWorkspaceDeps {
    // Best effort: the `.rs` walk over the same tree already reported any IO error.
    let manifests = crate::walk_files(
        root,
        |d| d == "target" || d == "vendor",
        |p| p.file_name().is_some_and(|n| n == "Cargo.toml"),
    )
    .unwrap_or_default();

    let mut result = CargoWorkspaceDeps::default();
    let mut raw_entries: Vec<(String, String, String)> = Vec::new();
    for mf in &manifests {
        let Ok(text) = std::fs::read_to_string(mf) else {
            continue;
        };
        let rel = mf
            .strip_prefix(root)
            .unwrap_or(mf)
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "Cargo.toml" {
            continue;
        }
        let module = module_of_path(&rel);
        if module.is_empty() {
            continue;
        }
        result.allowed_deps.entry(module.clone()).or_default();
        if let Some(pkg_name) = parse_cargo_package_name(&text) {
            result
                .crate_ident_to_module
                .insert(pkg_name.replace('-', "_"), module.clone());
        }
        raw_entries.push((rel, module, text));
    }

    let ws_root_manifest = if root.join("Cargo.toml").is_file() {
        Some(root.join("Cargo.toml"))
    } else {
        root.parent()
            .map(|p| p.join("Cargo.toml"))
            .filter(|p| p.is_file())
    };
    let ws_path_deps: BTreeMap<String, String> = ws_root_manifest
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|txt| {
            let ws_dir = ws_root_manifest.as_deref().and_then(Path::parent);
            parse_workspace_path_deps(&txt)
                .into_iter()
                .filter_map(|(name, rel_path)| {
                    let full = ws_dir?.join(&rel_path);
                    let rel_to_root = full.strip_prefix(root).ok()?;
                    let target = module_of_path(&format!(
                        "{}/src/lib.rs",
                        rel_to_root.to_string_lossy().replace('\\', "/")
                    ));
                    (!target.is_empty()).then_some((name, target))
                })
                .collect()
        })
        .unwrap_or_default();

    for (rel, module, text) in &raw_entries {
        let mut deps = BTreeSet::new();
        for dep_path in parse_cargo_path_deps(text) {
            let resolved = normalize_relative_path(rel, &dep_path);
            let target_mod = module_of_path(&format!("{resolved}/src/lib.rs"));
            if !target_mod.is_empty() && target_mod != *module {
                deps.insert(target_mod);
            }
        }
        for dep_name in parse_cargo_workspace_dep_names(text) {
            if let Some(target_mod) = ws_path_deps.get(&dep_name) {
                if target_mod != module {
                    deps.insert(target_mod.clone());
                }
            }
        }
        result
            .allowed_deps
            .entry(module.clone())
            .or_default()
            .extend(deps);
    }

    result
}

fn parse_cargo_package_name(toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = trimmed.strip_prefix("name") {
                let rest = rest.trim_start();
                if let Some(rest) = rest.strip_prefix('=') {
                    let rest = rest.trim().trim_matches('"');
                    if !rest.is_empty() {
                        return Some(rest.to_string());
                    }
                }
            }
        }
    }
    None
}

fn parse_cargo_path_deps(toml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_deps = false;
    for line in toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            in_deps = trimmed.contains("dependencies");
            continue;
        }
        if !in_deps {
            continue;
        }
        if let Some(idx) = trimmed.find("path") {
            let after = trimmed[idx + 4..].trim_start();
            if let Some(after) = after.strip_prefix('=') {
                let after = after.trim_start();
                if let Some(after) = after.strip_prefix('"') {
                    if let Some(end) = after.find('"') {
                        let p = &after[..end];
                        if !p.is_empty() {
                            out.push(p.to_string());
                        }
                    }
                }
            }
        }
    }
    out
}

fn parse_workspace_path_deps(toml: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut in_ws_deps = false;
    for line in toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            in_ws_deps = trimmed == "[workspace.dependencies]";
            continue;
        }
        if !in_ws_deps {
            continue;
        }
        let Some((name, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if let Some(idx) = rhs.find("path") {
            let after = rhs[idx + 4..].trim_start();
            if let Some(after) = after.strip_prefix('=') {
                let after = after.trim_start();
                if let Some(after) = after.strip_prefix('"') {
                    if let Some(end) = after.find('"') {
                        let p = &after[..end];
                        if !name.is_empty() && !p.is_empty() {
                            out.insert(name.to_string(), p.to_string());
                        }
                    }
                }
            }
        }
    }
    out
}

fn parse_cargo_workspace_dep_names(toml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_deps = false;
    for line in toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            in_deps = trimmed.contains("dependencies");
            continue;
        }
        if !in_deps {
            continue;
        }
        let Some((name, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        if let Some(idx) = rhs.find("workspace") {
            let after = rhs[idx + 9..].trim_start();
            if after
                .strip_prefix('=')
                .is_some_and(|rest| rest.trim_start().starts_with("true"))
            {
                let name = name.trim();
                if !name.is_empty() {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

/// First identifier after any of `keywords` at a word boundary on the line.
fn ident_after(line: &str, keywords: &[&str]) -> Option<String> {
    let words: Vec<&str> = line
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w) in words.iter().enumerate() {
        if keywords.contains(w) {
            return words.get(i + 1).map(|s| s.to_string());
        }
    }
    None
}

fn is_cfg_test_attr(trimmed: &str) -> bool {
    if !trimmed.starts_with("#[") {
        return false;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("cfg(test)") || compact.contains("cfg(all(test,")
}

/// Parse `use ...;` (single-line or accumulated multi-line) into
/// `(optional_crate_or_mod_prefix, imported_symbol_names)`. Several statements
/// may share the line: `use a::{B, C}; use d::E;`.
fn parse_use_statement(stmt: &str) -> Vec<(Option<String>, String)> {
    let mut out = Vec::new();
    for part in stmt.split(';') {
        if let Some(tree) = strip_vis_prefix(part.trim()).strip_prefix("use ") {
            expand_use_tree("", tree, &mut out);
        }
    }
    out
}

fn expand_use_tree(prefix: &str, tree: &str, out: &mut Vec<(Option<String>, String)>) {
    let tree = tree.trim();
    if tree.is_empty() || tree == "*" {
        return;
    }
    if let Some(open) = tree.find('{') {
        if let Some(close) = tree.rfind('}').filter(|&close| close > open) {
            let head = tree[..open].trim().trim_end_matches("::");
            let combined = if prefix.is_empty() {
                head.to_string()
            } else if head.is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix}::{head}")
            };
            let inner = &tree[open + 1..close];
            for item in split_top_level_commas(inner) {
                expand_use_tree(&combined, item, out);
            }
            return;
        }
    }
    // Strip `as Alias` — keep the original target symbol name.
    let target = tree.split(" as ").next().unwrap_or(tree).trim();
    if target.is_empty() || target == "*" {
        return;
    }
    let full = if target == "self" {
        prefix.to_string()
    } else if prefix.is_empty() {
        target.to_string()
    } else {
        format!("{prefix}::{target}")
    };
    let segs: Vec<&str> = full.split("::").filter(|s| !s.is_empty()).collect();
    if let Some(&last) = segs.last() {
        if last != "*" && last != "self" && last != "super" && last != "crate" {
            let root_hint = segs
                .first()
                .copied()
                .filter(|&s| s != "crate" && s != "self" && s != "super")
                .map(str::to_string);
            out.push((root_hint, last.to_string()));
        }
    }
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() {
        parts.push(&s[start..]);
    }
    parts
}

/// Extract `(trait_name, type_name)` from `impl<...> Trait<...> for Type<...>`.
fn parse_impl_trait_for(trimmed: &str) -> Option<(String, String)> {
    if !(trimmed.starts_with("impl") || trimmed.starts_with("unsafe impl")) {
        return None;
    }
    // Strip leading `unsafe`, `impl`, and generic parameters `<...>`.
    let mut rest = trimmed
        .trim_start_matches("unsafe")
        .trim_start()
        .strip_prefix("impl")?;
    if !rest.starts_with(|c: char| c.is_whitespace() || c == '<') {
        return None;
    }
    rest = rest.trim_start();
    let rest = strip_leading_angle_group(rest).trim_start();
    // Split on top-level ` for ` (outside `<...>`).
    let for_idx = find_top_level_for(rest)?;
    let trait_part = rest[..for_idx].trim();
    let type_part = rest[for_idx + 5..].trim();

    let trait_name = last_path_ident(strip_trailing_generics(trait_part))?;
    let type_head = type_part
        .split(['{', ';', ' '])
        .next()
        .unwrap_or(type_part)
        .trim();
    let type_name = last_path_ident(strip_trailing_generics(type_head))?;
    Some((trait_name, type_name))
}

/// Extract canonical enclosing scope from an `impl` header (#314 Phase 2):
/// - `impl<...> Trait for Type` -> `"Type::Trait"`
/// - `impl<...> Type<...>` -> `"Type"`
fn parse_impl_scope(trimmed: &str) -> Option<String> {
    if let Some((trait_name, type_name)) = parse_impl_trait_for(trimmed) {
        return Some(format!("{type_name}::{trait_name}"));
    }
    let mut rest = trimmed
        .trim_start_matches("unsafe")
        .trim_start()
        .strip_prefix("impl")?;
    if !rest.starts_with(|c: char| c.is_whitespace() || c == '<') {
        return None;
    }
    rest = rest.trim_start();
    let rest = strip_leading_angle_group(rest).trim_start();
    let type_head = rest.split(['{', ';', ' ']).next().unwrap_or(rest).trim();
    last_path_ident(strip_trailing_generics(type_head))
}

fn strip_leading_angle_group(s: &str) -> &str {
    if !s.starts_with('<') {
        return s;
    }
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return &s[idx + 1..];
                }
            }
            _ => {}
        }
    }
    s
}

fn strip_trailing_generics(s: &str) -> &str {
    s.split('<').next().unwrap_or(s).trim()
}

fn find_top_level_for(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i + 5 <= bytes.len() {
        match bytes[i] {
            b'<' => depth += 1,
            b'>' => depth = depth.saturating_sub(1),
            b' ' if depth == 0 && &bytes[i..i + 5] == b" for " => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn last_path_ident(s: &str) -> Option<String> {
    let seg = s.rsplit("::").next()?.trim();
    let ident: String = seg
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if ident.is_empty() {
        None
    } else {
        Some(ident)
    }
}

/// Ubiquitous Rust stdlib / external crate path roots that must never bind to
/// local workspace functions (e.g. `File::open`, `Vec::new`, `lz4_flex::compress`).
const RUST_EXTERNAL_PREFIXES: &[&str] = &[
    "std",
    "core",
    "alloc",
    "Vec",
    "String",
    "Box",
    "Arc",
    "Rc",
    "Cell",
    "RefCell",
    "Mutex",
    "RwLock",
    "OnceLock",
    "Option",
    "Result",
    "HashMap",
    "HashSet",
    "BTreeMap",
    "BTreeSet",
    "VecDeque",
    "BinaryHeap",
    "Path",
    "PathBuf",
    "File",
    "OpenOptions",
    "BufReader",
    "BufWriter",
    "Cursor",
    "Error",
    "Duration",
    "Instant",
    "SystemTime",
    "Command",
    "Cow",
    "Pin",
    "PhantomData",
    "Ordering",
    "NonZeroUsize",
    "AtomicUsize",
    "AtomicU64",
    "AtomicBool",
    "f32",
    "f64",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
    "isize",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
    "bool",
    "char",
    "str",
    "mem",
    "ptr",
    "slice",
    "cmp",
    "fmt",
    "fs",
    "io",
    "env",
    "path",
    "sync",
    "thread",
    "time",
    "collections",
    "iter",
    "ops",
    "convert",
    "hash",
    "marker",
    "num",
    "process",
    "ffi",
    "os",
    "net",
    "lz4_flex",
    "serde",
    "serde_json",
    "rul",
    "oxc_parser",
    "oxc_allocator",
    "oxc_span",
    "oxc_ast",
    "sqlparser",
    "rusqlite",
    "parquet",
    "arrow",
    "twox_hash",
    "zerocopy",
];

/// Ubiquitous Rust stdlib method names that must NOT resolve via `.method()`
/// unless called on `self.` for a same-file definition.
const RUST_STDLIB_METHODS: &[&str] = &[
    "len",
    "is_empty",
    "push",
    "pop",
    "get",
    "get_mut",
    "set",
    "insert",
    "remove",
    "contains",
    "contains_key",
    "clear",
    "extend",
    "append",
    "retain",
    "drain",
    "truncate",
    "reserve",
    "with_capacity",
    "capacity",
    "resize",
    "iter",
    "iter_mut",
    "into_iter",
    "next",
    "peek",
    "map",
    "filter",
    "filter_map",
    "flat_map",
    "fold",
    "try_fold",
    "collect",
    "any",
    "all",
    "find",
    "position",
    "enumerate",
    "zip",
    "take",
    "skip",
    "copied",
    "cloned",
    "rev",
    "sum",
    "count",
    "min",
    "max",
    "min_by",
    "max_by",
    "sort",
    "sort_by",
    "sort_by_key",
    "sort_unstable",
    "sort_unstable_by",
    "dedup",
    "chunks",
    "chunks_exact",
    "windows",
    "split",
    "rsplit",
    "split_once",
    "rsplit_once",
    "lines",
    "bytes",
    "chars",
    "char_indices",
    "trim",
    "trim_start",
    "trim_end",
    "starts_with",
    "ends_with",
    "strip_prefix",
    "strip_suffix",
    "replace",
    "to_string",
    "to_owned",
    "to_vec",
    "as_str",
    "as_bytes",
    "as_slice",
    "as_ref",
    "as_mut",
    "as_ptr",
    "into",
    "from",
    "clone",
    "default",
    "unwrap",
    "unwrap_or",
    "unwrap_or_else",
    "unwrap_or_default",
    "expect",
    "ok",
    "err",
    "is_some",
    "is_none",
    "is_ok",
    "is_err",
    "map_err",
    "and_then",
    "or_else",
    "ok_or",
    "ok_or_else",
    "transpose",
    "flatten",
    "join",
    "push_str",
    "read",
    "read_exact",
    "read_to_end",
    "read_to_string",
    "write",
    "write_all",
    "flush",
    "seek",
    "open",
    "create",
    "exists",
    "is_file",
    "is_dir",
    "parent",
    "file_name",
    "extension",
    "to_path_buf",
    "display",
    "fmt",
    "eq",
    "ne",
    "cmp",
    "partial_cmp",
    "total_cmp",
    "hash",
    "lock",
    "try_lock",
    "borrow",
    "borrow_mut",
    "swap",
    "abs",
    "clamp",
    "sqrt",
    "powi",
    "powf",
    "floor",
    "ceil",
    "round",
    "trunc",
    "is_nan",
    "is_finite",
    "is_infinite",
    "to_bits",
    "from_bits",
    "to_le_bytes",
    "from_le_bytes",
    "to_be_bytes",
    "from_be_bytes",
    "wrapping_add",
    "saturating_add",
    "saturating_sub",
    "checked_add",
    "div_ceil",
    "rem_euclid",
    "leading_zeros",
    "trailing_zeros",
    "count_ones",
    "value",
    "values",
    "key",
    "keys",
    "entry",
    "or_insert",
    "or_default",
    "or_insert_with",
    "new",
    "spawn",
    "output",
    "status",
    "arg",
    "args",
    "env",
    "stdin",
    "stdout",
    "stderr",
    "wait",
    "kill",
];

const NOT_CALLS: &[&str] = &[
    "if",
    "while",
    "for",
    "match",
    "return",
    "sizeof",
    "vec",
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "println",
    "eprintln",
    "print",
    "eprint",
    "format",
    "panic",
    "write",
    "writeln",
    "some",
    "none",
    "ok",
    "err",
    "self",
    "super",
    "crate",
    "loop",
    "move",
    "fn",
    "let",
    "mut",
    "ref",
    "pub",
    "async",
    "await",
    "unsafe",
    "where",
    "type",
    "const",
    "static",
    "struct",
    "enum",
    "trait",
    "impl",
    "mod",
    "use",
    "extern",
];

/// Extract scope-aware call sites plus optional method-receiver identifier from one sanitized Rust line.
fn extract_rust_calls(line: &str) -> Vec<(Option<String>, ResolvedCall)> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &line[start..i];
            // Skip turbofish `::<...>` before `(`.
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j + 2 < bytes.len()
                && bytes[j] == b':'
                && bytes[j + 1] == b':'
                && bytes[j + 2] == b'<'
            {
                let mut depth = 0usize;
                let mut k = j + 2;
                while k < bytes.len() {
                    if bytes[k] == b'<' {
                        depth += 1;
                    } else if bytes[k] == b'>' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            j = k + 1;
                            break;
                        }
                    }
                    k += 1;
                }
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
            }
            if j >= bytes.len() || bytes[j] != b'(' {
                continue;
            }
            let lower = word.to_ascii_lowercase();
            if NOT_CALLS.contains(&lower.as_str()) {
                continue;
            }
            // Inspect immediately preceding punctuation (skipping spaces).
            let mut p = start;
            while p > 0 && bytes[p - 1] == b' ' {
                p -= 1;
            }
            if p > 0 && bytes[p - 1] == b'.' {
                // Method call: check whether receiver is `self`.
                let mut r = p - 1;
                while r > 0 && bytes[r - 1] == b' ' {
                    r -= 1;
                }
                let r_end = r;
                while r > 0 && is_ident_char(bytes[r - 1]) {
                    r -= 1;
                }
                let recv = &line[r..r_end];
                let is_self = recv == "self";
                if !is_self && RUST_STDLIB_METHODS.contains(&word) {
                    continue;
                }
                out.push((
                    Some(recv.to_string()),
                    ResolvedCall {
                        name: word.to_string(),
                        qualifier: None,
                        same_file_only: is_self && RUST_STDLIB_METHODS.contains(&word),
                        same_scope_only: is_self,
                        is_other_receiver: !is_self,
                        target: CallTarget::Any,
                    },
                ));
            } else if p >= 2 && bytes[p - 1] == b':' && bytes[p - 2] == b':' {
                // Path-qualified call: walk back to collect full `a::b::Type` prefix.
                let mut q = p - 2;
                let mut segs: Vec<&str> = Vec::new();
                loop {
                    while q > 0 && bytes[q - 1] == b' ' {
                        q -= 1;
                    }
                    let seg_end = q;
                    while q > 0 && is_ident_char(bytes[q - 1]) {
                        q -= 1;
                    }
                    if q < seg_end {
                        segs.push(&line[q..seg_end]);
                    } else {
                        break;
                    }
                    let mut prev = q;
                    while prev > 0 && bytes[prev - 1] == b' ' {
                        prev -= 1;
                    }
                    if prev >= 2 && bytes[prev - 1] == b':' && bytes[prev - 2] == b':' {
                        q = prev - 2;
                    } else {
                        break;
                    }
                }
                segs.reverse();
                let first_seg = segs.first().copied().unwrap_or("");
                let last_seg = segs.last().copied().unwrap_or("");
                if RUST_EXTERNAL_PREFIXES.contains(&first_seg)
                    || RUST_EXTERNAL_PREFIXES.contains(&last_seg)
                {
                    continue;
                }
                let same_file_only = last_seg == "Self";
                let qualifier = if same_file_only {
                    None
                } else if !last_seg.is_empty()
                    && last_seg != "crate"
                    && last_seg != "super"
                    && last_seg != "self"
                {
                    Some(last_seg.to_string())
                } else {
                    None
                };
                out.push((
                    None,
                    ResolvedCall {
                        name: word.to_string(),
                        qualifier,
                        same_file_only,
                        same_scope_only: same_file_only,
                        is_other_receiver: false,
                        target: if matches!(last_seg, "crate" | "super" | "self") {
                            CallTarget::FreeFunction
                        } else {
                            CallTarget::Any
                        },
                    },
                ));
            } else {
                // Bare function call `foo(...)`.
                if word.chars().next().is_some_and(|c| c.is_uppercase()) {
                    // Tuple struct / enum variant constructor like `Foo(x)` — not a function call.
                    continue;
                }
                out.push((
                    None,
                    ResolvedCall {
                        name: word.to_string(),
                        qualifier: None,
                        same_file_only: false,
                        same_scope_only: false,
                        is_other_receiver: false,
                        target: CallTarget::Bare,
                    },
                ));
            }
        } else {
            i += 1;
        }
    }
    out
}

#[derive(Clone, Default)]
pub(crate) struct RustFileUnit {
    pub(crate) nodes: Vec<UnitNode>,
    pub(crate) pending_calls: Vec<(NodeKey, Option<String>, ResolvedCall)>,
    pub(crate) fn_param_types: Vec<(NodeKey, Vec<(String, String)>)>,
    pub(crate) pending_imports: Vec<(NodeKey, String)>,
    pub(crate) pending_inherits_named: Vec<(String, String, String)>,
    pub(crate) pending_path_attrs: Vec<(NodeKey, String)>,
}

#[derive(Default)]
struct RustChunkParsed {
    raw: BTreeMap<NodeKey, RawNode>,
    pending_calls: Vec<(NodeKey, Option<String>, ResolvedCall)>,
    fn_param_types: BTreeMap<NodeKey, BTreeMap<String, String>>,
    pending_imports: Vec<(NodeKey, String)>,
    pending_inherits_named: Vec<(String, String, String)>,
    pending_path_attrs: Vec<(NodeKey, String)>,
}

fn parse_rust_slice(ordered: &[(String, &str)]) -> RustChunkParsed {
    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut pending_calls: Vec<(NodeKey, Option<String>, ResolvedCall)> = Vec::new();
    let mut fn_param_types: BTreeMap<NodeKey, BTreeMap<String, String>> = BTreeMap::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_inherits_named: Vec<(String, String, String)> = Vec::new(); // (file, type, trait)
    let mut pending_path_attrs: Vec<(NodeKey, String)> = Vec::new();

    let ensure = |raw: &mut BTreeMap<NodeKey, RawNode>, key: NodeKey| {
        raw.entry(key).or_insert_with(|| RawNode {
            tokens: Vec::new(),
            line: 0,
            complexity: FnComplexity::default(),
        });
    };

    for (rel, text) in ordered {
        let rel = rel.clone();
        let text = *text;
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone(), String::new());
        ensure(&mut raw, file_key.clone());

        let sanitized = sanitize_rust_source(text);
        let mut depth: i64 = 0;
        let mut stack: Vec<(NodeKey, i64, Option<CStyleFnTracker>)> = Vec::new();
        let mut impl_scopes: Vec<(String, i64)> = Vec::new();
        // Function declared on a line whose body brace opens on a LATER line
        // (multi-line signature, #246): remember `(key, decl_line)` so the
        // opening-brace line can push it onto the scope & complexity stacks.
        let mut pending_fn: Option<(NodeKey, u32, String)> = None;
        let mut pending_doc: Vec<String> = Vec::new();
        let mut pending_cfg_test = false;
        let mut test_skip_depth: Option<i64> = None;
        let mut use_buf = String::new();
        let mut use_lines = 0usize;
        let mut impl_buf = String::new();
        let mut impl_lines = 0usize;
        let mut scopes = BraceScopes::default();
        // Body depths of the `impl` blocks inside functions: what they declare is a method.
        let mut local_impls: Vec<i64> = Vec::new();
        let first_call = pending_calls.len();

        for (line_idx, line) in sanitized.code.lines().enumerate() {
            let line_no = (line_idx + 1) as u32;
            let trimmed = line.trim();

            // Record `#[path = "..."]` direct file imports (filtered against known_files at assembly).
            if let Some(Some(target)) = sanitized.path_attrs.get(line_idx) {
                let resolved = normalize_relative_path(&rel, target);
                if resolved != rel {
                    pending_path_attrs.push((file_key.clone(), resolved));
                }
            }

            // Capture doc tokens from this line if present.
            if let Some(doc) = sanitized.doc_tokens.get(line_idx) {
                if !doc.is_empty() && test_skip_depth.is_none() {
                    pending_doc.extend(doc.iter().cloned());
                }
            }

            let opens = line.matches('{').count() as i64;
            let closes = line.matches('}').count() as i64;

            // If we are inside a `#[cfg(test)]` block, only track brace depth until it closes.
            if let Some(skip_d) = test_skip_depth {
                depth += opens - closes;
                if depth <= skip_d {
                    test_skip_depth = None;
                }
                continue;
            }

            if trimmed.is_empty() {
                depth += opens - closes;
                continue;
            }

            // Detect `#[cfg(test)]` attribute guarding the next item/module.
            if is_cfg_test_attr(trimmed) {
                pending_cfg_test = true;
                pending_doc.clear();
                depth += opens - closes;
                continue;
            }
            if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
                // Another attribute — keep `pending_cfg_test` and `pending_doc` intact.
                depth += opens - closes;
                continue;
            }
            if pending_cfg_test {
                if opens > closes {
                    test_skip_depth = Some(depth);
                    pending_cfg_test = false;
                    pending_doc.clear();
                    depth += opens - closes;
                    continue;
                }
                if trimmed.ends_with(';') || (opens > 0 && opens == closes) {
                    // Single-line `#[cfg(test)] mod tests;` or single-line test fn.
                    pending_cfg_test = false;
                    pending_doc.clear();
                    depth += opens - closes;
                    continue;
                }
                // Multi-line signature of a `#[cfg(test)]` fn/mod before `{` — skip until `{` or `;`.
                pending_doc.clear();
                depth += opens - closes;
                continue;
            }

            // Multi-line `use ...;` accumulation (at module/file scope, outside functions).
            let inside_fn = stack.iter().any(|(k, _, _)| k.1 == NodeKind::Function);
            if !use_buf.is_empty() {
                use_buf.push(' ');
                use_buf.push_str(trimmed);
                use_lines += 1;
                if trimmed.contains(';') || use_lines >= 64 {
                    for (_hint, sym) in parse_use_statement(&use_buf) {
                        pending_imports.push((file_key.clone(), sym));
                    }
                    use_buf.clear();
                    use_lines = 0;
                }
                depth += opens - closes;
                while let Some((_, close_depth)) = impl_scopes.last() {
                    if depth < *close_depth {
                        impl_scopes.pop();
                    } else {
                        break;
                    }
                }
                while let Some((_, close_depth, _)) = stack.last() {
                    if depth < *close_depth {
                        let (popped_key, _, tracker_opt) = stack.pop().expect("non-empty stack");
                        if let Some(tracker) = tracker_opt {
                            if let Some(node) = raw.get_mut(&popped_key) {
                                if node.complexity.loc == 0 {
                                    node.complexity = tracker.finish();
                                }
                            }
                        }
                    } else {
                        break;
                    }
                }
                continue;
            }
            if !inside_fn && strip_vis_prefix(trimmed).starts_with("use ") {
                if trimmed.contains(';') {
                    for (_hint, sym) in parse_use_statement(trimmed) {
                        pending_imports.push((file_key.clone(), sym));
                    }
                } else {
                    use_buf.push_str(trimmed);
                    use_lines = 1;
                }
                depth += opens - closes;
                continue;
            }

            // Multi-line `impl<...> \n Trait for Type \n {` header accumulation.
            if !impl_buf.is_empty() {
                impl_buf.push(' ');
                impl_buf.push_str(trimmed);
                impl_lines += 1;
                if trimmed.contains('{') || trimmed.contains(';') || impl_lines >= 16 {
                    if let Some((trait_name, type_name)) = parse_impl_trait_for(&impl_buf) {
                        pending_inherits_named.push((rel.clone(), type_name, trait_name));
                    }
                    if opens > closes {
                        if let Some(sc) = parse_impl_scope(&impl_buf) {
                            impl_scopes.push((sc, depth + opens - closes));
                        }
                    }
                    impl_buf.clear();
                    impl_lines = 0;
                }
            } else if !inside_fn
                && (trimmed.starts_with("impl ")
                    || trimmed.starts_with("impl<")
                    || trimmed == "impl"
                    || trimmed.starts_with("unsafe impl ")
                    || trimmed.starts_with("unsafe impl<"))
                && !trimmed.contains('{')
                && !trimmed.contains(';')
            {
                impl_buf.push_str(trimmed);
                impl_lines = 1;
            }

            // --- declarations ---
            let mut declared: Option<NodeKey> = None;
            if is_fn_declaration_line(trimmed) {
                if let Some(name) = ident_after(trimmed, &["fn"]) {
                    let after_ok = trimmed
                        .split(&format!("fn {name}"))
                        .nth(1)
                        .map(|rest| rest.trim_start().starts_with(['(', '<']))
                        .unwrap_or(false);
                    if after_ok
                        && !name.is_empty()
                        && name
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_lowercase() || c == '_')
                    {
                        let scope = impl_scopes
                            .last()
                            .map(|(s, _)| s.clone())
                            .or_else(|| {
                                stack
                                    .iter()
                                    .rev()
                                    .find(|(k, _, _)| k.1 == NodeKind::Trait)
                                    .map(|(k, _, _)| k.2.clone())
                            })
                            .unwrap_or_default();
                        let key = (rel.clone(), NodeKind::Function, name, scope);
                        let fn_depth = stack
                            .iter()
                            .rev()
                            .find(|(k, _, _)| matches!(k.1, NodeKind::Function | NodeKind::Trait))
                            .filter(|(k, _, _)| k.1 == NodeKind::Function)
                            .map(|(_, end, _)| *end);
                        if fn_depth.is_some_and(|d| local_impls.last().is_none_or(|i| *i <= d)) {
                            scopes.lexical.bind_nested_fn(&key);
                        }
                        declared = Some(key);
                    }
                }
            }
            if declared.is_none() && is_type_declaration_line(trimmed) {
                if let Some(name) = ident_after(trimmed, &["struct", "enum", "union"]) {
                    if name.chars().next().is_some_and(|c| c.is_uppercase()) {
                        declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                    }
                }
            }
            if declared.is_none() && is_trait_declaration_line(trimmed) {
                if let Some(name) = ident_after(trimmed, &["trait"]) {
                    if name.chars().next().is_some_and(|c| c.is_uppercase()) {
                        declared = Some((rel.clone(), NodeKind::Trait, name, String::new()));
                    }
                }
            }
            if declared.is_none() && is_mod_declaration_line(trimmed) {
                if let Some(name) = ident_after(trimmed, &["mod"]) {
                    if name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_lowercase() || c == '_')
                    {
                        declared = Some((rel.clone(), NodeKind::Module, name, String::new()));
                    }
                }
            }

            // `impl<...> Trait for Type` -> inherits edge (resolved cross-file after scan).
            if let Some((trait_name, type_name)) = parse_impl_trait_for(trimmed) {
                pending_inherits_named.push((rel.clone(), type_name, trait_name));
            }
            // Track multi-line inherent or trait `impl ... {` scope (#314 Phase 2).
            if !inside_fn && opens > closes {
                let impl_part = if let Some(r) = trimmed.strip_prefix("unsafe ") {
                    r.trim_start()
                } else {
                    trimmed
                };
                if impl_part.starts_with("impl ") || impl_part.starts_with("impl<") {
                    if let Some(sc) = parse_impl_scope(trimmed) {
                        impl_scopes.push((sc, depth + opens - closes));
                    }
                }
            }
            // Single-line `impl ... { pub fn m(...) { ... } }` (possibly preceded by `struct S; `):
            // extract inline method declarations and their single-line body calls.
            if let Some(impl_idx) = trimmed.find("impl ") {
                let impl_part = &trimmed[impl_idx..];
                if let Some((trait_name, type_name)) = parse_impl_trait_for(impl_part) {
                    if impl_idx > 0 {
                        pending_inherits_named.push((rel.clone(), type_name, trait_name));
                    }
                }
                let inline_scope = parse_impl_scope(impl_part).unwrap_or_default();
                if let Some(brace_off) = impl_part.find('{') {
                    let after_impl_brace = impl_part[brace_off + 1..].trim();
                    if is_fn_declaration_line(after_impl_brace) {
                        if let Some(mname) = ident_after(after_impl_brace, &["fn"]) {
                            let after_ok = after_impl_brace
                                .split(&format!("fn {mname}"))
                                .nth(1)
                                .map(|rest| rest.trim_start().starts_with(['(', '<']))
                                .unwrap_or(false);
                            if after_ok
                                && !mname.is_empty()
                                && mname
                                    .chars()
                                    .next()
                                    .is_some_and(|c| c.is_lowercase() || c == '_')
                            {
                                let mkey: NodeKey =
                                    (rel.clone(), NodeKind::Function, mname, inline_scope);
                                ensure(&mut raw, mkey.clone());
                                if let Some(node) = raw.get_mut(&mkey) {
                                    if node.line == 0 {
                                        node.line = line_no;
                                    }
                                    node.tokens.extend(tokenize(&mkey.2));
                                }
                                if let Some(mbody_off) = after_impl_brace.find('{') {
                                    let msig = &after_impl_brace[..mbody_off];
                                    let mparams = extract_fn_param_types(msig);
                                    if !mparams.is_empty() {
                                        fn_param_types
                                            .entry(mkey.clone())
                                            .or_default()
                                            .extend(mparams);
                                    }
                                    let mbody = &after_impl_brace[mbody_off + 1..];
                                    scopes.enter_fn(pending_calls.len(), depth, &rust_params(msig));
                                    for (recv, call) in extract_rust_calls(mbody) {
                                        pending_calls.push((mkey.clone(), recv, call));
                                    }
                                    scopes.leave_fn(pending_calls.len());
                                    if let Some(node) = raw.get_mut(&mkey) {
                                        node.tokens.extend(tokenize(mbody));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let mut tracker_pushed_this_line = false;
            let mut opened_fn: Option<(i64, Vec<String>)> = None;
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
                    let close_depth = depth + opens - closes;
                    let tracker_opt = if key.1 == NodeKind::Function {
                        let sig = trimmed.split('{').next().unwrap_or(trimmed);
                        let params = extract_fn_param_types(sig);
                        if !params.is_empty() {
                            fn_param_types
                                .entry(key.clone())
                                .or_default()
                                .extend(params);
                        }
                        opened_fn = Some((close_depth, rust_params(sig)));
                        let mut tracker = CStyleFnTracker::new(line_no, depth);
                        tracker.scan_line(trimmed, line_no, LangFlavor::Rust, true);
                        tracker_pushed_this_line = true;
                        Some(tracker)
                    } else {
                        None
                    };
                    stack.push((key, close_depth, tracker_opt));
                    pending_fn = None;
                } else if key.1 == NodeKind::Function && opens > 0 && opens == closes {
                    // Single-line function `fn foo() { ... }`.
                    let mut tracker = CStyleFnTracker::new(line_no, depth);
                    tracker.scan_line(trimmed, line_no, LangFlavor::Rust, true);
                    if let Some(node) = raw.get_mut(&key) {
                        if node.complexity.loc == 0 {
                            node.complexity = tracker.finish();
                        }
                    }
                    if let Some(body_start) = trimmed.find('{') {
                        let params = extract_fn_param_types(&trimmed[..body_start]);
                        if !params.is_empty() {
                            fn_param_types
                                .entry(key.clone())
                                .or_default()
                                .extend(params);
                        }
                        let body = &trimmed[body_start + 1..];
                        let params = rust_params(&trimmed[..body_start]);
                        scopes.enter_fn(pending_calls.len(), depth, &params);
                        for (recv, call) in extract_rust_calls(body) {
                            pending_calls.push((key.clone(), recv, call));
                        }
                        scopes.leave_fn(pending_calls.len());
                        if let Some(node) = raw.get_mut(&key) {
                            node.tokens.extend(tokenize(body));
                        }
                    }
                    pending_fn = None;
                } else if key.1 == NodeKind::Function && !trimmed.contains(';') {
                    // Multi-line signature: body brace arrives on a later
                    // line (#246). A `;` means a body-less prototype
                    // (trait/impl declaration) — nothing to push.
                    pending_fn = Some((key, line_no, trimmed.to_string()));
                } else {
                    pending_fn = None;
                }
            } else {
                pending_doc.clear();
                if let Some((key, decl_line, mut sig_buf)) = pending_fn.take() {
                    if opens > closes {
                        let sig_tail = trimmed.split('{').next().unwrap_or(trimmed);
                        sig_buf.push(' ');
                        sig_buf.push_str(sig_tail);
                        let params = extract_fn_param_types(&sig_buf);
                        if !params.is_empty() {
                            fn_param_types
                                .entry(key.clone())
                                .or_default()
                                .extend(params);
                        }
                        let close_depth = depth + opens - closes;
                        opened_fn = Some((close_depth, rust_params(&sig_buf)));
                        let mut tracker = CStyleFnTracker::new(decl_line, depth);
                        tracker.scan_line(trimmed, line_no, LangFlavor::Rust, true);
                        tracker_pushed_this_line = true;
                        // The pending function's opening brace line.
                        stack.push((key, close_depth, Some(tracker)));
                    } else if opens > 0 && opens == closes {
                        let mut tracker = CStyleFnTracker::new(decl_line, depth);
                        tracker.scan_line(trimmed, line_no, LangFlavor::Rust, true);
                        if let Some(node) = raw.get_mut(&key) {
                            if node.complexity.loc == 0 {
                                node.complexity = tracker.finish();
                            }
                        }
                        if let Some(body_start) = trimmed.find('{') {
                            sig_buf.push(' ');
                            sig_buf.push_str(&trimmed[..body_start]);
                            let params = extract_fn_param_types(&sig_buf);
                            if !params.is_empty() {
                                fn_param_types
                                    .entry(key.clone())
                                    .or_default()
                                    .extend(params);
                            }
                            let body = &trimmed[body_start + 1..];
                            scopes.enter_fn(pending_calls.len(), depth, &rust_params(&sig_buf));
                            for (recv, call) in extract_rust_calls(body) {
                                pending_calls.push((key.clone(), recv, call));
                            }
                            scopes.leave_fn(pending_calls.len());
                            if let Some(node) = raw.get_mut(&key) {
                                node.tokens.extend(tokenize(body));
                            }
                        }
                    } else if trimmed.ends_with(';') || trimmed.starts_with('}') {
                        // Signature terminated without a body, or the
                        // enclosing scope closed first — drop it.
                    } else {
                        // Still inside the multi-line signature.
                        if sig_buf.len() < 4096 {
                            sig_buf.push(' ');
                            sig_buf.push_str(trimmed);
                        }
                        pending_fn = Some((key, decl_line, sig_buf));
                    }
                }
            }

            if !tracker_pushed_this_line {
                if let Some((_, _, Some(tracker))) = stack
                    .iter_mut()
                    .rev()
                    .find(|(k, _, t)| k.1 == NodeKind::Function && t.is_some())
                {
                    tracker.scan_line(trimmed, line_no, LangFlavor::Rust, true);
                }
            }

            // --- calls inside the innermost function context ---
            let current_fn = stack
                .iter()
                .rev()
                .find(|(k, _, _)| k.1 == NodeKind::Function)
                .map(|(k, _, _)| k.clone());
            let mut bindings = (Vec::new(), false);
            if let Some(caller) = current_fn {
                bindings = rust_bindings(trimmed, &caller.3);
                // Do not treat the function's own declaration line as a self-call.
                if declared.as_ref() != Some(&caller) {
                    for (recv, call) in extract_rust_calls(trimmed) {
                        pending_calls.push((caller.clone(), recv, call));
                    }
                }
                if let Some(node) = raw.get_mut(&caller) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else if let Some((top, _, _)) = stack.last().cloned() {
                if let Some(node) = raw.get_mut(&top) {
                    node.tokens.extend(tokenize(trimmed));
                }
            }

            let (bound, for_block) = bindings;
            let end = depth + opens - closes;
            let calls = pending_calls.len();
            let (statement, block) = if for_block {
                (Vec::new(), bound)
            } else {
                (bound, Vec::new())
            };
            scopes.end_line(calls, trimmed, depth, statement, trimmed.ends_with(';'));
            if let Some((body, params)) = opened_fn {
                scopes.enter_fn(calls, body, &params);
            } else if opens > closes {
                scopes.open_block(calls, end, block);
                if inside_fn && (trimmed.starts_with("impl ") || trimmed.starts_with("impl<")) {
                    local_impls.push(end);
                }
            }

            depth += opens - closes;
            while local_impls.last().is_some_and(|d| depth < *d) {
                local_impls.pop();
            }
            while let Some((_, close_depth)) = impl_scopes.last() {
                if depth < *close_depth {
                    impl_scopes.pop();
                } else {
                    break;
                }
            }
            while let Some((_, close_depth, _)) = stack.last() {
                if depth < *close_depth {
                    let (popped_key, _, tracker_opt) = stack.pop().expect("non-empty stack");
                    if let Some(tracker) = tracker_opt {
                        if let Some(node) = raw.get_mut(&popped_key) {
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
        while let Some((fkey, _, tracker_opt)) = stack.pop() {
            if let Some(tracker) = tracker_opt {
                if let Some(node) = raw.get_mut(&fkey) {
                    if node.complexity.loc == 0 {
                        node.complexity = tracker.finish();
                    }
                }
            }
        }
        scopes
            .lexical
            .resolve(&mut pending_calls, first_call, &raw, |(caller, _, call)| {
                (caller, call)
            });
    }

    RustChunkParsed {
        raw,
        pending_calls,
        fn_param_types,
        pending_imports,
        pending_inherits_named,
        pending_path_attrs,
    }
}

fn parse_rust_single(rel: &str, text: &str) -> RustFileUnit {
    let part = parse_rust_slice(&[(rel.to_string(), text)]);
    let nodes = part
        .raw
        .into_iter()
        .map(|(key, rn)| {
            let mut embedding = [0.0f32; EMBED_DIM];
            embed_tokens_into(&rn.tokens, &mut embedding);
            UnitNode {
                key,
                line: rn.line,
                complexity: rn.complexity,
                embedding,
            }
        })
        .collect();
    RustFileUnit {
        nodes,
        pending_calls: part.pending_calls,
        fn_param_types: part
            .fn_param_types
            .into_iter()
            .map(|(k, m)| (k, m.into_iter().collect()))
            .collect(),
        pending_imports: part.pending_imports,
        pending_inherits_named: part.pending_inherits_named,
        pending_path_attrs: part.pending_path_attrs,
    }
}

pub(crate) fn parse_rust_dir_units(root: &Path) -> std::io::Result<BTreeMap<String, RustFileUnit>> {
    let files = crate::collect_rs_files(root)?;
    let rels: Vec<String> = files
        .iter()
        .map(|f| {
            f.strip_prefix(root)
                .unwrap_or(f)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let parsed = parse_rust_subset_units(root, &rels)?;
    let mut map = BTreeMap::new();
    for (rel, unit) in parsed {
        map.insert(rel, unit);
    }
    Ok(map)
}

pub(crate) fn parse_rust_subset_units(
    root: &Path,
    rels: &[String],
) -> std::io::Result<Vec<(String, RustFileUnit)>> {
    let process_one = |rel: &str| -> std::io::Result<RustFileUnit> {
        let bytes = std::fs::read(root.join(rel))?;
        let text = String::from_utf8(bytes).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{rel}: {}", e.utf8_error()),
            )
        })?;
        Ok(parse_rust_single(rel, &text))
    };

    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if rels.len() >= 16 && workers > 1 {
            let slots: Vec<Mutex<Option<std::io::Result<RustFileUnit>>>> =
                (0..rels.len()).map(|_| Mutex::new(None)).collect();
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..workers.min(rels.len()) {
                    let rels_ref = rels;
                    let slots_ref = &slots;
                    let next_ref = &next;
                    let proc_ref = &process_one;
                    s.spawn(move || loop {
                        let start = next_ref.fetch_add(8, Ordering::Relaxed);
                        if start >= rels_ref.len() {
                            break;
                        }
                        let end = (start + 8).min(rels_ref.len());
                        for i in start..end {
                            let res = proc_ref(&rels_ref[i]);
                            *slots_ref[i].lock().unwrap() = Some(res);
                        }
                    });
                }
            });
            let mut out = Vec::with_capacity(rels.len());
            for (rel, slot) in rels.iter().zip(slots) {
                let unit = slot.into_inner().unwrap().expect("rust unit slot filled")?;
                out.push((rel.clone(), unit));
            }
            return Ok(out);
        }
    }

    let mut out = Vec::with_capacity(rels.len());
    for rel in rels {
        out.push((rel.clone(), process_one(rel)?));
    }
    Ok(out)
}

pub(crate) fn assemble_rust_units(
    units: &BTreeMap<String, RustFileUnit>,
    workspace_deps: Option<&CargoWorkspaceDeps>,
) -> CodeGraph {
    let known_files: BTreeSet<String> = units.keys().cloned().collect();
    let total_nodes: usize = units.values().map(|u| u.nodes.len()).sum();
    let mut keys: Vec<NodeKey> = Vec::with_capacity(total_nodes);
    let mut meta: Vec<(u32, FnComplexity)> = Vec::with_capacity(total_nodes);
    let mut flat_emb: Vec<f32> = Vec::with_capacity(total_nodes * EMBED_DIM);
    let mut pending_calls: Vec<(NodeKey, Option<String>, ResolvedCall)> = Vec::new();
    let mut fn_param_types: BTreeMap<NodeKey, BTreeMap<String, String>> = BTreeMap::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_inherits_named: Vec<(String, String, String)> = Vec::new();
    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();

    for u in units.values() {
        for n in &u.nodes {
            keys.push(n.key.clone());
            meta.push((n.line, n.complexity));
            flat_emb.extend_from_slice(&n.embedding);
        }
        pending_calls.extend(u.pending_calls.iter().cloned());
        for (k, params) in &u.fn_param_types {
            let entry = fn_param_types.entry(k.clone()).or_default();
            for (pn, pt) in params {
                entry.insert(pn.clone(), pt.clone());
            }
        }
        pending_imports.extend(u.pending_imports.iter().cloned());
        pending_inherits_named.extend(u.pending_inherits_named.iter().cloned());
        for (file_key, resolved) in &u.pending_path_attrs {
            if known_files.contains(resolved) {
                let target_key: NodeKey = (
                    resolved.clone(),
                    NodeKind::File,
                    resolved.clone(),
                    String::new(),
                );
                extra_edges.push((file_key.clone(), EdgeKind::Imports, target_key));
            }
        }
    }

    let mut types_by_name: BTreeMap<String, Vec<NodeKey>> = BTreeMap::new();
    let mut traits_by_name: BTreeMap<String, Vec<NodeKey>> = BTreeMap::new();
    for key in &keys {
        match key.1 {
            NodeKind::Type => types_by_name
                .entry(key.2.clone())
                .or_default()
                .push(key.clone()),
            NodeKind::Trait => traits_by_name
                .entry(key.2.clone())
                .or_default()
                .push(key.clone()),
            _ => {}
        }
    }
    for (file_rel, type_name, trait_name) in pending_inherits_named {
        let src_mod = module_of_path(&file_rel);
        let ty = resolve_named_node(
            types_by_name.get(&type_name),
            &file_rel,
            &src_mod,
            workspace_deps,
        );
        let tr = resolve_named_node(
            traits_by_name.get(&trait_name),
            &file_rel,
            &src_mod,
            workspace_deps,
        );
        if let (Some(ty_key), Some(tr_key)) = (ty, tr) {
            extra_edges.push((ty_key, EdgeKind::Inherits, tr_key));
        }
    }

    let ctx = ResolutionContext {
        allowed_module_deps: workspace_deps.and_then(|d| {
            if d.allowed_deps.is_empty() {
                None
            } else {
                Some(&d.allowed_deps)
            }
        }),
        crate_ident_to_module: workspace_deps.map(|d| &d.crate_ident_to_module),
    };
    let filtered_calls: Vec<(NodeKey, ResolvedCall)> = pending_calls
        .into_iter()
        .filter(|(caller, recv_opt, _)| {
            let Some(recv) = recv_opt.as_deref() else {
                return true;
            };
            if recv == "self" {
                return true;
            }
            let Some(params) = fn_param_types.get(caller) else {
                return true;
            };
            let Some(ty_name) = params.get(recv) else {
                return true;
            };
            types_by_name.contains_key(ty_name) || traits_by_name.contains_key(ty_name)
        })
        .map(|(caller, _, call)| (caller, call))
        .collect();

    let embeddings = rulite_columns::VectorColumn::from_flat(EMBED_DIM, flat_emb)
        .expect("embedding rows are finite and dim-aligned");
    assemble_graph_from_parts(
        keys,
        meta,
        embeddings,
        filtered_calls,
        pending_imports,
        extra_edges,
        Some(&ctx),
    )
}

fn assemble_rust_parsed(
    parsed: RustChunkParsed,
    known_files: &BTreeSet<String>,
    workspace_deps: Option<&CargoWorkspaceDeps>,
) -> CodeGraph {
    let RustChunkParsed {
        raw,
        pending_calls,
        fn_param_types,
        pending_imports,
        pending_inherits_named,
        pending_path_attrs,
    } = parsed;

    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();
    for (file_key, resolved) in pending_path_attrs {
        if known_files.contains(&resolved) {
            let target_key: NodeKey = (resolved.clone(), NodeKind::File, resolved, String::new());
            extra_edges.push((file_key, EdgeKind::Imports, target_key));
        }
    }

    // Resolve `impl Trait for Type` across files (same-file -> same-module -> unique).
    let mut types_by_name: BTreeMap<String, Vec<NodeKey>> = BTreeMap::new();
    let mut traits_by_name: BTreeMap<String, Vec<NodeKey>> = BTreeMap::new();
    for key in raw.keys() {
        match key.1 {
            NodeKind::Type => types_by_name
                .entry(key.2.clone())
                .or_default()
                .push(key.clone()),
            NodeKind::Trait => traits_by_name
                .entry(key.2.clone())
                .or_default()
                .push(key.clone()),
            _ => {}
        }
    }
    for (file_rel, type_name, trait_name) in pending_inherits_named {
        let src_mod = module_of_path(&file_rel);
        let ty = resolve_named_node(
            types_by_name.get(&type_name),
            &file_rel,
            &src_mod,
            workspace_deps,
        );
        let tr = resolve_named_node(
            traits_by_name.get(&trait_name),
            &file_rel,
            &src_mod,
            workspace_deps,
        );
        if let (Some(ty_key), Some(tr_key)) = (ty, tr) {
            extra_edges.push((ty_key, EdgeKind::Inherits, tr_key));
        }
    }

    let ctx = ResolutionContext {
        allowed_module_deps: workspace_deps.and_then(|d| {
            if d.allowed_deps.is_empty() {
                None
            } else {
                Some(&d.allowed_deps)
            }
        }),
        crate_ident_to_module: workspace_deps.map(|d| &d.crate_ident_to_module),
    };
    // Drop `param.method()` calls whose parameter has a declared type that is NOT defined
    // anywhere in the ingested repository (#311), preventing cross-type bare-name SCCs.
    let filtered_calls: Vec<(NodeKey, ResolvedCall)> = pending_calls
        .into_iter()
        .filter(|(caller, recv_opt, _)| {
            let Some(recv) = recv_opt.as_deref() else {
                return true;
            };
            if recv == "self" {
                return true;
            }
            let Some(params) = fn_param_types.get(caller) else {
                return true;
            };
            let Some(ty_name) = params.get(recv) else {
                return true;
            };
            types_by_name.contains_key(ty_name) || traits_by_name.contains_key(ty_name)
        })
        .map(|(caller, _, call)| (caller, call))
        .collect();

    assemble_graph_with_resolution(
        raw,
        filtered_calls,
        pending_imports,
        extra_edges,
        Some(&ctx),
    )
}

/// Pure in-memory, WASM-safe Rust ingest with optional workspace `Cargo.toml`
/// crate-dependency enforcement.
pub(crate) fn ingest_rust_files_with_deps(
    files: &[(String, String)],
    workspace_deps: Option<&CargoWorkspaceDeps>,
) -> CodeGraph {
    let mut ordered: Vec<(String, &str)> = files
        .iter()
        .map(|(p, text)| (p.replace('\\', "/"), text.as_str()))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    let known_files: BTreeSet<String> = ordered.iter().map(|(rel, _)| rel.clone()).collect();

    let parsed = {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Mutex;

            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8);
            if ordered.len() >= 16 && workers > 1 {
                let mut ranges: Vec<(usize, usize)> = Vec::new();
                let mut start = 0usize;
                while start < ordered.len() {
                    let mut end = (start + 8).min(ordered.len());
                    while end < ordered.len() && ordered[end].0 == ordered[end - 1].0 {
                        end += 1;
                    }
                    ranges.push((start, end));
                    start = end;
                }
                let slots: Vec<Mutex<Option<RustChunkParsed>>> =
                    (0..ranges.len()).map(|_| Mutex::new(None)).collect();
                let next = AtomicUsize::new(0);
                std::thread::scope(|s| {
                    for _ in 0..workers.min(ranges.len()) {
                        let ordered_ref = &ordered;
                        let ranges_ref = &ranges;
                        let slots_ref = &slots;
                        let next_ref = &next;
                        s.spawn(move || loop {
                            let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                            if idx >= ranges_ref.len() {
                                break;
                            }
                            let (lo, hi) = ranges_ref[idx];
                            let part = parse_rust_slice(&ordered_ref[lo..hi]);
                            *slots_ref[idx].lock().unwrap() = Some(part);
                        });
                    }
                });
                let mut merged = RustChunkParsed::default();
                for slot in slots {
                    let part = slot.into_inner().unwrap().expect("rust chunk filled");
                    merged.raw.extend(part.raw);
                    merged.pending_calls.extend(part.pending_calls);
                    merged.fn_param_types.extend(part.fn_param_types);
                    merged.pending_imports.extend(part.pending_imports);
                    merged
                        .pending_inherits_named
                        .extend(part.pending_inherits_named);
                    merged.pending_path_attrs.extend(part.pending_path_attrs);
                }
                merged
            } else {
                parse_rust_slice(&ordered)
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            parse_rust_slice(&ordered)
        }
    };

    assemble_rust_parsed(parsed, &known_files, workspace_deps)
}

fn resolve_named_node(
    cands: Option<&Vec<NodeKey>>,
    file_rel: &str,
    src_mod: &str,
    workspace_deps: Option<&CargoWorkspaceDeps>,
) -> Option<NodeKey> {
    let cands = cands?;
    if let Some(k) = cands.iter().find(|k| k.0 == file_rel) {
        return Some(k.clone());
    }
    let same_mod: Vec<&NodeKey> = cands
        .iter()
        .filter(|k| module_of_path(&k.0) == src_mod)
        .collect();
    if same_mod.len() == 1 {
        return Some(same_mod[0].clone());
    }
    if let Some(deps) = workspace_deps {
        if let Some(allowed) = deps.allowed_deps.get(src_mod) {
            let legal: Vec<&NodeKey> = cands
                .iter()
                .filter(|k| allowed.contains(&module_of_path(&k.0)))
                .collect();
            if legal.len() == 1 {
                return Some(legal[0].clone());
            }
            return None;
        }
    }
    if cands.len() == 1 {
        return Some(cands[0].clone());
    }
    None
}

fn strip_vis_prefix(trimmed: &str) -> &str {
    let mut s = trimmed;
    if let Some(rest) = s.strip_prefix("pub") {
        let rest_ws = rest.trim_start();
        if rest_ws.starts_with('(') {
            if let Some(end) = rest_ws.find(')') {
                s = rest_ws[end + 1..].trim_start();
            }
        } else if rest.starts_with(char::is_whitespace) {
            s = rest_ws;
        }
    }
    loop {
        if let Some(rest) = s.strip_prefix("async ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("unsafe ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("const ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("extern ") {
            // Handle `extern "C" fn` (quotes already stripped to spaces).
            s = rest.trim_start();
        } else {
            break;
        }
    }
    s
}

fn is_fn_declaration_line(trimmed: &str) -> bool {
    strip_vis_prefix(trimmed).starts_with("fn ")
}

fn is_type_declaration_line(trimmed: &str) -> bool {
    let s = strip_vis_prefix(trimmed);
    s.starts_with("struct ") || s.starts_with("enum ") || s.starts_with("union ")
}

fn is_trait_declaration_line(trimmed: &str) -> bool {
    strip_vis_prefix(trimmed).starts_with("trait ")
}

fn is_mod_declaration_line(trimmed: &str) -> bool {
    strip_vis_prefix(trimmed).starts_with("mod ")
}

/// The lowercase names a pattern binds.
fn rust_pattern_names(pattern: &str) -> Vec<String> {
    // `Cfg { parse: p }` binds `p` only.
    let binds = |part: &&str| !part.ends_with(':');
    pattern
        .split_inclusive(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(binds)
        .map(leading_ident)
        .filter(|w| w.starts_with(|c: char| c.is_ascii_lowercase() || c == '_'))
        .filter(|w| !matches!(*w, "_" | "mut" | "ref" | "box" | "self"))
        .map(str::to_string)
        .collect()
}

fn rust_params(sig: &str) -> Vec<String> {
    // Skip the generics, whose bounds have parentheses too: `<F: Fn(u8) -> u8>(step: F)`.
    let sig = sig.replace("->", "  ");
    let after_name = sig.find(['<', '(']).map_or("", |at| &sig[at..]);
    split_top_level(param_list(strip_leading_angle_group(after_name)))
        .into_iter()
        .filter_map(|p| p.split_once(':'))
        .flat_map(|(pattern, _)| rust_pattern_names(pattern))
        .collect()
}

/// The names a line binds, and whether for the block it opens (`for`, `if let`,
/// `while let`) or for the statements after it (`let`).
fn rust_bindings(line: &str, scope: &str) -> (Vec<(String, Binding)>, bool) {
    let opaque = |names: Vec<String>| names.into_iter().map(|n| (n, Binding::Opaque)).collect();
    if let Some(rest) = line.strip_prefix("let ") {
        let Some((left, value)) = rest.split_once('=') else {
            return (opaque(rust_pattern_names(leading_ident(rest))), false);
        };
        // Cut a type annotation; `::` and a struct pattern's `:` do not start one.
        let pattern = left.split(": ").next().unwrap_or(left);
        let names = rust_pattern_names(if left.contains('{') { left } else { pattern });
        let value = value.trim().trim_end_matches(';').trim_end();
        if let ([name], Some((path, last))) = (names.as_slice(), value.rsplit_once("::")) {
            if is_ident(last) && path == "Self" {
                let own = |name: &str| Binding::OwnMethod {
                    scope: scope.to_string(),
                    name: name.to_string(),
                };
                return (vec![(name.clone(), own(last))], false);
            }
            // `let total = kernels::total;` is still that function.
            if last == name && path.split("::").all(is_ident) {
                return (Vec::new(), false);
            }
        }
        return (opaque(names), false);
    }
    let head = line.strip_prefix("} else ").unwrap_or(line);
    let names = if let Some(rest) = head.strip_prefix("for ") {
        rust_pattern_names(rest.split(" in ").next().unwrap_or(""))
    } else if head.starts_with("if ") || head.starts_with("while ") {
        head.split("let ")
            .skip(1)
            .filter_map(|p| p.split_once('='))
            .flat_map(|(pattern, _)| rust_pattern_names(pattern))
            .collect()
    } else {
        Vec::new()
    };
    (opaque(names), true)
}

fn extract_fn_param_types(sig: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(open) = sig.find('(') else {
        return out;
    };
    let mut p_depth = 0usize;
    let mut a_depth = 0usize;
    let mut close = None;
    for (off, ch) in sig[open..].char_indices() {
        match ch {
            '(' => p_depth += 1,
            ')' => {
                p_depth = p_depth.saturating_sub(1);
                if p_depth == 0 {
                    close = Some(open + off);
                    break;
                }
            }
            '<' => a_depth += 1,
            '>' => a_depth = a_depth.saturating_sub(1),
            _ => {}
        }
    }
    let Some(close_idx) = close else {
        return out;
    };
    let params_str = &sig[open + 1..close_idx];
    p_depth = 0;
    a_depth = 0;
    let mut start = 0usize;
    let mut segments = Vec::new();
    for (off, ch) in params_str.char_indices() {
        match ch {
            '(' | '[' => p_depth += 1,
            ')' | ']' => p_depth = p_depth.saturating_sub(1),
            '<' => a_depth += 1,
            '>' => a_depth = a_depth.saturating_sub(1),
            ',' if p_depth == 0 && a_depth == 0 => {
                segments.push(&params_str[start..off]);
                start = off + 1;
            }
            _ => {}
        }
    }
    segments.push(&params_str[start..]);

    for seg in segments {
        let Some((lhs, rhs)) = seg.split_once(':') else {
            continue;
        };
        let mut pat = lhs.trim();
        if let Some(rest) = pat.strip_prefix("mut ") {
            pat = rest.trim();
        }
        if pat.is_empty()
            || pat == "self"
            || !pat.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        if let Some(ty) = extract_base_type_name(rhs) {
            out.insert(pat.to_string(), ty);
        }
    }
    out
}

fn extract_base_type_name(raw_ty: &str) -> Option<String> {
    let mut s = raw_ty.trim();
    loop {
        if let Some(rest) = s.strip_prefix('&') {
            s = rest.trim_start();
            if s.starts_with('\'') {
                let end = s.find(|c: char| c.is_whitespace()).unwrap_or(s.len());
                s = s[end..].trim_start();
            }
        } else if let Some(rest) = s.strip_prefix("mut ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("dyn ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("impl ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix('(') {
            s = rest.trim_start();
        } else {
            break;
        }
    }
    let path_end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
        .unwrap_or(s.len());
    let path = &s[..path_end];
    let last = path.rsplit("::").next()?;
    if matches!(
        last,
        "Box"
            | "Arc"
            | "Rc"
            | "Ref"
            | "RefMut"
            | "MutexGuard"
            | "RwLockReadGuard"
            | "RwLockWriteGuard"
            | "Option"
    ) {
        if let Some(lt) = s[path_end..].find('<') {
            let inner = &s[path_end + lt + 1..];
            if let Some(inner_ty) = extract_base_type_name(inner) {
                return Some(inner_ty);
            }
        }
    }
    if last.starts_with(|c: char| c.is_ascii_uppercase()) {
        Some(last.to_string())
    } else {
        None
    }
}
