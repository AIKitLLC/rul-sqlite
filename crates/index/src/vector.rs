//! F2 — exact NearestK search over vector columns (roadmap F2,
//! issue #9). This is the EXACT stage of F2, shipped per the
//! roadmap's own staging: brute force first (exact, honest); the
//! IVF/HNSW-style ANN stage comes only "when a measured workload
//! needs it" and is NOT built here — issue #9 stays open for it,
//! with this stage's measured throughput as the number an ANN must
//! beat (acceptance: recall@10 ≥ 0.95 at ≥ 5× this throughput).
//!
//! ## Distance definitions (normative — the reference brute force
//! in the tests implements exactly these, in a separate naive
//! implementation, and the results must agree bit-for-bit)
//!
//! Components are f32; accumulation is f64, in dimension order:
//!
//! - `L2Squared`: `Σ_d (a_d − b_d)²`, differences and squares in
//!   f64. (Squared L2: monotone in L2, so the neighbour ORDER is
//!   the L2 order; skipping the sqrt is the standard exact-search
//!   convention and is stated in the result type's name.)
//! - `Cosine`: `1 − dot / (|a| · |b|)` with dot and both squared
//!   norms accumulated in f64 in dimension order. If either norm
//!   is zero the similarity is defined as 0, so the distance is
//!   exactly 1.0 (a zero vector has no direction; this rule keeps
//!   the result total and deterministic instead of NaN).
//!
//! ## Ordering / tie rule (normative)
//!
//! Results are sorted by (distance ascending, row id ascending).
//! The tie-break is part of the contract: duplicate vectors and a
//! query equal to a stored vector produce distance-0 ties that
//! resolve to the lowest row ids first, in both this search and
//! the reference. Distances are compared as f64 bit-exact values
//! (total order via `f64::total_cmp`), never with an epsilon.
//!
//! ## Filter-then-search
//!
//! [`NearestK::filter`] is an optional pre-computed row selection
//! (row ids, any order, duplicates ignored): distances are
//! computed ONLY over selected rows. The selection is produced by
//! the existing predicate/pruning paths (e.g.
//! `rulite_kernels::select_indices` over companion f64 columns, a
//! code-index row set, a PK range) — the search consumes row ids,
//! so it composes with F5 pruning unchanged: pruning decides
//! WHICH rows, this module decides which of them are nearest.
//!
//! ## Method
//!
//! One pass over the candidate rows maintaining a bounded max-heap
//! of the k best (distance, row) pairs seen so far: O(candidates ·
//! dim) distance work, O(k) extra memory beyond the output. The
//! heap's eviction rule uses the same (distance, row) order, so
//! the result is independent of visit order — which is what makes
//! the chunked multi-thread path below exact: each thread keeps
//! its chunk's top-k, the merge keeps the global top-k, and the
//! merged result equals the single-pass result bit-for-bit.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use rulite_columns::{VectorColumn, VectorError};

/// Distance metric for [`NearestK`]. See the module docs for the
/// normative definitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// Squared Euclidean distance (the L2 neighbour order).
    L2Squared,
    /// Cosine distance, `1 − cos similarity`, in [0, 2].
    Cosine,
}

/// The F2 frame shape: `NearestK { vector_col, query, k, filter? }`
/// (roadmap wording). `vector_col` names the column the search
/// runs over (carried for frame-shape fidelity; the column itself
/// is passed to the search, like F9's `TextMatch` + index pairing).
#[derive(Clone, Debug, PartialEq)]
pub struct NearestK {
    pub vector_col: usize,
    pub query: Vec<f32>,
    pub k: usize,
    pub metric: Metric,
    /// Optional pre-filter: a row selection from the predicate /
    /// pruning paths. `None` searches every row.
    pub filter: Option<Vec<u32>>,
}

/// One search result: a row id and its distance to the query
/// (metric per [`NearestK::metric`]). Results are returned sorted
/// by (distance, row) — see the module docs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Neighbor {
    pub row: u32,
    pub distance: f64,
}

/// (distance, row) total order: distance by `total_cmp`, then row ascending.
#[inline]
fn cmp_neighbor(a: &Neighbor, b: &Neighbor) -> Ordering {
    a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row))
}

