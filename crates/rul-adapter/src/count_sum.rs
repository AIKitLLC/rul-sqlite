//! One scalar Rul output can encode two bounded integer aggregates exactly.
//!
//! For datasets larger than a single packed block (e.g. 10M–100M rows) or when
//! running across multiple cores, the column is partitioned into tile-aligned
//! blocks (`L1_TILE_LEN` multiples). Each block runs a pre-verified packed Rul
//! program in one pass, unpacks exact `(count, sum)` in `u64`/`u128`, and sums
//! block partials without floating-point drift.
use super::{
    build_program, run_verified_scalar_zm, tree, ArenaZoneMap, Pred, Query, VerifiedHandle,
};
use rul::engine::L1_TILE_LEN;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const LIMIT: u64 = 1 << 53;
const LIMIT_F64: f64 = LIMIT as f64;
const PACKED_BLOCK_LEN: usize = 256 * L1_TILE_LEN;
const AUTO_PAR_MIN_ROWS: usize = 4_000_000;

#[derive(Clone, Copy)]
struct Encoding {
    lower: u64,
    radix: u64,
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
struct BlockInspect {
    bounds: Vec<(f64, f64)>,
    any_nan: bool,
    eligible: bool,
    max_val: u64,
}

/// Exact fallback tile inspection for any tile containing `-0.0`, negative,
/// fractional, subnormal, non-finite, or `> 2^53` values.
///
/// Accumulates `err += (x - x.trunc()).abs()` strictly in `f64`:
/// - finite integers yield exact `+0.0`,
/// - any non-integer (incl. subnormals) adds a strictly positive exact residual
///   (non-negative monotonic `f64` sum cannot cancel or underflow back to `0.0`),
/// - any `NaN` or `±inf` (`inf - inf = NaN`) poisons `err` to `NaN` (`!= 0.0`).
#[inline(never)]
fn inspect_tile_fallback(tile: &[f64]) -> ((f64, f64), bool, bool, u64) {
    let mut lo = [f64::INFINITY; 4];
    let mut hi = [f64::NEG_INFINITY; 4];
    let mut err = [0.0f64; 4];
    let (chunks, rem) = tile.as_chunks::<4>();
    for c in chunks {
        for j in 0..4 {
            let x = c[j];
            if x < lo[j] {
                lo[j] = x;
            }
            if x > hi[j] {
                hi[j] = x;
            }
            err[j] += (x - x.trunc()).abs();
        }
    }
    let mut lo_v = lo[0];
    let mut hi_v = hi[0];
    let mut err_v = err[0];
    for j in 1..4 {
        if lo[j] < lo_v {
            lo_v = lo[j];
        }
        if hi[j] > hi_v {
            hi_v = hi[j];
        }
        err_v += err[j];
    }
    for &x in rem {
        if x < lo_v {
            lo_v = x;
        }
        if x > hi_v {
            hi_v = x;
        }
        err_v += (x - x.trunc()).abs();
    }
    let tile_bad = err_v != 0.0;
    let has_nan = if tile_bad {
        tile.iter().any(|x| x.is_nan())
    } else {
        false
    };
    let eligible = !tile_bad && lo_v >= 0.0 && hi_v <= LIMIT_F64;
    let tile_max = if eligible && hi_v >= 0.0 {
        hi_v as u64
    } else {
        0
    };
    ((lo_v, hi_v), has_nan, eligible, tile_max)
}

/// Fast branchless tile inspection returning `((min, max), has_nan, eligible, tile_max)`.
///
/// For non-negative integers in `[0, 2^53]` (excluding `-0.0`), the saturating
/// round-trip `((x as u64) as f64).to_bits() ^ x.to_bits()` is identically `0`.
/// Any `NaN`, `±inf`, negative value, `-0.0`, fractional value, or subnormal
/// produces a non-zero XOR bit; values `> 2^53` fail `hi_v <= LIMIT`. On any
/// such tile we fall back to [`inspect_tile_fallback`] on the L1-resident tile.
#[inline]
fn inspect_tile(tile: &[f64]) -> ((f64, f64), bool, bool, u64) {
    if tile.is_empty() {
        return ((f64::INFINITY, f64::NEG_INFINITY), false, true, 0);
    }
    let mut lo = [u64::MAX; 4];
    let mut hi = [0u64; 4];
    let mut bad = [0u64; 4];
    let (chunks, rem) = tile.as_chunks::<4>();
    for c in chunks {
        for j in 0..4 {
            let x = c[j];
            let u = x as u64;
            let xf = u as f64;
            if u < lo[j] {
                lo[j] = u;
            }
            if u > hi[j] {
                hi[j] = u;
            }
            bad[j] |= xf.to_bits() ^ x.to_bits();
        }
    }
    let mut lo_v = lo[0];
    let mut hi_v = hi[0];
    let mut bad_v = bad[0];
    for j in 1..4 {
        if lo[j] < lo_v {
            lo_v = lo[j];
        }
        if hi[j] > hi_v {
            hi_v = hi[j];
        }
        bad_v |= bad[j];
    }
    for &x in rem {
        let u = x as u64;
        let xf = u as f64;
        if u < lo_v {
            lo_v = u;
        }
        if u > hi_v {
            hi_v = u;
        }
        bad_v |= xf.to_bits() ^ x.to_bits();
    }
    if bad_v == 0 && hi_v <= LIMIT {
        return ((lo_v as f64, hi_v as f64), false, true, hi_v);
    }
    inspect_tile_fallback(tile)
}

#[cfg(not(target_arch = "wasm32"))]
fn inspect_block(slice: &[f64]) -> BlockInspect {
    let mut bounds = Vec::with_capacity(slice.len().div_ceil(L1_TILE_LEN));
    let mut any_nan = false;
    let mut eligible = true;
    let mut max_val = 0u64;
    for tile in slice.chunks(L1_TILE_LEN) {
        let (b, t_nan, t_elig, t_max) = inspect_tile(tile);
        bounds.push(b);
        any_nan |= t_nan;
        eligible &= t_elig;
        max_val = max_val.max(t_max);
    }
    BlockInspect {
        bounds,
        any_nan,
        eligible,
        max_val,
    }
}

fn auto_prepare_workers(n: usize) -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    if n >= AUTO_PAR_MIN_ROWS {
        return std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1);
    }
    let _ = n;
    1
}

