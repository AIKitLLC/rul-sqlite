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

/// Maximum number of `perf_hotspots` entries emitted per report.
pub const PERF_HOTSPOTS_TOP_N: usize = 25;

/// Edge kinds in report order (matches [`EdgeKind`] discriminants).
const KIND_ORDER: [EdgeKind; 4] = [
    EdgeKind::Calls,
    EdgeKind::Imports,
    EdgeKind::Uses,
    EdgeKind::Inherits,
];

/// The module a node belongs to, from its path (see module docs).
///
/// Recognises Cargo workspaces (`crates/<name>/…`), single-crate / DDD
/// layouts (`src/modules/<name>/…` and `src/<subpkg>/…` when a child file
/// exists under `<subpkg>`), and flat top-level directories.
pub fn module_of_path(path: &str) -> String {
    let mut parts = path.split(['/', '\\']).filter(|p| !p.is_empty());
    let first = match parts.next() {
        Some(s) => s,
        None => return String::new(),
    };
    let second = match parts.next() {
        Some(s) => s,
        None => return first.to_string(),
    };
    match first {
        "crates" => second.to_string(),
        "src" => {
            if let Some(third) = parts.next() {
                if second == "modules" {
                    third.to_string()
                } else {
                    second.to_string()
                }
            } else {
                "src".to_string()
            }
        }
        _ => first.to_string(),
    }
}

/// Derives a deterministic canonical FQN scoped by `module` and `path` (#314).
///
/// Format:
/// - `File`: `<module>::<path>`
/// - `Module`: `<module>::<name>`
/// - Symbols (`Function` / `Type` / `Trait`): `<module>::<mod_stem>::<name>`
///   (dropping redundant `crates/<module>/src/`, `<module>/src/`, `src/`, and `/mod`).
pub fn canonical_fqn(module: &str, path: &str, kind: crate::NodeKind, name: &str) -> String {
    if kind == crate::NodeKind::File {
        return format!("{module}::{path}");
    }
    if kind == crate::NodeKind::Module {
        return format!("{module}::{name}");
    }
    let norm = path.replace('\\', "/");
    let crates_src = format!("crates/{module}/src/");
    let mod_src = format!("{module}/src/");
    let mod_root = format!("{module}/");
    let stripped = norm
        .strip_prefix(&crates_src)
        .or_else(|| norm.strip_prefix(&mod_src))
        .or_else(|| norm.strip_prefix("src/"))
        .or_else(|| norm.strip_prefix(&mod_root))
        .unwrap_or(norm.as_str());
    let stem = stripped
        .rsplit_once('.')
        .map_or(stripped, |(base, _)| base)
        .replace('/', "::");
    let stem = if stem == "mod" {
        ""
    } else {
        stem.strip_suffix("::mod").unwrap_or(&stem)
    };
    if stem.is_empty() || stem == name {
        format!("{module}::{name}")
    } else {
        format!("{module}::{stem}::{name}")
    }
}

/// Scope-aware canonical FQN (#314 Phase 2): inserts `::<scope>` before `::<name>`
/// for methods/members declared inside an `impl`, `class`, `struct`, `interface`, or `trait`.
/// Delegates to [`canonical_fqn`] when `scope` is empty or for `File`/`Module` nodes.
pub fn canonical_fqn_scoped(
    module: &str,
    path: &str,
    kind: crate::NodeKind,
    scope: &str,
    name: &str,
) -> String {
    if scope.is_empty() || matches!(kind, crate::NodeKind::File | crate::NodeKind::Module) {
        return canonical_fqn(module, path, kind, name);
    }
    let base = canonical_fqn(module, path, kind, name);
    if let Some((prefix, leaf)) = base.rsplit_once("::") {
        let base_sc = scope.split("::").next().unwrap_or(scope);
        let trimmed_leaf = leaf
            .strip_prefix(scope)
            .and_then(|rest| rest.strip_prefix('.'))
            .or_else(|| {
                leaf.strip_prefix(base_sc)
                    .and_then(|rest| rest.strip_prefix('.'))
            })
            .unwrap_or(leaf);
        format!("{prefix}::{scope}::{trimmed_leaf}")
    } else {
        format!("{module}::{scope}::{name}")
    }
}

/// Fan-in / fan-out (and complexity for function nodes) for one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeFan {
    pub node: u32,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub module: String,
    pub fqn: String,
    pub fan_in: usize,
    pub fan_out: usize,
    /// Per edge kind, indexed by [`EdgeKind`] discriminant.
    pub fan_in_by_kind: [usize; 4],
    pub fan_out_by_kind: [usize; 4],
    pub cyclomatic: u16,
    pub cognitive: u16,
    pub max_loop_depth: u8,
    pub loc: u32,
}

/// Ranked function performance hotspot (#263).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfHotspot {
    pub node: u32,
    pub name: String,
    pub path: String,
    pub module: String,
    pub fqn: String,
    pub fan_in: usize,
    pub cyclomatic: u16,
    pub cognitive: u16,
    pub max_loop_depth: u8,
    pub loc: u32,
    pub score: u64,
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
    /// Number of strongly connected components (size > 1) in the module-level `coupling` graph (#312).
    pub module_scc_count: usize,
    /// Number of unordered module pairs `{a, b}` with edges in both directions (#312).
    pub module_bi_coupling_count: usize,
    /// Number of SCCs whose nodes are all `function` nodes (#312).
    pub function_scc_count: usize,
    /// Number of self-loops on `function` nodes (#312).
    pub function_self_loop_count: usize,
}

