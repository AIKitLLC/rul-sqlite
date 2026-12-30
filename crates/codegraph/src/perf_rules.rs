//! Static `O(N)` / `O(AST)` performance anti-pattern detectors (`RuleCategory::Perf`).
//!
//! Pure-Rust, zero-`unsafe`, WASM-safe, deterministic module hosting language
//! plugins under [`RuleCategory::Perf`]. Phase 1 implements Alien/Lisp (`.aln`)
//! detection by reusing [`rulite_sexp`]'s iterative, depth-bounded
//! (`MAX_SEXP_DEPTH = 256`) S-expression reader and [`crate::ingest_alien`]'s
//! lexical scope tracker.
//! Brace-language plugins (JS/TS/Rust/Python/Java/Go/C++) can attach inside
//! [`scan_source_perf`] without refactoring [`crate::error_hygiene`] or
//! [`crate::error_hygiene::StaticCheckConfig`].
//!
//! Detected `.aln` patterns inside a directly self-recursive function or
//! `while`/`for`/`loop` (skipping terminal non-recursive base-case branches,
//! quoted literals, comments, strings, and constant-list `member` checks):
//! - Snoc / growing-prefix list append (`append`, `xa-append-fast`, `list-append`)
//!   whose first argument references a parameter or loop-carried variable.
//! - Growing string concat (`cat`) referencing a parameter/loop-carried variable
//!   inside a recursive-call argument or explicit loop.
//! - Suffix string slice (`sub`) passed directly as a recursive-call argument.
//! - Linear membership scan (`member`, `in-i64-list-p`, `xa-air-rt-in-list-p`)
//!   over a non-constant parameter/loop-carried collection.
//! - Candidate intra-file linear-scan helper call (direct self-recursive helper
//!   taking `>= 2` params, stepping via `(cdr param)`, using equality comparison,
//!   and lacking HAMT/indexed lookup such as `has`/`get`/`vec-ref`/`at`/`fxshr`).
//!
//! Findings carry optional anti-noise context:
//! - `enclosing_fn`: function containing the anti-pattern.
//! - `bound_hint`: syntactic constant cap guard (e.g. `(fx< next-id 60)`) when
//!   found directly enclosing the recursive arm or guarding a `let`-bound flag
//!   checked by that arm. Absence means locally unbounded (verify caller caps).
//! - `fan_in` / `caller_files`: populated via [`attach_graph_context`] so hot
//!   multi-caller functions rank sharply above cold 1-caller helpers.
//!
//! Known Phase 1 limitations (reported honestly rather than guessed):
//! - Mutual recursion is out of scope (direct self-recursion only).
//! - Cross-invocation state accumulation inside a terminal base case (such as
//!   mutating/updating a map entry via `(append prev (list x))` on return) is
//!   not flagged so one-shot base-case appends remain false-positive free.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rulite_sexp::{collect_unquote_exprs, parse_sexps, Sexp};

use crate::error_hygiene::{HygieneFinding, HygieneReport, HygieneRuleKind, RuleCategory};
use crate::ingest_alien::{
    ascii_lower_cow, bind_let_lhs_name, extract_param_names, is_capability_list,
    is_capability_or_arrow_token, split_qualified_cow, LocalScope,
};
use crate::{CodeGraph, EdgeKind, NodeKind};

/// Language family selector for [`RuleCategory::Perf`] detectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PerfLang {
    Alien,
    Other,
}

fn perf_lang_of_path(path: &str) -> PerfLang {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "aln" => PerfLang::Alien,
        // Future brace-language perf plugins register here.
        _ => PerfLang::Other,
    }
}

/// Scans a single source file for [`RuleCategory::Perf`] anti-patterns.
///
/// Reuses language-specific AST parsers with zero external dependencies and
/// emits deterministic findings sorted by `(line, rule, enclosing_fn, snippet)`.
pub fn scan_source_perf(rel_path: &str, src: &str) -> Vec<HygieneFinding> {
    match perf_lang_of_path(rel_path) {
        PerfLang::Alien => scan_alien_perf(rel_path, src),
        PerfLang::Other => Vec::new(),
    }
}

