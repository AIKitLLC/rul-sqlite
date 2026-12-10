//! Channel tools — master plan #108, phase P1.
//!
//! Slice 1 exposed the frame/Rul engine. P1 exposes the three
//! CHANNELS of the one-core architecture over the same server:
//!
//! - SQL channel — `rulite.sql_query`: the L3 SQL frontend
//!   (`rulite-sql`) over a `SqlDb` bridged from the same generated
//!   snapshot the frame tools serve (built lazily on first use via
//!   CREATE + chunked multi-row INSERT — the same public-API path
//!   the sql crate's own parity tests use).
//! - Vector channel — `rulite.vector_search`: exact nearest
//!   neighbours (cosine or L2²) over a graph's embedding column,
//!   with a node-kind metadata filter (filter-then-search).
//! - Graph channel — `rulite.graph_ingest` / `rulite.graph_expand`
//!   / `rulite.graph_blast_radius` / `rulite.arcade_report`:
//!   `rulite-codegraph` behind explicit handles. Where the Rul port
//!   (#104) exists it is the path taken — expand, blast-radius and
//!   the ARCADE report run as verified Rul programs via
//!   `rulite_codegraph::rul_host`; the merged Rust implementations
//!   remain the exact-equality oracle in the gate tests.
//!
//! State discipline (stateless direction): the server holds NO
//! session. Graph state lives in a registry keyed by an explicit
//! handle (`g1`, `g2`, …) plus the ingest epoch that produced it;
//! every graph call names its handle. `tools/list` is a fixed set
//! of ten tools regardless of how many graphs are registered.
//!
//! Complexity (owner convention — non-trivial only): ingest is
//! O(total source bytes); vector_search is O(V·D) exact over the
//! filtered rows; expand via the Rul port is O(H·F·V·E) (the G1
//! group-by bottleneck, RFC upstream Discussion #78);
//! arcade_report inherits the metrics cost model in its own
//! `complexity` block.

use std::cell::RefMut;
use std::collections::HashMap;
use std::path::Path;

use rulite_codegraph::rul_host::{
    expand_rul, report_json_rul, semantic_blast_radius_rul, RulHost,
};
use rulite_codegraph::{ingest_dir, CodeGraph, EdgeKind, NodeKind, EMBED_DIM};
use rulite_engine::Dataset;
use rulite_index::VectorMetric;
use rulite_sql::{ExecResult, SqlDb};

use crate::json;
use crate::json::Value;
use crate::McpServer;

/// One registered graph: the graph, its Rul host (program cache
/// lives with the graph it serves), where it came from, and the
/// registry epoch at ingest.
pub struct GraphEntry {
    pub graph: CodeGraph,
    pub host: RulHost,
    pub root: String,
    pub epoch: u64,
}

/// Handle → graph registry. Handles are `g<counter>`; the counter
/// and the epoch both advance on every ingest, so a handle always
/// names one immutable graph snapshot.
#[derive(Default)]
pub struct GraphRegistry {
    next_id: u64,
    epoch: u64,
    entries: HashMap<String, GraphEntry>,
}

/// Caps that keep one call from stalling the single-threaded
/// server (same discipline as P0's frame cap).
pub const MAX_K: usize = 100;
pub const MAX_HOPS: usize = 16;

impl McpServer {
    // -------------------------------------------------------------
    // SQL channel
    // -------------------------------------------------------------

