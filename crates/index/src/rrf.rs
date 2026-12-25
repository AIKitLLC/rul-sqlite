//! Pure 3-way Reciprocal Rank Fusion (BM25 + F9 FTS + vector) helper
//! shared by `rulite-vec` (`hybrid_search`) and `rulite-mcp` (`doc_search`).
//!
//! ```text
//! rrf(doc) = 1 / (rrf_k + rank_bm25) + 1 / (rrf_k + rank_fts_all) + 1 / (rrf_k + rank_vec)
//! ```
//!
//! Ranks are 1-based; missing lists contribute `0.0`. Ties break strictly by
//! `(desc rrf_score, desc bm25_score, asc row_id)`.

use std::collections::{HashMap, HashSet};

/// Default RRF smoothing constant matching `crates/mcp/src/channels/docs.rs`.
pub const DEFAULT_RRF_K: f64 = 60.0;

/// Default cosine-distance cutoff matching `crates/mcp/src/channels/docs.rs`.
pub const DEFAULT_MAX_COSINE_DISTANCE: f64 = 0.9999;

/// Configuration for 3-way Reciprocal Rank Fusion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RrfConfig {
    /// Smoothing constant `k` in `1.0 / (rrf_k + rank_1based)`. Must be finite and `>= 0.0`.
    pub rrf_k: f64,
    /// Per-modality candidate window fed into the fusion union.
    pub candidate_k: usize,
    /// Optional strict upper bound (`distance < limit`) on vector distances eligible
    /// for candidate inclusion and vector rank credit. For Cosine, `docs.rs` uses
    /// `Some(0.9999)`; for L2Squared, `None` keeps all candidates.
    pub max_vec_distance: Option<f64>,
}

impl Default for RrfConfig {
    fn default() -> Self {
        Self {
            rrf_k: DEFAULT_RRF_K,
            candidate_k: 160,
            max_vec_distance: Some(DEFAULT_MAX_COSINE_DISTANCE),
        }
    }
}

impl RrfConfig {
    /// Match the candidate-window formula of `crates/mcp/src/channels/docs.rs`.
    pub fn for_doc_search(k: usize, max_k: usize) -> Self {
        Self {
            rrf_k: DEFAULT_RRF_K,
            candidate_k: k.saturating_mul(16).clamp(100, max_k.saturating_mul(10)),
            max_vec_distance: Some(DEFAULT_MAX_COSINE_DISTANCE),
        }
    }

    /// Suitable default for a given [`crate::VectorMetric`] and requested top-`k`.
    pub fn for_metric(metric: crate::VectorMetric, k: usize) -> Self {
        Self {
            rrf_k: DEFAULT_RRF_K,
            candidate_k: k.saturating_mul(16).clamp(100, 10_000),
            max_vec_distance: match metric {
                crate::VectorMetric::Cosine => Some(DEFAULT_MAX_COSINE_DISTANCE),
                crate::VectorMetric::L2Squared => None,
            },
        }
    }
}

/// Compute one modality's RRF contribution from its 1-based rank.
#[inline]
pub fn rrf_contribution(rank_1based: Option<usize>, rrf_k: f64) -> f64 {
    rank_1based.map_or(0.0, |r| 1.0 / (rrf_k + r as f64))
}

/// One fused result row returned by [`fuse_rrf_3way`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RrfHit {
    pub row: u32,
    pub rrf_score: f64,
    pub bm25_score: f64,
    pub vector_distance: f64,
    pub bm25_rank: Option<usize>,
    pub fts_rank: Option<usize>,
    pub vector_rank: Option<usize>,
}

