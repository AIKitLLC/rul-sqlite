#![forbid(unsafe_code)]
//! Regression tests added from `scripts/alien_pit_rs.py` mutation testing
//! on `rulite-zonemap` (GitHub issue `#490`, Wave 2).
//!
//! Kills all non-equivalent surviving mutants in the `--kinds all --max 40
//! --seed 490` samples:
//! - `crates/zonemap/src/zonemap.rs` (`4` killed; `1` equivalent):
//!   - `#447` (`merge` L588): `nan_count.saturating_add` vs `saturating_sub`.
//!   - `#470` (`has_neg_zero` L639): `&` vs `|`.
//!   - `#475` (`has_pos_inf` L645): `!= 0` vs `!= 1`.
//!   - `#529` (`skips_le` L738): empty/all-NULL fast-return `true` vs `false`
//!     under `f64::INFINITY` and `f64::NAN`.
//!   - Equivalent: `#557` (`skips_eq` L760 `target > 0.0` vs `>= 0.0` inside
//!     non-NaN non-finite branch where `target` is strictly `±inf`).
//! - `crates/zonemap/src/tdigest.rs` (`4` killed; `14` equivalent/unreachable):
//!   - `#60` (`interval_fraction` L124): overflow-safe `* 0.5` vs `/ 0.5`.
//!   - `#78` (`log_series` L133): `term / i` vs `term * i` (`c=10`, `n=110`).
//!   - `#302` (`td_mass` L382): `prev_mass` for approximate centroid (`weight < 0`).
//!   - `#447` (`add_slice` L640): `total >= MAX_TOTAL_COUNT` vs `true`.
//!   - Equivalent/unreachable: `#214`, `#216`, `#245` (`fit_to_cap` fallback),
//!     `#234` (`r <= 1.0` unreachable at L317), `#253` (no weights in `[0, 1)`),
//!     `#269` (`interpolate(..., 1.0) == x`), `#342`, `#426` (`±inf` only),
//!     `#382`, `#529` (equal-value overwrite no-op), `#475`, `#484`, `#485`
//!     (`MAX_TOTAL_COUNT = 2^53 - 1` unreachable via private fields),
//!     `#572` (`q == 1.0` fast path matches `td_at_rank` returning `self.max`).

use rulite_zonemap::{Centroid, TDigest, ZoneMap};

/// Kills `zonemap.rs` `#447`, `#470`, `#475`, and `#529`.
#[test]
fn zonemap_merge_flags_and_empty_skips_le_invariants() {
    // #447: merge adds nan_count from both operands (never subtracts).
    let a = ZoneMap::from_f64(&[1.0, f64::NAN, 2.0]);
    let b = ZoneMap::from_f64(&[f64::NAN, 3.0, f64::NAN]);
    let merged = a.merge(&b);
    assert_eq!(merged.nan_count, 3);
    assert_eq!(merged.finite_count, 3);

    // #470: has_neg_zero must be false when no -0.0 was observed, true when present.
    assert!(!ZoneMap::from_f64(&[0.0, 1.0, -1.0]).has_neg_zero());
    assert!(!ZoneMap::empty().has_neg_zero());
    assert!(ZoneMap::from_f64(&[-0.0]).has_neg_zero());

    // #475: has_pos_inf must be false when no +inf was observed (0 != 1 would lie).
    assert!(!ZoneMap::from_f64(&[0.0, 1.0, f64::NEG_INFINITY]).has_pos_inf());
    assert!(!ZoneMap::empty().has_pos_inf());
    assert!(ZoneMap::from_f64(&[f64::INFINITY]).has_pos_inf());

    // #529: empty and all-NULL blocks must skip `v <= +inf` and `v <= NaN` (zero rows).
    let empty = ZoneMap::empty();
    assert!(empty.skips_le(f64::INFINITY));
    assert!(empty.skips_le(f64::NAN));
    let all_null = ZoneMap::from_f64_validity(&[1.0, 2.0], Some(&[0])).unwrap();
    assert!(all_null.skips_le(f64::INFINITY));
    assert!(all_null.skips_le(f64::NAN));
}

