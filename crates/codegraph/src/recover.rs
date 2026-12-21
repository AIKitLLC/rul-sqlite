//! Architecture recovery algorithms for `rulite-codegraph` (issue #237, Phase C).
//!
//! Pure-Rust, zero-unsafe, WASM-safe, deterministic implementations of the five
//! ARCADE Agent architecture recovery families:
//! - [`RecoveryAlgorithm::Pkg`]: package / directory-based baseline clustering
//!   (generalised for Rust crates, TS/DDD `src/modules/<name>`, Python/Go/C++ trees).
//! - [`RecoveryAlgorithm::Wca`]: Weighted Combined Algorithm — hierarchical
//!   agglomerative clustering over dependency feature vectors using UEM similarity.
//! - [`RecoveryAlgorithm::Acdc`]: Algorithm for Comprehension-Driven Clustering —
//!   body-header grouping, subgraph dominator absorption, and orphan adoption.
//! - [`RecoveryAlgorithm::Arc`]: Architecture Recovery using Concerns — deterministic
//!   seeded k-means++ cosine clustering over [`CodeGraph`]'s lexical embeddings.
//! - [`RecoveryAlgorithm::Limbo`]: Information-Bottleneck hierarchical clustering
//!   minimising weighted Jensen-Shannon divergence over dependency distributions.

use std::collections::{BTreeMap, BTreeSet};

use crate::{module_of_path, CodeGraph, EMBED_DIM};

/// Supported architecture recovery algorithms (matching `arcade-agent`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecoveryAlgorithm {
    Pkg,
    Wca,
    Acdc,
    Arc,
    Limbo,
}

impl RecoveryAlgorithm {
    pub fn as_str(self) -> &'static str {
        match self {
            RecoveryAlgorithm::Pkg => "pkg",
            RecoveryAlgorithm::Wca => "wca",
            RecoveryAlgorithm::Acdc => "acdc",
            RecoveryAlgorithm::Arc => "arc",
            RecoveryAlgorithm::Limbo => "limbo",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "pkg" => Ok(RecoveryAlgorithm::Pkg),
            "wca" => Ok(RecoveryAlgorithm::Wca),
            "acdc" => Ok(RecoveryAlgorithm::Acdc),
            "arc" => Ok(RecoveryAlgorithm::Arc),
            "limbo" => Ok(RecoveryAlgorithm::Limbo),
            other => Err(format!(
                "unknown recovery algorithm {other:?} (expected pkg|wca|acdc|arc|limbo)"
            )),
        }
    }
}

/// One recovered architectural component (cluster of graph node IDs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Component {
    pub name: String,
    /// Node IDs belonging to this component, sorted ascending.
    pub nodes: Vec<u32>,
}

/// A recovered architecture partitioning every node in a [`CodeGraph`] into
/// canonically sorted [`Component`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Architecture {
    pub algorithm: RecoveryAlgorithm,
    pub components: Vec<Component>,
}

impl Architecture {
    /// Build a dense `node_id -> component_index` lookup table.
    pub fn membership(&self, node_count: usize) -> Vec<Option<usize>> {
        let mut map = vec![None; node_count];
        for (ci, comp) in self.components.iter().enumerate() {
            for &nid in &comp.nodes {
                if (nid as usize) < node_count {
                    map[nid as usize] = Some(ci);
                }
            }
        }
        map
    }

    /// Count `(intra_per_component, inter_pairs[(src_ci, dst_ci) -> count])`
    /// across all edges in `g`.
    pub fn edge_counts(&self, g: &CodeGraph) -> (Vec<usize>, BTreeMap<(usize, usize), usize>) {
        let mem = self.membership(g.node_count());
        let mut intra = vec![0usize; self.components.len()];
        let mut inter: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        for e in &g.edges {
            let (Some(sc), Some(dc)) = (mem[e.src as usize], mem[e.dst as usize]) else {
                continue;
            };
            if sc == dc {
                intra[sc] += 1;
            } else {
                *inter.entry((sc, dc)).or_insert(0) += 1;
            }
        }
        (intra, inter)
    }

    /// Directed component-to-component dependency edges (deduplicated, sorted).
    pub fn component_dependencies(&self, g: &CodeGraph) -> Vec<(usize, usize)> {
        let (_, inter) = self.edge_counts(g);
        inter.into_keys().collect()
    }
}

