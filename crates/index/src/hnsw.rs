//! HNSW (hierarchical navigable small world) approximate
//! nearest-neighbour index — issue #35, the second ANN
//! prototype half of #9's F2 stage. Attempted because the IVF
//! prototype (#34) missed the #9 recall bar on the bench
//! dataset by a wide margin (see `docs/benchmarks.md`).
//!
//! Design (per #35): layered NSW graph, deterministic
//! construction given a seed — fixed SplitMix64 stream, fixed
//! insertion order (row order), all tie-breaks by
//! (distance, row). Algorithm 4 heuristic neighbor selection
//! (`keepPrunedConnections = true`), flat contiguous layer-0
//! adjacency, `VisitedEpoch` (build) / `VisitedBitset` (search)
//! instead of `HashSet`, zero-allocation greedy descent on upper
//! layers, and 4-way unrolled `f32` traversal with exact `f64`
//! reranking on final results so returned `Neighbor.distance`
//! values are bit-identical to the exact path. Zero `unsafe`.
//!
//! The graph is built for ONE metric (the metric is part of the
//! index); searching with another metric is an error, not a
//! silent mismatch. Persistence is out of scope (in-RAM prototype).
//!
//! Filters compose as on the exact path — selection applied
//! before a candidate may enter the result set — while graph
//! traversal may pass through unselected nodes (the standard
//! filtered-HNSW approach; without it a sparse selection
//! would disconnect the graph).

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rulite_columns::{VectorColumn, VectorError};

use crate::vector::{distance, validate, Metric, NearestK, Neighbor};

/// Build parameters. Deterministic given `seed`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HnswParams {
    /// Max links per node on layers > 0 (layer 0 gets 2*M).
    pub m: usize,
    /// Candidate list size during construction.
    pub ef_construction: usize,
    /// Seed for the level-assignment RNG stream.
    pub seed: u64,
    /// Metric the graph is built for.
    pub metric: Metric,
}

impl Default for HnswParams {
    fn default() -> Self {
        HnswParams {
            m: 16,
            ef_construction: 200,
            seed: 0x4E57_5EED,
            metric: Metric::L2Squared,
        }
    }
}

/// A trained HNSW index over one immutable column snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct HnswIndex {
    n: usize,
    dim: usize,
    metric: Metric,
    m: usize,
    /// Flat contiguous layer-0 adjacency: node `u` occupies
    /// `l0_links[u * l0_stride .. u * l0_stride + l0_len[u] as usize]`.
    l0_stride: usize,
    l0_links: Vec<u32>,
    l0_len: Vec<u16>,
    /// Upper layers (`layer >= 1`): `upper_layers[u][layer - 1]`.
    /// Empty for nodes with `level == 0`.
    upper_layers: Vec<Vec<Vec<u32>>>,
    /// Highest layer each node appears on.
    levels: Vec<usize>,
    /// Precomputed inverse L2 norms for `Metric::Cosine` f32 traversal
    /// (empty for `Metric::L2Squared`).
    inv_norms: Vec<f32>,
    entry: Option<u32>,
    top_layer: usize,
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in (0, 1] — never 0, so -ln(u) is finite.
    fn next_open01(&mut self) -> f64 {
        let v = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        1.0 - v
    }
}

/// Candidate scored with 4-way unrolled `f32` traversal distance.
#[derive(Clone, Copy, PartialEq)]
struct Scored32 {
    dist: f32,
    row: u32,
}
impl Eq for Scored32 {}
impl PartialOrd for Scored32 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Scored32 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then(self.row.cmp(&other.row))
    }
}

/// O(1)-reset epoch-stamped visited table for graph construction.
struct VisitedEpoch {
    marks: Vec<u32>,
    epoch: u32,
}

impl VisitedEpoch {
    fn new(n: usize) -> Self {
        Self {
            marks: vec![0; n],
            epoch: 0,
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.marks.fill(0);
            self.epoch = 1;
        }
    }

    #[inline]
    fn insert(&mut self, node: u32) -> bool {
        let slot = &mut self.marks[node as usize];
        if *slot == self.epoch {
            false
        } else {
            *slot = self.epoch;
            true
        }
    }
}

/// Compact 1-bit-per-node visited bitset for immutable `search()`.
struct VisitedBitset {
    words: Vec<u64>,
}

