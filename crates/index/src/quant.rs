//! Direct-SIMD Split-Nibble SQ4 (`0.5 B/dim`) & SQ8 (`1 B/dim`) quantized
//! vector indexes with parallel work-stealing scan and exact `f64` rerank
//! (issues #9 & #35).
//!
//! ## Why Split-Nibble Direct-SIMD SQ4 (TRIZ inversion over scalar LUT)
//! On worst-case `1M × 128` i.i.d. uniform `[-1, 1)^128`, graph indexes (HNSW)
//! suffer random DRAM cache misses and curse of dimensionality, while exact
//! `f32` brute-force streams `512 MiB` (8 cache lines/vec).
//!
//! Packing `dim[i]` (`0..half`) into the low nibble and `dim[i + half]` into
//! the high nibble of `code[i]` (`half = padded_dim / 2`, `64 B/vec` = 1 cache
//! line at `dim = 128` = `64 MiB` total for 1M vectors — **8× less DRAM traffic**):
//! - Zero lookup tables (zero L1D cache thrashing, `< 1 KiB` query working set).
//! - Asymmetric query quantization (`0..=240` in `u8` vs stored 4-bit levels
//!   `0, 16, 32, ..., 240`), auto-vectorizing cleanly in 100% safe Rust into
//!   ARM NEON `UABD + UDOT` / x86 AVX2 widening integer multiply-accumulate.
//! - Final top-`rerank_k` candidates are sorted by `row_id` for DRAM locality
//!   and reranked using exact `f64` [`crate::vector::distance`], guaranteeing
//!   bit-identical `Neighbor.distance` vs [`crate::vector::nearest_k`].
//! - For `Metric::Cosine`, stored vectors are L2-normalized before quantization
//!   (with a zero-norm bitset); L2 distance on unit vectors is strictly monotone
//!   in Cosine distance (`||u - v||² = 2(1 - cos θ)`), sharing the exact same
//!   SIMD kernel with exact `f64` Cosine rerank at the end.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicUsize, Ordering};

use rulite_columns::{VectorColumn, VectorError};

use crate::hnsw::RowFilter;
use crate::vector::{
    distance, distance_le_bytes, nearest_k, nearest_k_le_bytes, validate, Metric, NearestK,
    Neighbor,
};

/// Quantized codec variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuantCodec {
    /// 1-bit mean-centered binary quantization (`ceil(dim / 64) * 8` bytes/vec; `16 B/vec` @ 128d, `96 B/vec` @ 768d).
    Bq1,
    /// 4-bit split-nibble direct-SIMD (`ceil(dim / 2)` bytes/vec; `64 B/vec` @ 128d).
    Sq4,
    /// 8-bit direct-SIMD (`dim` bytes/vec; `128 B/vec` @ 128d).
    Sq8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct QCand {
    pub(crate) dist: u64,
    pub(crate) row: u32,
}

impl Ord for QCand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.dist.cmp(&other.dist).then(self.row.cmp(&other.row))
    }
}

