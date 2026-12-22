//! Adaptive, explainable vector search planner (`Exact` vs `QuantizedScan(Sq4|Sq8)`
//! vs `Hnsw`) choosing the best algorithm from dataset size, dimensionality,
//! distribution geometry (`probe_data_shape`), filter selectivity, and explicit
//! caller [`QualityTarget`] (`Exact100` | `High99` | `Fast95`).
//!
//! Exact search (`crate::vector::nearest_k` and `rulite_vec::Collection::search`)
//! is NEVER silently replaced; ANN tradeoffs are opt-in via [`AnnPolicy`].

use std::fmt;

use rulite_columns::VectorColumn;

use crate::quant::QuantCodec;
use crate::vector::Metric;

/// Coarse geometric regime detected by [`probe_data_shape`] in `O(1)` wrt `N`
/// (~7–15 ms at `dim = 128` on Apple Silicon).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataRegime {
    /// Strong cluster/manifold structure (`Hnsw` excels at moderate-to-high selectivity).
    Clustered,
    /// Intermediate intrinsic dimension (`Hnsw` helps on large `N`, `QuantizedScan` otherwise).
    ModeratelyStructured,
    /// High-intrinsic-dim / i.i.d. uniform (`Hnsw` stalls; `Sq4`/`Sq8` streaming wins).
    UniformHighDim,
}

/// Summary produced by [`probe_data_shape`] (deterministic, O(1) wrt `N`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DataShapeProfile {
    pub sample_rows: usize,
    pub probe_queries: usize,
    /// Median `sqrt(d_50 / d_10)` across probes (dimensionless linear contrast).
    pub cluster_contrast: f64,
    /// 25th-percentile linear contrast across probes.
    pub contrast_p25: f64,
    /// Hill MLE local intrinsic dimensionality over `d_1..d_32`.
    pub est_lid: f64,
    /// `max_abs / rms` over sampled components (flags heavy-tailed outliers).
    pub outlier_ratio: f64,
    pub regime: DataRegime,
}

/// Explicit caller quality-vs-speed tradeoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityTarget {
    /// 100% bit-exact (`nearest_k`).
    Exact100,
    /// Target `recall@k >= 0.99` with exact `f64` rerank.
    High99,
    /// Target `recall@k >= 0.95` with exact `f64` rerank.
    Fast95,
}

/// Chosen execution backend in a [`SearchPlan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchBackend {
    Exact,
    QuantizedScan { codec: QuantCodec },
    Hnsw,
}

/// Caller search policy configuring quality target and optional explicit overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnnPolicy {
    pub quality: QualityTarget,
    pub ef_override: Option<usize>,
    pub rerank_override: Option<usize>,
    pub force_backend: Option<SearchBackend>,
}

impl AnnPolicy {
    pub const fn exact() -> Self {
        Self {
            quality: QualityTarget::Exact100,
            ef_override: None,
            rerank_override: None,
            force_backend: None,
        }
    }

    pub const fn high_99() -> Self {
        Self {
            quality: QualityTarget::High99,
            ef_override: None,
            rerank_override: None,
            force_backend: None,
        }
    }

    pub const fn fast_95() -> Self {
        Self {
            quality: QualityTarget::Fast95,
            ef_override: None,
            rerank_override: None,
            force_backend: None,
        }
    }

    pub const fn with_ef(mut self, ef: usize) -> Self {
        self.ef_override = Some(ef);
        self
    }

    pub const fn with_rerank(mut self, rerank_k: usize) -> Self {
        self.rerank_override = Some(rerank_k);
        self
    }

    pub const fn force(mut self, backend: SearchBackend) -> Self {
        self.force_backend = Some(backend);
        self
    }
}