impl VisitedBitset {
    fn new(n: usize) -> Self {
        Self {
            words: vec![0u64; n.div_ceil(64)],
        }
    }

    #[inline]
    fn insert(&mut self, node: u32) -> bool {
        let idx = (node as usize) >> 6;
        let bit = 1u64 << (node & 63);
        let word = &mut self.words[idx];
        if (*word & bit) != 0 {
            false
        } else {
            *word |= bit;
            true
        }
    }
}

/// 4-way unrolled squared L2 distance in `f32` (zero unsafe, SIMD-friendly).
#[inline]
fn l2_sq_f32_unrolled4(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let (chunks_a, rem_a) = a.as_chunks::<4>();
    let (chunks_b, rem_b) = b.as_chunks::<4>();
    for (ca, cb) in chunks_a.iter().zip(chunks_b.iter()) {
        let d0 = ca[0] - cb[0];
        let d1 = ca[1] - cb[1];
        let d2 = ca[2] - cb[2];
        let d3 = ca[3] - cb[3];
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    let mut rem = 0.0f32;
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        let d = x - y;
        rem += d * d;
    }
    (s0 + s1) + (s2 + s3) + rem
}

/// 4-way unrolled dot product in `f32` (zero unsafe, SIMD-friendly).
#[inline]
fn dot_f32_unrolled4(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let (chunks_a, rem_a) = a.as_chunks::<4>();
    let (chunks_b, rem_b) = b.as_chunks::<4>();
    for (ca, cb) in chunks_a.iter().zip(chunks_b.iter()) {
        s0 += ca[0] * cb[0];
        s1 += ca[1] * cb[1];
        s2 += ca[2] * cb[2];
        s3 += ca[3] * cb[3];
    }
    let mut rem = 0.0f32;
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        rem += x * y;
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[inline]
fn inv_norm_f32(v: &[f32]) -> f32 {
    let n2 = dot_f32_unrolled4(v, v);
    if n2 == 0.0 {
        0.0
    } else {
        1.0 / n2.sqrt()
    }
}

/// Reusable scratch buffers during `build()` to eliminate per-insert allocations.
struct BuildScratch {
    visited: VisitedEpoch,
    cand: BinaryHeap<Reverse<Scored32>>,
    best: BinaryHeap<Scored32>,
    cands_sorted: Vec<Scored32>,
    selected: Vec<Scored32>,
    discarded: Vec<Scored32>,
    chosen: Vec<u32>,
    prune_in: Vec<Scored32>,
    prune_out: Vec<u32>,
}

impl BuildScratch {
    fn new(n: usize, ef_c: usize, m_max0: usize) -> Self {
        Self {
            visited: VisitedEpoch::new(n),
            cand: BinaryHeap::with_capacity(ef_c * 2),
            best: BinaryHeap::with_capacity(ef_c + 1),
            cands_sorted: Vec::with_capacity(ef_c + 1),
            selected: Vec::with_capacity(m_max0),
            discarded: Vec::with_capacity(ef_c),
            chosen: Vec::with_capacity(m_max0),
            prune_in: Vec::with_capacity(m_max0 + 1),
            prune_out: Vec::with_capacity(m_max0),
        }
    }
}

impl HnswIndex {
    /// Build the graph. Big O (expected): O(n · ef_c · log n ·
    /// dim) distance work; memory O(n · M) links.
    pub fn build(col: &VectorColumn, params: HnswParams) -> Result<HnswIndex, VectorError> {
        let n = col.len();
        let dim = col.dim();
        let m = params.m.max(2);
        let l0_stride = 2 * m;
        let ml = 1.0 / (m as f64).ln();
        let mut rng = SplitMix64(params.seed);

        let inv_norms = match params.metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => (0..n).map(|r| inv_norm_f32(col.row(r))).collect(),
        };

        let mut idx = HnswIndex {
            n,
            dim,
            metric: params.metric,
            m,
            l0_stride,
            l0_links: vec![0u32; n * l0_stride],
            l0_len: vec![0u16; n],
            upper_layers: vec![Vec::new(); n],
            levels: vec![0usize; n],
            inv_norms,
            entry: None,
            top_layer: 0,
        };
        let mut scratch = BuildScratch::new(n, params.ef_construction.max(1), l0_stride);
        for r in 0..n as u32 {
            let u = rng.next_open01();
            let level = ((-u.ln()) * ml).floor() as usize;
            idx.insert(col, r, level, params.ef_construction.max(1), &mut scratch);
        }
        Ok(idx)
    }

    #[inline]
    fn dist_f32(&self, col: &VectorColumn, query: &[f32], q_inv_norm: f32, row: u32) -> f32 {
        let v = col.row(row as usize);
        match self.metric {
            Metric::L2Squared => l2_sq_f32_unrolled4(v, query),
            Metric::Cosine => {
                let r_inv = self.inv_norms[row as usize];
                if q_inv_norm == 0.0 || r_inv == 0.0 {
                    1.0
                } else {
                    1.0 - dot_f32_unrolled4(v, query) * q_inv_norm * r_inv
                }
            }
        }
    }

    #[inline]
    fn dist_rows_f32(&self, col: &VectorColumn, a: u32, a_vec: &[f32], b: u32) -> f32 {
        let b_vec = col.row(b as usize);
        match self.metric {
            Metric::L2Squared => l2_sq_f32_unrolled4(a_vec, b_vec),
            Metric::Cosine => {
                let ia = self.inv_norms[a as usize];
                let ib = self.inv_norms[b as usize];
                if ia == 0.0 || ib == 0.0 {
                    1.0
                } else {
                    1.0 - dot_f32_unrolled4(a_vec, b_vec) * ia * ib
                }
            }
        }
    }

    #[inline]
    fn neighbors(&self, node: u32, layer: usize) -> &[u32] {
        let u = node as usize;
        if layer == 0 {
            let start = u * self.l0_stride;
            let len = self.l0_len[u] as usize;
            &self.l0_links[start..start + len]
        } else {
            self.upper_layers[u]
                .get(layer - 1)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        }
    }

    #[inline]
    fn set_neighbors(&mut self, node: u32, layer: usize, src: &[u32]) {
        let u = node as usize;
        if layer == 0 {
            let len = src.len().min(self.l0_stride);
            let start = u * self.l0_stride;
            self.l0_links[start..start + len].copy_from_slice(&src[..len]);
            self.l0_len[u] = len as u16;
        } else {
            let dst = &mut self.upper_layers[u][layer - 1];
            dst.clear();
            dst.extend_from_slice(src);
        }
    }

    /// Zero-allocation greedy hill-climbing descent on a single layer (`ef = 1`).
    #[inline]
    fn greedy_descent(
        &self,
        col: &VectorColumn,
        query: &[f32],
        q_inv_norm: f32,
        mut ep: u32,
        layer: usize,
    ) -> u32 {
        let mut ep_dist = self.dist_f32(col, query, q_inv_norm, ep);
        loop {
            let mut improved = false;
            for &nb in self.neighbors(ep, layer) {
                let d = self.dist_f32(col, query, q_inv_norm, nb);
                if d.total_cmp(&ep_dist).then(nb.cmp(&ep)).is_lt() {
                    ep = nb;
                    ep_dist = d;
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
        ep
    }

    /// HNSW Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC`, `keepPrunedConnections = true`).
    /// `candidates` must be sorted ascending by `(dist, row)`.
    // Scratch buffers are passed individually so callers can swap the output buffer.
    #[allow(clippy::too_many_arguments)]
    fn select_neighbors_heuristic(
        &self,
        col: &VectorColumn,
        skip_node: u32,
        candidates: &[Scored32],
        m_max: usize,
        selected: &mut Vec<Scored32>,
        discarded: &mut Vec<Scored32>,
        out: &mut Vec<u32>,
    ) {
        selected.clear();
        discarded.clear();
        out.clear();

        for &e in candidates {
            if e.row == skip_node {
                continue;
            }
            if selected.len() >= m_max {
                break;
            }
            let e_vec = col.row(e.row as usize);
            let mut closer_to_query = true;
            for r in selected.iter() {
                let d_er = self.dist_rows_f32(col, e.row, e_vec, r.row);
                if d_er.total_cmp(&e.dist).is_lt() {
                    closer_to_query = false;
                    break;
                }
            }
            if closer_to_query {
                selected.push(e);
            } else {
                discarded.push(e);
            }
        }

        // keepPrunedConnections = true: top up from discarded (already in ascending order).
        for &e in discarded.iter() {
            if selected.len() >= m_max {
                break;
            }
            selected.push(e);
        }

        for s in selected.iter() {
            out.push(s.row);
        }
    }

    /// Beam search during construction using reusable `BuildScratch` (`VisitedEpoch`).
    // Query/entry/ef/layer are distinct scalars at a single call site; grouping adds no clarity.
    #[allow(clippy::too_many_arguments)]
    fn search_layer_build(
        &self,
        col: &VectorColumn,
        query: &[f32],
        q_inv_norm: f32,
        entry: u32,
        ef: usize,
        layer: usize,
        scratch: &mut BuildScratch,
    ) {
        scratch.visited.reset();
        scratch.cand.clear();
        scratch.best.clear();
        scratch.cands_sorted.clear();

        let d0 = self.dist_f32(col, query, q_inv_norm, entry);
        let s0 = Scored32 {
            dist: d0,
            row: entry,
        };
        scratch.visited.insert(entry);
        scratch.cand.push(Reverse(s0));
        scratch.best.push(s0);

        while let Some(Reverse(c)) = scratch.cand.pop() {
            if scratch.best.len() >= ef {
                if let Some(worst) = scratch.best.peek() {
                    if c.dist > worst.dist {
                        break;
                    }
                }
            }
            for &nb in self.neighbors(c.row, layer) {
                if !scratch.visited.insert(nb) {
                    continue;
                }
                let d = self.dist_f32(col, query, q_inv_norm, nb);
                let s = Scored32 { dist: d, row: nb };
                if scratch.best.len() < ef || s < *scratch.best.peek().expect("best non-empty") {
                    scratch.cand.push(Reverse(s));
                    scratch.best.push(s);
                    if scratch.best.len() > ef {
                        scratch.best.pop();
                    }
                }
            }
        }

        scratch.cands_sorted.extend(scratch.best.drain());
        scratch.cands_sorted.sort_unstable();
    }

    fn insert(
        &mut self,
        col: &VectorColumn,
        node: u32,
        level: usize,
        ef_c: usize,
        scratch: &mut BuildScratch,
    ) {
        let u = node as usize;
        self.levels[u] = level;
        if level > 0 {
            self.upper_layers[u] = vec![Vec::with_capacity(self.m); level];
        }

        let Some(mut ep) = self.entry else {
            self.entry = Some(node);
            self.top_layer = level;
            return;
        };

        let query = col.row(u);
        let q_inv = match self.metric {
            Metric::L2Squared => 0.0,
            Metric::Cosine => self.inv_norms[u],
        };

        // Zero-alloc greedy descent above the node's own level.
        let mut cur_layer = self.top_layer;
        while cur_layer > level {
            ep = self.greedy_descent(col, query, q_inv, ep, cur_layer);
            cur_layer -= 1;
        }

        // Connect on every layer the node occupies.
        for layer in (0..=level.min(self.top_layer)).rev() {
            self.search_layer_build(col, query, q_inv, ep, ef_c, layer, scratch);
            if let Some(best) = scratch.cands_sorted.first() {
                ep = best.row;
            }
            // Malkov & Yashunin Algorithm 1: select M forward neighbors on every
            // layer; layer 0 allows up to Mmax0 = 2*M when accepting back-edges.
            let m_max = if layer == 0 { self.l0_stride } else { self.m };
            self.select_neighbors_heuristic(
                col,
                node,
                &scratch.cands_sorted,
                self.m,
                &mut scratch.selected,
                &mut scratch.discarded,
                &mut scratch.chosen,
            );
            self.set_neighbors(node, layer, &scratch.chosen);

            for i in 0..scratch.chosen.len() {
                let nb = scratch.chosen[i];
                let existing = self.neighbors(nb, layer);
                if existing.contains(&node) {
                    continue;
                }
                if existing.len() < m_max {
                    if layer == 0 {
                        let nb_u = nb as usize;
                        let pos = nb_u * self.l0_stride + self.l0_len[nb_u] as usize;
                        self.l0_links[pos] = node;
                        self.l0_len[nb_u] += 1;
                    } else {
                        self.upper_layers[nb as usize][layer - 1].push(node);
                    }
                } else {
                    // Degree exceeded m_max: prune with Algorithm 4 heuristic.
                    let nb_vec = col.row(nb as usize);
                    let nb_inv = match self.metric {
                        Metric::L2Squared => 0.0,
                        Metric::Cosine => self.inv_norms[nb as usize],
                    };
                    scratch.prune_in.clear();
                    for &r in existing {
                        scratch.prune_in.push(Scored32 {
                            dist: self.dist_f32(col, nb_vec, nb_inv, r),
                            row: r,
                        });
                    }
                    scratch.prune_in.push(Scored32 {
                        dist: self.dist_f32(col, nb_vec, nb_inv, node),
                        row: node,
                    });
                    scratch.prune_in.sort_unstable();
                    self.select_neighbors_heuristic(
                        col,
                        nb,
                        &scratch.prune_in,
                        m_max,
                        &mut scratch.selected,
                        &mut scratch.discarded,
                        &mut scratch.prune_out,
                    );
                    self.set_neighbors(nb, layer, &scratch.prune_out);
                }
            }
        }

        if level > self.top_layer {
            self.top_layer = level;
            self.entry = Some(node);
        }
    }

    /// Beam search on layer 0 using compact `VisitedBitset` and 4-way unrolled `f32`
    /// distances. Returns up to `ef` candidate row IDs for exact `f64` reranking.
    fn search_layer0_bitset(
        &self,
        col: &VectorColumn,
        query: &[f32],
        q_inv_norm: f32,
        entry: u32,
        ef: usize,
        filter: Option<&[u32]>, // sorted, deduped
    ) -> Vec<u32> {
        let in_filter = |r: u32| filter.is_none_or(|f| f.binary_search(&r).is_ok());
        let mut visited = VisitedBitset::new(self.n);
        let mut cand: BinaryHeap<Reverse<Scored32>> = BinaryHeap::with_capacity(ef * 2);
        let mut best: BinaryHeap<Scored32> = BinaryHeap::with_capacity(ef + 1);

        let d0 = self.dist_f32(col, query, q_inv_norm, entry);
        let s0 = Scored32 {
            dist: d0,
            row: entry,
        };
        visited.insert(entry);
        cand.push(Reverse(s0));
        if in_filter(entry) {
            best.push(s0);
        }

        while let Some(Reverse(c)) = cand.pop() {
            if best.len() >= ef {
                if let Some(worst) = best.peek() {
                    if c.dist > worst.dist {
                        break;
                    }
                }
            }
            let u = c.row as usize;
            let start = u * self.l0_stride;
            let len = self.l0_len[u] as usize;
            for &nb in &self.l0_links[start..start + len] {
                if !visited.insert(nb) {
                    continue;
                }
                let d = self.dist_f32(col, query, q_inv_norm, nb);
                let s = Scored32 { dist: d, row: nb };
                if best.len() < ef || s < *best.peek().expect("best non-empty when full") {
                    cand.push(Reverse(s));
                    if in_filter(nb) {
                        best.push(s);
                        if best.len() > ef {
                            best.pop();
                        }
                    }
                }
            }
        }

        best.into_iter().map(|s| s.row).collect()
    }

    /// Approximate search with candidate-list size `ef`
    /// (ef >= k). Big O (expected): O(ef · log n · dim).
    ///
    /// Graph traversal uses 4-way unrolled `f32` distances; final
    /// candidates are reranked with exact `f64` `distance()` so every
    /// returned `Neighbor.distance` is bit-identical to the exact path.
    pub fn search(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        ef: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate(col, q)?;
        // Candidate row ids belong to the original immutable snapshot.
        if col.len() != self.n {
            return Err(VectorError::DimMismatch {
                expected: self.n,
                got: col.len(),
            });
        }
        if q.k == 0 || col.is_empty() || self.entry.is_none() {
            return Ok(Vec::new());
        }
        if col.dim() != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: col.dim(),
            });
        }
        if q.metric != self.metric {
            return Err(VectorError::DimMismatch {
                expected: self.metric as usize,
                got: q.metric as usize,
            });
        }
        let filter_sorted: Option<Vec<u32>> = q.filter.as_ref().map(|f| {
            let mut v = f.clone();
            v.sort_unstable();
            v.dedup();
            v
        });
        let q_inv = match self.metric {
            Metric::L2Squared => 0.0,
            Metric::Cosine => inv_norm_f32(&q.query),
        };
        let mut ep = self.entry.expect("checked above");
        // Zero-alloc greedy descent through upper layers.
        for layer in (1..=self.top_layer).rev() {
            ep = self.greedy_descent(col, &q.query, q_inv, ep, layer);
        }
        let ef = ef.max(q.k).max(1);
        let candidates =
            self.search_layer0_bitset(col, &q.query, q_inv, ep, ef, filter_sorted.as_deref());

        // Exact f64 rerank over final candidates (bit-identical distance contract).
        let mut out: Vec<Neighbor> = candidates
            .into_iter()
            .map(|row| Neighbor {
                row,
                distance: distance(self.metric, col.row(row as usize), &q.query),
            })
            .collect();
        out.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
        out.truncate(q.k);
        Ok(out)
    }

    /// Adjacency snapshot across all layers (for the determinism gate).
    pub fn layers(&self) -> Vec<Vec<Vec<u32>>> {
        (0..self.n)
            .map(|u| {
                let level = self.levels[u];
                let mut node_layers = Vec::with_capacity(level + 1);
                let start = u * self.l0_stride;
                let len = self.l0_len[u] as usize;
                node_layers.push(self.l0_links[start..start + len].to_vec());
                for layer in 1..=level {
                    node_layers.push(self.upper_layers[u][layer - 1].clone());
                }
                node_layers
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use rulite_columns::{gen_embeddings, EMBED_SEED};

    fn params() -> HnswParams {
        HnswParams {
            m: 16,
            ef_construction: 100,
            seed: 7,
            metric: Metric::L2Squared,
        }
    }

    #[test]
    fn build_is_deterministic() {
        let col = gen_embeddings(3_000, 128, EMBED_SEED);
        let a = HnswIndex::build(&col, params()).unwrap();
        let b = HnswIndex::build(&col, params()).unwrap();
        assert_eq!(a, b, "same seed must give the identical flat graph");
        assert_eq!(
            a.layers(),
            b.layers(),
            "same seed must give the identical adjacency"
        );
    }

    #[test]
    fn high_ef_recall_and_exact_scoring() {
        let col = gen_embeddings(5_000, 128, EMBED_SEED);
        let idx = HnswIndex::build(&col, params()).unwrap();
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric: Metric::L2Squared,
            filter: None,
        };
        let exact = crate::vector::nearest_k(&col, &q).unwrap();
        let ann = idx.search(&col, &q, 800).unwrap();
        let want: HashSet<u32> = exact.iter().map(|n| n.row).collect();
        let hits = ann.iter().filter(|n| want.contains(&n.row)).count();
        assert!(
            hits >= 9,
            "ef=800 recall@10 on 5k rows must be >= 0.9, got {hits}/10"
        );
        for nb in &ann {
            let d = distance(Metric::L2Squared, col.row(nb.row as usize), &query);
            assert_eq!(
                d.to_bits(),
                nb.distance.to_bits(),
                "exact f64 rerank must be bit-identical"
            );
        }
        // Filtered search returns only selected rows.
        let sel: Vec<u32> = (0..5_000u32).filter(|r| r % 7 == 3).collect();
        let qf = NearestK {
            filter: Some(sel.clone()),
            ..q
        };
        let out = idx.search(&col, &qf, 400).unwrap();
        assert!(out.iter().all(|n| sel.binary_search(&n.row).is_ok()));
    }

    #[test]
    fn cosine_exact_f64_rerank_bit_identical() {
        let col = gen_embeddings(2_000, 128, EMBED_SEED);
        let p = HnswParams {
            metric: Metric::Cosine,
            ..params()
        };
        let idx = HnswIndex::build(&col, p).unwrap();
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric: Metric::Cosine,
            filter: None,
        };
        let ann = idx.search(&col, &q, 200).unwrap();
        assert_eq!(ann.len(), 10);
        for nb in &ann {
            let d = distance(Metric::Cosine, col.row(nb.row as usize), &query);
            assert_eq!(d.to_bits(), nb.distance.to_bits());
        }
    }

    #[test]
    fn metric_mismatch_is_an_error() {
        let col = gen_embeddings(200, 128, EMBED_SEED);
        let idx = HnswIndex::build(&col, params()).unwrap();
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        let q = NearestK {
            vector_col: 0,
            query,
            k: 5,
            metric: Metric::Cosine,
            filter: None,
        };
        assert!(idx.search(&col, &q, 50).is_err());
    }
}
