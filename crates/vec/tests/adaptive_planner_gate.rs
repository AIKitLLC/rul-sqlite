//! Fast, comprehensive hard tests for the Adaptive Vector Search Planner
//! (`Exact` vs `QuantizedScan(Sq4|Sq8)` vs `Hnsw`) integrated into `rulite-vec`
//! (issues #9, #35, #102).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use rulite_columns::SplitMix64;
use rulite_vec::{
    splitmix_vector, AnnBuildConfig, AnnPolicy, DataRegime, HnswBuildMode, HnswConfig, MetaFilter,
    Metric, PlanReason, Predicate, QualityTarget, QuantBuildMode, QuantCodec, SearchBackend,
    VecError, VecStore,
};

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/vec-tests")
        .join(format!("adaptive-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn gen_clustered(
    n: usize,
    dim: usize,
    clusters: usize,
    sigma: f32,
    center_seed: u64,
    point_seed: u64,
) -> Vec<Vec<f32>> {
    let centers: Vec<Vec<f32>> = (0..clusters)
        .map(|c| splitmix_vector(center_seed.wrapping_add(c as u64), dim))
        .collect();
    let mut rng = SplitMix64(point_seed ^ 0x9E37_79B9_7F4A_7C15);
    let mut next_open01 = || -> f64 {
        let v = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        (1.0 - v).max(1e-12)
    };
    (0..n)
        .map(|i| {
            let center = &centers[i % clusters];
            let mut v = vec![0.0f32; dim];
            let mut j = 0;
            while j < dim {
                let u1 = next_open01();
                let u2 = next_open01();
                let r = (-2.0 * u1.ln()).sqrt();
                let theta = 2.0 * std::f64::consts::PI * u2;
                v[j] = center[j] + (r * theta.cos()) as f32 * sigma;
                if j + 1 < dim {
                    v[j + 1] = center[j + 1] + (r * theta.sin()) as f32 * sigma;
                }
                j += 2;
            }
            v
        })
        .collect()
}

fn exact_dist(metric: Metric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| {
                let d = x as f64 - y as f64;
                d * d
            })
            .sum(),
        Metric::Cosine => {
            let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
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

#[test]
fn adaptive_uniform_skips_hnsw_and_hits_high_recall_both_codecs_and_metrics() {
    let n = 10_000usize;
    let dim = 64usize;
    let vecs: Vec<Vec<f32>> = (0..n)
        .map(|i| splitmix_vector(0x000A_11CE_0000 + i as u64, dim))
        .collect();
    let queries: Vec<Vec<f32>> = (0..12)
        .map(|i| splitmix_vector(0xBEEF_0000 + i as u64, dim))
        .collect();

    for metric in [Metric::L2Squared, Metric::Cosine] {
        let tag = match metric {
            Metric::L2Squared => "uni-l2",
            Metric::Cosine => "uni-cos",
        };
        let dir = test_dir(tag);
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("uni", dim, metric, &["bucket", "rare"])
            .unwrap();
        let mut live: HashMap<u64, Vec<f32>> = HashMap::new();
        for (i, v) in vecs.iter().enumerate() {
            let id = (i as u64) + 100;
            col.insert(id, v, &[(i % 10) as f64, (i % 50) as f64])
                .unwrap();
            live.insert(id, v.clone());
        }
        col.flush().unwrap();

        // HnswBuildMode::Auto MUST skip HNSW on UniformHighDim!
        let stats = col
            .build_ann(AnnBuildConfig {
                quant: QuantBuildMode::Sq4AndSq8,
                hnsw: HnswBuildMode::Auto,
                hnsw_config: HnswConfig::default(),
            })
            .unwrap();
        assert_eq!(stats.nodes, n);
        assert_eq!(stats.shape.regime, DataRegime::UniformHighDim);
        assert_eq!(
            stats.hnsw_bytes, 0,
            "Auto mode must skip HNSW on UniformHighDim"
        );
        assert!(stats.sq4_bytes > 0 && stats.sq8_bytes > 0);
        assert!(col.has_fresh_ann());
        assert!(!col.has_fresh_hnsw());
        assert_eq!(col.data_shape(), Some(stats.shape));

        // explain_search must match actual SearchOutcome.plan bit-for-bit!
        let explained = col.explain_search(10, AnnPolicy::fast_95(), None);
        assert_eq!(
            explained.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq8
            }
        );
        let out_fast0 = col
            .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), None)
            .unwrap();
        assert_eq!(
            out_fast0.plan, explained,
            "explain_search must match SearchOutcome.plan"
        );

        // Verify Exact100, High99 (Sq8), Fast95 (Sq8), and forced Sq4 across all 12 queries.
        let (mut hits_high, mut hits_sq4) = (0usize, 0usize);
        for q in &queries {
            let exact = col.search(q, 10, None).unwrap();
            let out_ex = col
                .search_with_policy(q, 10, AnnPolicy::exact(), None)
                .unwrap();
            assert_eq!(out_ex.plan.backend, SearchBackend::Exact);
            assert_eq!(out_ex.plan.reason, PlanReason::ExplicitExactPolicy);
            assert_eq!(
                out_ex.hits, exact,
                "Exact100 must be bit-identical to search()"
            );

            let out_hi = col
                .search_with_policy(q, 10, AnnPolicy::high_99(), None)
                .unwrap();
            assert_eq!(
                out_hi.plan.backend,
                SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8
                }
            );
            assert_eq!(out_hi.hits.len(), 10);

            let out_sq4 = col
                .search_with_policy(
                    q,
                    10,
                    AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                        codec: QuantCodec::Sq4,
                    }),
                    None,
                )
                .unwrap();
            assert_eq!(
                out_sq4.plan.backend,
                SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4
                }
            );
            assert_eq!(out_sq4.hits.len(), 10);

            let want: HashSet<u64> = exact.iter().map(|h| h.id).collect();
            hits_high += out_hi.hits.iter().filter(|h| want.contains(&h.id)).count();
            hits_sq4 += out_sq4.hits.iter().filter(|h| want.contains(&h.id)).count();

            for h in out_hi.hits.iter().chain(out_sq4.hits.iter()) {
                let d = exact_dist(metric, &live[&h.id], q);
                assert_eq!(
                    h.distance.to_bits(),
                    d.to_bits(),
                    "reranked Hit.distance must be bit-identical f64"
                );
            }
        }
        let rec_hi = hits_high as f64 / (queries.len() * 10) as f64;
        let rec_sq4 = hits_sq4 as f64 / (queries.len() * 10) as f64;
        assert!(
            rec_hi >= 0.99,
            "SQ8 High99 {metric:?} recall@10 must be >= 0.99, got {rec_hi:.3}"
        );
        assert!(
            rec_sq4 >= 0.95,
            "SQ4 Fast95 {metric:?} recall@10 must be >= 0.95, got {rec_sq4:.3}"
        );

        // Sparse filter (`rare == 0`, 200 rows = 2%) must auto-route to Exact and be bit-identical!
        let f_rare = [MetaFilter {
            column: "rare".into(),
            pred: Predicate::Eq,
            threshold: 0.0,
        }];
        let ex_rare = col.search(&queries[0], 10, Some(&f_rare)).unwrap();
        let out_rare = col
            .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), Some(&f_rare))
            .unwrap();
        assert_eq!(out_rare.plan.backend, SearchBackend::Exact);
        assert_eq!(out_rare.hits, ex_rare);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn adaptive_clustered_routes_across_selectivity_mutations_and_compaction() {
    let n = 10_000usize;
    let dim = 64usize;
    let vecs = gen_clustered(n, dim, 32, 0.20, 0xC105, 0x1111);
    let queries = gen_clustered(10, dim, 32, 0.20, 0xC105, 0x7777);

    let dir = test_dir("clustered");
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("clust", dim, Metric::L2Squared, &["mod10", "mod200"])
        .unwrap();
    for (i, v) in vecs.iter().enumerate() {
        col.insert((i as u64) * 5 + 1, v, &[(i % 10) as f64, (i % 200) as f64])
            .unwrap();
    }
    col.flush().unwrap();

    // Auto mode detects Clustered AND builds BOTH SQ8 + HNSW!
    let stats = col
        .build_ann(AnnBuildConfig {
            quant: QuantBuildMode::Sq8Only,
            hnsw: HnswBuildMode::Auto,
            hnsw_config: HnswConfig {
                m: 16,
                ef_construction: 100,
                seed: 0x4E57,
            },
        })
        .unwrap();
    assert_eq!(stats.shape.regime, DataRegime::Clustered);
    assert!(stats.sq8_bytes > 0 && stats.hnsw_bytes > 0);
    assert!(col.has_fresh_ann());
    assert!(col.has_fresh_hnsw());

    // 1. Unfiltered Fast95 on 10k clustered -> check valid backend (Hnsw or QuantizedScan) & high recall.
    let exact0 = col.search(&queries[0], 10, None).unwrap();
    let out_unfiltered = col
        .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), None)
        .unwrap();
    assert_ne!(out_unfiltered.plan.backend, SearchBackend::Exact);
    let want0: HashSet<u64> = exact0.iter().map(|h| h.id).collect();
    let overlap0 = out_unfiltered
        .hits
        .iter()
        .filter(|h| want0.contains(&h.id))
        .count();
    assert!(overlap0 >= 9, "expected >= 9/10 overlap, got {overlap0}");

    // 2. Medium selectivity (`mod10 == 3`, 10% = 1,000 rows -> below Exact floor 2,048 -> Exact!).
    let f_10 = [MetaFilter {
        column: "mod10".into(),
        pred: Predicate::Eq,
        threshold: 3.0,
    }];
    let out_10 = col
        .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), Some(&f_10))
        .unwrap();
    assert_eq!(out_10.plan.backend, SearchBackend::Exact);
    assert_eq!(
        out_10.hits,
        col.search(&queries[0], 10, Some(&f_10)).unwrap()
    );

    // 3. Slice 2 mutations AFTER build_ann:
    //    delete top-5 exact neighbors, upsert rank 5..8 to far away, insert exact clone of queries[0].
    let mut deleted = HashSet::new();
    for h in exact0.iter().take(5) {
        assert!(col.delete(h.id).unwrap());
        deleted.insert(h.id);
    }
    let far = vec![50.0f32; dim];
    for h in exact0.iter().skip(5).take(3) {
        col.upsert(h.id, &far, &[9.0, 199.0]).unwrap();
    }
    let exact_clone_id = 999_999_999u64;
    col.insert(exact_clone_id, &queries[0], &[3.0, 0.0])
        .unwrap();
    col.flush().unwrap();

    // ANN stays fresh across delta flushes!
    assert!(col.has_fresh_ann());
    assert!(col.has_fresh_hnsw());

    for policy in [
        AnnPolicy::fast_95(),
        AnnPolicy::high_99(),
        AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq8,
        }),
        AnnPolicy::fast_95().force(SearchBackend::Hnsw),
    ] {
        let out = col
            .search_with_policy(&queries[0], 10, policy, None)
            .unwrap();
        assert_eq!(out.delta_scanned, col.delta_len());
        assert_eq!(out.hits.len(), 10);
        assert_eq!(out.hits[0].id, exact_clone_id);
        assert_eq!(out.hits[0].distance.to_bits(), 0.0f64.to_bits());
        assert!(
            out.hits.iter().all(|h| !deleted.contains(&h.id)),
            "tombstoned row leaked under policy {policy:?}"
        );
    }

    // 4. drop_hnsw preserves SQ8!
    col.drop_hnsw();
    assert!(!col.has_fresh_hnsw());
    assert!(col.has_fresh_ann());
    let out_after_drop_hnsw = col
        .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), None)
        .unwrap();
    assert_eq!(
        out_after_drop_hnsw.plan.backend,
        SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq8
        }
    );

    // 5. compact() drops all stale ANN -> safe bit-exact fallback.
    col.compact().unwrap();
    assert!(!col.has_fresh_ann());
    assert!(!col.has_fresh_hnsw());
    assert_eq!(col.data_shape(), None);
    let out_post_compact = col
        .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), None)
        .unwrap();
    assert_eq!(out_post_compact.plan.backend, SearchBackend::Exact);
    assert_eq!(out_post_compact.plan.reason, PlanReason::NoFreshAnnIndex);
    assert_eq!(
        out_post_compact.hits,
        col.search(&queries[0], 10, None).unwrap()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adaptive_adversarial_edge_cases_odd_dims_outliers_and_errors() {
    // 1. Odd dims + extreme finite scales + outlier spikes + Cosine zero-norm.
    for dim in [1usize, 7, 13, 129] {
        let dir = test_dir(&format!("odd-{dim}"));
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("edge", dim, Metric::Cosine, &["g"])
            .unwrap();
        // Zero vector row 0.
        col.insert(1, &vec![0.0f32; dim], &[0.0]).unwrap();
        // Extreme scale finite rows + normal rows.
        for i in 1..600usize {
            let mut v = splitmix_vector(0x5555 + i as u64, dim);
            if i == 10 {
                v[0] = 1e30;
            }
            if i == 11 {
                v[0] = -1e30;
            }
            col.insert((i + 1) as u64, &v, &[(i % 3) as f64]).unwrap();
        }
        col.flush().unwrap();
        col.build_ann(AnnBuildConfig {
            quant: QuantBuildMode::Sq4AndSq8,
            hnsw: HnswBuildMode::Never,
            hnsw_config: HnswConfig::default(),
        })
        .unwrap();

        // Zero-norm query must be bit-identical to exact under forced Sq4 & Sq8.
        let zq = vec![0.0f32; dim];
        let exact_z = col.search(&zq, 5, None).unwrap();
        for codec in [QuantCodec::Sq4, QuantCodec::Sq8] {
            let out = col
                .search_with_policy(
                    &zq,
                    5,
                    AnnPolicy::fast_95().force(SearchBackend::QuantizedScan { codec }),
                    None,
                )
                .unwrap();
            assert_eq!(out.hits, exact_z);
        }

        // Validation errors hold even when k == 0.
        let wrong_dim = vec![0.0f32; dim + 1];
        assert!(matches!(
            col.search_with_policy(&wrong_dim, 0, AnnPolicy::fast_95(), None),
            Err(VecError::Vector(_))
        ));
        let mut nan_q = vec![0.0f32; dim];
        nan_q[0] = f32::NAN;
        assert!(matches!(
            col.search_with_policy(&nan_q, 5, AnnPolicy::fast_95(), None),
            Err(VecError::Vector(_))
        ));
        let bad_filter = [MetaFilter {
            column: "nope".into(),
            pred: Predicate::Eq,
            threshold: 0.0,
        }];
        assert!(matches!(
            col.search_with_policy(&zq, 5, AnnPolicy::fast_95(), Some(&bad_filter)),
            Err(VecError::UnknownMetaColumn(_))
        ));
        let empty_k = col
            .search_with_policy(&zq, 0, AnnPolicy::fast_95(), None)
            .unwrap();
        assert!(empty_k.hits.is_empty());

        col.drop_ann();
        assert!(!col.has_fresh_ann());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2. Empty collection returns empty cleanly and enforces errors.
    let dir = test_dir("empty");
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("empty", 16, Metric::L2Squared, &["a"])
        .unwrap();
    let stats = col.build_ann(AnnBuildConfig::default()).unwrap();
    assert_eq!(stats.nodes, 0);
    let out = col
        .search_with_policy(&[0.0f32; 16], 5, AnnPolicy::fast_95(), None)
        .unwrap();
    assert!(out.hits.is_empty());
    assert_eq!(out.plan.backend, SearchBackend::Exact);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adaptive_concurrent_readers_and_writer_stress() {
    let n = 4_000usize;
    let dim = 32usize;
    let dir = test_dir("concurrent");
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("conc", dim, Metric::L2Squared, &["cat"])
        .unwrap();
    for i in 0..n {
        let v = splitmix_vector(0xC000 + i as u64, dim);
        col.insert((i + 1) as u64, &v, &[(i % 8) as f64]).unwrap();
    }
    col.flush().unwrap();
    col.build_ann(AnnBuildConfig {
        quant: QuantBuildMode::Sq4AndSq8,
        hnsw: HnswBuildMode::Always,
        hnsw_config: HnswConfig {
            m: 12,
            ef_construction: 64,
            seed: 42,
        },
    })
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for tid in 0..4usize {
        let c = Arc::clone(&col);
        let st = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let mut it = 0usize;
            while !st.load(Ordering::Relaxed) || it < 20 {
                let q = splitmix_vector(0xD000 + ((tid * 97 + it) % 32) as u64, dim);
                let policy = match (tid + it) % 4 {
                    0 => AnnPolicy::fast_95(),
                    1 => AnnPolicy::high_99(),
                    2 => AnnPolicy::exact(),
                    _ => AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                        codec: QuantCodec::Sq4,
                    }),
                };
                let filter = it.is_multiple_of(3).then(|| {
                    vec![MetaFilter {
                        column: "cat".into(),
                        pred: Predicate::Eq,
                        threshold: (it % 8) as f64,
                    }]
                });
                let out = c
                    .search_with_policy(&q, 10, policy, filter.as_deref())
                    .unwrap();
                assert!(out.hits.len() <= 10);
                // Distances must be finite & monotonically non-decreasing.
                for w in out.hits.windows(2) {
                    assert!(w[0].distance.is_finite() && w[1].distance.is_finite());
                    assert!(w[0].distance <= w[1].distance);
                }
                let _ = c.explain_search(10, policy, Some(0.5));
                it += 1;
            }
        }));
    }

    // Writer interleaves mutations, rebuilds, drop_hnsw, and compaction.
    for round in 0..4u64 {
        let base_id = round * 10 + 1;
        let _ = col.delete(base_id).unwrap();
        let v = splitmix_vector(0xEE00 + round, dim);
        col.upsert(base_id + 1, &v, &[(round % 8) as f64]).unwrap();
        col.insert(100_000 + round, &v, &[(round % 8) as f64])
            .unwrap();
        col.flush().unwrap();
        if round == 1 {
            col.drop_hnsw();
        }
        if round == 2 {
            col.compact().unwrap();
            col.build_ann(AnnBuildConfig {
                quant: QuantBuildMode::Sq8Only,
                hnsw: HnswBuildMode::Never,
                hnsw_config: HnswConfig::default(),
            })
            .unwrap();
        }
    }

    stop.store(true, Ordering::Relaxed);
    for h in readers {
        h.join().unwrap();
    }
    assert_eq!(
        col.explain_search(10, AnnPolicy::exact(), None)
            .policy
            .quality,
        QualityTarget::Exact100
    );
    // Extreme k = usize::MAX and NaN selectivity_hint must never panic.
    let p_huge = col.explain_search(
        usize::MAX,
        AnnPolicy::fast_95().force(SearchBackend::Hnsw),
        Some(f64::NAN),
    );
    assert_eq!(
        p_huge.allowed_rows,
        col.base_len().saturating_sub(col.tombstone_len())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adaptive_probe_handles_extreme_f32_and_constant_columns_without_nan() {
    let dir = test_dir("extreme-probe");
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("ext", 16, Metric::L2Squared, &[])
        .unwrap();
    for i in 0..128usize {
        let v = if i % 2 == 0 {
            vec![1e30_f32; 16]
        } else {
            vec![-1e30_f32; 16]
        };
        col.insert((i + 1) as u64, &v, &[]).unwrap();
    }
    col.flush().unwrap();
    let stats = col.build_ann(AnnBuildConfig::default()).unwrap();
    assert!(stats.shape.cluster_contrast.is_finite());
    assert!(stats.shape.contrast_p25.is_finite());
    assert!(stats.shape.est_lid.is_finite());
    assert!(stats.shape.outlier_ratio.is_finite());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mmap_collection_quantized_ann_parity_with_delta_tombstones_and_filters() {
    let n = 10_000usize;
    let dim = 64usize;
    let vecs: Vec<Vec<f32>> = (0..n)
        .map(|i| splitmix_vector(0x000B_0000 + i as u64, dim))
        .collect();
    let queries: Vec<Vec<f32>> = (0..8)
        .map(|i| splitmix_vector(0x000C_0000 + i as u64, dim))
        .collect();

    for metric in [Metric::L2Squared, Metric::Cosine] {
        let tag = match metric {
            Metric::L2Squared => "mmap-l2",
            Metric::Cosine => "mmap-cos",
        };
        let dir = test_dir(tag);
        let exact0;
        let mut deleted = HashSet::new();
        let exact_clone_id = 888_888_888u64;
        {
            let mut store = VecStore::open(&dir).unwrap();
            let col = store
                .create_collection("disk", dim, metric, &["grp", "rare"])
                .unwrap();
            for (i, v) in vecs.iter().enumerate() {
                col.insert((i as u64) + 1, v, &[(i % 4) as f64, (i % 100) as f64])
                    .unwrap();
            }
            col.flush().unwrap();

            // Mutate after base flush: delete top-4 exact hits, upsert rank 4..6, add distance-0 delta row.
            exact0 = col.search(&queries[0], 10, None).unwrap();
            for h in exact0.iter().take(4) {
                assert!(col.delete(h.id).unwrap());
                deleted.insert(h.id);
            }
            let far = vec![42.0f32; dim];
            for h in exact0.iter().skip(4).take(2) {
                col.upsert(h.id, &far, &[3.0, 99.0]).unwrap();
            }
            col.insert(exact_clone_id, &queries[0], &[1.0, 0.0])
                .unwrap();
            col.flush().unwrap();
        }

        // Reopen via zero-copy VecStore::open_mmap!
        let mstore = VecStore::open_mmap(&dir).unwrap();
        let mcol = mstore.collection("disk").unwrap();
        assert!(mcol.is_vec_mapped(), "base .vec must be memory-mapped");
        assert!(!mcol.has_fresh_ann());

        // Before build_ann: search_with_policy falls back safely to bit-exact mmap search.
        let pre_ex = mcol.search(&queries[0], 10, None).unwrap();
        let pre_pol = mcol
            .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), None)
            .unwrap();
        assert_eq!(pre_pol.plan.backend, SearchBackend::Exact);
        assert_eq!(pre_pol.hits, pre_ex);

        // Build Sq4AndSq8 directly from mmap'd .vec bytes (zero VectorColumn heap copy).
        let stats = mcol.build_ann(QuantBuildMode::Sq4AndSq8).unwrap();
        assert_eq!(stats.nodes, n);
        assert_eq!(stats.hnsw_bytes, 0);
        assert!(stats.sq4_bytes > 0 && stats.sq8_bytes > 0);
        assert!(mcol.has_fresh_ann());
        assert_eq!(mcol.data_shape(), Some(stats.shape));

        // explain_search must match SearchOutcome.plan!
        let exp = mcol.explain_search(10, AnnPolicy::fast_95(), None);
        assert_eq!(
            exp.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq8
            }
        );

        let (mut hits_sq8, mut hits_sq4) = (0usize, 0usize);
        for (qi, q) in queries.iter().enumerate() {
            let exact = mcol.search(q, 10, None).unwrap();
            let out_ex = mcol
                .search_with_policy(q, 10, AnnPolicy::exact(), None)
                .unwrap();
            assert_eq!(out_ex.hits, exact);
            assert_eq!(out_ex.plan.backend, SearchBackend::Exact);

            let out_sq8 = mcol
                .search_with_policy(q, 10, AnnPolicy::fast_95(), None)
                .unwrap();
            assert_eq!(out_sq8.plan, exp);
            assert_eq!(out_sq8.delta_scanned, 3);
            assert_eq!(out_sq8.hits.len(), 10);

            let out_sq4 = mcol
                .search_with_policy(
                    q,
                    10,
                    AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                        codec: QuantCodec::Sq4,
                    }),
                    None,
                )
                .unwrap();
            assert_eq!(
                out_sq4.plan.backend,
                SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4
                }
            );
            assert_eq!(out_sq4.hits.len(), 10);

            if qi == 0 {
                assert_eq!(out_sq8.hits[0].id, exact_clone_id);
                assert_eq!(out_sq4.hits[0].id, exact_clone_id);
                assert!(out_sq8.hits[0].distance <= 1e-12);
                assert!(out_sq4.hits[0].distance <= 1e-12);
            }
            for h in out_sq8.hits.iter().chain(out_sq4.hits.iter()) {
                assert!(!deleted.contains(&h.id), "tombstoned id leaked on mmap ANN");
                let vec_src = if h.id == exact_clone_id {
                    &queries[0]
                } else {
                    &vecs[(h.id - 1) as usize]
                };
                if !exact0.iter().skip(4).take(2).any(|e| e.id == h.id) {
                    let d = exact_dist(metric, vec_src, q);
                    assert_eq!(
                        h.distance.to_bits(),
                        d.to_bits(),
                        "mmap ANN Hit.distance must be bit-identical f64"
                    );
                }
            }
            let want: HashSet<u64> = exact.iter().map(|h| h.id).collect();
            hits_sq8 += out_sq8.hits.iter().filter(|h| want.contains(&h.id)).count();
            hits_sq4 += out_sq4.hits.iter().filter(|h| want.contains(&h.id)).count();
        }
        let rec8 = hits_sq8 as f64 / (queries.len() * 10) as f64;
        let rec4 = hits_sq4 as f64 / (queries.len() * 10) as f64;
        assert!(
            rec8 >= 0.99,
            "mmap SQ8 {metric:?} recall@10={rec8:.3} < 0.99"
        );
        assert!(
            rec4 >= 0.95,
            "mmap SQ4 {metric:?} recall@10={rec4:.3} < 0.95"
        );

        // Rul metadata filter on mmap ANN: `grp == 1` selects 2,500 rows (`2,500 * 64 = 160k < 524k`)
        // -> unforced Fast95 MUST route to Exact bit-for-bit, AND forced Sq8 with filter works accurately!
        let f_grp = [MetaFilter {
            column: "grp".into(),
            pred: Predicate::Eq,
            threshold: 1.0,
        }];
        let ex_f = mcol.search(&queries[0], 10, Some(&f_grp)).unwrap();
        let out_f_auto = mcol
            .search_with_policy(&queries[0], 10, AnnPolicy::fast_95(), Some(&f_grp))
            .unwrap();
        assert_eq!(out_f_auto.plan.backend, SearchBackend::Exact);
        assert_eq!(out_f_auto.hits, ex_f);

        let out_f = mcol
            .search_with_policy(
                &queries[0],
                10,
                AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                }),
                Some(&f_grp),
            )
            .unwrap();
        assert_eq!(out_f.hits[0].id, exact_clone_id);
        assert!(out_f.hits.iter().all(|h| !deleted.contains(&h.id)));
        let want_f: HashSet<u64> = ex_f.iter().map(|h| h.id).collect();
        let ov_f = out_f.hits.iter().filter(|h| want_f.contains(&h.id)).count();
        assert!(ov_f >= 9, "mmap filtered SQ8 overlap {ov_f}/10 < 9");

        // Multi-threaded concurrent read + build_ann/drop_ann lifecycle stress over MmapCollection.
        let mut hs = Vec::new();
        for q in queries.iter().take(4) {
            let mc = Arc::clone(&mcol);
            let qv = q.clone();
            hs.push(thread::spawn(move || {
                for it in 0..24 {
                    let pol = if it % 2 == 0 {
                        AnnPolicy::fast_95()
                    } else {
                        AnnPolicy::high_99()
                    };
                    let out = mc.search_with_policy(&qv, 10, pol, None).unwrap();
                    assert_eq!(out.hits.len(), 10);
                }
            }));
        }
        mcol.drop_ann();
        let _ = mcol.build_ann(QuantBuildMode::Sq8Only).unwrap();
        for h in hs {
            h.join().unwrap();
        }

        // drop_ann releases indexes cleanly.
        mcol.drop_ann();
        assert!(!mcol.has_fresh_ann());
        assert_eq!(mcol.data_shape(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
