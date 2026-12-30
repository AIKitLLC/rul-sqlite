//! IVF (inverted-file) approximate nearest-neighbour index —
//! issue #34, the ANN prototype half of #9's F2 stage.
//!
//! Design:
//! - Training: k-means++ seeding + Lloyd iterations over a
//!   deterministic stride sample of the column, all arithmetic
//!   in f32 with a fixed row order — the same seed always
//!   produces the same index on any machine (no threads, no
//!   hash maps, no wall-clock inputs).
//! - Assignment: every row goes to its nearest centroid by
//!   squared-L2 (the partitioning metric regardless of the
//!   query metric; final candidate scoring always uses the
//!   query's own metric through the exact path's `distance`).
//! - Search: rank cells by the query metric's distance to
//!   their centroids, probe the `nprobe` nearest cells, and
//!   exact-score only their rows with the shared `topk` core —
//!   so returned distances are always exact-path distances;
//!   only the candidate SET is approximate. A `filter` on the
//!   query composes exactly as the exact path composes it:
//!   selection is applied before distance computation.
//!
//! Claim scope (per #34): this is a prototype with measured
//! recall/throughput. No "ANN support" claim until the #9 bar
//! (recall@10 ≥ 0.95 at ≥ 49.3 q/s, 1M × 128) is met.

use rulite_columns::VectorColumn;

use crate::vector::{distance, topk_with_hint, validate, Metric, NearestK, Neighbor};
use rulite_columns::VectorError;

/// Build parameters. Deterministic given `seed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IvfParams {
    /// Number of Voronoi cells (partitions).
    pub nlist: usize,
    /// Seed for k-means++ initialisation.
    pub seed: u64,
    /// Cap on Lloyd iterations (training stops early when the
    /// sample assignment stops changing).
    pub max_iters: usize,
    /// Training sample cap: rows are stride-sampled down to at
    /// most this many for the k-means fit; ALL rows are then
    /// assigned.
    pub train_sample: usize,
}

impl Default for IvfParams {
    fn default() -> Self {
        IvfParams {
            nlist: 1024,
            seed: 0x1BF0_5EED,
            max_iters: 20,
            train_sample: 30_000,
        }
    }
}

/// A trained IVF index over one immutable column snapshot.
/// The index is only valid for the column it was built on
/// (same row order); it stores no row data, only centroids and
/// per-cell row lists.
#[derive(Clone, Debug, PartialEq)]
pub struct IvfIndex {
    dim: usize,
    /// Flat f32 centroids, `nlist * dim`.
    centroids: Vec<f32>,
    /// Row ids per cell, ascending within each cell.
    cells: Vec<Vec<u32>>,
    /// Cell id per row (the assignment the determinism gate
    /// compares byte-for-byte via `cells` + centroid bits).
    assignments: Vec<u32>,
}

/// SplitMix64 — the same generator family the column test data
/// uses; local copy so the index has no extra dependencies.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in [0, 1) from the top 24 bits (exact in f32).
    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / 16_777_216.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % (n.max(1) as u64)) as usize
    }
}

/// Squared-L2 in f32 for training/assignment only. Search-time
/// scoring never uses this — it uses the exact f64 `distance`.
fn l2sq_f32(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for d in 0..a.len() {
        let diff = a[d] - b[d];
        acc += diff * diff;
    }
    acc
}

// Eight independent distances can be accumulated in parallel without
// changing the addition order inside any single f32 distance. Transpose
// once per Lloyd step. The public centroid and assignment layouts stay
// unchanged. Remainders use the original scalar distance.
struct CentroidBlocks<'a> {
    lanes: Vec<[f32; 8]>,
    tail: &'a [f32],
    dim: usize,
}

