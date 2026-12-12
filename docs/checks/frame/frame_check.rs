//! Prepared Q1, Q2 and Q5 on a deterministic million-event fixture.
use rulite_engine::{
    build_zone_map, gen_dataset, group_by_single_pass, run_scalar, run_scalar_zm, Engine, Pred,
    Query,
};

use std::{hint::black_box, time::Instant};
fn main() {
    let engine = Engine::new(gen_dataset(1_000_000));
    let ds = engine.dataset();
    let sum = Query::SumAll { value_col: 2 };
    let full = engine.prepare(&sum, false).0.unwrap();
    let inputs = engine.inputs(&sum, None);
    let filter = |count| Query::FilterAgg {
        filter_col: 2,
        pred: Pred::Gt,
        thr: 9900.,
        count,
    };
    let total = engine.prepare(&filter(false), false).0.unwrap();
    let count = engine.prepare(&filter(true), false).1.unwrap();
    let q = filter(false);
    let filtered = engine.inputs(&q, None);
    let zones = build_zone_map(&ds.amount);

    let categories = engine.categories_u8();
    for _ in std::io::stdin().lines() {
        for i in 0..7 {
            let t = Instant::now();
            let a = run_scalar(black_box(&full), &inputs);
            let x = t.elapsed().as_nanos();
            let t = Instant::now();
            let b = run_scalar_zm(black_box(&count), &filtered, &zones);
            let c = run_scalar_zm(black_box(&total), &filtered, &zones);
            let y = t.elapsed().as_nanos();
            let t = Instant::now();
            let (n, v) = group_by_single_pass(black_box(&categories), &ds.amount);
            let z = t.elapsed().as_nanos();
            assert_eq!((ds.n, a, b, c), (1000000, 5005159729., 10118., 100677934.));
            for k in 0..16 {
                assert_eq!(
                    n[k] as usize,
                    [
                        62224, 62643, 62547, 62944, 62620, 62743, 62032, 62578, 62720, 62383,
                        62603, 62054, 62602, 62066, 62837, 62404
                    ][k]
                );
                assert_eq!(
                    v[k] as usize,
                    [
                        311426644, 312252266, 312855991, 315073581, 314504923, 313820791,
                        310841732, 313956532, 313646972, 313297760, 313300900, 310639678,
                        313118688, 311066867, 314055310, 311301094
                    ][k]
                );
            }
            if i >= 2 {
                println!("{x} {y} {z}");
            }
        }
    }
}
