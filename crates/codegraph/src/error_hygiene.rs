//! Static `O(N)` hygiene checker banning silent catch-all error swallowing and
//! unverified CI/gate bypasses (issue #365).
//!
//! Pure-Rust, zero-unsafe, single-pass scan over source lines with no
//! backtracking regexes and no external runtime dependencies:
//! - Flags broad/silent error swallowing across JS/TS/Java/Kotlin/C#/C++/Go/PHP
//!   (`catch (...) {}`, comment-only, or default-only returns without logging or
//!   rethrowing), Python (`except:` / `except Exception:` with `pass`, `...`, or
//!   default-only returns), and Rust (`Err(_) => {}` / `()` / `continue` /
//!   `Default::default()`).
//! - Flags bare/incomplete `GATE-BYPASS` markers (must carry non-empty
//!   `owner=`, `reason=`, and `scope=`), bare `@ts-ignore` / `@ts-nocheck`, and
//!   unjustified `continue-on-error: true` / `--no-verify` in CI/shell files.
//! - Accepts intentional suppressions only when annotated with a structured
//!   `GATE-BYPASS: owner=... reason=... scope=...` marker on the same or
//!   immediately preceding line, recording them in [`HygieneReport::accepted_bypasses`].

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// Maximum bytes inspected inside a single `catch`/`Err` handler body so
/// pathological nested blocks stay strictly `O(N)`.
const MAX_BODY_INSPECT_BYTES: usize = 512;

/// Top-level static rule categories supported by `rulite-codegraph` (#365).
///
/// [`RuleCategory::Memory`] is explicitly reserved for future off-heap and
/// ownership static checks without altering existing `arch` or `perf` rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuleCategory {
    Arch,
    Perf,
    ErrorHygiene,
    Memory,
}

impl RuleCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleCategory::Arch => "arch",
            RuleCategory::Perf => "perf",
            RuleCategory::ErrorHygiene => "error_hygiene",
            RuleCategory::Memory => "memory",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "arch" => Ok(RuleCategory::Arch),
            "perf" => Ok(RuleCategory::Perf),
            "error_hygiene" | "error-hygiene" => Ok(RuleCategory::ErrorHygiene),
            "memory" => Ok(RuleCategory::Memory),
            other => Err(format!(
                "unknown rule category {other:?} (expected arch|perf|error_hygiene|memory)"
            )),
        }
    }

    /// Returns `true` for categories with active checks today (`Memory` is reserved).
    pub fn is_active(self) -> bool {
        !matches!(self, RuleCategory::Memory)
    }
}

/// Static descriptor for one rule registered in [`rule_catalog`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleDescriptor {
    pub id: &'static str,
    pub category: RuleCategory,
    pub active: bool,
    pub summary: &'static str,
}

const RULE_CATALOG: &[RuleDescriptor] = &[
    RuleDescriptor {
        id: "arch-dependency-cycle",
        category: RuleCategory::Arch,
        active: true,
        summary: "Component-level dependency cycle (Kosaraju SCC size >= 2)",
    },
    RuleDescriptor {
        id: "arch-concern-overload",
        category: RuleCategory::Arch,
        active: true,
        summary: "Oversized component with low internal cohesion",
    },
    RuleDescriptor {
        id: "arch-scattered-functionality",
        category: RuleCategory::Arch,
        active: true,
        summary: "Scattered parasitic functionality across >= 4 components",
    },
    RuleDescriptor {
        id: "arch-link-overload",
        category: RuleCategory::Arch,
        active: true,
        summary: "Hub component with excessive external fan concentration",
    },
    RuleDescriptor {
        id: "arch-unused-interface",
        category: RuleCategory::Arch,
        active: true,
        summary: "Trait/interface with zero incoming cross-file edges",
    },
    RuleDescriptor {
        id: "perf-complexity-and-hotpath",
        category: RuleCategory::Perf,
        active: true,
        summary: "Cyclomatic complexity & structural hotspot indicators",
    },
    RuleDescriptor {
        id: "quadratic-accumulator",
        category: RuleCategory::Perf,
        active: true,
        summary: "Quadratic list append, string concat, suffix slice, or linear scan inside recursion/loop",
    },
    RuleDescriptor {
        id: "silent-error-swallow",
        category: RuleCategory::ErrorHygiene,
        active: true,
        summary: "Silent catch-all / ignored Err / empty promise .catch() swallowing errors",
    },
    RuleDescriptor {
        id: "unverified-gate-bypass",
        category: RuleCategory::ErrorHygiene,
        active: true,
        summary: "Bare or incomplete GATE-BYPASS / @ts-ignore / #[ignore] / CI bypass",
    },
    RuleDescriptor {
        id: "memory-offheap-ownership",
        category: RuleCategory::Memory,
        active: false,
        summary: "Reserved category slot for future off-heap / ownership static rules",
    },
];

/// Returns the canonical catalog of codegraph static rule categories (including
/// the reserved [`RuleCategory::Memory`] extension slot).
pub fn rule_catalog() -> &'static [RuleDescriptor] {
    RULE_CATALOG
}

/// Configuration controlling which [`RuleCategory`] checks execute during a scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticCheckConfig {
    pub enabled_categories: BTreeSet<RuleCategory>,
}

impl Default for StaticCheckConfig {
    fn default() -> Self {
        Self::all_active()
    }
}

impl StaticCheckConfig {
    pub fn all_active() -> Self {
        let mut enabled_categories = BTreeSet::new();
        enabled_categories.insert(RuleCategory::Arch);
        enabled_categories.insert(RuleCategory::Perf);
        enabled_categories.insert(RuleCategory::ErrorHygiene);
        Self { enabled_categories }
    }

    pub fn with_category(mut self, category: RuleCategory) -> Self {
        self.enabled_categories.insert(category);
        self
    }

