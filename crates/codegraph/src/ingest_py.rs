//! Python ingest frontend for `rulite-codegraph` (issue #237).
//!
//! Pure-Rust, zero-unsafe, WASM-safe, deterministic frontend over `.py` sources:
//! - per file: `NodeKind::File` (line 1);
//! - `__init__.py` package directory: `NodeKind::Module`;
//! - `def name(` / `async def name(` -> `NodeKind::Function` (exact 1-based line);
//! - `class Name(Base1, Base2):` -> `NodeKind::Type` + `EdgeKind::Inherits`;
//! - `import a, b` / `from pkg.mod import X, Y as Z` -> `EdgeKind::Imports`;
//! - call-shaped identifiers inside indentation-tracked function bodies -> `EdgeKind::Calls`.
//!
//! Feeds [`crate::assemble_graph`], producing the identical schema and determinism
//! guarantees as the Rust, TypeScript, and JVM frontends.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::chunks::parse_chunks;
use crate::complexity::PyFnTracker;
use crate::lexical::{is_ident, leading_ident, param_list, split_top_level, Binding, Lexical};
use crate::tokens::Tokens;
use crate::{
    assemble_graph_with_resolution, CallTarget, CodeGraph, EdgeKind, FnComplexity, NodeKey,
    NodeKind, RawNode, ResolvedCall,
};

const SKIP_DIRS: &[&str] = &[
    "__pycache__",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "target",
    "dist",
    "build",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
];

const NOT_CALLS: &[&str] = &[
    "if",
    "elif",
    "else",
    "for",
    "while",
    "with",
    "try",
    "except",
    "finally",
    "return",
    "yield",
    "raise",
    "assert",
    "del",
    "pass",
    "break",
    "continue",
    "lambda",
    "def",
    "async",
    "await",
    "class",
    "import",
    "from",
    "as",
    "and",
    "or",
    "not",
    "in",
    "is",
    "print",
    "len",
    "range",
    "enumerate",
    "zip",
    "map",
    "filter",
    "sorted",
    "reversed",
    "sum",
    "min",
    "max",
    "any",
    "all",
    "abs",
    "round",
    "int",
    "float",
    "str",
    "bool",
    "bytes",
    "list",
    "dict",
    "set",
    "tuple",
    "frozenset",
    "object",
    "type",
    "isinstance",
    "issubclass",
    "hasattr",
    "getattr",
    "setattr",
    "delattr",
    "super",
    "open",
    "repr",
    "hash",
    "id",
    "iter",
    "next",
    "callable",
    "staticmethod",
    "classmethod",
    "property",
    "Exception",
    "ValueError",
    "TypeError",
    "KeyError",
    "RuntimeError",
    "AttributeError",
    "IndexError",
    "NotImplementedError",
];

fn collect_py_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    crate::walk_files(
        root,
        |d| SKIP_DIRS.contains(&d),
        |p| p.extension().is_some_and(|e| e == "py"),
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

/// Strip Python `#` line comments outside single/double quotes.
fn strip_py_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' && (in_sq || in_dq) {
            escaped = true;
            continue;
        }
        if b == b'\'' && !in_dq {
            in_sq = !in_sq;
        } else if b == b'"' && !in_sq {
            in_dq = !in_dq;
        } else if b == b'#' && !in_sq && !in_dq {
            return &line[..i];
        }
    }
    line
}

/// `line` with the contents of its strings blanked.
fn blank_py_strings(line: &str) -> Cow<'_, str> {
    if !line.contains(['"', '\'']) {
        return Cow::Borrowed(line);
    }
    let mut quote = None;
    let mut escaped = false;
    let blank = |c: char| match quote {
        Some(q) if c != q || escaped => {
            escaped = c == '\\' && !escaped;
            ' '
        }
        Some(_) => {
            quote = None;
            c
        }
        None => {
            quote = Some(c).filter(|c| matches!(c, '"' | '\''));
            c
        }
    };
    Cow::Owned(line.chars().map(blank).collect())
}

/// What one pass over a line of code, its strings blanked, finds.
#[derive(Default)]
struct LineScan {
    /// It has a ` = `.
    assigns: bool,
    /// It has a ` for `.
    loops: bool,
}