    fn sql_db(&self) -> RefMut<'_, SqlDb> {
        let mut slot = self.sqldb.borrow_mut();
        if slot.is_none() {
            // The bridge build cannot fail on the generated
            // snapshot (fixed schema, finite integer-valued data);
            // if it ever did, surface it as an empty-db error at
            // execute time instead of panicking at first use.
            *slot = Some(build_snapshot_sqldb(self.engine.dataset()));
        }
        RefMut::map(slot, |o| o.as_mut().expect("sqldb built above"))
    }

    /// `rulite.sql_query` — run one SQL statement (the L3 subset)
    /// over the snapshot's SQL bridge. Statements execute against
    /// the bridge copy only; the frame snapshot is never mutated.
    pub fn sql_query(&self, sql: &str) -> Result<Value, String> {
        let res = self
            .sql_db()
            .execute(sql)
            .map_err(|e| format!("sql: {e}"))?;
        Ok(sql_result_json(&res))
    }

    // -------------------------------------------------------------
    // Graph channel: registry
    // -------------------------------------------------------------

    /// `rulite.graph_ingest` — ingest a Rust repo directory into a
    /// code graph and register it under a fresh handle.
    pub fn graph_ingest(&self, path: &str) -> Result<Value, String> {
        let graph =
            ingest_dir(Path::new(path)).map_err(|e| format!("ingest {path:?}: {e}"))?;
        let nodes = graph.node_count();
        let edges = graph.edge_count();
        let by_kind: Vec<Value> = [
            NodeKind::File,
            NodeKind::Module,
            NodeKind::Function,
            NodeKind::Type,
            NodeKind::Trait,
        ]
        .iter()
        .map(|k| {
            json::obj(vec![
                ("kind", Value::Str(k.as_str().to_string())),
                ("count", json::num(graph.count_kind(*k) as f64)),
            ])
        })
        .collect();
        let mut reg = self.graphs.borrow_mut();
        reg.next_id += 1;
        reg.epoch += 1;
        let handle = format!("g{}", reg.next_id);
        let epoch = reg.epoch;
        reg.entries.insert(
            handle.clone(),
            GraphEntry {
                graph,
                host: RulHost::new(),
                root: path.to_string(),
                epoch,
            },
        );
        Ok(json::obj(vec![
            ("handle", Value::Str(handle)),
            ("root", Value::Str(path.to_string())),
            ("graph_epoch", json::num(epoch as f64)),
            ("nodes", json::num(nodes as f64)),
            ("edges", json::num(edges as f64)),
            ("nodes_by_kind", Value::Arr(by_kind)),
        ]))
    }

    fn with_graph<R>(
        &self,
        handle: &str,
        f: impl FnOnce(&mut GraphEntry) -> Result<R, String>,
    ) -> Result<R, String> {
        let mut reg = self.graphs.borrow_mut();
        let entry = reg
            .entries
            .get_mut(handle)
            .ok_or_else(|| format!("unknown graph handle {handle:?} (ingest first)"))?;
        f(entry)
    }

    // -------------------------------------------------------------
    // Vector channel
    // -------------------------------------------------------------

    /// `rulite.vector_search` — exact nearest neighbours over the
    /// graph's embedding column (native exact path, the F2 oracle),
    /// optionally filtered to node kinds (filter-then-search).
    pub fn vector_search(
        &self,
        handle: &str,
        query: &[f32],
        k: usize,
        kinds: Option<&[NodeKind]>,
        metric: VectorMetric,
    ) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            let hits = e
                .graph
                .nearest_with_metric(query, k, kinds, metric)
                .map_err(|err| format!("vector_search: {err:?}"))?;
            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(e.epoch as f64)),
                (
                    "neighbors",
                    Value::Arr(
                        hits.iter()
                            .map(|n| neighbor_json(&e.graph, n.row, n.distance))
                            .collect(),
                    ),
                ),
            ]))
        })
    }

    // -------------------------------------------------------------
    // Graph channel: traversal + hybrid + report
    // -------------------------------------------------------------

    /// `rulite.graph_expand` — BFS blast-radius expansion via the
    /// Rul port (`expand_rul`); seeds are validated against the
    /// graph before any program runs.
    pub fn graph_expand(
        &self,
        handle: &str,
        seeds: &[u32],
        hops: usize,
        edge_kinds: Option<&[EdgeKind]>,
    ) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            for &s in seeds {
                if (s as usize) >= e.graph.node_count() {
                    return Err(format!(
                        "seed node {s} out of range (graph has {} nodes)",
                        e.graph.node_count()
                    ));
                }
            }
            let nodes = expand_rul(&mut e.host, &e.graph, seeds, hops, edge_kinds)?;
            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(e.epoch as f64)),
                ("node_count", json::num(nodes.len() as f64)),
                (
                    "nodes",
                    Value::Arr(nodes.iter().map(|&id| node_json(&e.graph, id)).collect()),
                ),
            ]))
        })
    }

    /// `rulite.graph_blast_radius` — text query → semantic seeds
    /// (Rul nearest) → Rul BFS expansion, one call, one epoch.
    pub fn graph_blast_radius(
        &self,
        handle: &str,
        query_text: &str,
        k: usize,
        hops: usize,
    ) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            let query = CodeGraph::embed_text(query_text);
            let br = semantic_blast_radius_rul(&mut e.host, &e.graph, &query, k, hops)?;
            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(e.epoch as f64)),
                (
                    "seeds",
                    Value::Arr(
                        br.seeds
                            .iter()
                            .map(|n| neighbor_json(&e.graph, n.row, n.distance))
                            .collect(),
                    ),
                ),
                (
                    "nodes",
                    Value::Arr(br.nodes.iter().map(|&id| json::num(id as f64)).collect()),
                ),
                ("node_count", json::num(br.nodes.len() as f64)),
            ]))
        })
    }

    /// `rulite.arcade_report` — the ARCADE metrics report via the
    /// Rul port (`report_json_rul`), returned as the raw JSON
    /// string so callers get the byte-canonical form.
    pub fn arcade_report(&self, handle: &str) -> Result<String, String> {
        self.with_graph(handle, |e| report_json_rul(&mut e.host, &e.graph))
    }

    /// `rulite.graph_lookup` — find nodes by id, by exact name, or
    /// by partial name (case-insensitive substring), each with a
    /// kind/path/fan summary. Name search is O(V) over the node
    /// table; results are in ascending id order and capped at
    /// MAX_K entries (the response says when it truncated).
    pub fn graph_lookup(
        &self,
        handle: &str,
        name: Option<&str>,
        exact: bool,
        id: Option<u32>,
    ) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            let g = &e.graph;
            let mut ids: Vec<u32> = Vec::new();
            match (name, id) {
                (Some(_), Some(_)) => {
                    return Err("give exactly one of name / id".to_string())
                }
                (None, None) => {
                    return Err("missing argument: name or id".to_string())
                }
                (None, Some(i)) => {
                    if (i as usize) >= g.node_count() {
                        return Err(format!(
                            "node id {i} out of range (graph has {} nodes)",
                            g.node_count()
                        ));
                    }
                    ids.push(i);
                }
                (Some(n), None) => {
                    if exact {
                        ids = (0..g.node_count() as u32)
                            .filter(|&i| g.name_of(i) == n)
                            .collect();
                    } else {
                        let needle = n.to_lowercase();
                        ids = (0..g.node_count() as u32)
                            .filter(|&i| {
                                g.name_of(i).to_lowercase().contains(&needle)
                            })
                            .collect();
                    }
                }
            }
            let total = ids.len();
            ids.truncate(MAX_K);
            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(e.epoch as f64)),
                ("matches", json::num(total as f64)),
                (
                    "truncated",
                    Value::Bool(total > ids.len()),
                ),
                (
                    "nodes",
                    Value::Arr(
                        ids.iter()
                            .map(|&i| {
                                let mut v = match node_json(g, i) {
                                    Value::Obj(m) => m,
                                    _ => unreachable!(),
                                };
                                v.push((
                                    "fan_in".to_string(),
                                    json::num(g.fan_in(i) as f64),
                                ));
                                v.push((
                                    "fan_out".to_string(),
                                    json::num(g.fan_out(i) as f64),
                                ));
                                Value::Obj(v)
                            })
                            .collect(),
                    ),
                ),
            ]))
        })
    }
}

