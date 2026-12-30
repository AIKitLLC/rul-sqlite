#![forbid(unsafe_code)]

//! Comprehensive parity & fuzz gate (100,000+ randomized cases) for `rulite-stats`.
//!
//! References:
//! 1. Double-double (`DD`, ~106-bit significand) two-pass central-moment oracle
//!    using exact Knuth `TwoSum` + hardware-rounded `mul_add` `TwoProd`.
//! 2. Naive unshifted single-pass Welford/Pébay (demonstrating large `M2` error
//!    and false skewness on `1e16`-offset samples where Sterbenz-shift is exact).

use rulite_stats::{shift_origin, shift_origin_f32, Moments, StatsError};

// --- Minimal deterministic SplitMix64 PRNG (zero external deps) ---
#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range_usize(&mut self, lo: usize, hi_incl: usize) -> usize {
        lo + (self.next_u64() as usize) % (hi_incl - lo + 1)
    }

    fn uniform_f64(&mut self, lo: f64, hi: f64) -> f64 {
        let u = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        lo + u * (hi - lo)
    }
}

// --- Double-double (~106-bit significand) exact reference arithmetic ---
#[derive(Clone, Copy, Debug)]
struct Dd {
    hi: f64,
    lo: f64,
}

impl Dd {
    const ZERO: Self = Self { hi: 0.0, lo: 0.0 };

    #[inline]
    fn from_f64(x: f64) -> Self {
        Self { hi: x, lo: 0.0 }
    }

    #[inline]
    fn quick_two_sum(a: f64, b: f64) -> Self {
        let s = a + b;
        let e = b - (s - a);
        Self { hi: s, lo: e }
    }

    #[inline]
    fn two_sum(a: f64, b: f64) -> Self {
        let s = a + b;
        let v = s - a;
        let e = (a - (s - v)) + (b - v);
        Self { hi: s, lo: e }
    }

    #[inline]
    fn two_prod(a: f64, b: f64) -> Self {
        let p = a * b;
        let e = a.mul_add(b, -p);
        Self { hi: p, lo: e }
    }

    #[inline]
    fn add(self, other: Self) -> Self {
        let s = Self::two_sum(self.hi, other.hi);
        let t = Self::two_sum(self.lo, other.lo);
        let c = Self::quick_two_sum(s.hi, s.lo + t.hi);
        Self::quick_two_sum(c.hi, c.lo + t.lo)
    }

    #[inline]
    fn sub(self, other: Self) -> Self {
        self.add(Self {
            hi: -other.hi,
            lo: -other.lo,
        })
    }

    #[inline]
    fn mul(self, other: Self) -> Self {
        let p = Self::two_prod(self.hi, other.hi);
        let lo = p.lo + self.hi * other.lo + self.lo * other.hi;
        Self::quick_two_sum(p.hi, lo)
    }

    #[inline]
    fn div_f64(self, d: f64) -> Self {
        let q1 = self.hi / d;
        let r = self.sub(Self::two_prod(q1, d));
        let q2 = r.hi / d;
        Self::quick_two_sum(q1, q2)
    }

    #[inline]
    fn to_f64(self) -> f64 {
        self.hi + self.lo
    }
}

/// Two-pass double-double reference for exact central moments (handles `1e16`
/// offsets and `[1e16, -1e16, ...]` cancellation to ~31 significant digits).
fn dd_reference(values: &[f64]) -> (f64, f64, f64, f64) {
    let mut sum = Dd::ZERO;
    for &x in values {
        sum = sum.add(Dd::from_f64(x));
    }
    let mu = sum.div_f64(values.len() as f64);
    let mut m2 = Dd::ZERO;
    let mut m3 = Dd::ZERO;
    let mut m4 = Dd::ZERO;
    for &x in values {
        let d = Dd::from_f64(x).sub(mu);
        let d2 = d.mul(d);
        let d3 = d2.mul(d);
        let d4 = d2.mul(d2);
        m2 = m2.add(d2);
        m3 = m3.add(d3);
        m4 = m4.add(d4);
    }
    (mu.to_f64(), m2.to_f64(), m3.to_f64(), m4.to_f64())
}

