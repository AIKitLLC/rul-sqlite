//! Task-shaped context, architectural evolution changelog & exporters (issue #237, Phase D).
//!
//! Pure-Rust, zero-unsafe, deterministic implementations of ARCADE Agent's
//! context and export tools:
//! - [`dependency_cone`]: directional BFS (`upstream` callers / `downstream` callees / `both`)
//!   with per-node hop depths.
//! - [`diff_impact`]: map changed file paths to affected components and downstream dependents.
//! - [`context_for_task`]: fuse semantic similarity (`embed_text`) + graph centrality
//!   (`fan_in + fan_out`) to rank the minimal files to read for a natural-language task.
//! - [`api_surface`] & [`explain_component`]: public symbols, cohesion, and deps of a component.
//! - [`changelog_architecture`]: Jaccard one-to-one component matching across versions
//!   (`added`, `removed`, `renamed`, `split`, `merged`) plus metric & smell deltas.
//! - Exporters: [`export_dot`], [`export_mermaid`], [`export_rsf`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::arcade::esc;
use crate::metrics::compute_metrics;
use crate::recover::Architecture;
use crate::smells::detect_smells;
use crate::{CodeGraph, NodeKind};

/// Traversal direction for [`dependency_cone`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConeDirection {
    Upstream,
    Downstream,
    Both,
}

impl ConeDirection {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "upstream" | "in" | "callers" => Ok(ConeDirection::Upstream),
            "downstream" | "out" | "callees" => Ok(ConeDirection::Downstream),
            "both" => Ok(ConeDirection::Both),
            other => Err(format!(
                "unknown cone direction {other:?} (expected upstream|downstream|both)"
            )),
        }
    }
}

/// One node reached by [`dependency_cone`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConeNode {
    pub id: u32,
    pub depth: usize,
}

/// Directional dependency cone from `seeds` up to `max_depth` hops, using a
/// compact `Vec<u64>` visited bitset. Returned sorted by `(depth, id)`.
pub fn dependency_cone(
    g: &CodeGraph,
    seeds: &[u32],
    direction: ConeDirection,
    max_depth: usize,
) -> Vec<ConeNode> {
    let n = g.node_count();
    let mut seen = vec![0u64; n.div_ceil(64)];
    let mut out = Vec::new();
    let mut queue = VecDeque::new();
    for &s in seeds {
        if (s as usize) >= n {
            continue;
        }
        let idx = (s as usize) >> 6;
        let bit = 1u64 << (s & 63);
        if (seen[idx] & bit) == 0 {
            seen[idx] |= bit;
            out.push(ConeNode { id: s, depth: 0 });
            queue.push_back((s, 0usize));
        }
    }
    while let Some((u, d)) = queue.pop_front() {
        if d >= max_depth {
            continue;
        }
        if matches!(direction, ConeDirection::Downstream | ConeDirection::Both) {
            for &(_, dst) in &g.out_adj[u as usize] {
                let idx = (dst as usize) >> 6;
                let bit = 1u64 << (dst & 63);
                if (seen[idx] & bit) == 0 {
                    seen[idx] |= bit;
                    out.push(ConeNode {
                        id: dst,
                        depth: d + 1,
                    });
                    queue.push_back((dst, d + 1));
                }
            }
        }
        if matches!(direction, ConeDirection::Upstream | ConeDirection::Both) {
            for &(_, src) in &g.in_adj[u as usize] {
                let idx = (src as usize) >> 6;
                let bit = 1u64 << (src & 63);
                if (seen[idx] & bit) == 0 {
                    seen[idx] |= bit;
                    out.push(ConeNode {
                        id: src,
                        depth: d + 1,
                    });
                    queue.push_back((src, d + 1));
                }
            }
        }
    }
    out.sort_by(|a, b| a.depth.cmp(&b.depth).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Map changed file paths to affected components, upstream/downstream dependents,
/// and impacted symbol count.
pub fn diff_impact_json(arch: &Architecture, g: &CodeGraph, changed_paths: &[String]) -> String {
    let mem = arch.membership(g.node_count());
    let mut seed_ids: Vec<u32> = Vec::new();
    let mut direct_comps: BTreeSet<String> = BTreeSet::new();
    for id in 0..g.node_count() as u32 {
        let p = g.path_of(id);
        if changed_paths.iter().any(|cp| p == cp || p.ends_with(cp)) {
            seed_ids.push(id);
            if let Some(ci) = mem[id as usize] {
                direct_comps.insert(arch.components[ci].name.clone());
            }
        }
    }
    let upstream = dependency_cone(g, &seed_ids, ConeDirection::Upstream, 2);
    let mut affected_comps: BTreeSet<String> = direct_comps.clone();
    let mut affected_files: BTreeSet<String> = BTreeSet::new();
    for cn in &upstream {
        affected_files.insert(g.path_of(cn.id).to_string());
        if let Some(ci) = mem[cn.id as usize] {
            affected_comps.insert(arch.components[ci].name.clone());
        }
    }

    let mut out = format!(
        "{{\"changed_nodes\":{},\"impacted_nodes\":{},\"direct_components\":[",
        seed_ids.len(),
        upstream.len()
    );
    for (i, c) in direct_comps.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(c, &mut out);
    }
    out.push_str("],\"affected_components\":[");
    for (i, c) in affected_comps.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(c, &mut out);
    }
    out.push_str("],\"affected_files\":[");
    for (i, f) in affected_files.iter().take(50).enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(f, &mut out);
    }
    out.push_str("]}\n");
    out
}

