//! Hard/adversarial red-team tests for `rulite-vec` (#347 / #348 / #349).
//!
//! Covers:
//! - `NaN`, `+Inf`, `-Inf`, dim mismatch, metadata arity & unknown column errors across
//!   insert, upsert, exact search, `search_ann`, `search_with_policy`, and `MmapVecStore`
//! - Zero-norm, `-0.0`, subnormal, and extreme finite vectors (`1e20`, `f32::MAX / 2`)
//!   under both `Metric::L2Squared` and `Metric::Cosine`
//! - Upsert / delete / revive tombstone chains (multi-epoch & same-batch, boundary u64 IDs,
//!   tie-breaking, HNSW/SQ8/SQ4 freshness, and `MmapVecStore` parity)
//! - Atomic `compact()` with leftover corrupt `.tmp-*` files & preserved staged mutations
//! - SQ8 / SQ4 / HNSW recall and bit-exact `f64` distance parity vs brute-force oracle
//!   (including odd dimensions exercising SIMD tails)

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_columns::SplitMix64;
use rulite_vec::{
    splitmix_vector, AnnBuildConfig, AnnPolicy, Hit, HnswBuildMode, HnswConfig, MetaFilter, Metric,
    Predicate, QuantBuildMode, QuantCodec, SearchBackend, VecError, VecStore,
};

struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("rulite_vec_adv_{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct OracleRow {
    v: Vec<f32>,
    meta: Vec<f64>,
    pos: usize,
}

fn oracle_dist(metric: Metric, a: &[f32], b: &[f32]) -> f64 {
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
            for (&x, &y) in a.iter().zip(b.iter()) {
                let (xd, yd) = (x as f64, y as f64);
                dot += xd * yd;
                na += xd * xd;
                nb += yd * yd;
            }
            if na == 0.0 || nb == 0.0 {
                1.0
            } else {
                1.0 - dot / (na.sqrt() * nb.sqrt())
            }
        }
    }
}

fn oracle_search(
    live: &HashMap<u64, OracleRow>,
    query: &[f32],
    metric: Metric,
    k: usize,
    filter: Option<&[MetaFilter]>,
    meta_names: &[&str],
) -> Vec<Hit> {
    let mut scored: Vec<(usize, u64, f64)> = live
        .iter()
        .filter(|(_, r)| match filter {
            None | Some([]) => true,
            Some(preds) => preds.iter().all(|p| {
                let ord = meta_names.iter().position(|m| m == &p.column).unwrap();
                p.pred.apply(r.meta[ord], p.threshold)
            }),
        })
        .map(|(&id, r)| (r.pos, id, oracle_dist(metric, &r.v, query)))
        .collect();
    scored.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    scored
        .into_iter()
        .map(|(_, id, d)| Hit { id, distance: d })
        .collect()
}

fn assert_hits_bit_exact(got: &[Hit], want: &[Hit], ctx: &str) {
    assert_eq!(got.len(), want.len(), "{ctx}: hit count mismatch");
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.id, w.id, "{ctx}: id mismatch at rank {i}");
        assert_eq!(
            g.distance.to_bits(),
            w.distance.to_bits(),
            "{ctx}: dist bits mismatch at rank {i} (got {}, want {})",
            g.distance,
            w.distance
        );
    }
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