#[inline]
fn heap_sift_up(heap: &mut [Neighbor], mut idx: usize) {
    while idx > 0 {
        let parent = (idx - 1) >> 1;
        if cmp_neighbor(&heap[idx], &heap[parent]) == Ordering::Greater {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
}

#[inline]
fn heap_sift_down(heap: &mut [Neighbor], mut idx: usize) {
    let len = heap.len();
    loop {
        let left = (idx << 1) + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let mut worst = left;
        if right < len && cmp_neighbor(&heap[right], &heap[left]) == Ordering::Greater {
            worst = right;
        }
        if cmp_neighbor(&heap[worst], &heap[idx]) == Ordering::Greater {
            heap.swap(idx, worst);
            idx = worst;
        } else {
            break;
        }
    }
}

#[inline]
fn push_topk(heap: &mut Vec<Neighbor>, k: usize, nb: Neighbor) {
    if heap.len() < k {
        let idx = heap.len();
        heap.push(nb);
        heap_sift_up(heap, idx);
    } else if cmp_neighbor(&nb, &heap[0]) == Ordering::Less {
        heap[0] = nb;
        heap_sift_down(heap, 0);
    }
}

struct MergeEntry {
    nb: Neighbor,
    part: usize,
    idx: usize,
}

impl PartialEq for MergeEntry {
    fn eq(&self, other: &Self) -> bool {
        cmp_neighbor(&self.nb, &other.nb) == Ordering::Equal
            && self.part == other.part
            && self.idx == other.idx
    }
}
impl Eq for MergeEntry {}
impl PartialOrd for MergeEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MergeEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse order so BinaryHeap pops the smallest (distance, row) first.
        cmp_neighbor(&other.nb, &self.nb)
            .then(other.part.cmp(&self.part))
            .then(other.idx.cmp(&self.idx))
    }
}

/// Distance between one stored row and the query, per the
/// normative definitions in the module docs.
pub(crate) fn distance(metric: Metric, row: &[f32], query: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => {
            let mut acc = 0.0f64;
            for d in 0..row.len() {
                let diff = row[d] as f64 - query[d] as f64;
                acc += diff * diff;
            }
            acc
        }
        Metric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for d in 0..row.len() {
                let (a, b) = (row[d] as f64, query[d] as f64);
                dot += a * b;
                na += a * a;
                nb += b * b;
            }
            if na == 0.0 || nb == 0.0 {
                return 1.0;
            }
            1.0 - dot / (na.sqrt() * nb.sqrt())
        }
    }
}

pub(crate) fn validate(col: &VectorColumn, q: &NearestK) -> Result<(), VectorError> {
    if q.query.len() != col.dim() {
        return Err(VectorError::DimMismatch {
            expected: col.dim(),
            got: q.query.len(),
        });
    }
    for (i, &v) in q.query.iter().enumerate() {
        if !v.is_finite() {
            return Err(VectorError::NonFinite { index: i });
        }
    }
    if let Some(f) = &q.filter {
        for &r in f {
            if (r as usize) >= col.len() {
                return Err(VectorError::DimMismatch {
                    expected: col.len(),
                    got: r as usize,
                });
            }
        }
    }
    Ok(())
}

/// Exact squared-L2 distance in dimension order with monotone early-out.
/// Because every `(a_d - b_d)²` is finite and non-negative, once `acc > cutoff`
/// strictly, the final distance is guaranteed to exceed `cutoff`, so the row
/// can never enter or tie in the current top-k heap.
#[inline]
fn distance_l2_cutoff(row: &[f32], query: &[f32], cutoff: f64) -> Option<f64> {
    let mut acc = 0.0f64;
    let mut i = 0usize;
    let n = row.len();
    while i + 64 <= n {
        for d in i..i + 64 {
            let diff = row[d] as f64 - query[d] as f64;
            acc += diff * diff;
        }
        if acc > cutoff {
            return None;
        }
        i += 64;
    }
    for d in i..n {
        let diff = row[d] as f64 - query[d] as f64;
        acc += diff * diff;
    }
    Some(acc)
}

/// Top-k over an explicit candidate row iterator (single pass,
/// in-place bounded max-heap over `Vec<Neighbor>` so sorting reuses
/// the exact same buffer with zero second allocation). When an upper
/// bound `upper <= k` is known, skips heap maintenance entirely.
pub(crate) fn topk_with_hint(
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
    k: usize,
    rows: impl Iterator<Item = u32>,
    upper_bound: Option<usize>,
) -> Vec<Neighbor> {
    if k == 0 {
        return Vec::new();
    }
    let upper = upper_bound.or_else(|| rows.size_hint().1);
    let cap = k.min(upper.unwrap_or(col.len()));
    let mut heap: Vec<Neighbor> = Vec::with_capacity(cap);
    if upper.is_some_and(|u| k >= u) {
        for r in rows {
            heap.push(Neighbor {
                row: r,
                distance: distance(metric, col.row(r as usize), query),
            });
        }
        heap.sort_unstable_by(cmp_neighbor);
        return heap;
    }
    for r in rows {
        let d = if metric == Metric::L2Squared && heap.len() == k {
            let cutoff = heap[0].distance;
            match distance_l2_cutoff(col.row(r as usize), query, cutoff) {
                Some(d) => d,
                None => continue,
            }
        } else {
            distance(metric, col.row(r as usize), query)
        };
        push_topk(
            &mut heap,
            k,
            Neighbor {
                row: r,
                distance: d,
            },
        );
    }
    heap.sort_unstable_by(cmp_neighbor);
    heap
}

