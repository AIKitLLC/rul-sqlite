#!/usr/bin/env python3
"""Fail-closed Rust leaf-crate PITest-style mutation testing harness.

HONESTY NOTICE:
  `AIKitLLC/alien-pit v2.0.0` mutates `.aln` (Alien Lisp) source — NOT `.rs`.
  This standalone Python script is a separate Rust mutation harness modeled on
  alien-pit v2.0.0's contract:
    - Isolated temp workspace copy ONLY (never mutates the live repository)
    - Baseline build + test green gate before any mutant executes
    - Fail-closed exit codes:
        0 = pass (meets score threshold, ratchets, and !all_unviable)
        1 = error (bad args, symlink/escape, corrupt input, baseline failure)
        2 = gate fail (below --min-score, > --max-survivors,
                       > --max-unviable-rate-bps, baseline drop, or all_unviable)
    - Report v3 JSON output aligned with alien-pit v2.0.0's
      docs/schema/report-v3.schema.json (15 mutator families, SHA-256 attestation)
    - Deterministic seed, cap, line filter, and per-mutant build/test timeouts
    - Built-in --self-test mode (no Cargo build required)
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import random
import re
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

TOOL_VERSION = "alien_pit_rs/1.0.0 (rust-pitest; not alien-pit .aln CLI)"

ALL_FAMILIES: tuple[str, ...] = (
    "boundary",
    "cond_neg",
    "arith",
    "bitwise",
    "bool_const",
    "branch",
    "eq_neg",
    "const_num",
    "return_val",
    "incr_decr",
    "negate_arith",
    "arg_swap",
    "str_const",
    "float_const",
    "cond_drop",
)

KIND_PRESETS: dict[str, tuple[str, ...]] = {
    "fast": ("boundary", "cond_neg"),
    "standard": ("boundary", "cond_neg", "arith", "bitwise", "bool_const", "branch"),
    "strong": (
        "boundary",
        "cond_neg",
        "arith",
        "bitwise",
        "bool_const",
        "branch",
        "eq_neg",
        "const_num",
        "return_val",
    ),
    "all": ALL_FAMILIES,
}

V3_REQUIRED_BY_KIND = ("boundary", "cond_neg", "arith", "bitwise", "bool_const", "branch")
IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
INT_LIT_RE = re.compile(r"^(0|1|[2-9]|[1-9][0-9]|1[0-9]{2}|2[0-4][0-9]|25[0-5])((?:u|i)(?:8|16|32|64|128|size))?$")
FLOAT_LIT_RE = re.compile(r"^([0-9]+\.[0-9]+(?:[eE][+-]?[0-9]+)?)(f32|f64)?$")


@dataclass(frozen=True)
class Token:
    kind: str  # 'ident', 'num', 'str', 'op', 'punct'
    text: str
    start: int
    end: int
    line: int
    col: int


@dataclass(frozen=True)
class MutantSite:
    id: int
    kind: str
    line: int
    col: int
    start: int
    end: int
    fn: str
    orig: str
    repl: str
    source_line: str


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _max_rss_bytes_children() -> int:
    rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    # macOS reports bytes; Linux reports KiB.
    if platform.system() == "Darwin":
        return int(rss)
    return int(rss) * 1024


def _is_ident_start(ch: str) -> bool:
    return ch.isalpha() or ch == "_"


def _is_ident_cont(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _line_starts(src: str) -> list[int]:
    starts = [0]
    for idx, ch in enumerate(src):
        if ch == "\n":
            starts.append(idx + 1)
    return starts


def _offset_to_line_col(starts: list[int], offset: int) -> tuple[int, int]:
    lo, hi = 0, len(starts) - 1
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if starts[mid] <= offset:
            lo = mid
        else:
            hi = mid - 1
    return lo + 1, (offset - starts[lo]) + 1


def _source_line(src: str, line: int) -> str:
    lines = src.splitlines()
    if 1 <= line <= len(lines):
        return lines[line - 1]
    return ""


def _find_cfg_test_spans(src: str) -> list[tuple[int, int]]:
    """Find byte spans of `#[cfg(test)] mod ... { ... }` so tests are not mutated."""
    spans: list[tuple[int, int]] = []
    for m in re.finditer(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", src):
        pos = m.end()
        # Allow whitespace, comments, or extra attributes between #[cfg(test)] and `mod`.
        rest_m = re.search(r"\b(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*\{", src[pos:])
        if not rest_m:
            continue
        between = src[pos : pos + rest_m.start()]
        if ";" in between:
            continue
        brace_open = pos + rest_m.end() - 1
        depth = 0
        i = brace_open
        n = len(src)
        while i < n:
            ch = src[i]
            nxt = src[i + 1] if i + 1 < n else ""
            if ch == "/" and nxt == "/":
                i += 2
                while i < n and src[i] != "\n":
                    i += 1
                continue
            if ch == "/" and nxt == "*":
                bdepth = 1
                i += 2
                while i < n and bdepth > 0:
                    if i + 1 < n and src[i] == "/" and src[i + 1] == "*":
                        bdepth += 1
                        i += 2
                    elif i + 1 < n and src[i] == "*" and src[i + 1] == "/":
                        bdepth -= 1
                        i += 2
                    else:
                        i += 1
                continue
            if ch == '"':
                i += 1
                while i < n:
                    if src[i] == "\\":
                        i += 2
                    elif src[i] == '"':
                        i += 1
                        break
                    else:
                        i += 1
                continue
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    spans.append((m.start(), i + 1))
                    break
            i += 1
    return spans


def _in_spans(offset: int, spans: list[tuple[int, int]]) -> bool:
    return any(s <= offset < e for s, e in spans)


def _tokenize_rust(src: str, skip_spans: list[tuple[int, int]]) -> list[Token]:
    """Comment/string/attribute-aware Rust lexer yielding tokens outside comments/attrs."""
    starts = _line_starts(src)
    tokens: list[Token] = []
    i = 0
    n = len(src)
    multi_ops = (
        "<<=", ">>=", "..=", "...",
        "==", "!=", "<=", ">=", "&&", "||", "<<", ">>",
        "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
        "->", "=>", "::", "..",
    )
    while i < n:
        ch = src[i]
        if ch.isspace():
            i += 1
            continue
        nxt = src[i + 1] if i + 1 < n else ""
        # Line comment
        if ch == "/" and nxt == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue
        # Block comment (nested)
        if ch == "/" and nxt == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if i + 1 < n and src[i] == "/" and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif i + 1 < n and src[i] == "*" and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # Attribute #[...] or #![...]
        if ch == "#" and (nxt == "[" or (nxt == "!" and i + 2 < n and src[i + 2] == "[")):
            j = i + (3 if nxt == "!" else 2)
            depth = 1
            while j < n and depth > 0:
                if src[j] == '"':
                    j += 1
                    while j < n:
                        if src[j] == "\\":
                            j += 2
                        elif src[j] == '"':
                            j += 1
                            break
                        else:
                            j += 1
                    continue
                if src[j] == "[":
                    depth += 1
                elif src[j] == "]":
                    depth -= 1
                j += 1
            i = j
            continue
        # Raw string r#"..."# / br#"..."#
        if ch == "r" or (ch in ("b", "c") and nxt == "r"):
            j = i + (2 if ch in ("b", "c") else 1)
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                j += 1
                end_tok = '"' + ("#" * hashes)
                end_pos = src.find(end_tok, j)
                end_i = n if end_pos == -1 else end_pos + len(end_tok)
                if not _in_spans(i, skip_spans):
                    ln, cl = _offset_to_line_col(starts, i)
                    tokens.append(Token("str", src[i:end_i], i, end_i, ln, cl))
                i = end_i
                continue
        # Byte / C string
        if ch in ("b", "c") and nxt == '"':
            j = i + 2
            while j < n:
                if src[j] == "\\":
                    j += 2
                elif src[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
            if not _in_spans(i, skip_spans):
                ln, cl = _offset_to_line_col(starts, i)
                tokens.append(Token("str", src[i:j], i, j, ln, cl))
            i = j
            continue
        # Normal string
        if ch == '"':
            j = i + 1
            while j < n:
                if src[j] == "\\":
                    j += 2
                elif src[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
            if not _in_spans(i, skip_spans):
                ln, cl = _offset_to_line_col(starts, i)
                tokens.append(Token("str", src[i:j], i, j, ln, cl))
            i = j
            continue
        # Char literal vs lifetime
        if ch == "'":
            if nxt == "\\" and i + 2 < n:
                j = i + 2
                while j < n and src[j] != "'" and src[j] != "\n":
                    j += 1
                if j < n and src[j] == "'":
                    j += 1
                i = j
                continue
            if i + 2 < n and src[i + 2] == "'":
                i += 3
                continue
            # Lifetime 'a
            j = i + 1
            while j < n and _is_ident_cont(src[j]):
                j += 1
            i = max(j, i + 1)
            continue
        # Identifier
        if _is_ident_start(ch):
            j = i + 1
            while j < n and _is_ident_cont(src[j]):
                j += 1
            if not _in_spans(i, skip_spans):
                ln, cl = _offset_to_line_col(starts, i)
                tokens.append(Token("ident", src[i:j], i, j, ln, cl))
            i = j
            continue
        # Number literal (keep floats intact; avoid splitting 0..10 range)
        if ch.isdigit():
            j = i
            if ch == "0" and nxt in ("x", "X", "o", "O", "b", "B"):
                j += 2
                while j < n and (src[j].isalnum() or src[j] == "_"):
                    j += 1
            else:
                while j < n and (src[j].isdigit() or src[j] == "_"):
                    j += 1
                if j < n and src[j] == "." and (j + 1 >= n or src[j + 1] != ".") and (j + 1 < n and src[j + 1].isdigit()):
                    j += 1
                    while j < n and (src[j].isdigit() or src[j] == "_"):
                        j += 1
                    if j < n and src[j] in ("e", "E"):
                        k = j + 1
                        if k < n and src[k] in ("+", "-"):
                            k += 1
                        if k < n and src[k].isdigit():
                            j = k
                            while j < n and (src[j].isdigit() or src[j] == "_"):
                                j += 1
                while j < n and (src[j].isalpha() or src[j].isdigit() or src[j] == "_"):
                    j += 1
            if not _in_spans(i, skip_spans):
                ln, cl = _offset_to_line_col(starts, i)
                tokens.append(Token("num", src[i:j], i, j, ln, cl))
            i = j
            continue
        # Operators / punctuation
        matched = None
        for op in multi_ops:
            if src.startswith(op, i):
                matched = op
                break
        if matched is not None:
            if not _in_spans(i, skip_spans):
                ln, cl = _offset_to_line_col(starts, i)
                tokens.append(Token("op", matched, i, i + len(matched), ln, cl))
            i += len(matched)
            continue
        kind = "punct" if ch in "(){}[],;:.?" else "op"
        if not _in_spans(i, skip_spans):
            ln, cl = _offset_to_line_col(starts, i)
            tokens.append(Token(kind, ch, i, i + 1, ln, cl))
        i += 1
    return tokens


def _prev_meaningful(tokens: list[Token], idx: int) -> Token | None:
    return tokens[idx - 1] if idx > 0 else None


def _next_meaningful(tokens: list[Token], idx: int) -> Token | None:
    return tokens[idx + 1] if idx + 1 < len(tokens) else None


def _is_expr_prev(prev: Token | None) -> bool:
    if prev is None:
        return False
    if prev.text in (")", "]", "}"):
        return True
    if prev.kind == "num":
        return True
    if prev.kind == "ident" and prev.text not in (
        "return", "let", "if", "else", "while", "for", "in", "match",
        "as", "mut", "ref", "const", "type", "where", "pub", "fn",
        "struct", "enum", "impl", "use", "mod",
    ):
        return True
    return False


def _is_type_angle(tokens: list[Token], idx: int) -> bool:
    """Heuristic: reject `<` / `>` in generic parameter/argument positions."""
    prev = _prev_meaningful(tokens, idx)
    nxt = _next_meaningful(tokens, idx)
    tok = tokens[idx].text
    if tok == "<":
        if prev is not None and prev.text in ("fn", "struct", "enum", "trait", "impl", "type", "for"):
            return True
        if prev is not None and prev.text == "::":
            return True
        if prev is not None and prev.kind == "ident" and prev.text[:1].isupper():
            return True
        if nxt is not None and nxt.text in ("const", "mut", "dyn"):
            return True
        if prev is not None and prev.kind == "ident" and idx + 2 < len(tokens):
            if tokens[idx + 1].kind == "ident" and tokens[idx + 1].text[:1].isupper():
                # Could be `foo<T>` or `x < MAX`; check for matching `>` before `;{}`
                j = idx + 1
                depth = 1
                while j < len(tokens) and depth > 0:
                    t = tokens[j].text
                    if t in (";", "{", "}", "&&", "||"):
                        break
                    if t == "<":
                        depth += 1
                    elif t == ">":
                        depth -= 1
                    j += 1
                if depth == 0 and prev.text not in ("if", "while", "return", "let"):
                    return True
    if tok == ">":
        if prev is not None and (prev.text == "," or prev.text == "<"):
            return True
        if nxt is not None and nxt.text in ("(", "::", "{", ";", ",", "[", ">", "="):
            if prev is not None and prev.kind == "ident" and prev.text[:1].isupper():
                return True
        # Walk backwards briefly to see if inside a generic `<...>` (e.g. `Result<i64, Err>`)
        depth = 1
        j = idx - 1
        while j >= 0 and idx - j <= 16 and depth > 0:
            t = tokens[j].text
            if t in (";", "{", "}", "&&", "||", "==", "!=", "let", "if", "return", "while"):
                return False
            if t == ">":
                depth += 1
            elif t == "<":
                depth -= 1
                if depth == 0:
                    p = _prev_meaningful(tokens, j)
                    if p is not None and (
                        p.text in ("fn", "struct", "enum", "trait", "impl", "type", "::", "for")
                        or (p.kind == "ident" and p.text[:1].isupper())
                    ):
                        return True
            j -= 1
    return False


def _is_match_pattern_line(src: str, line: int) -> bool:
    s = _source_line(src, line).strip()
    if "=>" in s and " if " not in s:
        return True
    return False


def _is_macro_format_call(tokens: list[Token], idx: int) -> bool:
    """Skip string literal mutation in panic!/format!/assert*/expect/Err-context strings."""
    j = idx - 1
    depth = 0
    while j >= 0 and idx - j <= 10:
        t = tokens[j].text
        if t == ")":
            depth += 1
        elif t == "(":
            if depth == 0:
                prev = _prev_meaningful(tokens, j)
                if prev is not None:
                    if prev.text == "!" and j >= 2:
                        mname = tokens[j - 2].text
                        if mname in ("format", "panic", "assert", "assert_eq", "assert_ne", "expect", "write", "writeln", "eprintln", "println", "unimplemented", "unreachable", "todo"):
                            return True
                    if prev.text in ("expect", "panic_any", "from", "into"):
                        return True
                break
            depth -= 1
        j -= 1
    return False


def discover_mutants(
    src: str,
    allowed_kinds: set[str],
    line_filter: set[int] | None = None,
    skip_cfg_test: bool = True,
) -> list[MutantSite]:
    """Discover Rust mutation sites across all 15 alien-pit-aligned families."""
    skip_spans = _find_cfg_test_spans(src) if skip_cfg_test else []
    tokens = _tokenize_rust(src, skip_spans)
    sites: list[MutantSite] = []
    next_id = 1

    # Track enclosing fn name and whether we are inside a function body (not header/const/type).
    brace_stack: list[tuple[str, str]] = []  # (kind, name)
    pending_fn_name: str | None = None
    in_fn_header = False
    in_use_or_extern = False
    in_const_or_static_decl = False
    generic_depth = 0
    angle_pending = False

    def cur_fn() -> str:
        for kind, name in reversed(brace_stack):
            if kind == "fn":
                return name
        return "<top>"

    def in_fn_body() -> bool:
        return any(kind == "fn" for kind, _ in brace_stack)

    def add(kind: str, tok: Token, repl: str, start: int | None = None, end: int | None = None, orig: str | None = None) -> None:
        nonlocal next_id
        if kind not in allowed_kinds:
            return
        if line_filter is not None and tok.line not in line_filter:
            return
        s = tok.start if start is None else start
        e = tok.end if end is None else end
        o = tok.text if orig is None else orig
        if o == repl:
            return
        sites.append(
            MutantSite(
                id=next_id,
                kind=kind,
                line=tok.line,
                col=tok.col,
                start=s,
                end=e,
                fn=cur_fn(),
                orig=o,
                repl=repl,
                source_line=_source_line(src, tok.line),
            )
        )
        next_id += 1

    i = 0
    n = len(tokens)
    while i < n:
        tok = tokens[i]
        prev = _prev_meaningful(tokens, i)
        nxt = _next_meaningful(tokens, i)

        # Skip `use ...;` and `extern ...` declarations
        if tok.kind == "ident" and tok.text in ("use", "extern"):
            in_use_or_extern = True
        elif tok.text == ";" and in_use_or_extern:
            in_use_or_extern = False
            i += 1
            continue

        # Skip `const X: T = ...;` / `static X: T = ...;` (const array sizes, discriminants)
        if tok.kind == "ident" and tok.text in ("const", "static") and (
            prev is None or prev.text in ("{", "}", ";", "pub", ")")
        ):
            if nxt is not None and nxt.kind == "ident" and nxt.text != "fn":
                in_const_or_static_decl = True
        elif tok.text == ";" and in_const_or_static_decl:
            in_const_or_static_decl = False
            i += 1
            continue

        # Function scope tracking
        if tok.kind == "ident" and tok.text == "fn" and nxt is not None and nxt.kind == "ident":
            pending_fn_name = nxt.text
            in_fn_header = True
            generic_depth = 0
            angle_pending = False
            i += 1
            continue
        if in_fn_header:
            if tok.text == "<":
                generic_depth += 1
                angle_pending = True
            elif tok.text == ">" and angle_pending:
                generic_depth = max(0, generic_depth - 1)
                if generic_depth == 0:
                    angle_pending = False
            elif tok.text == "{":
                brace_stack.append(("fn", pending_fn_name or "<fn>"))
                pending_fn_name = None
                in_fn_header = False
            elif tok.text == ";":
                pending_fn_name = None
                in_fn_header = False
            i += 1
            continue

        if tok.text == "{":
            brace_stack.append(("block", cur_fn()))
            i += 1
            continue
        if tok.text == "}":
            if brace_stack:
                brace_stack.pop()
            i += 1
            continue

        if in_use_or_extern or in_const_or_static_decl or not in_fn_body():
            i += 1
            continue

        # Skip type annotation lines/segments after `:` (rough guard: `let x: u8 = ...`, `as usize`)
        if prev is not None and prev.text == "as":
            i += 1
            continue

        t = tok.text
        line_str = _source_line(src, tok.line)
        if "pit:ignore" in line_str:
            i += 1
            continue

        # 1. boundary & 2. cond_neg (relational)
        if tok.kind == "op" and t in ("<", "<=", ">", ">="):
            if t in ("<", ">") and _is_type_angle(tokens, i):
                i += 1
                continue
            if _is_expr_prev(prev):
                if t == "<":
                    add("boundary", tok, "<=")
                    add("cond_neg", tok, ">=")
                elif t == "<=":
                    add("boundary", tok, "<")
                    add("cond_neg", tok, ">")
                elif t == ">":
                    add("boundary", tok, ">=")
                    add("cond_neg", tok, "<=")
                elif t == ">=":
                    add("boundary", tok, ">")
                    add("cond_neg", tok, "<")
        # 2. cond_neg (logical && / ||)
        elif tok.kind == "op" and t == "&&":
            if _is_expr_prev(prev):
                add("cond_neg", tok, "||")
        elif tok.kind == "op" and t == "||":
            if _is_expr_prev(prev):
                add("cond_neg", tok, "&&")
        # 7. eq_neg (== / !=)
        elif tok.kind == "op" and t == "==":
            if _is_expr_prev(prev):
                add("eq_neg", tok, "!=")
        elif tok.kind == "op" and t == "!=":
            if _is_expr_prev(prev):
                add("eq_neg", tok, "==")
        # 3. arith (+ - * / %)
        elif tok.kind == "op" and t in ("+", "-", "*", "/", "%"):
            if _is_expr_prev(prev):
                if prev is not None and prev.text in ("&", "pub", "use", "crate", "super"):
                    pass
                elif t == "+":
                    add("arith", tok, "-")
                elif t == "-":
                    add("arith", tok, "+")
                elif t == "*":
                    add("arith", tok, "/")
                elif t == "/":
                    add("arith", tok, "*")
                elif t == "%":
                    add("arith", tok, "*")
            # 11. negate_arith: unary `-` before ident/num/(`(`)
            elif t == "-" and nxt is not None and (
                nxt.kind in ("num", "ident") or nxt.text == "("
            ) and prev is not None and prev.text in ("(", "=", ",", "return", ":", "[", "==", "!=", "<", "<=", ">", ">="):
                # Do not emit inside match arm pattern lines (e.g. `-1 => ...`)
                if not _is_match_pattern_line(src, tok.line):
                    add("negate_arith", tok, "")
        # 10. incr_decr (+= / -=)
        elif tok.kind == "op" and t in ("+=", "-="):
            if _is_expr_prev(prev):
                add("incr_decr", tok, "-=" if t == "+=" else "+=")
        # 4. bitwise (& | ^ << >>)
        elif tok.kind == "op" and t in ("&", "|", "^", "<<", ">>"):
            if t in ("<<", ">>") and _is_expr_prev(prev):
                add("bitwise", tok, ">>" if t == "<<" else "<<")
            elif t == "^" and _is_expr_prev(prev):
                add("bitwise", tok, "&")
            elif t == "&" and _is_expr_prev(prev) and nxt is not None and nxt.text not in ("mut", "self", "["):
                # Avoid `&` patterns or reference starts after `=`/`(`/`,`/`:`
                add("bitwise", tok, "|")
            elif t == "|" and _is_expr_prev(prev) and nxt is not None and nxt.text not in ("|", "mut"):
                # Skip match-arm OR patterns (e.g. `A | B =>`)
                if not _is_match_pattern_line(src, tok.line):
                    add("bitwise", tok, "&")
        # 5. bool_const
        elif tok.kind == "ident" and t in ("true", "false"):
            if not _is_match_pattern_line(src, tok.line) and not (prev is not None and prev.text == "return"):
                add("bool_const", tok, "false" if t == "true" else "true")
        # 6. branch & 15. cond_drop (`if <cond> {`, `else if <cond> {`, skipping `if let`)
        elif tok.kind == "ident" and t == "if":
            if nxt is not None and nxt.text != "let":
                # Find matching `{` at paren/brace depth 0 on this statement
                j = i + 1
                pdepth = 0
                bdepth = 0
                end_tok = None
                while j < n and j - i <= 40:
                    jt = tokens[j].text
                    if jt == "(":
                        pdepth += 1
                    elif jt == ")":
                        pdepth -= 1
                    elif jt == "[" :
                        bdepth += 1
                    elif jt == "]":
                        bdepth -= 1
                    elif jt in ("{", "=>") and pdepth == 0 and bdepth == 0:
                        end_tok = tokens[j]
                        break
                    elif jt == ";" and pdepth == 0:
                        break
                    j += 1
                if end_tok is not None and j > i + 1:
                    c_start = tokens[i + 1].start
                    c_end = tokens[j - 1].end
                    orig_cond = src[c_start:c_end]
                    if orig_cond.strip() not in ("true", "false"):
                        if prev is not None and prev.text == "else":
                            add("cond_drop", tokens[i + 1], "false", c_start, c_end, orig_cond)
                        elif end_tok.text == "=>":
                            add("cond_drop", tokens[i + 1], "true", c_start, c_end, orig_cond)
                            add("cond_drop", tokens[i + 1], "false", c_start, c_end, orig_cond)
                        else:
                            add("branch", tokens[i + 1], "true", c_start, c_end, orig_cond)
                            add("branch", tokens[i + 1], "false", c_start, c_end, orig_cond)
        # 7. eq_neg on `.is_nan()`, `.is_finite()`, `.is_empty()`
        elif tok.kind == "ident" and t in ("is_nan", "is_finite", "is_empty"):
            if prev is not None and prev.text == "." and nxt is not None and nxt.text == "(" and i + 2 < n and tokens[i + 2].text == ")":
                # Walk back over receiver chain `ident(.ident)*`
                r = i - 2
                while r >= 0 and tokens[r].kind == "ident":
                    if r >= 2 and tokens[r - 1].text == ".":
                        r -= 2
                    else:
                        break
                if r >= 0:
                    rec_tok = tokens[r]
                    prev_rec = _prev_meaningful(tokens, r)
                    if prev_rec is not None and prev_rec.text == "!":
                        # Remove negation `!x.is_nan()` -> `x.is_nan()`
                        add("eq_neg", prev_rec, "", prev_rec.start, prev_rec.end, "!")
                    else:
                        expr_end = tokens[i + 2].end
                        orig_expr = src[rec_tok.start:expr_end]
                        add("eq_neg", rec_tok, f"!({orig_expr})", rec_tok.start, expr_end, orig_expr)
        # 9. return_val on explicit `return <expr>;`
        elif tok.kind == "ident" and t == "return":
            j = i + 1
            while j < n and tokens[j].text != ";":
                j += 1
            if j < n and j > i + 1:
                expr_s = tokens[i + 1].start
                expr_e = tokens[j - 1].end
                expr_txt = src[expr_s:expr_e].strip()
                if expr_txt == "true":
                    add("return_val", tokens[i + 1], "false", expr_s, expr_e, expr_txt)
                elif expr_txt == "false":
                    add("return_val", tokens[i + 1], "true", expr_s, expr_e, expr_txt)
                elif expr_txt == "None":
                    pass
                elif expr_txt.startswith("Some("):
                    add("return_val", tokens[i + 1], "None", expr_s, expr_e, expr_txt)
                elif expr_txt == "0":
                    add("return_val", tokens[i + 1], "1", expr_s, expr_e, expr_txt)
                elif expr_txt == "1":
                    add("return_val", tokens[i + 1], "0", expr_s, expr_e, expr_txt)
        # 11. negate_arith & 12. arg_swap on safe Rust arithmetic/minmax methods
        elif tok.kind == "ident" and prev is not None and prev.text == ".":
            if t == "saturating_add":
                add("negate_arith", tok, "saturating_sub")
            elif t == "saturating_sub":
                add("negate_arith", tok, "saturating_add")
            elif t == "wrapping_add":
                add("negate_arith", tok, "wrapping_sub")
            elif t == "wrapping_sub":
                add("negate_arith", tok, "wrapping_add")
            elif t == "min" and nxt is not None and nxt.text == "(":
                add("arg_swap", tok, "max")
            elif t == "max" and nxt is not None and nxt.text == "(":
                add("arg_swap", tok, "min")
        # 8. const_num & 10. incr_decr & 14. float_const
        elif tok.kind == "num":
            # Skip tuple indices `.0`, array type lengths `[T; 4]`, and match patterns.
            if prev is not None and prev.text in (".", ";"):
                i += 1
                continue
            if _is_match_pattern_line(src, tok.line):
                i += 1
                continue
            fm = FLOAT_LIT_RE.match(t)
            if fm:
                base, sfx = fm.group(1), fm.group(2) or ""
                try:
                    val = float(base)
                except ValueError:
                    val = 0.0
                if val == 0.0:
                    add("float_const", tok, f"1.0{sfx}")
                else:
                    add("float_const", tok, f"0.0{sfx}")
            else:
                im = INT_LIT_RE.match(t)
                if im:
                    base, sfx = im.group(1), im.group(2) or ""
                    iv = int(base)
                    if iv == 0:
                        add("const_num", tok, f"1{sfx}")
                    elif iv == 1:
                        add("const_num", tok, f"0{sfx}")
                        add("incr_decr", tok, f"2{sfx}")
                    elif 2 <= iv <= 255:
                        add("incr_decr", tok, f"{iv + 1}{sfx}")
        # 13. str_const
        elif tok.kind == "str" and t.startswith('"') and t.endswith('"'):
            if not _is_macro_format_call(tokens, i) and not _is_match_pattern_line(src, tok.line):
                if t == '""':
                    add("str_const", tok, '"__pit__"')
                else:
                    add("str_const", tok, '""')
        i += 1

    return sites


def _parse_kinds(spec: str) -> set[str]:
    spec = spec.strip()
    if spec in KIND_PRESETS:
        return set(KIND_PRESETS[spec])
    out: set[str] = set()
    for part in spec.split(","):
        p = part.strip()
        if not p:
            continue
        if p not in ALL_FAMILIES:
            raise ValueError(f"unknown mutator family: {p!r}")
        out.add(p)
    if not out:
        raise ValueError("empty --kinds filter")
    return out


def _parse_lines(spec: str | None) -> set[int] | None:
    if not spec:
        return None
    out: set[int] = set()
    for part in spec.split(","):
        p = part.strip()
        if not p:
            continue
        if "-" in p:
            a_s, b_s = p.split("-", 1)
            a, b = int(a_s), int(b_s)
            if a < 1 or b < a or b - a > 100_000:
                raise ValueError(f"invalid line range: {p!r}")
            out.update(range(a, b + 1))
        else:
            v = int(p)
            if v < 1:
                raise ValueError(f"invalid line number: {p!r}")
            out.add(v)
    return out


def _validate_target_path(repo_root: Path, target_arg: str) -> tuple[Path, Path]:
    """Fail closed on missing files, symlinks, non-.rs files, or repo-root escape."""
    root_real = repo_root.resolve()
    raw = Path(target_arg)
    candidate = raw if raw.is_absolute() else (repo_root / raw)
    # Reject symlinks along the path relative to repo_root.
    if candidate.is_symlink():
        raise ValueError(f"target must not be a symlink: {target_arg}")
    resolved = candidate.resolve()
    try:
        rel = resolved.relative_to(root_real)
    except ValueError as exc:
        raise ValueError(f"target escapes repo root: {target_arg}") from exc
    cur = root_real
    for part in rel.parts:
        cur = cur / part
        if cur.is_symlink():
            raise ValueError(f"target path traverses symlink: {cur}")
    if not resolved.is_file():
        raise ValueError(f"target is not a regular file: {target_arg}")
    if resolved.suffix != ".rs":
        raise ValueError(f"target must be a .rs file: {target_arg}")
    return resolved, rel


def _detect_package_name(target_abs: Path, repo_root: Path) -> str:
    cur = target_abs.parent
    root_real = repo_root.resolve()
    while True:
        manifest = cur / "Cargo.toml"
        if manifest.is_file():
            m = re.search(r'(?m)^\s*name\s*=\s*"([^"]+)"', manifest.read_text(encoding="utf-8"))
            if m:
                return m.group(1)
        if cur == root_real or cur == cur.parent:
            break
        cur = cur.parent
    raise ValueError(f"could not detect Cargo package name for {target_abs}")


def _write_and_freshen(path: Path, data: bytes, prev_mtime_ns: int = 0) -> int:
    """Write bytes and ensure a strictly newer real-clock mtime so Cargo never reuses a stale artifact."""
    path.write_bytes(data)
    st_ns = path.stat().st_mtime_ns
    for _ in range(50):
        if st_ns > prev_mtime_ns:
            return st_ns
        time.sleep(0.005)
        os.utime(path, None)
        st_ns = path.stat().st_mtime_ns
    raise RuntimeError(f"filesystem mtime did not advance past {prev_mtime_ns} for {path}")


def _stage_workspace_clean(repo_root: Path, target_rel: Path, stage_root: Path) -> Path:
    """Walk target_rel directory chain: symlink every untouched sibling, physically
    copy ONLY target_rel (with fresh real-clock mtime) so the live repo cannot be mutated."""
    parts = target_rel.parts
    cur_src = repo_root
    cur_dst = stage_root
    cur_dst.mkdir(parents=True, exist_ok=True)
    for depth, part in enumerate(parts):
        is_leaf = depth == len(parts) - 1
        for entry in os.listdir(cur_src):
            if depth == 0 and entry in (".git", "target"):
                continue
            src_e = cur_src / entry
            dst_e = cur_dst / entry
            if entry == part:
                if is_leaf:
                    _write_and_freshen(dst_e, src_e.read_bytes(), 0)
                else:
                    dst_e.mkdir(parents=True, exist_ok=True)
            else:
                os.symlink(src_e, dst_e)
        cur_src = cur_src / part
        cur_dst = cur_dst / part
    staged = stage_root / target_rel
    if not staged.is_file() or staged.is_symlink():
        raise RuntimeError("staging failed: target copy is missing or symlinked")
    return staged


def _format_baseline_path(baseline_path: Path, repo_root: Path) -> str:
    """Return a repo-relative POSIX path, or basename if outside repo_root (never host abs paths)."""
    try:
        rel = baseline_path.resolve().relative_to(repo_root.resolve())
        rel_str = rel.as_posix()
        if rel_str:
            return rel_str
    except ValueError:
        pass
    return baseline_path.name or "baseline.json"


def _run_cmd(cmd: list[str], cwd: Path, env: dict[str, str], timeout_s: float) -> tuple[int, bool, str]:
    """Run subprocess in its own process group so timeouts kill descendants cleanly."""
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        try:
            out, _ = proc.communicate(timeout=timeout_s)
            return proc.returncode, False, out.decode("utf-8", errors="replace")
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            out, _ = proc.communicate()
            return -1, True, out.decode("utf-8", errors="replace")
    except OSError as exc:
        return 127, False, str(exc)


def _restore_baseline(
    staged_target: Path,
    orig_bytes: bytes,
    last_mtime_ns: int,
    build_quiet: list[str],
    stage_root: Path,
    env: dict[str, str],
    build_timeout: float,
    *,
    writer: Any = _write_and_freshen,
    runner: Any = _run_cmd,
) -> str | None:
    """Restore unmodified target bytes and rebuild baseline in shared CARGO_TARGET_DIR.

    Returns an error string on failure (never raises), so callers can surface
    restore failures without masking an earlier fatal error or exception.
    """
    try:
        writer(staged_target, orig_bytes, last_mtime_ns)
        r_rc, r_to, r_out = runner(build_quiet, stage_root, env, build_timeout)
    except (OSError, RuntimeError) as exc:
        return f"baseline restore failed: {exc}"
    if r_to or r_rc != 0:
        tail = [ln.strip() for ln in r_out.splitlines() if ln.strip()][-3:]
        detail = " | ".join(tail) if tail else "no output"
        return f"baseline restore rebuild failed (rc={r_rc}, timeout={r_to}): {detail}"
    return None


def _score_bps(killed: int, timeout: int, survived: int) -> int:
    denom = killed + timeout + survived
    if denom == 0:
        return 0
    return ((killed + timeout) * 10_000) // denom


def _unviable_rate_bps(unviable: int, total: int) -> int:
    if total == 0:
        return 0
    return (unviable * 10_000) // total


def _load_baseline(path: Path) -> dict[str, Any]:
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"baseline is missing or a symlink: {path}")
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or "score_bps" not in data or "survived" not in data:
        raise ValueError("baseline JSON missing required score_bps/survived fields")
    if not isinstance(data["score_bps"], int) or not isinstance(data["survived"], int):
        raise ValueError("baseline score_bps/survived must be integers")
    if not (0 <= data["score_bps"] <= 10_000) or data["survived"] < 0:
        raise ValueError("baseline score_bps/survived out of range")
    return data


def _build_report_v3(
    target_rel_str: str,
    sites: list[MutantSite],
    outcomes: list[tuple[MutantSite, str, int]],
    threshold_bps: int,
    elapsed_ms: int,
    baseline_result: dict[str, Any] | None,
) -> dict[str, Any]:
    total = len(outcomes)
    killed = sum(1 for _, st, _ in outcomes if st == "killed")
    timeout = sum(1 for _, st, _ in outcomes if st == "timeout")
    survived = sum(1 for _, st, _ in outcomes if st == "survived")
    unviable = sum(1 for _, st, _ in outcomes if st == "unviable")
    viable = killed + timeout + survived
    all_unviable = total > 0 and viable == 0
    score_bps = _score_bps(killed, timeout, survived)
    unv_bps = _unviable_rate_bps(unviable, total)
    meets = (not all_unviable) and score_bps >= threshold_bps

    by_kind: dict[str, dict[str, int]] = {}
    for fam in ALL_FAMILIES:
        fam_out = [o for o in outcomes if o[0].kind == fam]
        if fam not in V3_REQUIRED_BY_KIND and not fam_out:
            continue
        fk = sum(1 for _, st, _ in fam_out if st == "killed")
        ft = sum(1 for _, st, _ in fam_out if st == "timeout")
        fs = sum(1 for _, st, _ in fam_out if st == "survived")
        fu = sum(1 for _, st, _ in fam_out if st == "unviable")
        by_kind[fam] = {
            "total": len(fam_out),
            "killed": fk,
            "timeout": ft,
            "survived": fs,
            "unviable": fu,
            "no_coverage": 0,
            "equivalent_pruned": 0,
            "score_bps": _score_bps(fk, ft, fs),
        }

    fn_map: dict[str, list[tuple[MutantSite, str, int]]] = {}
    for o in outcomes:
        fn_map.setdefault(o[0].fn, []).append(o)
    per_function: list[dict[str, Any]] = []
    for fn_name in sorted(fn_map):
        fout = fn_map[fn_name]
        fk = sum(1 for _, st, _ in fout if st == "killed")
        ft = sum(1 for _, st, _ in fout if st == "timeout")
        fs = sum(1 for _, st, _ in fout if st == "survived")
        fu = sum(1 for _, st, _ in fout if st == "unviable")
        fsb = _score_bps(fk, ft, fs)
        per_function.append({
            "fn": fn_name,
            "total": len(fout),
            "killed": fk,
            "timeout": ft,
            "survived": fs,
            "unviable": fu,
            "no_coverage": 0,
            "equivalent_pruned": 0,
            "score_bps": fsb,
            "test_strength_bps": fsb,
        })

    survived_mutants: list[dict[str, Any]] = []
    for m, st, ms in outcomes:
        if st != "survived":
            continue
        hint = f"--lines {m.line} --kinds {m.kind}"
        survived_mutants.append({
            "id": m.id,
            "kind": m.kind,
            "line": m.line,
            "col": m.col,
            "start": m.start,
            "end": m.end,
            "fn": m.fn,
            "orig": m.orig,
            "repl": m.repl,
            "source_line": m.source_line,
            "elapsed_ms": ms,
            "repro_hint": hint,
            "status": "survived",
            "equivalent_reason": None,
            "repro_cmd": f"python3 scripts/alien_pit_rs.py --target {target_rel_str} {hint}",
            "suggested_assert": f"Add test distinguishing `{m.orig}` from `{m.repl}` in `{m.fn}` (line {m.line}).",
        })

    report: dict[str, Any] = {
        "target": target_rel_str,
        "total": total,
        "killed": killed,
        "timeout": timeout,
        "survived": survived,
        "unviable": unviable,
        "equivalent": 0,
        "equivalent_pruned": 0,
        "no_coverage": 0,
        "suppressed": 0,
        "score_bps": score_bps,
        "test_strength_bps": score_bps,
        "mutation_score_effective_bps": score_bps,
        "threshold_bps": threshold_bps,
        "mutation_score_pct": round(score_bps / 100.0, 2),
        "unviable_rate_bps": unv_bps,
        "unviable_rate_pct": round(unv_bps / 100.0, 2),
        "all_unviable": all_unviable,
        "elapsed_ms": elapsed_ms,
        "meets_threshold": meets,
        "by_kind": by_kind,
        "per_function": per_function,
        "shard": None,
        "history_stats": None,
        "coverage": None,
        "baseline": baseline_result,
        "survived_mutants": survived_mutants,
    }
    canonical = json.dumps(report, sort_keys=True, separators=(",", ":")).encode("utf-8")
    report["attestation"] = {
        "sha256": _sha256_bytes(canonical),
        "tool_version": TOOL_VERSION,
    }
    return report


def _evaluate_gate(
    report: dict[str, Any],
    max_survivors: int | None,
    max_unviable_rate_bps: int | None,
    baseline_passed: bool,
) -> tuple[int, list[str]]:
    reasons: list[str] = []
    if report["all_unviable"]:
        reasons.append("all_unviable=true (0 viable mutants executed)")
    if not report["meets_threshold"]:
        reasons.append(f"score_bps={report['score_bps']} < min_score={report['threshold_bps']}")
    if max_survivors is not None and report["survived"] > max_survivors:
        reasons.append(f"survived={report['survived']} > max_survivors={max_survivors}")
    if max_unviable_rate_bps is not None and report["unviable_rate_bps"] > max_unviable_rate_bps:
        reasons.append(
            f"unviable_rate_bps={report['unviable_rate_bps']} > max_unviable_rate_bps={max_unviable_rate_bps}"
        )
    if not baseline_passed:
        reasons.append("baseline regression exceeded --max-drop-bps")
    return (2 if reasons else 0), reasons


def _parse_test_executables(cargo_msg_output: str) -> list[str]:
    exes: list[str] = []
    for line in cargo_msg_output.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if obj.get("reason") == "compiler-artifact" and obj.get("profile", {}).get("test"):
            exe = obj.get("executable")
            if isinstance(exe, str) and exe and exe not in exes:
                exes.append(exe)
    return exes


def _package_rebuilt(cargo_msg_output: str, pkg: str) -> bool:
    """Return True iff Cargo freshly compiled at least one artifact for `pkg`."""
    pkg_norm = pkg.replace("-", "_")
    for line in cargo_msg_output.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if obj.get("reason") != "compiler-artifact":
            continue
        if obj.get("fresh") is not False:
            continue
        tname = obj.get("target", {}).get("name", "")
        if tname in (pkg, pkg_norm) or tname.replace("-", "_") == pkg_norm:
            return True
        pkg_id = str(obj.get("package_id", ""))
        if f"#{pkg}@" in pkg_id or f"/{pkg}#" in pkg_id or f" {pkg} " in pkg_id:
            return True
    return False


def _run_self_test() -> int:
    sample = '''
/// Doc comment with x < y && a + b should be skipped.
pub const LIMIT: usize = 10;

pub fn demo(a: f64, b: f64, flag: bool) -> bool {
    let mut x = 0usize;
    x += 1;
    let y = a - b;
    let _neg = -a;
    let _sat = x.saturating_add(1);
    let z = (x & 3) << 1;
    let _m = 1u64.min(2u64);
    let _s = "hello";
    let _f = 0.0f64;
    if a.is_nan() {
        return true;
    } else if flag && y > 0.0 {
        return a == b && z != 0;
    }
    false
}

pub fn generic_fn<T: Clone>(v: T) -> Option<T> {
    if true {
        return Some(v);
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn ignored_mutant() {
        assert!(1 < 2 && 3 == 3);
    }
}
'''
    sites = discover_mutants(sample, set(ALL_FAMILIES))
    kinds = {s.kind for s in sites}
    missing = set(ALL_FAMILIES) - kinds
    assert not missing, f"self-test missing mutator families: {sorted(missing)}"
    # Verify #[cfg(test)] mod tests was skipped.
    assert all(s.fn != "ignored_mutant" and s.line < 30 for s in sites), "cfg(test) leaked into mutants"
    # Verify generic `<T: Clone>` was not treated as relational `<`.
    assert not any(s.orig in ("<", ">") and "generic_fn<T" in s.source_line for s in sites), "generic angle mutated"
    # Verify doc comment skipped.
    assert all(s.line > 3 for s in sites), "comment/const mutated"
    # Verify determinism.
    sites2 = discover_mutants(sample, set(ALL_FAMILIES))
    assert sites == sites2, "discovery not deterministic"

    # Verify fail-closed gate exit codes.
    r_unv = _build_report_v3("crates/x/src/lib.rs", sites[:2], [(sites[0], "unviable", 1)], 0, 1, None)
    assert r_unv["all_unviable"] is True
    rc, _ = _evaluate_gate(r_unv, None, None, True)
    assert rc == 2, f"expected rc=2 for all_unviable, got {rc}"

    r_ok = _build_report_v3(
        "crates/x/src/lib.rs",
        sites[:2],
        [(sites[0], "killed", 10), (sites[1], "timeout", 20)],
        8000,
        30,
        None,
    )
    assert r_ok["score_bps"] == 10_000
    assert r_ok["meets_threshold"] is True
    rc, _ = _evaluate_gate(r_ok, 0, 0, True)
    assert rc == 0, f"expected rc=0 for passing report, got {rc}"
    assert set(V3_REQUIRED_BY_KIND).issubset(set(r_ok["by_kind"].keys()))
    assert re.match(r"^[0-9a-f]{64}$", r_ok["attestation"]["sha256"])

    r_fail = _build_report_v3(
        "crates/x/src/lib.rs",
        sites[:2],
        [(sites[0], "killed", 10), (sites[1], "survived", 10)],
        8000,
        20,
        None,
    )
    assert r_fail["score_bps"] == 5000
    rc, _ = _evaluate_gate(r_fail, None, None, True)
    assert rc == 2
    rc_surv, _ = _evaluate_gate(r_ok | {"survived": 2, "meets_threshold": True}, 1, None, True)
    assert rc_surv == 2

    # Verify symlink rejection & repo-escape rejection.
    with tempfile.TemporaryDirectory() as td:
        td_p = Path(td)
        real_f = td_p / "real.rs"
        real_f.write_text("pub fn f() -> i32 { 0 }\n", encoding="utf-8")
        sym_f = td_p / "sym.rs"
        os.symlink(real_f, sym_f)
        for bad in ("sym.rs", "../escape.rs"):
            try:
                _validate_target_path(td_p, bad)
                raise AssertionError(f"expected rejection for {bad}")
            except ValueError:
                pass
        # Verify staging copies only leaf file and never mutates live file.
        sub = td_p / "crates" / "leaf" / "src"
        sub.mkdir(parents=True)
        leaf = sub / "lib.rs"
        leaf.write_text("pub fn k() -> bool { true }\n", encoding="utf-8")
        orig_sha = _sha256_bytes(leaf.read_bytes())
        (td_p / "crates" / "leaf" / "Cargo.toml").write_text('[package]\nname = "leaf"\n', encoding="utf-8")
        (td_p / "sibling.txt").write_text("untouched", encoding="utf-8")
        stage = td_p / "_stage"
        staged = _stage_workspace_clean(td_p, Path("crates/leaf/src/lib.rs"), stage)
        assert not staged.is_symlink()
        staged.write_text("MUTATED", encoding="utf-8")
        assert _sha256_bytes(leaf.read_bytes()) == orig_sha, "live repo mutated!"
        assert (stage / "sibling.txt").is_symlink()

        # Verify baseline corruption rejected.
        bad_bl = td_p / "bad_bl.json"
        bad_bl.write_text('{"score_bps": "not_int"}', encoding="utf-8")
        try:
            _load_baseline(bad_bl)
            raise AssertionError("corrupt baseline should fail")
        except ValueError:
            pass

        # Verify stale Cargo artifact detection ("fresh": true must be rejected).
        stale_msg = '{"reason":"compiler-artifact","fresh":true,"package_id":"path+file:///x#rulite-frames@0.1.0","target":{"name":"rulite_frames"},"profile":{"test":true},"executable":"/x/t"}'
        fresh_msg = stale_msg.replace('"fresh":true', '"fresh":false')
        assert _package_rebuilt(stale_msg, "rulite-frames") is False
        assert _package_rebuilt(fresh_msg, "rulite-frames") is True

        # Verify baseline.path never leaks host absolute paths.
        inside_bl = td_p / "reports" / "before.json"
        inside_bl.parent.mkdir(parents=True, exist_ok=True)
        inside_bl.write_text("{}", encoding="utf-8")
        assert _format_baseline_path(inside_bl, td_p) == "reports/before.json"
        assert _format_baseline_path(Path("/private/tmp/other/before.json"), td_p) == "before.json"

        # Verify _restore_baseline catches (OSError, RuntimeError) and non-zero/timeout rc.
        def _fail_os(*_a: Any) -> int:
            raise OSError("disk full")

        def _fail_rt(*_a: Any) -> int:
            raise RuntimeError("mtime stuck")

        def _ok_write(*_a: Any) -> int:
            return 1

        def _rc_fail(*_a: Any) -> tuple[int, bool, str]:
            return 101, False, "compile err\n"

        def _rc_timeout(*_a: Any) -> tuple[int, bool, str]:
            return -1, True, ""

        def _rc_ok(*_a: Any) -> tuple[int, bool, str]:
            return 0, False, ""

        assert "disk full" in (_restore_baseline(leaf, b"", 0, [], td_p, {}, 1.0, writer=_fail_os, runner=_rc_ok) or "")
        assert "mtime stuck" in (_restore_baseline(leaf, b"", 0, [], td_p, {}, 1.0, writer=_fail_rt, runner=_rc_ok) or "")
        assert "rc=101" in (_restore_baseline(leaf, b"", 0, [], td_p, {}, 1.0, writer=_ok_write, runner=_rc_fail) or "")
        assert "timeout=True" in (_restore_baseline(leaf, b"", 0, [], td_p, {}, 1.0, writer=_ok_write, runner=_rc_timeout) or "")
        assert _restore_baseline(leaf, b"", 0, [], td_p, {}, 1.0, writer=_ok_write, runner=_rc_ok) is None

    print(f"alien_pit_rs --self-test: PASS ({len(ALL_FAMILIES)} families verified, {len(sites)} sample sites, isolation & fail-closed checks OK)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Fail-closed Rust leaf-crate PITest mutation harness (separate from alien-pit .aln CLI)."
    )
    parser.add_argument("--self-test", action="store_true", help="Run internal unit & isolation tests (no Cargo).")
    parser.add_argument("--target", help="Target .rs file path relative to --repo-root.")
    parser.add_argument("--package", help="Cargo package name (auto-detected if omitted).")
    parser.add_argument("--repo-root", default=".", help="Workspace root directory (default: cwd).")
    parser.add_argument("--target-dir", help="Optional CARGO_TARGET_DIR to reuse (never cleaned).")
    parser.add_argument("--kinds", default="all", help="fast|standard|strong|all or comma-separated families.")
    parser.add_argument("--lines", help="Optional line filter (e.g. 10,20-30).")
    parser.add_argument("--max", type=int, default=0, help="Cap number of mutants (0 = no cap).")
    parser.add_argument("--seed", type=int, default=0, help="Deterministic seed when --max < total.")
    parser.add_argument("--timeout", type=float, default=30.0, help="Per-mutant test timeout in seconds.")
    parser.add_argument("--build-timeout", type=float, default=120.0, help="Per-mutant build timeout in seconds.")
    parser.add_argument("--min-score", type=int, default=0, help="Minimum mutation score in basis points (0..=10000).")
    parser.add_argument("--max-survivors", type=int, help="Optional maximum surviving mutants.")
    parser.add_argument("--max-unviable-rate-bps", type=int, help="Optional max unviable rate in bps (0..=10000).")
    parser.add_argument("--baseline", help="Optional baseline Report v3 JSON path.")
    parser.add_argument("--max-drop-bps", type=int, default=0, help="Max allowed score_bps drop vs baseline.")
    parser.add_argument("--report-v3", help="Output path for Report v3 JSON.")
    parser.add_argument("--json-stdout", action="store_true", help="Emit Report v3 JSON to stdout.")
    parser.add_argument("--scan-only", action="store_true", help="Discover mutants without building/running Cargo.")
    parser.add_argument("--quiet", action="store_true", help="Suppress per-mutant progress lines.")
    args = parser.parse_args(argv)

    if args.self_test:
        return _run_self_test()

    if not args.target:
        print("error: --target is required (or pass --self-test)", file=sys.stderr)
        return 1
    if not (0 <= args.min_score <= 10_000):
        print("error: --min-score must be in 0..=10000", file=sys.stderr)
        return 1
    if args.max_unviable_rate_bps is not None and not (0 <= args.max_unviable_rate_bps <= 10_000):
        print("error: --max-unviable-rate-bps must be in 0..=10000", file=sys.stderr)
        return 1
    if args.max_drop_bps < 0 or args.max_drop_bps > 10_000 or args.timeout <= 0 or args.build_timeout <= 0:
        print("error: invalid timeout or --max-drop-bps", file=sys.stderr)
        return 1
    if args.max < 0 or (args.max_survivors is not None and args.max_survivors < 0):
        print("error: --max and --max-survivors must be >= 0", file=sys.stderr)
        return 1

    try:
        repo_root = Path(args.repo_root).resolve()
        target_abs, target_rel = _validate_target_path(repo_root, args.target)
        allowed_kinds = _parse_kinds(args.kinds)
        line_filter = _parse_lines(args.lines)
        baseline_data = _load_baseline(Path(args.baseline)) if args.baseline else None
    except (ValueError, OSError, json.JSONDecodeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    orig_bytes = target_abs.read_bytes()
    orig_sha = _sha256_bytes(orig_bytes)
    src = orig_bytes.decode("utf-8")
    all_sites = discover_mutants(src, allowed_kinds, line_filter=line_filter)
    selected = list(all_sites)
    if args.max and args.max < len(selected):
        rng = random.Random(args.seed)
        idxs = sorted(rng.sample(range(len(selected)), args.max))
        selected = [selected[i] for i in idxs]

    if args.scan_only:
        summary = {
            "tool": TOOL_VERSION,
            "target": target_rel.as_posix(),
            "total": len(selected),
            "by_kind": {k: sum(1 for m in selected if m.kind == k) for k in ALL_FAMILIES if any(m.kind == k for m in selected)},
        }
        print(json.dumps(summary, indent=2))
        return 0

    try:
        pkg = args.package or _detect_package_name(target_abs, repo_root)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    t0 = time.monotonic()
    env = os.environ.copy()
    if args.target_dir:
        env["CARGO_TARGET_DIR"] = str(Path(args.target_dir).resolve())

    stage_tmp = tempfile.TemporaryDirectory(prefix="alien_pit_rs_")
    stage_root = Path(stage_tmp.name)
    try:
        staged_target = _stage_workspace_clean(repo_root, target_rel, stage_root)

        last_mtime_ns = staged_target.stat().st_mtime_ns
        # Fail-closed baseline build + test gate (always advance mtime past prior cached artifact).
        build_cmd = ["cargo", "test", "--offline", "--locked", "-p", pkg, "--no-run", "--message-format=json-render-diagnostics"]
        if not args.quiet:
            print(f"alien_pit_rs: baseline check on {target_rel.as_posix()} (pkg={pkg}, {len(selected)}/{len(all_sites)} mutants, seed={args.seed})")
        b_rc, b_to, b_out = _run_cmd(build_cmd, stage_root, env, args.build_timeout)
        if b_to or b_rc != 0:
            print(f"error: baseline build failed (rc={b_rc}, timeout={b_to})", file=sys.stderr)
            print(b_out[-2000:], file=sys.stderr)
            return 1
        test_exes = _parse_test_executables(b_out)
        if not test_exes:
            print("error: baseline build produced zero test executables", file=sys.stderr)
            return 1
        for exe in test_exes:
            last_mtime_ns = max(last_mtime_ns, Path(exe).stat().st_mtime_ns)
            t_rc, t_to, t_out = _run_cmd([exe, "-q"], stage_root, env, args.timeout)
            if t_to or t_rc != 0:
                print(f"error: baseline test failed ({Path(exe).name}, rc={t_rc}, timeout={t_to})", file=sys.stderr)
                print(t_out[-2000:], file=sys.stderr)
                return 1
        if not args.quiet:
            print(f"alien_pit_rs: baseline GREEN ({len(test_exes)} test binary(ies))")

        outcomes: list[tuple[MutantSite, str, int]] = []
        build_quiet = ["cargo", "test", "--offline", "--locked", "-p", pkg, "--no-run", "--message-format=json"]
        mutated_any = False
        loop_completed = False
        restore_err: str | None = None
        try:
            for m in selected:
                mt0 = time.monotonic()
                mutated = src[: m.start] + m.repl + src[m.end :]
                last_mtime_ns = _write_and_freshen(staged_target, mutated.encode("utf-8"), last_mtime_ns)
                mutated_any = True
                mb_rc, mb_to, mb_out = _run_cmd(build_quiet, stage_root, env, args.build_timeout)
                if mb_to:
                    status = "timeout"
                elif mb_rc != 0:
                    status = "unviable"
                else:
                    if not _package_rebuilt(mb_out, pkg):
                        print(
                            f"error: stale Cargo artifact detected for mutant #{m.id} ({pkg} reported fresh=true); aborting fail-closed",
                            file=sys.stderr,
                        )
                        return 1
                    exes = _parse_test_executables(mb_out)
                    if not exes:
                        status = "unviable"
                    else:
                        status = "survived"
                        for exe in exes:
                            last_mtime_ns = max(last_mtime_ns, Path(exe).stat().st_mtime_ns)
                            trc, tto, _ = _run_cmd([exe, "-q"], stage_root, env, args.timeout)
                            if tto:
                                status = "timeout"
                                break
                            if trc != 0:
                                status = "killed"
                                break
                ms = int((time.monotonic() - mt0) * 1000)
                outcomes.append((m, status, ms))
                if not args.quiet:
                    print(f"  [{status.upper()}] #{m.id} ({m.kind}) {m.fn} L{m.line}: {m.orig} -> {m.repl} ({ms}ms)")
            loop_completed = True
        finally:
            if mutated_any:
                # Restore unmodified artifact in shared CARGO_TARGET_DIR before cleaning temp stage.
                restore_err = _restore_baseline(
                    staged_target,
                    orig_bytes,
                    last_mtime_ns,
                    build_quiet,
                    stage_root,
                    env,
                    args.build_timeout,
                )
                if restore_err is not None:
                    level = "error" if loop_completed else "warning"
                    print(f"{level}: {restore_err}", file=sys.stderr)
    finally:
        stage_tmp.cleanup()

    if restore_err is not None and loop_completed:
        return 1

    # Assert live repo file is byte-for-byte untouched.
    after_sha = _sha256_bytes(target_abs.read_bytes())
    if after_sha != orig_sha:
        print("FATAL: live target file hash changed during run!", file=sys.stderr)
        return 1

    elapsed_ms = int((time.monotonic() - t0) * 1000)
    baseline_result: dict[str, Any] | None = None
    baseline_passed = True
    if baseline_data is not None:
        killed = sum(1 for _, st, _ in outcomes if st == "killed")
        timeout = sum(1 for _, st, _ in outcomes if st == "timeout")
        survived = sum(1 for _, st, _ in outcomes if st == "survived")
        curr_score = _score_bps(killed, timeout, survived)
        prev_score = baseline_data["score_bps"]
        delta = curr_score - prev_score
        baseline_passed = delta >= -args.max_drop_bps
        baseline_result = {
            "path": _format_baseline_path(Path(args.baseline), repo_root),
            "prev_score_bps": prev_score,
            "delta_bps": delta,
            "prev_survived": baseline_data["survived"],
            "delta_survived": survived - baseline_data["survived"],
            "max_drop_bps": args.max_drop_bps,
            "passed": baseline_passed,
        }

    report = _build_report_v3(
        target_rel.as_posix(),
        selected,
        outcomes,
        args.min_score,
        elapsed_ms,
        baseline_result,
    )
    if args.report_v3:
        out_path = Path(args.report_v3)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    rc, reasons = _evaluate_gate(report, args.max_survivors, args.max_unviable_rate_bps, baseline_passed)
    peak_rss = _max_rss_bytes_children()
    if args.json_stdout:
        print(json.dumps(report, indent=2))
    elif not args.quiet:
        print(
            f"alien_pit_rs summary: total={report['total']} killed={report['killed']} "
            f"timeout={report['timeout']} survived={report['survived']} unviable={report['unviable']} "
            f"score_bps={report['score_bps']} ({report['mutation_score_pct']:.2f}%) "
            f"elapsed_ms={elapsed_ms} peak_rss_bytes={peak_rss} gate={'PASS' if rc == 0 else 'FAIL'}"
        )
        for reason in reasons:
            print(f"  gate_fail: {reason}")
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