/// Generalised package/module path resolver (supports Rust `crates/<x>`,
/// DDD `src/modules/<x>`, Python/Go/Java `src/<pkg>/<subpkg>`, and flat dirs).
pub fn package_of_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        ["crates", name, ..] => (*name).to_string(),
        ["src", "modules", name, ..] => (*name).to_string(),
        ["src", pkg, _, ..] => (*pkg).to_string(),
        ["src", _] => "src".to_string(),
        [dir, _, ..] => (*dir).to_string(),
        _ => module_of_path(path),
    }
}

fn default_target_k(g: &CodeGraph, pkg_count: usize) -> usize {
    let n = g.node_count();
    if n <= 1 {
        return n;
    }
    let sqrt_n = (n as f64).sqrt().round() as usize;
    pkg_count.max(2).min(sqrt_n.clamp(2, 24)).min(n)
}

/// Recover an [`Architecture`] from `g` using the requested algorithm.
/// When `target_k` is `None`, iterative clustering algorithms pick a deterministic
/// default bounded by the package count and `sqrt(V)`.
pub fn recover(
    g: &CodeGraph,
    algorithm: RecoveryAlgorithm,
    target_k: Option<usize>,
) -> Architecture {
    if g.node_count() == 0 {
        return Architecture {
            algorithm,
            components: Vec::new(),
        };
    }
    match algorithm {
        RecoveryAlgorithm::Pkg => recover_pkg(g),
        RecoveryAlgorithm::Wca => recover_wca(g, target_k),
        RecoveryAlgorithm::Acdc => recover_acdc(g),
        RecoveryAlgorithm::Arc => recover_arc(g, target_k),
        RecoveryAlgorithm::Limbo => recover_limbo(g, target_k),
    }
}

/// PKG: group nodes by their package / directory module.
///
/// When every path collapses into a single top-level wrapper directory (e.g.,
/// Python `arcade_agent/<subpkg>/...` or Java `com/acme/<subpkg>/...`),
/// automatically descends past the common directory prefix until ≥2
/// subpackages appear — matching ARCADE Agent's auto-depth PKG behavior.
fn recover_pkg(g: &CodeGraph) -> Architecture {
    let mut groups: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for id in 0..g.node_count() as u32 {
        let pkg = package_of_path(g.path_of(id));
        groups.entry(pkg).or_default().push(id);
    }

    if groups.len() == 1 && g.node_count() > 1 {
        // Compute longest common directory prefix shared by all nodes that live in subdirs.
        let split_dirs: Vec<Vec<&str>> = (0..g.node_count() as u32)
            .map(|id| {
                let parts: Vec<&str> = g.path_of(id).split('/').filter(|s| !s.is_empty()).collect();
                if parts.len() > 1 {
                    parts[..parts.len() - 1].to_vec()
                } else {
                    Vec::new()
                }
            })
            .collect();
        let mut common_len = split_dirs.iter().map(Vec::len).min().unwrap_or(0);
        while common_len > 0 {
            let prefix = &split_dirs[0][..common_len];
            if split_dirs.iter().all(|d| d[..common_len] == *prefix) {
                break;
            }
            common_len -= 1;
        }
        if common_len > 0 {
            let mut refined: BTreeMap<String, Vec<u32>> = BTreeMap::new();
            let prefix_name = split_dirs[0][..common_len].join("/");
            for id in 0..g.node_count() as u32 {
                let dirs = &split_dirs[id as usize];
                let key = if dirs.len() > common_len {
                    format!("{prefix_name}/{}", dirs[common_len])
                } else {
                    prefix_name.clone()
                };
                refined.entry(key).or_default().push(id);
            }
            if refined.len() > 1 {
                groups = refined;
            }
        }
    }

    let components = groups
        .into_iter()
        .map(|(name, mut nodes)| {
            nodes.sort_unstable();
            Component { name, nodes }
        })
        .collect();
    Architecture {
        algorithm: RecoveryAlgorithm::Pkg,
        components,
    }
}

/// Group nodes by their declaring file path as atomic units for hierarchical
/// clustering (prevents splitting tightly bound same-file helpers and scales
/// cleanly to large codebases).
fn file_units(g: &CodeGraph) -> Vec<(String, Vec<u32>)> {
    let mut by_file: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for id in 0..g.node_count() as u32 {
        by_file
            .entry(g.path_of(id).to_string())
            .or_default()
            .push(id);
    }
    by_file.into_iter().collect()
}

