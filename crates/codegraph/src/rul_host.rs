//! Thin Rust host for the hand-written Rul programs in
//! `crates/codegraph/rul/` (issue #104, owner directive: all
//! logic in Rul, Rust not priority).
//!
//! What this module is allowed to do — and nothing more:
//!
//! 1. Build f64 columns from the ingested graph tables (edge
//!    src/dst/kind, per-edge module ids, per-node module ids,
//!    embedding rows converted f32 -> f64 exactly as the
//!    oracle's distance function converts them).
//! 2. Instantiate program DATA constants (arena length, group
//!    ids) into the `.rl` templates, assemble them through
//!    [`rulite_rul::assemble_rul`] (CAP_NONE gate + verifier),
//!    and run them on the rul engine.
//! 3. Collect the scalar outputs, sort / top-k, drive the BFS
//!    iteration (each step uses Rul endpoint selection), and assemble
//!    report values — including the caller-side scalar assembly
//!    of instability and of the cosine distance from the Rul
//!    dot / sum-of-squares outputs (the same precedent as the
//!    frame engine's AVG: sum and count from programs, divided
//!    by the caller).
//!
//! What it must NOT do: compute any metric itself. Every count
//! and every distance below comes out of a Rul program run.
//! The two documented exceptions are not metrics but gaps,
//! recorded in the ADR: SCC / self-loops are carried from the
//! Rust oracle (not expressible in Rul today), and the lexical
//! embedding hashing stays in ingest (host glue per issue
//! #104, gap recorded).
//!
//! Big O per metric is in `rul/MANIFEST.md` and in the ADR;
//! the headline: per-group scalar programs make fan-in/out
//! O(V * E) — quantified, not hidden, in the ADR's bottleneck
//! analysis.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use rulite_index::{Neighbor, VectorMetric};
use rulite_rul::{group_by_bucket_sum_i64, VerifiedHandle};

use crate::arcade::{
    write_perf_hotspots_json, CouplingEntry, ModuleStats, NodeFan, PerfHotspot, Report, Summary,
    PERF_HOTSPOTS_TOP_N,
};
use crate::{module_of_path, BlastRadius, CodeGraph, EdgeKind, NodeKind, EMBED_DIM};

const COUNT_EQ1: &str = include_str!("../rul/count_eq1.rl");
const COUNT_EQ2: &str = include_str!("../rul/count_eq2.rl");
const COUNT_EQ3: &str = include_str!("../rul/count_eq3.rl");
const PERF_HOTSPOT: &str = include_str!("../rul/perf_hotspot.rl");
/// Format an id as an f64 literal for a `.rl` const (`7` ->
/// `7.0`). Ids are far below 2^53, so this is exact.
fn id_lit(v: usize) -> String {
    format!("{v}.0")
}

/// The host: a cache of pre-verified [`VerifiedHandle`]s keyed by their
/// instantiated source (`telemetry.verify_ns == 0` on repeated executions;
/// distance and expand programs are reused by block size, count programs are
/// unique per group — assembly is data-constant instantiation, not logic).
#[derive(Default)]
pub struct RulHost {
    cache: HashMap<String, Arc<VerifiedHandle>>,
    /// Program runs executed (diagnostics / bottleneck data).
    pub runs: u64,
    /// Row-visits across all runs: sum of arena lengths fed to
    /// the engine. This is the number the O(V * E) analysis in
    /// the ADR is about.
    pub row_visits: u64,
}

impl RulHost {
    pub fn new() -> RulHost {
        RulHost::default()
    }

    fn program(&mut self, source: String) -> Result<Arc<VerifiedHandle>, String> {
        if let Some(p) = self.cache.get(&source) {
            return Ok(Arc::clone(p));
        }
        let p = Arc::new(VerifiedHandle::assemble(&source)?);
        self.cache.insert(source, Arc::clone(&p));
        Ok(p)
    }

    fn run(&mut self, source: String, inputs: &[&[f64]]) -> Result<f64, String> {
        let prog = self.program(source)?;
        self.runs += 1;
        self.row_visits += inputs.first().map(|c| c.len() as u64).unwrap_or(0);
        prog.execute_assembled_scalar(inputs)
    }

    /// One `count_eq1` run: rows of `col` equal to `a`.
    fn count1(&mut self, col: &[f64], a: usize) -> Result<usize, String> {
        let src = COUNT_EQ1
            .replace("__N__", &col.len().to_string())
            .replace("__A__", &id_lit(a));
        Ok(self.run(src, &[col])? as usize)
    }

    /// One `count_eq2` run: rows where col0 == a and col1 == b.
    fn count2(&mut self, c0: &[f64], c1: &[f64], a: usize, b: usize) -> Result<usize, String> {
        let src = COUNT_EQ2
            .replace("__N__", &c0.len().to_string())
            .replace("__A__", &id_lit(a))
            .replace("__B__", &id_lit(b));
        Ok(self.run(src, &[c0, c1])? as usize)
    }

    /// One `count_eq3` run: rows where col0 == a, col1 == b,
    /// col2 == c.
    fn count3(
        &mut self,
        c0: &[f64],
        c1: &[f64],
        c2: &[f64],
        a: usize,
        b: usize,
        c: usize,
    ) -> Result<usize, String> {
        let src = COUNT_EQ3
            .replace("__N__", &c0.len().to_string())
            .replace("__A__", &id_lit(a))
            .replace("__B__", &id_lit(b))
            .replace("__C__", &id_lit(c));
        Ok(self.run(src, &[c0, c1, c2])? as usize)
    }

    /// Partition by high bits once. Each intrinsic sees only local
    /// keys, so its bucket mapping remains the identity, even on the tail.
    fn grouped_count(&mut self, keys: &[i64], buckets: usize) -> Result<Vec<i64>, String> {
        const CAP: usize = 65536;
        if keys.iter().any(|&k| k < 0 || k as u64 >= buckets as u64) {
            return Err("grouped path: key outside dense range".into());
        }
        if buckets == 0 {
            return Ok(Vec::new());
        }
        let mut counts = Vec::with_capacity(buckets);
        let mut ones = Vec::new();
        let mut append = |ids: &[i64], width: usize| {
            if ids.is_empty() {
                counts.resize(counts.len() + width, 0);
                return;
            }
            self.runs += 1;
            self.row_visits += ids.len() as u64;
            ones.resize(ids.len(), 1_i64);
            counts.extend(group_by_bucket_sum_i64(ids, &ones, width));
        };
        if buckets <= CAP {
            append(keys, buckets);
        } else {
            let mut parts = vec![Vec::new(); buckets.div_ceil(CAP)];
            for &id in keys {
                parts[id as usize / CAP].push(id % CAP as i64);
            }
            for (i, part) in parts.into_iter().enumerate() {
                append(&part, CAP.min(buckets - i * CAP));
            }
        }
        Ok(counts)
    }
}

