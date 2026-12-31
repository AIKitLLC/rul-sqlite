//! A rejected call must tell an agent how to continue, in both the structured
//! result and the text block, because a client may show only one of them.

use rulite_mcp::json::{self, Value};
use rulite_mcp::McpServer;

fn call(srv: &McpServer, tool: &str, arguments: &str) -> Value {
    let request = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":{},"arguments":{arguments}}}}}"#,
        json::stringify(&Value::Str(tool.into()))
    );
    json::parse(&srv.handle(&request).unwrap()).unwrap()
}

fn execute(srv: &McpServer, arguments: &str) -> Value {
    call(srv, "rulite.execute", arguments)
        .get("result")
        .expect("a tool result")
        .clone()
}

/// `(code, recovery)` of a rejected call; the text block must repeat the advice.
#[track_caller]
fn rejected(srv: &McpServer, arguments: &str) -> (String, Value) {
    let result = execute(srv, arguments);
    assert_eq!(
        result.get("isError"),
        Some(&Value::Bool(true)),
        "{result:?}"
    );
    let sc = result.get("structuredContent").unwrap();
    let recovery = sc.get("recovery").expect("recovery").clone();
    let text = result.get("content").and_then(Value::as_arr).unwrap()[0]
        .get("text")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert!(text.starts_with(sc.get("message").and_then(Value::as_str).unwrap()));
    let Value::Obj(fields) = &recovery else {
        panic!("recovery is not an object: {recovery:?}")
    };
    assert!(!fields.is_empty());
    for (name, _) in fields {
        assert!(
            text.contains(&format!("\n{name}: ")),
            "{name} not in {text}"
        );
    }
    let code = sc.get("code").and_then(Value::as_str).unwrap().to_string();
    (code, recovery)
}

fn at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |v, key| v.get(key))
        .and_then(Value::as_str)
}

fn temp_dir(tag: &str, file: &str, source: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rulite-recovery-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), source).unwrap();
    dir
}

