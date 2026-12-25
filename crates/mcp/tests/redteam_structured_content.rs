//! Red-team acceptance tests for issue #454:
//! `graph_explore` must expose its `matches` in `structuredContent`,
//! equal (same ids, same order) to the matches in the text block —
//! through both the `rulite.execute` meta tool and the direct tool.
//!
//! Budget semantics under test: `budget_bytes` caps the TEXT block;
//! structured `matches` mirror exactly the same budget-truncated
//! match list, never a larger set.
//!
//! Run: cargo test -p rulite-mcp --test redteam_structured_content -- --include-ignored

use std::fs;

use rulite_mcp::catalog::DirectToolsMode;
use rulite_mcp::json::{self, Value};
use rulite_mcp::McpServer;

fn rpc(srv: &McpServer, id: u64, method: &str, params: Value) -> Value {
    let req = json::obj(vec![
        ("jsonrpc", Value::Str("2.0".into())),
        ("id", json::num(id as f64)),
        ("method", Value::Str(method.into())),
        ("params", params),
    ]);
    let resp = srv.handle(&json::stringify(&req)).unwrap();
    json::parse(&resp).unwrap()
}

/// Call one catalog op through the `rulite.execute` meta tool and
/// return the full tool result (`content` + `structuredContent`).
fn exec_meta(srv: &McpServer, id: u64, op: &str, args: Value) -> Value {
    let resp = rpc(
        srv,
        id,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("rulite.execute".into())),
            (
                "arguments",
                json::obj(vec![("op", Value::Str(op.into())), ("arguments", args)]),
            ),
        ]),
    );
    let result = resp.get("result").unwrap().clone();
    assert_eq!(
        result.get("isError"),
        Some(&Value::Bool(false)),
        "op {op} errored: {result:?}"
    );
    result
}

/// Call one op through its direct tool (`--expose-direct-tools`).
fn exec_direct(srv: &McpServer, id: u64, op: &str, args: Value) -> Value {
    let resp = rpc(
        srv,
        id,
        "tools/call",
        json::obj(vec![("name", Value::Str(op.into())), ("arguments", args)]),
    );
    let result = resp.get("result").unwrap().clone();
    assert_eq!(
        result.get("isError"),
        Some(&Value::Bool(false)),
        "direct op {op} errored: {result:?}"
    );
    result
}

fn text_block(result: &Value) -> String {
    result.get("content").and_then(Value::as_arr).unwrap()[0]
        .get("text")
        .and_then(Value::as_str)
        .unwrap()
        .to_string()
}

/// Ingest a small Rust fixture with several `sample*` symbols and
/// return (server, handle). Caller picks the server flavour.
fn fixture(srv: &McpServer, tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!("rulite-mcp-454-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn sample_alpha() { sample_beta(); }\n\
         pub fn sample_beta() { sample_gamma(); }\n\
         pub fn sample_gamma() {}\n\
         pub fn sample_delta() { sample_alpha(); }\n\
         pub fn unrelated() {}\n",
    )
    .unwrap();
    let r = exec_meta(
        srv,
        1,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(dir.to_str().unwrap().into())),
            ("lang", Value::Str("rust".into())),
        ]),
    );
    let sc = r.get("structuredContent").unwrap().clone();
    let _ = fs::remove_dir_all(&dir);
    sc.get("handle")
        .and_then(Value::as_str)
        .unwrap()
        .to_string()
}

/// The core assertion of #454: structuredContent.matches exists and
/// equals the text block's matches (ids + names, in order), and the
/// `returned` counter agrees with both.
fn assert_matches_mirrored(result: &Value, ctx: &str) -> Vec<Value> {
    let sc = result
        .get("structuredContent")
        .unwrap_or_else(|| panic!("{ctx}: no structuredContent in {result:?}"));
    let s_matches: Vec<Value> = sc
        .get("matches")
        .and_then(Value::as_arr)
        .unwrap_or_else(|| panic!("{ctx}: structuredContent has no matches array: {sc:?}"))
        .to_vec();
    let text = text_block(result);
    let parsed = json::parse(&text).unwrap();
    let t_matches: Vec<Value> = parsed
        .get("matches")
        .and_then(Value::as_arr)
        .unwrap_or_else(|| panic!("{ctx}: text block has no matches array: {text}"))
        .to_vec();
    assert_eq!(
        s_matches.len(),
        t_matches.len(),
        "{ctx}: structured/text match counts differ"
    );
    assert_eq!(
        sc.get("returned").and_then(Value::as_f64),
        Some(s_matches.len() as f64),
        "{ctx}: returned counter disagrees with structured matches"
    );
    for (i, (s, t)) in s_matches.iter().zip(t_matches.iter()).enumerate() {
        assert_eq!(
            s.get("id").and_then(Value::as_f64),
            t.get("id").and_then(Value::as_f64),
            "{ctx}: match[{i}] id differs structured vs text"
        );
        assert_eq!(
            s.get("name").and_then(Value::as_str),
            t.get("name").and_then(Value::as_str),
            "{ctx}: match[{i}] name differs structured vs text"
        );
        assert!(
            s.get("fqn").and_then(Value::as_str).is_some(),
            "{ctx}: match[{i}] missing fqn in structuredContent"
        );
    }
    s_matches
}

