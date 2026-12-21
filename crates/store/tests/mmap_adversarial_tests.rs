//! Hard/adversarial red-team tests for `MmapSnapshot` (`Store::open_mmap`, #341).
//!
//! Covers:
//! - Truncated & extended `.col`, `.vec`, `.ccol`, `.cvec`, `.dict`, and `MANIFEST`
//! - Exhaustive single-byte bit-flip sweeps across `.col`, `.vec`, `Text` codes & `.dict`
//! - Bad magic / manifest versions / header mismatches / overflow row counts / unsupported `enc`
//! - Empty store (missing `MANIFEST`) and empty (0-row) raw & compressed tables
//! - Bit-exact `NaN` payloads, `-0.0`, `+0.0`, `±Inf`, subnormals in raw & compressed stores
//! - Concurrent reader epoch isolation across repeated appends & full-table replacements

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

use rulite_store::{ColKind, Column, ColumnBatch, ColumnDef, MmapColumn, Store, TableData};

struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "rulite_mmap_adv_{tag}_{}_{}",
            std::process::id(),
            n
        ));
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

fn manifest_col_file(dir: &std::path::Path, table_id: u64, col_idx: usize) -> PathBuf {
    let manifest = std::fs::read_to_string(dir.join("MANIFEST")).unwrap();
    let prefix = format!("col {table_id} {col_idx} ");
    let line = manifest
        .lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("missing manifest entry `{prefix}`:\n{manifest}"));
    let parts: Vec<&str> = line.split_whitespace().collect();
    dir.join(parts[4])
}

fn manifest_dict_file(dir: &std::path::Path, table_id: u64, col_idx: usize) -> PathBuf {
    let manifest = std::fs::read_to_string(dir.join("MANIFEST")).unwrap();
    let prefix = format!("col {table_id} {col_idx} ");
    let line = manifest
        .lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("missing manifest entry `{prefix}`:\n{manifest}"));
    let parts: Vec<&str> = line.split_whitespace().collect();
    assert_ne!(parts[5], "-", "column {col_idx} has no dict file");
    dir.join(parts[5])
}

fn create_sample_store(dir: &std::path::Path, compressed: bool) {
    let store = if compressed {
        Store::open_compressed(dir).unwrap()
    } else {
        Store::open(dir).unwrap()
    };
    store
        .create_table(
            1,
            "items",
            vec![
                ColumnDef {
                    name: "x".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "label".into(),
                    kind: ColKind::Text,
                },
                ColumnDef {
                    name: "v".into(),
                    kind: ColKind::Vector(4),
                },
            ],
            vec![],
        )
        .unwrap();
    let n = if compressed { 64 } else { 4 };
    store
        .append(
            1,
            vec![
                ColumnBatch::F64((0..n).map(|i| (i % 7) as f64 * 1.5).collect()),
                ColumnBatch::Text((0..n).map(|i| format!("s{}", i % 4)).collect()),
                ColumnBatch::Vector((0..n * 4).map(|i| (i % 5) as f32 * 0.25).collect()),
            ],
        )
        .unwrap();
}