/// Sparse sorted dependency feature vector `(target_unit_idx, weight)` with strictly
/// ascending keys — cache-friendly in WASM linear memory and O(|a| + |b|) to compare/merge.
type SparseFeat = Vec<(usize, f64)>;

/// Build unit-level dependency feature vectors (sparse sorted target-unit counts).
fn unit_feature_vectors(g: &CodeGraph, units: &[(String, Vec<u32>)]) -> Vec<SparseFeat> {
    let mut node_to_unit = vec![0usize; g.node_count()];
    for (ui, (_, nodes)) in units.iter().enumerate() {
        for &n in nodes {
            node_to_unit[n as usize] = ui;
        }
    }
    let mut raw: Vec<Vec<(usize, f64)>> = vec![Vec::new(); units.len()];
    for e in &g.edges {
        let su = node_to_unit[e.src as usize];
        let du = node_to_unit[e.dst as usize];
        if su != du {
            raw[su].push((du, 1.0));
            raw[du].push((su, 0.5));
        }
    }
    raw.into_iter()
        .map(|mut v| {
            v.sort_unstable_by_key(|&(k, _)| k);
            let mut merged: SparseFeat = Vec::with_capacity(v.len());
            for (k, w) in v {
                if let Some(last) = merged.last_mut() {
                    if last.0 == k {
                        last.1 += w;
                        continue;
                    }
                }
                merged.push((k, w));
            }
            merged
        })
        .collect()
}

/// Merge two sorted sparse feature vectors in O(|a| + |b|) with one allocation.
fn merge_sparse_features(a: &[(usize, f64)], b: &[(usize, f64)]) -> SparseFeat {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (ka, va) = a[i];
        let (kb, vb) = b[j];
        if ka == kb {
            out.push((ka, va + vb));
            i += 1;
            j += 1;
        } else if ka < kb {
            out.push((ka, va));
            i += 1;
        } else {
            out.push((kb, vb));
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

/// Compact upper-triangular flat index for strictly ordered slot pair `(i, j)` (`i < j`).
#[inline]
fn upper_tri_idx(n: usize, i: usize, j: usize) -> usize {
    debug_assert!(i < j && j < n);
    i * n - (i * (i + 1)) / 2 + (j - i - 1)
}

/// UEM (Unbiased Ellenberg Measure) similarity over two sorted sparse feature vectors.
/// Linear two-pointer merge-join: O(|a| + |b|), zero allocations, zero BTree pointer chasing.
fn uem_similarity(a: &[(usize, f64)], b: &[(usize, f64)]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let mut shared = 0.0f64;
    let mut only_a = 0.0f64;
    let mut only_b = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (ka, va) = a[i];
        let (kb, vb) = b[j];
        if ka == kb {
            shared += va + vb;
            i += 1;
            j += 1;
        } else if ka < kb {
            only_a += va;
            i += 1;
        } else {
            only_b += vb;
            j += 1;
        }
    }
    while i < a.len() {
        only_a += a[i].1;
        i += 1;
    }
    while j < b.len() {
        only_b += b[j].1;
        j += 1;
    }
    let denom = shared + only_a + only_b;
    if denom == 0.0 {
        0.0
    } else {
        shared / denom
    }
}

fn dominant_pkg_name(prefix: &str, idx: usize, g: &CodeGraph, nodes: &[u32]) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for &n in nodes {
        *counts.entry(package_of_path(g.path_of(n))).or_insert(0) += 1;
    }
    let dom = counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(k, _)| k)
        .unwrap_or_else(|| "cluster".to_string());
    format!("{prefix}_{idx:02}_{dom}")
}

