//! Adversarial corruption, crash-safety, overflow, and edge-case integration
//! tests for `rulite-store` (complementing `streaming_stress.rs` and
//! `mmap_adversarial_tests.rs`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_columns::codec::TILE;
use rulite_store::bundle::{
    build_bundle_bytes, sha256_bytes, BundleEntryKind, BundleError, BundleView, BUNDLE_MAGIC,
    BUNDLE_TRAILER_LEN,
};
use rulite_store::bundle_range::{
    build_bundle_with_prune_meta, build_bundle_with_prune_meta_v2, decode_prune_index_any,
    encode_prune_index, encode_prune_index_v2, BundleRangeSource, RangeBundleClient,
    SliceBundleRangeSource, SubGroupPruneEntry, SubGroupPruneEntryV2, PRUNE_INDEX_ENTRY,
};
use rulite_store::{
    AggSpec, CcolTileIndex, ColKind, ColumnBatch, ColumnDef, ForeignKey, GenPredOp, GeneratedExpr,
    Store, StoreError,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "rulite-store-adv-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn special_f64_values() -> Vec<f64> {
    vec![
        f64::from_bits(0xFFF8_0000_0000_0042),
        f64::from_bits(0xFFF0_0000_0000_0001),
        f64::NEG_INFINITY,
        f64::MIN,
        i64::MIN as f64,
        -1.0,
        -f64::MIN_POSITIVE,
        f64::from_bits(0x8000_0000_0000_0001),
        -0.0,
        0.0,
        f64::from_bits(1),
        f64::from_bits(0x000F_FFFF_FFFF_FFFF),
        f64::MIN_POSITIVE,
        1.0,
        i64::MAX as f64,
        f64::MAX,
        f64::INFINITY,
        f64::from_bits(0x7FF0_0000_0000_0001),
        f64::NAN,
        f64::from_bits(0x7FF8_0000_0000_0007),
    ]
}

fn make_base_store(dir: &Path, compressed: bool) -> (String, Vec<String>) {
    let store = if compressed {
        Store::open_compressed(dir).unwrap()
    } else {
        Store::open(dir).unwrap()
    };
    store
        .create_table_with_batch(
            1,
            "t",
            vec![
                ColumnDef {
                    name: "k".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "s".into(),
                    kind: ColKind::Text,
                },
                ColumnDef {
                    name: "v".into(),
                    kind: ColKind::Vector(2),
                },
            ],
            vec![
                ColumnBatch::F64(vec![1.0, 2.0, 3.0]),
                ColumnBatch::Text(vec!["a".into(), "b".into(), "a".into()]),
                ColumnBatch::Vector(vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]),
            ],
        )
        .unwrap();
    store
        .register_aggregate(1, "cs", AggSpec::CountSum { value_col: 0 })
        .unwrap();
    drop(store);
    let manifest = fs::read_to_string(dir.join("MANIFEST")).unwrap();
    let mut files = Vec::new();
    for line in manifest.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        match p.as_slice() {
            ["col", _, _, _, f, d, ..] => {
                files.push((*f).to_string());
                if *d != "-" {
                    files.push((*d).to_string());
                }
            }
            ["aggstate", _, _, f, _] => files.push((*f).to_string()),
            _ => {}
        }
    }
    (manifest, files)
}