/// Attaches `fan_in` (unique incoming `calls` edges in `graph`) and sorted
/// unique `caller_files` to every [`RuleCategory::Perf`] finding carrying
/// `enclosing_fn`. Runs in `O(V + E + F)`.
pub fn attach_graph_context(report: &mut HygieneReport, graph: &CodeGraph) {
    let mut wanted: BTreeSet<(String, String)> = BTreeSet::new();
    for f in &report.findings {
        if f.category() == RuleCategory::Perf {
            if let Some(fn_name) = f.enclosing_fn.as_deref() {
                wanted.insert((f.path.replace('\\', "/"), fn_name.to_ascii_lowercase()));
            }
        }
    }
    if wanted.is_empty() {
        return;
    }

    let n = graph.node_count();
    let calls_id = EdgeKind::Calls as u32;
    let mut stats: BTreeMap<(String, String), (usize, BTreeSet<String>)> = BTreeMap::new();

    for id in 0..n as u32 {
        if graph.kind_of(id) != NodeKind::Function {
            continue;
        }
        let key = (
            graph.path_of(id).to_string(),
            graph.name_of(id).to_ascii_lowercase(),
        );
        if !wanted.contains(&key) {
            continue;
        }
        let mut fan = 0usize;
        let entry = stats.entry(key).or_insert_with(|| (0, BTreeSet::new()));
        for &(kind_id, src) in graph.incoming(id) {
            if kind_id == calls_id && src != id && (src as usize) < n {
                fan += 1;
                entry.1.insert(graph.path_of(src).to_string());
            }
        }
        if fan > entry.0 {
            entry.0 = fan;
        }
    }

    for f in &mut report.findings {
        if f.category() != RuleCategory::Perf {
            continue;
        }
        let Some(fn_name) = f.enclosing_fn.as_deref() else {
            continue;
        };
        let key = (f.path.replace('\\', "/"), fn_name.to_ascii_lowercase());
        if let Some((fan, files)) = stats.get(&key) {
            f.fan_in = Some(*fan);
            f.caller_files = files.iter().cloned().collect();
        }
    }
}

/// Deterministically ranks findings in `report` so unbounded high-`fan_in`
/// [`RuleCategory::Perf`] sites surface before bounded/cold helpers.
pub fn sort_perf_findings_by_impact(report: &mut HygieneReport) {
    report.findings.sort_by(|a, b| {
        let a_perf = a.category() == RuleCategory::Perf;
        let b_perf = b.category() == RuleCategory::Perf;
        b_perf
            .cmp(&a_perf)
            .then_with(|| a.bound_hint.is_some().cmp(&b.bound_hint.is_some()))
            .then_with(|| b.fan_in.unwrap_or(0).cmp(&a.fan_in.unwrap_or(0)))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule.cmp(&b.rule))
            .then_with(|| a.snippet.cmp(&b.snippet))
    });
}

struct AlienFnDecl<'a, 'b> {
    name: &'a str,
    name_lower: String,
    params_sexp: &'a Sexp<'b>,
    body: &'a [Sexp<'b>],
}

fn extract_fn_name<'a>(head: &'a Sexp<'_>) -> Option<&'a str> {
    let raw = match head {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => text.as_ref(),
        Sexp::List { items, .. } => items.first()?.as_sym()?,
        _ => return None,
    };
    if raw.is_empty() || raw.starts_with(':') {
        return None;
    }
    Some(raw)
}

