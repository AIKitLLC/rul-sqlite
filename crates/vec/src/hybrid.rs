//! Unified 3-way Reciprocal Rank Fusion (BM25 + F9 FTS + vector) and
//! in-RAM hybrid retrieval primitives for `rulite-vec` (issue #370).
//!
//! Lifts the 3-way RRF fusion algorithm originally written inside
//! `crates/mcp/src/channels/docs.rs` into one shared, deterministic,
//! independently tested helper:
//!
//! ```text
//! rrf(doc) = 1 / (rrf_k + rank_bm25) + 1 / (rrf_k + rank_fts_all) + 1 / (rrf_k + rank_vec)
//! ```
//!
//! Ranks are 1-based; missing lists contribute `0.0`. Ties break strictly by
//! `(desc rrf_score, desc bm25_score, asc row_id)`.
//!
//! ## Claim scope
//!
//! Text indexing ([`HybridTextIndex`]) is **in-RAM** over an immutable snapshot
//! of `(external_id, text)` pairs (reusing `rulite_index::FtsIndex` + Okapi
//! BM25 scoring with zero external dependencies). Persistent on-disk FTS and
//! SQL `LIKE`/regex string search are tracked separately.
//!
//! ## Mapping SQL `WHERE` clauses (`rulite-sql`) and Rul policy predicates
//!
//! ```text
//! SELECT id, score
//! FROM docs
//! WHERE org_id = 'acme'
//!   AND agent_id = '550e8400-e29b-41d4-a716-446655440000'
//!   AND tags CONTAINS ALL ('prod', 'finance')
//!   AND risk_score <= 0.4
//! ORDER BY hybrid_rrf(embedding, 'liquidity crunch', '...') DESC
//! LIMIT 10;
//! ```
//!
//! Maps directly to:
//! - `meta_filter`: `&[MetaFilter { column: "risk_score", pred: Pred::Le, threshold: 0.4 }]`
//!   (evaluated by a `CAP_NONE` Rul mask program).
//! - `dict_filter`: `&[DictFilter::eq("org_id", "acme"), DictFilter::eq("agent_id", "..."), DictFilter::has_all_tags("tags", ["prod", "finance"])]`
//!   (evaluated via `rulite-columns` L1 `u32` dictionary codes / posting lists).
//! - `policy`: `AnnPolicy::high_99()` (selects Exact / SQ8 / SQ4 / HNSW via `plan_vector_search`).
//! - `text_query`: `Some("liquidity crunch")`.
//!
//! All three signals (vector, BM25, FTS) plus metadata pre-filters execute
//! against **one pinned store epoch**, guaranteeing tombstoned/deleted ids never
//! leak from the text index.

use std::collections::{BTreeSet, HashMap, HashSet};

use rulite_index::{tokenize, FtsIndex, MatchMode, TextMatch};

use crate::meta_dict::DictFilter;
use crate::{AnnPolicy, MetaFilter, Metric, SearchPlan};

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

    /// Suitable default for a given [`Metric`] and requested top-`k`.
    pub fn for_metric(metric: Metric, k: usize) -> Self {
        Self {
            rrf_k: DEFAULT_RRF_K,
            candidate_k: k.saturating_mul(16).clamp(100, 10_000),
            max_vec_distance: match metric {
                Metric::Cosine => Some(DEFAULT_MAX_COSINE_DISTANCE),
                Metric::L2Squared => None,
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
    let bm25_map: HashMap<u32, f64> = bm25_ranked.iter().copied().collect();
    let mut bm25_rank: HashMap<u32, usize> = HashMap::with_capacity(bm25_ranked.len());
    for (rank_idx, &(row, _)) in bm25_ranked.iter().enumerate() {
        bm25_rank.insert(row, rank_idx + 1);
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

/// Exact `f64`-accumulated distance matching `rulite-index::vector` bit-for-bit.
#[inline]
pub fn exact_vector_distance(metric: Metric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => {
            let mut sum = 0.0f64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                let d = x as f64 - y as f64;
                sum += d * d;
            }
            sum
        }
        Metric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                let xf = x as f64;
                let yf = y as f64;
                dot += xf * yf;
                na += xf * xf;
                nb += yf * yf;
            }
            if na == 0.0 || nb == 0.0 {
                1.0
            } else {
                1.0 - dot / (na.sqrt() * nb.sqrt())
            }
        }
    }
}

