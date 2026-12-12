use rulite_kernels::{approx::*, *};
#[test]
fn quality_sketch_integrity() {
    let mut h = HyperLogLog::new().to_bytes().to_vec();
    h[0] = 255;
    assert!(HyperLogLog::from_bytes(&h).is_none());
    let mut state = QuantileSketch::from_column(&[3., 3., 4.]).to_bytes();
    assert!(QuantileSketch::from_bytes(&state).is_some());
    state[..8].fill(0);
    assert!(QuantileSketch::from_bytes(&state).is_none());
    state[8..16].fill(255);
    assert!(QuantileSketch::from_bytes(&state).is_none());
}
#[test]
fn quality_skewed_groups_and_join() {
    let mut keys = vec![0u8; 4097];
    keys[4096] = 15;
    let mut values = vec![2.; 4097];
    values[4096] = -3.;
    let expected = group_by_single_pass(&keys, &values);
    assert_eq!(
        (expected.0[0], expected.1[0], expected.1[15]),
        (4096, 8192., -3.)
    );
    for n in [0, 1, 3, 4] {
        assert_eq!(group_by_parallel(&keys, &values, n), expected);
    }
    let small = [-0., 0., 1.];
    let big = vec![0.; 4097];
    for (a, b) in [(&small[..], &big[..]), (&big[..], &small[..])] {
        let j = hash_join_pairs(a, b);
        let mut actual: Vec<_> = j.left.into_iter().zip(j.right).collect();
        actual.sort_unstable();
        let mut expected = Vec::new();
        for (i, x) in a.iter().enumerate() {
            for (j, y) in b.iter().enumerate() {
                if x == y {
                    expected.push((i as u32, j as u32));
                }
            }
        }
        assert_eq!(actual, expected);
    }
}
