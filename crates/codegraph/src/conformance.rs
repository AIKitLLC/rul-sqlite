//! Architecture spec conformance & pre-edit guardrails (issue #237, Phase D).
//!
//! Pure-Rust, zero-unsafe, deterministic port of ARCADE Agent's guardrail tools:
//! - [`init_spec`]: scaffold an `ArchSpec` (`layered`, `hexagonal`, `clean`, `mvc`)
//!   from a recovered [`Architecture`].
//! - [`propose_placement`]: before writing code, recommend which component new code
//!   belongs in given its target dependencies.
//! - [`preview_impact`]: before adding an import/edge `from -> to`, check whether
//!   it is allowed by the spec and whether it introduces a new component cycle.
//! - [`check_architecture`]: validate `(arch, g)` against an [`ArchSpec`] and return
//!   `PASS | WARN | FAIL` with concrete violations.
//! - [`remediate`]: produce ranked concrete remediation steps restoring conformance.

use std::collections::{BTreeMap, BTreeSet};

use crate::arcade::{esc, scc_components};
use crate::metrics::compute_metrics;
use crate::recover::Architecture;
use crate::smells::detect_smells;
use crate::CodeGraph;

/// Supported starter architectural styles (matching `arcade-agent` `init_spec`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchStyle {
    Layered,
    Hexagonal,
    Clean,
    Mvc,
}

impl ArchStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            ArchStyle::Layered => "layered",
            ArchStyle::Hexagonal => "hexagonal",
            ArchStyle::Clean => "clean",
            ArchStyle::Mvc => "mvc",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "layered" => Ok(ArchStyle::Layered),
            "hexagonal" => Ok(ArchStyle::Hexagonal),
            "clean" => Ok(ArchStyle::Clean),
            "mvc" => Ok(ArchStyle::Mvc),
            other => Err(format!(
                "unknown arch style {other:?} (expected layered|hexagonal|clean|mvc)"
            )),
        }
    }
}

