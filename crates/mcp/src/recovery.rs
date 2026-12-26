//! What a caller should do after a rejected tool call.
//!
//! An error that only says "rejected" makes an agent guess, and each guess
//! costs a round trip. This module looks at the request again, on the error
//! path only, and names the mistake: which code, what was expected, an example
//! built from the operation's own schema, and the next call to make.
//!
//! It never decides whether a call is valid. The validator and the handlers
//! already rejected it; a request this module cannot explain keeps RUL-H010.

use crate::catalog::{self, OpDef};
use crate::json::{self, Value};
use crate::McpServer;

/// Longest name compared for a suggestion. Longer input is not a typo.
const MAX_TYPO_CHARS: usize = 64;

pub struct Recovery {
    pub code: &'static str,
    fields: Vec<(&'static str, Value)>,
}

impl Recovery {
    pub fn to_json(&self) -> Value {
        json::obj(self.fields.clone())
    }

    /// The same advice as text, for clients that show only the text block.
    pub fn to_text(&self) -> String {
        self.fields
            .iter()
            .map(|(name, value)| match value {
                Value::Str(s) => format!("\n{name}: {s}"),
                other => format!("\n{name}: {}", json::stringify(other)),
            })
            .collect()
    }
}

/// Explain a rejected `tools/call`, or `None` when the message says all there is.
pub fn diagnose(server: &McpServer, tool: &str, params: &Value) -> Option<Recovery> {
    match tool {
        "rulite.search" => None,
        "rulite.execute" => {
            let empty = Value::Obj(Vec::new());
            match params.get("op").and_then(Value::as_str) {
                Some(op) => diagnose_op(server, op, params.get("arguments").unwrap_or(&empty)),
                None => Some(missing_op(params)),
            }
        }
        direct => diagnose_op(server, direct, params),
    }
}

/// Why `tools/call` does not know `tool`, when it is an operation of the catalog.
pub fn unknown_tool_hint(tool: &str) -> String {
    match catalog::find_op(tool) {
        Some(op) => format!(
            " (it is an operation, not a tool: call rulite.execute with {})",
            json::stringify(&example_call(&op))
        ),
        None => " (tools: rulite.search, rulite.execute)".to_string(),
    }
}

fn missing_op(params: &Value) -> Recovery {
    let sent_elsewhere = ["operation", "name", "tool"]
        .into_iter()
        .find(|key| params.get(key).is_some());
    let mut fields = vec![(
        "expected",
        Value::Str("op: string, the operation name; arguments: object".into()),
    )];
    if let Some(key) = sent_elsewhere {
        fields.push(("did_you_mean", Value::Str(format!("op instead of {key}"))));
    }
    fields.push(("example", example_for("describe")));
    fields.push(("next", search_step("")));
    Recovery {
        code: "RUL-H013",
        fields,
    }
}

fn diagnose_op(server: &McpServer, name: &str, args: &Value) -> Option<Recovery> {
    let Some(op) = catalog::find_op(name) else {
        // Operations of a loaded pack have their own schema and messages.
        if server.has_dyn_op(name) {
            return None;
        }
        return Some(unknown_op(name));
    };
    if catalog::validate_args(&op, args).is_err() {
        return Some(invalid_arguments(&op, args));
    }
    unknown_handle(server, &op, args)
}

fn unknown_op(name: &str) -> Recovery {
    let ops = catalog::catalog();
    let mut fields = Vec::new();
    match closest(name, ops.iter().map(|op| op.name)) {
        Some(best) => {
            fields.push(("did_you_mean", Value::Str(best.into())));
            fields.push(("example", example_for(best)));
            fields.push(("next", search_step(best)));
        }
        None => fields.push(("next", search_step(""))),
    }
    Recovery {
        code: "RUL-H013",
        fields,
    }
}

fn invalid_arguments(op: &OpDef, args: &Value) -> Recovery {
    let expected = op
        .properties
        .iter()
        .map(|(name, schema)| {
            let kind = schema.get("type").and_then(Value::as_str).unwrap_or("any");
            let need = if op.required.contains(name) {
                "required"
            } else {
                "optional"
            };
            let about = schema
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            (
                name.to_string(),
                Value::Str(format!("{kind}, {need}: {about}")),
            )
        })
        .collect();
    let mut fields = Vec::new();
    if let Value::Obj(sent) = args {
        let renames: Vec<(String, Value)> = sent
            .iter()
            .filter(|(key, _)| !op.properties.iter().any(|(name, _)| name == key))
            .filter_map(|(key, _)| {
                let free = op.properties.iter().map(|(name, _)| *name);
                closest(key, free.filter(|name| args.get(name).is_none()))
                    .map(|best| (key.clone(), Value::Str(best.into())))
            })
            .collect();
        if !renames.is_empty() {
            fields.push(("did_you_mean", Value::Obj(renames)));
        }
    }
    fields.push(("expected", Value::Obj(expected)));
    fields.push(("example", example_call(op)));
    Recovery {
        code: "RUL-H014",
        fields,
    }
}

/// `handle`, `base`, `head` and `handles` name graphs, or documents for `doc_*`.
fn unknown_handle(server: &McpServer, op: &OpDef, args: &Value) -> Option<Recovery> {
    let docs = op.channel == "doc";
    let loaded = if docs {
        server.doc_handles()
    } else {
        server.graph_handles()
    };
    let known = |h: &str| loaded.iter().any(|(handle, _)| handle == h);
    let one = |key: &str| args.get(key).and_then(Value::as_str);
    let many = args.get("handles").and_then(Value::as_arr);
    let missing = ["handle", "base", "head"]
        .into_iter()
        .filter(|key| op.properties.iter().any(|(name, _)| name == key))
        .filter_map(one)
        .chain(many.into_iter().flatten().filter_map(Value::as_str))
        .any(|h| !known(h));
    if !missing {
        return None;
    }
    let ingest = if docs { "doc_ingest" } else { "graph_ingest" };
    let mut fields = vec![(
        "loaded_handles",
        Value::Obj(
            loaded
                .into_iter()
                .map(|(handle, root)| (handle, Value::Str(root)))
                .collect(),
        ),
    )];
    fields.push((
        "next",
        Value::Str(format!(
            "Use a loaded handle, or run {ingest} and use the handle it returns. Handles live only as long as this server process."
        )),
    ));
    fields.push(("example", example_for(ingest)));
    Some(Recovery {
        code: "RUL-H015",
        fields,
    })
}

fn search_step(query: &str) -> Value {
    json::obj(vec![
        ("name", Value::Str("rulite.search".into())),
        (
            "arguments",
            json::obj(vec![("query", Value::Str(query.into()))]),
        ),
    ])
}

fn example_for(op: &str) -> Value {
    example_call(&catalog::find_op(op).expect("a catalog operation"))
}

/// `{op, arguments}` holding every required argument, typed by the schema.
fn example_call(op: &OpDef) -> Value {
    let arguments = op
        .required
        .iter()
        .filter_map(|name| op.properties.iter().find(|(n, _)| n == name))
        .map(|(name, schema)| (name.to_string(), example_value(name, schema)))
        .collect();
    json::obj(vec![
        ("op", Value::Str(op.name.into())),
        ("arguments", Value::Obj(arguments)),
    ])
}

fn example_value(name: &str, schema: &Value) -> Value {
    match (name, schema.get("type").and_then(Value::as_str)) {
        ("handle" | "base", _) => Value::Str("g1".into()),
        ("head", _) => Value::Str("g2".into()),
        (_, Some("number")) => json::num(1.0),
        (_, Some("boolean")) => Value::Bool(true),
        (_, Some("object")) => Value::Obj(Vec::new()),
        (_, Some("array")) => {
            let item = schema.get("items").cloned().unwrap_or(Value::Null);
            Value::Arr(vec![example_value("item", &item)])
        }
        _ => Value::Str(format!("<{name}>")),
    }
}

/// The candidate `typed` most likely means: one name starts with the other, or
/// at most a third of the characters differ.
fn closest<'a>(typed: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let typed = typed.to_lowercase();
    if typed.is_empty() || typed.chars().count() > MAX_TYPO_CHARS {
        return None;
    }
    candidates
        .filter_map(|name| {
            let distance = edit_distance(&typed, name);
            let related = name.starts_with(&typed) || typed.starts_with(name);
            (related || distance * 3 <= name.len().max(3)).then_some((distance, name))
        })
        .min()
        .map(|(_, name)| name)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = diagonal + usize::from(ca != *cb);
            diagonal = row[j + 1];
            row[j + 1] = substitute.min(row[j] + 1).min(row[j + 1] + 1);
        }
    }
    row[b.len()]
}
