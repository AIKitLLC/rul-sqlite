//! TypeScript / JavaScript / TSX AST frontend for [`CodeGraph`] — Tier 1
//! structural AST powered by [`oxc_parser`] (pure Rust, zero C FFI, compiles
//! cleanly to `wasm32-unknown-unknown`).
//!
//! Replaces the earlier line-based brace scanner with a real error-recovering
//! ECMAScript/TypeScript AST so multi-line Prettier arrow functions,
//! multi-line imports/re-exports, class methods, TSX components, generics,
//! and strings/templates/comments containing `{`/`}` or keywords are parsed
//! with zero false positives and exact 1-based declaration line numbers.
//!
//! Walks `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`
//! files (skipping `node_modules/`, `dist/`, `build/`, `.next/`,
//! `coverage/`, `target/`, hidden dirs, and `.d.ts` declaration stubs),
//! extracts nodes, edges, and embedding tokens into the same
//! `BTreeMap<NodeKey, RawNode>` + pending-edges representation the Rust
//! frontend uses, and hands off to [`crate::assemble_graph`].

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentExpression, AssignmentTarget, AssignmentTargetProperty,
    BindingPattern, CallExpression, CatchClause, CatchParameter, ChainElement, Class,
    ConditionalExpression, Declaration, DoWhileStatement, ExportAllDeclaration,
    ExportDefaultDeclaration, ExportDefaultDeclarationKind, ExportFromDeclaration,
    ExportNamedDeclaration, Expression, ForInStatement, ForOfStatement, ForStatement,
    FormalParameterKind, FormalParameters, Function, FunctionBody, IfStatement, ImportDeclaration,
    ImportDeclarationSpecifier, JSXElementName, JSXOpeningElement, LogicalExpression,
    MethodDefinition, NewExpression, ObjectPropertyKind, PropertyDefinition, Statement,
    SwitchStatement, TSEnumDeclaration, TSInterfaceDeclaration, TSTypeAliasDeclaration, TSTypeName,
    VariableDeclaration, VariableDeclarator, WhileStatement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::LogicalOperator;
use oxc_syntax::scope::{ScopeFlags, ScopeId};

use crate::lexical::{Binding, Lexical};
use crate::{
    assemble_graph_from_parts, assemble_graph_with_resolution, embed_tokens_into, tokenize,
    CallTarget, CodeGraph, EdgeKind, FnComplexity, NodeKey, NodeKind, RawNode, ResolvedCall,
    UnitNode, EMBED_DIM,
};

const MAX_NODE_SLICE_BYTES: usize = 8 * 1024;

const TS_EXTS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    "target",
    ".next",
    "coverage",
    ".wrangler",
];

fn collect_ts_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with('.') {
                continue;
            }
            let ft = entry.file_type()?;
            if ft.is_dir() {
                if !SKIP_DIRS.contains(&name_s.as_ref()) {
                    stack.push(path);
                }
            } else if ft.is_file() {
                if name_s.ends_with(".d.ts")
                    || name_s.ends_with(".d.mts")
                    || name_s.ends_with(".d.cts")
                {
                    continue;
                }
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if TS_EXTS.contains(&ext) {
                        files.push(path);
                    }
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Precomputed byte offsets of the start of each 1-based line in a source file.
struct LineIndex {
    starts: Vec<u32>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let mut starts = Vec::with_capacity(source.len() / 32 + 1);
        starts.push(0);
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                starts.push((i + 1) as u32);
            }
        }
        Self { starts }
    }

    /// 1-based line number containing byte offset `offset`.
    fn line_at(&self, offset: u32) -> u32 {
        match self.starts.binary_search(&offset) {
            Ok(idx) => (idx + 1) as u32,
            Err(idx) => idx.max(1) as u32,
        }
    }
}

fn unwrap_expr<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(t) => expr = &t.expression,
            Expression::TSSatisfiesExpression(t) => expr = &t.expression,
            Expression::TSTypeAssertion(t) => expr = &t.expression,
            Expression::TSNonNullExpression(t) => expr = &t.expression,
            Expression::TSInstantiationExpression(t) => expr = &t.expression,
            _ => return expr,
        }
    }
}

fn callee_name(expr: &Expression<'_>) -> Option<String> {
    match unwrap_expr(expr) {
        Expression::Identifier(id) => Some(id.name.to_string()),
        Expression::StaticMemberExpression(m) => Some(m.property.name.to_string()),
        Expression::PrivateFieldExpression(m) => Some(m.field.name.to_string()),
        Expression::ChainExpression(c) => match &c.expression {
            oxc_ast::ast::ChainElement::CallExpression(call) => callee_name(&call.callee),
            oxc_ast::ast::ChainElement::StaticMemberExpression(m) => {
                Some(m.property.name.to_string())
            }
            oxc_ast::ast::ChainElement::PrivateFieldExpression(m) => Some(m.field.name.to_string()),
            _ => None,
        },
        _ => None,
    }
}

fn resolved_call_from_object(obj: &Expression<'_>, method: String) -> ResolvedCall {
    match unwrap_expr(obj) {
        Expression::ThisExpression(_) | Expression::Super(_) => ResolvedCall {
            name: method,
            qualifier: None,
            same_file_only: false,
            same_scope_only: true,
            is_other_receiver: false,
            target: if matches!(unwrap_expr(obj), Expression::Super(_)) {
                CallTarget::Ancestor
            } else {
                CallTarget::Any
            },
        },
        Expression::Identifier(id) if id.name.chars().next().is_some_and(char::is_uppercase) => {
            ResolvedCall {
                name: method,
                qualifier: Some(id.name.to_string()),
                same_file_only: false,
                same_scope_only: false,
                is_other_receiver: true,
                target: CallTarget::Any,
            }
        }
        _ => ResolvedCall {
            name: method,
            qualifier: None,
            same_file_only: false,
            same_scope_only: false,
            is_other_receiver: true,
            target: CallTarget::Any,
        },
    }
}

/// Objects of the runtime: their members are never declared in the repo.
const JS_GLOBALS: &[&str] = &[
    "Array",
    "Atomics",
    "BigInt",
    "Boolean",
    "Buffer",
    "Date",
    "Error",
    "Function",
    "Intl",
    "JSON",
    "Map",
    "Math",
    "Number",
    "Object",
    "Promise",
    "Proxy",
    "Reflect",
    "RegExp",
    "Set",
    "String",
    "Symbol",
    "WeakMap",
    "WeakSet",
    "console",
    "crypto",
    "document",
    "global",
    "globalThis",
    "localStorage",
    "navigator",
    "performance",
    "process",
    "sessionStorage",
    "window",
];

/// The file named by `require('..')` or `await import('..')`.
fn loaded_module<'e>(expr: &'e Expression<'_>) -> Option<&'e str> {
    let source = match unwrap_expr(expr) {
        Expression::AwaitExpression(a) => return loaded_module(&a.argument),
        Expression::ImportExpression(i) => &i.source,
        Expression::CallExpression(c) if callee_name(&c.callee).as_deref() == Some("require") => {
            c.arguments.first()?.as_expression()?
        }
        _ => return None,
    };
    match source {
        Expression::StringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

/// `api` in `./lib/api.js`.
fn file_stem(path: &str) -> &str {
    let file = path.rsplit('/').next().unwrap_or(path);
    TS_EXTS
        .iter()
        .find_map(|ext| file.strip_suffix(ext)?.strip_suffix('.'))
        .unwrap_or(file)
}

/// `api` in `api.v1.user`.
fn root_object<'a>(expr: &'a Expression<'a>) -> &'a Expression<'a> {
    match unwrap_expr(expr) {
        Expression::StaticMemberExpression(m) => root_object(&m.object),
        root => root,
    }
}

fn callee_resolved_call(expr: &Expression<'_>) -> Option<ResolvedCall> {
    match unwrap_expr(expr) {
        Expression::Identifier(id) => Some(ResolvedCall {
            name: id.name.to_string(),
            qualifier: None,
            same_file_only: false,
            same_scope_only: false,
            is_other_receiver: false,
            target: CallTarget::Bare,
        }),
        Expression::StaticMemberExpression(m) => Some(resolved_call_from_object(
            &m.object,
            m.property.name.to_string(),
        )),
        Expression::PrivateFieldExpression(m) => Some(resolved_call_from_object(
            &m.object,
            m.field.name.to_string(),
        )),
        Expression::ChainExpression(c) => match &c.expression {
            oxc_ast::ast::ChainElement::CallExpression(call) => callee_resolved_call(&call.callee),
            oxc_ast::ast::ChainElement::StaticMemberExpression(m) => Some(
                resolved_call_from_object(&m.object, m.property.name.to_string()),
            ),
            oxc_ast::ast::ChainElement::PrivateFieldExpression(m) => Some(
                resolved_call_from_object(&m.object, m.field.name.to_string()),
            ),
            _ => None,
        },
        _ => None,
    }
}

fn ts_type_name_leaf(name: &TSTypeName<'_>) -> Option<String> {
    match name {
        TSTypeName::IdentifierReference(id) => Some(id.name.to_string()),
        TSTypeName::QualifiedName(q) => Some(q.right.name.to_string()),
        TSTypeName::ThisExpression(_) => None,
    }
}

fn bounded_slice(source: &str, span: Span) -> &str {
    let start = (span.start as usize).min(source.len());
    let mut end = (span.end as usize)
        .min(source.len())
        .min(start.saturating_add(MAX_NODE_SLICE_BYTES));
    while end > start && !source.is_char_boundary(end) {
        end -= 1;
    }
    if start >= end {
        ""
    } else {
        &source[start..end]
    }
}

fn ident_after_kw_fallback(line: &str, kw: &str) -> Option<String> {
    let mut prev_ok = true;
    let bytes = line.as_bytes();
    let kbytes = kw.as_bytes();
    for i in 0..bytes.len() {
        let b = bytes[i];
        let is_id = b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
        if prev_ok && bytes[i..].starts_with(kbytes) {
            let after = i + kbytes.len();
            if after < bytes.len() && bytes[after].is_ascii_whitespace() {
                let rest = line[after..].trim_start();
                let ident: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                    .collect();
                if !ident.is_empty()
                    && ident
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
                {
                    return Some(ident);
                }
            }
        }
        prev_ok = !is_id;
    }
    None
}

/// Lightweight fallback invoked ONLY when `oxc_parser` reports `panicked == true`
/// on a file with unrecoverable syntax errors (e.g. a file currently being edited).
fn recover_declarations_on_panicked_file(
    rel: &str,
    source: &str,
    raw: &mut BTreeMap<NodeKey, RawNode>,
) {
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
            continue;
        }
        let decl = ident_after_kw_fallback(trimmed, "function")
            .map(|name| (NodeKind::Function, name))
            .or_else(|| {
                ident_after_kw_fallback(trimmed, "class")
                    .or_else(|| ident_after_kw_fallback(trimmed, "interface"))
                    .or_else(|| ident_after_kw_fallback(trimmed, "enum"))
                    .map(|name| (NodeKind::Type, name))
            });
        if let Some((kind, name)) = decl {
            let key = (rel.to_string(), kind, name.clone(), String::new());
            let entry = raw.entry(key).or_insert_with(|| RawNode {
                tokens: Vec::new(),
                line: 0,
                complexity: FnComplexity::default(),
            });
            if entry.line == 0 {
                entry.line = (idx + 1) as u32;
            }
            entry.tokens.extend(tokenize(&name));
        }
    }
}