/// Computes `(module_scc_count, module_bi_coupling_count)` from cross-module `coupling` entries.
pub fn compute_module_cycle_stats(coupling: &[CouplingEntry]) -> (usize, usize) {
    use std::collections::BTreeSet;
    let mut pairs: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut mod_idx: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in coupling {
        if entry.from == entry.to {
            continue;
        }
        pairs.insert((entry.from.as_str(), entry.to.as_str()));
        let len = mod_idx.len();
        mod_idx.entry(entry.from.as_str()).or_insert(len);
        let len = mod_idx.len();
        mod_idx.entry(entry.to.as_str()).or_insert(len);
    }
    let mut bi_count = 0usize;
    for &(a, b) in &pairs {
        if a < b && pairs.contains(&(b, a)) {
            bi_count += 1;
        }
    }
    let m = mod_idx.len();
    if m < 2 {
        return (0, bi_count);
    }
    let mut fwd = vec![Vec::new(); m];
    let mut rev = vec![Vec::new(); m];
    for &(a, b) in &pairs {
        let u = mod_idx[a];
        let v = mod_idx[b];
        fwd[u].push(v);
        rev[v].push(u);
    }
    let mut visited = vec![false; m];
    let mut order = Vec::with_capacity(m);
    for start in 0..m {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        let mut stack = vec![(start, 0usize)];
        while let Some((u, idx)) = stack.last_mut() {
            let u_val = *u;
            if *idx < fwd[u_val].len() {
                let v = fwd[u_val][*idx];
                *idx += 1;
                if !visited[v] {
                    visited[v] = true;
                    stack.push((v, 0));
                }
            } else {
                stack.pop();
                order.push(u_val);
            }
        }
    }
    let mut assigned = vec![false; m];
    let mut scc_count = 0usize;
    for &start in order.iter().rev() {
        if assigned[start] {
            continue;
        }
        assigned[start] = true;
        let mut size = 0usize;
        let mut stack = vec![start];
        while let Some(u) = stack.pop() {
            size += 1;
            for &v in &rev[u] {
                if !assigned[v] {
                    assigned[v] = true;
                    stack.push(v);
                }
            }
        }
        if size > 1 {
            scc_count += 1;
        }
    }
    (scc_count, bi_count)
}

/// Counts `(function_scc_count, function_self_loop_count)` using `node_fans` kinds.
pub fn compute_function_cycle_stats(
    node_fans: &[NodeFan],
    sccs: &[Scc],
    self_loops: &[u32],
) -> (usize, usize) {
    let fn_sccs = sccs
        .iter()
        .filter(|s| {
            s.nodes.iter().all(|&id| {
                node_fans
                    .get(id as usize)
                    .is_some_and(|nf| nf.kind == "function")
            })
        })
        .count();
    let fn_self_loops = self_loops
        .iter()
        .filter(|&&id| {
            node_fans
                .get(id as usize)
                .is_some_and(|nf| nf.kind == "function")
        })
        .count();
    (fn_sccs, fn_self_loops)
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
    /// Top function performance hotspots ranked by `(fan_in + 1) * (cyclomatic + cognitive + 8 * max_loop_depth^2)`.
    pub perf_hotspots: Vec<PerfHotspot>,
}

/// Deterministic integer hotspot score matching `rul/perf_hotspot.rl` bit-for-bit.
pub fn perf_hotspot_score(
    fan_in: usize,
    cyclomatic: u16,
    cognitive: u16,
    max_loop_depth: u8,
) -> u64 {
    let cw = u64::from(cyclomatic)
        + u64::from(cognitive)
        + 8 * u64::from(max_loop_depth) * u64::from(max_loop_depth);
    (fan_in as u64 + 1) * cw
}

pub(crate) fn rank_perf_hotspots(node_fans: &[NodeFan], top_n: usize) -> Vec<PerfHotspot> {
    let mut hotspots: Vec<PerfHotspot> = node_fans
        .iter()
        .filter(|f| {
            f.kind == "function" && (f.cyclomatic > 0 || f.cognitive > 0 || f.max_loop_depth > 0)
        })
        .map(|f| PerfHotspot {
            node: f.node,
            name: f.name.clone(),
            path: f.path.clone(),
            module: f.module.clone(),
            fqn: f.fqn.clone(),
            fan_in: f.fan_in,
            cyclomatic: f.cyclomatic,
            cognitive: f.cognitive,
            max_loop_depth: f.max_loop_depth,
            loc: f.loc,
            score: perf_hotspot_score(f.fan_in, f.cyclomatic, f.cognitive, f.max_loop_depth),
        })
        .collect();
    hotspots.sort_unstable_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(b.max_loop_depth.cmp(&a.max_loop_depth))
            .then(b.fan_in.cmp(&a.fan_in))
            .then(b.cyclomatic.cmp(&a.cyclomatic))
            .then(a.node.cmp(&b.node))
    });
    hotspots.truncate(top_n);
    hotspots
}

