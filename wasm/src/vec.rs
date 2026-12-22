//! Compact quantized vector search (`Sq8` + `Bq1` 4-bit asymmetric bit-sliced
//! popcount) with row-id / tag pre-filtering and exact `f64` rerank for WASM.
//!
//! Zero `unsafe`, zero external dependencies, single-threaded, in-memory.
//! Matches `rulite-index` distance/tie-break contracts:
//! - `l2`: squared Euclidean distance `Σ (a_d - b_d)²` accumulated in `f64`.
//! - `cosine`: `1.0 - dot / (|a| · |b|)` in `f64`; `1.0` if either norm is 0.
//! - Tie-break: `(distance.total_cmp, row_id)` ascending.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use js_sys::{Float32Array, Float64Array, Object, Reflect, Uint32Array};
use wasm_bindgen::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Metric {
    L2Squared,
    Cosine,
}

impl Metric {
    fn parse(s: &str) -> Result<Self, JsError> {
        match s {
            "l2" | "l2_squared" => Ok(Self::L2Squared),
            "cosine" => Ok(Self::Cosine),
            _ => Err(JsError::new("metric must be 'l2' or 'cosine'")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::L2Squared => "l2",
            Self::Cosine => "cosine",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct QCand {
    dist: u64,
    row: u32,
}

impl Ord for QCand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist.cmp(&other.dist).then(self.row.cmp(&other.row))
    }
}

impl PartialOrd for QCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ExactCand {
    dist: f64,
    row: u32,
}

impl Eq for ExactCand {}

impl Ord for ExactCand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then(self.row.cmp(&other.row))
    }
}

impl PartialOrd for ExactCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn exact_distance(metric: Metric, row: &[f32], query: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => {
            let mut acc = 0.0f64;
            for (&a, &b) in row.iter().zip(query.iter()) {
                let d = a as f64 - b as f64;
                acc += d * d;
            }
            acc
        }
        Metric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for (&a, &b) in row.iter().zip(query.iter()) {
                let (af, bf) = (a as f64, b as f64);
                dot += af * bf;
                na += af * af;
                nb += bf * bf;
            }
            if na == 0.0 || nb == 0.0 {
                return 1.0;
            }
            1.0 - dot / (na.sqrt() * nb.sqrt())
        }
    }
}

#[inline]
fn quant_level(v: f64, lo: f64, inv_span: f64, max_level: f64) -> u8 {
    let t = ((v - lo) * inv_span).clamp(0.0, 1.0);
    (t * max_level + 0.5) as u8
}

#[inline]
fn row_norm_scale(metric: Metric, row: &[f32]) -> Option<f64> {
    match metric {
        Metric::L2Squared => Some(1.0),
        Metric::Cosine => {
            let mut n2 = 0.0f64;
            for &x in row {
                let xf = x as f64;
                n2 += xf * xf;
            }
            if n2 == 0.0 {
                None
            } else {
                Some(1.0 / n2.sqrt())
            }
        }
    }
}

#[inline]
fn is_zero_norm(bits: &[u64], row: usize) -> bool {
    ((bits[row >> 6] >> (row & 63)) & 1) != 0
}