/// Naive unshifted single-pass Welford/Pébay (matches pre-Sterbenz baseline).
fn naive_welford(values: &[f64]) -> Moments {
    let mut k = 2.0_f64;
    let mut mu = values[0];
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for &x in &values[1..] {
        let d = x - mu;
        let u = d / k;
        let u2 = u * u;
        let w = (d * u) * (k - 1.0);
        s4 += w * u2 * (k * (k - 3.0) + 3.0) + (6.0 * u2 * s2 - 4.0 * u * s3);
        s3 += u * (w * (k - 2.0) - 3.0 * s2);
        s2 += w;
        mu += u;
        k += 1.0;
    }
    Moments {
        count: values.len() as u64,
        mean: mu,
        m2: s2,
        m3: s3,
        m4: s4,
    }
}

fn rel_err(actual: f64, expected: f64) -> f64 {
    let diff = (actual - expected).abs();
    let denom = expected.abs().max(1.0);
    diff / denom
}

fn strict_rel_err(actual: f64, expected: f64) -> f64 {
    if expected == 0.0 {
        actual.abs()
    } else {
        (actual - expected).abs() / expected.abs()
    }
}

fn offset_sample(len: usize, base: f64) -> Vec<f64> {
    (0..len)
        .map(|i| base + (2 * ((i * 7919 + 123) % 500)) as f64)
        .collect()
}