/// Top-k over an explicit candidate row iterator (single pass, bounded heap).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn topk(
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
    k: usize,
    rows: impl Iterator<Item = u32>,
) -> Vec<Neighbor> {
    let hint = rows.size_hint().1;
    topk_with_hint(col, query, metric, k, rows, hint)
}

/// Merge sorted per-chunk top-k lists into the global top-k using a k-way
/// min-heap of size `parts.len()`, allocating only `k.min(total)` output
/// slots instead of flattening and full-sorting all chunks.
fn merge_topk(mut parts: Vec<Vec<Neighbor>>, k: usize) -> Vec<Neighbor> {
    if k == 0 {
        return Vec::new();
    }
    parts.retain(|p| !p.is_empty());
    if parts.is_empty() {
        return Vec::new();
    }
    if parts.len() == 1 {
        let mut only = parts.pop().expect("parts len == 1");
        only.truncate(k);
        return only;
    }
    let total: usize = parts.iter().map(Vec::len).sum();
    let out_len = k.min(total);
    let mut heap = BinaryHeap::with_capacity(parts.len());
    for (pi, part) in parts.iter().enumerate() {
        heap.push(MergeEntry {
            nb: part[0],
            part: pi,
            idx: 0,
        });
    }
    let mut out = Vec::with_capacity(out_len);
    while out.len() < out_len {
        let entry = heap
            .pop()
            .expect("heap non-empty while out.len() < out_len");
        out.push(entry.nb);
        let next = entry.idx + 1;
        if next < parts[entry.part].len() {
            heap.push(MergeEntry {
                nb: parts[entry.part][next],
                part: entry.part,
                idx: next,
            });
        }
    }
    out
}

/// Tunable parallel exact [`NearestK`] search used by [`nearest_k`] and the
/// chunk-size sweep benchmark (#51).
///
/// Errors (hard, never a partial answer): query dimension !=
/// column dimension, a non-finite query component, or a filter row
/// id out of range. `k == 0` or an empty candidate set returns an
/// empty vec; `k` larger than the candidate count returns every
/// candidate, sorted.
///
/// Uses a work-stealing scoped thread pool over contiguous row chunks
/// whenever `candidate_rows * dim >= 2_000_000` (both unfiltered and
/// filtered paths). Always produces results bit-identical to single-pass
/// exact search.
pub fn nearest_k_with_schedule(
    col: &VectorColumn,
    q: &NearestK,
    max_threads: usize,
    target_chunk: usize,
) -> Result<Vec<Neighbor>, VectorError> {
    validate(col, q)?;
    if q.k == 0 || col.is_empty() {
        return Ok(Vec::new());
    }
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let threads = avail.min(max_threads.max(1));
    let chunk_cap = target_chunk.max(1);
    if let Some(f) = &q.filter {
        let mut rows: Vec<u32> = f.clone();
        rows.sort_unstable();
        rows.dedup();
        if threads <= 1 || rows.len().saturating_mul(col.dim()) < 2_000_000 {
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
        let chunk = rows.len().div_ceil(threads).min(chunk_cap).max(1_024);
        let n_chunks = rows.len().div_ceil(chunk);
        let workers = threads.min(n_chunks);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let (c, query, metric, k, r, nx) = (col, &q.query, q.metric, q.k, &rows, &next);
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let ci = nx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if ci >= n_chunks {
                            break;
                        }
                        let lo = ci * chunk;
                        let hi = (lo + chunk).min(r.len());
                        local.push(topk_with_hint(
                            c,
                            query,
                            metric,
                            k,
                            r[lo..hi].iter().copied(),
                            Some(hi - lo),
                        ));
                    }
                    merge_topk(local, k)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        return Ok(merge_topk(parts, q.k));
    }
    let n = col.len();
    if threads <= 1 || n.saturating_mul(col.dim()) < 2_000_000 {
        return Ok(topk_with_hint(
            col,
            &q.query,
            q.metric,
            q.k,
            0..n as u32,
            Some(n),
        ));
    }
    let chunk = n.div_ceil(threads).min(chunk_cap).max(1_024);
    let n_chunks = n.div_ceil(chunk);
    let workers = threads.min(n_chunks);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (c, query, metric, k, nx) = (col, &q.query, q.metric, q.k, &next);
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let ci = nx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if ci >= n_chunks {
                        break;
                    }
                    let lo = ci * chunk;
                    let hi = (lo + chunk).min(n);
                    local.push(topk_with_hint(
                        c,
                        query,
                        metric,
                        k,
                        lo as u32..hi as u32,
                        Some(hi - lo),
                    ));
                }
                merge_topk(local, k)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    Ok(merge_topk(parts, q.k))
}
/// Dimension-aware default chunk size (~2 MiB of `f32` per work-stealing
/// chunk, clamped to `[1_024, 16_384]` rows) chosen from the #51 sweep at
/// `1M × 128` (4,096 rows = 2 MiB) and `1M × 768` (1,024 rows = 3 MiB).
pub fn default_target_chunk(dim: usize) -> usize {
    const TARGET_CHUNK_FLOATS: usize = 524_288; // 2 MiB of f32
    (TARGET_CHUNK_FLOATS / dim.max(1)).clamp(1_024, 16_384)
}

