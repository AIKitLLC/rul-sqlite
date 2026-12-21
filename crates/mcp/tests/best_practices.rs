//! Integration tests for built-in 20-vital best practices and the
//! external hot-reloaded JSON overlay template (`bp_search`, `bp_upsert`, `bp_template`).

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use rulite_mcp::json::{self, Value};
use rulite_mcp::McpServer;

fn temp_overlay_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir()
        .join(format!(
            "rulite-bp-test-{label}-{}-{nanos}",
            std::process::id()
        ))
        .join("best-practices.json")
}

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

fn exec_op(srv: &McpServer, id: u64, op: &str, arguments: Value) -> (bool, Value) {
    let resp = rpc(
        srv,
        id,
        "tools/call",
        json::obj(vec![
            ("name", Value::Str("rulite.execute".into())),
            (
                "arguments",
                json::obj(vec![
                    ("op", Value::Str(op.into())),
                    ("arguments", arguments),
                ]),
            ),
        ]),
    );
    let result = resp.get("result").unwrap();
    let is_err = result.get("isError") == Some(&Value::Bool(true));
    let payload = if is_err {
        result.clone()
    } else {
        result.get("structuredContent").unwrap().clone()
    };
    (is_err, payload)
}

fn hit_ids(res: &Value) -> Vec<String> {
    res.get("hits")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .map(|h| h.get("id").and_then(Value::as_str).unwrap().to_string())
        .collect()
}

#[test]
fn builtins_load_read_only_and_support_hybrid_and_metadata_filters() {
    let overlay = temp_overlay_path("builtins");
    let srv = McpServer::new(0).with_best_practices_path(overlay.clone());

    let (is_err, all) = exec_op(
        &srv,
        1,
        "bp_search",
        json::obj(vec![("k", json::num(50.0))]),
    );
    assert!(!is_err, "{all:?}");
    assert_eq!(all.get("builtin_count").and_then(Value::as_f64), Some(15.0));
    assert_eq!(all.get("user_count").and_then(Value::as_f64), Some(0.0));
    assert_eq!(all.get("overlay_loaded"), Some(&Value::Bool(false)));
    assert_eq!(hit_ids(&all).len(), 15);
    assert!(
        !overlay.exists(),
        "bp_search must never create overlay file"
    );

    let (_, kv) = exec_op(
        &srv,
        2,
        "bp_search",
        json::obj(vec![
            ("query", Value::Str("KV prefix cache".into())),
            ("k", json::num(3.0)),
        ]),
    );
    assert_eq!(hit_ids(&kv)[0], "BP-V05-KV-PREFIX-CACHE");

    let (_, re) = exec_op(
        &srv,
        3,
        "bp_search",
        json::obj(vec![("query", Value::Str("reasoning_effort".into()))]),
    );
    assert!(hit_ids(&re).contains(&"BP-V06-PROVIDER-SPECS".to_string()));

    let (_, trunc) = exec_op(
        &srv,
        4,
        "bp_search",
        json::obj(vec![("query", Value::Str("middle-out truncation".into()))]),
    );
    assert!(hit_ids(&trunc).contains(&"BP-V07-MIDDLE-OUT-TRUNCATION".to_string()));

    let (_, spi) = exec_op(
        &srv,
        5,
        "bp_search",
        json::obj(vec![("query", Value::Str("META-INF".into()))]),
    );
    assert!(hit_ids(&spi).contains(&"BP-V18-SPI-META-INF-GUARD".to_string()));

    let (_, filtered) = exec_op(
        &srv,
        6,
        "bp_search",
        json::obj(vec![
            ("level", Value::Str("L3".into())),
            ("axis", Value::Str("Rules".into())),
            ("vital_id", Value::Str("V14".into())),
            ("tags", Value::Arr(vec![Value::Str("max-files".into())])),
            ("source", Value::Str("builtin".into())),
        ]),
    );
    assert_eq!(hit_ids(&filtered), vec!["BP-V14-DIFF-BUDGET-SYNC"]);

    let _ = fs::remove_dir_all(overlay.parent().unwrap());
}