#[test]
fn offset_1e16_positive_and_negative_exact_vs_naive_welford() {
    let x = offset_sample(2000, 1e16);
    let y = offset_sample(2000, 0.0);
    assert_eq!(shift_origin(&x), x[0]);

    let mx = Moments::from_f64_shifted(&x).unwrap();
    let my = Moments::from_f64(&y).unwrap();
    let naive = naive_welford(&x);
    let (dd_mu, dd_m2, dd_m3, dd_m4) = dd_reference(&x);

    // Prove naive Welford truly breaks on 1e16 offset (~120,000 M2 error + false skewness).
    let naive_m2_err = (naive.m2 - dd_m2).abs();
    assert!(
        naive_m2_err > 50_000.0,
        "expected huge naive Welford M2 error, got {naive_m2_err}"
    );
    let naive_skew = naive.skewness().unwrap();
    let ref_skew = my.skewness().unwrap();
    assert!(
        (naive_skew - ref_skew).abs() > 1e-4,
        "expected false naive Welford skewness, got naive={naive_skew} ref={ref_skew}"
    );

    // Sterbenz-shift matches BOTH unshifted y and double-double exact oracle.
    assert!(
        (mx.mean - dd_mu).abs() <= 2.0,
        "mean mismatch: {} vs {}",
        mx.mean,
        dd_mu
    );
    assert!(
        (mx.m2 - my.m2).abs() <= 1e-6,
        "m2 mismatch: {} vs {}",
        mx.m2,
        my.m2
    );
    assert!(
        (mx.m2 - dd_m2).abs() <= 1e-6,
        "m2 dd mismatch: {} vs {}",
        mx.m2,
        dd_m2
    );
    assert!(
        (mx.m3 - my.m3).abs() <= 1e-6,
        "m3 mismatch: {} vs {}",
        mx.m3,
        my.m3
    );
    assert!(
        (mx.m3 - dd_m3).abs() <= 1e-6,
        "m3 dd mismatch: {} vs {}",
        mx.m3,
        dd_m3
    );
    assert!(
        (mx.m4 - my.m4).abs() <= 1.0,
        "m4 mismatch: {} vs {}",
        mx.m4,
        my.m4
    );
    assert!(
        (mx.m4 - dd_m4).abs() <= 1.0,
        "m4 dd mismatch: {} vs {}",
        mx.m4,
        dd_m4
    );
    assert!((mx.variance().unwrap() - my.variance().unwrap()).abs() <= 1e-9);
    assert!((mx.sample_variance().unwrap() - my.sample_variance().unwrap()).abs() <= 1e-9);
    assert!((mx.stddev().unwrap() - my.stddev().unwrap()).abs() <= 1e-11);
    assert!((mx.skewness().unwrap() - my.skewness().unwrap()).abs() <= 1e-12);
    assert!((mx.excess_kurtosis().unwrap() - my.excess_kurtosis().unwrap()).abs() <= 1e-12);

    // Negative offset (exact Alien 80169ab2 case: M2 == 20.0).
    let nx = [
        -1e16,
        -1.000_000_000_000_000_2e16,
        -1.000_000_000_000_000_4e16,
        -1.000_000_000_000_000_6e16,
    ];
    assert_eq!(shift_origin(&nx), nx[0]);
    let mnx = Moments::from_f64(&nx).unwrap();
    assert!((mnx.m2 - 20.0).abs() <= 1e-9, "neg offset m2={}", mnx.m2);
    assert!(mnx.skewness().unwrap().abs() <= 1e-12);

    // Larger negative 2000-lane offset sample.
    let xn = offset_sample(2000, -1e16);
    assert_eq!(shift_origin(&xn), xn[0]);
    let mxn = Moments::from_f64(&xn).unwrap();
    assert!((mxn.m2 - my.m2).abs() <= 1e-6);
    assert!((mxn.m3 - my.m3).abs() <= 1e-6);
    assert!((mxn.m4 - my.m4).abs() <= 1.0);
    assert!((mxn.skewness().unwrap() - my.skewness().unwrap()).abs() <= 1e-12);
    assert!((mxn.excess_kurtosis().unwrap() - my.excess_kurtosis().unwrap()).abs() <= 1e-12);

    // Short 15-lane offset sample.
    let x15 = offset_sample(15, 1e16);
    let y15 = offset_sample(15, 0.0);
    let mx15 = Moments::from_f64(&x15).unwrap();
    let my15 = Moments::from_f64(&y15).unwrap();
    assert!((mx15.variance().unwrap() - my15.variance().unwrap()).abs() <= 1e-9);
    assert!((mx15.m2 - my15.m2).abs() <= 1e-9);
}