#[test]
fn rejects_nan_inf_dim_mismatch_and_schema_errors_everywhere() {
    let dir = TmpDir::new("validation");
    let mut store = VecStore::open(&dir.0).unwrap();

    // Collection creation guards.
    assert!(store
        .create_collection("", 8, Metric::L2Squared, &[])
        .is_err());
    assert!(store
        .create_collection("bad name!", 8, Metric::L2Squared, &[])
        .is_err());
    assert!(store
        .create_collection("zero", 0, Metric::L2Squared, &[])
        .is_err());
    for reserved in ["id_hi", "id_lo", "vec"] {
        assert!(store
            .create_collection("res", 8, Metric::L2Squared, &[reserved])
            .is_err());
    }
    assert!(store
        .create_collection("dupm", 8, Metric::L2Squared, &["a", "a"])
        .is_err());

    let dim = 8usize;
    let col = store
        .create_collection("c", dim, Metric::Cosine, &["m"])
        .unwrap();
    assert!(store
        .create_collection("c", dim, Metric::Cosine, &["m"])
        .is_err());

    let bad_scalars = [
        f32::NAN,
        f32::from_bits(0x7FC0_0042),
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    for &bad in &bad_scalars {
        for pos in [0usize, dim / 2, dim - 1] {
            let mut v = vec![0.25f32; dim];
            v[pos] = bad;
            assert!(matches!(
                col.insert(1, &v, &[0.0]),
                Err(VecError::Vector(_))
            ));
            assert!(matches!(
                col.upsert(1, &v, &[0.0]),
                Err(VecError::Vector(_))
            ));
        }
    }
    for &bad_m in &[f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(matches!(
            col.insert(1, &[0.1; 8], &[bad_m]),
            Err(VecError::Schema(_))
        ));
        assert!(matches!(
            col.upsert(1, &[0.1; 8], &[bad_m]),
            Err(VecError::Schema(_))
        ));
    }
    for wrong in [vec![], vec![0.1; 1], vec![0.1; dim - 1], vec![0.1; dim + 1]] {
        assert!(matches!(
            col.insert(1, &wrong, &[0.0]),
            Err(VecError::Vector(_))
        ));
        assert!(matches!(
            col.upsert(1, &wrong, &[0.0]),
            Err(VecError::Vector(_))
        ));
    }
    assert!(matches!(
        col.insert(1, &[0.1; 8], &[]),
        Err(VecError::Schema(_))
    ));
    assert!(matches!(
        col.insert(1, &[0.1; 8], &[1.0, 2.0]),
        Err(VecError::Schema(_))
    ));
    assert_eq!(col.staged_len(), 0);
    assert_eq!(col.len(), 0);

    // Search validation on empty collection (including k == 0).
    let bad_filter = [MetaFilter {
        column: "nope".into(),
        pred: Predicate::Eq,
        threshold: 0.0,
    }];
    let bad_queries = vec![
        vec![],
        vec![0.1; dim - 1],
        vec![0.1; dim + 1],
        vec![f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        vec![0.0, 0.0, f32::INFINITY, 0.0, 0.0, 0.0, 0.0, 0.0],
        vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, f32::NEG_INFINITY],
    ];
    for q in &bad_queries {
        assert!(col.search(q, 5, None).is_err());
        assert!(col.search(q, 0, None).is_err());
        assert!(col.search_ann(q, 5, 16, None).is_err());
        assert!(col.search_ann(q, 0, 16, None).is_err());
        assert!(col
            .search_with_policy(q, 5, AnnPolicy::fast_95(), None)
            .is_err());
        assert!(col
            .search_with_policy(q, 0, AnnPolicy::fast_95(), None)
            .is_err());
    }
    assert!(matches!(
        col.search(&[0.1; 8], 5, Some(&bad_filter)),
        Err(VecError::UnknownMetaColumn(_))
    ));
    assert!(matches!(
        col.search_ann(&[0.1; 8], 5, 16, Some(&bad_filter)),
        Err(VecError::UnknownMetaColumn(_))
    ));

    // Populate, build SQ4/SQ8/HNSW, and repeat validation across all backends + MmapVecStore.
    for i in 1..=128u64 {
        col.insert(i, &splitmix_vector(i, dim), &[(i % 5) as f64])
            .unwrap();
    }
    col.flush().unwrap();
    col.build_ann(AnnBuildConfig {
        quant: QuantBuildMode::Sq4AndSq8,
        hnsw: HnswBuildMode::Always,
        hnsw_config: HnswConfig::default(),
    })
    .unwrap();
    let mmap = VecStore::open_mmap(&dir.0).unwrap();
    let mcol = mmap.collection("c").unwrap();
    let policies = [
        AnnPolicy::exact(),
        AnnPolicy::high_99(),
        AnnPolicy::fast_95(),
        AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq4,
        }),
        AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq8,
        }),
        AnnPolicy::fast_95().force(SearchBackend::Hnsw),
    ];
    for q in &bad_queries {
        assert!(col.search(q, 5, None).is_err());
        assert!(col.search_ann(q, 5, 32, None).is_err());
        assert!(mcol.search(q, 5, None).is_err());
        for p in policies {
            assert!(col.search_with_policy(q, 5, p, None).is_err());
            assert!(col.search_with_policy(q, 0, p, None).is_err());
        }
    }
    for bad_thresh in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let filt = [MetaFilter {
            column: "m".into(),
            pred: Predicate::Ge,
            threshold: bad_thresh,
        }];
        let _ = col.search(&[0.1; 8], 5, Some(&filt)).unwrap();
    }
}