/// Combined query descriptor for `Collection::hybrid_search` / `MmapCollection::hybrid_search`.
#[derive(Clone, Debug)]
pub struct HybridQuery<'a> {
    pub vector: &'a [f32],
    pub text_query: Option<&'a str>,
    pub meta_filter: Option<&'a [MetaFilter]>,
    pub dict_filter: Option<&'a [DictFilter]>,
    pub policy: AnnPolicy,
    pub rrf: RrfConfig,
}

impl<'a> HybridQuery<'a> {
    pub fn new(vector: &'a [f32], k: usize, metric: Metric) -> Self {
        Self {
            vector,
            text_query: None,
            meta_filter: None,
            dict_filter: None,
            policy: AnnPolicy::high_99(),
            rrf: RrfConfig::for_metric(metric, k),
        }
    }
}

/// One fused hit from `Collection::hybrid_search` / `MmapCollection::hybrid_search`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HybridHit {
    pub id: u64,
    pub rrf_score: f64,
    pub vector_distance: f64,
    pub bm25_score: f64,
    pub fts_matched: bool,
    pub vector_rank: Option<usize>,
    pub bm25_rank: Option<usize>,
    pub fts_rank: Option<usize>,
}

/// Outcome returned by `Collection::hybrid_search` / `MmapCollection::hybrid_search`.
#[derive(Clone, Debug, PartialEq)]
pub struct HybridOutcome {
    pub hits: Vec<HybridHit>,
    pub plan: SearchPlan,
    pub delta_scanned: usize,
    pub filtered_rows: usize,
}

/// In-RAM F9 `FtsIndex` + Okapi BM25 index keyed by external `u64` document ids.
///
/// Immutable after build; zero external dependencies and decoupled from segment
/// compaction/delta relocation because queries intersect with the live filtered
/// id set of one pinned store epoch.
pub struct HybridTextIndex {
    doc_ids: Vec<u64>,
    fts: FtsIndex,
    postings: HashMap<String, Vec<(u32, u32)>>,
    doc_lens: Vec<u32>,
    total_tokens: u64,
    k1: f64,
    b: f64,
}

