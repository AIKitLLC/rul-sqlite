use rulite_engine::{gen_dataset, Engine};

#[test]
fn dense_bounds_follow_snapshot_changes() {
    let mut engine = Engine::new(gen_dataset(11));
    for ids in [
        vec![1., 0., 2., 3.],
        vec![0., 0.5, 2., 3.],
        vec![],
        vec![0., 1., 2.],
        vec![1., 2., 3.],
    ] {
        let mut ds = gen_dataset(ids.len());
        ds.id = ids;
        engine.set_dataset(ds);
        let bounds = [
            f64::NEG_INFINITY,
            -1.,
            -0.,
            0.3,
            0.5,
            1.,
            1.5,
            2.,
            3.,
            4.,
            f64::INFINITY,
            f64::NAN,
        ];
        for lo in bounds {
            for hi in bounds {
                let (start, end) = engine.range_bounds(lo, hi);
                assert_eq!((start, end), engine.pk_index().range_bounds(lo, hi));
                let expected: Vec<_> = engine
                    .pk_index()
                    .ids
                    .iter()
                    .copied()
                    .filter(|&x| lo <= x && x < hi)
                    .collect();
                assert_eq!(engine.pk_index().ids[start..end], expected);
            }
        }
    }
}

#[test]
fn points_follow_keys_and_replacements() {
    let mut e = Engine::new(gen_dataset(5));
    assert_eq!(e.point(4.), Some(e.dataset().amount[4]));
    for ids in [
        vec![2., 0., 1.],
        vec![0., 0.5, 2.],
        vec![],
        vec![0., 1., 2.],
        vec![1., 2., 3.],
        vec![-2., -1., 0.],
        vec![0., 0., 1.],
        vec![0.],
    ] {
        let mut ds = gen_dataset(ids.len());
        ds.id = ids;
        e.set_dataset(ds);
        assert_eq!(e.point(f64::NAN), None);
        for k in [
            f64::NEG_INFINITY,
            -2.,
            -1.,
            -0.,
            0.,
            0.5,
            1.,
            1.5,
            2.,
            3.,
            4.,
            1e40,
            f64::INFINITY,
        ] {
            assert_eq!(e.point(k), e.pk_index().point(k));
        }
    }
}
