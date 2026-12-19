//! Aggressive exactness, bit-identity, boundary, and narrow-key (`u8`/`i32`)
//! stress tests for `rulite-kernels` group-by (#46).

use rulite_kernels::{
    group_by_i32_parallel, group_by_i32_single_pass, group_by_parallel, group_by_single_pass,
};

struct SplitMix64(u64);
impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn oracle_tree(keys: &[u8], values: &[f64]) -> ([i64; 16], [f64; 16]) {
    const BLOCK: usize = 65_536;
    let n = values.len();
    if n <= BLOCK {
        let mut counts = [0i64; 16];
        let mut sums = [0.0f64; 16];
        for (&k, &v) in keys[..n].iter().zip(values) {
            counts[k as usize] += 1;
            sums[k as usize] += v;
        }
        return (counts, sums);
    }
    let (kl, kr) = keys.split_at(n / 2);
    let (vl, vr) = values.split_at(n / 2);
    let (mut cl, mut sl) = oracle_tree(kl, vl);
    let (cr, sr) = oracle_tree(kr, vr);
    for i in 0..16 {
        cl[i] += cr[i];
        sl[i] += sr[i];
    }
    (cl, sl)
}

#[test]
fn groupby_u8_bit_identical_across_block_boundaries_and_threads() {
    let mut rng = SplitMix64(0x46_BEEF);
    for &n in &[
        0usize, 1, 3, 4, 5, 15, 16, 17, 65_535, 65_536, 65_537, 131_073,
    ] {
        let keys: Vec<u8> = (0..n).map(|_| (rng.next_u64() % 16) as u8).collect();
        // Deliberately non-integer values so ANY change in f64 addition order fails!
        let vals: Vec<f64> = (0..n)
            .map(|i| ((i % 97) as f64 + 0.3) / 97.0 + if i % 13 == 0 { 1e-6 } else { 0.0 })
            .collect();
        let (wc, ws) = oracle_tree(&keys, &vals);
        let (c1, s1) = group_by_single_pass(&keys, &vals);
        assert_eq!(c1, wc, "counts n={n}");
        for g in 0..16 {
            assert_eq!(s1[g].to_bits(), ws[g].to_bits(), "bits n={n} g={g}");
        }
        for threads in [2usize, 4, 8] {
            let (ct, st) = group_by_parallel(&keys, &vals, threads);
            assert_eq!(ct, wc, "par counts n={n} t={threads}");
            for g in 0..16 {
                assert_eq!(
                    st[g].to_bits(),
                    ws[g].to_bits(),
                    "par bits n={n} t={threads} g={g}"
                );
            }
        }
    }
}

#[test]
fn groupby_u8_skewed_single_bucket_and_all_equal_collisions() {
    // Stress store-to-load forwarding on hot single bucket (every row hits bucket 7).
    let n = 200_000usize;
    let keys = vec![7u8; n];
    let vals: Vec<f64> = (0..n).map(|i| (1 + (i % 1000)) as f64).collect();
    let want_sum: f64 = vals.iter().sum();
    let (c, s) = group_by_single_pass(&keys, &vals);
    assert_eq!(c[7], n as i64);
    assert_eq!(s[7].to_bits(), want_sum.to_bits());
    for g in 0..16 {
        if g != 7 {
            assert_eq!(c[g], 0);
            assert_eq!(s[g].to_bits(), 0.0f64.to_bits());
        }
    }
    let keys_i32 = vec![7i32; n];
    let (ci, si) = group_by_i32_single_pass(&keys_i32, &vals);
    assert_eq!(ci, c);
    for g in 0..16 {
        assert_eq!(si[g].to_bits(), s[g].to_bits());
    }
}

#[test]
fn groupby_i32_matches_u8_bit_for_bit() {
    let mut rng = SplitMix64(0x46_1320);
    for &n in &[0usize, 1, 4, 17, 65_536, 131_073] {
        let ku8: Vec<u8> = (0..n).map(|_| (rng.next_u64() % 16) as u8).collect();
        let ki32: Vec<i32> = ku8.iter().map(|&k| k as i32).collect();
        let vals: Vec<f64> = (0..n).map(|i| ((i % 97) as f64 + 0.1) / 97.0).collect();
        let (cu, su) = group_by_single_pass(&ku8, &vals);
        let (ci, si) = group_by_i32_single_pass(&ki32, &vals);
        assert_eq!(ci, cu);
        for g in 0..16 {
            assert_eq!(si[g].to_bits(), su[g].to_bits());
        }
        let (cpi, spi) = group_by_i32_parallel(&ki32, &vals, 4);
        assert_eq!(cpi, cu);
        for g in 0..16 {
            assert_eq!(spi[g].to_bits(), su[g].to_bits());
        }
    }
}

#[test]
#[should_panic(expected = "out of range")]
fn groupby_i32_rejects_negative_key() {
    let _ = group_by_i32_single_pass(&[0, -1, 2, 3], &[1.0, 2.0, 3.0, 4.0]);
}

#[test]
#[should_panic(expected = "out of range")]
fn groupby_i32_rejects_key_16() {
    let _ = group_by_i32_single_pass(&[0, 1, 2, 16], &[1.0, 2.0, 3.0, 4.0]);
}