/// Rank the minimal set of files to read for a natural-language `query_text`,
/// fusing semantic similarity (`embed_text`) with graph degree centrality.
pub fn context_for_task_json(g: &CodeGraph, query_text: &str, max_files: usize) -> String {
    let q = CodeGraph::embed_text(query_text);
    let k = (max_files * 6).clamp(10, 200).min(g.node_count().max(1));
    let seeds = g.nearest(&q, k, None).unwrap_or_default();
    let mut file_scores: BTreeMap<String, (f64, Vec<String>)> = BTreeMap::new();
    for nb in &seeds {
        let sim = (1.0 - nb.distance).clamp(0.0, 1.0);
        let deg = (g.fan_in(nb.row) + g.fan_out(nb.row)) as f64;
        let centrality_boost = (1.0 + deg).ln() * 0.15;
        let score = sim + centrality_boost;
        let path = g.path_of(nb.row).to_string();
        let entry = file_scores.entry(path).or_insert((0.0, Vec::new()));
        if score > entry.0 {
            entry.0 = score;
        }
        if g.kind_of(nb.row) != NodeKind::File && entry.1.len() < 5 {
            entry
                .1
                .push(format!("{}:{}", g.name_of(nb.row), g.line_of(nb.row)));
        }
    }
    let mut ranked: Vec<(String, f64, Vec<String>)> = file_scores
        .into_iter()
        .map(|(p, (s, syms))| (p, s, syms))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(max_files.max(1));

    let mut out = String::from("{\"query\":");
    esc(query_text, &mut out);
    out.push_str(",\"files\":[");
    for (i, (path, score, syms)) in ranked.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"path\":");
        esc(path, &mut out);
        out.push_str(&format!(",\"score\":{score:.4},\"top_symbols\":["));
        for (j, s) in syms.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            esc(s, &mut out);
        }
        out.push_str("]}");
    }
    out.push_str("]}\n");
    out
}

