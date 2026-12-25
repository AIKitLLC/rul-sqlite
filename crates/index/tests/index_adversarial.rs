//! Aggressive adversarial, corruption, boundary, special-float, determinism,
//! and differential-oracle test suite for `rulite-index`.

use std::collections::{BTreeSet, HashMap};

use rulite_columns::{Dataset, SplitMix64, VectorColumn, VectorError};
use rulite_index::hnsw::{HnswIndex, HnswParams, HnswSearchScratch, RowFilter};
use rulite_index::hnsw_io::{HnswSidecarError, RULH_HEADER_LEN, RULH_MAGIC};
use rulite_index::ivf::{IvfIndex, IvfParams};
use rulite_index::planner::{
    plan_vector_search, probe_data_shape, probe_data_shape_le_bytes, AnnPolicy, DataRegime,
    DataShapeProfile, PlannerInput, SearchBackend,
};
use rulite_index::pruning::{
    count_via_zone_map, exists_via_bloom, filter_agg_pruned, ColumnZoneMap, PrunePred,
    SparsePkIndex, TileBloom, TileDecision, TILE,
};
use rulite_index::quant::{Bq1Index, Sq4Index, Sq8Index};
use rulite_index::quant_io::{
    write_bq1_sidecar, MappedBq1, MappedSq4, MappedSq8, QuantScratch, QuantSidecarError,
    RULQ_HEADER_LEN,
};
use rulite_index::rrf::{fuse_rrf_3way, rrf_contribution, RrfConfig};
use rulite_index::vector::{
    nearest_k, nearest_k_by_row, nearest_k_le_bytes, nearest_k_with_schedule, Metric, NearestK,
    Neighbor,
};
use rulite_index::{build_code_index, build_pk_index, tokenize, FtsIndex, MatchMode, TextMatch};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

fn resign_hdr(buf: &mut [u8]) {
    let h = fnv1a_update(FNV_OFFSET, &buf[0..120]);
    buf[120..128].copy_from_slice(&h.to_le_bytes());
}

fn resign_hdr_and_payload(buf: &mut [u8], hdr_len: usize) {
    let ph = fnv1a_update(FNV_OFFSET, &buf[hdr_len..]);
    buf[112..120].copy_from_slice(&ph.to_le_bytes());
    resign_hdr(buf);
}

fn to_le_bytes(col: &VectorColumn) -> Vec<u8> {
    col.as_slice()
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect()
}

fn sample_shape() -> DataShapeProfile {
    DataShapeProfile {
        sample_rows: 64,
        probe_queries: 8,
        cluster_contrast: 1.5,
        contrast_p25: 1.3,
        est_lid: 6.0,
        outlier_ratio: 2.0,
        regime: DataRegime::ModeratelyStructured,
    }
}

fn make_col(n: usize, dim: usize, seed: u64) -> VectorColumn {
    let mut rng = SplitMix64(seed);
    let mut data = Vec::with_capacity(n * dim);
    for _ in 0..(n * dim) {
        let v = ((rng.next_u64() >> 40) as f32 / (1u32 << 23) as f32) - 1.0;
        data.push(v);
    }
    VectorColumn::from_flat(dim, data).unwrap()
}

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

fn brute_nearest(
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
    k: usize,
    filter: Option<&[u32]>,
) -> Vec<Neighbor> {
    let rows: Vec<u32> = match filter {
        Some(f) => {
            let mut v = f.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        }
        None => (0..col.len() as u32).collect(),
    };
    let mut scored: Vec<Neighbor> = rows
        .into_iter()
        .map(|r| {
            let row = col.row(r as usize);
            let d = match metric {
                Metric::L2Squared => row
                    .iter()
                    .zip(query.iter())
                    .map(|(&a, &b)| {
                        let diff = a as f64 - b as f64;
                        diff * diff
                    })
                    .sum(),
                Metric::Cosine => {
                    let mut dot = 0.0f64;
                    let mut na = 0.0f64;
                    let mut nb = 0.0f64;
                    for (&a, &b) in row.iter().zip(query.iter()) {
                        let (af, bf) = (a as f64, b as f64);
                        dot += af * bf;
                        na += af * af;
                        nb += bf * bf;
                    }
                    if na == 0.0 || nb == 0.0 {
                        1.0
                    } else {
                        1.0 - dot / (na.sqrt() * nb.sqrt())
                    }
                }
            };
            Neighbor {
                row: r,
                distance: d,
            }
        })
        .collect();
    scored.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    scored.truncate(k);
    scored
}

#[test]
fn pruning_zone_map_nan_mixed_and_all_nan_never_misclassify() {
    let cols: Vec<Vec<f64>> = vec![
        vec![1.0, f64::NAN],
        vec![f64::NAN, 1.0],
        vec![f64::NAN, f64::NAN],
        vec![1.0, f64::NAN, 1.0],
        vec![f64::NEG_INFINITY, f64::NAN, f64::INFINITY],
        vec![-0.0, f64::NAN, 0.0],
        {
            let mut v = vec![5.0; TILE + 2];
            v[TILE] = f64::NAN;
            v
        },
        vec![f64::from_bits(0x7ff8_0000_0000_1234), 1.0],
        vec![f64::from_bits(0x7ff0_0000_0000_0001), 1.0], // signaling NaN
    ];
    let preds = [
        PrunePred::Eq(1.0),
        PrunePred::Eq(5.0),
        PrunePred::Eq(0.0),
        PrunePred::Eq(-0.0),
        PrunePred::Eq(f64::NAN),
        PrunePred::Lt(2.0),
        PrunePred::Le(1.0),
        PrunePred::Gt(0.0),
        PrunePred::Ge(1.0),
        PrunePred::Range(0.0, 2.0),
        PrunePred::Range(2.0, 0.0), // inverted
        PrunePred::Range(f64::NAN, 2.0),
        PrunePred::Range(0.0, f64::NAN),
        PrunePred::Range(f64::NEG_INFINITY, f64::INFINITY),
        PrunePred::Lt(f64::NAN),
        PrunePred::Ge(f64::NAN),
    ];

    for col in &cols {
        let zm = ColumnZoneMap::build(col);
        for &pred in &preds {
            for t in 0..zm.tiles() {
                let (s, e) = zm.tile_range(t);
                let has_nan = col[s..e].iter().any(|v| v.is_nan());
                let dec = zm.tile_decision(t, pred);
                if has_nan {
                    assert_eq!(
                        dec,
                        TileDecision::Partial,
                        "NaN tile must be Partial: col={col:?} tile={t} pred={pred:?}"
                    );
                }
                match dec {
                    TileDecision::All => assert!(
                        col[s..e].iter().all(|&v| pred.matches(v)),
                        "All mismatch: tile={t} pred={pred:?}"
                    ),
                    TileDecision::None => assert!(
                        !col[s..e].iter().any(|&v| pred.matches(v)),
                        "None mismatch: tile={t} pred={pred:?}"
                    ),
                    TileDecision::Partial => {}
                }
            }
            let (want_c, want_s) = brute_prune(col, pred);
            let (got_c, got_s, _) = filter_agg_pruned(col, col, pred, Some(&zm), true);
            assert_eq!(got_c, want_c, "count mismatch pred={pred:?} col={col:?}");
            assert_eq!(
                got_s.to_bits(),
                want_s.to_bits(),
                "sum mismatch pred={pred:?} col={col:?}"
            );
            if let Some((mc, st)) = count_via_zone_map(col, pred, &zm) {
                assert_eq!(mc, want_c, "metadata count mismatch pred={pred:?}");
                assert_eq!(st.column_bytes_read, 0);
                assert_eq!(st.rows_scanned, 0);
            }
        }
    }
}

