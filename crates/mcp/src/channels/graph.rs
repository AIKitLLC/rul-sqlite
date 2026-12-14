//! Graph channel — ingest / lookup / expand / blast-radius /
//! ARCADE report over `rulite-codegraph` behind explicit
//! handles (module boundary: graph channel; see `super` for
//! the shared registry/helpers).

use std::path::Path;

use rulite_codegraph::rul_host::{
    expand_rul, report_json_from_report, report_summary_json_from_report,
    semantic_blast_radius_rul, RulHost,
};
use rulite_codegraph::{ingest_dir, CodeGraph, EdgeKind, NodeKind};

use super::{neighbor_json, node_json, MAX_K};

use crate::channels::GraphEntry;
use crate::json;
use crate::json::Value;
use crate::McpServer;

impl McpServer {
    // Graph channel: registry
    // -------------------------------------------------------------

    /// the `graph_ingest` operation — ingest a repo directory into a
    /// code graph and register it under a fresh handle.
    pub fn graph_ingest(&self, path: &str, lang: &str) -> Result<Value, String> {
        let graph = match lang {
            "rust" => ingest_dir(Path::new(path)),
            "ts" => rulite_codegraph::ingest_ts::ingest_ts_dir(Path::new(path)),
            "jvm" | "kotlin" | "java" => {
                rulite_codegraph::ingest_jvm::ingest_jvm_dir(Path::new(path))
            }
            "c" => rulite_codegraph::ingest_c_cpp::ingest_c_dir(Path::new(path)),
            "cpp" | "c++" | "cxx" => rulite_codegraph::ingest_c_cpp::ingest_cpp_dir(Path::new(path)),
            "php" => rulite_codegraph::ingest_php::ingest_php_dir(Path::new(path)),
            "python" | "py" => rulite_codegraph::ingest_py::ingest_py_dir(Path::new(path)),
            "go" => rulite_codegraph::ingest_go::ingest_go_dir(Path::new(path)),
            "scip" => rulite_codegraph::ingest_scip::ingest_scip_path(Path::new(path)),
            "auto" => rulite_codegraph::ingest_auto::ingest_auto_dir(Path::new(path)),
            other => {
                return Err(format!(
                    "graph_ingest: unknown lang {other:?} (expected \"rust\", \"ts\", \"jvm\", \"python\", \"go\", \"c\", \"cpp\", \"php\", \"scip\", or \"auto\")"
                ))
            }
        }
        .map_err(|e| format!("ingest {path:?}: {e}"))?;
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
                cached_report: None,
                cached_report_json: None,
                cached_summary_json: None,
                name_index: None,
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

    pub(crate) fn with_graph<R>(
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
    // Graph channel: traversal + hybrid + report
    // -------------------------------------------------------------

    /// the `graph_expand` operation — BFS blast-radius expansion via the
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

    /// the `graph_blast_radius` operation — text query → semantic seeds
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

    /// the `arcade_report` operation — the ARCADE metrics report via the
    /// Rul port (`build_report_rul_fast`), cached per immutable handle and
    /// returned as the byte-canonical JSON string.
    pub fn arcade_report(&self, handle: &str) -> Result<String, String> {
        self.with_graph(handle, |e| {
            if let Some(ref s) = e.cached_report_json {
                return Ok(s.clone());
            }
            let report = e.ensure_report()?;
            let s = report_json_from_report(report)?;
            e.cached_report_json = Some(s.clone());
            Ok(s)
        })
    }

    /// the `arcade_report` operation with `mode="summary"`
    /// (#108 P5): headline blocks + top-50 fans only — cached per
    /// immutable handle after the first report build.
    pub fn arcade_report_summary(&self, handle: &str) -> Result<String, String> {
        self.with_graph(handle, |e| {
            if let Some(ref s) = e.cached_summary_json {
                return Ok(s.clone());
            }
            let report = e.ensure_report()?;
            let s = report_summary_json_from_report(report);
            e.cached_summary_json = Some(s.clone());
            Ok(s)
        })
    }

    /// the `arcade_delta` operation — the ARCADE delta between
    /// two ingested graphs (base/head handles): reuses each handle's
    /// cached ARCADE report so repeated deltas/reports pay zero
    /// redundant Rul recomputation.
    pub fn arcade_delta(&self, base: &str, head: &str) -> Result<String, String> {
        let base_report = self.with_graph(base, |e| Ok(e.ensure_report()?.clone()))?;
        let head_report = self.with_graph(head, |e| Ok(e.ensure_report()?.clone()))?;
        Ok(rulite_codegraph::delta::delta_json(
            &base_report,
            &head_report,
        ))
    }

    /// the `graph_lookup` operation — find nodes by id, by exact name
    /// (O(1) via dictionary + inverted name index), or by partial name
    /// (case-insensitive substring over unique dictionary names, zero
    /// per-node `String` allocations for ASCII queries). Results are in
    /// ascending id order and capped at MAX_K entries.
    pub fn graph_lookup(
        &self,
        handle: &str,
        name: Option<&str>,
        exact: bool,
        id: Option<u32>,
    ) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            let mut ids: Vec<u32> = Vec::new();
            match (name, id) {
                (Some(_), Some(_)) => return Err("give exactly one of name / id".to_string()),
                (None, None) => return Err("missing argument: name or id".to_string()),
                (None, Some(i)) => {
                    if (i as usize) >= e.graph.node_count() {
                        return Err(format!(
                            "node id {i} out of range (graph has {} nodes)",
                            e.graph.node_count()
                        ));
                    }
                    ids.push(i);
                }
                (Some(n), None) => {
                    let _ = e.ensure_name_index();
                    let idx = e.name_index.as_ref().expect("populated above");
                    if exact {
                        if let Some(code) = e.graph.name_dict.code(n) {
                            if let Some(list) = idx.get(&code) {
                                ids.extend_from_slice(list);
                            }
                        }
                    } else if n.is_ascii() {
                        let nb = n.as_bytes();
                        for (code, sym) in e.graph.name_dict.values().iter().enumerate() {
                            let matched = if nb.is_empty() {
                                true
                            } else if sym.len() < nb.len() {
                                false
                            } else {
                                sym.as_bytes()
                                    .windows(nb.len())
                                    .any(|w| w.eq_ignore_ascii_case(nb))
                            };
                            if matched {
                                if let Some(list) = idx.get(&(code as u32)) {
                                    ids.extend_from_slice(list);
                                }
                            }
                        }
                        ids.sort_unstable();
                    } else {
                        let needle = n.to_lowercase();
                        for (code, sym) in e.graph.name_dict.values().iter().enumerate() {
                            if sym.to_lowercase().contains(&needle) {
                                if let Some(list) = idx.get(&(code as u32)) {
                                    ids.extend_from_slice(list);
                                }
                            }
                        }
                        ids.sort_unstable();
                    }
                }
            }
            let g = &e.graph;
            let total = ids.len();
            ids.truncate(MAX_K);
            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(e.epoch as f64)),
                ("matches", json::num(total as f64)),
                ("truncated", Value::Bool(total > ids.len())),
                (
                    "nodes",
                    Value::Arr(
                        ids.iter()
                            .map(|&i| {
                                let mut v = match node_json(g, i) {
                                    Value::Obj(m) => m,
                                    _ => unreachable!(),
                                };
                                v.push(("fan_in".to_string(), json::num(g.fan_in(i) as f64)));
                                v.push(("fan_out".to_string(), json::num(g.fan_out(i) as f64)));
                                Value::Obj(v)
                            })
                            .collect(),
                    ),
                ),
            ]))
        })
    }

    /// `arcade_analyze` — full ARCADE Agent analysis (architecture recovery
    /// PKG/WCA/ACDC/ARC/LIMBO + smells + RCI/TurboMQ/BasicMQ/BalancedArchitectureScore).
    pub fn arcade_analyze(
        &self,
        handle: &str,
        algorithm: &str,
        target_k: Option<usize>,
    ) -> Result<String, String> {
        let alg = rulite_codegraph::recover::RecoveryAlgorithm::parse(algorithm)?;
        self.with_graph(handle, |e| {
            let analysis = rulite_codegraph::metrics::analyze_architecture(&e.graph, alg, target_k);
            Ok(analysis.to_json())
        })
    }

    /// `arcade_guard` — spec conformance & pre-edit guardrails (`init_spec`,
    /// `check`, `preview_impact`, `propose_placement`, `remediate`).
    #[allow(clippy::too_many_arguments)]
    pub fn arcade_guard(
        &self,
        handle: &str,
        action: &str,
        style: &str,
        algorithm: &str,
        from: Option<&str>,
        to: Option<&str>,
        deps: &[String],
    ) -> Result<String, String> {
        let alg = rulite_codegraph::recover::RecoveryAlgorithm::parse(algorithm)?;
        let st = rulite_codegraph::conformance::ArchStyle::parse(style)?;
        self.with_graph(handle, |e| {
            let arch = rulite_codegraph::recover::recover(&e.graph, alg, None);
            let spec = rulite_codegraph::conformance::init_spec(&arch, &e.graph, st);
            match action {
                "init_spec" => Ok(spec.to_json()),
                "check" => {
                    Ok(rulite_codegraph::conformance::check_architecture(&spec, &arch, &e.graph)
                        .to_json())
                }
                "preview_impact" => {
                    let f = from.ok_or("preview_impact requires 'from' component")?;
                    let t = to.ok_or("preview_impact requires 'to' component")?;
                    Ok(
                        rulite_codegraph::conformance::preview_impact(&spec, &arch, &e.graph, f, t)
                            .to_json(),
                    )
                }
                "propose_placement" => Ok(rulite_codegraph::conformance::propose_placement(
                    &spec, &arch, &e.graph, deps,
                )
                .to_json()),
                "remediate" => {
                    let items = rulite_codegraph::conformance::remediate(&spec, &arch, &e.graph);
                    Ok(rulite_codegraph::conformance::remediations_to_json(&items))
                }
                other => Err(format!(
                    "arcade_guard: unknown action {other:?} (expected init_spec|check|preview_impact|propose_placement|remediate)"
                )),
            }
        })
    }

    /// `arcade_context` — task-shaped context & exporters (`dependency_cone`,
    /// `diff_impact`, `context_for_task`, `api_surface`, `explain_component`, `export`).
    #[allow(clippy::too_many_arguments)]
    pub fn arcade_context(
        &self,
        handle: &str,
        action: &str,
        algorithm: &str,
        seeds: &[u32],
        direction: &str,
        hops: usize,
        paths: &[String],
        query_text: Option<&str>,
        max_files: usize,
        component: Option<&str>,
        format: &str,
    ) -> Result<String, String> {
        let alg = rulite_codegraph::recover::RecoveryAlgorithm::parse(algorithm)?;
        self.with_graph(handle, |e| {
            let arch = rulite_codegraph::recover::recover(&e.graph, alg, None);
            match action {
                "dependency_cone" => {
                    let dir = rulite_codegraph::context::ConeDirection::parse(direction)?;
                    let cone =
                        rulite_codegraph::context::dependency_cone(&e.graph, seeds, dir, hops);
                    let nodes: Vec<Value> = cone
                        .iter()
                        .take(MAX_K)
                        .map(|cn| {
                            let mut obj = match node_json(&e.graph, cn.id) {
                                Value::Obj(m) => m,
                                _ => unreachable!(),
                            };
                            obj.push(("depth".to_string(), json::num(cn.depth as f64)));
                            Value::Obj(obj)
                        })
                        .collect();
                    let val = json::obj(vec![
                        ("handle", Value::Str(handle.to_string())),
                        ("direction", Value::Str(direction.to_string())),
                        ("total_reached", json::num(cone.len() as f64)),
                        ("truncated", Value::Bool(cone.len() > MAX_K)),
                        ("nodes", Value::Arr(nodes)),
                    ]);
                    Ok(json::stringify(&val))
                }
                "diff_impact" => Ok(rulite_codegraph::context::diff_impact_json(
                    &arch, &e.graph, paths,
                )),
                "context_for_task" => {
                    let q = query_text.ok_or("context_for_task requires 'query_text'")?;
                    Ok(rulite_codegraph::context::context_for_task_json(
                        &e.graph, q, max_files,
                    ))
                }
                "api_surface" => Ok(rulite_codegraph::context::api_surface_json(
                    &arch, &e.graph, component,
                )),
                "explain_component" => {
                    let comp = component.ok_or("explain_component requires 'component'")?;
                    rulite_codegraph::context::explain_component_json(&arch, &e.graph, comp)
                }
                "export" => match format {
                    "dot" => Ok(rulite_codegraph::context::export_dot(&arch, &e.graph)),
                    "mermaid" => Ok(rulite_codegraph::context::export_mermaid(&arch, &e.graph)),
                    "rsf" => Ok(rulite_codegraph::context::export_rsf(&arch, &e.graph)),
                    other => Err(format!(
                        "arcade_context export: unknown format {other:?} (expected dot|mermaid|rsf)"
                    )),
                },
                other => Err(format!(
                    "arcade_context: unknown action {other:?} (expected dependency_cone|diff_impact|context_for_task|api_surface|explain_component|export)"
                )),
            }
        })
    }

    /// `arcade_changelog` — architectural evolution changelog between two handles.
    pub fn arcade_changelog(
        &self,
        base: &str,
        head: &str,
        algorithm: &str,
    ) -> Result<String, String> {
        let alg = rulite_codegraph::recover::RecoveryAlgorithm::parse(algorithm)?;
        let (base_arch, base_g) = self.with_graph(base, |e| {
            Ok((
                rulite_codegraph::recover::recover(&e.graph, alg, None),
                e.graph.clone(),
            ))
        })?;
        let (head_arch, head_g) = self.with_graph(head, |e| {
            Ok((
                rulite_codegraph::recover::recover(&e.graph, alg, None),
                e.graph.clone(),
            ))
        })?;
        Ok(rulite_codegraph::context::changelog_architecture_json(
            &base_arch, &base_g, &head_arch, &head_g,
        ))
    }
}
