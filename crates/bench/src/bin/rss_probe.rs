//! One process per phase, so peak RSS never leaks across phases.
use rulite_engine::{gen_dataset, hash_join_pairs, run_scalar, Engine, Query};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
use std::{env, path::Path};
fn main() {
    let args: Vec<_> = env::args().collect();
    let dir = Path::new(&args[1]);
    let n: usize = args[2].parse().unwrap();
    assert!((1..=1_000_000).contains(&n));
    match args[3].as_str() {
        "write" => {
            let store = Store::open(dir).unwrap();
            store
                .create_table(
                    1,
                    "events",
                    vec![ColumnDef {
                        name: "amount".into(),
                        kind: ColKind::F64,
                    }],
                    vec![],
                )
                .unwrap();
            store
                .append(
                    1,
                    vec![ColumnBatch::F64((0..n).map(|i| i as f64).collect())],
                )
                .unwrap();
        }
        "open" => {
            let store = Store::open(dir).unwrap();
            let reader = store.reader();
            let table = reader.table(1).unwrap();
            assert_eq!(table.rows(), n);
            assert!(table.columns[0]
                .as_f64()
                .iter()
                .enumerate()
                .all(|(i, x)| *x == i as f64));
        }
        "scan" => {
            let engine = Engine::new(gen_dataset(n));
            let query = Query::SumAll { value_col: 2 };
            let expected = engine.dataset().amount.iter().sum::<f64>();
            let (program, _) = engine.prepare(&query, false);
            assert_eq!(
                run_scalar(&program.unwrap(), &engine.inputs(&query, None)),
                expected
            );
            assert_eq!(engine.pk_index().amounts, engine.dataset().amount);
        }
        "join" => {
            let left: Vec<_> = (0..n).map(|i| (i % 1024) as f64).collect();
            let right: Vec<_> = (0..4096).map(|i| (i % 1024) as f64).collect();
            let pairs = hash_join_pairs(&left, &right);
            assert_eq!(pairs.left.len(), 4 * n);
            assert_eq!(pairs.right.len(), 4 * n);
            for (i, (&a, &b)) in pairs.left.iter().zip(&pairs.right).enumerate() {
                assert_eq!(a as usize, i / 4);
                assert_eq!(b as usize, (i / 4) % 1024 + 1024 * (i % 4));
            }
        }
        _ => panic!("expected write, open, scan or join"),
    }
}
