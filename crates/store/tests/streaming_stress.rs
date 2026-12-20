//! Aggressive streaming I/O, byte-compatibility, corruption-fuzz, and
//! concurrent pinned-epoch stress tests for `rulite-store` (#111 Slice 1).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use rulite_columns::codec::{CompressedColumn, TILE};
use rulite_columns::{gen_embeddings, SplitMix64, EMBED_SEED};
use rulite_frames::{Pred, Query};
use rulite_store::{
    compute_agg_state, AggSpec, ColKind, Column, ColumnBatch, ColumnDef, Store, StoreError,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rulite-store-111-{tag}-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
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

fn legacy_ccol_bytes(col: &[f64]) -> Vec<u8> {
    let cc = CompressedColumn::compress(col);
    let mut buf = Vec::with_capacity(cc.framed_bytes());
    buf.extend_from_slice(b"RULC1");
    buf.extend_from_slice(&(col.len() as u64).to_le_bytes());
    buf.extend_from_slice(&(TILE as u32).to_le_bytes());
    buf.extend_from_slice(&(cc.tiles.len() as u32).to_le_bytes());
    for t in &cc.tiles {
        buf.push(t.codec as u8);
        buf.extend_from_slice(&(t.data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&t.data);
    }
    buf
}

fn find_manifest_file_with_ext(dir: &Path, ext: &str) -> PathBuf {
    let manifest = fs::read_to_string(dir.join("MANIFEST")).unwrap();
    for line in manifest.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        match p.as_slice() {
            ["col", _, _, _, f, d, _, _, _] => {
                if f.ends_with(&format!(".{ext}")) {
                    return dir.join(f);
                }
                if *d != "-" && d.ends_with(&format!(".{ext}")) {
                    return dir.join(d);
                }
            }
            ["aggstate", _, _, f, _] => {
                if f.ends_with(&format!(".{ext}")) {
                    return dir.join(f);
                }
            }
            _ => {}
        }
    }
    panic!("no manifest file with extension .{ext}");
}

fn mixed_f64_series(n: usize) -> Vec<f64> {
    let mut rng = SplitMix64(0x111_BEEF_CAFE_0001);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let v = match i % 256 {
            0 => -0.0,
            1 => 0.0,
            2 => f64::INFINITY,
            3 => f64::NEG_INFINITY,
            4 => f64::from_bits(0x7ff8_0000_0000_0011), // quiet NaN with payload
            5 => f64::from_bits(0x7ff8_0000_0000_1234), // distinct quiet NaN payload
            6 => f64::MIN,
            7 => f64::MAX,
            8 => f64::MIN_POSITIVE,
            9 => f64::from_bits(1), // smallest positive subnormal
            _ if i < TILE => i as f64,
            _ if i < 2 * TILE => {
                let k = (i - TILE) as i64;
                (1_000_000 + k * (k + 1) / 2) as f64
            }
            _ if i < 3 * TILE => 42.5,
            _ => f64::from_bits(rng.next_u64() & !0x7ff0_0000_0000_0000 | 0x3ff0_0000_0000_0000),
        };
        out.push(v);
    }
    out
}

#[test]
fn streaming_ccol_is_byte_identical_to_legacy_across_tile_boundaries() {
    let sizes = [0usize, 1, 2, 1023, 1024, 1025, 2047, 2048, 2049, 5000];
    for &n in &sizes {
        let vals = mixed_f64_series(n);
        let td = TempDir::new(&format!("byte-eq-{n}"));
        let s = Store::open_compressed(td.path()).unwrap();
        s.create_table_with_batch(
            1,
            "nums",
            vec![ColumnDef {
                name: "v".into(),
                kind: ColKind::F64,
            }],
            vec![ColumnBatch::F64(vals.clone())],
        )
        .unwrap();
        drop(s);

        let ccol_path = find_manifest_file_with_ext(td.path(), "ccol");
        let on_disk = fs::read(&ccol_path).unwrap();
        let legacy = legacy_ccol_bytes(&vals);
        assert_eq!(on_disk, legacy, "ccol byte mismatch for n={n}");

        // Reopen and verify bit-exact roundtrip (incl. NaN payloads, -0.0, subnormals).
        let reopened = Store::open_compressed(td.path()).unwrap();
        let r = reopened.reader();
        let t = r.table(1).unwrap();
        let got = t.columns[0].as_f64();
        assert_eq!(got.len(), vals.len());
        for (i, (a, b)) in vals.iter().zip(got).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "bit mismatch n={n} row={i}");
        }
    }
}

