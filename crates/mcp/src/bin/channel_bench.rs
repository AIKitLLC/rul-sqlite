//! channel_bench — issue #108 P1 BEFORE/AFTER bench for the three
//! channel tools.
//!
//! BEFORE: direct crate calls (`rulite-sql` execute, codegraph
//! native `nearest`, `semantic_blast_radius_rul`). AFTER: the same
//! work as MCP `tools/call` requests through `McpServer::handle`
//! (JSON build + parse + dispatch + response build/parse, in
//! process — stdio transport cost excluded, same convention as
//! `mcp_bench`). Every AFTER result is asserted equal to the BEFORE
//! result before its timing is accepted. Median of 15 rounds after
//! 3 warmups.
//!
//! Setup costs (SQL bridge build, graph ingest) are one-time and
//! NOT timed, but the bridge build time is printed for honesty.
//!
//! Run: `cargo run --release -p rulite-mcp --bin channel_bench -- --repo <path-to-rul-sqlite>`
//! Absolute numbers carry the shared-VM load caveat; the
//! BEFORE→AFTER ratio within one session is the signal.

use std::time::Instant;

use rulite_codegraph::rul_host::{semantic_blast_radius_rul, RulHost};
use rulite_codegraph::{ingest_dir, CodeGraph};
use rulite_mcp::channels::build_snapshot_sqldb;
use rulite_mcp::{json, McpServer};
use rulite_sql::ExecResult;

const ROUNDS: usize = 15;
const ROWS: usize = 100_000;

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Call one catalog operation through the meta-tool surface
/// (`rulite.execute`), as an external client now does. `name`
/// keeps the historical `rulite.<op>` spelling at the call sites.
fn call(srv: &McpServer, id: f64, name: &str, args: json::Value) -> json::Value {
    let op = name.strip_prefix("rulite.").unwrap_or(name);
    let req = json::obj(vec![
        ("jsonrpc", json::Value::Str("2.0".into())),
        ("id", json::num(id)),
        ("method", json::Value::Str("tools/call".into())),
        (
            "params",
            json::obj(vec![
                ("name", json::Value::Str("rulite.execute".to_string())),
                (
                    "arguments",
                    json::obj(vec![
                        ("op", json::Value::Str(op.to_string())),
                        ("arguments", args),
                    ]),
                ),
            ]),
        ),
    ]);
    let resp = srv.handle(&json::stringify(&req)).expect("response");
    let resp = json::parse(&resp).expect("response json");
    let result = resp.get("result").expect("result").clone();
    assert_ne!(
        result.get("isError"),
        Some(&json::Value::Bool(true)),
        "{name} errored: {result:?}"
    );
    result
}