impl<'a> CentroidBlocks<'a> {
    fn new(centroids: &'a [f32], dim: usize) -> Self {
        let mut blocks = centroids.chunks_exact(8 * dim);
        let mut lanes = Vec::with_capacity(blocks.len() * dim);
        for block in &mut blocks {
            for d in 0..dim {
                lanes.push(std::array::from_fn(|i| block[i * dim + d]));
            }
        }
        Self {
            lanes,
            tail: blocks.remainder(),
            dim,
        }
    }

    fn nearest(&self, row: &[f32]) -> usize {
        debug_assert_eq!(row.len(), self.dim);
        let mut best = 0;
        let mut min = f32::INFINITY;
        for (block, centers) in self.lanes.chunks_exact(self.dim).enumerate() {
            let mut sums = [0f32; 8];
            for (center, &x) in centers.iter().zip(row) {
                for i in 0..8 {
                    let diff = center[i] - x;
                    sums[i] += diff * diff;
                }
            }
            for (lane, &d) in sums.iter().enumerate() {
                if d < min {
                    min = d;
                    best = block * 8 + lane;
                }
            }
        }
        let offset = self.lanes.len() / self.dim * 8;
        for (i, c) in self.tail.chunks_exact(self.dim).enumerate() {
            let d = l2sq_f32(c, row);
            if d < min {
                min = d;
                best = offset + i;
            }
        }
        best
    }
}

#[cfg(test)]
fn nearest_centroid(centroids: &[f32], dim: usize, row: &[f32]) -> usize {
    let mut best = 0usize;
    let mut best_d = f32::INFINITY;
    for c in 0..centroids.len() / dim {
        let d = l2sq_f32(&centroids[c * dim..(c + 1) * dim], row);
        if d < best_d {
            best_d = d;
            best = c;
        }
    }
    best
}

