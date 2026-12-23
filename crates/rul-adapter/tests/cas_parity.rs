//! Bit-exact parity and fail-closed regression tests comparing `rul::cas`
//! intrinsics (`f42c7730`) against `rulite-kernels` and exact references.

use std::collections::{HashMap, HashSet};

use rul::cas::{
    exec_count_distinct_sorted_f64, exec_group_by_segmented_f64, exec_hash_join_pairs_f64,
    exec_hash_join_sum_i64, exec_set_membership_f64, GROUP_BY_ERR_MISMATCH, GROUP_BY_ERR_OVERFLOW,
    GROUP_BY_ERR_UNSORTED, HASH_JOIN_ERR_MISMATCH, HASH_JOIN_ERR_OVERFLOW,
    SET_MEMBERSHIP_ERR_OVERFLOW,
};
use rulite_kernels::{count_distinct, filter_agg_in, group_by_codes, hash_join_pairs};

#[test]
fn hash_join_pairs_f64_parity_and_edge_keys() {
    let left = [0.0, -0.0, 1.5, f64::NAN, f64::INFINITY, 2.0, 2.0, 9.0];
    let right = [-0.0, 2.0, f64::NAN, 1.5, f64::INFINITY, 2.0, 7.0];

    let mut out_l = vec![0i64; 32];
    let mut out_r = vec![0i64; 32];
    let n = exec_hash_join_pairs_f64(&left, &right, &mut out_l, &mut out_r);
    assert!(n >= 0);

    let mut cas_pairs: Vec<(u32, u32)> = (0..n as usize)
        .map(|i| (out_l[i] as u32, out_r[i] as u32))
        .collect();
    cas_pairs.sort_unstable();

    // Exclude NaN on the kernel side because `rulite_kernels::hash_join_pairs`
    // assumes stored columns never contain NaN (SQLite stores NaN as NULL).
    let left_no_nan: Vec<f64> = left
        .iter()
        .map(|&v| if v.is_nan() { 1e300 } else { v })
        .collect();
    let right_no_nan: Vec<f64> = right
        .iter()
        .map(|&v| if v.is_nan() { -1e300 } else { v })
        .collect();
    let jp = hash_join_pairs(&left_no_nan, &right_no_nan);
    let mut kern_pairs: Vec<(u32, u32)> = jp.left.into_iter().zip(jp.right).collect();
    kern_pairs.sort_unstable();

    assert_eq!(cas_pairs, kern_pairs);

    // Fail-closed overflow and buffer mismatch.
    let mut tiny_l = [0i64; 2];
    let mut tiny_r = [0i64; 2];
    assert_eq!(
        exec_hash_join_pairs_f64(&left, &right, &mut tiny_l, &mut tiny_r),
        HASH_JOIN_ERR_OVERFLOW
    );
    let mut mismatched = [0i64; 3];
    assert_eq!(
        exec_hash_join_pairs_f64(&left, &right, &mut tiny_l, &mut mismatched),
        HASH_JOIN_ERR_MISMATCH
    );
}

#[test]
fn set_membership_f64_parity_and_overflow() {
    let col = [0.0, 3.0, 5.0, 1.0, 3.0, 7.0, -0.0, 2.0, 5.0];
    let set_vals = [-0.0, 3.0, 5.0, 3.0]; // duplicate + -0.0 canonicalization
    let code_set: HashSet<u32> = [0, 3, 5].into_iter().collect();

    let mut out_idx = vec![0i64; col.len()];
    let n = exec_set_membership_f64(&col, &set_vals, &mut out_idx);
    assert!(n >= 0);

    let mut count = 0i64;
    let mut sum = 0.0f64;
    let mut min: Option<f64> = None;
    let mut max: Option<f64> = None;
    for &idx in &out_idx[..n as usize] {
        let v = col[idx as usize] + 10.0;
        count += 1;
        sum += v;
        min = Some(min.map_or(v, |m| m.min(v)));
        max = Some(max.map_or(v, |m| m.max(v)));
    }
    let vals: Vec<f64> = col.iter().map(|&c| c + 10.0).collect();
    let agg = filter_agg_in(&col, &code_set, &vals);
    assert_eq!(count, agg.count);
    assert_eq!(sum.to_bits(), agg.sum.to_bits());
    assert_eq!(min.map(f64::to_bits), agg.min.map(f64::to_bits));
    assert_eq!(max.map(f64::to_bits), agg.max.map(f64::to_bits));

    // NaN never matches in `rul::cas`.
    let with_nan = [f64::NAN, 3.0];
    let set_nan = [f64::NAN, 3.0];
    let m = exec_set_membership_f64(&with_nan, &set_nan, &mut out_idx);
    assert_eq!(m, 1);
    assert_eq!(out_idx[0], 1);

    let mut tiny = [0i64; 1];
    assert_eq!(
        exec_set_membership_f64(&col, &set_vals, &mut tiny),
        SET_MEMBERSHIP_ERR_OVERFLOW
    );
}

