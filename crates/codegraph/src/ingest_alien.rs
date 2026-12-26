//! Alien language (`.aln`) ingest frontend — pure-Rust, zero-unsafe,
//! `wasm32-unknown-unknown`-safe, deterministic S-expression reader and
//! static graph extractor.
//!
//! Covers Alien's canonical `.aln` surface syntax:
//! - per file: `NodeKind::File` (`line = 0`, matching Rust/TS/Go/Py/C++/PHP/JVM);
//! - `(module <name> ...)`: `NodeKind::Module`;
//! - `(def ...)`, `(def- ...)`, `(defun ...)`, `(defun-local ...)`,
//!   `(defmacro ...)`, `(extern-c ...)`: `NodeKind::Function` with 1-based
//!   `line`, enclosing `scope` (for `trait` and `impl` methods), and AST-level
//!   [`FnComplexity`] (`cyclomatic`, `cognitive`, `max_loop_depth`, `loc`);
//! - `(struct ...)`, `(defstruct ...)`, `(data ...)`, `(type ...)`,
//!   `(newtype ...)`: `NodeKind::Type` (plus auto-generated constructors,
//!   predicates, accessors, and `-with-` updaters mapped to `EdgeKind::Uses`);
//! - `(trait (<Name> ...) [:super ...] ...)`: `NodeKind::Trait`, supertrait
//!   `EdgeKind::Inherits`, and scoped method declarations/defaults;
//! - `(impl [(...)] (<Trait> <Target> ...) ...)`: `EdgeKind::Inherits`
//!   (`Target -> Trait`) and scoped `Target::Trait` method functions;
//! - `(import <mod> [:as <alias>] [:only (...)])`: `EdgeKind::Imports` and
//!   strict module/alias-aware call & type resolution (supporting both modular
//!   `(module ...)`/`(import ...)` codebases and flat same-directory units
//!   while blocking phantom cross-module edges and special-form noise).
//!
//! The S-expression reader is strictly iterative with a hard nesting cap
//! (`MAX_SEXP_DEPTH = 256`), guaranteeing `O(1)` call stack against adversarial
//! deeply nested parentheses.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::complexity::FnComplexity;
use crate::{
    assemble_graph_with_resolution, tokenize, walk_files, CodeGraph, EdgeKind, NodeKey, NodeKind,
    RawNode,
};

const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "vendor",
    "build",
    "dist",
    ".gradle",
];

/// Hard nesting limit for iterative S-expression parsing (bounds AST drop depth to 256).
pub(crate) const MAX_SEXP_DEPTH: usize = 256;

/// Collect `.aln` files under `root` in deterministic sorted order.
pub(crate) fn collect_alien_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    walk_files(
        root,
        |d| SKIP_DIRS.contains(&d) || d.starts_with("cmake-build-"),
        |p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("aln"))
        },
    )
}

// ---------------------------------------------------------------------------
// Iterative, depth-bounded Alien S-expression reader
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) enum Sexp<'a> {
    Atom {
        text: Cow<'a, str>,
        line: u32,
        is_string: bool,
    },
    List {
        items: Vec<Sexp<'a>>,
        start_line: u32,
        end_line: u32,
    },
    Quoted {
        inner: Box<Sexp<'a>>,
        start_line: u32,
        end_line: u32,
        is_quasiquote: bool,
    },
    Unquote {
        inner: Box<Sexp<'a>>,
        start_line: u32,
        end_line: u32,
    },
    /// `#(...)` vector literal: quoted data in Alien, never evaluated as calls.
    Vector { start_line: u32, end_line: u32 },
}

impl<'a> Sexp<'a> {
    pub(crate) fn start_line(&self) -> u32 {
        match self {
            Sexp::Atom { line, .. } => *line,
            Sexp::List { start_line, .. }
            | Sexp::Quoted { start_line, .. }
            | Sexp::Unquote { start_line, .. }
            | Sexp::Vector { start_line, .. } => *start_line,
        }
    }

    pub(crate) fn end_line(&self) -> u32 {
        match self {
            Sexp::Atom { line, .. } => *line,
            Sexp::List { end_line, .. }
            | Sexp::Quoted { end_line, .. }
            | Sexp::Unquote { end_line, .. }
            | Sexp::Vector { end_line, .. } => *end_line,
        }
    }

    pub(crate) fn as_sym(&self) -> Option<&str> {
        match self {
            Sexp::Atom {
                text,
                is_string: false,
                ..
            } => Some(text.as_ref()),
            _ => None,
        }
    }

    pub(crate) fn as_list(&self) -> Option<&[Sexp<'a>]> {
        match self {
            Sexp::List { items, .. } => Some(items.as_slice()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum QuoteKind {
    Quote,
    Quasiquote,
    Unquote,
}

enum ParseFrame<'a> {
    List {
        items: Vec<Sexp<'a>>,
        start_line: u32,
    },
    Quote {
        kind: QuoteKind,
        start_line: u32,
    },
}

fn push_sexp<'a>(top: &mut Vec<Sexp<'a>>, frames: &mut Vec<ParseFrame<'a>>, mut node: Sexp<'a>) {
    loop {
        match frames.pop() {
            Some(ParseFrame::Quote { kind, start_line }) => {
                let end_line = node.end_line().max(start_line);
                node = match kind {
                    QuoteKind::Quote => Sexp::Quoted {
                        inner: Box::new(node),
                        start_line,
                        end_line,
                        is_quasiquote: false,
                    },
                    QuoteKind::Quasiquote => Sexp::Quoted {
                        inner: Box::new(node),
                        start_line,
                        end_line,
                        is_quasiquote: true,
                    },
                    QuoteKind::Unquote => Sexp::Unquote {
                        inner: Box::new(node),
                        start_line,
                        end_line,
                    },
                };
            }
            Some(ParseFrame::List {
                mut items,
                start_line,
            }) => {
                items.push(node);
                frames.push(ParseFrame::List { items, start_line });
                return;
            }
            None => {
                top.push(node);
                return;
            }
        }
    }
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

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn skip_string(src: &str, pos: &mut usize, line: &mut u32) {
    let bytes = src.as_bytes();
    // Assumes bytes[*pos] == b'"'.
    *pos += 1;
    while *pos < bytes.len() {
        let ch = bytes[*pos];
        *pos += 1;
        match ch {
            b'"' => break,
            b'\\' => {
                if *pos < bytes.len() {
                    let esc = bytes[*pos];
                    if esc == b'\n' {
                        *line = line.saturating_add(1);
                        *pos += 1;
                    } else if esc < 0x80 {
                        *pos += 1;
                    } else {
                        *pos = (*pos + utf8_char_len(esc)).min(bytes.len());
                    }
                }
            }
            b'\n' => {
                *line = line.saturating_add(1);
            }
            _ => {}
        }
    }
}

fn read_escaped_symbol<'a>(src: &'a str, pos: &mut usize, line: &mut u32) -> Cow<'a, str> {
    let bytes = src.as_bytes();
    // Assumes bytes[*pos] == b'|'.
    *pos += 1;
    let start = *pos;
    let mut has_escape = false;
    let mut out = String::new();
    while *pos < bytes.len() {
        let ch = bytes[*pos];
        match ch {
            b'|' => {
                let end = *pos;
                *pos += 1;
                return if !has_escape {
                    Cow::Borrowed(truncate_utf8_bytes(&src[start..end], 256))
                } else {
                    Cow::Owned(out)
                };
            }
            b'\\' => {
                if !has_escape {
                    has_escape = true;
                    out.push_str(truncate_utf8_bytes(&src[start..*pos], 256));
                }
                *pos += 1;
                if *pos < bytes.len() {
                    if let Some(c) = src[*pos..].chars().next() {
                        *pos += c.len_utf8();
                        if c == '\n' {
                            *line = line.saturating_add(1);
                        }
                        if out.len() + c.len_utf8() <= 256 {
                            out.push(c);
                        }
                    }
                }
            }
            b'\n' => {
                *line = line.saturating_add(1);
                *pos += 1;
                if has_escape && out.len() < 256 {
                    out.push('\n');
                }
            }
            _ => {
                let len = utf8_char_len(ch);
                let next = (*pos + len).min(bytes.len());
                if has_escape && out.len() + (next - *pos) <= 256 {
                    out.push_str(&src[*pos..next]);
                }
                *pos = next;
            }
        }
    }
    if !has_escape {
        Cow::Borrowed(truncate_utf8_bytes(&src[start..], 256))
    } else {
        Cow::Owned(out)
    }
}

/// Iteratively skip a balanced parenthesized region (starting after the opening `(`).
fn skip_balanced_parens(src: &str, pos: &mut usize, line: &mut u32) {
    let bytes = src.as_bytes();
    let mut depth: usize = 1;
    while *pos < bytes.len() && depth > 0 {
        match bytes[*pos] {
            b';' => {
                while *pos < bytes.len() && bytes[*pos] != b'\n' {
                    *pos += 1;
                }
            }
            b'"' => {
                skip_string(src, pos, line);
            }
            b'|' => {
                let _ = read_escaped_symbol(src, pos, line);
            }
            b'(' => {
                depth = depth.saturating_add(1);
                *pos += 1;
            }
            b')' => {
                depth -= 1;
                *pos += 1;
            }
            b'\n' => {
                *line = line.saturating_add(1);
                *pos += 1;
            }
            _ => {
                *pos += 1;
            }
        }
    }
}

fn is_atom_delim(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | 0x0c | b'(' | b')' | b';' | b'"' | b'\'' | b'`' | b','
    )
}

/// Iteratively parse Alien S-expressions with exact 1-based line tracking and
/// `MAX_SEXP_DEPTH` protection against adversarial nesting.
pub(crate) fn parse_sexps(src: &str) -> Vec<Sexp<'_>> {
    let bytes = src.as_bytes();
    let mut pos: usize = 0;
    let mut line: u32 = 1;
    let mut top: Vec<Sexp<'_>> = Vec::new();
    let mut frames: Vec<ParseFrame<'_>> = Vec::new();

    while pos < bytes.len() {
        let ch = bytes[pos];
        match ch {
            b' ' | b'\t' | b'\r' | 0x0c => {
                pos += 1;
            }
            b'\n' => {
                line = line.saturating_add(1);
                pos += 1;
            }
            b';' => {
                while pos < bytes.len() && bytes[pos] != b'\n' {
                    pos += 1;
                }
            }
            b'#' if pos + 1 < bytes.len() && bytes[pos + 1] == b'(' => {
                let start_line = line;
                pos += 2;
                skip_balanced_parens(src, &mut pos, &mut line);
                push_sexp(
                    &mut top,
                    &mut frames,
                    Sexp::Vector {
                        start_line,
                        end_line: line,
                    },
                );
            }
            b'(' => {
                let start_line = line;
                pos += 1;
                if frames.len() >= MAX_SEXP_DEPTH {
                    skip_balanced_parens(src, &mut pos, &mut line);
                    push_sexp(
                        &mut top,
                        &mut frames,
                        Sexp::List {
                            items: Vec::new(),
                            start_line,
                            end_line: line,
                        },
                    );
                } else {
                    frames.push(ParseFrame::List {
                        items: Vec::new(),
                        start_line,
                    });
                }
            }
            b')' => {
                pos += 1;
                // Discard any dangling reader-quote prefixes before unmatched `)`.
                while matches!(frames.last(), Some(ParseFrame::Quote { .. })) {
                    frames.pop();
                }
                if let Some(ParseFrame::List { items, start_line }) = frames.pop() {
                    push_sexp(
                        &mut top,
                        &mut frames,
                        Sexp::List {
                            items,
                            start_line,
                            end_line: line,
                        },
                    );
                }
            }
            b'\'' => {
                let start_line = line;
                pos += 1;
                if frames.len() < MAX_SEXP_DEPTH {
                    frames.push(ParseFrame::Quote {
                        kind: QuoteKind::Quote,
                        start_line,
                    });
                }
            }
            b'`' => {
                let start_line = line;
                pos += 1;
                if frames.len() < MAX_SEXP_DEPTH {
                    frames.push(ParseFrame::Quote {
                        kind: QuoteKind::Quasiquote,
                        start_line,
                    });
                }
            }
            b',' => {
                let start_line = line;
                pos += 1;
                if pos < bytes.len() && bytes[pos] == b'@' {
                    pos += 1;
                }
                if frames.len() < MAX_SEXP_DEPTH {
                    frames.push(ParseFrame::Quote {
                        kind: QuoteKind::Unquote,
                        start_line,
                    });
                }
            }
            b'"' => {
                let start_line = line;
                skip_string(src, &mut pos, &mut line);
                push_sexp(
                    &mut top,
                    &mut frames,
                    Sexp::Atom {
                        text: Cow::Borrowed(""),
                        line: start_line,
                        is_string: true,
                    },
                );
            }
            b'|' => {
                let start_line = line;
                let text = read_escaped_symbol(src, &mut pos, &mut line);
                push_sexp(
                    &mut top,
                    &mut frames,
                    Sexp::Atom {
                        text,
                        line: start_line,
                        is_string: false,
                    },
                );
            }
            _ => {
                let start_line = line;
                let start = pos;
                while pos < bytes.len() && !is_atom_delim(bytes[pos]) {
                    pos += 1;
                }
                push_sexp(
                    &mut top,
                    &mut frames,
                    Sexp::Atom {
                        text: Cow::Borrowed(&src[start..pos]),
                        line: start_line,
                        is_string: false,
                    },
                );
            }
        }
    }

    // Close any unclosed lists at EOF gracefully.
    while let Some(frame) = frames.pop() {
        match frame {
            ParseFrame::List { items, start_line } => {
                push_sexp(
                    &mut top,
                    &mut frames,
                    Sexp::List {
                        items,
                        start_line,
                        end_line: line,
                    },
                );
            }
            ParseFrame::Quote { .. } => {}
        }
    }

    top
}

// ---------------------------------------------------------------------------
// Alien language constants & helpers
// ---------------------------------------------------------------------------

