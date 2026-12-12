use rulite_engine::{run_scalar, ColKind, ColumnBatch, ColumnDef, Engine, Pred, Query, Store};
use rulite_store::StoreError;
use std::fs;

#[test]
fn projected_sum_reads_one_of_ten_and_checks_it() {
    for compressed in [false, true] {
        let dir = std::env::temp_dir().join(format!(
            "rulite-projection-{}-{compressed}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        let store = if compressed {
            Store::open_compressed(&dir)
        } else {
            Store::open(&dir)
        }
        .unwrap();
        let defs = (0..10)
            .map(|i| ColumnDef {
                name: format!("v{i}"),
                kind: ColKind::F64,
            })
            .collect();
        store.create_table(5, "events", defs, vec![]).unwrap();
        let sum = Query::SumAll { value_col: 7 };
        assert!(Store::read_numeric_projection(&dir, 5, &sum)
            .unwrap()
            .inputs[0]
            .is_empty());
        let n = 4099;
        let columns = (0..10)
            .map(|i| ColumnBatch::F64((0..n).map(|r| (i + r) as f64).collect()))
            .collect();
        let epoch = store.append(5, columns).unwrap();
        let filter = Query::FilterAgg {
            filter_col: 7,
            pred: Pred::Gt,
            thr: 10.,
            count: false,
        };
        let pair = Store::read_numeric_projection(&dir, 5, &filter).unwrap();
        assert_eq!(pair.inputs.len(), 2);
        assert_eq!((pair.inputs[0][0], pair.inputs[1][0]), (7., 2.));
        assert!(matches!(
            Store::read_numeric_projection(&dir, 5, &Query::SumAll { value_col: 10 }),
            Err(StoreError::Schema(_))
        ));
        assert!(matches!(
            Store::read_numeric_projection(&dir, 7, &sum),
            Err(StoreError::NoSuchTable(7))
        ));
        let ext = if compressed { "ccol" } else { "col" };
        let path = |ci| dir.join(format!("t5_c{ci}_e{epoch}.{ext}"));
        let manifest = dir.join("MANIFEST");
        let text = fs::read_to_string(&manifest).unwrap();
        fs::write(&manifest, text.replace("col 5 7 ", "col 5 9 ")).unwrap();
        assert!(matches!(
            Store::read_numeric_projection(&dir, 5, &sum),
            Err(StoreError::Corrupt(_))
        ));
        fs::write(&manifest, text).unwrap();
        let other_column = fs::read(path(6)).unwrap();
        for i in 0..10 {
            if i != 7 {
                fs::remove_file(path(i)).unwrap();
            }
        }
        assert!(Store::open(&dir).is_err());
        let projected = Store::read_numeric_projection(&dir, 5, &sum).unwrap();
        assert_eq!(projected.epoch, epoch);
        assert_eq!(projected.column_bytes, fs::metadata(path(7)).unwrap().len());
        if !compressed {
            assert_eq!(projected.column_bytes, 8 + 8 * n as u64);
        }
        let program = Engine::prepare_sized(n, &sum, false).0.unwrap();
        assert_eq!(
            run_scalar(&program, &[&projected.inputs[0]]),
            (7..n + 7).sum::<usize>() as f64
        );
        // A structurally valid file from another column must fail the checksum.
        fs::write(path(7), other_column).unwrap();
        assert!(matches!(
            Store::read_numeric_projection(&dir, 5, &sum),
            Err(StoreError::Corrupt(_))
        ));
        fs::remove_dir_all(dir).unwrap();
    }
}