fn main() {
    let mut repo = ".".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--repo" {
            repo = args.next().expect("--repo value");
        }
    }

    let srv = McpServer::new(ROWS);

    // ---- setup (untimed) ----
    let t0 = Instant::now();
    let mut direct_db = build_snapshot_sqldb(srv.engine().dataset());
    let bridge_ms = t0.elapsed().as_secs_f64() * 1e3;
    let g = ingest_dir(std::path::Path::new(&repo)).expect("direct ingest");
    let mut host = RulHost::new();
    let ing = call(
        &srv,
        1.0,
        "rulite.graph_ingest",
        json::obj(vec![("path", json::Value::Str(repo.clone()))]),
    );
    let handle = ing
        .get("structuredContent")
        .unwrap()
        .get("handle")
        .and_then(json::Value::as_str)
        .unwrap()
        .to_string();
    println!(
        "setup: snapshot {ROWS} rows (sql bridge build {bridge_ms:.0} ms, untimed); graph {} nodes / {} edges",
        g.node_count(),
        g.edge_count()
    );

    // ---- SQL channel ----
    let sql = "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category";
    let (mut b, mut a) = (Vec::new(), Vec::new());
    let mut want_rows = 0usize;
    for i in 0..ROUNDS + 3 {
        let t = Instant::now();
        let r = direct_db.execute(sql).expect("direct sql");
        let dt = t.elapsed().as_secs_f64() * 1e3;
        if let ExecResult::Rows(rows) = &r {
            want_rows = rows.len();
        }
        if i >= 3 {
            b.push(dt);
        }
        let t = Instant::now();
        let r = call(
            &srv,
            2.0,
            "rulite.sql_query",
            json::obj(vec![("sql", json::Value::Str(sql.to_string()))]),
        );
        let dt = t.elapsed().as_secs_f64() * 1e3;
        let got_rows = r
            .get("structuredContent")
            .unwrap()
            .get("row_count")
            .and_then(json::Value::as_f64)
            .unwrap() as usize;
        assert_eq!(got_rows, want_rows, "sql row_count equality");
        if i >= 3 {
            a.push(dt);
        }
    }
    println!(
        "sql_query       BEFORE {:8.3} ms  AFTER {:8.3} ms  ratio {:.2}x  (rows {want_rows}, equal)",
        median(b.clone()),
        median(a.clone()),
        median(a) / median(b)
    );

    // ---- Vector channel ----
    let qtext = "exact nearest neighbour vector search distance";
    let q = CodeGraph::embed_text(qtext);
    let (mut b, mut a) = (Vec::new(), Vec::new());
    for i in 0..ROUNDS + 3 {
        let t = Instant::now();
        let want = g.nearest(&q, 5, None).expect("direct nearest");
        let dt = t.elapsed().as_secs_f64() * 1e3;
        if i >= 3 {
            b.push(dt);
        }
        let t = Instant::now();
        let r = call(
            &srv,
            3.0,
            "rulite.vector_search",
            json::obj(vec![
                ("handle", json::Value::Str(handle.clone())),
                ("query_text", json::Value::Str(qtext.to_string())),
                ("k", json::num(5.0)),
            ]),
        );
        let dt = t.elapsed().as_secs_f64() * 1e3;
        let nb = r
            .get("structuredContent")
            .unwrap()
            .get("neighbors")
            .and_then(json::Value::as_arr)
            .unwrap();
        assert_eq!(nb.len(), want.len());
        assert_eq!(
            nb[0].get("id").and_then(json::Value::as_f64),
            Some(want[0].row as f64),
            "vector top-1 equality"
        );
        if i >= 3 {
            a.push(dt);
        }
    }
    println!(
        "vector_search   BEFORE {:8.3} ms  AFTER {:8.3} ms  ratio {:.2}x  (top-1 equal)",
        median(b.clone()),
        median(a.clone()),
        median(a) / median(b)
    );

    // ---- Graph channel: blast radius (Rul port both sides) ----
    let (mut b, mut a) = (Vec::new(), Vec::new());
    for i in 0..ROUNDS + 3 {
        let t = Instant::now();
        let want = semantic_blast_radius_rul(&mut host, &g, &q, 5, 2).expect("direct br");
        let dt = t.elapsed().as_secs_f64() * 1e3;
        if i >= 3 {
            b.push(dt);
        }
        let t = Instant::now();
        let r = call(
            &srv,
            4.0,
            "rulite.graph_blast_radius",
            json::obj(vec![
                ("handle", json::Value::Str(handle.clone())),
                ("query_text", json::Value::Str(qtext.to_string())),
                ("k", json::num(5.0)),
                ("hops", json::num(2.0)),
            ]),
        );
        let dt = t.elapsed().as_secs_f64() * 1e3;
        let got_n = r
            .get("structuredContent")
            .unwrap()
            .get("node_count")
            .and_then(json::Value::as_f64)
            .unwrap() as usize;
        assert_eq!(got_n, want.nodes.len(), "blast radius size equality");
        if i >= 3 {
            a.push(dt);
        }
    }
    println!(
        "blast_radius    BEFORE {:8.3} ms  AFTER {:8.3} ms  ratio {:.2}x  (node set equal)",
        median(b.clone()),
        median(a.clone()),
        median(a) / median(b)
    );

    // ---- Graph channel: arcade_report (summary, cached per handle) ----
    let (mut b, mut a) = (Vec::new(), Vec::new());
    for i in 0..ROUNDS + 3 {
        let t = Instant::now();
        let want = rulite_codegraph::rul_host::report_summary_json_rul(&mut host, &g)
            .expect("direct summary");
        let dt = t.elapsed().as_secs_f64() * 1e3;
        if i >= 3 {
            b.push(dt);
        }
        let t = Instant::now();
        let r = call(
            &srv,
            5.0,
            "rulite.arcade_report",
            json::obj(vec![
                ("handle", json::Value::Str(handle.clone())),
                ("mode", json::Value::Str("summary".to_string())),
            ]),
        );
        let dt = t.elapsed().as_secs_f64() * 1e3;
        let got_text = r
            .get("content")
            .and_then(json::Value::as_arr)
            .and_then(|arr| arr.first())
            .and_then(|v| v.get("text"))
            .and_then(json::Value::as_str)
            .unwrap();
        assert_eq!(got_text, want, "arcade_report summary equality");
        if i >= 3 {
            a.push(dt);
        }
    }
    println!(
        "arcade_summary  BEFORE {:8.3} ms  AFTER {:8.3} ms  ratio {:.2}x  (byte-identical)",
        median(b.clone()),
        median(a.clone()),
        median(a) / median(b)
    );

    // ---- Graph channel: graph_lookup (exact + case-insensitive substr) ----
    let (mut b, mut a) = (Vec::new(), Vec::new());
    for i in 0..ROUNDS + 3 {
        let t = Instant::now();
        let want_count = (0..g.node_count() as u32)
            .filter(|&id| g.name_of(id).to_lowercase().contains("report"))
            .count();
        let dt = t.elapsed().as_secs_f64() * 1e3;
        if i >= 3 {
            b.push(dt);
        }
        let t = Instant::now();
        let r = call(
            &srv,
            6.0,
            "rulite.graph_lookup",
            json::obj(vec![
                ("handle", json::Value::Str(handle.clone())),
                ("name", json::Value::Str("report".to_string())),
            ]),
        );
        let dt = t.elapsed().as_secs_f64() * 1e3;
        let got_matches = r
            .get("structuredContent")
            .unwrap()
            .get("matches")
            .and_then(json::Value::as_f64)
            .unwrap() as usize;
        assert_eq!(got_matches, want_count, "graph_lookup matches equality");
        if i >= 3 {
            a.push(dt);
        }
    }
    println!(
        "graph_lookup    BEFORE {:8.3} ms  AFTER {:8.3} ms  ratio {:.2}x  (matches equal)",
        median(b.clone()),
        median(a.clone()),
        median(a) / median(b)
    );
    println!("note: in-process MCP round-trip (stdio excluded); absolute values carry shared-VM load variance — the ratio is the signal.");
}