/// Auditable reason why [`plan_vector_search`] chose a specific [`SearchBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanReason {
    ExplicitExactPolicy,
    ForcedBackend,
    SmallCandidateSet {
        allowed: usize,
        work_floats: usize,
    },
    HighKRatio {
        k: usize,
        allowed: usize,
    },
    LowDimExact {
        dim: usize,
        allowed: usize,
    },
    NoFreshAnnIndex,
    UniformHighDimSkipsHnsw {
        contrast_x100: u32,
        est_lid_x10: u32,
    },
    LowSelectivitySkipsHnsw {
        selectivity_bps: u32,
        min_bps: u32,
    },
    HnswCostExceedsQuantScan {
        est_visited: usize,
        allowed: usize,
    },
    RerankRatioExceedsExact {
        rerank_k: usize,
        allowed: usize,
    },
    ClusteredHnswSelected {
        ef: usize,
        contrast_x100: u32,
    },
    QuantizedScanSelected {
        codec: QuantCodec,
        rerank_k: usize,
    },
}

/// Inputs to the pure, deterministic [`plan_vector_search`] router.
#[derive(Clone, Copy, Debug)]
pub struct PlannerInput {
    pub total_rows: usize,
    pub allowed_rows: usize,
    pub dim: usize,
    pub k: usize,
    pub policy: AnnPolicy,
    pub shape: Option<DataShapeProfile>,
    pub has_bq1: bool,
    pub has_sq4: bool,
    pub has_sq8: bool,
    pub has_hnsw: bool,
    pub hnsw_m: usize,
}

/// Explainable execution plan returned by [`plan_vector_search`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SearchPlan {
    pub backend: SearchBackend,
    pub reason: PlanReason,
    pub policy: AnnPolicy,
    pub ef: Option<usize>,
    pub rerank_k: Option<usize>,
    pub total_rows: usize,
    pub allowed_rows: usize,
    pub dim: usize,
    pub k: usize,
    pub selectivity: f64,
    pub shape: Option<DataShapeProfile>,
}

impl fmt::Display for SearchPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "backend={:?} quality={:?} rows={}/{} ({:.2}%) dim={} k={} ef={:?} rerank={:?} reason={:?}",
            self.backend,
            self.policy.quality,
            self.allowed_rows,
            self.total_rows,
            self.selectivity * 100.0,
            self.dim,
            self.k,
            self.ef,
            self.rerank_k,
            self.reason
        )
    }
}

