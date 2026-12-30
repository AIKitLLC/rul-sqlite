#![forbid(unsafe_code)]

//! rulite-sexp — pure-Rust, zero-external-dependency, `#![forbid(unsafe_code)]`,
//! `wasm32-unknown-unknown`-safe, deterministic iterative S-expression lexer and
//! parser.
//!
//! Extracted from `rulite-codegraph` (`ingest_alien.rs`) so S-expression parsing
//! can be reused cleanly without pulling in graph/store/AST dependencies:
//! - Hard nesting limit ([`MAX_SEXP_DEPTH`] = 256) guaranteeing `O(1)` call stack
//!   during parsing and bounded AST drop depth against adversarial parentheses.
//! - `O(N)` linear-time scanning with exact 1-based line tracking across lists,
//!   line comments (`;`), strings (`"..."`, interned as `Cow::Borrowed("")` to
//!   avoid heap copies), escaped symbols (`|...|`, UTF-8 char-boundary truncated
//!   to [`MAX_ESCAPED_SYM_BYTES`] = 256), reader quotes (`'`, `` ` ``, `,`, `,@`),
//!   and `#(...)` vectors.
//! - Flat staging buffer (`items_buf`) so every closed list allocates exact
//!   capacity in a single allocation with zero per-list `Vec` reallocations.
//! - Iterative [`collect_unquote_exprs`] helper for traversing quasiquote trees.

use std::borrow::Cow;

/// Hard nesting limit for iterative S-expression parsing (bounds AST drop depth to 256).
pub const MAX_SEXP_DEPTH: usize = 256;

/// Maximum byte length preserved for `|...|` escaped symbols (truncated on a UTF-8 char boundary).
pub const MAX_ESCAPED_SYM_BYTES: usize = 256;

/// Parsed S-expression node borrowing atom text directly from the source slice
/// whenever no escape processing is required.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sexp<'a> {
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
    /// `#(...)` vector literal: quoted data, never evaluated as calls.
    Vector { start_line: u32, end_line: u32 },
}

impl<'a> Sexp<'a> {
    /// 1-based source line where this node begins.
    #[inline]
    pub fn start_line(&self) -> u32 {
        match self {
            Sexp::Atom { line, .. } => *line,
            Sexp::List { start_line, .. }
            | Sexp::Quoted { start_line, .. }
            | Sexp::Unquote { start_line, .. }
            | Sexp::Vector { start_line, .. } => *start_line,
        }
    }

    /// 1-based source line where this node ends.
    #[inline]
    pub fn end_line(&self) -> u32 {
        match self {
            Sexp::Atom { line, .. } => *line,
            Sexp::List { end_line, .. }
            | Sexp::Quoted { end_line, .. }
            | Sexp::Unquote { end_line, .. }
            | Sexp::Vector { end_line, .. } => *end_line,
        }
    }

    /// Returns the atom text if this node is a non-string symbol atom.
    #[inline]
    pub fn as_sym(&self) -> Option<&str> {
        match self {
            Sexp::Atom {
                text,
                is_string: false,
                ..
            } => Some(text.as_ref()),
            _ => None,
        }
    }

    /// Returns the child slice if this node is a parenthesized list.
    #[inline]
    pub fn as_list(&self) -> Option<&[Sexp<'a>]> {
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

#[derive(Clone, Copy)]
enum ParseFrame {
    List { start_idx: usize, start_line: u32 },
    Quote { kind: QuoteKind, start_line: u32 },
}

#[inline]
fn push_sexp<'a>(
    top: &mut Vec<Sexp<'a>>,
    frames: &mut Vec<ParseFrame>,
    items_buf: &mut Vec<Sexp<'a>>,
    mut node: Sexp<'a>,
) {
    while let Some(ParseFrame::Quote { kind, start_line }) = frames.last().copied() {
        frames.pop();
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
    if frames.is_empty() {
        top.push(node);
    } else {
        items_buf.push(node);
    }
}

#[inline]
fn drain_list<'a>(items_buf: &mut Vec<Sexp<'a>>, start_idx: usize) -> Vec<Sexp<'a>> {
    if items_buf.len() == start_idx {
        Vec::new()
    } else {
        items_buf.drain(start_idx..).collect()
    }
}

