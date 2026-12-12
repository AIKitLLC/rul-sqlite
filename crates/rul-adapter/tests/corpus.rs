use rul::engine::{execute_tier0_interpreter, RuntimeValue};
use rulite_frames::{Pred, Query};
use rulite_rul::{
    assemble_rul, build_program, frame_hash, run_assembled, run_scalar, PlanCache, PlanKey,
};
use std::fs;

#[test]
fn differential_corpus() {
    let mut paths: Vec<_> = fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/corpus"))
        .unwrap()
        .map(|p| p.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rl"))
        .collect();
    paths.sort();
    assert!(paths.len() >= 12);
    for path in paths {
        let source = fs::read_to_string(&path).unwrap();
        let header: Vec<_> = source.lines().next().unwrap().split_whitespace().collect();
        let ["#", op, data, want] = header[..] else {
            panic!("{path:?}")
        };
        let input: Vec<f64> = data
            .split(',')
            .filter(|s| *s != "-")
            .map(|s| s.parse().unwrap())
            .collect();
        let inputs: &[&[f64]] = &[&input];
        let result = assemble_rul(&source).and_then(|p| run_assembled(&p, inputs));
        if want.starts_with("RUL-") {
            let err = result.unwrap_err();
            assert!(err.starts_with(&format!("[{want}]")), "{path:?} {err}");
            assert!(rulite_rul::ERROR_CATALOG
                .lines()
                .any(|l| l.starts_with(want)));
            continue;
        }
        let q = match op {
            "sum" => Query::SumAll { value_col: 2 },
            "gt" | "eq" => Query::FilterAgg {
                filter_col: 2,
                pred: if op == "gt" { Pred::Gt } else { Pred::Eq },
                thr: 1.,
                count: false,
            },
            _ => panic!("{path:?}"),
        };
        let program = assemble_rul(&source).unwrap();
        let RuntimeValue::Scalar(oracle) =
            execute_tier0_interpreter(&program, inputs).unwrap().output
        else {
            panic!("{path:?}")
        };
        let check = |v: f64| {
            assert!(
                v.to_bits() == oracle.to_bits() || (v.is_nan() && oracle.is_nan()),
                "{path:?} {v} vs {oracle}"
            )
        };
        check(want.parse().unwrap());
        check(result.unwrap());
        let mut cache = PlanCache::new();
        let key = PlanKey {
            frame_hash: frame_hash(&q),
            n: input.len() as u32,
            mc: false,
            schema_epoch: 1,
            dataset_version: 1,
        };
        for _ in 0..2 {
            let p = cache
                .get_or_build(key, || build_program(input.len(), &q, false))
                .0
                .unwrap();
            check(run_scalar(&p, inputs));
        }
        assert_eq!((cache.verifications, cache.hits), (1, 1));
    }
}
