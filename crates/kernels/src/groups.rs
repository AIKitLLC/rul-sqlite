//! Canonical partials for the 16-bucket frame in native and wasm.
type Groups = ([i64; 16], [f64; 16]);

fn join(mut a: Groups, b: Groups) -> Groups {
    for i in 0..16 {
        a.0[i] += b.0[i];
        a.1[i] += b.1[i];
    }
    a
}

// Keep the hot loop independent of the scoped-thread machinery.
// Unroll 4-way with four independent `u32` count tables (safe because leaves
// have `n <= BLOCK = 65_536`, halving stack footprint to 256 B vs 512 B) to
// break store-to-load forwarding stalls on skewed/repeated keys, while updating
// `sums` in strict row order so non-integer floating-point results remain
// bit-identical (#271).
#[inline(never)]
fn scan<K: Copy + Into<u32>>(keys: &[K], values: &[f64]) -> Groups {
    let mut c0 = [0u32; 16];
    let mut c1 = [0u32; 16];
    let mut c2 = [0u32; 16];
    let mut c3 = [0u32; 16];
    let mut sums = [0.; 16];
    let n = values.len();
    debug_assert!(n <= BLOCK);
    let keys = &keys[..n];
    let (key_chunks, key_rem) = keys.as_chunks::<4>();
    let (val_chunks, val_rem) = values.as_chunks::<4>();
    for (kc, vc) in key_chunks.iter().zip(val_chunks.iter()) {
        let k0 = kc[0].into() as usize;
        let k1 = kc[1].into() as usize;
        let k2 = kc[2].into() as usize;
        let k3 = kc[3].into() as usize;
        c0[k0] += 1;
        c1[k1] += 1;
        c2[k2] += 1;
        c3[k3] += 1;
        sums[k0] += vc[0];
        sums[k1] += vc[1];
        sums[k2] += vc[2];
        sums[k3] += vc[3];
    }
    for (&key, &val) in key_rem.iter().zip(val_rem.iter()) {
        let k = key.into() as usize;
        c0[k] += 1;
        sums[k] += val;
    }
    let mut counts = [0i64; 16];
    for g in 0..16 {
        counts[g] = c0[g] as i64 + c1[g] as i64 + c2[g] as i64 + c3[g] as i64;
    }
    (counts, sums)
}

#[inline(never)]
fn scan_i32(keys: &[i32], values: &[f64]) -> Groups {
    let mut c0 = [0u32; 16];
    let mut c1 = [0u32; 16];
    let mut c2 = [0u32; 16];
    let mut c3 = [0u32; 16];
    let mut sums = [0.; 16];
    let n = values.len();
    debug_assert!(n <= BLOCK);
    let keys = &keys[..n];
    let check = |k: i32| -> usize {
        assert!((0..16).contains(&k), "category key {k} out of range 0..16");
        k as usize
    };
    let (key_chunks, key_rem) = keys.as_chunks::<4>();
    let (val_chunks, val_rem) = values.as_chunks::<4>();
    for (kc, vc) in key_chunks.iter().zip(val_chunks.iter()) {
        let k0 = check(kc[0]);
        let k1 = check(kc[1]);
        let k2 = check(kc[2]);
        let k3 = check(kc[3]);
        c0[k0] += 1;
        c1[k1] += 1;
        c2[k2] += 1;
        c3[k3] += 1;
        sums[k0] += vc[0];
        sums[k1] += vc[1];
        sums[k2] += vc[2];
        sums[k3] += vc[3];
    }
    for (&key, &val) in key_rem.iter().zip(val_rem.iter()) {
        let k = check(key);
        c0[k] += 1;
        sums[k] += val;
    }
    let mut counts = [0i64; 16];
    for g in 0..16 {
        counts[g] = c0[g] as i64 + c1[g] as i64 + c2[g] as i64 + c3[g] as i64;
    }
    (counts, sums)
}

const BLOCK: usize = 65536;

#[cfg(not(target_arch = "wasm32"))]
fn collect_leaf_ranges(lo: usize, hi: usize, out: &mut Vec<(usize, usize)>) {
    if hi - lo <= BLOCK {
        out.push((lo, hi));
        return;
    }
    let mid = lo + (hi - lo) / 2;
    collect_leaf_ranges(lo, mid, out);
    collect_leaf_ranges(mid, hi, out);
}

