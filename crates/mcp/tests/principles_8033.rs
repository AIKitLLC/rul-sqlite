//! Integration tests for issue #500 (Ref: lumilink-be#8033 Core Principles v1.1
//! Single Source of Truth in `initialize.instructions`, `server/discover`, and
//! read-only MCP Resources `resources/list` + `resources/read`).

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use rulite_digest::{digest_to_hex, sha256_bytes};
use rulite_mcp::{
    catalog::{catalog, DirectToolsMode, CHANNELS},
    json::{self, Value},
    principles, McpServer, MAX_RESOURCE_URI_BYTES,
};

fn call(srv: &McpServer, line: &str) -> Value {
    json::parse(&srv.handle(line).expect("response")).expect("valid json response")
}

fn modern_req(id: &str, method: &str, version: &str, extra_params: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{{extra_params}"_meta":{{"io.modelcontextprotocol/protocolVersion":"{version}","io.modelcontextprotocol/clientInfo":{{"name":"probe","version":"1"}},"io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
    )
}

fn assert_no_leaks(text: &str, label: &str) {
    for banned in [
        "/Users/",
        "/private/tmp/",
        "sk-",
        "ghp_",
        "AKIA",
        "BEGIN PRIVATE KEY",
        "Bearer ",
    ] {
        assert!(!text.contains(banned), "{label} leaked {banned:?}: {text}");
    }
}

#[test]
fn initialize_and_discover_share_instructions_and_resources_capability() {
    let srv = McpServer::new(64);
    let expected_instr = principles::instructions();
    assert!(
        expected_instr.len() < principles::MAX_INSTRUCTIONS_BYTES,
        "instructions byte len {} must stay < {}",
        expected_instr.len(),
        principles::MAX_INSTRUCTIONS_BYTES
    );
    assert!(expected_instr.contains("lumilink-be/issues/8033"));
    assert!(expected_instr.contains(principles::VERSION));
    assert!(expected_instr.contains(principles::CORE_PRINCIPLES_URI));
    assert!(expected_instr.contains(principles::CATALOG_SUMMARY_URI));
    assert!(expected_instr.contains(principles::sha256_digest()));
    assert_no_leaks(expected_instr, "instructions");

    for ver in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{ver}"}}}}"#
        );
        let raw = srv.handle(&req).expect("initialize response");
        assert_no_leaks(&raw, "initialize");
        let resp = json::parse(&raw).unwrap();
        let res = resp.get("result").unwrap();
        assert_eq!(
            res.get("protocolVersion").and_then(Value::as_str),
            Some(ver)
        );
        assert!(
            res.get("capabilities")
                .and_then(|c| c.get("resources"))
                .is_some(),
            "missing capabilities.resources on {ver}"
        );
        assert!(
            res.get("capabilities")
                .and_then(|c| c.get("tools"))
                .is_some(),
            "missing capabilities.tools on {ver}"
        );
        assert_eq!(
            res.get("instructions").and_then(Value::as_str),
            Some(expected_instr),
            "instructions mismatch on {ver}"
        );
    }

    let disc_raw = srv
        .handle(&modern_req("2", "server/discover", "2026-07-28", ""))
        .expect("discover response");
    assert_no_leaks(&disc_raw, "server/discover");
    let disc = json::parse(&disc_raw).unwrap();
    let res = disc.get("result").unwrap();
    assert!(res
        .get("capabilities")
        .and_then(|c| c.get("resources"))
        .is_some());
    assert_eq!(
        res.get("instructions").and_then(Value::as_str),
        Some(expected_instr)
    );
    assert_eq!(
        res.get("resultType").and_then(Value::as_str),
        Some("complete")
    );
    assert_eq!(res.get("ttlMs").and_then(Value::as_f64), Some(0.0));
    assert_eq!(
        res.get("cacheScope").and_then(Value::as_str),
        Some("private")
    );
    assert!(res
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol/serverInfo"))
        .is_some());
}

