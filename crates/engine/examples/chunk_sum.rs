//! Exact bounded integer fixture. Whole projection and streaming use the same Rul leaves.
use rulite_engine::{run_scalar, ColKind, ColumnBatch, ColumnDef, Engine, Query, Store};
use std::{path::Path, time::Instant};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let dir = Path::new(&args[1]);
    let n: usize = args[2].parse().unwrap();
    assert!((1..=100_000_000).contains(&n));
    if args[3] == "seed" {
        std::fs::create_dir(dir).unwrap();
        let db = Store::open(dir).unwrap();
        db.create_table_with_batch(
            1,
            "events",
            vec![ColumnDef {
                name: "amount".into(),
                kind: ColKind::F64,
            }],
            vec![ColumnBatch::F64(
                (0..n).map(|i| (i % 1024) as f64).collect(),
            )],
        )
        .unwrap();
        return;
    }
    if args.get(4).is_some_and(|s| s == "--cap-check") {
        assert!(
            Vec::<f64>::new().try_reserve_exact(n).is_err(),
            "the process could still allocate the full column"
        );
    }
    let start = Instant::now();
    let q = Query::SumAll { value_col: 0 };
    let size = 65_536;
    let plan = Engine::prepare_sized(size, &q, false).0.unwrap();
    let add = |state: &mut (usize, f64), values: &[f64]| {
        let partial = if values.len() == size {
            run_scalar(&plan, &[values])
        } else {
            let tail = Engine::prepare_sized(values.len(), &q, false).0.unwrap();
            run_scalar(&tail, &[values])
        };
        state.0 += values.len();
        state.1 += partial;
    };
    let (epoch, (count, sum)) = match args[3].as_str() {
        "whole" => {
            let data = Store::read_numeric_projection(dir, 1, &q).unwrap();
            let mut accum = (0, 0.);
            for values in data.inputs[0].chunks(size) {
                add(&mut accum, values);
            }
            (data.epoch, accum)
        }
        "stream" => Store::fold_raw_column(dir, 1, 0, (0, 0.), add).unwrap(),
        _ => panic!("mode must be seed, whole or stream"),
    };
    let ns = start.elapsed().as_nanos();
    let tail = n as u64 % 1024;
    let expected = (n as u64 / 1024) * 1024 * 1023 / 2 + tail * tail.saturating_sub(1) / 2;
    assert_eq!((epoch, count, sum), (1, n, expected as f64));
    println!("{ns} {count} {expected}");
}