/// Kosaraju SCC over an explicit edge list using flat CSR adjacency
/// (eliminates 2*V per-node heap allocations). Returns
/// (components of size > 1, self-loop nodes), canonically sorted.
/// Pure function — unit-testable on synthetic graphs.
pub(crate) fn scc_components(node_count: usize, edges: &[(u32, u32)]) -> (Vec<Vec<u32>>, Vec<u32>) {
    let mut out_deg = vec![0u32; node_count];
    let mut in_deg = vec![0u32; node_count];
    let mut self_loops: Vec<u32> = Vec::new();
    let mut non_self = 0usize;
    for &(src, dst) in edges {
        if src == dst {
            self_loops.push(src);
        } else {
            out_deg[src as usize] += 1;
            in_deg[dst as usize] += 1;
            non_self += 1;
        }
    }
    self_loops.sort_unstable();
    self_loops.dedup();

    // Build flat CSR offsets for out and in graphs.
    let mut out_off = Vec::with_capacity(node_count + 1);
    let mut in_off = Vec::with_capacity(node_count + 1);
    let mut o_acc = 0u32;
    let mut i_acc = 0u32;
    out_off.push(0);
    in_off.push(0);
    for u in 0..node_count {
        o_acc += out_deg[u];
        i_acc += in_deg[u];
        out_off.push(o_acc);
        in_off.push(i_acc);
    }

    let mut out_csr = vec![0u32; non_self];
    let mut in_csr = vec![0u32; non_self];
    let mut out_cur = out_off[..node_count].to_vec();
    let mut in_cur = in_off[..node_count].to_vec();
    for &(src, dst) in edges {
        if src != dst {
            let s = src as usize;
            let d = dst as usize;
            out_csr[out_cur[s] as usize] = dst;
            out_cur[s] += 1;
            in_csr[in_cur[d] as usize] = src;
            in_cur[d] += 1;
        }
    }
    // Sort each node's slice so DFS traversal order is canonical.
    for u in 0..node_count {
        let os = out_off[u] as usize;
        let oe = out_off[u + 1] as usize;
        if oe - os > 1 {
            out_csr[os..oe].sort_unstable();
        }
        let is = in_off[u] as usize;
        let ie = in_off[u + 1] as usize;
        if ie - is > 1 {
            in_csr[is..ie].sort_unstable();
        }
    }

    // Pass 1: iterative DFS finishing order on the out graph.
    let mut visited = vec![false; node_count];
    let mut finish: Vec<u32> = Vec::with_capacity(node_count);
    let mut stack: Vec<(u32, usize)> = Vec::new();
    for start in 0..node_count as u32 {
        if visited[start as usize] {
            continue;
        }
        stack.push((start, out_off[start as usize] as usize));
        visited[start as usize] = true;
        while let Some(&mut (n, ref mut pos)) = stack.last_mut() {
            let end = out_off[n as usize + 1] as usize;
            if *pos < end {
                let dst = out_csr[*pos];
                *pos += 1;
                if !visited[dst as usize] {
                    visited[dst as usize] = true;
                    stack.push((dst, out_off[dst as usize] as usize));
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
    let mut flood_stack: Vec<u32> = Vec::new();
    for &start in finish.iter().rev() {
        if assigned[start as usize] {
            continue;
        }
        let mut comp: Vec<u32> = Vec::new();
        flood_stack.push(start);
        assigned[start as usize] = true;
        while let Some(n) = flood_stack.pop() {
            comp.push(n);
            let is = in_off[n as usize] as usize;
            let ie = in_off[n as usize + 1] as usize;
            for &src in &in_csr[is..ie] {
                if !assigned[src as usize] {
                    assigned[src as usize] = true;
                    flood_stack.push(src);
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

/// Compute SCCs (size > 1) and self-loop nodes over the `calls` + `imports`
/// dependency graph. Shared by [`build_report`] and `rul_host` so the Rul
/// report path does not have to run the entire Rust oracle report just for SCCs.
pub(crate) fn compute_sccs(g: &CodeGraph) -> (Vec<Scc>, Vec<u32>) {
    let n = g.node_count();
    let mut dep_edges: Vec<(u32, u32)> = Vec::with_capacity(g.edges.len());
    for e in &g.edges {
        if matches!(
            KIND_ORDER[e.kind as usize],
            EdgeKind::Calls | EdgeKind::Imports
        ) {
            dep_edges.push((e.src, e.dst));
        }
    }
    let (components, self_loops) = scc_components(n, &dep_edges);
    (
        components.into_iter().map(|nodes| Scc { nodes }).collect(),
        self_loops,
    )
}

/// Build the ARCADE report for a graph.
pub fn build_report(g: &CodeGraph) -> Report {
    let n = g.node_count();

    // Map each unique path in `path_dict` to a dense sorted module id once
    // (avoids O(V) `module_of_path` string allocations and O(E) String clones).
    let path_count = g.path_dict.len();
    let mut path_mod_names: Vec<String> = Vec::with_capacity(path_count);
    let mut mod_set: BTreeMap<String, usize> = BTreeMap::new();
    for pid in 0..path_count as u32 {
        let m = module_of_path(g.path_dict.value(pid).unwrap_or(""));
        mod_set.entry(m.clone()).or_insert(0);
        path_mod_names.push(m);
    }
    let mut module_names: Vec<String> = Vec::with_capacity(mod_set.len());
    for (idx, (name, slot)) in mod_set.iter_mut().enumerate() {
        *slot = idx;
        module_names.push(name.clone());
    }
    let path_to_mod: Vec<usize> = path_mod_names.iter().map(|m| mod_set[m]).collect();

    // --- fan-in / fan-out + dense module ids ---
    let mut node_fans: Vec<NodeFan> = Vec::with_capacity(n);
    let mut node_mod: Vec<usize> = Vec::with_capacity(n);
    let mut module_nodes: Vec<usize> = vec![0; module_names.len()];
    for id in 0..n as u32 {
        let mid = path_to_mod[g.nodes[id as usize].path as usize];
        node_mod.push(mid);
        module_nodes[mid] += 1;
        let comp = g.complexity_of(id);
        node_fans.push(NodeFan {
            node: id,
            name: g.name_of(id).to_string(),
            kind: g.kind_of(id).as_str().to_string(),
            path: g.path_of(id).to_string(),
            module: module_names[mid].clone(),
            fqn: canonical_fqn_scoped(
                &module_names[mid],
                g.path_of(id),
                g.kind_of(id),
                g.scope_of(id),
                g.name_of(id),
            ),
            fan_in: 0,
            fan_out: 0,
            fan_in_by_kind: [0; 4],
            fan_out_by_kind: [0; 4],
            cyclomatic: comp.cyclomatic,
            cognitive: comp.cognitive,
            max_loop_depth: comp.max_loop_depth,
            loc: comp.loc,
        });
    }

    let mut edges_by_kind = [0usize; 4];
    let mut pair_kinds: BTreeMap<(usize, usize), [usize; 4]> = BTreeMap::new();
    let mut afferent: Vec<usize> = vec![0; module_names.len()];
    let mut efferent: Vec<usize> = vec![0; module_names.len()];
    for e in &g.edges {
        let kind = e.kind as usize;
        edges_by_kind[kind] += 1;
        let src = &mut node_fans[e.src as usize];
        src.fan_out += 1;
        src.fan_out_by_kind[kind] += 1;
        let dst = &mut node_fans[e.dst as usize];
        dst.fan_in += 1;
        dst.fan_in_by_kind[kind] += 1;

        let from = node_mod[e.src as usize];
        let to = node_mod[e.dst as usize];
        if from != to {
            pair_kinds.entry((from, to)).or_insert([0; 4])[kind] += 1;
            efferent[from] += 1;
            afferent[to] += 1;
        }
    }

    let coupling: Vec<CouplingEntry> = pair_kinds
        .into_iter()
        .map(|((from, to), by_kind)| CouplingEntry {
            from: module_names[from].clone(),
            to: module_names[to].clone(),
            total: by_kind.iter().sum(),
            by_kind,
        })
        .collect();

    // Only emit modules that have at least one node (matches previous BTreeMap behavior).
    let modules: Vec<ModuleStats> = module_names
        .into_iter()
        .enumerate()
        .filter(|(mid, _)| module_nodes[*mid] > 0)
        .map(|(mid, module)| {
            let a = afferent[mid];
            let e = efferent[mid];
            let instability = if a + e == 0 {
                0.0
            } else {
                e as f64 / (a + e) as f64
            };
            ModuleStats {
                module,
                nodes: module_nodes[mid],
                afferent: a,
                efferent: e,
                instability,
            }
        })
        .collect();

    // --- cycles over calls + imports ---
    let (sccs, self_loops) = compute_sccs(g);
    let largest_scc_size = sccs.iter().map(|c| c.nodes.len()).max().unwrap_or(0);
    let largest_scc_pct = if n == 0 {
        0.0
    } else {
        largest_scc_size as f64 * 100.0 / n as f64
    };

    let perf_hotspots = rank_perf_hotspots(&node_fans, PERF_HOTSPOTS_TOP_N);
    let (module_scc_count, module_bi_coupling_count) = compute_module_cycle_stats(&coupling);
    let (function_scc_count, function_self_loop_count) =
        compute_function_cycle_stats(&node_fans, &sccs, &self_loops);

    Report {
        summary: Summary {
            nodes: n,
            edges: g.edge_count(),
            edges_by_kind,
            modules: modules.len(),
            scc_count: sccs.len(),
            largest_scc_size,
            largest_scc_pct,
            self_loop_count: self_loops.len(),
            module_scc_count,
            module_bi_coupling_count,
            function_scc_count,
            function_self_loop_count,
        },
        node_fans,
        modules,
        coupling,
        sccs,
        self_loops,
        perf_hotspots,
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
            ",\"modules\":{},\"scc_count\":{},\"largest_scc_size\":{},\"largest_scc_pct\":{:.2},\"self_loop_count\":{},\"module_scc_count\":{},\"module_bi_coupling_count\":{},\"function_scc_count\":{},\"function_self_loop_count\":{}}}",
            self.summary.modules,
            self.summary.scc_count,
            self.summary.largest_scc_size,
            self.summary.largest_scc_pct,
            self.summary.self_loop_count,
            self.summary.module_scc_count,
            self.summary.module_bi_coupling_count,
            self.summary.function_scc_count,
            self.summary.function_self_loop_count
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
            s.push_str(",\"fqn\":");
            esc(&f.fqn, &mut s);
            s.push_str(&format!(
                ",\"fan_in\":{},\"fan_out\":{},\"fan_in_by_kind\":",
                f.fan_in, f.fan_out
            ));
            by_kind_json(&f.fan_in_by_kind, &mut s);
            s.push_str(",\"fan_out_by_kind\":");
            by_kind_json(&f.fan_out_by_kind, &mut s);
            if f.kind == "function" {
                s.push_str(&format!(
                    ",\"cyclomatic\":{},\"cognitive\":{},\"max_loop_depth\":{},\"loc\":{}",
                    f.cyclomatic, f.cognitive, f.max_loop_depth, f.loc
                ));
            }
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
            s.push_str("],\"members\":[");
            for (j, id) in c.nodes.iter().enumerate() {
                if j > 0 {
                    s.push(',');
                }
                if let Some(nf) = self.node_fans.get(*id as usize) {
                    s.push_str(&format!("{{\"node\":{},\"module\":", nf.node));
                    esc(&nf.module, &mut s);
                    s.push_str(",\"fqn\":");
                    esc(&nf.fqn, &mut s);
                    s.push('}');
                } else {
                    s.push_str(&format!("{{\"node\":{id}}}"));
                }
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
        s.push_str("],\n\"self_loop_symbols\":[");
        for (i, id) in self.self_loops.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            if let Some(nf) = self.node_fans.get(*id as usize) {
                s.push_str(&format!("{{\"node\":{},\"module\":", nf.node));
                esc(&nf.module, &mut s);
                s.push_str(",\"fqn\":");
                esc(&nf.fqn, &mut s);
                s.push('}');
            } else {
                s.push_str(&format!("{{\"node\":{id}}}"));
            }
        }
        s.push_str("],\n\"perf_hotspots\":[");
        write_perf_hotspots_json(&self.perf_hotspots, &mut s);
        s.push_str("]\n}\n");
        s
    }
}

pub(crate) fn write_perf_hotspots_json(hotspots: &[PerfHotspot], s: &mut String) {
    for (i, h) in hotspots.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{{\"node\":{},\"name\":", h.node));
        esc(&h.name, s);
        s.push_str(",\"path\":");
        esc(&h.path, s);
        s.push_str(",\"module\":");
        esc(&h.module, s);
        s.push_str(",\"fqn\":");
        esc(&h.fqn, s);
        s.push_str(&format!(
            ",\"fan_in\":{},\"cyclomatic\":{},\"cognitive\":{},\"max_loop_depth\":{},\"loc\":{},\"score\":{}}}",
            h.fan_in, h.cyclomatic, h.cognitive, h.max_loop_depth, h.loc, h.score
        ));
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
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        match parts.as_slice() {
            ["crates", name, ..] => (*name).to_string(),
            ["src", "modules", name, ..] => (*name).to_string(),
            ["src", pkg, _, ..] => (*pkg).to_string(),
            ["src", _] => "src".to_string(),
            [first, ..] => (*first).to_string(),
            [] => String::new(),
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
        assert!(a.contains("\"perf_hotspots\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn perf_hotspots_ranks_nested_loops_and_hubs() {
        let src = r#"
pub fn thin_wrapper() {}
pub fn c1() { thin_wrapper(); }
pub fn c2() { thin_wrapper(); }
pub fn c3() { thin_wrapper(); }
pub fn c4() { thin_wrapper(); }
pub fn c5() { thin_wrapper(); }

pub fn hot_nested(n: usize) -> usize {
    let mut s = 0;
    for i in 0..n {
        for j in 0..n {
            if i == j {
                s += 1;
            }
        }
    }
    s
}
pub fn caller_a() { hot_nested(10); }
pub fn caller_b() { hot_nested(20); }
"#;
        let g = crate::ingest_rust_files(&[("hot.rs".into(), src.into())]);
        let r = build_report(&g);
        assert!(!r.perf_hotspots.is_empty());
        assert_eq!(
            r.perf_hotspots[0].name, "hot_nested",
            "nested loop hub must outrank thin wrapper: {:?}",
            r.perf_hotspots
        );
        assert_eq!(r.perf_hotspots[0].max_loop_depth, 2);
        assert!(r.perf_hotspots[0].score > r.perf_hotspots[1].score);
    }

    #[test]
    fn module_of_path_recognizes_src_subpackages_and_ddd_modules() {
        assert_eq!(module_of_path("crates/engine/src/lib.rs"), "engine");
        assert_eq!(module_of_path("src/auth/guard.rs"), "auth");
        assert_eq!(module_of_path("/src/auth/guard.rs"), "auth");
        assert_eq!(module_of_path("src/billing/invoice.rs"), "billing");
        assert_eq!(module_of_path("src/modules/orders/service.ts"), "orders");
        assert_eq!(
            module_of_path("src/modules/orders/domain/entity.ts"),
            "orders"
        );
        assert_eq!(module_of_path("src/lib.rs"), "src");
        assert_eq!(module_of_path("src/main.rs"), "src");
        assert_eq!(module_of_path("wasm/src/lib.rs"), "wasm");
        assert_eq!(module_of_path("lib.rs"), "lib.rs");
        assert_eq!(module_of_path(""), "");

        let g = crate::ingest_rust_files(&[
            ("src/lib.rs".into(), "pub mod auth;\npub mod billing;\n".into()),
            ("src/auth/guard.rs".into(), "pub fn require_auth() -> bool { true }\n".into()),
            (
                "src/billing/pay.rs".into(),
                "use crate::auth::guard::require_auth;\npub fn charge() -> bool { require_auth() }\n"
                    .into(),
            ),
        ]);
        let r = build_report(&g);
        let mod_names: Vec<&str> = r.modules.iter().map(|m| m.module.as_str()).collect();
        assert!(mod_names.contains(&"auth"), "modules: {mod_names:?}");
        assert!(mod_names.contains(&"billing"), "modules: {mod_names:?}");
        assert!(
            r.coupling
                .iter()
                .any(|c| c.from == "billing" && c.to == "auth" && c.by_kind[0] >= 1),
            "expected billing -> auth call coupling, got: {:?}",
            r.coupling
        );
        // Verify Rul grouped report matches Rust oracle bit-for-bit on src/<subpkg> layout.
        let mut host = crate::rul_host::RulHost::new();
        let r_rul = crate::rul_host::build_report_rul_grouped(&mut host, &g).unwrap();
        assert_eq!(r_rul.to_json(), r.to_json());
    }

    #[test]
    fn single_line_rust_functions_capture_calls_tokens_and_scc_cycles() {
        let g = crate::ingest_rust_files(&[
            (
                "src/cycle_x.rs".into(),
                "use crate::cycle_y::step_y;\npub fn step_x(n: u32) -> u32 { if n == 0 { 0 } else { step_y(n - 1) } }\n"
                    .into(),
            ),
            (
                "src/cycle_y.rs".into(),
                "use crate::cycle_x::step_x;\npub fn step_y(n: u32) -> u32 { if n == 0 { 0 } else { step_x(n - 1) } }\n"
                    .into(),
            ),
            (
                "src/multi_sig.rs".into(),
                "use crate::cycle_x::step_x;\npub fn wrapper(\n    n: u32,\n) -> u32 { let _ = \"brace_token_unique\"; step_x(n) }\n"
                    .into(),
            ),
        ]);
        let r = build_report(&g);
        assert_eq!(r.summary.scc_count, 1, "expected 1 SCC cycle: {:?}", r.sccs);
        assert_eq!(r.summary.largest_scc_size, 2);
        assert!(
            r.self_loops.is_empty(),
            "declaration line must not self-loop"
        );
        let wrapper_id = (0..g.node_count() as u32)
            .find(|&id| g.name_of(id) == "wrapper")
            .expect("wrapper node");
        let step_x_id = (0..g.node_count() as u32)
            .find(|&id| g.name_of(id) == "step_x")
            .expect("step_x node");
        assert!(
            g.edges.iter().any(|e| e.src == wrapper_id
                && e.dst == step_x_id
                && e.kind == EdgeKind::Calls as u32),
            "multiline-sig single-line body must record call edge"
        );

        // Verify body tokens from single-line functions are indexed into lexical embeddings.
        let q = crate::CodeGraph::embed_text("step_y");
        let hits = g
            .nearest(&q, 3, Some(&[crate::NodeKind::Function]))
            .expect("nearest");
        assert!(
            hits.iter().any(|h| g.name_of(h.row) == "step_x"),
            "single-line body token `step_y` should surface caller `step_x`: {hits:?}"
        );

        // Verify Rul grouped AND ungrouped reports match Rust oracle bit-for-bit.
        let mut host = crate::rul_host::RulHost::new();
        let r_rul = crate::rul_host::build_report_rul_grouped(&mut host, &g).unwrap();
        assert_eq!(r_rul.to_json(), r.to_json());
        let r_rul_direct = crate::rul_host::build_report_rul(&mut host, &g).unwrap();
        assert_eq!(r_rul_direct.to_json(), r.to_json());
    }

    #[test]
    fn issue312_module_vs_function_cycle_stats_breakdown() {
        let acyclic = vec![
            CouplingEntry {
                from: "app".into(),
                to: "core".into(),
                by_kind: [1, 1, 0, 0],
                total: 2,
            },
            CouplingEntry {
                from: "cli".into(),
                to: "core".into(),
                by_kind: [0, 1, 0, 0],
                total: 1,
            },
        ];
        assert_eq!(compute_module_cycle_stats(&acyclic), (0, 0));

        let mutual = vec![
            CouplingEntry {
                from: "a".into(),
                to: "b".into(),
                by_kind: [1, 0, 0, 0],
                total: 1,
            },
            CouplingEntry {
                from: "b".into(),
                to: "a".into(),
                by_kind: [0, 1, 0, 0],
                total: 1,
            },
        ];
        assert_eq!(compute_module_cycle_stats(&mutual), (1, 1));

        let ring3 = vec![
            CouplingEntry {
                from: "a".into(),
                to: "b".into(),
                by_kind: [0, 1, 0, 0],
                total: 1,
            },
            CouplingEntry {
                from: "b".into(),
                to: "c".into(),
                by_kind: [0, 1, 0, 0],
                total: 1,
            },
            CouplingEntry {
                from: "c".into(),
                to: "a".into(),
                by_kind: [0, 1, 0, 0],
                total: 1,
            },
        ];
        assert_eq!(compute_module_cycle_stats(&ring3), (1, 0));
    }

    #[test]
    fn issue311_external_receiver_method_collision_does_not_create_false_scc() {
        let g = crate::ingest_rust_files(&[(
            "src/wrapper.rs".into(),
            "use external_crate::OtherSampler;\n\
             pub struct Wrapper;\n\
             impl Wrapper {\n\
                 pub fn sample_with_other(&self, other: &mut OtherSampler) -> u32 {\n\
                     other.sample()\n\
                 }\n\
                 pub fn sample(&self, other: &mut OtherSampler) -> u32 {\n\
                     self.sample_with_other(other)\n\
                 }\n\
             }\n"
            .into(),
        )]);
        let r = build_report(&g);
        assert_eq!(
            r.summary.function_scc_count, 0,
            "external receiver method sharing local name must not form SCC: {:?}",
            r.sccs
        );
        assert_eq!(r.summary.module_scc_count, 0);
        assert_eq!(r.summary.module_bi_coupling_count, 0);

        // Genuine `self.a() -> self.b() -> self.a()` cycle MUST still be detected.
        let g_real = crate::ingest_rust_files(&[(
            "src/real_cycle.rs".into(),
            "pub struct Rec;\n\
             impl Rec {\n\
                 pub fn ping(&self) -> u32 { self.pong() }\n\
                 pub fn pong(&self) -> u32 { self.ping() }\n\
             }\n"
            .into(),
        )]);
        let r_real = build_report(&g_real);
        assert_eq!(r_real.summary.function_scc_count, 1);
    }

    #[test]
    fn issue314_canonical_module_and_fqn_present_across_report() {
        let g = crate::ingest_rust_files(&[
            (
                "crates/alpha/src/svc.rs".into(),
                "pub fn run() -> u32 { run() }\n".into(),
            ),
            (
                "crates/alpha/src/mod.rs".into(),
                "pub fn init() {}\n".into(),
            ),
            (
                "crates/beta/src/svc.rs".into(),
                "pub fn run() -> u32 { 1 }\n".into(),
            ),
        ]);
        assert_eq!(
            canonical_fqn("alpha", "crates/alpha/src/svc.rs", NodeKind::File, "svc.rs"),
            "alpha::crates/alpha/src/svc.rs"
        );
        assert_eq!(
            canonical_fqn("alpha", "crates/alpha/src/svc.rs", NodeKind::Module, "svc"),
            "alpha::svc"
        );
        let r = build_report(&g);
        let alpha_run = r
            .node_fans
            .iter()
            .find(|f| f.module == "alpha" && f.name == "run")
            .expect("alpha::svc::run");
        let alpha_init = r
            .node_fans
            .iter()
            .find(|f| f.module == "alpha" && f.name == "init")
            .expect("alpha::init");
        let beta_run = r
            .node_fans
            .iter()
            .find(|f| f.module == "beta" && f.name == "run")
            .expect("beta::svc::run");
        assert_eq!(alpha_run.fqn, "alpha::svc::run");
        assert_eq!(alpha_init.fqn, "alpha::init");
        assert_eq!(beta_run.fqn, "beta::svc::run");
        assert_ne!(alpha_run.fqn, beta_run.fqn);
        assert_eq!(g.module_of(alpha_run.node), "alpha");
        assert_eq!(g.fqn_of(alpha_run.node), "alpha::svc::run");

        let json = r.to_json();
        assert!(json.contains("\"fqn\":\"alpha::svc::run\""));
        assert!(json.contains("\"fqn\":\"beta::svc::run\""));
        assert!(json.contains("\"self_loop_symbols\":[{\"node\":"));
        let mut host = crate::rul_host::RulHost::new();
        let r_rul = crate::rul_host::build_report_rul_grouped(&mut host, &g).unwrap();
        assert_eq!(r_rul.to_json(), json);
    }

    #[test]
    fn issue314_phase2_same_file_methods_on_distinct_types_keep_distinct_fqn() {
        // Rust inherent impls + trait impls in one file.
        let g_rs = crate::ingest_rust_files(&[(
            "crates/alpha/src/svc.rs".into(),
            "pub struct A;\npub struct B;\npub trait T { fn fmt(&self); }\n\
             impl A {\n    pub fn sample(&self) {}\n}\n\
             impl B {\n    pub fn sample(&self) {}\n}\n\
             impl T for A {\n    fn fmt(&self) {}\n}\n"
                .into(),
        )]);
        let rs_samples: Vec<String> = (0..g_rs.node_count() as u32)
            .filter(|&id| g_rs.name_of(id) == "sample")
            .map(|id| g_rs.fqn_of(id))
            .collect();
        assert_eq!(
            rs_samples,
            vec!["alpha::svc::A::sample", "alpha::svc::B::sample"],
            "same-file Rust methods must stay distinct"
        );
        let rs_fmt: Vec<String> = (0..g_rs.node_count() as u32)
            .filter(|&id| g_rs.name_of(id) == "fmt")
            .map(|id| g_rs.fqn_of(id))
            .collect();
        assert_eq!(rs_fmt, vec!["alpha::svc::A::T::fmt"]);

        // TypeScript classes in one file.
        #[cfg(feature = "ts-ast")]
        {
            let g_ts = crate::ingest_ts::ingest_ts_files(&[(
                "src/svc.ts".into(),
                "class Alpha { run() { return 1; } }\nclass Beta { run() { return 2; } }\n".into(),
            )]);
            let ts_runs: Vec<String> = (0..g_ts.node_count() as u32)
                .filter(|&id| g_ts.name_of(id) == "run")
                .map(|id| g_ts.fqn_of(id))
                .collect();
            assert_eq!(ts_runs, vec!["src::svc::Alpha::run", "src::svc::Beta::run"]);
        }

        // Python classes in one file.
        let g_py = crate::ingest_py::ingest_py_files(&[(
            "pkg/svc.py".into(),
            "class Alpha:\n    def run(self):\n        return 1\n\
             class Beta:\n    def run(self):\n        return 2\n"
                .into(),
        )]);
        let py_runs: Vec<String> = (0..g_py.node_count() as u32)
            .filter(|&id| g_py.name_of(id) == "run")
            .map(|id| g_py.fqn_of(id))
            .collect();
        assert_eq!(py_runs, vec!["pkg::svc::Alpha::run", "pkg::svc::Beta::run"]);

        // Go receiver methods in one file.
        let g_go = crate::ingest_go::ingest_go_files(&[(
            "pkg/svc.go".into(),
            "package pkg\ntype Alpha struct{}\ntype Beta struct{}\n\
             func (a *Alpha) Run() {}\nfunc (b *Beta) Run() {}\n"
                .into(),
        )]);
        let go_runs: Vec<String> = (0..g_go.node_count() as u32)
            .filter(|&id| g_go.name_of(id) == "Run")
            .map(|id| g_go.fqn_of(id))
            .collect();
        assert_eq!(go_runs, vec!["pkg::svc::Alpha::Run", "pkg::svc::Beta::Run"]);

        // Store persistence round-trip preserves `scope` and `fqn` bit-for-bit.
        let dir = std::env::temp_dir().join(format!("rulite-fqn-p2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = rulite_store::Store::open(&dir).unwrap();
        crate::store_bridge::save_graph(&store, &g_rs).unwrap();
        let reloaded = crate::store_bridge::load_graph(&store).unwrap().unwrap();
        assert_eq!(reloaded, g_rs);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue314_phase3_field_receiver_delegation_creates_zero_false_scc_or_self_loop() {
        let g = crate::ingest_rust_files(&[(
            "crates/alpha/src/wrap.rs".into(),
            "pub struct State { inner: i32 }\n\
             impl State {\n\
                 fn register(&mut self, x: i32) { self.inner = self.store.register(x); }\n\
             }\n\
             pub struct Outer { state: State }\n\
             impl Outer {\n\
                 pub fn register(&mut self, x: i32) { self.state.register(x); }\n\
             }\n\
             pub struct Peer { state: State }\n\
             impl Peer {\n\
                 pub fn register(&mut self, x: i32) { self.state.register(x); }\n\
             }\n"
            .into(),
        )]);
        let r = build_report(&g);
        assert_eq!(
            r.summary.function_scc_count, 0,
            "field-receiver delegation must not form false cross-type SCCs: {:?}",
            r.sccs
        );
        assert_eq!(
            r.summary.function_self_loop_count, 0,
            "self.field.method() must not form false self-loops: {:?}",
            r.self_loops
        );
    }

    #[test]
    fn issue314_phase3b_imported_file_two_wrappers_no_false_same_file_scc() {
        // Mirrors a real adapter file with `use` imports and two distinct wrapper structs
        // forwarding `self.inner.register()` to two distinct imported types with `register()`.
        // Previously `imp_files.is_some()` bypassed the empty-imports guard and Branch 3
        // (`same_mod_iter`) paired the two same-file wrappers into a false 2-node SCC.
        let g = crate::ingest_rust_files(&[
            (
                "crates/core/src/a.rs".into(),
                "pub struct EngineA;\nimpl EngineA { pub fn register(&self) {} }\n".into(),
            ),
            (
                "crates/core/src/b.rs".into(),
                "pub struct EngineB;\nimpl EngineB { pub fn register(&self) {} }\n".into(),
            ),
            (
                "crates/adapter/src/wrap.rs".into(),
                "use core::{EngineA, EngineB};\n\
                 pub struct Helper;\n\
                 impl Helper { pub fn normalize(&self) {} }\n\
                 pub struct WrapA { inner: EngineA, helper: Helper }\n\
                 impl WrapA {\n\
                     pub fn register(&self) { self.helper.normalize(); self.inner.register(); }\n\
                 }\n\
                 pub struct WrapB { inner: EngineB }\n\
                 impl WrapB {\n\
                     pub fn register(&self) { self.inner.register(); }\n\
                 }\n"
                .into(),
            ),
        ]);
        let r = build_report(&g);
        assert_eq!(
            r.summary.function_scc_count, 0,
            "two wrappers with imports must not form a false cross-type SCC: {:?}",
            r.sccs
        );
        assert_eq!(
            r.summary.function_self_loop_count, 0,
            "two wrappers with imports must not form false self-loops: {:?}",
            r.self_loops
        );
        // Distinct-name intra-file field delegation (`self.helper.normalize()`) must stay linked.
        let norm_fan_in = r
            .node_fans
            .iter()
            .find(|n| g.fqn_of(n.node) == "adapter::wrap::Helper::normalize")
            .expect("Helper::normalize must exist")
            .fan_in_by_kind[EdgeKind::Calls as usize];
        assert_eq!(
            norm_fan_in, 1,
            "distinct-name intra-file field delegation must be preserved"
        );
        // Verify canonical (module, fqn) identities stay distinct.
        let regs: Vec<(String, String)> = (0..g.node_count() as u32)
            .filter(|&id| g.name_of(id) == "register")
            .map(|id| (g.module_of(id).to_string(), g.fqn_of(id)))
            .collect();
        assert_eq!(
            regs,
            vec![
                ("adapter".into(), "adapter::wrap::WrapA::register".into()),
                ("adapter".into(), "adapter::wrap::WrapB::register".into()),
                ("core".into(), "core::a::EngineA::register".into()),
                ("core".into(), "core::b::EngineB::register".into()),
            ]
        );
    }
}
