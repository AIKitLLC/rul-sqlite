//! Graph channel — ingest / lookup / expand / blast-radius /
//! ARCADE report over `rulite-codegraph` behind explicit
//! handles (module boundary: graph channel; see `super` for
//! the shared registry/helpers).

use std::collections::BTreeSet;
use std::path::Path;

use rulite_codegraph::arcade::perf_hotspot_score;
use rulite_codegraph::explore::{BlastNode, ExploreEdge, ExploreMatch};
use rulite_codegraph::rul_host::{
    expand_rul, report_json_from_report, report_summary_json_from_report,
    semantic_blast_radius_rul, RulHost,
};
use rulite_codegraph::store_bridge::{load_graph, save_graph_replace};
use rulite_codegraph::{ingest_dir, CodeGraph, EdgeKind, NodeKind};
use rulite_store::Store;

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
            "alien" | "aln" => rulite_codegraph::ingest_alien::ingest_alien_dir(Path::new(path)),
            "scip" => rulite_codegraph::ingest_scip::ingest_scip_path(Path::new(path)),
            "auto" => rulite_codegraph::ingest_auto::ingest_auto_dir(Path::new(path)),
            other => {
                return Err(format!(
                    "graph_ingest: unknown lang {other:?} (expected \"rust\", \"ts\", \"jvm\", \"python\", \"go\", \"c\", \"cpp\", \"php\", \"alien\", \"scip\", or \"auto\")"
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
                cached_scc: None,
            },
        );
        let mut fields = vec![
            ("handle", Value::Str(handle)),
            ("root", Value::Str(path.to_string())),
            ("graph_epoch", json::num(epoch as f64)),
            ("nodes", json::num(nodes as f64)),
            ("edges", json::num(edges as f64)),
            ("nodes_by_kind", Value::Arr(by_kind)),
        ];
        fields.extend(empty_graph_warning(nodes, path, lang));
        Ok(json::obj(fields))
    }

    /// Disk-cached incremental `graph_ingest` (#234 P1-1): reuses a Compact
    /// Store v3 snapshot keyed by `(path, lang)` and file tree fingerprint.
    pub fn graph_ingest_cached(
        &self,
        path: &str,
        lang: &str,
        cache_dir: Option<&str>,
    ) -> Result<Value, String> {
        let root = Path::new(path);
        let dir = match cache_dir {
            Some(d) => std::path::PathBuf::from(d),
            None => rulite_codegraph::incremental::default_cache_dir(root, lang),
        };
        let res = rulite_codegraph::incremental::ingest_dir_cached(root, lang, &dir)
            .map_err(|e| format!("ingest_cached {path:?}: {e}"))?;
        let graph = res.graph;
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
                cached_scc: None,
            },
        );
        let mut fields = vec![
            ("handle", Value::Str(handle)),
            ("root", Value::Str(path.to_string())),
            ("graph_epoch", json::num(epoch as f64)),
            ("nodes", json::num(nodes as f64)),
            ("edges", json::num(edges as f64)),
            ("nodes_by_kind", Value::Arr(by_kind)),
            ("cache_hit", Value::Bool(res.cache_hit)),
            ("incremental_reparse", Value::Bool(res.incremental_reparse)),
            ("reparsed_files", json::num(res.reparsed_files as f64)),
            (
                "cache_dir",
                Value::Str(res.cache_dir.to_string_lossy().into_owned()),
            ),
            ("tracked_files", json::num(res.tracked_files as f64)),
            ("added_files", json::num(res.added_files as f64)),
            ("changed_files", json::num(res.changed_files as f64)),
            ("removed_files", json::num(res.removed_files as f64)),
            (
                "elapsed_ms",
                json::num((res.elapsed_ms * 100.0).round() / 100.0),
            ),
        ];
        if let Some(head) = res.git_head {
            fields.push(("git_head", Value::Str(head)));
        }
        fields.extend(empty_graph_warning(nodes, path, lang));
        Ok(json::obj(fields))
    }

    /// Loaded graph handles with the directory each came from, oldest first.
    pub(crate) fn graph_handles(&self) -> Vec<(String, String)> {
        let reg = self.graphs.borrow();
        let mut entries: Vec<_> = reg.entries.iter().collect();
        entries.sort_by_key(|(_, entry)| entry.epoch);
        entries
            .into_iter()
            .map(|(handle, entry)| (handle.clone(), entry.root.clone()))
            .collect()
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
                (
                    "node_symbols",
                    Value::Arr(
                        br.nodes
                            .iter()
                            .map(|&id| {
                                json::obj(vec![
                                    ("node", json::num(id as f64)),
                                    ("module", Value::Str(e.graph.module_of(id))),
                                    ("fqn", Value::Str(e.graph.fqn_of(id))),
                                ])
                            })
                            .collect(),
                    ),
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

    /// `graph_save` — persist an ingested code graph to a compressed
    /// `rulite-store` directory (`.cvec` LZ4 vectors + `.ccol` columns,
    /// issue #304) using ONE atomic multi-generation swap (`save_graph_replace`)
    /// so live readers never observe mixed generations.
    pub fn graph_save(&self, handle: &str, store_path: &str) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            let store = Store::open_compressed(Path::new(store_path))
                .map_err(|err| format!("open store {store_path:?}: {err}"))?;
            let store_epoch = save_graph_replace(&store, &e.graph)
                .map_err(|err| format!("save_graph {store_path:?}: {err}"))?;
            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("store_path", Value::Str(store_path.to_string())),
                ("store_epoch", json::num(store_epoch as f64)),
                ("nodes", json::num(e.graph.node_count() as f64)),
                ("edges", json::num(e.graph.edge_count() as f64)),
                ("compressed", Value::Bool(true)),
                ("saved", Value::Bool(true)),
            ]))
        })
    }

    /// `graph_federate` — load a `rulite-codegraph.json` cross-repo federation
    /// manifest (issue #305), verifying optional SHA-256 store pins, linking
    /// cross-repo symbols, and registering one unified immutable handle for
    /// `graph_explore` / `graph_expand` / `arcade_report`.
    pub fn graph_federate(&self, manifest_path: &str) -> Result<Value, String> {
        let fed = rulite_codegraph::federate::load_federated_manifest(Path::new(manifest_path))?;
        let nodes = fed.graph.node_count();
        let edges = fed.graph.edge_count();
        let cross_repo_edges = fed.cross_repo_edges;
        let repos_json: Vec<Value> = fed
            .repos
            .iter()
            .map(|r| {
                let mut fields = vec![
                    ("name", Value::Str(r.name.clone())),
                    ("source", Value::Str(r.source_kind.to_string())),
                    ("nodes", json::num(r.nodes as f64)),
                    ("edges", json::num(r.edges as f64)),
                    ("sha256_verified", Value::Bool(r.sha256_verified)),
                ];
                if let Some(ref c) = r.commit {
                    fields.push(("commit", Value::Str(c.clone())));
                }
                json::obj(fields)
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
                graph: fed.graph,
                host: RulHost::new(),
                root: manifest_path.to_string(),
                epoch,
                cached_report: None,
                cached_report_json: None,
                cached_summary_json: None,
                name_index: None,
                cached_scc: None,
            },
        );
        Ok(json::obj(vec![
            ("handle", Value::Str(handle)),
            ("workspace", Value::Str(fed.workspace)),
            ("manifest_path", Value::Str(manifest_path.to_string())),
            ("graph_epoch", json::num(epoch as f64)),
            ("repo_count", json::num(repos_json.len() as f64)),
            ("nodes", json::num(nodes as f64)),
            ("edges", json::num(edges as f64)),
            ("cross_repo_edges", json::num(cross_repo_edges as f64)),
            ("repos", Value::Arr(repos_json)),
        ]))
    }

    /// `graph_load` — load a previously persisted code graph from a
    /// `rulite-store` directory (zero re-parsing, exact structural equality)
    /// and register it under a fresh handle.
    pub fn graph_load(&self, store_path: &str) -> Result<Value, String> {
        let dir = Path::new(store_path);
        if !dir.join("MANIFEST").is_file() {
            return Err(format!(
                "graph_load: store directory {store_path:?} does not contain a MANIFEST"
            ));
        }
        let store = Store::open(dir).map_err(|err| format!("open store {store_path:?}: {err}"))?;
        let graph = load_graph(&store)
            .map_err(|err| format!("load_graph {store_path:?}: {err}"))?
            .ok_or_else(|| {
                format!("graph_load: store {store_path:?} contains no persisted code graph")
            })?;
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
                root: store_path.to_string(),
                epoch,
                cached_report: None,
                cached_report_json: None,
                cached_summary_json: None,
                name_index: None,
                cached_scc: None,
            },
        );
        Ok(json::obj(vec![
            ("handle", Value::Str(handle)),
            ("store_path", Value::Str(store_path.to_string())),
            ("graph_epoch", json::num(epoch as f64)),
            ("nodes", json::num(nodes as f64)),
            ("edges", json::num(edges as f64)),
            ("nodes_by_kind", Value::Arr(by_kind)),
            ("loaded_from_store", Value::Bool(true)),
        ]))
    }

    /// `graph_hotspots` — filterable, deterministic performance & structural
    /// risk hotspots ranked by the `rul/perf_hotspot.rl` formula
    /// `(fan_in + 1) * (cyclomatic + cognitive + 8 * max_loop_depth^2)`,
    /// enriched with declaration `line`, `fan_out`, and `in_scc` membership.
    #[allow(clippy::too_many_arguments)]
    pub fn graph_hotspots(
        &self,
        handle: &str,
        min_cyclomatic: u16,
        min_loop_depth: u8,
        min_fan_in: usize,
        path_prefix: Option<&str>,
        in_scc_only: bool,
        limit: usize,
    ) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            let epoch = e.epoch;
            let _ = e.ensure_report()?;
            let report = e.cached_report.as_ref().expect("populated above");
            let mut scc_nodes: BTreeSet<u32> = BTreeSet::new();
            for scc in &report.sccs {
                for &nid in &scc.nodes {
                    scc_nodes.insert(nid);
                }
            }
            for &nid in &report.self_loops {
                scc_nodes.insert(nid);
            }

            let mut matched: Vec<(u64, &rulite_codegraph::arcade::NodeFan, bool)> = report
                .node_fans
                .iter()
                .filter(|f| f.kind == "function")
                .filter(|f| f.cyclomatic >= min_cyclomatic)
                .filter(|f| f.max_loop_depth >= min_loop_depth)
                .filter(|f| f.fan_in >= min_fan_in)
                .filter(|f| match path_prefix {
                    Some(pref) if !pref.is_empty() => f.path.starts_with(pref),
                    _ => true,
                })
                .filter_map(|f| {
                    let in_scc = scc_nodes.contains(&f.node);
                    if in_scc_only && !in_scc {
                        return None;
                    }
                    let score =
                        perf_hotspot_score(f.fan_in, f.cyclomatic, f.cognitive, f.max_loop_depth);
                    Some((score, f, in_scc))
                })
                .collect();

            matched.sort_unstable_by(|a, b| {
                b.0.cmp(&a.0)
                    .then(b.1.max_loop_depth.cmp(&a.1.max_loop_depth))
                    .then(b.1.fan_in.cmp(&a.1.fan_in))
                    .then(b.1.cyclomatic.cmp(&a.1.cyclomatic))
                    .then(a.1.node.cmp(&b.1.node))
            });

            let total_matched = matched.len();
            let capped = limit.min(MAX_K);
            matched.truncate(capped);

            let items: Vec<Value> = matched
                .iter()
                .map(|&(score, f, in_scc)| {
                    let line = e.graph.line_of(f.node);
                    json::obj(vec![
                        ("node", json::num(f.node as f64)),
                        ("name", Value::Str(f.name.clone())),
                        ("path", Value::Str(f.path.clone())),
                        ("module", Value::Str(f.module.clone())),
                        ("fqn", Value::Str(f.fqn.clone())),
                        ("line", json::num(line as f64)),
                        ("fan_in", json::num(f.fan_in as f64)),
                        ("fan_out", json::num(f.fan_out as f64)),
                        ("cyclomatic", json::num(f64::from(f.cyclomatic))),
                        ("cognitive", json::num(f64::from(f.cognitive))),
                        ("max_loop_depth", json::num(f64::from(f.max_loop_depth))),
                        ("loc", json::num(f64::from(f.loc))),
                        ("in_scc", Value::Bool(in_scc)),
                        ("score", json::num(score as f64)),
                    ])
                })
                .collect();

            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(epoch as f64)),
                ("total_matched", json::num(total_matched as f64)),
                ("returned", json::num(items.len() as f64)),
                ("hotspots", Value::Arr(items)),
            ]))
        })
    }

    /// `graph_explore` — unified compact single-call exploration (issue #302):
    /// multi-signal symbol/path/semantic search + direct callers/callees +
    /// optional multi-hop blast preview + SCC cycle flag, strictly capped by
    /// `budget_bytes` with order-invariant deterministic JSON output.
    #[allow(clippy::too_many_arguments)]
    pub fn graph_explore(
        &self,
        handle: &str,
        query: &str,
        depth: usize,
        max_matches: usize,
        max_neighbors: usize,
        budget_bytes: usize,
        kinds: Option<&[NodeKind]>,
    ) -> Result<(String, Value), String> {
        self.with_graph(handle, |e| {
            let epoch = e.epoch;
            let _ = e.ensure_scc_membership();
            let scc = e.cached_scc.as_deref();
            let opts = rulite_codegraph::explore::ExploreOptions {
                query,
                depth,
                max_matches,
                max_neighbors,
                budget_bytes,
                kind_filter: kinds,
            };
            let res = rulite_codegraph::explore::explore_graph(&e.graph, &opts, scc);
            // Issue #454: structuredContent must carry the matches, not
            // just the counters — a client reading only structuredContent
            // otherwise sees "returned: N" with no results. Budget
            // semantics: `budget_bytes` caps the TEXT block (res.json);
            // the structured `matches` below mirror exactly the same
            // budget-truncated match list (same order, same fields as
            // the text serialization), never a larger set — the total
            // wire grows by roughly one extra copy of the matches.
            let matches: Vec<Value> = res.matches.iter().map(explore_match_json).collect();
            let structured = json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(epoch as f64)),
                ("query", Value::Str(res.query.clone())),
                ("depth", json::num(res.depth as f64)),
                ("total_candidates", json::num(res.total_candidates as f64)),
                ("returned", json::num(res.matches.len() as f64)),
                ("matches", Value::Arr(matches)),
                ("budget_bytes", json::num(res.budget_bytes as f64)),
                ("wire_bytes", json::num(res.wire_bytes as f64)),
                ("budget_truncated", Value::Bool(res.budget_truncated)),
            ]);
            Ok((res.json, structured))
        })
    }
}