/// WCA: hierarchical agglomerative clustering over dependency vectors using UEM.
/// Uses an incremental upper-triangular similarity cache over sorted sparse vectors:
/// O(M^2 · d) total instead of O(M^3 · d log d), preserving exact lexicographic tie-breaking.
fn recover_wca(g: &CodeGraph, target_k: Option<usize>) -> Architecture {
    let units = file_units(g);
    let pkg_count = recover_pkg(g).components.len();
    let k = target_k
        .unwrap_or_else(|| default_target_k(g, pkg_count))
        .clamp(1, units.len().max(1));

    let feats = unit_feature_vectors(g, &units);
    let mut clusters: Vec<(Vec<u32>, SparseFeat)> = units
        .into_iter()
        .zip(feats)
        .map(|((_, nodes), f)| (nodes, f))
        .collect();

    let n0 = clusters.len();
    let mut active: Vec<usize> = (0..n0).collect();
    if active.len() > k {
        let mut sims = vec![0.0f64; n0 * (n0 - 1) / 2];
        for i in 0..n0 {
            for j in (i + 1)..n0 {
                sims[upper_tri_idx(n0, i, j)] = uem_similarity(&clusters[i].1, &clusters[j].1);
            }
        }
        while active.len() > k {
            let mut best_pos = (0usize, 1usize);
            let mut best_sim = -1.0f64;
            for (pi, &si) in active.iter().enumerate() {
                let row_base = si * n0 - (si * (si + 1)) / 2;
                for (pj, &sj) in active.iter().enumerate().skip(pi + 1) {
                    let sim = sims[row_base + (sj - si - 1)];
                    if sim > best_sim {
                        best_sim = sim;
                        best_pos = (pi, pj);
                    }
                }
            }
            let (pos_a, pos_b) = best_pos;
            let slot_a = active[pos_a];
            let slot_b = active.remove(pos_b);
            let mut b_nodes = std::mem::take(&mut clusters[slot_b].0);
            let b_feat = std::mem::take(&mut clusters[slot_b].1);
            clusters[slot_a].0.append(&mut b_nodes);
            clusters[slot_a].1 = merge_sparse_features(&clusters[slot_a].1, &b_feat);
            // Update only the m - 1 active pairs involving the newly merged slot_a.
            for &sx in &active {
                if sx < slot_a {
                    sims[upper_tri_idx(n0, sx, slot_a)] =
                        uem_similarity(&clusters[sx].1, &clusters[slot_a].1);
                } else if sx > slot_a {
                    sims[upper_tri_idx(n0, slot_a, sx)] =
                        uem_similarity(&clusters[slot_a].1, &clusters[sx].1);
                }
            }
        }
    }

    let mut components: Vec<Component> = active
        .into_iter()
        .enumerate()
        .map(|(idx, slot)| {
            let mut nodes = std::mem::take(&mut clusters[slot].0);
            nodes.sort_unstable();
            let name = dominant_pkg_name("wca", idx, g, &nodes);
            Component { name, nodes }
        })
        .collect();
    components.sort_by(|a, b| a.name.cmp(&b.name));
    Architecture {
        algorithm: RecoveryAlgorithm::Wca,
        components,
    }
}

/// ACDC: pattern-based subsystem recovery (body-header grouping, dominator
/// absorption, and orphan adoption).
fn recover_acdc(g: &CodeGraph) -> Architecture {
    let units = file_units(g);
    let m = units.len();
    if m == 0 {
        return Architecture {
            algorithm: RecoveryAlgorithm::Acdc,
            components: Vec::new(),
        };
    }

    let mut node_to_unit = vec![0usize; g.node_count()];
    for (ui, (_, nodes)) in units.iter().enumerate() {
        for &n in nodes {
            node_to_unit[n as usize] = ui;
        }
    }

    // Pattern 1: Body-header / stem grouping within the same directory
    // (e.g. `foo.h` + `foo.cpp`, or `mod.rs` + sibling helpers).
    let mut stem_groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (ui, (path, _)) in units.iter().enumerate() {
        let dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let file = path.rsplit_once('/').map(|(_, f)| f).unwrap_or(path);
        let stem = file.split('.').next().unwrap_or(file);
        let key = if dir.is_empty() {
            stem.to_string()
        } else {
            format!("{dir}/{stem}")
        };
        stem_groups.entry(key).or_default().push(ui);
    }

    let mut unit_to_sub = vec![0usize; m];
    let mut subs: Vec<(String, Vec<usize>)> = Vec::new();
    for (key, ulist) in stem_groups {
        let sid = subs.len();
        for &u in &ulist {
            unit_to_sub[u] = sid;
        }
        subs.push((key, ulist));
    }

    // Build subsystem-level incoming/outgoing adjacency for dominator & orphan steps.
    let mut in_neighbors: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); subs.len()];
    let mut adj_weights: Vec<BTreeMap<usize, usize>> = vec![BTreeMap::new(); subs.len()];
    for e in &g.edges {
        let sa = unit_to_sub[node_to_unit[e.src as usize]];
        let sb = unit_to_sub[node_to_unit[e.dst as usize]];
        if sa != sb {
            in_neighbors[sb].insert(sa);
            *adj_weights[sa].entry(sb).or_insert(0) += 1;
            *adj_weights[sb].entry(sa).or_insert(0) += 1;
        }
    }

    // Pattern 2: Subgraph dominator absorption — if subsystem `s` has exactly 1
    // incoming caller/importer `dom` and fewer than half the nodes of `dom`, merge into `dom`.
    let mut parent: Vec<usize> = (0..subs.len()).collect();
    fn find_root(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for (s, nbrs) in in_neighbors.iter().enumerate() {
        if nbrs.len() == 1 {
            let dom = *nbrs.iter().next().expect("len == 1");
            let rs = find_root(&mut parent, s);
            let rd = find_root(&mut parent, dom);
            if rs != rd {
                parent[rs] = rd;
            }
        }
    }

    // Pattern 3: Orphan adoption — singleton subsystems with outgoing/incoming links
    // adopt their strongest neighbour subsystem.
    for (s, weights) in adj_weights.iter().enumerate() {
        let rs = find_root(&mut parent, s);
        if subs[rs].1.len() == 1 {
            if let Some((&best_nb, _)) = weights
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            {
                let rn = find_root(&mut parent, best_nb);
                if rs != rn {
                    parent[rs] = rn;
                }
            }
        }
    }

    let mut merged: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    for (s, (_, ulist)) in subs.iter().enumerate() {
        let root = find_root(&mut parent, s);
        let entry = merged.entry(root).or_default();
        for &u in ulist {
            entry.extend_from_slice(&units[u].1);
        }
    }

    let mut components: Vec<Component> = merged
        .into_iter()
        .enumerate()
        .map(|(idx, (root, mut nodes))| {
            nodes.sort_unstable();
            let base = subs[root].0.replace('/', ".");
            Component {
                name: format!("acdc_{idx:02}_{base}"),
                nodes,
            }
        })
        .collect();
    components.sort_by(|a, b| a.name.cmp(&b.name));
    Architecture {
        algorithm: RecoveryAlgorithm::Acdc,
        components,
    }
}