/// The f64 columns the count programs run over, extracted from
/// a graph's tables. Module ids are assigned in sorted module
/// -name order (so coupling entries come out in the oracle's
/// canonical (from, to) order).
struct Columns {
    module_names: Vec<String>,
    node_module: Vec<f64>,
    edge_src: Vec<f64>,
    edge_dst: Vec<f64>,
    edge_kind: Vec<f64>,
    edge_smod: Vec<f64>,
    edge_dmod: Vec<f64>,
}

fn columns_of(g: &CodeGraph) -> Columns {
    let path_count = g.path_dict.len();
    let mut path_mod_names: Vec<String> = Vec::with_capacity(path_count);
    let mut names: BTreeSet<String> = BTreeSet::new();
    for pid in 0..path_count as u32 {
        let m = module_of_path(g.path_dict.value(pid).unwrap_or(""));
        names.insert(m.clone());
        path_mod_names.push(m);
    }
    let module_names: Vec<String> = names.into_iter().collect();
    let mid: HashMap<&str, usize> = module_names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let path_to_mod: Vec<usize> = path_mod_names.iter().map(|m| mid[m.as_str()]).collect();
    let node_module: Vec<f64> = g
        .nodes
        .iter()
        .map(|node| path_to_mod[node.path as usize] as f64)
        .collect();
    let mut c = Columns {
        module_names,
        node_module,
        edge_src: Vec::with_capacity(g.edge_count()),
        edge_dst: Vec::with_capacity(g.edge_count()),
        edge_kind: Vec::with_capacity(g.edge_count()),
        edge_smod: Vec::with_capacity(g.edge_count()),
        edge_dmod: Vec::with_capacity(g.edge_count()),
    };
    for e in &g.edges {
        c.edge_src.push(e.src as f64);
        c.edge_dst.push(e.dst as f64);
        c.edge_kind.push(e.kind as f64);
        c.edge_smod.push(c.node_module[e.src as usize]);
        c.edge_dmod.push(c.node_module[e.dst as usize]);
    }
    c
}