    pub fn is_enabled(&self, category: RuleCategory) -> bool {
        self.enabled_categories.contains(&category)
    }
}

/// Rule kind reported by [`scan_source_error_hygiene`] and [`scan_source_with_config`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HygieneRuleKind {
    SilentErrorSwallow,
    UnverifiedGateBypass,
    QuadraticAccumulator,
}

impl HygieneRuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HygieneRuleKind::SilentErrorSwallow => "silent-error-swallow",
            HygieneRuleKind::UnverifiedGateBypass => "unverified-gate-bypass",
            HygieneRuleKind::QuadraticAccumulator => "quadratic-accumulator",
        }
    }

    pub fn category(self) -> RuleCategory {
        match self {
            HygieneRuleKind::SilentErrorSwallow | HygieneRuleKind::UnverifiedGateBypass => {
                RuleCategory::ErrorHygiene
            }
            HygieneRuleKind::QuadraticAccumulator => RuleCategory::Perf,
        }
    }
}

/// A validated, structured `GATE-BYPASS` justification marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateBypass {
    pub path: String,
    pub line: usize,
    pub owner: String,
    pub reason: String,
    pub scope: String,
}

/// One finding emitted by [`scan_source_error_hygiene`] or [`scan_source_with_config`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HygieneFinding {
    pub rule: HygieneRuleKind,
    pub path: String,
    pub line: usize,
    pub snippet: String,
    pub message: String,
    /// Enclosing function name for AST-backed findings (e.g. [`HygieneRuleKind::QuadraticAccumulator`]).
    pub enclosing_fn: Option<String>,
    /// Syntactic constant cap guard hint when present (absence means locally unbounded).
    pub bound_hint: Option<String>,
    /// Unique incoming call edges attached via [`crate::perf_rules::attach_graph_context`].
    pub fan_in: Option<usize>,
    /// Sorted unique caller file paths attached via [`crate::perf_rules::attach_graph_context`].
    pub caller_files: Vec<String>,
}

impl HygieneFinding {
    pub(crate) fn error_hygiene(
        rule: HygieneRuleKind,
        path: &str,
        line: usize,
        snippet: &str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            rule,
            path: path.to_string(),
            line,
            snippet: snippet.to_string(),
            message: message.into(),
            enclosing_fn: None,
            bound_hint: None,
            fan_in: None,
            caller_files: Vec::new(),
        }
    }

    pub fn category(&self) -> RuleCategory {
        self.rule.category()
    }
}

/// Aggregated violations and transparently recorded accepted bypasses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HygieneReport {
    pub findings: Vec<HygieneFinding>,
    pub accepted_bypasses: Vec<GateBypass>,
}

impl HygieneReport {
    pub fn has_violations(&self) -> bool {
        !self.findings.is_empty()
    }

    pub fn findings_in_category(&self, category: RuleCategory) -> Vec<&HygieneFinding> {
        self.findings
            .iter()
            .filter(|f| f.category() == category)
            .collect()
    }

    pub fn merge(&mut self, other: HygieneReport) {
        self.findings.extend(other.findings);
        self.accepted_bypasses.extend(other.accepted_bypasses);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lang {
    Brace,
    Python,
    Rust,
    CiShell,
    Alien,
    Other,
}

fn lang_of_path(path: &str) -> Lang {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "java" | "kt" | "kts" | "cs" | "cpp"
        | "cc" | "cxx" | "c" | "go" | "php" => Lang::Brace,
        "py" => Lang::Python,
        "rs" => Lang::Rust,
        "yml" | "yaml" | "sh" | "bash" => Lang::CiShell,
        "aln" => Lang::Alien,
        _ => Lang::Other,
    }
}

/// Parses a `GATE-BYPASS` marker on `line`, returning:
/// - `None` if `line` does not contain `GATE-BYPASS`
/// - `Some(Ok(bypass))` if `owner=`, `reason=`, and `scope=` are all non-empty
/// - `Some(Err(msg))` if the marker is bare or missing required fields
fn parse_gate_bypass(path: &str, line_no: usize, line: &str) -> Option<Result<GateBypass, String>> {
    let pos = line.find("GATE-BYPASS")?;
    let rest = &line[pos + "GATE-BYPASS".len()..];
    let owner = extract_kv(rest, "owner=");
    let reason = extract_kv(rest, "reason=");
    let scope = extract_kv(rest, "scope=");
    let mut missing = Vec::new();
    if owner.as_deref().is_none_or(str::is_empty) {
        missing.push("owner=");
    }
    if reason.as_deref().is_none_or(str::is_empty) {
        missing.push("reason=");
    }
    if scope.as_deref().is_none_or(str::is_empty) {
        missing.push("scope=");
    }
    if missing.is_empty() {
        Some(Ok(GateBypass {
            path: path.to_string(),
            line: line_no,
            owner: owner.unwrap_or_default(),
            reason: reason.unwrap_or_default(),
            scope: scope.unwrap_or_default(),
        }))
    } else {
        Some(Err(format!(
            "unverified GATE-BYPASS marker missing required field(s): {}",
            missing.join(", ")
        )))
    }
}

fn extract_kv(text: &str, key: &str) -> Option<String> {
    let mut offset = 0usize;
    while let Some(rel) = text[offset..].find(key) {
        let start = offset + rel;
        let boundary_ok = start == 0
            || matches!(
                text.as_bytes()[start - 1],
                b' ' | b'\t' | b':' | b',' | b';' | b'('
            );
        if !boundary_ok {
            offset = start + key.len();
            continue;
        }
        let val = &text[start + key.len()..];
        if let Some(quoted) = val.strip_prefix('"') {
            let end = quoted.find('"')?;
            return Some(quoted[..end].trim().to_string());
        }
        let end = val
            .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']'))
            .unwrap_or(val.len());
        return Some(val[..end].trim().to_string());
    }
    None
}