/// An empty graph answers every later question with "nothing found", which
/// reads as a fact about the code. Say at ingest that nothing was read.
fn empty_graph_warning(nodes: usize, path: &str, lang: &str) -> Option<(&'static str, Value)> {
    if nodes > 0 {
        return None;
    }
    let found = rulite_codegraph::ingest_auto::detected_languages(Path::new(path));
    let advice = match found.as_slice() {
        [] => "no supported source file is under this path; check the path".to_string(),
        langs => format!(
            "this path has {} source; ingest again with lang \"auto\"",
            langs.join(", ")
        ),
    };
    let text = format!("the graph is empty: lang {lang:?} read no code here, and {advice}");
    Some(("warning", Value::Str(text)))
}

/// One explore neighbor edge as a structured JSON value — mirrors the
/// text serialization in `rulite_codegraph::explore` field-for-field
/// (`line` omitted when 0, exactly as on the wire).
fn explore_edge_json(e: &ExploreEdge) -> Value {
    let mut pairs: Vec<(&str, Value)> = vec![
        ("id", json::num(e.id as f64)),
        ("name", Value::Str(e.name.clone())),
        ("kind", Value::Str(e.kind.to_string())),
        ("path", Value::Str(e.path.clone())),
        ("module", Value::Str(e.module.clone())),
        ("fqn", Value::Str(e.fqn.clone())),
    ];
    if e.line > 0 {
        pairs.push(("line", json::num(e.line as f64)));
    }
    pairs.push(("edge", Value::Str(e.edge.clone())));
    json::obj(pairs)
}