#[test]
fn pruning_zone_map_mismatched_length_fails_safe_without_panic() {
    let col: Vec<f64> = (0..(TILE * 2 + 5)).map(|i| i as f64).collect();
    let shorter_zm = ColumnZoneMap::build(&col[..10]);
    let same_tiles_wrong_len_zm = ColumnZoneMap::build(&vec![999_999.0; TILE * 2 + 1]);

    for zm in [&shorter_zm, &same_tiles_wrong_len_zm] {
        assert!(count_via_zone_map(&col, PrunePred::Eq(5.0), zm).is_none());
        let (c, s, st) = filter_agg_pruned(&col, &col, PrunePred::Eq(5.0), Some(zm), true);
        let (wc, ws) = brute_prune(&col, PrunePred::Eq(5.0));
        assert_eq!((c, s.to_bits()), (wc, ws.to_bits()));
        assert_eq!(st.tiles_skipped, 0);
        assert_eq!(st.rows_scanned, col.len());
    }
}

#[test]
fn pruning_bloom_signed_zero_no_false_negatives_and_special_floats() {
    let cases: Vec<Vec<f64>> = vec![
        vec![-0.0],
        vec![0.0],
        vec![-0.0, 0.0],
        {
            let mut v = vec![1.0; TILE + 1];
            v[TILE] = -0.0;
            v
        },
        vec![
            f64::NEG_INFINITY,
            f64::MIN,
            -f64::MIN_POSITIVE,
            -f64::from_bits(1),
            -0.0,
            0.0,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::INFINITY,
            f64::NAN,
        ],
    ];
    for col in &cases {
        let bloom = TileBloom::build(col);
        for &probe in &[
            f64::NEG_INFINITY,
            f64::MIN,
            -f64::MIN_POSITIVE,
            -f64::from_bits(1),
            -0.0,
            0.0,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            1.0,
            f64::MAX,
            f64::INFINITY,
            f64::NAN,
            42.5,
        ] {
            let want = col.contains(&probe);
            let got = exists_via_bloom(col, &bloom, probe);
            assert_eq!(
                got.present,
                want,
                "bloom mismatch col_len={} probe={probe:?} bits={:#x}",
                col.len(),
                probe.to_bits()
            );
        }
    }

    // Tile-boundary + multi-seed PRNG fuzz: false negative rate must be identically 0.
    for seed in [0xA1u64, 0xB2, 0xC3] {
        let mut rng = SplitMix64(seed);
        let n = TILE * 2 + 1;
        let col: Vec<f64> = (0..n)
            .map(|i| {
                if i == 0 || i == TILE - 1 || i == TILE || i == n - 1 {
                    if i % 2 == 0 {
                        -0.0
                    } else {
                        0.0
                    }
                } else {
                    (rng.next_u64() % 500) as f64 - 250.0
                }
            })
            .collect();
        let bloom = TileBloom::build(&col);
        for &v in &col {
            assert!(exists_via_bloom(&col, &bloom, v).present);
            if v == 0.0 {
                assert!(exists_via_bloom(&col, &bloom, -v).present);
            }
        }
    }
}

#[test]
fn pruning_sparse_pk_nan_inverted_boundaries_and_determinism() {
    let empty: Vec<f64> = vec![];
    let sp_empty = SparsePkIndex::build(&empty);
    assert_eq!(sp_empty.tile_bounds(0.0, 10.0), (0, 0));
    assert_eq!(sp_empty.range_bounds(&empty, 0.0, 10.0), (0, 0));
    assert_eq!(sp_empty.point_tile(0.0), None);

    let single = vec![-0.0];
    let sp_single = SparsePkIndex::build(&single);
    assert_eq!(sp_single.point_tile(0.0), Some(0));
    assert_eq!(sp_single.point_tile(f64::NAN), None);
    assert_eq!(sp_single.range_bounds(&single, f64::NAN, 1.0), (0, 0));

    let mut pk = Vec::with_capacity(TILE * 2 + 1);
    pk.push(f64::NEG_INFINITY);
    pk.extend(std::iter::repeat_n(-0.0, 500));
    pk.extend(std::iter::repeat_n(0.0, 524));
    pk.extend((0..TILE).map(|i| (i / 10) as f64));
    pk.push(f64::INFINITY);
    let sp = SparsePkIndex::build(&pk);

    let bounds = [
        (f64::NEG_INFINITY, f64::INFINITY),
        (f64::NAN, 5.0),
        (5.0, f64::NAN),
        (f64::NAN, f64::NAN),
        (10.0, 2.0),
        (0.0, 0.0),
        (-0.0, 0.0),
        (-0.0, 1.0),
        (0.0, 1.0),
        (50.0, 60.0),
        (f64::INFINITY, f64::INFINITY),
    ];
    for (lo, hi) in bounds {
        let (s, e) = sp.range_bounds(&pk, lo, hi);
        let brute: Vec<usize> = (0..pk.len())
            .filter(|&i| pk[i] >= lo && pk[i] < hi)
            .collect();
        let got: Vec<usize> = (s..e).collect();
        assert_eq!(got, brute, "sparse range mismatch for ({lo}, {hi})");
    }
    assert_eq!(sp.point_tile(f64::NAN), None);
    assert_eq!(sp.point_tile(0.0), Some(0));
    assert_eq!(sp.point_tile(f64::NEG_INFINITY), Some(0));
    assert_eq!(sp.point_tile(f64::INFINITY), Some(sp.zm.tiles() - 1));
}

