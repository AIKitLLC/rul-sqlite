//! Independent adversarial red-team test suite for `rulite_kernels::spill`.
//!
//! Oracles are built strictly from public contracts using `BTreeMap` and `i128`
//! exact arithmetic / naive nested-loop join — zero reliance on internal helpers.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use rulite_kernels::{
    spill_group_by_i64_sum_count, spill_group_by_sum_count, spill_hash_join_pairs, SpillConfig,
    SpillError, TempSpillDir,
};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn oracle_canon_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Independent `BTreeMap` + `i128` oracle for exact integer-valued `f64` values.
fn oracle_agg_f64_i128(keys: &[f64], vals: &[i64]) -> Vec<(u64, i64, i128)> {
    let mut map: BTreeMap<u64, (i64, i128)> = BTreeMap::new();
    for (&k, &v) in keys.iter().zip(vals.iter()) {
        let e = map.entry(oracle_canon_bits(k)).or_insert((0, 0));
        e.0 += 1;
        e.1 += v as i128;
    }
    let mut out: Vec<(u64, i64, i128)> = map.into_iter().map(|(b, (c, s))| (b, c, s)).collect();
    out.sort_by(|a, b| f64::from_bits(a.0).total_cmp(&f64::from_bits(b.0)));
    out
}

/// Independent `BTreeMap` + `i128` oracle for `i64` keys with integer-valued `f64` values.
fn oracle_agg_i64_i128(keys: &[i64], vals: &[i64]) -> Vec<(i64, i64, i128)> {
    let mut map: BTreeMap<i64, (i64, i128)> = BTreeMap::new();
    for (&k, &v) in keys.iter().zip(vals.iter()) {
        let e = map.entry(k).or_insert((0, 0));
        e.0 += 1;
        e.1 += v as i128;
    }
    map.into_iter().map(|(k, (c, s))| (k, c, s)).collect()
}

/// Independent naive `O(L * R)` nested-loop equi-join oracle over canonical bits.
fn oracle_nested_loop_join(left: &[f64], right: &[f64]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for (li, &lk) in left.iter().enumerate() {
        let lb = oracle_canon_bits(lk);
        for (ri, &rk) in right.iter().enumerate() {
            if lb == oracle_canon_bits(rk) {
                out.push((li as u32, ri as u32));
            }
        }
    }
    out.sort_unstable();
    out
}

fn assert_dir_clean(parent: &Path, ctx: &str) {
    let entries: Vec<_> = fs::read_dir(parent)
        .expect("read spill parent dir")
        .map(|e| e.expect("dir entry").file_name())
        .collect();
    assert!(
        entries.is_empty(),
        "leftover temp spill entries ({ctx}): {entries:?}"
    );
}

fn assert_agg_f64_matches_i128(got: &[(f64, i64, f64)], want: &[(u64, i64, i128)], ctx: &str) {
    assert_eq!(got.len(), want.len(), "group count mismatch ({ctx})");
    for (idx, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(
            g.0.to_bits(),
            w.0,
            "key bits mismatch at group {idx} ({ctx}): got={:#018x} want={:#018x}",
            g.0.to_bits(),
            w.0
        );
        assert_eq!(g.1, w.1, "count mismatch at group {idx} ({ctx})");
        assert_eq!(
            g.2.to_bits(),
            (w.2 as f64).to_bits(),
            "sum bits mismatch at group {idx} ({ctx}): got={} want={}",
            g.2,
            w.2 as f64
        );
    }
    // Strict deterministic total_cmp ordering check.
    for w in got.windows(2) {
        assert!(
            w[0].0.total_cmp(&w[1].0).is_lt(),
            "output keys not strictly sorted by total_cmp ({ctx}): {:?} vs {:?}",
            w[0].0,
            w[1].0
        );
    }
}

fn assert_agg_i64_matches_i128(got: &[(i64, i64, f64)], want: &[(i64, i64, i128)], ctx: &str) {
    assert_eq!(got.len(), want.len(), "i64 group count mismatch ({ctx})");
    for (idx, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.0, w.0, "i64 key mismatch at group {idx} ({ctx})");
        assert_eq!(g.1, w.1, "i64 count mismatch at group {idx} ({ctx})");
        assert_eq!(
            g.2.to_bits(),
            (w.2 as f64).to_bits(),
            "i64 sum bits mismatch at group {idx} ({ctx}): got={} want={}",
            g.2,
            w.2 as f64
        );
    }
    assert!(
        got.windows(2).all(|w| w[0].0 < w[1].0),
        "i64 output keys not strictly ascending ({ctx})"
    );
}