/// One blast-preview node as a structured JSON value (mirrors the text
/// serialization field-for-field).
fn blast_node_json(b: &BlastNode) -> Value {
    json::obj(vec![
        ("id", json::num(b.id as f64)),
        ("name", Value::Str(b.name.clone())),
        ("kind", Value::Str(b.kind.to_string())),
        ("path", Value::Str(b.path.clone())),
        ("module", Value::Str(b.module.clone())),
        ("fqn", Value::Str(b.fqn.clone())),
        ("hop", json::num(b.hop as f64)),
    ])
}

/// One explore match as a structured JSON value — mirrors the text
/// serialization in `rulite_codegraph::explore` field-for-field:
/// `line` omitted when 0, `score` rounded to 4 decimals (the text
/// block prints `{:.4}`), `complexity` present only for functions,
/// blast fields present only when `blast_count > 0`.
fn explore_match_json(m: &ExploreMatch) -> Value {
    let mut pairs: Vec<(&str, Value)> = vec![
        ("id", json::num(m.id as f64)),
        ("name", Value::Str(m.name.clone())),
        ("kind", Value::Str(m.kind.to_string())),
        ("path", Value::Str(m.path.clone())),
        ("module", Value::Str(m.module.clone())),
        ("fqn", Value::Str(m.fqn.clone())),
    ];
    if m.line > 0 {
        pairs.push(("line", json::num(m.line as f64)));
    }
    pairs.push(("score", json::num((m.score * 10_000.0).round() / 10_000.0)));
    pairs.push(("reason", Value::Str(m.match_reason.to_string())));
    pairs.push(("fan_in", json::num(m.fan_in as f64)));
    pairs.push(("fan_out", json::num(m.fan_out as f64)));
    pairs.push(("in_scc", Value::Bool(m.in_scc)));
    if m.kind == "function" {
        pairs.push((
            "complexity",
            json::obj(vec![
                ("cyc", json::num(m.cyclomatic as f64)),
                ("cog", json::num(m.cognitive as f64)),
                ("loops", json::num(m.max_loop_depth as f64)),
                ("loc", json::num(m.loc as f64)),
            ]),
        ));
    }
    pairs.push(("callers_total", json::num(m.callers_total as f64)));
    pairs.push((
        "callers",
        Value::Arr(m.callers.iter().map(explore_edge_json).collect()),
    ));
    pairs.push(("callees_total", json::num(m.callees_total as f64)));
    pairs.push((
        "callees",
        Value::Arr(m.callees.iter().map(explore_edge_json).collect()),
    ));
    if m.blast_count > 0 {
        pairs.push(("blast_2hop_count", json::num(m.blast_count as f64)));
        pairs.push((
            "blast_preview",
            Value::Arr(m.blast_preview.iter().map(blast_node_json).collect()),
        ));
    }
    json::obj(pairs)
}
