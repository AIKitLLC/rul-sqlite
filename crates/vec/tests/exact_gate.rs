//! Issue #102 Slice 1 exact-equality gates for rulite-vec.
//!
//! The oracle is a naive brute-force reference written here from
//! the normative definitions in `rulite-index`'s module docs
//! (f64 accumulation in dimension order; cosine zero-norm rule;
//! ordering by (distance, row position) — NOT by external id).
//! Every production path — unfiltered, Rul-filtered, post-reopen —
//! must reproduce it bit-for-bit (ids and f64 distances).

use std::path::PathBuf;

use rulite_columns::gen_embeddings;
use rulite_vec::{Hit, MetaFilter, Metric, Predicate, VecStore};

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/vec-tests")
        .join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One dataset row in insertion (= row position) order.
struct Row {
    id: u64,
    v: Vec<f32>,
    meta: Vec<f64>,
}

fn dist(metric: Metric, row: &[f32], query: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => row
            .iter()
            .zip(query.iter())
            .map(|(&a, &b)| {
                let d = a as f64 - b as f64;
                d * d
            })
            .sum(),
        Metric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for i in 0..row.len() {
                dot += row[i] as f64 * query[i] as f64;
                na += (row[i] as f64) * (row[i] as f64);
                nb += (query[i] as f64) * (query[i] as f64);
            }
            if na == 0.0 || nb == 0.0 {
                1.0
            } else {
                1.0 - dot / (na.sqrt() * nb.sqrt())
            }
        }
    }
}

fn reference(
    rows: &[Row],
    query: &[f32],
    metric: Metric,
    k: usize,
    filter: Option<&[MetaFilter]>,
    meta_names: &[&str],
) -> Vec<Hit> {
    let mut scored: Vec<(usize, f64)> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| match filter {
            None => true,
            Some(preds) => preds.iter().all(|p| {
                let ord = meta_names
                    .iter()
                    .position(|m| m == &p.column)
                    .expect("test filter column");
                p.pred.apply(r.meta[ord], p.threshold)
            }),
        })
        .map(|(pos, r)| (pos, dist(metric, &r.v, query)))
        .collect();
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    scored
        .iter()
        .map(|&(pos, d)| Hit {
            id: rows[pos].id,
            distance: d,
        })
        .collect()
}

/// 3,000 rows × 48 dims from the deterministic generator, with two
/// metadata columns. Ids are deliberately scrambled (multiplied
/// through a permutation) so id order != row order: the kernel's
/// tie-break is by row position, and the id mapping must follow
/// position, not id.
fn dataset() -> Vec<Row> {
    let col = gen_embeddings(3_000, 48, 0xBEEF);
    (0..3_000u64)
        .map(|i| Row {
            // a permutation of 1..=3000: gcd(7919 mod 3000, 3000) = 1
            id: (i * 7919) % 3_000 + 1,
            v: col.row(i as usize).to_vec(),
            meta: vec![(i % 5) as f64, ((i * 37) % 100) as f64],
        })
        .collect()
}

fn build_store(tag: &str, metric: Metric) -> (VecStore, PathBuf, Vec<Row>) {
    let dir = test_dir(tag);
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("docs", 48, metric, &["cat", "score"])
        .unwrap();
    let rows = dataset();
    let mut seen = std::collections::HashSet::new();
    for r in &rows {
        assert!(seen.insert(r.id), "dataset ids must be unique");
        col.insert(r.id, &r.v, &r.meta).unwrap();
    }
    (store, dir, rows)
}

#[test]
fn exact_unfiltered_both_metrics() {
    for metric in [Metric::L2Squared, Metric::Cosine] {
        let (store, _dir, rows) = build_store("unfiltered", metric);
        let col = store.collection("docs").unwrap();
        // staged rows are invisible until flush
        assert!(col.search(&rows[0].v, 10, None).unwrap().is_empty());
        col.flush().unwrap();
        let query = gen_embeddings(1, 48, 0xBEEF ^ 0x51EED).row(0).to_vec();
        for k in [1usize, 10, 100, 5_000] {
            let got = col.search(&query, k, None).unwrap();
            let want = reference(&rows, &query, metric, k, None, &["cat", "score"]);
            assert_eq!(got, want, "metric {metric:?} k {k}");
        }
    }
}