#[test]
fn a_mistyped_operation_names_the_closest_one() {
    let srv = McpServer::new(0);
    for (typed, meant) in [
        ("graph_explor", "graph_explore"),
        ("graph_lokup", "graph_lookup"),
        ("GRAPH_INGEST", "graph_ingest"),
        ("arcade_reports", "arcade_report"),
    ] {
        let (code, r) = rejected(&srv, &format!(r#"{{"op":"{typed}"}}"#));
        assert_eq!(code, "RUL-H013");
        assert_eq!(at(&r, &["did_you_mean"]), Some(meant), "{typed}");
        assert_eq!(at(&r, &["example", "op"]), Some(meant));
    }
}

#[test]
fn an_unrelated_operation_gets_no_guess() {
    let srv = McpServer::new(0);
    for typed in ["ask_everything_please", "", "💥", &"g".repeat(5000)] {
        let (code, r) = rejected(&srv, &format!(r#"{{"op":"{typed}"}}"#));
        assert_eq!(code, "RUL-H013");
        assert_eq!(r.get("did_you_mean"), None, "{r:?}");
        assert_eq!(at(&r, &["next", "name"]), Some("rulite.search"));
    }
}

#[test]
fn a_missing_op_shows_the_call_shape() {
    let srv = McpServer::new(0);
    let (code, r) = rejected(&srv, r#"{"name":"describe"}"#);
    assert_eq!(code, "RUL-H013");
    assert_eq!(at(&r, &["did_you_mean"]), Some("op instead of name"));
    assert_eq!(at(&r, &["example", "op"]), Some("describe"));
}

#[test]
fn wrong_arguments_name_the_right_ones() {
    let srv = McpServer::new(0);
    for args in [
        r#"{"handle":"g1","q":"x"}"#,
        r#"{"handle":"g1"}"#,
        r#"{"handle":"g1","query":"x","depth":"two"}"#,
    ] {
        let (code, r) = rejected(
            &srv,
            &format!(r#"{{"op":"graph_explore","arguments":{args}}}"#),
        );
        assert_eq!(code, "RUL-H014", "{args}");
        assert!(at(&r, &["expected", "query"])
            .unwrap()
            .starts_with("string, required"));
        assert!(at(&r, &["expected", "depth"])
            .unwrap()
            .starts_with("number, optional"));
        assert!(at(&r, &["example", "arguments", "query"]).is_some());
        let renamed = args.contains("\"q\"").then_some("query");
        assert_eq!(at(&r, &["did_you_mean", "q"]), renamed);
    }
}

#[test]
fn an_unknown_handle_lists_the_loaded_ones() {
    let srv = McpServer::new(0);
    let explore = r#"{"op":"graph_explore","arguments":{"handle":"g9","query":"x"}}"#;
    let (code, r) = rejected(&srv, explore);
    assert_eq!(code, "RUL-H015");
    assert_eq!(r.get("loaded_handles"), Some(&Value::Obj(vec![])));
    assert_eq!(at(&r, &["example", "op"]), Some("graph_ingest"));

    let dir = temp_dir("handles", "a.rs", "pub fn f() {}\n");
    let root = dir.to_str().unwrap();
    srv.graph_ingest(root, "rust").unwrap();
    let (_, r) = rejected(&srv, explore);
    assert_eq!(at(&r, &["loaded_handles", "g1"]), Some(root));
    let delta = r#"{"op":"arcade_delta","arguments":{"base":"g1","head":"g7"}}"#;
    assert_eq!(rejected(&srv, delta).0, "RUL-H015");
    let docs = r#"{"op":"doc_search","arguments":{"handle":"g1","query":"x"}}"#;
    let (code, r) = rejected(&srv, docs);
    assert_eq!(code, "RUL-H015");
    assert_eq!(at(&r, &["example", "op"]), Some("doc_ingest"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Copying an example must never lead to another schema error.
#[test]
fn every_example_passes_the_schema_it_came_from() {
    let srv = McpServer::new(0);
    for op in rulite_mcp::catalog::catalog() {
        let bad = format!(r#"{{"op":"{}","arguments":{{"zzz_unknown":1}}}}"#, op.name);
        let (code, r) = rejected(&srv, &bad);
        assert_eq!(code, "RUL-H014", "{}", op.name);
        let example = r.get("example").unwrap();
        assert_eq!(at(example, &["op"]), Some(op.name));
        rulite_mcp::catalog::validate_args(&op, example.get("arguments").unwrap())
            .unwrap_or_else(|e| panic!("{}: {e}", op.name));
    }
}

#[test]
fn a_precise_rejection_keeps_its_own_message() {
    let srv = McpServer::new(8);
    let result = execute(
        &srv,
        r#"{"op":"graph_ingest","arguments":{"path":"/nope-rulite"}}"#,
    );
    let sc = result.get("structuredContent").unwrap();
    assert_eq!(at(sc, &["code"]), Some("RUL-H010"));
    assert_eq!(sc.get("recovery"), None);
}

#[test]
fn an_operation_called_as_a_tool_is_shown_how_to_run_it() {
    let srv = McpServer::new(0);
    let message = |tool: &str| {
        at(&call(&srv, tool, "{}"), &["error", "message"])
            .unwrap()
            .to_string()
    };
    let hint = message("graph_explore");
    assert!(hint.contains("rulite.execute") && hint.contains(r#""op":"graph_explore""#));
    assert!(message("nope").contains("rulite.search"));
}

#[test]
fn an_empty_graph_says_so_and_names_the_language_it_found() {
    let srv = McpServer::new(0);
    let dir = temp_dir("empty", "a.rs", "pub fn f() {}\n");
    let root = dir.to_str().unwrap();
    let wrong = srv.graph_ingest(root, "go").unwrap();
    let warning = at(&wrong, &["warning"]).unwrap();
    assert!(
        warning.contains("rust") && warning.contains("auto"),
        "{warning}"
    );
    let right = srv.graph_ingest(root, "rust").unwrap();
    assert_eq!(right.get("warning"), None);

    std::fs::remove_file(dir.join("a.rs")).unwrap();
    let none = srv.graph_ingest(root, "auto").unwrap();
    assert!(at(&none, &["warning"]).unwrap().contains("check the path"));
    std::fs::remove_dir_all(&dir).unwrap();
}