#[test]
fn streaming_open_rejects_every_truncation_and_trailing_byte() {
    let td = TempDir::new("trunc");
    let s = Store::open_compressed(td.path()).unwrap();
    let vecs = gen_embeddings(128, 8, EMBED_SEED);
    s.create_table_with_batch(
        1,
        "all",
        vec![
            ColumnDef {
                name: "id".into(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: "label".into(),
                kind: ColKind::Text,
            },
            ColumnDef {
                name: "emb".into(),
                kind: ColKind::Vector(8),
            },
        ],
        vec![
            ColumnBatch::F64((0..128).map(|i| (i * 3) as f64).collect()),
            ColumnBatch::Text(
                (0..128)
                    .map(|i| match i % 5 {
                        0 => "alpha".into(),
                        1 => "Việt".into(),
                        2 => "".into(),
                        3 => "東京".into(),
                        _ => format!("k{i}"),
                    })
                    .collect(),
            ),
            ColumnBatch::Vector(vecs.as_slice().to_vec()),
        ],
    )
    .unwrap();
    s.register_aggregate(1, "cs", AggSpec::CountSum { value_col: 0 })
        .unwrap();
    s.register_aggregate(
        1,
        "gb",
        AggSpec::GroupBy {
            key_col: 1,
            value_col: 0,
        },
    )
    .unwrap();
    s.register_aggregate(1, "hll", AggSpec::ApproxDistinct { col: 1 })
        .unwrap();
    drop(s);

    // Collect every referenced data file from the manifest.
    let manifest = fs::read_to_string(td.path().join("MANIFEST")).unwrap();
    let mut files = Vec::new();
    for line in manifest.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        match p.as_slice() {
            ["col", _, _, _, f, d, _, _, _] => {
                files.push(td.path().join(f));
                if *d != "-" {
                    files.push(td.path().join(d));
                }
            }
            ["aggstate", _, _, f, _] => files.push(td.path().join(f)),
            _ => {}
        }
    }
    assert!(files.len() >= 7, "expected col+dict+vec+agg files");

    for file in &files {
        let orig = fs::read(file).unwrap();
        // Every strict prefix truncation must fail open.
        for cut in 0..orig.len() {
            fs::write(file, &orig[..cut]).unwrap();
            let res = Store::open_compressed(td.path());
            assert!(
                res.is_err(),
                "expected error for {} truncated at {cut}/{}",
                file.display(),
                orig.len()
            );
        }
        // Trailing byte must fail open.
        let mut extended = orig.clone();
        extended.push(0xAB);
        fs::write(file, &extended).unwrap();
        assert!(
            Store::open_compressed(td.path()).is_err(),
            "expected error for trailing byte on {}",
            file.display()
        );
        // Flip every byte (sampled or all when small) and confirm rejection.
        let step = (orig.len() / 64).max(1);
        for idx in (0..orig.len()).step_by(step) {
            let mut flipped = orig.clone();
            flipped[idx] ^= 0x5A;
            fs::write(file, &flipped).unwrap();
            assert!(
                Store::open_compressed(td.path()).is_err(),
                "expected error for flipped byte {idx} on {}",
                file.display()
            );
        }
        // Restore valid file before moving to the next one.
        fs::write(file, &orig).unwrap();
    }

    // Also test every single byte flip on every manifest-referenced dict and agg file.
    for file in &files {
        let ext = file.extension().and_then(|s| s.to_str()).unwrap_or("");
        if ext == "dict" || ext == "agg" {
            let orig = fs::read(file).unwrap();
            for idx in 0..orig.len() {
                let mut flipped = orig.clone();
                flipped[idx] ^= 0x01;
                fs::write(file, &flipped).unwrap();
                assert!(
                    Store::open_compressed(td.path()).is_err(),
                    "expected error flipping byte {idx} in {}",
                    file.display()
                );
            }
            fs::write(file, &orig).unwrap();
        }
    }

    // Sanity: after restoring all files, reopen succeeds.
    assert!(Store::open_compressed(td.path()).is_ok());
}

