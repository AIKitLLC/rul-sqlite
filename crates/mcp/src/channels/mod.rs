//! Channel operations — master plan #108, phase P1.
//!
//! Slice 1 exposed the frame/Rul engine. P1 exposes the three
//! CHANNELS of the one-core architecture over the same server, as
//! operations in the catalog (see `crate::catalog`; the surface
//! is the `rulite.search` / `rulite.execute` meta-tool pair):
//!
//! - SQL channel — `sql_query`: the L3 SQL frontend
//!   (`rulite-sql`) over a `SqlDb` bridged from the same generated
//!   snapshot the frame operations serve (built lazily on first
//!   use via CREATE + chunked multi-row INSERT — the same
//!   public-API path the sql crate's own parity tests use).
//! - Vector channel — `vector_search`: exact nearest neighbours
//!   (cosine or L2²) over a graph's embedding column, with a
//!   node-kind metadata filter (filter-then-search).
//! - Graph channel — `graph_ingest` / `graph_lookup` /
//!   `graph_expand` / `graph_blast_radius` / `arcade_report` /
//!   `arcade_delta`:
//!   `rulite-codegraph` behind explicit handles. Where the Rul port
//!   (#104) exists it is the path taken — expand, blast-radius and
//!   the ARCADE report run as verified Rul programs via
//!   `rulite_codegraph::rul_host`; the merged Rust implementations
//!   remain the exact-equality oracle in the gate tests.
//!
//! State discipline (stateless direction): the server holds NO
//! session. Graph state lives in a registry keyed by an explicit
//! handle (`g1`, `g2`, …) plus the ingest epoch that produced it;
//! every graph call names its handle. `tools/list` is the fixed
//! meta-tool pair regardless of how many graphs are registered.
//!
//! Complexity (owner convention — non-trivial only): ingest is
//! O(total source bytes); vector_search is O(V·D) exact over the
//! filtered rows; expand via the Rul port is O(H·F·V·E) (the G1
//! group-by bottleneck, RFC upstream Discussion #78);
//! arcade_report inherits the metrics cost model in its own
//! `complexity` block.

// Module layout (owner rule 2026-12-10 — separate modules,
// clearly bounded): one submodule per channel; channels never
// import each other; everything shared lives here or in the
// core crates.
pub mod best_practices;
pub mod dep;
pub mod docs;
pub mod graph;
pub mod sql;
pub mod vector;

pub use sql::{build_snapshot_sqldb, sql_result_json};

use std::collections::HashMap;

use rulite_codegraph::rul_host::RulHost;
use rulite_codegraph::{CodeGraph, EdgeKind, NodeKind, EMBED_DIM};

use crate::json;
use crate::json::Value;

/// One registered graph: the graph, its Rul host (program cache
/// lives with the graph it serves), where it came from, the
/// registry epoch at ingest, and lazy caches for this immutable
/// snapshot (ARCADE report/JSON and inverted symbol-name index).
pub struct GraphEntry {
    pub graph: CodeGraph,
    pub host: RulHost,
    pub root: String,
    pub epoch: u64,
    pub(crate) cached_report: Option<rulite_codegraph::Report>,
    pub(crate) cached_report_json: Option<String>,
    pub(crate) cached_summary_json: Option<String>,
    pub(crate) name_index: Option<HashMap<u32, Vec<u32>>>,
    pub(crate) cached_scc: Option<Vec<bool>>,
}

impl GraphEntry {
    pub(crate) fn ensure_report(&mut self) -> Result<&rulite_codegraph::Report, String> {
        if self.cached_report.is_none() {
            let r = rulite_codegraph::rul_host::build_report_rul_fast(&mut self.host, &self.graph)?;
            self.cached_report = Some(r);
        }
        Ok(self.cached_report.as_ref().expect("populated above"))
    }

    pub(crate) fn ensure_name_index(&mut self) -> &HashMap<u32, Vec<u32>> {
        self.name_index.get_or_insert_with(|| {
            let mut idx: HashMap<u32, Vec<u32>> =
                HashMap::with_capacity(self.graph.name_dict.len());
            for (node_id, node) in self.graph.nodes.iter().enumerate() {
                idx.entry(node.name).or_default().push(node_id as u32);
            }
            idx
        })
    }

