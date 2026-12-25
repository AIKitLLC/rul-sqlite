//! rulite-kernels — glue compute kernels over raw slices.
//!
//! These are the parts of rul-sqlite that are NOT rul programs: rul's
//! columnar DAG has no group-by node and returns one scalar per
//! program, so group-by is orchestrated here in glue. Kernels operate
//! on plain slices only — this crate depends on nothing, not even the
//! column storage types.
//!
//! Exactness premise: sums here are integer-valued f64 (< 2^53), so
//! accumulation order (single-pass, chunked, parallel) never changes
//! the result. That is what makes the threaded variant below exact,
//! not approximate.

/// F4 approximate aggregates (HyperLogLog + t-digest-style quantile
/// sketch). Everything in this module is APPROXIMATE by design and
/// firewalled from the exact kernels below — see `approx` module docs.
pub mod approx;
/// Zero-lookahead point-in-time `ASOF JOIN` and fixed-point TCA kernels
/// (issue #357 — High-Speed Quant & Trading Primitives).
pub mod asof;
/// Fixed-point `i64`/`i128` OHLCV bar aggregation and drift-free rolling VWAP
/// (issue #357 Slice 2).
pub mod ohlcv;
/// Zero-allocation sliding-window in-memory SoA ring frames for live market data
/// (issue #357 Slice 2).
pub mod ring;
/// External disk-spilling HashAgg and Grace Hash Join kernels with explicit
/// `memory_limit_bytes` enforcement (issue #420).
#[cfg(not(target_arch = "wasm32"))]
pub mod spill;

pub use approx::{
    approx_count_distinct, approx_quantile, HyperLogLog, QuantileSketch, HLL_PRECISION,
    HLL_REGISTERS, HLL_STATE_BYTES, TDIGEST_MAX_CENTROIDS, TDIGEST_MAX_STATE_BYTES,
};
pub use asof::{
    asof_join_backward_by_key_sorted, asof_join_backward_interleaved, asof_join_backward_single,
    tca_half_tick_slippage, AsofError, AsofScratch, TcaTickSummary, ASOF_NO_MATCH,
};
pub use ohlcv::{aggregate_ohlcv_bars_into, rolling_vwap_fixed_window, OhlcvBar, OhlcvError};
pub use ring::{RingError, RingNeighbor, RingTick, TickRingFrame, VectorRingFrame};
#[cfg(not(target_arch = "wasm32"))]
pub use spill::{
    spill_group_by_i64_sum_count, spill_group_by_sum_count, spill_hash_join_pairs, SpillConfig,
    SpillError, TempSpillDir,
};

/// The group-by category column as u8 codes, built once by the caller
/// (outside timing). Group keys must be integer-valued in 0..16.
pub fn categories_u8(category: &[f64]) -> Vec<u8> {
    category.iter().map(|&v| v as u8).collect()
}

mod groups;

/// Single scan of 16 groups with fixed block boundaries.
pub fn group_by_single_pass(cat_u8: &[u8], amount: &[f64]) -> ([i64; 16], [f64; 16]) {
    groups::reduce(cat_u8, amount, 1)
}

/// Parallelism changes the scheduling of independent subtrees only.
pub fn group_by_parallel(cat_u8: &[u8], amount: &[f64], threads: usize) -> ([i64; 16], [f64; 16]) {
    groups::reduce(cat_u8, amount, threads.max(1))
}

/// Single scan of 16 groups directly over `i32` category keys in `0..16`,
/// matching [`group_by_single_pass`] bit-for-bit without allocating a `Vec<u8>`.
pub fn group_by_i32_single_pass(cat_i32: &[i32], amount: &[f64]) -> ([i64; 16], [f64; 16]) {
    groups::reduce_i32(cat_i32, amount, 1)
}

/// Parallel 16-group reduction directly over `i32` category keys in `0..16`,
/// matching [`group_by_parallel`] bit-for-bit.
pub fn group_by_i32_parallel(
    cat_i32: &[i32],
    amount: &[f64],
    threads: usize,
) -> ([i64; 16], [f64; 16]) {
    groups::reduce_i32(cat_i32, amount, threads.max(1))
}

// ---------------------------------------------------------------------------
// Phase 1 kernels (glue — rul's columnar DAG has no distinct, no
// multi-column group-by, and returns one scalar per program).
// ---------------------------------------------------------------------------