// Check the integer domain while building the same Rul tile metadata the
// original two programs use. No extra column pass or threshold-specific index.
#[cfg(test)]
fn inspect(values: &[f64]) -> (ArenaZoneMap, Option<u64>) {
    let (zones, max, _) = inspect_workers(values, 1);
    (zones, max)
}

fn inspect_workers(
    values: &[f64],
    workers: usize,
) -> (ArenaZoneMap, Option<u64>, Option<Vec<BlockInspect>>) {
    let num_tiles = values.len().div_ceil(L1_TILE_LEN);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let num_blocks = values.len().div_ceil(PACKED_BLOCK_LEN);
        let w = workers.max(1).min(num_blocks);
        if w > 1 && num_blocks > 1 {
            let next = AtomicUsize::new(0);
            let worker_chunks: Vec<Vec<(usize, BlockInspect)>> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(w - 1);
                for _ in 1..w {
                    handles.push(scope.spawn(|| {
                        let mut local = Vec::with_capacity(num_blocks / w + 4);
                        loop {
                            let b = next.fetch_add(1, Ordering::Relaxed);
                            if b >= num_blocks {
                                break;
                            }
                            let lo = b * PACKED_BLOCK_LEN;
                            let hi = (lo + PACKED_BLOCK_LEN).min(values.len());
                            local.push((b, inspect_block(&values[lo..hi])));
                        }
                        local
                    }));
                }
                let mut main_local = Vec::with_capacity(num_blocks / w + 4);
                loop {
                    let b = next.fetch_add(1, Ordering::Relaxed);
                    if b >= num_blocks {
                        break;
                    }
                    let lo = b * PACKED_BLOCK_LEN;
                    let hi = (lo + PACKED_BLOCK_LEN).min(values.len());
                    main_local.push((b, inspect_block(&values[lo..hi])));
                }
                let mut all = Vec::with_capacity(w);
                all.push(main_local);
                for h in handles {
                    all.push(h.join().unwrap());
                }
                all
            });
            let mut ordered: Vec<Option<BlockInspect>> = (0..num_blocks).map(|_| None).collect();
            for chunk in worker_chunks {
                for (b, bs) in chunk {
                    ordered[b] = Some(bs);
                }
            }
            let mut tile_bounds = Vec::with_capacity(num_tiles);
            let mut any_nan = false;
            let mut eligible = true;
            let mut max_val = 0u64;
            let mut blocks = Vec::with_capacity(num_blocks);
            for slot in ordered {
                let bs = slot.expect("every inspect block evaluated");
                any_nan |= bs.any_nan;
                eligible &= bs.eligible;
                max_val = max_val.max(bs.max_val);
                tile_bounds.extend_from_slice(&bs.bounds);
                blocks.push(bs);
            }
            let zm = if any_nan {
                ArenaZoneMap::from_tile_bounds(tile_bounds)
            } else {
                ArenaZoneMap::from_tile_bounds_no_nan(tile_bounds)
            };
            return (zm, eligible.then_some(max_val), Some(blocks));
        }
    }
    let _ = workers;
    let mut tile_bounds = Vec::with_capacity(num_tiles);
    let mut eligible = true;
    let mut any_nan = false;
    let mut max = 0u64;
    for tile in values.chunks(L1_TILE_LEN) {
        let (b, t_nan, t_elig, t_max) = inspect_tile(tile);
        any_nan |= t_nan;
        eligible &= t_elig;
        max = max.max(t_max);
        tile_bounds.push(b);
    }
    let zm = if any_nan {
        ArenaZoneMap::from_tile_bounds(tile_bounds)
    } else {
        ArenaZoneMap::from_tile_bounds_no_nan(tile_bounds)
    };
    (zm, eligible.then_some(max), None)
}

