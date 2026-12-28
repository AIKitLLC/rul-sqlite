//! Independent adversarial red-team test suite for `rulite_index`'s
//! `HnswIndex` and quantized indexes (`Sq4Index`, `Sq8Index`, `Bq1Index`).

use rulite_columns::{VectorColumn, VectorError};
use rulite_index::{
    Bq1Index, HnswIndex, HnswParams, HnswSearchScratch, NearestK, Neighbor, RowFilter, Sq4Index,
    Sq8Index, VectorMetric,
};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_f32(&mut self) -> f32 {
        let u = (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32;
        u * 2.0 - 1.0
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

/// Independent normative `f64` distance oracle (dimension order).
fn oracle_distance(metric: VectorMetric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        VectorMetric::L2Squared => {
            let mut acc = 0.0f64;
            for d in 0..a.len() {
                let diff = a[d] as f64 - b[d] as f64;
                acc += diff * diff;
            }
            acc
        }
        VectorMetric::Cosine => {
            let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
            for d in 0..a.len() {
                let (x, y) = (a[d] as f64, b[d] as f64);
                dot += x * y;
                na += x * x;
                nb += y * y;
            }
            if na == 0.0 || nb == 0.0 {
                1.0
            } else {
                1.0 - dot / (na.sqrt() * nb.sqrt())
            }
        }
    }
}

fn oracle_topk(
    col: &VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    k: usize,
    allowed: Option<&[u32]>,
) -> Vec<Neighbor> {
    let mut rows: Vec<u32> = match allowed {
        None => (0..col.len() as u32).collect(),
        Some(slice) => {
            let mut v = slice.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        }
    };
    let mut hits: Vec<Neighbor> = rows
        .drain(..)
        .map(|r| Neighbor {
            row: r,
            distance: oracle_distance(metric, col.row(r as usize), query),
        })
        .collect();
    hits.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    hits.truncate(k);
    hits
}

fn assert_neighbors_bit_eq(got: &[Neighbor], want: &[Neighbor], ctx: &str) {
    assert_eq!(got.len(), want.len(), "neighbor count mismatch ({ctx})");
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.row, w.row, "row mismatch at rank {i} ({ctx})");
        assert_eq!(
            g.distance.to_bits(),
            w.distance.to_bits(),
            "distance bits mismatch at rank {i} ({ctx}): got={} want={}",
            g.distance,
            w.distance
        );
    }
}

fn assert_exact_distances_and_order(
    col: &VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    got: &[Neighbor],
    ctx: &str,
) {
    for (i, nb) in got.iter().enumerate() {
        let want_d = oracle_distance(metric, col.row(nb.row as usize), query);
        assert_eq!(
            nb.distance.to_bits(),
            want_d.to_bits(),
            "f64 rerank mismatch at rank {i} row={} ({ctx}): got={} want={}",
            nb.row,
            nb.distance,
            want_d
        );
        if i > 0 {
            let prev = got[i - 1];
            assert_ne!(prev.row, nb.row, "duplicate row {} ({ctx})", nb.row);
            assert!(
                prev.distance
                    .total_cmp(&nb.distance)
                    .then(prev.row.cmp(&nb.row))
                    .is_lt(),
                "results not strictly ordered ({ctx}): {prev:?} vs {nb:?}"
            );
        }
    }
}

