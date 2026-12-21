//! Super-fast (<10 ms) exactness & failure-safety tests for `Store::open_mmap`
//! (#111 Slices 2–3: zero-copy `.col` f64 + demand-paged `.vec` + mixed compressed).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_store::{ColKind, ColumnBatch, ColumnDef, MmapColumn, Store};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rulite_mmap_store_{tag}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn mmap_col_text_and_vec_match_materialized_bit_for_bit() {
    let dir = tmp_dir("parity");
    let store = Store::open(&dir).unwrap();
    let dim = 16usize;
    let n = 256usize;
    store
        .create_table(
            1,
            "items",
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
                    kind: ColKind::Vector(dim as u32),
                },
            ],
            vec![],
        )
        .unwrap();

    let ids: Vec<f64> = (0..n).map(|i| i as f64 + 0.25).collect();
    let labels: Vec<String> = (0..n).map(|i| format!("lbl_{}", i % 13)).collect();
    let flat_vecs: Vec<f32> = (0..n * dim)
        .map(|i| ((i % 97) as f32 - 48.0) / 64.0)
        .collect();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ids),
                ColumnBatch::Text(labels),
                ColumnBatch::Vector(flat_vecs),
            ],
        )
        .unwrap();
    let expected_epoch = store.epoch();
    drop(store);

    let mat = Store::open(&dir).unwrap();
    let mat_r = mat.reader();
    let mat_t = mat_r.table(1).unwrap();

    let mmap = Store::open_mmap(&dir).unwrap();
    assert_eq!(mmap.epoch(), expected_epoch);
    assert_eq!(mmap.table_ids(), vec![1]);
    mmap.verify_checksums().unwrap();

    let mt = mmap.table(1).unwrap();
    assert_eq!(mt.rows(), n);

    // f64 bit-exact parity
    let mat_ids = mat_t.columns[0].as_f64();
    let mmap_ids = mt.columns[0].as_f64();
    assert_eq!(mat_ids.len(), mmap_ids.len());
    for (a, b) in mat_ids.iter().zip(mmap_ids.iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }
    #[cfg(all(not(target_arch = "wasm32"), target_endian = "little"))]
    if let MmapColumn::F64(c) = &mt.columns[0] {
        assert!(c.is_mapped(), "raw .col must use OS mmap on native LE");
    }

    // text dictionary + codes parity
    let mat_codes = mat_t.columns[1].as_f64();
    let mmap_codes = mt.columns[1].as_f64();
    assert_eq!(mat_codes, mmap_codes);
    if let MmapColumn::Text { dict, .. } = &mt.columns[1] {
        assert_eq!(dict.len(), 13);
    } else {
        panic!("expected text column");
    }

    // vector row-on-demand + chunk parity (bit-exact f32)
    let mat_v = mat_t.columns[2].as_vector().unwrap();
    let mmap_v = mt.columns[2].as_vector().unwrap();
    assert_eq!(mmap_v.len(), n);
    assert_eq!(mmap_v.dim(), dim);
    #[cfg(not(target_arch = "wasm32"))]
    assert!(mmap_v.is_mapped(), "raw .vec must use OS mmap on native");

    let mut row_buf = vec![0.0f32; dim];
    for r in 0..n {
        mmap_v.read_row_into(r, &mut row_buf);
        for (a, b) in mat_v.row(r).iter().zip(row_buf.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }
    assert_eq!(&mmap_v.to_vector_column().unwrap(), mat_v);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mmap_rejects_truncated_corrupt_and_bad_magic_files() {
    let dir = tmp_dir("corrupt");
    let store = Store::open(&dir).unwrap();
    store
        .create_table(
            1,
            "t",
            vec![
                ColumnDef {
                    name: "x".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "v".into(),
                    kind: ColKind::Vector(4),
                },
            ],
            vec![],
        )
        .unwrap();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(vec![1.0, 2.0, 3.0]),
                ColumnBatch::Vector(vec![0.5f32; 12]),
            ],
        )
        .unwrap();
    drop(store);

    // 1. Flipping a payload byte in `.vec` passes O(1) header open, caught by verify_checksums().
    let vec_path = dir.join("t1_c1_e2.vec");
    let orig_vec = std::fs::read(&vec_path).unwrap();
    let mut flipped = orig_vec.clone();
    flipped[20] ^= 0xFF;
    std::fs::write(&vec_path, &flipped).unwrap();
    let snap = Store::open_mmap(&dir).unwrap();
    assert!(
        snap.verify_checksums().is_err(),
        "corrupted payload byte must fail verify_checksums"
    );
    drop(snap);

    // 2. Bad magic in `.vec` rejected immediately at open.
    let mut bad_magic = orig_vec.clone();
    bad_magic[0] = b'X';
    std::fs::write(&vec_path, &bad_magic).unwrap();
    assert!(Store::open_mmap(&dir).is_err(), "bad magic must fail open");

    // 3. Truncated `.vec` rejected immediately at open.
    std::fs::write(&vec_path, &orig_vec[..orig_vec.len() - 4]).unwrap();
    assert!(
        Store::open_mmap(&dir).is_err(),
        "truncated .vec must fail open"
    );
    std::fs::write(&vec_path, &orig_vec).unwrap();

    // 4. Truncated `.col` rejected immediately at open.
    let col_path = dir.join("t1_c0_e2.col");
    let orig_col = std::fs::read(&col_path).unwrap();
    std::fs::write(&col_path, &orig_col[..orig_col.len() - 8]).unwrap();
    assert!(
        Store::open_mmap(&dir).is_err(),
        "truncated .col must fail open"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mmap_opens_compressed_store_transparently_with_bit_exact_values() {
    let dir = tmp_dir("compressed");
    let store = Store::open_compressed(&dir).unwrap();
    store
        .create_table(
            1,
            "c",
            vec![
                ColumnDef {
                    name: "a".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "v".into(),
                    kind: ColKind::Vector(8),
                },
            ],
            vec![],
        )
        .unwrap();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64((0..128).map(|i| i as f64 * 3.0).collect()),
                ColumnBatch::Vector((0..128 * 8).map(|i| (i % 19) as f32 * 0.1).collect()),
            ],
        )
        .unwrap();
    drop(store);

    let mat = Store::open_compressed(&dir).unwrap();
    let mmap = Store::open_mmap(&dir).unwrap();
    mmap.verify_checksums().unwrap();
    assert_eq!(
        mmap.table(1).unwrap().columns[0].as_f64(),
        mat.reader().table(1).unwrap().columns[0].as_f64()
    );
    assert_eq!(
        &mmap.table(1).unwrap().columns[1]
            .as_vector()
            .unwrap()
            .to_vector_column()
            .unwrap(),
        mat.reader().table(1).unwrap().columns[1]
            .as_vector()
            .unwrap()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
