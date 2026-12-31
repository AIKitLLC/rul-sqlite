//! Focused regression tests for `rulite-zonemap` wiring in `pruning.rs`,
//! NaN / `±inf` / `-0.0` / all-NaN sentinel handling, IVF partial-probe oracle
//! with ties and duplicate filters, and `vector` top-K (`k == 0`, `k = n/2`,
//! `k >= n`, and multi-chunk `merge_topk` tie-breaking).

use rulite_columns::{gen_embeddings, VectorColumn, EMBED_SEED};
use rulite_index::vector::nearest_k_with_schedule;
use rulite_index::{
    count_via_zone_map, filter_agg_pruned, nearest_k, nearest_k_by_row, nearest_k_le_bytes,
    ColumnZoneMap, IvfIndex, IvfParams, NearestK, Neighbor, PrunePred, SparsePkIndex, TileDecision,
    VectorMetric, TILE,
};

fn brute_prune(col: &[f64], pred: PrunePred) -> (i64, f64) {
    let mut c = 0i64;
    let mut s = 0.0f64;
    for &v in col {
        if pred.matches(v) {
            c += 1;
            s += v;
        }
    }
    (c, s)
}

fn naive_dist(metric: VectorMetric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        VectorMetric::L2Squared => {
            let mut acc = 0.0f64;
            for i in 0..a.len() {
                let d = a[i] as f64 - b[i] as f64;
                acc += d * d;
            }
            acc
        }
        VectorMetric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for i in 0..a.len() {
                let (x, y) = (a[i] as f64, b[i] as f64);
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

fn naive_topk(
    col: &VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    k: usize,
    rows: &[u32],
) -> Vec<Neighbor> {
    let mut dedup = rows.to_vec();
    dedup.sort_unstable();
    dedup.dedup();
    let mut out: Vec<Neighbor> = dedup
        .into_iter()
        .map(|r| Neighbor {
            row: r,
            distance: naive_dist(metric, col.row(r as usize), query),
        })
        .collect();
    out.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    out.truncate(k);
    out
}

fn assert_bit_exact(got: &[Neighbor], want: &[Neighbor], ctx: &str) {
    assert_eq!(got.len(), want.len(), "len mismatch: {ctx}");
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.row, w.row, "row mismatch at {i}: {ctx}");
        assert_eq!(
            g.distance.to_bits(),
            w.distance.to_bits(),
            "distance bits mismatch at {i}: {ctx}"
        );
    }
}