impl HybridTextIndex {
    /// Build a text index from `(external_id, text)` pairs (last-write-wins on
    /// duplicate ids, retaining the final value in deterministic order).
    pub fn build(docs: &[(u64, &str)]) -> Self {
        let mut last_pos: HashMap<u64, usize> = HashMap::with_capacity(docs.len());
        for (i, &(id, _)) in docs.iter().enumerate() {
            last_pos.insert(id, i);
        }
        let mut doc_ids = Vec::with_capacity(last_pos.len());
        let mut strs: Vec<&str> = Vec::with_capacity(last_pos.len());
        let mut postings: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
        let mut doc_lens = Vec::with_capacity(last_pos.len());
        let mut total_tokens = 0u64;

        for (i, &(id, text)) in docs.iter().enumerate() {
            if last_pos.get(&id) != Some(&i) {
                continue;
            }
            let doc_idx = doc_ids.len() as u32;
            doc_ids.push(id);
            strs.push(text);
            let toks = tokenize(text);
            doc_lens.push(toks.len() as u32);
            total_tokens += toks.len() as u64;
            for tok in toks {
                let list = postings.entry(tok).or_default();
                if let Some((last_doc, tf)) = list.last_mut() {
                    if *last_doc == doc_idx {
                        *tf += 1;
                        continue;
                    }
                }
                list.push((doc_idx, 1));
            }
        }
        let fts = FtsIndex::build_from_strs(&strs);
        Self {
            doc_ids,
            fts,
            postings,
            doc_lens,
            total_tokens,
            k1: 1.2,
            b: 0.75,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.doc_ids.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.doc_ids.is_empty()
    }

    /// Okapi BM25 scores over `query`, optionally restricted to `allowed_ids`.
    /// Duplicate query terms are deduplicated (matching `rulite-codegraph::bm25`).
    /// Returned pairs are `(external_id, score)` sorted by `(desc score, asc id)`.
    pub fn score_bm25(&self, query: &str, allowed_ids: Option<&HashSet<u64>>) -> Vec<(u64, f64)> {
        let n_docs = self.doc_ids.len();
        if n_docs == 0 || self.total_tokens == 0 {
            return Vec::new();
        }
        let unique_terms: BTreeSet<String> = tokenize(query).into_iter().collect();
        if unique_terms.is_empty() {
            return Vec::new();
        }
        let avgdl = self.total_tokens as f64 / n_docs as f64;
        let mut scores: HashMap<u32, f64> = HashMap::new();
        for term in unique_terms {
            let Some(list) = self.postings.get(&term) else {
                continue;
            };
            let df = list.len() as f64;
            let n = n_docs as f64;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            for &(doc_idx, tf_u32) in list {
                let ext_id = self.doc_ids[doc_idx as usize];
                if let Some(allowed) = allowed_ids {
                    if !allowed.contains(&ext_id) {
                        continue;
                    }
                }
                let tf = tf_u32 as f64;
                let dl = self.doc_lens[doc_idx as usize] as f64;
                let denom = tf + self.k1 * (1.0 - self.b + self.b * (dl / avgdl));
                let s = idf * (tf * (self.k1 + 1.0)) / denom;
                if s > 0.0 && s.is_finite() {
                    *scores.entry(doc_idx).or_insert(0.0) += s;
                }
            }
        }
        let mut out: Vec<(u64, f64)> = scores
            .into_iter()
            .filter(|&(_, s)| s > 0.0)
            .map(|(doc_idx, s)| (self.doc_ids[doc_idx as usize], s))
            .collect();
        out.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        out
    }

    /// F9 FTS match returning external ids matching `mode`, optionally restricted to `allowed_ids`.
    pub fn fts_match(
        &self,
        query: &str,
        mode: MatchMode,
        allowed_ids: Option<&HashSet<u64>>,
    ) -> Vec<u64> {
        let rows = self.fts.search(&TextMatch {
            text_col: 0,
            terms: query.to_string(),
            mode,
        });
        rows.into_iter()
            .map(|r| self.doc_ids[r as usize])
            .filter(|id| allowed_ids.is_none_or(|a| a.contains(id)))
            .collect()
    }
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

        // Independent naive oracle:
        // bm25_rank: 10->1, 20->2, 30->3
        // fts_all sorted by desc bm25: 10 (4.2)->1, 30 (1.0)->2, 40 (0.0)->3
        // cands: {10, 20, 30, 40, 60} (50 dropped because dist == 0.9999 is not < 0.9999)
        // vec_rank (<0.9999): 20 (0.12)->1, 10 (0.25)->2, 60 (0.40)->3, 30 (0.55)->4 (40 excluded)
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

    #[test]
    fn hybrid_text_index_bm25_fts_and_unicode() {
        let idx = HybridTextIndex::build(&[
            (101, "São Paulo liquidity crunch alert"),
            (202, "Zürich equity desk report"),
            (101, "São Paulo liquidity crunch severe alert"), // overwrite id 101
            (303, "liquidity monitoring"),
        ]);
        assert_eq!(idx.len(), 3);
        let allowed: HashSet<u64> = [101, 202].into_iter().collect();
        let fts_all = idx.fts_match("são paulo liquidity", MatchMode::All, Some(&allowed));
        assert_eq!(fts_all, vec![101]);
        let bm = idx.score_bm25("liquidity", Some(&allowed));
        assert_eq!(bm.len(), 1);
        assert_eq!(bm[0].0, 101);
        assert!(bm[0].1 > 0.0);
        assert!(idx.score_bm25("", None).is_empty());
    }

    #[test]
    fn exact_vector_distance_zero_norm_cosine() {
        assert_eq!(
            exact_vector_distance(Metric::Cosine, &[0.0, 0.0], &[1.0, 2.0]).to_bits(),
            1.0f64.to_bits()
        );
        assert_eq!(
            exact_vector_distance(Metric::L2Squared, &[1.0, 2.0], &[4.0, 6.0]).to_bits(),
            25.0f64.to_bits()
        );
    }
}
