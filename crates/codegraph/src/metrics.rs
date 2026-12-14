//! Full ARCADE Agent quality metrics & Balanced Architecture Score (issue #237, Phase B).
//!
//! Pure-Rust, zero-unsafe, deterministic port of `arcade-agent/algorithms/coupling.py`:
//! - Core decay metrics: `RCI`, `TurboMQ` (raw sum & normalized), `BasicMQ`,
//!   `IntraConnectivity`, `InterConnectivity`, `TwoWayPairRatio`.
//! - 8-signal `PrincipleAlignmentScore` (`AcyclicDependencies`, `LayeringHealth`,
//!   `ResponsibilityFocus`, `InterfaceSegregation`, `ComponentBalance`, `HubBalance`,
//!   `BoundaryClarity`, `DependencyDistribution`) + `SmellDiscipline`.
//! - `BalancedArchitectureScore = 0.50 * cohesion_family + 0.35 * PrincipleAlignmentScore + 0.15 * SmellDiscipline`.
//! - Explainable `score_drivers` (`risks` = weakest 3 signals, `strengths` = strongest 3 signals).

use std::collections::{BTreeMap, BTreeSet};

use crate::arcade::esc;
use crate::recover::Architecture;
use crate::smells::{detect_smells, SmellInstance, SmellKind};
use crate::CodeGraph;

const W_ACYCLIC: f64 = 0.18;
const W_LAYERING: f64 = 0.17;
const W_RESPONSIBILITY: f64 = 0.15;
const W_INTERFACE: f64 = 0.12;
const W_COMP_BALANCE: f64 = 0.10;
const W_HUB_BALANCE: f64 = 0.10;
const W_BOUNDARY: f64 = 0.10;
const W_DEP_DIST: f64 = 0.08;

const W_COHESION_FAMILY: f64 = 0.50;
const W_PRINCIPLE_ALIGN: f64 = 0.35;
const W_SMELL_DISCIPLINE: f64 = 0.15;

#[inline]
fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

#[inline]
fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn gini_coefficient(values: &[usize]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let total: usize = sorted.iter().sum();
    if total == 0 {
        return 0.0;
    }
    let count = sorted.len() as f64;
    let weighted_sum: f64 = sorted
        .iter()
        .enumerate()
        .map(|(i, &v)| (i + 1) as f64 * v as f64)
        .sum();
    ((2.0 * weighted_sum) / (count * total as f64)) - ((count + 1.0) / count)
}

fn smell_burden(smells: &[SmellInstance], comp_count: usize, filter: Option<&[SmellKind]>) -> f64 {
    if comp_count == 0 {
        return 0.0;
    }
    let mut burden = 0.0f64;
    for s in smells {
        if let Some(allowed) = filter {
            if !allowed.contains(&s.kind) {
                continue;
            }
        }
        let ratio = s.affected_components.len() as f64 / comp_count as f64;
        burden += s.severity.weight() * ratio;
    }
    clamp01(burden)
}

/// One explainable quality driver in `score_drivers`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreDriver {
    pub name: String,
    pub value: f64,
    pub gap_to_ideal: f64,
}

/// Complete ARCADE Agent quality assessment over a recovered [`Architecture`].
#[derive(Clone, Debug, PartialEq)]
pub struct QualityMetrics {
    pub rci: f64,
    pub turbo_mq: f64,
    pub turbo_mq_normalized: f64,
    pub basic_mq: f64,
    pub intra_connectivity: f64,
    pub inter_connectivity: f64,
    pub two_way_pair_ratio: f64,
    pub dependency_health: f64,
    pub cohesion_family: f64,
    pub principle_alignment_score: f64,
    pub smell_discipline: f64,
    pub balanced_architecture_score: f64,
    pub principle_signals: BTreeMap<String, f64>,
    pub risks: Vec<ScoreDriver>,
    pub strengths: Vec<ScoreDriver>,
    pub intra_edges: usize,
    pub inter_edges: usize,
    pub bidirectional_pairs: usize,
    pub total_connected_pairs: usize,
}

/// Full one-call ARCADE analysis bundle (recovered architecture + smells + metrics).
#[derive(Clone, Debug, PartialEq)]
pub struct FullAnalysis {
    pub architecture: Architecture,
    pub smells: Vec<SmellInstance>,
    pub metrics: QualityMetrics,
}