#[cfg(not(target_arch = "wasm32"))]
fn fold_leaf_shape(lo: usize, hi: usize, cursor: &mut usize, partials: &[Groups]) -> Groups {
    if hi - lo <= BLOCK {
        let g = partials[*cursor];
        *cursor += 1;
        return g;
    }
    let mid = lo + (hi - lo) / 2;
    let left = fold_leaf_shape(lo, mid, cursor, partials);
    let right = fold_leaf_shape(mid, hi, cursor, partials);
    join(left, right)
}

#[cfg(not(target_arch = "wasm32"))]
fn reduce_parallel_leaves(
    n: usize,
    workers: usize,
    eval_leaf: &(impl Fn(usize, usize) -> Groups + Sync),
) -> Groups {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut ranges = Vec::with_capacity((n / BLOCK).saturating_mul(2).max(2));
    collect_leaf_ranges(0, n, &mut ranges);
    let num_leaves = ranges.len();
    let w = workers.min(num_leaves);
    let next = AtomicUsize::new(0);
    let worker_chunks: Vec<Vec<(usize, Groups)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(w - 1);
        for _ in 1..w {
            handles.push(scope.spawn(|| {
                let mut local = Vec::with_capacity(num_leaves / w + 8);
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= num_leaves {
                        break;
                    }
                    let (lo, hi) = ranges[idx];
                    local.push((idx, eval_leaf(lo, hi)));
                }
                local
            }));
        }
        let mut main_local = Vec::with_capacity(num_leaves / w + 8);
        loop {
            let idx = next.fetch_add(1, Ordering::Relaxed);
            if idx >= num_leaves {
                break;
            }
            let (lo, hi) = ranges[idx];
            main_local.push((idx, eval_leaf(lo, hi)));
        }
        let mut all = Vec::with_capacity(w);
        all.push(main_local);
        for h in handles {
            all.push(h.join().unwrap());
        }
        all
    });
    let mut partials = vec![([0i64; 16], [0.0f64; 16]); num_leaves];
    for chunk in worker_chunks {
        for (idx, g) in chunk {
            partials[idx] = g;
        }
    }
    let mut cursor = 0usize;
    let result = fold_leaf_shape(0, n, &mut cursor, &partials);
    debug_assert_eq!(cursor, num_leaves);
    result
}