/// Declarative architectural specification (`architecture.spec.json` model).
#[derive(Clone, Debug, PartialEq)]
pub struct ArchSpec {
    pub style: ArchStyle,
    /// Allowed directed component edges `(from, to)`.
    pub allowed_deps: BTreeSet<(String, String)>,
    /// Explicitly forbidden directed component edges `(from, to)`.
    pub forbidden_deps: BTreeSet<(String, String)>,
    /// Maximum allowed component-level dependency cycles (default 0).
    pub max_cycles: usize,
    /// Minimum acceptable `BalancedArchitectureScore` (default 0.50).
    pub min_balanced_score: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    pub rule: String,
    pub severity: String,
    pub from: String,
    pub to: Option<String>,
    pub message: String,
    pub fix: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CheckResult {
    pub status: CheckStatus,
    pub balanced_score: f64,
    pub cycle_count: usize,
    pub violations: Vec<Violation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImpactPreview {
    pub allowed: bool,
    pub creates_cycle: bool,
    pub cycle_path: Vec<String>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacementProposal {
    pub recommended_component: String,
    pub score: f64,
    pub allowed_dependencies: Vec<String>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemediationItem {
    pub priority: usize,
    pub action: String,
    pub target: String,
    pub rationale: String,
}

/// Infer a starter [`ArchSpec`] from the observed acyclic backbone of `(arch, g)`
/// and the chosen architectural style.
pub fn init_spec(arch: &Architecture, g: &CodeGraph, style: ArchStyle) -> ArchSpec {
    let (_, inter) = arch.edge_counts(g);
    let mut allowed_deps: BTreeSet<(String, String)> = BTreeSet::new();
    let mut forbidden_deps: BTreeSet<(String, String)> = BTreeSet::new();

    // Rank components by instability (efferent / (afferent + efferent)) so higher
    // layers (more efferent) may depend on lower/stable layers (more afferent).
    let k = arch.components.len();
    let mut aff = vec![0usize; k];
    let mut eff = vec![0usize; k];
    for (&(s, d), &cnt) in &inter {
        eff[s] += cnt;
        aff[d] += cnt;
    }
    let instability: Vec<f64> = (0..k)
        .map(|i| {
            let t = aff[i] + eff[i];
            if t == 0 {
                0.5
            } else {
                eff[i] as f64 / t as f64
            }
        })
        .collect();

    for &(s, d) in inter.keys() {
        let from = arch.components[s].name.clone();
        let to = arch.components[d].name.clone();
        // If bidirectional, keep the higher-instability -> lower-instability direction
        // as allowed and mark the reverse as forbidden to enforce acyclic layering.
        if inter.contains_key(&(d, s)) && instability[s] < instability[d] {
            forbidden_deps.insert((from, to));
        } else {
            allowed_deps.insert((from, to));
        }
    }

    // Style-specific baseline guardrails (e.g. domain/core must not depend on presentation/ui/cli).
    let low_layer_hints: &[&str] = match style {
        ArchStyle::Layered => &["core", "common", "frames", "columns", "kernels", "domain"],
        ArchStyle::Hexagonal => &["domain", "core", "ports"],
        ArchStyle::Clean => &["entities", "domain", "usecases", "core"],
        ArchStyle::Mvc => &["model", "models", "domain", "core"],
    };
    let high_layer_hints: &[&str] = match style {
        ArchStyle::Layered => &["app", "api", "ui", "cli", "bench", "presentation", "mcp"],
        ArchStyle::Hexagonal => &["adapters", "infra", "api", "cli", "mcp"],
        ArchStyle::Clean => &["frameworks", "drivers", "web", "cli", "presentation"],
        ArchStyle::Mvc => &["view", "views", "controller", "controllers", "api"],
    };
    for low in &arch.components {
        let ln = low.name.to_ascii_lowercase();
        if low_layer_hints.iter().any(|h| ln.contains(h)) {
            for high in &arch.components {
                if low.name == high.name {
                    continue;
                }
                let hn = high.name.to_ascii_lowercase();
                if high_layer_hints.iter().any(|h| hn.contains(h)) {
                    let pair = (low.name.clone(), high.name.clone());
                    allowed_deps.remove(&pair);
                    forbidden_deps.insert(pair);
                }
            }
        }
    }

    ArchSpec {
        style,
        allowed_deps,
        forbidden_deps,
        max_cycles: 0,
        min_balanced_score: 0.50,
    }
}

/// Preview whether adding a dependency `from_comp -> to_comp` violates `spec`
/// or creates a new component-level dependency cycle.
pub fn preview_impact(
    spec: &ArchSpec,
    arch: &Architecture,
    g: &CodeGraph,
    from_comp: &str,
    to_comp: &str,
) -> ImpactPreview {
    if from_comp == to_comp {
        return ImpactPreview {
            allowed: true,
            creates_cycle: false,
            cycle_path: Vec::new(),
            reason: "intra-component dependency is always allowed".to_string(),
        };
    }

    let comp_idx: BTreeMap<&str, usize> = arch
        .components
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.as_str(), i))
        .collect();
    let (Some(&fi), Some(&ti)) = (comp_idx.get(from_comp), comp_idx.get(to_comp)) else {
        return ImpactPreview {
            allowed: false,
            creates_cycle: false,
            cycle_path: Vec::new(),
            reason: format!("unknown component(s): {from_comp:?} -> {to_comp:?}"),
        };
    };

    let forbidden = spec
        .forbidden_deps
        .contains(&(from_comp.to_string(), to_comp.to_string()));

    // Check if `to_comp` can already reach `from_comp` in the component graph (BFS).
    let deps = arch.component_dependencies(g);
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); arch.components.len()];
    for (s, d) in deps {
        adj[s].push(d);
    }
    let mut parent: Vec<Option<usize>> = vec![None; arch.components.len()];
    let mut visited = vec![false; arch.components.len()];
    let mut queue = std::collections::VecDeque::new();
    visited[ti] = true;
    queue.push_back(ti);
    let mut creates_cycle = false;
    while let Some(u) = queue.pop_front() {
        if u == fi {
            creates_cycle = true;
            break;
        }
        for &v in &adj[u] {
            if !visited[v] {
                visited[v] = true;
                parent[v] = Some(u);
                queue.push_back(v);
            }
        }
    }
    let mut cycle_path = Vec::new();
    if creates_cycle {
        let mut cur = fi;
        cycle_path.push(arch.components[cur].name.clone());
        while let Some(p) = parent[cur] {
            cycle_path.push(arch.components[p].name.clone());
            cur = p;
        }
        cycle_path.reverse();
        cycle_path.push(from_comp.to_string());
    }