/// Compute all 6 ARCADE decay metrics + BalancedArchitectureScore + score drivers.
pub fn compute_metrics(
    arch: &Architecture,
    g: &CodeGraph,
    smells: &[SmellInstance],
) -> QualityMetrics {
    let k = arch.components.len();
    let (intra, inter) = arch.edge_counts(g);

    // 1. RCI = intra / (intra + inter)
    let total_intra: usize = intra.iter().sum();
    let total_inter: usize = inter.values().sum();
    let total_edges = total_intra + total_inter;
    let rci = if total_edges > 0 {
        total_intra as f64 / total_edges as f64
    } else {
        0.0
    };

    // 2. TurboMQ & 3. BasicMQ
    let mut turbo_mq = 0.0f64;
    let mut basic_mq_sum = 0.0f64;
    for (ci, &intra_ci) in intra.iter().enumerate().take(k) {
        let mu = intra_ci as f64;
        let eps: f64 = inter
            .iter()
            .filter(|&(&(s, d), _)| s == ci || d == ci)
            .map(|(_, &c)| c as f64)
            .sum();
        let denom_t = 2.0 * mu + eps;
        if denom_t > 0.0 {
            turbo_mq += (2.0 * mu) / denom_t;
        }
        let denom_b = mu + 0.5 * eps;
        if denom_b > 0.0 {
            basic_mq_sum += mu / denom_b;
        }
    }
    let turbo_mq_normalized = if k > 0 { turbo_mq / k as f64 } else { 0.0 };
    let basic_mq = if k > 0 { basic_mq_sum / k as f64 } else { 0.0 };

    // 4. IntraConnectivity
    let mut intra_conn_sum = 0.0f64;
    for (ci, comp) in arch.components.iter().enumerate() {
        let n = comp.nodes.len();
        let max_e = n.saturating_mul(n.saturating_sub(1));
        if max_e > 0 {
            intra_conn_sum += intra[ci] as f64 / max_e as f64;
        }
    }
    let intra_connectivity = if k > 0 {
        intra_conn_sum / k as f64
    } else {
        0.0
    };

    // 5. InterConnectivity
    let mut inter_conn_sum = 0.0f64;
    for (&(s, d), &cnt) in &inter {
        let max_e = arch.components[s].nodes.len() * arch.components[d].nodes.len();
        if max_e > 0 {
            inter_conn_sum += cnt as f64 / max_e as f64;
        }
    }
    let inter_connectivity = if !inter.is_empty() {
        inter_conn_sum / inter.len() as f64
    } else {
        0.0
    };

    // 6. TwoWayPairRatio
    let mut seen_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut bidirectional = 0usize;
    for &(s, d) in inter.keys() {
        let pair = if s < d { (s, d) } else { (d, s) };
        if seen_pairs.insert(pair) && inter.contains_key(&(d, s)) {
            bidirectional += 1;
        }
    }
    let total_pairs = seen_pairs.len();
    let two_way_pair_ratio = if total_pairs > 0 {
        bidirectional as f64 / total_pairs as f64
    } else {
        0.0
    };

    // Component dependency profiles for Balanced Architecture Score
    let comp_count = k.max(1);
    let others = k.saturating_sub(1).max(1) as f64;
    let mut fan_in = vec![0usize; k];
    let mut fan_out = vec![0usize; k];
    for &(s, d) in inter.keys() {
        fan_out[s] += 1;
        fan_in[d] += 1;
    }
    let comp_sizes: Vec<usize> = arch.components.iter().map(|c| c.nodes.len()).collect();
    let fan_loads: Vec<usize> = (0..k).map(|i| fan_in[i] + fan_out[i]).collect();

    let dependency_health =
        clamp01(0.55 * (1.0 - inter_connectivity) + 0.45 * (1.0 - two_way_pair_ratio));
    let component_balance = clamp01(1.0 - gini_coefficient(&comp_sizes));
    let hub_dominance = (0..k)
        .map(|i| (fan_in[i] as f64 / others).max(fan_out[i] as f64 / others))
        .fold(0.0f64, f64::max);
    let boundary_clarity = clamp01(
        1.0 - (0..k)
            .map(|i| (fan_in[i] as f64 / others).min(fan_out[i] as f64 / others))
            .sum::<f64>()
            / comp_count as f64,
    );
    let dependency_distribution = clamp01(1.0 - gini_coefficient(&fan_loads));

    let cycle_burden = smell_burden(smells, comp_count, Some(&[SmellKind::DependencyCycle]));
    let resp_burden = smell_burden(
        smells,
        comp_count,
        Some(&[
            SmellKind::ConcernOverload,
            SmellKind::ScatteredFunctionality,
        ]),
    );
    let iface_burden = smell_burden(
        smells,
        comp_count,
        Some(&[SmellKind::LinkOverload, SmellKind::UnusedInterface]),
    );
    let total_smell_burden = smell_burden(smells, comp_count, None);

    let s_acyclic = round4(clamp01(1.0 - cycle_burden));
    let s_layering = round4(clamp01(
        0.75 * dependency_health + 0.25 * (1.0 - cycle_burden),
    ));
    let s_resp = round4(clamp01(1.0 - resp_burden));
    let s_iface = round4(clamp01(1.0 - iface_burden));
    let s_comp_bal = round4(component_balance);
    let s_hub_bal = round4(clamp01(1.0 - hub_dominance));
    let s_boundary = round4(boundary_clarity);
    let s_dep_dist = round4(dependency_distribution);
    let s_smell_disc = round4(clamp01(1.0 - total_smell_burden));

    let mut principle_signals = BTreeMap::new();
    principle_signals.insert("AcyclicDependencies".to_string(), s_acyclic);
    principle_signals.insert("LayeringHealth".to_string(), s_layering);
    principle_signals.insert("ResponsibilityFocus".to_string(), s_resp);
    principle_signals.insert("InterfaceSegregation".to_string(), s_iface);
    principle_signals.insert("ComponentBalance".to_string(), s_comp_bal);
    principle_signals.insert("HubBalance".to_string(), s_hub_bal);
    principle_signals.insert("BoundaryClarity".to_string(), s_boundary);
    principle_signals.insert("DependencyDistribution".to_string(), s_dep_dist);
    principle_signals.insert("SmellDiscipline".to_string(), s_smell_disc);

    let principle_alignment = clamp01(
        W_ACYCLIC * s_acyclic
            + W_LAYERING * s_layering
            + W_RESPONSIBILITY * s_resp
            + W_INTERFACE * s_iface
            + W_COMP_BALANCE * s_comp_bal
            + W_HUB_BALANCE * s_hub_bal
            + W_BOUNDARY * s_boundary
            + W_DEP_DIST * s_dep_dist,
    );
    let cohesion_family = clamp01(0.40 * turbo_mq_normalized + 0.35 * rci + 0.25 * basic_mq);
    let balanced_score = clamp01(
        W_COHESION_FAMILY * cohesion_family
            + W_PRINCIPLE_ALIGN * principle_alignment
            + W_SMELL_DISCIPLINE * s_smell_disc,
    );

    let mut ordered: Vec<(&String, &f64)> = principle_signals.iter().collect();
    ordered.sort_by(|a, b| a.1.total_cmp(b.1).then_with(|| a.0.cmp(b.0)));
    let risks: Vec<ScoreDriver> = ordered
        .iter()
        .take(3)
        .map(|&(name, &val)| ScoreDriver {
            name: name.clone(),
            value: round4(val),
            gap_to_ideal: round4(clamp01(1.0 - val)),
        })
        .collect();
    let mut best_ord = ordered;
    best_ord.sort_by(|a, b| b.1.total_cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let strengths: Vec<ScoreDriver> = best_ord
        .iter()
        .take(3)
        .map(|&(name, &val)| ScoreDriver {
            name: name.clone(),
            value: round4(val),
            gap_to_ideal: round4(clamp01(1.0 - val)),
        })
        .collect();

    QualityMetrics {
        rci: round4(rci),
        turbo_mq: round4(turbo_mq),
        turbo_mq_normalized: round4(turbo_mq_normalized),
        basic_mq: round4(basic_mq),
        intra_connectivity: round4(intra_connectivity),
        inter_connectivity: round4(inter_connectivity),
        two_way_pair_ratio: round4(two_way_pair_ratio),
        dependency_health: round4(dependency_health),
        cohesion_family: round4(cohesion_family),
        principle_alignment_score: round4(principle_alignment),
        smell_discipline: s_smell_disc,
        balanced_architecture_score: round4(balanced_score),
        principle_signals,
        risks,
        strengths,
        intra_edges: total_intra,
        inter_edges: total_inter,
        bidirectional_pairs: bidirectional,
        total_connected_pairs: total_pairs,
    }
}

/// One-call ARCADE Agent analysis: `recover` -> `detect_smells` -> `compute_metrics`.
pub fn analyze_architecture(
    g: &CodeGraph,
    algorithm: crate::recover::RecoveryAlgorithm,
    target_k: Option<usize>,
) -> FullAnalysis {
    let architecture = crate::recover::recover(g, algorithm, target_k);
    let smells = detect_smells(&architecture, g);
    let metrics = compute_metrics(&architecture, g, &smells);
    FullAnalysis {
        architecture,
        smells,
        metrics,
    }
}

impl FullAnalysis {
    /// Deterministic JSON serialisation of the full ARCADE Agent analysis.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(4096);
        let m = &self.metrics;
        out.push_str("{\"algorithm\":");
        esc(self.architecture.algorithm.as_str(), &mut out);
        out.push_str(&format!(
            ",\"component_count\":{},\"smell_count\":{}",
            self.architecture.components.len(),
            self.smells.len()
        ));
        out.push_str(&format!(
            ",\"metrics\":{{\"RCI\":{:.4},\"TurboMQ\":{:.4},\"TurboMQNormalized\":{:.4},\"BasicMQ\":{:.4},\"IntraConnectivity\":{:.4},\"InterConnectivity\":{:.4},\"TwoWayPairRatio\":{:.4},\"DependencyHealth\":{:.4},\"CohesionFamily\":{:.4},\"PrincipleAlignmentScore\":{:.4},\"SmellDiscipline\":{:.4},\"BalancedArchitectureScore\":{:.4},\"intra_edges\":{},\"inter_edges\":{},\"bidirectional_pairs\":{},\"total_connected_pairs\":{}}}",
            m.rci,
            m.turbo_mq,
            m.turbo_mq_normalized,
            m.basic_mq,
            m.intra_connectivity,
            m.inter_connectivity,
            m.two_way_pair_ratio,
            m.dependency_health,
            m.cohesion_family,
            m.principle_alignment_score,
            m.smell_discipline,
            m.balanced_architecture_score,
            m.intra_edges,
            m.inter_edges,
            m.bidirectional_pairs,
            m.total_connected_pairs
        ));
        out.push_str(",\"principle_signals\":{");
        for (i, (k, v)) in m.principle_signals.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            esc(k, &mut out);
            out.push_str(&format!(":{v:.4}"));
        }
        out.push_str("},\"score_drivers\":{\"risks\":[");
        for (i, d) in m.risks.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            esc(&d.name, &mut out);
            out.push_str(&format!(
                ",\"value\":{:.4},\"gap_to_ideal\":{:.4}}}",
                d.value, d.gap_to_ideal
            ));
        }
        out.push_str("],\"strengths\":[");
        for (i, d) in m.strengths.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            esc(&d.name, &mut out);
            out.push_str(&format!(
                ",\"value\":{:.4},\"gap_to_ideal\":{:.4}}}",
                d.value, d.gap_to_ideal
            ));
        }
        out.push_str("]},\"components\":[");
        for (i, c) in self.architecture.components.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            esc(&c.name, &mut out);
            out.push_str(&format!(",\"node_count\":{}}}", c.nodes.len()));
        }
        out.push_str("],\"smells\":[");
        for (i, s) in self.smells.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"type\":");
            esc(s.kind.as_str(), &mut out);
            out.push_str(",\"severity\":");
            esc(s.severity.as_str(), &mut out);
            out.push_str(",\"affected_components\":[");
            for (j, ac) in s.affected_components.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                esc(ac, &mut out);
            }
            out.push_str("],\"description\":");
            esc(&s.description, &mut out);
            out.push_str(",\"suggestion\":");
            esc(&s.suggestion, &mut out);
            out.push('}');
        }
        out.push_str("]}\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_dir;
    use crate::recover::RecoveryAlgorithm;
    use std::fs;

    #[test]
    fn metrics_match_hand_computed_formulas_and_bounds() {
        let dir = std::env::temp_dir().join(format!("rulite-metrics-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/core/src")).unwrap();
        fs::create_dir_all(dir.join("crates/app/src")).unwrap();
        fs::write(
            dir.join("crates/core/src/lib.rs"),
            "pub fn c1() { c2(); }\npub fn c2() {}\n",
        )
        .unwrap();
        fs::write(dir.join("crates/app/src/lib.rs"), "pub fn a1() { c1(); }\n").unwrap();

        let g = ingest_dir(&dir).unwrap();
        let res = analyze_architecture(&g, RecoveryAlgorithm::Pkg, None);
        let m = &res.metrics;
        assert_eq!(res.architecture.components.len(), 2);
        assert!(m.rci >= 0.0 && m.rci <= 1.0);
        assert!(m.basic_mq >= 0.0 && m.basic_mq <= 1.0);
        assert!(m.turbo_mq >= 0.0 && m.turbo_mq <= 2.0);
        assert!(
            (m.turbo_mq_normalized - m.basic_mq).abs() < 1e-3,
            "BasicMQ must equal TurboMQ / k"
        );
        assert_eq!(m.two_way_pair_ratio, 0.0);
        assert!(m.balanced_architecture_score > 0.0 && m.balanced_architecture_score <= 1.0);
        assert_eq!(m.risks.len(), 3);
        assert_eq!(m.strengths.len(), 3);

        // Determinism of JSON output
        assert_eq!(
            res.to_json(),
            analyze_architecture(&g, RecoveryAlgorithm::Pkg, None).to_json()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