/// Build the ARCADE report with every count computed by Rul
/// programs. SCC / self-loop fields are carried from the Rust
/// oracle — a recorded gap, not a silent shortcut (see the
/// ADR audit table). All other fields are Rul-computed, and
/// the gate tests assert the resulting report is EXACTLY equal
/// to the oracle's [`crate::arcade::build_report`].
pub fn build_report_rul(host: &mut RulHost, g: &CodeGraph) -> Result<Report, String> {
    let (sccs, self_loops) = crate::arcade::compute_sccs(g);
    let cols = columns_of(g);
    let v = g.node_count();
    let e = g.edge_count();
    let m = cols.module_names.len();

    // --- edges per kind: K count_eq1 runs over the kind column
    let mut edges_by_kind = [0usize; 4];
    if e > 0 {
        for (k, slot) in edges_by_kind.iter_mut().enumerate() {
            *slot = host.count1(&cols.edge_kind, k)?;
        }
    }

    // --- fan-in / fan-out per node: totals via count_eq1,
    // per-kind via count_eq2. O(V * E) + O(V * K * E).
    let mut node_fans: Vec<NodeFan> = Vec::with_capacity(v);
    for id in 0..v as u32 {
        let comp = g.complexity_of(id);
        let mut fan = NodeFan {
            node: id,
            name: g.name_of(id).to_string(),
            kind: g.kind_of(id).as_str().to_string(),
            path: g.path_of(id).to_string(),
            module: module_of_path(g.path_of(id)),
            fqn: g.fqn_of(id),
            fan_in: 0,
            fan_out: 0,
            fan_in_by_kind: [0; 4],
            fan_out_by_kind: [0; 4],
            cyclomatic: comp.cyclomatic,
            cognitive: comp.cognitive,
            max_loop_depth: comp.max_loop_depth,
            loc: comp.loc,
        };
        if e > 0 {
            fan.fan_in = host.count1(&cols.edge_dst, id as usize)?;
            fan.fan_out = host.count1(&cols.edge_src, id as usize)?;
            for k in 0..4 {
                fan.fan_in_by_kind[k] =
                    host.count2(&cols.edge_dst, &cols.edge_kind, id as usize, k)?;
                fan.fan_out_by_kind[k] =
                    host.count2(&cols.edge_src, &cols.edge_kind, id as usize, k)?;
            }
        }
        node_fans.push(fan);
    }

    // --- coupling: totals per ordered pair via count_eq2 over
    // the module columns; per-kind via count_eq3, only for
    // pairs with total > 0. O(M^2 * E) + O(M^2 * K * E) worst.
    let mut coupling: Vec<CouplingEntry> = Vec::new();
    if e > 0 {
        for a in 0..m {
            for b in 0..m {
                if a == b {
                    continue;
                }
                let total = host.count2(&cols.edge_smod, &cols.edge_dmod, a, b)?;
                if total == 0 {
                    continue;
                }
                let mut by_kind = [0usize; 4];
                for (k, slot) in by_kind.iter_mut().enumerate() {
                    *slot =
                        host.count3(&cols.edge_smod, &cols.edge_dmod, &cols.edge_kind, a, b, k)?;
                }
                if by_kind.iter().sum::<usize>() != total {
                    return Err(format!(
                        "internal: coupling {a}->{b} per-kind sum != total ({total})"
                    ));
                }
                coupling.push(CouplingEntry {
                    from: cols.module_names[a].clone(),
                    to: cols.module_names[b].clone(),
                    by_kind,
                    total,
                });
            }
        }
    }

    // --- modules: node counts via count_eq1 over the node
    // module column; afferent/efferent are host sums of the
    // Rul coupling counts; instability is the caller-side
    // scalar assembly (oracle formula).
    let mut afferent: BTreeMap<String, usize> = BTreeMap::new();
    let mut efferent: BTreeMap<String, usize> = BTreeMap::new();
    for c in &coupling {
        *efferent.entry(c.from.clone()).or_insert(0) += c.total;
        *afferent.entry(c.to.clone()).or_insert(0) += c.total;
    }
    let mut modules: Vec<ModuleStats> = Vec::with_capacity(m);
    for (i, name) in cols.module_names.iter().enumerate() {
        let nodes = if v > 0 {
            host.count1(&cols.node_module, i)?
        } else {
            0
        };
        let a = afferent.get(name).copied().unwrap_or(0);
        let ef = efferent.get(name).copied().unwrap_or(0);
        let instability = if a + ef == 0 {
            0.0
        } else {
            ef as f64 / (a + ef) as f64
        };
        modules.push(ModuleStats {
            module: name.clone(),
            nodes,
            afferent: a,
            efferent: ef,
            instability,
        });
    }

    let largest_scc_size = sccs.iter().map(|c| c.nodes.len()).max().unwrap_or(0);
    let largest_scc_pct = if v == 0 {
        0.0
    } else {
        largest_scc_size as f64 * 100.0 / v as f64
    };
    let perf_hotspots = compute_perf_hotspots_rul(host, &node_fans)?;
    let (module_scc_count, module_bi_coupling_count) =
        crate::arcade::compute_module_cycle_stats(&coupling);
    let (function_scc_count, function_self_loop_count) =
        crate::arcade::compute_function_cycle_stats(&node_fans, &sccs, &self_loops);
    Ok(Report {
        summary: Summary {
            nodes: v,
            edges: e,
            edges_by_kind,
            modules: m,
            // GAP-carried oracle fields (ADR, issue #104):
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
    })
}

/// The grouped variant of [`build_report_rul`] (#108 P2c
/// prototype): identical report, but every count family is ONE
/// grouped Rul intrinsic over segmented dense keys. Each family
/// processes each input once, regardless of the number of segments.
pub fn build_report_rul_grouped(host: &mut RulHost, g: &CodeGraph) -> Result<Report, String> {
    let (sccs, self_loops) = crate::arcade::compute_sccs(g);
    let cols = columns_of(g);
    let v = g.node_count();
    let e = g.edge_count();
    let m = cols.module_names.len();
    const K: usize = 4;

    let keys_of = |col: &[f64]| -> Vec<i64> { col.iter().map(|&x| x as i64).collect() };
    let packed2 = |a: &[f64], b: &[f64], bk: usize| -> Vec<i64> {
        a.iter()
            .zip(b.iter())
            .map(|(&x, &y)| x as i64 * bk as i64 + y as i64)
            .collect()
    };

    // --- edges per kind: one grouped pass over the kind column
    let mut edges_by_kind = [0usize; K];
    if e > 0 {
        let counts = host.grouped_count(&keys_of(&cols.edge_kind), K)?;
        for (k, slot) in edges_by_kind.iter_mut().enumerate() {
            *slot = counts[k] as usize;
        }
    }

    // --- fan-in / fan-out: totals in one pass each; per-kind in
    // one packed pass each (key = node * K + kind, buckets V*K).
    let fan_in_t = if e > 0 {
        host.grouped_count(&keys_of(&cols.edge_dst), v)?
    } else {
        vec![0; v]
    };
    let fan_out_t = if e > 0 {
        host.grouped_count(&keys_of(&cols.edge_src), v)?
    } else {
        vec![0; v]
    };
    let fan_in_pk = if e > 0 {
        host.grouped_count(&packed2(&cols.edge_dst, &cols.edge_kind, K), v * K)?
    } else {
        vec![0; v * K]
    };
    let fan_out_pk = if e > 0 {
        host.grouped_count(&packed2(&cols.edge_src, &cols.edge_kind, K), v * K)?
    } else {
        vec![0; v * K]
    };
    let mut node_fans: Vec<NodeFan> = Vec::with_capacity(v);
    for id in 0..v {
        let mut by_in = [0usize; K];
        let mut by_out = [0usize; K];
        for k in 0..K {
            by_in[k] = fan_in_pk[id * K + k] as usize;
            by_out[k] = fan_out_pk[id * K + k] as usize;
        }
        let comp = g.complexity_of(id as u32);
        node_fans.push(NodeFan {
            node: id as u32,
            name: g.name_of(id as u32).to_string(),
            kind: g.kind_of(id as u32).as_str().to_string(),
            path: g.path_of(id as u32).to_string(),
            module: cols.module_names[cols.node_module[id] as usize].clone(),
            fqn: g.fqn_of(id as u32),
            fan_in: fan_in_t[id] as usize,
            fan_out: fan_out_t[id] as usize,
            fan_in_by_kind: by_in,
            fan_out_by_kind: by_out,
            cyclomatic: comp.cyclomatic,
            cognitive: comp.cognitive,
            max_loop_depth: comp.max_loop_depth,
            loc: comp.loc,
        });
    }

    // Compact observed pairs before counting. A graph with many modules
    // and few cross-module edges must not allocate an M x M matrix.
    let mut coupling = Vec::new();
    let mut afferent: Vec<usize> = vec![0; m];
    let mut efferent: Vec<usize> = vec![0; m];
    if e > 0 {
        let mut ids = HashMap::new();
        let mut pairs = Vec::new();
        let mut keys = Vec::with_capacity(e);
        for (&src, &dst) in cols.edge_smod.iter().zip(&cols.edge_dmod) {
            let pair = (src as usize, dst as usize);
            let id = *ids.entry(pair).or_insert_with(|| {
                let id = pairs.len();
                pairs.push((pair, id));
                id
            });
            keys.push(id as i64);
        }
        let totals = host.grouped_count(&keys, pairs.len())?;
        for (key, &kind) in keys.iter_mut().zip(&cols.edge_kind) {
            *key = *key * K as i64 + kind as i64;
        }
        let per_kind = host.grouped_count(&keys, pairs.len() * K)?;
        pairs.sort_unstable();
        for ((a, b), id) in pairs {
            if a == b {
                continue;
            }
            let total = totals[id] as usize;
            let by_kind = std::array::from_fn(|k| per_kind[id * K + k] as usize);
            if by_kind.iter().sum::<usize>() != total {
                return Err(format!("inconsistent coupling {a}->{b}"));
            }
            efferent[a] += total;
            afferent[b] += total;
            coupling.push(CouplingEntry {
                from: cols.module_names[a].clone(),
                to: cols.module_names[b].clone(),
                by_kind,
                total,
            });
        }
    }

    // --- modules: node counts in one grouped pass over the
    // node-module column; afferent/efferent/instability assembly
    // identical to the per-group path.
    let node_counts = if v > 0 {
        host.grouped_count(&keys_of(&cols.node_module), m)?
    } else {
        vec![0; m]
    };
    let mut modules: Vec<ModuleStats> = Vec::with_capacity(m);
    for (i, name) in cols.module_names.iter().enumerate() {
        let a = afferent[i];
        let ef = efferent[i];
        let instability = if a + ef == 0 {
            0.0
        } else {
            ef as f64 / (a + ef) as f64
        };
        modules.push(ModuleStats {
            module: name.clone(),
            nodes: node_counts[i] as usize,
            afferent: a,
            efferent: ef,
            instability,
        });
    }

    let largest_scc_size = sccs.iter().map(|c| c.nodes.len()).max().unwrap_or(0);
    let largest_scc_pct = if v == 0 {
        0.0
    } else {
        largest_scc_size as f64 * 100.0 / v as f64
    };
    let perf_hotspots = compute_perf_hotspots_rul(host, &node_fans)?;
    let (module_scc_count, module_bi_coupling_count) =
        crate::arcade::compute_module_cycle_stats(&coupling);
    let (function_scc_count, function_self_loop_count) =
        crate::arcade::compute_function_cycle_stats(&node_fans, &sccs, &self_loops);
    Ok(Report {
        summary: Summary {
            nodes: v,
            edges: e,
            edges_by_kind,
            modules: m,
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
    })
}

/// Score function performance hotspots via the verified Rul SIMD program
/// `perf_hotspot.rl` (`O(V)` single pass over candidate function nodes) and
/// rank the top [`PERF_HOTSPOTS_TOP_N`].
fn compute_perf_hotspots_rul(
    host: &mut RulHost,
    node_fans: &[NodeFan],
) -> Result<Vec<PerfHotspot>, String> {
    let cands: Vec<&NodeFan> = node_fans
        .iter()
        .filter(|f| {
            f.kind == "function" && (f.cyclomatic > 0 || f.cognitive > 0 || f.max_loop_depth > 0)
        })
        .collect();
    if cands.is_empty() {
        return Ok(Vec::new());
    }

    let n = cands.len();
    let prog = host.program(PERF_HOTSPOT.replace("__N__", &n.to_string()))?;
    let mut fan_in = Vec::with_capacity(n);
    let mut cyc = Vec::with_capacity(n);
    let mut cog = Vec::with_capacity(n);
    let mut loop_d = Vec::with_capacity(n);
    for f in &cands {
        fan_in.push(f.fan_in as f64);
        cyc.push(f64::from(f.cyclomatic));
        cog.push(f64::from(f.cognitive));
        loop_d.push(f64::from(f.max_loop_depth));
    }
    let scores = prog.execute_column(&[&fan_in, &cyc, &cog, &loop_d])?;
    host.runs += 1;
    host.row_visits += n as u64;
    if scores.len() != n {
        return Err("unexpected perf_hotspot score column length".into());
    }

    let mut hotspots: Vec<PerfHotspot> = cands
        .iter()
        .enumerate()
        .map(|(i, f)| PerfHotspot {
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
            score: scores[i] as u64,
        })
        .collect();

    let order = |a: &PerfHotspot, b: &PerfHotspot| {
        b.score
            .cmp(&a.score)
            .then(b.max_loop_depth.cmp(&a.max_loop_depth))
            .then(b.fan_in.cmp(&a.fan_in))
            .then(b.cyclomatic.cmp(&a.cyclomatic))
            .then(a.node.cmp(&b.node))
    };
    if hotspots.len() > PERF_HOTSPOTS_TOP_N {
        hotspots.select_nth_unstable_by(PERF_HOTSPOTS_TOP_N, order);
        hotspots.truncate(PERF_HOTSPOTS_TOP_N);
    }
    hotspots.sort_unstable_by(order);
    Ok(hotspots)
}

/// The report path callers should use: grouped single-pass
/// counting where its dense-group precondition holds, the
/// per-group program path otherwise. Both produce the identical
/// report (gate-tested); they differ only in cost.
pub fn build_report_rul_fast(host: &mut RulHost, g: &CodeGraph) -> Result<Report, String> {
    match build_report_rul_grouped(host, g) {
        Ok(r) => Ok(r),
        Err(_) => build_report_rul(host, g),
    }
}

/// The full JSON report: the oracle-schema blocks (filled with
/// Rul-computed values) plus the additive `stats`,
/// `complexity`, and `provenance` blocks the owner directive
/// of 2026-12-10 requires (per-node/edge statistics and the
/// Big O cost model, visible to ARCADE consumers alongside the
/// numbers). The additive blocks are appended by the host as
/// presentation glue; every value in `stats` is aggregated
/// from Rul-computed report values.
/// Format a pre-built [`Report`] as the full Rul report JSON (with additive
/// `stats`, `complexity`, and `provenance` blocks). Pure function so callers
/// (e.g. `rulite-mcp`) can cache [`Report`] per immutable graph handle.
pub fn report_json_from_report(report: &Report) -> Result<String, String> {
    let base = report.to_json();
    let head = base
        .strip_suffix("}\n")
        .ok_or("oracle JSON shape changed; additive-block splice failed")?;
    let mut out = String::with_capacity(base.len() + 1024);
    out.push_str(head);
    out.push_str(",\n\"stats\":");
    out.push_str(&stats_json(report));
    out.push_str(",\n\"complexity\":");
    out.push_str(COMPLEXITY_JSON);
    out.push_str(",\n\"provenance\":");
    out.push_str(PROVENANCE_JSON);
    out.push_str("\n}\n");
    Ok(out)
}

pub fn report_json_rul(host: &mut RulHost, g: &CodeGraph) -> Result<String, String> {
    let report = build_report_rul_fast(host, g)?;
    report_json_from_report(&report)
}

/// Distribution statistics over the Rul-computed report:
/// degree min/max/mean (fan-in, fan-out, total) and the
/// directed graph density E / (V * (V - 1)).
fn stats_json(r: &Report) -> String {
    let v = r.node_fans.len();
    let (mut fi_min, mut fi_max, mut fi_sum) = (usize::MAX, 0usize, 0usize);
    let (mut fo_min, mut fo_max, mut fo_sum) = (usize::MAX, 0usize, 0usize);
    let (mut t_min, mut t_max, mut t_sum) = (usize::MAX, 0usize, 0usize);
    for f in &r.node_fans {
        fi_min = fi_min.min(f.fan_in);
        fi_max = fi_max.max(f.fan_in);
        fi_sum += f.fan_in;
        fo_min = fo_min.min(f.fan_out);
        fo_max = fo_max.max(f.fan_out);
        fo_sum += f.fan_out;
        let t = f.fan_in + f.fan_out;
        t_min = t_min.min(t);
        t_max = t_max.max(t);
        t_sum += t;
    }
    if v == 0 {
        fi_min = 0;
        fo_min = 0;
        t_min = 0;
    }
    let mean = |s: usize| if v == 0 { 0.0 } else { s as f64 / v as f64 };
    let density = if v < 2 {
        0.0
    } else {
        r.summary.edges as f64 / (v as f64 * (v - 1) as f64)
    };
    format!(
        "{{\"degree\":{{\"fan_in\":{{\"min\":{fi_min},\"max\":{fi_max},\"mean\":{:.4}}},\"fan_out\":{{\"min\":{fo_min},\"max\":{fo_max},\"mean\":{:.4}}},\"total\":{{\"min\":{t_min},\"max\":{t_max},\"mean\":{:.4}}}}},\"density\":{density:.6}}}",
        mean(fi_sum),
        mean(fo_sum),
        mean(t_sum),
    )
}

/// The Big O cost model of every block in this report, as
/// data, so ARCADE consumers see the cost next to the numbers.
/// V = nodes, E = edges, M = modules, K = edge kinds (4),
/// D = embedding dim, F = BFS frontier, H = BFS hops.
///
/// Summary-mode report JSON (#108 P5): the full report's
/// headline blocks (summary / modules / coupling / stats /
/// complexity / provenance) plus only the TOP 50 nodes by
/// total degree, instead of the full per-node fan table and
/// SCC membership lists. At 100k nodes the full report is
/// tens of MB — past what an MCP text payload should carry;
/// the summary stays in the tens-of-KB range while keeping
/// every number it does carry identical to the full report's.
/// Deterministic: top-fans ordered by (total degree desc,
/// node id asc), the report's own canonical orders elsewhere.
/// Format a pre-built [`Report`] as summary-mode JSON (#108 P5) using
/// O(V) `select_nth_unstable_by` for the top-50 fans.
pub fn report_summary_json_from_report(report: &Report) -> String {
    use crate::arcade::{by_kind_json, esc};
    let sm = &report.summary;
    let mut out = String::with_capacity(16_384);
    out.push_str("{\n\"mode\":\"summary\",\n\"summary\":{");
    out.push_str(&format!(
        "\"nodes\":{},\"edges\":{},\"edges_by_kind\":",
        sm.nodes, sm.edges
    ));
    by_kind_json(&sm.edges_by_kind, &mut out);
    out.push_str(&format!(
        ",\"modules\":{},\"scc_count\":{},\"largest_scc_size\":{},\"largest_scc_pct\":{:.2},\"self_loop_count\":{},\"module_scc_count\":{},\"module_bi_coupling_count\":{},\"function_scc_count\":{},\"function_self_loop_count\":{}}}",
        sm.modules,
        sm.scc_count,
        sm.largest_scc_size,
        sm.largest_scc_pct,
        sm.self_loop_count,
        sm.module_scc_count,
        sm.module_bi_coupling_count,
        sm.function_scc_count,
        sm.function_self_loop_count
    ));
    out.push_str(",\n\"modules\":[");
    for (i, m) in report.modules.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"module\":");
        esc(&m.module, &mut out);
        out.push_str(&format!(
            ",\"nodes\":{},\"afferent\":{},\"efferent\":{},\"instability\":{:.4}}}",
            m.nodes, m.afferent, m.efferent, m.instability
        ));
    }
    out.push_str("],\n\"coupling\":[");
    for (i, c) in report.coupling.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"from\":");
        esc(&c.from, &mut out);
        out.push_str(",\"to\":");
        esc(&c.to, &mut out);
        out.push_str(",\"by_kind\":");
        by_kind_json(&c.by_kind, &mut out);
        out.push_str(&format!(",\"total\":{}}}", c.total));
    }
    // top-50 fans by total degree — O(V) partial selection + sort top 50
    let mut fans: Vec<&crate::arcade::NodeFan> = report.node_fans.iter().collect();
    let fan_ord = |a: &&crate::arcade::NodeFan, b: &&crate::arcade::NodeFan| {
        (b.fan_in + b.fan_out)
            .cmp(&(a.fan_in + a.fan_out))
            .then(a.node.cmp(&b.node))
    };
    if fans.len() > 50 {
        fans.select_nth_unstable_by(50, fan_ord);
        fans.truncate(50);
    }
    fans.sort_unstable_by(fan_ord);
    out.push_str("],\n\"top_fans\":[");
    for (i, f) in fans.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"node\":{},\"name\":", f.node));
        esc(&f.name, &mut out);
        out.push_str(",\"kind\":");
        esc(&f.kind, &mut out);
        out.push_str(",\"path\":");
        esc(&f.path, &mut out);
        out.push_str(",\"module\":");
        esc(&f.module, &mut out);
        out.push_str(",\"fqn\":");
        esc(&f.fqn, &mut out);
        out.push_str(&format!(
            ",\"fan_in\":{},\"fan_out\":{},\"fan_in_by_kind\":",
            f.fan_in, f.fan_out
        ));
        by_kind_json(&f.fan_in_by_kind, &mut out);
        out.push_str(",\"fan_out_by_kind\":");
        by_kind_json(&f.fan_out_by_kind, &mut out);
        if f.kind == "function" {
            out.push_str(&format!(
                ",\"cyclomatic\":{},\"cognitive\":{},\"max_loop_depth\":{},\"loc\":{}",
                f.cyclomatic, f.cognitive, f.max_loop_depth, f.loc
            ));
        }
        out.push('}');
    }
    out.push_str(&format!(
        "],\n\"node_fans_total\":{}",
        report.node_fans.len()
    ));
    let mut sizes: Vec<usize> = report.sccs.iter().map(|c| c.nodes.len()).collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    out.push_str(",\n\"scc_sizes\":[");
    for (i, sz) in sizes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&sz.to_string());
    }
    out.push_str("],\n\"perf_hotspots\":[");
    write_perf_hotspots_json(&report.perf_hotspots, &mut out);
    out.push_str("],\n\"stats\":");
    out.push_str(&stats_json(report));
    out.push_str(",\n\"complexity\":");
    out.push_str(COMPLEXITY_JSON);
    out.push_str(",\n\"provenance\":");
    out.push_str(PROVENANCE_JSON);
    out.push_str("\n}\n");
    out
}

