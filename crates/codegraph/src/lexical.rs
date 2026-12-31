//! What a bare `name()` means inside a function: the lexical scopes of one file.
//!
//! A frontend opens a scope per function (and per block or `let`, where the language
//! has them), records what each name is bound to, and tags bare calls
//! [`CallTarget::Bare`]. [`Lexical::resolve`] then settles every bare call against the
//! innermost binding of its name, after the whole file was read, so a function declared
//! below its caller is found too (#452).
//!
//! Scopes are replayed in source order with one stack of live bindings per name, which
//! keeps the cost linear in scopes + bindings + calls.

use std::collections::{BTreeMap, HashMap};

use crate::{CallTarget, NodeKey, RawNode, ResolvedCall};

/// What a name stands for inside one scope.
#[derive(Clone, Debug)]
pub(crate) enum Binding {
    /// A function node of this file with that name, and the node's scope.
    Function(String),
    /// `step = self.step`: the method `name` of `scope`, the type around the binding.
    OwnMethod { scope: String, name: String },
    /// A member of some other object, e.g. `const { save } = api`.
    Member {
        /// The object's name, or the file's if it was loaded in place; may be empty.
        object: String,
        name: String,
        /// Whether the object comes from a file of this repo, so that `name` may be
        /// looked up even if the member was bound under another name.
        in_repo: bool,
    },
    /// A value the frontend cannot follow: no edge, rather than one to a namesake.
    Opaque,
    /// A member of a runtime global (`Object.defineProperty`): never a node.
    Global,
    /// Python `global` / `nonlocal`: assignments here do not bind the name here.
    Outer,
}

impl Binding {
    /// A name bound twice in one scope keeps the binding that says most.
    fn rank(&self) -> u8 {
        match self {
            Binding::Opaque => 0,
            Binding::OwnMethod { .. } | Binding::Member { .. } | Binding::Global => 1,
            Binding::Function(_) => 2,
            Binding::Outer => 3,
        }
    }
}

enum Event {
    /// `true` for an item, which sees the functions around it but not the values.
    Enter(usize, bool),
    Leave,
}

#[derive(Default)]
pub(crate) struct Lexical {
    names: Vec<HashMap<String, Binding>>,
    /// Open scopes, innermost last, and whether each is a function's.
    open: Vec<(usize, bool)>,
    /// Scope changes, each with the number of calls recorded before it.
    events: Vec<(usize, Event)>,
}

impl Lexical {
    /// `calls` is the number of pending calls recorded so far.
    pub(crate) fn enter(&mut self, calls: usize, is_fn: bool) {
        self.enter_scope(calls, is_fn, false);
    }

    fn enter_scope(&mut self, calls: usize, is_fn: bool, is_item: bool) {
        let event = Event::Enter(self.names.len(), is_item);
        self.events.push((calls, event));
        self.open.push((self.names.len(), is_fn));
        self.names.push(HashMap::new());
    }

    pub(crate) fn leave(&mut self, calls: usize) {
        self.events.push((calls, Event::Leave));
        self.open.pop();
    }

    pub(crate) fn depth(&self) -> usize {
        self.open.len()
    }

    pub(crate) fn in_fn(&self) -> bool {
        self.open.iter().any(|(_, is_fn)| *is_fn)
    }

    /// Bind `name` in the innermost scope.
    pub(crate) fn bind(&mut self, name: &str, binding: Binding) {
        if let Some(&(id, _)) = self.open.last() {
            self.bind_in(id, name, binding);
        }
    }

    /// Bind `name` in the innermost function, whatever blocks were opened inside it.
    pub(crate) fn bind_in_fn(&mut self, name: &str, binding: Binding) {
        if let Some(&(id, _)) = self.open.iter().rev().find(|(_, is_fn)| *is_fn) {
            self.bind_in(id, name, binding);
        }
    }

    /// Bind a nested function in the function around it.
    pub(crate) fn bind_nested_fn(&mut self, key: &NodeKey) {
        self.bind_in_fn(&key.2, Binding::Function(key.3.clone()));
    }

    /// Bind `name` where it was declared, or in the outermost scope.
    pub(crate) fn assign(&mut self, name: &str, binding: Binding) {
        let declared = self.open.iter().rev().map(|&(id, _)| id);
        let at = declared
            .into_iter()
            .find(|&id| self.names[id].contains_key(name))
            .or(self.open.first().map(|&(id, _)| id));
        if let Some(id) = at {
            self.bind_in(id, name, binding);
        }
    }

