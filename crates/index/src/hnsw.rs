//! HNSW (hierarchical navigable small world) approximate
//! nearest-neighbour index — issue #35, the second ANN
//! prototype half of #9's F2 stage, also powering opt-in ANN
//! collections in `rulite-vec` (#102 Slice 3).
//!
//! Design:
//! - Deterministic construction given a seed (fixed SplitMix64 stream,
//!   fixed row-order insertion, `(distance, row)` tie-breaks).
//! - Algorithm 4 heuristic neighbor selection (`keepPrunedConnections = true`).
//! - Compact memory layout: flat contiguous layer-0 adjacency (`l0_links`),
//!   `levels: Vec<u8>`, sparse `upper_slot: Vec<u32>` (`u32::MAX` for level-0
//!   nodes) — ~140 B/vector at `M = 16` (~18% smaller than dense `Vec<Vec<Vec>>`).
//! - 8-way unrolled SIMD-friendly `f32` distance kernels + 4-neighbor batched
//!   scoring (`MLP = 4`, 4× query register reuse) with hoisted metric dispatch
//!   and pre-scaled Cosine queries — zero `unsafe`, 100% deterministic.
//! - Reusable `HnswSearchScratch` with dirty-word-list `VisitedBitset`
//!   (`O(|visited|)` reset instead of `O(n/64)` zeroing per query) and
//!   in-place `BinaryHeap::peek_mut` replacement.
//! - O(1) `RowFilter` (`All`, `IncludeBitset`, `ExcludeBitset`) with
//!   automatic low-selectivity exact fallback so sparse filters never trigger
//!   full-graph BFS and achieve 1.000 recall.
//! - Exact `f64` rerank on final candidates so every returned
//!   `Neighbor.distance` is bit-identical to `crate::vector::nearest_k`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex, RwLock};

use rulite_columns::{VectorColumn, VectorError};

use crate::vector::{
    distance, distance_le_bytes, nearest_k, nearest_k_le_bytes, validate, Metric, NearestK,
    Neighbor,
};

/// Upper bound on `M` so `2 * M` always fits comfortably in `u16` (`l0_len`).
pub(crate) const MAX_M: usize = 1_024;
pub(crate) const NO_UPPER: u32 = u32::MAX;
/// Minimum dataset size where wave-parallel deterministic construction activates.
const PARALLEL_MIN_N: usize = 2_048;
/// Sequential seed prefix before wave-parallel batches begin (ensures connected entry graph).
const WAVE_WARMUP: usize = 256;
/// Fixed deterministic wave size so the resulting HNSW graph is bit-identical across thread counts.
const WAVE_SIZE: usize = 512;

/// Build parameters. Deterministic given `seed`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HnswParams {
    /// Max links per node on layers > 0 (layer 0 gets `2 * m`).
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

/// O(1) per-row admission filter for [`HnswIndex::search_filtered_with_scratch`].
/// Traversal may still walk through disallowed bridge nodes so sparse filters
/// never disconnect the graph, while low-selectivity filters automatically
/// fall back to exact [`nearest_k`].
#[derive(Clone, Copy, Debug)]
pub enum RowFilter<'a> {
    /// Every row in `0..n` is eligible.
    All,
    /// Only rows whose bit is `1` in `words` (`(words[r >> 6] >> (r & 63)) & 1 != 0`)
    /// are eligible; `allowed_count` is the exact popcount of eligible rows in `0..n`.
    IncludeBitset {
        words: &'a [u64],
        allowed_count: usize,
    },
    /// Every row in `0..n` EXCEPT rows whose bit is `1` in `words` is eligible;
    /// `excluded_count` is the exact popcount of excluded rows in `0..n`.
    ExcludeBitset {
        words: &'a [u64],
        excluded_count: usize,
    },
}

impl RowFilter<'_> {
    #[inline]
    pub fn allowed_count(&self, n: usize) -> usize {
        match *self {
            RowFilter::All => n,
            RowFilter::IncludeBitset { allowed_count, .. } => allowed_count.min(n),
            RowFilter::ExcludeBitset { excluded_count, .. } => n.saturating_sub(excluded_count),
        }
    }

    #[inline]
    pub fn allows(&self, row: u32) -> bool {
        let idx = (row as usize) >> 6;
        let bit = 1u64 << (row & 63);
        match *self {
            RowFilter::All => true,
            RowFilter::IncludeBitset { words, .. } => {
                words.get(idx).is_some_and(|w| (w & bit) != 0)
            }
            RowFilter::ExcludeBitset { words, .. } => {
                !words.get(idx).is_some_and(|w| (w & bit) != 0)
            }
        }
    }
}

/// Reusable zero-allocation search workspace for [`HnswIndex::search_with_scratch`].
/// Uses a dirty-word-list visited bitset so resetting between queries costs
/// `O(|visited|)` instead of zeroing `n / 8` bytes every call.
#[derive(Default)]
pub struct HnswSearchScratch {
    visited_words: Vec<u64>,
    dirty_words: Vec<u32>,
    cand: BinaryHeap<Reverse<Scored32>>,
    best: BinaryHeap<Scored32>,
    scaled_query: Vec<f32>,
}

impl HnswSearchScratch {
    /// Pre-allocate scratch for an index with `n` rows.
    pub fn new(n: usize) -> Self {
        Self {
            visited_words: vec![0u64; n.div_ceil(64)],
            dirty_words: Vec::with_capacity(256),
            cand: BinaryHeap::with_capacity(256),
            best: BinaryHeap::with_capacity(256),
            scaled_query: Vec::new(),
        }
    }

    #[inline]
    fn prepare(&mut self, n: usize, ef: usize) {
        let need_words = n.div_ceil(64);
        if self.visited_words.len() < need_words {
            self.visited_words.resize(need_words, 0);
        }
        if self.dirty_words.len() * 8 >= self.visited_words.len() {
            // Clear the entire backing buffer (not just `..need_words`) so reusing
            // a scratch across `large -> small -> large` indices can never leak
            // stale visited bits beyond `need_words`.
            self.visited_words.fill(0);
        } else {
            for &w in &self.dirty_words {
                self.visited_words[w as usize] = 0;
            }
        }
        self.dirty_words.clear();
        self.cand.clear();
        self.best.clear();
        let cap = ef.min(n).saturating_add(1);
        if self.best.capacity() < cap {
            self.best.reserve(cap - self.best.len());
        }
    }

