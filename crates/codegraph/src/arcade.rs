//! ARCADE metrics over a [`CodeGraph`] (issue #92, Slice 3).
//!
//! Everything here is a pure, deterministic function of the
//! graph's node/edge tables: same graph in, byte-identical
//! report out. Definitions (also recorded in
//! `docs/codegraph_arcade_adr.md`):
//!
//! - **Fan-in / fan-out** of a node: number of incoming /
//!   outgoing edges, broken down by edge kind and totalled.
//! - **Module** of a node: derived from the node's path. For a
//!   path under `crates/<name>/…` the module is `<name>` (the
//!   crate); otherwise it is the first path component
//!   (`wasm/src/…` → `wasm`); a file at the tree root is its own
//!   module. This matches how ingest lays the tree out: one
//!   crate per `crates/<name>` directory.
//! - **Coupling**: edges whose endpoints live in DIFFERENT
//!   modules, aggregated per (from-module, to-module) pair with
//!   a per-kind breakdown. A module's **afferent** coupling is
//!   its total incoming cross-module edges, its **efferent**
//!   coupling its total outgoing ones; **instability** is
//!   `efferent / (afferent + efferent)` (0 when both are 0).
//! - **Cycles**: strongly connected components (Kosaraju, two
//!   iterative passes) over the directed graph formed by
//!   `calls` + `imports` edges only — the dependency-bearing
//!   kinds. Components of size > 1 are reported; nodes with a
//!   self-loop in that graph are reported separately (a
//!   self-loop is a 1-node cycle).
//!
//! The SCC partition of a graph is unique, and every list in
//! the report is canonically sorted, so traversal order cannot
//! leak into the output.

use std::collections::BTreeMap;

use crate::{CodeGraph, EdgeKind};

/// Edge kinds in report order (matches [`EdgeKind`] discriminants).
const KIND_ORDER: [EdgeKind; 4] = [
    EdgeKind::Calls,
    EdgeKind::Imports,
    EdgeKind::Uses,
    EdgeKind::Inherits,
];

/// The module a node belongs to, from its path (see module docs).
pub fn module_of_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        ["crates", name, ..] => name.to_string(),
        [first, ..] => first.to_string(),
        [] => String::new(),
    }
}

/// Fan-in / fan-out for one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeFan {
    pub node: u32,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub module: String,
    pub fan_in: usize,
    pub fan_out: usize,
    /// Per edge kind, indexed by [`EdgeKind`] discriminant.
    pub fan_in_by_kind: [usize; 4],
    pub fan_out_by_kind: [usize; 4],
}

/// Aggregated cross-module edges for one (from, to) module pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CouplingEntry {
    pub from: String,
    pub to: String,
    pub by_kind: [usize; 4],
    pub total: usize,
}

/// Coupling summary for one module.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleStats {
    pub module: String,
    pub nodes: usize,
    pub afferent: usize,
    pub efferent: usize,
    pub instability: f64,
}

/// One strongly connected component with size > 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scc {
    pub nodes: Vec<u32>,
}

/// The headline numbers ARCADE scoring consumes.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub nodes: usize,
    pub edges: usize,
    pub edges_by_kind: [usize; 4],
    pub modules: usize,
    pub scc_count: usize,
    pub largest_scc_size: usize,
    /// Largest SCC as a percentage of all nodes (0 when no SCC).
    pub largest_scc_pct: f64,
    pub self_loop_count: usize,
}

/// The full machine-readable ARCADE report.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub summary: Summary,
    /// Per-node fan-in/out, sorted by node id.
    pub node_fans: Vec<NodeFan>,
    /// Per-module stats, sorted by module name.
    pub modules: Vec<ModuleStats>,
    /// Cross-module coupling, sorted by (from, to).
    pub coupling: Vec<CouplingEntry>,
    /// SCCs of size > 1, sorted by their smallest node id;
    /// node ids inside each SCC sorted ascending.
    pub sccs: Vec<Scc>,
    /// Nodes with a self-loop in the calls/imports graph, sorted.
    pub self_loops: Vec<u32>,
}

