//! Aggressive differential, edge-case, stability, and scale tests for
//! radix-partitioned `build_pk_index` and `build_code_index` (#47).

use rulite_columns::{Dataset, SplitMix64};
use rulite_index::{build_code_index, build_pk_index};

fn oracle_pk(ds: &Dataset) -> (Vec<f64>, Vec<f64>) {
    let mut order: Vec<usize> = (0..ds.n).collect();
    order.sort_by(|&a, &b| ds.id[a].partial_cmp(&ds.id[b]).unwrap());
    let ids = order.iter().map(|&i| ds.id[i]).collect();
    let amounts = order.iter().map(|&i| ds.amount[i]).collect();
    (ids, amounts)
}

fn oracle_code(col: &[f64]) -> (Vec<f64>, Vec<usize>) {
    let mut order: Vec<usize> = (0..col.len()).collect();
    order.sort_by(|&a, &b| col[a].partial_cmp(&col[b]).unwrap().then(a.cmp(&b)));
    let codes = order.iter().map(|&i| col[i]).collect();
    (codes, order)
}

fn assert_bits_eq(got: &[f64], want: &[f64], label: &str) {
    assert_eq!(got.len(), want.len(), "{label}: length mismatch");
    for (i, (a, b)) in got.iter().zip(want).enumerate() {
        assert_eq!(
            a.to_bits(),
            b.to_bits(),
            "{label}: row {i} bit mismatch ({a} vs {b})"
        );
    }
}

#[test]
fn radix_pk_and_code_match_oracle_across_distributions() {
    for &n in &[0usize, 1, 2, 17, 1023, 1024, 1025, 4097, 50_000] {
        let mut rng = SplitMix64(0x47_0001 ^ n as u64);

        // 1. Shuffled unique integer IDs.
        let mut id: Vec<f64> = (0..n).map(|i| i as f64).collect();
        for i in (1..n).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            id.swap(i, j);
        }
        let amount: Vec<f64> = (0..n).map(|i| (i * 13 + 7) as f64).collect();
        let ds = Dataset {
            n,
            id,
            category: vec![0.0; n],
            amount,
        };
        let (want_ids, want_amts) = oracle_pk(&ds);
        let pk = build_pk_index(&ds);
        assert_bits_eq(&pk.ids, &want_ids, &format!("shuffled-{n}-ids"));
        assert_bits_eq(&pk.amounts, &want_amts, &format!("shuffled-{n}-amts"));

        // Spot-check lookups on shuffled index.
        if n > 0 {
            for probe in [0usize, n / 2, n - 1] {
                let target = ds.id[probe];
                assert_eq!(pk.point(target), Some(ds.amount[probe]));
            }
            assert_eq!(pk.point(-1.0), None);
            assert_eq!(pk.point(n as f64), None);
        }

        // 2. Reverse-sorted IDs.
        let rev = Dataset {
            n,
            id: (0..n).rev().map(|i| i as f64).collect(),
            category: vec![0.0; n],
            amount: (0..n).map(|i| i as f64).collect(),
        };
        let (want_ids, want_amts) = oracle_pk(&rev);
        let pk_rev = build_pk_index(&rev);
        assert_bits_eq(&pk_rev.ids, &want_ids, &format!("rev-{n}-ids"));
        assert_bits_eq(&pk_rev.amounts, &want_amts, &format!("rev-{n}-amts"));

        // 3. Heavy duplicates (stability check: equal keys must preserve row order).
        let dup_codes: Vec<f64> = (0..n).map(|_| (rng.next_u64() % 17) as f64).collect();
        let (want_codes, want_rows) = oracle_code(&dup_codes);
        let cidx = build_code_index(&dup_codes);
        assert_bits_eq(&cidx.codes, &want_codes, &format!("dup-code-{n}"));
        assert_eq!(cidx.rows, want_rows, "dup-code-{n} stability mismatch");

        // 4. All equal keys (constant pass skipping).
        let eq_codes = vec![7.0; n];
        let cidx_eq = build_code_index(&eq_codes);
        assert_eq!(cidx_eq.rows, (0..n).collect::<Vec<_>>());
    }
}

