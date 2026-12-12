//! Alternating comparison for Q3-v2 on dense IDs. Three paths share a Rul SumAll
//! shape and consume the same one-million-row snapshot.
use rulite_engine::{gen_dataset, run_scalar, Engine, Query};
use std::{hint::black_box, time::Instant};
fn main() {
    let engine = Engine::new(gen_dataset(1_000_000));
    let index = engine.pk_index();
    let sum = Engine::prepare_sized(1000, &Query::SumAll { value_col: 2 }, false)
        .0
        .unwrap();
    let tile = rulite_engine::TileSum::prepare(1000).unwrap();
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for i in 0..1032usize {
        let a = (i * 104729 + 500000) % 999001;
        let expected = index.amounts[a..a + 1000].iter().sum::<f64>();
        for mode in [i % 3, (i + 1) % 3, (i + 2) % 3] {
            let (lo, hi) = black_box((a as f64, (a + 1000) as f64));
            let t = Instant::now();
            let (l, h) = if mode == 0 {
                index.range_bounds(lo, hi)
            } else {
                engine.range_bounds(lo, hi)
            };
            let v = &index.amounts[l..h];
            let result = black_box(if mode == 2 {
                tile.execute(v).unwrap()
            } else {
                run_scalar(&sum, &[v])
            });
            let ns = t.elapsed().as_nanos();
            assert_eq!((l, h, result), (a, a + 1000, expected));
            if i >= 32 {
                samples[mode].push(ns);
            }
        }
    }
    println!(
        r#"{{"binary_ns":{:?},"dense_ns":{:?},"tile_ns":{:?}}}"#,
        samples[0], samples[1], samples[2]
    );
}
