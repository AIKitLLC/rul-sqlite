use rulite_columns::VectorColumn;
use rulite_index::*;
fn query() -> NearestK {
    NearestK {
        query: vec![0.],
        k: 1,
        filter: None,
        vector_col: 0,
        metric: VectorMetric::L2Squared,
    }
}
#[test]
fn quality_unbounded_topk() {
    let col = VectorColumn::from_flat(1, vec![1., 0., 1.]).unwrap();
    let mut q = query();
    q.k = usize::MAX;
    assert_eq!(
        nearest_k(&col, &q)
            .unwrap()
            .iter()
            .map(|n| n.row)
            .collect::<Vec<_>>(),
        [1, 0, 2]
    );
    q.filter = Some(vec![2, 2, 1]);
    assert_eq!(nearest_k(&col, &q).unwrap().len(), 2);
}
#[test]
fn quality_snapshot_shape() {
    let col = VectorColumn::from_flat(1, vec![0., 1., 2., 3.]).unwrap();
    let ivf = IvfIndex::build(
        &col,
        IvfParams {
            nlist: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let hnsw = HnswIndex::build(&col, Default::default()).unwrap();
    for n in [0, 2, 5] {
        let other = VectorColumn::from_flat(1, vec![0.; n]).unwrap();
        assert!(ivf.search(&other, &query(), 2).is_err());
        assert!(hnsw.search(&other, &query(), 4).is_err());
    }
}
#[test]
fn quality_empty_range() {
    let pk = PkIndex {
        ids: vec![1., 2., 3.],
        amounts: vec![1., 2., 3.],
        build_time: Default::default(),
    };
    for (lo, hi) in [(3., 1.), (2., 2.), (2., f64::NAN), (f64::NAN, 3.)] {
        let (a, b) = pk.range_bounds(lo, hi);
        assert!(pk.ids[a..b].is_empty());
    }
    assert_eq!(pk.range_bounds(1., 3.), (0, 2));
}
#[test]
fn quality_repeated_phrase() {
    let index = FtsIndex::build_from_strs(&["rust", "rust rust code", "code rust", "code"]);
    let search = |mode| {
        index.search(&TextMatch {
            text_col: 0,
            terms: "rust rust".into(),
            mode,
        })
    };
    assert_eq!(search(MatchMode::Any), [0, 1, 2]);
    assert_eq!(search(MatchMode::All), [0, 1, 2]);
    assert_eq!(search(MatchMode::Phrase), [1]);
}