#[test]
fn radix_handles_extreme_ieee_floats_and_signed_zero_stability() {
    let palette = [
        f64::NEG_INFINITY,
        f64::MIN,
        -1_000_000.5,
        -1.0,
        -f64::MIN_POSITIVE,
        -f64::from_bits(1), // largest-magnitude negative subnormal? no smallest magnitude
        -f64::from_bits(0x000f_ffff_ffff_ffff),
        -0.0,
        0.0,
        f64::from_bits(1),
        f64::from_bits(0x000f_ffff_ffff_ffff),
        f64::MIN_POSITIVE,
        0.125,
        1.0,
        1_000_000.5,
        f64::MAX,
        f64::INFINITY,
    ];
    let n = 4096usize;
    let mut rng = SplitMix64(0xDEAD_BEEF_47);
    let id: Vec<f64> = (0..n)
        .map(|_| palette[(rng.next_u64() as usize) % palette.len()])
        .collect();
    let amount: Vec<f64> = (0..n).map(|i| i as f64).collect();
    let ds = Dataset {
        n,
        id: id.clone(),
        category: vec![0.0; n],
        amount,
    };

    let (want_ids, want_amts) = oracle_pk(&ds);
    let pk = build_pk_index(&ds);
    // Bit-exact including -0.0 vs +0.0 stability!
    assert_bits_eq(&pk.ids, &want_ids, "extreme-ieee-ids");
    assert_bits_eq(&pk.amounts, &want_amts, "extreme-ieee-amts");

    let (want_codes, want_rows) = oracle_code(&id);
    let cidx = build_code_index(&id);
    assert_bits_eq(&cidx.codes, &want_codes, "extreme-ieee-codes");
    assert_eq!(cidx.rows, want_rows, "extreme-ieee-code-rows");
}

#[test]
fn radix_handles_high_entropy_64bit_all_8_bytes_varying() {
    let n = 20_000usize;
    let mut rng = SplitMix64(0x8888_4747);
    let id: Vec<f64> = (0..n)
        .map(|_| {
            // Finite random doubles across positive and negative ranges.
            loop {
                let v = f64::from_bits(rng.next_u64());
                if !v.is_nan() {
                    return v;
                }
            }
        })
        .collect();
    let amount: Vec<f64> = (0..n).map(|i| (i as f64) * 0.5).collect();
    let ds = Dataset {
        n,
        id,
        category: vec![0.0; n],
        amount,
    };
    let (want_ids, want_amts) = oracle_pk(&ds);
    let pk = build_pk_index(&ds);
    assert_bits_eq(&pk.ids, &want_ids, "all-8-bytes-ids");
    assert_bits_eq(&pk.amounts, &want_amts, "all-8-bytes-amts");
}

#[test]
#[should_panic(expected = "NaN")]
fn radix_rejects_nan_in_large_input() {
    let mut col = vec![1.0f64; 2048];
    col[1500] = f64::NAN;
    let _ = build_code_index(&col);
}

#[test]
#[should_panic]
fn radix_rejects_nan_in_small_input() {
    let mut col = vec![1.0f64; 16];
    col[7] = f64::NAN;
    let _ = build_code_index(&col);
}

#[test]
fn radix_pk_range_and_point_exact_on_shuffled_200k() {
    let n = 200_000usize;
    let mut rng = SplitMix64(0x200_047);
    let mut id: Vec<f64> = (0..n).map(|i| i as f64).collect();
    for i in (1..n).rev() {
        let j = (rng.next_u64() as usize) % (i + 1);
        id.swap(i, j);
    }
    let amount: Vec<f64> = id.iter().map(|&x| x * 3.0 + 1.0).collect();
    let ds = Dataset {
        n,
        id,
        category: vec![0.0; n],
        amount,
    };
    let pk = build_pk_index(&ds);
    assert!(pk.ids.windows(2).all(|w| w[0] < w[1]));
    for probe in [0u64, 1, 999, 54_321, 123_456, 199_999] {
        assert_eq!(pk.point(probe as f64), Some(probe as f64 * 3.0 + 1.0));
    }
    let (s, e) = pk.range_bounds(10_000.0, 20_000.0);
    assert_eq!(e - s, 10_000);
    assert_eq!(pk.ids[s], 10_000.0);
    assert_eq!(pk.ids[e - 1], 19_999.0);
}