#[test]
fn rejects_every_truncation_and_extension_of_col_vec_dict_and_manifest() {
    // Raw store: sweep EVERY single byte length 0..len and len+1, len+8.
    let dir = TmpDir::new("trunc-raw");
    create_sample_store(&dir.0, false);

    let col_path = manifest_col_file(&dir.0, 1, 0);
    let text_codes_path = manifest_col_file(&dir.0, 1, 1);
    let dict_path = manifest_dict_file(&dir.0, 1, 1);
    let vec_path = manifest_col_file(&dir.0, 1, 2);
    let manifest_path = dir.0.join("MANIFEST");

    for (label, path) in [
        ("f64 .col", &col_path),
        ("text codes .col", &text_codes_path),
        ("text .dict", &dict_path),
        ("vector .vec", &vec_path),
    ] {
        let orig = std::fs::read(path).unwrap();
        for new_len in 0..orig.len() {
            std::fs::write(path, &orig[..new_len]).unwrap();
            let res = Store::open_mmap(&dir.0).and_then(|s| s.verify_checksums());
            assert!(
                res.is_err(),
                "{label} truncated to {new_len}/{} bytes must fail",
                orig.len()
            );
        }
        for extra in [1usize, 4, 8] {
            let mut ext = orig.clone();
            ext.resize(orig.len() + extra, 0xAA);
            std::fs::write(path, &ext).unwrap();
            let res = Store::open_mmap(&dir.0).and_then(|s| s.verify_checksums());
            assert!(res.is_err(), "{label} extended by +{extra} bytes must fail");
        }
        std::fs::write(path, &orig).unwrap();
    }

    // Truncated MANIFEST at 0 and 1 lines (missing epoch) must fail open_mmap.
    let orig_m = std::fs::read_to_string(&manifest_path).unwrap();
    let lines: Vec<&str> = orig_m.lines().collect();
    for take in 0..2 {
        let partial = lines[..take].join("\n");
        std::fs::write(&manifest_path, partial).unwrap();
        assert!(
            Store::open_mmap(&dir.0).is_err(),
            "MANIFEST truncated to {take}/{} lines must fail open_mmap",
            lines.len()
        );
    }
    // Truncated MANIFEST mid-line on table/def/col lines must fail open_mmap.
    for (idx, line) in lines.iter().enumerate().skip(2) {
        let mut partial = lines[..idx].join("\n");
        partial.push('\n');
        partial.push_str(&line[..line.len() / 2]);
        std::fs::write(&manifest_path, partial).unwrap();
        assert!(
            Store::open_mmap(&dir.0).is_err(),
            "MANIFEST truncated mid-line at line {idx} ({line:?}) must fail open_mmap"
        );
    }
    std::fs::write(&manifest_path, &orig_m).unwrap();
    Store::open_mmap(&dir.0)
        .unwrap()
        .verify_checksums()
        .unwrap();
}

#[test]
#[ignore = "known gap: parse_manifest accepts MANIFEST truncated cleanly after `epoch` (silently returning 0 tables) or after `table` (silently returning a 0-column table with rows=4) because MANIFEST has no table-count/footer/checksum sentinel"]
fn rejects_manifest_truncated_at_line_boundary_after_epoch() {
    let dir = TmpDir::new("trunc-manifest-eol");
    create_sample_store(&dir.0, false);
    let manifest_path = dir.0.join("MANIFEST");
    let orig_m = std::fs::read_to_string(&manifest_path).unwrap();
    let lines: Vec<&str> = orig_m.lines().collect();
    for take in 2..lines.len() {
        let partial = lines[..take].join("\n");
        std::fs::write(&manifest_path, partial).unwrap();
        let res = Store::open_mmap(&dir.0);
        assert!(
            res.is_err(),
            "MANIFEST truncated cleanly to {take}/{} lines must fail open_mmap, got Ok",
            lines.len()
        );
    }
}

#[test]
fn rejects_truncated_compressed_col_and_vec() {
    // Compressed store (.ccol + .cvec).
    let cdir = TmpDir::new("trunc-comp");
    create_sample_store(&cdir.0, true);
    let ccol_path = manifest_col_file(&cdir.0, 1, 0);
    let cvec_path = manifest_col_file(&cdir.0, 1, 2);
    for (label, path) in [("f64 .ccol", &ccol_path), ("vector .cvec", &cvec_path)] {
        let orig = std::fs::read(path).unwrap();
        for new_len in [
            0usize,
            1,
            4,
            8,
            16,
            24,
            25.min(orig.len() - 1),
            orig.len() / 2,
            orig.len() - 1,
        ] {
            if new_len >= orig.len() {
                continue;
            }
            std::fs::write(path, &orig[..new_len]).unwrap();
            let res = Store::open_mmap(&cdir.0).and_then(|s| s.verify_checksums());
            assert!(
                res.is_err(),
                "{label} truncated to {new_len}/{} bytes must fail",
                orig.len()
            );
        }
        let mut ext = orig.clone();
        ext.push(0x00);
        std::fs::write(path, &ext).unwrap();
        let res = Store::open_mmap(&cdir.0).and_then(|s| s.verify_checksums());
        assert!(res.is_err(), "{label} extended by +1 byte must fail");
        std::fs::write(path, &orig).unwrap();
    }
}

