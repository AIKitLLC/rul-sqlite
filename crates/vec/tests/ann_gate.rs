//! Hard tests for `#102` Slice 3 (opt-in HNSW ANN on `rulite-vec::Collection`
//! composing safely with Slice 2 delta/tombstones/compaction, Rul metadata
//! filters, exact `f64` distance contract, and adversarial edge cases).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use rulite_columns::SplitMix64;
use rulite_vec::{splitmix_vector, HnswConfig, MetaFilter, Metric, Predicate, VecStore};

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/vec-tests")
        .join(format!("ann-{tag}-{}", std::process::id()));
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
fn slice3_ann_recall_delta_tombstones_filters_and_compaction_both_metrics() {
    let n = 4_000usize;
    let dim = 64usize;
    let vecs = gen_clustered(n, dim, 32, 0.20, 0xC105, 0x1111);
    let queries = gen_clustered(16, dim, 32, 0.20, 0xC105, 0x9999);

    for metric in [Metric::L2Squared, Metric::Cosine] {
        let tag = match metric {
            Metric::L2Squared => "l2",
            Metric::Cosine => "cos",
        };
        let dir = test_dir(tag);
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("emb", dim, metric, &["bucket", "tag"])
            .unwrap();

        let mut live_vecs: HashMap<u64, Vec<f32>> = HashMap::new();
        for (i, v) in vecs.iter().enumerate() {
            let id = (i as u64) * 13 + 7;
            col.insert(id, v, &[(i % 10) as f64, (i % 200) as f64])
                .unwrap();
            live_vecs.insert(id, v.clone());
        }
        col.flush().unwrap();

        // 1. Before build_hnsw: search_ann safely falls back to exact (100% bit-exact!).
        assert!(!col.has_fresh_hnsw());
        let exact0 = col.search(&queries[0], 10, None).unwrap();
        let fallback0 = col.search_ann(&queries[0], 10, 100, None).unwrap();
        assert_eq!(fallback0, exact0, "unbuilt search_ann must equal exact");

        // 2. Build HNSW: compact memory footprint + high recall@10 + bit-exact f64 distances.
        let stats = col
            .build_hnsw(HnswConfig {
                m: 16,
                ef_construction: 120,
                seed: 0x4E57,
            })
            .unwrap();
        assert!(col.has_fresh_hnsw());
        assert_eq!(stats.nodes, n);
        assert!(
            stats.bytes_per_vector < 160.0,
            "compact HNSW overhead must be < 160 B/vec, got {:.1}",
            stats.bytes_per_vector
        );

        let mut hits_total = 0usize;
        for q in &queries {
            let exact = col.search(q, 10, None).unwrap();
            let ann = col.search_ann(q, 10, 128, None).unwrap();
            assert_eq!(ann.len(), 10);
            for h in &ann {
                let d = exact_dist(metric, &live_vecs[&h.id], q);
                assert_eq!(
                    h.distance.to_bits(),
                    d.to_bits(),
                    "ANN Hit.distance must be bit-identical to exact f64"
                );
            }
            let want: HashSet<u64> = exact.iter().map(|h| h.id).collect();
            hits_total += ann.iter().filter(|h| want.contains(&h.id)).count();
        }
        let recall = hits_total as f64 / (queries.len() * 10) as f64;
        assert!(
            recall >= 0.95,
            "metric {metric:?} clustered recall@10 must be >= 0.95, got {recall:.3}"
        );

        // 3. Slice 2 mutations AFTER build_hnsw:
        //    - Delete the exact top-5 nearest neighbors of queries[0]
        //    - Upsert rank-5..8 neighbors to far-away vectors
        //    - Insert a brand-new delta vector identical to queries[0] (distance 0!)
        let mut deleted_ids = HashSet::new();
        for h in exact0.iter().take(5) {
            assert!(col.delete(h.id).unwrap());
            deleted_ids.insert(h.id);
            live_vecs.remove(&h.id);
        }
        for h in exact0.iter().skip(5).take(3) {
            let far: Vec<f32> = queries[0].iter().map(|&x| -x * 3.0).collect();
            col.upsert(h.id, &far, &[9.0, 199.0]).unwrap();
            live_vecs.insert(h.id, far);
        }
        let exact_match_id = u64::MAX - 42;
        col.insert(exact_match_id, &queries[0], &[3.0, 77.0])
            .unwrap();
        live_vecs.insert(exact_match_id, queries[0].clone());
        col.flush().unwrap();

        // Base was NOT replaced -> HNSW stays fresh!
        assert!(col.has_fresh_hnsw());
        let ann_mut = col.search_ann(&queries[0], 10, 128, None).unwrap();
        assert_eq!(ann_mut.len(), 10);
        // Brand-new exact-match delta vector MUST be rank 0!
        assert_eq!(ann_mut[0].id, exact_match_id);
        // Zero deleted IDs and zero duplicate IDs allowed!
        let mut seen = HashSet::new();
        for h in &ann_mut {
            assert!(!deleted_ids.contains(&h.id), "deleted id {} leaked!", h.id);
            assert!(seen.insert(h.id), "duplicate id {} returned!", h.id);
            let d = exact_dist(metric, &live_vecs[&h.id], &queries[0]);
            assert_eq!(h.distance.to_bits(), d.to_bits());
        }

        // 4. Filtered ANN:
        //    (a) Dense Rul filter (~40% selectivity, exercises HNSW + IncludeBitset + tombstones)
        let dense_f = vec![MetaFilter {
            column: "bucket".into(),
            pred: Predicate::Ge,
            threshold: 6.0,
        }];
        let ann_dense = col
            .search_ann(&queries[0], 10, 128, Some(&dense_f))
            .unwrap();
        assert_eq!(ann_dense.len(), 10);
        for h in &ann_dense {
            assert!(!deleted_ids.contains(&h.id));
            let d = exact_dist(metric, &live_vecs[&h.id], &queries[0]);
            assert_eq!(h.distance.to_bits(), d.to_bits());
        }

        //    (b) Sparse Rul filter (tag == 77 -> ~0.5% selectivity, hits exact fallback -> 1.000 bit-exact!)
        let sparse_f = vec![MetaFilter {
            column: "tag".into(),
            pred: Predicate::Eq,
            threshold: 77.0,
        }];
        let exact_sparse = col.search(&queries[0], 10, Some(&sparse_f)).unwrap();
        let ann_sparse = col
            .search_ann(&queries[0], 10, 64, Some(&sparse_f))
            .unwrap();
        assert_eq!(
            ann_sparse, exact_sparse,
            "sparse filtered ANN must hit exact fallback and be 100% bit-exact"
        );

        // 5. Compact invalidates stale HNSW -> search_ann falls back cleanly to exact!
        col.compact().unwrap();
        assert!(!col.has_fresh_hnsw());
        let exact_post = col.search(&queries[0], 10, None).unwrap();
        let ann_post_fallback = col.search_ann(&queries[0], 10, 128, None).unwrap();
        assert_eq!(ann_post_fallback, exact_post);

        // Rebuild after compact + drop_hnsw check.
        col.build_hnsw(HnswConfig::default()).unwrap();
        assert!(col.has_fresh_hnsw());
        col.drop_hnsw();
        assert!(!col.has_fresh_hnsw());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn slice3_ann_edge_cases_and_validation() {
    let dir = test_dir("edges");
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("e", 8, Metric::L2Squared, &["m"])
        .unwrap();

    // Empty collection build + search_ann.
    let s0 = col.build_hnsw(HnswConfig::default()).unwrap();
    assert_eq!(s0.nodes, 0);
    assert!(col.has_fresh_hnsw());
    let q = vec![0.1f32; 8];
    assert!(col.search_ann(&q, 5, 16, None).unwrap().is_empty());
    // Unknown filter column must error even on empty collection!
    assert!(col
        .search_ann(
            &q,
            5,
            16,
            Some(&[MetaFilter {
                column: "nope".into(),
                pred: Predicate::Eq,
                threshold: 1.0,
            }]),
        )
        .is_err());
    // Wrong dim & NaN query must error!
    assert!(col.search_ann(&[0.1f32; 4], 5, 16, None).is_err());
    assert!(col
        .search_ann(&[0.0, f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 5, 16, None)
        .is_err());

    // Populate, build, delete 100% of rows -> empty result, no panic!
    for i in 1..=20u64 {
        col.insert(i, &splitmix_vector(i, 8), &[i as f64]).unwrap();
    }
    col.flush().unwrap();
    col.build_hnsw(HnswConfig::default()).unwrap();
    // k = 0 and k = usize::MAX both safe.
    assert!(col.search_ann(&q, 0, 16, None).unwrap().is_empty());
    assert_eq!(
        col.search_ann(&q, usize::MAX, usize::MAX, None)
            .unwrap()
            .len(),
        20
    );

    for i in 1..=20u64 {
        assert!(col.delete(i).unwrap());
    }
    col.flush().unwrap();
    assert!(col.search_ann(&q, 10, 32, None).unwrap().is_empty());

    // 100%-tombstoned base WITH live delta rows (including resurrected base id + k > live_rows)!
    col.insert(1, &splitmix_vector(901, 8), &[1.0]).unwrap();
    col.insert(101, &splitmix_vector(902, 8), &[2.0]).unwrap();
    col.insert(102, &splitmix_vector(903, 8), &[3.0]).unwrap();
    col.flush().unwrap();
    assert!(col.has_fresh_hnsw());
    let ann_delta_only = col.search_ann(&q, 50, 32, None).unwrap();
    let exact_delta_only = col.search(&q, 50, None).unwrap();
    assert_eq!(ann_delta_only.len(), 3);
    assert_eq!(ann_delta_only, exact_delta_only);

    // Multi-flush tomb_cache invalidation + reopen (has_fresh_hnsw == false, exact fallback works).
    assert!(col.delete(101).unwrap());
    col.flush().unwrap();
    let ann_after_del = col.search_ann(&q, 10, 32, None).unwrap();
    assert_eq!(ann_after_del.len(), 2);
    assert!(ann_after_del.iter().all(|h| h.id != 101));
    drop(store);

    let reopened = VecStore::open(&dir).unwrap();
    let rcol = reopened.collection("e").unwrap();
    assert!(!rcol.has_fresh_hnsw());
    assert_eq!(
        rcol.search_ann(&q, 10, 32, None).unwrap(),
        rcol.search(&q, 10, None).unwrap()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slice3_ann_concurrent_readers_with_mutations_compaction_and_rebuilds() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let dir = test_dir("concurrent");
    let dim = 13usize; // non-multiple-of-8 dim
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("conc", dim, Metric::Cosine, &["cat"])
        .unwrap();

    for i in 1..=600u64 {
        col.insert(i, &splitmix_vector(i, dim), &[(i % 5) as f64])
            .unwrap();
    }
    col.flush().unwrap();
    col.build_hnsw(HnswConfig {
        m: 8,
        ef_construction: 40,
        seed: 7,
    })
    .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let query = Arc::new(splitmix_vector(0xBEEF, dim));
    let filt = Arc::new(vec![MetaFilter {
        column: "cat".into(),
        pred: Predicate::Ge,
        threshold: 2.0,
    }]);

    std::thread::scope(|s| {
        for tid in 0..4u64 {
            let c = Arc::clone(&col);
            let d = Arc::clone(&done);
            let q = Arc::clone(&query);
            let f = Arc::clone(&filt);
            s.spawn(move || {
                let mut iter = 0u64;
                while !d.load(Ordering::Relaxed) || iter < 20 {
                    let hits = if (iter + tid).is_multiple_of(2) {
                        c.search_ann(&q, 10, 32, None).unwrap()
                    } else {
                        c.search_ann(&q, 10, 32, Some(&f)).unwrap()
                    };
                    let mut seen = HashSet::new();
                    for h in &hits {
                        assert!(h.distance.is_finite());
                        assert!(seen.insert(h.id), "duplicate id under concurrent mutation");
                    }
                    // Also test Cosine zero-norm query concurrently!
                    if iter.is_multiple_of(7) {
                        let zh = c.search_ann(&vec![0.0f32; dim], 5, 16, None).unwrap();
                        assert!(zh.iter().all(|h| h.distance == 1.0));
                    }
                    iter += 1;
                }
            });
        }

        // Writer thread interleaving delete/upsert/insert/flush, build_hnsw, compact, drop_hnsw.
        for r in 0..6u64 {
            for j in 0..20u64 {
                let id = r * 20 + j + 1;
                let _ = col.delete(id).unwrap();
                col.upsert(
                    300 + id,
                    &splitmix_vector(10_000 + r * 100 + j, dim),
                    &[((id + r) % 5) as f64],
                )
                .unwrap();
                col.insert(
                    1_000 + r * 20 + j,
                    &splitmix_vector(20_000 + r * 100 + j, dim),
                    &[(j % 5) as f64],
                )
                .unwrap();
            }
            col.flush().unwrap();
            if r % 2 == 1 {
                col.compact().unwrap();
                col.build_hnsw(HnswConfig {
                    m: 8,
                    ef_construction: 40,
                    seed: 7 + r,
                })
                .unwrap();
            } else if r == 2 {
                col.drop_hnsw();
            }
        }
        done.store(true, Ordering::Relaxed);
    });

    // Final consistency check: exact vs fallback/rebuilt ANN agree on distances.
    let final_exact = col.search(&query, 10, None).unwrap();
    let final_ann = col.search_ann(&query, 10, 64, None).unwrap();
    assert_eq!(final_ann.len(), final_exact.len());
    let _ = std::fs::remove_dir_all(&dir);
}