/// Kosaraju SCC over an explicit edge list. Returns
/// (components of size > 1, self-loop nodes), canonically
/// sorted. Pure function — unit-testable on synthetic graphs.
fn scc_components(node_count: usize, edges: &[(u32, u32)]) -> (Vec<Vec<u32>>, Vec<u32>) {
    let mut out_adj: Vec<Vec<u32>> = vec![Vec::new(); node_count];
    let mut in_adj: Vec<Vec<u32>> = vec![Vec::new(); node_count];
    let mut self_loops: Vec<u32> = Vec::new();
    for &(src, dst) in edges {
        if src == dst {
            self_loops.push(src);
        } else {
            out_adj[src as usize].push(dst);
            in_adj[dst as usize].push(src);
        }
    }
    self_loops.sort_unstable();
    self_loops.dedup();
    for adj in out_adj.iter_mut().chain(in_adj.iter_mut()) {
        adj.sort_unstable();
        adj.dedup();
    }

    // Pass 1: iterative DFS finishing order on the out graph.
    let mut visited = vec![false; node_count];
    let mut finish: Vec<u32> = Vec::with_capacity(node_count);
    for start in 0..node_count as u32 {
        if visited[start as usize] {
            continue;
        }
        // (node, next neighbour index)
        let mut stack: Vec<(u32, usize)> = vec![(start, 0)];
        visited[start as usize] = true;
        while let Some(&(n, i)) = stack.last() {
            if i < out_adj[n as usize].len() {
                let dst = out_adj[n as usize][i];
                stack.last_mut().expect("stack non-empty").1 += 1;
                if !visited[dst as usize] {
                    visited[dst as usize] = true;
                    stack.push((dst, 0));
                }
            } else {
                finish.push(n);
                stack.pop();
            }
        }
    }

    // Pass 2: flood the reversed graph in reverse finishing order.
    let mut assigned = vec![false; node_count];
    let mut components: Vec<Vec<u32>> = Vec::new();
    for &start in finish.iter().rev() {
        if assigned[start as usize] {
            continue;
        }
        let mut comp: Vec<u32> = Vec::new();
        let mut stack = vec![start];
        assigned[start as usize] = true;
        while let Some(n) = stack.pop() {
            comp.push(n);
            for &src in &in_adj[n as usize] {
                if !assigned[src as usize] {
                    assigned[src as usize] = true;
                    stack.push(src);
                }
            }
        }
        if comp.len() > 1 {
            comp.sort_unstable();
            components.push(comp);
        }
    }
    components.sort_by_key(|c| c[0]);
    (components, self_loops)
}