#[test]
fn zero_norm_signed_zero_and_extreme_finite_vectors_both_metrics() {
    let dim = 16usize;
    for metric in [Metric::L2Squared, Metric::Cosine] {
        let tag = match metric {
            Metric::L2Squared => "ext-l2",
            Metric::Cosine => "ext-cos",
        };
        let dir = TmpDir::new(tag);
        let mut store = VecStore::open(&dir.0).unwrap();
        let col = store.create_collection("ext", dim, metric, &[]).unwrap();

        let mut live: HashMap<u64, OracleRow> = HashMap::new();
        let specials = [
            vec![0.0f32; dim],
            vec![-0.0f32; dim],
            vec![f32::from_bits(1); dim],
            vec![-f32::from_bits(1); dim],
            vec![1e-20f32; dim],
            vec![1e20f32; dim],
            vec![-1e20f32; dim],
        ];
        for (idx, v) in specials.iter().enumerate() {
            let id = (idx + 1) as u64;
            col.insert(id, v, &[]).unwrap();
            live.insert(
                id,
                OracleRow {
                    v: v.clone(),
                    meta: vec![],
                    pos: idx,
                },
            );
        }
        for i in 0..200usize {
            let id = 100 + i as u64;
            let v = splitmix_vector(0x4242 + i as u64, dim);
            col.insert(id, &v, &[]).unwrap();
            live.insert(
                id,
                OracleRow {
                    v,
                    meta: vec![],
                    pos: specials.len() + i,
                },
            );
        }
        col.flush().unwrap();
        col.build_ann(AnnBuildConfig {
            quant: QuantBuildMode::Sq4AndSq8,
            hnsw: HnswBuildMode::Always,
            hnsw_config: HnswConfig {
                m: 8,
                ef_construction: 64,
                seed: 9,
            },
        })
        .unwrap();

        let queries = [
            vec![0.0f32; dim],
            vec![-0.0f32; dim],
            vec![f32::from_bits(1); dim],
            vec![1e20f32; dim],
            splitmix_vector(0x9999, dim),
        ];
        let mmap = VecStore::open_mmap(&dir.0).unwrap();
        let mcol = mmap.collection("ext").unwrap();
        for q in &queries {
            let want = oracle_search(&live, q, metric, 10, None, &[]);
            assert_hits_bit_exact(&col.search(q, 10, None).unwrap(), &want, "exact");
            assert_hits_bit_exact(&mcol.search(q, 10, None).unwrap(), &want, "mmap");
            for policy in [
                AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4,
                }),
                AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                }),
                AnnPolicy::fast_95().force(SearchBackend::Hnsw),
            ] {
                let out = col.search_with_policy(q, 10, policy, None).unwrap();
                assert_eq!(out.hits.len(), 10);
                let mut seen = HashSet::new();
                for h in &out.hits {
                    assert!(
                        h.distance.is_finite(),
                        "{tag} {policy:?} returned non-finite dist {}",
                        h.distance
                    );
                    assert!(seen.insert(h.id), "duplicate id {}", h.id);
                    let d = oracle_dist(metric, &live[&h.id].v, q);
                    assert_eq!(h.distance.to_bits(), d.to_bits());
                }
                for w in out.hits.windows(2) {
                    assert!(w[0].distance.total_cmp(&w[1].distance).is_le());
                }
            }
        }
    }

    // All-zero collection under Cosine & L2Squared.
    for metric in [Metric::L2Squared, Metric::Cosine] {
        let dir = TmpDir::new("allzero");
        let mut store = VecStore::open(&dir.0).unwrap();
        let col = store.create_collection("z", 8, metric, &[]).unwrap();
        for i in 0..32u64 {
            col.insert(i, &[0.0; 8], &[]).unwrap();
        }
        col.flush().unwrap();
        col.build_ann(AnnBuildConfig {
            quant: QuantBuildMode::Sq4AndSq8,
            hnsw: HnswBuildMode::Always,
            hnsw_config: HnswConfig::default(),
        })
        .unwrap();
        let want_d: f64 = if metric == Metric::Cosine { 1.0 } else { 0.0 };
        for hits in [
            col.search(&[0.0; 8], 5, None).unwrap(),
            col.search_ann(&[0.0; 8], 5, 32, None).unwrap(),
            col.search_with_policy(
                &[0.0; 8],
                5,
                AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4,
                }),
                None,
            )
            .unwrap()
            .hits,
            col.search_with_policy(
                &[0.0; 8],
                5,
                AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                }),
                None,
            )
            .unwrap()
            .hits,
        ] {
            assert_eq!(hits.len(), 5);
            for h in hits {
                assert_eq!(h.distance.to_bits(), want_d.to_bits());
            }
        }
    }
}