pub fn report_summary_json_rul(host: &mut RulHost, g: &CodeGraph) -> Result<String, String> {
    let report = build_report_rul_fast(host, g)?;
    Ok(report_summary_json_from_report(&report))
}

const COMPLEXITY_JSON: &str = "{\
\"fan_in_out\":{\"time\":\"O(E) grouped\",\"space\":\"O(V*K)\",\"note\":\"segmented Rul counts over dense ids; fallback O(V*K*E) per-group Rul count programs\"},\
\"coupling\":{\"time\":\"O(E+P log P) grouped\",\"space\":\"O(E+P*K)\",\"note\":\"P observed module pairs sorted after grouped passes; fallback one Rul count run per ordered module pair O(M^2*K*E)\"},\
\"module_node_counts\":{\"time\":\"O(V) grouped\",\"space\":\"O(M)\",\"note\":\"one grouped pass; fallback O(M*V) per-group programs\"},\
\"nearest\":{\"time\":\"O(V*D)\",\"space\":\"O(V+D)\",\"note\":\"ordered Rul reductions across batches of 512 and bounded top-k selection\"},\
\"expand\":{\"time\":\"O(V+E) traversal plus O(V log V) output sort\",\"space\":\"O(V)\",\"note\":\"Rul filters incident adjacency rows in blocks of 256\"},\
\"perf_hotspots\":{\"time\":\"O(V)\",\"space\":\"O(V)\",\"note\":\"Rul SIMD scoring in 256-lane blocks plus O(V) top-k selection\"},\
\"scc\":{\"time\":\"O(V+E)\",\"space\":\"O(V+E)\",\"note\":\"Rust oracle — GAP: not expressible in Rul today, see ADR\"}}";

