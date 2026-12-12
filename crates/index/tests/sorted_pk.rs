use rulite_columns::Dataset;
use rulite_index::build_pk_index;

#[test]
fn sorted_and_unsorted_inputs_preserve_stable_payload_order() {
    for keys in [
        vec![],
        vec![1.],
        vec![-1., -0., 0., 2., 2.],
        vec![3., 2., -0., 0., 2.],
    ] {
        let n = keys.len();
        let ds = Dataset {
            n,
            id: keys,
            category: vec![0.; n],
            amount: (0..n).map(|i| i as f64).collect(),
        };
        let pk = build_pk_index(&ds);
        let mut expected: Vec<_> = (0..n).collect();
        expected.sort_by(|&a, &b| ds.id[a].partial_cmp(&ds.id[b]).unwrap());
        assert_eq!(pk.amounts.len(), n);
        for (i, j) in expected.into_iter().enumerate() {
            assert_eq!(pk.ids[i].to_bits(), ds.id[j].to_bits());
            assert_eq!(pk.amounts[i], ds.amount[j]);
        }
    }
}