#[test]
fn pk_and_code_index_nan_queries_and_extreme_bounds() {
    let empty_ds = Dataset {
        n: 0,
        id: vec![],
        category: vec![],
        amount: vec![],
    };
    let pk_empty = build_pk_index(&empty_ds);
    assert_eq!(pk_empty.point(0.0), None);
    assert_eq!(pk_empty.point(f64::NAN), None);
    assert_eq!(pk_empty.range_bounds(f64::NAN, 10.0), (0, 0));

    let ds = Dataset {
        n: 5,
        id: vec![f64::NEG_INFINITY, -0.0, 0.0, 2.0, f64::INFINITY],
        category: vec![0.0; 5],
        amount: vec![10.0, 20.0, 30.0, 40.0, 50.0],
    };
    let pk = build_pk_index(&ds);
    assert_eq!(pk.point(f64::NAN), None);
    assert_eq!(pk.point(f64::NEG_INFINITY), Some(10.0));
    assert_eq!(pk.point(f64::INFINITY), Some(50.0));
    assert!(pk.point(0.0).is_some());
    assert!(pk.point(-0.0).is_some());
    assert_eq!(pk.range_bounds(f64::NAN, 5.0), (0, 0));
    assert_eq!(pk.range_bounds(0.0, f64::NAN), (1, 1));
    assert_eq!(pk.range_bounds(5.0, 0.0), (4, 4));

    let c_empty = build_code_index(&[]);
    assert_eq!(c_empty.distinct(), 0);
    assert!(c_empty.rows_for_code(f64::NAN).is_empty());
    assert!(c_empty.rows_in_code_range(f64::NAN, 1.0).is_empty());

    let col = vec![3.0, -0.0, 0.0, 3.0, 1.0, f64::NEG_INFINITY, f64::INFINITY];
    let cidx = build_code_index(&col);
    assert_eq!(cidx.distinct(), 5);
    assert!(cidx.rows_for_code(f64::NAN).is_empty());
    assert_eq!(cidx.rows_for_code(0.0), &[1, 2]);
    assert_eq!(cidx.rows_for_code(-0.0), &[1, 2]);
    for (lo, hi) in [
        (f64::NAN, 5.0),
        (0.0, f64::NAN),
        (f64::NAN, f64::NAN),
        (3.0, 1.0),
        (1.0, 1.0),
        (-0.0, 3.0),
        (f64::NEG_INFINITY, f64::INFINITY),
    ] {
        let got = cidx.rows_in_code_range(lo, hi);
        let want: BTreeSet<usize> = (0..col.len())
            .filter(|&i| col[i] >= lo && col[i] < hi)
            .collect();
        let got_set: BTreeSet<usize> = got.iter().copied().collect();
        assert_eq!(got_set, want, "code range mismatch for ({lo}, {hi})");
    }
}

#[test]
#[should_panic(expected = "NaN")]
fn pk_index_rejects_single_nan_consistently() {
    let ds = Dataset {
        n: 1,
        id: vec![f64::NAN],
        category: vec![0.0],
        amount: vec![1.0],
    };
    let _ = build_pk_index(&ds);
}

#[test]
fn rrf_duplicate_rows_special_floats_and_oracle_fuzz() {
    // Empty & k=0 & k=usize::MAX
    let cfg = RrfConfig::default();
    assert!(fuse_rrf_3way(&[], &[], &[], cfg, 10, |_| 0.0).is_empty());
    assert!(fuse_rrf_3way(&[(0, 1.0)], &[0], &[(0, 0.1)], cfg, 0, |_| 0.1).is_empty());
    let max_k = fuse_rrf_3way(&[(0, 1.0)], &[0], &[(0, 0.1)], cfg, usize::MAX, |_| 0.1);
    assert_eq!(max_k.len(), 1);
    assert_eq!(rrf_contribution(None, 60.0), 0.0);

    // Duplicate rows in bm25_ranked must keep first (best score, best rank) without shifting row 20 to rank 3.
    let bm25_dup = [(10u32, 5.0), (10, 1.0), (20, 4.0)];
    let got = fuse_rrf_3way(
        &bm25_dup,
        &[10, 10, 20],
        &[(10, 0.2), (10, 0.9)],
        cfg,
        10,
        |r| {
            if r == 10 {
                0.2
            } else {
                0.5
            }
        },
    );
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].row, 10);
    assert_eq!(got[0].bm25_score, 5.0);
    assert_eq!(got[0].bm25_rank, Some(1));
    assert_eq!(got[1].row, 20);
    assert_eq!(got[1].bm25_score, 4.0);
    assert_eq!(got[1].bm25_rank, Some(2));

    // Special float distances & config (no panics, deterministic total order).
    let cfg_nan = RrfConfig {
        rrf_k: f64::NAN,
        candidate_k: 0,
        max_vec_distance: Some(f64::NAN),
    };
    let out_nan = fuse_rrf_3way(&[(1, f64::NAN)], &[1], &[(2, 0.1)], cfg_nan, 5, |_| {
        f64::NAN
    });
    assert!(out_nan.is_empty());

    let cfg_inf = RrfConfig {
        rrf_k: 60.0,
        candidate_k: 100,
        max_vec_distance: None,
    };
    let out_inf = fuse_rrf_3way(
        &[(1, -0.0), (2, f64::NEG_INFINITY)],
        &[],
        &[(3, f64::INFINITY), (4, f64::NAN)],
        cfg_inf,
        10,
        |r| match r {
            1 => -0.0,
            2 => 0.0,
            3 => f64::INFINITY,
            _ => f64::NAN,
        },
    );
    assert_eq!(out_inf.len(), 2);
    assert_eq!(out_inf[0].row, 1);
    assert_eq!(out_inf[1].row, 2);

    // 3-seed PRNG fuzz determinism & exact ordering invariant.
    for seed in [1u64, 2, 3] {
        let mut rng = SplitMix64(0x5252_4600 ^ seed);
        let mut bm = Vec::new();
        for i in 0..30 {
            bm.push(((rng.next_u64() % 20) as u32, (30 - i) as f64));
        }
        let fts: Vec<u32> = (0..25).map(|_| (rng.next_u64() % 25) as u32).collect();
        let vecs: Vec<(u32, f64)> = (0..20)
            .map(|_| {
                (
                    (rng.next_u64() % 25) as u32,
                    (rng.next_u64() % 120) as f64 / 100.0,
                )
            })
            .collect();
        let a = fuse_rrf_3way(&bm, &fts, &vecs, cfg, 15, |r| (r as f64) * 0.04);
        let b = fuse_rrf_3way(&bm, &fts, &vecs, cfg, 15, |r| (r as f64) * 0.04);
        assert_eq!(a, b);
        for w in a.windows(2) {
            let ord = w[1]
                .rrf_score
                .total_cmp(&w[0].rrf_score)
                .then(w[1].bm25_score.total_cmp(&w[0].bm25_score))
                .then(w[0].row.cmp(&w[1].row));
            assert!(ord.is_le());
        }
        let unique: BTreeSet<u32> = a.iter().map(|h| h.row).collect();
        assert_eq!(unique.len(), a.len());
    }
}