struct TsFnTracker {
    key: NodeKey,
    expr_span: Span,
    loc: u32,
    cyclomatic: u16,
    cognitive: u16,
    max_loop_depth: u8,
    loop_depth: u8,
    nesting: u16,
    else_if_next: bool,
    last_logic_op: Option<LogicalOperator>,
}

struct TsFileVisitor<'s, 'g> {
    rel: &'s str,
    source: &'s str,
    lines: LineIndex,
    file_key: NodeKey,
    /// Map from `attached_to` token byte offset -> leading comment slices.
    leading_comments: HashMap<u32, Vec<&'s str>>,
    /// Byte offset of the enclosing `export ...` / `const ...` statement so
    /// leading JSDoc comments attached to `export` still flow to the inner node.
    outer_stmt_start: Option<u32>,
    /// Active enclosing function stack (innermost last).
    fn_stack: Vec<NodeKey>,
    /// Active enclosing class/object scope stack (innermost last).
    scope_stack: Vec<String>,
    /// Active function complexity stack (innermost last).
    complexity_stack: Vec<TsFnTracker>,
    raw: &'g mut BTreeMap<NodeKey, RawNode>,
    pending_calls: &'g mut Vec<(NodeKey, ResolvedCall)>,
    pending_imports: &'g mut Vec<(NodeKey, String)>,
    pending_export_all: &'g mut Vec<(NodeKey, String)>,
    pending_extends: &'g mut Vec<(NodeKey, String)>,
    pending_news: &'g mut Vec<(NodeKey, String)>,
    /// What bare names stand for, scope by scope.
    lexical: Lexical,
    /// Names that stand for a file of this repo: `import * as api from './api'`.
    repo_modules: HashSet<String>,
}

impl<'s, 'g> TsFileVisitor<'s, 'g> {
    fn register_node(&mut self, key: NodeKey, decl_offset: u32, body_span: Span) {
        let line_no = self.lines.line_at(decl_offset);
        let entry = self.raw.entry(key.clone()).or_insert_with(|| RawNode {
            tokens: Vec::new(),
            line: 0,
            complexity: FnComplexity::default(),
        });
        if entry.line == 0 {
            entry.line = line_no;
        }
        entry.tokens.extend(tokenize(&key.2));

        // Attach leading comments bound either to this declaration directly or
        // to its enclosing `export` / `const` statement.
        for off in [
            Some(decl_offset),
            Some(body_span.start),
            self.outer_stmt_start,
        ]
        .into_iter()
        .flatten()
        {
            if let Some(comments) = self.leading_comments.remove(&off) {
                for c in comments {
                    entry.tokens.extend(tokenize(c));
                }
            }
        }

        let snippet = bounded_slice(self.source, body_span);
        if !snippet.is_empty() {
            entry.tokens.extend(tokenize(snippet));
        }
    }

    /// What the member `name` of `object` stands for; `None` if it is a package's export,
    /// which is looked up like any imported name.
    fn member_binding(&self, object: &Expression<'_>, name: &str) -> Option<Binding> {
        let root = root_object(object);
        let mut in_repo = false;
        let mut object_name = "";
        if let Expression::Identifier(id) = root {
            if JS_GLOBALS.contains(&id.name.as_str()) {
                return Some(Binding::Global);
            }
            in_repo = self.repo_modules.contains(id.name.as_str());
            if std::ptr::eq(root, unwrap_expr(object)) {
                object_name = id.name.as_str();
            }
        } else if let Some(module) = loaded_module(root) {
            if !module.starts_with('.') {
                return None;
            }
            in_repo = true;
            object_name = file_stem(module);
        } else if matches!(unwrap_expr(object), Expression::ThisExpression(_)) {
            let own = self.fn_stack.last().map(|k| &k.3).filter(|s| !s.is_empty());
            if let Some(scope) = own.or(self.scope_stack.last()) {
                let (scope, name) = (scope.clone(), name.to_string());
                return Some(Binding::OwnMethod { scope, name });
            }
        }
        Some(Binding::Member {
            object: object_name.to_string(),
            name: name.to_string(),
            in_repo,
        })
    }