impl IvfIndex {
    /// Train an index over `col`. Big O: training
    /// O(iters · sample · nlist · dim); assignment
    /// O(n · nlist · dim) — the build is the expensive part
    /// and is paid once per snapshot.
    pub fn build(col: &VectorColumn, params: IvfParams) -> Result<IvfIndex, VectorError> {
        let n = col.len();
        let dim = col.dim();
        if n == 0 {
            return Ok(IvfIndex {
                dim,
                centroids: Vec::new(),
                cells: Vec::new(),
                assignments: Vec::new(),
            });
        }
        let nlist = params.nlist.max(1).min(n);
        let mut rng = SplitMix64(params.seed);

        // Deterministic stride sample for training.
        let train_sample = params.train_sample.max(1);
        let sample_rows: Vec<u32> = if n <= train_sample {
            (0..n as u32).collect()
        } else {
            let stride = n as f64 / train_sample as f64;
            (0..train_sample)
                .map(|i| (i as f64 * stride) as u32)
                .collect()
        };

        // --- k-means++ seeding over the sample
        let mut centroids: Vec<f32> = Vec::with_capacity(nlist * dim);
        let first = sample_rows[rng.below(sample_rows.len())];
        centroids.extend_from_slice(col.row(first as usize));
        let mut d2: Vec<f32> = sample_rows
            .iter()
            .map(|&r| l2sq_f32(col.row(r as usize), &centroids[0..dim]))
            .collect();
        for _ in 1..nlist {
            let total: f32 = d2.iter().sum();
            let pick = if total > 0.0 && total.is_finite() {
                let target = rng.next_f32() * total;
                let mut acc = 0.0f32;
                let mut chosen = sample_rows.len() - 1;
                for (i, &w) in d2.iter().enumerate() {
                    acc += w;
                    if acc >= target {
                        chosen = i;
                        break;
                    }
                }
                chosen
            } else {
                rng.below(sample_rows.len())
            };
            let row = col.row(sample_rows[pick] as usize);
            centroids.extend_from_slice(row);
            let c = &centroids[(centroids.len() - dim)..];
            let c_owned: Vec<f32> = c.to_vec();
            for (i, &r) in sample_rows.iter().enumerate() {
                let d = l2sq_f32(col.row(r as usize), &c_owned);
                if d < d2[i] {
                    d2[i] = d;
                }
            }
        }

        // --- Lloyd iterations on the sample
        let mut sample_assign: Vec<usize> = vec![0; sample_rows.len()];
        for _ in 0..params.max_iters.max(1) {
            let mut changed = false;
            let blocks = CentroidBlocks::new(&centroids, dim);
            for (i, &r) in sample_rows.iter().enumerate() {
                let c = blocks.nearest(col.row(r as usize));
                if c != sample_assign[i] {
                    sample_assign[i] = c;
                    changed = true;
                }
            }
            // Recompute centroids as cell means (empty cells keep
            // their previous centroid).
            let mut sums = vec![0.0f32; nlist * dim];
            let mut counts = vec![0usize; nlist];
            for (i, &r) in sample_rows.iter().enumerate() {
                let c = sample_assign[i];
                counts[c] += 1;
                let row = col.row(r as usize);
                for d in 0..dim {
                    sums[c * dim + d] += row[d];
                }
            }
            for c in 0..nlist {
                if counts[c] > 0 {
                    let inv = 1.0 / counts[c] as f32;
                    for d in 0..dim {
                        centroids[c * dim + d] = sums[c * dim + d] * inv;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        // --- assign every row
        let mut assignments: Vec<u32> = Vec::with_capacity(n);
        let mut cells: Vec<Vec<u32>> = vec![Vec::new(); nlist];
        let blocks = CentroidBlocks::new(&centroids, dim);
        for r in 0..n {
            let c = blocks.nearest(col.row(r));
            assignments.push(c as u32);
            cells[c].push(r as u32);
        }

        Ok(IvfIndex {
            dim,
            centroids,
            cells,
            assignments,
        })
    }

    pub fn nlist(&self) -> usize {
        self.cells.len()
    }

    pub fn assignments(&self) -> &[u32] {
        &self.assignments
    }

    pub fn centroids(&self) -> &[f32] {
        &self.centroids
    }

    pub fn cells(&self) -> &[Vec<u32>] {
        &self.cells
    }

    /// Approximate search: probe the `nprobe` cells whose
    /// centroids are nearest to the query (by the query's own
    /// metric) and exact-score their rows. Big O:
    /// O(nlist · dim + (nprobe/nlist) · n · dim) expected —
    /// the second term is the candidate scoring, with the
    /// exact path's per-row cost.
    pub fn search(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        nprobe: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate(col, q)?;
        // Candidate row ids belong to the original immutable snapshot.
        if col.len() != self.assignments.len() {
            return Err(VectorError::DimMismatch {
                expected: self.assignments.len(),
                got: col.len(),
            });
        }
        if q.k == 0 || col.is_empty() || self.cells.is_empty() {
            return Ok(Vec::new());
        }
        if col.dim() != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: col.dim(),
            });
        }
        let probe = nprobe.max(1).min(self.cells.len());
        if probe == self.cells.len() {
            return crate::nearest_k(col, q);
        }
        // Only the selected set matters. Break equal centroid distances
        // by cell id, exactly as in the exhaustive ranking.
        let nlist = self.cells.len();
        let mut rank: Vec<(f64, usize)>;
        let selected: &[(f64, usize)] = if probe.saturating_mul(4) < nlist {
            rank = Vec::with_capacity(probe);
            for (i, c) in self.centroids.chunks_exact(self.dim).enumerate() {
                let item = (distance(q.metric, c, &q.query), i);
                if rank.len() < probe {
                    rank.push(item);
                    let mut idx = rank.len() - 1;
                    while idx > 0 {
                        let parent = (idx - 1) >> 1;
                        if cmp_cell(rank[idx], rank[parent]).is_gt() {
                            rank.swap(idx, parent);
                            idx = parent;
                        } else {
                            break;
                        }
                    }
                } else if cmp_cell(item, rank[0]).is_lt() {
                    rank[0] = item;
                    let mut idx = 0;
                    let len = rank.len();
                    loop {
                        let left = (idx << 1) + 1;
                        if left >= len {
                            break;
                        }
                        let right = left + 1;
                        let mut worst = left;
                        if right < len && cmp_cell(rank[right], rank[left]).is_gt() {
                            worst = right;
                        }
                        if cmp_cell(rank[worst], rank[idx]).is_gt() {
                            rank.swap(idx, worst);
                            idx = worst;
                        } else {
                            break;
                        }
                    }
                }
            }
            &rank
        } else {
            rank = self
                .centroids
                .chunks_exact(self.dim)
                .enumerate()
                .map(|(i, c)| (distance(q.metric, c, &q.query), i))
                .collect();
            rank.select_nth_unstable_by(probe, |&a, &b| cmp_cell(a, b));
            &rank[..probe]
        };
        if let Some(filter) = &q.filter {
            // Look up cell membership for just the requested rows. Avoid
            // decoding a large candidate set to intersect a small filter.
            let mut active = vec![false; nlist];
            for &(_, cell) in selected {
                active[cell] = true;
            }
            let mut rows: Vec<_> = filter
                .iter()
                .copied()
                .filter(|&row| active[self.assignments[row as usize] as usize])
                .collect();
            rows.sort_unstable();
            rows.dedup();
            let count = rows.len();
            return Ok(topk_with_hint(
                col,
                &q.query,
                q.metric,
                q.k,
                rows.into_iter(),
                Some(count),
            ));
        }
        // Cells are disjoint and topk orders by (distance, row). Pass the
        // exact candidate count so `flat_map`'s missing `size_hint().1` never
        // over-allocates the heap to `k.min(col.len())`.
        let cand_count: usize = selected
            .iter()
            .map(|&(_, cell)| self.cells[cell].len())
            .sum();
        let rows = selected
            .iter()
            .flat_map(|&(_, cell)| self.cells[cell].iter().copied());
        Ok(topk_with_hint(
            col,
            &q.query,
            q.metric,
            q.k,
            rows,
            Some(cand_count),
        ))
    }
}

/// Convenience: the metric type callers already use.
pub type IvfMetric = Metric;

#[inline]
fn cmp_cell(a: (f64, usize), b: (f64, usize)) -> std::cmp::Ordering {
    a.0.total_cmp(&b.0).then(a.1.cmp(&b.1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_columns::{gen_embeddings, EMBED_SEED};

    #[test]
    fn blocked_assignment_matches_scalar_across_ties_and_remainders() {
        for dim in [1, 7, 32, 127, 128] {
            let col = gen_embeddings(65, dim, EMBED_SEED);
            for n in [1, 7, 8, 9, 15, 16, 17, 63, 64] {
                let mut centers: Vec<_> = (0..n).flat_map(|r| col.row(r).iter().copied()).collect();
                let blocks = CentroidBlocks::new(&centers, dim);
                for i in 0..65 {
                    assert_eq!(
                        blocks.nearest(col.row(i)),
                        nearest_centroid(&centers, dim, col.row(i))
                    );
                }
                centers.fill(0.);
                assert_eq!(CentroidBlocks::new(&centers, dim).nearest(col.row(0)), 0);
            }
        }
    }

    fn params(nlist: usize) -> IvfParams {
        IvfParams {
            nlist,
            seed: 42,
            max_iters: 10,
            train_sample: 5_000,
        }
    }

    /// Determinism gate (#34): two builds, same seed → identical
    /// assignments and centroid bits.
    #[test]
    fn build_is_deterministic() {
        let col = gen_embeddings(10_000, 128, EMBED_SEED);
        let a = IvfIndex::build(&col, params(64)).unwrap();
        let b = IvfIndex::build(&col, params(64)).unwrap();
        assert_eq!(a.assignments(), b.assignments());
        assert_eq!(a.centroids(), b.centroids());
        assert_eq!(a.cells(), b.cells());
        // Every row assigned exactly once across cells.
        let total: usize = a.cells().iter().map(|c| c.len()).sum();
        assert_eq!(total, 10_000);
    }

    /// With nprobe == nlist the IVF search degenerates to the
    /// exact search — a hard correctness anchor for the
    /// candidate machinery.
    #[test]
    fn full_probe_equals_exact() {
        let col = gen_embeddings(5_000, 128, EMBED_SEED);
        let idx = IvfIndex::build(&col, params(32)).unwrap();
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let q = NearestK {
                vector_col: 0,
                query: query.clone(),
                k: 10,
                metric,
                filter: None,
            };
            let exact = crate::vector::nearest_k(&col, &q).unwrap();
            let ann = idx.search(&col, &q, 32).unwrap();
            assert_eq!(ann, exact, "full-probe IVF must equal exact ({metric:?})");
        }
        // Filtered, full probe: also exact.
        let sel: Vec<u32> = (0..5_000u32).filter(|r| r % 7 == 3).collect();
        let q = NearestK {
            vector_col: 0,
            query,
            k: 10,
            metric: Metric::L2Squared,
            filter: Some(sel),
        };
        let exact = crate::vector::nearest_k(&col, &q).unwrap();
        let ann = idx.search(&col, &q, 32).unwrap();
        assert_eq!(ann, exact, "filtered full-probe IVF must equal exact");
    }

    #[test]
    fn partial_probe_matches_sorted_cells_with_duplicate_filters() {
        let col = gen_embeddings(257, 16, EMBED_SEED);
        let index = IvfIndex::build(&col, params(16)).unwrap();
        for metric in [Metric::Cosine, Metric::L2Squared] {
            for query in [vec![0.; 16], col.row(3).to_vec()] {
                let mut cells: Vec<_> = index
                    .centroids
                    .as_chunks::<16>()
                    .0
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (distance(metric, c, &query), i))
                    .collect();
                cells.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                for probes in [0usize, 1, 7, 15, 16, 17] {
                    for filter in [
                        None,
                        Some(vec![]),
                        Some(vec![255, 5, 3, 5, 11, 72, 181, 0, 0]),
                    ] {
                        let q = NearestK {
                            vector_col: 0,
                            query: query.clone(),
                            k: 10,
                            metric,
                            filter,
                        };
                        let rows = cells
                            .iter()
                            .take(probes.max(1))
                            .flat_map(|&(_, id)| index.cells[id].iter().copied())
                            .filter(|r| q.filter.as_ref().is_none_or(|f| f.contains(r)))
                            .collect();
                        let want = crate::nearest_k(
                            &col,
                            &NearestK {
                                filter: Some(rows),
                                ..q.clone()
                            },
                        )
                        .unwrap();
                        assert_eq!(index.search(&col, &q, probes).unwrap(), want);
                    }
                }
            }
        }
    }

    /// Partial-probe recall on the bench generator is measured
    /// by the bench binary; here we only assert the search is
    /// sane: results are sorted, in-range, and distances match
    /// the exact distance function.
    #[test]
    fn partial_probe_results_are_exact_scored() {
        let col = gen_embeddings(5_000, 128, EMBED_SEED);
        let idx = IvfIndex::build(&col, params(32)).unwrap();
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        let q = NearestK {
            vector_col: 0,
            query,
            k: 10,
            metric: Metric::L2Squared,
            filter: None,
        };
        let out = idx.search(&col, &q, 4).unwrap();
        assert_eq!(out.len(), 10);
        for w in out.windows(2) {
            assert!(w[0].distance <= w[1].distance);
        }
        for nb in &out {
            assert!((nb.row as usize) < col.len());
            let d = distance(Metric::L2Squared, col.row(nb.row as usize), &q.query);
            assert_eq!(
                d, nb.distance,
                "returned distances must be exact-path distances"
            );
        }
    }
}
