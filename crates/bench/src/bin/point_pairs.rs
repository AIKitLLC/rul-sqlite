//! Q4 on identical rotating keys. Report total nanoseconds per batch.
use rulite_engine::{gen_dataset, Engine};
use std::{hint::black_box, time::Instant};

fn main() {
    const N: usize = 1_000_000;
    const BATCH: usize = 1024;
    let engine = Engine::new(gen_dataset(N));
    let index = engine.pk_index();
    let mut samples = [Vec::new(), Vec::new()];
    let mut out = [None; BATCH];
    for i in 0..108usize {
        let keys: [f64; BATCH] =
            std::array::from_fn(|j| ((731947 + (i * BATCH + j) as u64 * 104729) % N as u64) as f64);
        for mode in [i % 2, 1 - i % 2] {
            let start = Instant::now();
            for (slot, &key) in out.iter_mut().zip(black_box(&keys)) {
                *slot = if mode == 0 {
                    index.point(key)
                } else {
                    engine.point(key)
                };
            }
            let elapsed = start.elapsed().as_nanos();
            for (got, key) in out.iter().zip(keys) {
                assert_eq!(*got, Some(engine.dataset().amount[key as usize]));
            }
            if i >= 8 {
                samples[mode].push(elapsed);
            }
        }
    }
    println!(
        r#"{{"batch":{BATCH},"binary_ns":{:?},"engine_ns":{:?}}}"#,
        samples[0], samples[1]
    );
}