#[test]
fn fts_empty_unicode_combining_emoji_nul_duplicates_and_determinism() {
    let empty = FtsIndex::build_from_strs(&[]);
    assert_eq!(empty.n_docs, 0);
    assert_eq!(empty.vocab_len(), 0);
    assert!(empty.postings_for("x").is_empty());
    assert!(empty
        .search(&TextMatch {
            text_col: 0,
            terms: "x".into(),
            mode: MatchMode::Any,
        })
        .is_empty());

    let docs = [
        "",
        "\0\0\t\n---🔥🚀",
        "İstanbul café\0naïve 東京",
        "a a a",
        "a a",
        "e\u{0301}clair",
        "single",
    ];
    let ix1 = FtsIndex::build_from_strs(&docs);
    let ix2 = FtsIndex::build_from_strs(&docs);
    assert_eq!(ix1.vocab_len(), ix2.vocab_len());
    assert_eq!(ix1.total_tokens(), ix2.total_tokens());

    // Turkish dotted capital I expands on to_lowercase to 'i' + U+0307 (mark splits token).
    assert_eq!(tokenize("İstanbul"), vec!["i", "stanbul"]);
    assert_eq!(ix1.postings_for("i"), vec![2]);
    assert_eq!(ix1.postings_for("stanbul"), vec![2]);
    assert_eq!(ix1.postings_for("café"), vec![2]);
    assert_eq!(ix1.postings_for("東京"), vec![2]);
    assert_eq!(ix1.postings_for("e"), vec![5]);
    assert_eq!(ix1.postings_for("clair"), vec![5]);

    // Overlapping repeated phrase matches.
    assert_eq!(
        ix1.search(&TextMatch {
            text_col: 0,
            terms: "a a".into(),
            mode: MatchMode::Phrase,
        }),
        vec![3, 4]
    );
    assert_eq!(
        ix1.search(&TextMatch {
            text_col: 0,
            terms: "a a a".into(),
            mode: MatchMode::Phrase,
        }),
        vec![3]
    );

    // Tile-boundary (1023, 1024, 1025) check vs independent naive oracle.
    let mut big_docs: Vec<String> = Vec::with_capacity(TILE + 3);
    for i in 0..(TILE + 3) {
        if i == 0 || i == TILE - 1 || i == TILE || i == TILE + 1 {
            big_docs.push("edge common".to_string());
        } else {
            big_docs.push("common".to_string());
        }
    }
    let refs: Vec<&str> = big_docs.iter().map(String::as_str).collect();
    let ix = FtsIndex::build_from_strs(&refs);
    let mut oracle: HashMap<String, Vec<u32>> = HashMap::new();
    for (r, d) in refs.iter().enumerate() {
        for t in tokenize(d) {
            let e = oracle.entry(t).or_default();
            if e.last() != Some(&(r as u32)) {
                e.push(r as u32);
            }
        }
    }
    for term in ["edge", "common"] {
        assert_eq!(ix.postings_for(term), oracle[term]);
    }
}