impl PartialOrd for QCand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Compute robust `[lo, hi]` global quantization range from a deterministic
/// sample of up to 4,096 rows (clips extreme 0.5% outliers if full span exceeds
/// `1.8×` the `[p0.5, p99.5]` span, while preserving exact `[min, max]` on
/// bounded distributions like uniform `[-1, 1)`).
fn compute_quant_bounds(col: &VectorColumn, metric: Metric) -> (f64, f64) {
    let n = col.len();
    let dim = col.dim();
    if n == 0 || dim == 0 {
        return (-1.0, 1.0);
    }
    let sample_n = n.min(4_096);
    let mut vals = Vec::with_capacity(sample_n * dim.min(64));
    let d_stride = (dim / 64).max(1);
    let mut exact_min = f64::INFINITY;
    let mut exact_max = f64::NEG_INFINITY;

    for s in 0..sample_n {
        let r = ((s as u64 * n as u64) / sample_n as u64) as usize;
        let row = col.row(r);
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &x in row {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        let mut d = 0usize;
        while d < dim {
            let v = row[d] as f64 * scale;
            if v.is_finite() {
                if v < exact_min {
                    exact_min = v;
                }
                if v > exact_max {
                    exact_max = v;
                }
                vals.push(v);
            }
            d += d_stride;
        }
    }
    if vals.is_empty() || !exact_min.is_finite() || !exact_max.is_finite() {
        return (-1.0, 1.0);
    }
    if exact_max <= exact_min {
        let pad = exact_min.abs().max(1.0);
        return (exact_min - pad, exact_max + pad);
    }

    // Check p0.5 / p99.5 to guard against isolated outliers crushing resolution.
    let len = vals.len();
    let lo_idx = len / 200;
    let hi_idx = len.saturating_sub(1 + len / 200);
    let (_, lo_val, _) = vals.select_nth_unstable_by(lo_idx, |a, b| a.total_cmp(b));
    let p_lo = *lo_val;
    let (_, hi_val, _) = vals.select_nth_unstable_by(hi_idx, |a, b| a.total_cmp(b));
    let p_hi = *hi_val;

    let full_span = exact_max - exact_min;
    let clip_span = p_hi - p_lo;
    if clip_span > 1e-12 && full_span > clip_span * 1.8 {
        (p_lo, p_hi)
    } else {
        (exact_min, exact_max)
    }
}

/// Identical to [`compute_quant_bounds`] over a raw little-endian `f32` byte
/// slice (e.g. a zero-copy `mmap`-ed `.vec` payload), avoiding any heap copy
/// of the vector column.
fn compute_quant_bounds_le_bytes(
    n: usize,
    dim: usize,
    raw_bytes: &[u8],
    metric: Metric,
) -> (f64, f64) {
    if n == 0 || dim == 0 {
        return (-1.0, 1.0);
    }
    let row_stride = dim * 4;
    let sample_n = n.min(4_096);
    let mut vals = Vec::with_capacity(sample_n * dim.min(64));
    let d_stride = (dim / 64).max(1);
    let mut exact_min = f64::INFINITY;
    let mut exact_max = f64::NEG_INFINITY;

    for s in 0..sample_n {
        let r = ((s as u64 * n as u64) / sample_n as u64) as usize;
        let off = r * row_stride;
        let chunks = raw_bytes[off..off + row_stride].as_chunks::<4>().0;
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &c in chunks {
                    let xf = f32::from_le_bytes(c) as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        let mut d = 0usize;
        while d < dim {
            let v = f32::from_le_bytes(chunks[d]) as f64 * scale;
            if v.is_finite() {
                if v < exact_min {
                    exact_min = v;
                }
                if v > exact_max {
                    exact_max = v;
                }
                vals.push(v);
            }
            d += d_stride;
        }
    }
    if vals.is_empty() || !exact_min.is_finite() || !exact_max.is_finite() {
        return (-1.0, 1.0);
    }
    if exact_max <= exact_min {
        let pad = exact_min.abs().max(1.0);
        return (exact_min - pad, exact_max + pad);
    }

    let len = vals.len();
    let lo_idx = len / 200;
    let hi_idx = len.saturating_sub(1 + len / 200);
    let (_, lo_val, _) = vals.select_nth_unstable_by(lo_idx, |a, b| a.total_cmp(b));
    let p_lo = *lo_val;
    let (_, hi_val, _) = vals.select_nth_unstable_by(hi_idx, |a, b| a.total_cmp(b));
    let p_hi = *hi_val;

    let full_span = exact_max - exact_min;
    let clip_span = p_hi - p_lo;
    if clip_span > 1e-12 && full_span > clip_span * 1.8 {
        (p_lo, p_hi)
    } else {
        (exact_min, exact_max)
    }
}

pub(crate) fn validate_raw_le_bytes(
    n: usize,
    dim: usize,
    raw_bytes: &[u8],
) -> Result<(), VectorError> {
    if dim == 0 {
        return Err(VectorError::ZeroDim);
    }
    let expected =
        n.checked_mul(dim)
            .and_then(|v| v.checked_mul(4))
            .ok_or(VectorError::DimMismatch {
                expected: usize::MAX,
                got: raw_bytes.len(),
            })?;
    if raw_bytes.len() != expected {
        return Err(VectorError::DimMismatch {
            expected,
            got: raw_bytes.len(),
        });
    }
    Ok(())
}

/// Quantize a scalar `v` into `0..=max_level` given `[lo, inv_span]` in `f64`
/// (overflow-safe even across `[f32::MIN, f32::MAX]`).
#[inline]
pub(crate) fn quant_level(v: f64, lo: f64, inv_span: f64, max_level: f64) -> u8 {
    let t = ((v - lo) * inv_span).clamp(0.0, 1.0);
    (t * max_level + 0.5) as u8
}

#[inline]
fn is_strictly_ascending(rows: &[u32]) -> bool {
    rows.windows(2).all(|w| w[0] < w[1])
}

/// Split-Half Direct-SIMD 4-bit Scalar Quantized index (`ceil(dim/2)` bytes/vec).
/// Zero `unsafe`, 100% deterministic, parallel build & parallel search.
#[derive(Clone, Debug, PartialEq)]
pub struct Sq4Index {
    n: usize,
    dim: usize,
    half: usize,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    /// Flat row-major packed split-nibble codes: `codes[r * half .. (r + 1) * half]`.
    /// Byte `i` holds `dim[i]` in low nibble (`0..15`) and `dim[i + half]` in high nibble (`0..15`).
    codes: Vec<u8>,
    /// For `Metric::Cosine`, bit `r` is 1 iff row `r` has zero L2 norm.
    zero_norm_bits: Vec<u64>,
    /// True iff `metric == Cosine` and at least one stored row had zero L2 norm.
    has_zero_norm: bool,
    /// For `Metric::Cosine`, quantized squared-L2 distance equivalent of `||u-v||² = 2.0`
    /// (`cos = 0`, exact Cosine distance `1.0`), so zero-norm rows rank ahead of negative-cosine rows.
    zero_norm_qdist: u64,
}

impl Sq4Index {
    /// Build a deterministic Split-Nibble SQ4 index in parallel (`O(n · dim)`,
    /// ~30–60 ms for `1M × 128`).
    pub fn build(col: &VectorColumn, metric: Metric) -> Result<Self, VectorError> {
        let n = col.len();
        let dim = col.dim();
        if dim == 0 {
            return Err(VectorError::ZeroDim);
        }
        let half = dim.div_ceil(2);
        let (lo, hi) = compute_quant_bounds(col, metric);
        let inv_span = 1.0 / (hi - lo);

        let mut codes = vec![0u8; n * half];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };

        let avail = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1);
        let threads = avail.min(6);

        if threads <= 1 || n * dim < 2_000_000 {
            encode_sq4_range(
                col,
                metric,
                lo,
                inv_span,
                dim,
                half,
                0,
                &mut codes,
                if metric == Metric::Cosine {
                    Some(&mut zero_norm_bits)
                } else {
                    None
                },
            );
        } else {
            // Chunk along 64-row boundaries so Cosine zero-norm u64 words never alias.
            let chunk_rows = (n.div_ceil(threads).div_ceil(64) * 64).max(64);
            std::thread::scope(|s| {
                let mut code_rest = codes.as_mut_slice();
                let mut z_rest = zero_norm_bits.as_mut_slice();
                let mut row_start = 0usize;
                while row_start < n {
                    let take = chunk_rows.min(n - row_start);
                    let (c_chunk, c_tail) = code_rest.split_at_mut(take * half);
                    code_rest = c_tail;
                    let z_chunk = if metric == Metric::Cosine {
                        let w_take = take.div_ceil(64).min(z_rest.len());
                        let (zw, zt) = z_rest.split_at_mut(w_take);
                        z_rest = zt;
                        Some(zw)
                    } else {
                        None
                    };
                    let rs = row_start;
                    s.spawn(move || {
                        encode_sq4_range(
                            col, metric, lo, inv_span, dim, half, rs, c_chunk, z_chunk,
                        );
                    });
                    row_start += take;
                }
            });
        }

        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        let zero_norm_qdist = cosine_zero_norm_qdist(inv_span, 240.0);
        Ok(Self {
            n,
            dim,
            half,
            metric,
            lo,
            inv_span,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        })
    }

    /// Build a deterministic Split-Nibble SQ4 index directly from a raw
    /// little-endian `f32` byte slice (e.g. a zero-copy `mmap`-ed `.vec` file),
    /// producing byte-for-byte identical codes to [`Sq4Index::build`] without
    /// materializing the `f32` vector column on the heap.
    pub fn build_from_le_bytes(
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        metric: Metric,
    ) -> Result<Self, VectorError> {
        validate_raw_le_bytes(n, dim, raw_bytes)?;
        let half = dim.div_ceil(2);
        let (lo, hi) = compute_quant_bounds_le_bytes(n, dim, raw_bytes, metric);
        let inv_span = 1.0 / (hi - lo);

        let mut codes = vec![0u8; n * half];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };

        let avail = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1);
        let threads = avail.min(6);

        let non_finite_idx = AtomicUsize::new(usize::MAX);
        if threads <= 1 || n.saturating_mul(dim) < 2_000_000 {
            encode_sq4_range_le_bytes(
                raw_bytes,
                metric,
                lo,
                inv_span,
                dim,
                half,
                0,
                &mut codes,
                if metric == Metric::Cosine {
                    Some(&mut zero_norm_bits)
                } else {
                    None
                },
                &non_finite_idx,
            );
        } else {
            let chunk_rows = (n.div_ceil(threads).div_ceil(64) * 64).max(64);
            std::thread::scope(|s| {
                let mut code_rest = codes.as_mut_slice();
                let mut z_rest = zero_norm_bits.as_mut_slice();
                let mut row_start = 0usize;
                let nf = &non_finite_idx;
                while row_start < n {
                    let take = chunk_rows.min(n - row_start);
                    let (c_chunk, c_tail) = code_rest.split_at_mut(take * half);
                    code_rest = c_tail;
                    let z_chunk = if metric == Metric::Cosine {
                        let w_take = take.div_ceil(64).min(z_rest.len());
                        let (zw, zt) = z_rest.split_at_mut(w_take);
                        z_rest = zt;
                        Some(zw)
                    } else {
                        None
                    };
                    let rs = row_start;
                    s.spawn(move || {
                        encode_sq4_range_le_bytes(
                            raw_bytes, metric, lo, inv_span, dim, half, rs, c_chunk, z_chunk, nf,
                        );
                    });
                    row_start += take;
                }
            });
        }
        let bad = non_finite_idx.load(Ordering::Relaxed);
        if bad != usize::MAX {
            return Err(VectorError::NonFinite { index: bad });
        }

        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        let zero_norm_qdist = cosine_zero_norm_qdist(inv_span, 240.0);
        Ok(Self {
            n,
            dim,
            half,
            metric,
            lo,
            inv_span,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        })
    }

    /// Filtered search reranking top-`rerank_k` candidates directly from a raw
    /// little-endian `f32` byte slice (demand-paging only `<= rerank_k` rows
    /// from an `mmap`-ed `.vec` file).
    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_raw_le_bytes(n, dim, raw_bytes)?;
        if query.len() != dim {
            return Err(VectorError::DimMismatch {
                expected: dim,
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VectorError::NonFinite { index: i });
            }
        }
        if dim != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: dim,
            });
        }
        if metric != self.metric {
            return Err(VectorError::DimMismatch {
                expected: self.metric as usize,
                got: metric as usize,
            });
        }
        if n != self.n {
            return Err(VectorError::DimMismatch {
                expected: self.n,
                got: n,
            });
        }
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let Some((q_lo, q_hi)) = self.encode_query(query) else {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k_le_bytes(
                self.n,
                self.dim,
                raw_bytes,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        };
        let r_k = rerank_k.max(k).min(self.n);
        let cands = self.scan_candidates(&q_lo, &q_hi, r_k, rows_opt, filter);
        Ok(rerank_exact_f64_le_bytes(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            cands,
        ))
    }

    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn memory_bytes(&self) -> usize {
        self.codes.capacity() + self.zero_norm_bits.capacity() * std::mem::size_of::<u64>()
    }
    pub fn bytes_per_vector(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.memory_bytes() as f64 / self.n as f64
        }
    }
    pub(crate) fn half(&self) -> usize {
        self.half
    }
    pub(crate) fn lo(&self) -> f64 {
        self.lo
    }
    pub(crate) fn inv_span(&self) -> f64 {
        self.inv_span
    }
    pub(crate) fn codes(&self) -> &[u8] {
        &self.codes
    }
    pub(crate) fn zero_norm_bits(&self) -> &[u64] {
        &self.zero_norm_bits
    }
    pub(crate) fn has_zero_norm(&self) -> bool {
        self.has_zero_norm
    }
    pub(crate) fn zero_norm_qdist(&self) -> u64 {
        self.zero_norm_qdist
    }

    /// Encode query into asymmetric `0..=240` `u8` halves (`q_lo[0..half]`, `q_hi[0..half]`).
    /// Stored 4-bit nibbles `0..=15` scale via `(b & 0x0F) << 4` and `b & 0xF0` to
    /// `0, 16, 32, ..., 240`, enabling NEON `UABD + UDOT` / AVX2 widening `u8` auto-vectorization.
    /// Returns `None` for Cosine exact-zero query (all distances are `1.0`).
    fn encode_query(&self, query: &[f32]) -> Option<(Vec<u8>, Vec<u8>)> {
        let scale = match self.metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &x in query {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    return None;
                }
                1.0 / n2.sqrt()
            }
        };
        let mut q_lo = vec![0u8; self.half];
        let mut q_hi = vec![0u8; self.half];
        for i in 0..self.half {
            let v_lo = query[i] as f64 * scale;
            q_lo[i] = quant_level(v_lo, self.lo, self.inv_span, 240.0);
            let hi_idx = i + self.half;
            if hi_idx < self.dim {
                let v_hi = query[hi_idx] as f64 * scale;
                q_hi[i] = quant_level(v_hi, self.lo, self.inv_span, 240.0);
            }
        }
        Some((q_lo, q_hi))
    }

    /// Approximate top-`k` search with `rerank_k` exact `f64` rerank candidates.
    pub fn search(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        rerank_k: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate(col, q)?;
        self.validate_match(col, q.metric)?;
        if q.k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        match &q.filter {
            None => self.search_core(col, &q.query, q.k, rerank_k, None, RowFilter::All),
            Some(rows) => {
                if rows.is_empty() {
                    return Ok(Vec::new());
                }
                if is_strictly_ascending(rows) {
                    self.search_core(col, &q.query, q.k, rerank_k, Some(rows), RowFilter::All)
                } else {
                    let mut dedup = rows.clone();
                    dedup.sort_unstable();
                    dedup.dedup();
                    self.search_core(col, &q.query, q.k, rerank_k, Some(&dedup), RowFilter::All)
                }
            }
        }
    }

    /// Filtered search accepting either an explicit sorted row list (`rows_opt`)
    /// OR an O(1) [`RowFilter`] bitset (used by `rulite-vec` adaptive planner).
    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        if query.len() != col.dim() {
            return Err(VectorError::DimMismatch {
                expected: col.dim(),
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VectorError::NonFinite { index: i });
            }
        }
        self.validate_match(col, metric)?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        self.search_core(col, query, k, rerank_k, rows_opt, filter)
    }

    fn validate_match(&self, col: &VectorColumn, metric: Metric) -> Result<(), VectorError> {
        if col.dim() != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: col.dim(),
            });
        }
        if metric != self.metric {
            return Err(VectorError::DimMismatch {
                expected: self.metric as usize,
                got: metric as usize,
            });
        }
        if col.len() != self.n {
            return Err(VectorError::DimMismatch {
                expected: self.n,
                got: col.len(),
            });
        }
        Ok(())
    }

    fn search_core(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        let Some((q_lo, q_hi)) = self.encode_query(query) else {
            // Cosine zero-norm query: all distances are identically 1.0, exact scan returns lowest row ids.
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k(
                col,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        };

        let r_k = rerank_k.max(k).min(self.n);
        let cands = self.scan_candidates(&q_lo, &q_hi, r_k, rows_opt, filter);
        Ok(rerank_exact_f64(col, query, self.metric, k, cands))
    }

    fn scan_candidates(
        &self,
        q_lo: &[u8],
        q_hi: &[u8],
        r_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Vec<u32> {
        scan_sq4_candidates_slice(
            self.n,
            self.half,
            self.metric,
            self.has_zero_norm,
            self.zero_norm_qdist,
            &self.codes,
            &self.zero_norm_bits,
            q_lo,
            q_hi,
            r_k,
            rows_opt,
            filter,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_sq4_candidates_slice(
    n: usize,
    half: usize,
    metric: Metric,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
    codes: &[u8],
    zero_norm_bits: &[u64],
    q_lo: &[u8],
    q_hi: &[u8],
    r_k: usize,
    rows_opt: Option<&[u32]>,
    filter: RowFilter<'_>,
) -> Vec<u32> {
    let is_cos = metric == Metric::Cosine && has_zero_norm;
    let zero_qdist = zero_norm_qdist;
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let threads = avail.min(6);

    if let Some(rows_raw) = rows_opt {
        if rows_raw.is_empty() {
            return Vec::new();
        }
        let is_sorted_unique = is_strictly_ascending(rows_raw);
        let owned_filtered: Option<Vec<u32>> = if is_sorted_unique {
            None
        } else {
            let mut v: Vec<u32> = rows_raw
                .iter()
                .copied()
                .filter(|&r| filter.allows(r))
                .collect();
            v.sort_unstable();
            v.dedup();
            Some(v)
        };
        let apply_filter = is_sorted_unique && !matches!(filter, RowFilter::All);
        let rows = owned_filtered.as_deref().unwrap_or(rows_raw);
        if rows.is_empty() {
            return Vec::new();
        }
        if threads <= 1 || rows.len().saturating_mul(half) < 262_144 {
            return scan_sq4_rows(
                codes,
                zero_norm_bits,
                is_cos,
                zero_qdist,
                half,
                q_lo,
                q_hi,
                r_k,
                rows,
                apply_filter,
                filter,
            );
        }
        let chunk = rows.len().div_ceil(threads).clamp(512, 4_096);
        let n_chunks = rows.len().div_ceil(chunk);
        let workers = threads.min(n_chunks);
        let next = AtomicUsize::new(0);
        let parts: Vec<Vec<QCand>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let nx = &next;
                handles.push(s.spawn(move || {
                    let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
                    let mut cutoff = u64::MAX;
                    loop {
                        let ci = nx.fetch_add(1, Ordering::Relaxed);
                        if ci >= n_chunks {
                            break;
                        }
                        let lo = ci * chunk;
                        let hi = (lo + chunk).min(rows.len());
                        if apply_filter {
                            for &r in &rows[lo..hi] {
                                if !filter.allows(r) {
                                    continue;
                                }
                                let d = sq4_row_dist(
                                    codes,
                                    zero_norm_bits,
                                    is_cos,
                                    zero_qdist,
                                    half,
                                    r as usize,
                                    q_lo,
                                    q_hi,
                                );
                                if d <= cutoff {
                                    push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                                }
                            }
                        } else {
                            for &r in &rows[lo..hi] {
                                let d = sq4_row_dist(
                                    codes,
                                    zero_norm_bits,
                                    is_cos,
                                    zero_qdist,
                                    half,
                                    r as usize,
                                    q_lo,
                                    q_hi,
                                );
                                if d <= cutoff {
                                    push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                                }
                            }
                        }
                    }
                    heap.into_vec()
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        return merge_qcands(parts, r_k);
    }

    if threads <= 1 || n.saturating_mul(half) < 262_144 {
        let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
        let mut cutoff = u64::MAX;
        for r in 0..n as u32 {
            if !filter.allows(r) {
                continue;
            }
            let d = sq4_row_dist(
                codes,
                zero_norm_bits,
                is_cos,
                zero_qdist,
                half,
                r as usize,
                q_lo,
                q_hi,
            );
            if d <= cutoff {
                push_qcand(&mut heap, &mut cutoff, r_k, d, r);
            }
        }
        return heap.into_iter().map(|c| c.row).collect();
    }

    let chunk = (262_144 / half.max(1)).clamp(1_024, 8_192);
    let n_chunks = n.div_ceil(chunk);
    let workers = threads.min(n_chunks);
    let next = AtomicUsize::new(0);
    let parts: Vec<Vec<QCand>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let nx = &next;
            handles.push(s.spawn(move || {
                let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
                let mut cutoff = u64::MAX;
                loop {
                    let ci = nx.fetch_add(1, Ordering::Relaxed);
                    if ci >= n_chunks {
                        break;
                    }
                    let lo = ci * chunk;
                    let hi = (lo + chunk).min(n);
                    if matches!(filter, RowFilter::All) && !is_cos {
                        let mut r = lo;
                        while r + 4 <= hi {
                            let off = r * half;
                            let d0 = sq4_l2_u8(&codes[off..off + half], q_lo, q_hi);
                            let d1 = sq4_l2_u8(&codes[off + half..off + 2 * half], q_lo, q_hi);
                            let d2 = sq4_l2_u8(&codes[off + 2 * half..off + 3 * half], q_lo, q_hi);
                            let d3 = sq4_l2_u8(&codes[off + 3 * half..off + 4 * half], q_lo, q_hi);
                            if d0 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d0, r as u32);
                            }
                            if d1 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d1, (r + 1) as u32);
                            }
                            if d2 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d2, (r + 2) as u32);
                            }
                            if d3 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d3, (r + 3) as u32);
                            }
                            r += 4;
                        }
                        while r < hi {
                            let off = r * half;
                            let d = sq4_l2_u8(&codes[off..off + half], q_lo, q_hi);
                            if d <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d, r as u32);
                            }
                            r += 1;
                        }
                    } else {
                        for r in lo..hi {
                            if !filter.allows(r as u32) {
                                continue;
                            }
                            let d = sq4_row_dist(
                                codes,
                                zero_norm_bits,
                                is_cos,
                                zero_qdist,
                                half,
                                r,
                                q_lo,
                                q_hi,
                            );
                            if d <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d, r as u32);
                            }
                        }
                    }
                }
                heap.into_vec()
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    merge_qcands(parts, r_k)
}

