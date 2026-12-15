use rulite_mcp::{
    explain,
    json::{self, Value},
    McpServer,
};
use std::process::Command;

#[test]
fn lookup_offline_and_verify_every_repair() {
    let out = Command::new(env!("CARGO_BIN_EXE_rulite-mcp"))
        .args(["explain", "RUL-E022", "--json"])
        .env("RULITE_MCP_PACKS", "missing.json")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        json::parse(std::str::from_utf8(&out.stdout).unwrap()).unwrap(),
        explain("RUL-E022").unwrap()
    );
    assert!(explain("RUL-E000").is_none());
    let mut tested = 0;
    for line in rulite_engine::ERROR_CATALOG.lines() {
        let id = line.split('|').next().unwrap();
        let entry = explain(id).unwrap();
        let repair = entry.get("verified_repair").unwrap();
        if repair == &Value::Null {
            continue;
        }
        let source = |k| repair.get(k).unwrap().as_str().unwrap();
        assert!(rulite_engine::assemble_rul(source("before"))
            .unwrap_err()
            .starts_with(&format!("[{id}]")));
        rulite_engine::assemble_rul(source("after")).unwrap();
        tested += 1;
    }
    assert!(tested > 0);
}

#[test]
fn rejection_codes_survive_mcp() {
    let server = McpServer::new(8);
    let sample = include_str!("../SKILL.md")
        .split_once("```rul\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    for (source, code) in [
        ("".to_string(), "RUL-E015"),
        (sample.replace("read(0,1)", "read(0,2)"), "RUL-E022"),
        (sample.replace("len=8", "len=9"), "RUL-H005"),
        (sample.replace("cap 0x0", "cap 0x1"), "RUL-H001"),
    ] {
        let request=r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"rulite.execute","arguments":{"op":"run_rul","arguments":{"source":SOURCE,"columns":["amount"]}}}}"#.replace("SOURCE",&json::stringify(&Value::Str(source)));
        let response = json::parse(&server.handle(&request).unwrap()).unwrap();
        let result = response.get("result").unwrap();
        assert_eq!(result.get("isError"), Some(&Value::Bool(true)));
        assert_eq!(
            result
                .get("structuredContent")
                .unwrap()
                .get("code")
                .unwrap()
                .as_str(),
            Some(code),
            "{response:?}"
        );
    }
}
