//! Independent adversarial red-team test suite for `Collection::insert_batch`.
//!
//! Verifies atomicity on mid-batch errors, edge shapes (`len == 0`, `len == 1`),
//! dict-schema rejection, deleted-id re-insertion, mixed batch+single+upsert+delete
//! sequences, high-bit `u64` ids, and bit-exact search/ANN parity vs row-by-row `insert`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rulite_columns::VectorError;
use rulite_vec::{
    DictMetaKind, DictMetaSpec, Hit, HnswConfig, MetaFilter, Metric, Predicate, VecError, VecStore,
};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_f32(&mut self) -> f32 {
        let u = (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32;
        u * 2.0 - 1.0
    }
}

struct TempDir(PathBuf);

static SEQ: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rulite-redteam-vec-{tag}-{pid}-{ns}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_hits_bit_eq(got: &[Hit], want: &[Hit], ctx: &str) {
    assert_eq!(got.len(), want.len(), "hit count mismatch ({ctx})");
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.id, w.id, "id mismatch at rank {i} ({ctx})");
        assert_eq!(
            g.distance.to_bits(),
            w.distance.to_bits(),
            "distance bits mismatch at rank {i} ({ctx}): got={} want={}",
            g.distance,
            w.distance
        );
    }
}

fn assert_state_unchanged(
    col: &rulite_vec::Collection,
    want_len: usize,
    want_staged: usize,
    want_staged_del: usize,
    ctx: &str,
) {
    assert_eq!(col.len(), want_len, "len mutated on error ({ctx})");
    assert_eq!(
        col.staged_len(),
        want_staged,
        "staged_len mutated on error ({ctx})"
    );
    assert_eq!(
        col.staged_deletes_len(),
        want_staged_del,
        "staged_deletes_len mutated on error ({ctx})"
    );
}

#[test]
fn redteam_insert_batch_empty_single_and_dict_schema_rejection() {
    let dir = TempDir::new("empty-single");
    let mut store = VecStore::open(&dir.0).unwrap();

    // 0 metadata columns.
    let col0 = store
        .create_collection("no_meta", 4, Metric::L2Squared, &[])
        .unwrap();
    col0.insert_batch(&[], &[], &[]).unwrap();
    assert_state_unchanged(&col0, 0, 0, 0, "empty 0-meta");
    // Validation must still fail when ids is empty!
    assert!(matches!(
        col0.insert_batch(&[], &[1.0], &[]),
        Err(VecError::Vector(VectorError::DimMismatch { .. }))
    ));
    assert!(matches!(
        col0.insert_batch(&[], &[], &[&[]]),
        Err(VecError::Schema(_))
    ));
    // Single-item batch.
    col0.insert_batch(&[42], &[1.0, 2.0, 3.0, 4.0], &[])
        .unwrap();
    assert_state_unchanged(&col0, 0, 1, 0, "single 0-meta");
    col0.flush().unwrap();
    assert_eq!(col0.len(), 1);
    let hits = col0.search(&[1.0, 2.0, 3.0, 4.0], 5, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, 42);
    assert_eq!(hits[0].distance.to_bits(), 0.0f64.to_bits());

    // 2 metadata columns.
    let col2 = store
        .create_collection("two_meta", 4, Metric::Cosine, &["a", "b"])
        .unwrap();
    col2.insert_batch(&[], &[], &[&[], &[]]).unwrap();
    assert!(matches!(
        col2.insert_batch(&[], &[], &[&[1.0], &[]]),
        Err(VecError::Schema(_))
    ));
    assert!(matches!(
        col2.insert_batch(&[], &[], &[&[]]),
        Err(VecError::Schema(_))
    ));
    col2.insert_batch(&[7], &[1.0, 0.0, 0.0, 0.0], &[&[10.0], &[20.0]])
        .unwrap();
    col2.flush().unwrap();
    let hits2 = col2.search(&[1.0, 0.0, 0.0, 0.0], 5, None).unwrap();
    assert_eq!(hits2[0].id, 7);

    // Dict/tag collection must reject insert_batch with VecError::Schema.
    let dict_col = store
        .create_collection_with_dict(
            "with_dict",
            4,
            Metric::L2Squared,
            &["score"],
            &[DictMetaSpec {
                name: "org".to_string(),
                kind: DictMetaKind::String,
            }],
        )
        .unwrap();
    assert!(matches!(
        dict_col.insert_batch(&[1], &[0.0; 4], &[&[1.0]]),
        Err(VecError::Schema(_))
    ));
    assert!(matches!(
        dict_col.insert_batch(&[], &[], &[&[]]),
        Err(VecError::Schema(_))
    ));
    assert_state_unchanged(&dict_col, 0, 0, 0, "dict schema reject");
}

