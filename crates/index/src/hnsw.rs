//! HNSW (hierarchical navigable small world) approximate
//! nearest-neighbour index — issue #35, the second ANN
//! prototype half of #9's F2 stage. Attempted because the IVF
//! prototype (#34) missed the #9 recall bar on the bench
//! dataset by a wide margin (see `docs/benchmarks.md`).
//!
//! Design (per #35): layered NSW graph, deterministic
//! construction given a seed — fixed SplitMix64 stream, fixed
//! insertion order (row order), all tie-breaks by
//! (distance, row). `ef`-parameterised search returning the
//! exact path's `Neighbor` shape; returned distances are
//! always the exact path's f64 distances (only the candidate
//! set is approximate). The graph is built for ONE metric
//! (the metric is part of the index); searching with another
//! metric is an error, not a silent mismatch. Persistence is
//! out of scope (in-RAM prototype).
//!
//! Filters compose as on the exact path — selection applied
//! before a candidate may enter the result set — while graph
//! traversal may pass through unselected nodes (the standard
//! filtered-HNSW approach; without it a sparse selection
//! would disconnect the graph).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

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
    dim: usize,
    metric: Metric,
    m: usize,
    /// Per node: adjacency lists per layer (index 0 = layer 0).
    layers: Vec<Vec<Vec<u32>>>,
    /// Highest layer each node appears on.
    levels: Vec<usize>,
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

#[derive(Clone, Copy, PartialEq)]
struct Scored {
    dist: f64,
    row: u32,
}
impl Eq for Scored {}
impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Scored {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then(self.row.cmp(&other.row))
    }
}

impl HnswIndex {
    /// Build the graph. Big O (expected): O(n · ef_c · log n ·
    /// dim) distance work; memory O(n · M) links.
    pub fn build(col: &VectorColumn, params: HnswParams) -> Result<HnswIndex, VectorError> {
        let n = col.len();
        let dim = col.dim();
        let m = params.m.max(2);
        let ml = 1.0 / (m as f64).ln();
        let mut rng = SplitMix64(params.seed);
        let mut idx = HnswIndex {
            dim,
            metric: params.metric,
            m,
            layers: Vec::with_capacity(n),
            levels: Vec::with_capacity(n),
            entry: None,
            top_layer: 0,
        };
        for r in 0..n as u32 {
            let u = rng.next_open01();
            let level = ((-u.ln()) * ml).floor() as usize;
            idx.insert(col, r, level, params.ef_construction);
        }
        Ok(idx)
    }

    fn dist(&self, col: &VectorColumn, query: &[f32], row: u32) -> f64 {
        distance(self.metric, col.row(row as usize), query)
    }

    fn insert(&mut self, col: &VectorColumn, node: u32, level: usize, ef_c: usize) {
        let query: Vec<f32> = col.row(node as usize).to_vec();
        // Register the node with empty adjacency first so
        // neighbour pruning can link back into it.
        while self.layers.len() <= node as usize {
            self.layers.push(Vec::new());
            self.levels.push(0);
        }
        self.layers[node as usize] = vec![Vec::new(); level + 1];
        self.levels[node as usize] = level;

        let Some(mut ep) = self.entry else {
            self.entry = Some(node);
            self.top_layer = level;
            return;
        };
        let mut cur_layer = self.top_layer;

        // Greedy descent above the node's own level.
        while cur_layer > level {
            let found = self.search_layer(col, &query, ep, 1, cur_layer, None);
            if let Some(best) = found.first() {
                ep = best.row;
            }
            cur_layer -= 1;
        }
        // Connect on every layer the node occupies.
        for layer in (0..=level.min(self.top_layer)).rev() {
            let cands = self.search_layer(col, &query, ep, ef_c, layer, None);
            if let Some(best) = cands.first() {
                ep = best.row;
            }
            let m_max = if layer == 0 { 2 * self.m } else { self.m };
            let chosen: Vec<u32> = cands
                .iter()
                .filter(|c| c.row != node)
                .take(m_max)
                .map(|c| c.row)
                .collect();
            self.layers[node as usize][layer] = chosen.clone();
            for &nb in &chosen {
                let cur_len = {
                    let back = &mut self.layers[nb as usize][layer];
                    if !back.contains(&node) {
                        back.push(node);
                    }
                    back.len()
                };
                if cur_len > m_max {
                    // Prune: keep the m_max nearest to nb. Scores
                    // are computed before re-taking the mutable
                    // borrow (dist borrows self immutably).
                    let nq: Vec<f32> = col.row(nb as usize).to_vec();
                    let rows_now: Vec<u32> = self.layers[nb as usize][layer].clone();
                    let mut scored: Vec<Scored> = rows_now
                        .iter()
                        .map(|&r| Scored {
                            dist: self.dist(col, &nq, r),
                            row: r,
                        })
                        .collect();
                    scored.sort();
                    scored.truncate(m_max);
                    self.layers[nb as usize][layer] = scored.iter().map(|s| s.row).collect();
                }
            }
        }
        if level > self.top_layer {
            self.top_layer = level;
            self.entry = Some(node);
        }
    }

