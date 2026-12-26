//! Architectural smell detection for `rulite-codegraph` (issue #237, Phase B).
//!
//! Pure-Rust, zero-unsafe, deterministic port of ARCADE Agent's architectural
//! smell detectors:
//! 1. **Dependency Cycle (BDC)**: component-level Kosaraju SCCs (`size >= 2`).
//! 2. **Concern Overload (BCO)**: oversized component with low internal cohesion.
//! 3. **Scattered Parasitic Functionality (SPF)**: concern token/stem spread
//!    across `>= 4` components with cross-component coupling.
//! 4. **Link / Upstream Overload (BUO)**: hub component with excessive afferent
//!    or total external fan concentration.
//! 5. **Unused Interface**: `NodeKind::Trait` with zero incoming cross-file edges.

use std::collections::{BTreeMap, BTreeSet};

use crate::arcade::scc_components;
use crate::recover::Architecture;
use crate::{tokenize, CodeGraph, NodeKind};

pub use crate::error_hygiene::{
    rule_catalog, scan_dir_error_hygiene, scan_dir_with_config, scan_files_error_hygiene,
    scan_files_with_config, scan_source_error_hygiene, scan_source_with_config, GateBypass,
    HygieneFinding, HygieneReport, HygieneRuleKind, RuleCategory, RuleDescriptor,
    StaticCheckConfig,
};
pub use crate::perf_rules::{attach_graph_context, scan_source_perf, sort_perf_findings_by_impact};

/// ARCADE architectural smell categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SmellKind {
    DependencyCycle,
    ConcernOverload,
    ScatteredFunctionality,
    LinkOverload,
    UnusedInterface,
}

impl SmellKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SmellKind::DependencyCycle => "Dependency Cycle",
            SmellKind::ConcernOverload => "Concern Overload",
            SmellKind::ScatteredFunctionality => "Scattered Parasitic Functionality",
            SmellKind::LinkOverload => "Link/Upstream Overload",
            SmellKind::UnusedInterface => "Unused Interface",
        }
    }
}

/// Smell severity matching `arcade-agent` (`high` = 1.0, `medium` = 0.6, `low` = 0.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    High,
    Medium,
    Low,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
        }
    }

    pub fn weight(self) -> f64 {
        match self {
            Severity::High => 1.0,
            Severity::Medium => 0.6,
            Severity::Low => 0.3,
        }
    }
}

/// One detected architectural smell instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmellInstance {
    pub kind: SmellKind,
    pub severity: Severity,
    pub affected_components: Vec<String>,
    pub description: String,
    pub suggestion: String,
}