fn encoding(n: u64, max: u64, threshold: f64) -> Option<Encoding> {
    if n == 0 || !threshold.is_finite() || max > LIMIT / n {
        return None;
    }
    // Cap at max even for the no-match case. A negative threshold includes zero.
    let lower = if threshold < 0.0 {
        0
    } else {
        (threshold as u64).saturating_add(1).min(max)
    };
    let span = max - lower;
    let radix = n.checked_mul(span)?.checked_add(1)?;
    // All selected terms and partial sums are nonnegative integers. This
    // bounds every possible reduction order, including all-pass tiles.
    (radix.checked_add(span)? <= LIMIT / n).then_some(Encoding { lower, radix })
}

/// Choose a tile-aligned block length and per-block encoding when the total
/// column sum is guaranteed exact in `f64` (`max <= LIMIT / total_n`).
///
/// For `total_n <= L1_TILE_LEN`, we never subdivide below `L1_TILE_LEN`, so
/// exact boundary tests at `n = L1_TILE_LEN` retain identical packability.
fn block_encoding(total_n: usize, max: u64, threshold: f64) -> Option<(usize, Encoding)> {
    let n_u64 = total_n as u64;
    if total_n == 0 || !threshold.is_finite() || max > LIMIT / n_u64 {
        return None;
    }
    if total_n <= PACKED_BLOCK_LEN {
        if let Some(enc) = encoding(n_u64, max, threshold) {
            return Some((total_n, enc));
        }
    }
    let mut block_len = PACKED_BLOCK_LEN;
    while block_len >= L1_TILE_LEN {
        if block_len < total_n {
            if let Some(enc) = encoding(block_len as u64, max, threshold) {
                return Some((block_len, enc));
            }
        }
        block_len /= 2;
    }
    None
}

fn assemble_packed(len: usize, threshold: f64, enc: Encoding) -> Result<VerifiedHandle, String> {
    let source = include_str!("../rul/count_sum_gt.rl")
        .replace("__N__", &len.to_string())
        .replace("__THRESHOLD__", &threshold.to_string())
        .replace(
            "__OFFSET__",
            &(enc.radix as i64 - enc.lower as i64).to_string(),
        );
    VerifiedHandle::assemble(&source)
}