/// Scan `code` and keep `open_brackets`, the brackets open so far, up to date.
fn scan_py_line(code: &str, open_brackets: &mut i32) -> LineScan {
    let bytes = code.as_bytes();
    let mut found = LineScan::default();
    for (at, b) in bytes.iter().enumerate() {
        match b {
            b'(' | b'[' | b'{' => *open_brackets += 1,
            b')' | b']' | b'}' => *open_brackets = (*open_brackets - 1).max(0),
            b' ' => match bytes.get(at + 1) {
                Some(b'=') => found.assigns |= bytes.get(at + 2) == Some(&b' '),
                Some(b'f') => found.loops |= bytes[at..].starts_with(b" for "),
                _ => {}
            },
            _ => {}
        }
    }
    found
}

fn leading_indent(line: &str) -> usize {
    let mut n = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => n += 1,
            b'\t' => n += 4,
            _ => break,
        }
    }
    n
}

/// True when `head` ends with a `super()` or `super(Type, self)` call.
fn ends_with_super(head: &str) -> bool {
    // The arguments hold no brackets, so the call is short: do not scan a long line back.
    let tail = head.as_bytes()[head.len().saturating_sub(256)..].trim_ascii_end();
    let Some(args) = tail.strip_suffix(b")") else {
        return false;
    };
    let Some(open) = args.iter().rposition(|b| matches!(b, b'(' | b')')) else {
        return false;
    };
    let before = args[..open].strip_suffix(b"super");
    args[open] == b'('
        && before.is_some_and(|b| {
            b.last()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | 0x80..)))
        })
}