#[test]
fn resources_list_and_read_match_independent_sha256_and_legacy_modern_parity() {
    let srv = McpServer::new(128);

    // Legacy and modern resources/list return both URIs with matching sizes.
    let leg_list_raw = srv
        .handle(r#"{"jsonrpc":"2.0","id":1,"method":"resources/list","params":{}}"#)
        .unwrap();
    assert_no_leaks(&leg_list_raw, "legacy resources/list");
    let leg_list = json::parse(&leg_list_raw).unwrap();
    assert!(leg_list.get("result").unwrap().get("resultType").is_none());

    let mod_list_raw = srv
        .handle(&modern_req("2", "resources/list", "2026-07-28", ""))
        .unwrap();
    assert_no_leaks(&mod_list_raw, "modern resources/list");
    let mod_list = json::parse(&mod_list_raw).unwrap();
    let mod_list_res = mod_list.get("result").unwrap();
    assert_eq!(
        mod_list_res.get("resultType").and_then(Value::as_str),
        Some("complete")
    );
    assert_eq!(mod_list_res.get("ttlMs").and_then(Value::as_f64), Some(0.0));
    assert_eq!(
        mod_list_res.get("cacheScope").and_then(Value::as_str),
        Some("private")
    );

    for list in [&leg_list, &mod_list] {
        let arr = list
            .get("result")
            .unwrap()
            .get("resources")
            .and_then(Value::as_arr)
            .unwrap();
        let uris: Vec<&str> = arr
            .iter()
            .map(|r| r.get("uri").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(
            uris,
            [
                principles::CORE_PRINCIPLES_URI,
                principles::CATALOG_SUMMARY_URI
            ]
        );
        for item in arr {
            assert_eq!(
                item.get("mimeType").and_then(Value::as_str),
                Some("application/json")
            );
            assert!(item.get("size").and_then(Value::as_f64).unwrap_or(0.0) > 0.0);
        }
    }

    // Read rulite://principles/core on both legacy and modern protocols.
    let leg_core_raw = srv
        .handle(r#"{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"rulite://principles/core"}}"#)
        .unwrap();
    assert_no_leaks(&leg_core_raw, "legacy principles/core");
    let mod_core_raw = srv
        .handle(&modern_req(
            "4",
            "resources/read",
            "2026-07-28",
            r#""uri":"rulite://principles/core","#,
        ))
        .unwrap();
    assert_no_leaks(&mod_core_raw, "modern principles/core");

    let leg_core = json::parse(&leg_core_raw).unwrap();
    let mod_core = json::parse(&mod_core_raw).unwrap();
    assert_eq!(
        mod_core
            .get("result")
            .unwrap()
            .get("resultType")
            .and_then(Value::as_str),
        Some("complete")
    );

    let leg_text = leg_core
        .get("result")
        .unwrap()
        .get("contents")
        .unwrap()
        .as_arr()
        .unwrap()[0]
        .get("text")
        .and_then(Value::as_str)
        .unwrap();
    let mod_text = mod_core
        .get("result")
        .unwrap()
        .get("contents")
        .unwrap()
        .as_arr()
        .unwrap()[0]
        .get("text")
        .and_then(Value::as_str)
        .unwrap();
    assert_eq!(leg_text, mod_text);

    // Byte size advertised in resources/list matches exact text length.
    let list_arr = leg_list
        .get("result")
        .unwrap()
        .get("resources")
        .unwrap()
        .as_arr()
        .unwrap();
    assert_eq!(
        list_arr[0].get("size").and_then(Value::as_f64),
        Some(leg_text.len() as f64)
    );

    // Reconstruct canonical JSON independently and verify SHA-256 via TWO implementations.
    let core_doc = json::parse(leg_text).expect("valid JSON document");
    let version = core_doc.get("version").and_then(Value::as_str).unwrap();
    let anchor = core_doc.get("anchor_url").and_then(Value::as_str).unwrap();
    let digest = core_doc
        .get("sha256_digest")
        .and_then(Value::as_str)
        .unwrap();
    let doc_principles = core_doc.get("principles").unwrap().clone();
    let reconstructed = json::stringify(&json::obj(vec![
        ("version", Value::Str(version.into())),
        ("anchor_url", Value::Str(anchor.into())),
        ("principles", doc_principles),
    ]));
    let recomputed_digest = digest_to_hex(&sha256_bytes(reconstructed.as_bytes()));
    let recomputed_local = rulite_mcp::sha256::sha256_hex(reconstructed.as_bytes());
    assert_eq!(digest, recomputed_digest);
    assert_eq!(digest, recomputed_local);
    assert_eq!(version, principles::VERSION);
    assert_eq!(anchor, principles::ANCHOR_URL);
    assert!(principles::instructions().contains(digest));
    assert!(principles::instructions().contains(version));
    assert!(principles::instructions().contains(anchor));

    // Verify all 9 required principles exist.
    let ids: Vec<&str> = core_doc
        .get("principles")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .map(|p| p.get("id").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "root-why-first",
            "sky-living-truth",
            "two-layers-three-filters",
            "untrusted-tool-output",
            "ice-scoring",
            "multi-options",
            "wip-ship-first",
            "closed-loop-ooda",
            "show-proof-hide-secrets",
        ]
    );

    // Read rulite://catalog/summary and confirm zero engine materialization + exact counts.
    let sum_raw = srv
        .handle(r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"rulite://catalog/summary"}}"#)
        .unwrap();
    assert_no_leaks(&sum_raw, "catalog/summary");
    let sum_resp = json::parse(&sum_raw).unwrap();
    let sum_text = sum_resp
        .get("result")
        .unwrap()
        .get("contents")
        .unwrap()
        .as_arr()
        .unwrap()[0]
        .get("text")
        .and_then(Value::as_str)
        .unwrap();
    assert_eq!(
        list_arr[1].get("size").and_then(Value::as_f64),
        Some(sum_text.len() as f64)
    );
    let summary = json::parse(sum_text).unwrap();
    assert_eq!(
        summary.get("principles_sha256").and_then(Value::as_str),
        Some(digest)
    );
    assert_eq!(
        summary.get("principles_version").and_then(Value::as_str),
        Some(version)
    );
    assert_eq!(
        summary.get("builtin_ops_count").and_then(Value::as_f64),
        Some(catalog().len() as f64)
    );
    assert_eq!(
        summary.get("direct_tools_mode").and_then(Value::as_str),
        Some("off")
    );
    assert_eq!(
        summary.get("exposed_tools_count").and_then(Value::as_f64),
        Some(2.0)
    );
    assert_eq!(summary.get("pack_count").and_then(Value::as_f64), Some(0.0));
    assert_eq!(
        summary.get("snapshot").and_then(|s| s.get("materialized")),
        Some(&Value::Bool(false))
    );
    let ch_names: Vec<&str> = summary
        .get("channels")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .map(|c| c.get("name").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(ch_names, CHANNELS);

    // Check direct_tools_mode counts across Codegraph and All.
    for (mode, label, expected_tools) in [
        (DirectToolsMode::Codegraph, "codegraph", 2 + 11),
        (DirectToolsMode::All, "all", 2 + catalog().len()),
    ] {
        let s = McpServer::new(0).with_direct_tools(mode);
        let doc = json::parse(&s.catalog_summary_json()).unwrap();
        assert_eq!(
            doc.get("direct_tools_mode").and_then(Value::as_str),
            Some(label)
        );
        assert_eq!(
            doc.get("exposed_tools_count").and_then(Value::as_f64),
            Some(expected_tools as f64)
        );
    }
}

#[test]
fn resources_fail_closed_on_unknown_traversal_scheme_and_oversized_uris() {
    let srv = McpServer::new(16);

    // Validly shaped unknown rulite:// URIs fail closed with -32002.
    for unknown in [
        "rulite://principles/unknown",
        "rulite://catalog/missing",
        "rulite://nope",
    ] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{{"uri":"{unknown}"}}}}"#
        );
        let resp = call(&srv, &req);
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32002.0),
            "expected -32002 for {unknown}: {resp:?}"
        );
    }

    // Malformed, traversal, scheme escape, control-char, and oversized URIs fail with -32602.
    let huge = format!("rulite://{}", "a".repeat(MAX_RESOURCE_URI_BYTES * 64));
    let invalid_uris = vec![
        String::new(),
        "rulite://".to_string(),
        "rulite://principles/core/".to_string(),
        "rulite:///principles/core".to_string(),
        "rulite://principles/./core".to_string(),
        "rulite://principles/../../etc/passwd".to_string(),
        "rulite://principles/%2e%2e/etc/passwd".to_string(),
        "rulite://principles/core?x=1".to_string(),
        "rulite://principles/core#frag".to_string(),
        "rulite://principles\\core".to_string(),
        "rulite://principles core".to_string(),
        "rulite://principles/core\n".to_string(),
        "file:///etc/passwd".to_string(),
        "https://example.com/principles".to_string(),
        huge,
    ];
    for uri in invalid_uris {
        let req = json::stringify(&json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(2.0)),
            ("method", Value::Str("resources/read".into())),
            ("params", json::obj(vec![("uri", Value::Str(uri.clone()))])),
        ]));
        let resp = call(&srv, &req);
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32602.0),
            "expected -32602 for uri len={}: {resp:?}",
            uri.len()
        );
        let msg = resp
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap();
        assert!(msg.len() < 160, "oversized error echo: len={}", msg.len());
    }

    // Missing/non-object params or non-string uri fail with -32602.
    for raw in [
        r#"{"jsonrpc":"2.0","id":3,"method":"resources/read"}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":[]}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":42}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"resources/list","params":[]}"#,
    ] {
        let resp = call(&srv, raw);
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32602.0),
            "expected -32602 for {raw}: {resp:?}"
        );
    }

    // Modern malformed metadata fails closed with -32602; unsupported version returns -32022.
    let bad_meta = call(
        &srv,
        r#"{"jsonrpc":"2.0","id":8,"method":"resources/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
    );
    assert_eq!(
        bad_meta
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32602.0)
    );
    let bad_ver = call(
        &srv,
        &modern_req(
            "9",
            "resources/read",
            "1999-01-01",
            r#""uri":"rulite://principles/core","#,
        ),
    );
    assert_eq!(
        bad_ver
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32022.0)
    );

    // Server remains healthy after adversarial inputs.
    let pong = call(&srv, r#"{"jsonrpc":"2.0","id":10,"method":"ping"}"#);
    assert!(pong.get("result").is_some());
}