fn is_alien_special_or_builtin(lower: &str) -> bool {
    matches!(
        lower,
        // Declarations & module forms
        "def"
            | "def-"
            | "defun"
            | "defun-local"
            | "defmacro"
            | "module"
            | "export"
            | "import"
            | "struct"
            | "defstruct"
            | "data"
            | "type"
            | "newtype"
            | "trait"
            | "impl"
            | "extern-c"
            | "export-c"
            | "law"
            // Bindings, closures, control flow, contracts
            | "let"
            | "let*"
            | "bind"
            | "mv-let"
            | "let-mv"
            | "lambda"
            | "fn"
            | "progn"
            | "do"
            | "if"
            | "if-some"
            | "when-some"
            | "if-match"
            | "when-match"
            | "when"
            | "unless"
            | "cond"
            | "case"
            | "match"
            | "recv-match"
            | "and"
            | "or"
            | "not"
            | "quote"
            | "quasiquote"
            | "unquote"
            | "unquote-splicing"
            | "catch-return"
            | "return-val"
            | "unwind-protect"
            | "defer"
            | "with-arena"
            | "par-let"
            | "par-run"
            | "future"
            | "requires"
            | "ensures"
            | "decreases"
            | "assert"
            | "->"
            | "->>"
            | "some->"
            | "some->>"
            | "dyn"
            | "pack-dyn"
            | "record"
            | "tuple"
            | "values"
            | "set!"
            | "while"
            | "for"
            | "loop"
            | "ret"
            // Literals / sentinels
            | "t"
            | "nil"
            | "else"
            | "otherwise"
            | "_"
            | "."
            // Arithmetic, comparisons, bitwise
            | "+"
            | "-"
            | "*"
            | "/"
            | "mod"
            | "rem"
            | "="
            | "=="
            | "!="
            | "/="
            | "<"
            | "<="
            | ">"
            | ">="
            | "eq"
            | "equal"
            | "fx+"
            | "fx-"
            | "fx*"
            | "fx/"
            | "fx%"
            | "fx<"
            | "fx<="
            | "fx>"
            | "fx>="
            | "fx="
            | "fx!="
            | "f64+"
            | "f64-"
            | "f64*"
            | "f64/"
            | "f64<"
            | "f64<="
            | "f64>"
            | "f64>="
            | "f64="
            | "f64!="
            | "int->f64"
            | "f64->int"
            | "f64->str"
            | "number-to-string"
            // Core list / pair / container / predicate builtins
            | "car"
            | "cdr"
            | "cons"
            | "list"
            | "nth"
            | "null"
            | "pairp"
            | "symbolp"
            | "stringp"
            | "numberp"
            | "fixnump"
            | "integerp"
            | "f64p"
            | "vecp"
            | "mapp"
            | "pvecp"
            | "futurep"
            | "functionp"
            | "len"
            | "at"
            | "put"
            | "str"
            | "sym"
            | "int"
            | "f64"
            | "cat"
            | "sub"
            | "byte"
            | "get"
            | "has"
            | "del"
            | "vec"
            | "map"
            | "make-map"
            | "map-get"
            | "map-has"
            | "map-set"
            | "map-keys"
            | "map-del"
            | "vec-len"
            | "vec-ref"
            | "vec-set"
            | "vec-get-or"
            | "vec-push"
            | "pvec"
            | "pvec-len"
            | "pvec-ref"
            | "pvec-push"
            | "reverse"
            | "append"
            | "string-downcase"
            | "string-upcase"
            | "char-code-at"
            // IO / error / actor / HOF builtins
            | "print"
            | "print-err"
            | "write-stdout"
            | "read-file"
            | "write-file"
            | "error"
            | "xa-try"
            | "funcall"
            | "apply"
            | "spawn"
            | "send"
            | "recv"
            | "recv-timeout"
            | "self"
            | "monitor"
            | "pmap"
            | "pmap-vec"
            | "pfold"
            | "parse-lisp"
            | "format-sexp"
    )
}

fn is_builtin_type_name(lower: &str) -> bool {
    matches!(
        lower,
        "i64"
            | "fixnum"
            | "i32"
            | "u64"
            | "u32"
            | "int"
            | "num"
            | "number"
            | "f64"
            | "f32"
            | "bool"
            | "str"
            | "sym"
            | "pid"
            | "any"
            | "void"
            | "c-ptr"
            | "c-str"
            | "vec"
            | "list"
            | "pvec"
            | "map"
            | "pair"
            | "slice"
            | "record"
            | "tuple"
            | "values"
            | "future"
            | "fn"
            | "or"
            | "?"
            | "dyn"
            | "i64-vec"
            | "f64-vec"
            | "f32-vec"
            | "i32-vec"
            | "u8-vec"
            | "strbuf"
            | "nil"
            | "t"
    )
}

fn is_numeric_atom(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes[0].is_ascii_digit() {
        return true;
    }
    if (bytes[0] == b'-' || bytes[0] == b'+') && bytes.len() > 1 && bytes[1].is_ascii_digit() {
        return true;
    }
    false
}

pub(crate) fn ascii_lower_cow(s: &str) -> Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

fn is_callable_prefix(sym: &str) -> bool {
    if sym.is_empty() {
        return false;
    }
    let first = sym.as_bytes()[0];
    if matches!(first, b':' | b'!' | b'&' | b'\'' | b'`' | b',' | b'#') {
        return false;
    }
    !is_numeric_atom(sym)
}

fn strip_type_prefix(sym: &str) -> &str {
    sym.trim_start_matches(['!', '&'])
}

fn is_test_aln_path(rel: &str) -> bool {
    let norm: Cow<'_, str> = if rel.contains('\\') {
        Cow::Owned(rel.replace('\\', "/"))
    } else {
        Cow::Borrowed(rel)
    };
    let mut parts = norm.rsplit('/');
    let file = parts.next().unwrap_or("");
    if parts.any(|seg| seg == "tests" || seg == "__tests__") {
        return true;
    }
    let stem = file.rsplit_once('.').map_or(file, |(b, _)| b);
    let lower = ascii_lower_cow(stem);
    lower.starts_with("test_") || lower.ends_with("_test") || lower.starts_with("check_")
}

fn dir_of_path(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

pub(crate) fn is_capability_or_arrow_token(s: &str) -> bool {
    s == "->" || s.starts_with('!') || s.starts_with(':')
}

/// Check if an S-expression is a capability list such as `(!io !fs)`.
pub(crate) fn is_capability_list(sexp: &Sexp) -> bool {
    let Some(items) = sexp.as_list() else {
        return false;
    };
    !items.is_empty()
        && items
            .iter()
            .all(|it| it.as_sym().is_some_and(|s| s.starts_with('!')))
}

// ---------------------------------------------------------------------------
// Per-file parsed structures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RawCallSite {
    caller: usize,
    /// Optional module/alias prefix from `(alias/fn ...)`, lowercased.
    qualifier: Option<String>,
    /// Lowercased callee function/helper name (without qualifier).
    callee_lower: String,
}

#[derive(Clone, Debug)]
struct RawTypeRef {
    owner: usize,
    qualifier: Option<String>,
    name_lower: String,
}

#[derive(Clone, Debug)]
struct PendingImplInherit {
    type_qualifier: Option<String>,
    type_lower: String,
    trait_qualifier: Option<String>,
    trait_lower: String,
}

#[derive(Default)]
struct FileParsed {
    rel: String,
    dir: String,
    is_test: bool,
    module_name: Option<String>,
    module_key: Option<NodeKey>,
    /// Interned owner `NodeKey`s referenced by index from calls, type refs, and trait supers.
    owners: Vec<NodeKey>,
    /// `alias_lower -> module_name_lower` from `(import mod :as alias)`.
    aliases: BTreeMap<String, String>,
    /// `(module_name_lower, optional :only lowercased symbol filter)`.
    unqualified_imports: BTreeSet<(String, Option<BTreeSet<String>>)>,
    /// Exported symbol names if `(export ...)` appeared in `(module ...)`.
    exported_symbols: Option<BTreeSet<String>>,
    /// All functions declared in this file, keyed by lowercased name.
    local_fns: BTreeMap<String, Vec<NodeKey>>,
    /// Public functions / macros / extern-c / trait methods declared in this file.
    public_fns: BTreeMap<String, NodeKey>,
    /// Declared `NodeKind::Type` nodes keyed by lowercased name.
    local_types: BTreeMap<String, NodeKey>,
    /// Declared `NodeKind::Trait` nodes keyed by lowercased name.
    local_traits: BTreeMap<String, NodeKey>,
    /// Auto-generated struct/data/newtype constructor/predicate/accessor/updater names -> `Type`.
    helper_to_type: BTreeMap<String, NodeKey>,
    raw_calls: Vec<RawCallSite>,
    raw_type_refs: Vec<RawTypeRef>,
    /// `(child_owner_idx, trait_qualifier, trait_lower)` from `(trait ... :super ...)`.
    raw_trait_supers: Vec<(usize, Option<String>, String)>,
    pending_impl_inherits: Vec<PendingImplInherit>,
    /// `(file_key, imported_module_lower)`.
    raw_imports: Vec<(NodeKey, String)>,
}

impl FileParsed {
    fn intern_owner(&mut self, key: NodeKey) -> usize {
        let id = self.owners.len();
        self.owners.push(key);
        id
    }
}

#[derive(Default)]
pub(crate) struct LocalScope {
    counts: BTreeMap<String, usize>,
    trail: Vec<String>,
}

impl LocalScope {
    pub(crate) fn mark(&self) -> usize {
        self.trail.len()
    }

    pub(crate) fn insert(&mut self, name: String) {
        if let Some(cnt) = self.counts.get_mut(&name) {
            *cnt += 1;
        } else {
            self.counts.insert(name.clone(), 1);
        }
        self.trail.push(name);
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.counts.contains_key(name)
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.counts.keys()
    }