#[inline]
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
                    Cow::Borrowed(truncate_utf8_bytes(&src[start..end], MAX_ESCAPED_SYM_BYTES))
                } else {
                    Cow::Owned(out)
                };
            }
            b'\\' => {
                if !has_escape {
                    has_escape = true;
                    out.push_str(truncate_utf8_bytes(
                        &src[start..*pos],
                        MAX_ESCAPED_SYM_BYTES,
                    ));
                }
                *pos += 1;
                if *pos < bytes.len() {
                    if let Some(c) = src[*pos..].chars().next() {
                        *pos += c.len_utf8();
                        if c == '\n' {
                            *line = line.saturating_add(1);
                        }
                        if out.len() + c.len_utf8() <= MAX_ESCAPED_SYM_BYTES {
                            out.push(c);
                        }
                    }
                }
            }
            b'\n' => {
                *line = line.saturating_add(1);
                *pos += 1;
                if has_escape && out.len() < MAX_ESCAPED_SYM_BYTES {
                    out.push('\n');
                }
            }
            _ => {
                let len = utf8_char_len(ch);
                let next = (*pos + len).min(bytes.len());
                if has_escape && out.len() + (next - *pos) <= MAX_ESCAPED_SYM_BYTES {
                    out.push_str(&src[*pos..next]);
                }
                *pos = next;
            }
        }
    }
    if !has_escape {
        Cow::Borrowed(truncate_utf8_bytes(&src[start..], MAX_ESCAPED_SYM_BYTES))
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

#[inline]
fn is_atom_delim(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | 0x0c | b'(' | b')' | b';' | b'"' | b'\'' | b'`' | b','
    )
}

