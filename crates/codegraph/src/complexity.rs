//! Per-function complexity metrics (#263): cyclomatic, cognitive,
//! max_loop_depth, and LOC.
//!
//! Pure-Rust, zero-`unsafe`, WASM-safe, deterministic scanners:
//! - C-style brace/token scanner shared across `rust`, `c`/`cpp`, `jvm`, `go`,
//!   and `php`, with inline comment/string/raw-string/text-block skipping so
//!   commented-out or string-literal control flow never inflates counts.
//! - Indentation-aware scanner for `py` (skipping `#` comments and single/double
//!   /triple-quoted strings).
//! - Slice-based dispatcher for optional `scip` Phase-2 source side-pass.

/// Per-function code complexity metrics extracted at ingest (#263).
/// All fields are zero for non-function nodes (`file`, `module`, `type`, `trait`)
/// and for body-less declarations (e.g., interface/trait prototypes, SCIP without source).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FnComplexity {
    /// McCabe cyclomatic complexity (1 + decision points; 0 if no body).
    pub cyclomatic: u16,
    /// Nesting-weighted cognitive complexity.
    pub cognitive: u16,
    /// Maximum nested loop depth (`for`, `while`, `loop`, `do`, `foreach`).
    pub max_loop_depth: u8,
    /// Function body line span (1-based `end_line - start_line + 1`, or 0 if no body).
    pub loc: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LangFlavor {
    /// Source already sanitized by `sanitize_rust_source` (comments/strings stripped).
    Rust,
    /// Source already sanitized by `strip_line_comments_and_strings`.
    CCpp,
    /// Raw Java / Kotlin source (needs inline comment/string/text-block skipping).
    Jvm { is_kotlin: bool },
    /// Raw Go source (needs inline `//`, `/* */`, `"..."`, `` `...` `` skipping).
    Go,
    /// Source already sanitized by `strip_php_line`.
    Php,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtrlKind {
    Loop,
    DoLoop,
    Branch,
    Else,
    Switch,
    Match,
    When,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogicOp {
    And,
    Or,
}

/// Stateful per-function tracker for brace-delimited languages.
#[derive(Clone, Debug)]
pub(crate) struct CStyleFnTracker {
    pub(crate) start_line: u32,
    pub(crate) end_line: u32,
    cyclomatic: u16,
    cognitive: u16,
    max_loop_depth: u8,
    loop_depth: u8,
    nesting: u16,
    ctrl_inline: [(i32, CtrlKind); 8],
    ctrl_inline_len: u8,
    ctrl_overflow: Vec<(i32, CtrlKind)>,
    pending_ctrl: Option<CtrlKind>,
    else_pending: bool,
    expect_do_while: bool,
    last_logic_op: Option<LogicOp>,
    prev_was_value: bool,
    paren_depth: i32,
    /// Tracks brace depth while scanning inside this function's lines.
    brace_depth: i64,
    // Comment/string state for unstripped frontends (Jvm, Go).
    in_block_comment: bool,
    in_triple_quote: bool,
    in_backtick: bool,
    /// Inside a `match` arm pattern before `=>` (tracks whether the arm is a lone `_`).
    arm_only_wildcard: bool,
    arm_has_tokens: bool,
}

impl CStyleFnTracker {
    pub(crate) fn new(start_line: u32, initial_brace_depth: i64) -> Self {
        Self {
            start_line,
            end_line: start_line,
            cyclomatic: 1,
            cognitive: 0,
            max_loop_depth: 0,
            loop_depth: 0,
            nesting: 0,
            ctrl_inline: [(0, CtrlKind::Branch); 8],
            ctrl_inline_len: 0,
            ctrl_overflow: Vec::new(),
            pending_ctrl: None,
            else_pending: false,
            expect_do_while: false,
            last_logic_op: None,
            prev_was_value: false,
            paren_depth: 0,
            brace_depth: initial_brace_depth,
            in_block_comment: false,
            in_triple_quote: false,
            in_backtick: false,
            arm_only_wildcard: false,
            arm_has_tokens: false,
        }
    }

    #[inline]
    fn push_ctrl(&mut self, depth: i32, kind: CtrlKind) {
        if (self.ctrl_inline_len as usize) < self.ctrl_inline.len() {
            self.ctrl_inline[self.ctrl_inline_len as usize] = (depth, kind);
            self.ctrl_inline_len += 1;
        } else {
            self.ctrl_overflow.push((depth, kind));
        }
    }

    #[inline]
    fn last_ctrl(&self) -> Option<(i32, CtrlKind)> {
        if let Some(&last) = self.ctrl_overflow.last() {
            Some(last)
        } else if self.ctrl_inline_len > 0 {
            Some(self.ctrl_inline[self.ctrl_inline_len as usize - 1])
        } else {
            None
        }
    }

    #[inline]
    fn pop_ctrl(&mut self) {
        if !self.ctrl_overflow.is_empty() {
            self.ctrl_overflow.pop();
        } else if self.ctrl_inline_len > 0 {
            self.ctrl_inline_len -= 1;
        }
    }

    pub(crate) fn finish(self) -> FnComplexity {
        let loc = self.end_line.saturating_sub(self.start_line) + 1;
        FnComplexity {
            cyclomatic: self.cyclomatic,
            cognitive: self.cognitive,
            max_loop_depth: self.max_loop_depth,
            loc,
        }
    }

    fn flush_pending_else(&mut self) {
        if self.else_pending {
            self.else_pending = false;
            self.cognitive = self.cognitive.saturating_add(1);
            self.pending_ctrl = Some(CtrlKind::Else);
        }
    }

    fn open_brace(&mut self) {
        self.flush_pending_else();
        if let Some(kind) = self.pending_ctrl.take() {
            let depth_before = self.brace_depth as i32;
            self.push_ctrl(depth_before, kind);
            match kind {
                CtrlKind::Loop | CtrlKind::DoLoop => {
                    self.loop_depth = self.loop_depth.saturating_add(1);
                    self.max_loop_depth = self.max_loop_depth.max(self.loop_depth);
                    self.nesting = self.nesting.saturating_add(1);
                }
                CtrlKind::Branch
                | CtrlKind::Else
                | CtrlKind::Switch
                | CtrlKind::Match
                | CtrlKind::When => {
                    self.nesting = self.nesting.saturating_add(1);
                }
            }
        }
        self.brace_depth += 1;
        self.last_logic_op = None;
        self.prev_was_value = false;
        self.arm_only_wildcard = false;
        self.arm_has_tokens = false;
    }

    fn close_brace(&mut self) {
        self.brace_depth -= 1;
        self.expect_do_while = false;
        let cur = self.brace_depth as i32;
        while let Some((open_d, kind)) = self.last_ctrl() {
            if cur <= open_d {
                self.pop_ctrl();
                match kind {
                    CtrlKind::Loop => {
                        self.loop_depth = self.loop_depth.saturating_sub(1);
                        self.nesting = self.nesting.saturating_sub(1);
                    }
                    CtrlKind::DoLoop => {
                        self.loop_depth = self.loop_depth.saturating_sub(1);
                        self.nesting = self.nesting.saturating_sub(1);
                        self.expect_do_while = true;
                    }
                    CtrlKind::Branch
                    | CtrlKind::Else
                    | CtrlKind::Switch
                    | CtrlKind::Match
                    | CtrlKind::When => {
                        self.nesting = self.nesting.saturating_sub(1);
                    }
                }
            } else {
                break;
            }
        }
        self.last_logic_op = None;
        self.prev_was_value = true;
        self.arm_only_wildcard = false;
        self.arm_has_tokens = false;
    }

    fn top_ctrl_at_current_depth(&self) -> Option<CtrlKind> {
        self.last_ctrl()
            .filter(|&(d, _)| i64::from(d) + 1 == self.brace_depth)
            .map(|(_, k)| k)
    }

    fn record_logic(&mut self, op: LogicOp) {
        self.cyclomatic = self.cyclomatic.saturating_add(1);
        if self.last_logic_op != Some(op) {
            self.cognitive = self.cognitive.saturating_add(1);
            self.last_logic_op = Some(op);
        }
        self.prev_was_value = false;
    }

    #[inline]
    fn handle_word(&mut self, word: &str, flavor: LangFlavor) {
        if word != "if" && self.else_pending {
            self.flush_pending_else();
        }
        if word != "while" {
            self.expect_do_while = false;
        }
        let wb = word.as_bytes();
        if !(2..=8).contains(&wb.len()) {
            self.prev_was_value = true;
            return;
        }

        let is_loop_kw = match word {
            "for" | "while" => true,
            "loop" => flavor == LangFlavor::Rust,
            "do" => matches!(
                flavor,
                LangFlavor::CCpp | LangFlavor::Jvm { .. } | LangFlavor::Php
            ),
            "foreach" => flavor == LangFlavor::Php,
            _ => false,
        };

        if is_loop_kw {
            if word == "while" && self.expect_do_while {
                self.expect_do_while = false;
                self.last_logic_op = None;
                self.prev_was_value = false;
                return;
            }
            self.cyclomatic = self.cyclomatic.saturating_add(1);
            self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
            // Record at least depth + 1 even if the loop body is braceless (single-statement C/Java).
            self.max_loop_depth = self.max_loop_depth.max(self.loop_depth.saturating_add(1));
            self.pending_ctrl = Some(if word == "do" {
                CtrlKind::DoLoop
            } else {
                CtrlKind::Loop
            });
            self.last_logic_op = None;
            self.prev_was_value = false;
            return;
        }

        match word {
            "if" => {
                self.cyclomatic = self.cyclomatic.saturating_add(1);
                if self.else_pending {
                    self.else_pending = false;
                    self.cognitive = self.cognitive.saturating_add(1);
                } else {
                    self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                }
                self.pending_ctrl = Some(CtrlKind::Branch);
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "else" => {
                self.else_pending = true;
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "catch" => {
                if flavor != LangFlavor::Rust && flavor != LangFlavor::Go {
                    self.cyclomatic = self.cyclomatic.saturating_add(1);
                    self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                    self.pending_ctrl = Some(CtrlKind::Branch);
                }
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "switch" => {
                if flavor != LangFlavor::Rust {
                    self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                    self.pending_ctrl = Some(CtrlKind::Switch);
                }
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "select" if flavor == LangFlavor::Go => {
                self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                self.pending_ctrl = Some(CtrlKind::Switch);
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "match" if matches!(flavor, LangFlavor::Rust | LangFlavor::Php) => {
                self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                self.pending_ctrl = Some(CtrlKind::Match);
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "when" if matches!(flavor, LangFlavor::Jvm { is_kotlin: true }) => {
                self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                self.pending_ctrl = Some(CtrlKind::When);
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "case" => {
                if flavor != LangFlavor::Rust {
                    self.cyclomatic = self.cyclomatic.saturating_add(1);
                }
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            "return" | "break" | "continue" | "throw" | "yield" | "let" | "var" | "val"
            | "const" | "mut" | "fn" | "func" | "function" => {
                self.last_logic_op = None;
                self.prev_was_value = false;
            }
            _ => {
                self.prev_was_value = true;
            }
        }
    }

    /// Scan one line of source inside this function body.
    /// Set `pre_stripped = true` if comments and string literals have already been
    /// stripped by the caller (e.g. `ingest_rust`, `ingest_c_cpp`, `ingest_php`).
    #[inline]
    pub(crate) fn scan_line(
        &mut self,
        line: &str,
        line_no: u32,
        flavor: LangFlavor,
        pre_stripped: bool,
    ) {
        if pre_stripped {
            self.scan_line_impl::<true>(line, line_no, flavor);
        } else {
            self.scan_line_impl::<false>(line, line_no, flavor);
        }
    }

    fn scan_line_impl<const PRE_STRIPPED: bool>(
        &mut self,
        line: &str,
        line_no: u32,
        flavor: LangFlavor,
    ) {
        self.end_line = self.end_line.max(line_no);
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;

        while i < len {
            if !PRE_STRIPPED {
                if self.in_block_comment {
                    if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        self.in_block_comment = false;
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if self.in_triple_quote {
                    if i + 2 < len && &bytes[i..i + 3] == b"\"\"\"" {
                        self.in_triple_quote = false;
                        i += 3;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if self.in_backtick {
                    if bytes[i] == b'`' {
                        self.in_backtick = false;
                    }
                    i += 1;
                    continue;
                }
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                    break;
                }
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    self.in_block_comment = true;
                    i += 2;
                    continue;
                }
                if matches!(flavor, LangFlavor::Jvm { .. })
                    && i + 2 < len
                    && &bytes[i..i + 3] == b"\"\"\""
                {
                    self.in_triple_quote = true;
                    i += 3;
                    continue;
                }
                if flavor == LangFlavor::Go && bytes[i] == b'`' {
                    self.in_backtick = true;
                    i += 1;
                    continue;
                }
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    let q = bytes[i];
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else if bytes[i] == q {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    self.prev_was_value = true;
                    continue;
                }
            }

            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }

            // Identifier / keyword
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &line[start..i];
                let is_wildcard = word == "_"
                    || (word == "else"
                        && matches!(flavor, LangFlavor::Jvm { is_kotlin: true })
                        && bytes[i..]
                            .iter()
                            .copied()
                            .filter(|b| !b.is_ascii_whitespace())
                            .take(2)
                            .eq(*b"->"))
                    || (word == "default"
                        && flavor == LangFlavor::Php
                        && bytes[i..]
                            .iter()
                            .copied()
                            .filter(|b| !b.is_ascii_whitespace())
                            .take(2)
                            .eq(*b"=>"));
                self.arm_only_wildcard =
                    is_wildcard && (!self.arm_has_tokens || word == "else" || word == "default");
                self.arm_has_tokens = true;

                // Rust raw identifiers (`r#match`, `r#for`, `r#if`) are never keywords.
                let is_rust_raw_ident =
                    flavor == LangFlavor::Rust && start >= 2 && &bytes[start - 2..start] == b"r#";
                // Rust HRTB `for<'a>` is a lifetime binder, not a loop.
                let is_rust_hrtb = flavor == LangFlavor::Rust
                    && word == "for"
                    && bytes[i..]
                        .iter()
                        .find(|&&c| !c.is_ascii_whitespace())
                        .is_some_and(|&c| c == b'<');

                if is_rust_raw_ident || is_rust_hrtb || self.arm_only_wildcard {
                    self.prev_was_value = true;
                } else {
                    self.handle_word(word, flavor);
                }
                continue;
            }

            // Numeric literal
            if b.is_ascii_digit() {
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                self.arm_has_tokens = true;
                self.arm_only_wildcard = false;
                self.prev_was_value = true;
                continue;
            }

            // Two-char operators
            if i + 1 < len {
                let b2 = bytes[i + 1];
                if b == b'&' && b2 == b'&' {
                    self.record_logic(LogicOp::And);
                    self.arm_has_tokens = true;
                    self.arm_only_wildcard = false;
                    i += 2;
                    continue;
                }
                if b == b'|' && b2 == b'|' {
                    let is_logical = flavor != LangFlavor::Rust || self.prev_was_value;
                    if is_logical {
                        self.record_logic(LogicOp::Or);
                    } else {
                        self.prev_was_value = false;
                    }
                    self.arm_has_tokens = true;
                    self.arm_only_wildcard = false;
                    i += 2;
                    continue;
                }
                if b == b'=' && b2 == b'>' {
                    if self.top_ctrl_at_current_depth() == Some(CtrlKind::Match)
                        && !self.arm_only_wildcard
                    {
                        self.cyclomatic = self.cyclomatic.saturating_add(1);
                    }
                    self.pending_ctrl = None;
                    self.else_pending = false;
                    self.last_logic_op = None;
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = false;
                    i += 2;
                    continue;
                }
                if b == b'-' && b2 == b'>' {
                    if self.top_ctrl_at_current_depth() == Some(CtrlKind::When)
                        && !self.arm_only_wildcard
                    {
                        self.cyclomatic = self.cyclomatic.saturating_add(1);
                    }
                    self.pending_ctrl = None;
                    self.else_pending = false;
                    self.last_logic_op = None;
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = false;
                    i += 2;
                    continue;
                }
            }

            // Single-char structural punctuation
            match b {
                b'{' => {
                    self.open_brace();
                }
                b'}' => {
                    self.close_brace();
                }
                b';' => {
                    if self.paren_depth == 0 && flavor != LangFlavor::Go {
                        self.pending_ctrl = None;
                        self.else_pending = false;
                        self.expect_do_while = false;
                    }
                    self.last_logic_op = None;
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = false;
                }
                b',' => {
                    if self.paren_depth == 0 {
                        self.pending_ctrl = None;
                        self.else_pending = false;
                    }
                    self.last_logic_op = None;
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = false;
                }
                b')' => {
                    self.paren_depth = (self.paren_depth - 1).max(0);
                    self.prev_was_value = true;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = true;
                }
                b']' => {
                    self.prev_was_value = true;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = true;
                }
                b'(' => {
                    self.paren_depth += 1;
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = true;
                }
                b'[' => {
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = true;
                }
                b'?' if matches!(
                    flavor,
                    LangFlavor::CCpp | LangFlavor::Jvm { .. } | LangFlavor::Php
                ) =>
                {
                    let next = bytes.get(i + 1).copied().unwrap_or(b' ');
                    let next2 = bytes.get(i + 2).copied().unwrap_or(b' ');
                    let prev = if i > 0 { bytes[i - 1] } else { b' ' };
                    let is_php_nullsafe =
                        flavor == LangFlavor::Php && next == b'-' && next2 == b'>';
                    let is_nullable_or_nullsafe = next == b'.'
                        || next == b':'
                        || next == b'?'
                        || prev == b'?'
                        || next == b'>'
                        || next == b'='
                        || next == b')'
                        || next == b','
                        || prev == b'<'
                        || is_php_nullsafe;
                    let is_kotlin_nullable = matches!(flavor, LangFlavor::Jvm { is_kotlin: true })
                        && self.prev_was_value
                        && (next.is_ascii_whitespace() || next == b')' || next == b',');
                    // In Java/C++/PHP, `cond ? a : b` has `?` after an expression (`prev_was_value`).
                    if !is_nullable_or_nullsafe && !is_kotlin_nullable && self.prev_was_value {
                        self.cyclomatic = self.cyclomatic.saturating_add(1);
                        self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                    }
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = true;
                }
                _ => {
                    self.prev_was_value = false;
                    self.arm_only_wildcard = false;
                    self.arm_has_tokens = true;
                }
            }
            i += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Python indentation-based complexity tracker
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PyCtrlKind {
    Loop,
    Branch,
    Match,
}

#[derive(Clone, Debug)]
pub(crate) struct PyFnTracker {
    pub(crate) start_line: u32,
    pub(crate) end_line: u32,
    cyclomatic: u16,
    cognitive: u16,
    max_loop_depth: u8,
    loop_depth: u8,
    nesting: u16,
    ctrl_stack: Vec<(usize, PyCtrlKind)>,
}

impl PyFnTracker {
    pub(crate) fn new(start_line: u32) -> Self {
        Self {
            start_line,
            end_line: start_line,
            cyclomatic: 1,
            cognitive: 0,
            max_loop_depth: 0,
            loop_depth: 0,
            nesting: 0,
            ctrl_stack: Vec::with_capacity(8),
        }
    }

    pub(crate) fn finish(self) -> FnComplexity {
        let loc = self.end_line.saturating_sub(self.start_line) + 1;
        FnComplexity {
            cyclomatic: self.cyclomatic,
            cognitive: self.cognitive,
            max_loop_depth: self.max_loop_depth,
            loc,
        }
    }

    fn pop_to_indent(&mut self, indent: usize) {
        while let Some(&(ctrl_indent, kind)) = self.ctrl_stack.last() {
            if indent <= ctrl_indent {
                self.ctrl_stack.pop();
                if kind == PyCtrlKind::Loop {
                    self.loop_depth = self.loop_depth.saturating_sub(1);
                }
                self.nesting = self.nesting.saturating_sub(1);
            } else {
                break;
            }
        }
    }

    /// Scan one comment-stripped Python code line inside this function body.
    pub(crate) fn scan_line(&mut self, trimmed: &str, indent: usize, line_no: u32) {
        self.end_line = self.end_line.max(line_no);
        self.pop_to_indent(indent);

        let tokens = py_code_words(trimmed);
        if tokens.is_empty() {
            return;
        }
        let first = tokens[0];
        let mut skip_first = true;

        match first {
            "for" | "while" => {
                self.cyclomatic = self.cyclomatic.saturating_add(1);
                self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                self.loop_depth = self.loop_depth.saturating_add(1);
                self.max_loop_depth = self.max_loop_depth.max(self.loop_depth);
                self.nesting = self.nesting.saturating_add(1);
                self.ctrl_stack.push((indent, PyCtrlKind::Loop));
            }
            "async" if tokens.get(1).copied() == Some("for") => {
                self.cyclomatic = self.cyclomatic.saturating_add(1);
                self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                self.loop_depth = self.loop_depth.saturating_add(1);
                self.max_loop_depth = self.max_loop_depth.max(self.loop_depth);
                self.nesting = self.nesting.saturating_add(1);
                self.ctrl_stack.push((indent, PyCtrlKind::Loop));
            }
            "if" | "except" => {
                self.cyclomatic = self.cyclomatic.saturating_add(1);
                self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                self.nesting = self.nesting.saturating_add(1);
                self.ctrl_stack.push((indent, PyCtrlKind::Branch));
            }
            "elif" => {
                self.cyclomatic = self.cyclomatic.saturating_add(1);
                self.cognitive = self.cognitive.saturating_add(1);
                self.nesting = self.nesting.saturating_add(1);
                self.ctrl_stack.push((indent, PyCtrlKind::Branch));
            }
            "else" if trimmed.starts_with("else:") || trimmed.starts_with("else ") => {
                self.cognitive = self.cognitive.saturating_add(1);
                self.nesting = self.nesting.saturating_add(1);
                self.ctrl_stack.push((indent, PyCtrlKind::Branch));
            }
            "match" => {
                self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                self.nesting = self.nesting.saturating_add(1);
                self.ctrl_stack.push((indent, PyCtrlKind::Match));
            }
            "case"
                if self
                    .ctrl_stack
                    .last()
                    .is_some_and(|&(_, k)| k == PyCtrlKind::Match) =>
            {
                if tokens.get(1).copied() != Some("_") {
                    self.cyclomatic = self.cyclomatic.saturating_add(1);
                }
            }
            _ => {
                skip_first = false;
            }
        }

        let mut last_logic: Option<LogicOp> = None;
        for &w in tokens.iter().skip(usize::from(skip_first)) {
            match w {
                "if" => {
                    // Inline ternary `x if cond else y` or comprehension `... for x in y if cond`
                    self.cyclomatic = self.cyclomatic.saturating_add(1);
                    self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                }
                "for" => {
                    // Generator/list comprehension loop `[x for x in items]`
                    self.cyclomatic = self.cyclomatic.saturating_add(1);
                    self.cognitive = self.cognitive.saturating_add(1 + self.nesting);
                    self.max_loop_depth =
                        self.max_loop_depth.max(self.loop_depth.saturating_add(1));
                }
                "and" => {
                    self.cyclomatic = self.cyclomatic.saturating_add(1);
                    if last_logic != Some(LogicOp::And) {
                        self.cognitive = self.cognitive.saturating_add(1);
                        last_logic = Some(LogicOp::And);
                    }
                }
                "or" => {
                    self.cyclomatic = self.cyclomatic.saturating_add(1);
                    if last_logic != Some(LogicOp::Or) {
                        self.cognitive = self.cognitive.saturating_add(1);
                        last_logic = Some(LogicOp::Or);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Extract identifier/keyword words from a Python line while skipping string literals (`'...'`, `"..."`).
fn py_code_words(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'#' {
            break;
        }
        if b == b'\'' || b == b'"' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == q {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(&line[start..i]);
            continue;
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// SCIP Phase-2 optional source side-pass
// ---------------------------------------------------------------------------

/// Compute [`FnComplexity`] for a 0-based line span `(start_line_0, end_line_0)`
/// when the source file is available alongside a `.scip` index.
pub(crate) fn complexity_for_source_span(
    rel_path: &str,
    source: &str,
    start_line_0: u32,
    end_line_0: Option<u32>,
) -> FnComplexity {
    let ext = rel_path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let lines: Vec<&str> = source.lines().collect();
    let start_idx = start_line_0 as usize;
    if start_idx >= lines.len() {
        return FnComplexity::default();
    }
    let start_1 = start_line_0.saturating_add(1);

    if ext == "py" {
        let decl_indent: usize = lines[start_idx]
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .map(|b| if b == b'\t' { 4usize } else { 1usize })
            .sum();
        let mut tracker = PyFnTracker::new(start_1);
        let max_idx = end_line_0
            .map(|e| (e as usize).min(lines.len().saturating_sub(1)))
            .unwrap_or_else(|| lines.len().saturating_sub(1));
        for (idx, &raw) in lines
            .iter()
            .enumerate()
            .take(max_idx + 1)
            .skip(start_idx + 1)
        {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent: usize = raw
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .map(|b| if b == b'\t' { 4 } else { 1 })
                .sum();
            if indent <= decl_indent {
                break;
            }
            tracker.scan_line(trimmed, indent, (idx + 1) as u32);
        }
        return tracker.finish();
    }

    let flavor = match ext.as_str() {
        "rs" => LangFlavor::Rust,
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => LangFlavor::CCpp,
        "kt" => LangFlavor::Jvm { is_kotlin: true },
        "java" => LangFlavor::Jvm { is_kotlin: false },
        "go" => LangFlavor::Go,
        "php" => LangFlavor::Php,
        "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => {
            LangFlavor::Jvm { is_kotlin: false }
        }
        _ => return FnComplexity::default(),
    };

    let mut tracker = CStyleFnTracker::new(start_1, 0);
    let max_idx = end_line_0
        .map(|e| (e as usize).min(lines.len().saturating_sub(1)))
        .unwrap_or_else(|| lines.len().saturating_sub(1));
    let mut saw_open = false;
    for (idx, &raw) in lines.iter().enumerate().take(max_idx + 1).skip(start_idx) {
        let line_no = (idx + 1) as u32;
        tracker.scan_line(raw, line_no, flavor, false);
        if tracker.brace_depth > 0 {
            saw_open = true;
        }
        if saw_open && tracker.brace_depth <= 0 {
            break;
        }
        if end_line_0.is_none() && !saw_open && raw.trim_end().ends_with(';') {
            return FnComplexity::default();
        }
    }
    if !saw_open {
        return FnComplexity::default();
    }
    tracker.finish()
}

#[cfg(test)]
mod tests {
    use crate::{CodeGraph, FnComplexity, NodeKind};

    fn fn_comp(g: &CodeGraph, name: &str) -> FnComplexity {
        let id = (0..g.node_count() as u32)
            .find(|&i| g.kind_of(i) == NodeKind::Function && g.name_of(i) == name)
            .unwrap_or_else(|| panic!("function {name} not found"));
        g.complexity_of(id)
    }

    fn assert_non_fns_zero(g: &CodeGraph) {
        for id in 0..g.node_count() as u32 {
            if g.kind_of(id) != NodeKind::Function {
                assert_eq!(
                    g.complexity_of(id),
                    FnComplexity::default(),
                    "non-function node {} ({:?}) must have zero complexity",
                    g.name_of(id),
                    g.kind_of(id)
                );
            }
        }
    }

    #[cfg(feature = "ts-ast")]
    #[test]
    fn ts_ast_complexity_loops_switch_boolean_ternary_and_literals() {
        let src = r#"
export class Service {
    // Simple method with misleading strings and comments.
    clean(x: number): string {
        // if (a && b) { for (let i = 0; i < 10; i++) {} }
        /* while (true) { switch (x) { case 1: break; } } */
        const s = "if (a || b) { for (const k of arr) {} }";
        const t = `while (1) { x ? 1 : 2 }`;
        return s + t;
    }

    nestedHot(matrix: number[][], flag: boolean): number {
        let total = 0;
        for (let i = 0; i < matrix.length; i++) {
            for (const val of matrix[i]) {
                if (val > 0 && flag || val === -1) {
                    total += val > 10 ? 2 : 1;
                } else if (val < -5) {
                    total -= 1;
                } else {
                    total += 0;
                }
            }
        }
        return total;
    }
}

export const switchAndCatch = (code: number, a: boolean, b: boolean, c: boolean): number => {
    try {
        switch (code) {
            case 1:
                return (a && b && c) ? 1 : 0;
            case 2:
                return 2;
            default:
                return 0;
        }
    } catch (e) {
        return -1;
    }
};
"#;
        let g = crate::ingest_ts::ingest_ts_files(&[("svc.ts".into(), src.into())]);
        assert_non_fns_zero(&g);

        let clean = fn_comp(&g, "clean");
        assert_eq!(clean.cyclomatic, 1, "clean cyclomatic: {clean:?}");
        assert_eq!(clean.cognitive, 0, "clean cognitive: {clean:?}");
        assert_eq!(clean.max_loop_depth, 0, "clean loop depth: {clean:?}");
        assert_eq!(clean.loc, 7);

        let hot = fn_comp(&g, "nestedHot");
        // 1 + 2*for + if + && + || + ternary + else-if = 8
        assert_eq!(hot.cyclomatic, 8, "hot cyclomatic: {hot:?}");
        assert_eq!(hot.max_loop_depth, 2, "hot loop depth: {hot:?}");
        assert!(hot.cognitive >= 12, "hot cognitive: {hot:?}");
        assert_eq!(hot.loc, 15);

        let sw = fn_comp(&g, "switchAndCatch");
        // 1 + 2*case + && + && + ternary + catch = 7
        assert_eq!(sw.cyclomatic, 7, "switch cyclomatic: {sw:?}");
        assert_eq!(sw.max_loop_depth, 0);
        assert!(sw.cognitive >= 4);
    }

    #[test]
    fn rust_complexity_nested_match_closures_hrtb_and_raw_strings() {
        let src = r##"
pub trait Proto {
    fn proto_method(&self);
}

pub fn clean_with_closures<'a, F>(items: &[i32], f: F) -> i32
where
    for<'b> F: Fn(&'b i32) -> i32,
{
    // for x in 0..10 { if true && false {} }
    /* /* while true { loop {} } */ */
    let _raw = r#"for x in y { if a && b || c { match z { 1 => 2, _ => 3 } } }"#;
    let _ch = '?';
    let r#match = items.first().copied().unwrap_or_else(|| 0);
    f(&r#match)
}

pub fn hot_matrix(n: usize, flag: bool) -> usize {
    let mut acc = 0;
    for i in 0..n {
        let mut j = 0;
        while j < n {
            loop {
                if (i > 0 && flag) || j == 2 {
                    acc += 1;
                    break;
                } else {
                    break;
                }
            }
            j += 1;
        }
    }
    match acc {
        0 => 0,
        1..=5 if flag => 1,
        _ => 2,
    }
}

pub fn one_liner(x: bool) -> i32 { if x { 1 } else { 2 } }
"##;
        let g = crate::ingest_rust_files(&[("lib.rs".into(), src.into())]);
        assert_non_fns_zero(&g);

        assert_eq!(fn_comp(&g, "proto_method"), FnComplexity::default());

        let clean = fn_comp(&g, "clean_with_closures");
        assert_eq!(
            clean.cyclomatic, 1,
            "closures/hrtb/r#match/raw strings must not inflate cyclomatic: {clean:?}"
        );
        assert_eq!(clean.cognitive, 0, "clean cognitive: {clean:?}");
        assert_eq!(clean.max_loop_depth, 0, "hrtb must not count as loop");

        let hot = fn_comp(&g, "hot_matrix");
        // 1 + for + while + loop + if + && + || + 2 non-_ match arms + match guard `if` = 10
        assert_eq!(hot.cyclomatic, 10, "hot_matrix cyclomatic: {hot:?}");
        assert_eq!(hot.max_loop_depth, 3, "for+while+loop = depth 3");
        assert!(hot.cognitive >= 16);
        assert_eq!(hot.loc, 22);

        let one = fn_comp(&g, "one_liner");
        assert_eq!(one.cyclomatic, 2);
        assert_eq!(one.loc, 1);
    }

    #[test]
    fn c_cpp_complexity_do_while_switch_ternary_allman_and_strings() {
        let src = r#"
void clean_cpp() {
    // for (int i = 0; i < 10; ++i) { if (a && b) {} }
    /* while (1) { switch (x) { case 1: break; } } */
    const char* s = "for (;;) if (a || b) { x ? 1 : 2; }";
}

int process_grid(int n, int mode)
{
    int sum = 0;
    for (int i = 0; i < n; ++i) {
        int j = 0;
        do {
            try {
                sum += (j > 0 && mode == 1) ? 2 : 1;
            } catch (...) {
                sum = -1;
            }
            j++;
        } while (j < n);
    }
    switch (mode) {
        case 0: return sum;
        case 1: return sum * 2;
        default: return 0;
    }
}
"#;
        let g = crate::ingest_c_cpp::ingest_c_cpp_files(&[("core.cpp".into(), src.into())]);
        assert_non_fns_zero(&g);

        let clean = fn_comp(&g, "clean_cpp");
        assert_eq!(clean.cyclomatic, 1);
        assert_eq!(clean.max_loop_depth, 0);

        let grid = fn_comp(&g, "process_grid");
        // 1 + for + do(not double counted with while!) + try/catch + && + ternary + 2 cases = 8
        assert_eq!(grid.cyclomatic, 8, "process_grid: {grid:?}");
        assert_eq!(grid.max_loop_depth, 2, "for + do..while = depth 2");
        assert_eq!(grid.loc, 20);
    }

    #[test]
    fn jvm_java_and_kotlin_complexity_with_comments_strings_and_when() {
        let java_src = r#"
public class Worker {
    public String clean() {
        String block = """
            for (int i = 0; i < 5; i++) {
                if (a && b) {}
            }
        """;
        // while (true) {}
        return block + "if (x || y) {}";
    }

    public int runBatch(int n, int k) {
        int acc = 0;
        for (int i = 0; i < n; i++) {
            while (k > 0 && acc < 100) {
                acc += (i == k) ? 1 : 2;
                k--;
            }
        }
        switch (acc) {
            case 1: return 1;
            case 2: return 2;
            default: return acc;
        }
    }
}
"#;
        let kt_src = r#"
class KotlinSvc {
    fun handle(x: String?, n: Int): Int {
        val label = "for (i in 0..n) { if (a && b) {} }"
        var sum = 0
        for (i in 0..n) {
            for (j in 0..n) {
                sum += when (i) {
                    0 -> 1
                    1 -> 2
                    else -> 3
                }
            }
        }
        return (x?.length ?: 0) + sum
    }
}
"#;
        let g = crate::ingest_jvm::ingest_jvm_files(&[
            ("Worker.java".into(), java_src.into()),
            ("KotlinSvc.kt".into(), kt_src.into()),
        ]);
        assert_non_fns_zero(&g);

        let clean = fn_comp(&g, "clean");
        assert_eq!(
            clean.cyclomatic, 1,
            "java text block must not count: {clean:?}"
        );
        assert_eq!(clean.max_loop_depth, 0);

        let batch = fn_comp(&g, "runBatch");
        // 1 + for + while + && + ternary + 2 cases = 7
        assert_eq!(batch.cyclomatic, 7, "java runBatch: {batch:?}");
        assert_eq!(batch.max_loop_depth, 2);

        let kt = fn_comp(&g, "handle");
        // 1 + for + for + 2 non-else `when` arrows = 5 (`String?`, `x?.`, `?:` must NOT count)
        assert_eq!(kt.cyclomatic, 5, "kotlin handle: {kt:?}");
        assert_eq!(kt.max_loop_depth, 2);
    }

    #[test]
    fn python_complexity_indentation_match_and_docstrings() {
        let src = r#"
def clean_py(x):
    """
    for i in range(10):
        if i and x or True:
            pass
    """
    # while True: if a: pass
    s = "for j in range(5): if y: pass"
    return s


def complex_py(items, flag):
    total = 0
    for row in items:
        i = 0
        while i < len(row):
            if row[i] > 0 and flag or row[i] == -1:
                total += 1
            elif row[i] < 0:
                total -= 1
            else:
                total += 0
            i += 1
    match total:
        case 0:
            return 0
        case 1:
            return 1
        case _:
            return total if total > 0 else -total
"#;
        let g = crate::ingest_py::ingest_py_files(&[("app.py".into(), src.into())]);
        assert_non_fns_zero(&g);

        let clean = fn_comp(&g, "clean_py");
        assert_eq!(
            clean.cyclomatic, 1,
            "py docstrings/comments/strings: {clean:?}"
        );
        assert_eq!(clean.max_loop_depth, 0);
        assert_eq!(clean.loc, 9);

        let cpx = fn_comp(&g, "complex_py");
        // 1 + for + while + if + and + or + elif + 2 non-_ match cases + inline ternary `if` = 10
        assert_eq!(cpx.cyclomatic, 10, "complex_py: {cpx:?}");
        assert_eq!(cpx.max_loop_depth, 2);
        assert!(cpx.cognitive >= 13, "complex_py cognitive: {cpx:?}");
    }

    #[test]
    fn go_and_php_complexity_and_string_comment_exclusion() {
        let go_src = r#"package demo

func cleanGo() string {
	/* for i := 0; i < 10; i++ { if a && b {} } */
	// if x || y {}
	raw := `for k := range m { switch k { case 1: } }`
	return raw + "if a && b {}"
}

func hotGo(n int, ok bool) int {
	sum := 0
	for i := 0; i < n; i++ {
		for j := 0; j < n; j++ {
			if i > 0 && ok {
				sum++
			}
		}
	}
	switch sum {
	case 0:
		return 0
	case 1:
		return 1
	default:
		return sum
	}
}
"#;
        let php_src = r#"<?php
function cleanPhp($x) {
    // foreach ($a as $b) { if ($c && $d) {} }
    # while (true) {}
    $s = "for (\$i=0; \$i<10; \$i++) {}";
    return $x ?? $x?->id;
}

function hotPhp($items, $ok) {
    $sum = 0;
    foreach ($items as $row) {
        for ($i = 0; $i < 5; $i++) {
            $sum += ($ok && $i > 0) ? 2 : 1;
        }
    }
    return match ($sum) {
        0 => 0,
        1 => 1,
        default => $sum,
    };
}
?>
"#;
        let g_go = crate::ingest_go::ingest_go_files(&[("a.go".into(), go_src.into())]);
        assert_non_fns_zero(&g_go);
        assert_eq!(fn_comp(&g_go, "cleanGo").cyclomatic, 1);
        assert_eq!(fn_comp(&g_go, "cleanGo").max_loop_depth, 0);
        let hot_go = fn_comp(&g_go, "hotGo");
        assert_eq!(hot_go.cyclomatic, 7); // 1 + 2*for + if + && + 2 cases
        assert_eq!(hot_go.max_loop_depth, 2);

        let g_php = crate::ingest_php::ingest_php_files(&[("a.php".into(), php_src.into())]);
        assert_non_fns_zero(&g_php);
        let clean_php = fn_comp(&g_php, "cleanPhp");
        assert_eq!(
            clean_php.cyclomatic, 1,
            "php ?? and ?-> must not inflate: {clean_php:?}"
        );
        assert_eq!(clean_php.max_loop_depth, 0);
        let hot_php = fn_comp(&g_php, "hotPhp");
        // 1 + foreach + for + && + ternary + 2 non-default match arms = 7
        assert_eq!(hot_php.cyclomatic, 7, "hot_php: {hot_php:?}");
        assert_eq!(hot_php.max_loop_depth, 2);
    }

    #[test]
    fn scip_phase2_optional_source_sidepass() {
        let dir = std::env::temp_dir().join(format!("rulite-scip-comp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/a.rs"),
            "pub fn hot_scip(n: usize) -> usize {\n    let mut s = 0;\n    for i in 0..n {\n        for j in 0..n {\n            if i == j {\n                s += 1;\n            }\n        }\n    }\n    s\n}\n",
        )
        .unwrap();

        fn push_varint(out: &mut Vec<u8>, mut v: u64) {
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if v == 0 {
                    break;
                }
            }
        }
        let sym = b"rust-analyzer cargo app 0.1.0 src/`a.rs`/hot_scip().";
        let mut occ = Vec::new();
        occ.extend_from_slice(&[0x0a, 3, 0, 0, 10]); // range [0, 0, 10]
        occ.push(0x12);
        push_varint(&mut occ, sym.len() as u64);
        occ.extend_from_slice(sym);
        occ.extend_from_slice(&[0x18, 1]); // Definition
        occ.extend_from_slice(&[0x2a, 4, 0, 0, 10, 1]); // enclosing_range [0, 0, 10, 1]
        let mut doc = Vec::new();
        doc.extend_from_slice(&[0x0a, 8]);
        doc.extend_from_slice(b"src/a.rs");
        doc.push(0x12);
        push_varint(&mut doc, occ.len() as u64);
        doc.extend_from_slice(&occ);
        let mut scip_bytes = Vec::new();
        scip_bytes.push(0x12);
        push_varint(&mut scip_bytes, doc.len() as u64);
        scip_bytes.extend_from_slice(&doc);

        let scip_file = dir.join("index.scip");
        std::fs::write(&scip_file, &scip_bytes).unwrap();

        // With source on disk -> complexity populated via Phase-2 side-pass.
        let g_disk = crate::ingest_scip::ingest_scip_path(&scip_file).unwrap();
        let c = fn_comp(&g_disk, "hot_scip");
        assert_eq!(c.max_loop_depth, 2);
        assert_eq!(c.cyclomatic, 4); // 1 + for + for + if
        assert_eq!(c.loc, 11);

        // In-memory bytes without source -> gracefully zero.
        let g_mem = crate::ingest_scip::ingest_scip_bytes(&scip_bytes).unwrap();
        assert_eq!(fn_comp(&g_mem, "hot_scip"), FnComplexity::default());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
