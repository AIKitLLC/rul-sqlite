//! Emit exact IEEE-754 results for comparison with the real wasm module.
use rulite_engine::{build_program, group_by_parallel, Pred, Query};
use rulite_rul::run_scalar_workers;
fn main() {
    let n = 4_194_307;
    let x: Vec<f64> = (0..n)
        .map(|i| [1e12, -0.1, -1e12, 0.2, 0.3, -0.7, 0.4][i % 7])
        .collect();
    let keys: Vec<u8> = (0..n).map(|i| (i % 16) as u8).collect();
    let mut reference = None;
    for threads in [1, 8, 16] {
        let run = |q| {
            let p = build_program(n, &q, threads != 1).0.unwrap();
            run_scalar_workers(&p, &[&x], threads)
        };
        let mut values = vec![
            run(Query::SumAll { value_col: 2 }),
            run(Query::AvgAll { value_col: 2 }) / n as f64,
            run(Query::FilterAgg {
                filter_col: 2,
                pred: Pred::Gt,
                thr: 0.,
                count: false,
            }),
        ];
        values.extend(group_by_parallel(&keys, &x, threads).1);
        let bits: Vec<_> = values.iter().map(|x| x.to_bits()).collect();
        assert_eq!(reference.get_or_insert_with(|| bits.clone()), &bits);
    }
    for bits in reference.unwrap() {
        println!("{bits:016x}");
    }
}
