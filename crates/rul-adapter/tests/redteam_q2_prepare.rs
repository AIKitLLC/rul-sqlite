//! Independent adversarial red-team test suite for `rulite_rul::AmountGt::prepare`
//! and `execute_workers`.
//!
//! Oracle computes exact integer `(count, sum)` in `i128` for integer columns,
//! and exact row-order IEEE `f64` for non-integer / special-float cases.

use rulite_rul::{AmountGt, L1_TILE_LEN};

const LIMIT_U64: u64 = 1u64 << 53;
const PACKED_BLOCK_LEN: usize = 256 * L1_TILE_LEN; // 262_144

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn oracle_i128(values: &[f64], thr: f64) -> (u64, f64) {
    let mut cnt = 0u64;
    let mut sum = 0i128;
    for &x in values {
        if x > thr {
            cnt += 1;
            sum += x as i128;
        }
    }
    (cnt, sum as f64)
}

fn assert_matches_oracle(values: &[f64], thr: f64, expected_packed: Option<bool>, ctx: &str) {
    let plan =
        AmountGt::prepare(values, thr).unwrap_or_else(|e| panic!("prepare failed ({ctx}): {e}"));
    if let Some(want_packed) = expected_packed {
        assert_eq!(
            plan.is_packed(),
            want_packed,
            "is_packed mismatch ({ctx}): thr={thr:?} len={}",
            values.len()
        );
    }
    let (want_c, want_s) = oracle_i128(values, thr);
    let mut prev_bits = None;
    for w in [1, 2, 4, 8] {
        let (got_c, got_s) = plan.execute_workers(w);
        assert_eq!(got_c, want_c, "count mismatch w={w} ({ctx}) thr={thr:?}");
        assert_eq!(
            got_s.to_bits(),
            want_s.to_bits(),
            "sum bits mismatch w={w} ({ctx}) thr={thr:?}: got={got_s} want={want_s}"
        );
        if let Some(pb) = prev_bits {
            assert_eq!(
                got_s.to_bits(),
                pb,
                "non-deterministic worker sum ({ctx}) w={w}"
            );
        }
        prev_bits = Some(got_s.to_bits());
    }
}

#[test]
fn redteam_threshold_boundaries_including_signed_zero_fractional_inf_nan() {
    let values = vec![0.0, -0.0, 1.0, 2.0, 9900.0, 9901.0, 10_000.0];
    let thresholds = [
        i64::MIN as f64,
        -1e20,
        -1.0,
        -f64::MIN_POSITIVE,
        -0.0,
        0.0,
        f64::MIN_POSITIVE,
        0.5,
        1.0,
        1.5,
        9900.0,
        9900.9,
        9901.0,
        10_000.0,
        10_001.0,
        1e20,
        i64::MAX as f64,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NAN,
        f64::from_bits(0xFFF8_0000_0000_0001),
    ];

    for thr in thresholds {
        let expect_packed = if thr.is_finite() {
            Some(true)
        } else {
            Some(false)
        };
        assert_matches_oracle(&values, thr, expect_packed, "threshold-sweep");
    }

    // All-zero column (max == 0): threshold < 0 matches all, >= 0 matches none.
    let zeros = vec![0.0; 1025];
    for thr in [-1.0, -0.5, -0.0, 0.0, 0.5, 1.0] {
        assert_matches_oracle(&zeros, thr, Some(true), "all-zeros");
    }
    let neg_zeros = vec![-0.0; 1025];
    for thr in [-1.0, -f64::MIN_POSITIVE, -0.0, 0.0, 0.5] {
        assert_matches_oracle(&neg_zeros, thr, Some(true), "all-neg-zeros");
    }
}