    let allowed = !forbidden && (!creates_cycle || spec.max_cycles > 0);
    let reason = if forbidden {
        format!(
            "forbidden by {} architecture spec: {from_comp} -> {to_comp}",
            spec.style.as_str()
        )
    } else if creates_cycle {
        format!(
            "introduces component dependency cycle: {}",
            cycle_path.join(" -> ")
        )
    } else {
        format!(
            "dependency {from_comp} -> {to_comp} conforms to {} spec and preserves acyclicity",
            spec.style.as_str()
        )
    };

    ImpactPreview {
        allowed,
        creates_cycle,
        cycle_path,
        reason,
    }
}

/// Recommend which existing component new code depending on `target_deps`
/// (component or symbol names) should be placed in.
pub fn propose_placement(
    spec: &ArchSpec,
    arch: &Architecture,
    g: &CodeGraph,
    target_deps: &[String],
) -> PlacementProposal {
    if arch.components.is_empty() {
        return PlacementProposal {
            recommended_component: "root".to_string(),
            score: 0.0,
            allowed_dependencies: Vec::new(),
            reason: "empty architecture".to_string(),
        };
    }

    // Resolve any symbol names in `target_deps` to their owning component names.
    let comp_names: BTreeSet<&str> = arch.components.iter().map(|c| c.name.as_str()).collect();
    let mem = arch.membership(g.node_count());
    let mut target_comps: BTreeSet<String> = BTreeSet::new();
    for dep in target_deps {
        if comp_names.contains(dep.as_str()) {
            target_comps.insert(dep.clone());
        } else if let Some(code) = g.name_dict.code(dep) {
            for (nid, node) in g.nodes.iter().enumerate() {
                if node.name == code {
                    if let Some(ci) = mem[nid] {
                        target_comps.insert(arch.components[ci].name.clone());
                    }
                }
            }
        }
    }

    let (_, inter) = arch.edge_counts(g);
    let mut best_name = arch.components[0].name.clone();
    let mut best_score = f64::NEG_INFINITY;
    let mut best_allowed = Vec::new();
    for (ci, comp) in arch.components.iter().enumerate() {
        let mut score = 0.0f64;
        let mut violations = 0usize;
        for tc in &target_comps {
            if tc == &comp.name {
                score += 2.0; // co-locating with primary dependency avoids cross-component coupling
            } else {
                let impact = preview_impact(spec, arch, g, &comp.name, tc);
                if impact.allowed {
                    score += 1.0;
                    if let Some(tci) = arch.components.iter().position(|c| c.name == *tc) {
                        if inter.contains_key(&(ci, tci)) {
                            score += 0.5;
                        }
                    }
                } else {
                    violations += 1;
                    score -= 3.0;
                }
            }
        }
        // Slight preference against bloating the largest component.
        score -= (comp.nodes.len() as f64) * 1e-4;
        if score > best_score {
            best_score = score;
            best_name = comp.name.clone();
            best_allowed = spec
                .allowed_deps
                .iter()
                .filter(|(f, _)| f == &comp.name)
                .map(|(_, t)| t.clone())
                .collect();
            let _ = violations;
        }
    }

    PlacementProposal {
        recommended_component: best_name.clone(),
        score: (best_score * 1000.0).round() / 1000.0,
        allowed_dependencies: best_allowed,
        reason: format!(
            "best affinity and spec conformance for targets [{}]",
            target_comps.into_iter().collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Validate `(arch, g)` against `spec` and return `PASS | WARN | FAIL` with violations.
pub fn check_architecture(spec: &ArchSpec, arch: &Architecture, g: &CodeGraph) -> CheckResult {
    let smells = detect_smells(arch, g);
    let metrics = compute_metrics(arch, g, &smells);
    let (_, inter) = arch.edge_counts(g);
    let mut violations = Vec::new();

    for (&(s, d), &cnt) in &inter {
        let from = &arch.components[s].name;
        let to = &arch.components[d].name;
        if spec.forbidden_deps.contains(&(from.clone(), to.clone())) {
            violations.push(Violation {
                rule: "forbidden_dependency".to_string(),
                severity: "high".to_string(),
                from: from.clone(),
                to: Some(to.clone()),
                message: format!("Forbidden dependency {from} -> {to} ({cnt} edges)"),
                fix: format!(
                    "Remove or invert dependency {from} -> {to} via a trait/interface in {to}."
                ),
            });
        }
    }

    let comp_edges: Vec<(u32, u32)> = inter.keys().map(|&(s, d)| (s as u32, d as u32)).collect();
    let (cycles, _) = scc_components(arch.components.len(), &comp_edges);
    if cycles.len() > spec.max_cycles {
        for cyc in &cycles {
            let names: Vec<String> = cyc
                .iter()
                .map(|&i| arch.components[i as usize].name.clone())
                .collect();
            violations.push(Violation {
                rule: "acyclic_dependencies".to_string(),
                severity: "high".to_string(),
                from: names[0].clone(),
                to: names.get(1).cloned(),
                message: format!("Component cycle detected: {}", names.join(" <-> ")),
                fix: "Extract shared contracts into a leaf component to break the cycle."
                    .to_string(),
            });
        }
    }

    if metrics.balanced_architecture_score < spec.min_balanced_score {
        violations.push(Violation {
            rule: "min_balanced_score".to_string(),
            severity: "medium".to_string(),
            from: "architecture".to_string(),
            to: None,
            message: format!(
                "BalancedArchitectureScore {:.4} is below threshold {:.4}",
                metrics.balanced_architecture_score, spec.min_balanced_score
            ),
            fix: format!(
                "Address weakest driver '{}' ({:.4}).",
                metrics
                    .risks
                    .first()
                    .map(|r| r.name.as_str())
                    .unwrap_or("unknown"),
                metrics.risks.first().map(|r| r.value).unwrap_or(0.0)
            ),
        });
    }

    let has_high = violations.iter().any(|v| v.severity == "high");
    let status = if has_high {
        CheckStatus::Fail
    } else if !violations.is_empty() {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };

    CheckResult {
        status,
        balanced_score: metrics.balanced_architecture_score,
        cycle_count: cycles.len(),
        violations,
    }
}

/// Produce ranked remediation steps restoring architecture conformance.
pub fn remediate(spec: &ArchSpec, arch: &Architecture, g: &CodeGraph) -> Vec<RemediationItem> {
    let check = check_architecture(spec, arch, g);
    let mut items = Vec::new();
    for (idx, v) in check.violations.into_iter().enumerate() {
        let target = match v.to {
            Some(ref t) => format!("{} -> {}", v.from, t),
            None => v.from.clone(),
        };
        items.push(RemediationItem {
            priority: idx + 1,
            action: v.fix,
            target,
            rationale: format!("[{}] {}", v.rule, v.message),
        });
    }
    items
}

impl ArchSpec {
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"style\":");
        esc(self.style.as_str(), &mut out);
        out.push_str(&format!(
            ",\"max_cycles\":{},\"min_balanced_score\":{:.4},\"allowed_deps\":[",
            self.max_cycles, self.min_balanced_score
        ));
        for (i, (f, t)) in self.allowed_deps.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"from\":");
            esc(f, &mut out);
            out.push_str(",\"to\":");
            esc(t, &mut out);
            out.push('}');
        }
        out.push_str("],\"forbidden_deps\":[");
        for (i, (f, t)) in self.forbidden_deps.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"from\":");
            esc(f, &mut out);
            out.push_str(",\"to\":");
            esc(t, &mut out);
            out.push('}');
        }
        out.push_str("]}\n");
        out
    }
}