/// Which engine produced each block of this report.
const PROVENANCE_JSON: &str = "{\
\"summary_counts\":\"rul:group_by_bucket_sum_i64 (grouped) or rul:count_eq1 (fallback)\",\
\"fan_in_out\":\"rul:group_by_bucket_sum_i64 (grouped) or rul:count_eq1+count_eq2 (fallback)\",\
\"coupling\":\"rul:group_by_bucket_sum_i64 (grouped) or rul:count_eq2+count_eq3 (fallback)\",\
\"module_node_counts\":\"rul:group_by_bucket_sum_i64 (grouped) or rul:count_eq1 (fallback)\",\
\"afferent_efferent\":\"host sums of rul coupling counts\",\
\"instability\":\"host scalar assembly of rul counts\",\
\"perf_hotspots\":\"rul:perf_hotspot.rl (SIMD f64x8 scoring)\",\
\"stats\":\"host aggregation of rul-computed values\",\
\"sccs\":\"rust-oracle (gap — see docs/codegraph_arcade_adr.md)\",\
\"self_loops\":\"rust-oracle (gap — see docs/codegraph_arcade_adr.md)\"}";

fn check_dim(g: &CodeGraph) -> Result<(), String> {
    if g.embeddings.dim() != EMBED_DIM {
        return Err(format!(
            "embedding dim {} != EMBED_DIM {EMBED_DIM} required by the graph schema",
            g.embeddings.dim()
        ));
    }
    Ok(())
}