    fn bind_in(&mut self, id: usize, name: &str, binding: Binding) {
        let slot = self.names[id]
            .entry(name.to_string())
            .or_insert(Binding::Opaque);
        if binding.rank() > slot.rank() {
            *slot = binding;
        }
    }

    /// Settle the bare calls in `calls[first..]`, which are this file's, and drop those
    /// bound to a value nothing is known about. No [`CallTarget::Bare`] is left.
    pub(crate) fn resolve<T>(
        &self,
        calls: &mut Vec<T>,
        first: usize,
        raw: &BTreeMap<NodeKey, RawNode>,
        part: impl Fn(&mut T) -> (&NodeKey, &mut ResolvedCall),
    ) {
        // Each live binding with the number of items open around it.
        let mut live: HashMap<&str, Vec<(usize, &Binding)>> = HashMap::new();
        let mut open: Vec<(usize, bool)> = Vec::new();
        let mut items = 0;
        let mut events = self.events.iter().peekable();
        for (at, mut entry) in (first..).zip(calls.split_off(first)) {
            while let Some((_, event)) = events.next_if(|(upto, _)| *upto <= at) {
                match event {
                    Event::Enter(id, is_item) => {
                        items += usize::from(*is_item);
                        for (name, binding) in &self.names[*id] {
                            if !matches!(binding, Binding::Outer) {
                                live.entry(name).or_default().push((items, binding));
                            }
                        }
                        open.push((*id, *is_item));
                    }
                    Event::Leave => {
                        let Some((id, is_item)) = open.pop() else {
                            continue;
                        };
                        items -= usize::from(is_item);
                        for (name, binding) in &self.names[id] {
                            if !matches!(binding, Binding::Outer) {
                                live.get_mut(name.as_str()).and_then(Vec::pop);
                            }
                        }
                    }
                }
            }
            let (caller, call) = part(&mut entry);
            if call.target == CallTarget::Bare {
                let around = live.get(call.name.as_str()).into_iter().flatten().rev();
                let bound = around
                    .copied()
                    .find(|(at, b)| *at == items || matches!(b, Binding::Function(_)));
                if !settle(caller, call, bound.map(|(_, b)| b), raw) {
                    continue;
                }
            }
            calls.push(entry);
        }
    }
}

/// Turn a bare call into what its binding says; `false` when it must not become an edge.
fn settle(
    caller: &NodeKey,
    call: &mut ResolvedCall,
    bound: Option<&Binding>,
    raw: &BTreeMap<NodeKey, RawNode>,
) -> bool {
    match bound {
        None | Some(Binding::Outer) => call.target = CallTarget::FreeFunction,
        Some(Binding::Function(scope)) => {
            call.qualifier = Some(scope.clone());
            call.target = CallTarget::Local;
        }
        Some(Binding::OwnMethod { scope, name }) => {
            call.name.clone_from(name);
            call.qualifier = Some(scope.clone());
            call.same_scope_only = true;
            call.target = CallTarget::Any;
            // Outside a type there is no own method.
            return !scope.is_empty();
        }
        Some(Binding::Member {
            object,
            name,
            in_repo,
        }) => {
            let member = (caller.0.clone(), caller.1, name.clone(), object.clone());
            if !object.is_empty() && raw.contains_key(&member) {
                call.name.clone_from(name);
                call.qualifier = Some(object.clone());
                call.target = CallTarget::Local;
            } else {
                if !in_repo && *name != call.name {
                    return false;
                }
                call.target = CallTarget::Member;
                call.qualifier = Some(object.clone()).filter(|o| !o.is_empty());
                if *in_repo {
                    call.name.clone_from(name);
                    call.target = CallTarget::Exported;
                }
            }
        }
        Some(Binding::Opaque | Binding::Global) => return false,
    }
    true
}

/// Scope tracking for the frontends that read brace languages line by line (Rust, Go).
///
/// A `let` / `:=` binds from the end of its statement to the end of its block, so
/// `let total = total(&v);` still calls the function `total`.
#[derive(Default)]
pub(crate) struct BraceScopes {
    pub(crate) lexical: Lexical,
    /// Twice the brace depth below which each open scope ends, plus one for a statement's,
    /// which also ends at the next `case` of a `switch` around it.
    ends: Vec<i64>,
    /// Statements whose end was not reached yet, innermost last.
    pending: Vec<Statement>,
}