/// Canonical bit key for exact distinct/grouping: `-0.0` and `0.0`
/// share a key (SQLite treats them as the same value for DISTINCT /
/// GROUP BY); every other value keys by its exact bits, so distinct
/// counting is exact, never approximate.
pub(crate) fn canon_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Exact COUNT DISTINCT over one column (hash-set; O(n) expected).
/// Matches SQLite `COUNT(DISTINCT col)` on the integer-valued data
/// this engine stores (no NULLs in a column; SQLite would ignore
/// NULLs, and NaN — which SQLite stores as NULL — does not occur).
pub fn count_distinct(col: &[f64]) -> i64 {
    let mut seen = std::collections::HashSet::with_capacity(col.len());
    for &v in col {
        seen.insert(canon_bits(v));
    }
    seen.len() as i64
}

/// All aggregates over one filtered selection, computed in ONE pass —
/// the glue counterpart of the rul multi-filter programs. SQLite
/// semantics: `count` is 0 on an empty selection; `sum`, `min`,
/// `max` (and therefore `avg`) are NULL — `None` here — on empty.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AggSet {
    pub count: i64,
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl AggSet {
    pub fn avg(&self) -> Option<f64> {
        if self.count == 0 {
            None
        } else {
            Some(self.sum / self.count as f64)
        }
    }
}

/// One predicate over one column, evaluated directly on f64 (exact
/// IEEE semantics, matching SQLite comparisons on REAL values).
#[derive(Clone, Copy, Debug)]
pub struct PredSpec<'a> {
    pub col: &'a [f64],
    pub cmp: fn(f64, f64) -> bool,
    pub thr: f64,
}

pub fn cmp_gt(v: f64, t: f64) -> bool {
    v > t
}
pub fn cmp_lt(v: f64, t: f64) -> bool {
    v < t
}
pub fn cmp_eq(v: f64, t: f64) -> bool {
    v == t
}
pub fn cmp_ge(v: f64, t: f64) -> bool {
    v >= t
}
pub fn cmp_le(v: f64, t: f64) -> bool {
    v <= t
}

/// Multi-predicate AND filter feeding COUNT/SUM/MIN/MAX/AVG in a
/// single pass over the value column. All predicate columns and the
/// value column must have the same length.
pub fn filter_agg_multi(preds: &[PredSpec], value: &[f64]) -> AggSet {
    let mut out = AggSet {
        count: 0,
        sum: 0.0,
        min: None,
        max: None,
    };
    for (i, &v) in value.iter().enumerate() {
        if preds.iter().all(|p| (p.cmp)(p.col[i], p.thr)) {
            out.count += 1;
            out.sum += v;
            out.min = Some(out.min.map_or(v, |m: f64| m.min(v)));
            out.max = Some(out.max.map_or(v, |m: f64| m.max(v)));
        }
    }
    out
}

/// F2 composition helper: the row indices selected by a
/// multi-predicate AND filter, ascending — the selection half of
/// [`filter_agg_multi`], exposed so a selection can feed OTHER
/// frame shapes (NearestK filter-then-search is the first
/// consumer: distances are computed only over these rows). This is
/// the predicate/pruning selection path F2 composes with; an F5
/// zone-map-pruned scan that produces the same selection set
/// composes identically, because the search consumes row ids, not
/// the mechanism that produced them.
pub fn select_indices(preds: &[PredSpec], n: usize) -> Vec<u32> {
    let mut out = Vec::new();
    for i in 0..n {
        if preds.iter().all(|p| (p.cmp)(p.col[i], p.thr)) {
            out.push(i as u32);
        }
    }
    out
}

/// MIN/MAX over a whole column; `None` on empty (SQLite NULL).
pub fn min_max(col: &[f64]) -> Option<(f64, f64)> {
    let mut it = col.iter();
    let &first = it.next()?;
    let mut mn = first;
    let mut mx = first;
    for &v in it {
        if v < mn {
            mn = v;
        }
        if v > mx {
            mx = v;
        }
    }
    Some((mn, mx))
}

/// AVG over a whole column; `None` on empty (SQLite NULL). Sum is
/// accumulated in row order in one pass; on integer-valued data
/// (< 2^53) this is bit-exact vs SQLite.
pub fn avg(col: &[f64]) -> Option<f64> {
    if col.is_empty() {
        return None;
    }
    Some(col.iter().sum::<f64>() / col.len() as f64)
}