/// Accumulate eight dimensions per verified call, in oracle order.
/// Every lane holds one independent candidate. For norms both input
/// groups alias the same data. No query-specific program enters the cache.
fn accumulate8(
    host: &mut RulHost,
    program: &VerifiedHandle,
    acc: &mut Vec<f64>,
    left: &[f64],
    right: &[f64],
) -> Result<(), String> {
    let n = acc.len();
    let mut inputs = [&[][..]; 17];
    inputs[0] = acc;
    for i in 0..8 {
        inputs[1 + i] = &left[i * n..(i + 1) * n];
        inputs[9 + i] = &right[i * n..(i + 1) * n];
    }
    *acc = program.execute_column(&inputs)?;
    host.runs += 1;
    host.row_visits += n as u64;
    if acc.len() != n {
        return Err("unexpected distance column length".into());
    }
    Ok(())
}

/// Compute exact distances in verified Rul blocks, then select the
/// smallest (distance, row) pairs. Candidates are filtered before scoring.
pub fn nearest_rul(
    host: &mut RulHost,
    g: &CodeGraph,
    query: &[f32],
    k: usize,
    kind_filter: Option<&[NodeKind]>,
    metric: VectorMetric,
) -> Result<Vec<Neighbor>, String> {
    check_dim(g)?;
    if query.len() != EMBED_DIM {
        return Err(format!(
            "query dim {} != EMBED_DIM {EMBED_DIM}",
            query.len()
        ));
    }
    if query.iter().any(|x| !x.is_finite()) {
        return Err("non-finite query component".into());
    }
    if g.embeddings.len() != g.node_count() {
        return Err("embedding row count mismatch".into());
    }
    if k == 0 {
        return Ok(Vec::new());
    }
    const BLOCK: usize = 512;
    const _: () = assert!(EMBED_DIM.is_multiple_of(8));
    let cosine = metric == VectorMetric::Cosine;
    let source = if cosine {
        include_str!("../rul/dot8.rl")
    } else {
        include_str!("../rul/l2_8.rl")
    };
    let mut candidates = (0..g.node_count() as u32)
        .filter(|&row| kind_filter.is_none_or(|ks| ks.contains(&g.kind_of(row))))
        .peekable();
    let mut out = Vec::new();
    let mut query_norm = None;
    let mut full_program = None;
    let mut ids = Vec::with_capacity(BLOCK);
    let mut data = vec![0.; 8 * BLOCK];
    let mut repeated = vec![0.; 8 * BLOCK];
    let order =
        |a: &Neighbor, b: &Neighbor| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row));
    while candidates.peek().is_some() {
        // Reserve the first lane once to compute the query's own norm.
        let offset = usize::from(cosine && query_norm.is_none());
        ids.clear();
        ids.extend(candidates.by_ref().take(BLOCK - offset));
        let n = (ids.len() + offset).next_power_of_two().max(8);
        let tail;
        let program = if n == BLOCK {
            if full_program.is_none() {
                full_program = Some(host.program(source.replace("__N__", &n.to_string()))?);
            }
            full_program
                .as_ref()
                .expect("initialized full block program")
        } else {
            tail = host.program(source.replace("__N__", &n.to_string()))?;
            &tail
        };
        let mut scores = vec![0.; n];
        let mut norms = vec![0.; n];
        for d in (0..EMBED_DIM).step_by(8) {
            for j in 0..8 {
                let q = f64::from(query[d + j]);
                repeated[j * n..(j + 1) * n].fill(q);
                if offset == 1 {
                    data[j * n] = q;
                }
            }
            for (i, &row) in ids.iter().enumerate() {
                let v = g.embedding_of(row);
                for j in 0..8 {
                    data[j * n + i + offset] = f64::from(v[d + j]);
                }
            }
            accumulate8(host, program, &mut scores, &data, &repeated)?;
            if cosine {
                accumulate8(host, program, &mut norms, &data, &data)?;
            }
        }
        if offset == 1 {
            query_norm = Some(norms[0]);
        }
        for (i, &row) in ids.iter().enumerate() {
            let j = i + offset;
            let distance = match query_norm {
                Some(nb) if nb == 0. || norms[j] == 0. => 1.,
                Some(nb) => 1. - scores[j] / (norms[j].sqrt() * nb.sqrt()),
                None => scores[j],
            };
            out.push(Neighbor { row, distance });
        }
        // Amortize selection across blocks when k itself is large.
        if out.len() > k.saturating_mul(2) {
            out.select_nth_unstable_by(k, order);
            out.truncate(k);
        }
    }
    out.sort_unstable_by(order);
    out.truncate(k);
    Ok(out)
}