#[allow(clippy::too_many_arguments)]
fn encode_sq4_range(
    col: &VectorColumn,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    dim: usize,
    half: usize,
    row_start: usize,
    out_codes: &mut [u8],
    mut out_zbits: Option<&mut [u64]>,
) {
    let rows = out_codes.len() / half;
    for local_r in 0..rows {
        let r = row_start + local_r;
        let row = col.row(r);
        let dst = &mut out_codes[local_r * half..(local_r + 1) * half];
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &x in row {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    if let Some(zb) = out_zbits.as_deref_mut() {
                        zb[local_r >> 6] |= 1u64 << (local_r & 63);
                    }
                    dst.fill(0);
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        for i in 0..half {
            let v_lo = row[i] as f64 * scale;
            let q_lo = quant_level(v_lo, lo, inv_span, 15.0);
            let hi_idx = i + half;
            let q_hi = if hi_idx < dim {
                let v_hi = row[hi_idx] as f64 * scale;
                quant_level(v_hi, lo, inv_span, 15.0)
            } else {
                0
            };
            dst[i] = (q_hi << 4) | (q_lo & 0x0F);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_sq4_range_le_bytes(
    raw_bytes: &[u8],
    metric: Metric,
    lo: f64,
    inv_span: f64,
    dim: usize,
    half: usize,
    row_start: usize,
    out_codes: &mut [u8],
    mut out_zbits: Option<&mut [u64]>,
    non_finite_idx: &AtomicUsize,
) {
    let rows = out_codes.len() / half;
    let row_stride = dim * 4;
    for local_r in 0..rows {
        let r = row_start + local_r;
        let off = r * row_stride;
        let chunks = raw_bytes[off..off + row_stride].as_chunks::<4>().0;
        let dst = &mut out_codes[local_r * half..(local_r + 1) * half];
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for (d, &c) in chunks.iter().enumerate() {
                    let x = f32::from_le_bytes(c);
                    if !x.is_finite() {
                        non_finite_idx.fetch_min(r * dim + d, Ordering::Relaxed);
                        return;
                    }
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    if let Some(zb) = out_zbits.as_deref_mut() {
                        zb[local_r >> 6] |= 1u64 << (local_r & 63);
                    }
                    dst.fill(0);
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        for i in 0..half {
            let x_lo = f32::from_le_bytes(chunks[i]);
            if metric == Metric::L2Squared && !x_lo.is_finite() {
                non_finite_idx.fetch_min(r * dim + i, Ordering::Relaxed);
                return;
            }
            let v_lo = x_lo as f64 * scale;
            let q_lo = quant_level(v_lo, lo, inv_span, 15.0);
            let hi_idx = i + half;
            let q_hi = if hi_idx < dim {
                let x_hi = f32::from_le_bytes(chunks[hi_idx]);
                if metric == Metric::L2Squared && !x_hi.is_finite() {
                    non_finite_idx.fetch_min(r * dim + hi_idx, Ordering::Relaxed);
                    return;
                }
                let v_hi = x_hi as f64 * scale;
                quant_level(v_hi, lo, inv_span, 15.0)
            } else {
                0
            };
            dst[i] = (q_hi << 4) | (q_lo & 0x0F);
        }
    }
}

fn cosine_zero_norm_qdist(inv_span: f64, q_scale: f64) -> u64 {
    let s = q_scale * inv_span;
    let d = 2.0 * s * s;
    if d.is_finite() && d >= 0.0 && d < (u64::MAX - 2) as f64 {
        d.round() as u64
    } else {
        u64::MAX - 2
    }
}

/// Direct-SIMD Split-Nibble SQ4 squared L2 distance in 100% safe Rust.
/// Flat single-loop `u32` accumulation for `code.len() <= 32_768` (overflow-free
/// since `32_768 * 255^2 = 2.13e9 < u32::MAX` per nibble stream) lets LLVM emit
/// ARM NEON `UABD + UDOT` / x86 AVX2 widening MAC with one horizontal reduction
/// per vector; longer slices fall back to `u64`.
#[inline]
pub(crate) fn sq4_l2_u8(code: &[u8], q_lo: &[u8], q_hi: &[u8]) -> u64 {
    debug_assert_eq!(code.len(), q_lo.len());
    debug_assert_eq!(code.len(), q_hi.len());
    if code.len() <= 32_768 {
        let mut s_lo = 0u32;
        let mut s_hi = 0u32;
        for ((&b, &ql), &qh) in code.iter().zip(q_lo.iter()).zip(q_hi.iter()) {
            let lo = (b & 0x0F) << 4;
            let hi = b & 0xF0;
            let d_lo = lo.abs_diff(ql) as u32;
            let d_hi = hi.abs_diff(qh) as u32;
            s_lo += d_lo * d_lo;
            s_hi += d_hi * d_hi;
        }
        return s_lo as u64 + s_hi as u64;
    }
    let mut acc = 0u64;
    for ((&b, &ql), &qh) in code.iter().zip(q_lo.iter()).zip(q_hi.iter()) {
        let lo = (b & 0x0F) << 4;
        let hi = b & 0xF0;
        let d_lo = lo.abs_diff(ql) as u64;
        let d_hi = hi.abs_diff(qh) as u64;
        acc += d_lo * d_lo + d_hi * d_hi;
    }
    acc
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn sq4_row_dist(
    codes: &[u8],
    zero_norm_bits: &[u64],
    is_cos: bool,
    zero_qdist: u64,
    half: usize,
    row: usize,
    q_lo: &[u8],
    q_hi: &[u8],
) -> u64 {
    if is_cos && ((zero_norm_bits[row >> 6] >> (row & 63)) & 1) != 0 {
        return zero_qdist;
    }
    let off = row * half;
    sq4_l2_u8(&codes[off..off + half], q_lo, q_hi)
}

#[allow(clippy::too_many_arguments)]
fn scan_sq4_rows(
    codes: &[u8],
    zero_norm_bits: &[u64],
    is_cos: bool,
    zero_qdist: u64,
    half: usize,
    q_lo: &[u8],
    q_hi: &[u8],
    r_k: usize,
    rows: &[u32],
    apply_filter: bool,
    filter: RowFilter<'_>,
) -> Vec<u32> {
    let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
    let mut cutoff = u64::MAX;
    if apply_filter {
        for &r in rows {
            if !filter.allows(r) {
                continue;
            }
            let d = sq4_row_dist(
                codes,
                zbits_slice(zero_norm_bits),
                is_cos,
                zero_qdist,
                half,
                r as usize,
                q_lo,
                q_hi,
            );
            if d <= cutoff {
                push_qcand(&mut heap, &mut cutoff, r_k, d, r);
            }
        }
    } else {
        for &r in rows {
            let d = sq4_row_dist(
                codes,
                zbits_slice(zero_norm_bits),
                is_cos,
                zero_qdist,
                half,
                r as usize,
                q_lo,
                q_hi,
            );
            if d <= cutoff {
                push_qcand(&mut heap, &mut cutoff, r_k, d, r);
            }
        }
    }
    heap.into_iter().map(|c| c.row).collect()
}

#[inline]
fn zbits_slice(s: &[u64]) -> &[u64] {
    s
}

/// 8-bit Scalar Quantized index (`dim` bytes/vec) for `QualityTarget::High99`
/// and outlier-heavy datasets where 4-bit quantization clips too aggressively.
#[derive(Clone, Debug, PartialEq)]
pub struct Sq8Index {
    n: usize,
    dim: usize,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    codes: Vec<u8>,
    zero_norm_bits: Vec<u64>,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
}

impl Sq8Index {
    /// Build a deterministic SQ8 index in parallel (`O(n · dim)`).
    pub fn build(col: &VectorColumn, metric: Metric) -> Result<Self, VectorError> {
        let n = col.len();
        let dim = col.dim();
        if dim == 0 {
            return Err(VectorError::ZeroDim);
        }
        let (lo, hi) = compute_quant_bounds(col, metric);
        let inv_span = 1.0 / (hi - lo);

        let mut codes = vec![0u8; n * dim];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };

        let avail = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1);
        let threads = avail.min(6);

        if threads <= 1 || n * dim < 2_000_000 {
            encode_sq8_range(
                col,
                metric,
                lo,
                inv_span,
                dim,
                0,
                &mut codes,
                if metric == Metric::Cosine {
                    Some(&mut zero_norm_bits)
                } else {
                    None
                },
            );
        } else {
            let chunk_rows = (n.div_ceil(threads).div_ceil(64) * 64).max(64);
            std::thread::scope(|s| {
                let mut code_rest = codes.as_mut_slice();
                let mut z_rest = zero_norm_bits.as_mut_slice();
                let mut row_start = 0usize;
                while row_start < n {
                    let take = chunk_rows.min(n - row_start);
                    let (c_chunk, c_tail) = code_rest.split_at_mut(take * dim);
                    code_rest = c_tail;
                    let z_chunk = if metric == Metric::Cosine {
                        let w_take = take.div_ceil(64).min(z_rest.len());
                        let (zw, zt) = z_rest.split_at_mut(w_take);
                        z_rest = zt;
                        Some(zw)
                    } else {
                        None
                    };
                    let rs = row_start;
                    s.spawn(move || {
                        encode_sq8_range(col, metric, lo, inv_span, dim, rs, c_chunk, z_chunk);
                    });
                    row_start += take;
                }
            });
        }

        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        let zero_norm_qdist = cosine_zero_norm_qdist(inv_span, 255.0);
        Ok(Self {
            n,
            dim,
            metric,
            lo,
            inv_span,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        })
    }

    /// Build a deterministic SQ8 index directly from a raw little-endian `f32`
    /// byte slice (e.g. a zero-copy `mmap`-ed `.vec` file), producing
    /// byte-for-byte identical codes to [`Sq8Index::build`] without
    /// materializing the `f32` vector column on the heap.
    pub fn build_from_le_bytes(
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        metric: Metric,
    ) -> Result<Self, VectorError> {
        validate_raw_le_bytes(n, dim, raw_bytes)?;
        let (lo, hi) = compute_quant_bounds_le_bytes(n, dim, raw_bytes, metric);
        let inv_span = 1.0 / (hi - lo);

        let mut codes = vec![0u8; n * dim];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };

        let avail = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1);
        let threads = avail.min(6);

        let non_finite_idx = AtomicUsize::new(usize::MAX);
        if threads <= 1 || n.saturating_mul(dim) < 2_000_000 {
            encode_sq8_range_le_bytes(
                raw_bytes,
                metric,
                lo,
                inv_span,
                dim,
                0,
                &mut codes,
                if metric == Metric::Cosine {
                    Some(&mut zero_norm_bits)
                } else {
                    None
                },
                &non_finite_idx,
            );
        } else {
            let chunk_rows = (n.div_ceil(threads).div_ceil(64) * 64).max(64);
            std::thread::scope(|s| {
                let mut code_rest = codes.as_mut_slice();
                let mut z_rest = zero_norm_bits.as_mut_slice();
                let mut row_start = 0usize;
                let nf = &non_finite_idx;
                while row_start < n {
                    let take = chunk_rows.min(n - row_start);
                    let (c_chunk, c_tail) = code_rest.split_at_mut(take * dim);
                    code_rest = c_tail;
                    let z_chunk = if metric == Metric::Cosine {
                        let w_take = take.div_ceil(64).min(z_rest.len());
                        let (zw, zt) = z_rest.split_at_mut(w_take);
                        z_rest = zt;
                        Some(zw)
                    } else {
                        None
                    };
                    let rs = row_start;
                    s.spawn(move || {
                        encode_sq8_range_le_bytes(
                            raw_bytes, metric, lo, inv_span, dim, rs, c_chunk, z_chunk, nf,
                        );
                    });
                    row_start += take;
                }
            });
        }
        let bad = non_finite_idx.load(Ordering::Relaxed);
        if bad != usize::MAX {
            return Err(VectorError::NonFinite { index: bad });
        }

        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        let zero_norm_qdist = cosine_zero_norm_qdist(inv_span, 255.0);
        Ok(Self {
            n,
            dim,
            metric,
            lo,
            inv_span,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        })
    }

    /// Filtered search reranking top-`rerank_k` candidates directly from a raw
    /// little-endian `f32` byte slice (demand-paging only `<= rerank_k` rows
    /// from an `mmap`-ed `.vec` file).
    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_raw_le_bytes(n, dim, raw_bytes)?;
        if query.len() != dim {
            return Err(VectorError::DimMismatch {
                expected: dim,
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VectorError::NonFinite { index: i });
            }
        }
        if dim != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: dim,
            });
        }
        if metric != self.metric {
            return Err(VectorError::DimMismatch {
                expected: self.metric as usize,
                got: metric as usize,
            });
        }
        if n != self.n {
            return Err(VectorError::DimMismatch {
                expected: self.n,
                got: n,
            });
        }
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let Some(q_u8) = self.encode_query(query) else {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k_le_bytes(
                self.n,
                self.dim,
                raw_bytes,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        };
        let r_k = rerank_k.max(k).min(self.n);
        let cands = self.scan_candidates(&q_u8, r_k, rows_opt, filter);
        Ok(rerank_exact_f64_le_bytes(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            cands,
        ))
    }

    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn memory_bytes(&self) -> usize {
        self.codes.capacity() + self.zero_norm_bits.capacity() * std::mem::size_of::<u64>()
    }
    pub fn bytes_per_vector(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.memory_bytes() as f64 / self.n as f64
        }
    }
    pub(crate) fn lo(&self) -> f64 {
        self.lo
    }
    pub(crate) fn inv_span(&self) -> f64 {
        self.inv_span
    }
    pub(crate) fn codes(&self) -> &[u8] {
        &self.codes
    }
    pub(crate) fn zero_norm_bits(&self) -> &[u64] {
        &self.zero_norm_bits
    }
    pub(crate) fn has_zero_norm(&self) -> bool {
        self.has_zero_norm
    }
    pub(crate) fn zero_norm_qdist(&self) -> u64 {
        self.zero_norm_qdist
    }

    fn encode_query(&self, query: &[f32]) -> Option<Vec<u8>> {
        let scale = match self.metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &x in query {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    return None;
                }
                1.0 / n2.sqrt()
            }
        };
        let mut q = Vec::with_capacity(self.dim);
        for &x in query {
            q.push(quant_level(x as f64 * scale, self.lo, self.inv_span, 255.0));
        }
        Some(q)
    }

    pub fn search(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        rerank_k: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate(col, q)?;
        self.validate_match(col, q.metric)?;
        if q.k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        match &q.filter {
            None => self.search_core(col, &q.query, q.k, rerank_k, None, RowFilter::All),
            Some(rows) => {
                if rows.is_empty() {
                    return Ok(Vec::new());
                }
                if is_strictly_ascending(rows) {
                    self.search_core(col, &q.query, q.k, rerank_k, Some(rows), RowFilter::All)
                } else {
                    let mut dedup = rows.clone();
                    dedup.sort_unstable();
                    dedup.dedup();
                    self.search_core(col, &q.query, q.k, rerank_k, Some(&dedup), RowFilter::All)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        if query.len() != col.dim() {
            return Err(VectorError::DimMismatch {
                expected: col.dim(),
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VectorError::NonFinite { index: i });
            }
        }
        self.validate_match(col, metric)?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        self.search_core(col, query, k, rerank_k, rows_opt, filter)
    }

    fn validate_match(&self, col: &VectorColumn, metric: Metric) -> Result<(), VectorError> {
        if col.dim() != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: col.dim(),
            });
        }
        if metric != self.metric {
            return Err(VectorError::DimMismatch {
                expected: self.metric as usize,
                got: metric as usize,
            });
        }
        if col.len() != self.n {
            return Err(VectorError::DimMismatch {
                expected: self.n,
                got: col.len(),
            });
        }
        Ok(())
    }

    fn search_core(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        let Some(q_u8) = self.encode_query(query) else {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k(
                col,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        };
        let r_k = rerank_k.max(k).min(self.n);
        let cands = self.scan_candidates(&q_u8, r_k, rows_opt, filter);
        Ok(rerank_exact_f64(col, query, self.metric, k, cands))
    }

    fn scan_candidates(
        &self,
        q_u8: &[u8],
        r_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Vec<u32> {
        scan_sq8_candidates_slice(
            self.n,
            self.dim,
            self.metric,
            self.has_zero_norm,
            self.zero_norm_qdist,
            &self.codes,
            &self.zero_norm_bits,
            q_u8,
            r_k,
            rows_opt,
            filter,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_sq8_candidates_slice(
    n: usize,
    dim: usize,
    metric: Metric,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
    codes: &[u8],
    zero_norm_bits: &[u64],
    q_u8: &[u8],
    r_k: usize,
    rows_opt: Option<&[u32]>,
    filter: RowFilter<'_>,
) -> Vec<u32> {
    let is_cos = metric == Metric::Cosine && has_zero_norm;
    let zero_qdist = zero_norm_qdist;
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let threads = avail.min(6);

    if let Some(rows_raw) = rows_opt {
        if rows_raw.is_empty() {
            return Vec::new();
        }
        let is_sorted_unique = is_strictly_ascending(rows_raw);
        let owned_filtered: Option<Vec<u32>> = if is_sorted_unique {
            None
        } else {
            let mut v: Vec<u32> = rows_raw
                .iter()
                .copied()
                .filter(|&r| filter.allows(r))
                .collect();
            v.sort_unstable();
            v.dedup();
            Some(v)
        };
        let apply_filter = is_sorted_unique && !matches!(filter, RowFilter::All);
        let rows = owned_filtered.as_deref().unwrap_or(rows_raw);
        if rows.is_empty() {
            return Vec::new();
        }
        if threads <= 1 || rows.len().saturating_mul(dim) < 524_288 {
            let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
            let mut cutoff = u64::MAX;
            if apply_filter {
                for &r in rows {
                    if !filter.allows(r) {
                        continue;
                    }
                    let d = sq8_row_dist(
                        codes,
                        zero_norm_bits,
                        is_cos,
                        zero_qdist,
                        dim,
                        r as usize,
                        q_u8,
                    );
                    if d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                    }
                }
            } else {
                for &r in rows {
                    let d = sq8_row_dist(
                        codes,
                        zero_norm_bits,
                        is_cos,
                        zero_qdist,
                        dim,
                        r as usize,
                        q_u8,
                    );
                    if d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                    }
                }
            }
            return heap.into_iter().map(|c| c.row).collect();
        }
        let chunk = rows.len().div_ceil(threads).clamp(512, 4_096);
        let n_chunks = rows.len().div_ceil(chunk);
        let workers = threads.min(n_chunks);
        let next = AtomicUsize::new(0);
        let parts: Vec<Vec<QCand>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let nx = &next;
                handles.push(s.spawn(move || {
                    let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
                    let mut cutoff = u64::MAX;
                    loop {
                        let ci = nx.fetch_add(1, Ordering::Relaxed);
                        if ci >= n_chunks {
                            break;
                        }
                        let lo = ci * chunk;
                        let hi = (lo + chunk).min(rows.len());
                        if apply_filter {
                            for &r in &rows[lo..hi] {
                                if !filter.allows(r) {
                                    continue;
                                }
                                let d = sq8_row_dist(
                                    codes,
                                    zero_norm_bits,
                                    is_cos,
                                    zero_qdist,
                                    dim,
                                    r as usize,
                                    q_u8,
                                );
                                if d <= cutoff {
                                    push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                                }
                            }
                        } else {
                            for &r in &rows[lo..hi] {
                                let d = sq8_row_dist(
                                    codes,
                                    zero_norm_bits,
                                    is_cos,
                                    zero_qdist,
                                    dim,
                                    r as usize,
                                    q_u8,
                                );
                                if d <= cutoff {
                                    push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                                }
                            }
                        }
                    }
                    heap.into_vec()
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        return merge_qcands(parts, r_k);
    }

    if threads <= 1 || n.saturating_mul(dim) < 524_288 {
        let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
        let mut cutoff = u64::MAX;
        for r in 0..n as u32 {
            if !filter.allows(r) {
                continue;
            }
            let d = sq8_row_dist(
                codes,
                zero_norm_bits,
                is_cos,
                zero_qdist,
                dim,
                r as usize,
                q_u8,
            );
            if d <= cutoff {
                push_qcand(&mut heap, &mut cutoff, r_k, d, r);
            }
        }
        return heap.into_iter().map(|c| c.row).collect();
    }

    let chunk = (524_288 / dim.max(1)).clamp(1_024, 8_192);
    let n_chunks = n.div_ceil(chunk);
    let workers = threads.min(n_chunks);
    let next = AtomicUsize::new(0);
    let parts: Vec<Vec<QCand>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let nx = &next;
            handles.push(s.spawn(move || {
                let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
                let mut cutoff = u64::MAX;
                loop {
                    let ci = nx.fetch_add(1, Ordering::Relaxed);
                    if ci >= n_chunks {
                        break;
                    }
                    let lo = ci * chunk;
                    let hi = (lo + chunk).min(n);
                    if matches!(filter, RowFilter::All) && !is_cos {
                        let mut r = lo;
                        while r + 4 <= hi {
                            let off = r * dim;
                            let d0 = sq8_l2_u8(&codes[off..off + dim], q_u8);
                            let d1 = sq8_l2_u8(&codes[off + dim..off + 2 * dim], q_u8);
                            let d2 = sq8_l2_u8(&codes[off + 2 * dim..off + 3 * dim], q_u8);
                            let d3 = sq8_l2_u8(&codes[off + 3 * dim..off + 4 * dim], q_u8);
                            if d0 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d0, r as u32);
                            }
                            if d1 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d1, (r + 1) as u32);
                            }
                            if d2 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d2, (r + 2) as u32);
                            }
                            if d3 <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d3, (r + 3) as u32);
                            }
                            r += 4;
                        }
                        while r < hi {
                            let off = r * dim;
                            let d = sq8_l2_u8(&codes[off..off + dim], q_u8);
                            if d <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d, r as u32);
                            }
                            r += 1;
                        }
                    } else {
                        for r in lo..hi {
                            if !filter.allows(r as u32) {
                                continue;
                            }
                            let d = sq8_row_dist(
                                codes,
                                zero_norm_bits,
                                is_cos,
                                zero_qdist,
                                dim,
                                r,
                                q_u8,
                            );
                            if d <= cutoff {
                                push_qcand(&mut heap, &mut cutoff, r_k, d, r as u32);
                            }
                        }
                    }
                }
                heap.into_vec()
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    merge_qcands(parts, r_k)
}