#[test]
fn redteam_config_validation_fail_closed_and_cleanup() {
    let parent = TempSpillDir::create(None).unwrap();
    let cfg = SpillConfig {
        memory_limit_bytes: 0,
        max_partitions: 8,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    assert!(matches!(
        spill_group_by_sum_count(&[1.0], &[1.0], cfg.clone()),
        Err(SpillError::InvalidConfig { .. })
    ));
    assert!(matches!(
        spill_group_by_i64_sum_count(&[1], &[1.0], cfg.clone()),
        Err(SpillError::InvalidConfig { .. })
    ));
    assert!(matches!(
        spill_hash_join_pairs(&[1.0], &[1.0], cfg),
        Err(SpillError::InvalidConfig { .. })
    ));
    assert_dir_clean(parent.path(), "memory_limit_bytes == 0");

    for bad_parts in [0usize, 1usize] {
        let cfg = SpillConfig {
            memory_limit_bytes: 4096,
            max_partitions: bad_parts,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        assert!(matches!(
            spill_group_by_sum_count(&[1.0], &[1.0], cfg.clone()),
            Err(SpillError::InvalidConfig { .. })
        ));
        assert!(matches!(
            spill_group_by_i64_sum_count(&[1], &[1.0], cfg.clone()),
            Err(SpillError::InvalidConfig { .. })
        ));
        assert!(matches!(
            spill_hash_join_pairs(&[1.0], &[1.0], cfg),
            Err(SpillError::InvalidConfig { .. })
        ));
        assert_dir_clean(parent.path(), "max_partitions < 2");
    }

    // Length mismatches must fail closed even on tiny budgets.
    let cfg = SpillConfig {
        memory_limit_bytes: 1,
        max_partitions: 2,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    assert!(matches!(
        spill_group_by_sum_count(&[], &[1.0], cfg.clone()),
        Err(SpillError::LengthMismatch { .. })
    ));
    assert!(matches!(
        spill_group_by_i64_sum_count(&[1, 2], &[1.0], cfg),
        Err(SpillError::LengthMismatch { .. })
    ));
    assert_dir_clean(parent.path(), "length mismatch");
}

#[test]
fn redteam_empty_single_all_equal_and_signed_zero_coalescing() {
    let parent = TempSpillDir::create(None).unwrap();
    let cfg = |budget| SpillConfig {
        memory_limit_bytes: budget,
        max_partitions: 2,
        spill_dir: Some(parent.path().to_path_buf()),
    };

    // Empty and 1-row inputs across tiny budgets.
    for budget in [1, 47, 48, 63, 64, 128, 1024] {
        assert_eq!(
            spill_group_by_sum_count(&[], &[], cfg(budget)).unwrap(),
            vec![]
        );
        assert_eq!(
            spill_group_by_i64_sum_count(&[], &[], cfg(budget)).unwrap(),
            vec![]
        );
        assert_eq!(
            spill_hash_join_pairs(&[], &[], cfg(budget)).unwrap(),
            vec![]
        );
        assert_eq!(
            spill_hash_join_pairs(&[], &[1.0], cfg(budget)).unwrap(),
            vec![]
        );
        assert_eq!(
            spill_hash_join_pairs(&[1.0], &[], cfg(budget)).unwrap(),
            vec![]
        );
        assert_dir_clean(parent.path(), &format!("empty budget={budget}"));

        let r1 = spill_group_by_sum_count(&[-0.0], &[7.0], cfg(budget));
        if budget >= 48 {
            let rows = r1.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].0.to_bits(),
                0.0f64.to_bits(),
                "must canonicalize -0.0"
            );
            assert_eq!(rows[0].1, 1);
            assert_eq!(rows[0].2, 7.0);
        } else {
            assert!(
                matches!(r1, Err(SpillError::MemoryBudgetExceeded { .. })),
                "budget={budget} got={r1:?}"
            );
        }
        assert_dir_clean(parent.path(), &format!("single-neg-zero budget={budget}"));
    }

    // All-equal keys alternating -0.0 and +0.0: agg fits in 1 entry (48 B) even for 2,000 rows!
    let keys: Vec<f64> = (0..2_000)
        .map(|i| if i % 2 == 0 { -0.0 } else { 0.0 })
        .collect();
    let ivals: Vec<i64> = (0..2_000).map(|i| (i % 19) - 9).collect();
    let fvals: Vec<f64> = ivals.iter().map(|&v| v as f64).collect();
    let want = oracle_agg_f64_i128(&keys, &ivals);
    assert_eq!(want.len(), 1);
    assert_eq!(want[0].0, 0);

    for budget in [48, 64, 128, 1024] {
        let got = spill_group_by_sum_count(&keys, &fvals, cfg(budget)).unwrap();
        assert_agg_f64_matches_i128(&got, &want, &format!("all-signed-zero budget={budget}"));
        assert_dir_clean(parent.path(), &format!("all-signed-zero budget={budget}"));
    }

    // Join with all-equal -0.0/+0.0 keys exceeding budget must fail closed cleanly.
    let small_join_l = vec![-0.0; 12];
    let small_join_r = vec![0.0; 15];
    let want_j = oracle_nested_loop_join(&small_join_l, &small_join_r);
    assert_eq!(want_j.len(), 180);
    let got_j = spill_hash_join_pairs(&small_join_l, &small_join_r, cfg(1024)).unwrap();
    assert_eq!(got_j, want_j);
    let err_j = spill_hash_join_pairs(&vec![-0.0; 256], &vec![0.0; 256], cfg(128));
    assert!(
        matches!(err_j, Err(SpillError::MemoryBudgetExceeded { .. })),
        "unsplittable -0.0/0.0 join should fail closed, got {err_j:?}"
    );
    assert_dir_clean(parent.path(), "all-signed-zero join");
}

#[test]
fn redteam_special_floats_nan_payloads_inf_subnormals_and_i64_extremes() {
    let parent = TempSpillDir::create(None).unwrap();
    let special_keys = [
        f64::NEG_INFINITY,
        -f64::MAX,
        -1.0,
        -f64::MIN_POSITIVE,
        -f64::from_bits(2), // negative subnormal
        -f64::from_bits(1), // smallest negative subnormal
        -0.0,
        0.0,
        f64::from_bits(1), // smallest positive subnormal
        f64::from_bits(2), // positive subnormal
        f64::MIN_POSITIVE,
        1.0,
        f64::MAX,
        f64::INFINITY,
        f64::from_bits(0x7FF0_0000_0000_0001), // positive signaling NaN
        f64::from_bits(0x7FF8_0000_0000_0000), // canonical quiet NaN
        f64::from_bits(0x7FF8_0000_0000_0001), // quiet NaN payload 1
        f64::from_bits(0x7FF8_0000_0000_0002), // quiet NaN payload 2
        f64::from_bits(0xFFF8_0000_0000_0001), // negative quiet NaN payload 1
        f64::from_bits(0xFFFF_FFFF_FFFF_FFFF), // all-ones NaN payload
    ];

    let mut rng = Rng(0xDEAD_BEEF_CAFE_BABEu64);
    let n = 600usize;
    let mut fkeys = Vec::with_capacity(n);
    let mut ivals = Vec::with_capacity(n);
    for _ in 0..n {
        fkeys.push(special_keys[rng.next_usize(special_keys.len())]);
        ivals.push((rng.next_u64() % 201) as i64 - 100);
    }
    let fvals: Vec<f64> = ivals.iter().map(|&v| v as f64).collect();
    let want_agg = oracle_agg_f64_i128(&fkeys, &ivals);

    for budget in [48, 96, 192, 512, 1024, 64 * 1024] {
        for max_partitions in [2, 3, 8, 256] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let got = spill_group_by_sum_count(&fkeys, &fvals, cfg).unwrap();
            assert_agg_f64_matches_i128(
                &got,
                &want_agg,
                &format!("special-floats budget={budget} parts={max_partitions}"),
            );
            assert_dir_clean(parent.path(), "special-floats agg");
        }
    }

    // Join special float keys (verifying distinct NaN payloads do NOT cross-join,
    // identical NaN payloads DO join, and -0.0 joins +0.0 across spill boundaries).
    let left_j: Vec<f64> = (0..180)
        .map(|_| special_keys[rng.next_usize(special_keys.len())])
        .collect();
    let right_j: Vec<f64> = (0..220)
        .map(|_| special_keys[rng.next_usize(special_keys.len())])
        .collect();
    let want_j = oracle_nested_loop_join(&left_j, &right_j);
    for budget in [64, 128, 256, 512, 1024, 64 * 1024] {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_hash_join_pairs(&left_j, &right_j, cfg.clone());
        match got {
            Ok(pairs) => assert_eq!(pairs, want_j, "special-float join budget={budget}"),
            Err(SpillError::MemoryBudgetExceeded { .. }) if budget < 512 => {}
            Err(SpillError::MaxRecursionDepthExceeded { .. }) if budget < 256 => {}
            Err(e) => panic!("unexpected error on special-float join budget={budget}: {e}"),
        }
        assert_dir_clean(parent.path(), "special-float join");
    }

    // i64 extreme keys (must not lose precision via f64 cast or mis-sort signed values).
    let extreme_i64 = [
        i64::MIN,
        i64::MIN + 1,
        i64::MIN + 2,
        -(1i64 << 53) - 1,
        -(1i64 << 53),
        -1,
        0,
        1,
        (1i64 << 53),
        (1i64 << 53) + 1,
        i64::MAX - 2,
        i64::MAX - 1,
        i64::MAX,
    ];
    let mut ikeys = Vec::with_capacity(800);
    let mut ivals2 = Vec::with_capacity(800);
    for _ in 0..800 {
        ikeys.push(extreme_i64[rng.next_usize(extreme_i64.len())]);
        ivals2.push((rng.next_u64() % 1000) as i64 - 500);
    }
    let fvals2: Vec<f64> = ivals2.iter().map(|&v| v as f64).collect();
    let want_i64 = oracle_agg_i64_i128(&ikeys, &ivals2);

    for budget in [48, 144, 512, 1024] {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 3,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_group_by_i64_sum_count(&ikeys, &fvals2, cfg).unwrap();
        assert_agg_i64_matches_i128(&got, &want_i64, &format!("i64-extremes budget={budget}"));
        assert_dir_clean(parent.path(), "i64-extremes");
    }
}