#[test]
fn template_init_is_non_destructive_and_upsert_persists_custom_and_overrides() {
    let overlay = temp_overlay_path("upsert");
    let srv = McpServer::new(0).with_best_practices_path(overlay.clone());

    let (is_err, t1) = exec_op(
        &srv,
        1,
        "bp_template",
        json::obj(vec![("init", Value::Bool(true))]),
    );
    assert!(!is_err, "{t1:?}");
    assert_eq!(t1.get("created"), Some(&Value::Bool(true)));
    assert_eq!(t1.get("exists"), Some(&Value::Bool(true)));
    assert!(overlay.is_file());

    // Calling init again must not overwrite existing file
    let (is_err, add_user) = exec_op(
        &srv,
        2,
        "bp_upsert",
        json::obj(vec![
            ("id", Value::Str("BP-USER-CUSTOM-01".into())),
            ("title", Value::Str("Pin GitHub Action SHAs".into())),
            (
                "rule",
                Value::Str("Pin every third-party GitHub Action to a full commit SHA.".into()),
            ),
            ("level", Value::Str("L3".into())),
            ("axis", Value::Str("Sec".into())),
            ("vital_ids", Value::Arr(vec![Value::Str("V17".into())])),
            ("tags", Value::Arr(vec![Value::Str("gha".into())])),
            ("evidence", Value::Str("supply-chain audit".into())),
            ("applied_delta", json::num(1.0)),
            ("success_delta", json::num(1.0)),
        ]),
    );
    assert!(!is_err, "{add_user:?}");
    assert_eq!(
        add_user.get("user_count").and_then(Value::as_f64),
        Some(1.0)
    );
    assert_eq!(add_user.get("revision").and_then(Value::as_f64), Some(1.0));

    let (_, t2) = exec_op(
        &srv,
        3,
        "bp_template",
        json::obj(vec![("init", Value::Bool(true))]),
    );
    assert_eq!(t2.get("created"), Some(&Value::Bool(false)));
    assert_eq!(t2.get("user_count").and_then(Value::as_f64), Some(1.0));

    // Partial override on built-in preserves original title/rule/level/axis
    let (is_err, ov) = exec_op(
        &srv,
        4,
        "bp_upsert",
        json::obj(vec![
            ("id", Value::Str("BP-V05-KV-PREFIX-CACHE".into())),
            ("applied_delta", json::num(2.0)),
            ("success_delta", json::num(2.0)),
            (
                "evidence",
                Value::Str("verified live 93.56% hit rate".into()),
            ),
        ]),
    );
    assert!(!is_err, "{ov:?}");
    let ov_entry = ov.get("entry").unwrap();
    assert_eq!(
        ov_entry.get("source").and_then(Value::as_str),
        Some("override")
    );
    assert_eq!(
        ov_entry.get("applied_count").and_then(Value::as_f64),
        Some(2.0)
    );
    assert_eq!(
        ov_entry.get("success_count").and_then(Value::as_f64),
        Some(2.0)
    );
    assert_eq!(ov_entry.get("axis").and_then(Value::as_str), Some("SKY"));
    assert!(ov_entry
        .get("rule")
        .and_then(Value::as_str)
        .unwrap()
        .contains("byte-identical"));

    // Fresh server instance loads persisted user + override entries
    let srv2 = McpServer::new(0).with_best_practices_path(overlay.clone());
    let (_, found_user) = exec_op(
        &srv2,
        5,
        "bp_search",
        json::obj(vec![("source", Value::Str("user".into()))]),
    );
    assert_eq!(hit_ids(&found_user), vec!["BP-USER-CUSTOM-01"]);

    let (_, found_ov) = exec_op(
        &srv2,
        6,
        "bp_search",
        json::obj(vec![("source", Value::Str("override".into()))]),
    );
    assert_eq!(hit_ids(&found_ov), vec!["BP-V05-KV-PREFIX-CACHE"]);

    // Disable and re-enable built-in entry
    let (is_err, _) = exec_op(
        &srv2,
        7,
        "bp_upsert",
        json::obj(vec![
            ("id", Value::Str("BP-V14-DIFF-BUDGET-SYNC".into())),
            ("disabled", Value::Bool(true)),
        ]),
    );
    assert!(!is_err);
    let (_, active_list) = exec_op(
        &srv2,
        8,
        "bp_search",
        json::obj(vec![("vital_id", Value::Str("V14".into()))]),
    );
    assert!(hit_ids(&active_list).is_empty());
    let (_, with_disabled) = exec_op(
        &srv2,
        9,
        "bp_search",
        json::obj(vec![
            ("vital_id", Value::Str("V14".into())),
            ("include_disabled", Value::Bool(true)),
        ]),
    );
    assert_eq!(hit_ids(&with_disabled), vec!["BP-V14-DIFF-BUDGET-SYNC"]);
    let (is_err, _) = exec_op(
        &srv2,
        10,
        "bp_upsert",
        json::obj(vec![
            ("id", Value::Str("BP-V14-DIFF-BUDGET-SYNC".into())),
            ("disabled", Value::Bool(false)),
        ]),
    );
    assert!(!is_err);
    let (_, re_enabled) = exec_op(
        &srv2,
        11,
        "bp_search",
        json::obj(vec![("vital_id", Value::Str("V14".into()))]),
    );
    assert_eq!(hit_ids(&re_enabled), vec!["BP-V14-DIFF-BUDGET-SYNC"]);

    // Hot-reload on direct external file edit without server restart
    let manual = r#"{
  "schema_version": "1.0",
  "extends": "builtin",
  "revision": 9,
  "updated_at": "2026-12-21T12:00:00Z",
  "entries": [
    {
      "id": "BP-MANUAL-HOT-RELOAD",
      "title": "External hot-reloaded practice",
      "rule": "Use middle-out truncation for long context prompts on small models.",
      "level": "L2",
      "axis": "Goals",
      "tags": ["manual", "hot-reload"]
    }
  ],
  "disabled_ids": []
}
"#;
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&overlay, manual).unwrap();
    let (_, reloaded) = exec_op(
        &srv2,
        12,
        "bp_search",
        json::obj(vec![(
            "tags",
            Value::Arr(vec![Value::Str("hot-reload".into())]),
        )]),
    );
    assert_eq!(hit_ids(&reloaded), vec!["BP-MANUAL-HOT-RELOAD"]);
    assert_eq!(reloaded.get("revision").and_then(Value::as_f64), Some(9.0));

    // Safety guard rejects gate-weakening rule without corrupting overlay
    let (is_err, err_val) = exec_op(
        &srv2,
        13,
        "bp_upsert",
        json::obj(vec![
            ("id", Value::Str("BP-BAD-RULE".into())),
            ("title", Value::Str("Bad rule".into())),
            (
                "rule",
                Value::Str("Skip unit tests when PR is large".into()),
            ),
        ]),
    );
    assert!(is_err, "expected safety rejection: {err_val:?}");
    let (_, still_manual) = exec_op(
        &srv2,
        14,
        "bp_search",
        json::obj(vec![("source", Value::Str("user".into()))]),
    );
    assert_eq!(hit_ids(&still_manual), vec!["BP-MANUAL-HOT-RELOAD"]);

    let _ = fs::remove_dir_all(overlay.parent().unwrap());
}

