//! Reproducible interleaved A/B benchmark & bit-exact parity harness comparing
//! `rul::cas` (`f42c7730`) intrinsics against `rulite-kernels` (and a std
//! `HashMap` reference for `exec_hash_join_sum_i64`).
//!
//! Run in release mode:
//!   cargo run --locked --release -p rulite-rul --example rul_cas_ab -- --iters 15

use std::collections::{HashMap, HashSet};
use std::env;
use std::hint::black_box;
use std::time::Instant;

use rul::cas::{
    exec_count_distinct_sorted_f64, exec_group_by_segmented_f64, exec_hash_join_pairs_f64,
    exec_hash_join_sum_i64, exec_set_membership_f64,
};
use rulite_kernels::{
    agg_over_indices, count_distinct, filter_agg_in, group_by_codes, group_by_single_pass,
    hash_join_pairs,
};

struct Stats {
    cold_us: f64,
    median_us: f64,
    min_us: f64,
    max_us: f64,
}

fn summarize(samples_us: &[f64]) -> Stats {
    let cold_us = samples_us[0];
    let mut sorted = samples_us.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    let median_us = if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    };
    Stats {
        cold_us,
        median_us,
        min_us: sorted[0],
        max_us: sorted[sorted.len() - 1],
    }
}

/// Runs `a` and `b` interleaved (AB, BA, AB, BA, ...) for `iters` iterations
/// each to cancel thermal/scheduler drift.
fn bench_interleaved<F, G>(iters: usize, mut a: F, mut b: G) -> (Stats, Stats)
where
    F: FnMut(),
    G: FnMut(),
{
    let mut ta = Vec::with_capacity(iters);
    let mut tb = Vec::with_capacity(iters);
    for i in 0..iters {
        if i % 2 == 0 {
            let t0 = Instant::now();
            a();
            ta.push(t0.elapsed().as_secs_f64() * 1e6);
            let t1 = Instant::now();
            b();
            tb.push(t1.elapsed().as_secs_f64() * 1e6);
        } else {
            let t1 = Instant::now();
            b();
            tb.push(t1.elapsed().as_secs_f64() * 1e6);
            let t0 = Instant::now();
            a();
            ta.push(t0.elapsed().as_secs_f64() * 1e6);
        }
    }
    (summarize(&ta), summarize(&tb))
}

fn print_row(name: &str, cas: &Stats, kern: &Stats, parity: &str) {
    let speedup = kern.median_us / cas.median_us;
    println!(
        "| {name} | {cas_c:.1} | {cas_m:.1} ({cas_lo:.1}–{cas_hi:.1}) | {k_c:.1} | {k_m:.1} ({k_lo:.1}–{k_hi:.1}) | {speedup:.2}× | {parity} |",
        cas_c = cas.cold_us,
        cas_m = cas.median_us,
        cas_lo = cas.min_us,
        cas_hi = cas.max_us,
        k_c = kern.cold_us,
        k_m = kern.median_us,
        k_lo = kern.min_us,
        k_hi = kern.max_us,
    );
}