    #[inline]
    fn mark_visited(&mut self, node: u32) -> bool {
        let idx = (node as usize) >> 6;
        let bit = 1u64 << (node & 63);
        let word = &mut self.visited_words[idx];
        if (*word & bit) != 0 {
            false
        } else {
            if *word == 0 {
                self.dirty_words.push(idx as u32);
            }
            *word |= bit;
            true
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
    /// Sparse upper-layer index: `NO_UPPER` for level-0 nodes (~93.75% at M=16),
    /// otherwise index into `upper_nodes`.
    upper_slot: Vec<u32>,
    /// Upper layers (`layer >= 1`) only for nodes with `level > 0`.
    upper_nodes: Vec<Vec<Vec<u32>>>,
    /// Highest layer each node appears on (clamped to `u8::MAX`).
    levels: Vec<u8>,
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

/// Candidate scored with 8-way unrolled `f32` traversal distance.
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

/// L1D-resident dirty-word-list visited bitset for `build()` (`12.5 KB` for 100k nodes,
/// 16× smaller than `Vec<u16>`, fitting inside every core's L1D cache).
struct BuildVisitedBitset {
    words: Vec<u64>,
    dirty_words: Vec<u32>,
}

impl BuildVisitedBitset {
    fn new(n: usize) -> Self {
        Self {
            words: vec![0u64; n.div_ceil(64)],
            dirty_words: Vec::with_capacity(256),
        }
    }

    #[inline]
    fn reset(&mut self) {
        if self.dirty_words.len() * 8 >= self.words.len() {
            self.words.fill(0);
        } else {
            for &w in &self.dirty_words {
                self.words[w as usize] = 0;
            }
        }
        self.dirty_words.clear();
    }

    #[inline]
    fn insert(&mut self, node: u32) -> bool {
        let idx = (node as usize) >> 6;
        let bit = 1u64 << (node & 63);
        let word = &mut self.words[idx];
        if (*word & bit) != 0 {
            false
        } else {
            if *word == 0 {
                self.dirty_words.push(idx as u32);
            }
            *word |= bit;
            true
        }
    }
}

/// Vector backing view used during `build()` and `greedy_descent()`.
#[derive(Clone, Copy)]
enum BuildData<'a> {
    Raw(&'a VectorColumn),
    /// Contiguous unit-normalized `f32` vectors for `Metric::Cosine` when all rows
    /// have normal positive `inv_norm > 0.0` (eliminates random `inv_norms` reads
    /// and zero/extreme-scale branches in the inner build loops).
    UnitCos {
        data: &'a [f32],
        dim: usize,
    },
}

impl<'a> BuildData<'a> {
    #[inline]
    fn row(&self, r: usize) -> &'a [f32] {
        match *self {
            BuildData::Raw(col) => col.row(r),
            BuildData::UnitCos { data, dim } => &data[r * dim..(r + 1) * dim],
        }
    }
}

struct PlanEntry {
    off: usize,
    layer: usize,
    start: usize,
    len: usize,
}

struct PruneEntry {
    prune_idx: usize,
    start: usize,
    len: usize,
}

struct ThreadArenas {
    plan_items: Vec<Scored32>,
    plan_entries: Vec<PlanEntry>,
    prune_items: Vec<Scored32>,
    prune_entries: Vec<PruneEntry>,
}

impl ThreadArenas {
    fn new(wave_size: usize, m_max0: usize) -> Self {
        Self {
            plan_items: Vec::with_capacity(wave_size * (m_max0 / 2).max(8)),
            plan_entries: Vec::with_capacity(wave_size + wave_size / 8),
            prune_items: Vec::with_capacity(wave_size * m_max0),
            prune_entries: Vec::with_capacity(wave_size),
        }
    }
}

/// Reusable linked-list slab holding overflowed `(nb, layer)` back-edges per wave
/// with zero heap allocations in steady state.
struct ToPruneSlab {
    nodes: Vec<(u32, usize, u32, u32)>,
    next: Vec<u32>,
    items: Vec<Scored32>,
}

impl ToPruneSlab {
    fn new(wave_size: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(wave_size * 2),
            next: Vec::with_capacity(wave_size * 4),
            items: Vec::with_capacity(wave_size * 4),
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.nodes.clear();
        self.next.clear();
        self.items.clear();
    }

    #[inline]
    fn push_new(&mut self, nb: u32, layer: usize, item: Scored32) -> u32 {
        let edge_idx = self.items.len() as u32;
        self.items.push(item);
        self.next.push(NO_UPPER);
        let slot = self.nodes.len() as u32;
        self.nodes.push((nb, layer, edge_idx, edge_idx));
        slot
    }

    #[inline]
    fn push_to(&mut self, slot: u32, item: Scored32) {
        let edge_idx = self.items.len() as u32;
        self.items.push(item);
        self.next.push(NO_UPPER);
        let tail = self.nodes[slot as usize].3;
        self.next[tail as usize] = edge_idx;
        self.nodes[slot as usize].3 = edge_idx;
    }

    #[inline]
    fn extend_into(&self, head: u32, out: &mut Vec<Scored32>) {
        let mut cur = head;
        while cur != NO_UPPER {
            out.push(self.items[cur as usize]);
            cur = self.next[cur as usize];
        }
    }
}

struct WaveCtrl {
    w_start: usize,
    w_len: usize,
    wave_entry: u32,
    wave_top: usize,
    prune_len: usize,
    done: bool,
}

/// 8-way unrolled squared L2 distance in `f32` (zero unsafe, SIMD-friendly,
/// fixed horizontal reduction order for 100% determinism).
#[inline]
fn l2_sq_f32_unrolled8(a: &[f32], b: &[f32]) -> f32 {
    let mut s = [0.0f32; 8];
    let (chunks_a, rem_a) = a.as_chunks::<8>();
    let (chunks_b, rem_b) = b.as_chunks::<8>();
    for (ca, cb) in chunks_a.iter().zip(chunks_b.iter()) {
        for k in 0..8 {
            let d = ca[k] - cb[k];
            s[k] += d * d;
        }
    }
    let mut rem = 0.0f32;
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        let d = x - y;
        rem += d * d;
    }
    ((s[0] + s[1]) + (s[2] + s[3])) + ((s[4] + s[5]) + (s[6] + s[7])) + rem
}

/// 4-neighbor batched squared L2 distance sharing `query` across 4 neighbor
/// vectors to expose memory-level parallelism (MLP = 4) and 4× query reuse.
/// Uses the exact same 8-lane reduction order as [`l2_sq_f32_unrolled8`].
#[inline]
fn l2_sq_f32_4x(q: &[f32], v0: &[f32], v1: &[f32], v2: &[f32], v3: &[f32]) -> [f32; 4] {
    let mut a0 = [0.0f32; 8];
    let mut a1 = [0.0f32; 8];
    let mut a2 = [0.0f32; 8];
    let mut a3 = [0.0f32; 8];
    let (cq, rq) = q.as_chunks::<8>();
    let (c0, r0) = v0.as_chunks::<8>();
    let (c1, r1) = v1.as_chunks::<8>();
    let (c2, r2) = v2.as_chunks::<8>();
    let (c3, r3) = v3.as_chunks::<8>();
    let len = cq.len();
    let (c0, c1, c2, c3) = (&c0[..len], &c1[..len], &c2[..len], &c3[..len]);
    for i in 0..len {
        let qv = cq[i];
        let x0 = c0[i];
        let x1 = c1[i];
        let x2 = c2[i];
        let x3 = c3[i];
        for k in 0..8 {
            let d0 = x0[k] - qv[k];
            let d1 = x1[k] - qv[k];
            let d2 = x2[k] - qv[k];
            let d3 = x3[k] - qv[k];
            a0[k] += d0 * d0;
            a1[k] += d1 * d1;
            a2[k] += d2 * d2;
            a3[k] += d3 * d3;
        }
    }
    let rlen = rq.len();
    let (r0, r1, r2, r3) = (&r0[..rlen], &r1[..rlen], &r2[..rlen], &r3[..rlen]);
    let (mut t0, mut t1, mut t2, mut t3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for i in 0..rlen {
        let qv = rq[i];
        let d0 = r0[i] - qv;
        let d1 = r1[i] - qv;
        let d2 = r2[i] - qv;
        let d3 = r3[i] - qv;
        t0 += d0 * d0;
        t1 += d1 * d1;
        t2 += d2 * d2;
        t3 += d3 * d3;
    }
    [
        ((a0[0] + a0[1]) + (a0[2] + a0[3])) + ((a0[4] + a0[5]) + (a0[6] + a0[7])) + t0,
        ((a1[0] + a1[1]) + (a1[2] + a1[3])) + ((a1[4] + a1[5]) + (a1[6] + a1[7])) + t1,
        ((a2[0] + a2[1]) + (a2[2] + a2[3])) + ((a2[4] + a2[5]) + (a2[6] + a2[7])) + t2,
        ((a3[0] + a3[1]) + (a3[2] + a3[3])) + ((a3[4] + a3[5]) + (a3[6] + a3[7])) + t3,
    ]
}

/// 8-way unrolled dot product in `f32` (zero unsafe, SIMD-friendly,
/// fixed horizontal reduction order).
#[inline]
fn dot_f32_unrolled8(a: &[f32], b: &[f32]) -> f32 {
    let mut s = [0.0f32; 8];
    let (chunks_a, rem_a) = a.as_chunks::<8>();
    let (chunks_b, rem_b) = b.as_chunks::<8>();
    for (ca, cb) in chunks_a.iter().zip(chunks_b.iter()) {
        for k in 0..8 {
            s[k] += ca[k] * cb[k];
        }
    }
    let mut rem = 0.0f32;
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        rem += x * y;
    }
    ((s[0] + s[1]) + (s[2] + s[3])) + ((s[4] + s[5]) + (s[6] + s[7])) + rem
}

/// 4-neighbor batched dot product sharing `q` (pre-scaled by `q_inv_norm` for Cosine).
#[inline]
fn dot_f32_4x(q: &[f32], v0: &[f32], v1: &[f32], v2: &[f32], v3: &[f32]) -> [f32; 4] {
    let mut a0 = [0.0f32; 8];
    let mut a1 = [0.0f32; 8];
    let mut a2 = [0.0f32; 8];
    let mut a3 = [0.0f32; 8];
    let (cq, rq) = q.as_chunks::<8>();
    let (c0, r0) = v0.as_chunks::<8>();
    let (c1, r1) = v1.as_chunks::<8>();
    let (c2, r2) = v2.as_chunks::<8>();
    let (c3, r3) = v3.as_chunks::<8>();
    let len = cq.len();
    let (c0, c1, c2, c3) = (&c0[..len], &c1[..len], &c2[..len], &c3[..len]);
    for i in 0..len {
        let qv = cq[i];
        let x0 = c0[i];
        let x1 = c1[i];
        let x2 = c2[i];
        let x3 = c3[i];
        for k in 0..8 {
            a0[k] += x0[k] * qv[k];
            a1[k] += x1[k] * qv[k];
            a2[k] += x2[k] * qv[k];
            a3[k] += x3[k] * qv[k];
        }
    }
    let rlen = rq.len();
    let (r0, r1, r2, r3) = (&r0[..rlen], &r1[..rlen], &r2[..rlen], &r3[..rlen]);
    let (mut t0, mut t1, mut t2, mut t3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for i in 0..rlen {
        let qv = rq[i];
        t0 += r0[i] * qv;
        t1 += r1[i] * qv;
        t2 += r2[i] * qv;
        t3 += r3[i] * qv;
    }
    [
        ((a0[0] + a0[1]) + (a0[2] + a0[3])) + ((a0[4] + a0[5]) + (a0[6] + a0[7])) + t0,
        ((a1[0] + a1[1]) + (a1[2] + a1[3])) + ((a1[4] + a1[5]) + (a1[6] + a1[7])) + t1,
        ((a2[0] + a2[1]) + (a2[2] + a2[3])) + ((a2[4] + a2[5]) + (a2[6] + a2[7])) + t2,
        ((a3[0] + a3[1]) + (a3[2] + a3[3])) + ((a3[4] + a3[5]) + (a3[6] + a3[7])) + t3,
    ]
}

/// Inverse L2 norm accumulated in `f64`.
/// - Returns `0.0` for exact zero vectors (`||v|| == 0`).
/// - Returns positive finite `1 / ||v||` for normal-scale vectors (`1e-17 <= ||v|| <= 1e17`)
///   whose `f32` products cannot overflow or underflow.
/// - Returns `-1.0` sentinel for extreme-scale finite `f32` vectors (`||v|| < 1e-17` such as
///   `1e-23` / subnormals `1e-40`, or `||v|| > 1e17` such as `1e20` / `1e38`), signalling the
///   Cosine scorer to fall back to exact `f64` [`distance`] so `f32` overflow/underflow/NaN
///   cannot occur.
#[inline]
fn inv_norm_f32(v: &[f32]) -> f32 {
    let mut n2 = 0.0f64;
    for &x in v {
        let xf = x as f64;
        n2 += xf * xf;
    }
    if n2 == 0.0 {
        return 0.0;
    }
    let norm = n2.sqrt();
    if !(1e-17..=1e17).contains(&norm) {
        return -1.0;
    }
    let inv = (1.0 / norm) as f32;
    if inv.is_finite() && inv > 0.0 {
        inv
    } else {
        -1.0
    }
}

#[inline]
fn cosine_f32_safe(a: &[f32], b: &[f32], ia: f32, ib: f32) -> f32 {
    if ia == 0.0 || ib == 0.0 {
        1.0
    } else if ia < 0.0 || ib < 0.0 {
        distance(Metric::Cosine, a, b) as f32
    } else {
        let d = 1.0 - dot_f32_unrolled8(a, b) * ia * ib;
        if d.is_finite() {
            d
        } else {
            distance(Metric::Cosine, a, b) as f32
        }
    }
}

/// Reusable scratch buffers during `build()` to eliminate per-insert allocations.
struct BuildScratch {
    visited: BuildVisitedBitset,
    cand: BinaryHeap<Reverse<Scored32>>,
    best: BinaryHeap<Scored32>,
    cands_sorted: Vec<Scored32>,
    selected: Vec<Scored32>,
    discarded: Vec<Scored32>,
    chosen: Vec<Scored32>,
    prune_in: Vec<Scored32>,
    prune_out: Vec<Scored32>,
    scaled_query: Vec<f32>,
}

impl BuildScratch {
    fn new(n: usize, dim: usize, ef_c: usize, m_max0: usize) -> Self {
        Self {
            visited: BuildVisitedBitset::new(n),
            cand: BinaryHeap::with_capacity(ef_c.min(n).saturating_mul(2)),
            best: BinaryHeap::with_capacity(ef_c.min(n).saturating_add(1)),
            cands_sorted: Vec::with_capacity(ef_c.min(n).saturating_add(1)),
            selected: Vec::with_capacity(m_max0),
            discarded: Vec::with_capacity(ef_c.min(n)),
            chosen: Vec::with_capacity(m_max0),
            prune_in: Vec::with_capacity(m_max0 + 1),
            prune_out: Vec::with_capacity(m_max0),
            scaled_query: vec![0.0f32; dim],
        }
    }
}

impl HnswIndex {
    /// Build the graph. Big O (expected): `O(n · ef_c · log n · dim)` distance
    /// work; memory `O(n · M)` links. Deterministic given `params.seed` (and
    /// bit-identical across thread counts via fixed-wave parallel construction).
    pub fn build(col: &VectorColumn, params: HnswParams) -> Result<HnswIndex, VectorError> {
        let threads = std::thread::available_parallelism()
            .map_or(1, |p| p.get())
            .clamp(1, 16);
        Self::build_with_threads(col, params, threads)
    }

    /// Build the graph using an explicit worker thread count (`>= 1`).
    /// For `col.len() >= 2_048`, wave-parallel construction produces the **exact
    /// same bit-for-bit graph** regardless of `threads` (1 == 4 == 8 == 16).
    pub fn build_with_threads(
        col: &VectorColumn,
        params: HnswParams,
        threads: usize,
    ) -> Result<HnswIndex, VectorError> {
        let n = col.len();
        if u32::try_from(n).is_err() {
            return Err(VectorError::DimMismatch {
                expected: u32::MAX as usize,
                got: n,
            });
        }
        let dim = col.dim();
        let m = params.m.clamp(2, MAX_M);
        let l0_stride = 2 * m;
        let ml = 1.0 / (m as f64).ln();
        let mut rng = SplitMix64(params.seed);
        let n_threads = threads.clamp(1, 16);

        let inv_norms = match params.metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => {
                if n >= PARALLEL_MIN_N && n_threads > 1 {
                    let mut out = vec![0.0f32; n];
                    let chunk = n.div_ceil(n_threads);
                    std::thread::scope(|s| {
                        for (ci, slice) in out.chunks_mut(chunk).enumerate() {
                            let start = ci * chunk;
                            s.spawn(move || {
                                for (off, slot) in slice.iter_mut().enumerate() {
                                    *slot = inv_norm_f32(col.row(start + off));
                                }
                            });
                        }
                    });
                    out
                } else {
                    (0..n).map(|r| inv_norm_f32(col.row(r))).collect()
                }
            }
        };

        let norm_vecs: Vec<f32> =
            if params.metric == Metric::Cosine && n > 0 && inv_norms.iter().all(|&x| x > 0.0) {
                if let Some(total) = n.checked_mul(dim) {
                    let mut nv = vec![0.0f32; total];
                    if n >= PARALLEL_MIN_N && n_threads > 1 {
                        let chunk_rows = n.div_ceil(n_threads);
                        let inv_ref = &inv_norms;
                        std::thread::scope(|s| {
                            for (ci, slice) in nv.chunks_mut(chunk_rows * dim).enumerate() {
                                let start = ci * chunk_rows;
                                s.spawn(move || {
                                    for (off, dst_row) in slice.chunks_exact_mut(dim).enumerate() {
                                        let r = start + off;
                                        let inv = inv_ref[r];
                                        for (dst, &src) in dst_row.iter_mut().zip(col.row(r).iter())
                                        {
                                            *dst = src * inv;
                                        }
                                    }
                                });
                            }
                        });
                    } else {
                        for (r, dst_row) in nv.chunks_exact_mut(dim).enumerate() {
                            let inv = inv_norms[r];
                            for (dst, &src) in dst_row.iter_mut().zip(col.row(r).iter()) {
                                *dst = src * inv;
                            }
                        }
                    }
                    nv
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
        let bdata = if !norm_vecs.is_empty() {
            BuildData::UnitCos {
                data: &norm_vecs,
                dim,
            }
        } else {
            BuildData::Raw(col)
        };

        let l0_cap = n.checked_mul(l0_stride).ok_or(VectorError::DimMismatch {
            expected: usize::MAX / l0_stride,
            got: n,
        })?;
        let mut idx = HnswIndex {
            n,
            dim,
            metric: params.metric,
            m,
            l0_stride,
            l0_links: vec![0u32; l0_cap],
            l0_len: vec![0u16; n],
            upper_slot: vec![NO_UPPER; n],
            upper_nodes: Vec::with_capacity(n / m + 1),
            levels: vec![0u8; n],
            inv_norms,
            entry: None,
            top_layer: 0,
        };
        let ef_c = params.ef_construction.max(1);
        if n < PARALLEL_MIN_N {
            let mut scratch = BuildScratch::new(n, dim, ef_c, l0_stride);
            for r in 0..n as u32 {
                let u = rng.next_open01();
                let level = (((-u.ln()) * ml).floor() as usize).min(u8::MAX as usize);
                idx.insert(bdata, r, level, ef_c, &mut scratch);
            }
            return Ok(idx);
        }

        // Precompute deterministic levels identically to sequential build.
        let mut planned_levels = Vec::with_capacity(n);
        for _ in 0..n {
            let u = rng.next_open01();
            let level = (((-u.ln()) * ml).floor() as usize).min(u8::MAX as usize);
            planned_levels.push(level as u8);
        }

        // 1. Sequential warmup seed prefix so entry & upper layers are populated.
        let warmup = WAVE_WARMUP.min(n);
        let mut main_scratch = BuildScratch::new(n, dim, ef_c, l0_stride);
        for (r, &lv) in planned_levels.iter().enumerate().take(warmup) {
            idx.insert(bdata, r as u32, lv as usize, ef_c, &mut main_scratch);
        }

        // 2. Deterministic fixed-wave construction (reusable zero-alloc arenas).
        let mut overflow_l0_slot = vec![NO_UPPER; n];
        let mut to_prune = ToPruneSlab::new(WAVE_SIZE);
        let mut upper_overflow: BTreeMap<(u32, usize), u32> = BTreeMap::new();
        let mut l0_ref: Vec<(u8, usize, usize)> = vec![(0, 0, usize::MAX); WAVE_SIZE];
        let mut upper_refs: BTreeMap<(usize, usize), (u8, usize, usize)> = BTreeMap::new();

        if n_threads == 1 {
            let mut arena = ThreadArenas::new(WAVE_SIZE, l0_stride);
            let mut w_start = warmup;
            while w_start < n {
                let w_end = (w_start + WAVE_SIZE).min(n);
                let w_len = w_end - w_start;
                let wave_entry = idx.entry.expect("warmup inserted at least one node");
                let wave_top = idx.top_layer;

                arena.plan_items.clear();
                arena.plan_entries.clear();
                for off in 0..w_len {
                    let u = w_start + off;
                    idx.plan_insert_readonly(
                        bdata,
                        u as u32,
                        off,
                        planned_levels[u] as usize,
                        wave_entry,
                        wave_top,
                        ef_c,
                        &mut main_scratch,
                        &mut arena,
                    );
                }

                // Phase 2: Sequential deterministic link commit.
                let slot_arenas = [&arena];
                commit_wave_phase2(
                    &mut idx,
                    &planned_levels,
                    w_start,
                    w_len,
                    wave_top,
                    &slot_arenas,
                    &mut l0_ref,
                    &mut upper_refs,
                    &mut overflow_l0_slot,
                    &mut upper_overflow,
                    &mut to_prune,
                );

                // Phase 3 & 4: Prune and write back.
                if !to_prune.nodes.is_empty() {
                    arena.prune_items.clear();
                    arena.prune_entries.clear();
                    for (pi, &(nb, layer, head, _)) in to_prune.nodes.iter().enumerate() {
                        idx.prune_overflow_readonly(
                            bdata,
                            nb,
                            layer,
                            head,
                            &to_prune,
                            pi,
                            &mut main_scratch,
                            &mut arena,
                        );
                    }
                    for pe in &arena.prune_entries {
                        let (nb, layer, _, _) = to_prune.nodes[pe.prune_idx];
                        idx.set_neighbors_scored(
                            nb,
                            layer,
                            &arena.prune_items[pe.start..pe.start + pe.len],
                        );
                    }
                }
                w_start = w_end;
            }
            return Ok(idx);
        }

        // Persistent scoped worker pool: spawns `n_threads - 1` OS threads ONCE per
        // build (instead of 2× per wave = thousands of pthread spawns) while keeping
        // per-thread L1D-resident `BuildScratch` and arenas warm across all waves.
        let barrier = Barrier::new(n_threads);
        let plan_cursor = AtomicUsize::new(0);
        let prune_cursor = AtomicUsize::new(0);
        let idx_lock = RwLock::new(idx);
        let to_prune_lock = RwLock::new(to_prune);
        let ctrl = RwLock::new(WaveCtrl {
            w_start: 0,
            w_len: 0,
            wave_entry: 0,
            wave_top: 0,
            prune_len: 0,
            done: false,
        });
        let slot_arenas: Vec<Mutex<ThreadArenas>> = (0..n_threads)
            .map(|_| Mutex::new(ThreadArenas::new(WAVE_SIZE, l0_stride)))
            .collect();
        let levels_ref = &planned_levels;
        let run_phase1 = |tid: usize, sc: &mut BuildScratch| {
            let (w_start, w_len, wave_entry, wave_top) = {
                let c = ctrl.read().unwrap();
                (c.w_start, c.w_len, c.wave_entry, c.wave_top)
            };
            let idx_r = idx_lock.read().unwrap();
            let mut arena = slot_arenas[tid].lock().unwrap();
            arena.plan_items.clear();
            arena.plan_entries.clear();
            loop {
                let lo = plan_cursor.fetch_add(4, Ordering::Relaxed);
                if lo >= w_len {
                    break;
                }
                let hi = (lo + 4).min(w_len);
                for off in lo..hi {
                    let u = w_start + off;
                    idx_r.plan_insert_readonly(
                        bdata,
                        u as u32,
                        off,
                        levels_ref[u] as usize,
                        wave_entry,
                        wave_top,
                        ef_c,
                        sc,
                        &mut arena,
                    );
                }
            }
        };
        let run_phase3 = |tid: usize, prune_len: usize, sc: &mut BuildScratch| {
            let idx_r = idx_lock.read().unwrap();
            let slab = to_prune_lock.read().unwrap();
            let mut arena = slot_arenas[tid].lock().unwrap();
            arena.prune_items.clear();
            arena.prune_entries.clear();
            loop {
                let lo = prune_cursor.fetch_add(8, Ordering::Relaxed);
                if lo >= prune_len {
                    break;
                }
                let hi = (lo + 8).min(prune_len);
                for (off, &(nb, layer, head, _)) in slab.nodes[lo..hi].iter().enumerate() {
                    idx_r.prune_overflow_readonly(
                        bdata,
                        nb,
                        layer,
                        head,
                        &slab,
                        lo + off,
                        sc,
                        &mut arena,
                    );
                }
            }
        };

        std::thread::scope(|s| {
            for tid in 1..n_threads {
                let barrier_ref = &barrier;
                let ctrl_ref = &ctrl;
                let rp1 = &run_phase1;
                let rp3 = &run_phase3;
                s.spawn(move || {
                    let mut sc = BuildScratch::new(n, dim, ef_c, l0_stride);
                    loop {
                        barrier_ref.wait(); // B1: wave prepared or done
                        let done = ctrl_ref.read().unwrap().done;
                        if done {
                            break;
                        }
                        rp1(tid, &mut sc);
                        barrier_ref.wait(); // B2: phase 1 done
                        barrier_ref.wait(); // B3: phase 2 done
                        let prune_len = ctrl_ref.read().unwrap().prune_len;
                        if prune_len >= 16 {
                            rp3(tid, prune_len, &mut sc);
                        }
                        barrier_ref.wait(); // B4: phase 3 done
                    }
                });
            }

            let mut w_start = warmup;
            while w_start < n {
                let w_end = (w_start + WAVE_SIZE).min(n);
                let w_len = w_end - w_start;
                let (wave_entry, wave_top) = {
                    let idx_r = idx_lock.read().unwrap();
                    (
                        idx_r.entry.expect("warmup inserted at least one node"),
                        idx_r.top_layer,
                    )
                };
                {
                    let mut c = ctrl.write().unwrap();
                    c.w_start = w_start;
                    c.w_len = w_len;
                    c.wave_entry = wave_entry;
                    c.wave_top = wave_top;
                    c.prune_len = 0;
                }
                plan_cursor.store(0, Ordering::Relaxed);

                barrier.wait(); // B1
                run_phase1(0, &mut main_scratch);
                barrier.wait(); // B2

                // Phase 2: Sequential deterministic link commit.
                let prune_len = {
                    let mut idx_w = idx_lock.write().unwrap();
                    let mut slab = to_prune_lock.write().unwrap();
                    let guards: Vec<_> = slot_arenas.iter().map(|m| m.lock().unwrap()).collect();
                    let arena_refs: Vec<&ThreadArenas> = guards.iter().map(|g| &**g).collect();
                    commit_wave_phase2(
                        &mut idx_w,
                        levels_ref,
                        w_start,
                        w_len,
                        wave_top,
                        &arena_refs,
                        &mut l0_ref,
                        &mut upper_refs,
                        &mut overflow_l0_slot,
                        &mut upper_overflow,
                        &mut slab,
                    );
                    slab.nodes.len()
                };
                ctrl.write().unwrap().prune_len = prune_len;
                prune_cursor.store(0, Ordering::Relaxed);

                barrier.wait(); // B3
                if prune_len >= 16 {
                    run_phase3(0, prune_len, &mut main_scratch);
                } else if prune_len > 0 {
                    let idx_r = idx_lock.read().unwrap();
                    let slab = to_prune_lock.read().unwrap();
                    let mut arena = slot_arenas[0].lock().unwrap();
                    arena.prune_items.clear();
                    arena.prune_entries.clear();
                    for (pi, &(nb, layer, head, _)) in slab.nodes.iter().enumerate() {
                        idx_r.prune_overflow_readonly(
                            bdata,
                            nb,
                            layer,
                            head,
                            &slab,
                            pi,
                            &mut main_scratch,
                            &mut arena,
                        );
                    }
                }
                barrier.wait(); // B4

                // Phase 4: Sequential deterministic write-back.
                if prune_len > 0 {
                    let mut idx_w = idx_lock.write().unwrap();
                    let slab = to_prune_lock.read().unwrap();
                    let active = if prune_len >= 16 { n_threads } else { 1 };
                    for slot in &slot_arenas[..active] {
                        let arena = slot.lock().unwrap();
                        for pe in &arena.prune_entries {
                            let (nb, layer, _, _) = slab.nodes[pe.prune_idx];
                            idx_w.set_neighbors_scored(
                                nb,
                                layer,
                                &arena.prune_items[pe.start..pe.start + pe.len],
                            );
                        }
                    }
                }

                w_start = w_end;
            }

            ctrl.write().unwrap().done = true;
            barrier.wait(); // Wake workers to exit
        });

        Ok(idx_lock.into_inner().unwrap())
    }

    /// Number of indexed vectors.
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

    pub fn m(&self) -> usize {
        self.m
    }

    pub(crate) fn l0_stride(&self) -> usize {
        self.l0_stride
    }
    pub(crate) fn l0_links(&self) -> &[u32] {
        &self.l0_links
    }
    pub(crate) fn l0_len(&self) -> &[u16] {
        &self.l0_len
    }
    pub(crate) fn upper_slot(&self) -> &[u32] {
        &self.upper_slot
    }
    pub(crate) fn upper_nodes(&self) -> &[Vec<Vec<u32>>] {
        &self.upper_nodes
    }
    pub(crate) fn levels(&self) -> &[u8] {
        &self.levels
    }
    pub(crate) fn inv_norms(&self) -> &[f32] {
        &self.inv_norms
    }
    pub(crate) fn entry(&self) -> Option<u32> {
        self.entry
    }
    pub(crate) fn top_layer(&self) -> usize {
        self.top_layer
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_sidecar_parts(
        n: usize,
        dim: usize,
        metric: Metric,
        m: usize,
        l0_stride: usize,
        l0_links: Vec<u32>,
        l0_len: Vec<u16>,
        upper_slot: Vec<u32>,
        upper_nodes: Vec<Vec<Vec<u32>>>,
        levels: Vec<u8>,
        inv_norms: Vec<f32>,
        entry: Option<u32>,
        top_layer: usize,
    ) -> Self {
        Self {
            n,
            dim,
            metric,
            m,
            l0_stride,
            l0_links,
            l0_len,
            upper_slot,
            upper_nodes,
            levels,
            inv_norms,
            entry,
            top_layer,
        }
    }

    /// Heap bytes owned by this HNSW index (excluding the `VectorColumn` itself).
    pub fn memory_bytes(&self) -> usize {
        let mut bytes = self.l0_links.capacity() * std::mem::size_of::<u32>()
            + self.l0_len.capacity() * std::mem::size_of::<u16>()
            + self.upper_slot.capacity() * std::mem::size_of::<u32>()
            + self.levels.capacity() * std::mem::size_of::<u8>()
            + self.inv_norms.capacity() * std::mem::size_of::<f32>()
            + self.upper_nodes.capacity() * std::mem::size_of::<Vec<Vec<u32>>>();
        for node_layers in &self.upper_nodes {
            bytes += node_layers.capacity() * std::mem::size_of::<Vec<u32>>();
            for layer in node_layers {
                bytes += layer.capacity() * std::mem::size_of::<u32>();
            }
        }
        bytes
    }

    /// Average index overhead in bytes per vector.
    pub fn bytes_per_vector(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.memory_bytes() as f64 / self.n as f64
        }
    }

    #[inline]
    fn dist_f32(&self, bdata: BuildData<'_>, query: &[f32], q_inv_norm: f32, row: u32) -> f32 {
        let v = bdata.row(row as usize);
        match bdata {
            BuildData::UnitCos { .. } => 1.0 - dot_f32_unrolled8(v, query),
            BuildData::Raw(_) => match self.metric {
                Metric::L2Squared => l2_sq_f32_unrolled8(v, query),
                Metric::Cosine => {
                    cosine_f32_safe(v, query, self.inv_norms[row as usize], q_inv_norm)
                }
            },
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
            let slot = self.upper_slot[u];
            if slot == NO_UPPER {
                &[]
            } else {
                self.upper_nodes[slot as usize]
                    .get(layer - 1)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            }
        }
    }

    #[inline]
    fn set_neighbors_scored(&mut self, node: u32, layer: usize, src: &[Scored32]) {
        let u = node as usize;
        if layer == 0 {
            let len = src.len().min(self.l0_stride);
            let start = u * self.l0_stride;
            for (dst, s) in self.l0_links[start..start + len].iter_mut().zip(src) {
                *dst = s.row;
            }
            self.l0_len[u] = len as u16;
        } else {
            let slot = self.upper_slot[u] as usize;
            let dst = &mut self.upper_nodes[slot][layer - 1];
            dst.clear();
            dst.extend(src.iter().map(|s| s.row));
        }
    }

    #[inline]
    fn greedy_descent(
        &self,
        bdata: BuildData<'_>,
        raw_query: &[f32],
        q_eff: &[f32],
        q_mode: u8,
        mut ep: u32,
        layer: usize,
    ) -> u32 {
        match bdata {
            BuildData::UnitCos { data, dim } => {
                let mut ep_dist = 1.0
                    - dot_f32_unrolled8(&data[ep as usize * dim..(ep as usize + 1) * dim], q_eff);
                loop {
                    let mut improved = false;
                    for &nb in self.neighbors(ep, layer) {
                        let d = 1.0
                            - dot_f32_unrolled8(
                                &data[nb as usize * dim..(nb as usize + 1) * dim],
                                q_eff,
                            );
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
            }
            BuildData::Raw(col) => match self.metric {
                Metric::L2Squared => {
                    let mut ep_dist = l2_sq_f32_unrolled8(col.row(ep as usize), q_eff);
                    loop {
                        let mut improved = false;
                        for &nb in self.neighbors(ep, layer) {
                            let d = l2_sq_f32_unrolled8(col.row(nb as usize), q_eff);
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
                }
                Metric::Cosine => {
                    if q_mode == 1 {
                        return ep;
                    }
                    let score_cos = |row: u32| -> f32 {
                        let r_inv = self.inv_norms[row as usize];
                        if r_inv == 0.0 {
                            1.0
                        } else if q_mode == 2 || r_inv < 0.0 {
                            distance(Metric::Cosine, col.row(row as usize), raw_query) as f32
                        } else {
                            1.0 - dot_f32_unrolled8(col.row(row as usize), q_eff) * r_inv
                        }
                    };
                    let mut ep_dist = score_cos(ep);
                    loop {
                        let mut improved = false;
                        for &nb in self.neighbors(ep, layer) {
                            let d = score_cos(nb);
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
                }
            },
        }
        ep
    }

    /// HNSW Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC`, `keepPrunedConnections = true`).
    /// `candidates` must be sorted ascending by `(dist, row)`.
    #[allow(clippy::too_many_arguments)]
    fn select_neighbors_heuristic(
        &self,
        bdata: BuildData<'_>,
        skip_node: u32,
        candidates: &[Scored32],
        m_max: usize,
        selected: &mut Vec<Scored32>,
        discarded: &mut Vec<Scored32>,
        out: &mut Vec<Scored32>,
    ) {
        selected.clear();
        discarded.clear();
        out.clear();

        match bdata {
            BuildData::UnitCos { data, dim } => {
                for &e in candidates {
                    if e.row == skip_node {
                        continue;
                    }
                    if selected.len() >= m_max {
                        break;
                    }
                    let eu = e.row as usize * dim;
                    let e_vec = &data[eu..eu + dim];
                    let mut closer_to_query = true;
                    for r in selected.iter() {
                        let ru = r.row as usize * dim;
                        let d_er = 1.0 - dot_f32_unrolled8(e_vec, &data[ru..ru + dim]);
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
            }
            BuildData::Raw(col) => match self.metric {
                Metric::L2Squared => {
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
                            let d_er = l2_sq_f32_unrolled8(e_vec, col.row(r.row as usize));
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
                }
                Metric::Cosine => {
                    for &e in candidates {
                        if e.row == skip_node {
                            continue;
                        }
                        if selected.len() >= m_max {
                            break;
                        }
                        let e_vec = col.row(e.row as usize);
                        let e_inv = self.inv_norms[e.row as usize];
                        let mut closer_to_query = true;
                        for r in selected.iter() {
                            let d_er = cosine_f32_safe(
                                e_vec,
                                col.row(r.row as usize),
                                e_inv,
                                self.inv_norms[r.row as usize],
                            );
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
                }
            },
        }

        for &e in discarded.iter() {
            if selected.len() >= m_max {
                break;
            }
            selected.push(e);
        }

        out.extend_from_slice(selected);
    }

    /// Beam search during construction using L1D-resident `BuildVisitedBitset`,
    /// cached `worst_dist`, hoisted `layer == 0` adjacency, and 4-neighbor batched scoring.
    #[allow(clippy::too_many_arguments)]
    fn search_layer_build(
        &self,
        bdata: BuildData<'_>,
        raw_query: &[f32],
        q_eff: &[f32],
        q_mode: u8,
        entry: u32,
        ef: usize,
        layer: usize,
        scratch: &mut BuildScratch,
    ) {
        scratch.visited.reset();
        scratch.cand.clear();
        scratch.best.clear();
        scratch.cands_sorted.clear();

        let d0 = match bdata {
            BuildData::UnitCos { data, dim } => {
                let eu = entry as usize * dim;
                1.0 - dot_f32_unrolled8(&data[eu..eu + dim], q_eff)
            }
            BuildData::Raw(col) => match self.metric {
                Metric::L2Squared => l2_sq_f32_unrolled8(col.row(entry as usize), q_eff),
                Metric::Cosine => {
                    let r_inv = self.inv_norms[entry as usize];
                    if q_mode == 1 || r_inv == 0.0 {
                        1.0
                    } else if q_mode == 2 || r_inv < 0.0 {
                        distance(Metric::Cosine, col.row(entry as usize), raw_query) as f32
                    } else {
                        1.0 - dot_f32_unrolled8(col.row(entry as usize), q_eff) * r_inv
                    }
                }
            },
        };
        let s0 = Scored32 {
            dist: d0,
            row: entry,
        };
        scratch.visited.insert(entry);
        scratch.cand.push(Reverse(s0));
        scratch.best.push(s0);
        let mut best_full = ef == 1;
        let mut worst_dist = if best_full { d0 } else { f32::INFINITY };

        let mut unvisited = [0u32; 64];
        match bdata {
            BuildData::UnitCos { data, dim } => {
                while let Some(Reverse(c)) = scratch.cand.pop() {
                    if best_full && c.dist.total_cmp(&worst_dist).is_gt() {
                        break;
                    }
                    let nbs = if layer == 0 {
                        let u = c.row as usize;
                        let start = u * self.l0_stride;
                        &self.l0_links[start..start + self.l0_len[u] as usize]
                    } else {
                        self.neighbors(c.row, layer)
                    };
                    let mut offset = 0usize;
                    while offset < nbs.len() {
                        let mut count = 0usize;
                        while offset < nbs.len() && count < unvisited.len() {
                            let nb = nbs[offset];
                            offset += 1;
                            if scratch.visited.insert(nb) {
                                unvisited[count] = nb;
                                count += 1;
                            }
                        }
                        let batch = &unvisited[..count];
                        let mut bi = 0usize;
                        while bi + 4 <= batch.len() {
                            let (r0, r1, r2, r3) =
                                (batch[bi], batch[bi + 1], batch[bi + 2], batch[bi + 3]);
                            let (o0, o1, o2, o3) = (
                                r0 as usize * dim,
                                r1 as usize * dim,
                                r2 as usize * dim,
                                r3 as usize * dim,
                            );
                            let dots = dot_f32_4x(
                                q_eff,
                                &data[o0..o0 + dim],
                                &data[o1..o1 + dim],
                                &data[o2..o2 + dim],
                                &data[o3..o3 + dim],
                            );
                            for (row, dot) in
                                [(r0, dots[0]), (r1, dots[1]), (r2, dots[2]), (r3, dots[3])]
                            {
                                push_build_cand_fast(
                                    &mut scratch.cand,
                                    &mut scratch.best,
                                    ef,
                                    &mut best_full,
                                    &mut worst_dist,
                                    row,
                                    1.0 - dot,
                                );
                            }
                            bi += 4;
                        }
                        while bi < batch.len() {
                            let row = batch[bi];
                            let off = row as usize * dim;
                            let d = 1.0 - dot_f32_unrolled8(&data[off..off + dim], q_eff);
                            push_build_cand_fast(
                                &mut scratch.cand,
                                &mut scratch.best,
                                ef,
                                &mut best_full,
                                &mut worst_dist,
                                row,
                                d,
                            );
                            bi += 1;
                        }
                    }
                }
            }
            BuildData::Raw(col) => {
                while let Some(Reverse(c)) = scratch.cand.pop() {
                    if best_full && c.dist.total_cmp(&worst_dist).is_gt() {
                        break;
                    }
                    let nbs = if layer == 0 {
                        let u = c.row as usize;
                        let start = u * self.l0_stride;
                        &self.l0_links[start..start + self.l0_len[u] as usize]
                    } else {
                        self.neighbors(c.row, layer)
                    };
                    let mut offset = 0usize;
                    while offset < nbs.len() {
                        let mut count = 0usize;
                        while offset < nbs.len() && count < unvisited.len() {
                            let nb = nbs[offset];
                            offset += 1;
                            if scratch.visited.insert(nb) {
                                unvisited[count] = nb;
                                count += 1;
                            }
                        }
                        let batch = &unvisited[..count];
                        let mut bi = 0usize;
                        match self.metric {
                            Metric::L2Squared => {
                                while bi + 4 <= batch.len() {
                                    let (r0, r1, r2, r3) =
                                        (batch[bi], batch[bi + 1], batch[bi + 2], batch[bi + 3]);
                                    let ds = l2_sq_f32_4x(
                                        q_eff,
                                        col.row(r0 as usize),
                                        col.row(r1 as usize),
                                        col.row(r2 as usize),
                                        col.row(r3 as usize),
                                    );
                                    for (row, d) in
                                        [(r0, ds[0]), (r1, ds[1]), (r2, ds[2]), (r3, ds[3])]
                                    {
                                        push_build_cand_fast(
                                            &mut scratch.cand,
                                            &mut scratch.best,
                                            ef,
                                            &mut best_full,
                                            &mut worst_dist,
                                            row,
                                            d,
                                        );
                                    }
                                    bi += 4;
                                }
                                while bi < batch.len() {
                                    let row = batch[bi];
                                    let d = l2_sq_f32_unrolled8(col.row(row as usize), q_eff);
                                    push_build_cand_fast(
                                        &mut scratch.cand,
                                        &mut scratch.best,
                                        ef,
                                        &mut best_full,
                                        &mut worst_dist,
                                        row,
                                        d,
                                    );
                                    bi += 1;
                                }
                            }
                            Metric::Cosine => {
                                if q_mode == 1 {
                                    for &row in batch {
                                        push_build_cand_fast(
                                            &mut scratch.cand,
                                            &mut scratch.best,
                                            ef,
                                            &mut best_full,
                                            &mut worst_dist,
                                            row,
                                            1.0,
                                        );
                                    }
                                } else if q_mode == 2 {
                                    for &row in batch {
                                        let d = distance(
                                            Metric::Cosine,
                                            col.row(row as usize),
                                            raw_query,
                                        ) as f32;
                                        push_build_cand_fast(
                                            &mut scratch.cand,
                                            &mut scratch.best,
                                            ef,
                                            &mut best_full,
                                            &mut worst_dist,
                                            row,
                                            d,
                                        );
                                    }
                                } else {
                                    while bi + 4 <= batch.len() {
                                        let (r0, r1, r2, r3) = (
                                            batch[bi],
                                            batch[bi + 1],
                                            batch[bi + 2],
                                            batch[bi + 3],
                                        );
                                        let dots = dot_f32_4x(
                                            q_eff,
                                            col.row(r0 as usize),
                                            col.row(r1 as usize),
                                            col.row(r2 as usize),
                                            col.row(r3 as usize),
                                        );
                                        for (row, dot) in [
                                            (r0, dots[0]),
                                            (r1, dots[1]),
                                            (r2, dots[2]),
                                            (r3, dots[3]),
                                        ] {
                                            let r_inv = self.inv_norms[row as usize];
                                            let d = if r_inv == 0.0 {
                                                1.0
                                            } else if r_inv < 0.0 {
                                                distance(
                                                    Metric::Cosine,
                                                    col.row(row as usize),
                                                    raw_query,
                                                )
                                                    as f32
                                            } else {
                                                1.0 - dot * r_inv
                                            };
                                            push_build_cand_fast(
                                                &mut scratch.cand,
                                                &mut scratch.best,
                                                ef,
                                                &mut best_full,
                                                &mut worst_dist,
                                                row,
                                                d,
                                            );
                                        }
                                        bi += 4;
                                    }
                                    while bi < batch.len() {
                                        let row = batch[bi];
                                        let r_inv = self.inv_norms[row as usize];
                                        let d = if r_inv == 0.0 {
                                            1.0
                                        } else if r_inv < 0.0 {
                                            distance(
                                                Metric::Cosine,
                                                col.row(row as usize),
                                                raw_query,
                                            ) as f32
                                        } else {
                                            1.0 - dot_f32_unrolled8(col.row(row as usize), q_eff)
                                                * r_inv
                                        };
                                        push_build_cand_fast(
                                            &mut scratch.cand,
                                            &mut scratch.best,
                                            ef,
                                            &mut best_full,
                                            &mut worst_dist,
                                            row,
                                            d,
                                        );
                                        bi += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        scratch.cands_sorted.extend(scratch.best.drain());
        scratch.cands_sorted.sort_unstable();
    }

    fn insert(
        &mut self,
        bdata: BuildData<'_>,
        node: u32,
        level: usize,
        ef_c: usize,
        scratch: &mut BuildScratch,
    ) {
        let u = node as usize;
        self.levels[u] = level as u8;
        if level > 0 {
            let slot = self.upper_nodes.len() as u32;
            self.upper_slot[u] = slot;
            self.upper_nodes
                .push(vec![Vec::with_capacity(self.m); level]);
        }

        let Some(mut ep) = self.entry else {
            self.entry = Some(node);
            self.top_layer = level;
            return;
        };

        let raw_query = bdata.row(u);
        let use_scaled = matches!(bdata, BuildData::Raw(_)) && self.metric == Metric::Cosine;
        let q_mode: u8 = if !use_scaled {
            0
        } else {
            let q_inv = self.inv_norms[u];
            if q_inv == 0.0 {
                1
            } else if q_inv < 0.0 {
                2
            } else {
                for (dst, &src) in scratch.scaled_query.iter_mut().zip(raw_query.iter()) {
                    *dst = src * q_inv;
                }
                0
            }
        };

        // Zero-alloc greedy descent above the node's own level.
        let mut cur_layer = self.top_layer;
        while cur_layer > level {
            let q_eff = if use_scaled {
                &scratch.scaled_query
            } else {
                raw_query
            };
            ep = self.greedy_descent(bdata, raw_query, q_eff, q_mode, ep, cur_layer);
            cur_layer -= 1;
        }

        // Connect on every layer the node occupies.
        for layer in (0..=level.min(self.top_layer)).rev() {
            if use_scaled {
                let scaled = std::mem::take(&mut scratch.scaled_query);
                self.search_layer_build(
                    bdata, raw_query, &scaled, q_mode, ep, ef_c, layer, scratch,
                );
                scratch.scaled_query = scaled;
            } else {
                self.search_layer_build(bdata, raw_query, raw_query, 0, ep, ef_c, layer, scratch);
            }
            if let Some(best) = scratch.cands_sorted.first() {
                ep = best.row;
            }
            let m_max = if layer == 0 { self.l0_stride } else { self.m };
            self.select_neighbors_heuristic(
                bdata,
                node,
                &scratch.cands_sorted,
                self.m,
                &mut scratch.selected,
                &mut scratch.discarded,
                &mut scratch.chosen,
            );
            self.set_neighbors_scored(node, layer, &scratch.chosen);

            for i in 0..scratch.chosen.len() {
                let chosen_nb = scratch.chosen[i];
                let nb = chosen_nb.row;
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
                        let slot = self.upper_slot[nb as usize] as usize;
                        self.upper_nodes[slot][layer - 1].push(node);
                    }
                } else {
                    // Degree exceeded m_max: prune with Algorithm 4 heuristic.
                    // Reuse `chosen_nb.dist` (symmetric distance between `node` and `nb`).
                    let nb_vec = bdata.row(nb as usize);
                    let nb_inv = match bdata {
                        BuildData::UnitCos { .. } => 1.0,
                        BuildData::Raw(_) => match self.metric {
                            Metric::L2Squared => 0.0,
                            Metric::Cosine => self.inv_norms[nb as usize],
                        },
                    };
                    scratch.prune_in.clear();
                    for &r in existing {
                        scratch.prune_in.push(Scored32 {
                            dist: self.dist_f32(bdata, nb_vec, nb_inv, r),
                            row: r,
                        });
                    }
                    scratch.prune_in.push(Scored32 {
                        dist: chosen_nb.dist,
                        row: node,
                    });
                    scratch.prune_in.sort_unstable();
                    self.select_neighbors_heuristic(
                        bdata,
                        nb,
                        &scratch.prune_in,
                        m_max,
                        &mut scratch.selected,
                        &mut scratch.discarded,
                        &mut scratch.prune_out,
                    );
                    self.set_neighbors_scored(nb, layer, &scratch.prune_out);
                }
            }
        }

        if level > self.top_layer {
            self.top_layer = level;
            self.entry = Some(node);
        }
    }

    /// Read-only Phase 1 of wave-parallel construction: searches the committed
    /// graph snapshot `&self` and appends `<= M` forward neighbors for every
    /// layer `0..=level.min(wave_top)` into `arena` with zero per-node heap allocs.
    #[allow(clippy::too_many_arguments)]
    fn plan_insert_readonly(
        &self,
        bdata: BuildData<'_>,
        node: u32,
        off: usize,
        level: usize,
        mut ep: u32,
        wave_top: usize,
        ef_c: usize,
        scratch: &mut BuildScratch,
        arena: &mut ThreadArenas,
    ) {
        let u = node as usize;
        let raw_query = bdata.row(u);
        let use_scaled = matches!(bdata, BuildData::Raw(_)) && self.metric == Metric::Cosine;
        let q_mode: u8 = if !use_scaled {
            0
        } else {
            let q_inv = self.inv_norms[u];
            if q_inv == 0.0 {
                1
            } else if q_inv < 0.0 {
                2
            } else {
                for (dst, &src) in scratch.scaled_query.iter_mut().zip(raw_query.iter()) {
                    *dst = src * q_inv;
                }
                0
            }
        };

        let mut cur_layer = wave_top;
        while cur_layer > level {
            let q_eff = if use_scaled {
                &scratch.scaled_query
            } else {
                raw_query
            };
            ep = self.greedy_descent(bdata, raw_query, q_eff, q_mode, ep, cur_layer);
            cur_layer -= 1;
        }

        let max_layer = level.min(wave_top);
        for layer in (0..=max_layer).rev() {
            if use_scaled {
                let scaled = std::mem::take(&mut scratch.scaled_query);
                self.search_layer_build(
                    bdata, raw_query, &scaled, q_mode, ep, ef_c, layer, scratch,
                );
                scratch.scaled_query = scaled;
            } else {
                self.search_layer_build(bdata, raw_query, raw_query, 0, ep, ef_c, layer, scratch);
            }
            if let Some(best) = scratch.cands_sorted.first() {
                ep = best.row;
            }
            self.select_neighbors_heuristic(
                bdata,
                node,
                &scratch.cands_sorted,
                self.m,
                &mut scratch.selected,
                &mut scratch.discarded,
                &mut scratch.chosen,
            );
            let start = arena.plan_items.len();
            arena.plan_items.extend_from_slice(&scratch.chosen);
            arena.plan_entries.push(PlanEntry {
                off,
                layer,
                start,
                len: scratch.chosen.len(),
            });
        }
    }

    /// Read-only Phase 3 of wave-parallel construction: prunes an overflowed
    /// neighbor's combined `(existing + wave_added)` list with Algorithm 4,
    /// using 4× batched scoring on `UnitCos` and `L2Squared` and writing into `arena`.
    #[allow(clippy::too_many_arguments)]
    fn prune_overflow_readonly(
        &self,
        bdata: BuildData<'_>,
        nb: u32,
        layer: usize,
        added_head: u32,
        slab: &ToPruneSlab,
        prune_idx: usize,
        scratch: &mut BuildScratch,
        arena: &mut ThreadArenas,
    ) {
        let m_max = if layer == 0 { self.l0_stride } else { self.m };
        let existing = self.neighbors(nb, layer);
        let nb_vec = bdata.row(nb as usize);
        scratch.prune_in.clear();
        match bdata {
            BuildData::UnitCos { data, dim } => {
                let mut i = 0usize;
                while i + 4 <= existing.len() {
                    let (r0, r1, r2, r3) = (
                        existing[i],
                        existing[i + 1],
                        existing[i + 2],
                        existing[i + 3],
                    );
                    let (o0, o1, o2, o3) = (
                        r0 as usize * dim,
                        r1 as usize * dim,
                        r2 as usize * dim,
                        r3 as usize * dim,
                    );
                    let dots = dot_f32_4x(
                        nb_vec,
                        &data[o0..o0 + dim],
                        &data[o1..o1 + dim],
                        &data[o2..o2 + dim],
                        &data[o3..o3 + dim],
                    );
                    scratch.prune_in.push(Scored32 {
                        dist: 1.0 - dots[0],
                        row: r0,
                    });
                    scratch.prune_in.push(Scored32 {
                        dist: 1.0 - dots[1],
                        row: r1,
                    });
                    scratch.prune_in.push(Scored32 {
                        dist: 1.0 - dots[2],
                        row: r2,
                    });
                    scratch.prune_in.push(Scored32 {
                        dist: 1.0 - dots[3],
                        row: r3,
                    });
                    i += 4;
                }
                while i < existing.len() {
                    let r = existing[i];
                    let off = r as usize * dim;
                    scratch.prune_in.push(Scored32 {
                        dist: 1.0 - dot_f32_unrolled8(&data[off..off + dim], nb_vec),
                        row: r,
                    });
                    i += 1;
                }
            }
            BuildData::Raw(col) => match self.metric {
                Metric::L2Squared => {
                    let mut i = 0usize;
                    while i + 4 <= existing.len() {
                        let (r0, r1, r2, r3) = (
                            existing[i],
                            existing[i + 1],
                            existing[i + 2],
                            existing[i + 3],
                        );
                        let ds = l2_sq_f32_4x(
                            nb_vec,
                            col.row(r0 as usize),
                            col.row(r1 as usize),
                            col.row(r2 as usize),
                            col.row(r3 as usize),
                        );
                        scratch.prune_in.push(Scored32 {
                            dist: ds[0],
                            row: r0,
                        });
                        scratch.prune_in.push(Scored32 {
                            dist: ds[1],
                            row: r1,
                        });
                        scratch.prune_in.push(Scored32 {
                            dist: ds[2],
                            row: r2,
                        });
                        scratch.prune_in.push(Scored32 {
                            dist: ds[3],
                            row: r3,
                        });
                        i += 4;
                    }
                    while i < existing.len() {
                        let r = existing[i];
                        scratch.prune_in.push(Scored32 {
                            dist: l2_sq_f32_unrolled8(col.row(r as usize), nb_vec),
                            row: r,
                        });
                        i += 1;
                    }
                }
                Metric::Cosine => {
                    let nb_inv = self.inv_norms[nb as usize];
                    for &r in existing {
                        scratch.prune_in.push(Scored32 {
                            dist: cosine_f32_safe(
                                col.row(r as usize),
                                nb_vec,
                                self.inv_norms[r as usize],
                                nb_inv,
                            ),
                            row: r,
                        });
                    }
                }
            },
        }
        slab.extend_into(added_head, &mut scratch.prune_in);
        if scratch.prune_in.len() > 64 {
            scratch.prune_in.sort_unstable_by_key(|x| x.row);
            scratch.prune_in.dedup_by_key(|x| x.row);
            scratch.prune_in.sort_unstable();
        } else {
            scratch.prune_in.sort_unstable();
            let mut write = 0usize;
            for read in 0..scratch.prune_in.len() {
                let cand = scratch.prune_in[read];
                if !scratch.prune_in[..write].iter().any(|x| x.row == cand.row) {
                    scratch.prune_in[write] = cand;
                    write += 1;
                }
            }
            scratch.prune_in.truncate(write);
        }
        self.select_neighbors_heuristic(
            bdata,
            nb,
            &scratch.prune_in,
            m_max,
            &mut scratch.selected,
            &mut scratch.discarded,
            &mut scratch.prune_out,
        );
        let start = arena.prune_items.len();
        arena.prune_items.extend_from_slice(&scratch.prune_out);
        arena.prune_entries.push(PruneEntry {
            prune_idx,
            start,
            len: scratch.prune_out.len(),
        });
    }

    /// Layer-0 beam search using reusable dirty-word `HnswSearchScratch`,
    /// 4-neighbor batched distance evaluation, and O(1) `RowFilter`.
    #[allow(clippy::too_many_arguments)]
    fn search_layer0(
        &self,
        col: &VectorColumn,
        raw_query: &[f32],
        q_eff: &[f32],
        q_mode: u8,
        entry: u32,
        ef: usize,
        filter: RowFilter<'_>,
        scratch: &mut HnswSearchScratch,
    ) -> Vec<u32> {
        scratch.prepare(self.n, ef);

        let d0 = match self.metric {
            Metric::L2Squared => l2_sq_f32_unrolled8(col.row(entry as usize), q_eff),
            Metric::Cosine => {
                let r_inv = self.inv_norms[entry as usize];
                if q_mode == 1 || r_inv == 0.0 {
                    1.0
                } else if q_mode == 2 || r_inv < 0.0 {
                    distance(Metric::Cosine, col.row(entry as usize), raw_query) as f32
                } else {
                    1.0 - dot_f32_unrolled8(col.row(entry as usize), q_eff) * r_inv
                }
            }
        };
        let s0 = Scored32 {
            dist: d0,
            row: entry,
        };
        scratch.mark_visited(entry);
        scratch.cand.push(Reverse(s0));
        if filter.allows(entry) {
            scratch.best.push(s0);
        }

        let mut unvisited = [0u32; 64];
        while let Some(Reverse(c)) = scratch.cand.pop() {
            if scratch.best.len() >= ef {
                if let Some(worst) = scratch.best.peek() {
                    if c.dist.total_cmp(&worst.dist).is_gt() {
                        break;
                    }
                }
            }
            let u = c.row as usize;
            let start = u * self.l0_stride;
            let len = self.l0_len[u] as usize;
            let nbs = &self.l0_links[start..start + len];
            let mut offset = 0usize;
            while offset < nbs.len() {
                let mut count = 0usize;
                while offset < nbs.len() && count < unvisited.len() {
                    let nb = nbs[offset];
                    offset += 1;
                    if scratch.mark_visited(nb) {
                        unvisited[count] = nb;
                        count += 1;
                    }
                }
                let batch = &unvisited[..count];
                let mut bi = 0usize;
                match self.metric {
                    Metric::L2Squared => {
                        while bi + 4 <= batch.len() {
                            let (r0, r1, r2, r3) =
                                (batch[bi], batch[bi + 1], batch[bi + 2], batch[bi + 3]);
                            let ds = l2_sq_f32_4x(
                                q_eff,
                                col.row(r0 as usize),
                                col.row(r1 as usize),
                                col.row(r2 as usize),
                                col.row(r3 as usize),
                            );
                            for (row, d) in [(r0, ds[0]), (r1, ds[1]), (r2, ds[2]), (r3, ds[3])] {
                                push_search_cand(
                                    &mut scratch.cand,
                                    &mut scratch.best,
                                    ef,
                                    filter,
                                    row,
                                    d,
                                );
                            }
                            bi += 4;
                        }
                        while bi < batch.len() {
                            let row = batch[bi];
                            let d = l2_sq_f32_unrolled8(col.row(row as usize), q_eff);
                            push_search_cand(
                                &mut scratch.cand,
                                &mut scratch.best,
                                ef,
                                filter,
                                row,
                                d,
                            );
                            bi += 1;
                        }
                    }
                    Metric::Cosine => {
                        if q_mode == 1 {
                            for &row in batch {
                                push_search_cand(
                                    &mut scratch.cand,
                                    &mut scratch.best,
                                    ef,
                                    filter,
                                    row,
                                    1.0,
                                );
                            }
                        } else if q_mode == 2 {
                            for &row in batch {
                                let d = distance(Metric::Cosine, col.row(row as usize), raw_query)
                                    as f32;
                                push_search_cand(
                                    &mut scratch.cand,
                                    &mut scratch.best,
                                    ef,
                                    filter,
                                    row,
                                    d,
                                );
                            }
                        } else {
                            while bi + 4 <= batch.len() {
                                let (r0, r1, r2, r3) =
                                    (batch[bi], batch[bi + 1], batch[bi + 2], batch[bi + 3]);
                                let dots = dot_f32_4x(
                                    q_eff,
                                    col.row(r0 as usize),
                                    col.row(r1 as usize),
                                    col.row(r2 as usize),
                                    col.row(r3 as usize),
                                );
                                for (row, dot) in
                                    [(r0, dots[0]), (r1, dots[1]), (r2, dots[2]), (r3, dots[3])]
                                {
                                    let r_inv = self.inv_norms[row as usize];
                                    let d = if r_inv == 0.0 {
                                        1.0
                                    } else if r_inv < 0.0 {
                                        distance(Metric::Cosine, col.row(row as usize), raw_query)
                                            as f32
                                    } else {
                                        1.0 - dot * r_inv
                                    };
                                    push_search_cand(
                                        &mut scratch.cand,
                                        &mut scratch.best,
                                        ef,
                                        filter,
                                        row,
                                        d,
                                    );
                                }
                                bi += 4;
                            }
                            while bi < batch.len() {
                                let row = batch[bi];
                                let r_inv = self.inv_norms[row as usize];
                                let d = if r_inv == 0.0 {
                                    1.0
                                } else if r_inv < 0.0 {
                                    distance(Metric::Cosine, col.row(row as usize), raw_query)
                                        as f32
                                } else {
                                    1.0 - dot_f32_unrolled8(col.row(row as usize), q_eff) * r_inv
                                };
                                push_search_cand(
                                    &mut scratch.cand,
                                    &mut scratch.best,
                                    ef,
                                    filter,
                                    row,
                                    d,
                                );
                                bi += 1;
                            }
                        }
                    }
                }
            }
        }

        scratch.best.drain().map(|s| s.row).collect()
    }

    /// Approximate search with candidate-list size `ef` (`ef >= k`).
    /// Big O (expected): `O(ef · log n · dim)`.
    ///
    /// Graph traversal uses 8-way unrolled 4-neighbor batched `f32` distances;
    /// final candidates are reranked with exact `f64` [`distance`] so every
    /// returned `Neighbor.distance` is bit-identical to [`nearest_k`].
    pub fn search(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        ef: usize,
    ) -> Result<Vec<Neighbor>, VectorError> {
        let mut scratch = HnswSearchScratch::new(self.n);
        self.search_with_scratch(col, q, ef, &mut scratch)
    }

    /// Like [`HnswIndex::search`], reusing `scratch` across queries so steady-state
    /// searches perform zero visited-bitset allocations (`O(|visited|)` reset).
    pub fn search_with_scratch(
        &self,
        col: &VectorColumn,
        q: &NearestK,
        ef: usize,
        scratch: &mut HnswSearchScratch,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate(col, q)?;
        self.validate_index_match(col, q.metric)?;
        if q.k == 0 || col.is_empty() || self.entry.is_none() {
            return Ok(Vec::new());
        }
        match &q.filter {
            None => self.search_core(col, &q.query, q.k, ef, RowFilter::All, scratch),
            Some(rows) => {
                if rows.is_empty() {
                    return Ok(Vec::new());
                }
                let mut words = vec![0u64; self.n.div_ceil(64)];
                let mut allowed = 0usize;
                for &r in rows {
                    let idx = (r as usize) >> 6;
                    let bit = 1u64 << (r & 63);
                    if (words[idx] & bit) == 0 {
                        words[idx] |= bit;
                        allowed += 1;
                    }
                }
                self.search_core(
                    col,
                    &q.query,
                    q.k,
                    ef,
                    RowFilter::IncludeBitset {
                        words: &words,
                        allowed_count: allowed,
                    },
                    scratch,
                )
            }
        }
    }

    /// O(1)-filtered search taking a pre-built [`RowFilter`] (used by
    /// `rulite-vec` Slice 3 to compose Rul filter masks and tombstone bitsets
    /// without sorting/deduping `Vec<u32>` on every query).
    ///
    /// Caller contract for [`RowFilter`]: `allowed_count` / `excluded_count`
    /// must match the exact popcount over `0..col.len()`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_with_scratch(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        ef: usize,
        filter: RowFilter<'_>,
        scratch: &mut HnswSearchScratch,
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
        self.validate_index_match(col, metric)?;
        if k == 0 || col.is_empty() || self.entry.is_none() {
            return Ok(Vec::new());
        }
        self.search_core(col, query, k, ef, filter, scratch)
    }

    fn validate_index_match(&self, col: &VectorColumn, metric: Metric) -> Result<(), VectorError> {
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
        ef: usize,
        filter: RowFilter<'_>,
        scratch: &mut HnswSearchScratch,
    ) -> Result<Vec<Neighbor>, VectorError> {
        let allowed = filter.allowed_count(self.n);
        if allowed == 0 {
            return Ok(Vec::new());
        }
        let k_clamped = k.min(allowed);
        let ef_clamped = ef.max(k_clamped).clamp(1, self.n);

        // Cost-based low-selectivity exact fallback: filtered HNSW visits
        // ~O(ef * M / selectivity) random-access nodes, whereas sequential exact
        // `nearest_k` with 64-float early-out visits `allowed` rows directly.
        // Fall back to exact whenever selectivity <= 12.5% or allowed <= 16*ef
        // (guarantees 1.000 recall and prevents the 4x filtered HNSW slowdown).
        let use_exact_fallback = !matches!(filter, RowFilter::All)
            && (allowed <= ef_clamped.saturating_mul(16).max(1_024)
                || allowed.saturating_mul(8) <= self.n);
        if use_exact_fallback {
            let mut sel = Vec::with_capacity(allowed);
            for r in 0..self.n as u32 {
                if filter.allows(r) {
                    sel.push(r);
                }
            }
            return nearest_k(
                col,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k: k_clamped,
                    metric: self.metric,
                    filter: Some(sel),
                },
            );
        }

        let q_mode: u8 = match self.metric {
            Metric::L2Squared => 0,
            Metric::Cosine => {
                let q_inv = inv_norm_f32(query);
                if q_inv == 0.0 {
                    1
                } else if q_inv < 0.0 {
                    2
                } else {
                    scratch.scaled_query.clear();
                    scratch.scaled_query.reserve(query.len());
                    for &x in query {
                        scratch.scaled_query.push(x * q_inv);
                    }
                    0
                }
            }
        };

        let mut ep = self.entry.expect("checked above");
        match self.metric {
            Metric::L2Squared => {
                for layer in (1..=self.top_layer).rev() {
                    ep = self.greedy_descent(BuildData::Raw(col), query, query, 0, ep, layer);
                }
            }
            Metric::Cosine => {
                let scaled = std::mem::take(&mut scratch.scaled_query);
                for layer in (1..=self.top_layer).rev() {
                    ep =
                        self.greedy_descent(BuildData::Raw(col), query, &scaled, q_mode, ep, layer);
                }
                scratch.scaled_query = scaled;
            }
        }

        let candidates = match self.metric {
            Metric::L2Squared => {
                self.search_layer0(col, query, query, 0, ep, ef_clamped, filter, scratch)
            }
            Metric::Cosine => {
                let scaled = std::mem::take(&mut scratch.scaled_query);
                let cands = self
                    .search_layer0(col, query, &scaled, q_mode, ep, ef_clamped, filter, scratch);
                scratch.scaled_query = scaled;
                cands
            }
        };

        // Exact f64 rerank over final candidates (bit-identical distance contract).
        let mut out: Vec<Neighbor> = candidates
            .into_iter()
            .map(|row| Neighbor {
                row,
                distance: distance(self.metric, col.row(row as usize), query),
            })
            .collect();
        out.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
        out.truncate(k_clamped);
        Ok(out)
    }

    /// Zero-copy O(1)-filtered search directly over raw little-endian `f32` bytes
    /// (e.g., mmap'd `.vec` file) without materializing a `VectorColumn` in heap RAM.
    /// Produces bit-identical `Neighbor` results to [`HnswIndex::search_filtered_with_scratch`].
    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_le_bytes_with_scratch(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        ef: usize,
        filter: RowFilter<'_>,
        scratch: &mut HnswSearchScratch,
    ) -> Result<Vec<Neighbor>, VectorError> {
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
        let expected_bytes =
            n.checked_mul(dim)
                .and_then(|v| v.checked_mul(4))
                .ok_or(VectorError::DimMismatch {
                    expected: usize::MAX,
                    got: raw_bytes.len(),
                })?;
        if raw_bytes.len() != expected_bytes {
            return Err(VectorError::DimMismatch {
                expected: expected_bytes,
                got: raw_bytes.len(),
            });
        }
        if query.len() != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VectorError::NonFinite { index: i });
            }
        }
        if k == 0 || self.n == 0 || self.entry.is_none() {
            return Ok(Vec::new());
        }
        let allowed = filter.allowed_count(self.n);
        if allowed == 0 {
            return Ok(Vec::new());
        }
        let k_clamped = k.min(allowed);
        let ef_clamped = ef.max(k_clamped).clamp(1, self.n);

        let use_exact_fallback = !matches!(filter, RowFilter::All)
            && (allowed <= ef_clamped.saturating_mul(16).max(1_024)
                || allowed.saturating_mul(8) <= self.n);
        if use_exact_fallback {
            let mut sel = Vec::with_capacity(allowed);
            for r in 0..self.n as u32 {
                if filter.allows(r) {
                    sel.push(r);
                }
            }
            return nearest_k_le_bytes(
                n,
                dim,
                raw_bytes,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k: k_clamped,
                    metric: self.metric,
                    filter: Some(sel),
                },
            );
        }

        let row_stride = self.dim * 4;
        let q_mode: u8 = match self.metric {
            Metric::L2Squared => 0,
            Metric::Cosine => {
                let q_inv = inv_norm_f32(query);
                if q_inv == 0.0 {
                    1
                } else if q_inv < 0.0 {
                    2
                } else {
                    scratch.scaled_query.clear();
                    scratch.scaled_query.reserve(query.len());
                    for &x in query {
                        scratch.scaled_query.push(x * q_inv);
                    }
                    0
                }
            }
        };

        let score_le = |row: u32, q_eff: &[f32]| -> f32 {
            let off = (row as usize) * row_stride;
            let row_b = &raw_bytes[off..off + row_stride];
            match self.metric {
                Metric::L2Squared => l2_sq_le_bytes_unrolled8(row_b, q_eff),
                Metric::Cosine => {
                    let r_inv = self.inv_norms[row as usize];
                    if q_mode == 1 || r_inv == 0.0 {
                        1.0
                    } else if q_mode == 2 || r_inv < 0.0 {
                        distance_le_bytes(Metric::Cosine, row_b, query) as f32
                    } else {
                        1.0 - dot_le_bytes_unrolled8(row_b, q_eff) * r_inv
                    }
                }
            }
        };

        let q_scaled = match self.metric {
            Metric::L2Squared => Vec::new(),
            Metric::Cosine => std::mem::take(&mut scratch.scaled_query),
        };
        let q_eff: &[f32] = match self.metric {
            Metric::L2Squared => query,
            Metric::Cosine => &q_scaled,
        };

        let mut ep = self.entry.expect("checked above");
        for layer in (1..=self.top_layer).rev() {
            if self.metric == Metric::Cosine && q_mode == 1 {
                break;
            }
            let mut ep_dist = score_le(ep, q_eff);
            loop {
                let mut improved = false;
                for &nb in self.neighbors(ep, layer) {
                    let d = score_le(nb, q_eff);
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
        }

        scratch.prepare(self.n, ef_clamped);
        let d0 = score_le(ep, q_eff);
        let s0 = Scored32 { dist: d0, row: ep };
        scratch.mark_visited(ep);
        scratch.cand.push(Reverse(s0));
        if filter.allows(ep) {
            scratch.best.push(s0);
        }

        while let Some(Reverse(curr)) = scratch.cand.pop() {
            if scratch.best.len() >= ef_clamped {
                let worst = scratch.best.peek().expect("non-empty").dist;
                if curr.dist.total_cmp(&worst).is_gt() {
                    break;
                }
            }
            for &nb in self.neighbors(curr.row, 0) {
                if !scratch.mark_visited(nb) {
                    continue;
                }
                let d = score_le(nb, q_eff);
                push_search_cand(
                    &mut scratch.cand,
                    &mut scratch.best,
                    ef_clamped,
                    filter,
                    nb,
                    d,
                );
            }
        }

        if self.metric == Metric::Cosine {
            scratch.scaled_query = q_scaled;
        }

        let mut out: Vec<Neighbor> = scratch
            .best
            .drain()
            .map(|s| {
                let off = (s.row as usize) * row_stride;
                Neighbor {
                    row: s.row,
                    distance: distance_le_bytes(
                        self.metric,
                        &raw_bytes[off..off + row_stride],
                        query,
                    ),
                }
            })
            .collect();
        out.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
        out.truncate(k_clamped);
        Ok(out)
    }

    /// Adjacency snapshot across all layers (for the determinism gate).
    pub fn layers(&self) -> Vec<Vec<Vec<u32>>> {
        (0..self.n)
            .map(|u| {
                let level = self.levels[u] as usize;
                let mut node_layers = Vec::with_capacity(level + 1);
                let start = u * self.l0_stride;
                let len = self.l0_len[u] as usize;
                node_layers.push(self.l0_links[start..start + len].to_vec());
                let slot = self.upper_slot[u];
                if slot != NO_UPPER {
                    for layer in 1..=level {
                        node_layers.push(self.upper_nodes[slot as usize][layer - 1].clone());
                    }
                }
                node_layers
            })
            .collect()
    }
}

#[inline]
fn l2_sq_le_bytes_unrolled8(row_bytes: &[u8], q: &[f32]) -> f32 {
    let mut s = [0.0f32; 8];
    let (chunks_b, rem_b) = row_bytes.as_chunks::<32>();
    let (chunks_q, rem_q) = q.as_chunks::<8>();
    for (cb, cq) in chunks_b.iter().zip(chunks_q.iter()) {
        for k in 0..8 {
            let x = f32::from_le_bytes([cb[k * 4], cb[k * 4 + 1], cb[k * 4 + 2], cb[k * 4 + 3]]);
            let d = x - cq[k];
            s[k] += d * d;
        }
    }
    let mut rem = 0.0f32;
    let (rb_f, _) = rem_b.as_chunks::<4>();
    for (xb, &qv) in rb_f.iter().zip(rem_q.iter()) {
        let d = f32::from_le_bytes(*xb) - qv;
        rem += d * d;
    }
    ((s[0] + s[1]) + (s[2] + s[3])) + ((s[4] + s[5]) + (s[6] + s[7])) + rem
}

#[inline]
fn dot_le_bytes_unrolled8(row_bytes: &[u8], q: &[f32]) -> f32 {
    let mut s = [0.0f32; 8];
    let (chunks_b, rem_b) = row_bytes.as_chunks::<32>();
    let (chunks_q, rem_q) = q.as_chunks::<8>();
    for (cb, cq) in chunks_b.iter().zip(chunks_q.iter()) {
        for k in 0..8 {
            let x = f32::from_le_bytes([cb[k * 4], cb[k * 4 + 1], cb[k * 4 + 2], cb[k * 4 + 3]]);
            s[k] += x * cq[k];
        }
    }
    let mut rem = 0.0f32;
    let (rb_f, _) = rem_b.as_chunks::<4>();
    for (xb, &qv) in rb_f.iter().zip(rem_q.iter()) {
        rem += f32::from_le_bytes(*xb) * qv;
    }
    ((s[0] + s[1]) + (s[2] + s[3])) + ((s[4] + s[5]) + (s[6] + s[7])) + rem
}

#[allow(clippy::too_many_arguments)]
fn commit_wave_phase2(
    idx: &mut HnswIndex,
    planned_levels: &[u8],
    w_start: usize,
    w_len: usize,
    wave_top: usize,
    slot_arenas: &[&ThreadArenas],
    l0_ref: &mut [(u8, usize, usize)],
    upper_refs: &mut BTreeMap<(usize, usize), (u8, usize, usize)>,
    overflow_l0_slot: &mut [u32],
    upper_overflow: &mut BTreeMap<(u32, usize), u32>,
    to_prune: &mut ToPruneSlab,
) {
    to_prune.clear();
    upper_overflow.clear();
    upper_refs.clear();
    for (tid, arena) in slot_arenas.iter().enumerate() {
        let tid_u8 = tid as u8;
        for pe in &arena.plan_entries {
            if pe.layer == 0 {
                l0_ref[pe.off] = (tid_u8, pe.start, pe.len);
            } else {
                upper_refs.insert((pe.off, pe.layer), (tid_u8, pe.start, pe.len));
            }
        }
    }

    for off in 0..w_len {
        let u_usize = w_start + off;
        let u = u_usize as u32;
        let level_u = planned_levels[u_usize] as usize;
        idx.levels[u_usize] = level_u as u8;
        if level_u > 0 {
            let slot = idx.upper_nodes.len() as u32;
            idx.upper_slot[u_usize] = slot;
            idx.upper_nodes
                .push(vec![Vec::with_capacity(idx.m); level_u]);
        }

        let max_layer = level_u.min(wave_top);
        for layer in 0..=max_layer {
            let (tid, start, len) = if layer == 0 {
                l0_ref[off]
            } else {
                upper_refs[&(off, layer)]
            };
            let chosen = &slot_arenas[tid as usize].plan_items[start..start + len];
            idx.set_neighbors_scored(u, layer, chosen);
            let m_max = if layer == 0 { idx.l0_stride } else { idx.m };
            for &chosen_nb in chosen {
                let nb = chosen_nb.row;
                let nb_u = nb as usize;
                if layer == 0 {
                    let slot = overflow_l0_slot[nb_u];
                    if slot != NO_UPPER {
                        to_prune.push_to(
                            slot,
                            Scored32 {
                                dist: chosen_nb.dist,
                                row: u,
                            },
                        );
                    } else if !idx.neighbors(nb, 0).contains(&u) {
                        let cur_len = idx.l0_len[nb_u] as usize;
                        if cur_len < m_max {
                            idx.l0_links[nb_u * idx.l0_stride + cur_len] = u;
                            idx.l0_len[nb_u] = (cur_len + 1) as u16;
                        } else {
                            let new_slot = to_prune.push_new(
                                nb,
                                0,
                                Scored32 {
                                    dist: chosen_nb.dist,
                                    row: u,
                                },
                            );
                            overflow_l0_slot[nb_u] = new_slot;
                        }
                    }
                } else if let Some(&slot) = upper_overflow.get(&(nb, layer)) {
                    to_prune.push_to(
                        slot,
                        Scored32 {
                            dist: chosen_nb.dist,
                            row: u,
                        },
                    );
                } else if !idx.neighbors(nb, layer).contains(&u) {
                    let uslot = idx.upper_slot[nb_u] as usize;
                    let dst = &mut idx.upper_nodes[uslot][layer - 1];
                    if dst.len() < m_max {
                        dst.push(u);
                    } else {
                        let new_slot = to_prune.push_new(
                            nb,
                            layer,
                            Scored32 {
                                dist: chosen_nb.dist,
                                row: u,
                            },
                        );
                        upper_overflow.insert((nb, layer), new_slot);
                    }
                }
            }
        }

        if level_u > idx.top_layer {
            idx.top_layer = level_u;
            idx.entry = Some(u);
        }
    }

    // Reset layer-0 overflow lookup table in O(|to_prune|).
    for &(nb, layer, _, _) in &to_prune.nodes {
        if layer == 0 {
            overflow_l0_slot[nb as usize] = NO_UPPER;
        }
    }
}

#[inline]
fn push_build_cand_fast(
    cand: &mut BinaryHeap<Reverse<Scored32>>,
    best: &mut BinaryHeap<Scored32>,
    ef: usize,
    best_full: &mut bool,
    worst_dist: &mut f32,
    row: u32,
    dist: f32,
) {
    if !*best_full {
        let s = Scored32 { dist, row };
        cand.push(Reverse(s));
        best.push(s);
        if best.len() == ef {
            *best_full = true;
            *worst_dist = best.peek().expect("non-empty").dist;
        }
    } else if dist.total_cmp(worst_dist).is_le() {
        let s = Scored32 { dist, row };
        let mut replaced = false;
        if let Some(mut worst) = best.peek_mut() {
            if s < *worst {
                cand.push(Reverse(s));
                *worst = s;
                replaced = true;
            }
        }
        if replaced {
            *worst_dist = best.peek().expect("non-empty").dist;
        }
    }
}

#[inline]
fn push_search_cand(
    cand: &mut BinaryHeap<Reverse<Scored32>>,
    best: &mut BinaryHeap<Scored32>,
    ef: usize,
    filter: RowFilter<'_>,
    row: u32,
    dist: f32,
) {
    let s = Scored32 { dist, row };
    if best.len() < ef || s < *best.peek().expect("best non-empty when full") {
        cand.push(Reverse(s));
        if filter.allows(row) {
            if best.len() < ef {
                best.push(s);
            } else if let Some(mut worst) = best.peek_mut() {
                if s < *worst {
                    *worst = s;
                }
            }
        }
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
        assert!(
            a.bytes_per_vector() < 160.0,
            "compact layout at M=16 must stay under 160 B/vec, got {:.1}",
            a.bytes_per_vector()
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
        let mut scratch = HnswSearchScratch::new(col.len());
        let ann = idx
            .search_with_scratch(&col, &q, 800, &mut scratch)
            .unwrap();
        let ann_repeat = idx
            .search_with_scratch(&col, &q, 800, &mut scratch)
            .unwrap();
        assert_eq!(ann, ann_repeat, "reusable scratch must be bit-identical");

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
            ..q.clone()
        };
        let out = idx.search(&col, &qf, 400).unwrap();
        assert!(out.iter().all(|n| sel.binary_search(&n.row).is_ok()));

        // Sparse filter (0.4% selectivity) hits exact fallback -> 100% bit-exact recall!
        let sparse: Vec<u32> = (0..5_000u32).filter(|r| r % 250 == 17).collect();
        let q_sparse = NearestK {
            filter: Some(sparse),
            ..q.clone()
        };
        let want_sparse = crate::vector::nearest_k(&col, &q_sparse).unwrap();
        let got_sparse = idx.search(&col, &q_sparse, 64).unwrap();
        assert_eq!(got_sparse, want_sparse, "sparse filter must be 1.000 exact");

        // Empty filter returns empty immediately (no full-graph BFS).
        let q_empty = NearestK {
            filter: Some(Vec::new()),
            ..q
        };
        assert!(idx.search(&col, &q_empty, 64).unwrap().is_empty());
    }

    #[test]
    fn cosine_exact_f64_rerank_and_extreme_scales() {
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

        // Extreme finite f32 scale vectors (1e-23 and 1e20) must not underflow/overflow inv_norm.
        let mut ext_data = Vec::new();
        ext_data.extend_from_slice(&[1e-23f32; 16]);
        ext_data.extend_from_slice(&[1e20f32; 16]);
        ext_data.extend_from_slice(&[0.0f32; 16]);
        let ext_col = VectorColumn::from_flat(16, ext_data).unwrap();
        let ext_idx = HnswIndex::build(
            &ext_col,
            HnswParams {
                metric: Metric::Cosine,
                ..params()
            },
        )
        .unwrap();
        let q_tiny = NearestK {
            vector_col: 0,
            query: vec![1e-23f32; 16],
            k: 3,
            metric: Metric::Cosine,
            filter: None,
        };
        let got_tiny = ext_idx.search(&ext_col, &q_tiny, 16).unwrap();
        let want_tiny = crate::vector::nearest_k(&ext_col, &q_tiny).unwrap();
        assert_eq!(got_tiny, want_tiny);
    }

    #[test]
    fn validation_and_edge_cases() {
        let col = gen_embeddings(200, 128, EMBED_SEED);
        let idx = HnswIndex::build(&col, params()).unwrap();
        let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();

        // Metric mismatch must error EVEN when k == 0!
        let q_bad_k0 = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 0,
            metric: Metric::Cosine,
            filter: None,
        };
        assert!(idx.search(&col, &q_bad_k0, 50).is_err());

        // k = usize::MAX must clamp cleanly without overflow or OOM.
        let q_huge = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: usize::MAX,
            metric: Metric::L2Squared,
            filter: None,
        };
        let all = idx.search(&col, &q_huge, usize::MAX).unwrap();
        assert_eq!(all.len(), 200);

        // Empty index validates metric before returning empty.
        let empty = VectorColumn::from_flat(128, Vec::new()).unwrap();
        let empty_idx = HnswIndex::build(&empty, params()).unwrap();
        assert!(empty_idx.search(&empty, &q_bad_k0, 16).is_err());
        assert!(empty_idx
            .search(
                &empty,
                &NearestK {
                    vector_col: 0,
                    query: query.clone(),
                    k: 5,
                    metric: Metric::L2Squared,
                    filter: None,
                },
                16,
            )
            .unwrap()
            .is_empty());

        // Column len and dim mismatches must error.
        let smaller = gen_embeddings(50, 128, EMBED_SEED);
        assert!(idx.search(&smaller, &q_huge, 16).is_err());
        let wrong_dim = gen_embeddings(200, 64, EMBED_SEED);
        assert!(idx
            .search(
                &wrong_dim,
                &NearestK {
                    vector_col: 0,
                    query: vec![0.1f32; 64],
                    k: 5,
                    metric: Metric::L2Squared,
                    filter: None,
                },
                16,
            )
            .is_err());

        // ef = 0 and ef < k must clamp cleanly and still return k rows.
        let got_ef0 = idx
            .search(
                &col,
                &NearestK {
                    vector_col: 0,
                    query: query.clone(),
                    k: 10,
                    metric: Metric::L2Squared,
                    filter: None,
                },
                0,
            )
            .unwrap();
        assert_eq!(got_ef0.len(), 10);

        // Unsorted + duplicate q.filter rows handled cleanly.
        let dup_filter = vec![15u32, 3, 15, 7, 3, 12, 7];
        let q_dup = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric: Metric::L2Squared,
            filter: Some(dup_filter),
        };
        assert_eq!(
            idx.search(&col, &q_dup, 16).unwrap(),
            crate::vector::nearest_k(&col, &q_dup).unwrap()
        );

        // Single-row (n = 1) and m clamping (m = 0, m = 2000).
        let one = gen_embeddings(1, 13, EMBED_SEED);
        for m in [0usize, 1, 2_000] {
            let one_idx = HnswIndex::build(
                &one,
                HnswParams {
                    m,
                    ef_construction: 10,
                    seed: 1,
                    metric: Metric::L2Squared,
                },
            )
            .unwrap();
            let q1 = NearestK {
                vector_col: 0,
                query: vec![0.25f32; 13],
                k: 5,
                metric: Metric::L2Squared,
                filter: None,
            };
            assert_eq!(
                one_idx.search(&one, &q1, 8).unwrap(),
                crate::vector::nearest_k(&one, &q1).unwrap()
            );
        }
    }

    #[test]
    fn scratch_reuse_large_small_large_no_stale_bits() {
        // Regression test for HIGH #1: reusing a public HnswSearchScratch across
        // large -> small -> large indices must clear all words above small's need_words.
        let large_col = gen_embeddings(2_000, 16, EMBED_SEED);
        let small_col = gen_embeddings(60, 16, EMBED_SEED ^ 1);
        let large_idx = HnswIndex::build(&large_col, params()).unwrap();
        let small_idx = HnswIndex::build(&small_col, params()).unwrap();
        let q = NearestK {
            vector_col: 0,
            query: vec![0.1f32; 16],
            k: 10,
            metric: Metric::L2Squared,
            filter: None,
        };
        let baseline = large_idx.search(&large_col, &q, 400).unwrap();

        let mut scratch = HnswSearchScratch::new(2_000);
        // 1. Touch many words on large index (triggering dirty_words * 8 >= visited_words.len()).
        let first = large_idx
            .search_with_scratch(&large_col, &q, 400, &mut scratch)
            .unwrap();
        assert_eq!(first, baseline);
        // 2. Reuse on tiny index (need_words = 1).
        let _ = small_idx
            .search_with_scratch(&small_col, &q, 60, &mut scratch)
            .unwrap();
        // 3. Reuse back on large index -> must be 100% bit-identical to fresh baseline!
        let second = large_idx
            .search_with_scratch(&large_col, &q, 400, &mut scratch)
            .unwrap();
        assert_eq!(
            second, baseline,
            "stale visited bits leaked after large->small->large scratch reuse"
        );
    }

    #[test]
    fn extreme_scale_and_zero_norm_cosine_with_pruning() {
        // Regression test for HIGH #2: n = 250 with m = 4 forces Algorithm 4 heuristic
        // AND back-edge pruning across 1e20, 1e-23, subnormal 1e-40, normal, and zero vectors!
        let dim = 13usize; // also exercises non-multiple-of-8 remainder loops!
        let mut data = Vec::with_capacity(250 * dim);
        let scales = [1.0f32, 1e20, 1e-23, 1e-40, 0.0];
        let mut rng = SplitMix64(0xE47E_5CA1);
        for i in 0..250 {
            let scale = scales[i % scales.len()];
            for d in 0..dim {
                let v = ((rng.next_u64() >> 40) as f32 / 16_777_216.0 * 2.0 - 1.0) * scale;
                data.push(if d == 0 && scale == 1e-40 { 1e-40 } else { v });
            }
        }
        let col = VectorColumn::from_flat(dim, data).unwrap();
        let idx = HnswIndex::build(
            &col,
            HnswParams {
                m: 4,
                ef_construction: 32,
                seed: 42,
                metric: Metric::Cosine,
            },
        )
        .unwrap();

        for query in [
            vec![0.0f32; dim],
            vec![1e-40f32; dim],
            vec![1e-23f32; dim],
            vec![1e20f32; dim],
            vec![0.5f32; dim],
        ] {
            let q = NearestK {
                vector_col: 0,
                query: query.clone(),
                k: 10,
                metric: Metric::Cosine,
                filter: None,
            };
            let ann = idx.search(&col, &q, 64).unwrap();
            assert_eq!(ann.len(), 10);
            for nb in &ann {
                assert!(nb.distance.is_finite(), "non-finite cosine distance");
                let d = distance(Metric::Cosine, col.row(nb.row as usize), &query);
                assert_eq!(d.to_bits(), nb.distance.to_bits());
            }
            if query.iter().all(|&x| x == 0.0) {
                assert!(ann.iter().all(|nb| nb.distance == 1.0));
            }
        }
    }

    #[test]
    fn non_multiple_of_8_dims_and_4x_bit_identity() {
        // Direct bit-identity of 4x batched vs 8-way scalar kernels across dims 1..=33.
        for dim in 1..=33usize {
            let col = gen_embeddings(5, dim, EMBED_SEED ^ dim as u64);
            let q = col.row(0);
            let ds = l2_sq_f32_4x(q, col.row(1), col.row(2), col.row(3), col.row(4));
            let dots = dot_f32_4x(q, col.row(1), col.row(2), col.row(3), col.row(4));
            for i in 0..4 {
                assert_eq!(
                    ds[i].to_bits(),
                    l2_sq_f32_unrolled8(col.row(i + 1), q).to_bits(),
                    "l2_sq_f32_4x mismatch at dim {dim} lane {i}"
                );
                assert_eq!(
                    dots[i].to_bits(),
                    dot_f32_unrolled8(col.row(i + 1), q).to_bits(),
                    "dot_f32_4x mismatch at dim {dim} lane {i}"
                );
            }
        }
        // Full HNSW build + search on non-multiple-of-8 dims (1, 7, 13) for both metrics.
        for dim in [1usize, 7, 13] {
            let col = gen_embeddings(300, dim, EMBED_SEED ^ (dim as u64 * 97));
            let qv = gen_embeddings(1, dim, EMBED_SEED ^ 0x1234).row(0).to_vec();
            for metric in [Metric::L2Squared, Metric::Cosine] {
                let idx = HnswIndex::build(
                    &col,
                    HnswParams {
                        m: 8,
                        ef_construction: 40,
                        seed: 99,
                        metric,
                    },
                )
                .unwrap();
                let q = NearestK {
                    vector_col: 0,
                    query: qv.clone(),
                    k: 10,
                    metric,
                    filter: None,
                };
                let ann = idx.search(&col, &q, 64).unwrap();
                assert_eq!(ann.len(), 10);
                for nb in &ann {
                    let d = distance(metric, col.row(nb.row as usize), &qv);
                    assert_eq!(d.to_bits(), nb.distance.to_bits());
                }
            }
        }
    }
}
