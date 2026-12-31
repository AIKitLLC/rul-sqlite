#![forbid(unsafe_code)]

//! Non-tautological survivor-killing tests for `crates/sexp/src/lib.rs`
//! (Wave 3 Rust PITest harness, `--kinds all --seed 501 --max 35`).

use rulite_sexp::{parse_sexps, Sexp, MAX_ESCAPED_SYM_BYTES};

#[test]
fn multiline_quote_tracks_max_end_line() {
    // Kills #6 (`push_sexp` L127: `node.end_line().max(start_line) -> .min(start_line)`).
    let forms = parse_sexps("'\n(a\n b)");
    assert_eq!(forms.len(), 1);
    assert!(matches!(
        &forms[0],
        Sexp::Quoted {
            start_line: 1,
            end_line: 3,
            is_quasiquote: false,
            ..
        }
    ));
}

#[test]
fn escaped_symbol_preserves_escaped_pipe_and_multiline_count() {
    // Kills #95 (`read_escaped_symbol` L246: `*pos < bytes.len() -> >=`)
    // and #101 (`read_escaped_symbol` L250: `line.saturating_add(1) -> 0`).
    let forms = parse_sexps("|a\\|b|\n|x\\\ny|\nafter");
    assert_eq!(forms.len(), 3);
    assert_eq!(forms[0].as_sym(), Some("a|b"));
    assert_eq!(forms[0].start_line(), 1);
    assert_eq!(forms[1].as_sym(), Some("x\ny"));
    assert_eq!(forms[1].start_line(), 2);
    assert_eq!(forms[2].as_sym(), Some("after"));
    assert_eq!(forms[2].start_line(), 4);
}

#[test]
fn escaped_symbol_newline_respects_max_bytes_cap() {
    // Kills #117 (`read_escaped_symbol` L261: `out.len() < MAX_ESCAPED_SYM_BYTES -> <=`).
    // Put an escape early so `has_escape = true`, fill `out` to exactly MAX_ESCAPED_SYM_BYTES,
    // then follow with a literal newline that must NOT push byte 257.
    let mut src = String::with_capacity(MAX_ESCAPED_SYM_BYTES + 16);
    src.push_str("|a\\b");
    for _ in 0..(MAX_ESCAPED_SYM_BYTES - 2) {
        src.push('z');
    }
    src.push_str("\n|\nnext");
    let forms = parse_sexps(&src);
    assert_eq!(forms.len(), 2);
    let sym = forms[0].as_sym().unwrap();
    assert_eq!(sym.len(), MAX_ESCAPED_SYM_BYTES);
    assert_eq!(forms[1].as_sym(), Some("next"));
    assert_eq!(forms[1].start_line(), 3);
}

#[test]
fn vector_skip_stops_at_matching_close_paren() {
    // Kills #145 (`skip_balanced_parens` L290: `let mut depth: usize = 1 -> 2`).
    let forms = parse_sexps("#((1)) after");
    assert_eq!(forms.len(), 2);
    assert!(matches!(
        &forms[0],
        Sexp::Vector {
            start_line: 1,
            end_line: 1
        }
    ));
    assert_eq!(forms[1].as_sym(), Some("after"));
}

#[test]
fn vector_skip_comment_stops_at_newline() {
    // Kills #145 (`skip_balanced_parens` L290: `*pos += 1 -> *pos += 2` inside `;` skip).
    // Odd byte count from `;` to `\n` (";" = 1 byte) causes stride-2 to jump past `\n`.
    let forms = parse_sexps("#(;\n1) after");
    assert_eq!(forms.len(), 2);
    assert!(matches!(
        &forms[0],
        Sexp::Vector {
            start_line: 1,
            end_line: 2
        }
    ));
    assert_eq!(forms[1].as_sym(), Some("after"));
    assert_eq!(forms[1].start_line(), 2);
}