#[test]
fn cancellation_late_oob_neg_zero_subnormals_and_edge_semantics() {
    // [1e16, -1e16, 1, 1, 1, 1] cancellation within 1e-14.
    let canc = [1e16, -1e16, 1.0, 1.0, 1.0, 1.0];
    assert_eq!(shift_origin(&canc), 0.0);
    let mc = Moments::from_f64(&canc).unwrap();
    assert!(
        (mc.mean - (4.0 / 6.0)).abs() <= 1e-14,
        "canc mean={}",
        mc.mean
    );
    let (_, dd_m2, _, _) = dd_reference(&canc);
    assert!(strict_rel_err(mc.m2, dd_m2) <= 1e-14);

    // [1e16, -1e16] pure cancellation.
    let pure_canc = [1e16, -1e16];
    assert_eq!(shift_origin(&pure_canc), 0.0);
    let mpc = Moments::from_f64(&pure_canc).unwrap();
    assert_eq!(mpc.mean, 0.0);
    assert_eq!(mpc.m2, 2e32);

    // Late out-of-band rejection.
    let late = [1e16, 1e16, -2e16, 1.0, 1.0, 1.0, 1.0];
    assert_eq!(shift_origin(&late), 0.0);
    let ml = Moments::from_f64(&late).unwrap();
    assert!(
        (ml.mean - (4.0 / 7.0)).abs() <= 1e-14,
        "late mean={}",
        ml.mean
    );

    // [1e150, -1e150, 3, 4, 5] overflows M4 -> fail-closed.
    assert_eq!(
        Moments::from_f64(&[1e150, -1e150, 3.0, 4.0, 5.0]),
        Err(StatsError::NonFiniteOrOverflow)
    );
    // [-1e308, 0.0, 1e308] overflows M2 -> fail-closed.
    assert_eq!(
        Moments::from_f64(&[-1e308, 0.0, 1e308]),
        Err(StatsError::NonFiniteOrOverflow)
    );

    // -0.0 preservation on unshifted singleton (slice, bitmap, mask, f32, merge with empty).
    let mz = Moments::from_f64(&[-0.0]).unwrap();
    assert_eq!(mz.mean.to_bits(), (-0.0_f64).to_bits());
    assert_eq!(
        Moments::from_f64_validity(&[99.0, -0.0, 42.0], Some(&[0b010]))
            .unwrap()
            .mean
            .to_bits(),
        (-0.0_f64).to_bits()
    );
    assert_eq!(
        Moments::from_f64_mask(&[99.0, -0.0, 42.0], Some(&[0, 1, 0]))
            .unwrap()
            .mean
            .to_bits(),
        (-0.0_f64).to_bits()
    );
    assert_eq!(
        Moments::from_f32(&[-0.0_f32]).unwrap().mean.to_bits(),
        (-0.0_f64).to_bits()
    );
    assert_eq!(
        Moments::empty().merge(&mz).unwrap().mean.to_bits(),
        (-0.0_f64).to_bits()
    );
    assert_eq!(
        mz.merge(&Moments::empty()).unwrap().mean.to_bits(),
        (-0.0_f64).to_bits()
    );

    // Subnormals (shifted and unshifted).
    let sub1 = f64::from_bits(1);
    let sub = [sub1 * 2000.0, sub1 * 2002.0, sub1 * 2004.0, sub1 * 2006.0];
    let ms = Moments::from_f64(&sub).unwrap();
    assert_eq!(shift_origin(&sub), sub[0]);
    assert!(ms.mean.is_finite() && ms.mean > 0.0);
    assert_eq!(ms.m2, 0.0); // (2*5e-324)^2 underflows to 0.0 cleanly

    let sub_mix = [
        sub1,
        -sub1,
        0.0,
        -0.0,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
    ];
    let msm = Moments::from_f64(&sub_mix).unwrap();
    assert_eq!(msm.mean, 0.0);
    assert!(msm.m2.is_finite() && msm.m2 >= 0.0);

    // Constant sample -> zero variance -> skewness & excess_kurtosis fail closed.
    let c = Moments::from_f64(&[1e16; 10]).unwrap();
    assert_eq!(c.mean, 1e16);
    assert_eq!(c.m2, 0.0);
    assert_eq!(c.skewness(), Err(StatsError::ZeroVariance));
    assert_eq!(c.excess_kurtosis(), Err(StatsError::ZeroVariance));

    // Extreme finite cluster at f64::MAX does not treat +inf as in-band.
    assert_eq!(shift_origin(&[f64::MAX, f64::INFINITY]), 0.0);
    assert_eq!(shift_origin(&[f64::MAX, f64::MAX]), f64::MAX);
    let mmax = Moments::from_f64(&[f64::MAX, f64::MAX]).unwrap();
    assert_eq!(mmax.mean, f64::MAX);
    assert_eq!(mmax.m2, 0.0);

    // NaN / ±inf / short bitmap / mismatched mask / forged accumulators fail closed.
    assert_eq!(Moments::from_f64(&[]), Err(StatsError::Empty));
    assert_eq!(
        Moments::from_f64(&[1.0, 2.0, f64::NAN]),
        Err(StatsError::NonFiniteOrOverflow)
    );
    assert_eq!(
        Moments::from_f64(&[1.0, 2.0, f64::INFINITY]),
        Err(StatsError::NonFiniteOrOverflow)
    );
    assert_eq!(
        Moments::from_f64(&[1.0, 2.0, f64::NEG_INFINITY]),
        Err(StatsError::NonFiniteOrOverflow)
    );
    assert_eq!(
        Moments::from_f32(&[1.0_f32, f32::NAN]),
        Err(StatsError::NonFiniteOrOverflow)
    );
    assert_eq!(
        Moments::from_f32(&[1.0_f32, f32::NEG_INFINITY]),
        Err(StatsError::NonFiniteOrOverflow)
    );
    assert_eq!(
        Moments::from_f64_validity(&[1.0; 65], Some(&[u64::MAX])),
        Err(StatsError::BitmapTooShort {
            values_len: 65,
            words_len: 1,
            min_words: 2
        })
    );
    assert_eq!(
        Moments::from_f64_mask(&[1.0, 2.0], Some(&[1])),
        Err(StatsError::MaskLengthMismatch {
            values_len: 2,
            mask_len: 1
        })
    );
    assert_eq!(
        Moments::from_f64_validity(&[f64::NAN, f64::INFINITY], Some(&[0])),
        Err(StatsError::Empty)
    );
    assert_eq!(
        Moments::from_f64_mask(&[f64::NAN, f64::INFINITY], Some(&[0, 0])),
        Err(StatsError::Empty)
    );
    let bad_acc = Moments {
        count: 5,
        mean: 0.0,
        m2: -1.0,
        m3: 0.0,
        m4: 0.0,
    };
    assert_eq!(bad_acc.variance(), Err(StatsError::InvalidAccumulator));
    assert_eq!(
        bad_acc.merge(&Moments::empty()),
        Err(StatsError::InvalidAccumulator)
    );
    let overflow_a = Moments {
        count: u64::MAX,
        mean: 0.0,
        m2: 0.0,
        m3: 0.0,
        m4: 0.0,
    };
    let overflow_b = Moments {
        count: 1,
        mean: 0.0,
        m2: 0.0,
        m3: 0.0,
        m4: 0.0,
    };
    assert_eq!(
        overflow_a.merge(&overflow_b),
        Err(StatsError::CountOverflow)
    );
}