#[test]
fn upsert_delete_revive_tombstone_chains_exact_ann_and_mmap() {
    let dim = 16usize;
    let meta_names = &["tag"];
    let boundary_ids = [
        0u64,
        1,
        u32::MAX as u64,
        1u64 << 32,
        (1u64 << 53) + 1,
        u64::MAX - 1,
        u64::MAX,
    ];
    let query = splitmix_vector(0xABCD_1234, dim);

    for metric in [Metric::L2Squared, Metric::Cosine] {
        let dir = TmpDir::new(match metric {
            Metric::L2Squared => "chain-l2",
            Metric::Cosine => "chain-cos",
        });
        let mut store = VecStore::open(&dir.0).unwrap();
        let col = store
            .create_collection("chain", dim, metric, meta_names)
            .unwrap();
        let mut live: HashMap<u64, OracleRow> = HashMap::new();
        let mut next_pos = 0usize;

        // Round 0: base with boundary IDs + 300 regular rows.
        for &id in &boundary_ids {
            let v = splitmix_vector(0x100u64.wrapping_add(id), dim);
            col.insert(id, &v, &[1.0]).unwrap();
            assert!(matches!(
                col.insert(id, &v, &[1.0]),
                Err(VecError::DuplicateId(_))
            ));
            live.insert(
                id,
                OracleRow {
                    v,
                    meta: vec![1.0],
                    pos: next_pos,
                },
            );
            next_pos += 1;
        }
        for i in 10..310u64 {
            let v = splitmix_vector(0x2000 + i, dim);
            col.insert(i, &v, &[(i % 4) as f64]).unwrap();
            live.insert(
                i,
                OracleRow {
                    v,
                    meta: vec![(i % 4) as f64],
                    pos: next_pos,
                },
            );
            next_pos += 1;
        }
        col.flush().unwrap();

        // Build ANN on initial base; verify freshness persists across delta/tombstone chains.
        col.build_ann(AnnBuildConfig {
            quant: QuantBuildMode::Sq4AndSq8,
            hnsw: HnswBuildMode::Always,
            hnsw_config: HnswConfig {
                m: 12,
                ef_construction: 64,
                seed: 17,
            },
        })
        .unwrap();

        // Round 1: delete all boundary IDs (base -> tomb).
        for &id in &boundary_ids {
            assert!(col.delete(id).unwrap());
            assert!(!col.delete(id).unwrap());
            live.remove(&id);
        }
        col.flush().unwrap();
        assert!(col.has_fresh_ann());
        assert_eq!(col.tombstone_len(), boundary_ids.len());
        assert_eq!(col.delta_len(), 0);

        // Round 2: revive boundary IDs (tomb -> delta), upsert twice in staging.
        for &id in &boundary_ids {
            let v1 = splitmix_vector(0x3000u64.wrapping_add(id), dim);
            let v2 = splitmix_vector(0x4000u64.wrapping_add(id), dim);
            col.insert(id, &v1, &[2.0]).unwrap();
            assert!(matches!(
                col.insert(id, &v2, &[3.0]),
                Err(VecError::DuplicateId(_))
            ));
            col.upsert(id, &v2, &[3.0]).unwrap();
            live.insert(
                id,
                OracleRow {
                    v: v2,
                    meta: vec![3.0],
                    pos: next_pos,
                },
            );
            next_pos += 1;
        }
        col.flush().unwrap();
        assert_eq!(col.len(), live.len());
        assert_eq!(col.delta_len(), boundary_ids.len());
        assert_eq!(col.tombstone_len(), boundary_ids.len());

        // Round 3: delete delta rows (while still in base tombstones!), then revive one same-batch.
        for (idx, &id) in boundary_ids.iter().enumerate() {
            assert!(col.delete(id).unwrap());
            live.remove(&id);
            if idx % 2 == 0 {
                let v3 = splitmix_vector(0x5000u64.wrapping_add(id), dim);
                col.insert(id, &v3, &[4.0]).unwrap();
                live.insert(
                    id,
                    OracleRow {
                        v: v3,
                        meta: vec![4.0],
                        pos: next_pos,
                    },
                );
                next_pos += 1;
            }
        }
        // Upsert an existing base row and then delete it in the same batch.
        col.upsert(25, &splitmix_vector(0x9999, dim), &[9.0])
            .unwrap();
        assert!(col.delete(25).unwrap());
        live.remove(&25);
        // Same-batch insert -> delete -> insert for a brand-new id.
        let v_new = splitmix_vector(0x7777, dim);
        col.insert(999_999, &splitmix_vector(0x6666, dim), &[0.0])
            .unwrap();
        assert!(col.delete(999_999).unwrap());
        col.insert(999_999, &v_new, &[2.0]).unwrap();
        live.insert(
            999_999,
            OracleRow {
                v: v_new,
                meta: vec![2.0],
                pos: next_pos,
            },
        );
        col.flush().unwrap();

        let filter = [MetaFilter {
            column: "tag".into(),
            pred: Predicate::Ge,
            threshold: 2.0,
        }];
        let want_plain = oracle_search(&live, &query, metric, 20, None, meta_names);
        let want_filt = oracle_search(&live, &query, metric, 20, Some(&filter), meta_names);

        assert_eq!(col.len(), live.len());
        assert_hits_bit_exact(
            &col.search(&query, 20, None).unwrap(),
            &want_plain,
            "pre plain",
        );
        assert_hits_bit_exact(
            &col.search(&query, 20, Some(&filter)).unwrap(),
            &want_filt,
            "pre filt",
        );

        let mmap = VecStore::open_mmap(&dir.0).unwrap();
        let mcol = mmap.collection("chain").unwrap();
        assert_eq!(mcol.len(), live.len());
        assert_hits_bit_exact(
            &mcol.search(&query, 20, None).unwrap(),
            &want_plain,
            "mmap plain",
        );
        assert_hits_bit_exact(
            &mcol.search(&query, 20, Some(&filter)).unwrap(),
            &want_filt,
            "mmap filt",
        );

        // No deleted IDs may ever leak through ANN policies either.
        let dead: HashSet<u64> = boundary_ids
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .map(|(_, &id)| id)
            .chain(std::iter::once(25))
            .collect();
        for p in [
            AnnPolicy::fast_95(),
            AnnPolicy::high_99(),
            AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                codec: QuantCodec::Sq4,
            }),
            AnnPolicy::fast_95().force(SearchBackend::Hnsw),
        ] {
            let out = col.search_with_policy(&query, 20, p, None).unwrap();
            assert!(out.hits.iter().all(|h| !dead.contains(&h.id)));
            let mut seen = HashSet::new();
            for h in &out.hits {
                assert!(seen.insert(h.id));
                let d = oracle_dist(metric, &live[&h.id].v, &query);
                assert_eq!(h.distance.to_bits(), d.to_bits());
            }
        }

        // Compact and verify bit-identical results & zero tomb/delta left.
        col.compact().unwrap();
        assert_eq!(col.base_len(), live.len());
        assert_eq!(col.delta_len(), 0);
        assert_eq!(col.tombstone_len(), 0);
        assert!(!col.has_fresh_ann());
        assert_hits_bit_exact(
            &col.search(&query, 20, None).unwrap(),
            &want_plain,
            "post-compact plain",
        );
        assert_hits_bit_exact(
            &col.search(&query, 20, Some(&filter)).unwrap(),
            &want_filt,
            "post-compact filt",
        );
        drop(store);

        let reopened = VecStore::open(&dir.0).unwrap();
        assert_hits_bit_exact(
            &reopened
                .collection("chain")
                .unwrap()
                .search(&query, 20, None)
                .unwrap(),
            &want_plain,
            "reopen plain",
        );
    }
}

