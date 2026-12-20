//! F2 store tests: vector columns persist through the Phase-4
//! manifest (v4) with exact round-trip, dimension mismatches are
//! hard errors at every load/append path, and NearestK over a
//! reopened snapshot returns the in-RAM results bit-for-bit.

use rulite_columns::{gen_embeddings, EMBED_SEED};
use rulite_index::{nearest_k, NearestK, VectorMetric as Metric};
use rulite_store::{ColKind, Column, ColumnBatch, ColumnDef, Store};

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-store-vec-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn defs() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            name: "id".into(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: "emb".into(),
            kind: ColKind::Vector(128),
        },
    ]
}

#[test]
fn vector_roundtrip_exact_and_searchable_after_reopen() {
    let dir = tmpdir("roundtrip");
    let col = gen_embeddings(2_000, 128, EMBED_SEED);
    let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let frame = NearestK {
        vector_col: 1,
        query: query.clone(),
        k: 10,
        metric: Metric::L2Squared,
        filter: None,
    };
    let want = nearest_k(&col, &frame).unwrap();
    {
        let store = Store::open(&dir).unwrap();
        store.create_table(1, "docs", defs(), vec![]).unwrap();
        let ids: Vec<f64> = (0..2_000).map(|i| i as f64).collect();
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(ids),
                    ColumnBatch::Vector(col.as_slice().to_vec()),
                ],
            )
            .unwrap();
        assert_eq!(store.epoch(), 2);
    }
    let store = Store::open(&dir).unwrap();
    let reader = store.reader();
    let t = reader.table(1).unwrap();
    assert_eq!(t.rows(), 2_000);
    assert_eq!(t.defs[1].kind, ColKind::Vector(128));
    let vc = t.columns[1]
        .as_vector()
        .expect("vector column survives reopen");
    assert_eq!(vc, &col, "round-trip must be bit-exact (f32 bits)");
    assert_eq!(
        nearest_k(vc, &frame).unwrap(),
        want,
        "search over reopened snapshot == in-RAM search"
    );
    // a second append after reopen lands and stays searchable
    let more = gen_embeddings(500, 128, EMBED_SEED ^ 0xA99E);
    let ids: Vec<f64> = (2_000..2_500).map(|i| i as f64).collect();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ids),
                ColumnBatch::Vector(more.as_slice().to_vec()),
            ],
        )
        .unwrap();
    let t2 = store.reader().table(1).unwrap();
    assert_eq!(t2.rows(), 2_500);
    let vc2 = t2.columns[1].as_vector().unwrap();
    let mut expect = col.clone();
    expect.extend(&more).unwrap();
    assert_eq!(vc2, &expect);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn vector_dim_mismatch_is_a_hard_error_everywhere() {
    let dir = tmpdir("dimmismatch");
    let store = Store::open(&dir).unwrap();
    store.create_table(1, "docs", defs(), vec![]).unwrap();
    // flat batch not a multiple of dim
    let bad = store.append(
        1,
        vec![
            ColumnBatch::F64(vec![1.0]),
            ColumnBatch::Vector(vec![0.0; 100]),
        ],
    );
    assert!(
        bad.is_err(),
        "100 components into a dim-128 column must error"
    );
    // batch kind mismatch
    let bad2 = store.append(
        1,
        vec![ColumnBatch::F64(vec![1.0]), ColumnBatch::F64(vec![1.0])],
    );
    assert!(bad2.is_err());
    // row counts disagree across columns
    let bad3 = store.append(
        1,
        vec![
            ColumnBatch::F64(vec![1.0, 2.0]),
            ColumnBatch::Vector(vec![0.0; 128]),
        ],
    );
    assert!(bad3.is_err());
    // nothing was committed by the failed appends
    assert_eq!(store.reader().table(1).unwrap().rows(), 0);
    // non-finite components are rejected through the store too
    let mut v = vec![0.0f32; 128];
    v[5] = f32::INFINITY;
    let bad4 = store.append(1, vec![ColumnBatch::F64(vec![1.0]), ColumnBatch::Vector(v)]);
    assert!(bad4.is_err());
    assert_eq!(store.reader().table(1).unwrap().rows(), 0);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn vector_delete_rebuild_keeps_rows_aligned() {
    let dir = tmpdir("delete");
    let store = Store::open(&dir).unwrap();
    store.create_table(1, "docs", defs(), vec![]).unwrap();
    let col = gen_embeddings(100, 128, EMBED_SEED);
    let ids: Vec<f64> = (0..100).map(|i| i as f64).collect();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ids),
                ColumnBatch::Vector(col.as_slice().to_vec()),
            ],
        )
        .unwrap();
    // DELETE id >= 90 via snapshot rebuild: vectors must follow rows
    store
        .delete(1, vec![(0, rulite_frames::Pred::Ge, 90.0)])
        .unwrap();
    let t = store.reader().table(1).unwrap();
    assert_eq!(t.rows(), 90);
    let vc = t.columns[1].as_vector().unwrap();
    for r in 0..90 {
        assert_eq!(
            vc.row(r),
            col.row(r),
            "row {r} vector must travel with its id"
        );
    }
    if let Column::F64(ids) = &t.columns[0] {
        assert_eq!(ids.len(), 90);
        assert_eq!(ids[89], 89.0);
    } else {
        panic!("id column must stay f64");
    }
    // reopen: the rebuilt snapshot persists exactly
    drop(store);
    let store = Store::open(&dir).unwrap();
    let t = store.reader().table(1).unwrap();
    assert_eq!(t.columns[1].as_vector().unwrap().len(), 90);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn vector_file_matches_v1_bytes_and_rejects_bad_inputs() {
    let dir = tmpdir("rulv1");
    let store = Store::open(&dir).unwrap();
    store
        .create_table(
            1,
            "vectors",
            vec![ColumnDef {
                name: "v".into(),
                kind: ColKind::Vector(3),
            }],
            vec![],
        )
        .unwrap();
    let values = [
        0f32,
        -0.,
        f32::from_bits(1),
        -1.5,
        f32::MAX,
        f32::MIN_POSITIVE,
    ];
    store
        .append(1, vec![ColumnBatch::Vector(values.to_vec())])
        .unwrap();
    let path = dir.join("t1_c0_e2.vec");
    let mut legacy = b"RULV1".to_vec();
    legacy.extend(2_u64.to_le_bytes());
    legacy.extend(3_u32.to_le_bytes());
    for v in values {
        legacy.extend(v.to_le_bytes());
    }
    assert_eq!(std::fs::read(&path).unwrap(), legacy);
    let mut bad = vec![legacy[..16].to_vec(), legacy[..legacy.len() - 1].to_vec()];
    let mut trailing = legacy.clone();
    trailing.push(0);
    bad.push(trailing);
    for (offset, value) in [(0, 0), (5, 255), (13, 0), (17, 1)] {
        let mut b = legacy.clone();
        b[offset] = value;
        bad.push(b);
    }
    let mut non_finite = legacy.clone();
    non_finite[17..21].copy_from_slice(&f32::NAN.to_le_bytes());
    bad.push(non_finite);
    for b in bad {
        std::fs::write(&path, b).unwrap();
        assert!(matches!(
            Store::open(&dir),
            Err(rulite_store::StoreError::Corrupt(_))
        ));
    }
    std::fs::write(&path, legacy).unwrap();
    let t = Store::open(&dir).unwrap().reader().table(1).unwrap();
    let actual = t.columns[0].as_vector().unwrap().as_slice();
    assert!(actual
        .iter()
        .zip(values)
        .all(|(a, b)| a.to_bits() == b.to_bits()));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn vector_cvec_v2_matches_bytes_and_rejects_bad_inputs() {
    let dir = tmpdir("rulv2");
    let store = Store::open_compressed(&dir).unwrap();
    store
        .create_table(
            1,
            "vectors",
            vec![ColumnDef {
                name: "v".into(),
                kind: ColKind::Vector(3),
            }],
            vec![],
        )
        .unwrap();
    let values = [
        0f32,
        -0.,
        f32::from_bits(1),
        -1.5,
        f32::MAX,
        f32::MIN_POSITIVE,
    ];
    store
        .append(1, vec![ColumnBatch::Vector(values.to_vec())])
        .unwrap();
    let path = dir.join("t1_c0_e2.cvec");
    let on_disk = std::fs::read(&path).unwrap();
    assert_eq!(&on_disk[..5], b"RULV2");
    assert_eq!(u64::from_le_bytes(on_disk[5..13].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(on_disk[13..17].try_into().unwrap()), 3);

    // Truncation, trailing byte, header corruption, and payload flip must all fail.
    let mut bad = vec![
        on_disk[..24].to_vec(),
        on_disk[..on_disk.len() - 1].to_vec(),
    ];
    let mut trailing = on_disk.clone();
    trailing.push(0);
    bad.push(trailing);
    for (offset, value) in [
        (0, 0),
        (5, 255),
        (13, 0),
        (17, 255),
        (25, on_disk[25] ^ 0xFF),
    ] {
        let mut b = on_disk.clone();
        b[offset] = value;
        bad.push(b);
    }
    for b in bad {
        std::fs::write(&path, b).unwrap();
        assert!(matches!(
            Store::open(&dir),
            Err(rulite_store::StoreError::Corrupt(_))
        ));
    }
    std::fs::write(&path, &on_disk).unwrap();
    let t = Store::open(&dir).unwrap().reader().table(1).unwrap();
    let actual = t.columns[0].as_vector().unwrap().as_slice();
    assert!(actual
        .iter()
        .zip(values)
        .all(|(a, b)| a.to_bits() == b.to_bits()));
    std::fs::remove_dir_all(dir).unwrap();
}