    /// What a variable initialised with `init` stands for when it is called.
    fn value_binding(&self, init: &Expression<'_>) -> Option<Binding> {
        match unwrap_expr(init) {
            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => {
                Some(Binding::Function(String::new()))
            }
            Expression::StaticMemberExpression(m) => {
                self.member_binding(&m.object, &m.property.name)
            }
            Expression::PrivateFieldExpression(m) => self.member_binding(&m.object, &m.field.name),
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::StaticMemberExpression(m) => {
                    self.member_binding(&m.object, &m.property.name)
                }
                _ => Some(Binding::Opaque),
            },
            // `this.step.bind(this)`
            Expression::CallExpression(c) => match unwrap_expr(&c.callee) {
                Expression::StaticMemberExpression(m) if m.property.name == "bind" => {
                    match unwrap_expr(&m.object) {
                        Expression::StaticMemberExpression(_) => self.value_binding(&m.object),
                        _ => Some(Binding::Opaque),
                    }
                }
                _ => Some(Binding::Opaque),
            },
            _ => Some(Binding::Opaque),
        }
    }

    /// Bind a declared name. What a module-level name holds is not tracked, except for
    /// members of objects.
    fn bind(&mut self, name: &str, binding: Binding, is_var: bool) {
        let is_value = matches!(binding, Binding::Opaque | Binding::Function(_));
        if self.lexical.depth() == 1 && is_value {
            return;
        }
        if is_var && self.lexical.in_fn() {
            self.lexical.bind_in_fn(name, binding);
        } else {
            self.lexical.bind(name, binding);
        }
    }

    fn bind_opaque(&mut self, pattern: &BindingPattern<'_>, is_var: bool) {
        for id in pattern.get_binding_identifiers() {
            self.bind(&id.name, Binding::Opaque, is_var);
        }
    }

    fn bind_declarator(&mut self, it: &VariableDeclarator<'_>, is_var: bool) {
        match (&it.id, &it.init) {
            (BindingPattern::BindingIdentifier(id), Some(init)) => {
                if loaded_module(init).is_some_and(|m| m.starts_with('.')) {
                    self.repo_modules.insert(id.name.to_string());
                }
                if let Some(binding) = self.value_binding(init) {
                    self.bind(&id.name, binding, is_var);
                }
            }
            (BindingPattern::ObjectPattern(p), Some(init)) => {
                for prop in &p.properties {
                    let target = match &prop.value {
                        BindingPattern::AssignmentPattern(a) => &a.left,
                        value => value,
                    };
                    let key = prop.key.static_name();
                    match (target, key.as_ref().and_then(|k| k.as_str())) {
                        (BindingPattern::BindingIdentifier(id), Some(key)) => {
                            if let Some(binding) = self.member_binding(init, key) {
                                self.bind(&id.name, binding, is_var);
                            }
                        }
                        _ => self.bind_opaque(target, is_var),
                    }
                }
                if let Some(rest) = &p.rest {
                    self.bind_opaque(&rest.argument, is_var);
                }
            }
            (pattern, _) => self.bind_opaque(pattern, is_var),
        }
    }

    /// Walk a function whose parameters are not walked: calls in their defaults are not
    /// recorded, but the names still belong to the body.
    fn walk_body<'a>(&mut self, params: &FormalParameters<'a>, body: &FunctionBody<'a>)
    where
        Self: Visit<'a>,
    {
        self.lexical.enter(self.pending_calls.len(), true);
        self.bind_params(params);
        walk::walk_function_body(self, body);
        self.lexical.leave(self.pending_calls.len());
    }

    fn bind_params(&mut self, params: &FormalParameters<'_>) {
        for param in &params.items {
            self.bind_opaque(&param.pattern, false);
        }
        if let Some(rest) = &params.rest {
            self.bind_opaque(&rest.rest.argument, false);
        }
    }

    fn current_caller(&self) -> Option<NodeKey> {
        self.fn_stack.last().cloned()
    }

    fn push_fn_complexity(
        &mut self,
        key: NodeKey,
        decl_offset: u32,
        body_span: Span,
        expr_span: Span,
    ) {
        let start_line = self.lines.line_at(decl_offset);
        let end_off = body_span.end.saturating_sub(1).max(decl_offset);
        let end_line = self.lines.line_at(end_off);
        let loc = end_line.saturating_sub(start_line) + 1;
        self.complexity_stack.push(TsFnTracker {
            key,
            expr_span,
            loc,
            cyclomatic: 1,
            cognitive: 0,
            max_loop_depth: 0,
            loop_depth: 0,
            nesting: 0,
            else_if_next: false,
            last_logic_op: None,
        });
    }

    fn pop_fn_complexity(&mut self) {
        if let Some(t) = self.complexity_stack.pop() {
            if let Some(entry) = self.raw.get_mut(&t.key) {
                if entry.complexity.loc == 0 {
                    entry.complexity = FnComplexity {
                        cyclomatic: t.cyclomatic,
                        cognitive: t.cognitive,
                        max_loop_depth: t.max_loop_depth,
                        loc: t.loc,
                    };
                }
            }
        }
    }

    fn record_loop_enter(&mut self) {
        if let Some(t) = self.complexity_stack.last_mut() {
            t.cyclomatic = t.cyclomatic.saturating_add(1);
            t.cognitive = t.cognitive.saturating_add(1 + t.nesting);
            t.loop_depth = t.loop_depth.saturating_add(1);
            t.max_loop_depth = t.max_loop_depth.max(t.loop_depth);
            t.nesting = t.nesting.saturating_add(1);
            t.last_logic_op = None;
        }
    }

    fn record_loop_exit(&mut self) {
        if let Some(t) = self.complexity_stack.last_mut() {
            t.nesting = t.nesting.saturating_sub(1);
            t.loop_depth = t.loop_depth.saturating_sub(1);
            t.last_logic_op = None;
        }
    }
}

impl<'a, 's, 'g> Visit<'a> for TsFileVisitor<'s, 'g> {
    fn enter_scope(&mut self, flags: ScopeFlags, _: &Cell<Option<ScopeId>>) {
        self.lexical
            .enter(self.pending_calls.len(), flags.is_function());
    }

    fn leave_scope(&mut self) {
        self.lexical.leave(self.pending_calls.len());
    }

    fn visit_formal_parameters(&mut self, it: &FormalParameters<'a>) {
        // The parameters of a function type bind nothing.
        if it.kind != FormalParameterKind::Signature {
            self.bind_params(it);
        }
        walk::walk_formal_parameters(self, it);
    }

    fn visit_catch_parameter(&mut self, it: &CatchParameter<'a>) {
        self.bind_opaque(&it.pattern, false);
        walk::walk_catch_parameter(self, it);
    }