#[test]
fn atomic_compact_ignores_leftover_temp_files_and_preserves_staged() {
    let dim = 8usize;
    let dir = TmpDir::new("compact-tmp");
    let mut store = VecStore::open(&dir.0).unwrap();
    let col = store
        .create_collection("tmp", dim, Metric::L2Squared, &["m"])
        .unwrap();

    for i in 1..=100u64 {
        col.insert(i, &splitmix_vector(i, dim), &[(i % 3) as f64])
            .unwrap();
    }
    col.flush().unwrap();
    assert!(col.delete(5).unwrap());
    assert!(col.delete(50).unwrap());
    col.upsert(10, &splitmix_vector(9_999, dim), &[2.0])
        .unwrap();
    col.insert(101, &splitmix_vector(10_001, dim), &[1.0])
        .unwrap();
    col.flush().unwrap();

    let query = splitmix_vector(777, dim);
    let pre_hits = col.search(&query, 15, None).unwrap();

    // Plant corrupt leftover *.tmp-* artifacts mimicking interrupted commits/compacts.
    for (name, body) in [
        (
            "MANIFEST.tmp-12345-999",
            b"RULITE-MANIFEST 5\nepoch 999\ncorrupt".as_slice(),
        ),
        ("MANIFEST.tmp-54321-1", b"garbage"),
        ("t1_c0_e999.col.tmp-12345-999", b"\xFF\x00\xDE\xAD"),
        ("t1_c2_e999.vec.tmp-12345-999", b"RULV1truncated"),
        ("t2_c0_e999.col.tmp-12345-999", b"stale_delta_tmp"),
        ("t3_c0_e999.col.tmp-12345-999", b"stale_tomb_tmp"),
    ] {
        std::fs::write(dir.0.join(name), body).unwrap();
    }

    // Reopen BEFORE compact with leftover temp files present.
    {
        let r = VecStore::open(&dir.0).unwrap();
        assert_hits_bit_exact(
            &r.collection("tmp")
                .unwrap()
                .search(&query, 15, None)
                .unwrap(),
            &pre_hits,
            "reopen with leftover temps",
        );
        let m = VecStore::open_mmap(&dir.0).unwrap();
        m.verify_checksums().unwrap();
        assert_hits_bit_exact(
            &m.collection("tmp")
                .unwrap()
                .search(&query, 15, None)
                .unwrap(),
            &pre_hits,
            "mmap reopen with leftover temps",
        );
    }

    // Stage uncommitted mutations before compact().
    let v_staged = splitmix_vector(20_000, dim);
    col.insert(200, &v_staged, &[0.0]).unwrap();
    assert!(col.delete(20).unwrap());

    let ep1 = col.compact().unwrap();
    assert_eq!(col.delta_len(), 0);
    assert_eq!(col.tombstone_len(), 0);
    assert_eq!(col.staged_len(), 1);
    assert_eq!(col.staged_deletes_len(), 1);
    assert_hits_bit_exact(
        &col.search(&query, 15, None).unwrap(),
        &pre_hits,
        "post-compact",
    );

    // Second compact() is a no-op returning the same epoch.
    assert_eq!(col.compact().unwrap(), ep1);

    // Flush preserved staged mutations and reopen both materialized & mmap.
    col.flush().unwrap();
    assert_eq!(col.len(), 99);
    let final_hits = col.search(&query, 15, None).unwrap();
    drop(store);

    let r = VecStore::open(&dir.0).unwrap();
    assert_hits_bit_exact(
        &r.collection("tmp")
            .unwrap()
            .search(&query, 15, None)
            .unwrap(),
        &final_hits,
        "final reopen",
    );
    let m = VecStore::open_mmap(&dir.0).unwrap();
    m.verify_checksums().unwrap();
    assert_hits_bit_exact(
        &m.collection("tmp")
            .unwrap()
            .search(&query, 15, None)
            .unwrap(),
        &final_hits,
        "final mmap reopen",
    );
}