fn slice_block_zones(zones: &ArenaZoneMap, total_n: usize, block_len: usize) -> Vec<ArenaZoneMap> {
    let tiles_per_block = block_len / L1_TILE_LEN;
    let num_blocks = total_n.div_ceil(block_len);
    let mut out = Vec::with_capacity(num_blocks);
    for b in 0..num_blocks {
        let tile_lo = b * tiles_per_block;
        let tile_hi = (tile_lo + tiles_per_block).min(zones.tile_bounds.len());
        let bounds = zones.tile_bounds[tile_lo..tile_hi].to_vec();
        let any_nan = (tile_lo..tile_hi).any(|t| zones.tile_has_nan(t));
        let local = if any_nan {
            ArenaZoneMap::from_tile_bounds(bounds)
        } else {
            ArenaZoneMap::from_tile_bounds_no_nan(bounds)
        };
        out.push(local);
    }
    out
}

enum Plan {
    Packed(Box<VerifiedHandle>, Encoding),
    BlockPacked {
        block_len: usize,
        full_handle: Box<VerifiedHandle>,
        tail_handle: Option<Box<VerifiedHandle>>,
        enc: Encoding,
        block_zones: Arc<Vec<ArenaZoneMap>>,
    },
    Pair(Box<VerifiedHandle>, Box<VerifiedHandle>),
    Empty,
}

fn plan_from_stats(
    values: &[f64],
    zones: &ArenaZoneMap,
    max_int: Option<u64>,
    threshold: f64,
    pre_blocks: Option<Vec<BlockInspect>>,
    reusable_block_zones: Option<(usize, &Arc<Vec<ArenaZoneMap>>)>,
) -> Result<Plan, String> {
    let packed = max_int.and_then(|m| block_encoding(values.len(), m, threshold));
    if values.is_empty() {
        Ok(Plan::Empty)
    } else if let Some((block_len, enc)) = packed {
        if block_len == values.len() {
            Ok(Plan::Packed(
                Box::new(assemble_packed(values.len(), threshold, enc)?),
                enc,
            ))
        } else {
            let full_handle = Box::new(assemble_packed(block_len, threshold, enc)?);
            let rem = values.len() % block_len;
            let tail_handle = if rem > 0 {
                Some(Box::new(assemble_packed(rem, threshold, enc)?))
            } else {
                None
            };
            let block_zones = if let Some((prev_len, prev_zones)) = reusable_block_zones {
                if prev_len == block_len {
                    Arc::clone(prev_zones)
                } else {
                    Arc::new(slice_block_zones(zones, values.len(), block_len))
                }
            } else if block_len == PACKED_BLOCK_LEN {
                if let Some(blocks) = pre_blocks {
                    Arc::new(
                        blocks
                            .into_iter()
                            .map(|bs| {
                                debug_assert!(!bs.any_nan);
                                ArenaZoneMap::from_tile_bounds_no_nan(bs.bounds)
                            })
                            .collect(),
                    )
                } else {
                    Arc::new(slice_block_zones(zones, values.len(), block_len))
                }
            } else {
                Arc::new(slice_block_zones(zones, values.len(), block_len))
            };
            Ok(Plan::BlockPacked {
                block_len,
                full_handle,
                tail_handle,
                enc,
                block_zones,
            })
        }
    } else {
        let q = |count| Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: threshold,
            count,
        };
        let count = Box::new(VerifiedHandle::prepare(
            build_program(values.len(), &q(true), false).1.unwrap(),
        )?);
        let sum = Box::new(VerifiedHandle::prepare(
            build_program(values.len(), &q(false), false).0.unwrap(),
        )?);
        Ok(Plan::Pair(count, sum))
    }
}

/// Prepared COUNT and SUM over amount > threshold. The immutable borrow
/// keeps both the integer proof and zone map tied to the original data.
pub struct AmountGt<'a> {
    values: &'a [f64],
    zones: Arc<ArenaZoneMap>,
    max_int: Option<u64>,
    plan: Plan,
}