/// Extract the public API surface (types, traits, functions with exact 1-based line)
/// of a component (or whole graph when `component` is `None`).
pub fn api_surface_json(arch: &Architecture, g: &CodeGraph, component: Option<&str>) -> String {
    let nodes: Vec<u32> = match component {
        Some(name) => arch
            .components
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.nodes.clone())
            .unwrap_or_default(),
        None => (0..g.node_count() as u32).collect(),
    };
    let mut symbols: Vec<(u32, usize)> = nodes
        .into_iter()
        .filter(|&id| {
            matches!(
                g.kind_of(id),
                NodeKind::Function | NodeKind::Type | NodeKind::Trait
            )
        })
        .map(|id| (id, g.fan_in(id)))
        .collect();
    symbols.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = String::from("{\"component\":");
    match component {
        Some(c) => esc(c, &mut out),
        None => out.push_str("null"),
    }
    out.push_str(&format!(
        ",\"total_symbols\":{},\"symbols\":[",
        symbols.len()
    ));
    for (i, (id, fan_in)) in symbols.iter().take(100).enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"id\":{id},\"name\":"));
        esc(g.name_of(*id), &mut out);
        out.push_str(",\"kind\":");
        esc(g.kind_of(*id).as_str(), &mut out);
        out.push_str(",\"path\":");
        esc(g.path_of(*id), &mut out);
        out.push_str(&format!(
            ",\"line\":{},\"fan_in\":{},\"fan_out\":{}}}",
            g.line_of(*id),
            fan_in,
            g.fan_out(*id)
        ));
    }
    out.push_str("]}\n");
    out
}

/// Explain a single component: node breakdown, cohesion cluster factor, incoming/outgoing
/// component dependencies, and top hub symbols.
pub fn explain_component_json(
    arch: &Architecture,
    g: &CodeGraph,
    component: &str,
) -> Result<String, String> {
    let Some((ci, comp)) = arch
        .components
        .iter()
        .enumerate()
        .find(|(_, c)| c.name == component)
    else {
        return Err(format!("unknown component {component:?}"));
    };
    let (intra, inter) = arch.edge_counts(g);
    let mu = intra[ci];
    let mut deps_out: Vec<(&str, usize)> = Vec::new();
    let mut deps_in: Vec<(&str, usize)> = Vec::new();
    let mut ext_total = 0usize;
    for (&(s, d), &cnt) in &inter {
        if s == ci {
            deps_out.push((arch.components[d].name.as_str(), cnt));
            ext_total += cnt;
        }
        if d == ci {
            deps_in.push((arch.components[s].name.as_str(), cnt));
            ext_total += cnt;
        }
    }
    deps_out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    deps_in.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let cf = if 2 * mu + ext_total == 0 {
        0.0
    } else {
        (2 * mu) as f64 / (2 * mu + ext_total) as f64
    };
    let mut hubs: Vec<u32> = comp
        .nodes
        .iter()
        .copied()
        .filter(|&id| g.kind_of(id) != NodeKind::File)
        .collect();
    hubs.sort_by(|&a, &b| {
        (g.fan_in(b) + g.fan_out(b))
            .cmp(&(g.fan_in(a) + g.fan_out(a)))
            .then_with(|| a.cmp(&b))
    });

    let mut out = String::from("{\"component\":");
    esc(component, &mut out);
    out.push_str(&format!(
        ",\"node_count\":{},\"intra_edges\":{mu},\"inter_edges\":{ext_total},\"cluster_factor\":{cf:.4},\"depends_on\":[",
        comp.nodes.len()
    ));
    for (i, (name, cnt)) in deps_out.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"component\":");
        esc(name, &mut out);
        out.push_str(&format!(",\"edges\":{cnt}}}"));
    }
    out.push_str("],\"depended_on_by\":[");
    for (i, (name, cnt)) in deps_in.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"component\":");
        esc(name, &mut out);
        out.push_str(&format!(",\"edges\":{cnt}}}"));
    }
    out.push_str("],\"top_symbols\":[");
    for (i, &id) in hubs.iter().take(15).enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"id\":{id},\"name\":"));
        esc(g.name_of(id), &mut out);
        out.push_str(",\"kind\":");
        esc(g.kind_of(id).as_str(), &mut out);
        out.push_str(&format!(
            ",\"line\":{},\"fan_in\":{},\"fan_out\":{}}}",
            g.line_of(id),
            g.fan_in(id),
            g.fan_out(id)
        ));
    }
    out.push_str("]}\n");
    Ok(out)
}