#[test]
fn vector_unbounded_k_and_extreme_floats_across_all_entrypoints() {
    for dim in [1usize, 7, 64, 65] {
        let mut data = Vec::new();
        // Zero vector, -0.0, subnormal, normal, large finite.
        data.extend(std::iter::repeat_n(0.0f32, dim));
        data.extend(std::iter::repeat_n(-0.0f32, dim));
        data.extend(std::iter::repeat_n(f32::from_bits(1), dim));
        data.extend((0..dim).map(|d| (d as f32 + 1.0) * 0.25));
        data.extend(std::iter::repeat_n(1e20f32, dim));
        let col = VectorColumn::from_flat(dim, data).unwrap();
        let raw = to_le_bytes(&col);

        for metric in [Metric::L2Squared, Metric::Cosine] {
            for qv in [
                vec![0.0f32; dim],
                vec![-0.0f32; dim],
                vec![f32::from_bits(1); dim],
                vec![1.0f32; dim],
            ] {
                for k in [0usize, 1, 3, usize::MAX] {
                    let q = NearestK {
                        vector_col: 0,
                        query: qv.clone(),
                        k,
                        metric,
                        filter: Some(vec![4, 2, 2, 0, 1]),
                    };
                    let want = brute_nearest(&col, &qv, metric, k, q.filter.as_deref());
                    let r1 = nearest_k(&col, &q).unwrap();
                    let r2 = nearest_k_with_schedule(&col, &q, 0, 0).unwrap();
                    let r3 = nearest_k_by_row(col.len(), dim, &q, |r, dst| {
                        dst.copy_from_slice(col.row(r));
                    })
                    .unwrap();
                    let r4 = nearest_k_le_bytes(col.len(), dim, &raw, &q).unwrap();
                    for got in [r1, r2, r3, r4] {
                        assert_eq!(got.len(), want.len());
                        for (a, b) in got.iter().zip(&want) {
                            assert_eq!(a.row, b.row);
                            assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                        }
                    }
                }
            }
        }

        // Fail-closed validation even when k == 0.
        let bad_filter = NearestK {
            vector_col: 0,
            query: vec![0.0; dim],
            k: 0,
            metric: Metric::L2Squared,
            filter: Some(vec![col.len() as u32]),
        };
        assert!(nearest_k(&col, &bad_filter).is_err());
        assert!(nearest_k_by_row(col.len(), dim, &bad_filter, |_, _| {}).is_err());
        assert!(nearest_k_le_bytes(col.len(), dim, &raw, &bad_filter).is_err());

        let nan_q = NearestK {
            vector_col: 0,
            query: vec![f32::NAN; dim],
            k: 0,
            metric: Metric::Cosine,
            filter: None,
        };
        assert_eq!(
            nearest_k(&col, &nan_q),
            Err(VectorError::NonFinite { index: 0 })
        );
        assert_eq!(
            nearest_k_le_bytes(usize::MAX, dim, &raw, &bad_filter).err(),
            Some(VectorError::DimMismatch {
                expected: usize::MAX,
                got: raw.len(),
            })
        );
    }

    // Empty column
    let empty = VectorColumn::from_flat(4, vec![]).unwrap();
    let q_empty = NearestK {
        vector_col: 0,
        query: vec![0.0; 4],
        k: usize::MAX,
        metric: Metric::Cosine,
        filter: None,
    };
    assert!(nearest_k(&empty, &q_empty).unwrap().is_empty());
    assert!(nearest_k_by_row(0, 4, &q_empty, |_, _| {})
        .unwrap()
        .is_empty());
    assert!(nearest_k_le_bytes(0, 4, &[], &q_empty).unwrap().is_empty());
}

#[test]
fn ivf_zero_train_sample_zero_nlist_empty_and_determinism() {
    let empty = VectorColumn::from_flat(4, vec![]).unwrap();
    let ivf_empty = IvfIndex::build(&empty, IvfParams::default()).unwrap();
    assert_eq!(ivf_empty.nlist(), 0);
    let q0 = NearestK {
        vector_col: 0,
        query: vec![0.0; 4],
        k: 5,
        metric: Metric::L2Squared,
        filter: None,
    };
    assert!(ivf_empty.search(&empty, &q0, 4).unwrap().is_empty());

    let col = make_col(65, 17, 0x1BF_0001);
    let p_edge = IvfParams {
        nlist: 0,
        seed: 7,
        max_iters: 0,
        train_sample: 0,
    };
    let a = IvfIndex::build(&col, p_edge).unwrap();
    let b = IvfIndex::build(&col, p_edge).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.nlist(), 1);

    let p_big = IvfParams {
        nlist: 1_000,
        seed: 9,
        max_iters: 5,
        train_sample: 1,
    };
    let c = IvfIndex::build(&col, p_big).unwrap();
    assert_eq!(c.nlist(), col.len());
    let q = NearestK {
        vector_col: 0,
        query: col.row(3).to_vec(),
        k: usize::MAX,
        metric: Metric::Cosine,
        filter: Some(vec![10, 3, 3, 64]),
    };
    let want = nearest_k(&col, &q).unwrap();
    let p0 = c.search(&col, &q, 0).unwrap();
    let p1 = c.search(&col, &q, 1).unwrap();
    assert_eq!(p0, p1, "nprobe=0 must behave identically to nprobe=1");
    assert!(p0.iter().all(|nb| [3, 10, 64].contains(&nb.row)));
    assert_eq!(c.search(&col, &q, usize::MAX).unwrap(), want);
}