fn make_distribution_columns(n: usize, dim: usize, seed: u64) -> Vec<(&'static str, VectorColumn)> {
    let mut rng = Rng(seed);

    // 1. Uniform [-1, 1)^dim
    let mut uniform = VectorColumn::new(dim).unwrap();
    for _ in 0..n {
        let v: Vec<f32> = (0..dim).map(|_| rng.next_f32()).collect();
        uniform.push_row(&v).unwrap();
    }

    // 2. Clustered around 8 centroids
    let centroids: Vec<Vec<f32>> = (0..8)
        .map(|_| (0..dim).map(|_| rng.next_f32() * 5.0).collect())
        .collect();
    let mut clustered = VectorColumn::new(dim).unwrap();
    for i in 0..n {
        let c = &centroids[i % centroids.len()];
        let v: Vec<f32> = c.iter().map(|&x| x + rng.next_f32() * 0.05).collect();
        clustered.push_row(&v).unwrap();
    }

    // 3. Heavy duplicate vectors (distance-0 ties!)
    let unique_pool: Vec<Vec<f32>> = (0..12)
        .map(|_| (0..dim).map(|_| rng.next_f32()).collect())
        .collect();
    let mut duped = VectorColumn::new(dim).unwrap();
    for i in 0..n {
        duped.push_row(&unique_pool[i % unique_pool.len()]).unwrap();
    }

    // 4. Mixed zero-norm + extreme-scale finite vectors + normal vectors
    let mut mixed_zero = VectorColumn::new(dim).unwrap();
    for i in 0..n {
        let v: Vec<f32> = match i % 7 {
            0 => vec![0.0; dim],
            1 => vec![1e-23f32; dim],
            2 => vec![1e20f32; dim],
            3 => vec![-1e-40f32; dim], // subnormal
            _ => (0..dim).map(|_| rng.next_f32()).collect(),
        };
        mixed_zero.push_row(&v).unwrap();
    }

    vec![
        ("uniform", uniform),
        ("clustered", clustered),
        ("duplicate", duped),
        ("mixed_zero_extreme", mixed_zero),
    ]
}

#[test]
fn redteam_hnsw_determinism_1t_4t_8t_all_distributions_and_metrics() {
    // n = 2_200 > PARALLEL_MIN_N(2_048) so wave-parallel construction actually engages.
    let n = 2_200usize;
    let dim = 16usize;
    let cols = make_distribution_columns(n, dim, 0xCAFE_1234_5678_9ABCu64);

    let mut q_rng = Rng(0x0102_0304_0506_0708u64);
    let q_normal: Vec<f32> = (0..dim).map(|_| q_rng.next_f32()).collect();
    let q_zero = vec![0.0f32; dim];

    for (dist_name, col) in &cols {
        for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
            let params = HnswParams {
                m: 8,
                ef_construction: 40,
                seed: 0x5EED_0001,
                metric,
            };
            let idx1 = HnswIndex::build_with_threads(col, params, 1).unwrap();
            let idx4 = HnswIndex::build_with_threads(col, params, 4).unwrap();
            let idx8 = HnswIndex::build_with_threads(col, params, 8).unwrap();

            assert_eq!(
                idx1.layers(),
                idx4.layers(),
                "1T vs 4T graph diverged ({dist_name}, {metric:?})"
            );
            assert_eq!(
                idx1.layers(),
                idx8.layers(),
                "1T vs 8T graph diverged ({dist_name}, {metric:?})"
            );

            for (q_name, query) in [("normal", &q_normal), ("zero", &q_zero)] {
                let q = NearestK {
                    vector_col: 0,
                    query: query.clone(),
                    k: 12,
                    metric,
                    filter: None,
                };
                let h1 = idx1.search(col, &q, 32).unwrap();
                let h4 = idx4.search(col, &q, 32).unwrap();
                let h8 = idx8.search(col, &q, 32).unwrap();
                let ctx = format!("{dist_name}/{metric:?}/{q_name}");
                assert_neighbors_bit_eq(&h1, &h4, &format!("1T vs 4T {ctx}"));
                assert_neighbors_bit_eq(&h1, &h8, &format!("1T vs 8T {ctx}"));
                assert_exact_distances_and_order(col, query, metric, &h1, &ctx);
                assert_eq!(h1.len(), 12);
            }
        }
    }
    // Check odd non-multiple-of-8 dim (13) at exact wave-parallel boundary (n = 2_049)
    // exercising `BuildData::UnitCos` + `dot_f32_4x`/`l2_sq_f32_4x` tails + persistent pool.
    let odd_dim = 13usize;
    let odd_n = 2_049usize;
    let mut odd_rng = Rng(0x1357_2468_ACE0_BDF9u64);
    let mut odd_col = VectorColumn::new(odd_dim).unwrap();
    for _ in 0..odd_n {
        let v: Vec<f32> = (0..odd_dim).map(|_| odd_rng.next_f32()).collect();
        odd_col.push_row(&v).unwrap();
    }
    let odd_q: Vec<f32> = (0..odd_dim).map(|_| odd_rng.next_f32()).collect();
    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        let params = HnswParams {
            m: 8,
            ef_construction: 32,
            seed: 0x0DD0_0013,
            metric,
        };
        let i1 = HnswIndex::build_with_threads(&odd_col, params, 1).unwrap();
        let i4 = HnswIndex::build_with_threads(&odd_col, params, 4).unwrap();
        let i8 = HnswIndex::build_with_threads(&odd_col, params, 8).unwrap();
        assert_eq!(i1.layers(), i4.layers(), "odd dim 1T vs 4T ({metric:?})");
        assert_eq!(i1.layers(), i8.layers(), "odd dim 1T vs 8T ({metric:?})");
        let q = NearestK {
            vector_col: 0,
            query: odd_q.clone(),
            k: 10,
            metric,
            filter: None,
        };
        let h1 = i1.search(&odd_col, &q, 32).unwrap();
        assert_neighbors_bit_eq(&h1, &i4.search(&odd_col, &q, 32).unwrap(), "odd 1T vs 4T");
        assert_neighbors_bit_eq(&h1, &i8.search(&odd_col, &q, 32).unwrap(), "odd 1T vs 8T");
        assert_exact_distances_and_order(&odd_col, &odd_q, metric, &h1, "odd dim");
    }
}