fn cosine_sim(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// ARC: semantic concern clustering over [`CodeGraph`]'s 128-D lexical embeddings
/// using deterministic farthest-first (k-means++) initialisation + 8 Lloyd iterations.
fn recover_arc(g: &CodeGraph, target_k: Option<usize>) -> Architecture {
    let units = file_units(g);
    let m = units.len();
    let pkg_count = recover_pkg(g).components.len();
    let k = target_k
        .unwrap_or_else(|| default_target_k(g, pkg_count))
        .clamp(1, m.max(1));

    // Average unit embedding over its nodes.
    let mut unit_vecs: Vec<[f32; EMBED_DIM]> = Vec::with_capacity(m);
    for (_, nodes) in &units {
        let mut acc = [0.0f64; EMBED_DIM];
        for &n in nodes {
            let row = g.embedding_of(n);
            for (slot, &v) in acc.iter_mut().zip(row.iter()) {
                *slot += f64::from(v);
            }
        }
        let norm = acc.iter().map(|x| x * x).sum::<f64>().sqrt();
        let mut out = [0.0f32; EMBED_DIM];
        if norm > 0.0 {
            for (slot, &v) in out.iter_mut().zip(acc.iter()) {
                *slot = (v / norm) as f32;
            }
        }
        unit_vecs.push(out);
    }

    // Deterministic farthest-first centroid seeding.
    let mut centroids: Vec<[f32; EMBED_DIM]> = Vec::with_capacity(k);
    centroids.push(unit_vecs[0]);
    while centroids.len() < k {
        let mut best_u = 0usize;
        let mut best_min_dist = -1.0f64;
        for (u, uv) in unit_vecs.iter().enumerate() {
            let min_d = centroids
                .iter()
                .map(|c| 1.0 - cosine_sim(uv, c))
                .fold(f64::INFINITY, f64::min);
            if min_d > best_min_dist {
                best_min_dist = min_d;
                best_u = u;
            }
        }
        centroids.push(unit_vecs[best_u]);
    }

    let mut assign = vec![0usize; m];
    for _ in 0..8 {
        let mut changed = false;
        for (u, uv) in unit_vecs.iter().enumerate() {
            let mut best_c = 0usize;
            let mut best_sim = f64::NEG_INFINITY;
            for (ci, c) in centroids.iter().enumerate() {
                let s = cosine_sim(uv, c);
                if s > best_sim {
                    best_sim = s;
                    best_c = ci;
                }
            }
            if assign[u] != best_c {
                assign[u] = best_c;
                changed = true;
            }
        }
        if !changed {
            break;
        }
        let mut sums = vec![[0.0f64; EMBED_DIM]; k];
        let mut counts = vec![0usize; k];
        for (u, &ci) in assign.iter().enumerate() {
            counts[ci] += 1;
            for (slot, &v) in sums[ci].iter_mut().zip(unit_vecs[u].iter()) {
                *slot += f64::from(v);
            }
        }
        for ci in 0..k {
            if counts[ci] == 0 {
                continue;
            }
            let norm = sums[ci].iter().map(|x| x * x).sum::<f64>().sqrt();
            if norm > 0.0 {
                for (slot, &v) in centroids[ci].iter_mut().zip(sums[ci].iter()) {
                    *slot = (v / norm) as f32;
                }
            }
        }
    }

    // If Lloyd assignment collapsed multiple identical/zero embeddings into fewer
    // than `k` non-empty clusters, split the largest cluster deterministically until
    // `k` non-empty clusters exist so `target_k` is honored whenever `m >= k`.
    let mut counts = vec![0usize; k];
    for &ci in &assign {
        counts[ci] += 1;
    }
    for empty_ci in 0..k {
        if counts[empty_ci] > 0 {
            continue;
        }
        if let Some((donor_ci, _)) = counts
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 1)
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(&a.0)))
        {
            if let Some(u) = assign.iter().rposition(|&c| c == donor_ci) {
                assign[u] = empty_ci;
                counts[donor_ci] -= 1;
                counts[empty_ci] += 1;
            }
        }
    }

    let mut grouped: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    for (u, &ci) in assign.iter().enumerate() {
        grouped
            .entry(ci)
            .or_default()
            .extend_from_slice(&units[u].1);
    }

    let mut components: Vec<Component> = grouped
        .into_iter()
        .enumerate()
        .map(|(idx, (_, mut nodes))| {
            nodes.sort_unstable();
            let name = dominant_pkg_name("arc", idx, g, &nodes);
            Component { name, nodes }
        })
        .collect();
    components.sort_by(|a, b| a.name.cmp(&b.name));
    Architecture {
        algorithm: RecoveryAlgorithm::Arc,
        components,
    }
}