/// Deterministic `O(1)`-in-`N` geometric probe (~7–15 ms at `dim = 128`)
/// classifying a vector column into [`DataRegime::Clustered`],
/// [`DataRegime::ModeratelyStructured`], or [`DataRegime::UniformHighDim`].
pub fn probe_data_shape(col: &VectorColumn, metric: Metric) -> DataShapeProfile {
    let n = col.len();
    let dim = col.dim();
    if n < 64 || dim == 0 {
        return DataShapeProfile {
            sample_rows: n,
            probe_queries: 0,
            cluster_contrast: 1.0,
            contrast_p25: 1.0,
            est_lid: dim as f64,
            outlier_ratio: 1.0,
            regime: DataRegime::UniformHighDim,
        };
    }

    let r_n = n.min(2_048);
    let q_n = (if dim <= 256 {
        64
    } else {
        (32 * 1_536 / dim).clamp(8, 32)
    })
    .min(r_n);

    let ref_rows: Vec<usize> = (0..r_n)
        .map(|i| ((i as u64 * n as u64) / r_n as u64) as usize)
        .collect();
    let inv_norms: Vec<f64> = match metric {
        Metric::L2Squared => Vec::new(),
        Metric::Cosine => ref_rows
            .iter()
            .map(|&r| {
                let mut n2 = 0.0f64;
                for &x in col.row(r) {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    0.0
                } else {
                    1.0 / n2.sqrt()
                }
            })
            .collect(),
    };

    // Outlier ratio: max_abs / rms over sampled components.
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    let mut max_abs = 0.0f64;
    for (idx, &r) in ref_rows.iter().enumerate() {
        let scale = if metric == Metric::Cosine {
            let iv = inv_norms[idx];
            if iv == 0.0 {
                continue;
            }
            iv
        } else {
            1.0
        };
        for &x in col.row(r) {
            let v = (x as f64 * scale).abs();
            sum_sq += v * v;
            if v > max_abs {
                max_abs = v;
            }
            count += 1;
        }
    }
    let rms = if count > 0 {
        (sum_sq / count as f64).sqrt()
    } else {
        0.0
    };
    let outlier_ratio = if rms > 0.0 { max_abs / rms } else { 1.0 };

    let mut contrasts = Vec::with_capacity(q_n);
    let mut lids = Vec::with_capacity(q_n);
    let mut dists = Vec::with_capacity(r_n);

    for j in 0..q_n {
        let q_idx = (j * r_n) / q_n;
        let q_row = ref_rows[q_idx];
        let q_vec = col.row(q_row);
        let q_inv = if metric == Metric::Cosine {
            inv_norms[q_idx]
        } else {
            0.0
        };
        if metric == Metric::Cosine && q_inv == 0.0 {
            continue;
        }

        dists.clear();
        for (i, &r) in ref_rows.iter().enumerate() {
            if i == q_idx {
                continue;
            }
            let v = col.row(r);
            let d = match metric {
                Metric::L2Squared => {
                    let mut s0 = 0.0f64;
                    let mut s1 = 0.0f64;
                    let mut s2 = 0.0f64;
                    let mut s3 = 0.0f64;
                    let (ca, ra) = q_vec.as_chunks::<4>();
                    let (cb, rb) = v.as_chunks::<4>();
                    for (a, b) in ca.iter().zip(cb.iter()) {
                        let d0 = a[0] as f64 - b[0] as f64;
                        let d1 = a[1] as f64 - b[1] as f64;
                        let d2 = a[2] as f64 - b[2] as f64;
                        let d3 = a[3] as f64 - b[3] as f64;
                        s0 += d0 * d0;
                        s1 += d1 * d1;
                        s2 += d2 * d2;
                        s3 += d3 * d3;
                    }
                    let mut rem = 0.0f64;
                    for (&a, &b) in ra.iter().zip(rb.iter()) {
                        let dd = a as f64 - b as f64;
                        rem += dd * dd;
                    }
                    ((s0 + s1) + (s2 + s3) + rem).max(0.0)
                }
                Metric::Cosine => {
                    let r_inv = inv_norms[i];
                    if r_inv == 0.0 {
                        1.0
                    } else {
                        let mut s0 = 0.0f64;
                        let mut s1 = 0.0f64;
                        let mut s2 = 0.0f64;
                        let mut s3 = 0.0f64;
                        let (ca, ra) = q_vec.as_chunks::<4>();
                        let (cb, rb) = v.as_chunks::<4>();
                        for (a, b) in ca.iter().zip(cb.iter()) {
                            s0 += a[0] as f64 * b[0] as f64;
                            s1 += a[1] as f64 * b[1] as f64;
                            s2 += a[2] as f64 * b[2] as f64;
                            s3 += a[3] as f64 * b[3] as f64;
                        }
                        let mut rem = 0.0f64;
                        for (&a, &b) in ra.iter().zip(rb.iter()) {
                            rem += a as f64 * b as f64;
                        }
                        let dot = (s0 + s1) + (s2 + s3) + rem;
                        (1.0 - dot * q_inv * r_inv).clamp(0.0, 2.0)
                    }
                }
            };
            dists.push(d);
        }
        if dists.len() < 16 {
            continue;
        }
        let mid = dists.len() / 2;
        dists.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
        let d50 = dists[mid];
        let m_idx = 31.min(mid - 1);
        dists[..mid].select_nth_unstable_by(m_idx, |a, b| a.total_cmp(b));
        dists[..=m_idx].sort_unstable_by(|a, b| a.total_cmp(b));
        let d10 = dists[9.min(m_idx)];
        let dm = dists[m_idx];

        let contrast = if d50 <= 0.0 {
            1.0
        } else if d10 > 0.0 {
            (d50 / d10).sqrt()
        } else {
            10.0
        };
        contrasts.push(contrast);

        if dm > 0.0 && m_idx >= 2 {
            let mut log_sum = 0.0f64;
            for &di in &dists[..m_idx] {
                let ratio = (di / dm).max(1e-9);
                log_sum += ratio.ln();
            }
            let denom = log_sum / (2.0 * m_idx as f64);
            let lid = if denom < -1e-9 {
                (-1.0 / denom).clamp(1.0, dim as f64)
            } else {
                dim as f64
            };
            lids.push(lid);
        }
    }

    if contrasts.is_empty() {
        return DataShapeProfile {
            sample_rows: r_n,
            probe_queries: 0,
            cluster_contrast: 1.0,
            contrast_p25: 1.0,
            est_lid: dim as f64,
            outlier_ratio,
            regime: DataRegime::UniformHighDim,
        };
    }

    contrasts.sort_by(|a, b| a.total_cmp(b));
    lids.sort_by(|a, b| a.total_cmp(b));
    let cluster_contrast = contrasts[contrasts.len() / 2];
    let contrast_p25 = contrasts[contrasts.len() / 4];
    let est_lid = if lids.is_empty() {
        dim as f64
    } else {
        lids[lids.len() / 2]
    };

    let dim_f = dim as f64;
    let regime = if cluster_contrast >= 1.65
        || (cluster_contrast >= 1.40 && est_lid <= (dim_f * 0.20).min(20.0))
    {
        DataRegime::Clustered
    } else if cluster_contrast >= 1.32
        || (cluster_contrast >= 1.26 && est_lid <= (dim_f * 0.25).min(24.0))
    {
        DataRegime::ModeratelyStructured
    } else {
        DataRegime::UniformHighDim
    };

    DataShapeProfile {
        sample_rows: r_n,
        probe_queries: contrasts.len(),
        cluster_contrast,
        contrast_p25,
        est_lid,
        outlier_ratio,
        regime,
    }
}