/// Strips `//` and `#` line comments plus inline `/* ... */` blocks from a
/// bounded slice for silent-body inspection.
fn strip_comments_and_ws(s: &str, hash_comments: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if hash_comments && bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        if !ch.is_whitespace() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        i += ch.len_utf8();
    }
    out.trim().to_string()
}

fn is_trivial_silent_stmt(compact: &str) -> bool {
    let core = compact.trim_end_matches(';').trim();
    matches!(
        core,
        "" | "pass"
            | "..."
            | "()"
            | "{}"
            | "continue"
            | "break"
            | "return"
            | "return null"
            | "return undefined"
            | "return None"
            | "return false"
            | "return False"
            | "return true"
            | "return True"
            | "return 0"
            | "return \"\""
            | "return ''"
            | "return []"
            | "return {}"
            | "return Default::default()"
            | "Default::default()"
    )
}

fn line_starts_comment(trimmed: &str, hash_comments: bool) -> bool {
    trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || (hash_comments && trimmed.starts_with('#'))
}

/// Inspects a bounded brace-delimited body starting at `open_brace_idx` in `src`.
/// Returns `Some(compact_body)` iff the body is closed within `MAX_BODY_INSPECT_BYTES`
/// and is empty/comment-only/trivial-default.
fn silent_brace_body_after(src: &str, open_brace_idx: usize) -> Option<String> {
    let rest = &src[open_brace_idx + 1..];
    let mut limit = rest.len().min(MAX_BODY_INSPECT_BYTES);
    while limit > 0 && !rest.is_char_boundary(limit) {
        limit -= 1;
    }
    let slice = &rest[..limit];
    let mut depth = 1usize;
    let bytes = slice.as_bytes();
    let mut i = 0usize;
    let mut close = None;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                close = Some(i);
                break;
            }
        }
        i += 1;
    }
    let end = close?;
    let compact = strip_comments_and_ws(&slice[..end], false);
    if is_trivial_silent_stmt(&compact) {
        Some(compact)
    } else {
        None
    }
}

/// Finds the byte offset of the `)` matching an opening `(` right before `after_open_idx`,
/// ignoring parens inside quotes or JS/TS comments, bounded by `MAX_BODY_INSPECT_BYTES`.
fn find_matching_paren(src: &str, after_open_idx: usize) -> Option<usize> {
    let rest = &src[after_open_idx..];
    let mut limit = rest.len().min(MAX_BODY_INSPECT_BYTES);
    while limit > 0 && !rest.is_char_boundary(limit) {
        limit -= 1;
    }
    let bytes = &rest.as_bytes()[..limit];
    let mut depth = 1usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if matches!(b, b'\'' | b'"' | b'`') {
            let q = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(after_open_idx + i);
            }
        }
        i += 1;
    }
    None
}