fn py_calls(line: &str) -> Vec<ResolvedCall> {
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
                    let is_super_call = recv.is_empty() && ends_with_super(&line[..r_end]);
                    if is_super_call || (!chained && matches!(recv, "self" | "cls")) {
                        ResolvedCall {
                            name: word.to_string(),
                            qualifier: None,
                            same_file_only: false,
                            same_scope_only: true,
                            is_other_receiver: false,
                            target: if is_super_call {
                                CallTarget::Ancestor
                            } else {
                                CallTarget::Any
                            },
                        }
                    } else if !chained && recv.chars().next().is_some_and(char::is_uppercase) {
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

fn bind_py_params(lexical: &mut Lexical, params: &str) {
    for param in split_top_level(params) {
        let name = leading_ident(param.trim_start().trim_start_matches('*'));
        // `heappush=heapq.heappush` is still that function.
        let default = param.split_once('=').map_or("", |(_, value)| value.trim());
        if is_ident(name) && default.rsplit('.').next() != Some(name) {
            lexical.bind(name, Binding::Opaque);
        }
    }
}

/// `a`, `a, b`, `(a, *b)` or `a: T`; `None` for anything that is not plain names.
fn py_target_names(target: &str) -> Option<Vec<&str>> {
    let target = target.trim();
    if let Some((name, _)) = target.split_once(':') {
        return is_ident(name.trim()).then(|| vec![name.trim()]);
    }
    let list = target
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(target);
    list.split(',')
        .map(|n| n.trim().trim_start_matches('*'))
        .filter(|n| !n.is_empty())
        .map(|n| is_ident(n).then_some(n))
        .collect()
}

/// Record what one line of a function body binds: `=` (with spaces around it, as keyword
/// arguments have none), `for`, `as`, `global` and `nonlocal`. Python scopes a name to
/// the whole function. `scope` is the type around the function.
fn bind_py_line(
    lexical: &mut Lexical,
    line: &str,
    assigns: bool,
    scope: &str,
    imported: &BTreeSet<String>,
) {
    for kw in ["global ", "nonlocal "] {
        if let Some(names) = line.strip_prefix(kw) {
            for name in names.split(',') {
                lexical.bind(name.trim(), Binding::Outer);
            }
            return;
        }
    }
    if assigns {
        bind_py_targets(lexical, line, scope, imported);
    }
    let has_as = ["with ", "async with ", "except "]
        .iter()
        .any(|kw| line.starts_with(kw));
    if has_as {
        for name in line.split(" as ").skip(1).map(leading_ident) {
            if is_ident(name) {
                lexical.bind(name, Binding::Opaque);
            }
        }
    }
    let loop_line = line.strip_prefix("async ").unwrap_or(line);
    if let Some(after_for) = loop_line.strip_prefix("for ") {
        for name in py_loop_names(after_for) {
            lexical.bind(name, Binding::Opaque);
        }
    }
}

/// Bind the names in `a = b, c = value`.
fn bind_py_targets(lexical: &mut Lexical, line: &str, scope: &str, imported: &BTreeSet<String>) {
    let mut targets: Vec<&str> = Vec::new();
    let mut value = line;
    while let Some((left, rest)) = value.split_once(" = ") {
        let Some(names) = py_target_names(left) else {
            break;
        };
        targets.extend(names);
        value = rest.trim();
    }
    let member = value.rsplit_once('.').filter(|(_, m)| is_ident(m));
    for name in targets {
        match member {
            Some(("self" | "cls", method)) => {
                let (scope, method) = (scope.to_string(), method.to_string());
                lexical.bind(
                    name,
                    Binding::OwnMethod {
                        scope,
                        name: method,
                    },
                );
            }
            // `cast = typing.cast` is still that function.
            Some((module, f)) if f == name && imported.contains(module) => {}
            _ => lexical.bind(name, Binding::Opaque),
        }
    }
}

/// The names between a `for ` and its ` in `.
fn py_loop_names(after_for: &str) -> Vec<&str> {
    after_for
        .split_once(" in ")
        .and_then(|(target, _)| py_target_names(target))
        .unwrap_or_default()
}

/// Record the local names an `import` line introduces. A name a function imports stays
/// that import, whatever a fallback (`except ImportError: step = None`) assigns to it.
fn import_py_names(lexical: &mut Lexical, imported: &mut BTreeSet<String>, line: &str) {
    let names = line
        .split_once("import ")
        .map_or("", |(_, names)| names)
        .trim_matches(['(', ')', ' ']);
    for item in names.split(',') {
        let path = item.split_whitespace().last().unwrap_or("");
        lexical.bind(leading_ident(path), Binding::Outer);
        imported.insert(path.to_string());
    }
}

fn parse_py_imports(trimmed: &str, out: &mut Vec<String>) {
    if let Some(rest) = trimmed.strip_prefix("from ") {
        if let Some((module_part, import_part)) = rest.split_once(" import ") {
            let mod_leaf = module_part
                .trim()
                .trim_start_matches('.')
                .rsplit('.')
                .next()
                .unwrap_or("");
            if is_valid_ident(mod_leaf) {
                out.push(mod_leaf.to_string());
            }
            let cleaned = import_part
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')');
            for item in cleaned.split(',') {
                let sym = item
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches('*');
                if is_valid_ident(sym) {
                    out.push(sym.to_string());
                }
            }
        }
    } else if let Some(rest) = trimmed.strip_prefix("import ") {
        for item in rest.split(',') {
            let target = item.split_whitespace().next().unwrap_or("");
            let leaf = target.rsplit('.').next().unwrap_or("");
            if is_valid_ident(leaf) {
                out.push(leaf.to_string());
            }
        }
    }
}

fn parse_py_class(trimmed: &str) -> Option<(String, Vec<String>)> {
    let rest = trimmed.strip_prefix("class ")?.trim();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if !is_valid_ident(name) {
        return None;
    }
    let mut bases = Vec::new();
    let after = rest[end..].trim();
    if let Some(paren) = after.strip_prefix('(') {
        if let Some(close) = paren.find(')') {
            for base in paren[..close].split(',') {
                let b = base
                    .trim()
                    .split('[')
                    .next()
                    .unwrap_or("")
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .trim();
                if is_valid_ident(b) && b != "object" && b != "ABC" && b != "Protocol" {
                    bases.push(b.to_string());
                }
            }
        }
    }
    Some((name.to_string(), bases))
}

fn unclosed_triple_quote(trimmed: &str) -> Option<&'static str> {
    for delim in ["\"\"\"", "'''"] {
        let count = trimmed.matches(delim).count();
        if count % 2 == 1 {
            return Some(delim);
        }
    }
    None
}

