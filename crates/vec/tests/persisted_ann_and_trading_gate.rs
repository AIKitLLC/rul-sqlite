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