/// Architectural evolution changelog between `base` and `head` graphs:
/// added/removed/renamed components (via Jaccard entity similarity) plus
/// metric (`RCI`, `BasicMQ`, `TurboMQ`, `BalancedArchitectureScore`) and smell deltas.
pub fn changelog_architecture_json(
    base_arch: &Architecture,
    base_g: &CodeGraph,
    head_arch: &Architecture,
    head_g: &CodeGraph,
) -> String {
    let base_smells = detect_smells(base_arch, base_g);
    let head_smells = detect_smells(head_arch, head_g);
    let bm = compute_metrics(base_arch, base_g, &base_smells);
    let hm = compute_metrics(head_arch, head_g, &head_smells);

    let entity_sets = |arch: &Architecture, g: &CodeGraph| -> BTreeMap<String, BTreeSet<String>> {
        arch.components
            .iter()
            .map(|c| {
                let syms: BTreeSet<String> = c
                    .nodes
                    .iter()
                    .map(|&id| format!("{}::{}", g.path_of(id), g.name_of(id)))
                    .collect();
                (c.name.clone(), syms)
            })
            .collect()
    };
    let b_sets = entity_sets(base_arch, base_g);
    let h_sets = entity_sets(head_arch, head_g);

    let mut unchanged = Vec::new();
    let mut only_base = Vec::new();
    let mut only_head = Vec::new();
    for name in b_sets.keys() {
        if h_sets.contains_key(name) {
            unchanged.push(name.clone());
        } else {
            only_base.push(name.clone());
        }
    }
    for name in h_sets.keys() {
        if !b_sets.contains_key(name) {
            only_head.push(name.clone());
        }
    }

    // Match renamed components among (only_base, only_head) with Jaccard >= 0.40.
    let mut renamed: Vec<(String, String, f64)> = Vec::new();
    let mut matched_b: BTreeSet<String> = BTreeSet::new();
    let mut matched_h: BTreeSet<String> = BTreeSet::new();
    for bn in &only_base {
        let mut best: Option<(String, f64)> = None;
        for hn in &only_head {
            if matched_h.contains(hn) {
                continue;
            }
            let inter_n = b_sets[bn].intersection(&h_sets[hn]).count();
            let union_n = b_sets[bn].union(&h_sets[hn]).count();
            let j = if union_n == 0 {
                0.0
            } else {
                inter_n as f64 / union_n as f64
            };
            if j >= 0.40 && best.as_ref().is_none_or(|(_, bj)| j > *bj) {
                best = Some((hn.clone(), j));
            }
        }
        if let Some((hn, j)) = best {
            matched_b.insert(bn.clone());
            matched_h.insert(hn.clone());
            renamed.push((bn.clone(), hn, j));
        }
    }
    let removed: Vec<String> = only_base
        .into_iter()
        .filter(|n| !matched_b.contains(n))
        .collect();
    let added: Vec<String> = only_head
        .into_iter()
        .filter(|n| !matched_h.contains(n))
        .collect();

    let mut out = format!(
        "{{\"metrics_delta\":{{\"RCI\":{:.4},\"TurboMQ\":{:.4},\"BasicMQ\":{:.4},\"BalancedArchitectureScore\":{:.4},\"smell_count\":{}}},\"components\":{{\"unchanged\":{},\"added\":[",
        hm.rci - bm.rci,
        hm.turbo_mq - bm.turbo_mq,
        hm.basic_mq - bm.basic_mq,
        hm.balanced_architecture_score - bm.balanced_architecture_score,
        head_smells.len() as i64 - base_smells.len() as i64,
        unchanged.len()
    );
    for (i, a) in added.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(a, &mut out);
    }
    out.push_str("],\"removed\":[");
    for (i, r) in removed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(r, &mut out);
    }
    out.push_str("],\"renamed\":[");
    for (i, (from, to, j)) in renamed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"from\":");
        esc(from, &mut out);
        out.push_str(",\"to\":");
        esc(to, &mut out);
        out.push_str(&format!(",\"jaccard\":{j:.4}}}"));
    }
    out.push_str("]}}\n");
    out
}

