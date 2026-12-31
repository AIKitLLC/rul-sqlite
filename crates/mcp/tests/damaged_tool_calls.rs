//! Damaged or malformed tool calls must fail closed (issue #468).
//!
//! A misplaced, misspelled or nested field used to be ignored, so the call ran
//! with defaults and reported success. Fragments of a damaged message must not
//! run as independent requests either.

use rulite_mcp::json::{self, Value};
use rulite_mcp::McpServer;

fn send(line: &str) -> Value {
    let resp = McpServer::new(8).handle(line).expect("a response");
    json::parse(&resp).expect("valid JSON response")
}

fn call(params: &str) -> Value {
    send(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{params}}}"#
    ))
}

fn error_code(resp: &Value) -> Option<f64> {
    resp.get("error")?.get("code")?.as_f64()
}

/// Text of a tool-level error, or `None` when the tool reported success.
fn tool_error(resp: &Value) -> Option<String> {
    let result = resp.get("result")?;
    if result.get("isError") != Some(&Value::Bool(true)) {
        return None;
    }
    let text = result.get("content")?.as_arr()?.first()?.get("text")?;
    text.as_str().map(String::from)
}

#[test]
fn execute_rejects_operation_arguments_outside_arguments() {
    for (envelope, field) in [
        // Operation argument placed beside `op`.
        (r#"{"op":"bp_search","k":1}"#, "k"),
        // Misspelled `arguments`.
        (r#"{"op":"bp_search","argument":{"k":1}}"#, "argument"),
        // A second call nested beside `op`.
        (
            r#"{"op":"describe","params":{"name":"rulite.execute","arguments":{"op":"sql_query"}}}"#,
            "params",
        ),
    ] {
        let resp = call(&format!(
            r#"{{"name":"rulite.execute","arguments":{envelope}}}"#
        ));
        let msg = tool_error(&resp).unwrap_or_else(|| panic!("{envelope} must fail: {resp:?}"));
        assert!(msg.contains(&format!("{field:?}")), "{envelope}: {msg}");
        assert!(msg.contains("rulite.execute"), "{envelope}: {msg}");
    }
}

#[test]
fn search_rejects_unknown_arguments() {
    let resp =
        call(r#"{"name":"rulite.search","arguments":{"query":"","chanel":"sql","limit":2}}"#);
    let msg = tool_error(&resp).expect("misspelled channel must fail");
    assert!(msg.contains("\"chanel\""), "{msg}");
}

#[test]
fn meta_tools_accept_every_advertised_argument() {
    for params in [
        r#"{"name":"rulite.search","arguments":{"query":"","channel":"sql","limit":2}}"#,
        r#"{"name":"rulite.execute","arguments":{"op":"describe"}}"#,
        r#"{"name":"rulite.execute","arguments":{"op":"describe","arguments":{}}}"#,
    ] {
        let resp = call(params);
        assert!(resp.get("result").is_some(), "{params}: {resp:?}");
        assert_eq!(tool_error(&resp), None, "{params}");
    }
}

#[test]
fn request_fragments_and_merged_messages_are_invalid_requests() {
    for line in [
        // The inner text of a damaged message, on a line of its own.
        r#"{"id":1,"method":"tools/call","params":{"name":"rulite.execute","arguments":{"op":"describe"}}}"#,
        r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":2.0,"id":1,"method":"ping"}"#,
        // A response and a request merged into one object.
        r#"{"jsonrpc":"2.0","id":1,"result":{},"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":1,"message":"x"},"method":"ping"}"#,
    ] {
        let resp = send(line);
        assert_eq!(error_code(&resp), Some(-32600.0), "{line}: {resp:?}");
        assert_eq!(resp.get("id").and_then(Value::as_f64), Some(1.0), "{line}");
    }
}

#[test]
fn unicode_escape_requires_four_hex_digits() {
    for bad in [r#""\u+041""#, r#""\u-041""#, r#""\u 041""#, r#""\u004""#] {
        assert!(json::parse(bad).is_err(), "{bad} must be rejected");
    }
    assert_eq!(json::parse(r#""\u00e9""#), Ok(Value::Str("é".into())));
    assert_eq!(json::parse(r#""\u00E9""#), Ok(Value::Str("é".into())));
}