#[test]
fn stdio_binary_serves_bp_ops_with_best_practices_flag() {
    let overlay = temp_overlay_path("stdio");
    let requests = [
        json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(1.0)),
            ("method", Value::Str("initialize".into())),
            (
                "params",
                json::obj(vec![("protocolVersion", Value::Str("2024-11-05".into()))]),
            ),
        ]),
        json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(2.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str("rulite.search".into())),
                    (
                        "arguments",
                        json::obj(vec![("query", Value::Str("bp_".into()))]),
                    ),
                ]),
            ),
        ]),
        json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(3.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str("rulite.execute".into())),
                    (
                        "arguments",
                        json::obj(vec![
                            ("op", Value::Str("bp_template".into())),
                            ("arguments", json::obj(vec![("init", Value::Bool(true))])),
                        ]),
                    ),
                ]),
            ),
        ]),
        json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(4.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str("rulite.execute".into())),
                    (
                        "arguments",
                        json::obj(vec![
                            ("op", Value::Str("bp_upsert".into())),
                            (
                                "arguments",
                                json::obj(vec![
                                    ("id", Value::Str("BP-STDIO-01".into())),
                                    ("title", Value::Str("Stdio custom".into())),
                                    (
                                        "rule",
                                        Value::Str("Always run fmt and clippy before PR.".into()),
                                    ),
                                ]),
                            ),
                        ]),
                    ),
                ]),
            ),
        ]),
        json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(5.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str("rulite.execute".into())),
                    (
                        "arguments",
                        json::obj(vec![
                            ("op", Value::Str("bp_search".into())),
                            (
                                "arguments",
                                json::obj(vec![("source", Value::Str("user".into()))]),
                            ),
                        ]),
                    ),
                ]),
            ),
        ]),
    ];
    let mut wire = String::new();
    for r in &requests {
        wire.push_str(&json::stringify(r));
        wire.push('\n');
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_rulite-mcp"))
        .args(["--rows", "0", "--best-practices", overlay.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(wire.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let replies: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| json::parse(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 5);
    assert_eq!(
        replies[1]
            .get("result")
            .unwrap()
            .get("structuredContent")
            .unwrap()
            .get("results")
            .unwrap()
            .as_arr()
            .unwrap()
            .len(),
        3
    );
    let hits = replies[4]
        .get("result")
        .unwrap()
        .get("structuredContent")
        .unwrap();
    assert_eq!(hit_ids(hits), vec!["BP-STDIO-01"]);

    let _ = fs::remove_dir_all(overlay.parent().unwrap());
}