#[test]
fn count_distinct_sorted_f64_parity_and_errors() {
    let sorted = [-0.0, 0.0, 1.0, 1.0, 2.0, 5.0, 5.0, 5.0, 10.0];
    assert_eq!(
        exec_count_distinct_sorted_f64(&sorted),
        count_distinct(&sorted)
    );
    assert_eq!(exec_count_distinct_sorted_f64(&[]), 0);
    assert_eq!(
        exec_count_distinct_sorted_f64(&[1.0, 3.0, 2.0]),
        GROUP_BY_ERR_UNSORTED
    );
    assert_eq!(
        exec_count_distinct_sorted_f64(&[1.0, f64::NAN]),
        GROUP_BY_ERR_MISMATCH
    );
}

#[test]
fn group_by_segmented_f64_parity_and_errors() {
    let keys = [-0.0, 0.0, 1.0, 1.0, 1.0, 3.0, 3.0, 7.0];
    let vals = [1.5, 2.25, 10.0, -3.5, 4.125, 8.0, 2.0, 9.5];

    let cap = 8;
    let mut ok = vec![0.0; cap];
    let mut oc = vec![0i64; cap];
    let mut os = vec![0.0; cap];
    let mut omn = vec![0.0; cap];
    let mut omx = vec![0.0; cap];

    let g =
        exec_group_by_segmented_f64(&keys, &vals, &mut ok, &mut oc, &mut os, &mut omn, &mut omx);
    assert_eq!(g, 4);

    let kern_rows = group_by_codes(&keys, &vals);
    assert_eq!(kern_rows.len(), g as usize);
    for (i, (code, cnt, sum)) in kern_rows.iter().enumerate() {
        assert_eq!(ok[i].to_bits(), (*code as f64).to_bits());
        assert_eq!(oc[i], *cnt);
        assert_eq!(os[i].to_bits(), sum.to_bits());
    }

    assert_eq!(
        exec_group_by_segmented_f64(
            &[2.0, 1.0],
            &[1.0, 2.0],
            &mut ok,
            &mut oc,
            &mut os,
            &mut omn,
            &mut omx,
        ),
        GROUP_BY_ERR_UNSORTED
    );
    assert_eq!(
        exec_group_by_segmented_f64(
            &keys,
            &vals,
            &mut ok[..2],
            &mut oc[..2],
            &mut os[..2],
            &mut omn[..2],
            &mut omx[..2],
        ),
        GROUP_BY_ERR_OVERFLOW
    );
    assert_eq!(
        exec_group_by_segmented_f64(
            &[f64::NAN],
            &[1.0],
            &mut ok,
            &mut oc,
            &mut os,
            &mut omn,
            &mut omx,
        ),
        GROUP_BY_ERR_MISMATCH
    );
}

#[test]
fn hash_join_sum_i64_shifted_keys_rul113_regression() {
    // High-bit / power-of-two-stride keys historically collided badly under raw
    // multiplicative masking before SplitMix64 (`rul#113`).
    let n = 4096usize;
    let keys_left: Vec<i64> = (0..n as i64).map(|i| (i << 32) ^ (1i64 << 20)).collect();
    let vals_left: Vec<i64> = (0..n as i64).map(|i| (i * 37) % 1000 - 500).collect();
    let keys_right: Vec<i64> = (0..n as i64)
        .filter(|i| i % 2 == 0)
        .map(|i| (i << 32) ^ (1i64 << 20))
        .collect();

    let cas_sum = exec_hash_join_sum_i64(&keys_left, &vals_left, &keys_right);

    let mut ref_map: HashMap<i64, i64> = HashMap::with_capacity(n);
    for (&k, &v) in keys_left.iter().zip(vals_left.iter()) {
        *ref_map.entry(k).or_insert(0) += v;
    }
    let ref_sum: i64 = keys_right
        .iter()
        .filter_map(|k| ref_map.get(k))
        .copied()
        .sum();

    assert_eq!(cas_sum, ref_sum);
}