pub fn nearest_k(col: &VectorColumn, q: &NearestK) -> Result<Vec<Neighbor>, VectorError> {
    // Work-stealing ~2–3 MiB chunks across up to 6 threads avoids both static
    // tail stragglers on heterogeneous cores and L2/SLC thrashing at high
    // dimensions (measured in the #51 sweep at 1M×128 and 1M×768; see
    // docs/checks/nearestk-51/README.md).
    nearest_k_with_schedule(col, q, 6, default_target_chunk(col.dim()))
}

fn validate_shape(rows_len: usize, dim: usize, q: &NearestK) -> Result<(), VectorError> {
    if dim == 0 {
        return Err(VectorError::ZeroDim);
    }
    if q.query.len() != dim {
        return Err(VectorError::DimMismatch {
            expected: dim,
            got: q.query.len(),
        });
    }
    for (i, &v) in q.query.iter().enumerate() {
        if !v.is_finite() {
            return Err(VectorError::NonFinite { index: i });
        }
    }
    if let Some(f) = &q.filter {
        for &r in f {
            if (r as usize) >= rows_len {
                return Err(VectorError::DimMismatch {
                    expected: rows_len,
                    got: r as usize,
                });
            }
        }
    }
    Ok(())
}

fn topk_by_row(
    dim: usize,
    query: &[f32],
    metric: Metric,
    k: usize,
    rows: impl Iterator<Item = u32>,
    read_row: &(impl Fn(usize, &mut [f32]) + Sync),
    upper_bound: Option<usize>,
) -> Vec<Neighbor> {
    if k == 0 {
        return Vec::new();
    }
    let mut scratch = vec![0.0f32; dim];
    let upper = upper_bound.or_else(|| rows.size_hint().1);
    let mut heap: Vec<Neighbor> = Vec::with_capacity(k.min(upper.unwrap_or(1024)));
    if upper.is_some_and(|u| k >= u) {
        for r in rows {
            read_row(r as usize, &mut scratch);
            heap.push(Neighbor {
                row: r,
                distance: distance(metric, &scratch, query),
            });
        }
        heap.sort_unstable_by(cmp_neighbor);
        return heap;
    }
    for r in rows {
        read_row(r as usize, &mut scratch);
        let d = if metric == Metric::L2Squared && heap.len() == k {
            let cutoff = heap[0].distance;
            match distance_l2_cutoff(&scratch, query, cutoff) {
                Some(d) => d,
                None => continue,
            }
        } else {
            distance(metric, &scratch, query)
        };
        push_topk(
            &mut heap,
            k,
            Neighbor {
                row: r,
                distance: d,
            },
        );
    }
    heap.sort_unstable_by(cmp_neighbor);
    heap
}