/// For a single-line Python `def foo(...): <stmt>`, return `Some(<stmt>)`.
fn py_single_line_def_body(trimmed: &str) -> Option<&str> {
    let bytes = trimmed.as_bytes();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut seen_paren = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => {
                paren += 1;
                seen_paren = true;
            }
            b')' => paren -= 1,
            b'[' => bracket += 1,
            b']' => bracket -= 1,
            b':' if seen_paren && paren <= 0 && bracket <= 0 => {
                let after = trimmed[i + 1..].trim();
                if !after.is_empty() {
                    return Some(after);
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

fn parse_py_def(trimmed: &str) -> Option<String> {
    let rest = trimmed
        .strip_prefix("async def ")
        .or_else(|| trimmed.strip_prefix("def "))?
        .trim();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if is_valid_ident(name) && rest[end..].trim_start().starts_with('(') {
        Some(name.to_string())
    } else {
        None
    }
}

/// Ingest all `.py` files under `root` into a deterministic [`CodeGraph`].
pub fn ingest_py_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let files = collect_py_files(root)?;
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
    Ok(ingest_py_files(&loaded))
}

/// What the files of one chunk declare and refer to.
#[derive(Default)]
struct PyChunkParsed {
    raw: BTreeMap<NodeKey, RawNode>,
    pending_calls: Vec<(NodeKey, ResolvedCall)>,
    pending_imports: Vec<(NodeKey, String)>,
    pending_inherits: Vec<(NodeKey, String)>,
}

fn parse_py_slice(ordered: &[(String, &str)]) -> PyChunkParsed {
    let PyChunkParsed {
        mut raw,
        mut pending_calls,
        mut pending_imports,
        mut pending_inherits,
    } = PyChunkParsed::default();

    for (rel, src) in ordered {
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone(), String::new());
        raw.entry(file_key.clone()).or_insert_with(|| RawNode {
            tokens: Tokens::of(rel),
            line: 0,
            complexity: FnComplexity::default(),
        });

        let rel_path = Path::new(rel);
        if rel_path.file_name().is_some_and(|n| n == "__init__.py") {
            if let Some(pkg) = rel_path
                .parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().to_string())
            {
                if is_valid_ident(&pkg) {
                    let mod_key: NodeKey =
                        (rel.clone(), NodeKind::Module, pkg.clone(), String::new());
                    raw.entry(mod_key).or_insert_with(|| RawNode {
                        tokens: Tokens::of(&pkg),
                        line: 1,
                        complexity: FnComplexity::default(),
                    });
                }
            }
        }

        // Indentation scope stack: (node_key, declaration_indent)
        let mut scope_stack: Vec<(NodeKey, usize)> = Vec::new();
        let mut fn_trackers: Vec<(NodeKey, PyFnTracker)> = Vec::new();
        let mut in_triple: Option<&'static str> = None;
        let mut in_def_sig = false;
        let mut import_buf = String::new();
        let mut import_paren_depth: i32 = 0;
        let mut lexical = Lexical::default();
        let mut imported: BTreeSet<String> = BTreeSet::new();
        // Brackets open at the start of the line: what is in them binds nothing.
        let mut open_brackets = 0i32;
        let first_call = pending_calls.len();

        for (line_idx, raw_line) in src.lines().enumerate() {
            let line_no = (line_idx + 1) as u32;
            let trimmed_raw = raw_line.trim();
            if trimmed_raw.is_empty() {
                continue;
            }
            if let Some(delim) = in_triple {
                if trimmed_raw.contains(delim) {
                    in_triple = None;
                }
                continue;
            }
            let code = strip_py_comment(raw_line);
            let trimmed = code.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Detect triple-quoted strings both standalone (`"""...`) and assigned/raw (`DOC = """`, `RAW = r"""`).
            if let Some(delim) = unclosed_triple_quote(trimmed) {
                in_triple = Some(delim);
                continue;
            }
            if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
                continue;
            }

            // Continue multi-line parenthesized `from ... import (\n ... \n)`
            if !import_buf.is_empty() {
                import_buf.push(' ');
                import_buf.push_str(trimmed);
                import_paren_depth +=
                    trimmed.matches('(').count() as i32 - trimmed.matches(')').count() as i32;
                if import_paren_depth <= 0 {
                    let mut syms = Vec::new();
                    parse_py_imports(&import_buf, &mut syms);
                    import_py_names(&mut lexical, &mut imported, &import_buf);
                    for sym in syms {
                        pending_imports.push((file_key.clone(), sym));
                    }
                    import_buf.clear();
                    import_paren_depth = 0;
                }
                continue;
            }

            // Skip continuation lines of a multi-line `def foo(\n a,\n b,\n):` signature
            // without popping `foo` off `scope_stack` when `):` is at column 0.
            if in_def_sig {
                bind_py_params(&mut lexical, param_list(&format!("({trimmed}")));
                if trimmed.ends_with(':') {
                    in_def_sig = false;
                }
                continue;
            }

            let indent = leading_indent(raw_line);
            while let Some(&(_, decl_indent)) = scope_stack.last() {
                if indent <= decl_indent {
                    let (popped_key, _) = scope_stack.pop().expect("non-empty scope_stack");
                    if popped_key.1 == NodeKind::Function {
                        lexical.leave(pending_calls.len());
                    }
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

            if trimmed.starts_with("import ") || trimmed.starts_with("from ") {
                let p_delta =
                    trimmed.matches('(').count() as i32 - trimmed.matches(')').count() as i32;
                if p_delta > 0 {
                    import_buf.push_str(trimmed);
                    import_paren_depth = p_delta;
                } else {
                    let mut syms = Vec::new();
                    parse_py_imports(trimmed, &mut syms);
                    import_py_names(&mut lexical, &mut imported, trimmed);
                    for sym in syms {
                        pending_imports.push((file_key.clone(), sym));
                    }
                }
                continue;
            }

            if let Some((cls_name, bases)) = parse_py_class(trimmed) {
                open_brackets = 0;
                let key: NodeKey = (rel.clone(), NodeKind::Type, cls_name.clone(), String::new());
                raw.entry(key.clone()).or_insert_with(|| RawNode {
                    tokens: Tokens::of(&cls_name),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
                for base in bases {
                    pending_inherits.push((key.clone(), base));
                }
                scope_stack.push((key, indent));
                continue;
            }

            if let Some(fn_name) = parse_py_def(trimmed) {
                open_brackets = 0;
                let scope = scope_stack
                    .iter()
                    .rev()
                    .find(|(k, _)| k.1 == NodeKind::Type)
                    .map(|(k, _)| k.2.clone())
                    .unwrap_or_default();
                let key: NodeKey = (rel.clone(), NodeKind::Function, fn_name.clone(), scope);
                if let Some((parent, _)) = scope_stack.last() {
                    if parent.1 == NodeKind::Function {
                        lexical.bind_nested_fn(&key);
                    }
                }
                raw.entry(key.clone()).or_insert_with(|| RawNode {
                    tokens: Tokens::of(&fn_name),
                    line: line_no,
                    complexity: FnComplexity::default(),
                });
                if let Some(body) = py_single_line_def_body(trimmed) {
                    let mut tracker = PyFnTracker::new(line_no);
                    tracker.scan_line(body, indent + 4, line_no);
                    if let Some(node) = raw.get_mut(&key) {
                        if node.complexity.loc == 0 {
                            node.complexity = tracker.finish();
                        }
                        node.tokens.add(body);
                    }
                    lexical.enter(pending_calls.len(), true);
                    bind_py_params(&mut lexical, param_list(trimmed));
                    for callee in py_calls(body) {
                        pending_calls.push((key.clone(), callee));
                    }
                    lexical.leave(pending_calls.len());
                } else {
                    if !trimmed.ends_with(':') {
                        in_def_sig = true;
                    }
                    fn_trackers.push((key.clone(), PyFnTracker::new(line_no)));
                    scope_stack.push((key, indent));
                    lexical.enter(pending_calls.len(), true);
                    bind_py_params(&mut lexical, param_list(trimmed));
                }
                continue;
            }

            if let Some((_, tracker)) = fn_trackers.last_mut() {
                tracker.scan_line(trimmed, indent, line_no);
            }

            let code = blank_py_strings(trimmed);
            let starts_statement = open_brackets == 0;
            let found = scan_py_line(&code, &mut open_brackets);
            if let Some((top, _)) = scope_stack.last() {
                if top.1 == NodeKind::Function && starts_statement {
                    bind_py_line(&mut lexical, &code, found.assigns, &top.3, &imported);
                }
            }
            let current_fn = scope_stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Function);
            if let Some((caller, _)) = current_fn {
                // The variables of a comprehension live on its line only.
                let inner: Vec<&str> = if found.loops {
                    let loops = code.split(" for ").skip(1);
                    loops.flat_map(py_loop_names).collect()
                } else {
                    Vec::new()
                };
                let has_inner = !inner.is_empty();
                if has_inner {
                    lexical.enter(pending_calls.len(), false);
                    for name in inner {
                        lexical.bind(name, Binding::Opaque);
                    }
                }
                for callee in py_calls(trimmed) {
                    pending_calls.push((caller.clone(), callee));
                }
                if has_inner {
                    lexical.leave(pending_calls.len());
                }
                if let Some(node) = raw.get_mut(caller) {
                    node.tokens.add(trimmed);
                }
            } else if let Some((top, _)) = scope_stack.last() {
                if let Some(node) = raw.get_mut(top) {
                    node.tokens.add(trimmed);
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
        lexical.resolve(&mut pending_calls, first_call, &raw, |(caller, call)| {
            (caller, call)
        });
    }
    PyChunkParsed {
        raw,
        pending_calls,
        pending_imports,
        pending_inherits,
    }
}

/// Pure in-memory, WASM-safe Python ingest over `(relative_path, source_text)` pairs.
pub fn ingest_py_files(files: &[(String, String)]) -> CodeGraph {
    let mut ordered: Vec<(String, &str)> = files
        .iter()
        .map(|(p, text)| (p.replace('\\', "/"), text.as_str()))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    let mut parsed = PyChunkParsed::default();
    for part in parse_chunks(&ordered, parse_py_slice) {
        parsed.raw.extend(part.raw);
        parsed.pending_calls.extend(part.pending_calls);
        parsed.pending_imports.extend(part.pending_imports);
        parsed.pending_inherits.extend(part.pending_inherits);
    }
    let PyChunkParsed {
        raw,
        pending_calls,
        pending_imports,
        pending_inherits,
    } = parsed;

    // Resolve class inheritance against declared Type nodes (same-file preferred, else first).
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
    fn py_fixture_nodes_edges_lines_and_determinism() {
        let dir = std::env::temp_dir().join(format!("rulite-py-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("pkg")).unwrap();
        fs::write(dir.join("pkg/__init__.py"), "from .core import Engine\n").unwrap();
        fs::write(
            dir.join("pkg/core.py"),
            r#"
class BaseService:
    def helper(self):
        return 1

class Engine(BaseService):
    async def run(self):
        return self.helper()
"#,
        )
        .unwrap();

        let g1 = ingest_py_dir(&dir).unwrap();
        let g2 = ingest_py_dir(&dir).unwrap();
        assert_eq!(g1, g2, "Python ingest must be deterministic");

        let find = |kind: NodeKind, name: &str| -> u32 {
            (0..g1.node_count() as u32)
                .find(|&id| g1.kind_of(id) == kind && g1.name_of(id) == name)
                .unwrap_or_else(|| panic!("missing {kind:?} {name}"))
        };
        let base_id = find(NodeKind::Type, "BaseService");
        let eng_id = find(NodeKind::Type, "Engine");
        let helper_id = find(NodeKind::Function, "helper");
        let run_id = find(NodeKind::Function, "run");

        assert_eq!(g1.line_of(base_id), 2);
        assert_eq!(g1.line_of(helper_id), 3);
        assert_eq!(g1.line_of(eng_id), 6);
        assert_eq!(g1.line_of(run_id), 7);

        let has_edge = |src: u32, kind: EdgeKind, dst: u32| {
            g1.edges
                .iter()
                .any(|e| e.src == src && e.kind == kind as u32 && e.dst == dst)
        };
        assert!(has_edge(eng_id, EdgeKind::Inherits, base_id));
        assert!(has_edge(run_id, EdgeKind::Calls, helper_id));

        let _ = fs::remove_dir_all(&dir);
    }
}
