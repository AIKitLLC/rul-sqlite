//! NYC Green Taxi microbenchmark on the normalized cents/payment projection.
//! scripts/bench_compare/tlc.py supplies the independent reference.
use rulite_engine::{group_by_single_pass, run_scalar, AmountGt, Engine, Query};
use rulite_interchange::{import_parquet, import_parquet_file};
use rulite_store::Store;
use std::{env, fs::File, hint::black_box, path::Path, time::Instant};

fn exact(x: f64) -> i64 {
    assert!(x.abs() < (1u64 << 53) as f64 && x.fract() == 0.);
    x as i64
}

fn main() {
    let args: Vec<_> = env::args().collect();
    let start = Instant::now();
    let store = Store::open(Path::new(&args[2])).unwrap();
    let file = File::open(&args[1]).unwrap();
    match args[3].as_str() {
        "buffered" => import_parquet(&store, 1, "rides", file),
        "file" => import_parquet_file(&store, 1, "rides", file),
        _ => panic!("bad reader"),
    }
    .unwrap();
    let load = start.elapsed().as_nanos();
    let table = store.reader().table(1).unwrap();
    let amounts = table.columns[0].as_f64();
    let n = amounts.len();
    let payments: Vec<_> = table.columns[1]
        .as_f64()
        .iter()
        .map(|&x| {
            assert!((0.0..=5.0).contains(&x) && x.fract() == 0.);
            x as u8
        })
        .collect();
    let plan = |q| Engine::prepare_sized(n, &q, false).0.unwrap();
    let sum = plan(Query::SumAll { value_col: 2 });
    let min = plan(Query::MinMaxAll {
        value_col: 2,
        max: false,
    });
    let max = plan(Query::MinMaxAll {
        value_col: 2,
        max: true,
    });
    let high = AmountGt::prepare(amounts, 7000.).unwrap();
    let positive = AmountGt::prepare(amounts, 0.).unwrap();
    let setup = start.elapsed().as_nanos() - load;
    println!("{load} {setup}");
    for i in 0..5 {
        let start = Instant::now();
        let result = match i {
            0 => vec![n as i64, exact(run_scalar(&sum, &[amounts]))],
            1 | 3 => {
                let (c, s) = if i == 1 {
                    high.execute()
                } else {
                    positive.execute()
                };
                vec![c as i64, exact(s)]
            }
            2 => vec![
                exact(run_scalar(&min, &[amounts])),
                exact(run_scalar(&max, &[amounts])),
            ],
            _ => {
                let (counts, sums) = group_by_single_pass(&payments, amounts);
                (0..16)
                    .filter(|&k| counts[k] > 0)
                    .flat_map(|k| [k as i64, counts[k], exact(sums[k])])
                    .collect()
            }
        };
        let ns = start.elapsed().as_nanos();
        println!("{ns} {:?}", black_box(result));
    }
}