/// Deterministic `O(1)`-in-`N` geometric probe directly over a raw little-endian
/// `f32` byte slice (e.g. a zero-copy `mmap`-ed `.vec` file). Touches only the
/// `<= 2,048` strided reference rows and produces results bit-identical to
/// [`probe_data_shape`].
pub fn probe_data_shape_le_bytes(
    n: usize,
    dim: usize,
    raw_bytes: &[u8],
    metric: Metric,
) -> DataShapeProfile {
    let expected = n.checked_mul(dim).and_then(|v| v.checked_mul(4));
    if n < 64 || dim == 0 || expected.is_none_or(|e| raw_bytes.len() != e) {
        return DataShapeProfile {
            sample_rows: n.min(2_048),
            probe_queries: 0,
            cluster_contrast: 1.0,
            contrast_p25: 1.0,
            est_lid: dim as f64,
            outlier_ratio: 1.0,
            regime: DataRegime::UniformHighDim,
        };
    }
    let r_n = n.min(2_048);
    let row_stride = dim * 4;
    let mut flat = Vec::with_capacity(r_n * dim);
    for i in 0..r_n {
        let r = ((i as u64 * n as u64) / r_n as u64) as usize;
        let off = r * row_stride;
        for &c in raw_bytes[off..off + row_stride].as_chunks::<4>().0 {
            flat.push(f32::from_le_bytes(c));
        }
    }
    match VectorColumn::from_flat(dim, flat) {
        Ok(sampled) => probe_data_shape(&sampled, metric),
        Err(_) => DataShapeProfile {
            sample_rows: r_n,
            probe_queries: 0,
            cluster_contrast: 1.0,
            contrast_p25: 1.0,
            est_lid: dim as f64,
            outlier_ratio: 1.0,
            regime: DataRegime::UniformHighDim,
        },
    }
}