/// Detect all architectural smells in `(arch, g)` deterministically.
pub fn detect_smells(arch: &Architecture, g: &CodeGraph) -> Vec<SmellInstance> {
    let k = arch.components.len();
    if k == 0 {
        return Vec::new();
    }
    let mut smells: Vec<SmellInstance> = Vec::new();
    let (intra, inter) = arch.edge_counts(g);

    // 1. Dependency Cycles (BDC): component-level SCCs via flat CSR Kosaraju.
    let comp_edges: Vec<(u32, u32)> = inter
        .keys()
        .map(|&(src, dst)| (src as u32, dst as u32))
        .collect();
    let (cycles, _) = scc_components(k, &comp_edges);
    for comp_ids in cycles {
        let mut names: Vec<String> = comp_ids
            .iter()
            .map(|&ci| arch.components[ci as usize].name.clone())
            .collect();
        names.sort();
        let severity = if names.len() >= 5 {
            Severity::High
        } else if names.len() >= 3 {
            Severity::Medium
        } else {
            Severity::Low
        };
        let joined = names.join(" <-> ");
        smells.push(SmellInstance {
            kind: SmellKind::DependencyCycle,
            severity,
            affected_components: names.clone(),
            description: format!(
                "Circular dependency among {} components: {joined}",
                names.len()
            ),
            suggestion: "Break the cycle by extracting a shared interface/abstraction and inverting one dependency (DIP).".to_string(),
        });
    }

    // 2. Concern Overload (BCO): large component with low internal cohesion.
    let mut sizes: Vec<usize> = arch.components.iter().map(|c| c.nodes.len()).collect();
    sizes.sort_unstable();
    let median_size = sizes[sizes.len() / 2];
    let size_threshold = (median_size * 2).max(20);
    for (ci, comp) in arch.components.iter().enumerate() {
        let n = comp.nodes.len();
        if n < size_threshold {
            continue;
        }
        let ext: usize = inter
            .iter()
            .filter(|&(&(s, d), _)| s == ci || d == ci)
            .map(|(_, &c)| c)
            .sum();
        let mu = intra[ci];
        let denom = 2 * mu + ext;
        let cohesion = if denom == 0 {
            0.0
        } else {
            (2 * mu) as f64 / denom as f64
        };
        if cohesion < 0.35 && ext > 0 {
            let severity = if n >= size_threshold * 2 || cohesion < 0.15 {
                Severity::High
            } else {
                Severity::Medium
            };
            smells.push(SmellInstance {
                kind: SmellKind::ConcernOverload,
                severity,
                affected_components: vec![comp.name.clone()],
                description: format!(
                    "Component '{}' has {} nodes (median {}) with low cluster cohesion ({:.2}, {} intra / {} inter edges).",
                    comp.name, n, median_size, cohesion, mu, ext
                ),
                suggestion: "Split distinct responsibilities into cohesive sub-components with narrow boundaries.".to_string(),
            });
        }
    }

    // 3. Link / Upstream Overload (BUO): component depended on by >= 50% of peers
    //    (or extreme fan concentration when k >= 4).
    if k >= 4 {
        let others = (k - 1) as f64;
        let mut fan_in = vec![0usize; k];
        let mut fan_out = vec![0usize; k];
        for &(s, d) in inter.keys() {
            fan_out[s] += 1;
            fan_in[d] += 1;
        }
        for (ci, comp) in arch.components.iter().enumerate() {
            let in_ratio = fan_in[ci] as f64 / others;
            let out_ratio = fan_out[ci] as f64 / others;
            if in_ratio >= 0.50 || out_ratio >= 0.65 {
                let severity = if in_ratio >= 0.75 || out_ratio >= 0.80 {
                    Severity::High
                } else {
                    Severity::Medium
                };
                smells.push(SmellInstance {
                    kind: SmellKind::LinkOverload,
                    severity,
                    affected_components: vec![comp.name.clone()],
                    description: format!(
                        "Component '{}' has high link concentration (fan_in={}/{} [{:.0}%], fan_out={}/{} [{:.0}%]).",
                        comp.name,
                        fan_in[ci],
                        k - 1,
                        in_ratio * 100.0,
                        fan_out[ci],
                        k - 1,
                        out_ratio * 100.0,
                    ),
                    suggestion: "Segregate fat interfaces and introduce facades or narrower domain contracts (ISP).".to_string(),
                });
            }
        }
    }

    // 4. Scattered Parasitic Functionality (SPF): non-generic domain concern token
    //    appearing in functions/types across >= 4 coupled components.
    const GENERIC_TOKENS: &[&str] = &[
        "new", "get", "set", "run", "build", "init", "from", "into", "test", "tests", "lib", "mod",
        "main", "src", "core", "util", "utils", "helper", "helpers", "error", "result", "config",
        "data", "item", "node", "type", "name", "path", "read", "write", "load", "save", "len",
        "push", "pop", "fmt", "str", "json", "parse", "check", "value", "values", "index", "count",
        "empty", "match", "matches", "exact", "default", "clone", "slice", "bytes", "string",
        "option", "assert", "expect", "unwrap", "inner", "other", "first", "second", "start",
        "finish", "clear", "insert", "remove", "contains", "append", "extend", "split", "merge",
        "apply", "handle", "state", "entry", "entries", "field", "fields", "input", "output",
        "inputs", "outputs", "valid", "invalid", "bench", "fixture", "sample", "dummy", "basic",
        "simple", "common", "shared",
    ];
    if k >= 4 {
        let mut token_comps: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        for (ci, comp) in arch.components.iter().enumerate() {
            for &nid in &comp.nodes {
                if matches!(g.kind_of(nid), NodeKind::Function | NodeKind::Type) {
                    for tok in tokenize(g.name_of(nid)) {
                        if tok.len() >= 5 && !GENERIC_TOKENS.contains(&tok.as_str()) {
                            token_comps.entry(tok).or_default().insert(ci);
                        }
                    }
                }
            }
        }
        let scatter_min = 4usize.max((k * 40).div_ceil(100));
        let mut scattered: Vec<(String, Vec<usize>)> = token_comps
            .into_iter()
            .filter_map(|(tok, set)| {
                if set.len() >= scatter_min {
                    // Require at least one cross-component edge among those components.
                    let coupled = set
                        .iter()
                        .any(|&a| set.iter().any(|&b| a != b && inter.contains_key(&(a, b))));
                    if coupled {
                        return Some((tok, set.into_iter().collect()));
                    }
                }
                None
            })
            .collect();
        scattered.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        for (tok, cids) in scattered.into_iter().take(5) {
            let names: Vec<String> = cids
                .iter()
                .map(|&ci| arch.components[ci].name.clone())
                .collect();
            let severity = if names.len() * 2 >= k {
                Severity::Medium
            } else {
                Severity::Low
            };
            smells.push(SmellInstance {
                kind: SmellKind::ScatteredFunctionality,
                severity,
                affected_components: names.clone(),
                description: format!(
                    "Concern '{tok}' is scattered across {} coupled components ({}).",
                    names.len(),
                    names.join(", ")
                ),
                suggestion: "Consolidate cross-cutting concern logic behind a single dedicated module or service.".to_string(),
            });
        }
    }

    // 5. Unused Interface: Trait nodes with zero incoming cross-file references.
    let mem = arch.membership(g.node_count());
    let mut unused_by_comp: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for nid in 0..g.node_count() as u32 {
        if g.kind_of(nid) != NodeKind::Trait {
            continue;
        }
        let my_path = g.nodes[nid as usize].path;
        let has_external_ref = g.in_adj.get(nid as usize).is_some_and(|adj| {
            adj.iter()
                .any(|&(_, src)| g.nodes[src as usize].path != my_path)
        });
        if !has_external_ref {
            if let Some(ci) = mem[nid as usize] {
                unused_by_comp
                    .entry(ci)
                    .or_default()
                    .push(g.name_of(nid).to_string());
            }
        }
    }
    for (ci, mut traits) in unused_by_comp {
        traits.sort();
        traits.dedup();
        if traits.len() >= 3 {
            smells.push(SmellInstance {
                kind: SmellKind::UnusedInterface,
                severity: Severity::Low,
                affected_components: vec![arch.components[ci].name.clone()],
                description: format!(
                    "Component '{}' defines {} traits/interfaces with no cross-file references ({}).",
                    arch.components[ci].name,
                    traits.len(),
                    traits.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
                ),
                suggestion: "Remove dead abstractions or keep them private to their defining module.".to_string(),
            });
        }
    }

    smells.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.affected_components.cmp(&b.affected_components))
            .then_with(|| a.description.cmp(&b.description))
    });
    smells
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_dir;
    use crate::recover::{recover, RecoveryAlgorithm};
    use std::fs;

    #[test]
    fn detects_dependency_cycle_between_components() {
        let dir = std::env::temp_dir().join(format!("rulite-smells-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/mod_a/src")).unwrap();
        fs::create_dir_all(dir.join("crates/mod_b/src")).unwrap();
        fs::write(
            dir.join("crates/mod_a/src/lib.rs"),
            "pub fn from_a() {\n    from_b();\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("crates/mod_b/src/lib.rs"),
            "pub fn from_b() {\n    from_a();\n}\n",
        )
        .unwrap();

        let g = ingest_dir(&dir).unwrap();
        let arch = recover(&g, RecoveryAlgorithm::Pkg, None);
        let smells = detect_smells(&arch, &g);
        assert!(
            smells.iter().any(|s| s.kind == SmellKind::DependencyCycle
                && s.affected_components == vec!["mod_a", "mod_b"]),
            "expected DependencyCycle between mod_a and mod_b, got {smells:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