    pub(crate) fn rollback(&mut self, mark: usize) {
        while self.trail.len() > mark {
            if let Some(name) = self.trail.pop() {
                if let Some(cnt) = self.counts.get_mut(&name) {
                    if *cnt <= 1 {
                        self.counts.remove(&name);
                    } else {
                        *cnt -= 1;
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct ComplexityAcc<'a> {
    cyclomatic: u16,
    cognitive: u16,
    max_loop_depth: u8,
    /// Lowercased enclosing function name for direct self-recursion detection
    /// (Phase 1: direct unshadowed recursion only; mutual recursion is a follow-up).
    self_fn: Option<&'a str>,
}

impl<'a> ComplexityAcc<'a> {
    fn new(self_fn: Option<&'a str>) -> Self {
        Self {
            cyclomatic: 1,
            cognitive: 0,
            max_loop_depth: 0,
            self_fn,
        }
    }

    fn add_branch(&mut self, nesting: u16) {
        self.cyclomatic = self.cyclomatic.saturating_add(1);
        self.cognitive = self.cognitive.saturating_add(1 + nesting);
    }

    fn add_logical(&mut self, count: u16) {
        self.cyclomatic = self.cyclomatic.saturating_add(count);
        self.cognitive = self.cognitive.saturating_add(1);
    }

    fn add_loop(&mut self, nesting: u16, loop_depth: u8) {
        self.cyclomatic = self.cyclomatic.saturating_add(1);
        self.cognitive = self.cognitive.saturating_add(1 + nesting);
        if loop_depth > self.max_loop_depth {
            self.max_loop_depth = loop_depth;
        }
    }

    /// Record direct self-recursion at `loop_depth` (`enclosing_loop_depth + 1`)
    /// without double-counting sibling recursive arms as nested loops.
    fn add_self_recursion(&mut self, loop_depth: u8) {
        if loop_depth > self.max_loop_depth {
            self.max_loop_depth = loop_depth;
        }
    }
}

fn ensure_node(raw: &mut BTreeMap<NodeKey, RawNode>, key: NodeKey, line: u32) -> &mut RawNode {
    let entry = raw.entry(key.clone()).or_insert_with(|| {
        let mut rn = RawNode {
            tokens: tokenize(&key.2),
            line,
            complexity: FnComplexity::default(),
        };
        rn.tokens.extend(tokenize(&key.0));
        rn
    });
    if entry.line == 0 && line > 0 {
        entry.line = line;
    }
    entry
}

fn split_qualified(sym: &str) -> (Option<String>, String) {
    if let Some((qual, rest)) = sym.rsplit_once('/') {
        if !qual.is_empty() && !rest.is_empty() {
            return (Some(qual.to_ascii_lowercase()), rest.to_ascii_lowercase());
        }
    }
    (None, sym.to_ascii_lowercase())
}

pub(crate) fn split_qualified_cow(sym: &str) -> (Option<Cow<'_, str>>, Cow<'_, str>) {
    if let Some((qual, rest)) = sym.rsplit_once('/') {
        if !qual.is_empty() && !rest.is_empty() {
            return (Some(ascii_lower_cow(qual)), ascii_lower_cow(rest));
        }
    }
    (None, ascii_lower_cow(sym))
}

/// Extract referenced user type/trait names from a type expression such as
/// `Option`, `(Option (Result i64 UserId))`, `(dyn Weight)`, `&Buf`, `!vec`.
fn collect_type_refs(
    sexp: &Sexp<'_>,
    owner: usize,
    tyvars: &BTreeSet<String>,
    out: &mut Vec<RawTypeRef>,
) {
    match sexp {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => {
            let clean = strip_type_prefix(text.as_ref());
            if clean.is_empty()
                || clean.starts_with(':')
                || clean.starts_with('\'')
                || is_numeric_atom(clean)
            {
                return;
            }
            let (qual, name_lower) = split_qualified_cow(clean);
            if qual.is_none()
                && (is_builtin_type_name(name_lower.as_ref())
                    || tyvars.contains(name_lower.as_ref()))
            {
                return;
            }
            out.push(RawTypeRef {
                owner,
                qualifier: qual.map(Cow::into_owned),
                name_lower: name_lower.into_owned(),
            });
        }
        Sexp::List { items, .. } => {
            if items.is_empty() {
                return;
            }
            let head_lower = items[0]
                .as_sym()
                .map(|s| ascii_lower_cow(strip_type_prefix(s)));
            match head_lower.as_deref() {
                // Skip refinement predicates like `(i64 (>= result 0))` or `(i64 p (> p 0))`:
                // only inspect the base type at index 0 (already builtin if i64, or recurse if custom).
                Some("fn") => {
                    // `(fn (A B) R [!e])`
                    if let Some(params) = items.get(1).and_then(Sexp::as_list) {
                        for p in params {
                            collect_type_refs(p, owner, tyvars, out);
                        }
                    }
                    if let Some(ret) = items.get(2) {
                        collect_type_refs(ret, owner, tyvars, out);
                    }
                }
                Some("record") => {
                    // `(record (:k T) (:k :opt T) [&open])`
                    for field in &items[1..] {
                        if let Some(fl) = field.as_list() {
                            if fl.len() >= 2 {
                                let ty_idx = if fl.get(1).and_then(Sexp::as_sym) == Some(":opt") {
                                    2
                                } else {
                                    1
                                };
                                if let Some(ft) = fl.get(ty_idx) {
                                    collect_type_refs(ft, owner, tyvars, out);
                                }
                            }
                        }
                    }
                }
                Some("dyn") => {
                    // `(dyn Weight)` or `(dyn (Store !io))`
                    if let Some(inner) = items.get(1) {
                        collect_type_refs(inner, owner, tyvars, out);
                    }
                }
                Some(
                    "?" | "or" | "tuple" | "values" | "vec" | "list" | "pvec" | "map" | "pair"
                    | "future" | "pid",
                ) => {
                    for arg in &items[1..] {
                        collect_type_refs(arg, owner, tyvars, out);
                    }
                }
                Some(_) => {
                    // Could be `(Option a)`, `(Result i64 str)`, or refined `(i64 (>= result 0))`
                    collect_type_refs(&items[0], owner, tyvars, out);
                    // Only walk type arguments if this isn't a refinement `(Base pred)` where
                    // the second item is a predicate call list like `(>= result 0)`.
                    let looks_refined = items.get(1).and_then(Sexp::as_list).is_some_and(|l| {
                        l.first().and_then(Sexp::as_sym).is_some_and(|h| {
                            is_alien_special_or_builtin(ascii_lower_cow(h).as_ref())
                        })
                    });
                    if !looks_refined {
                        for arg in &items[1..] {
                            collect_type_refs(arg, owner, tyvars, out);
                        }
                    }
                }
                None => {}
            }
        }
        _ => {}
    }
}

/// Extract parameter binder names (into `locals`) and type refs (into `type_refs`)
/// from an Alien parameter list `((x i64) (y (Option str)) &rest args)`.
/// Extract lowercased parameter binder names (into `locals`) without
/// collecting type references (used by `perf_rules`).
pub(crate) fn extract_param_names(param_list: &Sexp<'_>, locals: &mut LocalScope) {
    let Some(items) = param_list.as_list() else {
        if let Some(sym) = param_list.as_sym() {
            if !sym.starts_with('&') && sym != "." {
                locals.insert(sym.to_ascii_lowercase());
            }
        }
        return;
    };
    for p in items {
        match p {
            Sexp::Atom {
                text,
                is_string: false,
                ..
            } => {
                if !text.starts_with('&') && text.as_ref() != "." {
                    locals.insert(text.to_ascii_lowercase());
                }
            }
            Sexp::List { items: pitems, .. } => {
                if let Some(pname) = pitems.first().and_then(Sexp::as_sym) {
                    if !pname.starts_with('&') && pname != "." {
                        locals.insert(pname.to_ascii_lowercase());
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_params(
    param_list: &Sexp<'_>,
    owner: usize,
    tyvars: &BTreeSet<String>,
    locals: &mut LocalScope,
    type_refs: &mut Vec<RawTypeRef>,
) {
    let Some(items) = param_list.as_list() else {
        if let Some(sym) = param_list.as_sym() {
            if !sym.starts_with('&') && sym != "." {
                locals.insert(sym.to_ascii_lowercase());
            }
        }
        return;
    };
    for p in items {
        match p {
            Sexp::Atom {
                text,
                is_string: false,
                ..
            } => {
                if !text.starts_with('&') && text.as_ref() != "." {
                    locals.insert(text.to_ascii_lowercase());
                }
            }
            Sexp::List { items: pitems, .. } => {
                if let Some(pname) = pitems.first().and_then(Sexp::as_sym) {
                    if !pname.starts_with('&') && pname != "." {
                        locals.insert(pname.to_ascii_lowercase());
                    }
                }
                if let Some(pty) = pitems.get(1) {
                    collect_type_refs(pty, owner, tyvars, type_refs);
                }
            }
            _ => {}
        }
    }
}

/// Extract pattern-bound variables (into `locals`) and ADT/type pattern references
/// (into `type_refs`) from an Alien `match` / `if-match` / `recv-match` pattern.
fn collect_pattern_binders(
    pat: &Sexp<'_>,
    owner: usize,
    locals: &mut LocalScope,
    type_refs: &mut Vec<RawTypeRef>,
) {
    match pat {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => {
            let text = text.as_ref();
            let lower = ascii_lower_cow(text);
            if lower == "_"
                || lower == "nil"
                || lower == "t"
                || lower == "else"
                || lower == "otherwise"
                || text.starts_with(':')
                || text.starts_with('&')
                || is_numeric_atom(text)
            {
                return;
            }
            // Capitalized bare symbol in pattern position is typically a 0-ary ADT variant
            // (e.g. `None`, `EmptyData`) rather than a variable binder.
            if text.chars().next().is_some_and(|c| c.is_ascii_uppercase()) || text.contains('/') {
                let (qual, name_lower) = split_qualified_cow(text);
                type_refs.push(RawTypeRef {
                    owner,
                    qualifier: qual.map(Cow::into_owned),
                    name_lower: name_lower.into_owned(),
                });
            } else {
                locals.insert(lower.into_owned());
            }
        }
        Sexp::List { items, .. } => {
            if items.is_empty() {
                return;
            }
            let head = items[0].as_sym().unwrap_or("");
            let head_lower = ascii_lower_cow(head);
            match head_lower.as_ref() {
                "quote" => {}
                ":" => {
                    // Typed pattern `(: pat Type)`
                    if let Some(inner_pat) = items.get(1) {
                        collect_pattern_binders(inner_pat, owner, locals, type_refs);
                    }
                    if let Some(ty) = items.get(2) {
                        let empty = BTreeSet::new();
                        collect_type_refs(ty, owner, &empty, type_refs);
                    }
                }
                "record" => {
                    // `(record (:k pat) (:k) (:k :opt pat) (:k :opt var default) &open)`
                    for f in &items[1..] {
                        if let Some(fl) = f.as_list() {
                            if fl.len() == 1 {
                                if let Some(k) = fl[0].as_sym().and_then(|s| s.strip_prefix(':')) {
                                    locals.insert(k.to_ascii_lowercase());
                                }
                            } else if fl.get(1).and_then(Sexp::as_sym) == Some(":opt") {
                                if let Some(p) = fl.get(2) {
                                    collect_pattern_binders(p, owner, locals, type_refs);
                                }
                            } else if let Some(p) = fl.get(1) {
                                collect_pattern_binders(p, owner, locals, type_refs);
                            }
                        }
                    }
                }
                "or" | "cons" | "list" | "vec" | "tuple" => {
                    for sub in &items[1..] {
                        collect_pattern_binders(sub, owner, locals, type_refs);
                    }
                }
                _ => {
                    // ADT variant or struct constructor pattern `(Some v)` / `(res/Ok x)`
                    if !head.is_empty() && !head.starts_with(':') {
                        let (qual, name_lower) = split_qualified_cow(head);
                        type_refs.push(RawTypeRef {
                            owner,
                            qualifier: qual.map(Cow::into_owned),
                            name_lower: name_lower.into_owned(),
                        });
                    }
                    for sub in &items[1..] {
                        collect_pattern_binders(sub, owner, locals, type_refs);
                    }
                }
            }
        }
        _ => {}
    }
}

fn record_call_symbol(
    sym: &str,
    caller: usize,
    locals: &LocalScope,
    loop_depth: u8,
    comp: &mut ComplexityAcc<'_>,
    out_calls: &mut Vec<RawCallSite>,
) {
    if !is_callable_prefix(sym) {
        return;
    }
    let (qualifier, callee_lower) = split_qualified_cow(sym);
    if qualifier.is_none() {
        if locals.contains(callee_lower.as_ref()) {
            return;
        }
        // Phase 1: direct unshadowed self-recursion counts as `enclosing_loop_depth + 1`
        // without double-counting sibling arms. Mutual recursion is deferred to an SCC pass.
        if comp.self_fn == Some(callee_lower.as_ref()) {
            comp.add_self_recursion(loop_depth.saturating_add(1));
        }
        if is_alien_special_or_builtin(callee_lower.as_ref()) {
            return;
        }
    }
    out_calls.push(RawCallSite {
        caller,
        qualifier: qualifier.map(Cow::into_owned),
        callee_lower: callee_lower.into_owned(),
    });
}

fn collect_tokens_from_sexp(sexp: &Sexp<'_>, tokens: &mut Vec<String>) {
    match sexp {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => {
            if tokens.len() < 512 {
                tokens.extend(tokenize(text.as_ref()));
            }
        }
        Sexp::List { items, .. } => {
            for it in items {
                if tokens.len() >= 512 {
                    break;
                }
                collect_tokens_from_sexp(it, tokens);
            }
        }
        Sexp::Quoted { inner, .. } | Sexp::Unquote { inner, .. } if tokens.len() < 512 => {
            collect_tokens_from_sexp(inner, tokens);
        }
        _ => {}
    }
}

/// Walk an Alien expression AST (bounded by `MAX_SEXP_DEPTH`) extracting calls,
/// type references, and exact `FnComplexity` metrics.
///
/// Unshadowed direct self-recursive calls (via `comp.self_fn`) raise
/// `max_loop_depth` to `enclosing_loop_depth + 1` without double-counting
/// sibling recursive arms. Mutual recursion is out of scope in Phase 1.
#[allow(clippy::too_many_arguments)]
fn walk_expr(
    sexp: &Sexp<'_>,
    caller: usize,
    locals: &mut LocalScope,
    nesting: u16,
    loop_depth: u8,
    comp: &mut ComplexityAcc<'_>,
    calls: &mut Vec<RawCallSite>,
    type_refs: &mut Vec<RawTypeRef>,
) {
    match sexp {
        Sexp::Atom { .. } | Sexp::Vector { .. } => {}
        Sexp::Quoted {
            inner,
            is_quasiquote,
            ..
        } => {
            if *is_quasiquote {
                let mut unquotes = Vec::new();
                collect_unquote_exprs(inner, &mut unquotes);
                for u in unquotes {
                    walk_expr(
                        u, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                    );
                }
            }
        }
        Sexp::Unquote { inner, .. } => {
            walk_expr(
                inner, caller, locals, nesting, loop_depth, comp, calls, type_refs,
            );
        }
        Sexp::List { items, .. } => {
            if items.is_empty() {
                return;
            }
            let Some(head) = items[0].as_sym() else {
                // Indirect call `((get-fn) arg1 arg2)`
                for it in items {
                    walk_expr(
                        it, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                    );
                }
                return;
            };
            let head_lower = ascii_lower_cow(head);
            match head_lower.as_ref() {
                "quote" => {}
                "quasiquote" => {
                    let mut unquotes = Vec::new();
                    for it in &items[1..] {
                        collect_unquote_exprs(it, &mut unquotes);
                    }
                    for u in unquotes {
                        walk_expr(
                            u, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                }
                "let" | "par-let" => {
                    let mut pending: Vec<String> = Vec::new();
                    let empty_tv = BTreeSet::new();
                    if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                        for b in bnds {
                            if let Some(pair) = b.as_list() {
                                // Parallel `let`: init sees outer `locals`, not sibling binders.
                                if let Some(init) = pair.get(1) {
                                    walk_expr(
                                        init, caller, locals, nesting, loop_depth, comp, calls,
                                        type_refs,
                                    );
                                }
                                bind_let_lhs(
                                    &pair[0],
                                    caller,
                                    &empty_tv,
                                    &mut |name| pending.push(name),
                                    type_refs,
                                );
                            }
                        }
                    }
                    let mark = locals.mark();
                    for name in pending {
                        locals.insert(name);
                    }
                    for body in items.iter().skip(2) {
                        walk_expr(
                            body, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                    locals.rollback(mark);
                }
                "let*" => {
                    let mark = locals.mark();
                    let empty_tv = BTreeSet::new();
                    if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                        for b in bnds {
                            if let Some(pair) = b.as_list() {
                                // Sequential `let*`: init sees previous binders.
                                if let Some(init) = pair.get(1) {
                                    walk_expr(
                                        init, caller, locals, nesting, loop_depth, comp, calls,
                                        type_refs,
                                    );
                                }
                                bind_let_lhs(
                                    &pair[0],
                                    caller,
                                    &empty_tv,
                                    &mut |name| locals.insert(name),
                                    type_refs,
                                );
                            }
                        }
                    }
                    for body in items.iter().skip(2) {
                        walk_expr(
                            body, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                    locals.rollback(mark);
                }
                "bind" | "mv-let" | "let-mv" => {
                    let empty_tv = BTreeSet::new();
                    if let Some(producer) = items.get(2) {
                        walk_expr(
                            producer, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                    let mark = locals.mark();
                    if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                        for b in bnds {
                            bind_let_lhs(
                                b,
                                caller,
                                &empty_tv,
                                &mut |name| locals.insert(name),
                                type_refs,
                            );
                        }
                    }
                    for body in items.iter().skip(3) {
                        walk_expr(
                            body, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                    locals.rollback(mark);
                }
                "lambda" => {
                    let mark = locals.mark();
                    let empty_tv = BTreeSet::new();
                    if let Some(params) = items.get(1) {
                        extract_params(params, caller, &empty_tv, locals, type_refs);
                    }
                    let mut body_start = 2;
                    if items.get(body_start).and_then(Sexp::as_sym) == Some("->") {
                        if let Some(ret_ty) = items.get(body_start + 1) {
                            collect_type_refs(ret_ty, caller, &empty_tv, type_refs);
                        }
                        body_start += 2;
                    }
                    while let Some(it) = items.get(body_start) {
                        if it.as_sym().is_some_and(|s| s.starts_with('!')) || is_capability_list(it)
                        {
                            body_start += 1;
                        } else {
                            break;
                        }
                    }
                    for body in items.iter().skip(body_start) {
                        walk_expr(
                            body,
                            caller,
                            locals,
                            nesting.saturating_add(1),
                            loop_depth,
                            comp,
                            calls,
                            type_refs,
                        );
                    }
                    locals.rollback(mark);
                }
                "if" | "when" | "unless" => {
                    comp.add_branch(nesting);
                    for sub in &items[1..] {
                        walk_expr(
                            sub,
                            caller,
                            locals,
                            nesting.saturating_add(1),
                            loop_depth,
                            comp,
                            calls,
                            type_refs,
                        );
                    }
                }
                "if-some" | "when-some" => {
                    comp.add_branch(nesting);
                    let mark = locals.mark();
                    let empty_tv = BTreeSet::new();
                    if let Some(spec) = items.get(1).and_then(Sexp::as_list) {
                        // Either `(x init)` or `((x init1) (y init2))`
                        let is_multi = spec.first().and_then(Sexp::as_list).is_some()
                            && spec.first().and_then(Sexp::as_list).is_some_and(|first| {
                                first.len() == 2
                                    && (spec.len() > 1
                                        || first[0].as_list().is_some()
                                        || first[1].as_list().is_some())
                            });
                        if is_multi {
                            for pair_sexp in spec {
                                if let Some(pair) = pair_sexp.as_list() {
                                    if let Some(init) = pair.get(1) {
                                        walk_expr(
                                            init,
                                            caller,
                                            locals,
                                            nesting.saturating_add(1),
                                            loop_depth,
                                            comp,
                                            calls,
                                            type_refs,
                                        );
                                    }
                                    bind_let_lhs(
                                        &pair[0],
                                        caller,
                                        &empty_tv,
                                        &mut |name| locals.insert(name),
                                        type_refs,
                                    );
                                }
                            }
                        } else if spec.len() >= 2 {
                            walk_expr(
                                &spec[1],
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                            bind_let_lhs(
                                &spec[0],
                                caller,
                                &empty_tv,
                                &mut |name| locals.insert(name),
                                type_refs,
                            );
                        }
                    }
                    if head_lower == "if-some" {
                        if let Some(then_e) = items.get(2) {
                            walk_expr(
                                then_e,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                        locals.rollback(mark);
                        if let Some(else_e) = items.get(3) {
                            walk_expr(
                                else_e,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                    } else {
                        for body in items.iter().skip(2) {
                            walk_expr(
                                body,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                        locals.rollback(mark);
                    }
                }
                "if-match" | "when-match" => {
                    comp.add_branch(nesting);
                    if let Some(scrut) = items.get(2) {
                        walk_expr(
                            scrut,
                            caller,
                            locals,
                            nesting.saturating_add(1),
                            loop_depth,
                            comp,
                            calls,
                            type_refs,
                        );
                    }
                    let mark = locals.mark();
                    if let Some(pat) = items.get(1) {
                        collect_pattern_binders(pat, caller, locals, type_refs);
                    }
                    if head_lower == "if-match" {
                        if let Some(then_e) = items.get(3) {
                            walk_expr(
                                then_e,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                        locals.rollback(mark);
                        if let Some(else_e) = items.get(4) {
                            walk_expr(
                                else_e,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                    } else {
                        for body in items.iter().skip(3) {
                            walk_expr(
                                body,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                        locals.rollback(mark);
                    }
                }
                "cond" => {
                    let mut added = false;
                    for clause in &items[1..] {
                        let Some(citems) = clause.as_list() else {
                            continue;
                        };
                        if citems.is_empty() {
                            continue;
                        }
                        let is_catchall = citems[0].as_sym().is_some_and(|s| {
                            matches!(ascii_lower_cow(s).as_ref(), "t" | "else" | "otherwise")
                        });
                        if !is_catchall {
                            comp.add_branch(nesting);
                            added = true;
                        }
                        for expr in citems {
                            walk_expr(
                                expr,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                    }
                    if !added && items.len() > 1 {
                        comp.add_branch(nesting);
                    }
                }
                "case" => {
                    if let Some(scrut) = items.get(1) {
                        walk_expr(
                            scrut, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                    for clause in items.iter().skip(2) {
                        let Some(citems) = clause.as_list() else {
                            continue;
                        };
                        if citems.is_empty() {
                            continue;
                        }
                        let is_else = citems[0].as_sym().is_some_and(|s| {
                            matches!(ascii_lower_cow(s).as_ref(), "else" | "otherwise" | "t")
                        });
                        if !is_else {
                            comp.add_branch(nesting);
                        }
                        // Index 0 is the quoted key or list of keys; skip walking it as calls.
                        for body in citems.iter().skip(1) {
                            walk_expr(
                                body,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                    }
                }
                "match" | "recv-match" => {
                    let arms_start = if head_lower == "match" {
                        if let Some(scrut) = items.get(1) {
                            walk_expr(
                                scrut, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                            );
                        }
                        2
                    } else {
                        1
                    };
                    for arm in items.iter().skip(arms_start) {
                        let Some(aitems) = arm.as_list() else {
                            continue;
                        };
                        if aitems.is_empty() {
                            continue;
                        }
                        // Handle `(:after timeout body...)` in `recv-match`
                        if aitems[0].as_sym() == Some(":after") {
                            comp.add_branch(nesting);
                            for sub in &aitems[1..] {
                                walk_expr(
                                    sub,
                                    caller,
                                    locals,
                                    nesting.saturating_add(1),
                                    loop_depth,
                                    comp,
                                    calls,
                                    type_refs,
                                );
                            }
                            continue;
                        }
                        comp.add_branch(nesting);
                        let mark = locals.mark();
                        collect_pattern_binders(&aitems[0], caller, locals, type_refs);
                        let mut idx = 1;
                        if aitems.get(idx).and_then(Sexp::as_sym) == Some(":when") {
                            comp.add_branch(nesting.saturating_add(1));
                            if let Some(guard) = aitems.get(idx + 1) {
                                walk_expr(
                                    guard,
                                    caller,
                                    locals,
                                    nesting.saturating_add(1),
                                    loop_depth,
                                    comp,
                                    calls,
                                    type_refs,
                                );
                            }
                            idx += 2;
                        }
                        for body in aitems.iter().skip(idx) {
                            walk_expr(
                                body,
                                caller,
                                locals,
                                nesting.saturating_add(1),
                                loop_depth,
                                comp,
                                calls,
                                type_refs,
                            );
                        }
                        locals.rollback(mark);
                    }
                }
                "and" | "or" => {
                    let extra = items.len().saturating_sub(2) as u16;
                    if extra > 0 {
                        comp.add_logical(extra);
                    }
                    for sub in &items[1..] {
                        walk_expr(
                            sub, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                }
                "while" | "for" | "loop" => {
                    let next_loop = loop_depth.saturating_add(1);
                    comp.add_loop(nesting, next_loop);
                    for sub in &items[1..] {
                        walk_expr(
                            sub,
                            caller,
                            locals,
                            nesting.saturating_add(1),
                            next_loop,
                            comp,
                            calls,
                            type_refs,
                        );
                    }
                }
                "->" | "->>" | "some->" | "some->>" => {
                    if let Some(init) = items.get(1) {
                        walk_expr(
                            init, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                    for step in items.iter().skip(2) {
                        if let Some(sym) = step.as_sym() {
                            record_call_symbol(sym, caller, locals, loop_depth, comp, calls);
                        } else {
                            walk_expr(
                                step, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                            );
                        }
                    }
                }
                "pack-dyn" => {
                    // `(pack-dyn Trait val)`
                    if let Some(tr) = items.get(1) {
                        let empty_tv = BTreeSet::new();
                        collect_type_refs(tr, caller, &empty_tv, type_refs);
                    }
                    for sub in items.iter().skip(2) {
                        walk_expr(
                            sub, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                }
                "funcall" | "apply" | "spawn" | "pmap" | "pmap-vec" | "pfold" => {
                    // If first arg is a bare function symbol, record direct call reference.
                    if let Some(fn_sym) = items.get(1).and_then(Sexp::as_sym) {
                        record_call_symbol(fn_sym, caller, locals, loop_depth, comp, calls);
                    }
                    for sub in &items[1..] {
                        walk_expr(
                            sub, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                }
                _ => {
                    record_call_symbol(head, caller, locals, loop_depth, comp, calls);
                    for arg in &items[1..] {
                        walk_expr(
                            arg, caller, locals, nesting, loop_depth, comp, calls, type_refs,
                        );
                    }
                }
            }
        }
    }
}

pub(crate) fn collect_unquote_exprs<'a, 'b>(root: &'a Sexp<'b>, out: &mut Vec<&'a Sexp<'b>>) {
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        match cur {
            Sexp::Unquote { inner, .. } => out.push(inner),
            Sexp::List { items, .. } => {
                if matches!(
                    items.first().and_then(Sexp::as_sym),
                    Some("unquote" | "unquote-splicing")
                ) {
                    out.extend(items.iter().skip(1));
                } else {
                    for it in items.iter().rev() {
                        stack.push(it);
                    }
                }
            }
            Sexp::Quoted { inner, .. } => stack.push(inner),
            _ => {}
        }
    }
}

/// Extract the lowercased binder name from a `let` / `bind` LHS without
/// collecting type references (used by `perf_rules`).
pub(crate) fn bind_let_lhs_name(lhs: &Sexp<'_>, on_bind: &mut impl FnMut(String)) {
    match lhs {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => {
            on_bind(text.to_ascii_lowercase());
        }
        Sexp::List { items, .. } => {
            if let Some(name) = items.first().and_then(Sexp::as_sym) {
                on_bind(name.to_ascii_lowercase());
            }
        }
        _ => {}
    }
}

fn bind_let_lhs(
    lhs: &Sexp<'_>,
    owner: usize,
    tyvars: &BTreeSet<String>,
    on_bind: &mut impl FnMut(String),
    type_refs: &mut Vec<RawTypeRef>,
) {
    match lhs {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => {
            on_bind(text.to_ascii_lowercase());
        }
        Sexp::List { items, .. } => {
            if let Some(name) = items.first().and_then(Sexp::as_sym) {
                on_bind(name.to_ascii_lowercase());
            }
            if let Some(ty) = items.get(1) {
                collect_type_refs(ty, owner, tyvars, type_refs);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Top-level & module declaration extraction
// ---------------------------------------------------------------------------

/// Parse a function declaration header `(def <head> <params> [-> Ret] [!caps...] body...)`.
///
/// When `track_self_rec` is `true` (`def`/`def-`/`defun`/`defun-local`), direct
/// unshadowed self-recursive calls count toward `max_loop_depth` (`enclosing + 1`).
#[allow(clippy::too_many_arguments)]
fn parse_fn_decl(
    items: &[Sexp<'_>],
    start_line: u32,
    end_line: u32,
    is_public: bool,
    track_self_rec: bool,
    scope: &str,
    rel: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    if items.len() < 3 {
        return;
    }
    let mut tyvars: BTreeSet<String> = BTreeSet::new();
    let mut header_trait_refs: Vec<(Option<String>, String)> = Vec::new();
    let name = match &items[1] {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => text.to_string(),
        Sexp::List { items: hitems, .. } => {
            let Some(fn_name) = hitems.first().and_then(Sexp::as_sym) else {
                return;
            };
            let mut in_where = false;
            for item in &hitems[1..] {
                if item.as_sym() == Some(":where") {
                    in_where = true;
                    continue;
                }
                if in_where {
                    // `:where (Trait a b) (= (Elem c) i64)`
                    if let Some(clause) = item.as_list() {
                        if let Some(tr) = clause.first().and_then(Sexp::as_sym) {
                            if tr != "=" && !tr.starts_with(':') {
                                header_trait_refs.push(split_qualified(tr));
                            }
                        }
                    }
                } else {
                    match item {
                        Sexp::Atom {
                            text,
                            is_string: false,
                            ..
                        } => {
                            if !text.starts_with('!') && !text.starts_with(':') {
                                tyvars.insert(text.to_ascii_lowercase());
                            }
                        }
                        Sexp::List { items: citems, .. } => {
                            // `(a Ord Show)`
                            if let Some(tv) = citems.first().and_then(Sexp::as_sym) {
                                tyvars.insert(tv.to_ascii_lowercase());
                            }
                            for bound in citems.iter().skip(1) {
                                if let Some(tr) = bound.as_sym() {
                                    if !tr.starts_with('!') && !tr.starts_with(':') {
                                        header_trait_refs.push(split_qualified(tr));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            fn_name.to_string()
        }
        _ => return,
    };

    if name.is_empty() || name.starts_with(':') {
        return;
    }

    let fn_key: NodeKey = (
        rel.to_string(),
        NodeKind::Function,
        name.clone(),
        scope.to_string(),
    );
    let node = ensure_node(raw, fn_key.clone(), start_line);
    for it in items.iter().skip(2) {
        collect_tokens_from_sexp(it, &mut node.tokens);
    }

    let owner_id = fp.intern_owner(fn_key.clone());
    let mut locals = LocalScope::default();
    for (qual, tr_lower) in header_trait_refs {
        fp.raw_type_refs.push(RawTypeRef {
            owner: owner_id,
            qualifier: qual,
            name_lower: tr_lower,
        });
    }

    // Parameters at items[2]
    extract_params(
        &items[2],
        owner_id,
        &tyvars,
        &mut locals,
        &mut fp.raw_type_refs,
    );

    // Optional `-> RetType` and capability annotations before body
    let mut idx = 3;
    while idx < items.len() {
        if items[idx].as_sym() == Some("->") {
            if let Some(ret) = items.get(idx + 1) {
                collect_type_refs(ret, owner_id, &tyvars, &mut fp.raw_type_refs);
            }
            idx += 2;
        } else if items[idx]
            .as_sym()
            .is_some_and(is_capability_or_arrow_token)
            || is_capability_list(&items[idx])
        {
            idx += 1;
        } else {
            break;
        }
    }

    let lower = name.to_ascii_lowercase();
    let mut comp = ComplexityAcc::new(track_self_rec.then_some(lower.as_str()));
    for body_expr in &items[idx..] {
        walk_expr(
            body_expr,
            owner_id,
            &mut locals,
            0,
            0,
            &mut comp,
            &mut fp.raw_calls,
            &mut fp.raw_type_refs,
        );
    }

    let loc = end_line.saturating_sub(start_line).saturating_add(1);
    if let Some(rn) = raw.get_mut(&fn_key) {
        rn.complexity = FnComplexity {
            cyclomatic: comp.cyclomatic,
            cognitive: comp.cognitive,
            max_loop_depth: comp.max_loop_depth,
            loc,
        };
    }

    fp.local_fns
        .entry(lower.clone())
        .or_default()
        .push(fn_key.clone());
    if is_public {
        fp.public_fns.entry(lower).or_insert(fn_key);
    }
}

fn head_name_and_tyvars(head: &Sexp<'_>) -> Option<(String, BTreeSet<String>)> {
    let mut tyvars = BTreeSet::new();
    match head {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => Some((text.to_string(), tyvars)),
        Sexp::List { items, .. } => {
            let name = items.first()?.as_sym()?.to_string();
            for item in &items[1..] {
                if let Some(tv) = item.as_sym() {
                    if !tv.starts_with('!') && !tv.starts_with(':') {
                        tyvars.insert(tv.to_ascii_lowercase());
                    }
                }
            }
            Some((name, tyvars))
        }
        _ => None,
    }
}

fn parse_struct_decl(
    items: &[Sexp<'_>],
    start_line: u32,
    rel: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    let Some((name, tyvars)) = items.get(1).and_then(head_name_and_tyvars) else {
        return;
    };
    let key: NodeKey = (rel.to_string(), NodeKind::Type, name.clone(), String::new());
    let node = ensure_node(raw, key.clone(), start_line);
    for it in items.iter().skip(2) {
        collect_tokens_from_sexp(it, &mut node.tokens);
    }
    let owner_id = fp.intern_owner(key.clone());
    let lower = name.to_ascii_lowercase();
    fp.local_types
        .entry(lower.clone())
        .or_insert_with(|| key.clone());
    fp.helper_to_type
        .entry(format!("make-{lower}"))
        .or_insert_with(|| key.clone());
    fp.helper_to_type
        .entry(format!("{lower}-p"))
        .or_insert_with(|| key.clone());

    for field in items.iter().skip(2) {
        let fname = match field {
            Sexp::Atom {
                text,
                is_string: false,
                ..
            } => Some(text.as_ref()),
            Sexp::List { items: fitems, .. } => {
                if let Some(fty) = fitems.get(1) {
                    collect_type_refs(fty, owner_id, &tyvars, &mut fp.raw_type_refs);
                }
                fitems.first().and_then(Sexp::as_sym)
            }
            _ => None,
        };
        if let Some(f) = fname {
            if !f.starts_with(':') {
                let fl = ascii_lower_cow(f);
                fp.helper_to_type
                    .entry(format!("{lower}-{fl}"))
                    .or_insert_with(|| key.clone());
                fp.helper_to_type
                    .entry(format!("{lower}-with-{fl}"))
                    .or_insert_with(|| key.clone());
            }
        }
    }
}

fn parse_data_decl(
    items: &[Sexp<'_>],
    start_line: u32,
    rel: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    let Some((name, tyvars)) = items.get(1).and_then(head_name_and_tyvars) else {
        return;
    };
    let key: NodeKey = (rel.to_string(), NodeKind::Type, name.clone(), String::new());
    let node = ensure_node(raw, key.clone(), start_line);
    for it in items.iter().skip(2) {
        collect_tokens_from_sexp(it, &mut node.tokens);
    }
    let owner_id = fp.intern_owner(key.clone());
    let lower = name.to_ascii_lowercase();
    fp.local_types
        .entry(lower.clone())
        .or_insert_with(|| key.clone());
    fp.helper_to_type
        .entry(format!("{lower}-p"))
        .or_insert_with(|| key.clone());

    for variant in items.iter().skip(2) {
        match variant {
            Sexp::Atom {
                text,
                is_string: false,
                ..
            } => {
                let vl = text.to_ascii_lowercase();
                fp.helper_to_type
                    .entry(vl.clone())
                    .or_insert_with(|| key.clone());
                fp.helper_to_type
                    .entry(format!("{vl}-p"))
                    .or_insert_with(|| key.clone());
            }
            Sexp::List { items: vitems, .. } => {
                if let Some(vname) = vitems.first().and_then(Sexp::as_sym) {
                    let vl = vname.to_ascii_lowercase();
                    fp.helper_to_type
                        .entry(vl.clone())
                        .or_insert_with(|| key.clone());
                    fp.helper_to_type
                        .entry(format!("{vl}-p"))
                        .or_insert_with(|| key.clone());
                    for field in vitems.iter().skip(1) {
                        if let Some(fitems) = field.as_list() {
                            if let Some(fname) = fitems.first().and_then(Sexp::as_sym) {
                                fp.helper_to_type
                                    .entry(format!("{vl}-{}", ascii_lower_cow(fname)))
                                    .or_insert_with(|| key.clone());
                            }
                            if let Some(fty) = fitems.get(1) {
                                collect_type_refs(fty, owner_id, &tyvars, &mut fp.raw_type_refs);
                            }
                        } else if let Some(fname) = field.as_sym() {
                            fp.helper_to_type
                                .entry(format!("{vl}-{}", ascii_lower_cow(fname)))
                                .or_insert_with(|| key.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_type_alias_decl(
    items: &[Sexp<'_>],
    start_line: u32,
    rel: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    let Some((name, tyvars)) = items.get(1).and_then(head_name_and_tyvars) else {
        return;
    };
    let key: NodeKey = (rel.to_string(), NodeKind::Type, name.clone(), String::new());
    let node = ensure_node(raw, key.clone(), start_line);
    for it in items.iter().skip(2) {
        collect_tokens_from_sexp(it, &mut node.tokens);
    }
    let owner_id = fp.intern_owner(key.clone());
    fp.local_types
        .entry(name.to_ascii_lowercase())
        .or_insert_with(|| key.clone());
    if let Some(target) = items.get(2) {
        collect_type_refs(target, owner_id, &tyvars, &mut fp.raw_type_refs);
    }
}

fn parse_newtype_decl(
    items: &[Sexp<'_>],
    start_line: u32,
    rel: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    let Some((name, tyvars)) = items.get(1).and_then(head_name_and_tyvars) else {
        return;
    };
    let key: NodeKey = (rel.to_string(), NodeKind::Type, name.clone(), String::new());
    let node = ensure_node(raw, key.clone(), start_line);
    for it in items.iter().skip(2) {
        collect_tokens_from_sexp(it, &mut node.tokens);
    }
    let owner_id = fp.intern_owner(key.clone());
    let lower = name.to_ascii_lowercase();
    fp.local_types
        .entry(lower.clone())
        .or_insert_with(|| key.clone());
    if let Some(base) = items.get(2) {
        collect_type_refs(base, owner_id, &tyvars, &mut fp.raw_type_refs);
    }
    let field = items
        .get(3)
        .and_then(Sexp::as_sym)
        .map(ascii_lower_cow)
        .unwrap_or(Cow::Borrowed("val"));
    fp.helper_to_type
        .entry(format!("make-{lower}"))
        .or_insert_with(|| key.clone());
    fp.helper_to_type
        .entry(format!("{lower}-p"))
        .or_insert_with(|| key.clone());
    fp.helper_to_type
        .entry(format!("{lower}-{field}"))
        .or_insert_with(|| key.clone());
    fp.helper_to_type
        .entry(format!("{lower}-with-{field}"))
        .or_insert_with(|| key.clone());
}

fn parse_trait_decl(
    items: &[Sexp<'_>],
    start_line: u32,
    rel: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    let Some((name, tyvars)) = items.get(1).and_then(head_name_and_tyvars) else {
        return;
    };
    let key: NodeKey = (
        rel.to_string(),
        NodeKind::Trait,
        name.clone(),
        String::new(),
    );
    let node = ensure_node(raw, key.clone(), start_line);
    for it in items.iter().skip(2) {
        collect_tokens_from_sexp(it, &mut node.tokens);
    }
    let trait_owner_id = fp.intern_owner(key.clone());
    fp.local_traits
        .entry(name.to_ascii_lowercase())
        .or_insert_with(|| key.clone());

    let mut idx = 2;
    if items.get(idx).and_then(Sexp::as_sym) == Some(":super") {
        if let Some(sup) = items.get(idx + 1).and_then(Sexp::as_list) {
            // Either `:super (Eq a)` or `:super ((Eq a) (Show a))`
            if sup.first().and_then(Sexp::as_sym).is_some() {
                if let Some(s) = sup[0].as_sym() {
                    let (q, l) = split_qualified(s);
                    fp.raw_trait_supers.push((trait_owner_id, q, l));
                }
            } else {
                for entry in sup {
                    if let Some(s) = entry
                        .as_list()
                        .and_then(|l| l.first())
                        .and_then(Sexp::as_sym)
                    {
                        let (q, l) = split_qualified(s);
                        fp.raw_trait_supers.push((trait_owner_id, q, l));
                    }
                }
            }
        }
        idx += 2;
    }

    for member in items.iter().skip(idx) {
        let Some(mitems) = member.as_list() else {
            continue;
        };
        let Some(mhead) = mitems.first().and_then(Sexp::as_sym) else {
            continue;
        };
        let mhead_lower = mhead.to_ascii_lowercase();
        if mhead_lower == ":type" {
            continue;
        }
        if matches!(
            mhead_lower.as_str(),
            "def" | "def-" | "defun" | "defun-local"
        ) {
            parse_fn_decl(
                mitems,
                member.start_line(),
                member.end_line(),
                true,
                true,
                &name,
                rel,
                raw,
                fp,
            );
        } else if !mhead.starts_with(':') && mitems.len() >= 2 {
            // Bodyless trait method signature `(cmp ((x a) (y a)) -> i64)`
            let fn_key: NodeKey = (
                rel.to_string(),
                NodeKind::Function,
                mhead.to_string(),
                name.clone(),
            );
            let fn_node = ensure_node(raw, fn_key.clone(), member.start_line());
            for it in mitems.iter().skip(1) {
                collect_tokens_from_sexp(it, &mut fn_node.tokens);
            }
            let loc = member
                .end_line()
                .saturating_sub(member.start_line())
                .saturating_add(1);
            fn_node.complexity = FnComplexity {
                cyclomatic: 1,
                cognitive: 0,
                max_loop_depth: 0,
                loc,
            };
            let fn_owner_id = fp.intern_owner(fn_key.clone());
            let mut dummy_locals = LocalScope::default();
            extract_params(
                &mitems[1],
                fn_owner_id,
                &tyvars,
                &mut dummy_locals,
                &mut fp.raw_type_refs,
            );
            if mitems.get(2).and_then(Sexp::as_sym) == Some("->") {
                if let Some(ret) = mitems.get(3) {
                    collect_type_refs(ret, fn_owner_id, &tyvars, &mut fp.raw_type_refs);
                }
            }
            fp.local_fns
                .entry(mhead_lower.clone())
                .or_default()
                .push(fn_key.clone());
            fp.public_fns.entry(mhead_lower).or_insert(fn_key);
        }
    }
}

fn parse_impl_decl(
    items: &[Sexp<'_>],
    rel: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    if items.len() < 2 {
        return;
    }
    // Determine whether items[1] is a type-param/constraint list before the trait header:
    // `(impl ((a Eq)) (Eq (list a)) (def eqv ...))` vs `(impl (Weight UserId) (def weight-of ...))`
    let has_param_list = items.get(2).and_then(Sexp::as_list).is_some_and(|l| {
        let head = l.first().and_then(Sexp::as_sym).unwrap_or("");
        !matches!(
            ascii_lower_cow(head).as_ref(),
            "def" | "def-" | "defun" | "defun-local" | ":type"
        )
    });
    let header_idx = if has_param_list { 2 } else { 1 };
    let Some(header) = items.get(header_idx).and_then(Sexp::as_list) else {
        return;
    };
    let Some(trait_sym) = header.first().and_then(Sexp::as_sym) else {
        return;
    };
    let target_sym = header.get(1).and_then(|t| match t {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => Some(strip_type_prefix(text.as_ref())),
        Sexp::List { items: titems, .. } => {
            titems.first().and_then(Sexp::as_sym).map(strip_type_prefix)
        }
        _ => None,
    });

    let (trait_qual, trait_lower) = split_qualified(trait_sym);
    let trait_short = trait_sym.rsplit_once('/').map_or(trait_sym, |(_, r)| r);
    let impl_scope = match target_sym {
        Some(ty) if !ty.is_empty() => {
            let (ty_qual, ty_lower) = split_qualified(ty);
            if !is_builtin_type_name(&ty_lower) {
                fp.pending_impl_inherits.push(PendingImplInherit {
                    type_qualifier: ty_qual,
                    type_lower: ty_lower,
                    trait_qualifier: trait_qual,
                    trait_lower,
                });
            }
            let ty_short = ty.rsplit_once('/').map_or(ty, |(_, r)| r);
            format!("{ty_short}::{trait_short}")
        }
        _ => trait_short.to_string(),
    };

    for member in items.iter().skip(header_idx + 1) {
        let Some(mitems) = member.as_list() else {
            continue;
        };
        let Some(mhead) = mitems.first().and_then(Sexp::as_sym) else {
            continue;
        };
        match ascii_lower_cow(mhead).as_ref() {
            "def" | "defun" => {
                parse_fn_decl(
                    mitems,
                    member.start_line(),
                    member.end_line(),
                    true,
                    true,
                    &impl_scope,
                    rel,
                    raw,
                    fp,
                );
            }
            "def-" | "defun-local" => {
                parse_fn_decl(
                    mitems,
                    member.start_line(),
                    member.end_line(),
                    false,
                    true,
                    &impl_scope,
                    rel,
                    raw,
                    fp,
                );
            }
            _ => {}
        }
    }
}

fn parse_import_decl(items: &[Sexp<'_>], file_key: &NodeKey, fp: &mut FileParsed) {
    let Some(mod_name) = items.get(1).and_then(Sexp::as_sym) else {
        return;
    };
    let mod_lower = mod_name.to_ascii_lowercase();
    fp.raw_imports.push((file_key.clone(), mod_lower.clone()));

    let mut alias: Option<String> = None;
    let mut only: Option<BTreeSet<String>> = None;
    let mut i = 2;
    while i < items.len() {
        match items[i].as_sym() {
            Some(":as") => {
                if let Some(a) = items.get(i + 1).and_then(Sexp::as_sym) {
                    alias = Some(a.to_ascii_lowercase());
                }
                i += 2;
            }
            Some(":only") => {
                let mut set = BTreeSet::new();
                if let Some(list) = items.get(i + 1).and_then(Sexp::as_list) {
                    for sym in list {
                        if let Some(s) = sym.as_sym() {
                            set.insert(s.to_ascii_lowercase());
                        }
                    }
                }
                only = Some(set);
                i += 2;
            }
            _ => i += 1,
        }
    }

    if let Some(a) = alias {
        fp.aliases.insert(a, mod_lower.clone());
        if let Some(only_set) = only {
            fp.unqualified_imports.insert((mod_lower, Some(only_set)));
        }
    } else {
        fp.unqualified_imports.insert((mod_lower, only));
    }
}

fn process_forms(
    forms: &[Sexp<'_>],
    rel: &str,
    file_key: &NodeKey,
    file_owner_id: usize,
    raw: &mut BTreeMap<NodeKey, RawNode>,
    fp: &mut FileParsed,
) {
    for form in forms {
        let Some(items) = form.as_list() else {
            continue;
        };
        let Some(head) = items.first().and_then(Sexp::as_sym) else {
            continue;
        };
        match ascii_lower_cow(head).as_ref() {
            "module" => {
                if let Some(mname) = items.get(1).and_then(Sexp::as_sym) {
                    let mkey: NodeKey = (
                        rel.to_string(),
                        NodeKind::Module,
                        mname.to_string(),
                        String::new(),
                    );
                    ensure_node(raw, mkey.clone(), form.start_line());
                    if fp.module_name.is_none() {
                        fp.module_name = Some(mname.to_ascii_lowercase());
                        fp.module_key = Some(mkey);
                    }
                    process_forms(&items[2..], rel, file_key, file_owner_id, raw, fp);
                }
            }
            "export" => {
                let set = fp.exported_symbols.get_or_insert_with(BTreeSet::new);
                for sym in items.iter().skip(1) {
                    if let Some(s) = sym.as_sym() {
                        set.insert(s.to_ascii_lowercase());
                    }
                }
            }
            "import" => parse_import_decl(items, file_key, fp),
            "def" | "defun" => parse_fn_decl(
                items,
                form.start_line(),
                form.end_line(),
                true,
                true,
                "",
                rel,
                raw,
                fp,
            ),
            "defmacro" => parse_fn_decl(
                items,
                form.start_line(),
                form.end_line(),
                true,
                false,
                "",
                rel,
                raw,
                fp,
            ),
            "def-" | "defun-local" => parse_fn_decl(
                items,
                form.start_line(),
                form.end_line(),
                false,
                true,
                "",
                rel,
                raw,
                fp,
            ),
            "extern-c" => {
                // `(extern-c alien-name "c_sym" (params...) -> ret)`
                if let Some(name) = items.get(1).and_then(Sexp::as_sym) {
                    let fn_key: NodeKey = (
                        rel.to_string(),
                        NodeKind::Function,
                        name.to_string(),
                        String::new(),
                    );
                    let rn = ensure_node(raw, fn_key.clone(), form.start_line());
                    for it in items.iter().skip(2) {
                        collect_tokens_from_sexp(it, &mut rn.tokens);
                    }
                    let loc = form
                        .end_line()
                        .saturating_sub(form.start_line())
                        .saturating_add(1);
                    rn.complexity = FnComplexity {
                        cyclomatic: 1,
                        cognitive: 0,
                        max_loop_depth: 0,
                        loc,
                    };
                    let lower = name.to_ascii_lowercase();
                    fp.local_fns
                        .entry(lower.clone())
                        .or_default()
                        .push(fn_key.clone());
                    fp.public_fns.entry(lower).or_insert(fn_key);
                }
            }
            "export-c" => {
                // `(export-c "c_sym" target-fn (params...) -> ret)`
                if let Some(target) = items.get(2).and_then(Sexp::as_sym) {
                    let (qual, lower) = split_qualified(target);
                    fp.raw_calls.push(RawCallSite {
                        caller: file_owner_id,
                        qualifier: qual,
                        callee_lower: lower,
                    });
                }
            }
            "struct" | "defstruct" => parse_struct_decl(items, form.start_line(), rel, raw, fp),
            "data" => parse_data_decl(items, form.start_line(), rel, raw, fp),
            "type" => parse_type_alias_decl(items, form.start_line(), rel, raw, fp),
            "newtype" => parse_newtype_decl(items, form.start_line(), rel, raw, fp),
            "trait" => parse_trait_decl(items, form.start_line(), rel, raw, fp),
            "impl" => parse_impl_decl(items, rel, raw, fp),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-file resolution & graph assembly
// ---------------------------------------------------------------------------

struct GlobalIndex {
    /// Explicit `(module <name>)` -> sorted file paths.
    explicit_mod_files: BTreeMap<String, Vec<String>>,
    /// Path-derived module names (`lib/browser/cors.aln` -> `browser.cors`, `lib.browser.cors`, `cors`) -> sorted file paths.
    path_mod_files: BTreeMap<String, Vec<String>>,
    /// Flat non-modular, non-test public functions keyed by `(dir, fn_lower)`.
    flat_dir_fns: BTreeMap<(String, String), Vec<NodeKey>>,
    /// Flat non-modular, non-test types/traits/helpers keyed by `(dir, name_lower)`.
    flat_dir_types: BTreeMap<(String, String), Vec<NodeKey>>,
    flat_dir_traits: BTreeMap<(String, String), Vec<NodeKey>>,
    flat_dir_helpers: BTreeMap<(String, String), Vec<NodeKey>>,
}

impl GlobalIndex {
    fn build(files: &BTreeMap<String, FileParsed>) -> Self {
        let mut idx = Self {
            explicit_mod_files: BTreeMap::new(),
            path_mod_files: BTreeMap::new(),
            flat_dir_fns: BTreeMap::new(),
            flat_dir_types: BTreeMap::new(),
            flat_dir_traits: BTreeMap::new(),
            flat_dir_helpers: BTreeMap::new(),
        };

        for (rel, fp) in files {
            if let Some(ref m) = fp.module_name {
                idx.explicit_mod_files
                    .entry(m.clone())
                    .or_default()
                    .push(rel.clone());
            }

            // Register path-derived module keys for files imported by dotted path or stem.
            let stripped = rel
                .strip_suffix(".aln")
                .or_else(|| rel.strip_suffix(".ALN"))
                .unwrap_or(rel);
            let dotted = stripped.replace('/', ".").to_ascii_lowercase();
            idx.path_mod_files
                .entry(dotted.clone())
                .or_default()
                .push(rel.clone());
            for prefix in ["lib.", "src."] {
                if let Some(rest) = dotted.strip_prefix(prefix) {
                    if !rest.is_empty() {
                        idx.path_mod_files
                            .entry(rest.to_string())
                            .or_default()
                            .push(rel.clone());
                    }
                }
            }
            if let Some(stem) = stripped.rsplit('/').next() {
                let stem_lower = stem.to_ascii_lowercase();
                if stem_lower != dotted {
                    idx.path_mod_files
                        .entry(stem_lower)
                        .or_default()
                        .push(rel.clone());
                }
            }

            // Flat non-modular, non-test files share directory-level public symbols
            // (matching Alien's self-hosted multi-file `src/xa_*.aln` build units).
            if fp.module_name.is_none() && !fp.is_test {
                for (name, key) in &fp.public_fns {
                    idx.flat_dir_fns
                        .entry((fp.dir.clone(), name.clone()))
                        .or_default()
                        .push(key.clone());
                }
                for (name, key) in &fp.local_types {
                    idx.flat_dir_types
                        .entry((fp.dir.clone(), name.clone()))
                        .or_default()
                        .push(key.clone());
                }
                for (name, key) in &fp.local_traits {
                    idx.flat_dir_traits
                        .entry((fp.dir.clone(), name.clone()))
                        .or_default()
                        .push(key.clone());
                }
                for (name, key) in &fp.helper_to_type {
                    idx.flat_dir_helpers
                        .entry((fp.dir.clone(), name.clone()))
                        .or_default()
                        .push(key.clone());
                }
            }
        }

        idx
    }

    fn resolve_module_files(&self, mod_lower: &str) -> Option<&[String]> {
        if let Some(v) = self.explicit_mod_files.get(mod_lower) {
            return Some(v.as_slice());
        }
        if let Some(v) = self.path_mod_files.get(mod_lower) {
            if v.len() == 1 {
                return Some(v.as_slice());
            }
        }
        None
    }
}

fn module_allows_symbol(target: &FileParsed, sym_lower: &str) -> bool {
    match &target.exported_symbols {
        Some(exports) => exports.contains(sym_lower),
        None => true,
    }
}

fn resolve_fn_in_module(target: &FileParsed, fn_lower: &str) -> Option<NodeKey> {
    if !module_allows_symbol(target, fn_lower) {
        return None;
    }
    target.public_fns.get(fn_lower).cloned()
}

fn resolve_type_or_helper_in_module(target: &FileParsed, name_lower: &str) -> Option<NodeKey> {
    if let Some(k) = target.local_types.get(name_lower) {
        if module_allows_symbol(target, name_lower) {
            return Some(k.clone());
        }
    }
    if let Some(k) = target.helper_to_type.get(name_lower) {
        if module_allows_symbol(target, name_lower)
            || module_allows_symbol(target, &k.2.to_ascii_lowercase())
        {
            return Some(k.clone());
        }
    }
    None
}

fn resolve_type_or_trait_in_scope(
    fp: &FileParsed,
    qual: Option<&str>,
    name_lower: &str,
    files: &BTreeMap<String, FileParsed>,
    index: &GlobalIndex,
    want_trait_only: bool,
) -> Option<NodeKey> {
    if let Some(q) = qual {
        let mod_name = fp.aliases.get(q).map(String::as_str).unwrap_or(q);
        if let Some(mod_files) = index.resolve_module_files(mod_name) {
            for rel in mod_files {
                if let Some(tf) = files.get(rel) {
                    if let Some(k) = tf.local_traits.get(name_lower) {
                        if module_allows_symbol(tf, name_lower) {
                            return Some(k.clone());
                        }
                    }
                    if !want_trait_only {
                        if let Some(k) = resolve_type_or_helper_in_module(tf, name_lower) {
                            return Some(k);
                        }
                    }
                }
            }
        }
        return None;
    }

    // 1. Same file
    if let Some(k) = fp.local_traits.get(name_lower) {
        return Some(k.clone());
    }
    if !want_trait_only {
        if let Some(k) = fp.local_types.get(name_lower) {
            return Some(k.clone());
        }
        if let Some(k) = fp.helper_to_type.get(name_lower) {
            return Some(k.clone());
        }
    }

    // 2. Explicitly imported unqualified modules
    for (mod_lower, only_opt) in &fp.unqualified_imports {
        if let Some(only) = only_opt {
            if !only.contains(name_lower) {
                continue;
            }
        }
        if let Some(mod_files) = index.resolve_module_files(mod_lower) {
            for rel in mod_files {
                if let Some(tf) = files.get(rel) {
                    if let Some(k) = tf.local_traits.get(name_lower) {
                        if module_allows_symbol(tf, name_lower) {
                            return Some(k.clone());
                        }
                    }
                    if !want_trait_only {
                        if let Some(k) = resolve_type_or_helper_in_module(tf, name_lower) {
                            return Some(k);
                        }
                    }
                }
            }
        }
    }

    // 3. Flat same-directory sibling files (when caller is also non-modular)
    if fp.module_name.is_none() {
        let dir_key = (fp.dir.clone(), name_lower.to_string());
        if let Some(cands) = index.flat_dir_traits.get(&dir_key) {
            if cands.len() == 1 {
                return Some(cands[0].clone());
            }
        }
        if !want_trait_only {
            if let Some(cands) = index.flat_dir_types.get(&dir_key) {
                if cands.len() == 1 {
                    return Some(cands[0].clone());
                }
            }
            if let Some(cands) = index.flat_dir_helpers.get(&dir_key) {
                if cands.len() == 1 {
                    return Some(cands[0].clone());
                }
            }
        }
    }

    None
}

/// Pure in-memory, `wasm32-unknown-unknown`-safe Alien (`.aln`) ingest.
///
/// Accepts `(relative_path, source_text)` pairs in any order and produces a
/// canonical, deterministic [`CodeGraph`].
pub fn ingest_alien_files(files: &[(String, String)]) -> CodeGraph {
    let mut sorted_inputs: Vec<(String, &str)> = files
        .iter()
        .filter_map(|(raw_path, content)| {
            let rel = raw_path.replace('\\', "/");
            let is_aln = Path::new(&rel)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("aln"));
            is_aln.then_some((rel, content.as_str()))
        })
        .collect();
    sorted_inputs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    sorted_inputs.dedup_by(|a, b| a.0 == b.0);

    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut parsed_files: BTreeMap<String, FileParsed> = BTreeMap::new();

    for (rel, content) in sorted_inputs {
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone(), String::new());
        ensure_node(&mut raw, file_key.clone(), 0);

        let mut fp = FileParsed {
            rel: rel.clone(),
            dir: dir_of_path(&rel),
            is_test: is_test_aln_path(&rel),
            ..FileParsed::default()
        };
        let file_owner_id = fp.intern_owner(file_key.clone());
        let forms = parse_sexps(content);
        process_forms(&forms, &rel, &file_key, file_owner_id, &mut raw, &mut fp);
        parsed_files.insert(rel, fp);
    }

    let index = GlobalIndex::build(&parsed_files);
    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();

    for fp in parsed_files.values() {
        // 1. Resolve `(import <mod> ...)` -> `EdgeKind::Imports`
        for (file_key, mod_lower) in &fp.raw_imports {
            if let Some(mod_files) = index.resolve_module_files(mod_lower) {
                for target_rel in mod_files {
                    if target_rel == &fp.rel {
                        continue;
                    }
                    if let Some(tf) = parsed_files.get(target_rel) {
                        let target_key = tf.module_key.clone().unwrap_or_else(|| {
                            (
                                target_rel.clone(),
                                NodeKind::File,
                                target_rel.clone(),
                                String::new(),
                            )
                        });
                        extra_edges.push((file_key.clone(), EdgeKind::Imports, target_key));
                    }
                }
            }
        }

        // 2. Resolve trait `:super` -> `EdgeKind::Inherits`
        for (child_id, qual, parent_lower) in &fp.raw_trait_supers {
            let Some(child_key) = fp.owners.get(*child_id) else {
                continue;
            };
            if let Some(parent_key) = resolve_type_or_trait_in_scope(
                fp,
                qual.as_deref(),
                parent_lower,
                &parsed_files,
                &index,
                true,
            ) {
                if &parent_key != child_key {
                    extra_edges.push((child_key.clone(), EdgeKind::Inherits, parent_key));
                }
            }
        }

        // 3. Resolve `(impl (Trait Type) ...)` -> `EdgeKind::Inherits`
        for pi in &fp.pending_impl_inherits {
            let ty_key = resolve_type_or_trait_in_scope(
                fp,
                pi.type_qualifier.as_deref(),
                &pi.type_lower,
                &parsed_files,
                &index,
                false,
            );
            let tr_key = resolve_type_or_trait_in_scope(
                fp,
                pi.trait_qualifier.as_deref(),
                &pi.trait_lower,
                &parsed_files,
                &index,
                true,
            );
            if let (Some(ty), Some(tr)) = (ty_key, tr_key) {
                if ty != tr {
                    extra_edges.push((ty, EdgeKind::Inherits, tr));
                }
            }
        }

        // 4. Resolve type & trait annotation references -> `EdgeKind::Uses`
        for tref in &fp.raw_type_refs {
            let Some(owner_key) = fp.owners.get(tref.owner) else {
                continue;
            };
            if let Some(target_key) = resolve_type_or_trait_in_scope(
                fp,
                tref.qualifier.as_deref(),
                &tref.name_lower,
                &parsed_files,
                &index,
                false,
            ) {
                if &target_key != owner_key {
                    extra_edges.push((owner_key.clone(), EdgeKind::Uses, target_key));
                }
            }
        }

        // 5. Resolve function calls & struct/data/newtype helper invocations
        for call in &fp.raw_calls {
            let Some(caller_key) = fp.owners.get(call.caller) else {
                continue;
            };
            let edge_kind_for_caller = |is_type_helper: bool| -> EdgeKind {
                if is_type_helper || caller_key.1 == NodeKind::File {
                    EdgeKind::Uses
                } else {
                    EdgeKind::Calls
                }
            };

            if let Some(ref qual) = call.qualifier {
                let mod_name = fp
                    .aliases
                    .get(qual)
                    .map(String::as_str)
                    .unwrap_or(qual.as_str());
                if let Some(mod_files) = index.resolve_module_files(mod_name) {
                    let mut matched = false;
                    for target_rel in mod_files {
                        if let Some(tf) = parsed_files.get(target_rel) {
                            if let Some(callee) = resolve_fn_in_module(tf, &call.callee_lower) {
                                extra_edges.push((
                                    caller_key.clone(),
                                    edge_kind_for_caller(false),
                                    callee,
                                ));
                                matched = true;
                                break;
                            }
                            if let Some(ty) =
                                resolve_type_or_helper_in_module(tf, &call.callee_lower)
                            {
                                extra_edges.push((caller_key.clone(), EdgeKind::Uses, ty));
                                matched = true;
                                break;
                            }
                        }
                    }
                    if matched {
                        continue;
                    }
                }
                continue;
            }

            // Unqualified call:
            // (a) Same file functions (prefer same scope, then unscoped, then first matching fn)
            if let Some(cands) = fp.local_fns.get(&call.callee_lower) {
                let target = cands
                    .iter()
                    .find(|k| k.3 == caller_key.3)
                    .or_else(|| cands.iter().find(|k| k.3.is_empty()))
                    .or_else(|| cands.first());
                if let Some(callee) = target {
                    extra_edges.push((
                        caller_key.clone(),
                        edge_kind_for_caller(false),
                        callee.clone(),
                    ));
                    continue;
                }
            }

            // (b) Same file struct/data/newtype constructor/predicate/accessor/updater
            if let Some(ty_key) = fp.helper_to_type.get(&call.callee_lower) {
                if ty_key != caller_key {
                    extra_edges.push((caller_key.clone(), EdgeKind::Uses, ty_key.clone()));
                }
                continue;
            }

            // (c) Explicitly imported unqualified modules (deduplicated so repeated imports stay unambiguous)
            enum ImpHit {
                None,
                One(NodeKey, bool),
                Ambiguous,
            }
            let mut imp_hit = ImpHit::None;
            'imp_search: for (mod_lower, only_opt) in &fp.unqualified_imports {
                if let Some(only) = only_opt {
                    if !only.contains(&call.callee_lower) {
                        continue;
                    }
                }
                if let Some(mod_files) = index.resolve_module_files(mod_lower) {
                    for target_rel in mod_files {
                        if let Some(tf) = parsed_files.get(target_rel) {
                            let hit = if let Some(callee) =
                                resolve_fn_in_module(tf, &call.callee_lower)
                            {
                                Some((callee, false))
                            } else {
                                resolve_type_or_helper_in_module(tf, &call.callee_lower)
                                    .map(|ty| (ty, true))
                            };
                            if let Some((key, is_helper)) = hit {
                                match &imp_hit {
                                    ImpHit::None => imp_hit = ImpHit::One(key, is_helper),
                                    ImpHit::One(prev_key, prev_helper)
                                        if prev_key == &key && *prev_helper == is_helper => {}
                                    _ => {
                                        imp_hit = ImpHit::Ambiguous;
                                        break 'imp_search;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            match imp_hit {
                ImpHit::One(dst, is_helper) => {
                    extra_edges.push((caller_key.clone(), edge_kind_for_caller(is_helper), dst));
                    continue;
                }
                ImpHit::Ambiguous => {
                    // Ambiguous across multiple unqualified imports: emit nothing (fail closed).
                    continue;
                }
                ImpHit::None => {}
            }

            // (d) Flat same-directory sibling files (only when caller is non-modular)
            if fp.module_name.is_none() {
                let dir_key = (fp.dir.clone(), call.callee_lower.clone());
                if let Some(cands) = index.flat_dir_fns.get(&dir_key) {
                    if cands.len() == 1 {
                        extra_edges.push((
                            caller_key.clone(),
                            edge_kind_for_caller(false),
                            cands[0].clone(),
                        ));
                        continue;
                    }
                }
                if let Some(cands) = index.flat_dir_helpers.get(&dir_key) {
                    if cands.len() == 1 {
                        extra_edges.push((caller_key.clone(), EdgeKind::Uses, cands[0].clone()));
                    }
                }
            }
        }
    }

    assemble_graph_with_resolution(raw, Vec::new(), Vec::new(), extra_edges, None)
}

/// Ingest all `.aln` files under `root` deterministically.
pub fn ingest_alien_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let paths = collect_alien_files(root)?;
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
    Ok(ingest_alien_files(&files))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_node(g: &CodeGraph, kind: NodeKind, name: &str) -> Option<u32> {
        (0..g.node_count() as u32).find(|&id| g.kind_of(id) == kind && g.name_of(id) == name)
    }

    fn find_scoped_node(g: &CodeGraph, kind: NodeKind, name: &str, scope: &str) -> Option<u32> {
        (0..g.node_count() as u32)
            .find(|&id| g.kind_of(id) == kind && g.name_of(id) == name && g.scope_of(id) == scope)
    }

    fn has_edge(g: &CodeGraph, src: u32, kind: EdgeKind, dst: u32) -> bool {
        g.outgoing(src)
            .iter()
            .any(|&(k, d)| k == kind as u32 && d == dst)
    }

    #[test]
    fn ingests_modules_imports_adts_structs_traits_impls_and_calls() {
        let files = vec![
            (
                "lib/result.aln".to_string(),
                r#";;; Pure Option / Result module
(module result
  (export Option None Some option-unwrap-or)

  (data (Option a)
    (None)
    (Some (val a)))

  (def (option-unwrap-or a) ((o (Option a)) (fallback a)) -> a
    (match o
      ((None) fallback)
      ((Some v) v)))

  (def- internal-only ((x i64)) -> i64
    (+ x 1)))
"#
                .to_string(),
            ),
            (
                "app/main.aln".to_string(),
                r#";;; App entrypoint using aliased import, newtypes, traits, and impls
(import result :as res)

(newtype UserId i64)

(struct Point (x f64) (y f64))

(type ScoreMap (map str UserId))

(trait (Eq a)
  (eqv ((x a) (y a)) -> bool)
  (def neq ((x a) (y a)) -> bool (not (eqv x y))))

(trait (Ord a) :super (Eq a)
  (cmp ((x a) (y a)) -> i64))

(impl (Eq UserId)
  (def eqv ((x UserId) (y UserId)) -> bool
    (= (userid-val x) (userid-val y))))

(impl (Ord UserId)
  (def cmp ((x UserId) (y UserId)) -> i64
    (cond
      ((< (userid-val x) (userid-val y)) -1)
      ((> (userid-val x) (userid-val y)) 1)
      (t 0))))

(def run-app ((uid UserId)) -> i64 !io
  (let ((pt (make-point 1.0 2.0))
        (opt (res/Some uid)))
    (if (> (point-x pt) 0.0)
      (userid-val (res/option-unwrap-or opt uid))
      0)))
"#
                .to_string(),
            ),
        ];

        let g1 = ingest_alien_files(&files);
        let mut rev = files.clone();
        rev.reverse();
        let g2 = ingest_alien_files(&rev);
        assert_eq!(
            g1, g2,
            "ingest_alien_files must be order-independent and bit-identical"
        );

        // File nodes use line = 0 convention
        let app_file = find_node(&g1, NodeKind::File, "app/main.aln").unwrap();
        assert_eq!(g1.line_of(app_file), 0);

        // Module & import edge
        let res_mod = find_node(&g1, NodeKind::Module, "result").unwrap();
        assert_eq!(g1.line_of(res_mod), 2);
        assert!(has_edge(&g1, app_file, EdgeKind::Imports, res_mod));

        // Types & traits
        let opt_ty = find_node(&g1, NodeKind::Type, "Option").unwrap();
        let uid_ty = find_node(&g1, NodeKind::Type, "UserId").unwrap();
        let pt_ty = find_node(&g1, NodeKind::Type, "Point").unwrap();
        let score_ty = find_node(&g1, NodeKind::Type, "ScoreMap").unwrap();
        let eq_tr = find_node(&g1, NodeKind::Trait, "Eq").unwrap();
        let ord_tr = find_node(&g1, NodeKind::Trait, "Ord").unwrap();

        // Trait supertype & impl Inherits edges
        assert!(has_edge(&g1, ord_tr, EdgeKind::Inherits, eq_tr));
        assert!(has_edge(&g1, uid_ty, EdgeKind::Inherits, eq_tr));
        assert!(has_edge(&g1, uid_ty, EdgeKind::Inherits, ord_tr));

        // Type alias Uses edge
        assert!(has_edge(&g1, score_ty, EdgeKind::Uses, uid_ty));

        // Scoped impl & trait methods do not collide
        let eqv_uid = find_scoped_node(&g1, NodeKind::Function, "eqv", "UserId::Eq").unwrap();
        let cmp_uid = find_scoped_node(&g1, NodeKind::Function, "cmp", "UserId::Ord").unwrap();
        let neq_tr = find_scoped_node(&g1, NodeKind::Function, "neq", "Eq").unwrap();
        assert_ne!(eqv_uid, cmp_uid);
        assert!(has_edge(&g1, eqv_uid, EdgeKind::Uses, uid_ty));
        let eqv_tr = find_scoped_node(&g1, NodeKind::Function, "eqv", "Eq").unwrap();
        assert!(has_edge(&g1, neq_tr, EdgeKind::Calls, eqv_tr));

        // Qualified cross-module call & constructor Uses
        let run_app = find_node(&g1, NodeKind::Function, "run-app").unwrap();
        let unwrap_or = find_node(&g1, NodeKind::Function, "option-unwrap-or").unwrap();
        assert!(has_edge(&g1, run_app, EdgeKind::Calls, unwrap_or));
        assert!(has_edge(&g1, run_app, EdgeKind::Uses, pt_ty));
        assert!(has_edge(&g1, run_app, EdgeKind::Uses, opt_ty));

        // Complexity on cond & if
        assert!(g1.complexity_of(cmp_uid).cyclomatic >= 3);
        assert!(g1.complexity_of(run_app).cyclomatic >= 2);
        assert!(g1.complexity_of(run_app).loc >= 6);
    }

    #[test]
    fn blocks_phantom_calls_across_unimported_modules_and_comments_and_locals() {
        let files = vec![
            (
                "lib/alpha.aln".to_string(),
                r#"(module alpha
  (export secret-fn)
  (def secret-fn ((x i64)) -> i64 (+ x 1))
  (def- hidden-fn ((x i64)) -> i64 (+ x 2)))
"#
                .to_string(),
            ),
            (
                "lib/beta.aln".to_string(),
                r#"(module beta
  (export caller)
  ;; (secret-fn 99) -- comment must not emit call
  (def caller ((secret-fn (fn (i64) i64))) -> i64
    (let ((s "(secret-fn 123)")
          (v #(secret-fn hidden-fn)))
      ;; Local param `secret-fn` shadows any external function
      (secret-fn 42))))
"#
                .to_string(),
            ),
            (
                "lib/gamma.aln".to_string(),
                r#"(module gamma
  (import alpha)
  (def use-alpha () -> i64
    ;; Can call exported secret-fn, MUST NOT resolve private hidden-fn
    (+ (secret-fn 1) (hidden-fn 2))))
"#
                .to_string(),
            ),
        ];

        let g = ingest_alien_files(&files);
        let secret = find_node(&g, NodeKind::Function, "secret-fn").unwrap();
        let hidden = find_node(&g, NodeKind::Function, "hidden-fn").unwrap();
        let beta_caller = find_node(&g, NodeKind::Function, "caller").unwrap();
        let gamma_caller = find_node(&g, NodeKind::Function, "use-alpha").unwrap();

        assert!(
            !has_edge(&g, beta_caller, EdgeKind::Calls, secret),
            "unimported module + local shadow must not emit phantom call"
        );
        assert!(
            !has_edge(&g, beta_caller, EdgeKind::Calls, hidden),
            "vector literal and private fn must not emit call"
        );
        assert!(
            has_edge(&g, gamma_caller, EdgeKind::Calls, secret),
            "imported exported function must resolve"
        );
        assert!(
            !has_edge(&g, gamma_caller, EdgeKind::Calls, hidden),
            "unexported def- must not resolve across modules"
        );
    }

    #[test]
    fn resolves_flat_sibling_units_and_pipelines_and_extern_c() {
        let files = vec![
            (
                "src/xa_helpers.aln".to_string(),
                r#"(extern-c host-alloc "xa_host_alloc" ((n i64)) -> c-ptr)
(def xa-helper ((x i64)) -> i64 (+ x 1))
(def- xa-private ((x i64)) -> i64 (- x 1))
"#
                .to_string(),
            ),
            (
                "src/xa_driver.aln".to_string(),
                r#"(def xa-run ((n i64)) -> i64
  (let ((_p (host-alloc n)))
    (->> n
         xa-helper)))
(def xa-try-priv ((n i64)) -> i64
  (xa-private n))
"#
                .to_string(),
            ),
        ];

        let g = ingest_alien_files(&files);
        let helper = find_node(&g, NodeKind::Function, "xa-helper").unwrap();
        let priv_fn = find_node(&g, NodeKind::Function, "xa-private").unwrap();
        let host_alloc = find_node(&g, NodeKind::Function, "host-alloc").unwrap();
        let run = find_node(&g, NodeKind::Function, "xa-run").unwrap();
        let try_priv = find_node(&g, NodeKind::Function, "xa-try-priv").unwrap();

        assert!(has_edge(&g, run, EdgeKind::Calls, helper));
        assert!(has_edge(&g, run, EdgeKind::Calls, host_alloc));
        assert!(
            !has_edge(&g, try_priv, EdgeKind::Calls, priv_fn),
            "def- remains file-private even across flat sibling units"
        );
    }

    #[test]
    fn handles_adversarial_deep_nesting_and_malformed_inputs_without_panic() {
        let deep = format!(
            "(def deep-fn (x) {}x{})",
            "(".repeat(10_000),
            ")".repeat(10_000)
        );
        let unclosed_str = "(def broken-str () \"unterminated\n(def fake () 1)".to_string();
        let unclosed_bar = "(def |unterminated-sym".to_string();
        let extra_close = "))))(def ok-fn () 1)))(".to_string();
        let files = vec![
            ("deep.aln".to_string(), deep),
            ("broken_str.aln".to_string(), unclosed_str),
            ("broken_bar.aln".to_string(), unclosed_bar),
            ("extra.aln".to_string(), extra_close),
            ("empty.aln".to_string(), String::new()),
        ];

        let g = ingest_alien_files(&files);
        assert_eq!(g.count_kind(NodeKind::File), 5);
        assert!(find_node(&g, NodeKind::Function, "deep-fn").is_some());
        assert!(find_node(&g, NodeKind::Function, "ok-fn").is_some());
        assert!(
            find_node(&g, NodeKind::Function, "fake").is_none(),
            "def inside unclosed string must not be extracted"
        );
    }

    #[test]
    fn integrates_with_auto_atlas_export_dep_impact_and_dir_ingest() {
        let files = vec![
            (
                "lib/core.aln".to_string(),
                "(module core\n  (export inc)\n  (def inc ((x i64)) -> i64 (+ x 1)))\n".to_string(),
            ),
            (
                "app/run.aln".to_string(),
                "(import core :as c)\n(def run ((n i64)) -> i64 (c/inc n))\n".to_string(),
            ),
            (
                "src/host.rs".to_string(),
                "pub fn bridge() {}\n".to_string(),
            ),
        ];

        // Pure in-memory auto ingest merges Rust + Alien cleanly.
        let g_auto = crate::ingest_auto::ingest_auto_files(&files);
        assert!(find_node(&g_auto, NodeKind::Function, "bridge").is_some());
        assert!(find_node(&g_auto, NodeKind::Function, "inc").is_some());
        assert!(find_node(&g_auto, NodeKind::Function, "run").is_some());

        // atlas_export memory dispatch accepts both "alien" and "aln".
        let g_alien = crate::atlas_export::ingest_memory_files(&files, "alien");
        let g_aln = crate::atlas_export::ingest_memory_files(&files, "aln");
        assert_eq!(g_alien, g_aln);
        assert_eq!(g_alien.count_kind(NodeKind::File), 2);

        // dep_impact finds Alien (import ...) references and ignores comments.
        let hits = crate::dep_impact::find_refs(
            "app/run.aln",
            ";; (import core)\n(import core :as c)\n(import core.sub :as cs)\n",
            "core",
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 2);
        assert_eq!(hits[1].0, 3);

        // Directory ingest skips invalid UTF-8 .aln files gracefully without panicking.
        let dir =
            std::env::temp_dir().join(format!("rulite_alien_dir_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/core.aln"), &files[0].1).unwrap();
        std::fs::write(dir.join("lib/bad.aln"), [0xff, 0xfe, 0x00]).unwrap();
        let g_dir = ingest_alien_dir(&dir).unwrap();
        assert_eq!(g_dir.count_kind(NodeKind::File), 1);
        assert!(find_node(&g_dir, NodeKind::Function, "inc").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fnv1a_update(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn graph_digest(g: &CodeGraph) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        fnv1a_update(&mut h, &(g.node_count() as u64).to_le_bytes());
        fnv1a_update(&mut h, &(g.edge_count() as u64).to_le_bytes());
        for id in 0..g.node_count() as u32 {
            fnv1a_update(&mut h, &[g.kind_of(id) as u8]);
            fnv1a_update(&mut h, g.path_of(id).as_bytes());
            fnv1a_update(&mut h, &[0]);
            fnv1a_update(&mut h, g.name_of(id).as_bytes());
            fnv1a_update(&mut h, &[0]);
            fnv1a_update(&mut h, g.scope_of(id).as_bytes());
            fnv1a_update(&mut h, &[0]);
            fnv1a_update(&mut h, &g.line_of(id).to_le_bytes());
            let c = g.complexity_of(id);
            fnv1a_update(&mut h, &c.cyclomatic.to_le_bytes());
            fnv1a_update(&mut h, &c.cognitive.to_le_bytes());
            fnv1a_update(&mut h, &[c.max_loop_depth]);
            fnv1a_update(&mut h, &c.loc.to_le_bytes());
            for &(ek, dst) in g.outgoing(id) {
                fnv1a_update(&mut h, &ek.to_le_bytes());
                fnv1a_update(&mut h, &dst.to_le_bytes());
            }
            for &v in g.embedding_of(id) {
                fnv1a_update(&mut h, &v.to_bits().to_le_bytes());
            }
        }
        h
    }

    fn build_synthetic_alien_corpus(
        num_modules: usize,
        fns_per_mod: usize,
    ) -> Vec<(String, String)> {
        let mut files = Vec::with_capacity(num_modules);
        for m in 0..num_modules {
            let mut src = String::with_capacity(fns_per_mod * 600);
            src.push_str(&format!(";;; Synthetic module mod_{m}\n(module mod_{m}\n"));
            if m > 0 {
                src.push_str(&format!("  (import mod_{} :as prev)\n", m - 1));
            }
            if m > 1 {
                src.push_str(&format!("  (import mod_{})\n", m - 2));
            }
            src.push_str(&format!("  (export item-{m} fn-{m}-0 fn-{m}-1)\n"));
            src.push_str(&format!(
                "  (struct item-{m} (id i64) (val f64) (tag str))\n"
            ));
            src.push_str(&format!(
                "  (data (res-{m} a) (ok-{m} (v a)) (err-{m} (msg str)))\n"
            ));
            for f in 0..fns_per_mod {
                let target_prev = if m > 0 {
                    format!("(prev/fn-{}-0 x)", m - 1)
                } else {
                    "(+ x 1)".to_string()
                };
                let target_local = if f > 0 {
                    format!("(fn-{m}-{} acc)", f - 1)
                } else {
                    "(make-item-".to_string() + &format!("{m} x 1.5 \"label-{m}-{f}\")")
                };
                src.push_str(&format!(
                    "  (def fn-{m}-{f} ((x i64) (it item-{m})) -> i64 !io\n\
                     \x20   (let ((a1 x)\n\
                     \x20         (a2 \"literal-{m}-{f}-with-content\")\n\
                     \x20         (a3 (item-{m}-val it)))\n\
                     \x20     (let* ((b1 (+ a1 1))\n\
                     \x20            (b2 (+ b1 2))\n\
                     \x20            (b3 (+ b2 3)))\n\
                     \x20       (if (> b3 10)\n\
                     \x20         (let ((acc (+ b1 b2 b3)))\n\
                     \x20           (match (ok-{m} acc)\n\
                     \x20             ((ok-{m} v) (+ v (if (> a3 0.0) 1 2)))\n\
                     \x20             ((err-{m} e) 0)))\n\
                     \x20         (let ((y {target_prev}))\n\
                     \x20           (progn (print a2) {target_local} y))))))\n"
                ));
            }
            src.push_str(")\n");
            files.push((format!("lib/mod_{m}.aln"), src));
        }
        files
    }

    #[test]
    fn alien_stress_50k_lines_determinism_and_timing() {
        // 50 modules × 72 fns × 14 lines ≈ 50,797 lines.
        let files = build_synthetic_alien_corpus(50, 72);
        let total_lines: usize = files.iter().map(|(_, s)| s.lines().count()).sum();
        let total_bytes: usize = files.iter().map(|(_, s)| s.len()).sum();

        let mut parse_runs = Vec::with_capacity(3);
        let mut parsed_forms = 0usize;
        for _ in 0..3 {
            let t0 = std::time::Instant::now();
            parsed_forms = 0;
            for (_, s) in &files {
                parsed_forms += parse_sexps(s).len();
            }
            parse_runs.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        parse_runs.sort_by(f64::total_cmp);
        let parse_ms = parse_runs[1];

        let mut ingest_runs = Vec::with_capacity(3);
        let mut g1 = ingest_alien_files(&files);
        for _ in 0..3 {
            let t1 = std::time::Instant::now();
            g1 = ingest_alien_files(&files);
            ingest_runs.push(t1.elapsed().as_secs_f64() * 1000.0);
        }
        ingest_runs.sort_by(f64::total_cmp);
        let ingest_ms = ingest_runs[1];

        let mut rev = files.clone();
        rev.reverse();
        let g2 = ingest_alien_files(&rev);
        let d1 = graph_digest(&g1);
        let d2 = graph_digest(&g2);
        assert_eq!(g1, g2);
        assert_eq!(d1, d2);
        eprintln!(
            "alien_bench lines={total_lines} bytes={total_bytes} forms={parsed_forms} nodes={} edges={} parse_ms={parse_ms:.2} (runs={parse_runs:.2?}) ingest_ms={ingest_ms:.2} (runs={ingest_runs:.2?}) digest={d1:#018x}",
            g1.node_count(),
            g1.edge_count()
        );
        assert!(total_lines >= 48_000);
        assert!(g1.node_count() >= 3_750);
    }

    #[test]
    fn handles_nesting_boundaries_unclosed_escapes_nuls_utf8_and_huge_ids() {
        // 1. Nesting right around and far past MAX_SEXP_DEPTH = 256 (plus quotes, vectors, unclosed).
        for depth in [255usize, 256, 257, 1_000, 10_000] {
            let nested = format!(
                "(def n-{depth} () {}1{})",
                "(".repeat(depth),
                ")".repeat(depth)
            );
            let forms = parse_sexps(&nested);
            assert_eq!(forms.len(), 1);
            let g = ingest_alien_files(&[(format!("n{depth}.aln"), nested)]);
            assert!(find_node(&g, NodeKind::Function, &format!("n-{depth}")).is_some());
        }
        let deep_quotes = format!("{}x", "'".repeat(5_000));
        let deep_vec = format!("#({}1{})", "(".repeat(5_000), ")".repeat(5_000));
        let unclosed_deep = format!("{}(def ghost () 1)", "(".repeat(5_000));
        let _ = parse_sexps(&deep_quotes);
        assert_eq!(parse_sexps(&deep_vec).len(), 1);
        let _ = parse_sexps(&unclosed_deep);

        // 2. Unclosed strings, trailing backslashes, escaped quotes, dangling reader quotes, CRLF/FF.
        let tricky = concat!(
            "(def esc-ok () \"a\\\\\\\" (def real-fake () 1)\")\r\n",
            "(def real-after-esc () 1)\x0c\r\n",
            "(def dangling-q () ' ` , ,@)\n",
            "(def before-close () ',@)\n",
            "; comment at eof no newline",
        );
        let g_tricky = ingest_alien_files(&[("tricky.aln".to_string(), tricky.to_string())]);
        assert!(find_node(&g_tricky, NodeKind::Function, "esc-ok").is_some());
        assert!(find_node(&g_tricky, NodeKind::Function, "real-after-esc").is_some());
        assert!(find_node(&g_tricky, NodeKind::Function, "real-fake").is_none());
        assert!(find_node(&g_tricky, NodeKind::Function, "dangling-q").is_some());
        assert!(find_node(&g_tricky, NodeKind::Function, "before-close").is_some());

        for eof_bad in [
            "(def a () \"abc\\",
            "(def a () \"\\",
            "(def |abc\\",
            "(def |",
            "(def a () \"héllo\\🚀",
            ",@",
            "'",
            "`",
            ",",
            ";",
            ";;;",
            "\"unclosed\n(def inside-str () 1)",
        ] {
            let _ = ingest_alien_files(&[("eof.aln".to_string(), eof_bad.to_string())]);
        }

        // 3. Null bytes in atoms, strings, comments, escaped symbols.
        let with_nuls = "; \0 comment\n(def nul\0fn () \"a\0b\" |sym\0bar|)\n";
        let g_nul = ingest_alien_files(&[("nul.aln".to_string(), with_nuls.to_string())]);
        assert!(find_node(&g_nul, NodeKind::Function, "nul\0fn").is_some());

        // 4. UTF-8 / emoji escaped symbols — zero mojibake, valid char-boundary truncation at 256B.
        let utf8_sym_src = "(def |café-🚀-日本語| () 1)\n(def |a\\🚀b| () 2)\n(def |x\\ny| () 3)\n";
        let g_utf8 = ingest_alien_files(&[("utf8.aln".to_string(), utf8_sym_src.to_string())]);
        assert!(
            find_node(&g_utf8, NodeKind::Function, "café-🚀-日本語").is_some(),
            "UTF-8 escaped symbol must not suffer byte-to-Latin1 mojibake"
        );
        assert!(find_node(&g_utf8, NodeKind::Function, "a🚀b").is_some());

        let long_mb = format!("|a{}|", "🚀".repeat(100));
        let long_mb_forms = parse_sexps(&long_mb);
        let sym = long_mb_forms[0].as_sym().unwrap();
        assert!(sym.len() <= 256);
        assert!(sym.starts_with("a🚀"));

        let long_mb_esc = format!("|a\\b{}|", "é".repeat(200));
        let long_mb_esc_forms = parse_sexps(&long_mb_esc);
        let sym_esc = long_mb_esc_forms[0].as_sym().unwrap();
        assert!(sym_esc.len() <= 256);
        assert!(sym_esc.starts_with("abé"));

        // 5. Huge identifiers (100 KiB) and huge string literals — no panic, no hang.
        let huge_id = "h".repeat(100_000);
        let huge_str = "s".repeat(100_000);
        let huge_src = format!("(struct {huge_id} ({huge_id} i64))\n(def {huge_id}_fn (({huge_id} i64)) \"{huge_str}\")\n");
        let g_huge = ingest_alien_files(&[("huge.aln".to_string(), huge_src)]);
        assert_eq!(g_huge.count_kind(NodeKind::File), 1);
        assert_eq!(g_huge.count_kind(NodeKind::Function), 1);
        assert_eq!(g_huge.count_kind(NodeKind::Type), 1);

        // 6. Verify string atom payloads allocate zero bytes (Cow::Borrowed("")).
        let str_forms = parse_sexps("\"hello world\"");
        assert!(matches!(
            &str_forms[0],
            Sexp::Atom {
                text: Cow::Borrowed(""),
                is_string: true,
                ..
            }
        ));
    }

    #[test]
    fn deduplicates_duplicate_paths_and_repeated_imports_deterministically() {
        // Duplicate `(import alpha)` must NOT trigger false ambiguity when calling `inc`.
        let dup_imports = vec![
            (
                "lib/alpha.aln".to_string(),
                "(module alpha\n  (export inc)\n  (def inc ((x i64)) -> i64 (+ x 1)))\n".to_string(),
            ),
            (
                "app/dup.aln".to_string(),
                "(module dup\n  (import alpha)\n  (import alpha)\n  (def run ((n i64)) -> i64 (inc n)))\n"
                    .to_string(),
            ),
        ];
        let g_imp = ingest_alien_files(&dup_imports);
        let run = find_node(&g_imp, NodeKind::Function, "run").unwrap();
        let inc = find_node(&g_imp, NodeKind::Function, "inc").unwrap();
        assert!(
            has_edge(&g_imp, run, EdgeKind::Calls, inc),
            "repeated identical imports must remain unambiguous"
        );

        // Conflicting duplicate file paths must be order-independent and emit ZERO ghost nodes.
        let v1 = "(module m\n  (def alpha-only () 1))\n".to_string();
        let v2 = "(module m\n  (def beta-only () 2))\n".to_string();
        let fwd = vec![
            ("lib/dup.aln".to_string(), v1.clone()),
            ("lib\\dup.aln".to_string(), v2.clone()),
            ("lib/dup.aln".to_string(), v1.clone()),
        ];
        let mut rev = fwd.clone();
        rev.reverse();
        let g_fwd = ingest_alien_files(&fwd);
        let g_rev = ingest_alien_files(&rev);
        assert_eq!(g_fwd, g_rev, "duplicate paths must be order-independent");
        assert_eq!(g_fwd.count_kind(NodeKind::File), 1);
        assert_eq!(
            g_fwd.count_kind(NodeKind::Function),
            1,
            "losing duplicate path must not leave ghost nodes in raw graph"
        );
        assert!(find_node(&g_fwd, NodeKind::Function, "alpha-only").is_some());
        assert!(find_node(&g_fwd, NodeKind::Function, "beta-only").is_none());

        // Duplicate defs in one file stay panic-free and deterministic.
        let dup_defs = vec![(
            "dup_defs.aln".to_string(),
            "(def same () 1)\n(def same () (if t 2 3))\n".to_string(),
        )];
        let g_dd = ingest_alien_files(&dup_defs);
        assert_eq!(g_dd.count_kind(NodeKind::Function), 1);
        assert!(find_node(&g_dd, NodeKind::Function, "same").is_some());
    }

    #[test]
    fn unqualified_import_dedupe_and_ambiguity_fail_closed() {
        let repeated = vec![
            (
                "lib_a.aln".to_string(),
                "(module lib-a)\n(export foo)\n(def foo () 1)\n".to_string(),
            ),
            (
                "main.aln".to_string(),
                "(module main)\n(import lib-a)\n(import lib-a)\n(import lib-a :only (foo))\n(def run () (foo))\n".to_string(),
            ),
        ];
        let g_rep = ingest_alien_files(&repeated);
        let run_id = find_node(&g_rep, NodeKind::Function, "run").unwrap();
        let foo_id = find_node(&g_rep, NodeKind::Function, "foo").unwrap();
        assert!(
            has_edge(&g_rep, run_id, EdgeKind::Calls, foo_id),
            "repeated unqualified import of same target must stay unambiguous"
        );

        let ambiguous = vec![
            (
                "lib_a.aln".to_string(),
                "(module lib-a)\n(export foo)\n(def foo () 1)\n".to_string(),
            ),
            (
                "lib_b.aln".to_string(),
                "(module lib-b)\n(export foo)\n(def foo () 2)\n".to_string(),
            ),
            (
                "main.aln".to_string(),
                "(module main)\n(import lib-a)\n(import lib-b)\n(def run () (foo))\n".to_string(),
            ),
        ];
        let g_amb = ingest_alien_files(&ambiguous);
        let run_amb = find_node(&g_amb, NodeKind::Function, "run").unwrap();
        assert!(
            g_amb
                .outgoing(run_amb)
                .iter()
                .all(|&(k, _)| k != EdgeKind::Calls as u32),
            "conflicting unqualified imports must fail closed"
        );
    }

    #[test]
    fn prng_fuzz_sweep_zero_panics_and_order_independent() {
        let tokens = [
            "(", ")", " ", "\n", "\r\n", ";", ";;cmt\n", "\"", "\\\"", "\\\\", "|", "\\|", "'",
            "`", ",", ",@", "#(", "module", "import", "export", "def", "def-", "let", "let*",
            "match", "struct", "data", "trait", "impl", "foo", "bar/baz", ":as", ":only", ":super",
            "->", "!io", "\0", "é", "🚀",
        ];
        for seed_init in [0x9E37_79B9_7F4A_7C15_u64, 0xD1B5_4A32_D192_ED03_u64] {
            let mut s = seed_init;
            let mut next = || -> u64 {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s
            };
            for case_idx in 0..1_000usize {
                let n_files = (next() % 3 + 1) as usize;
                let mut files = Vec::with_capacity(n_files);
                for fi in 0..n_files {
                    let len = (next() % 80) as usize;
                    let mut src = String::with_capacity(len * 4);
                    for _ in 0..len {
                        let tok = tokens[(next() as usize) % tokens.len()];
                        src.push_str(tok);
                    }
                    let ext = if next() % 2 == 0 { "aln" } else { "ALN" };
                    files.push((format!("f{fi}_{}.{ext}", case_idx % 2), src));
                }
                let g1 = ingest_alien_files(&files);
                let mut rev = files;
                rev.reverse();
                let g2 = ingest_alien_files(&rev);
                assert_eq!(
                    g1, g2,
                    "seed={seed_init:#x} case={case_idx} non-deterministic"
                );
            }
        }
    }
}