#[test]
fn redteam_2_pow_53_overflow_exactness_cliff() {
    // 1. Exact max == LIMIT / n with n = 1024:
    //    - threshold = -1.0 -> span = max -> radix = n*max + 1 overflows LIMIT/n -> Pair fallback
    //    - threshold = max - 1.0 -> lower = max -> span = 0 -> radix = 1 -> Packed!
    let n = 1024usize;
    let max_over_n = LIMIT_U64 / (n as u64);
    let mut vals = vec![0.0; n];
    vals[0] = max_over_n as f64;
    vals[n - 1] = max_over_n as f64;
    assert_matches_oracle(&vals, -1.0, Some(false), "max=LIMIT/n thr=-1");
    assert_matches_oracle(
        &vals,
        (max_over_n - 1) as f64,
        Some(true),
        "max=LIMIT/n thr=max-1",
    );
    assert_matches_oracle(&vals, max_over_n as f64, Some(true), "max=LIMIT/n thr=max");

    // 2. max == LIMIT / n + 1 -> MUST fall back to Pair even for high threshold!
    let mut vals_over = vec![0.0; n];
    vals_over[0] = (max_over_n + 1) as f64;
    assert_matches_oracle(
        &vals_over,
        max_over_n as f64,
        Some(false),
        "max=LIMIT/n+1 must not pack",
    );

    // 3. Exact radix cliff: radix + span == LIMIT / n (pack) vs +1 (fallback).
    let span_max = (LIMIT_U64 / (n as u64) - 1) / ((n as u64) + 1);
    let boundary_ok = vec![span_max as f64; n];
    let boundary_no = vec![(span_max + 1) as f64; n];
    assert_matches_oracle(&boundary_ok, -1.0, Some(true), "radix-cliff ok");
    assert_matches_oracle(&boundary_no, -1.0, Some(false), "radix-cliff +1");

    // 4. Values strictly at 2^53 - 1, 2^53, 2^53 + 2 (n = 1: max <= LIMIT/1 only for <= 2^53).
    assert_matches_oracle(
        &[(LIMIT_U64 - 1) as f64],
        (LIMIT_U64 - 2) as f64,
        Some(true),
        "n=1 LIMIT-1",
    );
    assert_matches_oracle(
        &[LIMIT_U64 as f64],
        (LIMIT_U64 - 1) as f64,
        Some(true),
        "n=1 LIMIT",
    );
    assert_matches_oracle(
        &[(LIMIT_U64 + 2) as f64],
        LIMIT_U64 as f64,
        Some(false),
        "n=1 LIMIT+2",
    );

    // 5. Two values of LIMIT/2 + 1 -> max <= LIMIT/2 is false -> must NOT pack.
    assert_matches_oracle(
        &[(LIMIT_U64 / 2 + 1) as f64, 0.0],
        0.0,
        Some(false),
        "n=2 LIMIT/2+1",
    );
    // Two values of LIMIT/2 -> max <= LIMIT/2 is true; with thr = LIMIT/2 - 1, span = 0 -> packs!
    assert_matches_oracle(
        &[(LIMIT_U64 / 2) as f64, (LIMIT_U64 / 2) as f64],
        (LIMIT_U64 / 2 - 1) as f64,
        Some(true),
        "n=2 LIMIT/2 high thr",
    );
}

#[test]
fn redteam_non_integer_subnormal_negative_nan_inf_arrays_must_fallback() {
    let cases: [(&str, Vec<f64>); 8] = [
        ("fractional", vec![0.0, 1.5, 2.0, 3.0]),
        ("tiny_subnormal_pos", vec![f64::from_bits(1), 1.0, 2.0]),
        ("tiny_subnormal_neg", vec![-f64::from_bits(1), 1.0, 2.0]),
        ("negative_int", vec![-1.0, 0.0, 5.0]),
        ("pos_inf", vec![1.0, f64::INFINITY, 2.0]),
        ("neg_inf", vec![1.0, f64::NEG_INFINITY, 2.0]),
        (
            "quiet_nan",
            vec![1.0, f64::from_bits(0x7FF8_0000_0000_0009), 2.0],
        ),
        (
            "neg_sig_nan",
            vec![1.0, f64::from_bits(0xFFF0_0000_0000_0001), 2.0],
        ),
    ];

    for (name, vals) in cases {
        for thr in [-1.0, 0.0, 1.0, 1.5] {
            let plan = AmountGt::prepare(&vals, thr).unwrap();
            assert!(!plan.is_packed(), "{name} thr={thr} must fall back to Pair");
            let want_cnt = vals.iter().filter(|&&x| x > thr).count() as u64;
            let want_sum: f64 = vals.iter().copied().filter(|&x| x > thr).sum();
            for w in [1, 2, 4, 8] {
                let (c, s) = plan.execute_workers(w);
                assert_eq!(c, want_cnt, "{name} thr={thr} w={w} count");
                if want_sum.is_nan() {
                    assert!(
                        s.is_nan(),
                        "{name} thr={thr} w={w} expected NaN sum, got {s}"
                    );
                } else {
                    assert_eq!(s, want_sum, "{name} thr={thr} w={w} sum");
                }
            }
        }
    }
}