/// Shared 3-way Reciprocal Rank Fusion lifted from `crates/mcp/src/channels/docs.rs`.
///
/// - `bm25_ranked`: pre-filtered `(row, bm25_score)` list sorted by `(desc score, asc row)`.
/// - `fts_all_rows`: pre-filtered rows matching `MatchMode::All` (any order; sorted
///   internally by `(desc bm25_score, asc row)`).
/// - `vec_neighbors`: pre-filtered `(row, distance)` pairs from exact or ANN search.
/// - `distance_of`: returns the exact `f64` vector distance for any candidate row so
///   top lexical hits receive their true vector rank rather than `0.0`.
///
/// Output is sorted deterministically by `(desc rrf_score, desc bm25_score, asc row)`
/// and truncated to `k`.
pub fn fuse_rrf_3way(
    bm25_ranked: &[(u32, f64)],
    fts_all_rows: &[u32],
    vec_neighbors: &[(u32, f64)],
    config: RrfConfig,
    k: usize,
    mut distance_of: impl FnMut(u32) -> f64,
) -> Vec<RrfHit> {
    if k == 0 {
        return Vec::new();
    }
    let mut bm25_map: HashMap<u32, f64> = HashMap::with_capacity(bm25_ranked.len());
    let mut bm25_rank: HashMap<u32, usize> = HashMap::with_capacity(bm25_ranked.len());
    for &(row, score) in bm25_ranked {
        if bm25_rank.contains_key(&row) {
            continue;
        }
        let rank = bm25_rank.len() + 1;
        bm25_rank.insert(row, rank);
        bm25_map.insert(row, score);
    }

    let mut fts_all_sorted: Vec<u32> = fts_all_rows.to_vec();
    fts_all_sorted.sort_unstable_by(|&a, &b| {
        let sa = bm25_map.get(&a).copied().unwrap_or(0.0);
        let sb = bm25_map.get(&b).copied().unwrap_or(0.0);
        sb.total_cmp(&sa).then(a.cmp(&b))
    });
    fts_all_sorted.dedup();
    let mut fts_all_rank: HashMap<u32, usize> = HashMap::with_capacity(fts_all_sorted.len());
    for (rank_idx, &row) in fts_all_sorted.iter().enumerate() {
        fts_all_rank.insert(row, rank_idx + 1);
    }

    let passes_dist = |d: f64| match config.max_vec_distance {
        Some(limit) => d < limit,
        None => d.is_finite(),
    };

    let mut cands: HashSet<u32> = HashSet::new();
    for &(row, _) in bm25_ranked.iter().take(config.candidate_k) {
        cands.insert(row);
    }
    for &row in fts_all_sorted.iter().take(config.candidate_k) {
        cands.insert(row);
    }
    for &(row, dist) in vec_neighbors {
        if passes_dist(dist) {
            cands.insert(row);
        }
    }
    if cands.is_empty() {
        return Vec::new();
    }

    // Evaluate exact distance once per candidate row.
    let mut cand_dists: HashMap<u32, f64> = HashMap::with_capacity(cands.len());
    let mut vec_dists: Vec<(u32, f64)> = Vec::with_capacity(cands.len());
    for &row in &cands {
        let d = distance_of(row);
        cand_dists.insert(row, d);
        if passes_dist(d) {
            vec_dists.push((row, d));
        }
    }
    vec_dists.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    let mut vec_rank: HashMap<u32, usize> = HashMap::with_capacity(vec_dists.len());
    for (rank_idx, &(row, _)) in vec_dists.iter().enumerate() {
        vec_rank.insert(row, rank_idx + 1);
    }

    let mut ranked: Vec<RrfHit> = Vec::with_capacity(cands.len());
    for row in cands {
        let bm = bm25_map.get(&row).copied().unwrap_or(0.0);
        let r_bm_opt = bm25_rank.get(&row).copied();
        let r_fts_opt = fts_all_rank.get(&row).copied();
        let r_vec_opt = vec_rank.get(&row).copied();
        let rrf_score = rrf_contribution(r_bm_opt, config.rrf_k)
            + rrf_contribution(r_fts_opt, config.rrf_k)
            + rrf_contribution(r_vec_opt, config.rrf_k);
        let vector_distance = cand_dists.get(&row).copied().unwrap_or(f64::INFINITY);
        ranked.push(RrfHit {
            row,
            rrf_score,
            bm25_score: bm,
            vector_distance,
            bm25_rank: r_bm_opt,
            fts_rank: r_fts_opt,
            vector_rank: r_vec_opt,
        });
    }
    ranked.sort_unstable_by(|a, b| {
        b.rrf_score
            .total_cmp(&a.rrf_score)
            .then(b.bm25_score.total_cmp(&a.bm25_score))
            .then(a.row.cmp(&b.row))
    });
    ranked.truncate(k);
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuse_rrf_3way_matches_naive_reference_exact() {
        let bm25 = [(10u32, 4.2), (20, 3.1), (30, 1.0)];
        let fts_all = [30u32, 10, 40];
        let vecs = [(20u32, 0.12), (10, 0.25), (50, 0.9999), (60, 0.40)];
        let dist_table: HashMap<u32, f64> =
            [(10, 0.25), (20, 0.12), (30, 0.55), (40, 1.1), (60, 0.40)]
                .into_iter()
                .collect();
        let cfg = RrfConfig {
            rrf_k: 60.0,
            candidate_k: 100,
            max_vec_distance: Some(0.9999),
        };

        let got = fuse_rrf_3way(&bm25, &fts_all, &vecs, cfg, 10, |r| dist_table[&r]);
        let want: Vec<(u32, f64)> = vec![
            (10, 1.0 / 61.0 + 1.0 / 61.0 + 1.0 / 62.0),
            (30, 1.0 / 63.0 + 1.0 / 62.0 + 1.0 / 64.0),
            (20, 1.0 / 62.0 + 0.0 + 1.0 / 61.0),
            (40, 0.0 + 1.0 / 63.0 + 0.0),
            (60, 0.0 + 0.0 + 1.0 / 63.0),
        ];
        assert_eq!(got.len(), want.len());
        for (g, (wr, ws)) in got.iter().zip(want.iter()) {
            assert_eq!(g.row, *wr);
            assert_eq!(
                g.rrf_score.to_bits(),
                ws.to_bits(),
                "bit mismatch on row {wr}"
            );
        }
        assert_eq!(got[0].bm25_rank, Some(1));
        assert_eq!(got[0].fts_rank, Some(1));
        assert_eq!(got[0].vector_rank, Some(2));
        assert_eq!(got[3].vector_rank, None);
    }
}