    /// `({ save } = api)`
    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let AssignmentTarget::ObjectAssignmentTarget(target) = &it.left {
            for prop in &target.properties {
                if let AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) = prop {
                    let name = &p.binding.name;
                    if let Some(binding) = self.member_binding(&it.right, name) {
                        self.lexical.assign(name, binding);
                    }
                }
            }
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        let prev = self.outer_stmt_start;
        self.outer_stmt_start = Some(it.span().start);
        walk::walk_statement(self, it);
        self.outer_stmt_start = prev;
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        let prev = self.outer_stmt_start;
        self.outer_stmt_start = Some(it.span.start);
        walk::walk_export_named_declaration(self, it);
        self.outer_stmt_start = prev;
    }

    fn visit_export_default_declaration(&mut self, it: &ExportDefaultDeclaration<'a>) {
        let prev = self.outer_stmt_start;
        self.outer_stmt_start = Some(it.span.start);
        match &it.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) if f.id.is_none() => {
                let key = (
                    self.rel.to_string(),
                    NodeKind::Function,
                    "default".to_string(),
                    String::new(),
                );
                self.register_node(key.clone(), f.span.start, f.span);
                self.fn_stack.push(key.clone());
                if f.body.is_some() {
                    self.push_fn_complexity(key, f.span.start, f.span, f.span);
                    walk::walk_function(self, f, ScopeFlags::Function);
                    self.pop_fn_complexity();
                } else {
                    walk::walk_function(self, f, ScopeFlags::Function);
                }
                self.fn_stack.pop();
                self.outer_stmt_start = prev;
                return;
            }
            ExportDefaultDeclarationKind::ClassDeclaration(c) if c.id.is_none() => {
                let key = (
                    self.rel.to_string(),
                    NodeKind::Type,
                    "default".to_string(),
                    String::new(),
                );
                self.register_node(key.clone(), c.span.start, c.span);
                if let Some(heritage) = &c.heritage {
                    if let Some(parent) = callee_name(&heritage.expression) {
                        self.pending_extends.push((key.clone(), parent));
                    }
                }
                for imp in &c.implements {
                    if let Some(parent) = ts_type_name_leaf(&imp.expression) {
                        self.pending_extends.push((key.clone(), parent));
                    }
                }
                self.scope_stack.push("default".to_string());
                walk::walk_class_body(self, &c.body);
                self.scope_stack.pop();
                self.outer_stmt_start = prev;
                return;
            }
            _ => {
                if let Some(expr) = it.declaration.as_expression() {
                    let unwrapped = unwrap_expr(expr);
                    match unwrapped {
                        Expression::ArrowFunctionExpression(arrow) => {
                            let key = (
                                self.rel.to_string(),
                                NodeKind::Function,
                                "default".to_string(),
                                String::new(),
                            );
                            self.register_node(key.clone(), arrow.span.start, it.span);
                            self.fn_stack.push(key.clone());
                            self.push_fn_complexity(key, arrow.span.start, it.span, arrow.span);
                            walk::walk_expression(self, expr);
                            self.pop_fn_complexity();
                            self.fn_stack.pop();
                            self.outer_stmt_start = prev;
                            return;
                        }
                        Expression::FunctionExpression(f) if f.id.is_none() => {
                            let key = (
                                self.rel.to_string(),
                                NodeKind::Function,
                                "default".to_string(),
                                String::new(),
                            );
                            self.register_node(key.clone(), f.span.start, it.span);
                            self.fn_stack.push(key.clone());
                            if let Some(body) = &f.body {
                                self.push_fn_complexity(key, f.span.start, it.span, f.span);
                                self.walk_body(&f.params, body);
                                self.pop_fn_complexity();
                            }
                            self.fn_stack.pop();
                            self.outer_stmt_start = prev;
                            return;
                        }
                        _ => {}
                    }
                }
            }
        }
        walk::walk_export_default_declaration(self, it);
        self.outer_stmt_start = prev;
    }

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        if let Some(specifiers) = &it.specifiers {
            for spec in specifiers {
                let name = match spec {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => s.imported.name().to_string(),
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                        s.local.name.to_string()
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                        s.local.name.to_string()
                    }
                };
                if !name.is_empty() {
                    self.pending_imports.push((self.file_key.clone(), name));
                }
                if it.source.value.starts_with('.') {
                    self.repo_modules.insert(spec.local().name.to_string());
                }
            }
        }
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        for spec in &it.specifiers {
            let name = spec.local.name().to_string();
            if !name.is_empty() {
                self.pending_imports.push((self.file_key.clone(), name));
            }
        }
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        if let Some(spec) = it.source.value.as_str() {
            if !spec.is_empty() {
                self.pending_export_all
                    .push((self.file_key.clone(), spec.to_string()));
            }
        }
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        let prev = self.outer_stmt_start;
        if prev.is_none() {
            self.outer_stmt_start = Some(it.span.start);
        }
        for declarator in &it.declarations {
            self.bind_declarator(declarator, it.kind.is_var());
        }
        walk::walk_variable_declaration(self, it);
        self.outer_stmt_start = prev;
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(ident) = &it.id {
            if let Some(init) = &it.init {
                let unwrapped = unwrap_expr(init);
                match unwrapped {
                    Expression::ArrowFunctionExpression(arrow) => {
                        let key = (
                            self.rel.to_string(),
                            NodeKind::Function,
                            ident.name.to_string(),
                            String::new(),
                        );
                        self.register_node(key.clone(), ident.span.start, it.span);
                        self.fn_stack.push(key.clone());
                        self.push_fn_complexity(key, ident.span.start, it.span, arrow.span);
                        walk::walk_expression(self, init);
                        self.pop_fn_complexity();
                        self.fn_stack.pop();
                        return;
                    }
                    Expression::FunctionExpression(f) => {
                        let key = (
                            self.rel.to_string(),
                            NodeKind::Function,
                            ident.name.to_string(),
                            String::new(),
                        );
                        self.register_node(key.clone(), ident.span.start, it.span);
                        self.fn_stack.push(key.clone());
                        // Walk body directly so an anonymous `function()` doesn't
                        // duplicate or shadow `ident`.
                        if let Some(body) = &f.body {
                            self.push_fn_complexity(key, ident.span.start, it.span, f.span);
                            self.walk_body(&f.params, body);
                            self.pop_fn_complexity();
                        }
                        self.fn_stack.pop();
                        return;
                    }
                    Expression::ClassExpression(c) if c.id.is_none() => {
                        let key = (
                            self.rel.to_string(),
                            NodeKind::Type,
                            ident.name.to_string(),
                            String::new(),
                        );
                        self.register_node(key.clone(), ident.span.start, it.span);
                        if let Some(heritage) = &c.heritage {
                            if let Some(parent) = callee_name(&heritage.expression) {
                                self.pending_extends.push((key.clone(), parent));
                            }
                        }
                        for imp in &c.implements {
                            if let Some(parent) = ts_type_name_leaf(&imp.expression) {
                                self.pending_extends.push((key.clone(), parent));
                            }
                        }
                        self.scope_stack.push(ident.name.to_string());
                        walk::walk_class_body(self, &c.body);
                        self.scope_stack.pop();
                        return;
                    }
                    Expression::ObjectExpression(obj) => {
                        for prop in &obj.properties {
                            if let ObjectPropertyKind::ObjectProperty(p) = prop {
                                let val_unwrapped = unwrap_expr(&p.value);
                                if matches!(
                                    val_unwrapped,
                                    Expression::ArrowFunctionExpression(_)
                                        | Expression::FunctionExpression(_)
                                ) {
                                    if let Some(mname) = p
                                        .key
                                        .static_name()
                                        .and_then(|n| n.as_str().map(str::to_string))
                                    {
                                        if !mname.is_empty() {
                                            let key = (
                                                self.rel.to_string(),
                                                NodeKind::Function,
                                                mname,
                                                ident.name.to_string(),
                                            );
                                            self.register_node(
                                                key.clone(),
                                                p.key.span().start,
                                                p.span,
                                            );
                                            self.fn_stack.push(key.clone());
                                            self.push_fn_complexity(
                                                key,
                                                p.key.span().start,
                                                p.span,
                                                val_unwrapped.span(),
                                            );
                                            walk::walk_expression(self, &p.value);
                                            self.pop_fn_complexity();
                                            self.fn_stack.pop();
                                        }
                                    }
                                }
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            }
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if let Some(ident) = &it.id {
            let key = (
                self.rel.to_string(),
                NodeKind::Function,
                ident.name.to_string(),
                self.scope_stack.last().cloned().unwrap_or_default(),
            );
            // The name of a function expression is only visible inside it.
            let is_expression = it.is_expression();
            if is_expression {
                self.lexical.enter(self.pending_calls.len(), false);
                self.bind(&key.2, Binding::Function(key.3.clone()), false);
            } else {
                self.lexical.bind_nested_fn(&key);
            }
            self.register_node(key.clone(), ident.span.start, it.span);
            self.fn_stack.push(key.clone());
            if it.body.is_some() {
                self.push_fn_complexity(key, ident.span.start, it.span, it.span);
                walk::walk_function(self, it, flags);
                self.pop_fn_complexity();
            } else {
                walk::walk_function(self, it, flags);
            }
            self.fn_stack.pop();
            if is_expression {
                self.lexical.leave(self.pending_calls.len());
            }
        } else if let Some(t) = self.complexity_stack.last_mut() {
            if t.expr_span != it.span {
                t.nesting = t.nesting.saturating_add(1);
                walk::walk_function(self, it, flags);
                if let Some(t) = self.complexity_stack.last_mut() {
                    t.nesting = t.nesting.saturating_sub(1);
                }
            } else {
                walk::walk_function(self, it, flags);
            }
        } else {
            walk::walk_function(self, it, flags);
        }
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        if let Some(t) = self.complexity_stack.last_mut() {
            if t.expr_span != it.span {
                t.nesting = t.nesting.saturating_add(1);
                walk::walk_arrow_function_expression(self, it);
                if let Some(t) = self.complexity_stack.last_mut() {
                    t.nesting = t.nesting.saturating_sub(1);
                }
                return;
            }
        }
        walk::walk_arrow_function_expression(self, it);
    }

    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        let is_else_if = self
            .complexity_stack
            .last_mut()
            .map(|t| {
                let was = t.else_if_next;
                t.else_if_next = false;
                t.cyclomatic = t.cyclomatic.saturating_add(1);
                t.cognitive = t
                    .cognitive
                    .saturating_add(if was { 1 } else { 1 + t.nesting });
                t.last_logic_op = None;
                was
            })
            .unwrap_or(false);
        let _ = is_else_if;

        self.visit_expression(&it.test);
        if let Some(t) = self.complexity_stack.last_mut() {
            t.nesting = t.nesting.saturating_add(1);
            t.last_logic_op = None;
        }
        self.visit_statement(&it.consequent);
        if let Some(t) = self.complexity_stack.last_mut() {
            t.nesting = t.nesting.saturating_sub(1);
            t.last_logic_op = None;
        }

        if let Some(alt) = &it.alternate {
            if matches!(alt, Statement::IfStatement(_)) {
                if let Some(t) = self.complexity_stack.last_mut() {
                    t.else_if_next = true;
                }
                self.visit_statement(alt);
            } else {
                if let Some(t) = self.complexity_stack.last_mut() {
                    t.cognitive = t.cognitive.saturating_add(1);
                    t.nesting = t.nesting.saturating_add(1);
                    t.last_logic_op = None;
                }
                self.visit_statement(alt);
                if let Some(t) = self.complexity_stack.last_mut() {
                    t.nesting = t.nesting.saturating_sub(1);
                    t.last_logic_op = None;
                }
            }
        }
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        self.record_loop_enter();
        walk::walk_for_statement(self, it);
        self.record_loop_exit();
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        self.record_loop_enter();
        walk::walk_for_in_statement(self, it);
        self.record_loop_exit();
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        self.record_loop_enter();
        walk::walk_for_of_statement(self, it);
        self.record_loop_exit();
    }

    fn visit_while_statement(&mut self, it: &WhileStatement<'a>) {
        self.record_loop_enter();
        walk::walk_while_statement(self, it);
        self.record_loop_exit();
    }

    fn visit_do_while_statement(&mut self, it: &DoWhileStatement<'a>) {
        self.record_loop_enter();
        walk::walk_do_while_statement(self, it);
        self.record_loop_exit();
    }

    fn visit_switch_statement(&mut self, it: &SwitchStatement<'a>) {
        let non_default = it.cases.iter().filter(|c| c.test.is_some()).count() as u16;
        if let Some(t) = self.complexity_stack.last_mut() {
            t.cyclomatic = t.cyclomatic.saturating_add(non_default);
            t.cognitive = t.cognitive.saturating_add(1 + t.nesting);
            t.nesting = t.nesting.saturating_add(1);
            t.last_logic_op = None;
        }
        walk::walk_switch_statement(self, it);
        if let Some(t) = self.complexity_stack.last_mut() {
            t.nesting = t.nesting.saturating_sub(1);
            t.last_logic_op = None;
        }
    }

    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        if let Some(t) = self.complexity_stack.last_mut() {
            t.cyclomatic = t.cyclomatic.saturating_add(1);
            t.cognitive = t.cognitive.saturating_add(1 + t.nesting);
            t.nesting = t.nesting.saturating_add(1);
        }
        walk::walk_conditional_expression(self, it);
        if let Some(t) = self.complexity_stack.last_mut() {
            t.nesting = t.nesting.saturating_sub(1);
        }
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        if let Some(t) = self.complexity_stack.last_mut() {
            t.cyclomatic = t.cyclomatic.saturating_add(1);
            t.cognitive = t.cognitive.saturating_add(1 + t.nesting);
            t.nesting = t.nesting.saturating_add(1);
            t.last_logic_op = None;
        }
        walk::walk_catch_clause(self, it);
        if let Some(t) = self.complexity_stack.last_mut() {
            t.nesting = t.nesting.saturating_sub(1);
            t.last_logic_op = None;
        }
    }

    fn visit_logical_expression(&mut self, it: &LogicalExpression<'a>) {
        let is_bool = matches!(it.operator, LogicalOperator::And | LogicalOperator::Or);
        let prev_op = if is_bool {
            self.complexity_stack.last_mut().map(|t| {
                let prev = t.last_logic_op;
                t.cyclomatic = t.cyclomatic.saturating_add(1);
                if prev != Some(it.operator) {
                    t.cognitive = t.cognitive.saturating_add(1);
                    t.last_logic_op = Some(it.operator);
                }
                prev
            })
        } else {
            None
        };
        self.visit_expression(&it.left);
        if is_bool {
            if let Some(t) = self.complexity_stack.last_mut() {
                t.last_logic_op = Some(it.operator);
            }
        }
        self.visit_expression(&it.right);
        if let Some(prev) = prev_op {
            if prev.is_none() {
                if let Some(t) = self.complexity_stack.last_mut() {
                    t.last_logic_op = None;
                }
            }
        }
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        let pushed_scope = if let Some(ident) = &it.id {
            let key = (
                self.rel.to_string(),
                NodeKind::Type,
                ident.name.to_string(),
                String::new(),
            );
            self.register_node(key.clone(), ident.span.start, it.span);
            if let Some(heritage) = &it.heritage {
                if let Some(parent) = callee_name(&heritage.expression) {
                    self.pending_extends.push((key.clone(), parent));
                }
            }
            for imp in &it.implements {
                if let Some(parent) = ts_type_name_leaf(&imp.expression) {
                    self.pending_extends.push((key.clone(), parent));
                }
            }
            self.scope_stack.push(ident.name.to_string());
            true
        } else {
            false
        };
        walk::walk_class(self, it);
        if pushed_scope {
            self.scope_stack.pop();
        }
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        let name = it
            .key
            .static_name()
            .and_then(|n| n.as_str().map(str::to_string));
        if let Some(name) = name.filter(|n| !n.is_empty() && n != "constructor") {
            let scope = self.scope_stack.last().cloned().unwrap_or_default();
            let key = (self.rel.to_string(), NodeKind::Function, name, scope);
            self.register_node(key.clone(), it.key.span().start, it.span);
            self.fn_stack.push(key.clone());
            if let Some(body) = &it.value.body {
                self.push_fn_complexity(key, it.key.span().start, it.span, it.value.span);
                self.walk_body(&it.value.params, body);
                self.pop_fn_complexity();
            }
            self.fn_stack.pop();
            return;
        }
        walk::walk_method_definition(self, it);
    }

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        if let Some(val) = &it.value {
            let unwrapped = unwrap_expr(val);
            if matches!(
                unwrapped,
                Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
            ) {
                if let Some(name) = it
                    .key
                    .static_name()
                    .and_then(|n| n.as_str().map(str::to_string))
                {
                    if !name.is_empty() {
                        let scope = self.scope_stack.last().cloned().unwrap_or_default();
                        let key = (self.rel.to_string(), NodeKind::Function, name, scope);
                        self.register_node(key.clone(), it.key.span().start, it.span);
                        self.fn_stack.push(key.clone());
                        self.push_fn_complexity(
                            key,
                            it.key.span().start,
                            it.span,
                            unwrapped.span(),
                        );
                        walk::walk_expression(self, val);
                        self.pop_fn_complexity();
                        self.fn_stack.pop();
                        return;
                    }
                }
            }
        }
        walk::walk_property_definition(self, it);
    }

    fn visit_ts_interface_declaration(&mut self, it: &TSInterfaceDeclaration<'a>) {
        let key = (
            self.rel.to_string(),
            NodeKind::Type,
            it.id.name.to_string(),
            String::new(),
        );
        self.register_node(key.clone(), it.id.span.start, it.span);
        for ext in &it.extends {
            if let Some(parent) = ts_type_name_leaf(&ext.type_name) {
                self.pending_extends.push((key.clone(), parent));
            }
        }
    }

    fn visit_ts_type_alias_declaration(&mut self, it: &TSTypeAliasDeclaration<'a>) {
        let key = (
            self.rel.to_string(),
            NodeKind::Type,
            it.id.name.to_string(),
            String::new(),
        );
        self.register_node(key, it.id.span.start, it.span);
    }

    fn visit_ts_enum_declaration(&mut self, it: &TSEnumDeclaration<'a>) {
        let key = (
            self.rel.to_string(),
            NodeKind::Type,
            it.id.name.to_string(),
            String::new(),
        );
        self.register_node(key, it.id.span.start, it.span);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Some(caller) = self.current_caller() {
            if let Some(call) = callee_resolved_call(&it.callee) {
                self.pending_calls.push((caller, call));
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if let Some(caller) = self.current_caller() {
            if let Some(class_name) = callee_name(&it.callee) {
                self.pending_news.push((caller, class_name));
            }
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_jsx_opening_element(&mut self, it: &JSXOpeningElement<'a>) {
        if let Some(caller) = self.current_caller() {
            // Only component references (`<UserCard />`, `<Ui.Modal />`),
            // never intrinsic HTML elements (`<div>`, `<span>`).
            let call = match &it.name {
                JSXElementName::IdentifierReference(id) => Some(ResolvedCall {
                    name: id.name.to_string(),
                    qualifier: None,
                    same_file_only: false,
                    same_scope_only: false,
                    is_other_receiver: false,
                    target: CallTarget::Bare,
                }),
                JSXElementName::MemberExpression(m) => {
                    let obj_name = match &m.object {
                        oxc_ast::ast::JSXMemberExpressionObject::IdentifierReference(id) => {
                            Some(id.name.as_str())
                        }
                        _ => None,
                    };
                    let qualifier = obj_name
                        .filter(|s| s.chars().next().is_some_and(char::is_uppercase))
                        .map(str::to_string);
                    Some(ResolvedCall {
                        name: m.property.name.to_string(),
                        qualifier,
                        same_file_only: false,
                        same_scope_only: false,
                        is_other_receiver: true,
                        target: CallTarget::Any,
                    })
                }
                _ => None,
            };
            if let Some(c) = call {
                self.pending_calls.push((caller, c));
            }
        }
        walk::walk_jsx_opening_element(self, it);
    }

    fn visit_declaration(&mut self, it: &Declaration<'a>) {
        // Keep `outer_stmt_start` if already set by an enclosing `export`,
        // otherwise bind to this declaration's start.
        let prev = self.outer_stmt_start;
        if prev.is_none() {
            self.outer_stmt_start = Some(it.span().start);
        }
        walk::walk_declaration(self, it);
        self.outer_stmt_start = prev;
    }
}

/// Ingest a directory tree of TypeScript / JavaScript sources into a
/// [`CodeGraph`] using the pure-Rust `oxc_parser` AST frontend.
///
/// The graph shares the exact same table layout, dictionary codes,
/// embeddings, and report/BFS/vector pipeline as the Rust frontend —
/// only the declaration/call/import extractor differs.
pub fn ingest_ts_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let files = collect_ts_files(root)?;
    let read_one = |file: &Path| -> std::io::Result<Option<(String, String)>> {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(file)?;
        match String::from_utf8(bytes) {
            Ok(source) => Ok(Some((rel, source))),
            Err(_) => Ok(None),
        }
    };

    #[cfg(not(target_arch = "wasm32"))]
    let loaded: Vec<(String, String)> = {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if files.len() >= 16 && workers > 1 {
            let chunk_size = files.len().div_ceil(workers);
            let chunks: Vec<std::io::Result<Vec<(String, String)>>> = std::thread::scope(|s| {
                let handles: Vec<_> = files
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let read_ref = &read_one;
                        s.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for file in chunk {
                                if let Some(pair) = read_ref(file)? {
                                    out.push(pair);
                                }
                            }
                            Ok(out)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("ts file reader thread panicked"))
                    .collect()
            });
            let mut all = Vec::with_capacity(files.len());
            for c in chunks {
                all.extend(c?);
            }
            all
        } else {
            let mut all = Vec::with_capacity(files.len());
            for file in &files {
                if let Some(pair) = read_one(file)? {
                    all.push(pair);
                }
            }
            all
        }
    };
    #[cfg(target_arch = "wasm32")]
    let loaded: Vec<(String, String)> = {
        let mut all = Vec::with_capacity(files.len());
        for file in &files {
            if let Some(pair) = read_one(file)? {
                all.push(pair);
            }
        }
        all
    };
    Ok(ingest_ts_files(&loaded))
}

fn resolve_ts_relative_file(
    from_rel: &str,
    spec: &str,
    file_keys_by_path: &HashMap<String, NodeKey>,
) -> Option<NodeKey> {
    if !spec.starts_with('.') {
        return None;
    }
    let mut parts: Vec<&str> = from_rel
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let base = parts.join("/");
    if let Some(k) = file_keys_by_path.get(&base) {
        return Some(k.clone());
    }
    for ext in TS_EXTS {
        let cand = format!("{base}.{ext}");
        if let Some(k) = file_keys_by_path.get(&cand) {
            return Some(k.clone());
        }
    }
    for ext in TS_EXTS {
        let cand = format!("{base}/index.{ext}");
        if let Some(k) = file_keys_by_path.get(&cand) {
            return Some(k.clone());
        }
    }
    None
}

#[derive(Clone, Default)]
pub(crate) struct TsFileUnit {
    pub(crate) nodes: Vec<UnitNode>,
    pub(crate) pending_calls: Vec<(NodeKey, ResolvedCall)>,
    pub(crate) pending_imports: Vec<(NodeKey, String)>,
    pub(crate) pending_export_all: Vec<(NodeKey, String)>,
    pub(crate) pending_extends: Vec<(NodeKey, String)>,
    pub(crate) pending_news: Vec<(NodeKey, String)>,
}

fn parse_ts_single(rel: &str, source: &str, allocator: &mut Allocator) -> TsFileUnit {
    let mut chunk = TsChunkParsed::default();
    parse_ts_slice(&[(rel.to_string(), source)], allocator, &mut chunk);
    let nodes = chunk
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
    TsFileUnit {
        nodes,
        pending_calls: chunk.pending_calls,
        pending_imports: chunk.pending_imports,
        pending_export_all: chunk.pending_export_all,
        pending_extends: chunk.pending_extends,
        pending_news: chunk.pending_news,
    }
}

/// Read and parse all TS/JS files under `root` into per-file units keyed by
/// normalized relative path (used by the incremental dirty unit cache).
pub(crate) fn parse_ts_dir_units(root: &Path) -> std::io::Result<BTreeMap<String, TsFileUnit>> {
    let files = collect_ts_files(root)?;
    let rels: Vec<String> = files
        .iter()
        .map(|f| {
            f.strip_prefix(root)
                .unwrap_or(f)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let parsed = parse_ts_subset_units(root, &rels)?;
    let mut map = BTreeMap::new();
    for (rel, unit_opt) in parsed {
        if let Some(u) = unit_opt {
            map.insert(rel, u);
        }
    }
    Ok(map)
}

/// Read and parse ONLY the requested relative TS/JS paths under `root`.
pub(crate) fn parse_ts_subset_units(
    root: &Path,
    rels: &[String],
) -> std::io::Result<Vec<(String, Option<TsFileUnit>)>> {
    let process_one =
        |rel: &str, allocator: &mut Allocator| -> std::io::Result<Option<TsFileUnit>> {
            let lower = rel.to_ascii_lowercase();
            if lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts") {
                return Ok(None);
            }
            let bytes = std::fs::read(root.join(rel))?;
            let Ok(source) = String::from_utf8(bytes) else {
                return Ok(None);
            };
            Ok(Some(parse_ts_single(rel, &source, allocator)))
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
            let slots: Vec<Mutex<Option<std::io::Result<Option<TsFileUnit>>>>> =
                (0..rels.len()).map(|_| Mutex::new(None)).collect();
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..workers.min(rels.len()) {
                    let rels_ref = rels;
                    let slots_ref = &slots;
                    let next_ref = &next;
                    let proc_ref = &process_one;
                    s.spawn(move || {
                        let mut allocator = Allocator::default();
                        loop {
                            let start = next_ref.fetch_add(16, Ordering::Relaxed);
                            if start >= rels_ref.len() {
                                break;
                            }
                            let end = (start + 16).min(rels_ref.len());
                            for i in start..end {
                                let res = proc_ref(&rels_ref[i], &mut allocator);
                                *slots_ref[i].lock().unwrap() = Some(res);
                            }
                        }
                    });
                }
            });
            let mut out = Vec::with_capacity(rels.len());
            for (rel, slot) in rels.iter().zip(slots) {
                let unit = slot.into_inner().unwrap().expect("ts unit slot filled")?;
                out.push((rel.clone(), unit));
            }
            return Ok(out);
        }
    }

    let mut allocator = Allocator::default();
    let mut out = Vec::with_capacity(rels.len());
    for rel in rels {
        out.push((rel.clone(), process_one(rel, &mut allocator)?));
    }
    Ok(out)
}