#[test]
fn redteam_insert_batch_atomicity_on_every_mid_batch_error() {
    let dir = TempDir::new("atomicity");
    let mut store = VecStore::open(&dir.0).unwrap();
    let col = store
        .create_collection("atomic", 4, Metric::L2Squared, &["m0", "m1"])
        .unwrap();

    // Commit base rows {10, 11}.
    col.insert(10, &[1.0, 0.0, 0.0, 0.0], &[1.0, 100.0])
        .unwrap();
    col.insert(11, &[0.0, 1.0, 0.0, 0.0], &[2.0, 200.0])
        .unwrap();
    col.flush().unwrap();

    // Commit delta row {12}.
    col.insert(12, &[0.0, 0.0, 1.0, 0.0], &[3.0, 300.0])
        .unwrap();
    col.flush().unwrap();

    // Stage live row {13} and staged delete of {11}.
    col.insert(13, &[0.0, 0.0, 0.0, 1.0], &[4.0, 400.0])
        .unwrap();
    assert!(col.delete(11).unwrap());
    assert_state_unchanged(&col, 3, 1, 1, "baseline setup");

    // 1. Mid-batch NaN / +inf / -inf in flat_vectors -> exact flat index, zero mutation.
    for (label, bad_val) in [
        ("nan", f32::NAN),
        ("pos_inf", f32::INFINITY),
        ("neg_inf", f32::NEG_INFINITY),
    ] {
        let ids = [100u64, 101, 102];
        let mut vecs = vec![0.5f32; 12];
        vecs[7] = bad_val; // row 1, dim 3 -> flat index 7
        let err = col.insert_batch(&ids, &vecs, &[&[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0]]);
        assert!(
            matches!(
                err,
                Err(VecError::Vector(VectorError::NonFinite { index: 7 }))
            ),
            "expected NonFinite{{index:7}} for {label}, got {err:?}"
        );
        assert_state_unchanged(&col, 3, 1, 1, label);
    }

    // 2. Mid-batch non-finite metadata values in meta_cols[1].
    for (label, bad_meta) in [
        ("meta_nan", f64::NAN),
        ("meta_pos_inf", f64::INFINITY),
        ("meta_neg_inf", f64::NEG_INFINITY),
    ] {
        let err = col.insert_batch(
            &[100, 101, 102],
            &[0.5; 12],
            &[&[1.0, 2.0, 3.0], &[4.0, bad_meta, 6.0]],
        );
        assert!(
            matches!(err, Err(VecError::Schema(_))),
            "expected Schema error for {label}, got {err:?}"
        );
        assert_state_unchanged(&col, 3, 1, 1, label);
    }

    // 3. Dim mismatch (short by 1, long by 1, missing entire row).
    for (label, bad_len) in [("short_1", 11usize), ("long_1", 13), ("missing_row", 8)] {
        let vecs = vec![0.1f32; bad_len];
        let err = col.insert_batch(
            &[100, 101, 102],
            &vecs,
            &[&[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0]],
        );
        assert!(
            matches!(err, Err(VecError::Vector(VectorError::DimMismatch { .. }))),
            "expected DimMismatch for {label}, got {err:?}"
        );
        assert_state_unchanged(&col, 3, 1, 1, label);
    }

    // 4. Meta column count and length mismatches.
    assert!(matches!(
        col.insert_batch(&[100, 101], &[0.1; 8], &[&[1.0, 2.0]]),
        Err(VecError::Schema(_))
    ));
    assert!(matches!(
        col.insert_batch(
            &[100, 101],
            &[0.1; 8],
            &[&[1.0, 2.0], &[3.0, 4.0], &[5.0, 6.0]]
        ),
        Err(VecError::Schema(_))
    ));
    assert!(matches!(
        col.insert_batch(&[100, 101], &[0.1; 8], &[&[1.0, 2.0], &[3.0]]),
        Err(VecError::Schema(_))
    ));
    assert_state_unchanged(&col, 3, 1, 1, "meta shape mismatch");

    // 5. Intra-batch duplicate id.
    let err = col.insert_batch(
        &[200, 201, 202, 201],
        &[0.2; 16],
        &[&[1.0, 2.0, 3.0, 4.0], &[5.0, 6.0, 7.0, 8.0]],
    );
    assert!(
        matches!(err, Err(VecError::DuplicateId(201))),
        "expected DuplicateId(201), got {err:?}"
    );
    assert_state_unchanged(&col, 3, 1, 1, "intra-batch dup");

    // 6. Duplicate vs committed base (10), committed delta (12), and staged live (13).
    for dup_id in [10u64, 12, 13] {
        let err = col.insert_batch(
            &[300, dup_id, 302],
            &[0.3; 12],
            &[&[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0]],
        );
        assert!(
            matches!(err, Err(VecError::DuplicateId(id)) if id == dup_id),
            "expected DuplicateId({dup_id}), got {err:?}"
        );
        assert_state_unchanged(&col, 3, 1, 1, &format!("dup vs {dup_id}"));
    }

    // 6b. Verify staged_pos rollback after mid-batch duplicate error AND that
    //     staged_deletes wasn't mutated before uniqueness check passed.
    assert!(matches!(
        col.insert_batch(
            &[502, 11, 504, 502],
            &[0.25; 16],
            &[&[1.0, 2.0, 3.0, 4.0], &[5.0, 6.0, 7.0, 8.0]],
        ),
        Err(VecError::DuplicateId(502))
    ));
    assert_state_unchanged(
        &col,
        3,
        1,
        1,
        "rollback after intra-batch dup with deleted id 11",
    );
    // All non-duplicate ids from the failed batch (300, 302, 502, 504) must still be free!
    col.insert_batch(
        &[300, 302, 502, 504],
        &[0.25; 16],
        &[&[1.0, 2.0, 3.0, 4.0], &[5.0, 6.0, 7.0, 8.0]],
    )
    .unwrap();
    assert_state_unchanged(&col, 3, 5, 1, "non-dup ids usable after rollback");
    // And deleted id 11 must STILL be deleted until explicitly re-inserted.
    assert!(
        !col.delete(11).unwrap(),
        "id 11 should still be staged-deleted"
    );

    // 7. Re-inserting staged-deleted id {11} IS allowed (once); twice in same batch fails atomically.
    assert!(matches!(
        col.insert_batch(&[11, 11], &[0.4; 8], &[&[1.0, 2.0], &[3.0, 4.0]]),
        Err(VecError::DuplicateId(11))
    ));
    assert_state_unchanged(&col, 3, 5, 1, "reinsert deleted twice");

    col.insert_batch(&[11, 400], &[0.4; 8], &[&[9.0, 10.0], &[11.0, 12.0]])
        .unwrap();
    col.flush().unwrap();

    // Delete {10} -> flush tombstone -> re-insert {10} via insert_batch.
    assert!(col.delete(10).unwrap());
    col.flush().unwrap();
    col.insert_batch(&[10], &[2.0, 0.0, 0.0, 0.0], &[&[55.0], &[66.0]])
        .unwrap();
    col.flush().unwrap();

    assert_eq!(col.len(), 9); // {10, 11, 12, 13, 300, 302, 400, 502, 504}
    let filter = [MetaFilter {
        column: "m0".into(),
        pred: Predicate::Eq,
        threshold: 55.0,
    }];
    let hits = col.search(&[2.0, 0.0, 0.0, 0.0], 5, Some(&filter)).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, 10);
    assert_eq!(hits[0].distance.to_bits(), 0.0f64.to_bits());
}