#[inline]
fn push_qcand(heap: &mut BinaryHeap<QCand>, cutoff: &mut u64, r_k: usize, dist: u64, row: u32) {
    let c = QCand { dist, row };
    if heap.len() < r_k {
        heap.push(c);
        if heap.len() == r_k {
            if let Some(top) = heap.peek() {
                *cutoff = top.dist;
            }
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
            if let Some(top) = heap.peek() {
                *cutoff = top.dist;
            }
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

fn compute_quant_bounds(data: &[f32], n: usize, dim: usize, metric: Metric) -> (f64, f64) {
    if n == 0 || dim == 0 {
        return (-1.0, 1.0);
    }
    let sample_n = n.min(4_096);
    let d_stride = (dim / 64).max(1);
    let mut vals = Vec::with_capacity(sample_n * dim.min(64));
    let mut exact_min = f64::INFINITY;
    let mut exact_max = f64::NEG_INFINITY;

    for s in 0..sample_n {
        let r = ((s as u64 * n as u64) / sample_n as u64) as usize;
        let row = &data[r * dim..(r + 1) * dim];
        let Some(scale) = row_norm_scale(metric, row) else {
            continue;
        };
        let mut d = 0usize;
        while d < dim {
            let v = row[d] as f64 * scale;
            if v.is_finite() {
                exact_min = exact_min.min(v);
                exact_max = exact_max.max(v);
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
    let p_lo = *vals.select_nth_unstable_by(lo_idx, |a, b| a.total_cmp(b)).1;
    let p_hi = *vals.select_nth_unstable_by(hi_idx, |a, b| a.total_cmp(b)).1;
    let full_span = exact_max - exact_min;
    let clip_span = p_hi - p_lo;
    if clip_span > 1e-12 && full_span > clip_span * 1.8 {
        (p_lo, p_hi)
    } else {
        (exact_min, exact_max)
    }
}

struct Sq8 {
    dim: usize,
    lo: f64,
    inv_span: f64,
    codes: Vec<u8>,
    zero_norm_bits: Vec<u64>,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
}

impl Sq8 {
    fn build(data: &[f32], n: usize, dim: usize, metric: Metric) -> Self {
        let (lo, hi) = compute_quant_bounds(data, n, dim, metric);
        let inv_span = 1.0 / (hi - lo);
        let mut codes = vec![0u8; n * dim];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };
        for r in 0..n {
            let row = &data[r * dim..(r + 1) * dim];
            let dst = &mut codes[r * dim..(r + 1) * dim];
            let Some(scale) = row_norm_scale(metric, row) else {
                zero_norm_bits[r >> 6] |= 1u64 << (r & 63);
                continue;
            };
            for (c, &x) in dst.iter_mut().zip(row.iter()) {
                *c = quant_level(x as f64 * scale, lo, inv_span, 255.0);
            }
        }
        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        let zero_norm_qdist = cosine_zero_norm_qdist(inv_span, 255.0);
        Self {
            dim,
            lo,
            inv_span,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        }
    }

    fn encode_query(&self, metric: Metric, query: &[f32]) -> Option<Vec<u8>> {
        let scale = row_norm_scale(metric, query)?;
        let mut q = Vec::with_capacity(self.dim);
        for &x in query {
            q.push(quant_level(x as f64 * scale, self.lo, self.inv_span, 255.0));
        }
        Some(q)
    }

    #[inline]
    fn row_dist(&self, is_cos: bool, row: usize, q: &[u8]) -> u64 {
        if is_cos && is_zero_norm(&self.zero_norm_bits, row) {
            return self.zero_norm_qdist;
        }
        let code = &self.codes[row * self.dim..(row + 1) * self.dim];
        if self.dim <= 65_536 {
            let mut s = 0u32;
            for (&c, &qv) in code.iter().zip(q.iter()) {
                let d = c.abs_diff(qv) as u32;
                s += d * d;
            }
            s as u64
        } else {
            let mut acc = 0u64;
            for (&c, &qv) in code.iter().zip(q.iter()) {
                let d = c.abs_diff(qv) as u64;
                acc += d * d;
            }
            acc
        }
    }

    fn scan(
        &self,
        n: usize,
        metric: Metric,
        q: &[u8],
        r_k: usize,
        filter: Option<&[u32]>,
    ) -> Vec<u32> {
        let is_cos = metric == Metric::Cosine && self.has_zero_norm;
        let mut heap = BinaryHeap::with_capacity(r_k + 1);
        let mut cutoff = u64::MAX;
        match filter {
            Some(rows) => {
                for &r in rows {
                    let d = self.row_dist(is_cos, r as usize, q);
                    if d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                    }
                }
            }
            None => {
                for r in 0..n as u32 {
                    let d = self.row_dist(is_cos, r as usize, q);
                    if d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                    }
                }
            }
        }
        heap.into_iter().map(|c| c.row).collect()
    }
}

struct Bq1 {
    dim: usize,
    words_per_vec: usize,
    means: Vec<f32>,
    codes: Vec<u64>,
    zero_norm_bits: Vec<u64>,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
}

impl Bq1 {
    fn build(data: &[f32], n: usize, dim: usize, metric: Metric) -> Self {
        let words_per_vec = dim.div_ceil(64);
        let mut means = vec![0.0f32; dim];
        if n > 0 {
            let sample_n = n.min(4_096);
            let mut sums = vec![0.0f64; dim];
            let mut valid = 0usize;
            for s in 0..sample_n {
                let r = ((s as u64 * n as u64) / sample_n as u64) as usize;
                let row = &data[r * dim..(r + 1) * dim];
                let Some(scale) = row_norm_scale(metric, row) else {
                    continue;
                };
                for (acc, &x) in sums.iter_mut().zip(row.iter()) {
                    let v = x as f64 * scale;
                    if v.is_finite() {
                        *acc += v;
                    }
                }
                valid += 1;
            }
            if valid > 0 {
                let inv = 1.0 / valid as f64;
                for (m, s) in means.iter_mut().zip(sums) {
                    *m = (s * inv) as f32;
                }
            }
        }

        let mut codes = vec![0u64; n * words_per_vec];
        let mut zero_norm_bits = match metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => vec![0u64; n.div_ceil(64)],
        };
        for r in 0..n {
            let row = &data[r * dim..(r + 1) * dim];
            let Some(scale) = row_norm_scale(metric, row) else {
                zero_norm_bits[r >> 6] |= 1u64 << (r & 63);
                continue;
            };
            let dst = &mut codes[r * words_per_vec..(r + 1) * words_per_vec];
            for (w_idx, word) in dst.iter_mut().enumerate() {
                let base = w_idx * 64;
                let end = (base + 64).min(dim);
                let mut bits = 0u64;
                for d in base..end {
                    let centered = row[d] as f64 * scale - means[d] as f64;
                    if centered >= 0.0 {
                        bits |= 1u64 << (d - base);
                    }
                }
                *word = bits;
            }
        }
        let has_zero_norm = zero_norm_bits.iter().any(|&w| w != 0);
        // Orthogonal midpoint (signed_dot == 0) in [0, 30 * dim].
        let zero_norm_qdist = (dim as u64) * 15;
        Self {
            dim,
            words_per_vec,
            means,
            codes,
            zero_norm_bits,
            has_zero_norm,
            zero_norm_qdist,
        }
    }

    /// Encode query into 4-bit asymmetric bit-planes (matching PR #372).
    fn encode_query(&self, metric: Metric, query: &[f32]) -> Option<[Vec<u64>; 4]> {
        let scale = row_norm_scale(metric, query)?;
        let mut max_abs = 0.0f64;
        for d in 0..self.dim {
            let c = (query[d] as f64 * scale - self.means[d] as f64).abs();
            if c > max_abs {
                max_abs = c;
            }
        }
        if max_abs == 0.0 || !max_abs.is_finite() {
            return None;
        }
        let inv_max = 1.0 / max_abs;
        let mut q_planes = [
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
        ];
        for w in 0..self.words_per_vec {
            let base = w * 64;
            let end = (base + 64).min(self.dim);
            let (mut w0, mut w1, mut w2, mut w3) = (0u64, 0u64, 0u64, 0u64);
            for d in base..end {
                let centered = query[d] as f64 * scale - self.means[d] as f64;
                let u = ((centered * inv_max + 1.0) * 7.5 + 0.5)
                    .floor()
                    .clamp(0.0, 15.0) as u8;
                let bit = 1u64 << (d - base);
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
        Some(q_planes)
    }

    #[inline]
    fn row_dist(&self, is_cos: bool, row: usize, q_planes: &[Vec<u64>; 4]) -> u64 {
        if is_cos && is_zero_norm(&self.zero_norm_bits, row) {
            return self.zero_norm_qdist;
        }
        let code = &self.codes[row * self.words_per_vec..(row + 1) * self.words_per_vec];
        let (mut p0, mut p1, mut p2, mut p3, mut pop_s) = (0u64, 0u64, 0u64, 0u64, 0u64);
        for w_idx in 0..self.words_per_vec {
            let w = code[w_idx];
            p0 += u64::from((w & q_planes[0][w_idx]).count_ones());
            p1 += u64::from((w & q_planes[1][w_idx]).count_ones());
            p2 += u64::from((w & q_planes[2][w_idx]).count_ones());
            p3 += u64::from((w & q_planes[3][w_idx]).count_ones());
            pop_s += u64::from(w.count_ones());
        }
        let dot_u = p0 + (p1 << 1) + (p2 << 2) + (p3 << 3);
        let signed_dot = (dot_u as i64) * 2 - (pop_s as i64) * 15;
        ((self.dim as i64) * 15 - signed_dot) as u64
    }

    fn scan(
        &self,
        n: usize,
        metric: Metric,
        q_planes: &[Vec<u64>; 4],
        r_k: usize,
        filter: Option<&[u32]>,
    ) -> Vec<u32> {
        let is_cos = metric == Metric::Cosine && self.has_zero_norm;
        let mut heap = BinaryHeap::with_capacity(r_k + 1);
        let mut cutoff = u64::MAX;
        match filter {
            Some(rows) => {
                for &r in rows {
                    let d = self.row_dist(is_cos, r as usize, q_planes);
                    if d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                    }
                }
            }
            None => {
                for r in 0..n as u32 {
                    let d = self.row_dist(is_cos, r as usize, q_planes);
                    if d <= cutoff {
                        push_qcand(&mut heap, &mut cutoff, r_k, d, r);
                    }
                }
            }
        }
        heap.into_iter().map(|c| c.row).collect()
    }
}

fn rerank_exact(
    data: &[f32],
    dim: usize,
    metric: Metric,
    query: &[f32],
    k: usize,
    mut cands: Vec<u32>,
) -> JsValue {
    cands.sort_unstable();
    cands.dedup();
    let mut heap: BinaryHeap<Reverse<ExactCand>> = BinaryHeap::with_capacity(cands.len());
    for row in cands {
        let v = &data[row as usize * dim..(row as usize + 1) * dim];
        let dist = exact_distance(metric, v, query);
        heap.push(Reverse(ExactCand { dist, row }));
    }
    let out_len = k.min(heap.len());
    let mut rows = Vec::with_capacity(out_len);
    let mut dists = Vec::with_capacity(out_len);
    while rows.len() < out_len {
        if let Some(Reverse(c)) = heap.pop() {
            rows.push(c.row);
            dists.push(c.dist);
        } else {
            break;
        }
    }
    let obj = Object::new();
    Reflect::set(&obj, &"rows".into(), &Uint32Array::from(&rows[..])).unwrap();
    Reflect::set(&obj, &"distances".into(), &Float64Array::from(&dists[..])).unwrap();
    obj.into()
}

fn search_exact_rows(
    data: &[f32],
    n: usize,
    dim: usize,
    metric: Metric,
    query: &[f32],
    k: usize,
    filter: Option<&[u32]>,
) -> JsValue {
    let mut heap: BinaryHeap<ExactCand> = BinaryHeap::with_capacity(k.min(n) + 1);
    let mut push = |row: u32| {
        let v = &data[row as usize * dim..(row as usize + 1) * dim];
        let cand = ExactCand {
            dist: exact_distance(metric, v, query),
            row,
        };
        if heap.len() < k {
            heap.push(cand);
        } else if let Some(mut worst) = heap.peek_mut() {
            if cand < *worst {
                *worst = cand;
            }
        }
    };
    match filter {
        Some(rows) => {
            for &r in rows {
                push(r);
            }
        }
        None => {
            for r in 0..n as u32 {
                push(r);
            }
        }
    }
    let mut items: Vec<ExactCand> = heap.into_vec();
    items.sort_unstable();
    let rows: Vec<u32> = items.iter().map(|c| c.row).collect();
    let dists: Vec<f64> = items.iter().map(|c| c.dist).collect();
    let obj = Object::new();
    Reflect::set(&obj, &"rows".into(), &Uint32Array::from(&rows[..])).unwrap();
    Reflect::set(&obj, &"distances".into(), &Float64Array::from(&dists[..])).unwrap();
    obj.into()
}

fn normalize_filter(
    n: usize,
    filter_rows: Option<Uint32Array>,
) -> Result<Option<Vec<u32>>, JsError> {
    let Some(arr) = filter_rows else {
        return Ok(None);
    };
    let mut rows = arr.to_vec();
    for &r in &rows {
        if r as usize >= n {
            return Err(JsError::new("filter row out of bounds"));
        }
    }
    rows.sort_unstable();
    rows.dedup();
    Ok(Some(rows))
}

fn validate_finite(vals: &[f32]) -> Result<(), JsError> {
    if vals.iter().any(|v| !v.is_finite()) {
        return Err(JsError::new("non-finite vector value"));
    }
    Ok(())
}

/// In-memory quantized vector index (`Sq8` / `Bq1`) with pre-filtering and
/// exact `f64` rerank. Single-threaded, zero `unsafe`, zero external deps.
#[wasm_bindgen]
pub struct VectorIndex {
    dim: usize,
    n: usize,
    metric: Metric,
    data: Vec<f32>,
    sq8: Option<Sq8>,
    bq1: Option<Bq1>,
}

#[wasm_bindgen]
impl VectorIndex {
    #[wasm_bindgen(constructor)]
    pub fn new(dim: usize, metric: &str) -> Result<VectorIndex, JsError> {
        if dim == 0 {
            return Err(JsError::new("dim must be > 0"));
        }
        Ok(Self {
            dim,
            n: 0,
            metric: Metric::parse(metric)?,
            data: Vec::new(),
            sq8: None,
            bq1: None,
        })
    }

    /// Append row-major `f32` vectors (`data.length` must be a multiple of `dim`).
    /// Invalidates any previously built `sq8` / `bq1` index.
    pub fn add_vectors(&mut self, data: &Float32Array) -> Result<(), JsError> {
        let vals = data.to_vec();
        if !vals.len().is_multiple_of(self.dim) {
            return Err(JsError::new("data length not multiple of dim"));
        }
        validate_finite(&vals)?;
        self.n += vals.len() / self.dim;
        self.data.extend_from_slice(&vals);
        self.sq8 = None;
        self.bq1 = None;
        Ok(())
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

    pub fn metric(&self) -> String {
        self.metric.as_str().to_string()
    }

    pub fn sq8_bytes(&self) -> usize {
        self.sq8
            .as_ref()
            .map_or(0, |s| s.codes.len() + s.zero_norm_bits.len() * 8)
    }

    pub fn bq1_bytes(&self) -> usize {
        self.bq1
            .as_ref()
            .map_or(0, |b| b.codes.len() * 8 + b.zero_norm_bits.len() * 8)
    }

    pub fn build_sq8(&mut self) {
        self.sq8 = Some(Sq8::build(&self.data, self.n, self.dim, self.metric));
    }

    pub fn build_bq1(&mut self) {
        self.bq1 = Some(Bq1::build(&self.data, self.n, self.dim, self.metric));
    }

    /// Exact top-`k` search with optional row-id pre-filter.
    pub fn search_exact(
        &self,
        query: &Float32Array,
        k: usize,
        filter_rows: Option<Uint32Array>,
    ) -> Result<JsValue, JsError> {
        let q = self.validate_query(query)?;
        let filter = normalize_filter(self.n, filter_rows)?;
        if k == 0 || self.n == 0 {
            return Ok(empty_result());
        }
        Ok(search_exact_rows(
            &self.data,
            self.n,
            self.dim,
            self.metric,
            &q,
            k,
            filter.as_deref(),
        ))
    }

    /// `Sq8` scan (`rerank_k` candidates) + exact `f64` rerank to top-`k`.
    pub fn search_sq8(
        &self,
        query: &Float32Array,
        k: usize,
        rerank_k: usize,
        filter_rows: Option<Uint32Array>,
    ) -> Result<JsValue, JsError> {
        let q = self.validate_query(query)?;
        let filter = normalize_filter(self.n, filter_rows)?;
        let sq8 = self
            .sq8
            .as_ref()
            .ok_or_else(|| JsError::new("sq8 index not built"))?;
        if k == 0 || self.n == 0 {
            return Ok(empty_result());
        }
        let Some(q_u8) = sq8.encode_query(self.metric, &q) else {
            return Ok(search_exact_rows(
                &self.data,
                self.n,
                self.dim,
                self.metric,
                &q,
                k,
                filter.as_deref(),
            ));
        };
        let r_k = rerank_k.max(k).min(self.n);
        let cands = sq8.scan(self.n, self.metric, &q_u8, r_k, filter.as_deref());
        Ok(rerank_exact(
            &self.data,
            self.dim,
            self.metric,
            &q,
            k,
            cands,
        ))
    }

    /// `Bq1` 4-bit asymmetric bit-sliced popcount scan + exact `f64` rerank.
    pub fn search_bq1(
        &self,
        query: &Float32Array,
        k: usize,
        rerank_k: usize,
        filter_rows: Option<Uint32Array>,
    ) -> Result<JsValue, JsError> {
        let q = self.validate_query(query)?;
        let filter = normalize_filter(self.n, filter_rows)?;
        let bq1 = self
            .bq1
            .as_ref()
            .ok_or_else(|| JsError::new("bq1 index not built"))?;
        if k == 0 || self.n == 0 {
            return Ok(empty_result());
        }
        let Some(q_planes) = bq1.encode_query(self.metric, &q) else {
            return Ok(search_exact_rows(
                &self.data,
                self.n,
                self.dim,
                self.metric,
                &q,
                k,
                filter.as_deref(),
            ));
        };
        let r_k = rerank_k.max(k).min(self.n);
        let cands = bq1.scan(self.n, self.metric, &q_planes, r_k, filter.as_deref());
        Ok(rerank_exact(
            &self.data,
            self.dim,
            self.metric,
            &q,
            k,
            cands,
        ))
    }

    /// Unified search entry point dispatching `"exact" | "sq8" | "bq1"`.
    pub fn search(
        &self,
        query: &Float32Array,
        k: usize,
        codec: &str,
        rerank_k: usize,
        filter_rows: Option<Uint32Array>,
    ) -> Result<JsValue, JsError> {
        match codec {
            "exact" => self.search_exact(query, k, filter_rows),
            "sq8" => self.search_sq8(query, k, rerank_k, filter_rows),
            "bq1" => self.search_bq1(query, k, rerank_k, filter_rows),
            _ => Err(JsError::new("codec must be 'exact', 'sq8', or 'bq1'")),
        }
    }

    fn validate_query(&self, query: &Float32Array) -> Result<Vec<f32>, JsError> {
        let q = query.to_vec();
        if q.len() != self.dim {
            return Err(JsError::new("query dim mismatch"));
        }
        validate_finite(&q)?;
        Ok(q)
    }
}

fn empty_result() -> JsValue {
    let obj = Object::new();
    Reflect::set(&obj, &"rows".into(), &Uint32Array::new_with_length(0)).unwrap();
    Reflect::set(&obj, &"distances".into(), &Float64Array::new_with_length(0)).unwrap();
    obj.into()
}