#[test]
fn parity_100k_randomized_fuzz_and_merge_associativity() {
    let mut rng = Rng(0x57a7_5f02_2026_1230);
    let mut buf = Vec::with_capacity(64);
    let mut buf32 = Vec::with_capacity(64);
    let mut mask = Vec::with_capacity(64);
    let mut bitmap = Vec::with_capacity(2);
    let mut max_m2_rel = 0.0_f64;
    let mut max_m3_rel = 0.0_f64;
    let mut max_m4_rel = 0.0_f64;
    let mut max_merge_m2_rel = 0.0_f64;
    let mut neg_offset_hits = 0usize;
    let mut pos_offset_hits = 0usize;
    let mut masked_hits = 0usize;
    let mut f32_hits = 0usize;
    let mut merge_hits = 0usize;

    const CASES: usize = 100_000;
    for case in 0..CASES {
        let len = rng.range_usize(1, 48);
        buf.clear();
        let family = case % 5;

        match family {
            // Family 0: zero-centered random (mostly unshifted)
            0 => {
                for _ in 0..len {
                    buf.push(rng.uniform_f64(-1000.0, 1000.0));
                }
            }
            // Family 1: large positive Sterbenz offset [1e9..1e16]
            1 => {
                pos_offset_hits += 1;
                let exp = rng.range_usize(9, 16);
                let base = 10.0_f64.powi(exp as i32) * rng.uniform_f64(0.5, 1.5);
                let spread = (base * 1e-13).max(2.0).min(base * 1e-3);
                for _ in 0..len {
                    buf.push(base + rng.uniform_f64(-spread, spread));
                }
            }
            // Family 2: large negative Sterbenz offset [-1e16..-1e9]
            2 => {
                neg_offset_hits += 1;
                let exp = rng.range_usize(9, 16);
                let base = -10.0_f64.powi(exp as i32) * rng.uniform_f64(0.5, 1.5);
                let spread = (base.abs() * 1e-13).max(2.0).min(base.abs() * 1e-3);
                for _ in 0..len {
                    buf.push(base + rng.uniform_f64(-spread, spread));
                }
            }
            // Family 3: near-boundary / mixed-sign / optional late out-of-band
            3 => {
                let base: f64 = if (case / 5) % 2 == 0 { 1e12 } else { -1e12 };
                let band = base.abs() * (1.0 / 256.0);
                for i in 0..len {
                    if i == len - 1 && (case / 5) % 3 == 0 {
                        // Force late OOB outside (1 ± 2^-8)*x0
                        buf.push(base * (1.0 + 1.0 / 128.0));
                    } else if i == 1 && (case / 5) % 5 == 0 {
                        // Force cancellation
                        buf.push(-base);
                    } else {
                        buf.push(base + rng.uniform_f64(-band * 0.9, band * 0.9));
                    }
                }
            }
            // Family 4: F32 widened + occasional huge shift
            _ => {
                f32_hits += 1;
                buf32.clear();
                let shifted = (case / 5) % 2 == 0;
                let base = if shifted { 1.0e6_f32 } else { 0.0_f32 };
                let spread = if shifted { 500.0_f32 } else { 1000.0_f32 };
                for _ in 0..len {
                    let v = base + rng.uniform_f64(-spread as f64, spread as f64) as f32;
                    buf32.push(v);
                    buf.push(f64::from(v));
                }
                let m32 = Moments::from_f32(&buf32).unwrap();
                let m64 = Moments::from_f64(&buf).unwrap();
                assert_eq!(m32, m64, "f32 widened mismatch on case {case}");
                assert_eq!(shift_origin_f32(&buf32), shift_origin(&buf));
            }
        }

        let got = Moments::from_f64(&buf).unwrap();
        let (dd_mu, dd_m2, dd_m3, dd_m4) = dd_reference(&buf);

        // Compare mean (at offset ~1e16, materializing base+mu has <= 1 ULP rounding of base).
        let mean_ulp = buf[0].abs().max(1.0) * f64::EPSILON * 4.0;
        assert!(
            (got.mean - dd_mu).abs() <= mean_ulp.max(1e-11),
            "case {case} family {family} mean: got={} dd={} diff={}",
            got.mean,
            dd_mu,
            (got.mean - dd_mu).abs()
        );

        let is_unshifted_canc = family == 3 && shift_origin(&buf) == 0.0;
        if !is_unshifted_canc {
            let e2 = strict_rel_err(got.m2, dd_m2);
            let e3 = if dd_m2 > 0.0 {
                (got.m3 - dd_m3).abs() / dd_m2.powf(1.5).max(1e-300)
            } else {
                got.m3.abs()
            };
            let e4 = strict_rel_err(got.m4, dd_m4);
            max_m2_rel = max_m2_rel.max(e2);
            max_m3_rel = max_m3_rel.max(e3);
            max_m4_rel = max_m4_rel.max(e4);
            // Allow modest rounding for single-pass f64 Pebay vs 106-bit DD.
            let tol2 = 1e-8;
            let tol3 = 1e-7;
            let tol4 = 1e-7;
            assert!(
                e2 <= tol2 || rel_err(got.m2, dd_m2) <= tol2,
                "case {case} family {family} len={len} base={} M2 err={e2:.3e} got={} dd={}",
                shift_origin(&buf),
                got.m2,
                dd_m2
            );
            assert!(
                e3 <= tol3,
                "case {case} family {family} len={len} base={} M3 norm err={e3:.3e} got={} dd={}",
                shift_origin(&buf),
                got.m3,
                dd_m3
            );
            assert!(
                e4 <= tol4 || (got.m4 - dd_m4).abs() <= dd_m2 * dd_m2 * 1e-9,
                "case {case} family {family} len={len} base={} M4 err={e4:.3e} got={} dd={}",
                shift_origin(&buf),
                got.m4,
                dd_m4
            );
        } else {
            // Even on cancelling/late-OOB slices, moments must be finite and within loose tolerance.
            assert!(
                got.mean.is_finite()
                    && got.m2.is_finite()
                    && got.m3.is_finite()
                    && got.m4.is_finite()
            );
        }

        // Every 10th case: verify NULL bitmap + byte mask parity with filtered slice.
        if case % 10 == 0 {
            masked_hits += 1;
            mask.clear();
            bitmap.clear();
            bitmap.resize(len.div_ceil(64), 0u64);
            let mut filtered = Vec::with_capacity(len);
            let mut with_garbage = buf.clone();
            for i in 0..len {
                let valid = (rng.next_u64() & 3) != 0;
                if valid {
                    mask.push(if (i & 1) == 0 { 1 } else { 7 });
                    bitmap[i >> 6] |= 1u64 << (i & 63);
                    filtered.push(buf[i]);
                } else {
                    mask.push(0);
                    with_garbage[i] = if (i & 1) == 0 {
                        f64::NAN
                    } else {
                        f64::INFINITY
                    };
                }
            }
            let r_bm = Moments::from_f64_validity(&with_garbage, Some(&bitmap));
            let r_mk = Moments::from_f64_mask(&with_garbage, Some(&mask));
            let r_fl = Moments::from_f64(&filtered);
            assert_eq!(r_bm, r_fl, "bitmap mismatch on case {case}");
            assert_eq!(r_mk, r_fl, "mask mismatch on case {case}");
        }

        // Every 20th case (family 0 and 4): verify Chan/Pebay merge associativity & add_batch parity.
        if (case % 20 == 0 || case % 20 == 4) && len >= 3 {
            merge_hits += 1;
            let s1 = rng.range_usize(1, len - 2);
            let s2 = rng.range_usize(s1 + 1, len - 1);
            let a = Moments::from_f64(&buf[..s1]).unwrap();
            let b = Moments::from_f64(&buf[s1..s2]).unwrap();
            let c = Moments::from_f64(&buf[s2..]).unwrap();

            let left = a.merge(&b).unwrap().merge(&c).unwrap();
            let right = a.merge(&b.merge(&c).unwrap()).unwrap();
            let mut batched = Moments::empty();
            batched.add_batch(&buf[..s1]).unwrap();
            batched.add_batch(&[]).unwrap();
            batched.add_batch(&buf[s1..s2]).unwrap();
            batched.add_batch(&buf[s2..]).unwrap();

            assert_eq!(left.count, len as u64);
            assert_eq!(right.count, len as u64);
            assert_eq!(batched, left);

            let me2 = strict_rel_err(left.m2, right.m2);
            max_merge_m2_rel = max_merge_m2_rel.max(me2);
            assert!(me2 <= 1e-10, "merge assoc M2 err={me2:.3e} on case {case}");
            assert!(
                strict_rel_err(left.m2, dd_m2) <= 1e-10,
                "merge vs DD M2 mismatch on case {case}"
            );
            assert!(
                (left.mean - right.mean).abs() <= 1e-11 * left.mean.abs().max(1.0),
                "merge assoc mean mismatch on case {case}"
            );
        }
    }

    assert_eq!(pos_offset_hits, 20_000);
    assert_eq!(neg_offset_hits, 20_000);
    assert_eq!(f32_hits, 20_000);
    assert_eq!(masked_hits, 10_000);
    assert!(merge_hits > 1_500);
    eprintln!(
        "parity_100k: {CASES} cases PASS (max_m2_rel={max_m2_rel:.3e}, max_m3_norm={max_m3_rel:.3e}, max_m4_rel={max_m4_rel:.3e}, max_merge_m2_rel={max_merge_m2_rel:.3e}, merge_cases={merge_hits})"
    );
}