/// Exact [`NearestK`] search over any row-addressable vector source (such as
/// `rulite_store::MmapVecColumn`, issue #111 Slice 3) without materializing
/// the full vector matrix on the heap. Produces results bit-identical to
/// [`nearest_k`].
pub fn nearest_k_by_row(
    rows_len: usize,
    dim: usize,
    q: &NearestK,
    read_row: impl Fn(usize, &mut [f32]) + Sync,
) -> Result<Vec<Neighbor>, VectorError> {
    validate_shape(rows_len, dim, q)?;
    if q.k == 0 || rows_len == 0 {
        return Ok(Vec::new());
    }
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let threads = avail.min(6);
    let chunk_cap = default_target_chunk(dim);

    if let Some(f) = &q.filter {
        let mut rows: Vec<u32> = f.clone();
        rows.sort_unstable();
        rows.dedup();
        if threads <= 1 || rows.len().saturating_mul(dim) < 2_000_000 {
            let count = rows.len();
            return Ok(topk_by_row(
                dim,
                &q.query,
                q.metric,
                q.k,
                rows.into_iter(),
                &read_row,
                Some(count),
            ));
        }
        let chunk = rows.len().div_ceil(threads).min(chunk_cap).max(1_024);
        let n_chunks = rows.len().div_ceil(chunk);
        let workers = threads.min(n_chunks);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let (query, metric, k, r, nx, rr) =
                    (&q.query, q.metric, q.k, &rows, &next, &read_row);
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let ci = nx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if ci >= n_chunks {
                            break;
                        }
                        let lo = ci * chunk;
                        let hi = (lo + chunk).min(r.len());
                        local.push(topk_by_row(
                            dim,
                            query,
                            metric,
                            k,
                            r[lo..hi].iter().copied(),
                            rr,
                            Some(hi - lo),
                        ));
                    }
                    merge_topk(local, k)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        return Ok(merge_topk(parts, q.k));
    }

    if threads <= 1 || rows_len.saturating_mul(dim) < 2_000_000 {
        return Ok(topk_by_row(
            dim,
            &q.query,
            q.metric,
            q.k,
            0..rows_len as u32,
            &read_row,
            Some(rows_len),
        ));
    }
    let chunk = rows_len.div_ceil(threads).min(chunk_cap).max(1_024);
    let n_chunks = rows_len.div_ceil(chunk);
    let workers = threads.min(n_chunks);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (query, metric, k, nx, rr) = (&q.query, q.metric, q.k, &next, &read_row);
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let ci = nx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if ci >= n_chunks {
                        break;
                    }
                    let lo = ci * chunk;
                    let hi = (lo + chunk).min(rows_len);
                    local.push(topk_by_row(
                        dim,
                        query,
                        metric,
                        k,
                        lo as u32..hi as u32,
                        rr,
                        Some(hi - lo),
                    ));
                }
                merge_topk(local, k)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    Ok(merge_topk(parts, q.k))
}

#[inline]
pub(crate) fn distance_le_bytes(metric: Metric, row_bytes: &[u8], query: &[f32]) -> f64 {
    let chunks = row_bytes.as_chunks::<4>().0;
    match metric {
        Metric::L2Squared => {
            let mut acc = 0.0f64;
            for d in 0..query.len() {
                let diff = f32::from_le_bytes(chunks[d]) as f64 - query[d] as f64;
                acc += diff * diff;
            }
            acc
        }
        Metric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for d in 0..query.len() {
                let (a, b) = (f32::from_le_bytes(chunks[d]) as f64, query[d] as f64);
                dot += a * b;
                na += a * a;
                nb += b * b;
            }
            if na == 0.0 || nb == 0.0 {
                return 1.0;
            }
            1.0 - dot / (na.sqrt() * nb.sqrt())
        }
    }
}

#[inline]
fn distance_l2_cutoff_le_bytes(row_bytes: &[u8], query: &[f32], cutoff: f64) -> Option<f64> {
    let chunks = row_bytes.as_chunks::<4>().0;
    let mut acc = 0.0f64;
    let mut i = 0usize;
    let n = query.len();
    while i + 64 <= n {
        for d in i..i + 64 {
            let diff = f32::from_le_bytes(chunks[d]) as f64 - query[d] as f64;
            acc += diff * diff;
        }
        if acc > cutoff {
            return None;
        }
        i += 64;
    }
    for d in i..n {
        let diff = f32::from_le_bytes(chunks[d]) as f64 - query[d] as f64;
        acc += diff * diff;
    }
    Some(acc)
}

