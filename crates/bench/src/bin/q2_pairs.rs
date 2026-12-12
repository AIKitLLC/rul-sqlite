//! Persistent Q2 worker. Stdin selects the original or packed Rul plan.
//! Only query execution and the two-value result allocation are timed.
use rulite_engine::{build_zone_map, gen_dataset, run_scalar_zm, Engine, Pred, Query};
use std::{hint::black_box, io, time::Instant};

fn main() {
    let engine = Engine::new(gen_dataset(1_000_000));
    let ds = engine.dataset();
    let filter = |count| Query::FilterAgg {
        filter_col: 2,
        pred: Pred::Gt,
        thr: 9900.,
        count,
    };
    let mut old_setup = vec![];
    let mut new_setup = vec![];
    let old = || {
        let total = engine.prepare(&filter(false), false).0.unwrap();
        let count = engine.prepare(&filter(true), false).1.unwrap();
        let filtered = engine.inputs(&filter(false), None);
        (count, total, filtered, build_zone_map(&ds.amount))
    };
    let new = || engine.prepare_amount_gt(9900.).unwrap();
    let (count, total, filtered, zones) = old();
    let plan = new();
    assert!(plan.is_packed());
    for i in 0..16 {
        for j in [i % 2, 1 - i % 2] {
            let start = Instant::now();
            if j == 0 {
                let p = black_box(old());
                old_setup.push(start.elapsed().as_nanos());
                drop(p);
            } else {
                let p = black_box(new());
                new_setup.push(start.elapsed().as_nanos());
                drop(p);
            }
        }
    }
    println!(r#"{{"before":{old_setup:?},"after":{new_setup:?}}}"#);
    for line in io::stdin().lines() {
        let cmd = line.unwrap();
        let before = match cmd.as_str() {
            "before" => true,
            "after" => false,
            _ => panic!("bad mode"),
        };
        let t = Instant::now();
        let row = black_box(if before {
            vec![
                run_scalar_zm(&count, &filtered, &zones),
                run_scalar_zm(&total, &filtered, &zones),
            ]
        } else {
            let (n, sum) = plan.execute();
            vec![n as f64, sum]
        });
        let ns = t.elapsed().as_nanos();
        assert_eq!(row, [10118., 100677934.]);
        println!(r#"{{"ns":{ns},"row":{row:?}}}"#);
    }
}
