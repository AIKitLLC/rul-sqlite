#![forbid(unsafe_code)]

//! Non-tautological survivor-killing tests for `crates/stats/src/moments.rs`
//! (Wave 3 Rust PITest harness, `--kinds all --seed 501 --max 35`).

use rulite_stats::{shift_origin, Moments, StatsError};

#[test]
fn sterbenz_origin_accepts_unit_cluster() {
    // Kills #6 (`sterbenz_bounds` L57: `x0 == 0.0 -> x0 == 1.0`).
    let unit = [1.0, 1.0 + 1.0 / 512.0, 1.0 - 1.0 / 512.0];
    assert_eq!(shift_origin(&unit), 1.0);
    let m = Moments::from_f64(&unit).unwrap();
    assert_eq!(m.count, 3);
    assert!((m.mean - 1.0).abs() <= 1e-15);
    assert!((m.m2 - 2.0 / (512.0 * 512.0)).abs() <= 1e-18);
}

#[test]
fn empty_and_validate_invariants_reject_forged_zero_count() {
    // Kills #190, #191 (`is_empty`), #202 (`validate`), #236, #237 (`validate_or_empty`).
    let empty = Moments::empty();
    let single = Moments::from_f64(&[1.0]).unwrap();
    assert!(empty.is_empty());
    assert!(!single.is_empty());
    assert_eq!(empty.validate(), Err(StatsError::Empty));
    assert_eq!(single.validate(), Ok(()));

    let bad_m2 = Moments {
        count: 0,
        mean: 0.0,
        m2: 1.0,
        m3: 0.0,
        m4: 0.0,
    };
    let bad_m3 = Moments {
        count: 0,
        mean: 0.0,
        m2: 0.0,
        m3: 1.0,
        m4: 0.0,
    };
    let bad_m4 = Moments {
        count: 0,
        mean: 0.0,
        m2: 0.0,
        m3: 0.0,
        m4: 1.0,
    };
    let bad_neg_zero = Moments {
        count: 0,
        mean: -0.0,
        m2: 0.0,
        m3: 0.0,
        m4: 0.0,
    };
    for bad in [bad_m2, bad_m3, bad_m4, bad_neg_zero] {
        assert_eq!(bad.validate(), Err(StatsError::InvalidAccumulator));
        assert_eq!(bad.merge(&empty), Err(StatsError::InvalidAccumulator));
        assert_eq!(empty.merge(&bad), Err(StatsError::InvalidAccumulator));
    }
}

#[test]
fn sample_variance_and_excess_kurtosis_against_closed_form() {
    // Kills #339 (`variance_with_ddof`: `count - ddof -> count + ddof`)
    // and #372 (`excess_kurtosis`: `- 3.0 -> + 3.0`).
    // Previously `parity_100k.rs` only compared two `Moments` outputs to each other.
    let pair = Moments::from_f64(&[1.0, 3.0]).unwrap();
    assert_eq!(pair.variance().unwrap(), 1.0);
    assert_eq!(pair.sample_variance().unwrap(), 2.0);
    assert_eq!(pair.variance_with_ddof(1).unwrap(), 2.0);

    // Symmetric Bernoulli [-1, 1, -1, 1]: mean=0, M2=4, M4=4 -> g2 = 4*4/16 - 3 = -2.
    let bern = Moments::from_f64(&[-1.0, 1.0, -1.0, 1.0]).unwrap();
    assert_eq!(bern.m2, 4.0);
    assert_eq!(bern.m4, 4.0);
    assert_eq!(bern.excess_kurtosis().unwrap(), -2.0);

    // Distinct asymmetric distribution [0, 0, 0, 4]: mean=1, M2=12, M4=84 -> g2 = 4*84/144 - 3 = -2/3.
    let asym = Moments::from_f64(&[0.0, 0.0, 0.0, 4.0]).unwrap();
    assert!((asym.sample_variance().unwrap() - 4.0).abs() <= 1e-15);
    assert!((asym.excess_kurtosis().unwrap() - (-2.0 / 3.0)).abs() <= 1e-15);
}

#[test]
fn merge_prefers_heavier_accumulator_mean_branch() {
    // Kills #272 (`merge` L589: `self.count >= other.count -> true`).
    // When self is tiny (count=1, mean=0.0) and other dominates (count=2^52, mean=1.0),
    // anchoring at other.mean avoids rounding delta*(nb/n) to 1.0 - 2^-53.
    let small = Moments {
        count: 1,
        mean: 0.0,
        m2: 0.0,
        m3: 0.0,
        m4: 0.0,
    };
    let big = Moments {
        count: 1_000_000_000_000,
        mean: 1.0,
        m2: 0.0,
        m3: 0.0,
        m4: 0.0,
    };
    let got = small.merge(&big).unwrap();
    let expected = big.merge(&small).unwrap();
    assert_eq!(got.count, expected.count);
    assert_eq!(
        got.mean.to_bits(),
        expected.mean.to_bits(),
        "small.merge(big) should match big.merge(small) bit-for-bit"
    );
}