#[test]
fn exact_filtered_all_predicates() {
    let (store, _dir, rows) = build_store("filtered", Metric::L2Squared);
    let col = store.collection("docs").unwrap();
    col.flush().unwrap();
    let query = gen_embeddings(1, 48, 0xBEEF ^ 0x51EED).row(0).to_vec();
    let names = &["cat", "score"];
    let cases: Vec<Vec<MetaFilter>> = vec![
        vec![MetaFilter {
            column: "score".into(),
            pred: Predicate::Gt,
            threshold: 50.0,
        }],
        vec![MetaFilter {
            column: "score".into(),
            pred: Predicate::Ge,
            threshold: 50.0,
        }],
        vec![MetaFilter {
            column: "score".into(),
            pred: Predicate::Lt,
            threshold: 10.0,
        }],
        vec![MetaFilter {
            column: "score".into(),
            pred: Predicate::Le,
            threshold: 10.0,
        }],
        vec![MetaFilter {
            column: "cat".into(),
            pred: Predicate::Eq,
            threshold: 3.0,
        }],
        vec![
            MetaFilter {
                column: "cat".into(),
                pred: Predicate::Eq,
                threshold: 2.0,
            },
            MetaFilter {
                column: "score".into(),
                pred: Predicate::Gt,
                threshold: 80.0,
            },
        ],
        // same column twice (a range): score in (20, 30]
        vec![
            MetaFilter {
                column: "score".into(),
                pred: Predicate::Gt,
                threshold: 20.0,
            },
            MetaFilter {
                column: "score".into(),
                pred: Predicate::Le,
                threshold: 30.0,
            },
        ],
        // matches nothing
        vec![MetaFilter {
            column: "score".into(),
            pred: Predicate::Gt,
            threshold: 1.0e9,
        }],
    ];
    for preds in &cases {
        for k in [1usize, 10, 10_000] {
            let got = col.search(&query, k, Some(preds)).unwrap();
            let want = reference(&rows, &query, Metric::L2Squared, k, Some(preds), names);
            assert_eq!(got, want, "preds {preds:?} k {k}");
        }
    }
    // unknown metadata column is a clean error
    let bad = vec![MetaFilter {
        column: "nope".into(),
        pred: Predicate::Gt,
        threshold: 0.0,
    }];
    assert!(col.search(&query, 10, Some(&bad)).is_err());
}

#[test]
fn reopen_is_bit_exact_and_exercises_both_flush_paths() {
    let dir = test_dir("reopen");
    let rows = dataset();
    let query = gen_embeddings(1, 48, 0xBEEF ^ 0x51EED).row(0).to_vec();
    let filter = vec![MetaFilter {
        column: "score".into(),
        pred: Predicate::Ge,
        threshold: 42.0,
    }];
    let (before_plain, before_filtered) = {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("docs", 48, Metric::Cosine, &["cat", "score"])
            .unwrap();
        // first flush: bulk path (empty snapshot)
        for r in &rows[..1_500] {
            col.insert(r.id, &r.v, &r.meta).unwrap();
        }
        col.flush().unwrap();
        // second flush: append path (non-empty snapshot)
        for r in &rows[1_500..] {
            col.insert(r.id, &r.v, &r.meta).unwrap();
        }
        col.flush().unwrap();
        assert_eq!(col.len(), 3_000);
        (
            col.search(&query, 25, None).unwrap(),
            col.search(&query, 25, Some(&filter)).unwrap(),
        )
    };
    let store = VecStore::open(&dir).unwrap();
    assert_eq!(store.collection_names(), vec!["docs".to_string()]);
    let col = store.collection("docs").unwrap();
    assert_eq!(col.dim(), 48);
    assert_eq!(col.metric(), Metric::Cosine);
    assert_eq!(col.meta_names(), &["cat".to_string(), "score".to_string()]);
    assert_eq!(col.len(), 3_000);
    assert_eq!(col.search(&query, 25, None).unwrap(), before_plain);
    assert_eq!(
        col.search(&query, 25, Some(&filter)).unwrap(),
        before_filtered
    );
    // and both still equal the naive reference after reopen
    assert_eq!(
        before_plain,
        reference(&rows, &query, Metric::Cosine, 25, None, &["cat", "score"])
    );
    assert_eq!(
        before_filtered,
        reference(
            &rows,
            &query,
            Metric::Cosine,
            25,
            Some(&filter),
            &["cat", "score"]
        )
    );
}

