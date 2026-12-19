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
// Unroll 4-way with four independent integer count tables to break store-to-load
// forwarding stalls on skewed/repeated keys, while updating `sums` in strict
// row order so non-integer floating-point results remain bit-identical (#271).
#[inline(never)]
fn scan<K: Copy + Into<u32>>(keys: &[K], values: &[f64]) -> Groups {
    let mut c0 = [0i64; 16];
    let mut c1 = [0i64; 16];
    let mut c2 = [0i64; 16];
    let mut c3 = [0i64; 16];
    let mut sums = [0.; 16];
    let n = values.len();
    let keys = &keys[..n];
    let chunks = n / 4;
    for i in 0..chunks {
        let base = i * 4;
        let k0 = keys[base].into() as usize;
        let k1 = keys[base + 1].into() as usize;
        let k2 = keys[base + 2].into() as usize;
        let k3 = keys[base + 3].into() as usize;
        let v0 = values[base];
        let v1 = values[base + 1];
        let v2 = values[base + 2];
        let v3 = values[base + 3];
        c0[k0] += 1;
        c1[k1] += 1;
        c2[k2] += 1;
        c3[k3] += 1;
        sums[k0] += v0;
        sums[k1] += v1;
        sums[k2] += v2;
        sums[k3] += v3;
    }
    for i in (chunks * 4)..n {
        let k = keys[i].into() as usize;
        c0[k] += 1;
        sums[k] += values[i];
    }
    let mut counts = [0i64; 16];
    for g in 0..16 {
        counts[g] = c0[g] + c1[g] + c2[g] + c3[g];
    }
    (counts, sums)
}

#[inline(never)]
fn scan_i32(keys: &[i32], values: &[f64]) -> Groups {
    let mut c0 = [0i64; 16];
    let mut c1 = [0i64; 16];
    let mut c2 = [0i64; 16];
    let mut c3 = [0i64; 16];
    let mut sums = [0.; 16];
    let n = values.len();
    let keys = &keys[..n];
    let check = |k: i32| -> usize {
        assert!((0..16).contains(&k), "category key {k} out of range 0..16");
        k as usize
    };
    let chunks = n / 4;
    for i in 0..chunks {
        let base = i * 4;
        let k0 = check(keys[base]);
        let k1 = check(keys[base + 1]);
        let k2 = check(keys[base + 2]);
        let k3 = check(keys[base + 3]);
        let v0 = values[base];
        let v1 = values[base + 1];
        let v2 = values[base + 2];
        let v3 = values[base + 3];
        c0[k0] += 1;
        c1[k1] += 1;
        c2[k2] += 1;
        c3[k3] += 1;
        sums[k0] += v0;
        sums[k1] += v1;
        sums[k2] += v2;
        sums[k3] += v3;
    }
    for i in (chunks * 4)..n {
        let k = check(keys[i]);
        c0[k] += 1;
        sums[k] += values[i];
    }
    let mut counts = [0i64; 16];
    for g in 0..16 {
        counts[g] = c0[g] + c1[g] + c2[g] + c3[g];
    }
    (counts, sums)
}

#[allow(dead_code)]
pub fn reduce_i32(keys: &[i32], values: &[f64], workers: usize) -> Groups {
    const BLOCK: usize = 65536;
    let n = values.len();
    if n <= BLOCK {
        return scan_i32(keys, values);
    }
    let (kl, kr) = keys.split_at(n / 2);
    let (vl, vr) = values.split_at(n / 2);
    #[cfg(not(target_arch = "wasm32"))]
    if workers > 1 {
        return std::thread::scope(|scope| {
            let left = scope.spawn(|| reduce_i32(kl, vl, workers / 2));
            let right = reduce_i32(kr, vr, workers - workers / 2);
            join(left.join().unwrap(), right)
        });
    }
    let _ = workers;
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
    const BLOCK: usize = 65536;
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
    const BLOCK: usize = 65536;
    let n = values.len();
    if n <= BLOCK {
        return scan(keys, values);
    }
    let (kl, kr) = keys.split_at(n / 2);
    let (vl, vr) = values.split_at(n / 2);
    #[cfg(not(target_arch = "wasm32"))]
    if workers > 1 {
        return std::thread::scope(|scope| {
            let left = scope.spawn(|| reduce(kl, vl, workers / 2));
            let right = reduce(kr, vr, workers - workers / 2);
            join(left.join().unwrap(), right)
        });
    }
    let _ = workers;
    join(reduce(kl, vl, 1), reduce(kr, vr, 1))
}

#[cfg(test)]
mod tests {
    use super::*;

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
