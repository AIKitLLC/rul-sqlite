//! End-to-end gate for 1-bit Binary Quantization (`Bq1Index` + `RULQ1` `codec=1`
//! mmap sidecar + exact `f64` rerank + `QuantScratch` zero-alloc hot search, issue #369).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_columns::{gen_embeddings, SplitMix64, EMBED_SEED};
use rulite_vec::{
    AnnBuildConfig, AnnPolicy, Hit, HnswBuildMode, Metric, MmapVecStore, Neighbor, Predicate,
    QuantBuildMode, QuantCodec, QuantScratch, SearchBackend, VecStore,
};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("rulite_bq1_gate_{tag}_{}_{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn gen_clustered(n: usize, dim: usize, clusters: usize, sigma: f32) -> Vec<f32> {
    let centers = gen_embeddings(clusters, dim, EMBED_SEED ^ 0xB017_0768);
    let mut rng = SplitMix64(EMBED_SEED ^ 0x9E37_79B9_7F4A_7C15);
    let mut next_open01 = || -> f64 {
        let v = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        (1.0 - v).max(1e-12)
    };
    let mut data = Vec::with_capacity(n * dim);
    let mut buf = vec![0.0f32; dim];
    for i in 0..n {
        let c = centers.row(i % clusters);
        let mut j = 0;
        while j < dim {
            let u1 = next_open01();
            let u2 = next_open01();
            let r = (-2.0 * u1.ln()).sqrt();
            let th = 2.0 * std::f64::consts::PI * u2;
            buf[j] = c[j] + (r * th.cos()) as f32 * sigma;
            if j + 1 < dim {
                buf[j + 1] = c[j + 1] + (r * th.sin()) as f32 * sigma;
            }
            j += 2;
        }
        data.extend_from_slice(&buf);
    }
    data
}

#[test]
fn bq1_end_to_end_persist_reopen_filtered_hot_and_recall() {
    let (n, dim) = (10_000usize, 768usize);
    let data = gen_clustered(n, dim, 64, 0.25);
    let dir = fresh_dir("clustered_768");

    {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("docs", dim, Metric::Cosine, &["bucket"])
            .unwrap();
        for i in 0..n {
            col.insert(
                (i + 1) as u64,
                &data[i * dim..(i + 1) * dim],
                &[((i / 64) % 8) as f64],
            )
            .unwrap();
        }
        col.flush().unwrap();

        // In-RAM Collection::build_ann with Bq1Only.
        let bstats = col
            .build_ann(AnnBuildConfig {
                quant: QuantBuildMode::Bq1Only,
                hnsw: HnswBuildMode::Never,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bstats.nodes, n);
        assert_eq!(bstats.sq4_bytes, 0);
        assert_eq!(bstats.sq8_bytes, 0);
        // 96 B/vec codes + zbits + means (768 * 4)
        assert!(bstats.bq1_bytes < n * 100, "got {}", bstats.bq1_bytes);

        let q = &data[0..dim];
        let out = col
            .search_with_policy(q, 10, AnnPolicy::fast_95(), None)
            .unwrap();
        assert_eq!(
            out.plan.backend,
            SearchBackend::QuantizedScan {
                codec: QuantCodec::Bq1
            }
        );
        assert_eq!(out.hits.len(), 10);
    }

    // Persist Bq1Only sidecar via MmapVecStore, then cold reopen.
    let queries: Vec<&[f32]> = (0..12)
        .map(|qi| {
            let r = (qi * 797) % n;
            &data[r * dim..(r + 1) * dim]
        })
        .collect();
    let expected_unfiltered: Vec<Vec<Hit>>;
    let expected_filtered: Vec<Vec<Hit>>;
    let filter = [rulite_vec::MetaFilter {
        column: "bucket".to_string(),
        pred: Predicate::Eq,
        threshold: 3.0,
    }];
    let bq1_disk_bytes;
    {
        let mstore = MmapVecStore::open(&dir).unwrap();
        let mcol = mstore.collection("docs").unwrap();
        assert!(mcol
            .load_persisted_ann(QuantBuildMode::Bq1Only)
            .unwrap()
            .is_none());
        let pstats = mcol.persist_ann(QuantBuildMode::Bq1Only).unwrap();
        assert!(mcol.is_ann_mapped());
        bq1_disk_bytes = pstats.bq1_disk_bytes;
        // 32x smaller than f32 (30.72 MB raw vec -> ~0.96 MB BQ1 sidecar)
        assert!(
            bq1_disk_bytes < n * 100,
            "BQ1 sidecar must stay < 100 B/vec, got {bq1_disk_bytes}"
        );
        assert_eq!(pstats.sq4_disk_bytes, 0);
        assert_eq!(pstats.sq8_disk_bytes, 0);
        expected_unfiltered = queries
            .iter()
            .map(|q| mcol.search(q, 10, None).unwrap())
            .collect();
        expected_filtered = queries
            .iter()
            .map(|q| mcol.search(q, 10, Some(&filter)).unwrap())
            .collect();
    }

    // Cold reopen from disk (< 5 ms in CI/VM, 0 B steady-state QuantScratch growth).
    {
        let mstore = MmapVecStore::open(&dir).unwrap();
        let mcol = mstore.collection("docs").unwrap();
        let lstats = mcol
            .load_persisted_ann(QuantBuildMode::Bq1Only)
            .unwrap()
            .expect("persisted BQ1 sidecar must load");
        assert!(lstats.loaded_from_disk);
        assert!(lstats.is_mapped);
        assert_eq!(lstats.bq1_disk_bytes, bq1_disk_bytes);
        mcol.verify_ann_checksums().unwrap();

        let mut scratch = QuantScratch::with_capacity_and_rows(dim, 256, n);
        let cap_before = scratch.capacity_bytes();
        let mut rows_buf = Vec::with_capacity(n / 4);
        let mut out_nbs: Vec<Neighbor> = Vec::with_capacity(16);
        let mut out_hits: Vec<Hit> = Vec::with_capacity(16);

        let (mut hits_un, mut hits_f) = (0usize, 0usize);
        for (qi, q) in queries.iter().enumerate() {
            mcol.search_hot_with_scratch(
                q,
                10,
                QuantCodec::Bq1,
                200,
                &mut scratch,
                &mut out_nbs,
                &mut out_hits,
            )
            .unwrap();
            let want_un: HashSet<u64> = expected_unfiltered[qi].iter().map(|h| h.id).collect();
            hits_un += out_hits.iter().filter(|h| want_un.contains(&h.id)).count();

            mcol.search_hot_filtered_with_scratch(
                q,
                10,
                QuantCodec::Bq1,
                200,
                Some(&filter),
                &mut rows_buf,
                &mut scratch,
                &mut out_nbs,
                &mut out_hits,
            )
            .unwrap();
            let want_f: HashSet<u64> = expected_filtered[qi].iter().map(|h| h.id).collect();
            hits_f += out_hits.iter().filter(|h| want_f.contains(&h.id)).count();
        }
        assert_eq!(
            scratch.capacity_bytes(),
            cap_before,
            "BQ1 hot search must not grow QuantScratch"
        );
        let rec_un = hits_un as f64 / (queries.len() * 10) as f64;
        let rec_f = hits_f as f64 / (queries.len() * 10) as f64;
        assert!(rec_un >= 0.95, "unfiltered BQ1 recall@10 = {rec_un:.4}");
        assert!(rec_f >= 0.95, "filtered BQ1 recall@10 = {rec_f:.4}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