/// Assemble a deterministic [`CodeGraph`] from cached/fresh pre-embedded per-file TS units
/// in a single linear O(V) pass (zero BTreeMap rebuild, zero embedding recomputation).
pub(crate) fn assemble_ts_units(units: &BTreeMap<String, TsFileUnit>) -> CodeGraph {
    let total_nodes: usize = units.values().map(|u| u.nodes.len()).sum();
    let mut keys: Vec<NodeKey> = Vec::with_capacity(total_nodes);
    let mut meta: Vec<(u32, FnComplexity)> = Vec::with_capacity(total_nodes);
    let mut flat_emb: Vec<f32> = Vec::with_capacity(total_nodes * EMBED_DIM);
    let mut pending_calls: Vec<(NodeKey, ResolvedCall)> = Vec::new();
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_export_all: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_extends: Vec<(NodeKey, String)> = Vec::new();
    let mut pending_news: Vec<(NodeKey, String)> = Vec::new();

    for u in units.values() {
        for n in &u.nodes {
            keys.push(n.key.clone());
            meta.push((n.line, n.complexity));
            flat_emb.extend_from_slice(&n.embedding);
        }
        pending_calls.extend(u.pending_calls.iter().cloned());
        pending_imports.extend(u.pending_imports.iter().cloned());
        pending_export_all.extend(u.pending_export_all.iter().cloned());
        pending_extends.extend(u.pending_extends.iter().cloned());
        pending_news.extend(u.pending_news.iter().cloned());
    }

    let mut types_by_name: HashMap<String, Vec<NodeKey>> = HashMap::new();
    let mut file_keys_by_path: HashMap<String, NodeKey> = HashMap::new();
    for key in &keys {
        if key.1 == NodeKind::Type {
            types_by_name
                .entry(key.2.clone())
                .or_default()
                .push(key.clone());
        } else if key.1 == NodeKind::File {
            file_keys_by_path.insert(key.0.clone(), key.clone());
        }
    }

    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();
    for (file_key, spec) in &pending_export_all {
        if let Some(target_key) = resolve_ts_relative_file(&file_key.0, spec, &file_keys_by_path) {
            if &target_key != file_key {
                extra_edges.push((file_key.clone(), EdgeKind::Imports, target_key));
            }
        }
    }
    for (src, parent) in &pending_extends {
        if let Some(cands) = types_by_name.get(parent) {
            let dst = cands
                .iter()
                .find(|k| k.0 == src.0)
                .or_else(|| cands.first());
            if let Some(dst) = dst {
                if dst != src {
                    extra_edges.push((src.clone(), EdgeKind::Inherits, dst.clone()));
                }
            }
        }
    }
    for (caller, class_name) in &pending_news {
        if let Some(cands) = types_by_name.get(class_name) {
            let dst = cands
                .iter()
                .find(|k| k.0 == caller.0)
                .or_else(|| cands.first());
            if let Some(dst) = dst {
                if dst != caller {
                    extra_edges.push((caller.clone(), EdgeKind::Uses, dst.clone()));
                }
            }
        }
    }

    let embeddings = rulite_columns::VectorColumn::from_flat(EMBED_DIM, flat_emb)
        .expect("embedding rows are finite and dim-aligned");
    assemble_graph_from_parts(
        keys,
        meta,
        embeddings,
        pending_calls,
        pending_imports,
        extra_edges,
        None,
    )
}

