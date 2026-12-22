//! End-to-end verification gate for persisted `RULQ1` zero-copy mmap ANN
//! sidecars (#102 Slice 4, #111) and high-speed trading primitives (#357):
//! - Atomic persist -> cold reopen -> zero-copy mmap load (`heap_bytes == 0` for L2)
//! - Bit-exact search parity between in-RAM `build_ann`, persisted `load_persisted_ann`,
//!   and single-thread zero-alloc `search_hot_with_scratch`
//! - Fail-closed rejection of corrupt header, corrupt payload, stale epoch, and
//!   mismatched `vec_checksum`
//! - End-to-end `ASOF JOIN` + fixed-point TCA zero-lookahead parity.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_kernels::{
    asof_join_backward_by_key_sorted, asof_join_backward_interleaved, tca_half_tick_slippage,
    AsofScratch, ASOF_NO_MATCH,
};
use rulite_vec::{
    splitmix_vector, AnnPolicy, Hit, Metric, MmapVecStore, Neighbor, QuantBuildMode, QuantCodec,
    QuantScratch, QuantSidecarError, SearchBackend, VecError, VecStore,
};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "rulite_vec_persist_{tag}_{}_{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn persisted_rulq1_sidecar_roundtrip_hot_scratch_and_fail_closed_corruption() {
    for metric in [Metric::L2Squared, Metric::Cosine] {
        let dir = fresh_dir(match metric {
            Metric::L2Squared => "l2",
            Metric::Cosine => "cos",
        });
        let dim = 64usize;
        let n = 10_000usize;

        {
            let mut store = VecStore::open(&dir).unwrap();
            let col = store
                .create_collection("regimes", dim, metric, &["bucket"])
                .unwrap();
            for i in 0..n {
                let v = splitmix_vector(0x5157_0001u64.wrapping_add(i as u64), dim);
                col.insert((i + 1) as u64, &v, &[(i % 8) as f64]).unwrap();
            }
            col.flush().unwrap();
            // Exercise tombstones on persisted sidecar as well (delta stays 0 after delete-only).
            col.delete(5).unwrap();
            col.delete(123).unwrap();
            col.flush().unwrap();
        }

        let queries: Vec<Vec<f32>> = (0..8)
            .map(|q| splitmix_vector(0xA105_0000u64.wrapping_add(q), dim))
            .collect();

        // 1. Build in-RAM, capture reference hits, then persist atomically to disk.
        let mut in_ram_sq8_hits: Vec<Vec<Hit>> = Vec::new();
        let mut in_ram_sq4_hits: Vec<Vec<Hit>> = Vec::new();
        let sidecar_sq8_path;
        let sidecar_sq4_path;
        {
            let mstore = MmapVecStore::open(&dir).unwrap();
            let mcol = mstore.collection("regimes").unwrap();
            assert!(mcol.is_vec_mapped());
            assert!(mcol
                .load_persisted_ann(QuantBuildMode::Sq4AndSq8)
                .unwrap()
                .is_none());

            let build_stats = mcol.build_ann(QuantBuildMode::Sq4AndSq8).unwrap();
            assert!(!mcol.is_ann_mapped());
            assert_eq!(build_stats.nodes, n);

            let pol_sq8 = AnnPolicy::high_99()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                })
                .with_rerank(48);
            let pol_sq4 = AnnPolicy::fast_95()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4,
                })
                .with_rerank(64);
            for q in &queries {
                in_ram_sq8_hits.push(mcol.search_with_policy(q, 10, pol_sq8, None).unwrap().hits);
                in_ram_sq4_hits.push(mcol.search_with_policy(q, 10, pol_sq4, None).unwrap().hits);
            }

            let pstats = mcol.persist_ann(QuantBuildMode::Sq4AndSq8).unwrap();
            assert!(mcol.is_ann_mapped());
            assert!(pstats.sq8_disk_bytes > n * dim);
            assert!(pstats.sq4_disk_bytes > n * (dim / 2));
            // Idempotent persist_ann on already-mapped codec must reuse without rebuilding/overwriting
            let pstats2 = mcol.persist_ann(QuantBuildMode::Sq8Only).unwrap();
            assert_eq!(pstats2.sq8_disk_bytes, pstats.sq8_disk_bytes);
            assert!(mcol.is_ann_mapped());
            // QuantBuildMode::None must fail closed without panicking or wiping loaded ANN
            assert!(matches!(
                mcol.persist_ann(QuantBuildMode::None),
                Err(VecError::Schema(_))
            ));
            assert!(matches!(
                mcol.open_or_build_ann(QuantBuildMode::None),
                Err(VecError::Schema(_))
            ));
            assert!(mcol.is_ann_mapped());
            // Zero-norm Cosine hot search runs O(k), 0 allocs, bit-exact distance 1.0
            if metric == Metric::Cosine {
                let mut zero_scratch = QuantScratch::with_capacity(dim, 32);
                let cap0 = zero_scratch.capacity_bytes();
                let mut znbs = Vec::with_capacity(10);
                let mut zhits = Vec::with_capacity(10);
                let zero_q = vec![0.0f32; dim];
                mcol.search_hot_with_scratch(
                    &zero_q,
                    10,
                    QuantCodec::Sq8,
                    32,
                    &mut zero_scratch,
                    &mut znbs,
                    &mut zhits,
                )
                .unwrap();
                assert_eq!(zhits.len(), 10);
                assert_eq!(zero_scratch.capacity_bytes(), cap0);
                for h in &zhits {
                    assert_eq!(h.distance.to_bits(), 1.0f64.to_bits());
                    assert_ne!(h.id, 5);
                    assert_ne!(h.id, 123);
                }
            }
            sidecar_sq8_path = mcol.sidecar_path(QuantCodec::Sq8);
            sidecar_sq4_path = mcol.sidecar_path(QuantCodec::Sq4);
            assert!(sidecar_sq8_path.exists());
            assert!(sidecar_sq4_path.exists());
        }

        // 2. Cold reopen in a brand-new MmapVecStore -> load_persisted_ann (zero-copy!).
        {
            let mstore = MmapVecStore::open(&dir).unwrap();
            let mcol = mstore.collection("regimes").unwrap();
            let load_stats = mcol
                .load_persisted_ann(QuantBuildMode::Sq4AndSq8)
                .unwrap()
                .expect("persisted sidecars must exist");
            assert!(load_stats.loaded_from_disk);
            assert!(load_stats.is_mapped);
            assert!(mcol.is_ann_mapped());
            if metric == Metric::L2Squared {
                assert_eq!(
                    load_stats.heap_bytes, 0,
                    "L2 mmap sidecar uses 0 heap bytes"
                );
            }
            mcol.verify_ann_checksums().unwrap();

            let pol_sq8 = AnnPolicy::high_99()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                })
                .with_rerank(48);
            let pol_sq4 = AnnPolicy::fast_95()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4,
                })
                .with_rerank(64);

            let mut scratch = QuantScratch::with_capacity(dim, 64);
            let cap_before = scratch.capacity_bytes();
            let mut out_nbs: Vec<Neighbor> = Vec::with_capacity(10);
            let mut out_hits: Vec<Hit> = Vec::with_capacity(10);
            let nbs_cap_before = out_nbs.capacity();
            let hits_cap_before = out_hits.capacity();

            for (qi, q) in queries.iter().enumerate() {
                let mapped_sq8 = mcol.search_with_policy(q, 10, pol_sq8, None).unwrap().hits;
                let mapped_sq4 = mcol.search_with_policy(q, 10, pol_sq4, None).unwrap().hits;
                assert_eq!(mapped_sq8.len(), in_ram_sq8_hits[qi].len());
                for (a, b) in mapped_sq8.iter().zip(in_ram_sq8_hits[qi].iter()) {
                    assert_eq!(a.id, b.id);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                    assert_ne!(a.id, 5, "tombstoned id must stay excluded");
                    assert_ne!(a.id, 123, "tombstoned id must stay excluded");
                }
                for (a, b) in mapped_sq4.iter().zip(in_ram_sq4_hits[qi].iter()) {
                    assert_eq!(a.id, b.id);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                }

                // Zero-alloc single-thread hot-path search matches mapped_sq8 bit-for-bit!
                mcol.search_hot_with_scratch(
                    q,
                    10,
                    QuantCodec::Sq8,
                    48,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
                assert_eq!(out_hits.len(), mapped_sq8.len());
                for (a, b) in out_hits.iter().zip(mapped_sq8.iter()) {
                    assert_eq!(a.id, b.id);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                }

                mcol.search_hot_with_scratch(
                    q,
                    10,
                    QuantCodec::Sq4,
                    64,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
                assert_eq!(out_hits.len(), mapped_sq4.len());
                for (a, b) in out_hits.iter().zip(mapped_sq4.iter()) {
                    assert_eq!(a.id, b.id);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                }
            }
            assert_eq!(scratch.capacity_bytes(), cap_before);
            assert_eq!(out_nbs.capacity(), nbs_cap_before);
            assert_eq!(out_hits.capacity(), hits_cap_before);
        }

        // 3. Corrupt 1 payload byte -> verify_ann_checksums catches it fail-closed.
        {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&sidecar_sq8_path)
                .unwrap();
            f.seek(SeekFrom::Start(200)).unwrap();
            let mut b = [0u8; 1];
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0x40;
            f.seek(SeekFrom::Start(200)).unwrap();
            f.write_all(&b).unwrap();
            f.sync_all().unwrap();

            let mstore = MmapVecStore::open(&dir).unwrap();
            let mcol = mstore.collection("regimes").unwrap();
            let _ = mcol
                .load_persisted_ann(QuantBuildMode::Sq8Only)
                .unwrap()
                .unwrap();
            assert!(matches!(
                mcol.verify_ann_checksums(),
                Err(VecError::Sidecar(
                    QuantSidecarError::PayloadChecksumMismatch
                ))
            ));
        }

        // 4. Corrupt 1 header byte -> load_persisted_ann rejects immediately at open.
        {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&sidecar_sq4_path)
                .unwrap();
            f.seek(SeekFrom::Start(40)).unwrap();
            let mut b = [0u8; 1];
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0x01;
            f.seek(SeekFrom::Start(40)).unwrap();
            f.write_all(&b).unwrap();
            f.sync_all().unwrap();

            let mstore = MmapVecStore::open(&dir).unwrap();
            let mcol = mstore.collection("regimes").unwrap();
            assert!(matches!(
                mcol.load_persisted_ann(QuantBuildMode::Sq4Only),
                Err(VecError::Sidecar(QuantSidecarError::HeaderChecksumMismatch))
            ));
        }

        // 5. Compact to a new epoch -> old sidecars ignored cleanly, forged copy rejected.
        {
            let store = VecStore::open(&dir).unwrap();
            let col = store.collection("regimes").unwrap();
            col.compact().unwrap();
        }
        {
            let mstore = MmapVecStore::open(&dir).unwrap();
            let mcol = mstore.collection("regimes").unwrap();
            assert!(mcol
                .load_persisted_ann(QuantBuildMode::Sq8Only)
                .unwrap()
                .is_none());
            // Forged copy of old-epoch SQ8 sidecar to new epoch filename must fail closed!
            let new_path = mcol.sidecar_path(QuantCodec::Sq8);
            std::fs::copy(&sidecar_sq8_path, &new_path).unwrap();
            assert!(matches!(
                mcol.load_persisted_ann(QuantBuildMode::Sq8Only),
                Err(VecError::Sidecar(
                    QuantSidecarError::RowCountMismatch { .. }
                        | QuantSidecarError::VecChecksumMismatch { .. }
                ))
            ));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn trading_asof_join_and_tca_zero_lookahead_gate() {
    let n_sym = 32usize;
    let mut r_sym = Vec::new();
    let mut r_ts = Vec::new();
    let mut bid = Vec::new();
    let mut ask = Vec::new();
    let mut ts = 1_700_000_000_000_000_000i64;
    for i in 0..4_000usize {
        ts += ((i % 7) * 50) as i64;
        let s = (i % n_sym) as u32;
        r_sym.push(s);
        r_ts.push(ts);
        let b = 50_000 + (i % 40) as i64;
        bid.push(b);
        ask.push(b + 2);
    }

    let mut l_sym = Vec::new();
    let mut l_ts = Vec::new();
    let mut px = Vec::new();
    let mut qty = Vec::new();
    let mut side = Vec::new();
    let mut lt = 1_700_000_000_000_000_000i64 - 100;
    for i in 0..1_000usize {
        lt += 600;
        let s = ((i * 5) % n_sym) as u32;
        l_sym.push(s);
        l_ts.push(lt);
        px.push(50_020);
        qty.push(100);
        side.push(if i % 2 == 0 { 1 } else { -1 });
    }

    let mut scratch = AsofScratch::with_symbols(n_sym);
    let mut out_interleaved = vec![0u32; l_ts.len()];
    asof_join_backward_interleaved(
        &l_sym,
        &l_ts,
        &r_sym,
        &r_ts,
        n_sym,
        Some(50_000),
        &mut scratch,
        &mut out_interleaved,
    )
    .unwrap();

    // Cross-check against partitioned `(sym, ts)` sorted kernel on the same data.
    let mut r_ord: Vec<usize> = (0..r_ts.len()).collect();
    r_ord.sort_by_key(|&j| (r_sym[j], r_ts[j], j));
    let r_sym_p: Vec<u64> = r_ord.iter().map(|&j| u64::from(r_sym[j])).collect();
    let r_ts_p: Vec<i64> = r_ord.iter().map(|&j| r_ts[j]).collect();

    let mut l_ord: Vec<usize> = (0..l_ts.len()).collect();
    l_ord.sort_by_key(|&i| (l_sym[i], l_ts[i], i));
    let l_sym_p: Vec<u64> = l_ord.iter().map(|&i| u64::from(l_sym[i])).collect();
    let l_ts_p: Vec<i64> = l_ord.iter().map(|&i| l_ts[i]).collect();

    let mut out_part = vec![0u32; l_ts.len()];
    asof_join_backward_by_key_sorted(
        &l_sym_p,
        &l_ts_p,
        &r_sym_p,
        &r_ts_p,
        Some(50_000),
        &mut out_part,
    )
    .unwrap();

    for (pos, &orig_l) in l_ord.iter().enumerate() {
        let m_inter = out_interleaved[orig_l];
        let m_part = out_part[pos];
        if m_inter == ASOF_NO_MATCH {
            assert_eq!(m_part, ASOF_NO_MATCH);
        } else {
            assert_ne!(m_part, ASOF_NO_MATCH);
            assert_eq!(r_ord[m_part as usize], m_inter as usize);
            assert!(r_ts[m_inter as usize] <= l_ts[orig_l]);
        }
    }

    let tca = tca_half_tick_slippage(&out_interleaved, &px, &qty, &side, &bid, &ask).unwrap();
    assert_eq!(tca.matched + tca.unmatched, 1_000);
    assert!(tca.matched > 900);
}

#[test]
fn mmap_collection_filtered_hot_search_parity_zero_alloc_and_edges() {
    use rulite_columns::{gen_embeddings, EMBED_SEED};
    use rulite_frames::Pred;
    use rulite_vec::MetaFilter;

    let dir = fresh_dir("filtered_hot_mmap");
    let n = 2_048usize;
    let dim = 64usize;
    let col_vecs = gen_embeddings(n, dim, EMBED_SEED ^ 0x55AA);
    let queries = gen_embeddings(8, dim, EMBED_SEED ^ 0xAA55);

    {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("orders", dim, Metric::L2Squared, &["seg", "score"])
            .unwrap();
        // Verify NaN metadata is rejected fail-closed at ingest.
        assert!(col
            .insert(999_999, col_vecs.row(0), &[f64::NAN, 1.0])
            .is_err());
        for r in 0..n {
            let seg = if r == 27 { -0.0f64 } else { (r % 8) as f64 };
            let score = (r % 100) as f64;
            col.insert(10_000 + r as u64, col_vecs.row(r), &[seg, score])
                .unwrap();
        }
        col.flush().unwrap();
        // Delete two rows inside segment == 3 so tombstones are exercised.
        col.delete(10_000 + 3).unwrap();
        col.delete(10_000 + 19).unwrap();
        col.flush().unwrap();
    }

    let mstore = MmapVecStore::open(&dir).unwrap();
    let mcol = mstore.collection("orders").unwrap();
    mcol.persist_ann(QuantBuildMode::Sq4AndSq8).unwrap();
    let loaded = mcol
        .load_persisted_ann(QuantBuildMode::Sq4AndSq8)
        .unwrap()
        .unwrap();
    assert!(loaded.loaded_from_disk);

    let single_pred = [MetaFilter {
        column: "seg".into(),
        pred: Pred::Eq,
        threshold: 3.0,
    }];
    let multi_pred = [
        MetaFilter {
            column: "seg".into(),
            pred: Pred::Eq,
            threshold: 3.0,
        },
        MetaFilter {
            column: "score".into(),
            pred: Pred::Ge,
            threshold: 50.0,
        },
    ];
    let neg_zero_pred = [MetaFilter {
        column: "seg".into(),
        pred: Pred::Eq,
        threshold: 0.0,
    }];
    let tiny_pred = [
        MetaFilter {
            column: "seg".into(),
            pred: Pred::Eq,
            threshold: 3.0,
        },
        MetaFilter {
            column: "score".into(),
            pred: Pred::Le,
            threshold: 4.0,
        },
    ];

    let mut rows_buf: Vec<u32> = Vec::with_capacity(n);
    let mut scratch = QuantScratch::with_capacity_and_rows(dim, 48, n);
    let mut out_nbs = Vec::with_capacity(16);
    let mut out_hits = Vec::with_capacity(16);

    let rows_cap_0 = rows_buf.capacity();
    let scratch_cap_0 = scratch.capacity_bytes();
    let nbs_cap_0 = out_nbs.capacity();
    let hits_cap_0 = out_hits.capacity();

    for qi in 0..8 {
        let q = queries.row(qi);
        for preds in [
            single_pred.as_slice(),
            multi_pred.as_slice(),
            neg_zero_pred.as_slice(),
            tiny_pred.as_slice(),
        ] {
            for codec in [QuantCodec::Sq8, QuantCodec::Sq4] {
                let expected = mcol
                    .search_with_policy(
                        q,
                        10,
                        AnnPolicy::high_99()
                            .force(SearchBackend::QuantizedScan { codec })
                            .with_rerank(48),
                        Some(preds),
                    )
                    .unwrap();
                mcol.search_hot_filtered_with_scratch(
                    q,
                    10,
                    codec,
                    48,
                    Some(preds),
                    &mut rows_buf,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
                assert_eq!(out_hits.len(), expected.hits.len());
                for (a, b) in out_hits.iter().zip(expected.hits.iter()) {
                    assert_eq!(a.id, b.id, "id mismatch for {codec:?}");
                    assert_eq!(
                        a.distance.to_bits(),
                        b.distance.to_bits(),
                        "f64 distance bit mismatch for {codec:?}"
                    );
                    assert_ne!(a.id, 10_003, "tombstone 10_003 leaked");
                    assert_ne!(a.id, 10_019, "tombstone 10_019 leaked");
                }
            }
        }
        // Verify search_hot_rows_with_scratch matches search_hot_filtered_with_scratch.
        let manual_rows: Vec<u32> = (0..n as u32).filter(|&r| r % 8 == 3 && r != 27).collect();
        let ref_single = mcol
            .search_with_policy(
                q,
                10,
                AnnPolicy::high_99()
                    .force(SearchBackend::QuantizedScan {
                        codec: QuantCodec::Sq8,
                    })
                    .with_rerank(48),
                Some(&single_pred),
            )
            .unwrap();
        mcol.search_hot_rows_with_scratch(
            q,
            10,
            QuantCodec::Sq8,
            48,
            &manual_rows,
            &mut scratch,
            &mut out_nbs,
            &mut out_hits,
        )
        .unwrap();
        assert_eq!(out_hits.len(), ref_single.hits.len());
        for (a, b) in out_hits.iter().zip(ref_single.hits.iter()) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.distance.to_bits(), b.distance.to_bits());
        }
    }

    assert_eq!(rows_buf.capacity(), rows_cap_0, "rows_buf grew");
    assert_eq!(scratch.capacity_bytes(), scratch_cap_0, "scratch grew");
    assert_eq!(out_nbs.capacity(), nbs_cap_0, "out_nbs grew");
    assert_eq!(out_hits.capacity(), hits_cap_0, "out_hits grew");

    // Unknown metadata column MUST fail closed.
    let bad_pred = [MetaFilter {
        column: "does_not_exist".into(),
        pred: Pred::Eq,
        threshold: 1.0,
    }];
    assert!(matches!(
        mcol.search_hot_filtered_with_scratch(
            queries.row(0),
            10,
            QuantCodec::Sq8,
            48,
            Some(&bad_pred),
            &mut rows_buf,
            &mut scratch,
            &mut out_nbs,
            &mut out_hits,
        ),
        Err(VecError::UnknownMetaColumn(_))
    ));

    // Invalid query (NaN / wrong dim) MUST fail closed BEFORE metadata column check or filter scan,
    // leaving rows_buf empty and unmutated.
    let mut nan_q = queries.row(0).to_vec();
    nan_q[3] = f32::NAN;
    assert!(matches!(
        mcol.search_hot_filtered_with_scratch(
            &nan_q,
            10,
            QuantCodec::Sq8,
            48,
            Some(&bad_pred),
            &mut rows_buf,
            &mut scratch,
            &mut out_nbs,
            &mut out_hits,
        ),
        Err(VecError::Vector(_))
    ));
    assert!(rows_buf.is_empty());
}