#[test]
fn bq1_sq4_sq8_duplicate_filter_edge_dims_and_determinism() {
    // Regression: duplicate filter IDs must never shrink the returned neighbor count on BQ1.
    let col3 = VectorColumn::from_flat(
        4,
        vec![1.0, 0.0, 0.0, 0.0, 5.0, 5.0, 5.0, 5.0, 1.0, 0.1, 0.0, 0.0],
    )
    .unwrap();
    let raw3 = to_le_bytes(&col3);
    for metric in [Metric::L2Squared, Metric::Cosine] {
        let q = NearestK {
            vector_col: 0,
            query: vec![1.0, 0.0, 0.0, 0.0],
            k: 2,
            metric,
            filter: Some(vec![0, 0, 2]),
        };
        let want = brute_nearest(&col3, &q.query, metric, 2, q.filter.as_deref());
        let bq1 = Bq1Index::build(&col3, metric).unwrap();
        let sq4 = Sq4Index::build(&col3, metric).unwrap();
        let sq8 = Sq8Index::build(&col3, metric).unwrap();
        assert_eq!(bq1.search(&col3, &q, 2).unwrap(), want);
        assert_eq!(bq1.search_le_bytes(3, 4, &raw3, &q, 2).unwrap(), want);
        assert_eq!(sq4.search(&col3, &q, 2).unwrap(), want);
        assert_eq!(sq8.search(&col3, &q, 2).unwrap(), want);

        let mut buf = Vec::new();
        write_bq1_sidecar(&mut buf, &bq1, 0xAA, sample_shape()).unwrap();
        let mb = MappedBq1::from_backing(buf, 3, 4, metric, 0xAA).unwrap();
        assert_eq!(
            mb.search_filtered(
                &col3,
                &q.query,
                2,
                metric,
                2,
                q.filter.as_deref(),
                RowFilter::All
            )
            .unwrap(),
            want
        );
    }

    // Boundary row counts & dims + LE-bytes parity + zero-norm Cosine.
    for (n, dim) in [(0usize, 1usize), (1, 1), (63, 2), (64, 63), (65, 65)] {
        let mut col = make_col(n, dim, (n * 100 + dim) as u64);
        if n > 0 {
            let mut flat = col.as_slice().to_vec();
            flat[..dim].fill(0.0); // force zero-norm row 0
            col = VectorColumn::from_flat(dim, flat).unwrap();
        }
        let raw = to_le_bytes(&col);
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let bq_a = Bq1Index::build(&col, metric).unwrap();
            let bq_b = Bq1Index::build_from_le_bytes(n, dim, &raw, metric).unwrap();
            assert_eq!(bq_a, bq_b);
            let s4_a = Sq4Index::build(&col, metric).unwrap();
            let s4_b = Sq4Index::build_from_le_bytes(n, dim, &raw, metric).unwrap();
            assert_eq!(s4_a, s4_b);
            let s8_a = Sq8Index::build(&col, metric).unwrap();
            let s8_b = Sq8Index::build_from_le_bytes(n, dim, &raw, metric).unwrap();
            assert_eq!(s8_a, s8_b);

            let mut buf_q = Vec::new();
            write_bq1_sidecar(&mut buf_q, &bq_a, 0x55, sample_shape()).unwrap();
            let mb = MappedBq1::from_backing(buf_q, n, dim, metric, 0x55).unwrap();
            mb.verify_checksum().unwrap();

            let mut buf4 = Vec::new();
            s4_a.write_sidecar(&mut buf4, 0x55, sample_shape()).unwrap();
            let m4 = MappedSq4::from_backing(buf4, n, dim, metric, 0x55).unwrap();
            m4.verify_checksum().unwrap();

            let mut buf8 = Vec::new();
            s8_a.write_sidecar(&mut buf8, 0x55, sample_shape()).unwrap();
            let m8 = MappedSq8::from_backing(buf8, n, dim, metric, 0x55).unwrap();
            m8.verify_checksum().unwrap();

            let mut sc = QuantScratch::with_capacity_and_rows(dim, 16, n);
            let mut out = Vec::new();
            let qv = vec![0.0f32; dim];
            mb.search_hot_with_scratch_le_bytes(
                n,
                dim,
                &raw,
                &qv,
                usize::MAX,
                metric,
                16,
                RowFilter::All,
                &mut sc,
                &mut out,
            )
            .unwrap();
            assert_eq!(out.len(), n);
            m4.search_hot_with_scratch_le_bytes(
                n,
                dim,
                &raw,
                &qv,
                usize::MAX,
                metric,
                16,
                RowFilter::All,
                &mut sc,
                &mut out,
            )
            .unwrap();
            assert_eq!(out.len(), n);
            m8.search_hot_with_scratch_le_bytes(
                n,
                dim,
                &raw,
                &qv,
                usize::MAX,
                metric,
                16,
                RowFilter::All,
                &mut sc,
                &mut out,
            )
            .unwrap();
            assert_eq!(out.len(), n);
        }
    }

    // Non-finite raw LE bytes rejected cleanly on build.
    let mut bad_raw = vec![0u8; 4 * 4];
    bad_raw[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert_eq!(
        Sq4Index::build_from_le_bytes(1, 4, &bad_raw, Metric::L2Squared).err(),
        Some(VectorError::NonFinite { index: 2 })
    );
    assert_eq!(
        Sq8Index::build_from_le_bytes(1, 4, &bad_raw, Metric::Cosine).err(),
        Some(VectorError::NonFinite { index: 2 })
    );
    assert_eq!(
        Bq1Index::build_from_le_bytes(1, 4, &bad_raw, Metric::L2Squared).err(),
        Some(VectorError::NonFinite { index: 2 })
    );
}