/// Build the ARCADE report for a graph.
pub fn build_report(g: &CodeGraph) -> Report {
    let n = g.node_count();

    // --- fan-in / fan-out, from the adjacency lists ---
    let mut node_fans: Vec<NodeFan> = Vec::with_capacity(n);
    for id in 0..n as u32 {
        // The report is a pure function of the published node/edge
        // tables (not of the private adjacency caches), so any
        // graph with equal tables yields an equal report.
        node_fans.push(NodeFan {
            node: id,
            name: g.name_of(id).to_string(),
            kind: g.kind_of(id).as_str().to_string(),
            path: g.path_of(id).to_string(),
            module: module_of_path(g.path_of(id)),
            fan_in: 0,
            fan_out: 0,
            fan_in_by_kind: [0; 4],
            fan_out_by_kind: [0; 4],
        });
    }
    let mut edges_by_kind = [0usize; 4];
    for e in &g.edges {
        let kind = e.kind as usize;
        edges_by_kind[kind] += 1;
        let src = &mut node_fans[e.src as usize];
        src.fan_out += 1;
        src.fan_out_by_kind[kind] += 1;
        let dst = &mut node_fans[e.dst as usize];
        dst.fan_in += 1;
        dst.fan_in_by_kind[kind] += 1;
    }

    // --- module membership + coupling ---
    let module_of: Vec<String> = node_fans.iter().map(|f| f.module.clone()).collect();
    let mut module_nodes: BTreeMap<String, usize> = BTreeMap::new();
    for m in &module_of {
        *module_nodes.entry(m.clone()).or_insert(0) += 1;
    }
    let mut pair_kinds: BTreeMap<(String, String), [usize; 4]> = BTreeMap::new();
    let mut afferent: BTreeMap<String, usize> = BTreeMap::new();
    let mut efferent: BTreeMap<String, usize> = BTreeMap::new();
    for e in &g.edges {
        let from = &module_of[e.src as usize];
        let to = &module_of[e.dst as usize];
        if from != to {
            pair_kinds
                .entry((from.clone(), to.clone()))
                .or_insert([0; 4])[e.kind as usize] += 1;
            *efferent.entry(from.clone()).or_insert(0) += 1;
            *afferent.entry(to.clone()).or_insert(0) += 1;
        }
    }
    let coupling: Vec<CouplingEntry> = pair_kinds
        .into_iter()
        .map(|((from, to), by_kind)| CouplingEntry {
            from,
            to,
            total: by_kind.iter().sum(),
            by_kind,
        })
        .collect();
    let modules: Vec<ModuleStats> = module_nodes
        .into_iter()
        .map(|(module, nodes)| {
            let a = afferent.get(&module).copied().unwrap_or(0);
            let e = efferent.get(&module).copied().unwrap_or(0);
            let instability = if a + e == 0 {
                0.0
            } else {
                e as f64 / (a + e) as f64
            };
            ModuleStats {
                module,
                nodes,
                afferent: a,
                efferent: e,
                instability,
            }
        })
        .collect();

    // --- cycles over calls + imports ---
    let dep_edges: Vec<(u32, u32)> = g
        .edges
        .iter()
        .filter(|e| {
            matches!(
                KIND_ORDER[e.kind as usize],
                EdgeKind::Calls | EdgeKind::Imports
            )
        })
        .map(|e| (e.src, e.dst))
        .collect();
    let (components, self_loops) = scc_components(n, &dep_edges);
    let largest_scc_size = components.iter().map(|c| c.len()).max().unwrap_or(0);
    let largest_scc_pct = if n == 0 {
        0.0
    } else {
        largest_scc_size as f64 * 100.0 / n as f64
    };

    Report {
        summary: Summary {
            nodes: n,
            edges: g.edge_count(),
            edges_by_kind,
            modules: modules.len(),
            scc_count: components.len(),
            largest_scc_size,
            largest_scc_pct,
            self_loop_count: self_loops.len(),
        },
        node_fans,
        modules,
        coupling,
        sccs: components.into_iter().map(|nodes| Scc { nodes }).collect(),
        self_loops,
    }
}

impl CodeGraph {
    /// Convenience: the ARCADE metrics report for this graph.
    pub fn arcade_report(&self) -> Report {
        build_report(self)
    }
}

// ---------------------------------------------------------------------------
// Deterministic JSON (hand-rolled; no serde in this crate's tree)
// ---------------------------------------------------------------------------

pub(crate) fn esc(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) fn by_kind_json(by_kind: &[usize; 4], out: &mut String) {
    out.push('{');
    for (i, kind) in KIND_ORDER.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(kind.as_str(), out);
        out.push(':');
        out.push_str(&by_kind[i].to_string());
    }
    out.push('}');
}