#[test]
fn stdio_binary_serves_instructions_and_resources_end_to_end() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rulite-mcp"))
        .arg("--rows")
        .arg("0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rulite-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |line: &str| -> String {
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut resp = String::new();
        let n = stdout.read_line(&mut resp).unwrap();
        assert!(n > 0, "unexpected EOF");
        resp
    };

    let init = json::parse(&send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
    ))
    .unwrap();
    assert_eq!(
        init.get("result")
            .and_then(|r| r.get("instructions"))
            .and_then(Value::as_str),
        Some(principles::instructions())
    );
    let list = json::parse(&send(
        r#"{"jsonrpc":"2.0","id":2,"method":"resources/list","params":{}}"#,
    ))
    .unwrap();
    assert_eq!(
        list.get("result")
            .and_then(|r| r.get("resources"))
            .and_then(Value::as_arr)
            .map(|a| a.len()),
        Some(2)
    );
    let core_raw = send(
        r#"{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"rulite://principles/core"}}"#,
    );
    assert_no_leaks(&core_raw, "stdio principles/core");
    let core = json::parse(&core_raw).unwrap();
    assert_eq!(
        core.get("result")
            .and_then(|r| r.get("contents"))
            .and_then(Value::as_arr)
            .and_then(|a| a.first())
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str),
        Some(principles::core_principles_json())
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "rulite-mcp exited {status}");
}