/// Multi-column GROUP BY in one pass: keys are the tuples of the
/// `key_cols` values at each row; returns (key, count, sum of value)
/// sorted ascending by key tuple — the order SQLite's
/// `GROUP BY k1, k2 ... ORDER BY k1, k2` produces on this data.
pub fn group_by_multi(key_cols: &[&[f64]], value: &[f64]) -> Vec<(Vec<f64>, i64, f64)> {
    let mut map: std::collections::HashMap<Vec<u64>, (Vec<f64>, i64, f64)> =
        std::collections::HashMap::new();
    for (i, &v) in value.iter().enumerate() {
        let bits: Vec<u64> = key_cols.iter().map(|c| canon_bits(c[i])).collect();
        let entry = map
            .entry(bits)
            .or_insert_with(|| (key_cols.iter().map(|c| c[i]).collect(), 0, 0.0));
        entry.1 += 1;
        entry.2 += v;
    }
    let mut rows: Vec<(Vec<f64>, i64, f64)> = map.into_values().collect();
    rows.sort_by(|a, b| {
        a.0.iter()
            .zip(b.0.iter())
            .fold(std::cmp::Ordering::Equal, |ord, (&x, &y)| {
                ord.then_with(|| {
                    let cx = if x == 0.0 { 0.0 } else { x };
                    let cy = if y == 0.0 { 0.0 } else { y };
                    cx.total_cmp(&cy)
                })
            })
    });
    rows
}

// ---------------------------------------------------------------------------
// L1 kernels — aggregates over dictionary CODE columns. Codes are
// plain f64 columns, so these are the same single-pass shapes as the
// numeric kernels; only the membership test / key type is text-aware
// (via the code set / code key). String decoding happens once, in
// the caller, never per row.
// ---------------------------------------------------------------------------

/// IN filter feeding COUNT/SUM/MIN/MAX/AVG in one pass: rows whose
/// code is in `code_set` are selected. An empty set selects nothing
/// (SQLite `IN ()` is never true). Same [`AggSet`] NULL semantics
/// as [`filter_agg_multi`].
pub fn filter_agg_in(
    code_col: &[f64],
    code_set: &std::collections::HashSet<u32>,
    value: &[f64],
) -> AggSet {
    let mut out = AggSet {
        count: 0,
        sum: 0.0,
        min: None,
        max: None,
    };
    if code_set.is_empty() {
        return out;
    }
    for (i, &v) in value.iter().enumerate() {
        if code_set.contains(&(code_col[i] as u32)) {
            out.count += 1;
            out.sum += v;
            out.min = Some(out.min.map_or(v, |m: f64| m.min(v)));
            out.max = Some(out.max.map_or(v, |m: f64| m.max(v)));
        }
    }
    out
}

/// GROUP BY over a code column in one pass: returns
/// (code, count, sum of value) sorted ascending by code. The caller
/// decodes codes to strings and applies SQLite's string ordering —
/// code order is dictionary (first-appearance) order, not sort order.
pub fn group_by_codes(code_col: &[f64], value: &[f64]) -> Vec<(u32, i64, f64)> {
    let mut map: std::collections::HashMap<u32, (i64, f64)> = std::collections::HashMap::new();
    for (i, &v) in value.iter().enumerate() {
        let e = map.entry(code_col[i] as u32).or_insert((0, 0.0));
        e.0 += 1;
        e.1 += v;
    }
    let mut rows: Vec<(u32, i64, f64)> = map.into_iter().map(|(c, (n, s))| (c, n, s)).collect();
    rows.sort_by_key(|r| r.0);
    rows
}

// ---------------------------------------------------------------------------
// L2 kernels — inner equi-join via hash join (glue; rul's DAG has no
// join node — roadmap L2). Reference shape: rul's own `cas.rs`
// `exec_hash_join_sum_i64` (build a hash table on one side's keys,
// probe with the other side) — generalised here from "sum one i64
// column" to "emit the joined row-index pairs", so the existing
// frame aggregates run over gathered columns afterwards.
// ---------------------------------------------------------------------------

/// Joined row-index pairs of an inner equi-join: `left[i]` and
/// `right[i]` are row indices into the left and right tables whose
/// key values are equal. Pairs are emitted in probe-side row order;
/// the matches for one probe row appear in build-side row order.
/// (Aggregate results never depend on pair order — sums are
/// integer-valued f64 < 2^53, exact in any order — and the multiset
/// of pairs is exactly SQLite's inner-join cross product per key.)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JoinPairs {
    pub left: Vec<u32>,
    pub right: Vec<u32>,
    /// True when the hash table was built on the LEFT key column
    /// (the left side was the smaller one); the probe side is the
    /// other one. Informational — the pairs are the same either way.
    pub build_on_left: bool,
}