impl<'a> AmountGt<'a> {
    /// Prepare COUNT and SUM over `values > threshold`.
    ///
    /// For large columns (`values.len() >= 4_000_000` on native targets), tile
    /// inspection automatically parallelizes across available CPU cores while
    /// preserving identical zone maps and exactness proofs.
    pub fn prepare(values: &'a [f64], threshold: f64) -> Result<Self, String> {
        Self::prepare_workers(values, threshold, auto_prepare_workers(values.len()))
    }

    /// Prepare COUNT and SUM over `values > threshold` using `workers` threads
    /// (clamped to `>= 1`) for the column inspection pass.
    pub fn prepare_workers(
        values: &'a [f64],
        threshold: f64,
        workers: usize,
    ) -> Result<Self, String> {
        if values.len() > u32::MAX as usize {
            return Err("amount column exceeds Rul arena length".into());
        }
        let (zones, max_int, pre_blocks) = inspect_workers(values, workers.max(1));
        let plan = plan_from_stats(values, &zones, max_int, threshold, pre_blocks, None)?;
        Ok(Self {
            values,
            zones: Arc::new(zones),
            max_int,
            plan,
        })
    }

    /// Re-prepare for a new `threshold` without re-scanning `self.values`.
    ///
    /// Reuses the cached tile zone map, exact non-negative integer domain
    /// proof, and (when block size matches) sliced per-block zone maps.
    pub fn with_threshold(&self, threshold: f64) -> Result<Self, String> {
        let reusable_block_zones = match &self.plan {
            Plan::BlockPacked {
                block_len,
                block_zones,
                ..
            } => Some((*block_len, block_zones)),
            _ => None,
        };
        let plan = plan_from_stats(
            self.values,
            &self.zones,
            self.max_int,
            threshold,
            None,
            reusable_block_zones,
        )?;
        Ok(Self {
            values: self.values,
            zones: Arc::clone(&self.zones),
            max_int: self.max_int,
            plan,
        })
    }

    /// Maximum integer value proved across the column when all elements are
    /// finite non-negative integers `<= 2^53`; `None` otherwise.
    pub fn max_int(&self) -> Option<u64> {
        self.max_int
    }

    pub fn is_packed(&self) -> bool {
        matches!(self.plan, Plan::Packed(..) | Plan::BlockPacked { .. })
    }

    /// Like the frame API, return a zero sum for an empty match.
    pub fn execute(&self) -> (u64, f64) {
        self.execute_workers(1)
    }