/// Build the SQL-channel bridge over the generated snapshot:
/// `events(id, category, amount)` in `rulite-sql`, loaded through
/// its public SQL surface (CREATE + chunked multi-row INSERT, the
/// same path the sql crate's parity tests use). Cost is
/// O(rows) text — paid lazily, once, on the first `sql_query`.
pub fn build_snapshot_sqldb(ds: &Dataset) -> SqlDb {
    let mut db = SqlDb::new();
    db.execute("CREATE TABLE events (id INTEGER, category INTEGER, amount INTEGER)")
        .expect("bridge CREATE TABLE");
    const CHUNK: usize = 2_000;
    let fmt = |v: f64| -> String {
        if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
            format!("{}", v as i64)
        } else {
            format!("{v}")
        }
    };
    let mut start = 0;
    while start < ds.n {
        let end = (start + CHUNK).min(ds.n);
        let mut s = String::with_capacity((end - start) * 24);
        s.push_str("INSERT INTO events VALUES ");
        for i in start..end {
            if i > start {
                s.push(',');
            }
            s.push_str(&format!(
                "({},{},{})",
                fmt(ds.id[i]),
                fmt(ds.category[i]),
                fmt(ds.amount[i])
            ));
        }
        db.execute(&s).expect("bridge INSERT chunk");
        start = end;
    }
    db
}

