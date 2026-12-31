//! Integration & red-team gate for configurable max-transfer compression
//! profiles (`CompressionProfile` / `CompressionConfig`, issue #469).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_columns::SplitMix64;
use rulite_store::bundle_range::SubGroupPruneEntryV3;
use rulite_store::{
    build_bundle_with_prune_meta_v3_with_config, pack_store_dir_to_bundle_with_config,
    BundleEntryKind, BundleError, BundleView, ColKind, ColumnBatch, ColumnDef, CompressionConfig,
    CompressionProfile, RangeBundleClient, SliceBundleRangeSource, Store,
};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "rulite_transfer_compress_{tag}_{}_{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn populate_mixed_store(dir: &std::path::Path, rows: usize) {
    let store = Store::open(dir).unwrap();
    store
        .create_table(
            1,
            "events",
            vec![
                ColumnDef {
                    name: "id".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "bucket".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "payload".into(),
                    kind: ColKind::Text,
                },
            ],
            vec![],
        )
        .unwrap();
    let mut rng = SplitMix64(0xC0DE_4690_1234_5678);
    let ids: Vec<f64> = (0..rows).map(|i| i as f64).collect();
    let buckets: Vec<f64> = (0..rows).map(|_| (rng.next_u64() % 16) as f64).collect();
    let payloads: Vec<String> = (0..rows)
        .map(|i| {
            format!(
                "org=acme-cloud;region=us-east-1;service=ingest-{:02};status={};msg=event_payload_segment_{:04}",
                i % 12,
                if i % 7 == 0 { "warn" } else { "ok" },
                i % 256
            )
        })
        .collect();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ids),
                ColumnBatch::F64(buckets),
                ColumnBatch::Text(payloads),
            ],
        )
        .unwrap();
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn all_profiles_roundtrip_and_streaming_matches_buffered_byte_for_byte() {
    let dir = fresh_dir("profiles");
    let store_dir = dir.join("store");
    let out_dir = dir.join("bundles");
    fs::create_dir_all(&out_dir).unwrap();
    populate_mixed_store(&store_dir, 20_000);

    let mut raw_bytes_by_name = std::collections::BTreeMap::new();
    for entry in fs::read_dir(&store_dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.path().is_file()
            && BundleEntryKind::from_file_name(&name) != BundleEntryKind::Other
        {
            raw_bytes_by_name.insert(name, fs::read(entry.path()).unwrap());
        }
    }

    let mut fast_total = 0u64;
    let mut max_total = 0u64;
    for (tag, cfg) in [
        ("none", CompressionConfig::none()),
        ("fast", CompressionConfig::fast()),
        ("balanced", CompressionConfig::balanced()),
        ("max", CompressionConfig::max_transfer()),
        ("ultra", CompressionConfig::ultra()),
    ] {
        let out_path = out_dir.join(format!("{tag}.rulb"));
        let (entries, stats) =
            pack_store_dir_to_bundle_with_config(&store_dir, &out_path, &cfg).unwrap();
        assert_eq!(entries.len(), raw_bytes_by_name.len());
        assert_eq!(stats.entries_total, entries.len());
        assert_eq!(
            stats.decoder_window_bytes,
            cfg.estimated_decoder_window_bytes()
        );

        let bundle_bytes = fs::read(&out_path).unwrap();
        let view = BundleView::open(&bundle_bytes).unwrap();
        view.verify_all().unwrap();
        let mut client =
            RangeBundleClient::open(SliceBundleRangeSource::new(&bundle_bytes)).unwrap();
        assert_eq!(client.index_sha256(), view.index_sha256());

        for (name, expected) in &raw_bytes_by_name {
            let dec_view = view
                .read_verified_decoded_entry_with_config(name, &cfg)
                .unwrap();
            let dec_range = client
                .read_verified_decoded_entry_with_config(name, &cfg)
                .unwrap();
            assert_eq!(&dec_view, expected, "BundleView mismatch for {tag}/{name}");
            assert_eq!(
                &dec_range, expected,
                "RangeBundleClient mismatch for {tag}/{name}"
            );
        }
        if cfg.profile == CompressionProfile::Fast {
            fast_total = stats.bundle_total_bytes;
        } else if cfg.profile == CompressionProfile::MaxTransfer {
            max_total = stats.bundle_total_bytes;
        }
        let _ = &mut client;
    }
    assert!(
        max_total < fast_total,
        "expected MaxTransfer ({max_total}) < Fast ({fast_total})"
    );

    // Force streaming path (max_entry_buffer_bytes = 4 KiB) vs buffered path (64 MiB).
    let cfg_stream = CompressionConfig::max_transfer().with_max_entry_buffer_bytes(4 * 1024);
    let cfg_buf = CompressionConfig::max_transfer().with_max_entry_buffer_bytes(64 * 1024 * 1024);
    let p_stream = out_dir.join("max_stream.rulb");
    let p_buf = out_dir.join("max_buf.rulb");
    let (_, stats_stream) =
        pack_store_dir_to_bundle_with_config(&store_dir, &p_stream, &cfg_stream).unwrap();
    let (_, stats_buf) =
        pack_store_dir_to_bundle_with_config(&store_dir, &p_buf, &cfg_buf).unwrap();
    assert!(
        stats_stream.entries_streamed > 0,
        "expected streaming path to trigger"
    );
    assert_eq!(stats_buf.entries_streamed, 0);

    let b_stream = fs::read(&p_stream).unwrap();
    let b_buf = fs::read(&p_buf).unwrap();
    assert_eq!(
        b_stream, b_buf,
        "streaming and buffered RULB1 outputs must be byte-identical"
    );
    assert_eq!(
        BundleView::open(&b_stream).unwrap().index_sha256(),
        BundleView::open(&b_buf).unwrap().index_sha256()
    );

    // Ensure zero leftover `.tmp-*` files anywhere in out_dir.
    for e in fs::read_dir(&out_dir).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().to_string();
        assert!(!name.contains(".tmp-"), "leftover temp file: {name}");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn store_open_with_compression_max_transfer_shrinks_and_stays_readable() {
    let dir = fresh_dir("store_ccol");
    let bal_dir = dir.join("balanced");
    let max_dir = dir.join("max_transfer");
    let rows = 16_384usize;
    let mut rng = SplitMix64(0x5EED_4691);
    let cats: Vec<f64> = (0..rows).map(|_| (rng.next_u64() % 16) as f64).collect();

    let s_bal = Store::open_with_compression(&bal_dir, CompressionConfig::balanced()).unwrap();
    assert_eq!(
        s_bal.compression_config().profile,
        CompressionProfile::Balanced
    );
    s_bal
        .create_table(
            1,
            "t",
            vec![ColumnDef {
                name: "cat".into(),
                kind: ColKind::F64,
            }],
            vec![],
        )
        .unwrap();
    s_bal
        .append(1, vec![ColumnBatch::F64(cats.clone())])
        .unwrap();

    let max_cfg = CompressionConfig::max_transfer().with_min_savings_bytes(0);
    let s_max = Store::open_with_compression(&max_dir, max_cfg).unwrap();
    s_max
        .create_table(
            1,
            "t",
            vec![ColumnDef {
                name: "cat".into(),
                kind: ColKind::F64,
            }],
            vec![],
        )
        .unwrap();
    s_max
        .append(1, vec![ColumnBatch::F64(cats.clone())])
        .unwrap();

    // Both stores must reopen bit-exactly via plain Store::open and Store::open_mmap.
    let reopen_raw = Store::open(&max_dir).unwrap();
    let td = reopen_raw.reader().table(1).unwrap();
    assert_eq!(td.columns[0].as_f64(), cats.as_slice());

    let snap = Store::open_mmap(&max_dir).unwrap();
    snap.verify_checksums().unwrap();
    assert_eq!(snap.table(1).unwrap().rows(), rows);

    let dir_ccol_bytes = |p: &std::path::Path| -> u64 {
        fs::read_dir(p)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".ccol"))
            .map(|e| e.metadata().unwrap().len())
            .sum()
    };
    let bal_bytes = dir_ccol_bytes(&bal_dir);
    let max_bytes = dir_ccol_bytes(&max_dir);
    assert!(
        max_bytes < bal_bytes,
        "expected max_transfer allow_zstd_over_delta ({max_bytes} B) < balanced ({bal_bytes} B)"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn redteam_invalid_configs_tamper_and_zip_bomb_limits_fail_closed() {
    let dir = fresh_dir("redteam");
    let bad_level = CompressionConfig::fast().with_level(0);
    let bad_high = CompressionConfig::max_transfer().with_level(23);
    let bad_win_lo = CompressionConfig::balanced().with_window_log(9);
    let bad_win_hi = CompressionConfig::balanced().with_window_log(28);
    let bad_limit = CompressionConfig::balanced().with_max_decompressed_entry_bytes(0);

    for bad in [bad_level, bad_high, bad_win_lo, bad_win_hi, bad_limit] {
        assert!(Store::open_with_compression(&dir.join("s"), bad).is_err());
        assert!(matches!(
            pack_store_dir_to_bundle_with_config(&dir, &dir.join("b.rulb"), &bad),
            Err(BundleError::InvalidConfig(_))
        ));
    }

    // Build a RULP3 bundle with MaxTransfer compression.
    let payload: Vec<u8> = "abcdef0123456789".repeat(2048).into_bytes();
    let prune = [SubGroupPruneEntryV3::build(
        "t1_c0_e1.dict",
        "key",
        0,
        [b"k0".as_slice()],
        1,
    )];
    let mut bundle = build_bundle_with_prune_meta_v3_with_config(
        vec![(
            "t1_c0_e1.dict".into(),
            BundleEntryKind::Dictionary,
            payload.clone(),
        )],
        &prune,
        &CompressionConfig::max_transfer(),
    )
    .unwrap();

    // 1. Low max_decompressed_entry_bytes must reject with DecompressedSizeLimit.
    let view = BundleView::open(&bundle).unwrap();
    let tiny_cfg = CompressionConfig::max_transfer().with_max_decompressed_entry_bytes(1024);
    assert!(matches!(
        view.read_verified_decoded_entry_with_config("t1_c0_e1.dict", &tiny_cfg),
        Err(BundleError::DecompressedSizeLimit { .. })
    ));

    // 2. Round-trip with exact cap succeeds.
    let exact_cfg =
        CompressionConfig::max_transfer().with_max_decompressed_entry_bytes(payload.len());
    assert_eq!(
        view.read_verified_decoded_entry_with_config("t1_c0_e1.dict", &exact_cfg)
            .unwrap(),
        payload
    );

    // 3. 1-bit flip inside compressed payload fails SHA-256 BEFORE zstd runs.
    let entry = view.entry("t1_c0_e1.dict").unwrap().clone();
    bundle[entry.offset as usize + 8] ^= 0x01;
    let tampered = BundleView::open(&bundle).unwrap();
    assert!(matches!(
        tampered.read_verified_decoded_entry_with_config("t1_c0_e1.dict", &exact_cfg),
        Err(BundleError::EntryDigestMismatch { .. })
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn chunked_parallel_streaming_matches_buffered_byte_for_byte_and_mt_unpack() {
    let dir = fresh_dir("chunked_mt");
    let store_dir = dir.join("store");
    let out_dir = dir.join("bundles");
    let unpack_dir = dir.join("unpacked");
    fs::create_dir_all(&out_dir).unwrap();

    // Build > 4 MiB `.dict` payload so chunked `RULZ` triggers across >= 8 chunks.
    let store = Store::open(&store_dir).unwrap();
    store
        .create_table(
            1,
            "logs",
            vec![
                ColumnDef {
                    name: "id".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "msg".into(),
                    kind: ColKind::Text,
                },
            ],
            vec![],
        )
        .unwrap();
    let rows = 40_000usize;
    let mut rng = SplitMix64(0x4710_BEEF_1234_5678);
    let ids: Vec<f64> = (0..rows).map(|i| i as f64).collect();
    let msgs: Vec<String> = (0..rows)
        .map(|i| {
            let h = rng.next_u64();
            format!(
                "{{\"svc\":\"gw-{:02}\",\"org\":\"tenant_{:04}\",\"trace\":\"{:016x}\",\"msg\":\"parallel_rulz_chunked_transfer_payload\"}}",
                i % 16,
                h % 1024,
                h
            )
        })
        .collect();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ids.clone()),
                ColumnBatch::Text(msgs.clone()),
            ],
        )
        .unwrap();

    let cfg_stream = CompressionConfig::max_transfer()
        .with_parallel_chunk_bytes(512 * 1024)
        .with_max_entry_buffer_bytes(1024 * 1024);
    let cfg_buf = CompressionConfig::max_transfer()
        .with_parallel_chunk_bytes(512 * 1024)
        .with_max_entry_buffer_bytes(64 * 1024 * 1024);

    let p_stream = out_dir.join("stream.rulb");
    let p_buf = out_dir.join("buf.rulb");
    let (entries_s, stats_s) =
        pack_store_dir_to_bundle_with_config(&store_dir, &p_stream, &cfg_stream).unwrap();
    let (_, stats_b) = pack_store_dir_to_bundle_with_config(&store_dir, &p_buf, &cfg_buf).unwrap();

    assert!(stats_s.entries_streamed > 0);
    assert_eq!(stats_b.entries_streamed, 0);
    assert!(
        entries_s.iter().any(|e| e.kind.is_zstd_chunked()),
        "expected at least one *ZstdChunked entry"
    );

    let b_stream = fs::read(&p_stream).unwrap();
    let b_buf = fs::read(&p_buf).unwrap();
    assert_eq!(
        b_stream, b_buf,
        "chunked streaming and buffered RULB1 outputs must be byte-identical"
    );

    // Tier 1 parallel verify + batch decode + RangeBundleClient + atomic unpack.
    let view = BundleView::open(&b_stream).unwrap();
    view.verify_all_parallel(&cfg_stream).unwrap();
    let names: Vec<&str> = entries_s.iter().map(|e| e.name.as_str()).collect();
    let decoded_par = view
        .read_verified_decoded_entries_parallel(&names, &cfg_stream)
        .unwrap();
    assert_eq!(decoded_par.len(), names.len());

    let client = RangeBundleClient::open(SliceBundleRangeSource::new(&b_stream)).unwrap();
    for (name, data) in &decoded_par {
        let range_data = client
            .read_verified_decoded_entry_with_config(name, &cfg_stream)
            .unwrap();
        assert_eq!(&range_data, data, "range chunked mismatch for {name}");
    }

    let unpacked_count = view
        .unpack_to_dir_parallel(&unpack_dir, &cfg_stream)
        .unwrap();
    assert_eq!(unpacked_count, names.len());
    let reopened = Store::open(&unpack_dir).unwrap();
    let td = reopened.reader().table(1).unwrap();
    assert_eq!(td.columns[0].as_f64(), ids.as_slice());
    assert_eq!(td.rows(), rows);

    for e in fs::read_dir(&out_dir).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().to_string();
        assert!(!name.contains(".tmp-"), "leftover temp file: {name}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn unpack_to_dir_parallel_rejects_path_traversal_fail_closed() {
    let dir = fresh_dir("traversal");
    let cfg = CompressionConfig::balanced();
    for bad_name in ["../escape", "sub/file", "a\\b", ".", "..", ""] {
        let bundle = rulite_store::build_bundle_bytes(vec![(
            bad_name.to_string(),
            BundleEntryKind::Other,
            b"evil".to_vec(),
        )])
        .unwrap();
        let view = BundleView::open(&bundle).unwrap();
        let target = dir.join("out");
        assert!(
            matches!(
                view.unpack_to_dir_parallel(&target, &cfg),
                Err(BundleError::CorruptIndex(_))
            ),
            "expected path traversal rejection for {bad_name:?}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn store_single_huge_ccol_parallel_tile_decode_bit_exact() {
    let dir = fresh_dir("single_ccol_mt");
    let rows = 100_000usize;
    let mut rng = SplitMix64(0x4710_CC01);
    let cats: Vec<f64> = (0..rows).map(|_| (rng.next_u64() % 16) as f64).collect();

    let writer = Store::open_with_compression(
        &dir,
        CompressionConfig::max_transfer().with_min_savings_bytes(0),
    )
    .unwrap();
    writer
        .create_table(
            1,
            "single",
            vec![ColumnDef {
                name: "c".into(),
                kind: ColKind::F64,
            }],
            vec![],
        )
        .unwrap();
    writer
        .append(1, vec![ColumnBatch::F64(cats.clone())])
        .unwrap();

    // Reopening a 1-column store triggers parallel batch-streaming tile decode.
    let reopened = Store::open(&dir).unwrap();
    let td = reopened.reader().table(1).unwrap();
    let got = td.columns[0].as_f64();
    assert_eq!(got.len(), rows);
    for (a, b) in got.iter().zip(&cats) {
        assert_eq!(a.to_bits(), b.to_bits());
    }

    // Verify public `read_ccol_bytes_parallel` matches on the committed data `.ccol`
    // (skip the 0-row file from `create_table`'s initial epoch regardless of `read_dir` order).
    let ccol_path = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ccol"))
        .max_by_key(|p| p.metadata().map(|m| m.len()).unwrap_or(0))
        .unwrap();
    let raw = fs::read(ccol_path).unwrap();
    let decoded =
        rulite_store::read_ccol_bytes_parallel(&raw, &CompressionConfig::max_transfer()).unwrap();
    assert_eq!(decoded, cats);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn redteam_rulz_hostile_caps_and_ccol_tiny_parity() {
    use rulite_columns::codec::{
        zstd_compress_chunked_parallel, zstd_decompress_chunked_parallel, CompressedColumn,
    };

    // Tiny (8K) & medium (32K) columns match bit-exactly across 1/2/4/8T (exercises serial floor).
    for rows in [8_192usize, 32_768] {
        let mut rng = SplitMix64(0x4760_1234 ^ rows as u64);
        let col: Vec<f64> = (0..rows)
            .map(|i| match (i / 1024) % 4 {
                0 => i as f64,
                1 => -0.0,
                2 => (rng.next_u64() % 16) as f64,
                _ => ((rng.next_u64() % 8192) as f64) * 0.25,
            })
            .collect();
        let cc = CompressedColumn::compress_with_config(
            &col,
            &CompressionConfig::max_transfer().with_min_savings_bytes(0),
        );
        for t in [1usize, 2, 4, 8] {
            let got =
                cc.decode_all_parallel(&CompressionConfig::max_transfer().with_decode_threads(t));
            assert_eq!(got.len(), col.len());
            for (a, b) in got.iter().zip(&col) {
                assert_eq!(a.to_bits(), b.to_bits());
            }
        }
    }

    // Hostile small memory caps (1 MiB, 4 MiB, 16 MiB) + cross-profile 4 MiB chunks.
    let raw = vec![0x33u8; 8 * 1024 * 1024 + 77];
    let enc_4m = CompressionConfig::fast()
        .with_window_log(22)
        .with_parallel_chunk_bytes(4 * 1024 * 1024);
    let packed = zstd_compress_chunked_parallel(&raw, &enc_4m).unwrap();
    for cap_mib in [1usize, 4, 16] {
        let cfg = CompressionConfig::fast()
            .with_window_log(20)
            .with_parallel_chunk_bytes(0)
            .with_max_decode_memory_bytes(cap_mib * 1024 * 1024)
            .with_decode_threads(8);
        assert_eq!(
            zstd_decompress_chunked_parallel(&packed, raw.len(), &cfg).unwrap(),
            raw
        );
    }

    // Forged 64 MiB bomb must fail closed.
    let mut bomb = Vec::new();
    bomb.extend_from_slice(b"RULZ");
    bomb.extend_from_slice(&(4 * 1024 * 1024u32).to_le_bytes());
    bomb.extend_from_slice(&16u32.to_le_bytes());
    bomb.extend_from_slice(&(64 * 1024 * 1024u64).to_le_bytes());
    bomb.extend_from_slice(&4u32.to_le_bytes());
    for _ in 1..16 {
        bomb.extend_from_slice(&0u32.to_le_bytes());
    }
    bomb.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    assert!(zstd_decompress_chunked_parallel(
        &bomb,
        64 * 1024 * 1024,
        &CompressionConfig::fast().with_max_decode_memory_bytes(1024 * 1024),
    )
    .is_err());

    // windowLog=27 (128 MiB) inside 64 KiB RULZ chunk must fail closed.
    let hdr_block = ((65_536u32) << 3) | (1u32 << 1) | 1u32;
    let b = hdr_block.to_le_bytes();
    let win27 = [0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x88, b[0], b[1], b[2], 0x00];
    let mut rulz_w27 = Vec::new();
    rulz_w27.extend_from_slice(b"RULZ");
    rulz_w27.extend_from_slice(&(65_536u32).to_le_bytes());
    rulz_w27.extend_from_slice(&1u32.to_le_bytes());
    rulz_w27.extend_from_slice(&65_536u64.to_le_bytes());
    rulz_w27.extend_from_slice(&(win27.len() as u32).to_le_bytes());
    rulz_w27.extend_from_slice(&win27);
    assert!(zstd_decompress_chunked_parallel(
        &rulz_w27,
        65_536,
        &CompressionConfig::fast().with_max_decode_memory_bytes(1024 * 1024),
    )
    .is_err());
}
