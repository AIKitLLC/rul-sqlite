//! Kotlin / Java ingest frontend for `rulite-codegraph`.
//!
//! Mirrors the Rust and TypeScript frontends in schema and rules
//! over `.kt` and `.java` sources:
//!
//! - per file, a `NodeKind::File` node;
//! - Kotlin `fun` declarations and Java method signatures -> `NodeKind::Function`;
//! - Kotlin/Java `class` / `object` / `enum` / `record` -> `NodeKind::Type`;
//! - Kotlin/Java `interface` / `sealed interface` / `fun interface` -> `NodeKind::Trait`;
//! - `import ...Symbol` -> `EdgeKind::Imports` from the file node;
//! - Kotlin `: Super1, Super2` and Java `extends` / `implements` -> `EdgeKind::Inherits`;
//! - call-shaped identifiers inside a function body -> `EdgeKind::Calls`.
//!
//! Like `ingest_dir` and `ingest_ts`, extraction is deterministic,
//! single-pass, line/token based (no JVM compiler/AST dependency) and
//! feeds [`crate::assemble_graph`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::complexity::{CStyleFnTracker, LangFlavor};
use crate::{
    assemble_graph_with_resolution, tokenize, CallTarget, CodeGraph, EdgeKind, FnComplexity,
    NodeKey, NodeKind, RawNode, ResolvedCall,
};

/// Collect `.kt` and `.java` files under `root`. `target`, `build`, and
/// `node_modules` are skipped.
fn collect_jvm_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    crate::walk_files(
        root,
        |d| matches!(d, "target" | "build" | "node_modules"),
        |p| p.extension().is_some_and(|e| e == "kt" || e == "java"),
    )
}

/// Kotlin/Java keywords & constructors that are never user calls even after `.`.
const JVM_KEYWORDS: &[&str] = &[
    "if",
    "when",
    "for",
    "while",
    "switch",
    "catch",
    "return",
    "fun",
    "val",
    "var",
    "class",
    "interface",
    "object",
    "enum",
    "record",
    "super",
    "this",
    "new",
    "throw",
    "assert",
    "synchronized",
];

/// Common bare stdlib / Kotlin top-level helpers and primitive type names.
/// Filtered for unqualified `name(` calls, but allowed as receiver-qualified
/// method calls like `auth.check(token)` or `svc.apply(x)`.
const BARE_STDLIB_CALLS: &[&str] = &[
    "require",
    "check",
    "error",
    "println",
    "print",
    "listOf",
    "mapOf",
    "setOf",
    "mutableListOf",
    "mutableMapOf",
    "mutableSetOf",
    "emptyList",
    "emptyMap",
    "emptySet",
    "buildString",
    "buildList",
    "runCatching",
    "let",
    "apply",
    "also",
    "with",
    "run",
    "takeIf",
    "takeUnless",
    "String",
    "Int",
    "Long",
    "Double",
    "Boolean",
    "List",
    "Map",
    "Set",
    "Regex",
    "Duration",
    "Path",
    "Files",
];