#[test]
fn persisted_rulh1_hnsw_roundtrip_mmap_search_and_fail_closed_corruption() {
    use rulite_columns::{gen_embeddings, EMBED_SEED};
    use rulite_vec::{HnswConfig, HnswSidecarError};

    let dir = fresh_dir("rulh1_hnsw");
    let n = 2_400usize;
    let dim = 48usize;
    let vecs = gen_embeddings(n, dim, EMBED_SEED ^ 0xBEEF_1234);
    let queries = gen_embeddings(6, dim, EMBED_SEED ^ 0x1234_BEEF);

    {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("hnsw_col", dim, Metric::L2Squared, &["seg"])
            .unwrap();
        for r in 0..n {
            col.insert(100 + r as u64, vecs.row(r), &[(r % 8) as f64])
                .unwrap();
        }
        col.flush().unwrap();
    }

    // 1. Persist both RULQ1 Sq8 and RULH1 HNSW on MmapCollection
    let hnsw_path = {
        let ms = MmapVecStore::open(&dir).unwrap();
        let mc = ms.collection("hnsw_col").unwrap();
        mc.persist_ann(QuantBuildMode::Sq8Only).unwrap();
        let pstats = mc
            .persist_hnsw(HnswConfig {
                m: 12,
                ef_construction: 64,
                seed: 0x4E57_5EED,
            })
            .unwrap();
        assert_eq!(pstats.nodes, n);
        assert!(pstats.disk_bytes > 128);
        assert!(mc.has_fresh_hnsw());
        mc.sidecar_hnsw_path()
    };

    // 2. Cold reopen: load RULH1 and assert bit-exact parity vs in-RAM Collection::build_hnsw
    {
        let store = VecStore::open(&dir).unwrap();
        let col = store.collection("hnsw_col").unwrap();
        col.build_hnsw(HnswConfig {
            m: 12,
            ef_construction: 64,
            seed: 0x4E57_5EED,
        })
        .unwrap();

        let ms = MmapVecStore::open(&dir).unwrap();
        let mc = ms.collection("hnsw_col").unwrap();
        let loaded = mc.load_persisted_hnsw().unwrap().unwrap();
        assert_eq!(loaded.nodes, n);
        assert!(mc.has_fresh_hnsw());
        mc.verify_hnsw_checksum().unwrap();

        let pol = AnnPolicy::high_99().force(SearchBackend::Hnsw).with_ef(48);
        for qi in 0..6 {
            let q = queries.row(qi);
            let a = col.search_with_policy(q, 10, pol, None).unwrap();
            let b = mc.search_with_policy(q, 10, pol, None).unwrap();
            assert_eq!(b.plan.backend, SearchBackend::Hnsw);
            assert_eq!(a.hits.len(), b.hits.len());
            for (x, y) in a.hits.iter().zip(b.hits.iter()) {
                assert_eq!(x.id, y.id);
                assert_eq!(x.distance.to_bits(), y.distance.to_bits());
            }
        }
    }

    // 3. Flip 1 payload byte -> verify_hnsw_checksum catches fail-closed.
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&hnsw_path)
            .unwrap();
        f.seek(SeekFrom::Start(200)).unwrap();
        let mut b = [0u8; 1];
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0x01;
        f.seek(SeekFrom::Start(200)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();

        let ms = MmapVecStore::open(&dir).unwrap();
        let mc = ms.collection("hnsw_col").unwrap();
        assert!(matches!(
            mc.verify_hnsw_checksum(),
            Err(VecError::HnswSidecar(
                HnswSidecarError::PayloadChecksumMismatch
            ))
        ));
    }

    // 4. Flip 1 header byte -> load_persisted_hnsw rejects immediately at open.
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&hnsw_path)
            .unwrap();
        f.seek(SeekFrom::Start(32)).unwrap();
        let mut b = [0u8; 1];
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0x04;
        f.seek(SeekFrom::Start(32)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();

        let ms = MmapVecStore::open(&dir).unwrap();
        let mc = ms.collection("hnsw_col").unwrap();
        assert!(matches!(
            mc.load_persisted_hnsw(),
            Err(VecError::HnswSidecar(
                HnswSidecarError::HeaderChecksumMismatch
            ))
        ));
    }

    // 5. Cosine + empty collection + tombstones + delta rows on persisted RULH1
    let dir2 = fresh_dir("rulh1_cos_edges");
    {
        let mut store = VecStore::open(&dir2).unwrap();
        let empty = store
            .create_collection("empty_cos", 16, Metric::Cosine, &[])
            .unwrap();
        empty.flush().unwrap();
        let cos = store
            .create_collection("cos_col", dim, Metric::Cosine, &["seg"])
            .unwrap();
        for r in 0..512usize {
            cos.insert(1_000 + r as u64, vecs.row(r), &[(r % 4) as f64])
                .unwrap();
        }
        cos.flush().unwrap();
        cos.delete(1_005).unwrap();
        cos.insert(9_999, queries.row(0), &[1.0]).unwrap();
        cos.flush().unwrap();
    }
    {
        let ms = MmapVecStore::open(&dir2).unwrap();
        let mc_empty = ms.collection("empty_cos").unwrap();
        mc_empty.persist_hnsw(HnswConfig::default()).unwrap();
        assert!(mc_empty.load_persisted_hnsw().unwrap().is_some());
        mc_empty.verify_hnsw_checksum().unwrap();

        let mc_cos = ms.collection("cos_col").unwrap();
        mc_cos
            .persist_hnsw(HnswConfig {
                m: 8,
                ef_construction: 48,
                seed: 99,
            })
            .unwrap();
        mc_cos.load_persisted_hnsw().unwrap().unwrap();
        mc_cos.verify_hnsw_checksum().unwrap();
        let pol = AnnPolicy::high_99().force(SearchBackend::Hnsw).with_ef(48);
        let out = mc_cos
            .search_with_policy(queries.row(0), 5, pol, None)
            .unwrap();
        assert_eq!(out.hits[0].id, 9_999, "exact delta row must rank first");
        assert!(out.hits.iter().all(|h| h.id != 1_005), "tombstone leaked");
    }

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}