#[test]
fn meta_tool_graph_explore_structured_content_carries_matches() {
    let srv = McpServer::new(8);
    let h = fixture(&srv, "meta");
    let r = exec_meta(
        &srv,
        2,
        "graph_explore",
        json::obj(vec![
            ("handle", Value::Str(h)),
            ("query", Value::Str("sample".into())),
        ]),
    );
    let matches = assert_matches_mirrored(&r, "meta tool");
    assert!(
        matches.len() >= 2,
        "expected >=2 sample matches, got {}",
        matches.len()
    );
}

#[test]
fn direct_tool_graph_explore_structured_content_carries_matches() {
    let srv = McpServer::new(8).with_direct_tools(DirectToolsMode::Codegraph);
    let h = fixture(&srv, "direct");
    let r = exec_direct(
        &srv,
        2,
        "graph_explore",
        json::obj(vec![
            ("handle", Value::Str(h)),
            ("query", Value::Str("sample".into())),
        ]),
    );
    let matches = assert_matches_mirrored(&r, "direct tool");
    assert!(matches.len() >= 2);
}

#[test]
fn budget_truncated_graph_explore_structured_matches_stay_within_text_set() {
    let srv = McpServer::new(8);
    let h = fixture(&srv, "budget");
    // Minimum budget: the text block is truncated hard; structured
    // matches must be exactly that same truncated set, not more.
    let r = exec_meta(
        &srv,
        2,
        "graph_explore",
        json::obj(vec![
            ("handle", Value::Str(h)),
            ("query", Value::Str("sample".into())),
            ("budget_bytes", json::num(512.0)),
        ]),
    );
    let sc = r.get("structuredContent").unwrap().clone();
    assert_eq!(
        sc.get("budget_truncated"),
        Some(&Value::Bool(true)),
        "min-budget explore should report budget_truncated: {sc:?}"
    );
    assert_matches_mirrored(&r, "budget-truncated");
}

#[test]
fn hostile_queries_do_not_break_structured_matches() {
    let srv = McpServer::new(8);
    let h = fixture(&srv, "hostile");
    for (i, q) in [
        "\"; DROP TABLE nodes; --",
        "sample\\",
        "💥 sample",
        "a".repeat(4096).as_str(),
    ]
    .iter()
    .enumerate()
    {
        let r = exec_meta(
            &srv,
            10 + i as u64,
            "graph_explore",
            json::obj(vec![
                ("handle", Value::Str(h.clone())),
                ("query", Value::Str((*q).into())),
            ]),
        );
        // Whatever the match count (possibly 0), structured and text
        // must agree and structuredContent.matches must be present.
        assert_matches_mirrored(&r, &format!("hostile query {q:?}"));
    }
}

/// Control: ops named in #454 as already-correct keep their payload
/// in structuredContent (graph_lookup nodes).
#[test]
fn control_graph_lookup_structured_content_has_nodes() {
    let srv = McpServer::new(8);
    let h = fixture(&srv, "control-lookup");
    let r = exec_meta(
        &srv,
        2,
        "graph_lookup",
        json::obj(vec![
            ("handle", Value::Str(h)),
            ("name", Value::Str("sample_alpha".into())),
            ("exact", Value::Bool(true)),
        ]),
    );
    let sc = r.get("structuredContent").unwrap();
    let nodes = sc.get("nodes").and_then(Value::as_arr).unwrap();
    assert_eq!(nodes.len(), 1);
}

/// Control: an unmatched query still yields a present structured
/// matches array that mirrors the text block exactly (the semantic
/// fallback may return candidates, so the count itself is whatever
/// the text block says — the two surfaces must agree).
#[test]
fn control_unmatched_query_structured_matches_mirror_text() {
    let srv = McpServer::new(8);
    let h = fixture(&srv, "control-empty");
    let r = exec_meta(
        &srv,
        2,
        "graph_explore",
        json::obj(vec![
            ("handle", Value::Str(h)),
            ("query", Value::Str("zzz_no_such_symbol_zzz".into())),
        ]),
    );
    let sc = r.get("structuredContent").unwrap();
    assert!(
        sc.get("matches").and_then(Value::as_arr).is_some(),
        "matches array must be present even for an unmatched query: {sc:?}"
    );
    assert_matches_mirrored(&r, "unmatched-query control");
}