fn strip_jvm_strings_and_comments(line: &str, in_block_comment: &mut bool) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut in_dq = false;
    let mut in_sq = false;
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
        if in_dq || in_sq {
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
            if (in_dq && b == b'"') || (in_sq && b == b'\'') {
                in_dq = false;
                in_sq = false;
                out.push(' ');
            }
            i += 1;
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
        if b == b'"' {
            in_dq = true;
            out.push(' ');
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_sq = true;
            out.push(' ');
            i += 1;
            continue;
        }
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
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

fn extract_jvm_field_type(trimmed: &str, is_kotlin: bool) -> Option<(String, String)> {
    let head = trimmed.split('=').next().unwrap_or(trimmed).trim();
    if head.contains('(') || head.ends_with('{') {
        return None;
    }
    if is_kotlin {
        // `private val auth: Auth` or `val auth = Auth()`
        let after_kw = head
            .split_once("val ")
            .or_else(|| head.split_once("var "))
            .map(|(_, r)| r.trim())?;
        if let Some((lhs, rhs)) = after_kw.split_once(':') {
            let name = lhs.trim().trim_end_matches(';');
            let ty = leading_type_ident(rhs.trim().trim_end_matches('?'))?;
            if is_valid_ident(name) && ty.chars().next().is_some_and(char::is_uppercase) {
                return Some((name.to_string(), ty));
            }
        }
        if let Some((_, rhs)) = trimmed.split_once('=') {
            let name = after_kw.split_whitespace().next()?;
            let ty = leading_type_ident(rhs.trim())?;
            if is_valid_ident(name) && ty.chars().next().is_some_and(char::is_uppercase) {
                return Some((name.to_string(), ty));
            }
        }
        return None;
    }
    // Java field declaration: `[modifiers...] TypeName fieldName [=|;]`
    let clean = head.trim_end_matches(';').trim();
    let parts: Vec<&str> = clean.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let name = *parts.last()?;
    let raw_ty = parts[parts.len() - 2];
    let ty = leading_type_ident(raw_ty)?;
    if is_valid_ident(name)
        && ty.chars().next().is_some_and(char::is_uppercase)
        && !JVM_KEYWORDS.contains(&name)
    {
        Some((name.to_string(), ty))
    } else {
        None
    }
}

/// True when `head` ends with Kotlin's `super<Base>`.
fn ends_with_qualified_super(head: &str) -> bool {
    // `Base` is one name: do not scan a long line back.
    let tail = &head.as_bytes()[head.len().saturating_sub(256)..];
    tail.strip_suffix(b">").is_some_and(|base| {
        base.iter()
            .rposition(|b| matches!(b, b'<' | b'>'))
            .is_some_and(|open| base[..=open].ends_with(b"super<"))
    })
}

/// Identifiers used as calls on a line: `name(` or `recv.name(`,
/// excluding Kotlin/Java keywords and unqualified stdlib helpers.
fn jvm_calls(line: &str, field_types: &BTreeMap<String, String>) -> Vec<ResolvedCall> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            let mut p = start;
            while p > 0 && bytes[p - 1] == b' ' {
                p -= 1;
            }
            let qualified = p > 0 && bytes[p - 1] == b'.';
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &line[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len()
                && bytes[j] == b'('
                && !JVM_KEYWORDS.contains(&word)
                && (qualified || !BARE_STDLIB_CALLS.contains(&word))
            {
                let call = if qualified {
                    let mut r = p - 1;
                    while r > 0 && bytes[r - 1] == b' ' {
                        r -= 1;
                    }
                    let r_end = r;
                    while r > 0 && is_ident_char(bytes[r - 1]) {
                        r -= 1;
                    }
                    let recv = &line[r..r_end];
                    let mut before_recv = r;
                    while before_recv > 0 && bytes[before_recv - 1] == b' ' {
                        before_recv -= 1;
                    }
                    let chained = before_recv > 0 && bytes[before_recv - 1] == b'.';
                    // `super.m()`, or Kotlin's `super<Base>.m()`.
                    let is_super = (!chained && recv == "super")
                        || (recv.is_empty() && ends_with_qualified_super(&line[..r_end]));
                    if is_super || (!chained && recv == "this") {
                        ResolvedCall {
                            name: word.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: true,
                            is_other_receiver: false,
                            target: if is_super {
                                CallTarget::Ancestor
                            } else {
                                CallTarget::Any
                            },
                        }
                    } else if !chained {
                        let qualifier = field_types.get(recv).cloned().or_else(|| {
                            recv.chars()
                                .next()
                                .is_some_and(char::is_uppercase)
                                .then(|| recv.to_string())
                        });
                        ResolvedCall {
                            name: word.to_string(),
                            qualifier,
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
                        target: CallTarget::Any,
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

#[cfg(test)]
fn jvm_call_names(line: &str) -> Vec<String> {
    jvm_calls(line, &BTreeMap::new())
        .into_iter()
        .map(|c| c.name)
        .collect()
}

fn ident_after_kw(line: &str, kw: &str) -> Option<String> {
    let words: Vec<&str> = line
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w) in words.iter().enumerate() {
        if *w == kw {
            return words
                .get(i + 1)
                .map(|s| s.to_string())
                .filter(|s| is_valid_ident(s));
        }
    }
    None
}

/// Parse `import pkg.sub.Symbol;` or `import pkg.sub.Symbol as Alias` into `[Symbol]`.
fn import_symbol(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("import ")?.trim();
    let rest = rest.strip_prefix("static ").unwrap_or(rest).trim();
    let before_alias = rest.split(" as ").next().unwrap_or(rest).trim();
    let clean = before_alias.trim_end_matches(';').trim();
    if clean.is_empty() || clean.ends_with(".*") || clean.ends_with('*') {
        return None;
    }
    let sym = clean.rsplit('.').next()?.trim();
    if is_valid_ident(sym) {
        Some(sym.to_string())
    } else {
        None
    }
}

/// Parse Kotlin `fun [<T>] [Receiver.]name(` into `Some(name)`.
fn kotlin_fun_name(trimmed: &str) -> Option<String> {
    let bytes = trimmed.as_bytes();
    let mut pos = None;
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if &bytes[i..i + 3] == b"fun" {
            let left_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let right_ok = i + 3 < bytes.len() && bytes[i + 3].is_ascii_whitespace();
            if left_ok && right_ok {
                pos = Some(i + 3);
                break;
            }
        }
        i += 1;
    }
    let idx = pos?;
    let mut rest = trimmed[idx..].trim_start();
    if rest.starts_with("interface ") {
        return None;
    }
    if rest.starts_with('<') {
        // Skip balanced generic parameter list `<...>`
        let mut depth = 0i32;
        let mut end = None;
        for (offset, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(offset + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = rest[end?..].trim_start();
    }
    let open_paren = rest.find('(')?;
    let before_paren = rest[..open_paren].trim();
    let name = before_paren.rsplit('.').next()?.trim();
    if is_valid_ident(name) {
        Some(name.to_string())
    } else {
        None
    }
}

/// Heuristic for Java method declarations inside a `.java` class/interface body.
fn java_method_name(trimmed: &str) -> Option<String> {
    if !trimmed.ends_with('{') && !trimmed.ends_with(';') && !trimmed.ends_with('}') {
        return None;
    }
    let header = trimmed.split('{').next().unwrap_or(trimmed).trim();
    if header.contains('=')
        || header.starts_with("if")
        || header.starts_with("for")
        || header.starts_with("while")
        || header.starts_with("switch")
        || header.starts_with("catch")
        || header.starts_with("return ")
        || header.starts_with("throw ")
        || header.starts_with("new ")
        || header.starts_with("else ")
        || header.starts_with("try ")
        || header.starts_with("try(")
        || header.starts_with("case ")
        || header.starts_with("assert ")
        || header.starts_with("yield ")
        || header.starts_with('@')
    {
        return None;
    }
    let open_paren = header.find('(')?;
    let prefix = header[..open_paren].trim();
    if prefix.contains('.') || prefix.contains('=') {
        return None;
    }
    let parts: Vec<&str> = prefix.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let name = *parts.last()?;
    const JAVA_NON_METHOD_NAMES: &[&str] = &[
        "if",
        "for",
        "while",
        "switch",
        "catch",
        "return",
        "throw",
        "new",
        "else",
        "try",
        "case",
        "assert",
        "yield",
        "super",
        "this",
        "synchronized",
    ];
    if is_valid_ident(name) && !JAVA_NON_METHOD_NAMES.contains(&name) {
        Some(name.to_string())
    } else {
        None
    }
}

/// Extract parent type/interface names from a class/interface/object header line.
fn extract_super_names(trimmed: &str, is_kotlin: bool) -> Vec<String> {
    let mut parents = Vec::new();
    if !is_kotlin {
        for kw in ["extends", "implements"] {
            if let Some(idx) = trimmed.find(&format!(" {kw} ")) {
                let tail = &trimmed[idx + kw.len() + 2..];
                let clause = tail
                    .split('{')
                    .next()
                    .unwrap_or("")
                    .split(" implements ")
                    .next()
                    .unwrap_or("")
                    .split(" permits ")
                    .next()
                    .unwrap_or("");
                for part in split_top_level_commas(clause) {
                    if let Some(ident) = leading_type_ident(&part) {
                        parents.push(ident);
                    }
                }
            }
        }
        return parents;
    }

    // Kotlin inheritance appears after top-level `:` outside `(...)` and `<...>`, before `{` or `where`.
    let before_brace = trimmed.split('{').next().unwrap_or(trimmed);
    let mut paren_depth = 0i32;
    let mut angle_depth = 0i32;
    let mut colon_idx = None;
    for (i, ch) in before_brace.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = (paren_depth - 1).max(0),
            '<' => angle_depth += 1,
            '>' => angle_depth = (angle_depth - 1).max(0),
            ':' if paren_depth == 0 && angle_depth == 0 => {
                let prev_colon = i > 0 && before_brace.as_bytes()[i - 1] == b':';
                if !prev_colon && !before_brace[i..].starts_with("::") {
                    colon_idx = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    if let Some(idx) = colon_idx {
        let clause = before_brace[idx + 1..]
            .split(" where ")
            .next()
            .unwrap_or("");
        for part in split_top_level_commas(clause) {
            if let Some(ident) = leading_type_ident(&part) {
                parents.push(ident);
            }
        }
    }
    parents
}

fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut paren = 0i32;
    let mut angle = 0i32;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => paren += 1,
            ')' => paren = (paren - 1).max(0),
            '<' => angle += 1,
            '>' => angle = (angle - 1).max(0),
            ',' if paren == 0 && angle == 0 => {
                parts.push(s[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() {
        let tail = s[start..].trim();
        if !tail.is_empty() {
            parts.push(tail.to_string());
        }
    }
    parts
}

fn leading_type_ident(part: &str) -> Option<String> {
    let clean = part.split('<').next()?.split('(').next()?.trim();
    let last = clean.rsplit('.').next()?.trim();
    if is_valid_ident(last) {
        Some(last.to_string())
    } else {
        None
    }
}

fn kotlin_named_object(trimmed: &str) -> Option<String> {
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 6 <= bytes.len() {
        if &bytes[i..i + 6] == b"object" {
            let left_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let right_ok = i + 6 == bytes.len() || !is_ident_char(bytes[i + 6]);
            if left_ok && right_ok {
                // Reject `val x = object : ...` and anonymous `object :` / `object {`
                if trimmed[..i].trim_end().ends_with('=') {
                    return None;
                }
                let after = trimmed[i + 6..].trim_start();
                if after.starts_with(':') || after.starts_with('{') || after.is_empty() {
                    return None;
                }
                let name: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if is_valid_ident(&name) {
                    return Some(name);
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

/// Ingest a directory tree of Kotlin (`.kt`) and Java (`.java`) sources into a [`CodeGraph`].
pub fn ingest_jvm_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let files = collect_jvm_files(root)?;
    let mut loaded: Vec<(String, String)> = Vec::with_capacity(files.len());
    for file in &files {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(file)?;
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        loaded.push((rel, text));
    }
    Ok(ingest_jvm_files(&loaded))
}

/// Pure in-memory, WASM-safe Kotlin/Java ingest over `(relative_path, source_text)` pairs.
pub fn ingest_jvm_files(files: &[(String, String)]) -> CodeGraph {
    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut pending_calls: Vec<(NodeKey, ResolvedCall)> = Vec::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_inherits: Vec<(NodeKey, String)> = Vec::new();

    let ensure = |raw: &mut BTreeMap<NodeKey, RawNode>, key: NodeKey| {
        raw.entry(key).or_insert_with(|| RawNode {
            tokens: Vec::new(),
            line: 0,
            complexity: FnComplexity::default(),
        });
    };

    let mut ordered: Vec<(String, &str)> = files
        .iter()
        .map(|(p, text)| (p.replace('\\', "/"), text.as_str()))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    for (rel, text) in ordered {
        let is_kotlin = Path::new(&rel).extension().is_some_and(|e| e == "kt");
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone(), String::new());
        ensure(&mut raw, file_key.clone());

        let mut depth: i64 = 0;
        let mut stack: Vec<(NodeKey, i64)> = Vec::new();
        let mut fn_trackers: Vec<(NodeKey, CStyleFnTracker)> = Vec::new();
        let mut pending_fn: Option<(NodeKey, u32)> = None;
        let mut pending_doc: Vec<String> = Vec::new();
        let mut in_block_comment = false;
        let mut type_field_types: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let empty_fields: BTreeMap<String, String> = BTreeMap::new();

        for (line_idx, line) in text.lines().enumerate() {
            let line_no = (line_idx + 1) as u32;
            let trimmed_raw = line.trim();
            if in_block_comment {
                if let Some(end) = trimmed_raw.find("*/") {
                    pending_doc.extend(tokenize(&trimmed_raw[..end]));
                    in_block_comment = false;
                } else {
                    pending_doc.extend(tokenize(trimmed_raw));
                }
                continue;
            }
            if let Some(rest) = trimmed_raw.strip_prefix("/*") {
                if let Some(end) = rest.find("*/") {
                    pending_doc.extend(tokenize(&rest[..end]));
                } else {
                    pending_doc.extend(tokenize(rest));
                    in_block_comment = true;
                }
                continue;
            }
            if let Some(doc) = trimmed_raw.strip_prefix("//") {
                pending_doc.extend(tokenize(doc));
                continue;
            }

            let sanitized_line = strip_jvm_strings_and_comments(line, &mut in_block_comment);
            let trimmed = sanitized_line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let opens = sanitized_line.matches('{').count() as i64;
            let closes = sanitized_line.matches('}').count() as i64;

            if trimmed.starts_with("import ") {
                if let Some(sym) = import_symbol(trimmed) {
                    pending_imports.push((file_key.clone(), sym));
                }
                continue;
            }

            let mut declared: Option<NodeKey> = None;
            let is_interface_decl = trimmed.starts_with("interface ")
                || trimmed.contains(" interface ")
                || trimmed.starts_with("fun interface ")
                || trimmed.contains(" fun interface ");
            if is_interface_decl {
                if let Some(name) = ident_after_kw(trimmed, "interface") {
                    declared = Some((rel.clone(), NodeKind::Trait, name, String::new()));
                }
            } else if is_kotlin {
                if let Some(name) = kotlin_fun_name(trimmed) {
                    let scope = stack
                        .iter()
                        .rev()
                        .find(|(k, _)| k.1 == NodeKind::Type || k.1 == NodeKind::Trait)
                        .map(|(k, _)| k.2.clone())
                        .unwrap_or_default();
                    declared = Some((rel.clone(), NodeKind::Function, name, scope));
                } else if trimmed.starts_with("class ") || trimmed.contains(" class ") {
                    if let Some(name) = ident_after_kw(trimmed, "class") {
                        declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                    }
                } else if let Some(name) = kotlin_named_object(trimmed) {
                    declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                }
            } else if trimmed.starts_with("class ") || trimmed.contains(" class ") {
                if let Some(name) = ident_after_kw(trimmed, "class") {
                    declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                }
            } else if trimmed.starts_with("enum ") || trimmed.contains(" enum ") {
                if let Some(name) = ident_after_kw(trimmed, "enum") {
                    declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                }
            } else if trimmed.starts_with("record ") || trimmed.contains(" record ") {
                if let Some(name) = ident_after_kw(trimmed, "record") {
                    declared = Some((rel.clone(), NodeKind::Type, name, String::new()));
                }
            } else if let Some((parent, _)) = stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Type || k.1 == NodeKind::Trait)
            {
                if let Some(name) = java_method_name(trimmed) {
                    declared = Some((rel.clone(), NodeKind::Function, name, parent.2.clone()));
                }
            }

            let mut tracker_pushed_this_line = false;
            if let Some(src) = declared.clone() {
                if src.1 == NodeKind::Type || src.1 == NodeKind::Trait {
                    for parent in extract_super_names(trimmed, is_kotlin) {
                        pending_inherits.push((src.clone(), parent));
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
                        tracker.scan_line(line, line_no, LangFlavor::Jvm { is_kotlin }, false);
                        fn_trackers.push((src.clone(), tracker));
                        tracker_pushed_this_line = true;
                    }
                    stack.push((src, close_depth));
                    pending_fn = None;
                } else if src.1 == NodeKind::Function && opens > 0 && opens == closes {
                    let mut tracker = CStyleFnTracker::new(line_no, depth);
                    tracker.scan_line(line, line_no, LangFlavor::Jvm { is_kotlin }, false);
                    if let Some(node) = raw.get_mut(&src) {
                        if node.complexity.loc == 0 {
                            node.complexity = tracker.finish();
                        }
                    }
                    if let Some(body_off) = trimmed.find('{') {
                        let body = &trimmed[body_off + 1..];
                        let ft = type_field_types.get(&src.3).unwrap_or(&empty_fields);
                        for callee in jvm_calls(body, ft) {
                            pending_calls.push((src.clone(), callee));
                        }
                        if let Some(node) = raw.get_mut(&src) {
                            node.tokens.extend(tokenize(body));
                        }
                    }
                    pending_fn = None;
                } else if src.1 == NodeKind::Function && is_kotlin && trimmed.contains('=') {
                    if let Some(eq_off) = trimmed.find('=') {
                        let expr = &trimmed[eq_off + 1..];
                        let ft = type_field_types.get(&src.3).unwrap_or(&empty_fields);
                        for callee in jvm_calls(expr, ft) {
                            pending_calls.push((src.clone(), callee));
                        }
                        if let Some(node) = raw.get_mut(&src) {
                            node.tokens.extend(tokenize(expr));
                        }
                    }
                    pending_fn = None;
                } else if src.1 == NodeKind::Function && !trimmed.contains(';') {
                    pending_fn = Some((src, line_no));
                } else {
                    pending_fn = None;
                }
            } else {
                pending_doc.clear();
                if let Some((key, decl_line)) = pending_fn.take() {
                    if opens > closes {
                        let close_depth = depth + opens - closes;
                        let mut tracker = CStyleFnTracker::new(decl_line, depth);
                        tracker.scan_line(line, line_no, LangFlavor::Jvm { is_kotlin }, false);
                        fn_trackers.push((key.clone(), tracker));
                        tracker_pushed_this_line = true;
                        stack.push((key, close_depth));
                    } else if opens > 0 && opens == closes {
                        let mut tracker = CStyleFnTracker::new(decl_line, depth);
                        tracker.scan_line(line, line_no, LangFlavor::Jvm { is_kotlin }, false);
                        if let Some(node) = raw.get_mut(&key) {
                            if node.complexity.loc == 0 {
                                node.complexity = tracker.finish();
                            }
                        }
                        if let Some(body_off) = trimmed.find('{') {
                            let body = &trimmed[body_off + 1..];
                            let ft = type_field_types.get(&key.3).unwrap_or(&empty_fields);
                            for callee in jvm_calls(body, ft) {
                                pending_calls.push((key.clone(), callee));
                            }
                            if let Some(node) = raw.get_mut(&key) {
                                node.tokens.extend(tokenize(body));
                            }
                        }
                    } else if is_kotlin && trimmed.contains('=') {
                        if let Some(eq_off) = trimmed.find('=') {
                            let expr = &trimmed[eq_off + 1..];
                            let ft = type_field_types.get(&key.3).unwrap_or(&empty_fields);
                            for callee in jvm_calls(expr, ft) {
                                pending_calls.push((key.clone(), callee));
                            }
                        }
                    } else if !trimmed.ends_with(';') && !trimmed.starts_with('}') {
                        pending_fn = Some((key, decl_line));
                    }
                }
            }

            if !tracker_pushed_this_line {
                if let Some((_, tracker)) = fn_trackers.last_mut() {
                    tracker.scan_line(line, line_no, LangFlavor::Jvm { is_kotlin }, false);
                }
            }

            let current_fn = stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Function)
                .map(|(k, _)| k.clone());
            if let Some(caller) = current_fn {
                if declared.as_ref() != Some(&caller) {
                    let ft = type_field_types.get(&caller.3).unwrap_or(&empty_fields);
                    for callee in jvm_calls(trimmed, ft) {
                        pending_calls.push((caller.clone(), callee));
                    }
                }
                if let Some(node) = raw.get_mut(&caller) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else if let Some((top, _)) = stack.last().cloned() {
                if matches!(top.1, NodeKind::Type | NodeKind::Trait) && declared.is_none() {
                    if let Some((fname, fty)) = extract_jvm_field_type(trimmed, is_kotlin) {
                        type_field_types
                            .entry(top.2.clone())
                            .or_default()
                            .insert(fname, fty);
                    }
                }
                if let Some(node) = raw.get_mut(&top) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else if let Some(file_node) = raw.get_mut(&file_key) {
                file_node.tokens.extend(tokenize(trimmed));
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

    assemble_graph_with_resolution(raw, pending_calls, pending_imports, extra_edges, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_report;
    use std::fs;

    fn write_jvm_fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rulite-codegraph-jvm-fixture-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/main/kotlin/demo")).unwrap();
        fs::create_dir_all(dir.join("src/main/java/demo")).unwrap();

        fs::write(
            dir.join("src/main/kotlin/demo/Planner.kt"),
            r#"
package demo

import demo.Retriever
import demo.SearchPort

/** Plans bug fixes using retrieved context. */
interface Planner {
    fun buildPlan(issue: String): String
}

class FixPlanner(private val search: SearchPort) : Planner, BaseAgent() {
    fun planNext(title: String): String {
        return formatScope(title)
    }

    private fun formatScope(raw: String): String {
        return raw.trim()
    }
}

object BaseAgent {
    fun health(): String {
        return "ok"
    }
}
"#,
        )
        .unwrap();

        fs::write(
            dir.join("src/main/java/demo/SearchPort.java"),
            r#"
package demo;

public interface SearchPort {
    String findRelated(String query);
}
"#,
        )
        .unwrap();

        fs::write(
            dir.join("src/main/java/demo/Retriever.java"),
            r#"
package demo;

import demo.Planner;

public class Retriever implements SearchPort {
    public String findRelated(String query) {
        return normalizeQuery(query);
    }

    private String normalizeQuery(String q) {
        return q.toLowerCase();
    }
}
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
    fn jvm_fixture_nodes_edges_and_determinism() {
        let dir = write_jvm_fixture("basic");
        let g = ingest_jvm_dir(&dir).unwrap();

        let names: Vec<&str> = (0..g.node_count() as u32).map(|i| g.name_of(i)).collect();
        for want in [
            "Planner",
            "FixPlanner",
            "BaseAgent",
            "SearchPort",
            "Retriever",
            "planNext",
            "formatScope",
            "findRelated",
            "normalizeQuery",
        ] {
            assert!(names.contains(&want), "missing node {want}: {names:?}");
        }

        assert!(has_edge(&g, "planNext", EdgeKind::Calls, "formatScope"));
        assert!(has_edge(
            &g,
            "findRelated",
            EdgeKind::Calls,
            "normalizeQuery"
        ));
        assert!(has_edge(&g, "FixPlanner", EdgeKind::Inherits, "Planner"));
        assert!(has_edge(&g, "Retriever", EdgeKind::Inherits, "SearchPort"));
        assert!(has_edge(
            &g,
            "src/main/kotlin/demo/Planner.kt",
            EdgeKind::Imports,
            "Retriever"
        ));

        let r1 = build_report(&g).to_json();
        let g2 = ingest_jvm_dir(&dir).unwrap();
        let r2 = build_report(&g2).to_json();
        assert_eq!(r1, r2, "JVM ingest must be byte-deterministic");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jvm_ignores_anonymous_objects_nested_java_calls_and_non_utf8() {
        let dir =
            std::env::temp_dir().join(format!("rulite-codegraph-jvm-edge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("Edge.kt"),
            r#"
interface Factory
interface Listener
class Host {
    companion object : Factory {
        fun build() {
            val l = object : Listener {
                fun onEvent() {}
            }
        }
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("JavaEdge.java"),
            r#"
public class JavaEdge {
    public void run() {
        Thread t = new Thread(new Runnable() {
            public void innerRun() {}
        });
        else if (check(1)) { return; }
        Runnable r = Host::health;
    }
}
"#,
        )
        .unwrap();
        fs::write(dir.join("Bad.kt"), [0xFF, 0xFE, 0x00, 0x41]).unwrap();

        let g = ingest_jvm_dir(&dir).unwrap();
        let types: Vec<&str> = (0..g.node_count() as u32)
            .filter(|&i| g.kind_of(i) == NodeKind::Type)
            .map(|i| g.name_of(i))
            .collect();
        assert!(types.contains(&"Host"));
        assert!(types.contains(&"JavaEdge"));
        // Anonymous `object : Listener` / `companion object : Factory` must not declare phantom types.
        assert!(!types.contains(&"Listener"));
        assert!(!types.contains(&"Factory"));

        let fns: Vec<&str> = (0..g.node_count() as u32)
            .filter(|&i| g.kind_of(i) == NodeKind::Function)
            .map(|i| g.name_of(i))
            .collect();
        assert!(fns.contains(&"build"));
        assert!(fns.contains(&"run"));
        assert!(!fns.contains(&"check"));
        assert!(!fns.contains(&"Runnable"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jvm_qualified_method_calls_not_dropped_by_bare_stdlib_filter() {
        let g = ingest_jvm_files(&[
            (
                "src/auth/Auth.kt".into(),
                r#"
package app.auth
interface Authenticator {
    fun check(token: String): Boolean
}
class JwtAuth : Authenticator {
    override fun check(token: String): Boolean = token.isNotEmpty()
    fun apply(token: String): Boolean = check(token)
}
"#
                .into(),
            ),
            (
                "src/billing/Billing.java".into(),
                r#"
package app.billing;
import app.auth.JwtAuth;
public class Billing {
    private final JwtAuth auth = new JwtAuth();
    public int charge(String token, int amount) {
        require(amount > 0);
        if (!auth.check(token)) return 0;
        if (!auth.apply(token)) return 0;
        return amount;
    }
}
"#
                .into(),
            ),
        ]);
        assert!(
            has_edge(&g, "charge", EdgeKind::Calls, "check"),
            "receiver-qualified auth.check(token) must be captured"
        );
        assert!(
            has_edge(&g, "charge", EdgeKind::Calls, "apply"),
            "receiver-qualified auth.apply(token) must be captured"
        );
        assert!(
            !jvm_call_names("require(amount > 0);").contains(&"require".to_string()),
            "bare stdlib require(...) must remain filtered"
        );
        assert!(
            !jvm_call_names("if (x) { return(y); }").contains(&"if".to_string()),
            "keywords must remain filtered"
        );
        assert!(
            !jvm_call_names("obj.class()").contains(&"class".to_string()),
            "keywords must remain filtered even when dot-qualified"
        );
    }
}