fn assemble_ts_parsed(parsed: TsChunkParsed) -> CodeGraph {
    let TsChunkParsed {
        raw,
        pending_calls,
        pending_imports,
        pending_export_all,
        pending_extends,
        pending_news,
    } = parsed;

    // Index type nodes by name once (O(V)) for fast O(1) lookup of extends/implements/new.
    let mut types_by_name: HashMap<String, Vec<NodeKey>> = HashMap::new();
    let mut file_keys_by_path: HashMap<String, NodeKey> = HashMap::new();
    for key in raw.keys() {
        if key.1 == NodeKind::Type {
            types_by_name
                .entry(key.2.clone())
                .or_default()
                .push(key.clone());
        } else if key.1 == NodeKind::File {
            file_keys_by_path.insert(key.0.clone(), key.clone());
        }
    }

    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();
    for (file_key, spec) in &pending_export_all {
        if let Some(target_key) = resolve_ts_relative_file(&file_key.0, spec, &file_keys_by_path) {
            if &target_key != file_key {
                extra_edges.push((file_key.clone(), EdgeKind::Imports, target_key));
            }
        }
    }
    for (src, parent) in &pending_extends {
        if let Some(cands) = types_by_name.get(parent) {
            let dst = cands
                .iter()
                .find(|k| k.0 == src.0)
                .or_else(|| cands.first());
            if let Some(dst) = dst {
                if dst != src {
                    extra_edges.push((src.clone(), EdgeKind::Inherits, dst.clone()));
                }
            }
        }
    }
    for (caller, class_name) in &pending_news {
        if let Some(cands) = types_by_name.get(class_name) {
            let dst = cands
                .iter()
                .find(|k| k.0 == caller.0)
                .or_else(|| cands.first());
            if let Some(dst) = dst {
                if dst != caller {
                    extra_edges.push((caller.clone(), EdgeKind::Uses, dst.clone()));
                }
            }
        }
    }

    assemble_graph_with_resolution(raw, pending_calls, pending_imports, extra_edges, None)
}

#[derive(Default)]
struct TsChunkParsed {
    raw: BTreeMap<NodeKey, RawNode>,
    pending_calls: Vec<(NodeKey, ResolvedCall)>,
    pending_imports: Vec<(NodeKey, String)>,
    pending_export_all: Vec<(NodeKey, String)>,
    pending_extends: Vec<(NodeKey, String)>,
    pending_news: Vec<(NodeKey, String)>,
}