#[test]
fn redteam_special_float_values_nan_inf_subnormals_signed_zero() {
    let parent = TempSpillDir::create(None).unwrap();
    let cfg = SpillConfig {
        memory_limit_bytes: 96,
        max_partitions: 4,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    let nan_val = f64::from_bits(0x7FF8_0000_0000_0007);
    let sub = f64::from_bits(1);
    let keys = vec![
        1.0, 1.0, // +inf + finite -> +inf
        2.0, 2.0, // -inf + finite -> -inf
        3.0, 3.0, // +inf + -inf -> NaN
        4.0, 4.0, // NaN + finite -> NaN
        5.0, 5.0, // -0.0 + -0.0 -> -0.0
        6.0, 6.0, // -0.0 + +0.0 -> +0.0
        7.0, 7.0, // subnormal + subnormal -> exact 2*sub
        8.0, 8.0, // +inf + NaN -> NaN
    ];
    let vals = vec![
        f64::INFINITY,
        42.0,
        f64::NEG_INFINITY,
        -42.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        nan_val,
        5.0,
        -0.0,
        -0.0,
        -0.0,
        0.0,
        sub,
        sub,
        f64::INFINITY,
        nan_val,
    ];
    let got = spill_group_by_sum_count(&keys, &vals, cfg).unwrap();
    assert_eq!(got.len(), 8);
    assert_eq!(got[0], (1.0, 2, f64::INFINITY));
    assert_eq!(got[1], (2.0, 2, f64::NEG_INFINITY));
    assert!(got[2].2.is_nan(), "+inf + -inf must be NaN");
    assert!(got[3].2.is_nan(), "NaN + finite must be NaN");
    assert_eq!(got[4].2.to_bits(), (-0.0f64).to_bits());
    assert_eq!(got[5].2.to_bits(), (0.0f64).to_bits());
    assert_eq!(got[6].2.to_bits(), (sub + sub).to_bits());
    assert!(got[7].2.is_nan(), "+inf + NaN must be NaN");
    assert_dir_clean(parent.path(), "special-float-values");
}

#[test]
fn redteam_tiny_budget_sweep_collision_skew_and_high_fanout_join() {
    let parent = TempSpillDir::create(None).unwrap();
    let mut rng = Rng(0x1357_9BDF_2468_ACE0u64);

    // Pathological bit-pattern keys: powers of two, shifted integers, heavy hitter key 0.
    let mut keys = Vec::with_capacity(1_600);
    let mut ivals = Vec::with_capacity(1_600);
    for i in 0..800 {
        keys.push(if i % 2 == 0 { -0.0 } else { 0.0 });
        ivals.push((i % 31) as i64 - 15);
    }
    for shift in 0..63u32 {
        let bits = 1u64 << shift;
        keys.push((bits as i64) as f64);
        ivals.push(shift as i64 + 1);
    }
    for i in 0..737 {
        // Multiples of 2^12 and bit-reversed low patterns to hammer weak hashers.
        let v = ((i as u64).reverse_bits() >> 48) as i64;
        keys.push((v * 4096) as f64);
        ivals.push((rng.next_u64() % 500) as i64 - 250);
    }
    let fvals: Vec<f64> = ivals.iter().map(|&v| v as f64).collect();
    let want_agg = oracle_agg_f64_i128(&keys, &ivals);

    let budgets = [
        1, 7, 12, 23, 24, 47, 48, 49, 63, 64, 65, 95, 96, 128, 255, 256, 511, 512, 1024,
    ];
    for &budget in &budgets {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        match spill_group_by_sum_count(&keys, &fvals, cfg) {
            Ok(got) => {
                assert!(budget >= 48, "budget {budget} < 48 B should not succeed");
                assert_agg_f64_matches_i128(&got, &want_agg, &format!("skew-agg budget={budget}"));
            }
            Err(SpillError::MemoryBudgetExceeded { .. }) => {
                assert!(
                    budget < 48,
                    "unexpected MemoryBudgetExceeded at budget={budget}"
                );
            }
            Err(SpillError::MaxRecursionDepthExceeded { .. }) => {
                // Allowed when tiny budget + max_partitions=2 cannot isolate colliding keys.
                assert!(
                    budget <= 256,
                    "unexpected MaxRecursionDepthExceeded at budget={budget}"
                );
            }
            Err(e) => panic!("unexpected error at budget={budget}: {e}"),
        }
        assert_dir_clean(parent.path(), &format!("skew-agg budget={budget}"));
    }

    // M×N duplicate fan-out join (30 left × 25 right per hot key, plus disjoint keys).
    let mut lj = Vec::new();
    let mut rj = Vec::new();
    for k in 0..8 {
        let key = if k == 0 { -0.0 } else { (k as f64) * 1024.0 };
        for _ in 0..12 {
            lj.push(key);
        }
        for _ in 0..10 {
            rj.push(if k == 0 { 0.0 } else { key });
        }
    }
    for k in 100..250 {
        lj.push(k as f64);
    }
    for k in 300..450 {
        rj.push(k as f64);
    }
    // Shuffle both sides deterministically.
    for i in (1..lj.len()).rev() {
        let j = rng.next_usize(i + 1);
        lj.swap(i, j);
    }
    for i in (1..rj.len()).rev() {
        let j = rng.next_usize(i + 1);
        rj.swap(i, j);
    }
    let want_j = oracle_nested_loop_join(&lj, &rj);
    assert_eq!(want_j.len(), 8 * 12 * 10);

    for budget in [1, 63, 64, 512, 1024, 4096] {
        for max_partitions in [2, 8, 256] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let res = spill_hash_join_pairs(&lj, &rj, cfg);
            match res {
                Ok(got) => assert_eq!(
                    got, want_j,
                    "fanout join mismatch budget={budget} parts={max_partitions}"
                ),
                Err(SpillError::MemoryBudgetExceeded { .. }) => {
                    assert!(budget < 1024, "unexpected budget error at {budget}");
                }
                Err(SpillError::MaxRecursionDepthExceeded { .. }) => {
                    assert!(budget < 512, "unexpected depth error at {budget}");
                }
                Err(e) => panic!("unexpected join error budget={budget}: {e}"),
            }
            assert_dir_clean(parent.path(), &format!("fanout join budget={budget}"));
        }
    }
}