    /// Beam search on one layer. Returns up to `ef` nearest
    /// found nodes sorted by (distance, row). When `filter` is
    /// present, only selected rows are RETURNED, but traversal
    /// still expands through every visited node.
    fn search_layer(
        &self,
        col: &VectorColumn,
        query: &[f32],
        entry: u32,
        ef: usize,
        layer: usize,
        filter: Option<&[u32]>, // sorted, deduped
    ) -> Vec<Neighbor> {
        let in_filter = |r: u32| filter.is_none_or(|f| f.binary_search(&r).is_ok());
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cand: BinaryHeap<Reverse<Scored>> = BinaryHeap::new();
        let mut best: BinaryHeap<Scored> = BinaryHeap::new(); // max-heap, worst on top
        let d0 = self.dist(col, query, entry);
        visited.insert(entry);
        cand.push(Reverse(Scored {
            dist: d0,
            row: entry,
        }));
        if in_filter(entry) {
            best.push(Scored {
                dist: d0,
                row: entry,
            });
        }
        while let Some(Reverse(c)) = cand.pop() {
            if best.len() >= ef {
                if let Some(worst) = best.peek() {
                    if c.dist > worst.dist {
                        break;
                    }
                }
            }
            if (c.row as usize) >= self.layers.len() {
                continue;
            }
            let adj = &self.layers[c.row as usize];
            if layer >= adj.len() {
                continue;
            }
            for &nb in &adj[layer] {
                if !visited.insert(nb) {
                    continue;
                }
                let d = self.dist(col, query, nb);
                let s = Scored { dist: d, row: nb };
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
        let mut out: Vec<Neighbor> = best
            .into_iter()
            .map(|s| Neighbor {
                row: s.row,
                distance: s.dist,
            })
            .collect();
        out.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
        out
    }

    /// Approximate search with candidate-list size `ef`
    /// (ef >= k). Big O (expected): O(ef · log n · dim).
    pub fn search(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        ef: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate(col, q)?;
        // Candidate row ids belong to the original immutable snapshot.
        if col.len() != self.layers.len() {
            return Err(VectorError::DimMismatch {
                expected: self.layers.len(),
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
        let mut ep = self.entry.expect("checked above");
        for layer in (1..=self.top_layer).rev() {
            let found = self.search_layer(col, &q.query, ep, 1, layer, None);
            if let Some(best) = found.first() {
                ep = best.row;
            }
        }
        let ef = ef.max(q.k).max(1);
        let mut out = self.search_layer(col, &q.query, ep, ef, 0, filter_sorted.as_deref());
        out.truncate(q.k);
        Ok(out)
    }

    /// Adjacency (for the determinism gate).
    pub fn layers(&self) -> &[Vec<Vec<u32>>] {
        &self.layers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(
            a.layers(),
            b.layers(),
            "same seed must give the identical graph"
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
            assert_eq!(d, nb.distance);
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