#[test]
fn redteam_hnsw_edges_k_bounds_nonfinite_zero_norm_and_scratch_reuse() {
    let dim = 8usize;
    let empty = VectorColumn::new(dim).unwrap();
    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        let params = HnswParams {
            m: 8,
            ef_construction: 32,
            seed: 42,
            metric,
        };
        let empty_idx = HnswIndex::build(&empty, params).unwrap();
        let q = NearestK {
            vector_col: 0,
            query: vec![0.5; dim],
            k: 5,
            metric,
            filter: None,
        };
        assert_eq!(empty_idx.search(&empty, &q, 16).unwrap(), vec![]);
    }

    // Small column with zero-norm, duplicate, and normal rows -> exact f64 oracle check.
    let mut small = VectorColumn::new(dim).unwrap();
    let rows = [
        vec![0.0; dim],
        vec![1.0; dim],
        vec![1.0; dim],
        vec![-1.0; dim],
        vec![0.0; dim],
        vec![0.25, -0.5, 0.75, -1.0, 2.0, -3.0, 4.0, -5.0],
        vec![1e-23; dim],
        vec![1e20; dim],
    ];
    for r in &rows {
        small.push_row(r).unwrap();
    }

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        let idx = HnswIndex::build_with_threads(
            &small,
            HnswParams {
                m: 8,
                ef_construction: 64,
                seed: 7,
                metric,
            },
            4,
        )
        .unwrap();

        // k == 0
        let q0 = NearestK {
            vector_col: 0,
            query: vec![1.0; dim],
            k: 0,
            metric,
            filter: None,
        };
        assert_eq!(idx.search(&small, &q0, 16).unwrap(), vec![]);

        // k > len returns every row in exact oracle order.
        let q_all = NearestK {
            vector_col: 0,
            query: vec![1.0; dim],
            k: small.len() + 50,
            metric,
            filter: None,
        };
        let got_all = idx.search(&small, &q_all, small.len() * 2).unwrap();
        let want_all = oracle_topk(&small, &q_all.query, metric, small.len(), None);
        assert_neighbors_bit_eq(&got_all, &want_all, &format!("k>len {metric:?}"));

        // Zero query with k > len.
        let q_zero = NearestK {
            vector_col: 0,
            query: vec![0.0; dim],
            k: 100,
            metric,
            filter: None,
        };
        let got_z = idx.search(&small, &q_zero, 64).unwrap();
        let want_z = oracle_topk(&small, &q_zero.query, metric, small.len(), None);
        assert_neighbors_bit_eq(&got_z, &want_z, &format!("zero-q {metric:?}"));

        // Reject NaN, +inf, -inf, and dim mismatch.
        for bad_val in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut bad_q = vec![0.0; dim];
            bad_q[dim - 1] = bad_val;
            let q = NearestK {
                vector_col: 0,
                query: bad_q.clone(),
                k: 3,
                metric,
                filter: None,
            };
            assert!(matches!(
                idx.search(&small, &q, 16),
                Err(VectorError::NonFinite { .. })
            ));
            let mut sc = HnswSearchScratch::new(small.len());
            assert!(matches!(
                idx.search_filtered_with_scratch(
                    &small,
                    &bad_q,
                    3,
                    metric,
                    16,
                    RowFilter::All,
                    &mut sc
                ),
                Err(VectorError::NonFinite { .. })
            ));
        }

        let dim_q = NearestK {
            vector_col: 0,
            query: vec![0.0; dim + 1],
            k: 3,
            metric,
            filter: None,
        };
        assert!(matches!(
            idx.search(&small, &dim_q, 16),
            Err(VectorError::DimMismatch { .. })
        ));
    }

    // Scratch reuse across large -> small -> large must never leak stale visited bits.
    let mut rng = Rng(0x7777_8888_9999_AAA0u64);
    let mut big = VectorColumn::new(dim).unwrap();
    for _ in 0..300 {
        let v: Vec<f32> = (0..dim).map(|_| rng.next_f32()).collect();
        big.push_row(&v).unwrap();
    }
    let big_idx = HnswIndex::build(
        &big,
        HnswParams {
            m: 8,
            ef_construction: 40,
            seed: 9,
            metric: VectorMetric::L2Squared,
        },
    )
    .unwrap();
    let small_idx = HnswIndex::build(
        &small,
        HnswParams {
            m: 8,
            ef_construction: 40,
            seed: 9,
            metric: VectorMetric::L2Squared,
        },
    )
    .unwrap();
    let q_big = NearestK {
        vector_col: 0,
        query: vec![0.1; dim],
        k: 10,
        metric: VectorMetric::L2Squared,
        filter: None,
    };
    let q_small = NearestK {
        vector_col: 0,
        query: vec![0.1; dim],
        k: 4,
        metric: VectorMetric::L2Squared,
        filter: None,
    };
    let want_big = big_idx.search(&big, &q_big, 48).unwrap();
    let mut shared = HnswSearchScratch::new(big.len());
    let first_big = big_idx
        .search_with_scratch(&big, &q_big, 48, &mut shared)
        .unwrap();
    let _ = small_idx
        .search_with_scratch(&small, &q_small, 16, &mut shared)
        .unwrap();
    let second_big = big_idx
        .search_with_scratch(&big, &q_big, 48, &mut shared)
        .unwrap();
    assert_neighbors_bit_eq(&first_big, &want_big, "scratch first_big");
    assert_neighbors_bit_eq(&second_big, &want_big, "scratch large->small->large");
}