/// Stream incident rows from the two adjacency indexes. Rul selects
/// endpoints by kind. The host schedules levels and deduplicates nodes.
pub fn expand_rul(
    host: &mut RulHost,
    g: &CodeGraph,
    seeds: &[u32],
    hops: usize,
    edge_kinds: Option<&[EdgeKind]>,
) -> Result<Vec<u32>, String> {
    const BLOCK: usize = 256;
    let n_nodes = g.node_count();
    let mut seen = vec![0u64; n_nodes.div_ceil(64)];
    let mut out = Vec::with_capacity(seeds.len().min(n_nodes));
    let mut frontier = Vec::with_capacity(seeds.len());
    for &seed in seeds {
        if seed as usize >= n_nodes {
            return Err(format!("invalid seed node {seed}"));
        }
        let idx = (seed as usize) >> 6;
        let bit = 1u64 << (seed & 63);
        if (seen[idx] & bit) == 0 {
            seen[idx] |= bit;
            out.push(seed);
            frontier.push(seed);
        }
    }
    let mut source = include_str!("../rul/expand.rl").replace("__N__", &BLOCK.to_string());
    for kind in [
        EdgeKind::Calls,
        EdgeKind::Imports,
        EdgeKind::Uses,
        EdgeKind::Inherits,
    ] {
        let id = kind as usize;
        let allowed = edge_kinds.is_none_or(|ks| ks.contains(&kind));
        // The sentinel cannot equal a dictionary id.
        source = source.replace(&format!("__K{id}__"), &id_lit(if allowed { id } else { 4 }));
    }
    let program = host.program(source)?;
    for _ in 0..hops {
        if frontier.is_empty() {
            break;
        }
        let mut next = Vec::new();
        let mut rows = frontier
            .iter()
            .flat_map(|&f| g.out_adj[f as usize].iter().chain(&g.in_adj[f as usize]))
            .peekable();
        while rows.peek().is_some() {
            let mut kinds = [0.; BLOCK];
            let mut endpoints = [0.; BLOCK];
            for (i, &(kind, node)) in rows.by_ref().take(BLOCK).enumerate() {
                kinds[i] = f64::from(kind);
                endpoints[i] = f64::from(node) + 1.;
            }
            let selected = program.execute_column(&[&kinds, &endpoints])?;
            host.runs += 1;
            host.row_visits += BLOCK as u64;
            if selected.len() != BLOCK {
                return Err("unexpected expansion length".into());
            }
            for value in selected {
                if value != 0. {
                    let node = (value - 1.) as u32;
                    let idx = (node as usize) >> 6;
                    let bit = 1u64 << (node & 63);
                    if (seen[idx] & bit) == 0 {
                        seen[idx] |= bit;
                        out.push(node);
                        next.push(node);
                    }
                }
            }
        }
        frontier = next;
    }
    out.sort_unstable();
    Ok(out)
}