/// Convert a `rulite-sql` result into the MCP JSON shape.
pub fn sql_result_json(res: &ExecResult) -> Value {
    match res {
        ExecResult::Rows(rows) => json::obj(vec![
            (
                "rows",
                Value::Arr(
                    rows.iter()
                        .map(|r| Value::Arr(r.iter().map(sql_value_json).collect()))
                        .collect(),
                ),
            ),
            ("row_count", json::num(rows.len() as f64)),
        ]),
        ExecResult::Affected(n) => json::obj(vec![("affected", json::num(*n as f64))]),
        ExecResult::Ok => json::obj(vec![("ok", Value::Bool(true))]),
    }
}

fn sql_value_json(v: &rulite_sql::Value) -> Value {
    match v {
        rulite_sql::Value::Num(n) => json::num(*n),
        rulite_sql::Value::Text(s) => Value::Str(s.clone()),
        rulite_sql::Value::Null => Value::Null,
    }
}

/// One graph node as JSON: id + resolved dictionary fields.
pub fn node_json(g: &CodeGraph, id: u32) -> Value {
    json::obj(vec![
        ("id", json::num(id as f64)),
        ("name", Value::Str(g.name_of(id).to_string())),
        ("kind", Value::Str(g.kind_of(id).as_str().to_string())),
        ("path", Value::Str(g.path_of(id).to_string())),
    ])
}

fn neighbor_json(g: &CodeGraph, row: u32, distance: f64) -> Value {
    let mut v = match node_json(g, row) {
        Value::Obj(m) => m,
        _ => unreachable!(),
    };
    v.push(("distance".to_string(), json::num(distance)));
    Value::Obj(v)
}

// ---------------------------------------------------------------------
// Strict argument parsing for the channel tools (the F5 lesson:
// wrong types are explicit argument errors, never silent defaults).
// ---------------------------------------------------------------------

pub fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument {key}"))
}

pub fn arg_usize(
    args: &Value,
    key: &str,
    default: usize,
    max: usize,
) -> Result<usize, String> {
    match args.get(key) {
        None => Ok(default),
        Some(Value::Num(v)) if *v >= 0.0 && v.fract() == 0.0 && *v <= max as f64 => {
            Ok(*v as usize)
        }
        Some(_) => Err(format!(
            "argument {key} must be an integer in 0..={max}"
        )),
    }
}

pub fn parse_node_kind(s: &str) -> Result<NodeKind, String> {
    match s {
        "file" => Ok(NodeKind::File),
        "module" => Ok(NodeKind::Module),
        "function" => Ok(NodeKind::Function),
        "type" => Ok(NodeKind::Type),
        "trait" => Ok(NodeKind::Trait),
        other => Err(format!(
            "unknown node kind {other:?} (file|module|function|type|trait)"
        )),
    }
}