#[test]
fn sq8_sq4_hnsw_recall_and_distance_parity_vs_brute_force_oracle() {
    let cases = [
        (Metric::L2Squared, 64usize, 4_000usize, true),
        (Metric::Cosine, 64usize, 4_000usize, true),
        (Metric::L2Squared, 13usize, 1_500usize, false), // odd SIMD tail
        (Metric::Cosine, 33usize, 1_500usize, false),    // odd SIMD tail
        (Metric::L2Squared, 1usize, 500usize, false),
        (Metric::Cosine, 7usize, 500usize, false),
    ];

    for (metric, dim, n, clustered) in cases {
        let dir = TmpDir::new(&format!("recall-{dim}"));
        let mut store = VecStore::open(&dir.0).unwrap();
        let col = store
            .create_collection("r", dim, metric, &["bucket"])
            .unwrap();

        let vecs = if clustered {
            gen_clustered(n, dim, 32, 0.20, 0xC105, 0x1111)
        } else {
            (0..n)
                .map(|i| splitmix_vector(0x3000 + i as u64, dim))
                .collect()
        };
        let queries = if clustered {
            gen_clustered(20, dim, 32, 0.20, 0xC105, 0x9999)
        } else {
            (0..15)
                .map(|i| splitmix_vector(0xA000 + i as u64, dim))
                .collect()
        };

        let mut live: HashMap<u64, OracleRow> = HashMap::new();
        for (i, v) in vecs.iter().enumerate() {
            let id = (i as u64) * 3 + 1;
            let meta = vec![(i % 10) as f64];
            col.insert(id, v, &meta).unwrap();
            live.insert(
                id,
                OracleRow {
                    v: v.clone(),
                    meta,
                    pos: i,
                },
            );
        }
        col.flush().unwrap();
        col.build_ann(AnnBuildConfig {
            quant: QuantBuildMode::Sq4AndSq8,
            hnsw: HnswBuildMode::Always,
            hnsw_config: HnswConfig {
                m: 16,
                ef_construction: 128,
                seed: 0x4E57,
            },
        })
        .unwrap();

        let mmap = VecStore::open_mmap(&dir.0).unwrap();
        let mcol = mmap.collection("r").unwrap();

        let k = 10usize;
        let (mut hits_sq8, mut hits_sq4, mut hits_hnsw) = (0usize, 0usize, 0usize);
        for q in &queries {
            let oracle = oracle_search(&live, q, metric, k, None, &["bucket"]);
            assert_hits_bit_exact(
                &col.search(q, k, None).unwrap(),
                &oracle,
                &format!("exact {metric:?} d={dim}"),
            );
            assert_hits_bit_exact(
                &mcol.search(q, k, None).unwrap(),
                &oracle,
                &format!("mmap {metric:?} d={dim}"),
            );
            assert_hits_bit_exact(
                &col.search_with_policy(q, k, AnnPolicy::exact(), None)
                    .unwrap()
                    .hits,
                &oracle,
                &format!("policy exact {metric:?} d={dim}"),
            );

            let want_ids: HashSet<u64> = oracle.iter().map(|h| h.id).collect();
            let sq8 = col
                .search_with_policy(
                    q,
                    k,
                    AnnPolicy::high_99().force(SearchBackend::QuantizedScan {
                        codec: QuantCodec::Sq8,
                    }),
                    None,
                )
                .unwrap();
            let sq4 = col
                .search_with_policy(
                    q,
                    k,
                    AnnPolicy::fast_95().force(SearchBackend::QuantizedScan {
                        codec: QuantCodec::Sq4,
                    }),
                    None,
                )
                .unwrap();
            let hnsw = col.search_ann(q, k, 128, None).unwrap();

            for (label, got) in [("sq8", &sq8.hits), ("sq4", &sq4.hits), ("hnsw", &hnsw)] {
                assert_eq!(got.len(), k, "{label} {metric:?} d={dim}");
                let mut seen = HashSet::new();
                for h in got {
                    assert!(seen.insert(h.id), "{label} duplicate id {}", h.id);
                    let d = oracle_dist(metric, &live[&h.id].v, q);
                    assert_eq!(
                        h.distance.to_bits(),
                        d.to_bits(),
                        "{label} {metric:?} d={dim}: non-exact reranked distance"
                    );
                }
            }
            hits_sq8 += sq8.hits.iter().filter(|h| want_ids.contains(&h.id)).count();
            hits_sq4 += sq4.hits.iter().filter(|h| want_ids.contains(&h.id)).count();
            hits_hnsw += hnsw.iter().filter(|h| want_ids.contains(&h.id)).count();
        }
        let denom = (queries.len() * k) as f64;
        let rec_sq8 = hits_sq8 as f64 / denom;
        let rec_sq4 = hits_sq4 as f64 / denom;
        let rec_hnsw = hits_hnsw as f64 / denom;
        assert!(
            rec_sq8 >= 0.99,
            "SQ8 {metric:?} d={dim} clustered={clustered} recall@{k} = {rec_sq8:.3} < 0.99"
        );
        if dim >= 7 {
            assert!(
                rec_sq4 >= 0.92,
                "SQ4 {metric:?} d={dim} clustered={clustered} recall@{k} = {rec_sq4:.3} < 0.92"
            );
            assert!(
                rec_hnsw >= 0.95,
                "HNSW {metric:?} d={dim} clustered={clustered} recall@{k} = {rec_hnsw:.3} < 0.95"
            );
        }
    }
}