/// Kills `tdigest.rs` `#78` (`log_series`) and `#302` (`td_mass` after approx centroid).
#[test]
fn tdigest_log_series_centroids_and_approx_cdf_interpolation() {
    let left: Vec<f64> = (0..55).map(|i| i as f64).collect();
    let right: Vec<f64> = (55..110).map(|i| i as f64).collect();
    let td_left = TDigest::from_f64(&left, 10).unwrap();
    let td_right = TDigest::from_f64(&right, 10).unwrap();
    let merged = td_left.merge(&td_right).unwrap();

    // Independent Python reference for c=10, n=110 (r=11.0, single compress_into pass).
    // With `term * i` mutation (#78), centroid 3 shifts from (38.0, -45.0) to (38.5, -46.0).
    let expected = [
        Centroid {
            mean: 0.0,
            weight: 1.0,
        },
        Centroid {
            mean: 2.0,
            weight: -3.0,
        },
        Centroid {
            mean: 9.5,
            weight: -12.0,
        },
        Centroid {
            mean: 38.0,
            weight: -45.0,
        },
        Centroid {
            mean: 78.5,
            weight: -36.0,
        },
        Centroid {
            mean: 101.0,
            weight: -9.0,
        },
        Centroid {
            mean: 107.0,
            weight: -3.0,
        },
        Centroid {
            mean: 109.0,
            weight: 1.0,
        },
    ];
    assert_eq!(merged.centroids(), &expected);

    // #302: query midpoint between approx centroid #3 (38.0, -45.0) and #4 (78.5, -36.0).
    // Correct prev_mass uses half-weight mass (16 + 22.5 = 38.5), giving ~0.5340909,
    // whereas dropping `approx` uses `after` (16 + 45 = 61.0), giving ~0.6363636.
    let cdf_mid = merged.cdf(58.25).unwrap().unwrap();
    let expected_cdf = 0.534_090_909_090_909_1_f64;
    assert!(
        (cdf_mid - expected_cdf).abs() < 1e-12,
        "cdf(58.25)={cdf_mid} expected={expected_cdf}"
    );
}

/// Kills `tdigest.rs` `#60` (overflow-safe `interval_fraction` scaling when `b - a = +inf`).
#[test]
fn tdigest_cdf_overflow_safe_interval_fraction() {
    let lo_vals: Vec<f64> = (0..55)
        .map(|i| -0.75 * f64::MAX + (i as f64) * (1e-14 * f64::MAX))
        .collect();
    let hi_vals: Vec<f64> = (0..55)
        .map(|i| 0.75 * f64::MAX - (i as f64) * (1e-14 * f64::MAX))
        .collect();
    let td = TDigest::from_f64(&lo_vals, 10)
        .unwrap()
        .merge(&TDigest::from_f64(&hi_vals, 10).unwrap())
        .unwrap();

    // Span exceeds f64::MAX, so `b - a` overflows to +inf and triggers `* 0.5` scaling.
    // With mutated `x / 0.5` (#60), `0.25 * MAX` evaluates to `t = 7/6` and clamps to `1.0`
    // (collapsing with `0.50 * MAX`), and `-0.25 * MAX` clamps to `0.0` (collapsing with `-0.50 * MAX`).
    let c_neg_half = td.cdf(-0.50 * f64::MAX).unwrap().unwrap();
    let c_neg = td.cdf(-0.25 * f64::MAX).unwrap().unwrap();
    let c_zero = td.cdf(0.0).unwrap().unwrap();
    let c_pos = td.cdf(0.25 * f64::MAX).unwrap().unwrap();
    let c_pos_half = td.cdf(0.50 * f64::MAX).unwrap().unwrap();
    assert!(
        c_neg_half.is_finite()
            && c_neg.is_finite()
            && c_zero.is_finite()
            && c_pos.is_finite()
            && c_pos_half.is_finite()
    );
    assert!(
        c_neg_half < c_neg && c_neg < c_zero && c_zero < c_pos && c_pos < c_pos_half,
        "expected strict interior monotonicity across overflowed span: {c_neg_half}, {c_neg}, {c_zero}, {c_pos}, {c_pos_half}"
    );
    assert!(
        (c_zero - 0.5).abs() < 0.05,
        "expected symmetric midpoint CDF near 0.5, got {c_zero}"
    );
}

/// Kills `tdigest.rs` `#447` (`add_slice` must accept slices below `MAX_TOTAL_COUNT`).
#[test]
fn tdigest_add_slice_ingests_finite_and_infinite_values() {
    let mut td = TDigest::new(10).unwrap();
    td.add_slice(&[f64::NEG_INFINITY, 10.0, 20.0, 30.0, f64::INFINITY])
        .unwrap();
    assert_eq!(td.neg_inf_count(), 1);
    assert_eq!(td.pos_inf_count(), 1);
    assert_eq!(td.finite_count(), 3);
    assert_eq!(td.total_count(), 5);
    assert_eq!(td.min_finite(), Some(10.0));
    assert_eq!(td.max_finite(), Some(30.0));
    assert_eq!(td.quantile(0.5).unwrap(), Some(20.0));
    assert!(td.add_slice(&[f64::NAN]).is_err());
    assert_eq!(td.total_count(), 5);
}