impl CheckResult {
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"status\":");
        esc(self.status.as_str(), &mut out);
        out.push_str(&format!(
            ",\"balanced_score\":{:.4},\"cycle_count\":{},\"violation_count\":{},\"violations\":[",
            self.balanced_score,
            self.cycle_count,
            self.violations.len()
        ));
        for (i, v) in self.violations.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"rule\":");
            esc(&v.rule, &mut out);
            out.push_str(",\"severity\":");
            esc(&v.severity, &mut out);
            out.push_str(",\"from\":");
            esc(&v.from, &mut out);
            out.push_str(",\"to\":");
            match &v.to {
                Some(t) => esc(t, &mut out),
                None => out.push_str("null"),
            }
            out.push_str(",\"message\":");
            esc(&v.message, &mut out);
            out.push_str(",\"fix\":");
            esc(&v.fix, &mut out);
            out.push('}');
        }
        out.push_str("]}\n");
        out
    }
}

impl ImpactPreview {
    pub fn to_json(&self) -> String {
        let mut out = format!(
            "{{\"allowed\":{},\"creates_cycle\":{},\"cycle_path\":[",
            self.allowed, self.creates_cycle
        );
        for (i, c) in self.cycle_path.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            esc(c, &mut out);
        }
        out.push_str("],\"reason\":");
        esc(&self.reason, &mut out);
        out.push_str("}\n");
        out
    }
}