/// `nearest_rul` → `expand_rul`, one call: the Rul port of
/// [`CodeGraph::semantic_blast_radius`].
pub fn semantic_blast_radius_rul(
    host: &mut RulHost,
    g: &CodeGraph,
    query: &[f32],
    k: usize,
    hops: usize,
) -> Result<BlastRadius, String> {
    let seeds = nearest_rul(host, g, query, k, None, VectorMetric::Cosine)?;
    let seed_ids: Vec<u32> = seeds.iter().map(|n| n.row).collect();
    let nodes = expand_rul(host, g, &seed_ids, hops, None)?;
    Ok(BlastRadius { seeds, nodes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ingest_dir, NodeKind};
    use std::fs;
    use std::path::PathBuf;

    fn write_cycle_fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rulite-codegraph-rulhost-{}-{tag}",
            std::process::id()
        ));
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

    fn find(g: &CodeGraph, kind: NodeKind, name: &str) -> u32 {
        (0..g.node_count() as u32)
            .find(|&n| g.kind_of(n) == kind && g.name_of(n) == name)
            .unwrap_or_else(|| panic!("node {kind:?} {name} not found"))
    }

    /// GATE (fixture): the Rul-computed report is EXACTLY the
    /// oracle report — every fan count, every coupling entry,
    /// every module stat, bit for bit.
    #[test]
    fn rul_report_exact_vs_oracle_fixture() {
        let dir = write_cycle_fixture("gate");
        let g = ingest_dir(&dir).unwrap();
        let mut host = RulHost::new();
        let rul = build_report_rul(&mut host, &g).unwrap();
        let oracle = crate::arcade::build_report(&g);
        assert_eq!(rul, oracle);
        assert!(host.runs > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// GATE (fixture): Rul nearest (both metrics, with and
    /// without the kind filter) is exactly the oracle nearest —
    /// same rows, bit-identical f64 distances.
    #[test]
    fn rul_nearest_exact_vs_oracle_fixture() {
        let dir = write_cycle_fixture("nearest");
        let g = ingest_dir(&dir).unwrap();
        let q = CodeGraph::embed_text("ping cycle call entry");
        let mut host = RulHost::new();
        for metric in [VectorMetric::Cosine, VectorMetric::L2Squared] {
            let got = nearest_rul(&mut host, &g, &q, 4, None, metric).unwrap();
            let want = g.nearest_with_metric(&q, 4, None, metric).unwrap();
            assert_eq!(got, want, "metric {metric:?}");
            let got_f =
                nearest_rul(&mut host, &g, &q, 3, Some(&[NodeKind::Function]), metric).unwrap();
            let want_f = g
                .nearest_with_metric(&q, 3, Some(&[NodeKind::Function]), metric)
                .unwrap();
            assert_eq!(got_f, want_f, "metric {metric:?} filtered");
        }
        let bad = vec![f32::INFINITY; EMBED_DIM];
        assert!(nearest_rul(&mut host, &g, &bad, 1, None, VectorMetric::Cosine).is_err());
        assert!(
            nearest_rul(&mut host, &g, &q, 1, Some(&[]), VectorMetric::Cosine)
                .unwrap()
                .is_empty()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_expand_multiple_blocks() {
        let dir = write_cycle_fixture("blocks");
        let source: String = (0..520)
            .map(|i| format!("pub fn caller_{i}() {{\n ping_cycle();\n}}\n"))
            .collect();
        fs::write(dir.join("crates/aa/src/callers.rs"), source).unwrap();
        let g = ingest_dir(&dir).unwrap();
        for metric in [VectorMetric::Cosine, VectorMetric::L2Squared] {
            for q in [
                vec![0.; EMBED_DIM],
                CodeGraph::embed_text("caller_1"),
                (0..EMBED_DIM)
                    .map(|d| ((d * 37 % 101) as f32 - 50.) / 13.)
                    .collect(),
            ] {
                let mut host = RulHost::new();
                let got = nearest_rul(&mut host, &g, &q, usize::MAX, None, metric).unwrap();
                assert_eq!(
                    got,
                    g.nearest_with_metric(&q, usize::MAX, None, metric).unwrap()
                );
                assert!(host.runs <= 64);
                assert_eq!(
                    nearest_rul(&mut host, &g, &q, 5, None, metric).unwrap(),
                    got[..5]
                );
            }
        }
        let seed = find(&g, NodeKind::Function, "ping_cycle");
        let mut host = RulHost::new();
        let kinds = Some(&[EdgeKind::Calls][..]);
        let out = expand_rul(&mut host, &g, &[seed], 1, kinds).unwrap();
        assert_eq!(out, g.expand(&[seed], 1, kinds));
        assert!(out.len() > 512);
        assert_eq!((host.runs, host.row_visits), (3, 768));
        fs::remove_dir_all(dir).unwrap();
    }

    /// GATE (fixture): Rul BFS expansion equals oracle expand
    /// for hops 0..=2, with and without a kind filter.
    #[test]
    fn rul_expand_exact_vs_oracle_fixture() {
        let dir = write_cycle_fixture("expand");
        let g = ingest_dir(&dir).unwrap();
        let entry = find(&g, NodeKind::Function, "entry_point");
        let mut host = RulHost::new();
        for hops in 0..=2usize {
            assert_eq!(
                expand_rul(&mut host, &g, &[entry], hops, None).unwrap(),
                g.expand(&[entry], hops, None),
                "hops {hops}"
            );
            assert_eq!(
                expand_rul(&mut host, &g, &[entry], hops, Some(&[EdgeKind::Calls])).unwrap(),
                g.expand(&[entry], hops, Some(&[EdgeKind::Calls])),
                "hops {hops} calls-only"
            );
        }
        let mut bounded = RulHost::new();
        let seeds = [entry, entry];
        assert_eq!(
            expand_rul(&mut bounded, &g, &seeds, 1, None).unwrap(),
            g.expand(&seeds, 1, None)
        );
        assert_eq!((bounded.runs, bounded.row_visits), (1, 256));
        assert!(expand_rul(&mut host, &g, &[u32::MAX], 1, None).is_err());
        for kinds in [
            &[][..],
            &[EdgeKind::Calls, EdgeKind::Uses, EdgeKind::Calls][..],
        ] {
            assert_eq!(
                expand_rul(&mut host, &g, &seeds, 10, Some(kinds)).unwrap(),
                g.expand(&seeds, 10, Some(kinds))
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// GATE (dogfood): the Rul report over THIS REPO is exactly
    /// the oracle report — this is the issue-#104 hard gate; a
    /// mismatch here blocks, no rounding. Rul nearest on the
    /// standard query must return exactly the oracle's top-k
    /// rows and distances, including the order of tied neighbors.
    #[test]
    fn rul_report_and_nearest_exact_vs_oracle_dogfood() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let g = ingest_dir(&root).unwrap();
        assert!(
            g.node_count() > 100,
            "dogfood graph too small: {}",
            g.node_count()
        );
        let mut host = RulHost::new();
        let rul = build_report_rul(&mut host, &g).unwrap();
        let oracle = crate::arcade::build_report(&g);
        assert_eq!(rul.node_fans, oracle.node_fans, "fan-in/out mismatch");
        assert_eq!(rul.coupling, oracle.coupling, "coupling mismatch");
        assert_eq!(rul.modules, oracle.modules, "module stats mismatch");
        assert_eq!(rul, oracle, "full report mismatch");
        eprintln!(
            "dogfood rul report: {} program runs, {} row-visits",
            host.runs, host.row_visits
        );

        // Each lane accumulates dimensions in the exact reference order.
        let q = CodeGraph::embed_text("exact nearest neighbour vector search distance");
        for metric in [VectorMetric::Cosine, VectorMetric::L2Squared] {
            let got = nearest_rul(&mut host, &g, &q, 5, None, metric).unwrap();
            let want = g.nearest_with_metric(&q, 5, None, metric).unwrap();
            assert_eq!(got, want, "dogfood {metric:?} distances and row order");
        }

        // One bounded BFS check on the dogfood graph: a single
        // seed, one hop.
        let seed = g.nearest(&q, 1, None).unwrap()[0].row;
        assert_eq!(
            expand_rul(&mut host, &g, &[seed], 1, None).unwrap(),
            g.expand(&[seed], 1, None),
            "dogfood expand mismatch"
        );
    }

    /// The additive JSON blocks exist, and the oracle-schema
    /// part of the Rul JSON is byte-identical to the oracle
    /// JSON (same report, same deterministic writer).
    #[test]
    fn rul_json_has_stats_complexity_provenance() {
        let dir = write_cycle_fixture("json");
        let g = ingest_dir(&dir).unwrap();
        let mut host = RulHost::new();
        let json = report_json_rul(&mut host, &g).unwrap();
        let oracle_json = crate::arcade::build_report(&g).to_json();
        let head = oracle_json.strip_suffix("}\n").unwrap();
        assert!(
            json.starts_with(head),
            "oracle-schema prefix must be byte-identical"
        );
        assert!(json.contains("\"stats\":{\"degree\":{\"fan_in\":{"));
        assert!(json.contains("\"complexity\":{"));
        assert!(json.contains("\"fan_in_out\":{\"time\":\"O(E) grouped\""));
        assert!(json.contains("\"provenance\":{"));
        assert!(json.contains("\"perf_hotspots\":"));
        assert!(json.contains("\"sccs\":\"rust-oracle (gap"));
        let summary = report_summary_json_rul(&mut host, &g).unwrap();
        assert!(summary.contains("\"perf_hotspots\":["));
        assert!(summary.contains("\"cyclomatic\":"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn segmented_counts_preserve_gaps_and_boundaries() {
        let mut host = RulHost::new();
        let keys = [0, 65535, 65536, 65536, 196608, 196610];
        let mut expected = vec![0; 196611];
        for k in keys {
            expected[k as usize] += 1;
        }
        assert_eq!(host.grouped_count(&keys, expected.len()).unwrap(), expected);
        assert_eq!((host.runs, host.row_visits), (3, 6));
        assert!(host.grouped_count(&[-1], 4).is_err());
        assert!(host.grouped_count(&[65536], 65536).is_err());
        assert!(host.grouped_count(&[0], 0).is_err());
    }

    /// P2c gate (#108): the grouped single-pass report is
    /// EXACTLY the per-group program report and the oracle
    /// report, and its row-visits are ~O(E) per family instead
    /// of O(V * E).
    #[test]
    fn grouped_report_exact_and_cheap() {
        let dir = write_cycle_fixture("grouped");
        let g = ingest_dir(&dir).unwrap();
        let oracle = crate::arcade::build_report(&g);

        let mut h1 = RulHost::new();
        let per_group = build_report_rul(&mut h1, &g).unwrap();
        assert_eq!(per_group, oracle);

        let mut h2 = RulHost::new();
        let grouped = build_report_rul_grouped(&mut h2, &g).unwrap();
        assert_eq!(grouped, oracle, "grouped report must equal the oracle");
        assert_eq!(grouped, per_group);

        let e = g.edge_count() as u64;
        let v = g.node_count() as u64;
        let scored_fns = oracle
            .node_fans
            .iter()
            .filter(|f| {
                f.kind == "function"
                    && (f.cyclomatic > 0 || f.cognitive > 0 || f.max_loop_depth > 0)
            })
            .count() as u64;
        // 8 grouped count passes (7*E + V) + 1 perf_hotspot SIMD pass over scored functions.
        assert!(
            h2.runs <= 9,
            "grouped path must be a constant number of passes, got {} runs",
            h2.runs
        );
        assert_eq!(h2.row_visits, 7 * e + v + scored_fns);
        assert!(
            h2.row_visits < h1.row_visits,
            "grouped visits {} must beat per-group visits {}",
            h2.row_visits,
            h1.row_visits
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
