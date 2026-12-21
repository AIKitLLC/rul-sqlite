//! Fast in-process + stdio tests for `--expose-direct-tools` (#234 P1-3).

use std::io::Write;
use std::process::{Command, Stdio};

use rulite_mcp::catalog::{self, DirectToolsMode, DIRECT_CODEGRAPH_OPS};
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

fn tool_names(srv: &McpServer) -> Vec<String> {
    let resp = rpc(srv, 1, "tools/list", json::obj(vec![]));
    let tools = resp
        .get("result")
        .unwrap()
        .get("tools")
        .unwrap()
        .as_arr()
        .unwrap();
    tools
        .iter()
        .map(|t| t.get("name").unwrap().as_str().unwrap().to_string())
        .collect()
}

#[test]
fn default_mode_exposes_only_meta_tools_and_refuses_direct_calls() {
    let srv = McpServer::new(0);
    assert_eq!(srv.direct_tools_mode(), DirectToolsMode::Off);
    assert_eq!(tool_names(&srv), vec!["rulite.search", "rulite.execute"]);

    let err = rpc(
        &srv,
        2,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("graph_ingest".into())),
            ("arguments", json::obj(vec![])),
        ]),
    );
    let err_obj = err.get("error").unwrap();
    assert_eq!(err_obj.get("code").unwrap().as_f64(), Some(-32602.0));
    assert!(err_obj
        .get("message")
        .unwrap()
        .as_str()
        .unwrap()
        .contains("unknown tool"));
}

#[test]
fn codegraph_direct_mode_matches_meta_execute_bit_for_bit() {
    let srv = McpServer::new(0).with_direct_tools(DirectToolsMode::Codegraph);
    let names = tool_names(&srv);
    assert_eq!(names.len(), 2 + DIRECT_CODEGRAPH_OPS.len());
    assert_eq!(names[0], "rulite.search");
    assert_eq!(names[1], "rulite.execute");
    for expected in DIRECT_CODEGRAPH_OPS {
        assert!(
            names.iter().any(|n| n == expected),
            "missing direct op {expected}"
        );
    }

    // Non-codegraph op must remain refused on direct call in Codegraph mode.
    let refused = rpc(
        &srv,
        2,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("describe".into())),
            ("arguments", json::obj(vec![])),
        ]),
    );
    assert_eq!(
        refused.get("error").unwrap().get("code").unwrap().as_f64(),
        Some(-32602.0)
    );

    // Tiny temp fixture keeps this test under 5 ms.
    let dir = std::env::temp_dir().join(format!("rulite_direct_tools_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn alpha() -> i32 { beta() }\npub fn beta() -> i32 { 1 }\n",
    )
    .unwrap();
    let path_str = dir.to_string_lossy().into_owned();

    let direct_ing = rpc(
        &srv,
        3,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("graph_ingest".into())),
            (
                "arguments",
                json::obj(vec![
                    ("path", Value::Str(path_str.clone())),
                    ("lang", Value::Str("rust".into())),
                ]),
            ),
        ]),
    );
    let direct_h = direct_ing
        .get("result")
        .unwrap()
        .get("structuredContent")
        .unwrap()
        .get("handle")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let direct_rep = rpc(
        &srv,
        4,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("arcade_report".into())),
            (
                "arguments",
                json::obj(vec![("handle", Value::Str(direct_h))]),
            ),
        ]),
    );

    let meta_ing = rpc(
        &srv,
        5,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("rulite.execute".into())),
            (
                "arguments",
                json::obj(vec![
                    ("op", Value::Str("graph_ingest".into())),
                    (
                        "arguments",
                        json::obj(vec![
                            ("path", Value::Str(path_str)),
                            ("lang", Value::Str("rust".into())),
                        ]),
                    ),
                ]),
            ),
        ]),
    );
    let meta_h = meta_ing
        .get("result")
        .unwrap()
        .get("structuredContent")
        .unwrap()
        .get("handle")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let meta_rep = rpc(
        &srv,
        6,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("rulite.execute".into())),
            (
                "arguments",
                json::obj(vec![
                    ("op", Value::Str("arcade_report".into())),
                    ("arguments", json::obj(vec![("handle", Value::Str(meta_h))])),
                ]),
            ),
        ]),
    );

    // Bit-identical verbatim report text and structuredContent.
    let direct_res = direct_rep.get("result").unwrap();
    let meta_res = meta_rep.get("result").unwrap();
    assert_eq!(
        direct_res.get("content").unwrap().as_arr().unwrap()[0]
            .get("text")
            .unwrap(),
        meta_res.get("content").unwrap().as_arr().unwrap()[0]
            .get("text")
            .unwrap()
    );
    assert_eq!(
        direct_res
            .get("structuredContent")
            .unwrap()
            .get("report_json")
            .unwrap(),
        meta_res
            .get("structuredContent")
            .unwrap()
            .get("report_json")
            .unwrap()
    );

    // Strict schema validation still rejects unknown arguments on direct tools.
    let bad_arg = rpc(
        &srv,
        7,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("graph_ingest".into())),
            (
                "arguments",
                json::obj(vec![
                    ("path", Value::Str(".".into())),
                    ("bogus_flag", Value::Bool(true)),
                ]),
            ),
        ]),
    );
    assert_eq!(
        bad_arg.get("result").unwrap().get("isError").unwrap(),
        &Value::Bool(true)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn all_direct_mode_and_cli_flag_stdio_roundtrip() {
    let srv = McpServer::new(0).with_direct_tools(DirectToolsMode::All);
    let names = tool_names(&srv);
    assert_eq!(names.len(), 2 + catalog::catalog().len());

    let direct_desc = rpc(
        &srv,
        2,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("describe".into())),
            ("arguments", json::obj(vec![])),
        ]),
    );
    let meta_desc = rpc(
        &srv,
        3,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("rulite.execute".into())),
            (
                "arguments",
                json::obj(vec![
                    ("op", Value::Str("describe".into())),
                    ("arguments", json::obj(vec![])),
                ]),
            ),
        ]),
    );
    assert_eq!(
        direct_desc
            .get("result")
            .unwrap()
            .get("structuredContent")
            .unwrap(),
        meta_desc
            .get("result")
            .unwrap()
            .get("structuredContent")
            .unwrap()
    );

    // Verify CLI flag `--expose-direct-tools` over real stdio binary.
    let bin = env!("CARGO_BIN_EXE_rulite-mcp");
    let mut child = Command::new(bin)
        .args(["--rows", "0", "--expose-direct-tools"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"params\":{{}}}}"
        )
        .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let resp = json::parse(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let cli_tools = resp
        .get("result")
        .unwrap()
        .get("tools")
        .unwrap()
        .as_arr()
        .unwrap();
    assert_eq!(cli_tools.len(), 2 + DIRECT_CODEGRAPH_OPS.len());
}