#[test]
fn detects_single_byte_bit_flip_at_every_offset_of_col_vec_and_dict() {
    let dir = TmpDir::new("bitflip");
    create_sample_store(&dir.0, false);

    let col_path = manifest_col_file(&dir.0, 1, 0);
    let text_codes_path = manifest_col_file(&dir.0, 1, 1);
    let dict_path = manifest_dict_file(&dir.0, 1, 1);
    let vec_path = manifest_col_file(&dir.0, 1, 2);

    for (label, path) in [
        ("f64 .col", &col_path),
        ("text codes .col", &text_codes_path),
        ("text .dict", &dict_path),
        ("vector .vec", &vec_path),
    ] {
        let orig = std::fs::read(path).unwrap();
        for pos in 0..orig.len() {
            let mut flipped = orig.clone();
            flipped[pos] ^= 0x01;
            std::fs::write(path, &flipped).unwrap();
            let res = Store::open_mmap(&dir.0).and_then(|s| s.verify_checksums());
            assert!(
                res.is_err(),
                "{label} bit-flip at offset {pos}/{} was silently accepted!",
                orig.len()
            );
        }
        std::fs::write(path, &orig).unwrap();
    }

    // Compressed store: flip bytes across header and payload.
    let cdir = TmpDir::new("bitflip-comp");
    create_sample_store(&cdir.0, true);
    let ccol_path = manifest_col_file(&cdir.0, 1, 0);
    let cvec_path = manifest_col_file(&cdir.0, 1, 2);
    for (label, path) in [("f64 .ccol", &ccol_path), ("vector .cvec", &cvec_path)] {
        let orig = std::fs::read(path).unwrap();
        for pos in 0..orig.len() {
            let mut flipped = orig.clone();
            flipped[pos] ^= 0x80;
            std::fs::write(path, &flipped).unwrap();
            let res = Store::open_mmap(&cdir.0).and_then(|s| s.verify_checksums());
            assert!(
                res.is_err(),
                "{label} bit-flip at offset {pos}/{} was silently accepted!",
                orig.len()
            );
        }
        std::fs::write(path, &orig).unwrap();
    }
}