#[test]
fn insert_validation_and_duplicate_ids() {
    let dir = test_dir("validation");
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("c", 4, Metric::L2Squared, &["m"])
        .unwrap();
    let v = vec![0.1f32, 0.2, 0.3, 0.4];
    assert!(col.insert(1, &v[..3], &[1.0]).is_err(), "dim mismatch");
    assert!(
        col.insert(1, &[0.0, f32::NAN, 0.0, 0.0], &[1.0]).is_err(),
        "NaN vector"
    );
    assert!(col.insert(1, &v, &[]).is_err(), "meta arity");
    assert!(
        col.insert(1, &v, &[f64::INFINITY]).is_err(),
        "non-finite meta"
    );
    col.insert(1, &v, &[1.0]).unwrap();
    assert!(col.insert(1, &v, &[1.0]).is_err(), "duplicate staged id");
    col.flush().unwrap();
    assert!(col.insert(1, &v, &[2.0]).is_err(), "duplicate flushed id");
    // full u64 range round-trips through the hi/lo split exactly
    col.insert(u64::MAX, &v, &[3.0]).unwrap();
    col.insert((1u64 << 53) + 12_345, &v, &[4.0]).unwrap();
    col.flush().unwrap();
    drop(store);
    let store = VecStore::open(&dir).unwrap();
    let col = store.collection("c").unwrap();
    let hits = col.search(&v, 10, None).unwrap();
    let ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
    assert!(
        ids.contains(&u64::MAX),
        "u64::MAX id must round-trip: {ids:?}"
    );
    assert!(
        ids.contains(&((1u64 << 53) + 12_345)),
        "2^53+ id must round-trip: {ids:?}"
    );
    // duplicate still rejected after reopen (id set rebuilt)
    assert!(col.insert(u64::MAX, &v, &[0.0]).is_err());
}

#[test]
fn cosine_zero_vector_rule() {
    let dir = test_dir("zero");
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("z", 3, Metric::Cosine, &[])
        .unwrap();
    let rows = vec![
        Row {
            id: 10,
            v: vec![0.0, 0.0, 0.0],
            meta: vec![],
        },
        Row {
            id: 20,
            v: vec![1.0, 0.0, 0.0],
            meta: vec![],
        },
        Row {
            id: 30,
            v: vec![0.0, 1.0, 0.0],
            meta: vec![],
        },
    ];
    for r in &rows {
        col.insert(r.id, &r.v, &r.meta).unwrap();
    }
    col.flush().unwrap();
    let zero_q = vec![0.0f32, 0.0, 0.0];
    let got = col.search(&zero_q, 3, None).unwrap();
    assert_eq!(got, reference(&rows, &zero_q, Metric::Cosine, 3, None, &[]));
    assert!(
        got.iter().all(|h| h.distance == 1.0),
        "zero-norm rule: every distance is exactly 1.0"
    );
}

#[test]
fn two_collections_coexist() {
    let dir = test_dir("two");
    let mut store = VecStore::open(&dir).unwrap();
    let a = store
        .create_collection("a", 4, Metric::L2Squared, &["x"])
        .unwrap();
    let b = store
        .create_collection("b", 8, Metric::Cosine, &["y", "z"])
        .unwrap();
    a.insert(1, &[1.0, 0.0, 0.0, 0.0], &[5.0]).unwrap();
    a.insert(2, &[0.0, 1.0, 0.0, 0.0], &[6.0]).unwrap();
    b.insert(1, &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], &[5.0, 6.0])
        .unwrap();
    a.flush().unwrap();
    b.flush().unwrap();
    assert_eq!(
        store.collection_names(),
        vec!["a".to_string(), "b".to_string()]
    );
    drop(store);
    let store = VecStore::open(&dir).unwrap();
    let a = store.collection("a").unwrap();
    let b = store.collection("b").unwrap();
    assert_eq!(a.search(&[1.0, 0.0, 0.0, 0.0], 1, None).unwrap()[0].id, 1);
    assert_eq!(
        b.search(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 1, None)
            .unwrap()[0]
            .id,
        1
    );
    // wrong-dim query is a hard error, not a partial answer
    assert!(a.search(&[1.0, 0.0], 1, None).is_err());
}