    pub(crate) fn ensure_scc_membership(&mut self) -> &[bool] {
        if self.cached_scc.is_none() {
            let scc = rulite_codegraph::explore::compute_scc_membership(&self.graph);
            self.cached_scc = Some(scc);
        }
        self.cached_scc.as_deref().expect("populated above")
    }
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

pub use best_practices::BestPracticesRegistry;
pub use docs::DocRegistry;

/// Caps that keep one call from stalling the single-threaded
/// server (same discipline as P0's frame cap).
pub const MAX_K: usize = 100;
pub const MAX_HOPS: usize = 16;

/// One graph node as JSON: id + resolved dictionary fields (+ 1-based `line` when present,
/// plus complexity metrics for `function` nodes).
pub fn node_json(g: &CodeGraph, id: u32) -> Value {
    let mut fields = vec![
        ("id", json::num(id as f64)),
        ("name", Value::Str(g.name_of(id).to_string())),
        ("kind", Value::Str(g.kind_of(id).as_str().to_string())),
        ("path", Value::Str(g.path_of(id).to_string())),
        ("module", Value::Str(g.module_of(id))),
        ("fqn", Value::Str(g.fqn_of(id))),
    ];
    let line = g.line_of(id);
    if line > 0 {
        fields.push(("line", json::num(line as f64)));
    }
    if g.kind_of(id) == NodeKind::Function {
        let c = g.complexity_of(id);
        fields.push(("cyclomatic", json::num(f64::from(c.cyclomatic))));
        fields.push(("cognitive", json::num(f64::from(c.cognitive))));
        fields.push(("max_loop_depth", json::num(f64::from(c.max_loop_depth))));
        fields.push(("loc", json::num(f64::from(c.loc))));
    }
    json::obj(fields)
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

pub fn arg_usize(args: &Value, key: &str, default: usize, max: usize) -> Result<usize, String> {
    match args.get(key) {
        None => Ok(default),
        Some(Value::Num(v)) if *v >= 0.0 && v.fract() == 0.0 && *v <= max as f64 => Ok(*v as usize),
        Some(_) => Err(format!("argument {key} must be an integer in 0..={max}")),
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
                    Value::Num(n) if (*n as f32).is_finite() => Ok(*n as f32),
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
    use rulite_codegraph::ingest_dir;
    use rulite_codegraph::rul_host::{expand_rul, report_json_rul, semantic_blast_radius_rul};
    use std::fs;
    use std::path::{Path, PathBuf};

    const N: usize = 100_000;

    /// Call one catalog operation through the meta-tool surface
    /// (`rulite.execute`), exactly as an external MCP client now
    /// must. `name` keeps the historical `rulite.<op>` spelling at
    /// the call sites; the op name is the part after the prefix.
    pub(super) fn call(srv: &McpServer, name: &str, args: Value) -> Value {
        let op = name.strip_prefix("rulite.").unwrap_or(name);
        let req = json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(1.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str("rulite.execute".to_string())),
                    (
                        "arguments",
                        json::obj(vec![
                            ("op", Value::Str(op.to_string())),
                            ("arguments", args),
                        ]),
                    ),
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
        let sql_sum = sql_sum.get("rows").and_then(Value::as_arr).unwrap()[0]
            .as_arr()
            .unwrap()[0]
            .as_f64()
            .unwrap();
        let ds = srv.engine().dataset();
        assert_eq!(sql_sum, ds.amount.iter().sum::<f64>());
    }

    pub(super) fn write_fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rulite-mcp-p1-{}-{tag}", std::process::id()));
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
        let srv = crate::McpServer::new(1_000);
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
                assert_eq!(gn.get("id").and_then(Value::as_f64), Some(wn.row as f64));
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
                ("seeds", Value::Arr(vec![json::num(entry as f64)])),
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
        let text = res.get("content").and_then(Value::as_arr).unwrap()[0]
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
                ("seeds", Value::Arr(vec![json::num(999_999.0)])),
            ]),
        );
        assert_eq!(err.get("isError"), Some(&Value::Bool(true)));
        let err = call(
            &srv,
            "rulite.vector_search",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("query_text", Value::Str("x".into())),
                ("kind", Value::Arr(vec![Value::Str("widget".into())])),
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
        let srv = crate::McpServer::new(1_000);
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
        let text = res.get("content").and_then(Value::as_arr).unwrap()[0]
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
                    Value::Str("exact nearest neighbour vector search distance".into()),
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
            .semantic_blast_radius_text("exact nearest neighbour vector search distance", 5, 2)
            .unwrap();
        assert_eq!(got_nodes, nat.nodes);
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::tests::*;
    use super::*;
    use rulite_codegraph::{build_report, ingest_dir};

    #[test]
    fn p1_graph_lookup_exact_vs_direct() {
        let dir = write_fixture("lk");
        let srv = crate::McpServer::new(1_000);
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

#[cfg(test)]
mod p4_tests {
    use super::tests::*;
    use super::*;
    use rulite_codegraph::delta::delta_json;
    use rulite_codegraph::ingest_ts::ingest_ts_dir;
    use rulite_codegraph::{build_report, ingest_dir};
    use std::fs;

    fn text_of(v: &Value) -> String {
        v.get("content")
            .and_then(|c| c.as_arr())
            .and_then(|a| a.first())
            .and_then(|t| t.get("text"))
            .and_then(|t| t.as_str())
            .expect("text content")
            .to_string()
    }

    /// P4 gate (#108): arcade_delta over MCP equals the direct
    /// delta over direct reports, byte for byte; TS ingest via
    /// MCP (lang=ts) matches the direct TS ingest.
    #[test]
    fn p4_delta_and_ts_ingest_exact_vs_direct() {
        let base_dir = write_fixture("p4base");
        let head_dir = write_fixture("p4head");
        let srv = crate::McpServer::new(1_000);
        let h_base = ingest_mcp(&srv, &base_dir);
        let h_head = ingest_mcp(&srv, &head_dir);

        let got = call(
            &srv,
            "rulite.arcade_delta",
            json::obj(vec![
                ("base", Value::Str(h_base.clone())),
                ("head", Value::Str(h_head.clone())),
            ]),
        );
        let want = delta_json(
            &build_report(&ingest_dir(&base_dir).unwrap()),
            &build_report(&ingest_dir(&head_dir).unwrap()),
        );
        assert_eq!(
            text_of(&got),
            want,
            "MCP delta must byte-equal the direct delta"
        );

        // TS ingest through the MCP frontend selector.
        let ts_dir = std::env::temp_dir().join(format!("rulite-mcp-ts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ts_dir);
        fs::create_dir_all(&ts_dir).unwrap();
        fs::write(
            ts_dir.join("m.ts"),
            "export function f(): void {\n    g();\n}\nfunction g(): void {\n}\n",
        )
        .unwrap();
        let res = call(
            &srv,
            "rulite.graph_ingest",
            json::obj(vec![
                ("path", Value::Str(ts_dir.to_string_lossy().into_owned())),
                ("lang", Value::Str("ts".into())),
            ]),
        );
        let direct = ingest_ts_dir(&ts_dir).unwrap();
        let handle = res
            .get("structuredContent")
            .and_then(|s| s.get("handle"))
            .and_then(Value::as_str)
            .expect("handle in ingest result")
            .to_string();
        let nodes = res
            .get("structuredContent")
            .and_then(|s| s.get("nodes"))
            .and_then(|n| n.as_f64())
            .expect("nodes in ingest result");
        assert_eq!(nodes as usize, direct.node_count(), "TS ingest node count");

        // Lookup exposes exact 1-based declaration `line` on symbol nodes (g is on line 4).
        let lookup_g = call(
            &srv,
            "rulite.graph_lookup",
            json::obj(vec![
                ("handle", Value::Str(handle.clone())),
                ("name", Value::Str("g".into())),
                ("exact", Value::Bool(true)),
            ]),
        );
        let g_line = lookup_g
            .get("structuredContent")
            .and_then(|s| s.get("nodes"))
            .and_then(Value::as_arr)
            .and_then(|a| a.first())
            .and_then(|n| n.get("line"))
            .and_then(Value::as_f64);
        assert_eq!(
            g_line,
            Some(4.0),
            "MCP graph_lookup must return 1-based line"
        );

        // File nodes omit `line`.
        let lookup_file = call(
            &srv,
            "rulite.graph_lookup",
            json::obj(vec![
                ("handle", Value::Str(handle)),
                ("name", Value::Str("m.ts".into())),
                ("exact", Value::Bool(true)),
            ]),
        );
        let file_line = lookup_file
            .get("structuredContent")
            .and_then(|s| s.get("nodes"))
            .and_then(Value::as_arr)
            .and_then(|a| a.first())
            .and_then(|n| n.get("line"));
        assert!(file_line.is_none(), "file nodes omit line field");

        // Tier 2 SCIP ingest through the MCP frontend selector.
        let scip_file = ts_dir.join("index.scip");
        let mut scip_bytes = Vec::new();
        // Minimal valid SCIP Index with 1 Document ("src/a.ts") and 1 Function definition ("run" at line 0 -> 1-based 1).
        let sym = b"scip-typescript npm app 1.0 src/`a.ts`/run().";
        let mut occ = Vec::new();
        occ.extend_from_slice(&[0x0a, 3, 0, 0, 3]); // field 1 packed range [0, 0, 3]
        occ.push(0x12);
        occ.push(sym.len() as u8);
        occ.extend_from_slice(sym); // field 2 symbol
        occ.extend_from_slice(&[0x18, 1]); // field 3 symbol_roles = Definition (1)
        let mut doc = Vec::new();
        doc.extend_from_slice(&[0x0a, 8]);
        doc.extend_from_slice(b"src/a.ts"); // field 1 relative_path
        doc.push(0x12);
        doc.push(occ.len() as u8);
        doc.extend_from_slice(&occ); // field 2 occurrence
        scip_bytes.push(0x12);
        scip_bytes.push(doc.len() as u8);
        scip_bytes.extend_from_slice(&doc); // field 2 document
        fs::write(&scip_file, &scip_bytes).unwrap();

        let scip_res = call(
            &srv,
            "rulite.graph_ingest",
            json::obj(vec![
                ("path", Value::Str(scip_file.to_string_lossy().into_owned())),
                ("lang", Value::Str("scip".into())),
            ]),
        );
        let scip_handle = scip_res
            .get("structuredContent")
            .and_then(|s| s.get("handle"))
            .and_then(Value::as_str)
            .expect("scip ingest handle")
            .to_string();
        let scip_lookup = call(
            &srv,
            "rulite.graph_lookup",
            json::obj(vec![
                ("handle", Value::Str(scip_handle)),
                ("name", Value::Str("run".into())),
                ("exact", Value::Bool(true)),
            ]),
        );
        let run_line = scip_lookup
            .get("structuredContent")
            .and_then(|s| s.get("nodes"))
            .and_then(Value::as_arr)
            .and_then(|a| a.first())
            .and_then(|n| n.get("line"))
            .and_then(Value::as_f64);
        assert_eq!(
            run_line,
            Some(1.0),
            "SCIP MCP lookup must return 1-based line"
        );

        let _ = fs::remove_dir_all(&ts_dir);
        let _ = fs::remove_dir_all(&base_dir);
        let _ = fs::remove_dir_all(&head_dir);
    }
}

#[test]
fn quality_query_precision() {
    let parse = |n| {
        arg_query_vec(
            &json::obj(vec![("q", Value::Arr(vec![Value::Num(n); EMBED_DIM]))]),
            "q",
        )
    };
    assert!(parse(f32::MAX as f64).is_ok());
    for n in [1e100, -1e100] {
        assert!(parse(n).is_err());
    }
}

#[test]
fn lookup_report_and_delta_expose_complexity_and_hotspots() {
    let base_dir =
        std::env::temp_dir().join(format!("rulite-mcp-comp-base-{}", std::process::id()));
    let head_dir =
        std::env::temp_dir().join(format!("rulite-mcp-comp-head-{}", std::process::id()));
    for d in [&base_dir, &head_dir] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(
        base_dir.join("app.ts"),
        "export function hotFn(n: number): number {\n    return n;\n}\nexport function caller(): number { return hotFn(1); }\n",
    )
    .unwrap();
    std::fs::write(
        head_dir.join("app.ts"),
        "export function hotFn(n: number): number {\n    let s = 0;\n    for (let i = 0; i < n; i++) {\n        for (let j = 0; j < n; j++) {\n            if (i === j) { s += 1; }\n        }\n    }\n    return s;\n}\nexport function caller(): number { return hotFn(1); }\n",
    )
    .unwrap();

    let srv = crate::McpServer::new(1_000);
    let call_exec = |op: &str, args: Value| -> Value {
        let req = json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(1.0)),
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
        json::parse(&resp).unwrap().get("result").unwrap().clone()
    };

    let ing = |p: &std::path::Path| -> String {
        let res = call_exec(
            "graph_ingest",
            json::obj(vec![
                ("path", Value::Str(p.to_string_lossy().into_owned())),
                ("lang", Value::Str("ts".into())),
            ]),
        );
        res.get("structuredContent")
            .unwrap()
            .get("handle")
            .unwrap()
            .as_str()
            .unwrap()
            .to_string()
    };
    let h_base = ing(&base_dir);
    let h_head = ing(&head_dir);

    // graph_lookup returns complexity on function node and omits it on file node.
    let lk = call_exec(
        "graph_lookup",
        json::obj(vec![
            ("handle", Value::Str(h_head.clone())),
            ("name", Value::Str("hotFn".into())),
            ("exact", Value::Bool(true)),
        ]),
    );
    let fn_node = &lk
        .get("structuredContent")
        .unwrap()
        .get("nodes")
        .unwrap()
        .as_arr()
        .unwrap()[0];
    assert_eq!(fn_node.get("cyclomatic").and_then(Value::as_f64), Some(4.0));
    assert_eq!(
        fn_node.get("max_loop_depth").and_then(Value::as_f64),
        Some(2.0)
    );
    assert_eq!(fn_node.get("loc").and_then(Value::as_f64), Some(9.0));

    let lk_file = call_exec(
        "graph_lookup",
        json::obj(vec![
            ("handle", Value::Str(h_head.clone())),
            ("name", Value::Str("app.ts".into())),
            ("exact", Value::Bool(true)),
        ]),
    );
    let f_node = &lk_file
        .get("structuredContent")
        .unwrap()
        .get("nodes")
        .unwrap()
        .as_arr()
        .unwrap()[0];
    assert!(f_node.get("cyclomatic").is_none());

    // arcade_report summary exposes perf_hotspots.
    let sum = call_exec(
        "arcade_report",
        json::obj(vec![
            ("handle", Value::Str(h_head.clone())),
            ("mode", Value::Str("summary".into())),
        ]),
    );
    let sum_text = sum.get("content").unwrap().as_arr().unwrap()[0]
        .get("text")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(sum_text.contains("\"perf_hotspots\":[{\"node\":"));
    assert!(sum_text.contains("\"name\":\"hotFn\""));

    // arcade_delta exposes complexity_movers.
    let delta = call_exec(
        "arcade_delta",
        json::obj(vec![
            ("base", Value::Str(h_base)),
            ("head", Value::Str(h_head)),
        ]),
    );
    let delta_text = delta.get("content").unwrap().as_arr().unwrap()[0]
        .get("text")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(delta_text.contains("\"complexity_movers\":[{"));
    assert!(delta_text.contains("\"regression\":true"));

    let _ = std::fs::remove_dir_all(&base_dir);
    let _ = std::fs::remove_dir_all(&head_dir);
}

#[test]
fn graph_save_load_roundtrip_and_hotspots_filter() {
    let srv = crate::McpServer::new(16);
    let base = std::env::temp_dir().join(format!("rulite_mcp_persist_{}", std::process::id()));
    let src_dir = base.join("src");
    let store_dir = base.join("graph_store");
    let missing_dir = base.join("does_not_exist");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        src_dir.join("hot.ts"),
        "export function coldLeaf(x: number) { return x + 1; }\n\
         export function hotLoop(n: number) {\n\
           let s = 0;\n\
           for (let i = 0; i < n; i++) {\n\
             for (let j = 0; j < n; j++) {\n\
               if (i > j) { s += coldLeaf(i); }\n\
             }\n\
           }\n\
           return s;\n\
         }\n",
    )
    .unwrap();

    let call_exec = |op: &str, args: Value| -> Value {
        let req = json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(1.0)),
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
        let v = json::parse(&resp).unwrap();
        v.get("result").cloned().unwrap()
    };

    let ing = call_exec(
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(src_dir.to_string_lossy().into_owned())),
            ("lang", Value::Str("ts".into())),
        ]),
    );
    let h1 = ing
        .get("structuredContent")
        .unwrap()
        .get("handle")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let r1 = call_exec(
        "arcade_report",
        json::obj(vec![("handle", Value::Str(h1.clone()))]),
    );
    let r1_text = r1.get("content").unwrap().as_arr().unwrap()[0]
        .get("text")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();

    // Save to rulite-store
    let saved = call_exec(
        "graph_save",
        json::obj(vec![
            ("handle", Value::Str(h1.clone())),
            (
                "store_path",
                Value::Str(store_dir.to_string_lossy().into_owned()),
            ),
        ]),
    );
    let saved_sc = saved.get("structuredContent").unwrap();
    assert_eq!(saved_sc.get("saved"), Some(&Value::Bool(true)));

    // Reload from rulite-store (zero re-parsing)
    let loaded = call_exec(
        "graph_load",
        json::obj(vec![(
            "store_path",
            Value::Str(store_dir.to_string_lossy().into_owned()),
        )]),
    );
    let loaded_sc = loaded.get("structuredContent").unwrap();
    assert_eq!(loaded_sc.get("loaded_from_store"), Some(&Value::Bool(true)));
    let h2 = loaded_sc
        .get("handle")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(h1, h2);

    // Byte-identical ARCADE report after save -> load round-trip
    let r2 = call_exec(
        "arcade_report",
        json::obj(vec![("handle", Value::Str(h2.clone()))]),
    );
    let r2_text = r2.get("content").unwrap().as_arr().unwrap()[0]
        .get("text")
        .unwrap()
        .as_str()
        .unwrap();
    assert_eq!(r1_text, r2_text);

    // Missing store directory must error and never create an empty directory
    let bad = call_exec(
        "graph_load",
        json::obj(vec![(
            "store_path",
            Value::Str(missing_dir.to_string_lossy().into_owned()),
        )]),
    );
    assert_eq!(bad.get("isError"), Some(&Value::Bool(true)));
    assert!(!missing_dir.exists());

    // graph_hotspots filters by min_loop_depth and returns exact score + line
    let hs = call_exec(
        "graph_hotspots",
        json::obj(vec![
            ("handle", Value::Str(h2)),
            ("min_loop_depth", json::num(2.0)),
            ("limit", json::num(10.0)),
        ]),
    );
    let hs_sc = hs.get("structuredContent").unwrap();
    let arr = hs_sc.get("hotspots").unwrap().as_arr().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0].get("name").and_then(Value::as_str), Some("hotLoop"));
    assert!(arr[0].get("module").and_then(Value::as_str).is_some());
    let fqn = arr[0].get("fqn").and_then(Value::as_str).expect("fqn");
    assert!(fqn.contains("hotLoop"), "expected fqn with hotLoop: {fqn}");
    assert_eq!(
        arr[0].get("max_loop_depth").and_then(Value::as_f64),
        Some(2.0)
    );
    assert!(arr[0].get("score").and_then(Value::as_f64).unwrap() > 30.0);

    let _ = std::fs::remove_dir_all(&base);
}
