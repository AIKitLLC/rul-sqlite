//! F-small (#13) acceptance tests:
//! (a) Generated columns materialised at the L4 commit path (register, append,
//!     append_multi, update, delete, reopen raw & compressed, F3 agg interplay),
//!     asserted bit-exact against ad-hoc computation on gate datasets.
//! (b) Snapshot history TTL and table TTL enforced by the L4 commit path,
//!     asserting expired snapshots/tables are unreachable by readers pinning a
//!     later epoch while earlier pinned readers remain consistent.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_columns::gen_dataset;
use rulite_frames::Pred;
use rulite_store::{
    AggSpec, ColKind, ColumnBatch, ColumnDef, ForeignKey, GenPredOp, GeneratedExpr, Store,
    StoreError,
};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("rulite_fsmall_{tag}_{}_{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_f64_bit_exact(got: &[f64], want: &[f64], label: &str) {
    assert_eq!(got.len(), want.len(), "{label}: len mismatch");
    for (i, (&g, &w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(
            g.to_bits(),
            w.to_bits(),
            "{label}: row {i} mismatch got={g} want={w}"
        );
    }
}

#[test]
fn generated_columns_exact_on_gate_dataset_and_lifecycle_raw_and_compressed() {
    for compress in [false, true] {
        let dir = tmp_dir(if compress { "gen_comp" } else { "gen_raw" });
        let ds = gen_dataset(10_000);
        let half = 6_000;

        let store = if compress {
            Store::open_compressed(&dir).unwrap()
        } else {
            Store::open(&dir).unwrap()
        };
        store
            .create_table_with_batch(
                1,
                "events",
                vec![
                    ColumnDef {
                        name: "id".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "category".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "amount".into(),
                        kind: ColKind::F64,
                    },
                ],
                vec![
                    ColumnBatch::F64(ds.id[..half].to_vec()),
                    ColumnBatch::F64(ds.category[..half].to_vec()),
                    ColumnBatch::F64(ds.amount[..half].to_vec()),
                ],
            )
            .unwrap();

        // Register all 6 GeneratedExpr kinds, including a chained generated col:
        // col 3: amount_gt_9900 (PredMask)
        store
            .register_generated_column(
                1,
                "amount_gt_9900",
                GeneratedExpr::PredMask {
                    col: 2,
                    op: GenPredOp::Gt,
                    value: 9900.0,
                },
            )
            .unwrap();
        // col 4: high_amount (SelectZero: amount if amount > 9900 else 0)
        store
            .register_generated_column(
                1,
                "high_amount",
                GeneratedExpr::SelectZero {
                    cond_col: 2,
                    op: GenPredOp::Gt,
                    value: 9900.0,
                    value_col: 2,
                },
            )
            .unwrap();
        // col 5: taxed_amount (ScaleAdd: amount * 1.1 + 5.0)
        store
            .register_generated_column(
                1,
                "taxed_amount",
                GeneratedExpr::ScaleAdd {
                    col: 2,
                    scale: 1.1,
                    offset: 5.0,
                },
            )
            .unwrap();
        // col 6: id_plus_cat (Add)
        store
            .register_generated_column(1, "id_plus_cat", GeneratedExpr::Add { left: 0, right: 1 })
            .unwrap();
        // col 7: amount_minus_cat (Sub)
        store
            .register_generated_column(
                1,
                "amount_minus_cat",
                GeneratedExpr::Sub { left: 2, right: 1 },
            )
            .unwrap();
        // col 8: weighted_high (Mul chained over col 3 * col 5)
        store
            .register_generated_column(1, "weighted_high", GeneratedExpr::Mul { left: 3, right: 5 })
            .unwrap();

        // F3 maintained aggregate over generated column `high_amount` (col 4):
        store
            .register_aggregate(1, "high_cs", AggSpec::CountSum { value_col: 4 })
            .unwrap();

        // Incremental append of remaining rows (caller passes ONLY 3 base cols).
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(ds.id[half..].to_vec()),
                    ColumnBatch::F64(ds.category[half..].to_vec()),
                    ColumnBatch::F64(ds.amount[half..].to_vec()),
                ],
            )
            .unwrap();

        // Verify bit-exact parity against ad-hoc computation across all 10k rows.
        let r = store.reader();
        let t = r.table(1).unwrap();
        assert_eq!(t.rows(), 10_000);
        let want_mask: Vec<f64> = ds
            .amount
            .iter()
            .map(|&a| if a > 9900.0 { 1.0 } else { 0.0 })
            .collect();
        let want_high: Vec<f64> = ds
            .amount
            .iter()
            .map(|&a| if a > 9900.0 { a } else { 0.0 })
            .collect();
        let want_taxed: Vec<f64> = ds.amount.iter().map(|&a| a * 1.1 + 5.0).collect();
        let want_add: Vec<f64> = ds
            .id
            .iter()
            .zip(&ds.category)
            .map(|(&a, &b)| a + b)
            .collect();
        let want_sub: Vec<f64> = ds
            .amount
            .iter()
            .zip(&ds.category)
            .map(|(&a, &b)| a - b)
            .collect();
        let want_chain: Vec<f64> = want_mask
            .iter()
            .zip(&want_taxed)
            .map(|(&m, &tx)| m * tx)
            .collect();

        assert_f64_bit_exact(t.columns[3].as_f64(), &want_mask, "PredMask");
        assert_f64_bit_exact(t.columns[4].as_f64(), &want_high, "SelectZero");
        assert_f64_bit_exact(t.columns[5].as_f64(), &want_taxed, "ScaleAdd");
        assert_f64_bit_exact(t.columns[6].as_f64(), &want_add, "Add");
        assert_f64_bit_exact(t.columns[7].as_f64(), &want_sub, "Sub");
        assert_f64_bit_exact(t.columns[8].as_f64(), &want_chain, "Chained Mul");

        // F3 maintained aggregate on generated column equals ad-hoc sum.
        let (cnt, sum) = r
            .maintained_agg(1, "high_cs")
            .unwrap()
            .state
            .count_sum()
            .unwrap();
        assert_eq!(cnt, 10_000);
        let want_sum: f64 = want_high.iter().sum();
        assert_eq!(sum.to_bits(), want_sum.to_bits());

        // UPDATE base column `amount` on category == 0 -> all generated cols & F3 agg update.
        store
            .update(1, vec![(1, Pred::Eq, 0.0)], vec![(2, 9999.0)])
            .unwrap();
        {
            let ru = store.reader();
            let tu = ru.table(1).unwrap();
            for i in 0..tu.rows() {
                let a = tu.columns[2].as_f64()[i];
                let expected_mask: f64 = if a > 9900.0 { 1.0 } else { 0.0 };
                let expected_high = if a > 9900.0 { a } else { 0.0 };
                let expected_tax = a * 1.1 + 5.0;
                assert_eq!(tu.columns[3].as_f64()[i].to_bits(), expected_mask.to_bits());
                assert_eq!(tu.columns[4].as_f64()[i].to_bits(), expected_high.to_bits());
                assert_eq!(tu.columns[5].as_f64()[i].to_bits(), expected_tax.to_bits());
                assert_eq!(
                    tu.columns[8].as_f64()[i].to_bits(),
                    (expected_mask * expected_tax).to_bits()
                );
            }
            let (_, usum) = ru
                .maintained_agg(1, "high_cs")
                .unwrap()
                .state
                .count_sum()
                .unwrap();
            let expected_usum: f64 = tu.columns[4].as_f64().iter().sum();
            assert_eq!(usum.to_bits(), expected_usum.to_bits());
        }

        // DELETE rows where category == 1 -> generated columns stay row-aligned.
        store.delete(1, vec![(1, Pred::Eq, 1.0)]).unwrap();
        let checksum_before_reopen = store.reader().table(1).unwrap().checksum();
        drop(store);

        // Reopen from disk and append 2 more rows -> generated specs survived MANIFEST v5.
        let reopened = if compress {
            Store::open_compressed(&dir).unwrap()
        } else {
            Store::open(&dir).unwrap()
        };
        assert_eq!(
            reopened.reader().table(1).unwrap().checksum(),
            checksum_before_reopen
        );
        assert_eq!(reopened.generated_columns(1).len(), 6);
        reopened
            .append(
                1,
                vec![
                    ColumnBatch::F64(vec![100_000.0, 100_001.0]),
                    ColumnBatch::F64(vec![2.0, 3.0]),
                    ColumnBatch::F64(vec![500.0, 9950.0]),
                ],
            )
            .unwrap();
        let ra = reopened.reader();
        let ta = ra.table(1).unwrap();
        let last = ta.rows() - 1;
        assert_eq!(ta.columns[3].as_f64()[last - 1], 0.0);
        assert_eq!(ta.columns[3].as_f64()[last], 1.0);
        assert_eq!(ta.columns[4].as_f64()[last], 9950.0);
        assert_eq!(ta.columns[5].as_f64()[last], 9950.0 * 1.1 + 5.0);
        assert_eq!(ta.columns[8].as_f64()[last], 9950.0 * 1.1 + 5.0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn generated_column_validation_and_write_guards() {
    let dir = tmp_dir("gen_guards");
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
                    name: "label".into(),
                    kind: ColKind::Text,
                },
            ],
            vec![],
        )
        .unwrap();

    // Non-f64 source rejected.
    assert!(matches!(
        store.register_generated_column(1, "bad_src", GeneratedExpr::Add { left: 0, right: 1 }),
        Err(StoreError::Schema(_))
    ));
    // Non-finite constant rejected.
    assert!(matches!(
        store.register_generated_column(
            1,
            "bad_nan",
            GeneratedExpr::ScaleAdd {
                col: 0,
                scale: f64::NAN,
                offset: 0.0
            }
        ),
        Err(StoreError::Schema(_))
    ));
    // Duplicate name rejected.
    assert!(matches!(
        store.register_generated_column(
            1,
            "x",
            GeneratedExpr::ScaleAdd {
                col: 0,
                scale: 2.0,
                offset: 0.0
            }
        ),
        Err(StoreError::Schema(_))
    ));

    // Valid registration at col 2.
    store
        .register_generated_column(
            1,
            "double_x",
            GeneratedExpr::ScaleAdd {
                col: 0,
                scale: 2.0,
                offset: 0.0,
            },
        )
        .unwrap();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(vec![10.0]),
                ColumnBatch::Text(vec!["a".into()]),
            ],
        )
        .unwrap();

    // Passing generated column manually in append is rejected.
    assert!(matches!(
        store.append(
            1,
            vec![
                ColumnBatch::F64(vec![20.0]),
                ColumnBatch::Text(vec!["b".into()]),
                ColumnBatch::F64(vec![40.0]),
            ]
        ),
        Err(StoreError::Schema(_))
    ));

    // Direct UPDATE to generated column is rejected.
    assert!(matches!(
        store.update(1, vec![], vec![(2, 999.0)]),
        Err(StoreError::Schema(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn snapshot_and_table_ttl_drop_expired_snapshots_on_commit() {
    let dir = tmp_dir("ttl");
    let store = Store::open_compressed(&dir).unwrap();
    store.set_clock_ms(Some(1_000));

    // Configure snapshot history TTL = 1_000 ms.
    store.set_snapshot_ttl(Some(1_000)).unwrap();

    let e_keep = store
        .create_table_with_batch(
            1,
            "permanent",
            vec![ColumnDef {
                name: "v".into(),
                kind: ColKind::F64,
            }],
            vec![ColumnBatch::F64(vec![1.0])],
        )
        .unwrap();

    store.set_clock_ms(Some(1_200));
    let e_temp = store
        .create_table_with_batch(
            2,
            "telemetry",
            vec![ColumnDef {
                name: "v".into(),
                kind: ColKind::F64,
            }],
            vec![ColumnBatch::F64(vec![42.0])],
        )
        .unwrap();
    store.set_table_ttl(2, Some(500)).unwrap(); // expires_at = 1_700

    // Pin readers before expiry.
    let r_old_epoch = store.reader_at(e_keep).unwrap();
    let r_before_drop = store.reader();
    assert!(r_before_drop.table(2).is_some());

    // Active write before expiry (t=1_400) refreshes telemetry TTL to 1_900.
    store.set_clock_ms(Some(1_400));
    store.append(2, vec![ColumnBatch::F64(vec![43.0])]).unwrap();
    assert_eq!(store.table_ttl(2).unwrap().expires_at_ms, 1_900);

    // At t=1_800 telemetry is still alive; e_keep (t=1_000) has NOT hit 1_000 ms yet.
    store.set_clock_ms(Some(1_800));
    store.append(1, vec![ColumnBatch::F64(vec![2.0])]).unwrap();
    assert!(store.reader().table(2).is_some());
    assert!(store.reader_at(e_keep).is_some());

    // Advance to t=2_300:
    // - e_keep (t=1_000) and e_temp (t=1_200) are >= 1_000 ms old -> pruned from history.
    // - table 2 (`telemetry`, expires_at=1_900 <= 2_300) is expired -> dropped on commit.
    store.set_clock_ms(Some(2_300));
    let e_after = store.append(1, vec![ColumnBatch::F64(vec![3.0])]).unwrap();

    // Acceptance assertion: expired snapshots & expired table are unreachable by
    // any reader pinning the later epoch (and expired epochs are gone from reader_at).
    assert!(store.reader_at(e_keep).is_none());
    assert!(store.reader_at(e_temp).is_none());
    let r_after = store.reader_at(e_after).unwrap();
    assert!(r_after.table(2).is_none());
    assert_eq!(r_after.table(1).unwrap().rows(), 3);
    assert!(store.table_ttl(2).is_none());

    // Previously pinned readers keep their immutable snapshots safely.
    assert_eq!(r_old_epoch.table(1).unwrap().rows(), 1);
    assert_eq!(r_before_drop.table(2).unwrap().rows(), 1);

    // Durable across reopen from disk.
    drop(store);
    let reopened = Store::open_compressed(&dir).unwrap();
    assert_eq!(reopened.snapshot_ttl(), Some(1_000));
    assert!(reopened.reader().table(2).is_none());
    assert_eq!(reopened.reader().table(1).unwrap().rows(), 3);

    // Explicit purge_expired() also drops an expired table without needing another write.
    reopened.set_clock_ms(Some(5_000));
    reopened
        .create_table_with_batch(
            3,
            "ephemeral",
            vec![ColumnDef {
                name: "x".into(),
                kind: ColKind::F64,
            }],
            vec![ColumnBatch::F64(vec![7.0])],
        )
        .unwrap();
    reopened.set_table_ttl(3, Some(100)).unwrap();
    reopened.set_clock_ms(Some(5_100));
    let ep_purged = reopened.purge_expired().unwrap();
    assert!(reopened.reader_at(ep_purged).unwrap().table(3).is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn table_ttl_respects_fk_integrity_and_preserves_v4_manifest_when_unused() {
    let dir = tmp_dir("ttl_fk");
    let store = Store::open(&dir).unwrap();
    store.set_clock_ms(Some(1_000));
    store
        .create_table_with_batch(
            1,
            "parent",
            vec![ColumnDef {
                name: "id".into(),
                kind: ColKind::F64,
            }],
            vec![ColumnBatch::F64(vec![1.0])],
        )
        .unwrap();
    // Without generated columns or TTL, MANIFEST stays strictly v4.
    let raw_m = std::fs::read_to_string(dir.join("MANIFEST")).unwrap();
    assert!(raw_m.starts_with("RULITE-MANIFEST 4\n"));

    store
        .create_table(
            2,
            "child",
            vec![ColumnDef {
                name: "pid".into(),
                kind: ColKind::F64,
            }],
            vec![ForeignKey {
                column: 0,
                ref_table: 1,
                ref_column: 0,
            }],
        )
        .unwrap();
    store.append(2, vec![ColumnBatch::F64(vec![1.0])]).unwrap();
    store.set_table_ttl(1, Some(100)).unwrap();

    // Expiring parent while child still references it fails closed with FkViolation.
    store.set_clock_ms(Some(2_000));
    assert!(matches!(
        store.purge_expired(),
        Err(StoreError::FkViolation(_))
    ));
    // Parent remains intact because the commit was aborted unpublished.
    assert!(store.reader().table(1).is_some());

    let _ = std::fs::remove_dir_all(&dir);
}
