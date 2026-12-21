//! Super-fast (<15 ms) bit-exact parity tests for `VecStore::open_mmap`
//! (`MmapVecStore` / `MmapCollection`, issue #111 Slice 3).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_vec::{gen_row, splitmix_vector, MetaFilter, Metric, Predicate, VecStore};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rulite_mmap_vec_{tag}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn mmap_vec_search_filtered_and_unfiltered_matches_materialized_bit_for_bit() {
    let dir = tmp_dir("parity");
    let dim = 32usize;
    let n = 1_500u64;

    {
        let mut store = VecStore::open(&dir).unwrap();
        let l2 = store
            .create_collection("docs_l2", dim, Metric::L2Squared, &["bucket", "score"])
            .unwrap();
        let cos = store
            .create_collection("docs_cos", dim, Metric::Cosine, &["bucket"])
            .unwrap();
        for g in 0..n {
            let (id, vec, bucket) = gen_row(g, dim);
            let score = ((g * 37) % 100) as f64;
            l2.insert(id, &vec, &[bucket, score]).unwrap();
            cos.insert(id, &vec, &[bucket]).unwrap();
        }
        // Insert exact duplicate vector with higher id to exercise tie-breaking.
        let (_, dup_vec, _) = gen_row(42, dim);
        l2.insert(999_999, &dup_vec, &[0.0, 50.0]).unwrap();
        l2.flush().unwrap();
        cos.flush().unwrap();
    }

    let mat = VecStore::open(&dir).unwrap();
    let mmap = VecStore::open_mmap(&dir).unwrap();
    assert_eq!(mmap.epoch(), mat.epoch());
    assert_eq!(mmap.collection_names(), mat.collection_names());
    mmap.verify_checksums().unwrap();

    let mat_l2 = mat.collection("docs_l2").unwrap();
    let mmap_l2 = mmap.collection("docs_l2").unwrap();
    #[cfg(not(target_arch = "wasm32"))]
    assert!(mmap_l2.is_vec_mapped(), "expected OS mmap on .vec");
    assert_eq!(mmap_l2.len(), mat_l2.len());

    let query = splitmix_vector(0xCAFE_BABE, dim);

    // 1. Unfiltered L2 top-10
    let a = mat_l2.search(&query, 10, None).unwrap();
    let b = mmap_l2.search(&query, 10, None).unwrap();
    assert_eq!(a.len(), 10);
    assert_eq!(a, b);

    // 2. Selective Rul-filtered L2 top-10 (~1.4% selectivity)
    let filter = [
        MetaFilter {
            column: "bucket".into(),
            pred: Predicate::Eq,
            threshold: 3.0,
        },
        MetaFilter {
            column: "score".into(),
            pred: Predicate::Ge,
            threshold: 90.0,
        },
    ];
    let af = mat_l2.search(&query, 10, Some(&filter)).unwrap();
    let bf = mmap_l2.search(&query, 10, Some(&filter)).unwrap();
    assert!(!af.is_empty());
    assert_eq!(af, bf);

    // 3. Exact distance-0 tie check
    let (_, exact_q, _) = gen_row(42, dim);
    let at = mat_l2.search(&exact_q, 5, None).unwrap();
    let bt = mmap_l2.search(&exact_q, 5, None).unwrap();
    assert_eq!(at, bt);
    assert_eq!(bt[0].distance, 0.0);
    assert_eq!(bt[1].distance, 0.0);
    assert_eq!(bt[0].id, 43);
    assert_eq!(bt[1].id, 999_999);

    // 4. Empty filter selection returns empty vec
    let empty_f = [MetaFilter {
        column: "bucket".into(),
        pred: Predicate::Eq,
        threshold: 999.0,
    }];
    assert!(mmap_l2
        .search(&query, 10, Some(&empty_f))
        .unwrap()
        .is_empty());

    // 5. Cosine metric unfiltered + filtered parity
    let mat_cos = mat.collection("docs_cos").unwrap();
    let mmap_cos = mmap.collection("docs_cos").unwrap();
    assert_eq!(
        mat_cos.search(&query, 10, None).unwrap(),
        mmap_cos.search(&query, 10, None).unwrap()
    );
    let cos_f = [MetaFilter {
        column: "bucket".into(),
        pred: Predicate::Eq,
        threshold: 2.0,
    }];
    assert_eq!(
        mat_cos.search(&query, 10, Some(&cos_f)).unwrap(),
        mmap_cos.search(&query, 10, Some(&cos_f)).unwrap()
    );

    // 6. Invalid dimension rejected cleanly
    assert!(mmap_l2.search(&[0.0; 3], 5, None).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
