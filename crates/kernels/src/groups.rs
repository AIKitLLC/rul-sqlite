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
#[inline(never)]
fn scan<K: Copy + Into<u32>>(keys: &[K], values: &[f64]) -> Groups {
    let mut counts = [0i64; 16];
    let mut sums = [0.; 16];
    let keys = &keys[..values.len()];
    let (kchunks, krem) = keys.as_chunks::<4>();
    let (vchunks, vrem) = values.as_chunks::<4>();
    for (kc, vc) in kchunks.iter().zip(vchunks) {
        let k0 = kc[0].into() as usize;
        let k1 = kc[1].into() as usize;
        let k2 = kc[2].into() as usize;
        let k3 = kc[3].into() as usize;
        counts[k0] += 1;
        sums[k0] += vc[0];
        counts[k1] += 1;
        sums[k1] += vc[1];
        counts[k2] += 1;
        sums[k2] += vc[2];
        counts[k3] += 1;
        sums[k3] += vc[3];
    }
    for (&key, &value) in krem.iter().zip(vrem) {
        let k = key.into() as usize;
        counts[k] += 1;
        sums[k] += value;
    }
    (counts, sums)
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
