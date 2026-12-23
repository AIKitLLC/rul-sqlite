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

#[test]
fn initialize_legacy_version_negotiation_and_32022_truncation() {
    let s = McpServer::new(8);

    // Every supported legacy version is echoed verbatim.
    for v in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{v}"}}}}"#
        );
        let resp = json::parse(&s.handle(&req).unwrap()).unwrap();
        assert_eq!(
            resp.get("result")
                .and_then(|r| r.get("protocolVersion"))
                .and_then(Value::as_str),
            Some(v),
            "initialize must echo supported legacy version {v}"
        );
    }

    // Omitted or non-string protocolVersion keeps historical 2024-11-05 default.
    for params in [
        "{}",
        r#"{"protocolVersion":123}"#,
        r#"{"protocolVersion":null}"#,
        r#"{"protocolVersion":true}"#,
    ] {
        let req = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{params}}}"#);
        let resp = json::parse(&s.handle(&req).unwrap()).unwrap();
        assert_eq!(
            resp.get("result")
                .and_then(|r| r.get("protocolVersion"))
                .and_then(Value::as_str),
            Some("2024-11-05"),
            "params={params}"
        );
    }

    // Unknown strings and stateless 2026-07-28 fall back to 2025-11-25 (never 2026-07-28).
    let long_ascii = "v".repeat(10_240);
    for requested in ["2026-07-28", "2099-99-99", "", long_ascii.as_str()] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{requested}"}}}}"#
        );
        let resp = json::parse(&s.handle(&req).unwrap()).unwrap();
        assert_eq!(
            resp.get("result")
                .and_then(|r| r.get("protocolVersion"))
                .and_then(Value::as_str),
            Some("2025-11-25"),
            "unexpected fallback for len={}",
            requested.len()
        );
    }

    // -32022 truncates oversized ASCII and multibyte UTF-8 requested versions to 64 Unicode chars.
    let err_ascii = request(&s, "tools/list", &long_ascii);
    let echoed_ascii = err_ascii
        .get("error")
        .unwrap()
        .get("data")
        .unwrap()
        .get("requested")
        .unwrap()
        .as_str()
        .unwrap();
    assert_eq!(
        err_ascii
            .get("error")
            .unwrap()
            .get("code")
            .unwrap()
            .as_f64(),
        Some(-32022.)
    );
    assert_eq!(echoed_ascii.chars().count(), 64);
    assert_eq!(echoed_ascii, "v".repeat(64));

    let long_utf8 = "🚀界".repeat(60); // 120 Unicode chars, multi-byte boundaries
    let err_utf8 = request(&s, "server/discover", &long_utf8);
    let echoed_utf8 = err_utf8
        .get("error")
        .unwrap()
        .get("data")
        .unwrap()
        .get("requested")
        .unwrap()
        .as_str()
        .unwrap();
    assert_eq!(echoed_utf8.chars().count(), 64);
    assert_eq!(echoed_utf8, "🚀界".repeat(32));

    // Per-line isolation: initialize(2025-11-25) -> modern(2026-07-28) -> legacy tools/list.
    let _ = s.handle(r#"{"jsonrpc":"2.0","id":10,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#);
    let mod_resp = request(&s, "tools/list", "2026-07-28");
    let mod_res = mod_resp.get("result").unwrap();
    assert_eq!(
        mod_res.get("resultType").and_then(Value::as_str),
        Some("complete")
    );
    assert_eq!(mod_res.get("ttlMs").and_then(Value::as_f64), Some(0.));
    assert_eq!(
        mod_res.get("cacheScope").and_then(Value::as_str),
        Some("private")
    );

    let leg_resp = json::parse(
        &s.handle(r#"{"jsonrpc":"2.0","id":11,"method":"tools/list","params":{}}"#)
            .unwrap(),
    )
    .unwrap();
    assert!(leg_resp.get("result").unwrap().get("resultType").is_none());
}

#[test]
fn tools_list_emits_fail_closed_read_only_hints_across_all_modes() {
    use rulite_mcp::catalog::{catalog, DirectToolsMode};

    let expected_read_only = [
        "rulite.search",
        "context",
        "describe",
        "run_frame",
        "run_rul",
        "vector_search",
        "graph_hotspots",
        "graph_explore",
        "graph_lookup",
        "graph_expand",
        "graph_blast_radius",
        "graph_dep_impact",
        "arcade_report",
        "arcade_delta",
        "arcade_analyze",
        "arcade_guard",
        "arcade_context",
        "arcade_changelog",
        "doc_search",
        "bp_search",
    ];
    let expected_side_effect = [
        "rulite.execute",
        "sql_query", // mutates per-session SqlDb bridge
        "graph_ingest",
        "graph_federate",
        "graph_save",
        "graph_load",
        "doc_ingest",
        "bp_upsert",
        "bp_template", // init=true writes overlay file
    ];

    // Unknown/future tools must fail closed to false.
    assert!(!rulite_mcp::tool_read_only_hint("future_mutating_op"));
    assert!(!rulite_mcp::tool_read_only_hint(""));

    // Every tool across Off, Codegraph, and All modes carries boolean annotations.readOnlyHint.
    for mode in [
        DirectToolsMode::Off,
        DirectToolsMode::Codegraph,
        DirectToolsMode::All,
    ] {
        let s = McpServer::new(8).with_direct_tools(mode);
        let resp = json::parse(
            &s.handle(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#)
                .unwrap(),
        )
        .unwrap();
        let tools = match resp.get("result").unwrap().get("tools").unwrap() {
            Value::Arr(items) => items,
            other => panic!("expected tools array, got {other:?}"),
        };
        let mut seen = Vec::new();
        for t in tools {
            let name = t.get("name").and_then(Value::as_str).unwrap();
            let hint = match t.get("annotations").and_then(|a| a.get("readOnlyHint")) {
                Some(Value::Bool(b)) => *b,
                other => panic!("tool {name} missing boolean annotations.readOnlyHint: {other:?}"),
            };
            if expected_read_only.contains(&name) {
                assert!(hint, "expected readOnlyHint=true for {name}");
            } else if expected_side_effect.contains(&name) {
                assert!(!hint, "expected readOnlyHint=false for {name}");
            } else {
                panic!("unclassified tool {name} in tools/list; classify explicitly");
            }
            seen.push(name);
        }
        if matches!(mode, DirectToolsMode::All) {
            assert_eq!(seen.len(), catalog().len() + 2);
            for op in catalog() {
                assert!(
                    seen.contains(&op.name),
                    "catalog op {} missing from DirectToolsMode::All",
                    op.name
                );
            }
        }
    }
}