impl Report {
    /// Serialise to JSON with fixed key order and sorted
    /// arrays — byte-identical for identical reports.
    pub fn to_json(&self) -> String {
        let mut s = String::new();
        s.push_str("{\n\"summary\":{");
        s.push_str(&format!(
            "\"nodes\":{},\"edges\":{},\"edges_by_kind\":",
            self.summary.nodes, self.summary.edges
        ));
        by_kind_json(&self.summary.edges_by_kind, &mut s);
        s.push_str(&format!(
            ",\"modules\":{},\"scc_count\":{},\"largest_scc_size\":{},\"largest_scc_pct\":{:.2},\"self_loop_count\":{}}}",
            self.summary.modules,
            self.summary.scc_count,
            self.summary.largest_scc_size,
            self.summary.largest_scc_pct,
            self.summary.self_loop_count
        ));
        s.push_str(",\n\"modules\":[");
        for (i, m) in self.modules.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str("{\"module\":");
            esc(&m.module, &mut s);
            s.push_str(&format!(
                ",\"nodes\":{},\"afferent\":{},\"efferent\":{},\"instability\":{:.4}}}",
                m.nodes, m.afferent, m.efferent, m.instability
            ));
        }
        s.push_str("],\n\"coupling\":[");
        for (i, c) in self.coupling.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str("{\"from\":");
            esc(&c.from, &mut s);
            s.push_str(",\"to\":");
            esc(&c.to, &mut s);
            s.push_str(",\"by_kind\":");
            by_kind_json(&c.by_kind, &mut s);
            s.push_str(&format!(",\"total\":{}}}", c.total));
        }
        s.push_str("],\n\"node_fans\":[");
        for (i, f) in self.node_fans.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"node\":{},\"name\":", f.node));
            esc(&f.name, &mut s);
            s.push_str(",\"kind\":");
            esc(&f.kind, &mut s);
            s.push_str(",\"path\":");
            esc(&f.path, &mut s);
            s.push_str(",\"module\":");
            esc(&f.module, &mut s);
            s.push_str(&format!(
                ",\"fan_in\":{},\"fan_out\":{},\"fan_in_by_kind\":",
                f.fan_in, f.fan_out
            ));
            by_kind_json(&f.fan_in_by_kind, &mut s);
            s.push_str(",\"fan_out_by_kind\":");
            by_kind_json(&f.fan_out_by_kind, &mut s);
            s.push('}');
        }
        s.push_str("],\n\"sccs\":[");
        for (i, c) in self.sccs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"size\":{},\"nodes\":[", c.nodes.len()));
            for (j, id) in c.nodes.iter().enumerate() {
                if j > 0 {
                    s.push(',');
                }
                s.push_str(&id.to_string());
            }
            s.push_str("]}");
        }
        s.push_str("],\n\"self_loops\":[");
        for (i, id) in self.self_loops.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&id.to_string());
        }
        s.push_str("]\n}\n");
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ingest_dir, NodeKind};
    use std::fs;
    use std::path::PathBuf;

    fn write_cycle_fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rulite-codegraph-arcade-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/aa/src")).unwrap();
        fs::create_dir_all(dir.join("crates/bb/src")).unwrap();
        fs::write(
            dir.join("crates/aa/src/lib.rs"),
            r#"
pub fn ping_cycle() {
    pong_cycle();
}

pub fn pong_cycle() {
    ping_cycle();
}

pub fn entry_point() {
    ping_cycle();
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("crates/bb/src/lib.rs"),
            r#"
use crate::aa::ping_cycle;

pub fn call_into_aa() {
    ping_cycle();
}
"#,
        )
        .unwrap();
        dir
    }

    fn find(g: &CodeGraph, kind: NodeKind, name: &str) -> u32 {
        (0..g.node_count() as u32)
            .find(|&n| g.kind_of(n) == kind && g.name_of(n) == name)
            .unwrap_or_else(|| panic!("node {kind:?} {name} not found"))
    }

    /// INDEPENDENT reference: fan counts by scanning the raw
    /// edge table once per node (O(n·e) — deliberately naive).
    fn ref_fan(g: &CodeGraph, node: u32, kind_idx: Option<usize>) -> (usize, usize) {
        let mut fi = 0;
        let mut fo = 0;
        for e in &g.edges {
            if kind_idx.is_some_and(|k| e.kind as usize != k) {
                continue;
            }
            if e.dst == node {
                fi += 1;
            }
            if e.src == node {
                fo += 1;
            }
        }
        (fi, fo)
    }

    /// INDEPENDENT reference coupling: restates the module
    /// definition and regroups edges from scratch.
    fn ref_module(path: &str) -> String {
        let mut it = path.split('/');
        match (it.next(), it.next()) {
            (Some("crates"), Some(name)) => name.to_string(),
            (Some(first), _) => first.to_string(),
            _ => String::new(),
        }
    }

    #[test]
    fn fan_and_coupling_match_naive_reference() {
        let dir = write_cycle_fixture("fan");
        let g = ingest_dir(&dir).unwrap();
        let report = build_report(&g);

        for fan in &report.node_fans {
            assert_eq!(
                (fan.fan_in, fan.fan_out),
                ref_fan(&g, fan.node, None),
                "node {} totals",
                fan.node
            );
            for k in 0..4 {
                assert_eq!(
                    (fan.fan_in_by_kind[k], fan.fan_out_by_kind[k]),
                    ref_fan(&g, fan.node, Some(k)),
                    "node {} kind {k}",
                    fan.node
                );
            }
            assert_eq!(fan.module, ref_module(fan.path.as_str()));
        }

        // reference coupling from the edge table
        let mut want: BTreeMap<(String, String), [usize; 4]> = BTreeMap::new();
        for e in &g.edges {
            let from = ref_module(g.path_of(e.src));
            let to = ref_module(g.path_of(e.dst));
            if from != to {
                want.entry((from, to)).or_insert([0; 4])[e.kind as usize] += 1;
            }
        }
        let got: BTreeMap<(String, String), [usize; 4]> = report
            .coupling
            .iter()
            .map(|c| ((c.from.clone(), c.to.clone()), c.by_kind))
            .collect();
        assert_eq!(got, want);
        for m in &report.modules {
            let aff: usize = want
                .iter()
                .filter(|((_, to), _)| *to == m.module)
                .map(|(_, v)| v.iter().sum::<usize>())
                .sum();
            let eff: usize = want
                .iter()
                .filter(|((from, _), _)| *from == m.module)
                .map(|(_, v)| v.iter().sum::<usize>())
                .sum();
            assert_eq!((m.afferent, m.efferent), (aff, eff), "module {}", m.module);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scc_fixture_exact_component() {
        let dir = write_cycle_fixture("scc");
        let g = ingest_dir(&dir).unwrap();
        let report = build_report(&g);
        let ping = find(&g, NodeKind::Function, "ping_cycle");
        let pong = find(&g, NodeKind::Function, "pong_cycle");
        let mut want = vec![ping, pong];
        want.sort_unstable();
        assert_eq!(report.sccs.len(), 1, "sccs: {:?}", report.sccs);
        assert_eq!(report.sccs[0].nodes, want);
        assert_eq!(report.summary.scc_count, 1);
        assert_eq!(report.summary.largest_scc_size, 2);
        assert!(report.self_loops.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scc_pure_function_self_loop_and_two_cycles() {
        // 0<->1 cycle, 2 self-loop, 3->4->5->3 cycle, 6 isolated
        let edges = [(0, 1), (1, 0), (2, 2), (3, 4), (4, 5), (5, 3), (6, 0)];
        let (components, self_loops) = scc_components(7, &edges);
        assert_eq!(components, vec![vec![0, 1], vec![3, 4, 5]]);
        assert_eq!(self_loops, vec![2]);
    }

    #[test]
    fn report_json_is_deterministic() {
        let dir = write_cycle_fixture("json");
        let g = ingest_dir(&dir).unwrap();
        let a = build_report(&g).to_json();
        let b = build_report(&g).to_json();
        assert_eq!(a, b);
        // and a fresh ingest of the same tree serialises identically
        let g2 = ingest_dir(&dir).unwrap();
        assert_eq!(a, build_report(&g2).to_json());
        assert!(a.contains("\"largest_scc_pct\""));
        let _ = fs::remove_dir_all(&dir);
    }
}