#[test]
fn redteam_insert_batch_exact_search_and_ann_parity_vs_row_by_row() {
    let dir_batch = TempDir::new("parity-batch");
    let dir_row = TempDir::new("parity-row");
    let mut store_b = VecStore::open(&dir_batch.0).unwrap();
    let mut store_r = VecStore::open(&dir_row.0).unwrap();

    let dim = 16usize;
    let mut rng = Rng(0xBADC_0FFE_EE12_3456u64);
    let n = 1_500usize;

    let mut ids = Vec::with_capacity(n);
    let mut flat = Vec::with_capacity(n * dim);
    let mut m0 = Vec::with_capacity(n);
    let mut m1 = Vec::with_capacity(n);

    // Include high-bit u64 ids to catch any id_hi / id_lo split drift.
    let special_ids = [
        0u64,
        1,
        (1u64 << 53),
        (1u64 << 53) + 1,
        u64::MAX - 1,
        u64::MAX,
    ];
    for i in 0..n {
        let id = if i < special_ids.len() {
            special_ids[i]
        } else {
            10_000 + i as u64
        };
        ids.push(id);
        for _ in 0..dim {
            flat.push(rng.next_f32());
        }
        m0.push((i % 10) as f64);
        m1.push((i as f64) * 0.25);
    }

    let query: Vec<f32> = (0..dim).map(|_| rng.next_f32()).collect();
    let preds = [MetaFilter {
        column: "bucket".into(),
        pred: Predicate::Ge,
        threshold: 7.0,
    }];

    for metric in [Metric::L2Squared, Metric::Cosine] {
        let tag = match metric {
            Metric::L2Squared => "l2",
            Metric::Cosine => "cos",
        };
        let cb = store_b
            .create_collection(tag, dim, metric, &["bucket", "score"])
            .unwrap();
        let cr = store_r
            .create_collection(tag, dim, metric, &["bucket", "score"])
            .unwrap();

        // Mix single inserts, large batch, delete, upsert, another batch, flush, compact.
        for i in 0..25 {
            cr.insert(ids[i], &flat[i * dim..(i + 1) * dim], &[m0[i], m1[i]])
                .unwrap();
            cb.insert(ids[i], &flat[i * dim..(i + 1) * dim], &[m0[i], m1[i]])
                .unwrap();
        }
        for i in 25..1_000 {
            cr.insert(ids[i], &flat[i * dim..(i + 1) * dim], &[m0[i], m1[i]])
                .unwrap();
        }
        cb.insert_batch(
            &ids[25..1_000],
            &flat[25 * dim..1_000 * dim],
            &[&m0[25..1_000], &m1[25..1_000]],
        )
        .unwrap();
        cb.flush().unwrap();
        cr.flush().unwrap();

        // Delete & upsert a few rows, then append remaining rows as delta batch.
        assert!(cb.delete(ids[10]).unwrap());
        assert!(cr.delete(ids[10]).unwrap());
        cb.upsert(ids[11], &flat[20 * dim..21 * dim], &[9.0, 99.0])
            .unwrap();
        cr.upsert(ids[11], &flat[20 * dim..21 * dim], &[9.0, 99.0])
            .unwrap();
        for i in 1_000..n {
            cr.insert(ids[i], &flat[i * dim..(i + 1) * dim], &[m0[i], m1[i]])
                .unwrap();
        }
        cb.insert_batch(
            &ids[1_000..],
            &flat[1_000 * dim..],
            &[&m0[1_000..], &m1[1_000..]],
        )
        .unwrap();
        cb.flush().unwrap();
        cr.flush().unwrap();

        assert_eq!(cb.len(), cr.len());
        assert_hits_bit_eq(
            &cb.search(&query, 20, None).unwrap(),
            &cr.search(&query, 20, None).unwrap(),
            &format!("{tag} pre-compact unfiltered"),
        );
        assert_hits_bit_eq(
            &cb.search(&query, 20, Some(&preds)).unwrap(),
            &cr.search(&query, 20, Some(&preds)).unwrap(),
            &format!("{tag} pre-compact filtered"),
        );

        cb.compact().unwrap();
        cr.compact().unwrap();

        let hcfg = HnswConfig {
            m: 8,
            ef_construction: 40,
            seed: 1234,
        };
        cb.build_hnsw(hcfg).unwrap();
        cr.build_hnsw(hcfg).unwrap();

        assert_hits_bit_eq(
            &cb.search_ann(&query, 15, 32, None).unwrap(),
            &cr.search_ann(&query, 15, 32, None).unwrap(),
            &format!("{tag} post-compact ann unfiltered"),
        );
        assert_hits_bit_eq(
            &cb.search_ann(&query, 15, 32, Some(&preds)).unwrap(),
            &cr.search_ann(&query, 15, 32, Some(&preds)).unwrap(),
            &format!("{tag} post-compact ann filtered"),
        );
    }
}