    /// Execute with `workers` threads (clamped to `>= 1`).
    ///
    /// Integer block packing makes `(count, sum)` accumulation associative and
    /// commutative, so results are bit-identical across every worker count.
    pub fn execute_workers(&self, workers: usize) -> (u64, f64) {
        let workers = workers.max(1);
        match &self.plan {
            Plan::Packed(handle, enc) => {
                // The packing proof bounds every partial by 2^53 in all orders.
                let packed = handle
                    .execute_scalar_zm(&[self.values], &self.zones)
                    .expect("verified packed count+sum execution")
                    as u64;
                let count = packed / enc.radix;
                let sum = (packed % enc.radix) as u128 + (count as u128) * (enc.lower as u128);
                (count, sum as f64)
            }
            Plan::BlockPacked {
                block_len,
                full_handle,
                tail_handle,
                enc,
                block_zones,
            } => {
                let block_len = *block_len;
                let enc = *enc;
                let num_blocks = block_zones.len();
                let eval_block = |b: usize| -> (u64, u128) {
                    let lo = b * block_len;
                    let hi = (lo + block_len).min(self.values.len());
                    let slice = &self.values[lo..hi];
                    let handle = if slice.len() == block_len {
                        full_handle.as_ref()
                    } else {
                        tail_handle
                            .as_deref()
                            .expect("tail handle prepared when n % block_len != 0")
                    };
                    let packed = handle
                        .execute_scalar_zm(&[slice], &block_zones[b])
                        .expect("verified block-packed count+sum execution")
                        as u64;
                    let count = packed / enc.radix;
                    let sum = (packed % enc.radix) as u128 + (count as u128) * (enc.lower as u128);
                    (count, sum)
                };

                #[cfg(not(target_arch = "wasm32"))]
                if workers > 1 && num_blocks > 1 {
                    let w = workers.min(num_blocks);
                    let next = AtomicUsize::new(0);
                    let (total_count, total_sum) = std::thread::scope(|scope| {
                        let mut handles = Vec::with_capacity(w - 1);
                        for _ in 1..w {
                            handles.push(scope.spawn(|| {
                                let mut c = 0u64;
                                let mut s = 0u128;
                                loop {
                                    let b = next.fetch_add(1, Ordering::Relaxed);
                                    if b >= num_blocks {
                                        break;
                                    }
                                    let (bc, bs) = eval_block(b);
                                    c += bc;
                                    s += bs;
                                }
                                (c, s)
                            }));
                        }
                        let mut c = 0u64;
                        let mut s = 0u128;
                        loop {
                            let b = next.fetch_add(1, Ordering::Relaxed);
                            if b >= num_blocks {
                                break;
                            }
                            let (bc, bs) = eval_block(b);
                            c += bc;
                            s += bs;
                        }
                        for h in handles {
                            let (wc, ws) = h.join().unwrap();
                            c += wc;
                            s += ws;
                        }
                        (c, s)
                    });
                    return (total_count, total_sum as f64);
                }

                let mut total_count = 0u64;
                let mut total_sum = 0u128;
                for b in 0..num_blocks {
                    let (bc, bs) = eval_block(b);
                    total_count += bc;
                    total_sum += bs;
                }
                (total_count, total_sum as f64)
            }
            Plan::Pair(count, sum) => {
                let run = |handle: &VerifiedHandle| {
                    if workers > 1 {
                        if let Some(res) = tree::sum_verified(
                            &handle.inner,
                            &[self.values],
                            Some(&self.zones),
                            workers,
                        ) {
                            return res.expect("fixed Rul reduction");
                        }
                    }
                    run_verified_scalar_zm(handle, &[self.values], &self.zones)
                };
                (run(count) as u64, run(sum))
            }
            Plan::Empty => (0, 0.),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(v: &[f64], t: f64) {
        let want = v
            .iter()
            .filter(|&&x| x > t)
            .fold((0, 0.), |(n, s), &x| (n + 1, s + x));
        let plan = AmountGt::prepare(v, t).unwrap();
        assert_eq!(plan.zones.tile_bounds, crate::build_zone_map(v).tile_bounds);
        assert_eq!(plan.execute(), want, "len={} threshold={t}", v.len());
    }

    #[test]
    fn packed_integer_edges() {
        for n in [0, 1, 7, 8, 9, 1023, 1024, 1025, 3075] {
            let v: Vec<_> = (0..n)
                .map(|i| match i / 1024 {
                    1 => 10000.,
                    2 => 0.,
                    _ => ((i * 37) % 10001) as f64,
                })
                .collect();
            for t in [-1., -0., 0.5, 1., 8000.9, 9900., 9999., 10000., 1e20] {
                check(&v, t);
            }
        }
        check(&[LIMIT as f64], LIMIT as f64 - 1.);
        check(&[0., 1., 2.], -1.);
        check(&[1.; 2049], 0.);
        check(&[10000.; 2049], 9999.);
    }

    #[test]
    fn packed_bounds_and_tile_tails() {
        // Adjacent spans at the exactness boundary, including a carry
        // if the radix were chosen one too small.
        let n = 1024;
        let span = (LIMIT / n - 1) / (n + 1);
        for (top, packed) in [(span, true), (span + 1, false)] {
            let values = vec![top as f64; n as usize];
            let p = AmountGt::prepare(&values, -1.).unwrap();
            assert_eq!(p.is_packed(), packed);
            check(&values, -1.);
        }
        for tail in 0..8 {
            let values: Vec<_> = (0..2048 + tail)
                .map(|i| ((i * 104729) % 10001) as f64)
                .collect();
            for threshold in [-0.5, 0., 5000., 9900., 10000.] {
                assert!(AmountGt::prepare(&values, threshold).unwrap().is_packed());
                check(&values, threshold);
            }
        }
    }

    #[test]
    fn unsafe_bounds_fall_back() {
        for v in [
            vec![0., 1.25, 2.],
            vec![-1., 2.],
            vec![LIMIT as f64, 1.],
            vec![1e10; 1024],
        ] {
            assert!(!AmountGt::prepare(&v, 0.).unwrap().is_packed());
            check(&v, 0.);
        }
        assert!(inspect(&[f64::NAN]).1.is_none());
        assert!(inspect(&[f64::INFINITY]).1.is_none());
        assert!(encoding(1, 1, f64::NAN).is_none());
    }

    #[test]
    fn block_packed_multi_block_and_parallel_exactness() {
        // Exercise multiple full PACKED_BLOCK_LEN blocks + non-tile-aligned tail.
        let n = PACKED_BLOCK_LEN * 2 + 12_345;
        let values: Vec<f64> = (0..n).map(|i| ((i * 104729) % 10_000 + 1) as f64).collect();
        for threshold in [-1.0, 0.0, 5000.0, 9900.0, 9999.0, 10_000.0] {
            let plan = AmountGt::prepare(&values, threshold).unwrap();
            assert!(
                plan.is_packed(),
                "expected block-packed plan for n={n}, threshold={threshold}"
            );
            let (want_cnt, want_sum) = values
                .iter()
                .filter(|&&x| x > threshold)
                .fold((0u64, 0u128), |(c, s), &x| (c + 1, s + x as u128));
            for w in [1, 2, 4, 8] {
                let (got_cnt, got_sum) = plan.execute_workers(w);
                assert_eq!(got_cnt, want_cnt, "w={w} threshold={threshold}");
                assert_eq!(
                    got_sum.to_bits(),
                    (want_sum as f64).to_bits(),
                    "w={w} threshold={threshold}"
                );
            }
        }
        // Verify 10M and 100M scale encodings succeed via block partitioning
        // while keeping total_sum <= 2^53 guaranteed.
        assert!(block_encoding(10_000_000, 10_000, 9900.0).is_some());
        assert!(block_encoding(100_000_000, 10_000, 9900.0).is_some());
        assert!(block_encoding(100_000_000, 10_000, 0.0).is_some());
        // Overflow guard: max * total_n > 2^53 must STILL return None.
        assert!(block_encoding(100_000_000, 100_000_000, 0.0).is_none());
    }

    #[test]
    fn parallel_prepare_and_with_threshold_match_single_thread_bit_exact() {
        let n = PACKED_BLOCK_LEN * 2 + 12_345;
        let values: Vec<f64> = (0..n).map(|i| ((i * 104729) % 10_000 + 1) as f64).collect();
        let base = AmountGt::prepare_workers(&values, 9900.0, 1).unwrap();
        let (want_cnt, want_sum) = base.execute();
        for pw in [0, 1, 2, 4, 8, 10] {
            let p = AmountGt::prepare_workers(&values, 9900.0, pw).unwrap();
            assert_eq!(p.max_int(), base.max_int(), "pw={pw}");
            assert_eq!(p.zones.tile_bounds, base.zones.tile_bounds, "pw={pw}");
            assert_eq!(p.is_packed(), base.is_packed(), "pw={pw}");
            for ew in [1, 2, 4, 8, 10] {
                let (c, s) = p.execute_workers(ew);
                assert_eq!(c, want_cnt, "pw={pw} ew={ew}");
                assert_eq!(s.to_bits(), want_sum.to_bits(), "pw={pw} ew={ew}");
            }
        }
        // Retargeting skips rescan and shares zones + matching block_zones via Arc.
        let base_zones_ptr = Arc::as_ptr(&base.zones);
        let base_bz_ptr = match &base.plan {
            Plan::BlockPacked { block_zones, .. } => Some(Arc::as_ptr(block_zones)),
            _ => None,
        }
        .expect("expected BlockPacked");
        for thr in [
            -1.0,
            -0.0,
            0.5,
            5000.0,
            9999.0,
            10_000.0,
            f64::NAN,
            f64::INFINITY,
        ] {
            let retargeted = base.with_threshold(thr).unwrap();
            assert_eq!(Arc::as_ptr(&retargeted.zones), base_zones_ptr);
            assert_eq!(retargeted.max_int(), base.max_int());
            if let Plan::BlockPacked {
                block_zones,
                block_len,
                ..
            } = &retargeted.plan
            {
                if *block_len == PACKED_BLOCK_LEN {
                    assert_eq!(Arc::as_ptr(block_zones), base_bz_ptr);
                }
            }
            let fresh = AmountGt::prepare_workers(&values, thr, 1).unwrap();
            assert_eq!(retargeted.is_packed(), fresh.is_packed(), "thr={thr}");
            let (rc, rs) = retargeted.execute_workers(4);
            let (fc, fs) = fresh.execute_workers(1);
            assert_eq!(rc, fc, "thr={thr}");
            assert_eq!(rs.to_bits(), fs.to_bits(), "thr={thr}");
        }
        // Retargeting from a fallback (non-finite threshold) back to packed works cleanly.
        let pair = base.with_threshold(f64::NAN).unwrap();
        assert!(!pair.is_packed());
        let repacked = pair.with_threshold(9900.0).unwrap();
        assert!(repacked.is_packed());
        assert_eq!(repacked.execute_workers(4), (want_cnt, want_sum));

        // Parallel prepare on ineligible data (NaN / Inf / negative / subnormal / > LIMIT).
        let mut dirty = values.clone();
        dirty[PACKED_BLOCK_LEN + 7] = f64::NAN;
        dirty[PACKED_BLOCK_LEN * 2 + 5] = f64::from_bits(1);
        dirty[3] = -0.0;
        let d1 = AmountGt::prepare_workers(&dirty, 5000.0, 1).unwrap();
        let d4 = AmountGt::prepare_workers(&dirty, 5000.0, 4).unwrap();
        assert_eq!(d1.max_int(), None);
        assert_eq!(d4.max_int(), None);
        assert_eq!(d1.zones, d4.zones);
        assert_eq!(d1.execute_workers(1), d4.execute_workers(4));
    }

    #[test]
    fn inspect_tile_special_values() {
        assert_eq!(
            inspect_tile(&[f64::NAN; 17]),
            ((f64::INFINITY, f64::NEG_INFINITY), true, false, 0)
        );
        let neg_nan = f64::from_bits(0xfff8_0000_0000_0001);
        let ((lo, hi), nan, elig, mx) = inspect_tile(&[neg_nan, 3.0, 1.0, 5.0]);
        assert_eq!((lo, hi, nan, elig, mx), (1.0, 5.0, true, false, 0));
        let ((lo, hi), nan, elig, mx) = inspect_tile(&[-0.0; 10]);
        assert!(lo == 0.0 && hi == 0.0 && !nan && elig && mx == 0);
        let ((lo, hi), nan, elig, mx) = inspect_tile(&[0.0, LIMIT_F64]);
        assert_eq!(
            (lo, hi, nan, elig, mx),
            (0.0, LIMIT_F64, false, true, LIMIT)
        );
        let (_, nan, elig, _) = inspect_tile(&[LIMIT_F64 + 2.0]);
        assert!(!nan && !elig);
        let (_, nan, elig, _) = inspect_tile(&[f64::from_bits(1)]);
        assert!(!nan && !elig);
        let (_, nan, elig, _) = inspect_tile(&[f64::INFINITY]);
        assert!(!nan && !elig);
        let (_, nan, elig, _) = inspect_tile(&[f64::NEG_INFINITY]);
        assert!(!nan && !elig);
        let (_, nan, elig, _) = inspect_tile(&[-1.0, 2.0]);
        assert!(!nan && !elig);
        let (_, nan, elig, _) = inspect_tile(&[f64::MAX]);
        assert!(!nan && !elig);
    }
}
