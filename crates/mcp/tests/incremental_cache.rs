//! Integration test for disk-cached incremental `graph_ingest` (#234 P1-1)
//! over the `rulite.execute` MCP JSON-RPC surface.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_mcp::json::{self, Value};
use rulite_mcp::McpServer;

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rulite_mcp_incr_{tag}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn call_op(srv: &McpServer, id: u64, op: &str, args: Value) -> Value {
    let req = json::obj(vec![
        ("jsonrpc", Value::Str("2.0".into())),
        ("id", json::num(id as f64)),
        ("method", Value::Str("tools/call".into())),
        (
            "params",
            json::obj(vec![
                ("name", Value::Str("rulite.execute".into())),
                (
                    "arguments",
                    json::obj(vec![("op", Value::Str(op.into())), ("arguments", args)]),
                ),
            ]),
        ),
    ]);
    let resp = srv.handle(&json::stringify(&req)).unwrap();
    let parsed = json::parse(&resp).unwrap();
    parsed
        .get("result")
        .unwrap()
        .get("structuredContent")
        .unwrap()
        .clone()
}

#[test]
fn mcp_graph_ingest_cached_hit_matches_cold_report_bit_for_bit() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target = manifest_dir.join("src");
    let cache = tmp_dir("cache");

    let srv = McpServer::new(0);
    let cold = call_op(
        &srv,
        1,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(target.to_string_lossy().into_owned())),
            ("lang", Value::Str("rust".into())),
        ]),
    );
    let h_cold = cold.get("handle").unwrap().as_str().unwrap().to_string();
    let rep_cold = call_op(
        &srv,
        2,
        "arcade_report",
        json::obj(vec![("handle", Value::Str(h_cold))]),
    );

    // First cached call = miss (populates Compact Store v3).
    let miss = call_op(
        &srv,
        3,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(target.to_string_lossy().into_owned())),
            ("lang", Value::Str("rust".into())),
            ("cache", Value::Bool(true)),
            (
                "cache_dir",
                Value::Str(cache.to_string_lossy().into_owned()),
            ),
        ]),
    );
    assert_eq!(miss.get("cache_hit"), Some(&Value::Bool(false)));
    assert_eq!(miss.get("nodes"), cold.get("nodes"));
    assert_eq!(miss.get("edges"), cold.get("edges"));

    // Second cached call (in a brand-new McpServer simulating a new CLI/MCP process!) = hit.
    let srv2 = McpServer::new(0);
    let hit = call_op(
        &srv2,
        4,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(target.to_string_lossy().into_owned())),
            ("lang", Value::Str("rust".into())),
            (
                "cache_dir",
                Value::Str(cache.to_string_lossy().into_owned()),
            ),
        ]),
    );
    assert_eq!(hit.get("cache_hit"), Some(&Value::Bool(true)));
    assert_eq!(hit.get("nodes"), cold.get("nodes"));
    assert_eq!(hit.get("edges"), cold.get("edges"));
    let h_hit = hit.get("handle").unwrap().as_str().unwrap().to_string();
    let rep_hit = call_op(
        &srv2,
        5,
        "arcade_report",
        json::obj(vec![("handle", Value::Str(h_hit))]),
    );
    assert_eq!(rep_hit.get("nodes"), rep_cold.get("nodes"));
    assert_eq!(rep_hit.get("edges"), rep_cold.get("edges"));
    assert_eq!(rep_hit.get("sccs"), rep_cold.get("sccs"));
    assert_eq!(rep_hit.get("node_fans"), rep_cold.get("node_fans"));

    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn mcp_graph_ingest_alien_and_auto_and_cached() {
    let repo = tmp_dir("alien_repo");
    let cache = tmp_dir("alien_cache");
    std::fs::create_dir_all(repo.join("lib")).unwrap();
    std::fs::write(
        repo.join("lib/math.aln"),
        "(module math\n  (export add1)\n  (def add1 ((x i64)) -> i64 (+ x 1)))\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("main.aln"),
        "(import math :as m)\n(def main () -> i64 (m/add1 41))\n",
    )
    .unwrap();

    let srv = McpServer::new(0);
    let alien = call_op(
        &srv,
        1,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(repo.to_string_lossy().into_owned())),
            ("lang", Value::Str("alien".into())),
        ]),
    );
    let aln = call_op(
        &srv,
        2,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(repo.to_string_lossy().into_owned())),
            ("lang", Value::Str("aln".into())),
        ]),
    );
    let auto = call_op(
        &srv,
        3,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(repo.to_string_lossy().into_owned())),
            ("lang", Value::Str("auto".into())),
        ]),
    );
    assert_eq!(alien.get("nodes"), aln.get("nodes"));
    assert_eq!(alien.get("edges"), aln.get("edges"));
    assert_eq!(alien.get("nodes"), auto.get("nodes"));
    assert_eq!(alien.get("edges"), auto.get("edges"));
    assert!(alien.get("nodes").and_then(Value::as_f64).unwrap_or(0.0) >= 5.0);

    // Cached miss -> hit parity for lang="alien"
    let miss = call_op(
        &srv,
        4,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(repo.to_string_lossy().into_owned())),
            ("lang", Value::Str("alien".into())),
            ("cache", Value::Bool(true)),
            (
                "cache_dir",
                Value::Str(cache.to_string_lossy().into_owned()),
            ),
        ]),
    );
    assert_eq!(miss.get("cache_hit"), Some(&Value::Bool(false)));
    assert_eq!(miss.get("nodes"), alien.get("nodes"));
    assert_eq!(miss.get("edges"), alien.get("edges"));

    let hit = call_op(
        &srv,
        5,
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(repo.to_string_lossy().into_owned())),
            ("lang", Value::Str("alien".into())),
            (
                "cache_dir",
                Value::Str(cache.to_string_lossy().into_owned()),
            ),
        ]),
    );
    assert_eq!(hit.get("cache_hit"), Some(&Value::Bool(true)));
    assert_eq!(hit.get("nodes"), alien.get("nodes"));
    assert_eq!(hit.get("edges"), alien.get("edges"));

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&cache);
}
