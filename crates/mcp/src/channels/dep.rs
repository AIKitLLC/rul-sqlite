//! `graph_dep_impact` — package `X` → direct reference lines + upstream
//! dependent files (reverse BFS), for one ingested graph epoch.
//! Logic lives in `rulite_codegraph::dep_impact`; this file only shapes JSON.

use std::path::Path;

use rulite_codegraph::dep_impact::{dep_impact, valid_dep_name};

use crate::json;
use crate::json::Value;
use crate::McpServer;

/// Cap on returned direct lines (the counts stay exact).
pub const MAX_DEP_LINES: usize = 500;
/// Cap on returned dependents, nearest first (the count stays exact).
pub const MAX_DEP_DEPENDENTS: usize = 500;

impl McpServer {
    pub fn graph_dep_impact(&self, handle: &str, name: &str, hops: usize) -> Result<Value, String> {
        if !valid_dep_name(name) {
            return Err("name: expected a package name without whitespace or quotes".into());
        }
        self.with_graph(handle, |e| {
            let r = dep_impact(&e.graph, Path::new(&e.root), name, hops as u32);
            // Nearest dependents first, then path: deterministic, and a
            // truncated list keeps the most relevant files.
            let mut deps: Vec<_> = r.dependents.iter().collect();
            deps.sort_by(|a, b| (a.hops, &a.path).cmp(&(b.hops, &b.path)));
            let s = |v: &str| Value::Str(v.to_string());
            let n = |v: usize| json::num(v as f64);
            Ok(json::obj(vec![
                ("handle", s(handle)),
                ("graph_epoch", json::num(e.epoch as f64)),
                ("name", s(&r.name)),
                ("hops", n(hops)),
                ("files_scanned", n(r.files_scanned)),
                ("files_unreadable", n(r.files_unreadable)),
                ("direct_line_count", n(r.direct.len())),
                (
                    "direct_lines_truncated",
                    Value::Bool(r.direct.len() > MAX_DEP_LINES),
                ),
                (
                    "direct",
                    Value::Arr(
                        r.direct
                            .iter()
                            .take(MAX_DEP_LINES)
                            .map(|d| {
                                json::obj(vec![
                                    ("path", s(&d.path)),
                                    ("line", json::num(d.line as f64)),
                                    ("text", s(&d.text)),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "direct_files",
                    Value::Arr(r.direct_files.iter().map(|f| s(f)).collect()),
                ),
                ("dependent_count", n(deps.len())),
                (
                    "dependents_truncated",
                    Value::Bool(deps.len() > MAX_DEP_DEPENDENTS),
                ),
                (
                    "dependents",
                    Value::Arr(
                        deps.iter()
                            .take(MAX_DEP_DEPENDENTS)
                            .map(|d| {
                                json::obj(vec![
                                    ("path", s(&d.path)),
                                    ("module", s(&d.module)),
                                    ("hops", json::num(d.hops as f64)),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "modules",
                    Value::Arr(
                        r.modules
                            .iter()
                            .map(|m| {
                                json::obj(vec![
                                    ("module", s(&m.module)),
                                    ("direct_files", n(m.direct_files)),
                                    ("dependent_files", n(m.dependent_files)),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]))
        })
    }
}