#[test]
fn redteam_tile_boundary_lengths_and_multithread_bit_exact_parity() {
    let lengths = [
        0usize,
        1,
        1023,
        1024,
        1025,
        PACKED_BLOCK_LEN - 1, // 262_143
        PACKED_BLOCK_LEN,     // 262_144
        PACKED_BLOCK_LEN + 1, // 262_145
    ];
    let mut rng = Rng(0x3141_5926_5358_9793u64);
    let max_len = *lengths.last().unwrap();
    let mut backing = Vec::with_capacity(max_len);
    for i in 0..max_len {
        let v = if i % 97 == 0 {
            0.0
        } else if i % 257 == 0 {
            10_000.0
        } else {
            (rng.next_u64() % 10_001) as f64
        };
        backing.push(v);
    }
    // Sprinkle -0.0 into a few tiles to ensure bit-math inspect never misclassifies -0.0.
    backing[0] = -0.0;
    backing[1023] = -0.0;
    backing[1024] = -0.0;
    backing[262_143] = -0.0;

    let thresholds = [-1.0, -0.0, 0.0, 1.5, 9900.9, 10_000.0, 10_001.0];
    for &len in &lengths {
        let slice = &backing[..len];
        for &thr in &thresholds {
            let expect_packed = if len == 0 { None } else { Some(true) };
            assert_matches_oracle(
                slice,
                thr,
                expect_packed,
                &format!("tile-boundary len={len}"),
            );
        }
    }

    // Plant one non-integer / NaN at the very last element of a 262_145-row slice
    // to confirm no tile boundary or SIMD tail lane misses a disqualifier.
    let mut poisoned = backing.clone();
    poisoned[262_144] = 42.5;
    let plan_frac = AmountGt::prepare(&poisoned, 0.0).unwrap();
    assert!(
        !plan_frac.is_packed(),
        "tail fractional value missed by inspect"
    );
    let (want_c, want_s) = poisoned
        .iter()
        .filter(|&&x| x > 0.0)
        .fold((0u64, 0.0f64), |(c, s), &x| (c + 1, s + x));
    for w in [1, 2, 4, 8] {
        let (c, s) = plan_frac.execute_workers(w);
        assert_eq!(c, want_c, "poisoned-frac count w={w}");
        assert_eq!(s, want_s, "poisoned-frac sum w={w}");
    }

    poisoned[262_144] = f64::from_bits(0x7FF8_0000_0000_0001);
    let plan_nan = AmountGt::prepare(&poisoned, 0.0).unwrap();
    assert!(!plan_nan.is_packed(), "tail NaN missed by inspect");
    let (want_c_nan, want_s_nan) = poisoned
        .iter()
        .filter(|&&x| x > 0.0)
        .fold((0u64, 0.0f64), |(c, s), &x| (c + 1, s + x));
    for w in [1, 2, 4, 8] {
        let (c, s) = plan_nan.execute_workers(w);
        assert_eq!(c, want_c_nan, "poisoned-nan count w={w}");
        assert_eq!(s, want_s_nan, "poisoned-nan sum w={w}");
    }
}