#[allow(dead_code)]
pub fn reduce_i32(keys: &[i32], values: &[f64], workers: usize) -> Groups {
    let n = values.len();
    if n <= BLOCK {
        return scan_i32(keys, values);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if workers > 1 {
        return reduce_parallel_leaves(n, workers, &|lo, hi| {
            scan_i32(&keys[lo..hi], &values[lo..hi])
        });
    }
    let _ = workers;
    let (kl, kr) = keys.split_at(n / 2);
    let (vl, vr) = values.split_at(n / 2);
    join(reduce_i32(kl, vl, 1), reduce_i32(kr, vr, 1))
}

/// Canonical balanced-tree reduction for an arbitrary number of groups.
///
/// Same split shape as [`reduce`]: the row range is halved until a block
/// of at most 65 536 rows remains, a block is scanned in row order, and
/// partials are joined pairwise. The summation order for a group therefore
/// depends only on the row count — never on the number of groups, the
/// chunking, or the core count — and for `n_groups <= 16` the per-group
/// sums are bit-identical to [`reduce`]. This removes the sequential
/// fallback the WASM `group_by` needed for >16 groups (#271).
///
/// Cost: O(n + (n / 65 536) * n_groups) time, O(n_groups * log(n / 65 536))
/// partial space on the recursion stack.
// Used through the #[path] inclusion of this file in the WASM crate
// (wasm/src/lib.rs group_by); the kernels lib itself has no caller yet.
#[allow(dead_code)]
pub fn reduce_wide<K: Copy + Into<u32>>(
    keys: &[K],
    values: &[f64],
    n_groups: usize,
) -> (Vec<i64>, Vec<f64>) {
    let n = values.len();
    if n <= BLOCK {
        let mut counts = vec![0i64; n_groups];
        let mut sums = vec![0f64; n_groups];
        for (&key, &value) in keys[..n].iter().zip(values) {
            let k = key.into() as usize;
            counts[k] += 1;
            sums[k] += value;
        }
        return (counts, sums);
    }
    let (kl, kr) = keys.split_at(n / 2);
    let (vl, vr) = values.split_at(n / 2);
    let (mut cl, mut sl) = reduce_wide(kl, vl, n_groups);
    let (cr, sr) = reduce_wide(kr, vr, n_groups);
    for i in 0..n_groups {
        cl[i] += cr[i];
        sl[i] += sr[i];
    }
    (cl, sl)
}

pub fn reduce<K: Copy + Sync + Into<u32>>(keys: &[K], values: &[f64], workers: usize) -> Groups {
    let n = values.len();
    if n <= BLOCK {
        return scan(keys, values);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if workers > 1 {
        return reduce_parallel_leaves(n, workers, &|lo, hi| scan(&keys[lo..hi], &values[lo..hi]));
    }
    let _ = workers;
    let (kl, kr) = keys.split_at(n / 2);
    let (vl, vr) = values.split_at(n / 2);
    join(reduce(kl, vl, 1), reduce(kr, vr, 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_work_stealing_is_bit_identical_for_non_integer_f64() {
        // Test asymmetric tree shapes (2*BLOCK+1, 3*BLOCK+7, 4*BLOCK+13) with
        // non-integer f64 values that are sensitive to summation order.
        for &n in &[BLOCK + 1, 2 * BLOCK + 1, 3 * BLOCK + 7, 4 * BLOCK + 13] {
            let keys_u8: Vec<u8> = (0..n).map(|i| ((i * 7 + 3) % 16) as u8).collect();
            let keys_i32: Vec<i32> = keys_u8.iter().map(|&k| k as i32).collect();
            let values: Vec<f64> = (0..n)
                .map(|i| ((i % 97) as f64) / 97.0 + if i % 11 == 0 { 1e9 } else { -1e-3 })
                .collect();
            let (c1, s1) = reduce(&keys_u8, &values, 1);
            let (ci1, si1) = reduce_i32(&keys_i32, &values, 1);
            assert_eq!(c1, ci1);
            for g in 0..16 {
                assert_eq!(s1[g].to_bits(), si1[g].to_bits());
            }
            for &w in &[2, 4, 8, 10] {
                let (cw, sw) = reduce(&keys_u8, &values, w);
                let (ciw, siw) = reduce_i32(&keys_i32, &values, w);
                assert_eq!(cw, c1, "u8 counts mismatch n={n} w={w}");
                assert_eq!(ciw, c1, "i32 counts mismatch n={n} w={w}");
                for g in 0..16 {
                    assert_eq!(
                        sw[g].to_bits(),
                        s1[g].to_bits(),
                        "u8 sum mismatch n={n} w={w} g={g}"
                    );
                    assert_eq!(
                        siw[g].to_bits(),
                        s1[g].to_bits(),
                        "i32 sum mismatch n={n} w={w} g={g}"
                    );
                }
            }
        }
    }

    // #271 acceptance: for non-integer amounts the wide reduction must be
    // bit-identical to the canonical 16-bucket tree where they overlap,
    // and its per-group order must not change when the group count does.
    #[test]
    fn reduce_wide_matches_reduce_for_16_groups_over_block_boundary() {
        let n = 70_000; // > BLOCK, so both paths build a tree
        let keys: Vec<u32> = (0..n).map(|i| (i % 16) as u32).collect();
        let values: Vec<f64> = (0..n).map(|i| (i % 97) as f64 / 97.0).collect();
        let (counts, sums) = reduce(&keys, &values, 1);
        let (wcounts, wsums) = reduce_wide(&keys, &values, 16);
        assert_eq!(counts.as_slice(), &wcounts[..]);
        for (a, b) in sums.iter().zip(&wsums) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn reduce_wide_17_groups_over_block_boundary() {
        // The >16 case that used to fall back to sequential accumulation:
        // counts must be exact and the result deterministic across calls.
        let n = 70_000;
        let values: Vec<f64> = (0..n).map(|i| (i % 97) as f64 / 97.0).collect();
        let k17: Vec<u32> = (0..n).map(|i| (i % 17) as u32).collect();
        let (counts, sums) = reduce_wide(&k17, &values, 17);
        assert_eq!(counts.iter().sum::<i64>(), n as i64);
        assert_eq!(counts[0], (0..n).filter(|i| i % 17 == 0).count() as i64);
        let (_, sums2) = reduce_wide(&k17, &values, 17);
        for (a, b) in sums.iter().zip(&sums2) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn reduce_wide_counts_and_sums_small() {
        let keys: Vec<u32> = vec![0, 20, 20, 1, 20];
        let values: Vec<f64> = vec![1.5, 2.0, 0.5, 4.0, 1.0];
        let (counts, sums) = reduce_wide(&keys, &values, 21);
        assert_eq!(counts[20], 3);
        assert_eq!(sums[20], 3.5);
        assert_eq!(counts[0], 1);
        assert_eq!(sums[1], 4.0);
    }
}