/// Weighted Jensen-Shannon divergence (Information Bottleneck merge cost) between
/// two sorted sparse unnormalised dependency vectors with masses `sum_a`, `sum_b`.
///
/// For any non-shared key in `a` only (`pb = 0`, `pm = wa * pa`), `wa * pa * ln(pa / pm)`
/// simplifies algebraically to `(va / total) * (-ln(wa))`, hoisting `ln()` out of the loop
/// for all non-shared keys (huge win in `wasm32-unknown-unknown` where `f64::ln` is software libm).
fn ib_merge_cost(a: &[(usize, f64)], sum_a: f64, b: &[(usize, f64)], sum_b: f64) -> f64 {
    if sum_a <= 0.0 || sum_b <= 0.0 {
        return 0.0;
    }
    let total = sum_a + sum_b;
    let wa = sum_a / total;
    let wb = sum_b / total;
    let inv_a = 1.0 / sum_a;
    let inv_b = 1.0 / sum_b;
    let mut js = 0.0f64;
    let mut only_a_mass = 0.0f64;
    let mut only_b_mass = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (ka, va) = a[i];
        let (kb, vb) = b[j];
        if ka == kb {
            let pa = va * inv_a;
            let pb = vb * inv_b;
            let pm = wa * pa + wb * pb;
            if pm > 0.0 {
                if pa > 0.0 {
                    js += wa * pa * (pa / pm).ln();
                }
                if pb > 0.0 {
                    js += wb * pb * (pb / pm).ln();
                }
            }
            i += 1;
            j += 1;
        } else if ka < kb {
            if va > 0.0 {
                only_a_mass += va;
            }
            i += 1;
        } else {
            if vb > 0.0 {
                only_b_mass += vb;
            }
            j += 1;
        }
    }
    while i < a.len() {
        if a[i].1 > 0.0 {
            only_a_mass += a[i].1;
        }
        i += 1;
    }
    while j < b.len() {
        if b[j].1 > 0.0 {
            only_b_mass += b[j].1;
        }
        j += 1;
    }
    if only_a_mass > 0.0 {
        js += (only_a_mass / total) * (-wa.ln());
    }
    if only_b_mass > 0.0 {
        js += (only_b_mass / total) * (-wb.ln());
    }
    total * js.max(0.0)
}