impl JoinPairs {
    pub fn len(&self) -> usize {
        self.left.len()
    }

    pub fn is_empty(&self) -> bool {
        self.left.is_empty()
    }
}

/// splitmix64 finaliser as a `BuildHasher` for u64 keys: the keys
/// here are canonical f64 bit patterns (small integers dominate),
/// whose low bits are a terrible hash for a power-of-two table —
/// the finaliser's avalanche is what makes the probing uniform.
/// (Same mixing constant family as rul cas.rs's multiplicative hash.)
pub(crate) struct CanonBuildHasher;

pub(crate) struct CanonHasher(u64);

impl std::hash::Hasher for CanonHasher {
    fn finish(&self) -> u64 {
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x0100_0000_0000_01B3);
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

impl std::hash::BuildHasher for CanonBuildHasher {
    type Hasher = CanonHasher;
    fn build_hasher(&self) -> CanonHasher {
        CanonHasher(0)
    }
}

/// Inner equi-join on one key column pair: build a hash table
/// (key → build-side row indices, in row order) on the SMALLER
/// side's key column, probe with the larger side, emit the joined
/// row-index pairs. Keys compare by canonical bits, so `-0.0` joins
/// `0.0` exactly as in SQLite; NaN never occurs in stored columns
/// (SQLite stores NaN as NULL, and NULL never joins). Rows whose key
/// has no match on the other side are dropped — inner-join
/// semantics. Duplicate keys on both sides produce the full cross
/// product for that key, exactly as SQLite does.
pub fn hash_join_pairs(left_keys: &[f64], right_keys: &[f64]) -> JoinPairs {
    let build_on_left = left_keys.len() <= right_keys.len();
    let (build_keys, probe_keys) = if build_on_left {
        (left_keys, right_keys)
    } else {
        (right_keys, left_keys)
    };
    let mut table: std::collections::HashMap<u64, Vec<u32>, CanonBuildHasher> =
        std::collections::HashMap::with_hasher(CanonBuildHasher);
    table.reserve(build_keys.len());
    for (row, &k) in build_keys.iter().enumerate() {
        table.entry(canon_bits(k)).or_default().push(row as u32);
    }
    let mut out = JoinPairs {
        left: Vec::new(),
        right: Vec::new(),
        build_on_left,
    };
    for (probe_row, &k) in probe_keys.iter().enumerate() {
        if let Some(build_rows) = table.get(&canon_bits(k)) {
            for &build_row in build_rows {
                if build_on_left {
                    out.left.push(build_row);
                    out.right.push(probe_row as u32);
                } else {
                    out.left.push(probe_row as u32);
                    out.right.push(build_row);
                }
            }
        }
    }
    out
}

/// Gather one column through row indices: `out[i] = col[indices[i]]`.
/// The roadmap's join→aggregate bridge: gather the columns a frame
/// aggregate needs, then run the usual kernels over the result.
pub fn gather_f64(indices: &[u32], col: &[f64]) -> Vec<f64> {
    indices.iter().map(|&i| col[i as usize]).collect()
}

/// The full [`AggSet`] (count/sum/min/max, avg via `AggSet::avg`)
/// over the rows of `value` selected by `indices` — one pass over
/// the index list, no gathered column materialised. Same SQLite
/// NULL semantics as [`filter_agg_multi`]: empty selection →
/// count 0, sum/min/max `None`.
pub fn agg_over_indices(indices: &[u32], value: &[f64]) -> AggSet {
    let mut out = AggSet {
        count: 0,
        sum: 0.0,
        min: None,
        max: None,
    };
    for &i in indices {
        let v = value[i as usize];
        out.count += 1;
        out.sum += v;
        out.min = Some(out.min.map_or(v, |m: f64| m.min(v)));
        out.max = Some(out.max.map_or(v, |m: f64| m.max(v)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: usize) -> (Vec<u8>, Vec<f64>) {
        // deterministic pseudo-data, integer-valued amounts
        let cat: Vec<u8> = (0..n).map(|i| ((i * 7 + 3) % 16) as u8).collect();
        let amt: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        (cat, amt)
    }

    fn brute_force(cat_u8: &[u8], amount: &[f64]) -> ([i64; 16], [f64; 16]) {
        let mut counts = [0i64; 16];
        let mut sums = [0f64; 16];
        for g in 0..16usize {
            for i in 0..amount.len() {
                if cat_u8[i] as usize == g {
                    counts[g] += 1;
                    sums[g] += amount[i];
                }
            }
        }
        (counts, sums)
    }

    #[test]
    fn single_pass_matches_brute_force() {
        let (cat, amt) = sample(10_001);
        assert_eq!(group_by_single_pass(&cat, &amt), brute_force(&cat, &amt));
    }

    #[test]
    fn parallel_matches_single_pass_for_ragged_chunks() {
        let (cat, amt) = sample(10_001); // not divisible by any thread count below
        let want = group_by_single_pass(&cat, &amt);
        for threads in [1, 2, 3, 4, 7, 16] {
            assert_eq!(
                group_by_parallel(&cat, &amt, threads),
                want,
                "threads={threads}"
            );
        }
    }

    #[test]
    fn count_distinct_exact() {
        assert_eq!(count_distinct(&[]), 0);
        assert_eq!(count_distinct(&[7.0, 7.0, 7.0]), 1);
        let col: Vec<f64> = (0..10_000).map(|i| (i % 16) as f64).collect();
        assert_eq!(count_distinct(&col), 16);
        let amt: Vec<f64> = (0..10_000)
            .map(|i| ((i * 37) % 10_000 + 1) as f64)
            .collect();
        assert_eq!(count_distinct(&amt), 10_000);
        // -0.0 and 0.0 are one distinct value, as in SQLite
        assert_eq!(count_distinct(&[-0.0, 0.0, 1.0]), 2);
    }

    #[test]
    fn filter_agg_multi_matches_brute_force() {
        let n = 5_000;
        let cat: Vec<f64> = (0..n).map(|i| ((i * 7 + 3) % 16) as f64).collect();
        let amt: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        let id: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let preds = [
            PredSpec {
                col: &amt,
                cmp: cmp_gt,
                thr: 5000.0,
            },
            PredSpec {
                col: &cat,
                cmp: cmp_eq,
                thr: 7.0,
            },
            PredSpec {
                col: &id,
                cmp: cmp_ge,
                thr: 1000.0,
            },
            PredSpec {
                col: &id,
                cmp: cmp_lt,
                thr: 4000.0,
            },
        ];
        let got = filter_agg_multi(&preds, &amt);
        // brute-force reference
        let sel: Vec<f64> = (0..n)
            .filter(|&i| amt[i] > 5000.0 && cat[i] == 7.0 && id[i] >= 1000.0 && id[i] < 4000.0)
            .map(|i| amt[i])
            .collect();
        assert_eq!(got.count, sel.len() as i64);
        assert_eq!(got.sum, sel.iter().sum::<f64>());
        assert_eq!(got.min, sel.iter().copied().reduce(f64::min));
        assert_eq!(got.max, sel.iter().copied().reduce(f64::max));
        assert_eq!(
            got.avg(),
            if sel.is_empty() {
                None
            } else {
                Some(got.sum / sel.len() as f64)
            }
        );
        // empty selection → SQLite NULL semantics
        let none = filter_agg_multi(
            &[PredSpec {
                col: &amt,
                cmp: cmp_gt,
                thr: 99_999.0,
            }],
            &amt,
        );
        assert_eq!(
            none,
            AggSet {
                count: 0,
                sum: 0.0,
                min: None,
                max: None
            }
        );
        assert_eq!(none.avg(), None);
    }

    #[test]
    fn min_max_and_avg_edges() {
        assert_eq!(min_max(&[]), None);
        assert_eq!(avg(&[]), None);
        assert_eq!(min_max(&[3.0, -1.5, 9.0, 9.0]), Some((-1.5, 9.0)));
        assert_eq!(avg(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
    }

    #[test]
    fn group_by_multi_matches_brute_force() {
        let n = 4_096;
        let cat: Vec<f64> = (0..n).map(|i| ((i * 7 + 3) % 16) as f64).collect();
        let bucket: Vec<f64> = (0..n)
            .map(|i| (((i * 13) % 10_000) / 1000) as f64)
            .collect();
        let amt: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        let got = group_by_multi(&[&cat, &bucket], &amt);
        // brute-force reference, sorted by (cat, bucket)
        let mut want: Vec<(Vec<f64>, i64, f64)> = Vec::new();
        for c in 0..16 {
            for b in 0..10 {
                let sel: Vec<f64> = (0..n)
                    .filter(|&i| cat[i] == c as f64 && bucket[i] == b as f64)
                    .map(|i| amt[i])
                    .collect();
                if !sel.is_empty() {
                    want.push((vec![c as f64, b as f64], sel.len() as i64, sel.iter().sum()));
                }
            }
        }
        assert_eq!(got, want);
        // single-column multi group-by degenerates to the classic shape
        let one = group_by_multi(&[&cat], &amt);
        assert_eq!(one.len(), 16);
        assert_eq!(one.iter().map(|r| r.1).sum::<i64>(), n as i64);
    }

    #[test]
    fn filter_agg_in_and_group_by_codes_match_brute_force() {
        let n = 5_000;
        // duplicate-heavy codes over 7 distinct values
        let codes: Vec<f64> = (0..n).map(|i| ((i * 11 + 5) % 7) as f64).collect();
        let amt: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        let set: std::collections::HashSet<u32> = [1u32, 4, 6].into_iter().collect();
        let got = filter_agg_in(&codes, &set, &amt);
        let sel: Vec<f64> = (0..n)
            .filter(|&i| set.contains(&(codes[i] as u32)))
            .map(|i| amt[i])
            .collect();
        assert_eq!(got.count, sel.len() as i64);
        assert_eq!(got.sum, sel.iter().sum::<f64>());
        assert_eq!(got.min, sel.iter().copied().reduce(f64::min));
        assert_eq!(got.max, sel.iter().copied().reduce(f64::max));
        // empty set selects nothing; a set of absent codes too
        let none = filter_agg_in(&codes, &std::collections::HashSet::new(), &amt);
        assert_eq!(
            none,
            AggSet {
                count: 0,
                sum: 0.0,
                min: None,
                max: None
            }
        );
        let absent = filter_agg_in(&codes, &[99u32].into_iter().collect(), &amt);
        assert_eq!(absent.count, 0);
        // group-by over codes
        let groups = group_by_codes(&codes, &amt);
        assert_eq!(groups.len(), 7);
        assert_eq!(groups.iter().map(|g| g.1).sum::<i64>(), n as i64);
        for (code, cnt, sum) in &groups {
            let s: Vec<f64> = (0..n)
                .filter(|&i| codes[i] == *code as f64)
                .map(|i| amt[i])
                .collect();
            assert_eq!(*cnt, s.len() as i64);
            assert_eq!(*sum, s.iter().sum::<f64>());
        }
        // sorted ascending by code
        assert!(groups.windows(2).all(|w| w[0].0 < w[1].0));
    }

    fn brute_join(left: &[f64], right: &[f64]) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for (l, &lk) in left.iter().enumerate() {
            for (r, &rk) in right.iter().enumerate() {
                if canon_bits(lk) == canon_bits(rk) {
                    out.push((l as u32, r as u32));
                }
            }
        }
        out.sort_unstable();
        out
    }

    #[test]
    fn hash_join_matches_brute_force_multiset() {
        // duplicate keys on BOTH sides, keys present on one side only
        let left: Vec<f64> = (0..2_000).map(|i| ((i * 7 + 3) % 29) as f64).collect();
        let right: Vec<f64> = (0..1_500).map(|i| ((i * 11 + 5) % 31) as f64).collect();
        let pairs = hash_join_pairs(&left, &right);
        assert!(
            !pairs.build_on_left,
            "smaller side (right) must be the build side"
        );
        let mut got: Vec<(u32, u32)> = pairs
            .left
            .iter()
            .copied()
            .zip(pairs.right.iter().copied())
            .collect();
        got.sort_unstable();
        assert_eq!(got, brute_join(&left, &right));
        assert!(
            pairs.len() > left.len(),
            "fan-out: duplicates on both sides multiply"
        );
        // swapped argument order: same multiset, transposed; build side flips
        let swapped = hash_join_pairs(&right, &left);
        assert!(swapped.build_on_left);
        let mut got2: Vec<(u32, u32)> = swapped
            .left
            .iter()
            .copied()
            .zip(swapped.right.iter().copied())
            .collect();
        got2.sort_unstable();
        let mut want2: Vec<(u32, u32)> = brute_join(&left, &right)
            .iter()
            .map(|&(l, r)| (r, l))
            .collect();
        want2.sort_unstable();
        assert_eq!(got2, want2);
        // -0.0 joins 0.0 (canonical bits), as in SQLite
        let z = hash_join_pairs(&[-0.0, 1.0], &[0.0]);
        assert_eq!((z.left.clone(), z.right.clone()), (vec![0], vec![0]));
    }

    #[test]
    fn hash_join_empty_and_no_match_edges() {
        assert!(hash_join_pairs(&[], &[1.0, 2.0]).is_empty());
        assert!(hash_join_pairs(&[1.0], &[]).is_empty());
        assert!(hash_join_pairs(&[], &[]).is_empty());
        // disjoint key sets → no pairs, both directions
        assert!(hash_join_pairs(&[1.0, 2.0], &[3.0, 4.0]).is_empty());
        assert!(hash_join_pairs(&[3.0, 4.0], &[1.0, 2.0]).is_empty());
        // single matching key, heavy duplication on both sides: 3×4 cross product
        let p = hash_join_pairs(&[7.0, 7.0, 7.0], &[7.0, 7.0, 7.0, 7.0]);
        assert_eq!(p.len(), 12);
    }

    #[test]
    fn gather_and_agg_over_indices_match_selection() {
        let col: Vec<f64> = (0..1_000).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        let pairs = hash_join_pairs(
            &(0..1_000)
                .map(|i| ((i * 7) % 29) as f64)
                .collect::<Vec<_>>(),
            &(0..700).map(|i| ((i * 11) % 31) as f64).collect::<Vec<_>>(),
        );
        let gathered = gather_f64(&pairs.left, &col);
        let agg = agg_over_indices(&pairs.left, &col);
        assert_eq!(agg.count, gathered.len() as i64);
        assert_eq!(agg.sum, gathered.iter().sum::<f64>());
        assert_eq!(agg.min, gathered.iter().copied().reduce(f64::min));
        assert_eq!(agg.max, gathered.iter().copied().reduce(f64::max));
        // empty selection → SQLite NULL semantics
        let none = agg_over_indices(&[], &col);
        assert_eq!(
            none,
            AggSet {
                count: 0,
                sum: 0.0,
                min: None,
                max: None
            }
        );
        assert_eq!(none.avg(), None);
        assert!(gather_f64(&[], &col).is_empty());
    }

    #[test]
    fn categories_u8_roundtrip() {
        let f: Vec<f64> = (0..16).map(|i| i as f64).collect();
        assert_eq!(categories_u8(&f), (0..16u8).collect::<Vec<_>>());
    }

    #[test]
    fn group_by_multi_handles_nan_and_canonical_zero_tiebreak() {
        let k0 = [
            2.0,
            -0.0,
            1.0,
            f64::NAN,
            0.0,
            f64::NEG_INFINITY,
            f64::INFINITY,
            2.0,
        ];
        let k1 = [1.0, 2.0, 0.0, 5.0, 1.0, 0.0, 0.0, 1.0];
        let vals = [10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0];
        let rows = group_by_multi(&[&k0, &k1], &vals);
        assert_eq!(rows.len(), 7);
        let total_cnt: i64 = rows.iter().map(|r| r.1).sum();
        assert_eq!(total_cnt, vals.len() as i64);
        let total_sum: f64 = rows.iter().map(|r| r.2).sum();
        assert_eq!(total_sum, vals.iter().sum::<f64>());
        // Secondary key tie-break treats -0.0 and +0.0 as equal: (0.0, 1.0) sorts before (-0.0, 2.0).
        let zero_rows: Vec<_> = rows.iter().filter(|r| r.0[0] == 0.0).collect();
        assert_eq!(zero_rows.len(), 2);
        assert_eq!(zero_rows[0].0[1], 1.0);
        assert_eq!(zero_rows[1].0[1], 2.0);
        // Raw key bit preservation: first key seen for (-0.0, 2.0) keeps -0.0.
        assert_eq!(zero_rows[1].0[0].to_bits(), (-0.0_f64).to_bits());
        // Single-column NaN fallback path used by Engine::group_by_multi also succeeds.
        let single = group_by_multi(&[&k0], &vals);
        assert_eq!(single.len(), 6);
        assert_eq!(single.iter().filter(|r| r.0[0].is_nan()).count(), 1);
    }
}