fn topk_le_bytes(
    raw_bytes: &[u8],
    dim: usize,
    query: &[f32],
    metric: Metric,
    k: usize,
    rows: impl Iterator<Item = u32>,
    upper_bound: Option<usize>,
) -> Vec<Neighbor> {
    if k == 0 {
        return Vec::new();
    }
    let row_stride = dim * 4;
    let upper = upper_bound.or_else(|| rows.size_hint().1);
    let mut heap: Vec<Neighbor> = Vec::with_capacity(k.min(upper.unwrap_or(1024)));
    if upper.is_some_and(|u| k >= u) {
        for r in rows {
            let off = (r as usize) * row_stride;
            let rb = &raw_bytes[off..off + row_stride];
            heap.push(Neighbor {
                row: r,
                distance: distance_le_bytes(metric, rb, query),
            });
        }
        heap.sort_unstable_by(cmp_neighbor);
        return heap;
    }
    for r in rows {
        let off = (r as usize) * row_stride;
        let rb = &raw_bytes[off..off + row_stride];
        let d = if metric == Metric::L2Squared && heap.len() == k {
            let cutoff = heap[0].distance;
            match distance_l2_cutoff_le_bytes(rb, query, cutoff) {
                Some(d) => d,
                None => continue,
            }
        } else {
            distance_le_bytes(metric, rb, query)
        };
        push_topk(
            &mut heap,
            k,
            Neighbor {
                row: r,
                distance: d,
            },
        );
    }
    heap.sort_unstable_by(cmp_neighbor);
    heap
}