#[test]
fn redteam_prepare_workers_with_threshold_and_branchless_tile_poison() {
    // 1. Branchless NEON fast path + fallback: plant each disqualifier (and -0.0)
    //    at lane positions 0..16 and tile tail 1020..1024 inside a 1024-row tile.
    let base = vec![42.0f64; L1_TILE_LEN];
    let poisons = [
        ("neg_zero", -0.0, true, Some(42)),
        ("frac", 42.5, false, None),
        ("neg_one", -1.0, false, None),
        ("pos_subnormal", f64::from_bits(1), false, None),
        ("neg_subnormal", -f64::from_bits(1), false, None),
        ("min_positive", f64::MIN_POSITIVE, false, None),
        ("limit_plus_2", (LIMIT_U64 + 2) as f64, false, None),
        ("pos_inf", f64::INFINITY, false, None),
        ("neg_inf", f64::NEG_INFINITY, false, None),
        ("qnan", f64::from_bits(0x7FF8_0000_0000_0001), false, None),
        ("snan", f64::from_bits(0xFFF0_0000_0000_0001), false, None),
    ];
    let mut positions: Vec<usize> = (0..16).collect();
    positions.extend(L1_TILE_LEN - 4..L1_TILE_LEN);

    for &(pname, val, want_packed, want_max) in &poisons {
        for &pos in &positions {
            let mut tile = base.clone();
            tile[pos] = val;
            let plan = AmountGt::prepare_workers(&tile, 10.0, 2).unwrap();
            assert_eq!(
                plan.is_packed(),
                want_packed,
                "is_packed wrong for {pname} at pos={pos}"
            );
            assert_eq!(
                plan.max_int(),
                want_max,
                "max_int wrong for {pname} at pos={pos}"
            );
            let want_c = tile.iter().filter(|&&x| x > 10.0).count() as u64;
            let want_s: f64 = tile.iter().copied().filter(|&x| x > 10.0).sum();
            let (gc, gs) = plan.execute_workers(4);
            assert_eq!(gc, want_c, "count wrong for {pname} at pos={pos}");
            if want_s.is_nan() {
                assert!(gs.is_nan(), "expected NaN sum for {pname} at pos={pos}");
            } else {
                assert_eq!(gs, want_s, "sum wrong for {pname} at pos={pos}");
            }
        }
    }

    // All -0.0 tile must remain eligible integer with max_int == Some(0).
    let all_neg_zero = vec![-0.0f64; L1_TILE_LEN];
    let p_nz = AmountGt::prepare(&all_neg_zero, -1.0).unwrap();
    assert!(p_nz.is_packed());
    assert_eq!(p_nz.max_int(), Some(0));
    assert_eq!(p_nz.execute(), (L1_TILE_LEN as u64, 0.0));

    // 2. `prepare_workers` (0, 1, 2, 4, 8) parity + `with_threshold` transitions
    //    across block sizes (Packed <-> Pair <-> BlockPacked with changing block_len).
    let n = PACKED_BLOCK_LEN * 2 + 123;
    let mut vals: Vec<f64> = (0..n).map(|i| ((i * 73) % 10_000) as f64).collect();
    vals[PACKED_BLOCK_LEN - 1] = 10_000.0;
    vals[PACKED_BLOCK_LEN] = -0.0;
    vals[n - 1] = 9901.0;

    let base_plan = AmountGt::prepare_workers(&vals, 9900.0, 1).unwrap();
    assert_eq!(base_plan.max_int(), Some(10_000));
    for pw in [0usize, 1, 2, 4, 8] {
        let p = AmountGt::prepare_workers(&vals, 9900.0, pw).unwrap();
        assert_eq!(p.max_int(), base_plan.max_int(), "prepare_workers={pw}");
        assert_eq!(p.is_packed(), base_plan.is_packed(), "prepare_workers={pw}");
        assert_eq!(p.execute_workers(4), base_plan.execute_workers(1));
    }

    // Flip thresholds back and forth (including NaN/inf -> Pair -> finite -> BlockPacked).
    for thr in [
        -1.0,
        f64::NAN,
        9900.9,
        f64::INFINITY,
        0.0,
        -0.0,
        f64::NEG_INFINITY,
        10_000.0,
        5_000.0,
        1.5,
    ] {
        let reused = base_plan.with_threshold(thr).unwrap();
        let fresh = AmountGt::prepare(&vals, thr).unwrap();
        assert_eq!(
            reused.is_packed(),
            fresh.is_packed(),
            "with_threshold packed thr={thr:?}"
        );
        assert_eq!(
            reused.max_int(),
            fresh.max_int(),
            "with_threshold max_int thr={thr:?}"
        );
        let (want_c, want_s) = oracle_i128(&vals, thr);
        for w in [1, 2, 4, 8] {
            let (rc, rs) = reused.execute_workers(w);
            let (fc, fs) = fresh.execute_workers(w);
            assert_eq!(
                (rc, rs.to_bits()),
                (fc, fs.to_bits()),
                "reused vs fresh thr={thr:?} w={w}"
            );
            assert_eq!(
                (rc, rs.to_bits()),
                (want_c, want_s.to_bits()),
                "reused vs oracle thr={thr:?} w={w}"
            );
        }
    }

    // `with_threshold` on max == LIMIT/n switching between Pair (thr=-1) and Packed (thr=max-1).
    let cliff_n = 1024usize;
    let max_over_n = LIMIT_U64 / (cliff_n as u64);
    let mut cliff = vec![0.0; cliff_n];
    cliff[0] = max_over_n as f64;
    cliff[cliff_n - 1] = max_over_n as f64;
    let p_pair = AmountGt::prepare(&cliff, -1.0).unwrap();
    assert!(!p_pair.is_packed());
    let p_packed = p_pair.with_threshold((max_over_n - 1) as f64).unwrap();
    assert!(p_packed.is_packed());
    assert_eq!(p_packed.execute(), (2, (2 * max_over_n) as f64));
    let p_back_pair = p_packed.with_threshold(-1.0).unwrap();
    assert!(!p_back_pair.is_packed());
    assert_eq!(
        p_back_pair.execute(),
        (cliff_n as u64, (2 * max_over_n) as f64)
    );

    // `with_threshold` on a non-integer column must stay Pair even for valid finite threshold.
    let mut non_int = vec![1.0; 1024];
    non_int[513] = 1.25;
    let p_ni = AmountGt::prepare(&non_int, f64::NAN).unwrap();
    assert_eq!(p_ni.max_int(), None);
    let p_ni2 = p_ni.with_threshold(0.0).unwrap();
    assert!(!p_ni2.is_packed());
    assert_eq!(p_ni2.max_int(), None);
    assert_eq!(p_ni2.execute(), (1024, 1024.25));

    // `with_threshold` on empty column.
    let p_empty = AmountGt::prepare(&[], 0.0).unwrap();
    assert_eq!(p_empty.with_threshold(-1.0).unwrap().execute(), (0, 0.0));
}