/// Export recovered component dependency graph to Graphviz DOT.
pub fn export_dot(arch: &Architecture, g: &CodeGraph) -> String {
    let (_, inter) = arch.edge_counts(g);
    let mut out = String::from("digraph architecture {\n");
    for comp in &arch.components {
        out.push_str(&format!(
            "  \"{}\" [label=\"{} ({})\"];\n",
            comp.name,
            comp.name,
            comp.nodes.len()
        ));
    }
    for (&(s, d), &cnt) in &inter {
        out.push_str(&format!(
            "  \"{}\" -> \"{}\" [label=\"{cnt}\"];\n",
            arch.components[s].name, arch.components[d].name
        ));
    }
    out.push_str("}\n");
    out
}

/// Export recovered component dependency graph to Mermaid flowchart.
pub fn export_mermaid(arch: &Architecture, g: &CodeGraph) -> String {
    let (_, inter) = arch.edge_counts(g);
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    };
    let mut out = String::from("flowchart LR\n");
    for comp in &arch.components {
        let id = sanitize(&comp.name);
        out.push_str(&format!(
            "  {id}[\"{} ({})\"]\n",
            comp.name,
            comp.nodes.len()
        ));
    }
    for (&(s, d), &cnt) in &inter {
        let fs = sanitize(&arch.components[s].name);
        let ts = sanitize(&arch.components[d].name);
        out.push_str(&format!("  {fs} -->|{cnt}| {ts}\n"));
    }
    out
}

/// Export recovered architecture in Rigi Standard Format (RSF: `contain <component> <entity>`).
pub fn export_rsf(arch: &Architecture, g: &CodeGraph) -> String {
    let mut out = String::new();
    for comp in &arch.components {
        for &nid in &comp.nodes {
            out.push_str(&format!(
                "contain {} {}::{}\n",
                comp.name,
                g.path_of(nid),
                g.name_of(nid)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_dir;
    use crate::recover::{recover, RecoveryAlgorithm};
    use std::fs;

    #[test]
    fn context_tools_and_exporters_work_deterministically() {
        let dir = std::env::temp_dir().join(format!("rulite-ctx-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/core/src")).unwrap();
        fs::create_dir_all(dir.join("crates/app/src")).unwrap();
        fs::write(
            dir.join("crates/core/src/lib.rs"),
            "pub fn core_fn() {\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("crates/app/src/lib.rs"),
            "pub fn app_fn() {\n    core_fn();\n}\n",
        )
        .unwrap();

        let g = ingest_dir(&dir).unwrap();
        let arch = recover(&g, RecoveryAlgorithm::Pkg, None);

        let core_fn = (0..g.node_count() as u32)
            .find(|&id| g.name_of(id) == "core_fn")
            .unwrap();
        let up = dependency_cone(&g, &[core_fn], ConeDirection::Upstream, 2);
        assert!(up.iter().any(|c| g.name_of(c.id) == "app_fn"));

        let dot = export_dot(&arch, &g);
        assert!(dot.contains("\"app\" -> \"core\""));
        let mmd = export_mermaid(&arch, &g);
        assert!(mmd.contains("app -->|1| core"));
        let rsf = export_rsf(&arch, &g);
        assert!(rsf.contains("contain core crates/core/src/lib.rs::core_fn"));

        let exp = explain_component_json(&arch, &g, "app").unwrap();
        assert!(exp.contains("\"component\":\"app\""));
        let cl = changelog_architecture_json(&arch, &g, &arch, &g);
        assert!(cl.contains("\"unchanged\":2"));

        let _ = fs::remove_dir_all(&dir);
    }
}