impl PlacementProposal {
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"recommended_component\":");
        esc(&self.recommended_component, &mut out);
        out.push_str(&format!(
            ",\"score\":{:.3},\"allowed_dependencies\":[",
            self.score
        ));
        for (i, d) in self.allowed_dependencies.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            esc(d, &mut out);
        }
        out.push_str("],\"reason\":");
        esc(&self.reason, &mut out);
        out.push_str("}\n");
        out
    }
}

pub fn remediations_to_json(items: &[RemediationItem]) -> String {
    let mut out = String::from("{\"remediations\":[");
    for (i, r) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"priority\":{},\"action\":", r.priority));
        esc(&r.action, &mut out);
        out.push_str(",\"target\":");
        esc(&r.target, &mut out);
        out.push_str(",\"rationale\":");
        esc(&r.rationale, &mut out);
        out.push('}');
    }
    out.push_str("]}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_dir;
    use crate::recover::{recover, RecoveryAlgorithm};
    use std::fs;

    #[test]
    fn guardrails_detect_cycle_preview_and_propose_placement() {
        let dir = std::env::temp_dir().join(format!("rulite-guard-test-{}", std::process::id()));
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
        let spec = init_spec(&arch, &g, ArchStyle::Layered);

        let check = check_architecture(&spec, &arch, &g);
        assert_eq!(check.cycle_count, 0);
        assert_ne!(check.status, CheckStatus::Fail);

        // Adding core -> app must be rejected as both forbidden and cycle-creating!
        let impact = preview_impact(&spec, &arch, &g, "core", "app");
        assert!(!impact.allowed);
        assert!(impact.creates_cycle);

        let prop = propose_placement(&spec, &arch, &g, &["core_fn".to_string()]);
        assert_eq!(prop.recommended_component, "core");

        let _ = fs::remove_dir_all(&dir);
    }
}