#[test]
fn pruning_nan_inf_neg_zero_and_all_nan_sentinel() {
    let qnan = f64::NAN;
    let snan = f64::from_bits(0x7ff0_0000_0000_0001);
    let cols: Vec<(&str, Vec<f64>)> = vec![
        ("all_nan_full", vec![qnan; TILE]),
        ("all_nan_multi", vec![qnan; TILE + 7]),
        ("snan_single", vec![snan]),
        ("pos_inf_only", vec![f64::INFINITY; TILE + 3]),
        ("neg_inf_only", vec![f64::NEG_INFINITY; TILE + 3]),
        ("both_inf_only", vec![f64::NEG_INFINITY, f64::INFINITY]),
        ("neg_inf_and_fin", vec![f64::NEG_INFINITY, -1.0, 0.0, 2.0]),
        ("fin_and_pos_inf", vec![-1.0, 0.0, 2.0, f64::INFINITY]),
        ("neg_zero_only", vec![-0.0; TILE + 1]),
        ("signed_zeros", vec![-0.0, 0.0, -0.0, 0.0]),
        ("mixed_nan_tail", {
            let mut v = vec![5.0; TILE + 5];
            v[TILE + 2] = snan;
            v
        }),
        ("inverted_and_edges", vec![-10.0, -0.0, 0.0, 3.0, 10.0]),
    ];

    let preds = [
        PrunePred::Eq(-0.0),
        PrunePred::Eq(0.0),
        PrunePred::Eq(5.0),
        PrunePred::Eq(f64::INFINITY),
        PrunePred::Eq(f64::NEG_INFINITY),
        PrunePred::Eq(f64::NAN),
        PrunePred::Lt(0.0),
        PrunePred::Lt(-0.0),
        PrunePred::Lt(f64::INFINITY),
        PrunePred::Lt(f64::NEG_INFINITY),
        PrunePred::Lt(f64::NAN),
        PrunePred::Le(-0.0),
        PrunePred::Le(0.0),
        PrunePred::Le(f64::INFINITY),
        PrunePred::Gt(-0.0),
        PrunePred::Gt(0.0),
        PrunePred::Gt(f64::NEG_INFINITY),
        PrunePred::Ge(0.0),
        PrunePred::Ge(-0.0),
        PrunePred::Ge(f64::INFINITY),
        PrunePred::Range(-0.0, 0.0),
        PrunePred::Range(0.0, -0.0),
        PrunePred::Range(-0.0, 1.0),
        PrunePred::Range(3.0, 2.0), // inverted non-empty span
        PrunePred::Range(f64::NEG_INFINITY, f64::INFINITY),
        PrunePred::Range(f64::NAN, 1.0),
        PrunePred::Range(0.0, f64::NAN),
    ];

    for (name, col) in &cols {
        let zm = ColumnZoneMap::build(col);
        for t in 0..zm.tiles() {
            let (s, e) = zm.tile_range(t);
            let has_nan = col[s..e].iter().any(|v| v.is_nan());
            if has_nan {
                assert!(zm.mins[t].is_nan(), "{name} tile {t} min must be NaN");
                assert!(zm.maxs[t].is_nan(), "{name} tile {t} max must be NaN");
            } else {
                assert!(
                    zm.mins[t] <= zm.maxs[t],
                    "{name} tile {t} invalid bounds ({}, {})",
                    zm.mins[t],
                    zm.maxs[t]
                );
                if zm.mins[t] == 0.0 {
                    assert_eq!(zm.mins[t].to_bits(), 0.0f64.to_bits(), "{name} -0.0 canon");
                }
                if zm.maxs[t] == 0.0 {
                    assert_eq!(zm.maxs[t].to_bits(), 0.0f64.to_bits(), "{name} -0.0 canon");
                }
            }
        }
        for &pred in &preds {
            for t in 0..zm.tiles() {
                let (s, e) = zm.tile_range(t);
                let has_nan = col[s..e].iter().any(|v| v.is_nan());
                let dec = zm.tile_decision(t, pred);
                if has_nan {
                    assert_eq!(
                        dec,
                        TileDecision::Partial,
                        "{name} tile {t} NaN must be Partial for {pred:?}"
                    );
                    assert!(
                        !zm.can_skip(t, pred),
                        "{name} tile {t} NaN must not skip for {pred:?}"
                    );
                } else {
                    match dec {
                        TileDecision::All => assert!(
                            col[s..e].iter().all(|&v| pred.matches(v)),
                            "{name} tile {t} All mismatch {pred:?}"
                        ),
                        TileDecision::None => assert!(
                            !col[s..e].iter().any(|&v| pred.matches(v)),
                            "{name} tile {t} None mismatch {pred:?}"
                        ),
                        TileDecision::Partial => {}
                    }
                }
            }
            let (wc, ws) = brute_prune(col, pred);
            let (gc, gs, _) = filter_agg_pruned(col, col, pred, Some(&zm), true);
            assert_eq!(
                (gc, gs.to_bits()),
                (wc, ws.to_bits()),
                "{name} filter_agg_pruned {pred:?}"
            );
            if let Some((mc, st)) = count_via_zone_map(col, pred, &zm) {
                assert_eq!(mc, wc, "{name} count_via_zone_map {pred:?}");
                assert_eq!(st.column_bytes_read, 0);
                assert_eq!(st.rows_scanned, 0);
            }
        }
    }

    // Inverted range on a NaN-free finite tile must provably skip.
    let fin = vec![0.0, 1.0, 5.0, 10.0];
    let zm_fin = ColumnZoneMap::build(&fin);
    assert!(zm_fin.can_skip(0, PrunePred::Range(3.0, 2.0)));
    assert_eq!(
        zm_fin.tile_decision(0, PrunePred::Range(3.0, 2.0)),
        TileDecision::None
    );

    // SparsePkIndex NaN & signed-zero checks.
    let pk = vec![f64::NEG_INFINITY, -0.0, 0.0, 1.0, f64::INFINITY];
    let sp = SparsePkIndex::build(&pk);
    assert_eq!(sp.point_tile(f64::NAN), None);
    assert_eq!(sp.point_tile(-0.0), Some(0));
    assert_eq!(sp.point_tile(0.0), Some(0));
    assert_eq!(sp.point_tile(f64::INFINITY), Some(0));
}

