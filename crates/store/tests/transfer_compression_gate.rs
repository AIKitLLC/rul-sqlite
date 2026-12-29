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