/// Zero-copy exact [`NearestK`] directly over packed little-endian `f32` bytes
/// (such as a memory-mapped `RULV1` `.vec` payload at unaligned offset 17).
/// Preserves 64-float L2 early-out without copying rejected row tails and
/// returns results bit-identical to [`nearest_k`].
pub fn nearest_k_le_bytes(
    rows_len: usize,
    dim: usize,
    raw_bytes: &[u8],
    q: &NearestK,
) -> Result<Vec<Neighbor>, VectorError> {
    validate_shape(rows_len, dim, q)?;
    let expected_bytes = rows_len
        .checked_mul(dim)
        .and_then(|n| n.checked_mul(4))
        .ok_or(VectorError::DimMismatch {
            expected: rows_len,
            got: raw_bytes.len(),
        })?;
    if raw_bytes.len() != expected_bytes {
        return Err(VectorError::DimMismatch {
            expected: expected_bytes,
            got: raw_bytes.len(),
        });
    }
    if q.k == 0 || rows_len == 0 {
        return Ok(Vec::new());
    }
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let threads = avail.min(6);
    let chunk_cap = default_target_chunk(dim);

    if let Some(f) = &q.filter {
        let mut rows: Vec<u32> = f.clone();
        rows.sort_unstable();
        rows.dedup();
        if threads <= 1 || rows.len().saturating_mul(dim) < 2_000_000 {
            let count = rows.len();
            return Ok(topk_le_bytes(
                raw_bytes,
                dim,
                &q.query,
                q.metric,
                q.k,
                rows.into_iter(),
                Some(count),
            ));
        }
        let chunk = rows.len().div_ceil(threads).min(chunk_cap).max(1_024);
        let n_chunks = rows.len().div_ceil(chunk);
        let workers = threads.min(n_chunks);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let (query, metric, k, r, nx) = (&q.query, q.metric, q.k, &rows, &next);
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let ci = nx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if ci >= n_chunks {
                            break;
                        }
                        let lo = ci * chunk;
                        let hi = (lo + chunk).min(r.len());
                        local.push(topk_le_bytes(
                            raw_bytes,
                            dim,
                            query,
                            metric,
                            k,
                            r[lo..hi].iter().copied(),
                            Some(hi - lo),
                        ));
                    }
                    merge_topk(local, k)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        return Ok(merge_topk(parts, q.k));
    }

    if threads <= 1 || rows_len.saturating_mul(dim) < 2_000_000 {
        return Ok(topk_le_bytes(
            raw_bytes,
            dim,
            &q.query,
            q.metric,
            q.k,
            0..rows_len as u32,
            Some(rows_len),
        ));
    }
    let chunk = rows_len.div_ceil(threads).min(chunk_cap).max(1_024);
    let n_chunks = rows_len.div_ceil(chunk);
    let workers = threads.min(n_chunks);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (query, metric, k, nx) = (&q.query, q.metric, q.k, &next);
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let ci = nx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if ci >= n_chunks {
                        break;
                    }
                    let lo = ci * chunk;
                    let hi = (lo + chunk).min(rows_len);
                    local.push(topk_le_bytes(
                        raw_bytes,
                        dim,
                        query,
                        metric,
                        k,
                        lo as u32..hi as u32,
                        Some(hi - lo),
                    ));
                }
                merge_topk(local, k)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    Ok(merge_topk(parts, q.k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_columns::{gen_embeddings, EMBED_SEED};

    /// INDEPENDENT reference brute force: computes EVERY distance
    /// into a full vec, sorts all of them by (distance, row), and
    /// truncates. No heap, no chunking, no shared code with the
    /// production path beyond the normative distance definitions
    /// restated below from the module docs.
    fn reference(
        col: &VectorColumn,
        query: &[f32],
        metric: Metric,
        k: usize,
        filter: Option<&[u32]>,
    ) -> Vec<Neighbor> {
        let rows: Vec<u32> = match filter {
            Some(f) => {
                let mut v = f.to_vec();
                v.sort_unstable();
                v.dedup();
                v
            }
            None => (0..col.len() as u32).collect(),
        };
        let mut scored: Vec<Neighbor> = rows
            .iter()
            .map(|&r| {
                let row = col.row(r as usize);
                let d = match metric {
                    Metric::L2Squared => row
                        .iter()
                        .zip(query.iter())
                        .map(|(&a, &b)| {
                            let diff = a as f64 - b as f64;
                            diff * diff
                        })
                        .sum(),
                    Metric::Cosine => {
                        let mut dot = 0.0f64;
                        let mut na = 0.0f64;
                        let mut nb = 0.0f64;
                        for i in 0..row.len() {
                            dot += row[i] as f64 * query[i] as f64;
                            na += (row[i] as f64) * (row[i] as f64);
                            nb += (query[i] as f64) * (query[i] as f64);
                        }
                        if na == 0.0 || nb == 0.0 {
                            1.0
                        } else {
                            1.0 - dot / (na.sqrt() * nb.sqrt())
                        }
                    }
                };
                Neighbor {
                    row: r,
                    distance: d,
                }
            })
            .collect();
        scored.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
        scored.truncate(k);
        scored
    }

    fn q(query: Vec<f32>, k: usize, metric: Metric) -> NearestK {
        NearestK {
            vector_col: 0,
            query,
            k,
            metric,
            filter: None,
        }
    }

    #[test]
    fn exact_vs_reference_both_metrics_many_k() {
        let col = gen_embeddings(20_000, 128, EMBED_SEED);
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        for metric in [Metric::L2Squared, Metric::Cosine] {
            for k in [1usize, 10, 100] {
                let got = nearest_k(&col, &q(query.clone(), k, metric)).unwrap();
                let want = reference(&col, &query, metric, k, None);
                assert_eq!(got, want, "metric {metric:?} k {k}");
                assert_eq!(got.len(), k);
            }
        }
    }

    #[test]
    fn duplicates_and_query_equal_to_stored_vector() {
        // rows: A A B A C — query == A: three distance-0 ties must
        // resolve to rows 0, 1, 3 (ascending row id).
        let a: &[f32] = &[1.0, 0.0, 0.0];
        let b: &[f32] = &[0.0, 1.0, 0.0];
        let c: &[f32] = &[0.0, 0.0, 1.0];
        let col = VectorColumn::from_rows(3, &[a, a, b, a, c]).unwrap();
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let got = nearest_k(&col, &q(a.to_vec(), 3, metric)).unwrap();
            assert_eq!(
                got.iter().map(|n| n.row).collect::<Vec<_>>(),
                vec![0, 1, 3],
                "{metric:?}"
            );
            assert!(
                got.iter().all(|n| n.distance == 0.0),
                "{metric:?} distances {got:?}"
            );
            let got5 = nearest_k(&col, &q(a.to_vec(), 5, metric)).unwrap();
            assert_eq!(got5, reference(&col, a, metric, 5, None));
            // k > n returns all rows, sorted; k = 0 returns none.
            let got9 = nearest_k(&col, &q(a.to_vec(), 9, metric)).unwrap();
            assert_eq!(got9.len(), 5);
            assert_eq!(got9, reference(&col, a, metric, 9, None));
            assert!(nearest_k(&col, &q(a.to_vec(), 0, metric))
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn filtered_search_equals_reference_over_subset() {
        let col = gen_embeddings(5_000, 32, EMBED_SEED);
        let query = gen_embeddings(1, 32, EMBED_SEED ^ 0xF17E2).row(0).to_vec();
        // a "predicate selection": every 7th row, plus a shuffled
        // duplicate-containing variant (filter order/dupes must not
        // change the result).
        let sel: Vec<u32> = (0..5_000u32).step_by(7).collect();
        let mut messy = sel.clone();
        messy.reverse();
        messy.extend_from_slice(&sel[..50]);
        for metric in [Metric::L2Squared, Metric::Cosine] {
            for f in [sel.clone(), messy.clone()] {
                let mut nq = q(query.clone(), 10, metric);
                nq.filter = Some(f.clone());
                let got = nearest_k(&col, &nq).unwrap();
                assert_eq!(
                    got,
                    reference(&col, &query, metric, 10, Some(&f)),
                    "{metric:?}"
                );
                assert!(
                    got.iter().all(|n| n.row % 7 == 0),
                    "results must come from the selection only"
                );
            }
        }
        // empty filter = empty result, not an error
        let mut nq = q(query.clone(), 10, Metric::L2Squared);
        nq.filter = Some(Vec::new());
        assert!(nearest_k(&col, &nq).unwrap().is_empty());
    }

    #[test]
    fn errors_are_hard_and_specific() {
        let col = gen_embeddings(100, 8, EMBED_SEED);
        // query dimension mismatch
        assert_eq!(
            nearest_k(&col, &q(vec![0.0; 7], 10, Metric::L2Squared)),
            Err(VectorError::DimMismatch {
                expected: 8,
                got: 7
            })
        );
        // non-finite query component
        let mut bad = vec![0.0f32; 8];
        bad[3] = f32::NAN;
        assert_eq!(
            nearest_k(&col, &q(bad, 10, Metric::L2Squared)),
            Err(VectorError::NonFinite { index: 3 })
        );
        // filter row out of range
        let mut nq = q(vec![0.0; 8], 10, Metric::L2Squared);
        nq.filter = Some(vec![0, 100]);
        assert!(matches!(
            nearest_k(&col, &nq),
            Err(VectorError::DimMismatch { .. })
        ));
    }

    #[test]
    fn zero_vectors_have_defined_cosine_distance() {
        let col = VectorColumn::from_rows(2, &[&[0.0, 0.0], &[1.0, 0.0], &[0.0, 0.0]]).unwrap();
        let got = nearest_k(&col, &q(vec![1.0, 0.0], 3, Metric::Cosine)).unwrap();
        assert_eq!(
            got[0],
            Neighbor {
                row: 1,
                distance: 0.0
            }
        );
        assert_eq!(
            got[1..],
            [
                Neighbor {
                    row: 0,
                    distance: 1.0
                },
                Neighbor {
                    row: 2,
                    distance: 1.0
                }
            ]
        );
        // zero query: every distance is the defined 1.0, order by row
        let got = nearest_k(&col, &q(vec![0.0, 0.0], 3, Metric::Cosine)).unwrap();
        assert_eq!(got.iter().map(|n| n.row).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert!(got.iter().all(|n| n.distance == 1.0));
    }

    #[test]
    fn gated_scale_100k_x_128_exact_vs_reference() {
        // The gated acceptance scale (the 1M × 128 full scale runs
        // once in vector_bench — see the PR body for both numbers).
        let col = gen_embeddings(100_000, 128, EMBED_SEED);
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        for metric in [Metric::L2Squared, Metric::Cosine] {
            for k in [1usize, 10, 100] {
                let got = nearest_k(&col, &q(query.clone(), k, metric)).unwrap();
                let want = reference(&col, &query, metric, k, None);
                assert_eq!(got, want, "100k metric {metric:?} k {k}");
            }
        }
        // filtered at gated scale: predicate-style selection (id % 16 == 7)
        let sel: Vec<u32> = (0..100_000u32).filter(|r| r % 16 == 7).collect();
        let mut nq = q(query.clone(), 10, Metric::L2Squared);
        nq.filter = Some(sel.clone());
        assert_eq!(
            nearest_k(&col, &nq).unwrap(),
            reference(&col, &query, Metric::L2Squared, 10, Some(&sel))
        );
    }

    #[test]
    fn default_target_chunk_and_schedule_chunk_sizes_are_bit_exact() {
        assert_eq!(default_target_chunk(0), 16_384);
        assert_eq!(default_target_chunk(16), 16_384);
        assert_eq!(default_target_chunk(128), 4_096);
        assert_eq!(default_target_chunk(768), 1_024);
        assert_eq!(default_target_chunk(1_536), 1_024);

        let col = gen_embeddings(20_000, 128, EMBED_SEED);
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        let sel: Vec<u32> = (0..20_000u32).filter(|r| r % 3 == 0).collect();
        for metric in [Metric::L2Squared, Metric::Cosine] {
            for filter in [None, Some(sel.clone())] {
                let mut nq = q(query.clone(), 10, metric);
                nq.filter = filter;
                let oracle = nearest_k_with_schedule(&col, &nq, 1, 20_000).unwrap();
                for chunk in [1_024usize, 2_048, 4_096, 16_384] {
                    let got = nearest_k_with_schedule(&col, &nq, 6, chunk).unwrap();
                    assert_eq!(got.len(), oracle.len());
                    for (g, w) in got.iter().zip(oracle.iter()) {
                        assert_eq!(g.row, w.row);
                        assert_eq!(g.distance.to_bits(), w.distance.to_bits());
                    }
                }
            }
        }
    }
}