#[test]
fn ivf_partial_probe_oracle_with_ties_dup_filters_and_large_k() {
    // Build a dataset with exact duplicate vectors and tied distances across cells.
    let base = gen_embeddings(300, 16, EMBED_SEED);
    let mut rows_data: Vec<Vec<f32>> = Vec::with_capacity(320);
    for r in 0..300 {
        rows_data.push(base.row(r).to_vec());
    }
    // Inject exact duplicates of row 0, 5, and 17 to force distance-0 ties.
    for src in [
        0, 5, 17, 0, 5, 17, 0, 5, 17, 0, 0, 5, 17, 17, 1, 1, 2, 2, 3, 3,
    ] {
        rows_data.push(base.row(src).to_vec());
    }
    let refs: Vec<&[f32]> = rows_data.iter().map(Vec::as_slice).collect();
    let col = VectorColumn::from_rows(16, &refs).unwrap();

    let nlist = 16;
    let idx = IvfIndex::build(
        &col,
        IvfParams {
            nlist,
            seed: 99,
            max_iters: 12,
            train_sample: 320,
        },
    )
    .unwrap();

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        for query in [col.row(0).to_vec(), vec![0.0f32; 16]] {
            let mut ranked_cells: Vec<(f64, usize)> = idx
                .centroids()
                .as_chunks::<16>()
                .0
                .iter()
                .enumerate()
                .map(|(i, c)| (naive_dist(metric, c, &query), i))
                .collect();
            ranked_cells.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));

            // Cover bounded-heap path (probe*4 < nlist: 1, 2, 3), select_nth path (4, 7, 15),
            // clamped zero (0), exact full probe (16), and over-probe (24).
            for nprobe in [0usize, 1, 2, 3, 4, 7, 15, 16, 24] {
                let effective = nprobe.max(1).min(nlist);
                let cand_rows: Vec<u32> = ranked_cells
                    .iter()
                    .take(effective)
                    .flat_map(|&(_, c)| idx.cells()[c].iter().copied())
                    .collect();

                let filters: Vec<Option<Vec<u32>>> = vec![
                    None,
                    Some(vec![]),
                    Some(vec![319, 300, 0, 5, 300, 17, 5, 0, 319, 12, 302, 301]),
                ];
                for filter in filters {
                    let oracle_rows: Vec<u32> = match &filter {
                        None => cand_rows.clone(),
                        Some(f) => cand_rows
                            .iter()
                            .copied()
                            .filter(|r| f.contains(r))
                            .collect(),
                    };
                    for k in [0usize, 1, 5, 16, 16_000] {
                        let q = NearestK {
                            vector_col: 0,
                            query: query.clone(),
                            k,
                            metric,
                            filter: filter.clone(),
                        };
                        let got = idx.search(&col, &q, nprobe).unwrap();
                        let want = naive_topk(&col, &query, metric, k, &oracle_rows);
                        assert_bit_exact(
                            &got,
                            &want,
                            &format!(
                                "metric={metric:?} nprobe={nprobe} k={k} filt={}",
                                filter.is_some()
                            ),
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn vector_topk_large_k_k_ge_n_and_parallel_merge_ties() {
    // 2,048 * 1,024? Keep fast in debug & release: 4,096 * 64 = 262k for 1T/le/by_row,
    // plus 16,384 * 128 = 2.09M to trigger parallel multi-chunk merge_topk.
    let n_small = 257usize;
    let dim_small = 16usize;
    let base = gen_embeddings(n_small, dim_small, EMBED_SEED ^ 0xABCD);
    let mut rows_small: Vec<Vec<f32>> = (0..n_small).map(|r| base.row(r).to_vec()).collect();
    // Tie rows spread across the dataset.
    for r in [0, 32, 128, 256] {
        rows_small[r] = vec![0.25f32; dim_small];
    }
    let refs: Vec<&[f32]> = rows_small.iter().map(Vec::as_slice).collect();
    let col = VectorColumn::from_rows(dim_small, &refs).unwrap();
    let mut raw = Vec::with_capacity(n_small * dim_small * 4);
    for r in 0..n_small {
        for &v in col.row(r) {
            raw.extend_from_slice(&v.to_le_bytes());
        }
    }
    let all_rows: Vec<u32> = (0..n_small as u32).collect();
    let dup_filt: Vec<u32> = (0..n_small as u32)
        .step_by(3)
        .chain((0..n_small as u32).step_by(6))
        .rev()
        .collect();
    let query = vec![0.25f32; dim_small];

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        for filter in [None, Some(dup_filt.clone())] {
            let eff_rows = filter.as_deref().unwrap_or(&all_rows);
            for k in [0usize, 1, 10, 128, 256, 257, 512, 16_000] {
                let q = NearestK {
                    vector_col: 0,
                    query: query.clone(),
                    k,
                    metric,
                    filter: filter.clone(),
                };
                let want = naive_topk(&col, &query, metric, k, eff_rows);
                let got_ram = nearest_k(&col, &q).unwrap();
                let got_le = nearest_k_le_bytes(n_small, dim_small, &raw, &q).unwrap();
                let got_by_row = nearest_k_by_row(n_small, dim_small, &q, |r, dst| {
                    dst.copy_from_slice(col.row(r));
                })
                .unwrap();
                let ctx = format!("small metric={metric:?} k={k} filt={}", filter.is_some());
                assert_bit_exact(&got_ram, &want, &format!("ram {ctx}"));
                assert_bit_exact(&got_le, &want, &format!("le {ctx}"));
                assert_bit_exact(&got_by_row, &want, &format!("by_row {ctx}"));
            }
        }
    }

    // Multi-chunk parallel merge_topk with duplicate distance ties across chunk boundaries.
    let n_par = 16_384usize;
    let dim_par = 128usize;
    let pbase = gen_embeddings(n_par, dim_par, EMBED_SEED ^ 0x488);
    let mut prows: Vec<Vec<f32>> = (0..n_par).map(|r| pbase.row(r).to_vec()).collect();
    let tie_vec = vec![0.5f32; dim_par];
    for r in [0, 1_024, 4_096, 8_192, 12_288, 16_383] {
        prows[r] = tie_vec.clone();
    }
    let prefs: Vec<&[f32]> = prows.iter().map(Vec::as_slice).collect();
    let pcol = VectorColumn::from_rows(dim_par, &prefs).unwrap();

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        for k in [10usize, 1_500, 8_192, 16_384, 32_000] {
            let q = NearestK {
                vector_col: 0,
                query: tie_vec.clone(),
                k,
                metric,
                filter: None,
            };
            let seq = nearest_k_with_schedule(&pcol, &q, 1, n_par).unwrap();
            let par = nearest_k_with_schedule(&pcol, &q, 6, 2_048).unwrap();
            assert_bit_exact(&par, &seq, &format!("par merge metric={metric:?} k={k}"));
            assert_eq!(
                par[..6].iter().map(|n| n.row).collect::<Vec<_>>(),
                vec![0, 1_024, 4_096, 8_192, 12_288, 16_383]
            );
        }
    }
}