#[test]
fn rulq1_sidecars_adversarial_truncation_bitflip_header_and_zbits() {
    let mut flat = make_col(65, 16, 0x9100).as_slice().to_vec();
    flat[..16].fill(0.0); // row 0 zero norm -> has_zero_norm = 1 for Cosine
    let col = VectorColumn::from_flat(16, flat).unwrap();
    let cs = 0x1122_3344_5566_7788u64;

    let sq8 = Sq8Index::build(&col, Metric::Cosine).unwrap();
    let mut good8 = Vec::new();
    sq8.write_sidecar(&mut good8, cs, sample_shape()).unwrap();

    // Every header truncation length 0..RULQ_HEADER_LEN must Err cleanly.
    for len in 0..RULQ_HEADER_LEN {
        assert!(matches!(
            MappedSq8::from_backing(good8[..len].to_vec(), 65, 16, Metric::Cosine, cs),
            Err(QuantSidecarError::TruncatedHeader { got }) if got == len
        ));
    }

    // Crafted header corruptions with valid checksums.
    let check_err = |mut buf: Vec<u8>, exp_n: usize, exp_dim: usize, exp_m: Metric| {
        resign_hdr(&mut buf);
        assert!(
            MappedSq8::from_backing(buf, exp_n, exp_dim, exp_m, cs).is_err(),
            "corrupt RULQ1 header must be rejected"
        );
    };
    let mut b = good8.clone();
    b[8] = 99;
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[9] = 99;
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[10] = 2;
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[11] = 3;
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[12..16].copy_from_slice(&0u32.to_le_bytes());
    check_err(b, 65, 0, Metric::Cosine);
    let mut b = good8.clone();
    b[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[16..24].copy_from_slice(&(u64::from(u32::MAX) + 1).to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[32..40].copy_from_slice(&f64::NAN.to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[40..48].copy_from_slice(&0.0f64.to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[40..48].copy_from_slice(&(-1.0f64).to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[40..48].copy_from_slice(&f64::INFINITY.to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[56..64].copy_from_slice(&(-0.1f64).to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[64..72].copy_from_slice(&f64::NAN.to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[96..104].copy_from_slice(&u64::MAX.to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);
    let mut b = good8.clone();
    b[104..112].copy_from_slice(&u64::MAX.to_le_bytes());
    check_err(b, 65, 16, Metric::Cosine);

    // Non-zero padding bit in zero_norm_bits (n=65 -> word 1 bit 1 is padding).
    let mut bad_pad = good8.clone();
    let last_word = bad_pad.len() - 8;
    bad_pad[last_word] |= 0x02;
    resign_hdr_and_payload(&mut bad_pad, RULQ_HEADER_LEN);
    assert!(matches!(
        MappedSq8::from_backing(bad_pad, 65, 16, Metric::Cosine, cs),
        Err(QuantSidecarError::BadFlag(_))
    ));

    // has_zero_norm disagrees with zero_norm_bits.
    let mut bad_flag = good8.clone();
    bad_flag[10] = 0;
    resign_hdr(&mut bad_flag);
    assert!(matches!(
        MappedSq8::from_backing(bad_flag, 65, 16, Metric::Cosine, cs),
        Err(QuantSidecarError::BadFlag(_))
    ));

    // L2Squared with has_zero_norm = 1 rejected.
    let sq4_l2 = Sq4Index::build(&col, Metric::L2Squared).unwrap();
    let mut good4 = Vec::new();
    sq4_l2
        .write_sidecar(&mut good4, cs, sample_shape())
        .unwrap();
    good4[10] = 1;
    resign_hdr(&mut good4);
    assert!(matches!(
        MappedSq4::from_backing(good4, 65, 16, Metric::L2Squared, cs),
        Err(QuantSidecarError::BadFlag(_))
    ));

    // BQ1 non-finite mean & truncated means rejected.
    let bq1 = Bq1Index::build(&col, Metric::Cosine).unwrap();
    let mut good_bq = Vec::new();
    write_bq1_sidecar(&mut good_bq, &bq1, cs, sample_shape()).unwrap();
    let mut bad_inf = good_bq.clone();
    let mean_off = bad_inf.len() - 16 * 4;
    bad_inf[mean_off..mean_off + 4].copy_from_slice(&f32::NEG_INFINITY.to_le_bytes());
    resign_hdr_and_payload(&mut bad_inf, RULQ_HEADER_LEN);
    assert!(matches!(
        MappedBq1::from_backing(bad_inf, 65, 16, Metric::Cosine, cs),
        Err(QuantSidecarError::InvalidBounds)
    ));

    // PRNG bit-flip fuzz: never panics.
    let mut rng = SplitMix64(0xB17F_1199);
    for _ in 0..300 {
        let mut f = good_bq.clone();
        let pos = (rng.next_u64() as usize) % f.len();
        f[pos] ^= 1u8 << (rng.next_u64() % 8);
        if let Ok(m) = MappedBq1::from_backing(f, 65, 16, Metric::Cosine, cs) {
            let _ = m.verify_checksum();
        }
    }
}

#[test]
fn rulh1_hnsw_sidecar_adversarial_graph_and_extreme_search() {
    let cs = 0xDEAD_BEEF_1234_5678u64;
    // n=0 and n=1 round-trip + extreme Cosine vectors.
    for n in [0usize, 1] {
        let col = if n == 0 {
            VectorColumn::from_flat(8, vec![]).unwrap()
        } else {
            VectorColumn::from_flat(8, vec![f32::from_bits(1); 8]).unwrap()
        };
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let idx = HnswIndex::build(
                &col,
                HnswParams {
                    m: 0, // clamped to 2
                    ef_construction: 0,
                    seed: 1,
                    metric,
                },
            )
            .unwrap();
            let mut bytes = Vec::new();
            idx.write_sidecar(&mut bytes, cs).unwrap();
            let loaded = HnswIndex::from_sidecar_bytes(&bytes, n, 8, metric, cs, true).unwrap();
            assert_eq!(loaded.layers(), idx.layers());
            let mut sc = HnswSearchScratch::new(n);
            let res = loaded
                .search_filtered_with_scratch(
                    &col,
                    &[1e25; 8],
                    usize::MAX,
                    metric,
                    0,
                    RowFilter::All,
                    &mut sc,
                )
                .unwrap();
            assert_eq!(res.len(), n);
        }
    }

    let mut flat = make_col(40, 16, 0x4E57).as_slice().to_vec();
    flat[..16].fill(0.0); // zero norm row 0
    flat[16..32].fill(f32::from_bits(1)); // subnormal row 1
    flat[32..48].fill(1e30); // extreme large row 2
    let col = VectorColumn::from_flat(16, flat).unwrap();
    let raw = to_le_bytes(&col);
    let idx1 = HnswIndex::build(
        &col,
        HnswParams {
            m: 4,
            ef_construction: 16,
            seed: 42,
            metric: Metric::Cosine,
        },
    )
    .unwrap();
    let idx2 = HnswIndex::build(
        &col,
        HnswParams {
            m: 4,
            ef_construction: 16,
            seed: 42,
            metric: Metric::Cosine,
        },
    )
    .unwrap();
    let mut good = Vec::new();
    let mut good2 = Vec::new();
    idx1.write_sidecar(&mut good, cs).unwrap();
    idx2.write_sidecar(&mut good2, cs).unwrap();
    assert_eq!(good, good2);

    // Search parity with extreme query & empty/full filters.
    let mut sc1 = HnswSearchScratch::new(40);
    let mut sc2 = HnswSearchScratch::new(40);
    let full_bits = vec![u64::MAX; 1];
    for filter in [
        RowFilter::All,
        RowFilter::IncludeBitset {
            words: &[],
            allowed_count: 0,
        },
        RowFilter::ExcludeBitset {
            words: &full_bits,
            excluded_count: 40,
        },
    ] {
        for qv in [vec![0.0; 16], vec![1e30; 16], col.row(5).to_vec()] {
            let a = idx1
                .search_filtered_with_scratch(&col, &qv, 5, Metric::Cosine, 16, filter, &mut sc1)
                .unwrap();
            let b = idx1
                .search_filtered_le_bytes_with_scratch(
                    40,
                    16,
                    &raw,
                    &qv,
                    5,
                    Metric::Cosine,
                    16,
                    filter,
                    &mut sc2,
                )
                .unwrap();
            assert_eq!(a, b);
        }
    }

    // Header truncations & corruptions.
    for len in 0..RULH_HEADER_LEN {
        assert!(matches!(
            HnswIndex::from_sidecar_bytes(&good[..len], 40, 16, Metric::Cosine, cs, false),
            Err(HnswSidecarError::TruncatedHeader { got }) if got == len
        ));
    }
    let check_bad = |mut buf: Vec<u8>, exp_n: usize, exp_dim: usize, exp_m: Metric| {
        resign_hdr(&mut buf);
        assert!(HnswIndex::from_sidecar_bytes(&buf, exp_n, exp_dim, exp_m, cs, false).is_err());
    };
    let mut b = good.clone();
    b[8] = 9;
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[9] = 2;
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[9] = 0;
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[32..36].copy_from_slice(&1u32.to_le_bytes());
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[36..40].copy_from_slice(&99u32.to_le_bytes());
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[40..44].copy_from_slice(&40u32.to_le_bytes());
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[44..48].copy_from_slice(&41u32.to_le_bytes());
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[48..56].copy_from_slice(&u64::MAX.to_le_bytes());
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[80..88].copy_from_slice(&u64::MAX.to_le_bytes());
    check_bad(b, 40, 16, Metric::Cosine);
    let mut b = good.clone();
    b[88] = 1;
    check_bad(b, 40, 16, Metric::Cosine);

    // Crafted trailing byte in upper_blob (recomputed upper_blob_bytes & checksums).
    let mut trail = good.clone();
    trail.push(0xAA);
    let old_ub = u64::from_le_bytes(trail[80..88].try_into().unwrap());
    trail[80..88].copy_from_slice(&(old_ub + 1).to_le_bytes());
    resign_hdr_and_payload(&mut trail, RULH_HEADER_LEN);
    assert!(matches!(
        HnswIndex::from_sidecar_bytes(&trail, 40, 16, Metric::Cosine, cs, true),
        Err(HnswSidecarError::InvalidGraph(
            "trailing unparsed bytes in upper_blob"
        ))
    ));

    // Crafted invalid magic check.
    let mut magic = good.clone();
    magic[..8].copy_from_slice(b"BADMAGIC");
    assert_ne!(&magic[..8], RULH_MAGIC);
    assert_eq!(
        HnswIndex::verify_sidecar_bytes(&magic),
        Err(HnswSidecarError::BadMagic)
    );

    // PRNG bit-flip fuzz: never panics or OOMs.
    let mut rng = SplitMix64(0x484E_5357);
    for _ in 0..400 {
        let mut f = good.clone();
        let pos = (rng.next_u64() as usize) % f.len();
        f[pos] ^= 1u8 << (rng.next_u64() % 8);
        if let Ok(loaded) = HnswIndex::from_sidecar_bytes(&f, 40, 16, Metric::Cosine, cs, false) {
            let mut sc = HnswSearchScratch::new(40);
            let _ = loaded.search_filtered_with_scratch(
                &col,
                col.row(0),
                5,
                Metric::Cosine,
                16,
                RowFilter::All,
                &mut sc,
            );
        }
    }
}

#[test]
fn planner_edge_cases_and_determinism() {
    let empty = VectorColumn::from_flat(8, vec![]).unwrap();
    let p_empty = probe_data_shape(&empty, Metric::L2Squared);
    assert_eq!(p_empty.regime, DataRegime::UniformHighDim);
    assert_eq!(
        probe_data_shape_le_bytes(0, 8, &[], Metric::L2Squared),
        p_empty
    );

    // All-zero Cosine vectors (n >= 64).
    let zeros = VectorColumn::from_flat(8, vec![0.0; 64 * 8]).unwrap();
    let p_zero = probe_data_shape(&zeros, Metric::Cosine);
    assert_eq!(p_zero.regime, DataRegime::UniformHighDim);
    assert_eq!(p_zero.probe_queries, 0);

    // Non-finite bytes & mismatched byte length & overflow.
    let mut bad = vec![0u8; 64 * 8 * 4];
    bad[..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert_eq!(
        probe_data_shape_le_bytes(64, 8, &bad, Metric::L2Squared).probe_queries,
        0
    );
    assert_eq!(
        probe_data_shape_le_bytes(usize::MAX, 8, &[], Metric::L2Squared).probe_queries,
        0
    );

    // Identical vectors (n = 64, dim = 1).
    let same = VectorColumn::from_flat(1, vec![5.0; 64]).unwrap();
    let p_same = probe_data_shape(&same, Metric::L2Squared);
    assert_eq!(p_same.cluster_contrast, 1.0);

    // plan_vector_search edge inputs: NaN/inf shape, allowed > total, k=usize::MAX, unavailable forced backend.
    let nan_shape = DataShapeProfile {
        sample_rows: 100,
        probe_queries: 1,
        cluster_contrast: f64::NAN,
        contrast_p25: f64::INFINITY,
        est_lid: -1.0,
        outlier_ratio: f64::NAN,
        regime: DataRegime::Clustered,
    };
    let inp = PlannerInput {
        total_rows: 0,
        allowed_rows: 100_000,
        dim: 128,
        k: 0,
        policy: AnnPolicy::fast_95().force(SearchBackend::Hnsw),
        shape: Some(nan_shape),
        has_bq1: false,
        has_sq4: false,
        has_sq8: false,
        has_hnsw: false,
        hnsw_m: 0,
    };
    let plan1 = plan_vector_search(&inp);
    let plan2 = plan_vector_search(&inp);
    assert_eq!(plan1.backend, plan2.backend);
    assert_eq!(plan1.reason, plan2.reason);
    assert_eq!(plan1.selectivity.to_bits(), plan2.selectivity.to_bits());
    assert_eq!(plan1.backend, SearchBackend::Exact);
    assert_eq!(plan1.selectivity, 0.0);

    let inp_maxk = PlannerInput {
        total_rows: 100_000,
        allowed_rows: 100_000,
        dim: 128,
        k: usize::MAX,
        policy: AnnPolicy::high_99(),
        shape: Some(sample_shape()),
        has_bq1: true,
        has_sq4: true,
        has_sq8: true,
        has_hnsw: true,
        hnsw_m: 16,
    };
    assert_eq!(plan_vector_search(&inp_maxk).backend, SearchBackend::Exact);
}