struct Statement {
    names: Vec<(String, Binding)>,
    depth: i64,
    parens: i64,
}

impl BraceScopes {
    /// Open the scope of a function whose body ends below `end`.
    pub(crate) fn enter_fn(&mut self, calls: usize, end: i64, params: &[String]) {
        self.lexical.enter_scope(calls, true, true);
        self.ends.push(2 * end);
        for name in params {
            self.lexical.bind(name, Binding::Opaque);
        }
    }

    /// Close a function whose body is on one line.
    pub(crate) fn leave_fn(&mut self, calls: usize) {
        self.lexical.leave(calls);
        self.ends.pop();
    }

    /// Account for one line, after its calls were recorded. `depth` is the brace depth
    /// before it, `names` what it binds; `ends_stmt` says whether a statement may end here.
    pub(crate) fn end_line(
        &mut self,
        calls: usize,
        line: &str,
        depth: i64,
        names: Vec<(String, Binding)>,
        ends_stmt: bool,
    ) {
        if self.ends.is_empty() {
            self.pending.clear();
            return;
        }
        let (mut now, mut low) = (depth, depth);
        // Most lines have no brace; counting is much cheaper than following the depth.
        if line.bytes().filter(|b| matches!(b, b'{' | b'}')).count() > 0 {
            for b in line.bytes() {
                match b {
                    b'{' => now += 1,
                    b'}' => {
                        now -= 1;
                        low = low.min(now);
                    }
                    _ => {}
                }
            }
        }
        let is_case = line.starts_with("case ") || line.starts_with("default:");
        let floor = 2 * low + i64::from(!is_case);
        while self.ends.last().is_some_and(|end| floor < *end) {
            self.leave_fn(calls);
        }
        while self.pending.last().is_some_and(|s| low < s.depth) {
            self.pending.pop();
        }
        if self.ends.is_empty() {
            return;
        }
        if !names.is_empty() {
            self.pending.push(Statement {
                names,
                depth,
                parens: 0,
            });
        }
        if let Some(statement) = self.pending.last_mut() {
            for b in line.bytes() {
                statement.parens +=
                    i64::from(matches!(b, b'(' | b'[')) - i64::from(matches!(b, b')' | b']'));
            }
            if ends_stmt && now <= statement.depth && statement.parens <= 0 {
                let names = self.pending.pop().map(|s| s.names).unwrap_or_default();
                self.open_scope(calls, 2 * now + 1, names);
            }
        }
    }

    /// Bind `names` until the brace depth falls below `end`.
    pub(crate) fn open_block(&mut self, calls: usize, end: i64, names: Vec<(String, Binding)>) {
        self.open_scope(calls, 2 * end, names);
    }

    fn open_scope(&mut self, calls: usize, end: i64, names: Vec<(String, Binding)>) {
        if self.ends.is_empty() || names.is_empty() {
            return;
        }
        self.lexical.enter(calls, false);
        self.ends.push(end);
        for (name, binding) in names {
            self.lexical.bind(&name, binding);
        }
    }
}

/// The comma-separated parts of `list`, not splitting inside brackets.
pub(crate) fn split_top_level(list: &str) -> Vec<&str> {
    let (mut depth, mut start, mut parts) = (0i32, 0, Vec::new());
    for (at, b) in list.bytes().enumerate() {
        match b {
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth -= 1,
            b',' if depth <= 0 => {
                parts.push(&list[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&list[start..]);
    parts
}

/// The text between the first `(` of `sig` and its match, or the rest if it is not there.
pub(crate) fn param_list(sig: &str) -> &str {
    let Some(open) = sig.find('(') else {
        return "";
    };
    let list = &sig[open + 1..];
    let mut depth = 1;
    for (at, b) in list.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &list[..at];
                }
            }
            _ => {}
        }
    }
    list
}

/// The identifier `text` starts with, or `""`.
pub(crate) fn leading_ident(text: &str) -> &str {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    &text[..end]
}

pub(crate) fn is_ident(text: &str) -> bool {
    !text.is_empty() && leading_ident(text) == text && !text.as_bytes()[0].is_ascii_digit()
}