fn parse_ts_slice(slice: &[(String, &str)], allocator: &mut Allocator, out: &mut TsChunkParsed) {
    for (rel, source) in slice {
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone(), String::new());
        let file_entry = out.raw.entry(file_key.clone()).or_insert_with(|| RawNode {
            tokens: Vec::new(),
            line: 0,
            complexity: FnComplexity::default(),
        });
        file_entry.tokens.extend(tokenize(rel));

        let source_type =
            SourceType::from_path(Path::new(rel)).unwrap_or_else(|_| SourceType::ts());
        let parsed = Parser::new(allocator, source, source_type).parse();

        if parsed.program.body.is_empty() && !parsed.diagnostics.is_empty() {
            // Unrecoverable syntax error (e.g. a file mid-edit): keep top-level
            // declarations alive via a lightweight line fallback so one broken
            // line never erases valid symbols in the same file.
            recover_declarations_on_panicked_file(rel, source, &mut out.raw);
            drop(parsed);
            allocator.reset();
            continue;
        }

        // Index leading comments by the token byte offset they attach to.
        let mut leading_comments: HashMap<u32, Vec<&str>> = HashMap::new();
        for c in &parsed.program.comments {
            if c.is_leading() {
                let text = bounded_slice(source, c.content_span());
                if !text.is_empty() {
                    leading_comments
                        .entry(c.attached_to)
                        .or_default()
                        .push(text);
                }
            }
        }

        let first_call = out.pending_calls.len();
        let mut visitor = TsFileVisitor {
            rel,
            source,
            lines: LineIndex::new(source),
            file_key,
            leading_comments,
            outer_stmt_start: None,
            fn_stack: Vec::new(),
            scope_stack: Vec::new(),
            complexity_stack: Vec::new(),
            raw: &mut out.raw,
            pending_calls: &mut out.pending_calls,
            pending_imports: &mut out.pending_imports,
            pending_export_all: &mut out.pending_export_all,
            pending_extends: &mut out.pending_extends,
            pending_news: &mut out.pending_news,
            lexical: Lexical::default(),
            repo_modules: HashSet::new(),
        };
        visitor.visit_program(&parsed.program);
        let lexical = visitor.lexical;
        lexical.resolve(
            &mut out.pending_calls,
            first_call,
            &out.raw,
            |(caller, call)| (caller, call),
        );

        drop(parsed);
        allocator.reset();
    }
}

