//! Wire-level assertions complement SDKs that fill in missing defaults.
use rulite_mcp::{
    json::{self, Value},
    McpServer,
};

fn request(s: &McpServer, method: &str, version: &str) -> Value {
    let req =r#"{"id":1,"jsonrpc":"2.0","method":"METHOD","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"VERSION","io.modelcontextprotocol/clientInfo":{"name":"probe","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#.replace("METHOD",method).replace("VERSION",version);
    json::parse(&s.handle(&req).unwrap()).unwrap()
}

#[test]
fn each_line_negotiates_independently() {
    let s = McpServer::new(8);
    for method in ["tools/list", "server/discover"] {
        let resp = request(&s, method, "2026-07-28");
        let result = resp.get("result").unwrap();
        assert_eq!(result.get("resultType").unwrap().as_str(), Some("complete"));
        assert_eq!(result.get("cacheScope").unwrap().as_str(), Some("private"));
        assert_eq!(result.get("ttlMs").unwrap().as_f64(), Some(0.));
        assert!(result
            .get("_meta")
            .unwrap()
            .get("io.modelcontextprotocol/serverInfo")
            .is_some());
    }
    let unknown = request(&s, "tools/list", "1900-01-01");
    let error = unknown.get("error").unwrap();
    assert_eq!(error.get("code").unwrap().as_f64(), Some(-32022.));
    assert_eq!(
        error
            .get("data")
            .unwrap()
            .get("requested")
            .unwrap()
            .as_str(),
        Some("1900-01-01")
    );
    assert_eq!(
        request(&s, "ping", "2026-07-28")
            .get("error")
            .unwrap()
            .get("code")
            .unwrap()
            .as_f64(),
        Some(-32601.)
    );
    let malformed =s.handle(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#).unwrap();
    assert_eq!(
        json::parse(&malformed)
            .unwrap()
            .get("error")
            .unwrap()
            .get("code")
            .unwrap()
            .as_f64(),
        Some(-32602.)
    );
    let old = s
        .handle(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
        .unwrap();
    assert!(json::parse(&old)
        .unwrap()
        .get("result")
        .unwrap()
        .get("resultType")
        .is_none());
}

#[test]
fn cli_version_and_server_info_expose_build_metadata() {
    let expected = rulite_mcp::server_version();
    assert!(expected.starts_with(env!("CARGO_PKG_VERSION")));

    for flag in ["--version", "-V"] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rulite-mcp"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag} must exit 0");
        let stdout = std::str::from_utf8(&out.stdout).unwrap().trim();
        assert!(
            stdout.starts_with(&format!("rulite-mcp {expected} (rul ")),
            "unexpected {flag} output: {stdout}"
        );
    }

    let s = McpServer::new(8);
    let init_raw = s
        .handle(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .unwrap();
    let init = json::parse(&init_raw).unwrap();
    let version = init
        .get("result")
        .unwrap()
        .get("serverInfo")
        .unwrap()
        .get("version")
        .and_then(Value::as_str);
    assert_eq!(version, Some(expected.as_str()));

    let desc = s.describe();
    let build = desc.get("build").expect("describe includes build metadata");
    assert_eq!(
        build.get("version").and_then(Value::as_str),
        Some(expected.as_str())
    );
    assert_eq!(
        build.get("git_sha").and_then(Value::as_str),
        Some(rulite_mcp::GIT_SHA)
    );
    assert_eq!(
        build.get("rul_rev").and_then(Value::as_str),
        Some(rulite_mcp::RUL_REV)
    );
}

#[test]
fn plugin_manifest_version_matches_workspace() {
    let expected = env!("CARGO_PKG_VERSION");
    let manifest = include_str!("../../../integrations/rulite-codegraph-plugin/plugin.json");
    let parsed = json::parse(manifest).expect("valid plugin.json");
    assert_eq!(
        parsed.get("version").and_then(Value::as_str),
        Some(expected),
        "integrations/rulite-codegraph-plugin/plugin.json version must match Cargo workspace version"
    );

    let expected_line = format!("version = \"{expected}\"");
    for (path, body) in [
        ("wasm/Cargo.toml", include_str!("../../../wasm/Cargo.toml")),
        (
            "integrations/magnet-iroh/Cargo.toml",
            include_str!("../../../integrations/magnet-iroh/Cargo.toml"),
        ),
    ] {
        assert!(
            body.lines().any(|l| l.trim() == expected_line),
            "{path} must pin `{expected_line}` to stay in lockstep with [workspace.package].version"
        );
    }
}