/// Finds a top-level `=>` token (paren/brace depth 0, outside quotes/comments) in `arg`.
fn find_top_level_arrow(arg: &str) -> Option<usize> {
    let bytes = arg.as_bytes();
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if matches!(b, b'\'' | b'"' | b'`') {
            let q = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'=' if paren == 0 && brace == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn is_silent_promise_catch_arg(arg: &str) -> bool {
    let trimmed = arg.trim();
    if let Some(arrow_pos) = find_top_level_arrow(trimmed) {
        let rhs = trimmed[arrow_pos + 2..].trim_start();
        if rhs.starts_with('{') {
            return silent_brace_body_after(
                trimmed,
                arrow_pos + 2 + (trimmed[arrow_pos + 2..].len() - rhs.len()),
            )
            .is_some();
        }
        let mut core = strip_comments_and_ws(rhs, false);
        while core.starts_with('(') && core.ends_with(')') && core.len() >= 2 {
            // Only strip outer parens if they wrap the entire expression.
            let inner = &core[1..core.len() - 1];
            let mut d = 0isize;
            let mut balanced = true;
            for b in inner.bytes() {
                if b == b'(' {
                    d += 1;
                } else if b == b')' {
                    d -= 1;
                    if d < 0 {
                        balanced = false;
                        break;
                    }
                }
            }
            if balanced && d == 0 {
                core = inner.trim().to_string();
            } else {
                break;
            }
        }
        let c = core.trim_end_matches(';').trim();
        return is_trivial_silent_stmt(c)
            || matches!(
                c,
                "null" | "undefined" | "false" | "true" | "0" | "\"\"" | "''" | "[]" | "{}"
            );
    }
    // Also detect anonymous silent `function(...) { ... }` rejection handlers.
    let compact_lead = trimmed.trim_start();
    if let Some(after_fn) = compact_lead.strip_prefix("function") {
        let after_ws = after_fn.trim_start();
        if after_fn.len() != after_ws.len() || after_ws.starts_with('(') {
            if let Some(open_brace_rel) = compact_lead.find('{') {
                return silent_brace_body_after(compact_lead, open_brace_rel).is_some();
            }
        }
    }
    false
}

/// Checks whether a Rust attribute line is `#[ignore]` without a non-empty reason string.
fn is_unreasoned_rust_ignore(trimmed: &str) -> bool {
    let code_only = trimmed.split("//").next().unwrap_or(trimmed).trim();
    let code_only = match code_only.find("/*") {
        Some(idx) => code_only[..idx].trim(),
        None => code_only,
    };
    let Some(rest) = code_only.strip_prefix("#[ignore") else {
        return false;
    };
    let Some(inner) = rest.strip_suffix(']') else {
        return false;
    };
    let inner = inner.trim();
    if inner.is_empty() || inner == "()" {
        return true;
    }
    if let Some(val) = inner.strip_prefix('=') {
        let v = val.trim();
        if let Some(unquoted) = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return unquoted.trim().is_empty();
        }
    }
    false
}

fn find_non_method_catch(line: &str, start_from: usize) -> Option<usize> {
    let hb = line.as_bytes();
    let mut offset = start_from;
    while let Some(rel) = line[offset..].find("catch") {
        let start = offset + rel;
        let end = start + "catch".len();
        let left_ok = start == 0
            || !(hb[start - 1].is_ascii_alphanumeric()
                || hb[start - 1] == b'_'
                || hb[start - 1] == b'.');
        let right_ok = end == hb.len() || !(hb[end].is_ascii_alphanumeric() || hb[end] == b'_');
        if left_ok && right_ok {
            return Some(start);
        }
        offset = end;
    }
    None
}

fn check_brace_catch(
    rel_path: &str,
    src: &str,
    line_start: usize,
    line_no: usize,
    line: &str,
    bypass: Option<&GateBypass>,
    report: &mut HygieneReport,
) {
    let trimmed = line.trim();
    if line_starts_comment(trimmed, false) {
        // Check bare `@ts-ignore` / `@ts-nocheck` comments.
        if let Some(pos) = trimmed.find("@ts-ignore") {
            let after = trimmed[pos + "@ts-ignore".len()..].trim();
            if after.is_empty() && bypass.is_none() {
                report.findings.push(HygieneFinding::error_hygiene(
                    HygieneRuleKind::UnverifiedGateBypass,
                    rel_path,
                    line_no,
                    trimmed,
                    "bare @ts-ignore without reason or GATE-BYPASS marker",
                ));
            }
        }
        if trimmed.contains("@ts-nocheck") && bypass.is_none() {
            report.findings.push(HygieneFinding::error_hygiene(
                HygieneRuleKind::UnverifiedGateBypass,
                rel_path,
                line_no,
                trimmed,
                "@ts-nocheck requires a structured GATE-BYPASS marker",
            ));
        }
        return;
    }

    // Check every `.catch(...)` call on this line, strictly bounded to its matching `)`.
    let line_end = line_start + line.len();
    let mut scan_pos = 0usize;
    while let Some(rel) = line[scan_pos..].find(".catch(") {
        let hit = scan_pos + rel;
        let abs_after = line_start + hit + ".catch(".len();
        if let Some(close_abs) = find_matching_paren(src, abs_after) {
            let arg = &src[abs_after..close_abs];
            if is_silent_promise_catch_arg(arg) && bypass.is_none() {
                report.findings.push(HygieneFinding::error_hygiene(
                    HygieneRuleKind::SilentErrorSwallow,
                    rel_path,
                    line_no,
                    trimmed,
                    "silent .catch(...) handler swallows promise rejection without logging or rethrowing",
                ));
            }
            if close_abs >= line_end {
                break;
            }
            scan_pos = (close_abs + 1) - line_start;
        } else {
            break;
        }
    }

    // Do not return early after `.catch(...)` so same-line `try { ... } catch (...) {}` is still checked.
    let mut catch_offset = 0usize;
    while let Some(catch_pos) = find_non_method_catch(line, catch_offset) {
        let abs_after_catch = line_start + catch_pos + "catch".len();
        catch_offset = catch_pos + "catch".len();
        let window_end = (abs_after_catch + MAX_BODY_INSPECT_BYTES).min(src.len());
        let mut valid_window_end = window_end;
        while valid_window_end > abs_after_catch && !src.is_char_boundary(valid_window_end) {
            valid_window_end -= 1;
        }
        let after = &src[abs_after_catch..valid_window_end];
        let Some(open_rel) = after.find('{') else {
            continue;
        };
        // Ensure only whitespace or a parenthesized binding sits between `catch` and `{`.
        let between = after[..open_rel].trim();
        if !between.is_empty() && !(between.starts_with('(') && between.ends_with(')')) {
            continue;
        }
        if silent_brace_body_after(src, abs_after_catch + open_rel).is_some() && bypass.is_none() {
            report.findings.push(HygieneFinding::error_hygiene(
                HygieneRuleKind::SilentErrorSwallow,
                rel_path,
                line_no,
                trimmed,
                "silent catch block swallows errors without logging or rethrowing",
            ));
        }
    }
}

fn check_rust_err_arm(
    rel_path: &str,
    src: &str,
    line_start: usize,
    line_no: usize,
    line: &str,
    bypass: Option<&GateBypass>,
    report: &mut HygieneReport,
) {
    let trimmed = line.trim();
    if line_starts_comment(trimmed, false) {
        return;
    }
    // Flag bare `#[ignore]`, `#[ignore()]`, or empty-reason `#[ignore = ""]` without GATE-BYPASS.
    if is_unreasoned_rust_ignore(trimmed) && bypass.is_none() {
        report.findings.push(HygieneFinding::error_hygiene(
            HygieneRuleKind::UnverifiedGateBypass,
            rel_path,
            line_no,
            trimmed,
            "bare #[ignore] bypasses test gate; add #[ignore = \"reason\"] or a structured GATE-BYPASS marker",
        ));
    }
    let Some(err_pos) = line.find("Err(") else {
        return;
    };
    let abs_err = line_start + err_pos;
    let rest = &line[err_pos + "Err(".len()..];
    let Some(close_paren) = rest.find(')') else {
        return;
    };
    let binding = rest[..close_paren].trim();
    // Only flag discarded / ignored error bindings (`_`, `..`, or `_name`).
    let discarded = binding == "_" || binding == ".." || binding.starts_with('_');
    if !discarded {
        return;
    }
    let after_paren = rest[close_paren + 1..].trim_start();
    let Some(arrow_rest) = after_paren.strip_prefix("=>") else {
        return;
    };
    let body_trimmed = arrow_rest.trim_start();
    let silent = if body_trimmed.starts_with('{') {
        let brace_offset = src[abs_err..]
            .find('{')
            .map(|rel| abs_err + rel)
            .unwrap_or(abs_err);
        silent_brace_body_after(src, brace_offset).is_some()
    } else {
        let arm_text = strip_comments_and_ws(body_trimmed, false);
        let core = arm_text.trim_end_matches(',').trim();
        is_trivial_silent_stmt(core)
    };
    if silent && bypass.is_none() {
        report.findings.push(HygieneFinding::error_hygiene(
            HygieneRuleKind::SilentErrorSwallow,
            rel_path,
            line_no,
            trimmed,
            "discarded Err(...) arm silently swallows error without logging or propagation",
        ));
    }
}

fn is_broad_python_except(trimmed: &str) -> bool {
    if let Some(after) = trimmed.strip_prefix("except:") {
        return after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == '#');
    }
    let Some(rest) = trimmed.strip_prefix("except ") else {
        return false;
    };
    let Some(colon_pos) = rest.find(':') else {
        return false;
    };
    let header = rest[..colon_pos].trim();
    header == "Exception"
        || header == "BaseException"
        || header.starts_with("Exception ")
        || header.starts_with("BaseException ")
}