fn next_u64(state: &mut u64) -> u64 {
    // Deterministic SplitMix64 generator.
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn main() {
    let mut iters = 15usize;
    let args: Vec<String> = env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--iters") {
        if let Some(v) = args.get(pos + 1).and_then(|s| s.parse::<usize>().ok()) {
            iters = v.max(3);
        }
    }

    println!("# rul::cas vs rulite-kernels A/B Benchmark (iters={iters}, interleaved, µs)");
    println!("| Workload | cas cold | cas median (min–max) | baseline cold | baseline median (min–max) | cas speedup (base/cas) | Parity |");
    println!("|---|---:|---:|---:|---:|---:|---|");

    // 1. Hash join pairs (balanced, right-small, left-small)
    for (label, n_left, n_right, dom) in [
        (
            "hash_join_pairs balanced (L=20k, R=20k, dom=10k)",
            20_000usize,
            20_000usize,
            10_000u64,
        ),
        (
            "hash_join_pairs right-small (L=50k, R=1k, dom=2k)",
            50_000,
            1_000,
            2_000,
        ),
        (
            "hash_join_pairs left-small (L=1k, R=50k, dom=2k)",
            1_000,
            50_000,
            2_000,
        ),
    ] {
        let mut s = 0xDEAD_BEEF_1234_5678u64;
        let left: Vec<f64> = (0..n_left)
            .map(|_| (next_u64(&mut s) % dom) as f64)
            .collect();
        let right: Vec<f64> = (0..n_right)
            .map(|_| (next_u64(&mut s) % dom) as f64)
            .collect();

        let kp = hash_join_pairs(&left, &right);
        let cap = kp.len().max(1);
        let mut out_l = vec![0i64; cap];
        let mut out_r = vec![0i64; cap];
        let cas_n = exec_hash_join_pairs_f64(&left, &right, &mut out_l, &mut out_r);
        assert!(
            cas_n >= 0 && cas_n as usize == kp.len(),
            "{label}: count mismatch"
        );

        let mut p_cas: Vec<(u32, u32)> = (0..cas_n as usize)
            .map(|i| (out_l[i] as u32, out_r[i] as u32))
            .collect();
        let mut p_kern: Vec<(u32, u32)> = kp.left.into_iter().zip(kp.right).collect();
        p_cas.sort_unstable();
        p_kern.sort_unstable();
        assert_eq!(p_cas, p_kern, "{label}: pair mismatch");

        let (cas_st, kern_st) = bench_interleaved(
            iters,
            || {
                let n = exec_hash_join_pairs_f64(
                    black_box(&left),
                    black_box(&right),
                    black_box(&mut out_l),
                    black_box(&mut out_r),
                );
                black_box(n);
            },
            || {
                let jp = hash_join_pairs(black_box(&left), black_box(&right));
                black_box(jp.len());
            },
        );
        print_row(label, &cas_st, &kern_st, "PASS (exact pairs)");
    }

    // 2. Set membership (100k rows, 64-element IN set, both cold set-build and prebuilt HashSet)
    {
        let n = 100_000usize;
        let mut s = 0xCAFE_BABE_0001_0002u64;
        let codes: Vec<f64> = (0..n).map(|_| (next_u64(&mut s) % 1024) as f64).collect();
        let vals: Vec<f64> = (0..n).map(|i| ((i * 17) % 10_000 + 1) as f64).collect();
        let set_f64: Vec<f64> = (0..64).map(|i| (i * 16) as f64).collect();
        let prebuilt_set: HashSet<u32> = (0..64).map(|i| (i * 16) as u32).collect();

        let mut out_idx = vec![0i64; n];
        let mut gathered_u32 = vec![0u32; n];
        let m = exec_set_membership_f64(&codes, &set_f64, &mut out_idx);
        assert!(m >= 0);
        for (dst, &src) in gathered_u32.iter_mut().zip(out_idx[..m as usize].iter()) {
            *dst = src as u32;
        }
        let cas_agg = agg_over_indices(&gathered_u32[..m as usize], &vals);
        let kern_agg = filter_agg_in(&codes, &prebuilt_set, &vals);
        assert_eq!(cas_agg.count, kern_agg.count);
        assert_eq!(cas_agg.sum.to_bits(), kern_agg.sum.to_bits());
        assert_eq!(
            cas_agg.min.map(f64::to_bits),
            kern_agg.min.map(f64::to_bits)
        );
        assert_eq!(
            cas_agg.max.map(f64::to_bits),
            kern_agg.max.map(f64::to_bits)
        );

        let (cas_st, kern_cold_st) = bench_interleaved(
            iters,
            || {
                let m = exec_set_membership_f64(
                    black_box(&codes),
                    black_box(&set_f64),
                    black_box(&mut out_idx),
                );
                let mut sum = 0.0f64;
                let mut mn = f64::INFINITY;
                let mut mx = f64::NEG_INFINITY;
                for &idx in &out_idx[..m as usize] {
                    let v = vals[idx as usize];
                    sum += v;
                    if v < mn {
                        mn = v;
                    }
                    if v > mx {
                        mx = v;
                    }
                }
                black_box((m, sum, mn, mx));
            },
            || {
                let hs: HashSet<u32> = set_f64.iter().map(|&x| x as u32).collect();
                let agg = filter_agg_in(black_box(&codes), black_box(&hs), black_box(&vals));
                black_box(agg.sum);
            },
        );
        print_row(
            "set_membership+agg (100k, |S|=64, cold build)",
            &cas_st,
            &kern_cold_st,
            "PASS (bit-exact)",
        );

        let (cas_st2, kern_warm_st) = bench_interleaved(
            iters,
            || {
                let m = exec_set_membership_f64(
                    black_box(&codes),
                    black_box(&set_f64),
                    black_box(&mut out_idx),
                );
                let mut sum = 0.0f64;
                let mut mn = f64::INFINITY;
                let mut mx = f64::NEG_INFINITY;
                for &idx in &out_idx[..m as usize] {
                    let v = vals[idx as usize];
                    sum += v;
                    if v < mn {
                        mn = v;
                    }
                    if v > mx {
                        mx = v;
                    }
                }
                black_box((m, sum, mn, mx));
            },
            || {
                let agg = filter_agg_in(
                    black_box(&codes),
                    black_box(&prebuilt_set),
                    black_box(&vals),
                );
                black_box(agg.sum);
            },
        );
        print_row(
            "set_membership+agg (100k, |S|=64, prebuilt HashSet)",
            &cas_st2,
            &kern_warm_st,
            "PASS (bit-exact)",
        );
    }

    // 3. Count distinct (sorted input only for rul::cas)
    {
        let n = 100_000usize;
        let mut s = 0x1357_9BDF_2468_ACE0u64;
        let mut sorted: Vec<f64> = (0..n).map(|_| (next_u64(&mut s) % 4_096) as f64).collect();
        sorted.sort_by(f64::total_cmp);
        assert_eq!(
            exec_count_distinct_sorted_f64(&sorted),
            count_distinct(&sorted)
        );
        let (cas_st, kern_st) = bench_interleaved(
            iters,
            || {
                black_box(exec_count_distinct_sorted_f64(black_box(&sorted)));
            },
            || {
                black_box(count_distinct(black_box(&sorted)));
            },
        );
        print_row(
            "count_distinct (100k sorted, 4k distinct)",
            &cas_st,
            &kern_st,
            "PASS (exact)",
        );
    }

    // 4. Segmented group-by (sorted input) vs group_by_single_pass (16 groups) & group_by_codes (1024 groups)
    {
        let n = 100_000usize;
        let vals: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();

        // 16 groups
        let keys16_f64: Vec<f64> = (0..n).map(|i| (i * 16 / n) as f64).collect();
        let keys16_u8: Vec<u8> = keys16_f64.iter().map(|&v| v as u8).collect();
        let mut ok = vec![0.0; 16];
        let mut oc = vec![0i64; 16];
        let mut os = vec![0.0; 16];
        let mut omn = vec![0.0; 16];
        let mut omx = vec![0.0; 16];
        let g = exec_group_by_segmented_f64(
            &keys16_f64,
            &vals,
            &mut ok,
            &mut oc,
            &mut os,
            &mut omn,
            &mut omx,
        );
        let (kc, ks) = group_by_single_pass(&keys16_u8, &vals);
        assert_eq!(g, 16);
        for i in 0..16 {
            assert_eq!(oc[i], kc[i]);
            assert_eq!(os[i].to_bits(), ks[i].to_bits());
        }
        let (cas_st, kern_st) = bench_interleaved(
            iters,
            || {
                let g = exec_group_by_segmented_f64(
                    black_box(&keys16_f64),
                    black_box(&vals),
                    black_box(&mut ok),
                    black_box(&mut oc),
                    black_box(&mut os),
                    black_box(&mut omn),
                    black_box(&mut omx),
                );
                black_box((g, os[0]));
            },
            || {
                let r = group_by_single_pass(black_box(&keys16_u8), black_box(&vals));
                black_box(r.1[0]);
            },
        );
        print_row(
            "group_by 16 groups (100k sorted vs single_pass u8)",
            &cas_st,
            &kern_st,
            "PASS (bit-exact)",
        );

        // 1024 groups
        let keys1k_f64: Vec<f64> = (0..n).map(|i| (i * 1024 / n) as f64).collect();
        let mut ok = vec![0.0; 1024];
        let mut oc = vec![0i64; 1024];
        let mut os = vec![0.0; 1024];
        let mut omn = vec![0.0; 1024];
        let mut omx = vec![0.0; 1024];
        let g = exec_group_by_segmented_f64(
            &keys1k_f64,
            &vals,
            &mut ok,
            &mut oc,
            &mut os,
            &mut omn,
            &mut omx,
        );
        let krows = group_by_codes(&keys1k_f64, &vals);
        assert_eq!(g as usize, krows.len());
        for (i, &(c, cnt, sum)) in krows.iter().enumerate() {
            assert_eq!(ok[i].to_bits(), (c as f64).to_bits());
            assert_eq!(oc[i], cnt);
            assert_eq!(os[i].to_bits(), sum.to_bits());
        }
        let (cas_st, kern_st) = bench_interleaved(
            iters,
            || {
                let g = exec_group_by_segmented_f64(
                    black_box(&keys1k_f64),
                    black_box(&vals),
                    black_box(&mut ok),
                    black_box(&mut oc),
                    black_box(&mut os),
                    black_box(&mut omn),
                    black_box(&mut omx),
                );
                black_box((g, os[0]));
            },
            || {
                let r = group_by_codes(black_box(&keys1k_f64), black_box(&vals));
                black_box(r.len());
            },
        );
        print_row(
            "group_by 1024 groups (100k sorted vs group_by_codes)",
            &cas_st,
            &kern_st,
            "PASS (bit-exact)",
        );
    }

    // 5. Fused hash_join_sum_i64 (including shifted keys from rul#113) vs std HashMap<i64, i64>
    {
        let n_left = 50_000usize;
        let n_right = 50_000usize;
        let mut s = 0xABCD_EF01_2345_6789u64;
        let keys_left: Vec<i64> = (0..n_left)
            .map(|_| ((next_u64(&mut s) % 25_000) as i64) << 20)
            .collect();
        let vals_left: Vec<i64> = (0..n_left)
            .map(|i| ((i as i64) * 31) % 10_000 + 1)
            .collect();
        let keys_right: Vec<i64> = (0..n_right)
            .map(|_| ((next_u64(&mut s) % 25_000) as i64) << 20)
            .collect();

        let ref_fn = |kl: &[i64], vl: &[i64], kr: &[i64]| -> i64 {
            let mut m: HashMap<i64, i64> = HashMap::with_capacity(kl.len());
            for (&k, &v) in kl.iter().zip(vl.iter()) {
                *m.entry(k).or_insert(0) = m.get(&k).copied().unwrap_or(0).wrapping_add(v);
            }
            let mut acc = 0i64;
            for k in kr {
                if let Some(&v) = m.get(k) {
                    acc = acc.wrapping_add(v);
                }
            }
            acc
        };

        let cas_sum = exec_hash_join_sum_i64(&keys_left, &vals_left, &keys_right);
        let ref_sum = ref_fn(&keys_left, &vals_left, &keys_right);
        assert_eq!(cas_sum, ref_sum, "hash_join_sum_i64 mismatch");

        let (cas_st, ref_st) = bench_interleaved(
            iters,
            || {
                black_box(exec_hash_join_sum_i64(
                    black_box(&keys_left),
                    black_box(&vals_left),
                    black_box(&keys_right),
                ));
            },
            || {
                black_box(ref_fn(
                    black_box(&keys_left),
                    black_box(&vals_left),
                    black_box(&keys_right),
                ));
            },
        );
        print_row(
            "hash_join_sum_i64 shifted <<20 (50k x 50k vs HashMap)",
            &cas_st,
            &ref_st,
            "PASS (exact i64)",
        );
    }
}
