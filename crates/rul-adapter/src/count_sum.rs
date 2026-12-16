//! One scalar Rul output can encode two bounded integer aggregates exactly.
use super::{build_program, run_verified_scalar_zm, ArenaZoneMap, Pred, Query, VerifiedHandle};

const LIMIT: u64 = 1 << 53;

struct Encoding {
    lower: u64,
    radix: u64,
}

// Check the integer domain while building the same Rul tile metadata the
// original two programs use. No extra column pass or threshold-specific index.
fn inspect(values: &[f64]) -> (ArenaZoneMap, Option<u64>) {
    use rul::engine::L1_TILE_LEN;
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
    let radix = n * span + 1;
    // All selected terms and partial sums are nonnegative integers. This
    // bounds every possible reduction order, including all-pass tiles.
    (radix + span <= LIMIT / n).then_some(Encoding { lower, radix })
}

enum Plan {
    Packed(Box<VerifiedHandle>, Encoding),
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
        let packed = max.and_then(|m| encoding(values.len() as u64, m, threshold));
        let plan = if values.is_empty() {
            Plan::Empty
        } else if let Some(enc) = packed {
            let source = include_str!("../rul/count_sum_gt.rl")
                .replace("__N__", &values.len().to_string())
                .replace("__THRESHOLD__", &threshold.to_string())
                .replace(
                    "__OFFSET__",
                    &(enc.radix as i64 - enc.lower as i64).to_string(),
                );
            Plan::Packed(Box::new(VerifiedHandle::assemble(&source)?), enc)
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
        matches!(self.plan, Plan::Packed(..))
    }

    /// Like the frame API, return a zero sum for an empty match.
    pub fn execute(&self) -> (u64, f64) {
        let run = |handle| run_verified_scalar_zm(handle, &[self.values], &self.zones);
        match &self.plan {
            Plan::Packed(handle, enc) => {
                // The packing proof bounds every partial by 2^53 in all orders.
                let packed = handle
                    .execute_scalar_zm(&[self.values], &self.zones)
                    .expect("verified packed count+sum execution")
                    as u64;
                let count = packed / enc.radix;
                (count, (packed % enc.radix + count * enc.lower) as f64)
            }
            Plan::Pair(count, sum) => (run(count) as u64, run(sum)),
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
}