/// Iteratively parse S-expressions with exact 1-based line tracking and
/// [`MAX_SEXP_DEPTH`] protection against adversarial nesting.
///
/// String literal payloads are interned as `Cow::Borrowed("")` with
/// `is_string: true` to avoid copying literal text onto the heap.
pub fn parse_sexps(src: &str) -> Vec<Sexp<'_>> {
    let bytes = src.as_bytes();
    let mut pos: usize = 0;
    let mut line: u32 = 1;
    let mut top: Vec<Sexp<'_>> = Vec::new();
    let mut frames: Vec<ParseFrame> = Vec::new();
    // Flat staging stack holding children of all open lists so each closed
    // list allocates exact length once instead of growing 0 -> 4 -> 8 -> 16.
    let mut items_buf: Vec<Sexp<'_>> = Vec::new();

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
                    &mut items_buf,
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
                        &mut items_buf,
                        Sexp::List {
                            items: Vec::new(),
                            start_line,
                            end_line: line,
                        },
                    );
                } else {
                    frames.push(ParseFrame::List {
                        start_idx: items_buf.len(),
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
                if let Some(ParseFrame::List {
                    start_idx,
                    start_line,
                }) = frames.pop()
                {
                    let items = drain_list(&mut items_buf, start_idx);
                    push_sexp(
                        &mut top,
                        &mut frames,
                        &mut items_buf,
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
                    &mut items_buf,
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
                    &mut items_buf,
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
                    &mut items_buf,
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
            ParseFrame::List {
                start_idx,
                start_line,
            } => {
                let items = drain_list(&mut items_buf, start_idx);
                push_sexp(
                    &mut top,
                    &mut frames,
                    &mut items_buf,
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

/// Iteratively collects all unquoted subexpressions (reader `,x` / `,@x` and
/// list-form `(unquote ...)` / `(unquote-splicing ...)`) inside `root`.
pub fn collect_unquote_exprs<'a, 'b>(root: &'a Sexp<'b>, out: &mut Vec<&'a Sexp<'b>>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_forms_quotes_vectors_and_exact_lines() {
        let src = concat!(
            "; header comment\n",
            "(module demo\n",
            "  (def f ()\n",
            "    'sym\n",
            "    `(a ,b ,@c (unquote d) (unquote-splicing e))\n",
            "    #(1 (2) \"str\\n\")\n",
            "    \"hello\\nworld\"))\n",
        );
        let forms = parse_sexps(src);
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0].start_line(), 2);
        assert_eq!(forms[0].end_line(), 7);
        let m = forms[0].as_list().unwrap();
        assert_eq!(m[0].as_sym(), Some("module"));
        assert_eq!(m[1].as_sym(), Some("demo"));
        let f = m[2].as_list().unwrap();
        assert!(matches!(
            &f[3],
            Sexp::Quoted {
                is_quasiquote: false,
                start_line: 4,
                end_line: 4,
                ..
            }
        ));
        assert!(matches!(
            &f[4],
            Sexp::Quoted {
                is_quasiquote: true,
                start_line: 5,
                end_line: 5,
                ..
            }
        ));
        let mut unqs = Vec::new();
        collect_unquote_exprs(&f[4], &mut unqs);
        let names: Vec<_> = unqs.iter().filter_map(|s| s.as_sym()).collect();
        assert_eq!(names, vec!["b", "c", "d", "e"]);
        assert!(matches!(
            &f[5],
            Sexp::Vector {
                start_line: 6,
                end_line: 6
            }
        ));
        assert!(matches!(
            &f[6],
            Sexp::Atom {
                text: Cow::Borrowed(""),
                line: 7,
                is_string: true,
            }
        ));
    }

    #[test]
    fn enforces_max_depth_and_handles_adversarial_eof_inputs() {
        for depth in [255usize, 256, 257, 1_000, 10_000] {
            let nested = format!("(def n () {}1{})", "(".repeat(depth), ")".repeat(depth));
            let forms = parse_sexps(&nested);
            assert_eq!(forms.len(), 1);
            assert_eq!(forms[0].as_list().unwrap()[0].as_sym(), Some("def"));
        }

        let deep_quotes = format!("{}x", "'".repeat(5_000));
        let deep_vec = format!("#({}1{})", "(".repeat(5_000), ")".repeat(5_000));
        let unclosed_deep = format!("{}(def ghost () 1)", "(".repeat(5_000));
        assert_eq!(parse_sexps(&deep_quotes).len(), 1);
        assert_eq!(parse_sexps(&deep_vec).len(), 1);
        assert_eq!(parse_sexps(&unclosed_deep).len(), 1);

        for bad in [
            "",
            ";",
            ";;; comment no newline",
            "(def a () \"abc\\",
            "(def a () \"\\",
            "(def |abc\\",
            "(def |",
            "(def a () \"héllo\\🚀",
            ",@",
            "'",
            "`",
            ",",
            ")",
            "(() ',@)",
            "\"unclosed\n(def inside-str () 1)",
            "(a \x0c\r\n b)",
            "; \0 comment\n(def nul\0fn () \"a\0b\" |sym\0bar|)",
        ] {
            let _ = parse_sexps(bad);
        }
        assert_eq!(parse_sexps("(a ' ` , ,@)").len(), 1);
        assert_eq!(parse_sexps("(((')))").len(), 1);
    }

    #[test]
    fn handles_utf8_escaped_symbols_and_char_boundary_truncation() {
        let forms = parse_sexps("(def |café-🚀-日本語| |a\\🚀b| |x\\ny|)");
        let items = forms[0].as_list().unwrap();
        assert_eq!(items[1].as_sym(), Some("café-🚀-日本語"));
        assert_eq!(items[2].as_sym(), Some("a🚀b"));
        assert_eq!(items[3].as_sym(), Some("xny"));

        let long_mb = format!("|a{}|", "🚀".repeat(100));
        let sym = parse_sexps(&long_mb)[0].as_sym().unwrap().to_owned();
        assert!(sym.len() <= MAX_ESCAPED_SYM_BYTES);
        assert!(sym.starts_with("a🚀"));

        let long_mb_esc = format!("|a\\b{}|", "é".repeat(200));
        let sym_esc = parse_sexps(&long_mb_esc)[0].as_sym().unwrap().to_owned();
        assert!(sym_esc.len() <= MAX_ESCAPED_SYM_BYTES);
        assert!(sym_esc.starts_with("abé"));

        // Unclosed escaped symbol at EOF also truncates cleanly on char boundary.
        let unclosed = format!("|a{}", "é".repeat(200));
        let sym_unclosed = parse_sexps(&unclosed)[0].as_sym().unwrap().to_owned();
        assert!(sym_unclosed.len() <= MAX_ESCAPED_SYM_BYTES);
        assert!(sym_unclosed.starts_with("aé"));
    }

    #[test]
    fn unclosed_lists_close_with_eof_line_and_fuzz_is_deterministic() {
        let unclosed = "(a\n  (b c\n    '(d e";
        let forms = parse_sexps(unclosed);
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0].start_line(), 1);
        assert_eq!(forms[0].end_line(), 3);
        let a = forms[0].as_list().unwrap();
        assert_eq!(a[0].as_sym(), Some("a"));
        let b = a[1].as_list().unwrap();
        assert_eq!(b[0].as_sym(), Some("b"));
        assert_eq!(b[1].as_sym(), Some("c"));
        assert!(matches!(
            &b[2],
            Sexp::Quoted {
                is_quasiquote: false,
                start_line: 3,
                end_line: 3,
                inner,
            } if inner.as_list().is_some_and(|l| l.len() == 2 && l[0].as_sym() == Some("d") && l[1].as_sym() == Some("e"))
        ));

        let tokens = [
            "(", ")", " ", "\n", "\r\n", "\x0c", ";", ";;cmt\n", "\"", "\\\"", "\\\\", "|", "\\|",
            "'", "`", ",", ",@", "#(", "foo", "bar/baz", "\0", "é", "🚀",
        ];
        let mut s = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || -> u64 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..1_000 {
            let len = (next() % 120) as usize;
            let mut src = String::with_capacity(len * 4);
            for _ in 0..len {
                src.push_str(tokens[(next() as usize) % tokens.len()]);
            }
            let a = parse_sexps(&src);
            let b = parse_sexps(&src);
            assert_eq!(a, b);
        }
    }
}