fn indent_of(line: &str) -> usize {
    line.bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count()
}

fn check_python_except(
    rel_path: &str,
    lines: &[&str],
    idx: usize,
    bypass: Option<&GateBypass>,
    report: &mut HygieneReport,
) {
    let line = lines[idx];
    let trimmed = line.trim();
    if line_starts_comment(trimmed, true) || !is_broad_python_except(trimmed) {
        return;
    }
    let base_indent = indent_of(line);
    // Single-line `except: pass` form.
    if let Some(colon_pos) = trimmed.find(':') {
        let inline = strip_comments_and_ws(&trimmed[colon_pos + 1..], true);
        if !inline.is_empty() {
            if is_trivial_silent_stmt(&inline) && bypass.is_none() {
                report.findings.push(HygieneFinding::error_hygiene(
                    HygieneRuleKind::SilentErrorSwallow,
                    rel_path,
                    idx + 1,
                    trimmed,
                    "broad except clause silently swallows errors",
                ));
            }
            return;
        }
    }
    // Multi-line indented handler body (bounded lookahead).
    let mut stmts: Vec<String> = Vec::new();
    let max_j = (idx + 16).min(lines.len());
    for candidate in &lines[idx + 1..max_j] {
        let ct = candidate.trim();
        if ct.is_empty() || ct.starts_with('#') {
            continue;
        }
        if indent_of(candidate) <= base_indent {
            break;
        }
        stmts.push(strip_comments_and_ws(ct, true));
    }
    if !stmts.is_empty() && stmts.iter().all(|s| is_trivial_silent_stmt(s)) && bypass.is_none() {
        report.findings.push(HygieneFinding::error_hygiene(
            HygieneRuleKind::SilentErrorSwallow,
            rel_path,
            idx + 1,
            trimmed,
            "broad except clause silently swallows errors without logging or re-raising",
        ));
    }
}

fn check_ci_shell_bypass(
    rel_path: &str,
    line_no: usize,
    line: &str,
    bypass: Option<&GateBypass>,
    report: &mut HygieneReport,
) {
    let trimmed = line.trim();
    if line_starts_comment(trimmed, true) {
        return;
    }
    let code_only = trimmed.split('#').next().unwrap_or("");
    if code_only.contains("continue-on-error: true") && bypass.is_none() {
        report.findings.push(HygieneFinding::error_hygiene(
            HygieneRuleKind::UnverifiedGateBypass,
            rel_path,
            line_no,
            trimmed,
            "continue-on-error: true requires a structured GATE-BYPASS marker",
        ));
    }
    if code_only.contains("--no-verify") && bypass.is_none() {
        report.findings.push(HygieneFinding::error_hygiene(
            HygieneRuleKind::UnverifiedGateBypass,
            rel_path,
            line_no,
            trimmed,
            "--no-verify bypass requires a structured GATE-BYPASS marker",
        ));
    }
}

/// Scans a single source file in `O(N)` time for silent error swallowing and
/// unverified gate bypass markers.
pub fn scan_source_error_hygiene(rel_path: &str, src: &str) -> HygieneReport {
    let mut report = HygieneReport::default();
    let lang = lang_of_path(rel_path);
    if lang == Lang::Alien {
        return report;
    }
    let lines: Vec<&str> = src.lines().collect();
    let mut line_starts: Vec<usize> = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_starts.push(offset);
        offset += line.len();
        if offset < src.len() && src.as_bytes()[offset] == b'\r' {
            offset += 1;
        }
        if offset < src.len() && src.as_bytes()[offset] == b'\n' {
            offset += 1;
        }
    }

    let mut prev_bypass: Option<GateBypass> = None;
    for (idx, &line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let mut current_bypass: Option<GateBypass> = None;
        if let Some(parsed) = parse_gate_bypass(rel_path, line_no, line) {
            match parsed {
                Ok(b) => {
                    report.accepted_bypasses.push(b.clone());
                    current_bypass = Some(b);
                }
                Err(msg) => {
                    report.findings.push(HygieneFinding::error_hygiene(
                        HygieneRuleKind::UnverifiedGateBypass,
                        rel_path,
                        line_no,
                        line.trim(),
                        msg,
                    ));
                }
            }
        }
        let active_bypass = current_bypass.as_ref().or(prev_bypass.as_ref());
        match lang {
            Lang::Brace => check_brace_catch(
                rel_path,
                src,
                line_starts[idx],
                line_no,
                line,
                active_bypass,
                &mut report,
            ),
            Lang::Python => check_python_except(rel_path, &lines, idx, active_bypass, &mut report),
            Lang::Rust => check_rust_err_arm(
                rel_path,
                src,
                line_starts[idx],
                line_no,
                line,
                active_bypass,
                &mut report,
            ),
            Lang::CiShell => {
                check_ci_shell_bypass(rel_path, line_no, line, active_bypass, &mut report);
            }
            Lang::Alien | Lang::Other => {}
        }
        // A standalone comment carrying a valid GATE-BYPASS applies to the next line.
        let trimmed = line.trim();
        prev_bypass = if line_starts_comment(trimmed, matches!(lang, Lang::Python | Lang::CiShell))
        {
            current_bypass
        } else {
            None
        };
    }
    report
}