#[test]
fn redteam_uncached_fd_path_many_partitions_parity() {
    let parent = TempSpillDir::create(None).unwrap();
    let mut rng = Rng(0xABCD_1234_5678_9EF0u64);
    let n = 1_500usize;
    let keys: Vec<i64> = (0..n)
        .map(|_| (rng.next_u64() % 400) as i64 - 200)
        .collect();
    let ivals: Vec<i64> = (0..n)
        .map(|_| (rng.next_u64() % 200) as i64 - 100)
        .collect();
    let fvals: Vec<f64> = ivals.iter().map(|&v| v as f64).collect();
    let want = oracle_agg_i64_i128(&keys, &ivals);

    // budget=4096, record=24 -> choose_num_partitions=170 > MAX_CACHED_OPEN_FILES(64).
    let cfg = SpillConfig {
        memory_limit_bytes: 4096,
        max_partitions: 256,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    let got = spill_group_by_i64_sum_count(&keys, &fvals, cfg).unwrap();
    assert_agg_i64_matches_i128(&got, &want, "uncached-fd agg");
    assert_dir_clean(parent.path(), "uncached-fd agg");

    // Same for join: budget=4096, record=12 -> 256 partitions > 64 cached handles.
    let lf: Vec<f64> = keys[..400].iter().map(|&k| k as f64).collect();
    let rf: Vec<f64> = keys[200..650].iter().map(|&k| k as f64).collect();
    let want_j = oracle_nested_loop_join(&lf, &rf);
    let cfg_j = SpillConfig {
        memory_limit_bytes: 4096,
        max_partitions: 256,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    let got_j = spill_hash_join_pairs(&lf, &rf, cfg_j).unwrap();
    assert_eq!(got_j, want_j, "uncached-fd join");
    assert_dir_clean(parent.path(), "uncached-fd join");
}

#[test]
fn redteam_radix_sort_gt256_all_bit_classes_and_sibling_reuse() {
    let parent = TempSpillDir::create(None).unwrap();
    let mut rng = Rng(0x0F1E_2D3C_4B5A_6978u64);

    // > 1,000 distinct f64 keys exercising ALL IEEE 754 bit classes (forces MSB radix sort):
    // negative NaNs (including u64::MAX), -inf, negative normals, negative subnormals,
    // -0.0 / +0.0 (bits == 0), positive subnormals, positive normals, +inf, positive NaNs.
    let mut pool = Vec::with_capacity(1_200);
    pool.push(-0.0);
    pool.push(0.0);
    pool.push(f64::NEG_INFINITY);
    pool.push(f64::INFINITY);
    pool.push(-f64::MAX);
    pool.push(f64::MAX);
    pool.push(-f64::MIN_POSITIVE);
    pool.push(f64::MIN_POSITIVE);
    for b in 1u64..=120 {
        pool.push(f64::from_bits(b)); // +subnormal
        pool.push(f64::from_bits(0x8000_0000_0000_0000 | b)); // -subnormal
    }
    for p in 0u64..150 {
        pool.push(f64::from_bits(0x7FF0_0000_0000_0001 + p * 17)); // +sNaN
        pool.push(f64::from_bits(0x7FF8_0000_0000_0000 + p * 31)); // +qNaN
        pool.push(f64::from_bits(0xFFF0_0000_0000_0001 + p * 23)); // -sNaN
        pool.push(f64::from_bits(0xFFF8_0000_0000_0000 + p * 43)); // -qNaN
    }
    pool.push(f64::from_bits(u64::MAX));
    pool.push(f64::from_bits(u64::MAX - 1));
    for i in 0..350 {
        let mag = ((i as f64) + 0.25) * 1e-3 + (rng.next_u64() as f64) * 1e-12;
        pool.push(if i % 2 == 0 { mag } else { -mag });
    }
    // Duplicate some rows and shuffle deterministically so open-addressing + radix sort both get hit.
    let mut fkeys = Vec::with_capacity(pool.len() * 2);
    let mut ivals = Vec::with_capacity(pool.len() * 2);
    for &k in &pool {
        fkeys.push(k);
        ivals.push((rng.next_u64() % 200) as i64 - 100);
        if rng.next_usize(3) == 0 {
            fkeys.push(k);
            ivals.push((rng.next_u64() % 200) as i64 - 100);
        }
    }
    for i in (1..fkeys.len()).rev() {
        let j = rng.next_usize(i + 1);
        fkeys.swap(i, j);
        ivals.swap(i, j);
    }
    let fvals: Vec<f64> = ivals.iter().map(|&v| v as f64).collect();
    let want_f = oracle_agg_f64_i128(&fkeys, &ivals);
    assert!(want_f.len() > 1_000, "must exceed radix sort threshold 256");

    // Both in-memory and tight forced-spill (reusing hoisted AggTable across sibling partitions).
    for budget in [1_024_000usize, 4_096, 1_024] {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 8,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_group_by_sum_count(&fkeys, &fvals, cfg).unwrap();
        assert_agg_f64_matches_i128(&got, &want_f, &format!("radix-f64 budget={budget}"));
        assert_dir_clean(parent.path(), &format!("radix-f64 budget={budget}"));
    }

    // > 1,000 distinct i64 keys spanning full signed 64-bit domain (including sentinel-like 0, -1, MIN, MAX).
    let mut ikeys = vec![i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX];
    for _ in 0..1_100 {
        ikeys.push(rng.next_u64() as i64);
    }
    for i in 0..400 {
        ikeys.push(ikeys[i]); // mix duplicates into full-width keys
    }
    let ivals_i64: Vec<i64> = (0..ikeys.len())
        .map(|_| (rng.next_u64() % 500) as i64 - 250)
        .collect();
    let fvals_i64: Vec<f64> = ivals_i64.iter().map(|&v| v as f64).collect();
    let want_i = oracle_agg_i64_i128(&ikeys, &ivals_i64);
    assert!(want_i.len() > 1_000);

    for budget in [1_024_000usize, 4_096, 1_024] {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 8,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_group_by_i64_sum_count(&ikeys, &fvals_i64, cfg).unwrap();
        assert_agg_i64_matches_i128(&got, &want_i, &format!("radix-i64 budget={budget}"));
        assert_dir_clean(parent.path(), &format!("radix-i64 budget={budget}"));
    }

    // JoinBuildTable dup_lists + sibling reuse + pair radix sort (> 256 pairs across full 0..1000 rows).
    let mut jl = Vec::with_capacity(1_200);
    let mut jr = Vec::with_capacity(1_200);
    // Mix exact 0.0 / -0.0, u64::MAX NaN, unique keys, 2x dup keys, and 20x dup keys.
    for i in 0..600 {
        let key = if i < 20 {
            if i % 2 == 0 {
                -0.0
            } else {
                0.0
            }
        } else if i < 40 {
            f64::from_bits(u64::MAX)
        } else if i < 120 {
            (i / 2) as f64
        } else {
            (10_000 + i) as f64
        };
        jl.push(key);
    }
    for i in 0..600 {
        let key = if i < 15 {
            0.0
        } else if i < 30 {
            f64::from_bits(u64::MAX)
        } else if i < 110 {
            (i / 2) as f64
        } else {
            (10_000 + (599 - (i % 480))) as f64
        };
        jr.push(key);
    }
    for i in (1..jl.len()).rev() {
        let j = rng.next_usize(i + 1);
        jl.swap(i, j);
    }
    for i in (1..jr.len()).rev() {
        let j = rng.next_usize(i + 1);
        jr.swap(i, j);
    }
    let want_j = oracle_nested_loop_join(&jl, &jr);
    assert!(want_j.len() > 1_000, "must exercise pair radix sort");

    for budget in [1_024_000usize, 8_192, 4_096, 2_048] {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 8,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_hash_join_pairs(&jl, &jr, cfg.clone()).unwrap();
        assert_eq!(got, want_j, "dup_lists join budget={budget}");
        assert_dir_clean(parent.path(), &format!("dup_lists join budget={budget}"));

        let got_rev = spill_hash_join_pairs(&jr, &jl, cfg).unwrap();
        let mut want_rev: Vec<(u32, u32)> = want_j.iter().map(|&(l, r)| (r, l)).collect();
        want_rev.sort_unstable();
        assert_eq!(got_rev, want_rev, "dup_lists join rev budget={budget}");
        assert_dir_clean(
            parent.path(),
            &format!("dup_lists join rev budget={budget}"),
        );
    }

    // Cross-partition JoinBuildTable::reset dup_lists budget-poisoning regression (#161):
    // mix heavily duplicated keys with unique keys under a tight 1024 B budget.
    let mut poison_l = Vec::new();
    let mut poison_r = Vec::new();
    for k in 0..16 {
        for _ in 0..8 {
            poison_l.push(k as f64);
        }
        poison_r.push(k as f64);
    }
    for k in 100..220 {
        poison_l.push(k as f64);
        poison_r.push(k as f64);
    }
    let want_poison = oracle_nested_loop_join(&poison_l, &poison_r);
    let got_poison = spill_hash_join_pairs(
        &poison_l,
        &poison_r,
        SpillConfig {
            memory_limit_bytes: 1024,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap();
    assert_eq!(
        got_poison, want_poison,
        "dup_lists cross-partition reset poisoning"
    );
    assert_dir_clean(parent.path(), "dup_lists reset poisoning");
}