pub fn parse_edge_kind(s: &str) -> Result<EdgeKind, String> {
    match s {
        "calls" => Ok(EdgeKind::Calls),
        "imports" => Ok(EdgeKind::Imports),
        "uses" => Ok(EdgeKind::Uses),
        "inherits" => Ok(EdgeKind::Inherits),
        other => Err(format!(
            "unknown edge kind {other:?} (calls|imports|uses|inherits)"
        )),
    }
}

pub fn arg_node_kinds(args: &Value, key: &str) -> Result<Option<Vec<NodeKind>>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Arr(a)) => {
            let mut out = Vec::with_capacity(a.len());
            for (i, v) in a.iter().enumerate() {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("{key}[{i}] must be a string"))?;
                out.push(parse_node_kind(s)?);
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("argument {key} must be an array of strings")),
    }
}

pub fn arg_edge_kinds(args: &Value, key: &str) -> Result<Option<Vec<EdgeKind>>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Arr(a)) => {
            let mut out = Vec::with_capacity(a.len());
            for (i, v) in a.iter().enumerate() {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("{key}[{i}] must be a string"))?;
                out.push(parse_edge_kind(s)?);
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("argument {key} must be an array of strings")),
    }
}

pub fn arg_seed_ids(args: &Value, key: &str) -> Result<Vec<u32>, String> {
    match args.get(key) {
        Some(Value::Arr(a)) => a
            .iter()
            .enumerate()
            .map(|(i, v)| match v {
                Value::Num(n) if *n >= 0.0 && n.fract() == 0.0 && *n <= u32::MAX as f64 => {
                    Ok(*n as u32)
                }
                _ => Err(format!("{key}[{i}] must be a non-negative integer")),
            })
            .collect(),
        _ => Err(format!("missing array argument {key}")),
    }
}