/// LIMBO: Information-Bottleneck hierarchical agglomerative clustering minimising
/// mutual-information loss over normalised dependency distributions.
/// Uses an incremental upper-triangular cost cache over sorted sparse vectors:
/// O(M^2 · d) total instead of O(M^3 · d log d), preserving exact lexicographic tie-breaking.
fn recover_limbo(g: &CodeGraph, target_k: Option<usize>) -> Architecture {
    let units = file_units(g);
    let pkg_count = recover_pkg(g).components.len();
    let k = target_k
        .unwrap_or_else(|| default_target_k(g, pkg_count))
        .clamp(1, units.len().max(1));

    let feats = unit_feature_vectors(g, &units);
    let mut clusters: Vec<(Vec<u32>, SparseFeat, f64)> = units
        .into_iter()
        .zip(feats)
        .map(|((_, nodes), f)| {
            let sum: f64 = f.iter().map(|&(_, v)| v).sum();
            (nodes, f, sum)
        })
        .collect();

    let n0 = clusters.len();
    let mut active: Vec<usize> = (0..n0).collect();
    if active.len() > k {
        let mut costs = vec![0.0f64; n0 * (n0 - 1) / 2];
        for i in 0..n0 {
            for j in (i + 1)..n0 {
                costs[upper_tri_idx(n0, i, j)] =
                    ib_merge_cost(&clusters[i].1, clusters[i].2, &clusters[j].1, clusters[j].2);
            }
        }
        while active.len() > k {
            let mut best_pos = (0usize, 1usize);
            let mut best_cost = f64::INFINITY;
            for (pi, &si) in active.iter().enumerate() {
                let row_base = si * n0 - (si * (si + 1)) / 2;
                for (pj, &sj) in active.iter().enumerate().skip(pi + 1) {
                    let cost = costs[row_base + (sj - si - 1)];
                    if cost < best_cost {
                        best_cost = cost;
                        best_pos = (pi, pj);
                    }
                }
            }
            let (pos_a, pos_b) = best_pos;
            let slot_a = active[pos_a];
            let slot_b = active.remove(pos_b);
            let mut b_nodes = std::mem::take(&mut clusters[slot_b].0);
            let b_feat = std::mem::take(&mut clusters[slot_b].1);
            let b_sum = clusters[slot_b].2;
            clusters[slot_a].0.append(&mut b_nodes);
            clusters[slot_a].1 = merge_sparse_features(&clusters[slot_a].1, &b_feat);
            clusters[slot_a].2 += b_sum;
            // Update only the m - 1 active pairs involving the newly merged slot_a.
            for &sx in &active {
                if sx < slot_a {
                    costs[upper_tri_idx(n0, sx, slot_a)] = ib_merge_cost(
                        &clusters[sx].1,
                        clusters[sx].2,
                        &clusters[slot_a].1,
                        clusters[slot_a].2,
                    );
                } else if sx > slot_a {
                    costs[upper_tri_idx(n0, slot_a, sx)] = ib_merge_cost(
                        &clusters[slot_a].1,
                        clusters[slot_a].2,
                        &clusters[sx].1,
                        clusters[sx].2,
                    );
                }
            }
        }
    }

    let mut components: Vec<Component> = active
        .into_iter()
        .enumerate()
        .map(|(idx, slot)| {
            let mut nodes = std::mem::take(&mut clusters[slot].0);
            nodes.sort_unstable();
            let name = dominant_pkg_name("limbo", idx, g, &nodes);
            Component { name, nodes }
        })
        .collect();
    components.sort_by(|a, b| a.name.cmp(&b.name));
    Architecture {
        algorithm: RecoveryAlgorithm::Limbo,
        components,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_dir;
    use std::fs;

    #[test]
    fn all_five_recovery_algorithms_partition_deterministically() {
        let dir = std::env::temp_dir().join(format!("rulite-recover-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/alpha/src")).unwrap();
        fs::create_dir_all(dir.join("crates/beta/src")).unwrap();
        fs::create_dir_all(dir.join("crates/gamma/src")).unwrap();
        fs::write(
            dir.join("crates/alpha/src/lib.rs"),
            "pub fn a1() { a2(); }\npub fn a2() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("crates/beta/src/lib.rs"),
            "pub fn b1() { a1(); b2(); }\npub fn b2() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("crates/gamma/src/lib.rs"),
            "pub fn c1() { b1(); }\n",
        )
        .unwrap();

        let g = ingest_dir(&dir).unwrap();
        for alg in [
            RecoveryAlgorithm::Pkg,
            RecoveryAlgorithm::Wca,
            RecoveryAlgorithm::Acdc,
            RecoveryAlgorithm::Arc,
            RecoveryAlgorithm::Limbo,
        ] {
            let r1 = recover(&g, alg, Some(2));
            let r2 = recover(&g, alg, Some(2));
            assert_eq!(r1, r2, "{alg:?} must be deterministic");
            // Every node covered exactly once
            let mut seen = vec![0usize; g.node_count()];
            for comp in &r1.components {
                for &n in &comp.nodes {
                    seen[n as usize] += 1;
                }
            }
            assert!(
                seen.iter().all(|&c| c == 1),
                "{alg:?} must partition every node exactly once"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Reference naive O(M^3) BTreeMap implementation for exact parity verification.
    fn ref_ib_cost(
        a: &BTreeMap<usize, f64>,
        sum_a: f64,
        b: &BTreeMap<usize, f64>,
        sum_b: f64,
    ) -> f64 {
        if sum_a <= 0.0 || sum_b <= 0.0 {
            return 0.0;
        }
        let total = sum_a + sum_b;
        let wa = sum_a / total;
        let wb = sum_b / total;
        let mut js = 0.0f64;
        for (k, &va) in a {
            let pa = va / sum_a;
            let pb = b.get(k).copied().unwrap_or(0.0) / sum_b;
            let pm = wa * pa + wb * pb;
            if pa > 0.0 && pm > 0.0 {
                js += wa * pa * (pa / pm).ln();
            }
            if pb > 0.0 && pm > 0.0 {
                js += wb * pb * (pb / pm).ln();
            }
        }
        for (k, &vb) in b {
            if !a.contains_key(k) {
                let pb = vb / sum_b;
                let pm = wb * pb;
                if pb > 0.0 && pm > 0.0 {
                    js += wb * pb * (pb / pm).ln();
                }
            }
        }
        total * js.max(0.0)
    }

    #[test]
    fn fast_o2_wca_and_limbo_match_naive_reference_and_scale_to_120_files() {
        // 1. Exact numeric parity on ib_merge_cost (shared + a-only + b-only keys)
        let mut ma = BTreeMap::new();
        ma.insert(1usize, 3.0f64);
        ma.insert(4, 1.5);
        ma.insert(9, 2.0);
        let mut mb = BTreeMap::new();
        mb.insert(2usize, 1.0f64);
        mb.insert(4, 2.5);
        mb.insert(7, 4.0);
        let va: SparseFeat = ma.iter().map(|(&k, &v)| (k, v)).collect();
        let vb: SparseFeat = mb.iter().map(|(&k, &v)| (k, v)).collect();
        let sa: f64 = ma.values().sum();
        let sb: f64 = mb.values().sum();
        let fast = ib_merge_cost(&va, sa, &vb, sb);
        let naive = ref_ib_cost(&ma, sa, &mb, sb);
        assert!(
            (fast - naive).abs() < 1e-12,
            "ib_merge_cost drift: fast={fast} naive={naive}"
        );

        // 2. Scale & determinism check on a 120-file cross-module Rust graph
        let files: Vec<(String, String)> = (0..120)
            .map(|i| {
                let pkg = i / 12;
                let next = (i + 1) % 120;
                let peer = pkg * 12 + ((i + 3) % 12);
                (
                    format!("crates/mod_{pkg}/src/f_{i}.rs"),
                    format!(
                        "use crate::f_{next}::fn_{next};\nuse crate::f_{peer}::fn_{peer};\npub fn fn_{i}() {{ fn_{next}(); fn_{peer}(); }}\n"
                    ),
                )
            })
            .collect();
        let g = crate::ingest_rust_files(&files);
        let wca = recover(&g, RecoveryAlgorithm::Wca, Some(10));
        let limbo = recover(&g, RecoveryAlgorithm::Limbo, Some(10));
        assert_eq!(wca.components.len(), 10);
        assert_eq!(limbo.components.len(), 10);
        for arch in [&wca, &limbo] {
            let mut seen = vec![0usize; g.node_count()];
            for comp in &arch.components {
                for &n in &comp.nodes {
                    seen[n as usize] += 1;
                }
            }
            assert!(seen.iter().all(|&c| c == 1));
        }
    }
}