fn collect_alien_fns<'a, 'b>(forms: &'a [Sexp<'b>], out: &mut Vec<AlienFnDecl<'a, 'b>>) {
    for form in forms {
        let Some(items) = form.as_list() else {
            continue;
        };
        let Some(head) = items.first().and_then(Sexp::as_sym) else {
            continue;
        };
        match ascii_lower_cow(head).as_ref() {
            "module" => collect_alien_fns(&items[2..], out),
            "trait" => {
                if items.len() >= 3 {
                    collect_alien_fns(&items[2..], out);
                }
            }
            "impl" => {
                if items.len() < 2 {
                    continue;
                }
                let has_param_list = items.get(2).and_then(Sexp::as_list).is_some_and(|l| {
                    let h = l.first().and_then(Sexp::as_sym).unwrap_or("");
                    !matches!(
                        ascii_lower_cow(h).as_ref(),
                        "def" | "def-" | "defun" | "defun-local" | ":type"
                    )
                });
                let body_start = if has_param_list { 3 } else { 2 };
                if body_start < items.len() {
                    collect_alien_fns(&items[body_start..], out);
                }
            }
            "def" | "def-" | "defun" | "defun-local" => {
                if items.len() < 3 {
                    continue;
                }
                let Some(name) = extract_fn_name(&items[1]) else {
                    continue;
                };
                let mut idx = 3;
                while idx < items.len() {
                    if items[idx].as_sym() == Some("->") {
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
                if idx < items.len() {
                    out.push(AlienFnDecl {
                        name,
                        name_lower: name.to_ascii_lowercase(),
                        params_sexp: &items[2],
                        body: &items[idx..],
                    });
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct FnQuickFacts {
    is_self_rec: bool,
    has_loop: bool,
    uses_cdr_on_param: bool,
    uses_eq_cmp: bool,
    uses_indexed_lookup: bool,
}

fn is_direct_self_sym(sym: &str, self_fn: &str, locals: &LocalScope) -> bool {
    let (qual, callee_lower) = split_qualified_cow(sym);
    qual.is_none() && callee_lower.as_ref() == self_fn && !locals.contains(callee_lower.as_ref())
}

fn scan_quick_facts(
    sexp: &Sexp<'_>,
    self_fn: &str,
    params: &BTreeSet<String>,
    locals: &mut LocalScope,
    facts: &mut FnQuickFacts,
) {
    match sexp {
        Sexp::Atom { .. } | Sexp::Vector { .. } => {}
        Sexp::Quoted {
            inner,
            is_quasiquote,
            ..
        } => {
            if *is_quasiquote {
                let mut unqs = Vec::new();
                collect_unquote_exprs(inner, &mut unqs);
                for u in unqs {
                    scan_quick_facts(u, self_fn, params, locals, facts);
                }
            }
        }
        Sexp::Unquote { inner, .. } => scan_quick_facts(inner, self_fn, params, locals, facts),
        Sexp::List { items, .. } => {
            let Some(head) = items.first().and_then(Sexp::as_sym) else {
                for it in items {
                    scan_quick_facts(it, self_fn, params, locals, facts);
                }
                return;
            };
            let hl = ascii_lower_cow(head);
            match hl.as_ref() {
                "quote" => {}
                "quasiquote" => {
                    let mut unqs = Vec::new();
                    for it in &items[1..] {
                        collect_unquote_exprs(it, &mut unqs);
                    }
                    for u in unqs {
                        scan_quick_facts(u, self_fn, params, locals, facts);
                    }
                }
                "let" | "par-let" => {
                    let mut pending = Vec::new();
                    if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                        for b in bnds {
                            if let Some(pair) = b.as_list() {
                                if let Some(init) = pair.get(1) {
                                    scan_quick_facts(init, self_fn, params, locals, facts);
                                }
                                bind_let_lhs_name(&pair[0], &mut |n| pending.push(n));
                            }
                        }
                    }
                    let mark = locals.mark();
                    for n in pending {
                        locals.insert(n);
                    }
                    for body in items.iter().skip(2) {
                        scan_quick_facts(body, self_fn, params, locals, facts);
                    }
                    locals.rollback(mark);
                }
                "let*" => {
                    let mark = locals.mark();
                    if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                        for b in bnds {
                            if let Some(pair) = b.as_list() {
                                if let Some(init) = pair.get(1) {
                                    scan_quick_facts(init, self_fn, params, locals, facts);
                                }
                                bind_let_lhs_name(&pair[0], &mut |n| locals.insert(n));
                            }
                        }
                    }
                    for body in items.iter().skip(2) {
                        scan_quick_facts(body, self_fn, params, locals, facts);
                    }
                    locals.rollback(mark);
                }
                "bind" | "mv-let" | "let-mv" => {
                    if let Some(prod) = items.get(2) {
                        scan_quick_facts(prod, self_fn, params, locals, facts);
                    }
                    let mark = locals.mark();
                    if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                        for b in bnds {
                            bind_let_lhs_name(b, &mut |n| locals.insert(n));
                        }
                    }
                    for body in items.iter().skip(3) {
                        scan_quick_facts(body, self_fn, params, locals, facts);
                    }
                    locals.rollback(mark);
                }
                "lambda" => {
                    let mark = locals.mark();
                    if let Some(ps) = items.get(1) {
                        extract_param_names(ps, locals);
                    }
                    for body in items.iter().skip(2) {
                        scan_quick_facts(body, self_fn, params, locals, facts);
                    }
                    locals.rollback(mark);
                }
                "while" | "for" | "loop" => {
                    facts.has_loop = true;
                    for sub in &items[1..] {
                        scan_quick_facts(sub, self_fn, params, locals, facts);
                    }
                }
                "->" | "->>" | "some->" | "some->>" => {
                    if let Some(init) = items.get(1) {
                        scan_quick_facts(init, self_fn, params, locals, facts);
                    }
                    for step in items.iter().skip(2) {
                        if let Some(sym) = step.as_sym() {
                            if is_direct_self_sym(sym, self_fn, locals) {
                                facts.is_self_rec = true;
                            }
                        } else {
                            scan_quick_facts(step, self_fn, params, locals, facts);
                        }
                    }
                }
                "funcall" | "apply" | "spawn" | "pmap" | "pmap-vec" | "pfold" => {
                    if let Some(sym) = items.get(1).and_then(Sexp::as_sym) {
                        if is_direct_self_sym(sym, self_fn, locals) {
                            facts.is_self_rec = true;
                        }
                    }
                    for sub in &items[1..] {
                        scan_quick_facts(sub, self_fn, params, locals, facts);
                    }
                }
                _ => {
                    if is_direct_self_sym(head, self_fn, locals) {
                        facts.is_self_rec = true;
                    }
                    match hl.as_ref() {
                        "cdr" => {
                            if items
                                .get(1)
                                .and_then(Sexp::as_sym)
                                .is_some_and(|s| params.contains(ascii_lower_cow(s).as_ref()))
                            {
                                facts.uses_cdr_on_param = true;
                            }
                        }
                        "equal" | "eq" | "eqv" | "=" => facts.uses_eq_cmp = true,
                        "has" | "get" | "map-get" | "map-get-or" | "vec-ref" | "at" | "fxshr" => {
                            facts.uses_indexed_lookup = true;
                        }
                        _ => {}
                    }
                    for sub in &items[1..] {
                        scan_quick_facts(sub, self_fn, params, locals, facts);
                    }
                }
            }
        }
    }
}

fn expr_has_rec_or_loop(sexp: &Sexp<'_>, self_fn: &str, locals: &mut LocalScope) -> bool {
    let params = BTreeSet::new();
    let mut facts = FnQuickFacts::default();
    scan_quick_facts(sexp, self_fn, &params, locals, &mut facts);
    facts.is_self_rec || facts.has_loop
}

fn is_numeric_const(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

/// Extracts a concise constant upper-bound guard such as `(fx< next-id 60)`
/// from a condition expression (including inside `(and ...)`).
fn extract_bound_guard(cond: &Sexp<'_>) -> Option<String> {
    let items = cond.as_list()?;
    let head = items.first()?.as_sym()?;
    let hl = ascii_lower_cow(head);
    if hl == "and" {
        for sub in &items[1..] {
            if let Some(g) = extract_bound_guard(sub) {
                return Some(g);
            }
        }
        return None;
    }
    if items.len() != 3 {
        return None;
    }
    let lhs = items[1].as_sym()?;
    let rhs = items[2].as_sym()?;
    let is_upper_bound = match hl.as_ref() {
        "fx<" | "<" | "fx<=" | "<=" => !is_numeric_const(lhs) && is_numeric_const(rhs),
        "fx>" | ">" | "fx>=" | ">=" => is_numeric_const(lhs) && !is_numeric_const(rhs),
        _ => false,
    };
    if is_upper_bound {
        Some(format!("({head} {lhs} {rhs})"))
    } else {
        None
    }
}

/// Detects `(if <guard> ... nil)` initializers — including 1-hop propagation
/// through an already-guarded binding (e.g. `(if (pairp ent) (nth 0 ent) nil)`)
/// — so checking `(not (null var))` propagates `<guard>` into the guarded
/// recursive arm (e.g. `CORE-08`).
fn init_guard_hint(init: &Sexp<'_>, guarded_vars: &[(String, String)]) -> Option<String> {
    let items = init.as_list()?;
    let head = items.first()?.as_sym()?;
    if !ascii_lower_cow(head).eq_ignore_ascii_case("if") || items.len() < 4 {
        return None;
    }
    let else_is_nil = items[3]
        .as_sym()
        .is_some_and(|s| s.eq_ignore_ascii_case("nil") || s.eq_ignore_ascii_case("false"));
    if else_is_nil {
        guard_hint_for_cond(&items[1], guarded_vars)
    } else {
        None
    }
}

fn guard_hint_for_cond(cond: &Sexp<'_>, guarded_vars: &[(String, String)]) -> Option<String> {
    if let Some(direct) = extract_bound_guard(cond) {
        return Some(direct);
    }
    if let Some(sym) = cond.as_sym() {
        let lower = ascii_lower_cow(sym);
        return guarded_vars
            .iter()
            .rev()
            .find(|(k, _)| k == lower.as_ref())
            .map(|(_, g)| g.clone());
    }
    let items = cond.as_list()?;
    let head = items.first()?.as_sym()?;
    let hl = ascii_lower_cow(head);
    match hl.as_ref() {
        "pairp" => {
            let var = items.get(1)?.as_sym()?;
            let vl = ascii_lower_cow(var);
            guarded_vars
                .iter()
                .rev()
                .find(|(k, _)| k == vl.as_ref())
                .map(|(_, g)| g.clone())
        }
        "not" => {
            let inner = items.get(1)?.as_list()?;
            let ih = inner.first()?.as_sym()?;
            if ascii_lower_cow(ih) == "null" {
                let var = inner.get(1)?.as_sym()?;
                let vl = ascii_lower_cow(var);
                return guarded_vars
                    .iter()
                    .rev()
                    .find(|(k, _)| k == vl.as_ref())
                    .map(|(_, g)| g.clone());
            }
            None
        }
        "and" => {
            for sub in &items[1..] {
                if let Some(g) = guard_hint_for_cond(sub, guarded_vars) {
                    return Some(g);
                }
            }
            None
        }
        _ => None,
    }
}

fn is_constant_collection_expr(sexp: &Sexp<'_>) -> bool {
    match sexp {
        Sexp::Quoted { .. } | Sexp::Vector { .. } => true,
        Sexp::Atom { is_string, .. } => *is_string,
        Sexp::List { items, .. } => {
            matches!(
                items.first().and_then(Sexp::as_sym).map(ascii_lower_cow),
                Some(ref h) if matches!(h.as_ref(), "quote" | "list")
                    && items.iter().skip(1).all(is_constant_collection_expr)
            )
        }
        Sexp::Unquote { .. } => false,
    }
}

fn expr_refs_any_var(sexp: &Sexp<'_>, vars: &LocalScope) -> bool {
    match sexp {
        Sexp::Atom {
            text,
            is_string: false,
            ..
        } => vars.contains(ascii_lower_cow(text.as_ref()).as_ref()),
        Sexp::List { items, .. } => items.iter().skip(1).any(|it| expr_refs_any_var(it, vars)),
        Sexp::Unquote { inner, .. } => expr_refs_any_var(inner, vars),
        Sexp::Atom {
            is_string: true, ..
        }
        | Sexp::Quoted { .. }
        | Sexp::Vector { .. } => false,
    }
}

fn format_short_snippet(items: &[Sexp<'_>]) -> String {
    let mut out = String::from("(");
    for (idx, it) in items.iter().take(3).enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        match it {
            Sexp::Atom {
                text, is_string, ..
            } => {
                if *is_string {
                    // `rulite_sexp::parse_sexps` interns string literal text as `""`
                    // to avoid heap copies; display a neutral placeholder instead of `""`.
                    if text.is_empty() {
                        out.push_str("\"...\"");
                    } else {
                        out.push('"');
                        for (pushed, ch) in text.chars().enumerate() {
                            if pushed >= 16 {
                                out.push_str("...");
                                break;
                            }
                            out.push(ch);
                        }
                        out.push('"');
                    }
                } else {
                    out.push_str(text.as_ref());
                }
            }
            Sexp::List { items: sub, .. } => {
                if let Some(sh) = sub.first().and_then(Sexp::as_sym) {
                    out.push('(');
                    out.push_str(sh);
                    out.push_str(" ...)");
                } else {
                    out.push_str("(...)");
                }
            }
            Sexp::Quoted { .. } => out.push_str("'..."),
            Sexp::Unquote { .. } => out.push_str(",..."),
            Sexp::Vector { .. } => out.push_str("[...]"),
        }
    }
    if items.len() > 3 {
        out.push_str(" ...");
    }
    out.push(')');
    out
}

fn format_bound_hint(active_guards: &[String]) -> Option<String> {
    active_guards
        .last()
        .map(|g| format!("bounded-hint: guarded by {g}"))
}

#[derive(Clone, Copy)]
struct WalkCtx {
    loop_depth: u8,
    in_self_call_arg: bool,
    in_terminal_branch: bool,
}

struct PerfAnalyzer<'a> {
    rel_path: &'a str,
    self_fn: &'a str,
    self_display: &'a str,
    linear_helpers: &'a BTreeSet<String>,
    locals: LocalScope,
    acc_vars: LocalScope,
    guarded_vars: Vec<(String, String)>,
    active_guards: Vec<String>,
    out: Vec<HygieneFinding>,
}

impl<'a> PerfAnalyzer<'a> {
    fn emit(&mut self, line: u32, items: &[Sexp<'_>], message: String) {
        let bound_hint = format_bound_hint(&self.active_guards);
        let full_msg = match &bound_hint {
            Some(hint) => format!("{message} [{hint}]"),
            None => format!("{message} [unbounded locally — verify caller cap]"),
        };
        self.out.push(HygieneFinding {
            rule: HygieneRuleKind::QuadraticAccumulator,
            path: self.rel_path.to_string(),
            line: line as usize,
            snippet: format_short_snippet(items),
            message: full_msg,
            enclosing_fn: Some(self.self_display.to_string()),
            bound_hint,
            fan_in: None,
            caller_files: Vec::new(),
        });
    }

    fn walk(&mut self, sexp: &Sexp<'_>, ctx: WalkCtx) {
        match sexp {
            Sexp::Atom { .. } | Sexp::Vector { .. } => {}
            Sexp::Quoted {
                inner,
                is_quasiquote,
                ..
            } => {
                if *is_quasiquote {
                    let mut unqs = Vec::new();
                    collect_unquote_exprs(inner, &mut unqs);
                    for u in unqs {
                        self.walk(u, ctx);
                    }
                }
            }
            Sexp::Unquote { inner, .. } => self.walk(inner, ctx),
            Sexp::List {
                items, start_line, ..
            } => {
                if items.is_empty() {
                    return;
                }
                let Some(head) = items[0].as_sym() else {
                    for it in items {
                        self.walk(it, ctx);
                    }
                    return;
                };
                let hl = ascii_lower_cow(head);
                match hl.as_ref() {
                    "quote" => {}
                    "quasiquote" => {
                        let mut unqs = Vec::new();
                        for it in &items[1..] {
                            collect_unquote_exprs(it, &mut unqs);
                        }
                        for u in unqs {
                            self.walk(u, ctx);
                        }
                    }
                    "let" | "par-let" => {
                        let mut pending_locals = Vec::new();
                        let mut pending_acc = Vec::new();
                        let mut pending_guards = Vec::new();
                        if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                            for b in bnds {
                                if let Some(pair) = b.as_list() {
                                    let mut bound_names = Vec::new();
                                    bind_let_lhs_name(&pair[0], &mut |n| bound_names.push(n));
                                    if let Some(init) = pair.get(1) {
                                        self.walk(init, ctx);
                                        if let Some(g) = init_guard_hint(init, &self.guarded_vars) {
                                            for bn in &bound_names {
                                                pending_guards.push((bn.clone(), g.clone()));
                                            }
                                        }
                                        if expr_refs_any_var(init, &self.acc_vars) {
                                            pending_acc.extend(bound_names.iter().cloned());
                                        }
                                    }
                                    pending_locals.extend(bound_names);
                                }
                            }
                        }
                        let lm = self.locals.mark();
                        let am = self.acc_vars.mark();
                        let gm = self.guarded_vars.len();
                        for n in pending_locals {
                            self.locals.insert(n);
                        }
                        for n in pending_acc {
                            self.acc_vars.insert(n);
                        }
                        self.guarded_vars.extend(pending_guards);
                        for body in items.iter().skip(2) {
                            self.walk(body, ctx);
                        }
                        self.guarded_vars.truncate(gm);
                        self.acc_vars.rollback(am);
                        self.locals.rollback(lm);
                    }
                    "let*" => {
                        let lm = self.locals.mark();
                        let am = self.acc_vars.mark();
                        let gm = self.guarded_vars.len();
                        if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                            for b in bnds {
                                if let Some(pair) = b.as_list() {
                                    let mut bound_names = Vec::new();
                                    bind_let_lhs_name(&pair[0], &mut |n| bound_names.push(n));
                                    if let Some(init) = pair.get(1) {
                                        self.walk(init, ctx);
                                        if let Some(g) = init_guard_hint(init, &self.guarded_vars) {
                                            for bn in &bound_names {
                                                self.guarded_vars.push((bn.clone(), g.clone()));
                                            }
                                        }
                                        if expr_refs_any_var(init, &self.acc_vars) {
                                            for bn in &bound_names {
                                                self.acc_vars.insert(bn.clone());
                                            }
                                        }
                                    }
                                    for bn in bound_names {
                                        self.locals.insert(bn);
                                    }
                                }
                            }
                        }
                        for body in items.iter().skip(2) {
                            self.walk(body, ctx);
                        }
                        self.guarded_vars.truncate(gm);
                        self.acc_vars.rollback(am);
                        self.locals.rollback(lm);
                    }
                    "bind" | "mv-let" | "let-mv" => {
                        if let Some(prod) = items.get(2) {
                            self.walk(prod, ctx);
                        }
                        let lm = self.locals.mark();
                        if let Some(bnds) = items.get(1).and_then(Sexp::as_list) {
                            for b in bnds {
                                bind_let_lhs_name(b, &mut |n| self.locals.insert(n));
                            }
                        }
                        for body in items.iter().skip(3) {
                            self.walk(body, ctx);
                        }
                        self.locals.rollback(lm);
                    }
                    "lambda" => {
                        let lm = self.locals.mark();
                        if let Some(ps) = items.get(1) {
                            extract_param_names(ps, &mut self.locals);
                        }
                        for body in items.iter().skip(2) {
                            self.walk(body, ctx);
                        }
                        self.locals.rollback(lm);
                    }
                    "if" => {
                        let guard = items
                            .get(1)
                            .and_then(|c| guard_hint_for_cond(c, &self.guarded_vars));
                        if let Some(cond) = items.get(1) {
                            self.walk(cond, ctx);
                        }
                        if let Some(then_e) = items.get(2) {
                            let is_term = ctx.loop_depth == 0
                                && !ctx.in_self_call_arg
                                && !expr_has_rec_or_loop(then_e, self.self_fn, &mut self.locals);
                            let next = WalkCtx {
                                in_terminal_branch: ctx.in_terminal_branch || is_term,
                                ..ctx
                            };
                            let agm = self.active_guards.len();
                            if let Some(g) = guard {
                                self.active_guards.push(g);
                            }
                            self.walk(then_e, next);
                            self.active_guards.truncate(agm);
                        }
                        if let Some(else_e) = items.get(3) {
                            let is_term = ctx.loop_depth == 0
                                && !ctx.in_self_call_arg
                                && !expr_has_rec_or_loop(else_e, self.self_fn, &mut self.locals);
                            let next = WalkCtx {
                                in_terminal_branch: ctx.in_terminal_branch || is_term,
                                ..ctx
                            };
                            self.walk(else_e, next);
                        }
                    }
                    "when" | "unless" => {
                        let guard = if hl == "when" {
                            items
                                .get(1)
                                .and_then(|c| guard_hint_for_cond(c, &self.guarded_vars))
                        } else {
                            None
                        };
                        if let Some(cond) = items.get(1) {
                            self.walk(cond, ctx);
                        }
                        let agm = self.active_guards.len();
                        if let Some(g) = guard {
                            self.active_guards.push(g);
                        }
                        for body in items.iter().skip(2) {
                            let is_term = ctx.loop_depth == 0
                                && !ctx.in_self_call_arg
                                && !expr_has_rec_or_loop(body, self.self_fn, &mut self.locals);
                            self.walk(
                                body,
                                WalkCtx {
                                    in_terminal_branch: ctx.in_terminal_branch || is_term,
                                    ..ctx
                                },
                            );
                        }
                        self.active_guards.truncate(agm);
                    }
                    "cond" => {
                        for clause in &items[1..] {
                            let Some(citems) = clause.as_list() else {
                                continue;
                            };
                            if citems.is_empty() {
                                continue;
                            }
                            let guard = guard_hint_for_cond(&citems[0], &self.guarded_vars);
                            let branch_has_rec = citems[1..]
                                .iter()
                                .any(|e| expr_has_rec_or_loop(e, self.self_fn, &mut self.locals));
                            // A clause condition runs every iteration unless an earlier catch-all fired;
                            // walk the condition without terminal suppression when not inside a terminal arm.
                            self.walk(&citems[0], ctx);
                            let agm = self.active_guards.len();
                            if let Some(g) = guard {
                                self.active_guards.push(g);
                            }
                            let next = WalkCtx {
                                in_terminal_branch: ctx.in_terminal_branch
                                    || (ctx.loop_depth == 0
                                        && !ctx.in_self_call_arg
                                        && !branch_has_rec),
                                ..ctx
                            };
                            for body in &citems[1..] {
                                self.walk(body, next);
                            }
                            self.active_guards.truncate(agm);
                        }
                    }
                    "case" | "match" | "recv-match" => {
                        let arms_start = if hl == "recv-match" {
                            1
                        } else {
                            if let Some(scrut) = items.get(1) {
                                self.walk(scrut, ctx);
                            }
                            2
                        };
                        for arm in items.iter().skip(arms_start) {
                            let Some(aitems) = arm.as_list() else {
                                continue;
                            };
                            if aitems.is_empty() {
                                continue;
                            }
                            let body_start =
                                if aitems.get(1).and_then(Sexp::as_sym) == Some(":when") {
                                    3
                                } else {
                                    1
                                };
                            let arm_has_rec = aitems
                                .iter()
                                .skip(body_start)
                                .any(|e| expr_has_rec_or_loop(e, self.self_fn, &mut self.locals));
                            let next = WalkCtx {
                                in_terminal_branch: ctx.in_terminal_branch
                                    || (ctx.loop_depth == 0
                                        && !ctx.in_self_call_arg
                                        && !arm_has_rec),
                                ..ctx
                            };
                            for body in aitems.iter().skip(body_start) {
                                self.walk(body, next);
                            }
                        }
                    }
                    "while" | "for" | "loop" => {
                        let next = WalkCtx {
                            loop_depth: ctx.loop_depth.saturating_add(1),
                            in_terminal_branch: false,
                            in_self_call_arg: false,
                        };
                        for sub in &items[1..] {
                            self.walk(sub, next);
                        }
                    }
                    _ => {
                        let is_self_call = is_direct_self_sym(head, self.self_fn, &self.locals);
                        let active = !ctx.in_terminal_branch;
                        if active {
                            match hl.as_ref() {
                                "append" | "xa-append-fast" | "list-append" => {
                                    if items
                                        .get(1)
                                        .is_some_and(|a0| expr_refs_any_var(a0, &self.acc_vars))
                                    {
                                        self.emit(
                                            *start_line,
                                            items,
                                            format!(
                                                "potential quadratic list append `{head}` inside `{}` (prefer `cons`/`xa-rev-prepend` + single `reverse`)",
                                                self.self_display
                                            ),
                                        );
                                    }
                                }
                                "cat" => {
                                    if (ctx.in_self_call_arg || ctx.loop_depth > 0)
                                        && items
                                            .iter()
                                            .skip(1)
                                            .any(|a| expr_refs_any_var(a, &self.acc_vars))
                                    {
                                        self.emit(
                                            *start_line,
                                            items,
                                            format!(
                                                "potential quadratic string concat `cat` inside `{}` (prefer `strbuf-push-byte!` / `strbuf-push-slice!` / `strbuf-push-str!`)",
                                                self.self_display
                                            ),
                                        );
                                    }
                                }
                                "sub" => {
                                    if ctx.in_self_call_arg
                                        && items
                                            .get(1)
                                            .is_some_and(|a0| expr_refs_any_var(a0, &self.acc_vars))
                                    {
                                        self.emit(
                                            *start_line,
                                            items,
                                            format!(
                                                "potential quadratic slice copy `sub` fed to recursive call in `{}` (prefer index cursor instead of suffix slicing)",
                                                self.self_display
                                            ),
                                        );
                                    }
                                }
                                "member" | "in-i64-list-p" | "xa-air-rt-in-list-p" => {
                                    if !is_self_call {
                                        if let Some(haystack) = items.get(2) {
                                            if !is_constant_collection_expr(haystack)
                                                && expr_refs_any_var(haystack, &self.acc_vars)
                                            {
                                                self.emit(
                                                    *start_line,
                                                    items,
                                                    format!(
                                                        "potential quadratic linear membership `{head}` inside `{}` (prefer HAMT `map` + `has`)",
                                                        self.self_display
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                                _ => {
                                    let (qual, callee_lower) = split_qualified_cow(head);
                                    if qual.is_none()
                                        && callee_lower.as_ref() != self.self_fn
                                        && !self.locals.contains(callee_lower.as_ref())
                                        && self.linear_helpers.contains(callee_lower.as_ref())
                                        && !items.iter().skip(1).any(is_constant_collection_expr)
                                        && items
                                            .iter()
                                            .skip(1)
                                            .any(|a| expr_refs_any_var(a, &self.acc_vars))
                                    {
                                        self.emit(
                                            *start_line,
                                            items,
                                            format!(
                                                "candidate intra-file linear-scan helper `{head}` inside `{}` (verify collection bound or index once)",
                                                self.self_display
                                            ),
                                        );
                                    }
                                }
                            }
                        }

                        // Sub-expressions inside `cat`/`append`/`cons` (e.g. 1-char `sub` in
                        // `CORE-06`, or fixed 2-byte hex pair `(cons (cat (bytes-byte hc) ...) acc)`
                        // in `lakehouse.aln`) are not growing recursive-arg accumulators.
                        let arg_ctx = if is_self_call {
                            WalkCtx {
                                in_self_call_arg: true,
                                in_terminal_branch: false,
                                ..ctx
                            }
                        } else if matches!(
                            hl.as_ref(),
                            "cat" | "append" | "xa-append-fast" | "list-append" | "cons"
                        ) {
                            WalkCtx {
                                in_self_call_arg: false,
                                ..ctx
                            }
                        } else {
                            ctx
                        };
                        for arg in &items[1..] {
                            self.walk(arg, arg_ctx);
                        }
                    }
                }
            }
        }
    }
}

fn scan_alien_perf(rel_path: &str, src: &str) -> Vec<HygieneFinding> {
    let forms = parse_sexps(src);
    let mut fns = Vec::new();
    collect_alien_fns(&forms, &mut fns);
    if fns.is_empty() {
        return Vec::new();
    }

    // Pass 1: discover directly self-recursive / looping functions and
    // candidate intra-file linear-scan helpers.
    let mut linear_helpers: BTreeSet<String> = BTreeSet::new();
    let mut active_fns: Vec<(usize, BTreeSet<String>)> = Vec::new();

    for (idx, decl) in fns.iter().enumerate() {
        let mut param_scope = LocalScope::default();
        extract_param_names(decl.params_sexp, &mut param_scope);
        let param_set: BTreeSet<String> = param_scope.keys().cloned().collect();
        let mut facts = FnQuickFacts::default();
        for body_expr in decl.body {
            scan_quick_facts(
                body_expr,
                &decl.name_lower,
                &param_set,
                &mut param_scope,
                &mut facts,
            );
        }
        if facts.is_self_rec
            && param_set.len() >= 2
            && facts.uses_cdr_on_param
            && facts.uses_eq_cmp
            && !facts.uses_indexed_lookup
        {
            linear_helpers.insert(decl.name_lower.clone());
        }
        if facts.is_self_rec || facts.has_loop {
            active_fns.push((idx, param_set));
        }
    }

    // Pass 2: analyze only recursive/looping functions.
    let mut findings = Vec::new();
    for (idx, param_set) in active_fns {
        let decl = &fns[idx];
        let mut locals = LocalScope::default();
        let mut acc_vars = LocalScope::default();
        for p in &param_set {
            locals.insert(p.clone());
            acc_vars.insert(p.clone());
        }
        let mut analyzer = PerfAnalyzer {
            rel_path,
            self_fn: &decl.name_lower,
            self_display: decl.name,
            linear_helpers: &linear_helpers,
            locals,
            acc_vars,
            guarded_vars: Vec::new(),
            active_guards: Vec::new(),
            out: Vec::new(),
        };
        let init_ctx = WalkCtx {
            loop_depth: 0,
            in_self_call_arg: false,
            in_terminal_branch: false,
        };
        for expr in decl.body {
            analyzer.walk(expr, init_ctx);
        }
        findings.extend(analyzer.out);
    }

    findings.sort_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then_with(|| a.enclosing_fn.cmp(&b.enclosing_fn))
            .then_with(|| a.snippet.cmp(&b.snippet))
    });
    findings
}