/// Pure, deterministic adaptive router choosing between `Exact`,
/// `QuantizedScan(Sq4 | Sq8)`, and `Hnsw` from dataset scale, geometry,
/// filter selectivity, and explicit [`QualityTarget`].
pub fn plan_vector_search(inp: &PlannerInput) -> SearchPlan {
    let sel = if inp.total_rows == 0 {
        0.0
    } else {
        (inp.allowed_rows as f64 / inp.total_rows as f64).clamp(0.0, 1.0)
    };
    let make_plan = |backend: SearchBackend,
                     reason: PlanReason,
                     ef: Option<usize>,
                     rerank_k: Option<usize>| SearchPlan {
        backend,
        reason,
        policy: inp.policy,
        ef,
        rerank_k,
        total_rows: inp.total_rows,
        allowed_rows: inp.allowed_rows,
        dim: inp.dim,
        k: inp.k,
        selectivity: sel,
        shape: inp.shape,
    };

    // Rule 0: explicit exactness or explicit forced backend.
    if inp.policy.quality == QualityTarget::Exact100 {
        return make_plan(
            SearchBackend::Exact,
            PlanReason::ExplicitExactPolicy,
            None,
            None,
        );
    }
    if let Some(forced) = inp.policy.force_backend {
        let available = match forced {
            SearchBackend::Exact => true,
            SearchBackend::Hnsw => inp.has_hnsw,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Bq1,
            } => inp.has_bq1,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq4,
            } => inp.has_sq4,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq8,
            } => inp.has_sq8,
        };
        if available {
            let ef = matches!(forced, SearchBackend::Hnsw).then(|| {
                inp.policy
                    .ef_override
                    .unwrap_or_else(|| inp.k.saturating_mul(8).clamp(64, 512))
                    .max(inp.k)
                    .min(inp.total_rows.max(1))
            });
            let rr = match forced {
                SearchBackend::QuantizedScan { codec } => Some(
                    inp.policy
                        .rerank_override
                        .unwrap_or_else(|| {
                            default_rerank(codec, inp.policy.quality, inp.shape, inp.k)
                        })
                        .max(inp.k)
                        .min(inp.allowed_rows.max(1)),
                ),
                _ => None,
            };
            return make_plan(forced, PlanReason::ForcedBackend, ef, rr);
        }
    }

    // Rule 1: Exact floor — when candidate work is small, exact is fastest AND 1.000 recall.
    let work_floats = inp.allowed_rows.saturating_mul(inp.dim);
    if inp.allowed_rows <= 2_048 || work_floats < 524_288 {
        return make_plan(
            SearchBackend::Exact,
            PlanReason::SmallCandidateSet {
                allowed: inp.allowed_rows,
                work_floats,
            },
            None,
            None,
        );
    }
    if inp.k.saturating_mul(8) >= inp.allowed_rows {
        return make_plan(
            SearchBackend::Exact,
            PlanReason::HighKRatio {
                k: inp.k,
                allowed: inp.allowed_rows,
            },
            None,
            None,
        );
    }
    if inp.dim < 16 && inp.allowed_rows < 32_768 {
        return make_plan(
            SearchBackend::Exact,
            PlanReason::LowDimExact {
                dim: inp.dim,
                allowed: inp.allowed_rows,
            },
            None,
            None,
        );
    }

    let regime = inp
        .shape
        .map(|s| s.regime)
        .unwrap_or(DataRegime::ModeratelyStructured);
    let contrast_x100 = inp
        .shape
        .map(|s| (s.cluster_contrast * 100.0).round() as u32)
        .unwrap_or(150);
    let est_lid_x10 = inp
        .shape
        .map(|s| (s.est_lid * 10.0).round() as u32)
        .unwrap_or_else(|| inp.dim.saturating_mul(10).min(u32::MAX as usize) as u32);
    let has_quant = inp.has_sq4 || inp.has_sq8 || inp.has_bq1;

    // Rule 2: HNSW eligibility & cost gate.
    let mut skip_reason: Option<PlanReason> = None;
    if inp.has_hnsw {
        let regime_ok = match inp.policy.quality {
            QualityTarget::Fast95 => regime != DataRegime::UniformHighDim,
            QualityTarget::High99 => {
                regime == DataRegime::Clustered
                    || (regime == DataRegime::ModeratelyStructured && inp.total_rows >= 500_000)
            }
            QualityTarget::Exact100 => false,
        };
        if !regime_ok {
            skip_reason = Some(PlanReason::UniformHighDimSkipsHnsw {
                contrast_x100,
                est_lid_x10,
            });
        } else {
            let min_sel = match inp.policy.quality {
                QualityTarget::Fast95 => 0.15,
                QualityTarget::High99 => 0.25,
                QualityTarget::Exact100 => 1.0,
            };
            if sel < min_sel {
                skip_reason = Some(PlanReason::LowSelectivitySkipsHnsw {
                    selectivity_bps: (sel * 10_000.0).round() as u32,
                    min_bps: (min_sel * 10_000.0).round() as u32,
                });
            } else {
                let ef_default = match (inp.policy.quality, regime) {
                    (QualityTarget::Fast95, DataRegime::Clustered) => {
                        inp.k.saturating_mul(10).clamp(100, 512)
                    }
                    (QualityTarget::Fast95, _) => inp.k.saturating_mul(16).clamp(160, 512),
                    (QualityTarget::High99, DataRegime::Clustered) => {
                        inp.k.saturating_mul(24).clamp(240, 1_024)
                    }
                    (QualityTarget::High99, _) => inp.k.saturating_mul(32).clamp(320, 1_024),
                    (QualityTarget::Exact100, _) => inp.k,
                };
                let ef = inp
                    .policy
                    .ef_override
                    .unwrap_or(ef_default)
                    .max(inp.k)
                    .min(inp.total_rows.max(1));
                let m = inp.hnsw_m.max(8) as f64;
                let est_visited = ((ef as f64) * m * 1.5 / sel.max(0.01)) as usize;
                let crossover = if has_quant {
                    est_visited.saturating_mul(8).max(16_384)
                } else {
                    est_visited.saturating_mul(4).max(8_192)
                };
                if inp.allowed_rows >= crossover {
                    return make_plan(
                        SearchBackend::Hnsw,
                        PlanReason::ClusteredHnswSelected { ef, contrast_x100 },
                        Some(ef),
                        None,
                    );
                } else {
                    skip_reason = Some(PlanReason::HnswCostExceedsQuantScan {
                        est_visited,
                        allowed: inp.allowed_rows,
                    });
                }
            }
        }
    }

    // Rule 3: Direct-SIMD QuantizedScan (SQ8 or SQ4 + exact f64 rerank).
    // Measured on both 128d (1M) and 768d (100k): SQ8 (1 B/dim, zero nibble unpacking)
    // Pareto-dominates SQ4 in both recall (1.000 @ R=32) and throughput (~9.9x-13.6x exact).
    // SQ4 (0.5 B/dim) is selected when memory-budgeted (`!has_sq8`) or explicitly forced.
    if has_quant {
        let codec = if inp.has_sq8 {
            QuantCodec::Sq8
        } else if inp.has_sq4 {
            QuantCodec::Sq4
        } else {
            QuantCodec::Bq1
        };
        let rerank_k = inp
            .policy
            .rerank_override
            .unwrap_or_else(|| default_rerank(codec, inp.policy.quality, inp.shape, inp.k))
            .max(inp.k)
            .min(inp.allowed_rows);
        if rerank_k.saturating_mul(4) >= inp.allowed_rows {
            return make_plan(
                SearchBackend::Exact,
                PlanReason::RerankRatioExceedsExact {
                    rerank_k,
                    allowed: inp.allowed_rows,
                },
                None,
                None,
            );
        }
        return make_plan(
            SearchBackend::QuantizedScan { codec },
            PlanReason::QuantizedScanSelected { codec, rerank_k },
            None,
            Some(rerank_k),
        );
    }

    // Rule 4: Safe fallback to exact.
    make_plan(
        SearchBackend::Exact,
        skip_reason.unwrap_or(PlanReason::NoFreshAnnIndex),
        None,
        None,
    )
}