#[allow(clippy::too_many_arguments)]
fn encode_sq8_range(
    col: &VectorColumn,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    dim: usize,
    row_start: usize,
    out_codes: &mut [u8],
    mut out_zbits: Option<&mut [u64]>,
) {
    let rows = out_codes.len() / dim;
    for local_r in 0..rows {
        let r = row_start + local_r;
        let row = col.row(r);
        let dst = &mut out_codes[local_r * dim..(local_r + 1) * dim];
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &x in row {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    if let Some(zb) = out_zbits.as_deref_mut() {
                        zb[local_r >> 6] |= 1u64 << (local_r & 63);
                    }
                    dst.fill(0);
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        for i in 0..dim {
            dst[i] = quant_level(row[i] as f64 * scale, lo, inv_span, 255.0);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_sq8_range_le_bytes(
    raw_bytes: &[u8],
    metric: Metric,
    lo: f64,
    inv_span: f64,
    dim: usize,
    row_start: usize,
    out_codes: &mut [u8],
    mut out_zbits: Option<&mut [u64]>,
    non_finite_idx: &AtomicUsize,
) {
    let rows = out_codes.len() / dim;
    let row_stride = dim * 4;
    for local_r in 0..rows {
        let r = row_start + local_r;
        let off = r * row_stride;
        let chunks = raw_bytes[off..off + row_stride].as_chunks::<4>().0;
        let dst = &mut out_codes[local_r * dim..(local_r + 1) * dim];
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for (d, &c) in chunks.iter().enumerate() {
                    let x = f32::from_le_bytes(c);
                    if !x.is_finite() {
                        non_finite_idx.fetch_min(r * dim + d, Ordering::Relaxed);
                        return;
                    }
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    if let Some(zb) = out_zbits.as_deref_mut() {
                        zb[local_r >> 6] |= 1u64 << (local_r & 63);
                    }
                    dst.fill(0);
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        for i in 0..dim {
            let x = f32::from_le_bytes(chunks[i]);
            if metric == Metric::L2Squared && !x.is_finite() {
                non_finite_idx.fetch_min(r * dim + i, Ordering::Relaxed);
                return;
            }
            dst[i] = quant_level(x as f64 * scale, lo, inv_span, 255.0);
        }
    }
}

#[inline]
pub(crate) fn sq8_l2_u8(code: &[u8], q: &[u8]) -> u64 {
    debug_assert_eq!(code.len(), q.len());
    // 65536 * 255^2 = 4,261,478,400 < u32::MAX (zero overflow):
    // flat single-loop u32 accumulation lets LLVM emit ARM NEON UABD + UDOT
    // with one horizontal reduction per vector.
    if code.len() <= 65_536 {
        let mut s = 0u32;
        for (&c, &qv) in code.iter().zip(q.iter()) {
            let d = c.abs_diff(qv) as u32;
            s += d * d;
        }
        return s as u64;
    }
    let mut acc = 0u64;
    for (&c, &qv) in code.iter().zip(q.iter()) {
        let d = c.abs_diff(qv) as u64;
        acc += d * d;
    }
    acc
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn sq8_row_dist(
    codes: &[u8],
    zero_norm_bits: &[u64],
    is_cos: bool,
    zero_qdist: u64,
    dim: usize,
    row: usize,
    q: &[u8],
) -> u64 {
    if is_cos && ((zero_norm_bits[row >> 6] >> (row & 63)) & 1) != 0 {
        return zero_qdist;
    }
    let off = row * dim;
    sq8_l2_u8(&codes[off..off + dim], q)
}

#[inline]
pub(crate) fn push_qcand(
    heap: &mut BinaryHeap<QCand>,
    cutoff: &mut u64,
    r_k: usize,
    dist: u64,
    row: u32,
) {
    let c = QCand { dist, row };
    if heap.len() < r_k {
        heap.push(c);
        if heap.len() == r_k {
            *cutoff = heap.peek().expect("non-empty").dist;
        }
    } else {
        let mut replaced = false;
        if let Some(mut worst) = heap.peek_mut() {
            if c < *worst {
                *worst = c;
                replaced = true;
            }
        }
        if replaced {
            *cutoff = heap.peek().expect("non-empty").dist;
        }
    }
}

fn merge_qcands(parts: Vec<Vec<QCand>>, r_k: usize) -> Vec<u32> {
    let mut all: Vec<QCand> = parts.into_iter().flatten().collect();
    if all.len() > r_k {
        all.select_nth_unstable(r_k);
        all.truncate(r_k);
    }
    all.into_iter().map(|c| c.row).collect()
}

pub(crate) fn materialize_rows(
    n: usize,
    rows_opt: Option<&[u32]>,
    filter: RowFilter<'_>,
) -> Option<Vec<u32>> {
    if let Some(rows) = rows_opt {
        let mut out: Vec<u32> = rows.iter().copied().filter(|&r| filter.allows(r)).collect();
        if !is_strictly_ascending(rows) {
            out.sort_unstable();
            out.dedup();
        }
        return Some(out);
    }
    if matches!(filter, RowFilter::All) {
        return None;
    }
    let mut out = Vec::new();
    for r in 0..n as u32 {
        if filter.allows(r) {
            out.push(r);
        }
    }
    Some(out)
}

/// Sort candidate `row_id`s ascending for DRAM row-buffer locality, then
/// rerank with exact `f64` [`distance`] so returned `Neighbor.distance` is
/// bit-identical to [`nearest_k`].
pub(crate) fn rerank_exact_f64(
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
    k: usize,
    mut cands: Vec<u32>,
) -> Vec<Neighbor> {
    cands.sort_unstable();
    cands.dedup();
    let mut heap: BinaryHeap<Reverse<ExactCand>> = BinaryHeap::with_capacity(cands.len());
    for row in cands {
        let d = distance(metric, col.row(row as usize), query);
        heap.push(Reverse(ExactCand { dist: d, row }));
    }
    let mut out = Vec::with_capacity(k.min(heap.len()));
    while out.len() < k {
        let Some(Reverse(c)) = heap.pop() else {
            break;
        };
        out.push(Neighbor {
            row: c.row,
            distance: c.dist,
        });
    }
    out
}

pub(crate) fn rerank_exact_f64_le_bytes(
    raw_bytes: &[u8],
    dim: usize,
    query: &[f32],
    metric: Metric,
    k: usize,
    mut cands: Vec<u32>,
) -> Vec<Neighbor> {
    cands.sort_unstable();
    cands.dedup();
    let row_stride = dim * 4;
    let mut heap: BinaryHeap<Reverse<ExactCand>> = BinaryHeap::with_capacity(cands.len());
    for row in cands {
        let off = (row as usize) * row_stride;
        let d = distance_le_bytes(metric, &raw_bytes[off..off + row_stride], query);
        heap.push(Reverse(ExactCand { dist: d, row }));
    }
    let mut out = Vec::with_capacity(k.min(heap.len()));
    while out.len() < k {
        let Some(Reverse(c)) = heap.pop() else {
            break;
        };
        out.push(Neighbor {
            row: c.row,
            distance: c.dist,
        });
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct ExactCand {
    pub(crate) dist: f64,
    pub(crate) row: u32,
}
impl Eq for ExactCand {}
impl PartialOrd for ExactCand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ExactCand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then(self.row.cmp(&other.row))
    }
}

// ---------------------------------------------------------------------------
// 1-bit mean-centered binary quantization (`Bq1Index`, issue #369)
// ---------------------------------------------------------------------------

/// Compute deterministic per-dimension means from up to 4,096 evenly-strided rows.
/// For `Metric::Cosine`, rows are L2-normalized before accumulation (zero-norm rows skipped).
fn compute_bq1_means(col: &VectorColumn, metric: Metric) -> Vec<f32> {
    let n = col.len();
    let dim = col.dim();
    if n == 0 || dim == 0 {
        return vec![0.0f32; dim];
    }
    let sample_n = n.min(4_096);
    let mut sums = vec![0.0f64; dim];
    let mut valid_rows = 0usize;
    for s in 0..sample_n {
        let r = ((s as u64 * n as u64) / sample_n as u64) as usize;
        let row = col.row(r);
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &x in row {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 || !n2.is_finite() {
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        for (d, &x) in row.iter().enumerate() {
            let v = x as f64 * scale;
            if v.is_finite() {
                sums[d] += v;
            }
        }
        valid_rows += 1;
    }
    if valid_rows == 0 {
        return vec![0.0f32; dim];
    }
    let inv = 1.0 / valid_rows as f64;
    sums.into_iter().map(|s| (s * inv) as f32).collect()
}

/// Raw little-endian byte counterpart of [`compute_bq1_means`] (avoids heap materialization).
fn compute_bq1_means_le_bytes(n: usize, dim: usize, raw_bytes: &[u8], metric: Metric) -> Vec<f32> {
    if n == 0 || dim == 0 {
        return vec![0.0f32; dim];
    }
    let sample_n = n.min(4_096);
    let row_stride = dim * 4;
    let mut sums = vec![0.0f64; dim];
    let mut valid_rows = 0usize;
    for s in 0..sample_n {
        let r = ((s as u64 * n as u64) / sample_n as u64) as usize;
        let off = r * row_stride;
        let (chunks, _) = raw_bytes[off..off + row_stride].as_chunks::<4>();
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &c in chunks {
                    let xf = f32::from_le_bytes(c) as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 || !n2.is_finite() {
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        for (d, &c) in chunks.iter().enumerate() {
            let v = f32::from_le_bytes(c) as f64 * scale;
            if v.is_finite() {
                sums[d] += v;
            }
        }
        valid_rows += 1;
    }
    if valid_rows == 0 {
        return vec![0.0f32; dim];
    }
    let inv = 1.0 / valid_rows as f64;
    sums.into_iter().map(|s| (s * inv) as f32).collect()
}

#[allow(clippy::too_many_arguments)]
fn encode_bq1_range(
    col: &VectorColumn,
    metric: Metric,
    means: &[f32],
    dim: usize,
    words_per_vec: usize,
    row_start: usize,
    out_codes: &mut [u8],
    mut zbits: Option<&mut [u64]>,
) {
    let row_bytes = words_per_vec * 8;
    let take = out_codes.len() / row_bytes;
    for local in 0..take {
        let r = row_start + local;
        let row = col.row(r);
        let dst = &mut out_codes[local * row_bytes..(local + 1) * row_bytes];
        let scale = match metric {
            Metric::L2Squared => 1.0f64,
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for &x in row {
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if n2 == 0.0 {
                    if let Some(zb) = zbits.as_deref_mut() {
                        zb[local >> 6] |= 1u64 << (local & 63);
                    }
                    dst.fill(0);
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        for w in 0..words_per_vec {
            let d_base = w * 64;
            let d_end = (d_base + 64).min(dim);
            let mut word = 0u64;
            for d in d_base..d_end {
                let v = (row[d] as f64 * scale) as f32;
                if v >= means[d] {
                    word |= 1u64 << (d - d_base);
                }
            }
            dst[w * 8..(w + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_bq1_range_le_bytes(
    raw_bytes: &[u8],
    metric: Metric,
    means: &[f32],
    dim: usize,
    words_per_vec: usize,
    row_start: usize,
    out_codes: &mut [u8],
    mut zbits: Option<&mut [u64]>,
    non_finite_idx: &AtomicUsize,
) {
    let row_bytes = words_per_vec * 8;
    let src_stride = dim * 4;
    let take = out_codes.len() / row_bytes;
    for local in 0..take {
        let r = row_start + local;
        let off = r * src_stride;
        let (chunks, _) = raw_bytes[off..off + src_stride].as_chunks::<4>();
        let dst = &mut out_codes[local * row_bytes..(local + 1) * row_bytes];
        let mut is_bad = false;
        let scale = match metric {
            Metric::L2Squared => {
                for (d, &c) in chunks.iter().enumerate() {
                    if !f32::from_le_bytes(c).is_finite() {
                        non_finite_idx.fetch_min(r * dim + d, Ordering::Relaxed);
                        is_bad = true;
                        break;
                    }
                }
                1.0f64
            }
            Metric::Cosine => {
                let mut n2 = 0.0f64;
                for (d, &c) in chunks.iter().enumerate() {
                    let x = f32::from_le_bytes(c);
                    if !x.is_finite() {
                        non_finite_idx.fetch_min(r * dim + d, Ordering::Relaxed);
                        is_bad = true;
                        break;
                    }
                    let xf = x as f64;
                    n2 += xf * xf;
                }
                if !is_bad && n2 == 0.0 {
                    if let Some(zb) = zbits.as_deref_mut() {
                        zb[local >> 6] |= 1u64 << (local & 63);
                    }
                    dst.fill(0);
                    continue;
                }
                1.0 / n2.sqrt()
            }
        };
        if is_bad {
            dst.fill(0);
            continue;
        }
        for w in 0..words_per_vec {
            let d_base = w * 64;
            let d_end = (d_base + 64).min(dim);
            let mut word = 0u64;
            for d in d_base..d_end {
                let v = (f32::from_le_bytes(chunks[d]) as f64 * scale) as f32;
                if v >= means[d] {
                    word |= 1u64 << (d - d_base);
                }
            }
            dst[w * 8..(w + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
    }
}

/// Safe 4-bit asymmetric bit-sliced `popcnt` distance kernel between a packed
/// little-endian `u64` 1-bit code row and 4 query bit-planes (`0 unsafe`).
///
/// The stored row encodes signs `s_d = 2*b_d - 1 ∈ {-1, +1}` of `(x_d - mean_d)`.
/// The query encodes centered `(q_d - mean_d)` into 4-bit unsigned levels
/// `u_d ∈ {0..=15}` (signed weight `2*u_d - 15 ∈ {-15..=+15}`), split across
/// `q_planes[0..4]`. Expanding `∑ s_d * (2*u_d - 15)` and dropping the
/// row-independent query constant `15*dim - 2*∑ u_d` leaves
/// `signed_dot = 2 * ∑ (b_d * u_d) - 15 * ∑ b_d ∈ [-15*dim, +15*dim]`.
/// Returned distance `15*dim - signed_dot` is strictly monotonic with exact
/// negative dot product and bounded in `[0, 30*dim]`.
#[inline]
pub(crate) fn bq1_asym_dist_bytes(code_bytes: &[u8], q_planes: &[Vec<u64>; 4], dim: usize) -> u64 {
    let (chunks, _) = code_bytes.as_chunks::<8>();
    let q0 = q_planes[0].as_slice();
    let q1 = q_planes[1].as_slice();
    let q2 = q_planes[2].as_slice();
    let q3 = q_planes[3].as_slice();
    debug_assert_eq!(chunks.len(), q0.len());
    debug_assert_eq!(chunks.len(), q1.len());
    debug_assert_eq!(chunks.len(), q2.len());
    debug_assert_eq!(chunks.len(), q3.len());
    let mut p0 = 0u64;
    let mut p1 = 0u64;
    let mut p2 = 0u64;
    let mut p3 = 0u64;
    let mut pop_s = 0u64;
    for ((((c, &b0), &b1), &b2), &b3) in chunks
        .iter()
        .zip(q0.iter())
        .zip(q1.iter())
        .zip(q2.iter())
        .zip(q3.iter())
    {
        let w = u64::from_le_bytes(*c);
        p0 += u64::from((w & b0).count_ones());
        p1 += u64::from((w & b1).count_ones());
        p2 += u64::from((w & b2).count_ones());
        p3 += u64::from((w & b3).count_ones());
        pop_s += u64::from(w.count_ones());
    }
    let dot_u = p0 + (p1 << 1) + (p2 << 2) + (p3 << 3);
    let signed_dot = (dot_u as i64) * 2 - (pop_s as i64) * 15;
    ((dim as i64) * 15 - signed_dot) as u64
}

/// Encode a query vector into 4-bit asymmetric bit-planes `q_planes[0..4]`
/// using stored per-dimension `means`. Returns `false` if `metric == Cosine`
/// and the query has zero norm, or if the centered query has max abs value `0`
/// (in which case callers fall back to exact `nearest_k`).
#[inline]
pub(crate) fn encode_bq1_query_into(
    metric: Metric,
    dim: usize,
    words_per_vec: usize,
    means: &[f32],
    query: &[f32],
    q_planes: &mut [Vec<u64>; 4],
) -> bool {
    for p in q_planes.iter_mut() {
        p.clear();
    }
    let scale = match metric {
        Metric::L2Squared => 1.0f64,
        Metric::Cosine => {
            let mut n2 = 0.0f64;
            for &x in query {
                let xf = x as f64;
                n2 += xf * xf;
            }
            if n2 == 0.0 {
                return false;
            }
            1.0 / n2.sqrt()
        }
    };
    let mut max_abs = 0.0f64;
    for d in 0..dim {
        let centered = query[d] as f64 * scale - means[d] as f64;
        let a = centered.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    if max_abs == 0.0 || !max_abs.is_finite() {
        return false;
    }
    let inv_max = 1.0 / max_abs;
    for w in 0..words_per_vec {
        let d_base = w * 64;
        let d_end = (d_base + 64).min(dim);
        let (mut w0, mut w1, mut w2, mut w3) = (0u64, 0u64, 0u64, 0u64);
        for d in d_base..d_end {
            let centered = query[d] as f64 * scale - means[d] as f64;
            let u = ((centered * inv_max + 1.0) * 7.5 + 0.5)
                .floor()
                .clamp(0.0, 15.0) as u8;
            let bit = 1u64 << (d - d_base);
            if (u & 1) != 0 {
                w0 |= bit;
            }
            if (u & 2) != 0 {
                w1 |= bit;
            }
            if (u & 4) != 0 {
                w2 |= bit;
            }
            if (u & 8) != 0 {
                w3 |= bit;
            }
        }
        q_planes[0].push(w0);
        q_planes[1].push(w1);
        q_planes[2].push(w2);
        q_planes[3].push(w3);
    }
    true
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn bq1_row_dist(
    codes: &[u8],
    zero_norm_bits: &[u64],
    is_cos: bool,
    zero_qdist: u64,
    dim: usize,
    row_bytes: usize,
    row: usize,
    q_planes: &[Vec<u64>; 4],
) -> u64 {
    if is_cos && ((zero_norm_bits[row >> 6] >> (row & 63)) & 1) != 0 {
        return zero_qdist;
    }
    let off = row * row_bytes;
    bq1_asym_dist_bytes(&codes[off..off + row_bytes], q_planes, dim)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_bq1_candidates_slice(
    n: usize,
    dim: usize,
    words_per_vec: usize,
    metric: Metric,
    has_zero_norm: bool,
    codes: &[u8],
    zero_norm_bits: &[u64],
    q_planes: &[Vec<u64>; 4],
    r_k: usize,
    rows_opt: Option<&[u32]>,
    filter: RowFilter<'_>,
) -> Vec<u32> {
    if n == 0 || r_k == 0 {
        return Vec::new();
    }
    let row_bytes = words_per_vec * 8;
    let is_cos = metric == Metric::Cosine && has_zero_norm;
    let zero_qdist = (30 * dim as u64).saturating_add(1);

    if let Some(rows_raw) = rows_opt {
        if rows_raw.is_empty() {
            return Vec::new();
        }
        let is_sorted_unique = is_strictly_ascending(rows_raw);
        let owned_filtered: Option<Vec<u32>> = if is_sorted_unique {
            None
        } else {
            let mut v: Vec<u32> = rows_raw
                .iter()
                .copied()
                .filter(|&r| filter.allows(r))
                .collect();
            v.sort_unstable();
            v.dedup();
            Some(v)
        };
        let apply_filter = is_sorted_unique && !matches!(filter, RowFilter::All);
        let rows = owned_filtered.as_deref().unwrap_or(rows_raw);
        if rows.is_empty() {
            return Vec::new();
        }
        let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
        let mut cutoff = u64::MAX;
        if apply_filter {
            for &r in rows {
                if !filter.allows(r) {
                    continue;
                }
                let d = bq1_row_dist(
                    codes,
                    zero_norm_bits,
                    is_cos,
                    zero_qdist,
                    dim,
                    row_bytes,
                    r as usize,
                    q_planes,
                );
                if heap.len() < r_k || d <= cutoff {
                    push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                }
            }
        } else {
            for &r in rows {
                let d = bq1_row_dist(
                    codes,
                    zero_norm_bits,
                    is_cos,
                    zero_qdist,
                    dim,
                    row_bytes,
                    r as usize,
                    q_planes,
                );
                if heap.len() < r_k || d <= cutoff {
                    push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                }
            }
        }
        return heap.into_iter().map(|c| c.row).collect();
    }

    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let threads = if n * row_bytes < 512_000 {
        1
    } else {
        avail.min(8)
    };

    if threads <= 1 {
        let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
        let mut cutoff = u64::MAX;
        match filter {
            RowFilter::All => {
                for r in 0..n {
                    let d = bq1_row_dist(
                        codes,
                        zero_norm_bits,
                        is_cos,
                        zero_qdist,
                        dim,
                        row_bytes,
                        r,
                        q_planes,
                    );
                    if heap.len() < r_k || d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r as u32);
                    }
                }
            }
            _ => {
                for r in 0..n as u32 {
                    if !filter.allows(r) {
                        continue;
                    }
                    let d = bq1_row_dist(
                        codes,
                        zero_norm_bits,
                        is_cos,
                        zero_qdist,
                        dim,
                        row_bytes,
                        r as usize,
                        q_planes,
                    );
                    if heap.len() < r_k || d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                    }
                }
            }
        }
        return heap.into_iter().map(|c| c.row).collect();
    }

    const CHUNK_ROWS: usize = 4_096;
    let total_chunks = n.div_ceil(CHUNK_ROWS);
    let next_chunk = AtomicUsize::new(0);
    let parts: Vec<Vec<QCand>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let nc = &next_chunk;
                s.spawn(move || {
                    let mut heap: BinaryHeap<QCand> = BinaryHeap::with_capacity(r_k + 1);
                    let mut cutoff = u64::MAX;
                    loop {
                        let ci = nc.fetch_add(1, Ordering::Relaxed);
                        if ci >= total_chunks {
                            break;
                        }
                        let start = ci * CHUNK_ROWS;
                        let end = (start + CHUNK_ROWS).min(n);
                        match filter {
                            RowFilter::All => {
                                for r in start..end {
                                    let d = bq1_row_dist(
                                        codes,
                                        zero_norm_bits,
                                        is_cos,
                                        zero_qdist,
                                        dim,
                                        row_bytes,
                                        r,
                                        q_planes,
                                    );
                                    if heap.len() < r_k || d <= cutoff {
                                        push_qcand(&mut heap, &mut cutoff, r_k, d, r as u32);
                                    }
                                }
                            }
                            _ => {
                                for r in start..end {
                                    let ru = r as u32;
                                    if !filter.allows(ru) {
                                        continue;
                                    }
                                    let d = bq1_row_dist(
                                        codes,
                                        zero_norm_bits,
                                        is_cos,
                                        zero_qdist,
                                        dim,
                                        row_bytes,
                                        r,
                                        q_planes,
                                    );
                                    if heap.len() < r_k || d <= cutoff {
                                        push_qcand(&mut heap, &mut cutoff, r_k, d, ru);
                                    }
                                }
                            }
                        }
                    }
                    heap.into_vec()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    merge_qcands(parts, r_k)
}

/// 1-bit mean-centered Binary Quantized index (`ceil(dim / 64) * 8` bytes/vec —
/// **32× smaller than `f32`** on multiples of 64: `16 B/vec` @ 128d, `96 B/vec` @ 768d).
/// Zero `unsafe`, 100% deterministic, 4-bit asymmetric bit-sliced popcount scan
/// with exact `f64` rerank on top-`rerank_k` candidates.
#[derive(Clone, Debug, PartialEq)]
pub struct Bq1Index {
    n: usize,
    dim: usize,
    words_per_vec: usize,
    metric: Metric,
    means: Vec<f32>,
    codes: Vec<u8>,
    zero_norm_bits: Vec<u64>,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
}

impl Bq1Index {
    /// Build a deterministic 1-bit binary quantized index in parallel (`O(n · dim)`).
    pub fn build(col: &VectorColumn, metric: Metric) -> Result<Self, VectorError> {
        let n = col.len();
        let dim = col.dim();
        if dim == 0 {
            return Err(VectorError::ZeroDim);
        }
        let words_per_vec = dim.div_ceil(64);
        let row_bytes = words_per_vec * 8;
        let means = compute_bq1_means(col, metric);

        let mut codes = vec![0u8; n * row_bytes];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };

        let avail = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1);
        let threads = avail.min(6);

        if threads <= 1 || n * dim < 2_000_000 {
            encode_bq1_range(
                col,
                metric,
                &means,
                dim,
                words_per_vec,
                0,
                &mut codes,
                if metric == Metric::Cosine {
                    Some(&mut zero_norm_bits)
                } else {
                    None
                },
            );
        } else {
            let chunk_rows = (n.div_ceil(threads).div_ceil(64) * 64).max(64);
            std::thread::scope(|s| {
                let mut code_rest = codes.as_mut_slice();
                let mut z_rest = zero_norm_bits.as_mut_slice();
                let mut row_start = 0usize;
                let means_ref = &means;
                while row_start < n {
                    let take = chunk_rows.min(n - row_start);
                    let (c_chunk, c_tail) = code_rest.split_at_mut(take * row_bytes);
                    code_rest = c_tail;
                    let z_chunk = if metric == Metric::Cosine {
                        let w_take = take.div_ceil(64).min(z_rest.len());
                        let (zw, zt) = z_rest.split_at_mut(w_take);
                        z_rest = zt;
                        Some(zw)
                    } else {
                        None
                    };
                    let rs = row_start;
                    s.spawn(move || {
                        encode_bq1_range(
                            col,
                            metric,
                            means_ref,
                            dim,
                            words_per_vec,
                            rs,
                            c_chunk,
                            z_chunk,
                        );
                    });
                    row_start += take;
                }
            });
        }

        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        let zero_norm_qdist = (30 * dim as u64).saturating_add(1);
        Ok(Self {
            n,
            dim,
            words_per_vec,
            metric,
            means,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        })
    }

    /// Build a deterministic `Bq1Index` directly from a raw little-endian `f32`
    /// byte slice (e.g. a zero-copy `mmap`-ed `.vec` file), byte-for-byte identical
    /// to [`Bq1Index::build`].
    pub fn build_from_le_bytes(
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        metric: Metric,
    ) -> Result<Self, VectorError> {
        validate_raw_le_bytes(n, dim, raw_bytes)?;
        let words_per_vec = dim.div_ceil(64);
        let row_bytes = words_per_vec * 8;
        let means = compute_bq1_means_le_bytes(n, dim, raw_bytes, metric);

        let mut codes = vec![0u8; n * row_bytes];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };

        let avail = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1);
        let threads = avail.min(6);
        let non_finite_idx = AtomicUsize::new(usize::MAX);

        if threads <= 1 || n.saturating_mul(dim) < 2_000_000 {
            encode_bq1_range_le_bytes(
                raw_bytes,
                metric,
                &means,
                dim,
                words_per_vec,
                0,
                &mut codes,
                if metric == Metric::Cosine {
                    Some(&mut zero_norm_bits)
                } else {
                    None
                },
                &non_finite_idx,
            );
        } else {
            let chunk_rows = (n.div_ceil(threads).div_ceil(64) * 64).max(64);
            std::thread::scope(|s| {
                let mut code_rest = codes.as_mut_slice();
                let mut z_rest = zero_norm_bits.as_mut_slice();
                let mut row_start = 0usize;
                let means_ref = &means;
                let nfi = &non_finite_idx;
                while row_start < n {
                    let take = chunk_rows.min(n - row_start);
                    let (c_chunk, c_tail) = code_rest.split_at_mut(take * row_bytes);
                    code_rest = c_tail;
                    let z_chunk = if metric == Metric::Cosine {
                        let w_take = take.div_ceil(64).min(z_rest.len());
                        let (zw, zt) = z_rest.split_at_mut(w_take);
                        z_rest = zt;
                        Some(zw)
                    } else {
                        None
                    };
                    let rs = row_start;
                    s.spawn(move || {
                        encode_bq1_range_le_bytes(
                            raw_bytes,
                            metric,
                            means_ref,
                            dim,
                            words_per_vec,
                            rs,
                            c_chunk,
                            z_chunk,
                            nfi,
                        );
                    });
                    row_start += take;
                }
            });
        }

        let bad = non_finite_idx.load(Ordering::Relaxed);
        if bad != usize::MAX {
            return Err(VectorError::NonFinite { index: bad });
        }

        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        let zero_norm_qdist = (30 * dim as u64).saturating_add(1);
        Ok(Self {
            n,
            dim,
            words_per_vec,
            metric,
            means,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        })
    }

    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn words_per_vec(&self) -> usize {
        self.words_per_vec
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn means(&self) -> &[f32] {
        &self.means
    }
    pub fn codes_le_bytes(&self) -> &[u8] {
        &self.codes
    }
    pub fn zero_norm_bits(&self) -> &[u64] {
        &self.zero_norm_bits
    }
    pub fn has_zero_norm(&self) -> bool {
        self.has_zero_norm
    }
    pub fn zero_norm_qdist(&self) -> u64 {
        self.zero_norm_qdist
    }
    pub fn memory_bytes(&self) -> usize {
        self.codes.len()
            + self.zero_norm_bits.len() * std::mem::size_of::<u64>()
            + self.means.len() * std::mem::size_of::<f32>()
    }
    pub fn bytes_per_vector(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.codes.len() as f64 / self.n as f64
        }
    }

    pub fn search(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        rerank_k: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        self.search_filtered(
            col,
            &q.query,
            q.k,
            q.metric,
            rerank_k,
            q.filter.as_deref(),
            RowFilter::All,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        if query.len() != col.dim() {
            return Err(VectorError::DimMismatch {
                expected: col.dim(),
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VectorError::NonFinite { index: i });
            }
        }
        if col.dim() != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: col.dim(),
            });
        }
        if metric != self.metric {
            return Err(VectorError::DimMismatch {
                expected: self.metric as usize,
                got: metric as usize,
            });
        }
        if col.len() != self.n {
            return Err(VectorError::DimMismatch {
                expected: self.n,
                got: col.len(),
            });
        }
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_planes = [
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
        ];
        if !encode_bq1_query_into(
            self.metric,
            self.dim,
            self.words_per_vec,
            &self.means,
            query,
            &mut q_planes,
        ) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k(
                col,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_bq1_candidates_slice(
            self.n,
            self.dim,
            self.words_per_vec,
            self.metric,
            self.has_zero_norm,
            &self.codes,
            &self.zero_norm_bits,
            &q_planes,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64(col, query, self.metric, k, cands))
    }

    pub fn search_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        q: &NearestK,
        rerank_k: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        self.search_filtered_le_bytes(
            n,
            dim,
            raw_bytes,
            &q.query,
            q.k,
            q.metric,
            rerank_k,
            q.filter.as_deref(),
            RowFilter::All,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_raw_le_bytes(n, dim, raw_bytes)?;
        if query.len() != dim {
            return Err(VectorError::DimMismatch {
                expected: dim,
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VectorError::NonFinite { index: i });
            }
        }
        if dim != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: dim,
            });
        }
        if metric != self.metric {
            return Err(VectorError::DimMismatch {
                expected: self.metric as usize,
                got: metric as usize,
            });
        }
        if n != self.n {
            return Err(VectorError::DimMismatch {
                expected: self.n,
                got: n,
            });
        }
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_planes = [
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
        ];
        if !encode_bq1_query_into(
            self.metric,
            self.dim,
            self.words_per_vec,
            &self.means,
            query,
            &mut q_planes,
        ) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k_le_bytes(
                self.n,
                self.dim,
                raw_bytes,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_bq1_candidates_slice(
            self.n,
            self.dim,
            self.words_per_vec,
            self.metric,
            self.has_zero_norm,
            &self.codes,
            &self.zero_norm_bits,
            &q_planes,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64_le_bytes(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            cands,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use rulite_columns::{gen_embeddings, EMBED_SEED};

    #[test]
    fn sq4_and_sq8_high_recall_and_bit_exact_rerank_both_metrics() {
        let col = gen_embeddings(20_000, 128, EMBED_SEED);
        let queries = gen_embeddings(16, 128, EMBED_SEED ^ 0x51EED);
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let sq4 = Sq4Index::build(&col, metric).unwrap();
            let sq8 = Sq8Index::build(&col, metric).unwrap();
            assert!(sq4.bytes_per_vector() < 65.0);
            assert!(sq8.bytes_per_vector() < 129.0);

            let (mut hits4, mut hits8) = (0usize, 0usize);
            for qi in 0..16 {
                let q = NearestK {
                    vector_col: 0,
                    query: queries.row(qi).to_vec(),
                    k: 10,
                    metric,
                    filter: None,
                };
                let exact = nearest_k(&col, &q).unwrap();
                let want: HashSet<u32> = exact.iter().map(|n| n.row).collect();
                let r4 = sq4.search(&col, &q, 128).unwrap();
                let r8 = sq8.search(&col, &q, 64).unwrap();
                hits4 += r4.iter().filter(|n| want.contains(&n.row)).count();
                hits8 += r8.iter().filter(|n| want.contains(&n.row)).count();
                for nb in r4.iter().chain(r8.iter()) {
                    let d = distance(metric, col.row(nb.row as usize), &q.query);
                    assert_eq!(nb.distance.to_bits(), d.to_bits());
                }
            }
            let rec4 = hits4 as f64 / 160.0;
            let rec8 = hits8 as f64 / 160.0;
            assert!(
                rec4 >= 0.95,
                "SQ4 {metric:?} recall@10 must be >= 0.95, got {rec4:.3}"
            );
            assert!(
                rec8 >= 0.99,
                "SQ8 {metric:?} recall@10 must be >= 0.99, got {rec8:.3}"
            );
        }
    }

    #[test]
    fn sq4_and_sq8_odd_dims_filters_and_cosine_zero() {
        for dim in [1usize, 7, 13, 129] {
            let col = gen_embeddings(500, dim, EMBED_SEED ^ dim as u64);
            let qv = gen_embeddings(1, dim, EMBED_SEED ^ 0x999).row(0).to_vec();
            let sel: Vec<u32> = (0..500u32).filter(|r| r % 5 == 2).collect();
            for metric in [Metric::L2Squared, Metric::Cosine] {
                let sq4 = Sq4Index::build(&col, metric).unwrap();
                let sq8 = Sq8Index::build(&col, metric).unwrap();
                let q = NearestK {
                    vector_col: 0,
                    query: qv.clone(),
                    k: 10,
                    metric,
                    filter: Some(sel.clone()),
                };
                let r4 = sq4.search(&col, &q, 64).unwrap();
                let r8 = sq8.search(&col, &q, 64).unwrap();
                assert_eq!(r4.len(), 10);
                assert_eq!(r8.len(), 10);
                assert!(r4.iter().all(|n| sel.binary_search(&n.row).is_ok()));
                assert!(r8.iter().all(|n| sel.binary_search(&n.row).is_ok()));
            }
            // Cosine zero-norm query must match exact bit-for-bit.
            let sq4c = Sq4Index::build(&col, Metric::Cosine).unwrap();
            let qz = NearestK {
                vector_col: 0,
                query: vec![0.0f32; dim],
                k: 5,
                metric: Metric::Cosine,
                filter: None,
            };
            assert_eq!(
                sq4c.search(&col, &qz, 32).unwrap(),
                nearest_k(&col, &qz).unwrap()
            );
        }
    }

    #[test]
    fn adversarial_constant_large_scale_cosine_zero_and_combined_filter_dedup() {
        // 1. Constant large-magnitude column (|v| >= 2^54) must not produce inv_span = Inf / NaN.
        let flat = vec![1e20_f32; 128 * 16];
        let col_const = VectorColumn::from_flat(16, flat).unwrap();
        let sq4 = Sq4Index::build(&col_const, Metric::L2Squared).unwrap();
        let sq8 = Sq8Index::build(&col_const, Metric::L2Squared).unwrap();
        let q = NearestK {
            vector_col: 0,
            query: vec![1e20_f32; 16],
            k: 5,
            metric: Metric::L2Squared,
            filter: None,
        };
        assert_eq!(sq4.search(&col_const, &q, 16).unwrap().len(), 5);
        assert_eq!(sq8.search(&col_const, &q, 16).unwrap().len(), 5);

        // 2. Cosine zero-norm stored row (dist = 1.0) MUST beat negative-cosine rows (dist = 2.0)!
        let mut data = Vec::new();
        for _ in 0..80 {
            data.extend_from_slice(&[-1.0f32; 16]); // dist = 2.0 against [+1; 16]
        }
        data.extend_from_slice(&[0.0f32; 16]); // row 80: zero-norm -> dist = 1.0!
        let col_cos = VectorColumn::from_flat(16, data).unwrap();
        let sq4c = Sq4Index::build(&col_cos, Metric::Cosine).unwrap();
        let sq8c = Sq8Index::build(&col_cos, Metric::Cosine).unwrap();
        let qc = NearestK {
            vector_col: 0,
            query: vec![1.0f32; 16],
            k: 1,
            metric: Metric::Cosine,
            filter: None,
        };
        let r4 = sq4c.search(&col_cos, &qc, 8).unwrap();
        let r8 = sq8c.search(&col_cos, &qc, 8).unwrap();
        assert_eq!(
            r4[0].row, 80,
            "SQ4 must rank zero-norm row ahead of cos=-1 rows"
        );
        assert_eq!(
            r8[0].row, 80,
            "SQ8 must rank zero-norm row ahead of cos=-1 rows"
        );
        assert_eq!(r4[0].distance.to_bits(), 1.0f64.to_bits());
        assert_eq!(r8[0].distance.to_bits(), 1.0f64.to_bits());

        // 3. search_filtered with duplicate rows_opt AND RowFilter::ExcludeBitset must
        //    honor BOTH filters and deduplicate without losing valid neighbors.
        let col_mix = gen_embeddings(200, 16, EMBED_SEED ^ 0x1234);
        let sq4m = Sq4Index::build(&col_mix, Metric::L2Squared).unwrap();
        let sq8m = Sq8Index::build(&col_mix, Metric::L2Squared).unwrap();
        let mut excl = vec![0u64; 200usize.div_ceil(64)];
        excl[0] |= 1u64 << 2; // exclude row 2
        let dup_rows = [2u32, 2, 5, 5, 5, 7, 11, 13, 17, 19];
        let qv = col_mix.row(5);
        for res in [
            sq4m.search_filtered(
                &col_mix,
                qv,
                5,
                Metric::L2Squared,
                8,
                Some(&dup_rows),
                RowFilter::ExcludeBitset {
                    words: &excl,
                    excluded_count: 1,
                },
            )
            .unwrap(),
            sq8m.search_filtered(
                &col_mix,
                qv,
                5,
                Metric::L2Squared,
                8,
                Some(&dup_rows),
                RowFilter::ExcludeBitset {
                    words: &excl,
                    excluded_count: 1,
                },
            )
            .unwrap(),
        ] {
            assert_eq!(res.len(), 5);
            assert!(res.iter().all(|nb| nb.row != 2), "excluded row 2 leaked");
            let uniq: HashSet<u32> = res.iter().map(|nb| nb.row).collect();
            assert_eq!(uniq.len(), 5, "duplicate row leaked from rows_opt");
            assert_eq!(res[0].row, 5);
        }
    }

    #[test]
    fn le_bytes_build_and_search_are_byte_identical_to_vector_column() {
        let col = gen_embeddings(2_000, 65, EMBED_SEED ^ 0x4444);
        let queries = gen_embeddings(6, 65, EMBED_SEED ^ 0x9999);
        let mut raw = Vec::with_capacity(col.len() * col.dim() * 4);
        for &v in col.as_slice() {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        let sel: Vec<u32> = (0..col.len() as u32).filter(|r| r % 7 == 3).collect();
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let p_vec = crate::planner::probe_data_shape(&col, metric);
            let p_raw =
                crate::planner::probe_data_shape_le_bytes(col.len(), col.dim(), &raw, metric);
            assert_eq!(
                p_vec, p_raw,
                "probe_data_shape_le_bytes must be bit-identical"
            );

            let sq4_v = Sq4Index::build(&col, metric).unwrap();
            let sq4_r = Sq4Index::build_from_le_bytes(col.len(), col.dim(), &raw, metric).unwrap();
            assert_eq!(
                sq4_v, sq4_r,
                "Sq4Index::build_from_le_bytes must equal build"
            );

            let sq8_v = Sq8Index::build(&col, metric).unwrap();
            let sq8_r = Sq8Index::build_from_le_bytes(col.len(), col.dim(), &raw, metric).unwrap();
            assert_eq!(
                sq8_v, sq8_r,
                "Sq8Index::build_from_le_bytes must equal build"
            );

            for qi in 0..6 {
                let q = queries.row(qi);
                let r4_v = sq4_v
                    .search_filtered(&col, q, 10, metric, 48, None, RowFilter::All)
                    .unwrap();
                let r4_r = sq4_r
                    .search_filtered_le_bytes(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        48,
                        None,
                        RowFilter::All,
                    )
                    .unwrap();
                assert_eq!(r4_v, r4_r);

                let r8_v = sq8_v
                    .search_filtered(&col, q, 10, metric, 32, Some(&sel), RowFilter::All)
                    .unwrap();
                let r8_r = sq8_r
                    .search_filtered_le_bytes(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        32,
                        Some(&sel),
                        RowFilter::All,
                    )
                    .unwrap();
                assert_eq!(r8_v, r8_r);
            }
        }
        // Corrupt non-finite byte in raw_bytes MUST be rejected with VectorError::NonFinite.
        let mut corrupt = raw.clone();
        corrupt[13 * 4..14 * 4].copy_from_slice(&f32::NEG_INFINITY.to_le_bytes());
        assert_eq!(
            Sq4Index::build_from_le_bytes(col.len(), col.dim(), &corrupt, Metric::L2Squared),
            Err(VectorError::NonFinite { index: 13 })
        );
        assert_eq!(
            Sq8Index::build_from_le_bytes(col.len(), col.dim(), &corrupt, Metric::Cosine),
            Err(VectorError::NonFinite { index: 13 })
        );
    }

    #[test]
    fn bq1_edge_dims_filters_zero_norm_and_le_bytes_parity() {
        for dim in [1usize, 63, 64, 65, 128, 384, 768] {
            let mut col_data = gen_embeddings(256, dim, EMBED_SEED ^ (dim as u64))
                .as_slice()
                .to_vec();
            // Inject a zero-norm vector at row 7 for Cosine handling.
            for d in 0..dim {
                col_data[7 * dim + d] = 0.0;
            }
            let col = VectorColumn::from_flat(dim, col_data).unwrap();
            let raw: Vec<u8> = col
                .as_slice()
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            let qv = gen_embeddings(1, dim, EMBED_SEED ^ 0xBEEF).row(0).to_vec();
            let sel: Vec<u32> = (0..256u32).filter(|r| r % 4 == 1).collect();

            for metric in [Metric::L2Squared, Metric::Cosine] {
                let bq_v = Bq1Index::build(&col, metric).unwrap();
                let bq_r = Bq1Index::build_from_le_bytes(256, dim, &raw, metric).unwrap();
                assert_eq!(
                    bq_v, bq_r,
                    "build_from_le_bytes must match build (dim={dim})"
                );
                assert_eq!(bq_v.bytes_per_vector(), (dim.div_ceil(64) * 8) as f64);
                if metric == Metric::Cosine {
                    assert!(bq_v.has_zero_norm());
                }

                let q = NearestK {
                    vector_col: 0,
                    query: qv.clone(),
                    k: 10,
                    metric,
                    filter: Some(sel.clone()),
                };
                let r_v = bq_v.search(&col, &q, 64).unwrap();
                let r_r = bq_r.search_le_bytes(256, dim, &raw, &q, 64).unwrap();
                assert_eq!(r_v, r_r);
                assert_eq!(r_v.len(), 10);
                for nb in &r_v {
                    assert!(sel.binary_search(&nb.row).is_ok());
                    let exact_d = distance(metric, col.row(nb.row as usize), &qv);
                    assert_eq!(nb.distance.to_bits(), exact_d.to_bits());
                }
            }
            // Corrupt non-finite byte in raw_bytes MUST be rejected.
            let mut corrupt = raw.clone();
            corrupt[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
            assert_eq!(
                Bq1Index::build_from_le_bytes(256, dim, &corrupt, Metric::L2Squared),
                Err(VectorError::NonFinite { index: 0 })
            );
        }
    }

    #[test]
    fn bq1_clustered_10k_768_high_recall_and_32x_compression() {
        use rulite_columns::SplitMix64;
        let (n, dim, clusters, sigma) = (10_000usize, 768usize, 64usize, 0.25f32);
        let centers = gen_embeddings(clusters, dim, EMBED_SEED ^ 0xB017_0768);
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
        let col = VectorColumn::from_flat(dim, data).unwrap();
        let queries: Vec<Vec<f32>> = (0..16).map(|qi| col.row((qi * 613) % n).to_vec()).collect();

        for metric in [Metric::L2Squared, Metric::Cosine] {
            let bq = Bq1Index::build(&col, metric).unwrap();
            assert_eq!(bq.bytes_per_vector(), 96.0);
            let mut hits = 0usize;
            for qv in &queries {
                let q = NearestK {
                    vector_col: 0,
                    query: qv.clone(),
                    k: 10,
                    metric,
                    filter: None,
                };
                let exact = nearest_k(&col, &q).unwrap();
                let want: HashSet<u32> = exact.iter().map(|nb| nb.row).collect();
                let got = bq.search(&col, &q, 200).unwrap();
                hits += got.iter().filter(|nb| want.contains(&nb.row)).count();
                for nb in &got {
                    let d = distance(metric, col.row(nb.row as usize), qv);
                    assert_eq!(nb.distance.to_bits(), d.to_bits());
                }
            }
            let recall = hits as f64 / (queries.len() * 10) as f64;
            assert!(
                recall >= 0.95,
                "BQ1 {metric:?} clustered 10k x 768 recall@10 must be >= 0.95, got {recall:.4}"
            );
        }
    }
}