/// Scans a single source file using [`StaticCheckConfig`] in `O(N)` time.
///
/// Category dispatch is extensible for future [`RuleCategory::Memory`] rules
/// without altering existing `arch`, `perf`, or `error_hygiene` checks.
pub fn scan_source_with_config(
    rel_path: &str,
    src: &str,
    config: &StaticCheckConfig,
) -> HygieneReport {
    let mut report = if config.is_enabled(RuleCategory::ErrorHygiene) {
        scan_source_error_hygiene(rel_path, src)
    } else {
        HygieneReport::default()
    };
    if config.is_enabled(RuleCategory::Perf) {
        report
            .findings
            .extend(crate::perf_rules::scan_source_perf(rel_path, src));
    }
    report
}

/// Scans an in-memory set of `(rel_path, source)` pairs using [`StaticCheckConfig`].
pub fn scan_files_with_config(
    files: &[(String, String)],
    config: &StaticCheckConfig,
) -> HygieneReport {
    let mut out = HygieneReport::default();
    for (path, src) in files {
        out.merge(scan_source_with_config(path, src, config));
    }
    out
}

/// Recursively scans a directory tree using [`StaticCheckConfig`].
pub fn scan_dir_with_config(
    root: &Path,
    config: &StaticCheckConfig,
) -> std::io::Result<HygieneReport> {
    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(scan_files_with_config(&files, config))
}

/// Scans an in-memory set of `(rel_path, source)` pairs deterministically.
pub fn scan_files_error_hygiene(files: &[(String, String)]) -> HygieneReport {
    let mut out = HygieneReport::default();
    for (path, src) in files {
        out.merge(scan_source_error_hygiene(path, src));
    }
    out
}