#[test]
fn redteam_quant_filtered_permutations_dup_empty_oob_and_nonfinite() {
    let mut rng = Rng(0xFEDC_BA98_7654_3210u64);
    let n = 400usize;
    let dim = 32usize;
    let mut col = VectorColumn::new(dim).unwrap();
    for i in 0..n {
        if i == 0 || i == 17 || i == 399 {
            col.push_row(&vec![0.0; dim]).unwrap(); // zero-norm rows for Cosine edge coverage
        } else {
            let v: Vec<f32> = (0..dim).map(|_| rng.next_f32()).collect();
            col.push_row(&v).unwrap();
        }
    }
    let query: Vec<f32> = (0..dim).map(|_| rng.next_f32()).collect();

    // Build filter permutations of the exact same logical row set.
    let mut sorted: Vec<u32> = (0..n as u32)
        .filter(|&r| r % 5 == 0 || r == 17 || r == 399)
        .collect();
    sorted.sort_unstable();
    sorted.dedup();

    let mut reversed = sorted.clone();
    reversed.reverse();

    let mut shuffled = sorted.clone();
    for i in (1..shuffled.len()).rev() {
        let j = rng.next_usize(i + 1);
        shuffled.swap(i, j);
    }

    let mut duplicated = Vec::with_capacity(sorted.len() * 3);
    for &r in &shuffled {
        duplicated.push(r);
        duplicated.push(r);
        duplicated.push(r);
    }
    for i in (1..duplicated.len()).rev() {
        let j = rng.next_usize(i + 1);
        duplicated.swap(i, j);
    }

    let mut include_words = vec![0u64; n.div_ceil(64)];
    let mut include_cnt = 0usize;
    for &r in &sorted {
        if r % 2 == 0 {
            include_words[(r as usize) >> 6] |= 1u64 << (r & 63);
            include_cnt += 1;
        }
    }
    let include_filter = RowFilter::IncludeBitset {
        words: &include_words,
        allowed_count: include_cnt,
    };

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        let sq4 = Sq4Index::build(&col, metric).unwrap();
        let sq8 = Sq8Index::build(&col, metric).unwrap();
        let bq1 = Bq1Index::build(&col, metric).unwrap();

        let variants: [(&str, &[u32]); 4] = [
            ("sorted", &sorted),
            ("reversed", &reversed),
            ("shuffled", &shuffled),
            ("duplicated", &duplicated),
        ];

        for (label, index_kind) in [("sq4", 0u8), ("sq8", 1u8), ("bq1", 2u8)] {
            let run = |rows_opt: Option<&[u32]>, k: usize, rerank: usize, f: RowFilter<'_>| {
                match index_kind {
                    0 => sq4.search_filtered(&col, &query, k, metric, rerank, rows_opt, f),
                    1 => sq8.search_filtered(&col, &query, k, metric, rerank, rows_opt, f),
                    _ => bq1.search_filtered(&col, &query, k, metric, rerank, rows_opt, f),
                }
            };

            // 1. All filter permutations must return bit-identical ordered hits!
            let base = run(Some(&sorted), 10, 40, RowFilter::All).unwrap();
            assert_exact_distances_and_order(
                &col,
                &query,
                metric,
                &base,
                &format!("{label}/{metric:?}/sorted"),
            );
            assert_eq!(base.len(), 10);

            for &(vname, rows_raw) in &variants[1..] {
                let got = run(Some(rows_raw), 10, 40, RowFilter::All).unwrap();
                assert_neighbors_bit_eq(&got, &base, &format!("{label}/{metric:?}/all/{vname}"));
            }

            // 2. Also verify via `search(col, &NearestK { filter: Some(...) })`.
            let base_q = {
                let q = NearestK {
                    vector_col: 0,
                    query: query.clone(),
                    k: 10,
                    metric,
                    filter: Some(sorted.clone()),
                };
                match index_kind {
                    0 => sq4.search(&col, &q, 40).unwrap(),
                    1 => sq8.search(&col, &q, 40).unwrap(),
                    _ => bq1.search(&col, &q, 40).unwrap(),
                }
            };
            assert_neighbors_bit_eq(&base_q, &base, &format!("{label}/{metric:?}/search-api"));
            for &(vname, rows_raw) in &variants[1..] {
                let q = NearestK {
                    vector_col: 0,
                    query: query.clone(),
                    k: 10,
                    metric,
                    filter: Some(rows_raw.to_vec()),
                };
                let got = match index_kind {
                    0 => sq4.search(&col, &q, 40).unwrap(),
                    1 => sq8.search(&col, &q, 40).unwrap(),
                    _ => bq1.search(&col, &q, 40).unwrap(),
                };
                assert_neighbors_bit_eq(&got, &base, &format!("{label}/{metric:?}/search/{vname}"));
            }

            // 3. Combined rows_opt + RowFilter::IncludeBitset across permutations.
            let base_inc = run(Some(&sorted), 10, 40, include_filter).unwrap();
            assert_exact_distances_and_order(
                &col,
                &query,
                metric,
                &base_inc,
                &format!("{label}/{metric:?}/inc"),
            );
            for &(vname, rows_raw) in &variants[1..] {
                let got = run(Some(rows_raw), 10, 40, include_filter).unwrap();
                assert_neighbors_bit_eq(
                    &got,
                    &base_inc,
                    &format!("{label}/{metric:?}/inc/{vname}"),
                );
            }

            // 3b. Combined rows_opt + RowFilter::ExcludeBitset across permutations.
            let exclude_filter = RowFilter::ExcludeBitset {
                words: &include_words,
                excluded_count: include_cnt,
            };
            let base_exc = run(Some(&sorted), 10, 40, exclude_filter).unwrap();
            assert_exact_distances_and_order(
                &col,
                &query,
                metric,
                &base_exc,
                &format!("{label}/{metric:?}/exc"),
            );
            for &(vname, rows_raw) in &variants[1..] {
                let got = run(Some(rows_raw), 10, 40, exclude_filter).unwrap();
                assert_neighbors_bit_eq(
                    &got,
                    &base_exc,
                    &format!("{label}/{metric:?}/exc/{vname}"),
                );
            }

            // 3c. Adjacent duplicate & trailing inversion (catches `<=` vs `<` in fast pre-check).
            let mut adj_dup = sorted.clone();
            adj_dup.insert(1, adj_dup[0]);
            let mut tail_inv = sorted.clone();
            let tlen = tail_inv.len();
            tail_inv.swap(tlen - 2, tlen - 1);
            for (vname, rows_raw) in [
                ("adj_dup", adj_dup.as_slice()),
                ("tail_inv", tail_inv.as_slice()),
            ] {
                assert_neighbors_bit_eq(
                    &run(Some(rows_raw), 10, 40, RowFilter::All).unwrap(),
                    &base,
                    &format!("{label}/{metric:?}/all/{vname}"),
                );
                assert_neighbors_bit_eq(
                    &run(Some(rows_raw), 10, 40, include_filter).unwrap(),
                    &base_inc,
                    &format!("{label}/{metric:?}/inc/{vname}"),
                );
                assert_neighbors_bit_eq(
                    &run(Some(rows_raw), 10, 40, exclude_filter).unwrap(),
                    &base_exc,
                    &format!("{label}/{metric:?}/exc/{vname}"),
                );
            }

            // 3d. Cosine zero-norm query hits `materialize_rows` path across permutations + bitsets.
            if metric == VectorMetric::Cosine {
                let zero_q = vec![0.0f32; dim];
                let z_base = match index_kind {
                    0 => sq4.search_filtered(
                        &col,
                        &zero_q,
                        10,
                        metric,
                        40,
                        Some(&sorted),
                        include_filter,
                    ),
                    1 => sq8.search_filtered(
                        &col,
                        &zero_q,
                        10,
                        metric,
                        40,
                        Some(&sorted),
                        include_filter,
                    ),
                    _ => bq1.search_filtered(
                        &col,
                        &zero_q,
                        10,
                        metric,
                        40,
                        Some(&sorted),
                        include_filter,
                    ),
                }
                .unwrap();
                for &(vname, rows_raw) in &variants[1..] {
                    let z_got = match index_kind {
                        0 => sq4.search_filtered(
                            &col,
                            &zero_q,
                            10,
                            metric,
                            40,
                            Some(rows_raw),
                            include_filter,
                        ),
                        1 => sq8.search_filtered(
                            &col,
                            &zero_q,
                            10,
                            metric,
                            40,
                            Some(rows_raw),
                            include_filter,
                        ),
                        _ => bq1.search_filtered(
                            &col,
                            &zero_q,
                            10,
                            metric,
                            40,
                            Some(rows_raw),
                            include_filter,
                        ),
                    }
                    .unwrap();
                    assert_neighbors_bit_eq(&z_got, &z_base, &format!("{label}/cos-zero/{vname}"));
                }
            }

            // 4. Empty rows_raw, k == 0, k > filtered.len() (must match exact oracle when rerank=n).
            assert_eq!(run(Some(&[]), 10, 40, RowFilter::All).unwrap(), vec![]);
            assert_eq!(run(Some(&sorted), 0, 40, RowFilter::All).unwrap(), vec![]);
            let got_over = run(Some(&duplicated), sorted.len() + 20, n, RowFilter::All).unwrap();
            let want_over = oracle_topk(&col, &query, metric, sorted.len(), Some(&sorted));
            assert_neighbors_bit_eq(
                &got_over,
                &want_over,
                &format!("{label}/{metric:?}/k>filtered"),
            );

            // 5. Out-of-bounds rows_raw must fail closed with DimMismatch.
            for oob in [vec![0, n as u32], vec![u32::MAX]] {
                assert!(
                    matches!(
                        run(Some(&oob), 5, 16, RowFilter::All),
                        Err(VectorError::DimMismatch { .. })
                    ),
                    "{label}/{metric:?} accepted OOB rows {oob:?}"
                );
            }

            // 6. Non-finite queries rejected.
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut bq = query.clone();
                bq[3] = bad;
                let res = match index_kind {
                    0 => sq4.search_filtered(&col, &bq, 5, metric, 16, None, RowFilter::All),
                    1 => sq8.search_filtered(&col, &bq, 5, metric, 16, None, RowFilter::All),
                    _ => bq1.search_filtered(&col, &bq, 5, metric, 16, None, RowFilter::All),
                };
                assert!(
                    matches!(res, Err(VectorError::NonFinite { .. })),
                    "{label}/{metric:?} accepted non-finite query value {bad}"
                );
            }
        }
    }
}