#[test]
fn bundle_truncation_fuzz_and_32bit_index_len_guard() {
    let entries = vec![
        (
            "MANIFEST".to_string(),
            BundleEntryKind::Manifest,
            b"RULITE-MANIFEST 4\nepoch 1\nend\n".to_vec(),
        ),
        (
            "t1_c0.ccol".to_string(),
            BundleEntryKind::ColumnData,
            vec![0xAB; 256],
        ),
        ("empty.bin".to_string(), BundleEntryKind::Other, Vec::new()),
    ];
    let bundle = build_bundle_bytes(entries).unwrap();
    let view = BundleView::open(&bundle).unwrap();
    assert_eq!(view.entry_count(), 3);
    assert!(view.read_verified_entry("empty.bin").unwrap().is_empty());
    view.verify_all().unwrap();

    // Every strict prefix truncation must fail cleanly.
    for cut in 0..bundle.len() {
        assert!(
            BundleView::open(&bundle[..cut]).is_err(),
            "truncation {cut}/{} must fail",
            bundle.len()
        );
    }

    // Crafted trailer with index_len = u64::MAX and (1<<32)|4 (32-bit truncation attack).
    for fake_len in [u64::MAX, (1u64 << 32) | 4, (bundle.len() as u64) + 1] {
        let mut bad = bundle.clone();
        let start = bad.len() - 16;
        bad[start..start + 8].copy_from_slice(&fake_len.to_le_bytes());
        assert_eq!(BundleView::open(&bad).unwrap_err(), BundleError::Truncated);
        assert_eq!(
            RangeBundleClient::open(SliceBundleRangeSource::new(&bad)).unwrap_err(),
            BundleError::Truncated
        );
    }

    // Deterministic bit-flip fuzz matrix over bundle bytes (0 panics, always Err on bad read).
    let mut rng = XorShift64(0xB01D_CAFE_1234_5678);
    for _ in 0..256 {
        let mut mutated = bundle.clone();
        let flips = 1 + rng.gen_range(4);
        for _ in 0..flips {
            let idx = rng.gen_range(mutated.len());
            mutated[idx] ^= 1u8 << (rng.gen_range(8) as u8);
        }
        if let Ok(v) = BundleView::open(&mutated) {
            // If index survived intact, payload bit-flip MUST fail verify_all().
            assert!(v.verify_all().is_err());
        }
    }

    // Malformed footer indexes wrapped with valid trailer SHA-256 must still fail closed.
    let wrap_index = |index_bytes: &[u8]| {
        let mut out = index_bytes.to_vec();
        let digest = sha256_bytes(index_bytes);
        out.extend_from_slice(&digest);
        out.extend_from_slice(&(index_bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(BUNDLE_MAGIC);
        out
    };
    assert!(matches!(
        BundleView::open(&wrap_index(&[])),
        Err(BundleError::CorruptIndex(_))
    ));
    assert!(matches!(
        BundleView::open(&wrap_index(&u32::MAX.to_le_bytes())),
        Err(BundleError::CorruptIndex(_))
    ));
    // Invalid UTF-8 entry name with valid index SHA-256.
    let mut bad_utf8_idx = Vec::new();
    bad_utf8_idx.extend_from_slice(&1u32.to_le_bytes());
    bad_utf8_idx.extend_from_slice(&2u32.to_le_bytes());
    bad_utf8_idx.extend_from_slice(&[0xff, 0xfe]);
    bad_utf8_idx.push(BundleEntryKind::Other as u8);
    bad_utf8_idx.extend_from_slice(&0u64.to_le_bytes());
    bad_utf8_idx.extend_from_slice(&0u64.to_le_bytes());
    bad_utf8_idx.extend_from_slice(&[0u8; 32]);
    assert!(matches!(
        BundleView::open(&wrap_index(&bad_utf8_idx)),
        Err(BundleError::CorruptIndex(_))
    ));
    // Out-of-bounds entry offset+len overflow with valid index SHA-256.
    let mut overflow_idx = Vec::new();
    overflow_idx.extend_from_slice(&1u32.to_le_bytes());
    overflow_idx.extend_from_slice(&1u32.to_le_bytes());
    overflow_idx.push(b'x');
    overflow_idx.push(BundleEntryKind::Other as u8);
    overflow_idx.extend_from_slice(&u64::MAX.to_le_bytes());
    overflow_idx.extend_from_slice(&16u64.to_le_bytes());
    overflow_idx.extend_from_slice(&[0u8; 32]);
    assert!(matches!(
        BundleView::open(&wrap_index(&overflow_idx)),
        Err(BundleError::OutOfBounds { .. })
    ));
    // Unknown entry kind byte (99) with valid index SHA-256.
    let mut bad_kind_idx = Vec::new();
    bad_kind_idx.extend_from_slice(&1u32.to_le_bytes());
    bad_kind_idx.extend_from_slice(&1u32.to_le_bytes());
    bad_kind_idx.push(b'x');
    bad_kind_idx.push(99u8);
    bad_kind_idx.extend_from_slice(&0u64.to_le_bytes());
    bad_kind_idx.extend_from_slice(&0u64.to_le_bytes());
    bad_kind_idx.extend_from_slice(&[0u8; 32]);
    assert!(matches!(
        BundleView::open(&wrap_index(&bad_kind_idx)),
        Err(BundleError::CorruptIndex(_))
    ));

    // Duplicate entry rejected cleanly by builder.
    let dup = vec![
        ("a".into(), BundleEntryKind::Other, vec![1]),
        ("a".into(), BundleEntryKind::Other, vec![2]),
    ];
    assert!(matches!(
        build_bundle_bytes(dup),
        Err(BundleError::DuplicateEntry(_))
    ));

    // Empty 0-entry bundle roundtrips cleanly (4-byte count + 48-byte trailer).
    let empty_bundle = build_bundle_bytes(Vec::new()).unwrap();
    assert_eq!(empty_bundle.len(), BUNDLE_TRAILER_LEN + 4);
    let empty_view = BundleView::open(&empty_bundle).unwrap();
    assert_eq!(empty_view.entry_count(), 0);
    empty_view.verify_all().unwrap();
}

#[test]
fn range_bundle_short_reads_overlapping_entries_and_prune_fuzz() {
    #[derive(Debug)]
    struct FaultySource<'a> {
        bytes: &'a [u8],
        fail_on_call: usize,
        short_on_call: Option<usize>,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl BundleRangeSource for FaultySource<'_> {
        fn byte_len(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, BundleError> {
            let idx = self.calls.fetch_add(1, Ordering::Relaxed);
            if idx == self.fail_on_call {
                return Err(BundleError::Io("injected io error".into()));
            }
            let s = offset as usize;
            let mut v = self.bytes[s..s + len].to_vec();
            if self.short_on_call == Some(idx) && !v.is_empty() {
                v.pop();
            }
            Ok(v)
        }
    }

    let p1 = SubGroupPruneEntry::build("e1", "k", 0, [b"aaa".as_slice(), b"bbb".as_slice()], 32);
    let p2 = SubGroupPruneEntryV2::build("e1", "k", 0, [b"ccc".as_slice(), b"ddd".as_slice()], 32);
    let b1 = build_bundle_with_prune_meta(
        vec![("e1".into(), BundleEntryKind::ColumnData, vec![7u8; 512])],
        std::slice::from_ref(&p1),
    )
    .unwrap();
    let b2 = build_bundle_with_prune_meta_v2(
        vec![("e1".into(), BundleEntryKind::ColumnData, vec![9u8; 512])],
        std::slice::from_ref(&p2),
    )
    .unwrap();

    // Fault on trailer (0), index (1), and payload/prune (2) reads all fail cleanly.
    for fail_call in [0usize, 1] {
        let src = FaultySource {
            bytes: &b1,
            fail_on_call: fail_call,
            short_on_call: None,
            calls: 0.into(),
        };
        assert!(matches!(
            RangeBundleClient::open(src),
            Err(BundleError::Io(_))
        ));
    }
    let src_short_entry = FaultySource {
        bytes: &b1,
        fail_on_call: 99,
        short_on_call: Some(2),
        calls: 0.into(),
    };
    let mut c = RangeBundleClient::open(src_short_entry).unwrap();
    assert_eq!(c.load_prune_index(), Err(BundleError::Truncated));

    // Cross-version prune checks and fuzz over RULP1/RULP2 bytes.
    let mut c2 = RangeBundleClient::open(SliceBundleRangeSource::new(&b2)).unwrap();
    assert!(c2.load_prune_index().is_err());
    assert_eq!(c2.load_prune_index_v2().unwrap().len(), 1);
    assert_eq!(c2.entry(PRUNE_INDEX_ENTRY).unwrap().name, PRUNE_INDEX_ENTRY);

    let r1 = encode_prune_index(&[p1]);
    let p2_bloom_bytes = p2.bloom.byte_len();
    let r2 = encode_prune_index_v2(&[p2]);
    let mut rng = XorShift64(0x55AA_33CC_7788_1122);
    for raw in [&r1, &r2] {
        for _ in 0..200 {
            let mut mutated = raw.clone();
            let pos = rng.gen_range(mutated.len());
            mutated[pos] ^= 1u8 << (rng.gen_range(8) as u8);
            // Must never panic or OOM regardless of which bit flips.
            let _ = decode_prune_index_any(&mutated);
        }
        // Oversized count header rejected without allocating billions of entries.
        let mut bad_count = raw.clone();
        bad_count[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_prune_index_any(&bad_count).is_err());
        // SBBF block_count beyond cap fails cleanly.
        if raw == &r2 {
            let mut bad_blocks = raw.clone();
            let bc_pos = bad_blocks.len() - p2_bloom_bytes - 4;
            bad_blocks[bc_pos..bc_pos + 4].copy_from_slice(&(1u32 << 21).to_le_bytes());
            assert!(decode_prune_index_any(&bad_blocks).is_err());
        }
    }
}

#[test]
fn ccol_tile_index_boundary_sizes_and_fuzz_matrix() {
    let specials = special_f64_values();
    for len in [0usize, 1, 2, TILE - 1, TILE, TILE + 1, TILE * 2] {
        let vals: Vec<f64> = (0..len).map(|i| specials[i % specials.len()]).collect();
        let idx = CcolTileIndex::from_f64_slice(&vals).unwrap();
        assert_eq!(idx.rows(), len);
        let mut out = vec![0.0; len];
        let mut scratch = Vec::new();
        idx.decode_range_into_with_scratch(0, &mut out, &mut scratch)
            .unwrap();
        for (i, (&g, &w)) in out.iter().zip(vals.iter()).enumerate() {
            assert_eq!(
                g.to_bits(),
                w.to_bits(),
                "ccol special float bit mismatch len={len} i={i}"
            );
        }
        // Overflow and out-of-bounds guards.
        assert!(idx
            .decode_range_into_with_scratch(usize::MAX, &mut [0.0], &mut scratch)
            .is_err());
        assert!(idx
            .decode_range_into_with_scratch(len, &mut [], &mut scratch)
            .is_ok());
        if len > 0 {
            assert!(idx
                .decode_range_into_with_scratch(len, &mut [0.0], &mut scratch)
                .is_err());
        }
    }

    // Build raw .ccol bytes for fuzzing headers & tile payloads.
    let td = TempDir::new("ccol-fuzz");
    let path = td.path().join("f.ccol");
    let sample: Vec<f64> = (0..(TILE + 37))
        .map(|i| if i % 5 == 0 { -0.0 } else { i as f64 * 0.25 })
        .collect();
    CcolTileIndex::write_f64_file(&path, &sample).unwrap();
    let raw = fs::read(&path).unwrap();

    // Every strict prefix truncation fails cleanly.
    for cut in 0..raw.len() {
        assert!(CcolTileIndex::from_bytes(raw[..cut].to_vec()).is_err());
    }
    // Trailing byte fails cleanly.
    let mut with_tail = raw.clone();
    with_tail.push(0xFF);
    assert!(CcolTileIndex::from_bytes(with_tail).is_err());

    // Crafted OOM headers fail cleanly without huge allocation.
    for (off, bytes) in [
        (5usize, u64::MAX.to_le_bytes().as_slice()),
        (13, 0u32.to_le_bytes().as_slice()),
        (13, ((TILE as u32) + 1).to_le_bytes().as_slice()),
        (17, u32::MAX.to_le_bytes().as_slice()),
        (22, u32::MAX.to_le_bytes().as_slice()),
    ] {
        let mut bad = raw.clone();
        bad[off..off + bytes.len()].copy_from_slice(bytes);
        assert!(CcolTileIndex::from_bytes(bad).is_err());
    }

    // Unsupported codec ids 6..=255 (0..=5 are valid, including Zstd = 5).
    for codec_id in 6u8..=255 {
        let mut bad = raw.clone();
        bad[21] = codec_id;
        assert!(CcolTileIndex::from_bytes(bad).is_err());
    }

    // Random bit flips across entire buffer never panic.
    let mut rng = XorShift64(0xCC01_F000_0001_BEEF);
    for _ in 0..256 {
        let mut bad = raw.clone();
        let pos = rng.gen_range(bad.len());
        bad[pos] ^= 1u8 << (rng.gen_range(8) as u8);
        if let Ok(idx) = CcolTileIndex::from_bytes(bad) {
            let mut out = vec![0.0; idx.rows()];
            let _ = idx.decode_range_into(0, &mut out);
        }
    }
}

#[test]
fn crafted_manifest_corruption_and_fk_bounds_fail_closed() {
    let td = TempDir::new("manifest-hardening");
    let (orig_manifest, _files) = make_base_store(td.path(), false);
    let mpath = td.path().join("MANIFEST");

    let assert_both_err = |content: &str, label: &str| {
        fs::write(&mpath, content).unwrap();
        assert!(Store::open(td.path()).is_err(), "open accepted: {label}");
        assert!(
            Store::open_mmap(td.path()).is_err(),
            "open_mmap accepted: {label}"
        );
    };

    // Missing `end` terminator.
    let no_end = orig_manifest.trim_end_matches("end\n").to_string();
    assert_both_err(&no_end, "missing end");

    // Duplicate table definition.
    let dup_table = orig_manifest.replace("table 1 t 3\n", "table 1 t 3\ntable 1 t 3\n");
    assert_both_err(&dup_table, "duplicate table id");

    // defs.len() != cols.len().
    let drop_def: String = orig_manifest
        .lines()
        .filter(|l| !l.starts_with("def 1 v "))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_both_err(&drop_def, "defs/cols mismatch");

    // Column kind mismatch between def and col.
    let kind_mismatch = orig_manifest.replace("col 1 0 f64 ", "col 1 0 text ");
    assert_both_err(&kind_mismatch, "def/col kind mismatch");

    // Path traversal / absolute paths in col, dict, and aggstate filenames.
    for bad_name in ["../evil.col", "/etc/passwd", "sub/file.col", "a\\b.col"] {
        let mut bad = orig_manifest.clone();
        bad = bad.replace("t1_c0_e2.col", bad_name);
        assert_both_err(&bad, &format!("unsafe col path {bad_name}"));
    }
    let bad_dict = orig_manifest.replace("t1_c1_e2.dict", "../escape.dict");
    assert_both_err(&bad_dict, "unsafe dict path");
    let bad_agg = orig_manifest.replace("t1_a0_e2.agg", "../escape.agg");
    assert_both_err(&bad_agg, "unsafe aggstate path");

    // Missing aggstate line for declared agg.
    let no_aggstate: String = orig_manifest
        .lines()
        .filter(|l| !l.starts_with("aggstate "))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_both_err(&no_aggstate, "missing aggstate");

    // Duplicate aggstate line.
    let agg_line = orig_manifest
        .lines()
        .find(|l| l.starts_with("aggstate "))
        .unwrap()
        .to_string();
    let dup_aggstate = orig_manifest.replace("end\n", &format!("{agg_line}\nend\n"));
    assert_both_err(&dup_aggstate, "duplicate aggstate");

    // Out-of-range and wrong-kind agg column references.
    let oob_agg = orig_manifest.replace("agg 1 0 cs cs 0", "agg 1 0 cs cs 99");
    assert_both_err(&oob_agg, "oob agg value_col");
    let text_val_agg = orig_manifest.replace("agg 1 0 cs cs 0", "agg 1 0 cs cs 1");
    assert_both_err(&text_val_agg, "text agg value_col");
    let vec_val_agg = orig_manifest.replace("agg 1 0 cs cs 0", "agg 1 0 cs cs 2");
    assert_both_err(&vec_val_agg, "vector agg value_col");

    // FK pointing to OOB ref_column, missing ref_table, or vector ref_column via manifest.
    let oob_fk = orig_manifest.replace("end\n", "fk 1 0 1 99\nend\n");
    assert_both_err(&oob_fk, "oob fk ref_column");
    let missing_ref_table_fk = orig_manifest.replace("end\n", "fk 1 0 99 0\nend\n");
    assert_both_err(&missing_ref_table_fk, "missing fk ref_table");
    let vec_ref_col_fk = orig_manifest.replace("end\n", "fk 1 0 1 2\nend\n");
    assert_both_err(&vec_ref_col_fk, "vector fk ref_column");
    fs::write(&mpath, &orig_manifest).unwrap();
    // Validate via create_table too (FK check runs at commit without panicking).
    let td_fk = TempDir::new("fk-bounds");
    let s = Store::open(td_fk.path()).unwrap();
    let fk_defs = vec![
        ColumnDef {
            name: "id".into(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: "v".into(),
            kind: ColKind::Vector(2),
        },
    ];
    assert!(matches!(
        s.create_table(
            1,
            "bad_fk_oob",
            fk_defs.clone(),
            vec![ForeignKey {
                column: 0,
                ref_table: 1,
                ref_column: 99,
            }],
        ),
        Err(StoreError::Schema(_))
    ));
    assert!(matches!(
        s.create_table(
            2,
            "bad_fk_vec",
            fk_defs,
            vec![ForeignKey {
                column: 0,
                ref_table: 2,
                ref_column: 1,
            }],
        ),
        Err(StoreError::Schema(_))
    ));
    let fk_text_defs = vec![
        ColumnDef {
            name: "id".into(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: "label".into(),
            kind: ColKind::Text,
        },
    ];
    assert!(matches!(
        s.create_table(
            3,
            "bad_fk_text",
            fk_text_defs,
            vec![ForeignKey {
                column: 0,
                ref_table: 3,
                ref_column: 1,
            }],
        ),
        Err(StoreError::Schema(_))
    ));

    // Generated column targeting non-f64 column or duplicate col_index in MANIFEST v5.
    let v5_bad_target = orig_manifest
        .replace("RULITE-MANIFEST 4", "RULITE-MANIFEST 5")
        .replace("end\n", "gen 1 1 s add 0 0\nend\n");
    assert_both_err(&v5_bad_target, "gen targeting text column");
    let v5_dup_gen = orig_manifest
        .replace("RULITE-MANIFEST 4", "RULITE-MANIFEST 5")
        .replace(
            "end\n",
            "gen 1 0 k scaleadd 0 3ff0000000000000 0000000000000000\ngen 1 0 k scaleadd 0 3ff0000000000000 0000000000000000\nend\n",
        );
    assert_both_err(&v5_dup_gen, "duplicate gen col_index");

    // Restoring original valid MANIFEST still opens cleanly.
    fs::write(&mpath, &orig_manifest).unwrap();
    assert!(Store::open(td.path()).is_ok());
    assert!(Store::open_mmap(td.path()).is_ok());
}

#[test]
fn special_floats_zero_and_one_row_and_ttl_roundtrip_raw_and_compressed() {
    let specials = special_f64_values();
    for compressed in [false, true] {
        let td = TempDir::new(if compressed { "sp-cmp" } else { "sp-raw" });
        let store = if compressed {
            Store::open_compressed(td.path()).unwrap()
        } else {
            Store::open(td.path()).unwrap()
        };
        store.set_clock_ms(Some(1_000));

        // 0-row table + generated column + TTL.
        store
            .create_table(
                10,
                "zero",
                vec![ColumnDef {
                    name: "x".into(),
                    kind: ColKind::F64,
                }],
                vec![],
            )
            .unwrap();
        store
            .register_generated_column(
                10,
                "pos",
                GeneratedExpr::PredMask {
                    col: 0,
                    op: GenPredOp::Gt,
                    value: 0.0,
                },
            )
            .unwrap();
        store.set_table_ttl(10, Some(500)).unwrap();

        // Append 1 row (-0.0), then special floats batch.
        store
            .append(10, vec![ColumnBatch::F64(vec![-0.0])])
            .unwrap();
        assert_eq!(store.reader().rows(10), Some(1));
        store
            .append(10, vec![ColumnBatch::F64(specials.clone())])
            .unwrap();
        drop(store);

        // Reopen and verify bit-exact f64 preservation across raw/compressed + mmap.
        let reopened = Store::open(td.path()).unwrap();
        let t = reopened.reader().table(10).unwrap();
        let got_x = t.columns[0].as_f64();
        assert_eq!(got_x.len(), 1 + specials.len());
        assert_eq!(got_x[0].to_bits(), (-0.0f64).to_bits());
        for (i, &want) in specials.iter().enumerate() {
            assert_eq!(
                got_x[1 + i].to_bits(),
                want.to_bits(),
                "special float mismatch compressed={compressed} i={i}"
            );
        }
        let mm = Store::open_mmap(td.path()).unwrap();
        mm.verify_checksums().unwrap();
        let mm_x = mm.table(10).unwrap().columns[0].as_f64();
        for (a, b) in mm_x.iter().zip(got_x.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }

        // Advance clock past TTL and purge: table 10 must disappear cleanly.
        reopened.set_clock_ms(Some(2_000));
        reopened.purge_expired().unwrap();
        assert!(reopened.reader().table(10).is_none());
    }
}