/// Recursively scans a directory tree (skipping `.git`, `target`, `node_modules`).
pub fn scan_dir_error_hygiene(root: &Path) -> std::io::Result<HygieneReport> {
    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(scan_files_error_hygiene(&files))
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) -> std::io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".git" | "target" | "node_modules" | "dist")
        ) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if lang_of_path(&rel) != Lang::Other {
                if let Ok(content) = fs::read_to_string(&path) {
                    out.push((rel, content));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_silent_catch_all_across_brace_python_and_rust() {
        let ts = "try { run(); } catch (e) {}\n";
        let r_ts = scan_source_error_hygiene("src/a.ts", ts);
        assert_eq!(r_ts.findings.len(), 1);
        assert_eq!(r_ts.findings[0].rule, HygieneRuleKind::SilentErrorSwallow);

        let ts_comment = "try { run(); } catch (e) {\n  // ignore\n}\n";
        assert_eq!(
            scan_source_error_hygiene("src/b.ts", ts_comment)
                .findings
                .len(),
            1
        );

        let ts_default = "function f() { try { return g(); } catch (e) { return null; } }\n";
        assert_eq!(
            scan_source_error_hygiene("src/c.ts", ts_default)
                .findings
                .len(),
            1
        );

        let py = "try:\n    do_work()\nexcept Exception:\n    pass\n";
        let r_py = scan_source_error_hygiene("app.py", py);
        assert_eq!(r_py.findings.len(), 1);
        assert_eq!(r_py.findings[0].line, 3);

        let py_inline = "try:\n    x()\nexcept: ...\n";
        assert_eq!(
            scan_source_error_hygiene("b.py", py_inline).findings.len(),
            1
        );

        let rs = "match res {\n    Ok(v) => v,\n    Err(_) => Default::default(),\n}\n";
        assert_eq!(scan_source_error_hygiene("lib.rs", rs).findings.len(), 1);

        let rs_empty = "match res { Ok(()) => {}, Err(_) => {} }\n";
        assert_eq!(
            scan_source_error_hygiene("lib.rs", rs_empty).findings.len(),
            1
        );
    }

    #[test]
    fn allows_logged_or_rethrown_handlers() {
        let ts = "try { run(); } catch (e) { logger.error(e); throw e; }\n";
        assert!(scan_source_error_hygiene("src/ok.ts", ts)
            .findings
            .is_empty());

        let py = "try:\n    run()\nexcept Exception as e:\n    log.warning(e)\n    raise\n";
        assert!(scan_source_error_hygiene("ok.py", py).findings.is_empty());

        let rs = "match res {\n    Ok(v) => v,\n    Err(e) => return Err(e),\n}\n";
        assert!(scan_source_error_hygiene("ok.rs", rs).findings.is_empty());

        let comment_only = "// example: catch (e) {} should never be written\n";
        assert!(scan_source_error_hygiene("doc.ts", comment_only)
            .findings
            .is_empty());
    }

    #[test]
    fn rejects_unverified_bypasses_and_accepts_reasoned_gate_bypass() {
        let bare = "// GATE-BYPASS\ntry { run(); } catch (e) {}\n";
        let r_bare = scan_source_error_hygiene("src/x.ts", bare);
        assert_eq!(r_bare.findings.len(), 2);
        assert_eq!(
            r_bare.findings[0].rule,
            HygieneRuleKind::UnverifiedGateBypass
        );
        assert_eq!(r_bare.findings[1].rule, HygieneRuleKind::SilentErrorSwallow);

        let incomplete = "# GATE-BYPASS: owner=ops reason=temp\ncontinue-on-error: true\n";
        let r_inc = scan_source_error_hygiene(".github/workflows/ci.yml", incomplete);
        assert_eq!(r_inc.findings.len(), 2);
        assert!(r_inc.findings[0].message.contains("scope="));

        let valid_ci = "# GATE-BYPASS: owner=ops reason=\"legacy migration\" scope=ci.yml:2\ncontinue-on-error: true\n";
        let r_ok = scan_source_error_hygiene(".github/workflows/ci.yml", valid_ci);
        assert!(!r_ok.has_violations(), "got {:?}", r_ok.findings);
        assert_eq!(r_ok.accepted_bypasses.len(), 1);
        assert_eq!(r_ok.accepted_bypasses[0].owner, "ops");
        assert_eq!(r_ok.accepted_bypasses[0].reason, "legacy migration");
        assert_eq!(r_ok.accepted_bypasses[0].scope, "ci.yml:2");

        let valid_ts =
            "// GATE-BYPASS: owner=core reason=optional-probe scope=src/probe.ts:2\ntry { probe(); } catch (e) {}\n";
        let r_ts = scan_source_error_hygiene("src/probe.ts", valid_ts);
        assert!(!r_ts.has_violations());
        assert_eq!(r_ts.accepted_bypasses.len(), 1);

        let ts_ignore = "// @ts-ignore\nconst x: number = 'bad';\n";
        assert_eq!(
            scan_source_error_hygiene("src/t.ts", ts_ignore)
                .findings
                .len(),
            1
        );

        let sh_bypass = "git commit --no-verify -m test\n";
        assert_eq!(
            scan_source_error_hygiene("scripts/push.sh", sh_bypass)
                .findings
                .len(),
            1
        );
    }

    #[test]
    fn scans_large_input_linearly_and_handles_crlf() {
        let mut big = String::new();
        for i in 0..5000 {
            big.push_str(&format!("const v{i} = {i};\r\n"));
        }
        big.push_str("try { work(); } catch (e) {}\r\n");
        let rep = scan_source_error_hygiene("big.ts", &big);
        assert_eq!(rep.findings.len(), 1);
        assert_eq!(rep.findings[0].line, 5001);
    }

    #[test]
    fn catches_silent_promise_catch_and_bare_rust_ignore_while_accepting_reasoned_ignore() {
        let js = "fetch(url).catch(() => {});\nfetch(url).catch((_) => null);\n";
        let r_js = scan_source_error_hygiene("web/api.ts", js);
        assert_eq!(r_js.findings.len(), 2);
        assert!(r_js
            .findings
            .iter()
            .all(|f| f.rule == HygieneRuleKind::SilentErrorSwallow));

        let js_ok = "fetch(url).catch((e) => { console.error(e); throw e; });\n";
        assert!(!scan_source_error_hygiene("web/ok.ts", js_ok).has_violations());

        let rs_bare = "#[test]\n#[ignore]\nfn skipped() {}\n";
        let r_bare = scan_source_error_hygiene("src/lib.rs", rs_bare);
        assert_eq!(r_bare.findings.len(), 1);
        assert_eq!(
            r_bare.findings[0].rule,
            HygieneRuleKind::UnverifiedGateBypass
        );

        let rs_reasoned = "#[test]\n#[ignore = \"known upstream bug #123\"]\nfn skipped() {}\n";
        assert!(!scan_source_error_hygiene("src/lib.rs", rs_reasoned).has_violations());

        let rs_bypass =
            "#[test]\n// GATE-BYPASS: owner=qa reason=flaky-net scope=src/lib.rs:3\n#[ignore]\nfn skipped() {}\n";
        let r_bp = scan_source_error_hygiene("src/lib.rs", rs_bypass);
        assert!(!r_bp.has_violations());
        assert_eq!(r_bp.accepted_bypasses.len(), 1);
    }

    #[test]
    fn rule_categories_and_memory_extension_slot_preserve_arch_and_perf() {
        assert_eq!(RuleCategory::parse("arch").unwrap(), RuleCategory::Arch);
        assert_eq!(RuleCategory::parse("perf").unwrap(), RuleCategory::Perf);
        assert_eq!(
            RuleCategory::parse("error_hygiene").unwrap(),
            RuleCategory::ErrorHygiene
        );
        assert_eq!(RuleCategory::parse("memory").unwrap(), RuleCategory::Memory);
        assert!(RuleCategory::parse("unknown").is_err());

        assert!(RuleCategory::Arch.is_active());
        assert!(RuleCategory::Perf.is_active());
        assert!(RuleCategory::ErrorHygiene.is_active());
        assert!(!RuleCategory::Memory.is_active());

        let catalog = rule_catalog();
        assert!(catalog
            .iter()
            .any(|r| r.category == RuleCategory::Arch && r.active));
        assert!(catalog
            .iter()
            .any(|r| r.category == RuleCategory::Perf && r.active));
        assert!(catalog
            .iter()
            .any(|r| r.category == RuleCategory::ErrorHygiene && r.active));
        assert!(catalog
            .iter()
            .any(|r| r.category == RuleCategory::Memory && !r.active));

        // Enabling the future Memory category alongside ErrorHygiene works cleanly in O(N).
        let cfg = StaticCheckConfig::all_active().with_category(RuleCategory::Memory);
        let rep = scan_source_with_config("src/a.ts", "try { x(); } catch (e) {}\n", &cfg);
        assert_eq!(
            rep.findings_in_category(RuleCategory::ErrorHygiene).len(),
            1
        );
        assert_eq!(rep.findings_in_category(RuleCategory::Memory).len(), 0);

        // Disabling ErrorHygiene skips hygiene scan without disturbing other categories.
        let arch_only = StaticCheckConfig {
            enabled_categories: [RuleCategory::Arch, RuleCategory::Perf]
                .into_iter()
                .collect(),
        };
        assert!(
            !scan_source_with_config("src/a.ts", "try { x(); } catch (e) {}\n", &arch_only)
                .has_violations()
        );
    }

    #[test]
    fn promise_catch_scoping_chaining_same_line_and_utf8_boundaries() {
        // Regression: `.catch(handler)` followed by an unrelated arrow function MUST NOT false-positive.
        let non_silent_neighbor = "fetch(a).catch(handleErr); const noop = () => {};\n";
        assert!(
            !scan_source_error_hygiene("web/neighbor.ts", non_silent_neighbor).has_violations()
        );

        // Regression: arrow inside nested factory argument is not a top-level silent handler.
        let nested_factory = "fetch(a).catch(makeHandler(() => {}));\n";
        assert!(!scan_source_error_hygiene("web/factory.ts", nested_factory).has_violations());

        // Regression: `)` and `=> {}` inside a quoted string must not confuse paren/arrow matching.
        let quoted_paren = "fetch(a).catch((e) => log(\") => {}\", e));\n";
        assert!(!scan_source_error_hygiene("web/quoted.ts", quoted_paren).has_violations());

        // Regression: `.catch(log)` early-return must NOT mask a same-line `catch (e) {}`.
        let mixed = "p.catch((e) => log(e)); try { g(); } catch (e) {}\n";
        let r_mixed = scan_source_error_hygiene("web/mixed.ts", mixed);
        assert_eq!(r_mixed.findings.len(), 1);
        assert!(
            r_mixed.findings[0].message.contains("catch block"),
            "{r_mixed:?}"
        );

        // Chained `.catch(...)`: only the second silent `.catch(() => {})` fires.
        let chained = "p.catch(logErr).catch(() => {});\n";
        let r_chain = scan_source_error_hygiene("web/chain.ts", chained);
        assert_eq!(r_chain.findings.len(), 1);
        assert!(
            r_chain.findings[0].message.contains(".catch(...)"),
            "{r_chain:?}"
        );

        // Multi-line `.catch(...)`, anonymous `function`, wrapped `({})`, and `async () => undefined`.
        let variants = "\
p.catch(\n  () => {\n    // swallow\n  }\n);\n\
p.catch(function (e) {});\n\
p.catch(function (e) { report(e); });\n\
p.catch(() => ({}));\n\
p.catch(async () => undefined);\n";
        let r_var = scan_source_error_hygiene("web/variants.ts", variants);
        assert_eq!(r_var.findings.len(), 4, "got {:?}", r_var.findings);

        // Multi-byte UTF-8 near the 512-byte inspection boundary must never panic.
        let utf8_pad = "đ".repeat(255); // 510 UTF-8 bytes
        let utf8_src = format!(
            "try {{ x(); }} catch (e) {{ /* {utf8_pad} */ }}\nfetch(u).catch(() => {{ /* {utf8_pad} */ }});\n"
        );
        let _ = scan_source_error_hygiene("web/utf8.ts", &utf8_src);

        // Single-line 100 KB stress: linear scan, zero false positives, catches trailing silent `.catch`.
        let mut long_line = String::with_capacity(110_000);
        for _ in 0..3_500 {
            long_line.push_str("p.catch(handleErr); ");
        }
        long_line.push_str("p.catch(() => {});\n");
        let r_long = scan_source_error_hygiene("web/min.js", &long_line);
        assert_eq!(r_long.findings.len(), 1, "got {:?}", r_long.findings);
    }

    #[test]
    fn rust_ignore_variants_and_config_dir_scan_edges() {
        let rs = "\
#[ignore]
fn a() {}
#[ignore] // TODO later
fn b() {}
#[ignore()]
fn c() {}
#[ignore = \"\"]
fn d() {}
#[ignore = \"   \"]
fn e() {}
#[ignore = \"known issue #42\"]
fn ok1() {}
// GATE-BYPASS: owner=qa reason=hw-only scope=src/t.rs:15
#[ignore]
fn ok2() {}
";
        let rep = scan_source_error_hygiene("src/t.rs", rs);
        assert_eq!(rep.findings.len(), 5, "got {:?}", rep.findings);
        assert!(rep
            .findings
            .iter()
            .all(|f| f.rule == HygieneRuleKind::UnverifiedGateBypass));
        assert_eq!(rep.accepted_bypasses.len(), 1);

        // `scan_files_with_config` with only `Memory` enabled skips ErrorHygiene rules.
        let files = vec![
            ("src/a.ts".to_string(), "p.catch(() => {});\n".to_string()),
            ("src/b.rs".to_string(), "#[ignore]\nfn x() {}\n".to_string()),
        ];
        let mem_only = StaticCheckConfig {
            enabled_categories: [RuleCategory::Memory].into_iter().collect(),
        };
        assert!(!scan_files_with_config(&files, &mem_only).has_violations());
        assert_eq!(
            scan_files_with_config(&files, &StaticCheckConfig::all_active())
                .findings
                .len(),
            2
        );

        // `scan_dir_error_hygiene` skips target/ and node_modules/ deterministically.
        let tmp = std::env::temp_dir().join(format!(
            "rulite_codegraph_hygiene_384_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join("target")).unwrap();
        fs::create_dir_all(tmp.join("node_modules/pkg")).unwrap();
        fs::write(tmp.join("src/live.ts"), "p.catch(() => {});\n").unwrap();
        fs::write(tmp.join("target/gen.rs"), "#[ignore]\nfn x() {}\n").unwrap();
        fs::write(
            tmp.join("node_modules/pkg/index.js"),
            "p.catch(() => {});\n",
        )
        .unwrap();
        let dir_rep = scan_dir_error_hygiene(&tmp).unwrap();
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(dir_rep.findings.len(), 1);
        assert_eq!(dir_rep.findings[0].path, "src/live.ts");
    }
}
