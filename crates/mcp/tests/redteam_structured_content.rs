//! Red team (#454): `structuredContent` must carry the same answer as the text block.
//!
//! MCP clients may read either one. An op whose payload is only in the text
//! looks empty to a client that reads `structuredContent`.
//!
//! `#[ignore]`d probes fail today (run with `-- --include-ignored`). A fix drops
//! the marker, never the assertion.

use rulite_mcp::catalog::DirectToolsMode;
use rulite_mcp::json::{self, Value};
use rulite_mcp::McpServer;

const SRC: &str = "pub struct A;\nimpl A {\n    pub fn sample(&self) { self.reset() }\n    pub fn reset(&self) {}\n}\npub fn sample_all(a: &A) { a.sample() }\n";

/// A server holding one tiny ingested graph.
fn server(tag: &str) -> (McpServer, String) {
    let dir = std::env::temp_dir().join(format!("rulite-redteam-sc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("crates/a/src")).unwrap();
    std::fs::write(dir.join("crates/a/src/lib.rs"), SRC).unwrap();
    let srv = McpServer::new(0).with_direct_tools(DirectToolsMode::Codegraph);
    let handle = srv
        .graph_ingest(dir.to_str().unwrap(), "rust")
        .unwrap()
        .get("handle")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    let _ = std::fs::remove_dir_all(&dir);
    (srv, handle)
}

fn call_tool(srv: &McpServer, name: &str, arguments: Value) -> Value {
    let req = json::obj(vec![
        ("jsonrpc", Value::Str("2.0".into())),
        ("id", json::num(1.0)),
        ("method", Value::Str("tools/call".into())),
        (
            "params",
            json::obj(vec![
                ("name", Value::Str(name.into())),
                ("arguments", arguments),
            ]),
        ),
    ]);
    let resp = json::parse(&srv.handle(&json::stringify(&req)).unwrap()).unwrap();
    resp.get("result").expect("tool result").clone()
}

/// `(text parsed as JSON, structuredContent)` of one op via `rulite.execute`.
fn execute(srv: &McpServer, op: &str, arguments: Value) -> (Value, Value) {
    split(&call_tool(
        srv,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str(op.into())),
            ("arguments", arguments),
        ]),
    ))
}

fn split(result: &Value) -> (Value, Value) {
    let text = result.get("content").and_then(Value::as_arr).unwrap()[0]
        .get("text")
        .and_then(Value::as_str)
        .unwrap();
    (
        json::parse(text).unwrap_or_else(|e| panic!("text is not JSON ({e:?}): {text}")),
        result.get("structuredContent").unwrap().clone(),
    )
}

fn explore_args(handle: &str, query: &str, budget: f64) -> Value {
    json::obj(vec![
        ("handle", Value::Str(handle.into())),
        ("query", Value::Str(query.into())),
        ("depth", json::num(2.0)),
        ("budget_bytes", json::num(budget)),
    ])
}

#[track_caller]
fn assert_same_matches(text: &Value, sc: &Value) {
    let want = text.get("matches").expect("text has matches");
    let got = sc
        .get("matches")
        .expect("structuredContent has no `matches`: the answer is only in the text block");
    assert_eq!(json::stringify(got), json::stringify(want));
}

#[test]
#[ignore = "known gap #454: graph_explore matches missing from structuredContent"]
fn explore_structured_content_carries_the_matches() {
    let (srv, h) = server("full");
    let (text, sc) = execute(&srv, "graph_explore", explore_args(&h, "sample", 8192.0));
    assert_same_matches(&text, &sc);
}

#[test]
#[ignore = "known gap #454: graph_explore matches missing from structuredContent"]
fn explore_direct_tool_carries_the_matches() {
    let (srv, h) = server("direct");
    let (text, sc) = split(&call_tool(
        &srv,
        "graph_explore",
        explore_args(&h, "sample", 8192.0),
    ));
    assert_same_matches(&text, &sc);
}

#[test]
#[ignore = "known gap #454: graph_explore matches missing from structuredContent"]
fn explore_truncated_by_budget_carries_the_same_matches() {
    let (srv, h) = server("budget");
    let (text, sc) = execute(&srv, "graph_explore", explore_args(&h, "sample", 512.0));
    assert_same_matches(&text, &sc);
}

#[test]
#[ignore = "known gap #454: graph_explore matches missing from structuredContent"]
fn explore_hostile_queries_carry_the_same_matches() {
    let (srv, h) = server("hostile");
    for q in ["\"}],\"matches\":[]", "\\u0000", "💥 sample", "zzz_none"] {
        let (text, sc) = execute(&srv, "graph_explore", explore_args(&h, q, 8192.0));
        assert_same_matches(&text, &sc);
    }
}

#[test]
fn control_explore_counters_agree_with_the_text() {
    let (srv, h) = server("counters");
    let (text, sc) = execute(&srv, "graph_explore", explore_args(&h, "sample", 8192.0));
    let n = text.get("matches").and_then(Value::as_arr).unwrap().len();
    assert!(n > 0, "fixture must match");
    assert_eq!(sc.get("returned").and_then(Value::as_f64), Some(n as f64));
    for k in [
        "query",
        "depth",
        "total_candidates",
        "returned",
        "budget_bytes",
    ] {
        assert_eq!(
            json::stringify(text.get(k).unwrap()),
            json::stringify(sc.get(k).unwrap()),
            "{k}"
        );
    }
}

/// The other ops that return verbatim text do put it in `structuredContent`,
/// as a JSON string. Pins that `graph_explore` is the odd one out.
#[test]
fn control_verbatim_report_ops_embed_their_payload() {
    let (srv, h) = server("verbatim");
    let handle = || ("handle", Value::Str(h.clone()));
    let pair = || {
        json::obj(vec![
            ("base", Value::Str(h.clone())),
            ("head", Value::Str(h.clone())),
        ])
    };
    for (op, args, key) in [
        ("arcade_report", json::obj(vec![handle()]), "report_json"),
        ("arcade_delta", pair(), "delta_json"),
        ("arcade_analyze", json::obj(vec![handle()]), "analysis_json"),
    ] {
        let (text, sc) = execute(&srv, op, args);
        let embedded = sc.get(key).and_then(Value::as_str).unwrap_or("");
        assert_eq!(
            json::stringify(&json::parse(embedded).expect(op)),
            json::stringify(&text),
            "{op}.{key}"
        );
    }
}
