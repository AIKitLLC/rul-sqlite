//! Canonical partials for the 16-bucket frame in native and wasm.
type Groups = ([i64; 16], [f64; 16]);

fn join(mut a: Groups, b: Groups) -> Groups {
    for i in 0..16 {
        a.0[i] += b.0[i];
        a.1[i] += b.1[i];
    }
    a
}

pub fn reduce<K: Copy + Sync + Into<u32>>(keys: &[K], values: &[f64], workers: usize) -> Groups {
    const BLOCK: usize = 8192;
    let n = values.len();
    if n <= BLOCK {
        let mut counts = [0; 16];
        let mut sums = [0.; 16];
        for (i, &v) in values.iter().enumerate() {
            let key = keys[i].into() as usize;
            counts[key] += 1;
            sums[key] += v;
        }
        return (counts, sums);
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
