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

const LIMIT: u64 = 1 << 53;
const PACKED_BLOCK_LEN: usize = 256 * L1_TILE_LEN;

#[derive(Clone, Copy)]
struct Encoding {
    lower: u64,
    radix: u64,
}

// Check the integer domain while building the same Rul tile metadata the
// original two programs use. No extra column pass or threshold-specific index.
fn inspect(values: &[f64]) -> (ArenaZoneMap, Option<u64>) {
    let mut tile_bounds = Vec::with_capacity(values.len().div_ceil(L1_TILE_LEN));
    let mut eligible = true;
    let mut any_nan = false;
    let mut max = 0u64;
    for tile in values.chunks(L1_TILE_LEN) {
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for &x in tile {
            if x.is_nan() {
                any_nan = true;
                eligible = false;
            } else {
                eligible &= x.trunc() == x;
                if x < lo {
                    lo = x;
                }
                if x > hi {
                    hi = x;
                }
            }
        }
        eligible &= lo >= 0. && hi <= LIMIT as f64;
        max = max.max(hi as u64);
        tile_bounds.push((lo, hi));
    }
    let zm = if any_nan {
        ArenaZoneMap::from_tile_bounds(tile_bounds)
    } else {
        ArenaZoneMap::from_tile_bounds_no_nan(tile_bounds)
    };
    (zm, eligible.then_some(max))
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
        block_zones: Vec<ArenaZoneMap>,
    },
    Pair(Box<VerifiedHandle>, Box<VerifiedHandle>),
    Empty,
}

/// Prepared COUNT and SUM over amount > threshold. The immutable borrow
/// keeps both the integer proof and zone map tied to the original data.
pub struct AmountGt<'a> {
    values: &'a [f64],
    zones: ArenaZoneMap,
    plan: Plan,
}

impl<'a> AmountGt<'a> {
    pub fn prepare(values: &'a [f64], threshold: f64) -> Result<Self, String> {
        if values.len() > u32::MAX as usize {
            return Err("amount column exceeds Rul arena length".into());
        }
        let (zones, max) = inspect(values);
        let packed = max.and_then(|m| block_encoding(values.len(), m, threshold));
        let plan = if values.is_empty() {
            Plan::Empty
        } else if let Some((block_len, enc)) = packed {
            if block_len == values.len() {
                Plan::Packed(
                    Box::new(assemble_packed(values.len(), threshold, enc)?),
                    enc,
                )
            } else {
                let full_handle = Box::new(assemble_packed(block_len, threshold, enc)?);
                let rem = values.len() % block_len;
                let tail_handle = if rem > 0 {
                    Some(Box::new(assemble_packed(rem, threshold, enc)?))
                } else {
                    None
                };
                let block_zones = slice_block_zones(&zones, values.len(), block_len);
                Plan::BlockPacked {
                    block_len,
                    full_handle,
                    tail_handle,
                    enc,
                    block_zones,
                }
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
            Plan::Pair(count, sum)
        };
        Ok(Self {
            values,
            zones,
            plan,
        })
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
}