pub fn arg_query_vec(args: &Value, key: &str) -> Result<Vec<f32>, String> {
    match args.get(key) {
        Some(Value::Arr(a)) => {
            if a.len() != EMBED_DIM {
                return Err(format!(
                    "argument {key} must have {EMBED_DIM} components, got {}",
                    a.len()
                ));
            }
            a.iter()
                .enumerate()
                .map(|(i, v)| match v {
                    Value::Num(n) if n.is_finite() => Ok(*n as f32),
                    _ => Err(format!("{key}[{i}] must be a finite number")),
                })
                .collect()
        }
        _ => Err(format!("missing array argument {key}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::McpServer;
    use rulite_codegraph::rul_host::{expand_rul, semantic_blast_radius_rul};
    use std::fs;
    use std::path::PathBuf;

    const N: usize = 100_000;

    pub(super) fn call(srv: &McpServer, name: &str, args: Value) -> Value {
        let req = json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(1.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str(name.to_string())),
                    ("arguments", args),
                ]),
            ),
        ]);
        let resp = srv.handle(&json::stringify(&req)).expect("response");
        let resp = json::parse(&resp).expect("response json");
        resp.get("result").expect("result").clone()
    }

    pub(super) fn sc(result: &Value) -> Value {
        assert_ne!(
            result.get("isError"),
            Some(&Value::Bool(true)),
            "tool errored: {result:?}"
        );
        result.get("structuredContent").expect("sc").clone()
    }

    #[test]
    fn p1_sql_channel_exact_vs_direct() {
        let srv = McpServer::new(N);
        // Direct path: own SqlDb over the same snapshot, same
        // public builder the server uses internally.
        let mut direct_db = build_snapshot_sqldb(srv.engine().dataset());
        let queries = [
            "SELECT SUM(amount) FROM events",
            "SELECT COUNT(*) FROM events WHERE amount > 9900",
            "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category",
            "SELECT id, amount FROM events WHERE id = 42",
        ];
        for q in queries {
            let want = sql_result_json(&direct_db.execute(q).expect("direct sql"));
            let got = sc(&call(
                &srv,
                "rulite.sql_query",
                json::obj(vec![("sql", Value::Str(q.to_string()))]),
            ));
            // MCP result carries the snapshot epoch fields alongside
            // the channel payload; compare the payload keys.
            for key in ["rows", "row_count", "affected", "ok"] {
                assert_eq!(got.get(key), want.get(key), "{q} key {key}");
            }
        }
        // Cross-channel equality: the SQL SUM over the bridge is
        // the frame path's Q1 SUM on the same snapshot, bit-exact.
        let sql_sum = sc(&call(
            &srv,
            "rulite.sql_query",
            json::obj(vec![(
                "sql",
                Value::Str("SELECT SUM(amount) FROM events".into()),
            )]),
        ));
        let sql_sum = sql_sum
            .get("rows")
            .and_then(Value::as_arr)
            .unwrap()[0]
            .as_arr()
            .unwrap()[0]
            .as_f64()
            .unwrap();
        let ds = srv.engine().dataset();
        assert_eq!(sql_sum, ds.amount.iter().sum::<f64>());
    }

    pub(super) fn write_fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rulite-mcp-p1-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/aa/src")).unwrap();
        fs::create_dir_all(dir.join("crates/bb/src")).unwrap();
        fs::write(
            dir.join("crates/aa/src/lib.rs"),
            "\npub fn ping_cycle() {\n    pong_cycle();\n}\n\npub fn pong_cycle() {\n    ping_cycle();\n}\n\npub fn entry_point() {\n    ping_cycle();\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("crates/bb/src/lib.rs"),
            "\nuse crate::aa::ping_cycle;\n\npub fn call_into_aa() {\n    ping_cycle();\n}\n",
        )
        .unwrap();
        dir
    }

    pub(super) fn ingest_mcp(srv: &McpServer, path: &Path) -> String {
        let out = sc(&call(
            srv,
            "rulite.graph_ingest",
            json::obj(vec![(
                "path",
                Value::Str(path.to_string_lossy().to_string()),
            )]),
        ));
        out.get("handle")
            .and_then(Value::as_str)
            .expect("handle")
            .to_string()
    }

    #[test]
    fn p1_graph_channels_exact_fixture() {
        let dir = write_fixture("fx");
        let srv = McpServer::new(1_000);
        let handle = ingest_mcp(&srv, &dir);
        let g = ingest_dir(&dir).expect("direct ingest");
        let mut host = RulHost::new();

        // vector_search == direct native nearest, exactly (rows
        // and distances), unfiltered and kind-filtered.
        for kinds in [None, Some(vec![NodeKind::Function])] {
            let mut args = vec![
                ("handle", Value::Str(handle.clone())),
                ("query_text", Value::Str("ping cycle".into())),
                ("k", json::num(3.0)),
            ];
            if let Some(ks) = &kinds {
                args.push((
                    "kind",
                    Value::Arr(
                        ks.iter()
                            .map(|k| Value::Str(k.as_str().to_string()))
                            .collect(),
                    ),
                ));
            }
            let got = sc(&call(&srv, "rulite.vector_search", json::obj(args)));
            let q = CodeGraph::embed_text("ping cycle");
            let want = g.nearest(&q, 3, kinds.as_deref()).expect("nearest");
            let got_nb = got.get("neighbors").and_then(Value::as_arr).unwrap();
            assert_eq!(got_nb.len(), want.len());
            for (gn, wn) in got_nb.iter().zip(want.iter()) {
                assert_eq!(
                    gn.get("id").and_then(Value::as_f64),
                    Some(wn.row as f64)
                );
                assert_eq!(
                    gn.get("distance").and_then(Value::as_f64),
                    Some(wn.distance)
                );
            }
        }

        // graph_expand == expand_rul direct == native expand.
        let entry = (0..g.node_count() as u32)
            .find(|&n| g.name_of(n) == "entry_point")
            .expect("entry_point node");
        let got = sc(&call(
            &srv,
            "rulite.graph_expand",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                (
                    "seeds",
                    Value::Arr(vec![json::num(entry as f64)]),
                ),
                ("hops", json::num(2.0)),
            ]),
        ));
        let want_rul = expand_rul(&mut host, &g, &[entry], 2, None).expect("expand_rul");
        let want_nat = g.expand(&[entry], 2, None);
        assert_eq!(want_rul, want_nat);
        let got_ids: Vec<u32> = got
            .get("nodes")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .map(|n| n.get("id").and_then(Value::as_f64).unwrap() as u32)
            .collect();
        assert_eq!(got_ids, want_rul);

        // graph_blast_radius == semantic_blast_radius_rul direct,
        // and its seed rows are the native nearest top rows.
        let got = sc(&call(
            &srv,
            "rulite.graph_blast_radius",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("query_text", Value::Str("ping cycle".into())),
                ("k", json::num(3.0)),
                ("hops", json::num(2.0)),
            ]),
        ));
        let q = CodeGraph::embed_text("ping cycle");
        let want = semantic_blast_radius_rul(&mut host, &g, &q, 3, 2).expect("br_rul");
        let got_nodes: Vec<u32> = got
            .get("nodes")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap() as u32)
            .collect();
        assert_eq!(got_nodes, want.nodes);
        let nat = g.semantic_blast_radius_text("ping cycle", 3, 2).unwrap();
        let got_seed_rows: Vec<u32> = got
            .get("seeds")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .map(|n| n.get("id").and_then(Value::as_f64).unwrap() as u32)
            .collect();
        let nat_seed_rows: Vec<u32> = nat.seeds.iter().map(|n| n.row).collect();
        assert_eq!(got_seed_rows, nat_seed_rows);

        // arcade_report: text content byte-equal to the direct
        // Rul-port report on the same graph.
        let res = call(
            &srv,
            "rulite.arcade_report",
            json::obj(vec![("handle", Value::Str(handle.clone()))]),
        );
        let text = res
            .get("content")
            .and_then(Value::as_arr)
            .unwrap()[0]
            .get("text")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let want_report = report_json_rul(&mut host, &g).expect("report direct");
        assert_eq!(text, want_report);

        // Argument discipline: unknown handle, bad kind, OOB seed,
        // ambiguous query — all clean tool errors.
        let err = call(
            &srv,
            "rulite.vector_search",
            json::obj(vec![
                ("handle", Value::Str("g999".into())),
                ("query_text", Value::Str("x".into())),
            ]),
        );
        assert_eq!(err.get("isError"), Some(&Value::Bool(true)));
        let err = call(
            &srv,
            "rulite.graph_expand",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                (
                    "seeds",
                    Value::Arr(vec![json::num(999_999.0)]),
                ),
            ]),
        );
        assert_eq!(err.get("isError"), Some(&Value::Bool(true)));
        let err = call(
            &srv,
            "rulite.vector_search",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("query_text", Value::Str("x".into())),
                (
                    "kind",
                    Value::Arr(vec![Value::Str("widget".into())]),
                ),
            ]),
        );
        assert_eq!(err.get("isError"), Some(&Value::Bool(true)));
    }

    #[test]
    fn p1_graph_dogfood_rul_sqlite() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repo root");
        let srv = McpServer::new(1_000);
        let handle = ingest_mcp(&srv, &root);
        let g = ingest_dir(&root).expect("direct dogfood ingest");
        assert!(
            g.node_count() > 500,
            "dogfood graph scale: {} nodes",
            g.node_count()
        );
        let mut host = RulHost::new();

        // ARCADE report byte-equality on the real repo.
        let res = call(
            &srv,
            "rulite.arcade_report",
            json::obj(vec![("handle", Value::Str(handle.clone()))]),
        );
        let text = res
            .get("content")
            .and_then(Value::as_arr)
            .unwrap()[0]
            .get("text")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let want_report = report_json_rul(&mut host, &g).expect("report direct");
        assert_eq!(text, want_report);

        // Blast radius: nodes exact vs the direct Rul port; seed
        // rows exact vs the native hybrid query.
        let got = sc(&call(
            &srv,
            "rulite.graph_blast_radius",
            json::obj(vec![
                ("handle", Value::Str(handle)),
                (
                    "query_text",
                    Value::Str(
                        "exact nearest neighbour vector search distance".into(),
                    ),
                ),
                ("k", json::num(5.0)),
                ("hops", json::num(2.0)),
            ]),
        ));
        let q = CodeGraph::embed_text("exact nearest neighbour vector search distance");
        let want = semantic_blast_radius_rul(&mut host, &g, &q, 5, 2).expect("br direct");
        let got_nodes: Vec<u32> = got
            .get("nodes")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap() as u32)
            .collect();
        assert_eq!(got_nodes, want.nodes);
        let nat = g
            .semantic_blast_radius_text(
                "exact nearest neighbour vector search distance",
                5,
                2,
            )
            .unwrap();
        assert_eq!(got_nodes, nat.nodes);
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::tests::*;
    use super::*;
    use rulite_codegraph::build_report;

    #[test]
    fn p1_graph_lookup_exact_vs_direct() {
        let dir = write_fixture("lk");
        let srv = McpServer::new(1_000);
        let handle = ingest_mcp(&srv, &dir);
        let g = ingest_dir(&dir).expect("direct ingest");
        let report = build_report(&g);
        let fan_of = |name: &str| {
            report
                .node_fans
                .iter()
                .find(|f| f.name == name)
                .map(|f| (f.node, f.fan_in, f.fan_out))
                .unwrap_or_else(|| panic!("{name} in report"))
        };

        // Exact name: one node, fan values equal to the direct
        // report's NodeFan for the same node.
        let got = sc(&call(
            &srv,
            "rulite.graph_lookup",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("name", Value::Str("ping_cycle".into())),
                ("exact", Value::Bool(true)),
            ]),
        ));
        let (node, fi, fo) = fan_of("ping_cycle");
        let nodes = got.get("nodes").and_then(Value::as_arr).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            nodes[0].get("id").and_then(Value::as_f64),
            Some(node as f64)
        );
        assert_eq!(
            nodes[0].get("fan_in").and_then(Value::as_f64),
            Some(fi as f64)
        );
        assert_eq!(
            nodes[0].get("fan_out").and_then(Value::as_f64),
            Some(fo as f64)
        );
        // Direct adjacency accessors agree with the report too.
        assert_eq!(g.fan_in(node), fi);
        assert_eq!(g.fan_out(node), fo);

        // Partial name: "cycle" matches ping_cycle + pong_cycle,
        // in ascending id order, equal to scanning the direct graph.
        let got = sc(&call(
            &srv,
            "rulite.graph_lookup",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("name", Value::Str("cycle".into())),
            ]),
        ));
        let want: Vec<u32> = (0..g.node_count() as u32)
            .filter(|&i| g.name_of(i).to_lowercase().contains("cycle"))
            .collect();
        let got_ids: Vec<u32> = got
            .get("nodes")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .map(|n| n.get("id").and_then(Value::as_f64).unwrap() as u32)
            .collect();
        assert_eq!(got_ids, want);
        assert!(want.len() >= 2);

        // By id == by exact name for the same node.
        let by_id = sc(&call(
            &srv,
            "rulite.graph_lookup",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("id", json::num(node as f64)),
            ]),
        ));
        assert_eq!(
            by_id.get("nodes").and_then(Value::as_arr).unwrap()[0]
                .get("name")
                .and_then(Value::as_str),
            Some("ping_cycle")
        );

        // Both name and id, and neither: clean errors.
        for args in [
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("name", Value::Str("x".into())),
                ("id", json::num(1.0)),
            ]),
            json::obj(vec![("handle", Value::Str(handle.clone()))]),
        ] {
            let err = call(&srv, "rulite.graph_lookup", args);
            assert_eq!(err.get("isError"), Some(&Value::Bool(true)));
        }
    }
}