/// Pure in-memory, WASM-safe TypeScript/JavaScript/TSX ingest over
/// `(relative_path, source_text)` pairs.
pub fn ingest_ts_files(files: &[(String, String)]) -> CodeGraph {
    let mut ordered: Vec<(String, &str)> = files
        .iter()
        .map(|(p, text)| (p.replace('\\', "/"), text.as_str()))
        .filter(|(p, _)| {
            let lower = p.to_ascii_lowercase();
            !(lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts"))
        })
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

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
                // Split into work-stealing ranges of ~16 files without ever
                // splitting identical relative paths across boundaries.
                let mut ranges: Vec<(usize, usize)> = Vec::new();
                let mut start = 0usize;
                while start < ordered.len() {
                    let mut end = (start + 16).min(ordered.len());
                    while end < ordered.len() && ordered[end].0 == ordered[end - 1].0 {
                        end += 1;
                    }
                    ranges.push((start, end));
                    start = end;
                }
                let slots: Vec<Mutex<Option<TsChunkParsed>>> =
                    (0..ranges.len()).map(|_| Mutex::new(None)).collect();
                let next = AtomicUsize::new(0);
                std::thread::scope(|s| {
                    for _ in 0..workers.min(ranges.len()) {
                        let ordered_ref = &ordered;
                        let ranges_ref = &ranges;
                        let slots_ref = &slots;
                        let next_ref = &next;
                        s.spawn(move || {
                            let mut allocator = Allocator::default();
                            loop {
                                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                                if idx >= ranges_ref.len() {
                                    break;
                                }
                                let (lo, hi) = ranges_ref[idx];
                                let mut chunk_out = TsChunkParsed::default();
                                parse_ts_slice(
                                    &ordered_ref[lo..hi],
                                    &mut allocator,
                                    &mut chunk_out,
                                );
                                *slots_ref[idx].lock().unwrap() = Some(chunk_out);
                            }
                        });
                    }
                });
                let mut merged = TsChunkParsed::default();
                for slot in slots {
                    let part = slot.into_inner().unwrap().expect("ts chunk filled");
                    merged.raw.extend(part.raw);
                    merged.pending_calls.extend(part.pending_calls);
                    merged.pending_imports.extend(part.pending_imports);
                    merged.pending_export_all.extend(part.pending_export_all);
                    merged.pending_extends.extend(part.pending_extends);
                    merged.pending_news.extend(part.pending_news);
                }
                merged
            } else {
                let mut allocator = Allocator::default();
                let mut out = TsChunkParsed::default();
                parse_ts_slice(&ordered, &mut allocator, &mut out);
                out
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let mut allocator = Allocator::default();
            let mut out = TsChunkParsed::default();
            parse_ts_slice(&ordered, &mut allocator, &mut out);
            out
        }
    };

    assemble_ts_parsed(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_report, EdgeKind, NodeKind};
    use std::fs;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rulite-codegraph-ts-{}-{tag}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_ts_fixture(tag: &str) -> PathBuf {
        let dir = tmp_dir(tag);
        fs::write(
            dir.join("a.ts"),
            r#"
// Greets the world.
export function greetWorld(): string {
    return formatGreeting();
}

export function formatGreeting(): string {
    return "hi";
}

export class Greeter extends BaseGreeter implements Speaker {
    speak(): string {
        return greetWorld();
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("b.ts"),
            r#"
import { greetWorld } from "./a";

export class BaseGreeter {
    baseHello(): string {
        return "base";
    }
}

export interface Speaker {
    speak(): string;
}

export const runAll = (): string => {
    return greetWorld();
};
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

    fn find_node(g: &CodeGraph, kind: NodeKind, name: &str) -> u32 {
        (0..g.node_count() as u32)
            .find(|&i| g.kind_of(i) == kind && g.name_of(i) == name)
            .unwrap_or_else(|| panic!("node ({kind:?}, {name:?}) not found"))
    }

    #[test]
    fn ts_fixture_nodes_and_edges() {
        let dir = write_ts_fixture("basic");
        let g = ingest_ts_dir(&dir).unwrap();

        assert!(g.node_count() > 0);
        let names: Vec<&str> = (0..g.node_count() as u32).map(|i| g.name_of(i)).collect();
        for want in [
            "greetWorld",
            "formatGreeting",
            "Greeter",
            "BaseGreeter",
            "Speaker",
            "runAll",
            "speak",
            "baseHello",
        ] {
            assert!(names.contains(&want), "missing node {want}: {names:?}");
        }
        let greeter = find_node(&g, NodeKind::Type, "Greeter");
        assert_eq!(g.kind_of(greeter), NodeKind::Type);

        assert!(
            has_edge(&g, "greetWorld", EdgeKind::Calls, "formatGreeting"),
            "call edge"
        );
        assert!(
            has_edge(&g, "speak", EdgeKind::Calls, "greetWorld"),
            "class method call edge"
        );
        assert!(
            has_edge(&g, "Greeter", EdgeKind::Inherits, "BaseGreeter"),
            "extends edge"
        );
        assert!(
            has_edge(&g, "Greeter", EdgeKind::Inherits, "Speaker"),
            "implements edge"
        );
        assert!(
            has_edge(&g, "b.ts", EdgeKind::Imports, "greetWorld"),
            "import edge"
        );
        assert!(
            has_edge(&g, "runAll", EdgeKind::Calls, "greetWorld"),
            "arrow fn call edge"
        );

        let r1 = build_report(&g).to_json();
        let r2 = build_report(&ingest_ts_dir(&dir).unwrap()).to_json();
        assert_eq!(r1, r2, "TS ingest report must be deterministic");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ts_multiline_prettier_arrows_wrappers_and_exact_lines() {
        let dir = tmp_dir("prettier-arrows");
        fs::write(
            dir.join("factory.ts"),
            concat!(
                "/**\n",                                                                 // 1
                " * Multi-line JSDoc for token issuer.\n",                               // 2
                " */\n",                                                                 // 3
                "export const createGithubInstallationTokenIssuer = (\n",                // 4
                "  env: Env,\n",                                                         // 5
                "  existingPrisma?: PrismaClient\n",                                     // 6
                "): GithubInstallationTokenIssuer => {\n",                               // 7
                "  return bindIssuer(env, existingPrisma);\n",                           // 8
                "};\n",                                                                  // 9
                "\n",                                                                    // 10
                "export const asyncWorker = async (\n",                                  // 11
                "  payload: { id: string }\n",                                           // 12
                "): Promise<void> => {\n",                                               // 13
                "  await bindIssuer(payload);\n",                                        // 14
                "};\n",                                                                  // 15
                "\n",                                                                    // 16
                "export const exprArrow = (x: number) => bindIssuer(x);\n",              // 17
                "export const wrappedFn = ((x: number) => bindIssuer(x)) as Handler;\n", // 18
                "export const satFn = (() => bindIssuer(1)) satisfies Fn;\n",            // 19
                "export const funcExpr = function (x: number) {\n",                      // 20
                "  return bindIssuer(x);\n",                                             // 21
                "};\n",                                                                  // 22
                "function bindIssuer(..._args: unknown[]) {}\n",                         // 23
            ),
        )
        .unwrap();

        let g = ingest_ts_dir(&dir).unwrap();
        assert_eq!(
            g.line_of(find_node(
                &g,
                NodeKind::Function,
                "createGithubInstallationTokenIssuer"
            )),
            4
        );
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "asyncWorker")),
            11
        );
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "exprArrow")),
            17
        );
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "wrappedFn")),
            18
        );
        assert_eq!(g.line_of(find_node(&g, NodeKind::Function, "satFn")), 19);
        assert_eq!(g.line_of(find_node(&g, NodeKind::Function, "funcExpr")), 20);
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "bindIssuer")),
            23
        );

        for caller in [
            "createGithubInstallationTokenIssuer",
            "asyncWorker",
            "exprArrow",
            "wrappedFn",
            "satFn",
            "funcExpr",
        ] {
            assert!(
                has_edge(&g, caller, EdgeKind::Calls, "bindIssuer"),
                "expected call edge {caller} -> bindIssuer"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ts_multiline_imports_aliases_reexports_and_types() {
        let dir = tmp_dir("imports-reexports");
        fs::write(
            dir.join("defs.ts"),
            "export function alpha() {}\nexport function beta() {}\nexport interface Model {}\nexport enum Status { Ok }\nexport type Alias = Model;\n",
        )
        .unwrap();
        fs::write(
            dir.join("consumer.ts"),
            concat!(
                "import {\n",
                "  alpha,\n",
                "  beta as renamedBeta,\n",
                "} from './defs';\n",
                "import type {\n",
                "  Model,\n",
                "  Alias as ModelAlias,\n",
                "} from './defs';\n",
                "export { Status } from './defs';\n",
                "export function useAll() { alpha(); }\n",
            ),
        )
        .unwrap();

        let g = ingest_ts_dir(&dir).unwrap();
        for imported in ["alpha", "beta", "Model", "Alias", "Status"] {
            assert!(
                has_edge(&g, "consumer.ts", EdgeKind::Imports, imported),
                "expected consumer.ts --Imports--> {imported}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ts_classes_methods_properties_inheritance_and_new_uses() {
        let dir = tmp_dir("classes-methods");
        fs::write(
            dir.join("svc.ts"),
            concat!(
                "export interface IBase { ping(): void }\n",
                "export interface IRepo extends IBase { save(): void }\n",
                "export interface IClosable { close(): void }\n",
                "export class BaseRepo {}\n",
                "export class UserRepo extends BaseRepo implements IRepo, IClosable {\n",
                "  constructor() { super(); }\n",
                "  async save() { helper(); }\n",
                "  close() { helper(); }\n",
                "  onReset = () => { helper(); };\n",
                "}\n",
                "export function factory() { return new UserRepo(); }\n",
                "function helper() {}\n",
            ),
        )
        .unwrap();

        let g = ingest_ts_dir(&dir).unwrap();
        assert!(has_edge(&g, "IRepo", EdgeKind::Inherits, "IBase"));
        assert!(has_edge(&g, "UserRepo", EdgeKind::Inherits, "BaseRepo"));
        assert!(has_edge(&g, "UserRepo", EdgeKind::Inherits, "IRepo"));
        assert!(has_edge(&g, "UserRepo", EdgeKind::Inherits, "IClosable"));
        assert!(has_edge(&g, "save", EdgeKind::Calls, "helper"));
        assert!(has_edge(&g, "close", EdgeKind::Calls, "helper"));
        assert!(has_edge(&g, "onReset", EdgeKind::Calls, "helper"));
        assert!(has_edge(&g, "factory", EdgeKind::Uses, "UserRepo"));
        assert!(
            !(0..g.node_count() as u32).any(|i| g.name_of(i) == "constructor"),
            "constructor should not pollute function namespace"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ts_strings_templates_regex_comments_produce_zero_false_positives() {
        let dir = tmp_dir("no-false-positives");
        fs::write(
            dir.join("tricky.ts"),
            concat!(
                "/*\n",
                " * export function ghostBlockComment() { realTarget(); }\n",
                " * export class GhostClass {}\n",
                " */\n",
                "// export function ghostLineComment() {}\n",
                "export function realCaller() {\n",
                "  const s1 = \"export function ghostString() { fakeCall(); } {{{{\";\n",
                "  const s2 = `export class GhostTemplate { ${realTarget()} }`;\n",
                "  const re = /\\{function ghostRegex\\(/g;\n",
                "  return s1 + s2 + re.source;\n",
                "}\n",
                "export function realTarget() { return 'ok'; }\n",
                "export function fakeCall() { return 'nope'; }\n",
            ),
        )
        .unwrap();

        let g = ingest_ts_dir(&dir).unwrap();
        let names: Vec<&str> = (0..g.node_count() as u32).map(|i| g.name_of(i)).collect();
        for ghost in [
            "ghostBlockComment",
            "GhostClass",
            "ghostLineComment",
            "ghostString",
            "GhostTemplate",
            "ghostRegex",
        ] {
            assert!(
                !names.contains(&ghost),
                "false-positive ghost node: {ghost}"
            );
        }
        assert!(
            has_edge(&g, "realCaller", EdgeKind::Calls, "realTarget"),
            "template interpolation call must be captured"
        );
        assert!(
            !has_edge(&g, "realCaller", EdgeKind::Calls, "fakeCall"),
            "string literal call must NOT produce a call edge"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ts_tsx_jsx_components_and_generic_ts_arrows() {
        let dir = tmp_dir("tsx-generics");
        fs::write(
            dir.join("Card.tsx"),
            concat!(
                "export const Badge = () => <span>ok</span>;\n",
                "export const UserCard = () => (\n",
                "  <div onClick={() => handleSelect()}>\n",
                "    <Badge />\n",
                "  </div>\n",
                ");\n",
                "function handleSelect() {}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.join("generics.ts"),
            concat!(
                "export const identity = <T,>(\n",
                "  value: T,\n",
                "): T => {\n",
                "  return trace(value);\n",
                "};\n",
                "function trace<T>(v: T): T { return v; }\n",
            ),
        )
        .unwrap();

        let g = ingest_ts_dir(&dir).unwrap();
        assert!(
            has_edge(&g, "UserCard", EdgeKind::Calls, "Badge"),
            "JSX component reference must create call edge"
        );
        assert!(
            has_edge(&g, "UserCard", EdgeKind::Calls, "handleSelect"),
            "JSX callback handler must create call edge"
        );
        assert!(
            has_edge(&g, "identity", EdgeKind::Calls, "trace"),
            "generic arrow in .ts must parse cleanly without JSX ambiguity"
        );
        assert_eq!(g.line_of(find_node(&g, NodeKind::Function, "identity")), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ts_error_recovery_crlf_utf8_empty_and_rul_oracle() {
        let dir = tmp_dir("resilience");
        fs::write(dir.join("empty.ts"), "").unwrap();
        fs::write(
            dir.join("comments_only.ts"),
            "// only comment\n/* block */\n",
        )
        .unwrap();
        // CRLF + Vietnamese & emoji UTF-8 multi-byte characters before declaration on line 3.
        fs::write(
            dir.join("utf8_crlf.ts"),
            "// Xin chào 🚀 kiểm thử tiếng Việt\r\nconst banner = '🔥🎉';\r\nexport function greetUtf8() { return banner; }\r\n",
        )
        .unwrap();
        // Recoverable syntax error — valid declarations before & after survive.
        fs::write(
            dir.join("recoverable.ts"),
            "export function beforeError() { return 1; }\nexport const broken = ;\nexport function afterError() { return 2; }\n",
        )
        .unwrap();
        // Unrecoverable fatal syntax error — must not panic or abort directory ingest.
        fs::write(
            dir.join("fatal.ts"),
            "export function brokenSyntax( { {{{ @@@\n",
        )
        .unwrap();
        // Invalid UTF-8 bytes in a stray .js file — skipped cleanly.
        fs::write(dir.join("binary.js"), [0xff, 0xfe, 0x00, 0x80]).unwrap();

        let g = ingest_ts_dir(&dir).unwrap();
        assert_eq!(g.line_of(find_node(&g, NodeKind::Function, "greetUtf8")), 3);
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "beforeError")),
            1
        );
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "afterError")),
            3
        );
        assert_eq!(g.line_of(find_node(&g, NodeKind::File, "fatal.ts")), 0);

        // Store roundtrip structural equality + Rul ARCADE exact-equality oracle.
        let store_dir = tmp_dir("resilience-store");
        let store = rulite_store::Store::open(&store_dir).unwrap();
        crate::store_bridge::save_graph(&store, &g).unwrap();
        let loaded = crate::store_bridge::load_graph(&store)
            .unwrap()
            .expect("saved TS graph");
        assert_eq!(loaded, g);

        let mut host = crate::rul_host::RulHost::new();
        assert_eq!(
            crate::rul_host::build_report_rul_fast(&mut host, &g).unwrap(),
            build_report(&g)
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&store_dir);
    }
}