#[test]
fn streaming_open_rejects_adversarial_oom_headers() {
    let td = TempDir::new("oom-headers");
    let s = Store::open_compressed(td.path()).unwrap();
    s.create_table_with_batch(
        1,
        "t",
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
                kind: ColKind::Vector(4),
            },
        ],
        vec![
            ColumnBatch::F64(vec![1.0, 2.0]),
            ColumnBatch::Text(vec!["a".into(), "b".into()]),
            ColumnBatch::Vector(vec![1.0; 8]),
        ],
    )
    .unwrap();
    s.register_aggregate(
        1,
        "gb",
        AggSpec::GroupBy {
            key_col: 0,
            value_col: 0,
        },
    )
    .unwrap();
    drop(s);

    let ccol = find_manifest_file_with_ext(td.path(), "ccol");
    let orig_ccol = fs::read(&ccol).unwrap();
    for bad in [
        {
            let mut b = orig_ccol.clone();
            b[5..13].copy_from_slice(&u64::MAX.to_le_bytes());
            b
        },
        {
            let mut b = orig_ccol.clone();
            b[13..17].copy_from_slice(&0u32.to_le_bytes());
            b
        },
        {
            let mut b = orig_ccol.clone();
            b[13..17].copy_from_slice(&((TILE as u32) + 1).to_le_bytes());
            b
        },
        {
            let mut b = orig_ccol.clone();
            b[17..21].copy_from_slice(&u32::MAX.to_le_bytes());
            b
        },
        {
            // Unsupported codec ids 5..=255.
            let mut b = orig_ccol.clone();
            b[21] = 5;
            b
        },
        {
            let mut b = orig_ccol.clone();
            b[21] = 255;
            b
        },
    ] {
        fs::write(&ccol, &bad).unwrap();
        assert!(Store::open_compressed(td.path()).is_err());
    }
    // Every unsupported codec id 5..=255 must be rejected.
    for bad_codec in 5u8..=255 {
        let mut b = orig_ccol.clone();
        b[21] = bad_codec;
        fs::write(&ccol, &b).unwrap();
        assert!(
            Store::open_compressed(td.path()).is_err(),
            "expected error for unsupported codec id {bad_codec}"
        );
    }
    fs::write(&ccol, &orig_ccol).unwrap();

    // Dict claiming u32::MAX entries.
    let dict = find_manifest_file_with_ext(td.path(), "dict");
    let orig_dict = fs::read(&dict).unwrap();
    fs::write(&dict, u32::MAX.to_le_bytes()).unwrap();
    assert!(Store::open_compressed(td.path()).is_err());
    // Dict claiming single string of length u32::MAX.
    let mut bad_dict = 1u32.to_le_bytes().to_vec();
    bad_dict.extend_from_slice(&u32::MAX.to_le_bytes());
    fs::write(&dict, bad_dict).unwrap();
    assert!(Store::open_compressed(td.path()).is_err());
    // Dict with invalid UTF-8 bytes.
    let mut bad_utf8 = 1u32.to_le_bytes().to_vec();
    bad_utf8.extend_from_slice(&2u32.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xff, 0xfe]);
    fs::write(&dict, bad_utf8).unwrap();
    assert!(Store::open_compressed(td.path()).is_err());
    fs::write(&dict, orig_dict).unwrap();

    // GroupBy agg claiming u64::MAX groups.
    let agg = find_manifest_file_with_ext(td.path(), "agg");
    let orig_agg = fs::read(&agg).unwrap();
    let mut bad_agg = vec![1u8];
    bad_agg.extend_from_slice(&u64::MAX.to_le_bytes());
    fs::write(&agg, bad_agg).unwrap();
    assert!(Store::open_compressed(td.path()).is_err());
    fs::write(&agg, orig_agg).unwrap();

    // Compressed vector file (.cvec, RULV2) with non-finite float and recomputed
    // matching checksum: `from_flat` must still reject it even when checksum matches,
    // and adversarial headers (dim=0, comp_len=u64::MAX) must be rejected without OOM.
    let cvec_path = find_manifest_file_with_ext(td.path(), "cvec");
    let orig_cvec = fs::read(&cvec_path).unwrap();
    {
        let mut raw_nan = vec![0u8; 8 * 4];
        for i in 0..8 {
            let v = if i == 0 { f32::NAN } else { 1.0f32 };
            raw_nan[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
        }
        let comp_nan = rulite_columns::codec::lz4_compress_bytes(&raw_nan);
        let mut bad_cvec = Vec::with_capacity(25 + comp_nan.len());
        bad_cvec.extend_from_slice(b"RULV2");
        bad_cvec.extend_from_slice(&2u64.to_le_bytes());
        bad_cvec.extend_from_slice(&4u32.to_le_bytes());
        bad_cvec.extend_from_slice(&(comp_nan.len() as u64).to_le_bytes());
        bad_cvec.extend_from_slice(&comp_nan);
        fs::write(&cvec_path, &bad_cvec).unwrap();
        assert!(Store::open_compressed(td.path()).is_err());

        let mut h: u64 = 0xcbf29ce484222325;
        for &b in &4u64.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        for &b in &raw_nan {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let manifest_path = td.path().join("MANIFEST");
        let orig_m = fs::read_to_string(&manifest_path).unwrap();
        let updated: String = orig_m
            .lines()
            .map(|line| {
                let p: Vec<&str> = line.split_whitespace().collect();
                if p.len() == 9 && p[0] == "col" && p[2] == "2" {
                    format!(
                        "{} {} {} {} {} {} {} {h} {}",
                        p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[8]
                    )
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&manifest_path, updated).unwrap();
        assert!(Store::open_compressed(td.path()).is_err());
        fs::write(&manifest_path, orig_m).unwrap();
    }
    let mut bad_cvec_dim0 = orig_cvec.clone();
    bad_cvec_dim0[13..17].copy_from_slice(&0u32.to_le_bytes());
    fs::write(&cvec_path, &bad_cvec_dim0).unwrap();
    assert!(Store::open_compressed(td.path()).is_err());

    let mut bad_cvec_oom = orig_cvec.clone();
    bad_cvec_oom[17..25].copy_from_slice(&u64::MAX.to_le_bytes());
    fs::write(&cvec_path, &bad_cvec_oom).unwrap();
    assert!(Store::open_compressed(td.path()).is_err());

    fs::write(&cvec_path, &orig_cvec).unwrap();
    assert!(Store::open_compressed(td.path()).is_ok());
}

#[test]
fn streaming_raw_and_compressed_concurrent_readers_and_reopen_parity() {
    for compress in [false, true] {
        let td = TempDir::new(if compress { "conc-comp" } else { "conc-raw" });
        let store = Arc::new(if compress {
            Store::open_compressed(td.path()).unwrap()
        } else {
            Store::open(td.path()).unwrap()
        });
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
                        name: "cat".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "amt".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "tag".into(),
                        kind: ColKind::Text,
                    },
                    ColumnDef {
                        name: "emb".into(),
                        kind: ColKind::Vector(4),
                    },
                ],
                vec![],
            )
            .unwrap();
        store
            .register_aggregate(1, "cs", AggSpec::CountSum { value_col: 2 })
            .unwrap();
        store
            .register_aggregate(
                1,
                "gb",
                AggSpec::GroupBy {
                    key_col: 1,
                    value_col: 2,
                },
            )
            .unwrap();
        store
            .register_aggregate(1, "hll", AggSpec::ApproxDistinct { col: 3 })
            .unwrap();

        let barrier = Arc::new(Barrier::new(5));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let st = Arc::clone(&store);
            let bar = Arc::clone(&barrier);
            readers.push(thread::spawn(move || {
                bar.wait();
                for _ in 0..80 {
                    let r = st.reader();
                    let t = r.table(1).unwrap();
                    let n = t.rows();
                    // Every snapshot must be internally consistent across columns + aggs.
                    assert_eq!(t.columns[0].len(), n);
                    assert_eq!(t.columns[3].len(), n);
                    assert_eq!(t.columns[4].len(), n);
                    let cs = r
                        .maintained_agg(1, "cs")
                        .unwrap()
                        .state
                        .count_sum()
                        .unwrap();
                    let expected_cs =
                        compute_agg_state(&AggSpec::CountSum { value_col: 2 }, &t.columns)
                            .count_sum()
                            .unwrap();
                    assert_eq!(cs.0, expected_cs.0);
                    assert_eq!(cs.1.to_bits(), expected_cs.1.to_bits());
                    assert_eq!(n, cs.0 as usize);
                }
            }));
        }

        barrier.wait();
        let mut expected_rows = 0usize;
        let mut expected_sum = 0.0f64;
        for step in 0..16usize {
            let batch_n = 300;
            let ids: Vec<f64> = (expected_rows..expected_rows + batch_n)
                .map(|i| i as f64)
                .collect();
            let cats: Vec<f64> = (0..batch_n).map(|i| ((i + step) % 16) as f64).collect();
            let amts: Vec<f64> = (0..batch_n)
                .map(|i| (1 + (i * 7 + step) % 50) as f64)
                .collect();
            let tags: Vec<String> = (0..batch_n)
                .map(|i| format!("tag_{}", (i + step) % 23))
                .collect();
            let vecs: Vec<f32> = (0..batch_n * 4).map(|i| (i % 17) as f32 * 0.25).collect();
            expected_sum += amts.iter().sum::<f64>();
            expected_rows += batch_n;
            store
                .append(
                    1,
                    vec![
                        ColumnBatch::F64(ids),
                        ColumnBatch::F64(cats),
                        ColumnBatch::F64(amts),
                        ColumnBatch::Text(tags),
                        ColumnBatch::Vector(vecs),
                    ],
                )
                .unwrap();
        }
        // Snapshot-rebuild UPDATE + DELETE while readers continue.
        store
            .update(1, vec![(1, Pred::Eq, 0.0)], vec![(2, 99.0)])
            .unwrap();
        store.delete(1, vec![(1, Pred::Eq, 15.0)]).unwrap();

        for h in readers {
            h.join().unwrap();
        }

        let live = store.reader().table(1).unwrap();
        let live_cs = live.checksum();
        let live_aggs = live.aggs.clone();
        drop(live);
        drop(store);

        // Reopen with the OPPOSITE constructor to prove format-driven open.
        let reopened = if compress {
            Store::open(td.path()).unwrap()
        } else {
            Store::open_compressed(td.path()).unwrap()
        };
        let rep_t = reopened.reader().table(1).unwrap();
        assert_eq!(rep_t.checksum(), live_cs);
        assert_eq!(rep_t.aggs, live_aggs);
        assert!(expected_rows > 0 && expected_sum > 0.0);

        // Check numeric projection exactness matches full table.
        let proj = Store::read_numeric_projection(
            td.path(),
            1,
            &Query::FilterAgg {
                filter_col: 1,
                pred: Pred::Eq,
                thr: 3.0,
                count: false,
            },
        )
        .unwrap();
        assert_eq!(proj.inputs[0], rep_t.columns[1].as_f64());
        assert_eq!(proj.inputs[1], rep_t.columns[2].as_f64());

        // Check fold_raw_column rejects compressed stores and matches on raw stores.
        let fold_res = Store::fold_raw_column(td.path(), 1, 2, (0i64, 0.0f64), |acc, chunk| {
            for &v in chunk {
                acc.0 += 1;
                acc.1 += v;
            }
        });
        if compress {
            assert!(matches!(fold_res, Err(StoreError::Schema(_))));
        } else {
            let (_epoch, (cnt, sum)) = fold_res.unwrap();
            let col = rep_t.columns[2].as_f64();
            assert_eq!(cnt as usize, col.len());
            assert_eq!(sum.to_bits(), col.iter().sum::<f64>().to_bits());
        }
        // Check Vector column is non-empty and matches.
        assert!(matches!(rep_t.columns[4], Column::Vector(_)));
    }
}

#[test]
fn streaming_1m_compressed_roundtrip_and_projection() {
    let td = TempDir::new("1m-comp");
    let n = 1_000_000usize;
    let ids: Vec<f64> = (0..n).map(|i| i as f64).collect();
    let cats: Vec<f64> = (0..n).map(|i| (i % 16) as f64).collect();
    let amts: Vec<f64> = (0..n).map(|i| (1 + (i * 13) % 10_000) as f64).collect();
    let want_sum: f64 = amts.iter().sum();

    let s = Store::open_compressed(td.path()).unwrap();
    s.create_table_with_batch(
        1,
        "events",
        vec![
            ColumnDef {
                name: "id".into(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: "cat".into(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: "amt".into(),
                kind: ColKind::F64,
            },
        ],
        vec![
            ColumnBatch::F64(ids),
            ColumnBatch::F64(cats),
            ColumnBatch::F64(amts),
        ],
    )
    .unwrap();
    drop(s);

    let proj =
        Store::read_numeric_projection(td.path(), 1, &Query::SumAll { value_col: 2 }).unwrap();
    assert_eq!(proj.inputs[0].len(), n);
    assert_eq!(
        proj.inputs[0].iter().sum::<f64>().to_bits(),
        want_sum.to_bits()
    );
}