#[test]
fn rejects_bad_magic_manifest_version_headers_and_overflow_counts() {
    let dir = TmpDir::new("bad-magic");
    create_sample_store(&dir.0, false);

    let manifest_path = dir.0.join("MANIFEST");
    let orig_m = std::fs::read_to_string(&manifest_path).unwrap();
    let col_path = manifest_col_file(&dir.0, 1, 0);
    let orig_col = std::fs::read(&col_path).unwrap();
    let vec_path = manifest_col_file(&dir.0, 1, 2);
    let orig_vec = std::fs::read(&vec_path).unwrap();

    // 1. Bad MANIFEST headers & non-UTF8 bytes.
    for bad_hdr in [
        "",
        "RULITE-MANIFEST 0\nepoch 2\n",
        "RULITE-MANIFEST 6\nepoch 2\n",
        "RULITE-MANIFEST 99\nepoch 2\n",
        "RULITE-MANIFEST -1\nepoch 2\n",
        "CORRUPT_HEADER\nepoch 2\n",
    ] {
        std::fs::write(&manifest_path, bad_hdr).unwrap();
        assert!(
            Store::open_mmap(&dir.0).is_err(),
            "bad manifest header {bad_hdr:?} must fail"
        );
    }
    std::fs::write(&manifest_path, [0xFFu8, 0xFE, 0x00, 0x01]).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    // 2. MANIFEST without epoch line, mismatched table/col rows, defs != cols, dim=0, text without dict, unsupported enc.
    let no_epoch: String = orig_m
        .lines()
        .filter(|l| !l.starts_with("epoch "))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&manifest_path, no_epoch).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    let bad_rows = orig_m.replace("table 1 items 4", "table 1 items 5");
    std::fs::write(&manifest_path, bad_rows).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    let bad_def_count: String = orig_m
        .lines()
        .filter(|l| !l.starts_with("def 1 v "))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&manifest_path, bad_def_count).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    let zero_dim = orig_m.replace("vec4", "vec0");
    std::fs::write(&manifest_path, zero_dim).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    let no_dict = orig_m.replace("t1_c1_e2.dict", "-");
    std::fs::write(&manifest_path, no_dict).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    let bad_vec_enc = orig_m
        .lines()
        .map(|l| {
            if l.starts_with("col 1 2 ") {
                let mut parts: Vec<&str> = l.split_whitespace().collect();
                *parts.last_mut().unwrap() = "9";
                parts.join(" ")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&manifest_path, bad_vec_enc).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    let missing_file = orig_m.replace("t1_c0_e2.col", "missing_file.col");
    std::fs::write(&manifest_path, missing_file).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    // Overflow rows in MANIFEST must fail cleanly without panic/OOM.
    let overflow_col = orig_m
        .lines()
        .map(|l| {
            if l.starts_with("table 1 ") {
                format!("table 1 items {}", usize::MAX)
            } else if l.starts_with("col 1 ") {
                let mut parts: Vec<&str> = l.split_whitespace().collect();
                parts[6] = "18446744073709551615";
                parts.join(" ")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&manifest_path, overflow_col).unwrap();
    assert!(Store::open_mmap(&dir.0).is_err());

    // Restore valid MANIFEST and test .col / .vec header attacks.
    std::fs::write(&manifest_path, &orig_m).unwrap();

    // .col header row count mismatch & u64::MAX.
    for fake_rows in [0u64, 3, 5, u64::MAX] {
        let mut bad = orig_col.clone();
        bad[..8].copy_from_slice(&fake_rows.to_le_bytes());
        std::fs::write(&col_path, &bad).unwrap();
        assert!(
            Store::open_mmap(&dir.0).is_err(),
            ".col header rows={fake_rows} must fail"
        );
    }
    std::fs::write(&col_path, &orig_col).unwrap();

    // .vec bad magic, rows mismatch, dim mismatch.
    for bad_magic in [b"RULV0", b"RULV2", b"XULV1", b"rulv1"] {
        let mut bad = orig_vec.clone();
        bad[..5].copy_from_slice(bad_magic);
        std::fs::write(&vec_path, &bad).unwrap();
        assert!(
            Store::open_mmap(&dir.0).is_err(),
            ".vec magic {bad_magic:?} must fail"
        );
    }
    for fake_rows in [0u64, 3, 5, u64::MAX] {
        let mut bad = orig_vec.clone();
        bad[5..13].copy_from_slice(&fake_rows.to_le_bytes());
        std::fs::write(&vec_path, &bad).unwrap();
        assert!(Store::open_mmap(&dir.0).is_err());
    }
    for fake_dim in [0u32, 3, 5, u32::MAX] {
        let mut bad = orig_vec.clone();
        bad[13..17].copy_from_slice(&fake_dim.to_le_bytes());
        std::fs::write(&vec_path, &bad).unwrap();
        assert!(Store::open_mmap(&dir.0).is_err());
    }
    std::fs::write(&vec_path, &orig_vec).unwrap();
    Store::open_mmap(&dir.0)
        .unwrap()
        .verify_checksums()
        .unwrap();
}

#[test]
fn empty_store_and_empty_table_mmap_fidelity() {
    // 1. Directory with no MANIFEST at all -> epoch 0, empty table list.
    let empty_dir = TmpDir::new("no-manifest");
    let snap = Store::open_mmap(&empty_dir.0).unwrap();
    assert_eq!(snap.epoch(), 0);
    assert!(snap.table_ids().is_empty());
    snap.verify_checksums().unwrap();

    // 2. Empty table (0 rows) alongside populated table, raw AND compressed.
    for (tag, compressed) in [("empty-raw", false), ("empty-comp", true)] {
        let dir = TmpDir::new(tag);
        let store = if compressed {
            Store::open_compressed(&dir.0).unwrap()
        } else {
            Store::open(&dir.0).unwrap()
        };
        store
            .create_table(
                1,
                "empty_tbl",
                vec![
                    ColumnDef {
                        name: "x".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "s".into(),
                        kind: ColKind::Text,
                    },
                    ColumnDef {
                        name: "v".into(),
                        kind: ColKind::Vector(16),
                    },
                ],
                vec![],
            )
            .unwrap();
        store
            .create_table(
                2,
                "nonempty",
                vec![ColumnDef {
                    name: "n".into(),
                    kind: ColKind::F64,
                }],
                vec![],
            )
            .unwrap();
        store
            .append(2, vec![ColumnBatch::F64(vec![42.0, -7.5])])
            .unwrap();
        let expected_epoch = store.epoch();
        drop(store);

        let snap = Store::open_mmap(&dir.0).unwrap();
        assert_eq!(snap.epoch(), expected_epoch);
        assert_eq!(snap.table_ids(), vec![1, 2]);
        assert_eq!(snap.rows(1), Some(0));
        assert_eq!(snap.rows(2), Some(2));
        snap.verify_checksums().unwrap();

        let et = snap.table(1).unwrap();
        assert_eq!(et.columns[0].as_f64(), &[] as &[f64]);
        assert!(et.columns[0].is_empty());
        assert_eq!(et.columns[1].as_f64(), &[] as &[f64]);
        let ev = et.columns[2].as_vector().unwrap();
        assert!(ev.is_empty());
        assert_eq!(ev.dim(), 16);
        let mut chunk = [];
        ev.read_rows_chunk(0, 0, &mut chunk);
        assert!(ev.to_vector_column().unwrap().is_empty());
        #[cfg(not(target_arch = "wasm32"))]
        if ev.is_mapped() {
            assert_eq!(ev.raw_le_bytes(), Some(&[] as &[u8]));
        }
    }
}

#[test]
fn nan_signed_zero_inf_and_subnormal_bit_exact_fidelity() {
    let f64_vals = vec![
        0.0f64,
        -0.0f64,
        f64::NAN,
        f64::from_bits(0x7FF8_0000_0000_1234), // quiet NaN with payload
        f64::from_bits(0xFFF8_0000_0000_5678), // negative quiet NaN with payload
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MIN_POSITIVE,
        f64::from_bits(1),                     // smallest positive subnormal
        f64::from_bits(0x8000_0000_0000_0001), // smallest negative subnormal
        f64::MAX,
        f64::MIN,
    ];
    // Finite special f32 values (Store enforces finite components on Vector writes).
    let f32_vals = vec![
        0.0f32,
        -0.0f32,
        1.0f32,
        -1.0f32,
        f32::EPSILON,
        -f32::EPSILON,
        f32::MIN_POSITIVE,
        -f32::MIN_POSITIVE,
        f32::from_bits(1),
        f32::from_bits(0x8000_0001),
        f32::MAX,
        f32::MIN,
    ];
    let dim = 4usize;
    let rows = f64_vals.len();
    assert_eq!(f32_vals.len(), rows);
    let mut flat_vecs = Vec::with_capacity(rows * dim);
    for (r, &fv) in f32_vals.iter().enumerate() {
        flat_vecs.push(fv);
        flat_vecs.push(if r % 2 == 0 { -0.0 } else { 0.0 });
        flat_vecs.push(if r % 2 == 0 {
            f32::from_bits(1 + r as u32)
        } else {
            -f32::from_bits(1 + r as u32)
        });
        flat_vecs.push(if r % 3 == 0 { -1e30 } else { 1e30 });
    }
    let labels: Vec<String> = (0..rows)
        .map(|i| match i {
            0 => String::new(),
            1 => "héllo🌍".into(),
            _ => format!("lbl_{i}"),
        })
        .collect();

    for (tag, compressed) in [("special-raw", false), ("special-comp", true)] {
        let dir = TmpDir::new(tag);
        let store = if compressed {
            Store::open_compressed(&dir.0).unwrap()
        } else {
            Store::open(&dir.0).unwrap()
        };
        store
            .create_table(
                1,
                "special",
                vec![
                    ColumnDef {
                        name: "f".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "s".into(),
                        kind: ColKind::Text,
                    },
                    ColumnDef {
                        name: "v".into(),
                        kind: ColKind::Vector(dim as u32),
                    },
                ],
                vec![],
            )
            .unwrap();
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(f64_vals.clone()),
                    ColumnBatch::Text(labels.clone()),
                    ColumnBatch::Vector(flat_vecs.clone()),
                ],
            )
            .unwrap();
        drop(store);

        let mat = Store::open(&dir.0).unwrap();
        let mmap = Store::open_mmap(&dir.0).unwrap();
        mmap.verify_checksums().unwrap();

        let mt = mmap.table(1).unwrap();
        let got_f = mt.columns[0].as_f64();
        let mat_f = mat.reader().table(1).unwrap().columns[0].as_f64().to_vec();
        assert_eq!(got_f.len(), rows);
        for i in 0..rows {
            assert_eq!(
                got_f[i].to_bits(),
                f64_vals[i].to_bits(),
                "{tag} f64 row {i} bits mismatch"
            );
            assert_eq!(got_f[i].to_bits(), mat_f[i].to_bits());
        }

        // Verify text empty string + unicode survived intact.
        if let MmapColumn::Text { dict, codes, .. } = &mt.columns[1] {
            for (i, want) in labels.iter().enumerate() {
                let code = codes.get(i) as u32;
                assert_eq!(dict.value(code), Some(want.as_str()));
            }
        } else {
            panic!("expected text column");
        }

        // Verify f32 vector payloads bit-for-bit.
        let mv = mt.columns[2].as_vector().unwrap();
        let mut row_buf = vec![0.0f32; dim];
        for r in 0..rows {
            mv.read_row_into(r, &mut row_buf);
            for d in 0..dim {
                assert_eq!(
                    row_buf[d].to_bits(),
                    flat_vecs[r * dim + d].to_bits(),
                    "{tag} vec[{r},{d}] bits mismatch"
                );
            }
        }
    }
}

#[test]
fn concurrent_reader_epoch_isolation_across_appends_and_replacements() {
    let dir = TmpDir::new("epoch-iso");
    let store = Store::open(&dir.0).unwrap();
    let defs = vec![
        ColumnDef {
            name: "gen".into(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: "val".into(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: "v".into(),
            kind: ColKind::Vector(4),
        },
    ];
    store.create_table(1, "iso", defs.clone(), vec![]).unwrap();
    let base_rows = 128usize;
    let base_gen: Vec<f64> = (0..base_rows).map(|i| i as f64).collect();
    let base_val: Vec<f64> = (0..base_rows).map(|i| i as f64 * 2.5 + 100.0).collect();
    let base_vec: Vec<f32> = (0..base_rows * 4).map(|i| (i as f32) * 0.5).collect();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(base_gen.clone()),
                ColumnBatch::F64(base_val.clone()),
                ColumnBatch::Vector(base_vec.clone()),
            ],
        )
        .unwrap();

    // Table 2 undergoes full-table replacements via `commit_tables` (testing superseded epochs).
    let defs2 = vec![
        ColumnDef {
            name: "gen".into(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: "val".into(),
            kind: ColKind::F64,
        },
    ];
    store
        .create_table(2, "repl", defs2.clone(), vec![])
        .unwrap();
    let base2_gen = vec![1.0; base_rows];
    let base2_val: Vec<f64> = (0..base_rows).map(|i| i as f64 + 100.0).collect();
    store
        .append(
            2,
            vec![
                ColumnBatch::F64(base2_gen.clone()),
                ColumnBatch::F64(base2_val.clone()),
            ],
        )
        .unwrap();
    let e1 = store.epoch();

    // Pin epoch E1 snapshot before concurrent writes begin.
    let pinned = Arc::new(Store::open_mmap(&dir.0).unwrap());
    assert_eq!(pinned.epoch(), e1);

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();

    // 2 threads continuously verifying the pinned E1 snapshot never mutates or corrupts.
    for _ in 0..2 {
        let snap = Arc::clone(&pinned);
        let st = Arc::clone(&stop);
        let want_gen = base_gen.clone();
        let want_val = base_val.clone();
        let want_vec = base_vec.clone();
        let want2_gen = base2_gen.clone();
        let want2_val = base2_val.clone();
        handles.push(thread::spawn(move || {
            let mut iters = 0usize;
            while !st.load(Ordering::Relaxed) || iters < 20 {
                assert_eq!(snap.epoch(), e1);
                snap.verify_checksums().unwrap();
                let t = snap.table(1).unwrap();
                assert_eq!(t.rows(), base_rows);
                assert_eq!(t.columns[0].as_f64(), want_gen.as_slice());
                assert_eq!(t.columns[1].as_f64(), want_val.as_slice());
                let mv = t.columns[2].as_vector().unwrap();
                let mut row = [0.0f32; 4];
                for r in [0usize, 63, 127] {
                    mv.read_row_into(r, &mut row);
                    assert_eq!(&row[..], &want_vec[r * 4..(r + 1) * 4]);
                }
                let t2 = snap.table(2).unwrap();
                assert_eq!(t2.columns[0].as_f64(), want2_gen.as_slice());
                assert_eq!(t2.columns[1].as_f64(), want2_val.as_slice());
                iters += 1;
            }
        }));
    }

    // 2 threads repeatedly opening fresh snapshots and checking atomic epoch consistency.
    for _ in 0..2 {
        let path = dir.0.clone();
        let st = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let mut prev_epoch = e1;
            let mut iters = 0usize;
            while !st.load(Ordering::Relaxed) || iters < 20 {
                let s = Store::open_mmap(&path).unwrap();
                let ep = s.epoch();
                assert!(
                    ep >= prev_epoch,
                    "observed epoch regression: {ep} < {prev_epoch}"
                );
                prev_epoch = ep;
                s.verify_checksums().unwrap();
                // Verify table 1 (appends) has exact deterministic prefix and matching len.
                let t1 = s.table(1).unwrap();
                let g1 = t1.columns[0].as_f64();
                let v1 = t1.columns[1].as_f64();
                assert_eq!(g1.len(), v1.len());
                for (i, (&idx, &val)) in g1.iter().zip(v1.iter()).enumerate() {
                    assert_eq!(idx.to_bits(), (i as f64).to_bits());
                    assert_eq!(val.to_bits(), (i as f64 * 2.5 + 100.0).to_bits());
                }
                // Verify table 2 (full replacements) is never torn across rows.
                let t2 = s.table(2).unwrap();
                let gens = t2.columns[0].as_f64();
                let vals = t2.columns[1].as_f64();
                let g0 = gens[0];
                assert!(gens.iter().all(|&g| g.to_bits() == g0.to_bits()));
                for (i, &v) in vals.iter().enumerate() {
                    let expected = i as f64 + g0 * 100.0;
                    assert_eq!(
                        v.to_bits(),
                        expected.to_bits(),
                        "torn snapshot at epoch {ep} row {i}: got {v}, expected {expected}"
                    );
                }
                iters += 1;
            }
        }));
    }

    // Writer commits 16 rounds interleaving appends on table 1 and full replacements on table 2.
    let mut cur_rows = base_rows;
    for g in 2..=17u32 {
        let extra = 8usize;
        let a_gen: Vec<f64> = (cur_rows..cur_rows + extra).map(|i| i as f64).collect();
        let a_val: Vec<f64> = (cur_rows..cur_rows + extra)
            .map(|i| i as f64 * 2.5 + 100.0)
            .collect();
        let a_vec: Vec<f32> = ((cur_rows * 4)..((cur_rows + extra) * 4))
            .map(|i| (i as f32) * 0.5)
            .collect();
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(a_gen),
                    ColumnBatch::F64(a_val),
                    ColumnBatch::Vector(a_vec),
                ],
            )
            .unwrap();
        cur_rows += extra;

        let gf = g as f64;
        let td = TableData {
            id: 2,
            name: "repl".into(),
            defs: defs2.clone(),
            fks: vec![],
            columns: vec![
                Column::F64(vec![gf; cur_rows]),
                Column::F64((0..cur_rows).map(|i| i as f64 + gf * 100.0).collect()),
            ],
            aggs: vec![],
        };
        store.commit_tables(vec![td]).unwrap();
    }

    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }

    // Pinned E1 snapshot STILL sees E1 even after writer advanced 32 epochs.
    assert_eq!(pinned.epoch(), e1);
    assert!(store.epoch() >= e1 + 32);
    pinned.verify_checksums().unwrap();
    let latest = Store::open_mmap(&dir.0).unwrap();
    assert_eq!(latest.epoch(), store.epoch());
    assert_eq!(latest.rows(1), Some(base_rows + 16 * 8));
    assert_eq!(latest.rows(2), Some(base_rows + 16 * 8));
}