fn default_rerank(
    codec: QuantCodec,
    quality: QualityTarget,
    shape: Option<DataShapeProfile>,
    k: usize,
) -> usize {
    let regime = shape
        .map(|s| s.regime)
        .unwrap_or(DataRegime::UniformHighDim);
    match (codec, quality) {
        (QuantCodec::Bq1, QualityTarget::Fast95) => match regime {
            DataRegime::Clustered => k.saturating_mul(20).clamp(160, 1_024),
            DataRegime::ModeratelyStructured => k.saturating_mul(24).clamp(200, 1_536),
            DataRegime::UniformHighDim => k.saturating_mul(32).clamp(256, 2_048),
        },
        (QuantCodec::Bq1, QualityTarget::High99) => match regime {
            DataRegime::Clustered => k.saturating_mul(40).clamp(320, 2_048),
            DataRegime::ModeratelyStructured => k.saturating_mul(48).clamp(400, 2_048),
            DataRegime::UniformHighDim => k.saturating_mul(64).clamp(512, 4_096),
        },
        (QuantCodec::Sq4, QualityTarget::Fast95) => match regime {
            DataRegime::Clustered => k.saturating_mul(12).clamp(112, 1_024),
            DataRegime::ModeratelyStructured => k.saturating_mul(10).clamp(96, 1_024),
            DataRegime::UniformHighDim => k.saturating_mul(6).clamp(48, 512),
        },
        (QuantCodec::Sq4, QualityTarget::High99) => match regime {
            DataRegime::Clustered => k.saturating_mul(26).clamp(256, 2_048),
            DataRegime::ModeratelyStructured => k.saturating_mul(20).clamp(192, 2_048),
            DataRegime::UniformHighDim => k.saturating_mul(10).clamp(96, 1_024),
        },
        (QuantCodec::Sq8, QualityTarget::Fast95) => k.saturating_mul(4).clamp(32, 512),
        (QuantCodec::Sq8, QualityTarget::High99) => k.saturating_mul(6).clamp(48, 1_024),
        (_, QualityTarget::Exact100) => k,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_columns::{gen_embeddings, SplitMix64, EMBED_SEED};

    fn gen_clustered(n: usize, dim: usize, clusters: usize, sigma: f32) -> VectorColumn {
        let centers = gen_embeddings(clusters, dim, EMBED_SEED ^ 0xC105_7E20);
        let mut rng = SplitMix64(EMBED_SEED ^ 0x9E37_79B9_7F4A_7C15);
        let mut next_open01 = || -> f64 {
            let v = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
            (1.0 - v).max(1e-12)
        };
        let mut data = Vec::with_capacity(n * dim);
        let mut buf = vec![0.0f32; dim];
        for i in 0..n {
            let c = centers.row(i % clusters);
            let mut j = 0;
            while j < dim {
                let u1 = next_open01();
                let u2 = next_open01();
                let r = (-2.0 * u1.ln()).sqrt();
                let th = 2.0 * std::f64::consts::PI * u2;
                buf[j] = c[j] + (r * th.cos()) as f32 * sigma;
                if j + 1 < dim {
                    buf[j + 1] = c[j + 1] + (r * th.sin()) as f32 * sigma;
                }
                j += 2;
            }
            data.extend_from_slice(&buf);
        }
        VectorColumn::from_flat(dim, data).unwrap()
    }

    #[test]
    fn probe_distinguishes_uniform_and_clustered_deterministically() {
        let uniform = gen_embeddings(10_000, 128, EMBED_SEED);
        let p_u1 = probe_data_shape(&uniform, Metric::L2Squared);
        let p_u2 = probe_data_shape(&uniform, Metric::L2Squared);
        assert_eq!(p_u1, p_u2, "probe must be deterministic");
        assert_eq!(
            p_u1.regime,
            DataRegime::UniformHighDim,
            "uniform 128d must classify UniformHighDim, got {p_u1:?}"
        );

        let clustered = gen_clustered(10_000, 128, 64, 0.25);
        let p_c = probe_data_shape(&clustered, Metric::L2Squared);
        assert_eq!(
            p_c.regime,
            DataRegime::Clustered,
            "clustered 128d must classify Clustered, got {p_c:?}"
        );
    }

    #[test]
    fn planner_matrix_routes_all_regimes_cleanly() {
        let uniform_shape = Some(DataShapeProfile {
            sample_rows: 2_048,
            probe_queries: 64,
            cluster_contrast: 1.17,
            contrast_p25: 1.15,
            est_lid: 95.0,
            outlier_ratio: 1.73,
            regime: DataRegime::UniformHighDim,
        });
        let clustered_shape = Some(DataShapeProfile {
            sample_rows: 2_048,
            probe_queries: 64,
            cluster_contrast: 2.55,
            contrast_p25: 2.40,
            est_lid: 20.0,
            outlier_ratio: 3.1,
            regime: DataRegime::Clustered,
        });

        // 1. Explicit Exact100 always routes to Exact.
        let p = plan_vector_search(&PlannerInput {
            total_rows: 1_000_000,
            allowed_rows: 1_000_000,
            dim: 128,
            k: 10,
            policy: AnnPolicy::exact(),
            shape: clustered_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: true,
            has_hnsw: true,
            hnsw_m: 16,
        });
        assert_eq!(p.backend, SearchBackend::Exact);

        // 2. 1M uniform 128d Fast95 (both SQ4 & SQ8 present) -> Sq8 (skips HNSW!).
        let p = plan_vector_search(&PlannerInput {
            total_rows: 1_000_000,
            allowed_rows: 1_000_000,
            dim: 128,
            k: 10,
            policy: AnnPolicy::fast_95(),
            shape: uniform_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: true,
            has_hnsw: true,
            hnsw_m: 16,
        });
        assert_eq!(
            p.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq8
            }
        );

        // 2b. 1M uniform 768d Fast95 (both SQ4 & SQ8 present) -> Sq8 (measured 3.7x faster than SQ4 at 768d!).
        let p = plan_vector_search(&PlannerInput {
            total_rows: 1_000_000,
            allowed_rows: 1_000_000,
            dim: 768,
            k: 10,
            policy: AnnPolicy::fast_95(),
            shape: uniform_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: true,
            has_hnsw: true,
            hnsw_m: 16,
        });
        assert_eq!(
            p.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq8
            }
        );

        // 2c. 1M uniform 128d memory-budgeted (SQ4 only) -> Sq4.
        let p = plan_vector_search(&PlannerInput {
            total_rows: 1_000_000,
            allowed_rows: 1_000_000,
            dim: 128,
            k: 10,
            policy: AnnPolicy::fast_95(),
            shape: uniform_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: false,
            has_hnsw: false,
            hnsw_m: 16,
        });
        assert_eq!(
            p.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq4
            }
        );

        // 2d. 100k clustered 768d BQ1-only -> Bq1 (32x compression).
        let p = plan_vector_search(&PlannerInput {
            total_rows: 100_000,
            allowed_rows: 100_000,
            dim: 768,
            k: 10,
            policy: AnnPolicy::fast_95(),
            shape: clustered_shape,
            has_bq1: true,
            has_sq4: false,
            has_sq8: false,
            has_hnsw: false,
            hnsw_m: 16,
        });
        assert_eq!(
            p.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Bq1
            }
        );
        assert!(p.rerank_k.unwrap() >= 160);

        // 3. 1M clustered Fast95 -> Hnsw.
        let p = plan_vector_search(&PlannerInput {
            total_rows: 1_000_000,
            allowed_rows: 1_000_000,
            dim: 128,
            k: 10,
            policy: AnnPolicy::fast_95(),
            shape: clustered_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: true,
            has_hnsw: true,
            hnsw_m: 16,
        });
        assert_eq!(p.backend, SearchBackend::Hnsw);

        // 4. 1M clustered with 6.25% filter -> Sq8 (beats both HNSW & Exact!).
        let p = plan_vector_search(&PlannerInput {
            total_rows: 1_000_000,
            allowed_rows: 62_500,
            dim: 128,
            k: 10,
            policy: AnnPolicy::fast_95(),
            shape: clustered_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: true,
            has_hnsw: true,
            hnsw_m: 16,
        });
        assert_eq!(
            p.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq8
            }
        );

        // 5. Tiny selective filter (1,000 rows) -> Exact.
        let p = plan_vector_search(&PlannerInput {
            total_rows: 1_000_000,
            allowed_rows: 1_000,
            dim: 128,
            k: 10,
            policy: AnnPolicy::fast_95(),
            shape: clustered_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: true,
            has_hnsw: true,
            hnsw_m: 16,
        });
        assert_eq!(p.backend, SearchBackend::Exact);

        // 6. High99 on 100k uniform -> Sq8.
        let p = plan_vector_search(&PlannerInput {
            total_rows: 100_000,
            allowed_rows: 100_000,
            dim: 128,
            k: 10,
            policy: AnnPolicy::high_99(),
            shape: uniform_shape,
            has_bq1: false,
            has_sq4: true,
            has_sq8: true,
            has_hnsw: false,
            hnsw_m: 16,
        });
        assert_eq!(
            p.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq8
            }
        );
    }
}
