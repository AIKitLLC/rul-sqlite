//! F7 acceptance tests (roadmap F7):
//! (a) 1M-row events dataset rulite -> Arrow IPC -> rulite round-trip
//!     exact equality (table checksum incl. TEXT dictionaries,
//!     aggregates + spot rows);
//! (b) CSV and JSONL loads of the same logical dataset reproduce the
//!     reference aggregates exactly vs SQLite (rusqlite) loaded with
//!     the same data; malformed-row errors carry the row number;
//!     JSONL missing field = error;
//! (c) Parquet fixture (written with the Rust `parquet` crate's
//!     Arrow writer — the known tool used for the fixture, no
//!     pyarrow on this machine) aggregate exact vs rusqlite, plus a
//!     Parquet export -> import round-trip.

use std::io::Cursor;
use std::path::PathBuf;

use rulite_columns::gen_text_dataset;
use rulite_interchange::{
    export_arrow_ipc, export_parquet, import_arrow_ipc, import_parquet, ingest_csv_str,
    ingest_jsonl_str,
};
use rulite_store::{ColKind, Column, ColumnBatch, ColumnDef, Store};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-ix-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn events_defs() -> Vec<ColumnDef> {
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
        ColumnDef {
            name: "city".into(),
            kind: ColKind::Text,
        },
        ColumnDef {
            name: "status".into(),
            kind: ColKind::Text,
        },
    ]
}

fn fill_events(store: &Store, n: usize) {
    let ds = gen_text_dataset(n);
    store
        .create_table(1, "events", events_defs(), vec![])
        .unwrap();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ds.base.id.clone()),
                ColumnBatch::F64(ds.base.category.clone()),
                ColumnBatch::F64(ds.base.amount.clone()),
                ColumnBatch::Text(ds.city.decode_all()),
                ColumnBatch::Text(ds.status.decode_all()),
            ],
        )
        .unwrap();
}

fn agg(t: &rulite_store::TableData, col: usize) -> (i64, f64, f64, f64) {
    let v = t.columns[col].as_f64();
    (
        v.len() as i64,
        v.iter().sum(),
        v.iter().cloned().fold(f64::INFINITY, f64::min),
        v.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
    )
}

// (a) -----------------------------------------------------------------
#[test]
fn arrow_ipc_round_trip_1m_exact() {
    let n = 1_000_000;
    let dir1 = tmpdir("rt-src");
    let src = Store::open(&dir1).unwrap();
    fill_events(&src, n);
    let before = src.reader().table(1).unwrap();
    let checksum_before = before.checksum();
    let agg_before = agg(&before, 2);

    let mut bytes: Vec<u8> = Vec::new();
    export_arrow_ipc(&before, &mut bytes).unwrap();
    drop(src);

    let dir2 = tmpdir("rt-dst");
    let dst = Store::open(&dir2).unwrap();
    import_arrow_ipc(&dst, 7, "events_copy", Cursor::new(bytes)).unwrap();
    let after = dst.reader().table(7).unwrap();
    assert_eq!(after.rows(), n);
    assert_eq!(
        after.checksum(),
        checksum_before,
        "round-trip must be bit-exact incl. TEXT dictionaries"
    );
    assert_eq!(agg(&after, 2), agg_before, "aggregates exact");
    // Spot rows: first, middle, last — f64 bits and TEXT values.
    let ds = gen_text_dataset(n);
    for &i in &[0usize, 1, 499_999, 999_999] {
        assert_eq!(
            after.columns[0].as_f64()[i].to_bits(),
            ds.base.id[i].to_bits()
        );
        assert_eq!(
            after.columns[2].as_f64()[i].to_bits(),
            ds.base.amount[i].to_bits()
        );
        match &after.columns[3] {
            Column::Text(tc) => assert_eq!(tc.value_at(i), ds.city.value_at(i)),
            _ => panic!("city must be TEXT"),
        }
        match &after.columns[4] {
            Column::Text(tc) => assert_eq!(tc.value_at(i), ds.status.value_at(i)),
            _ => panic!("status must be TEXT"),
        }
    }
    // Column names survive.
    let names: Vec<&str> = after.defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, vec!["id", "category", "amount", "city", "status"]);
    let _ = std::fs::remove_dir_all(&dir1);
    let _ = std::fs::remove_dir_all(&dir2);
}

// (b) -----------------------------------------------------------------
/// Rows of one logical dataset: (id, category, amount, city).
type LogicalRows = Vec<(i64, i64, i64, String)>;

/// One logical dataset as CSV text, JSONL text and rusqlite rows.
fn logical_dataset(n: usize) -> (String, String, LogicalRows) {
    let mut csv = String::from("id,category,amount,city\n");
    let mut jsonl = String::new();
    let mut rows = Vec::new();
    let cities = ["Zürich", "", "São Paulo", "City007", "東京"];
    for i in 0..n {
        let cat = (i % 16) as i64;
        let amt = ((i * 37) % 10_000 + 1) as i64;
        let city = cities[i % cities.len()].to_string();
        csv.push_str(&format!("{i},{cat},{amt},\"{city}\"\n"));
        jsonl.push_str(&format!(
            "{{\"id\": {i}, \"category\": {cat}, \"amount\": {amt}, \"city\": \"{city}\"}}\n"
        ));
        rows.push((i as i64, cat, amt, city));
    }
    (csv, jsonl, rows)
}

fn sqlite_ref(rows: &[(i64, i64, i64, String)]) -> (i64, i64, i64, i64) {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE e (id INTEGER, category INTEGER, amount INTEGER, city TEXT);")
        .unwrap();
    let mut stmt = conn
        .prepare("INSERT INTO e VALUES (?1, ?2, ?3, ?4)")
        .unwrap();
    for r in rows {
        stmt.execute(rusqlite::params![r.0, r.1, r.2, r.3]).unwrap();
    }
    drop(stmt);
    conn.query_row(
        "SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount) FROM e",
        [],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        },
    )
    .unwrap()
}

#[test]
fn csv_and_jsonl_match_sqlite_aggregates() {
    let (csv, jsonl, rows) = logical_dataset(10_000);
    let (scnt, ssum, smin, smax) = sqlite_ref(&rows);
    for (tag, ingest) in [("csv", 0), ("jsonl", 1)] {
        let dir = tmpdir(tag);
        let store = Store::open(&dir).unwrap();
        if ingest == 0 {
            ingest_csv_str(&store, 1, "e", &csv).unwrap();
        } else {
            ingest_jsonl_str(&store, 1, "e", &jsonl).unwrap();
        }
        let t = store.reader().table(1).unwrap();
        let (cnt, sum, min, max) = agg(&t, 2);
        assert_eq!(
            (cnt, sum as i64, min as i64, max as i64),
            (scnt, ssum, smin, smax),
            "{tag} aggregates vs SQLite"
        );
        // TEXT column exact vs the logical rows.
        match &t.columns[3] {
            Column::Text(tc) => {
                for (i, r) in rows.iter().enumerate() {
                    assert_eq!(tc.value_at(i), r.3, "{tag} row {i} city");
                }
            }
            _ => panic!("{tag}: city must be TEXT"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn csv_malformed_row_error_names_row() {
    let dir = tmpdir("csvbad");
    let store = Store::open(&dir).unwrap();
    let csv = "id,amount\n1,10\n2,20\n3\n4,40\n";
    let err = ingest_csv_str(&store, 1, "e", csv).unwrap_err().to_string();
    assert!(err.contains("row 4"), "error must name row 4, got: {err}");
    let csv2 = "id,amount\n1,\"unterminated\n";
    let err2 = ingest_csv_str(&store, 1, "e", csv2)
        .unwrap_err()
        .to_string();
    assert!(
        err2.contains("row 2"),
        "unterminated quote must name its row, got: {err2}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jsonl_missing_field_is_error_with_row() {
    let dir = tmpdir("jsonlbad");
    let store = Store::open(&dir).unwrap();
    let jsonl = "{\"id\": 1, \"amount\": 10}\n{\"id\": 2}\n";
    let err = ingest_jsonl_str(&store, 1, "e", jsonl)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("row 2") && err.contains("missing field"),
        "got: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// (c) -----------------------------------------------------------------
#[test]
fn parquet_fixture_aggregate_exact_and_export_round_trip() {
    // Fixture: build a table in a source store, write it with the
    // parquet crate's Arrow writer (export_parquet), then read the
    // file back as an external Parquet fixture and check the
    // reference aggregate vs rusqlite on the same logical data.
    let n = 50_000;
    let dir0 = tmpdir("pq-src");
    let src = Store::open(&dir0).unwrap();
    fill_events(&src, n);
    let t0 = src.reader().table(1).unwrap();
    let mut bytes: Vec<u8> = Vec::new();
    export_parquet(&t0, &mut bytes).unwrap();
    assert!(&bytes[0..4] == b"PAR1", "real Parquet magic");

    let dir1 = tmpdir("pq-dst");
    let dst = Store::open(&dir1).unwrap();
    import_parquet(&dst, 3, "events", Cursor::new(bytes)).unwrap();
    let t = dst.reader().table(3).unwrap();
    assert_eq!(t.rows(), n);
    assert_eq!(
        t.checksum(),
        t0.checksum(),
        "parquet round-trip exact incl. TEXT"
    );

    // Reference aggregate in rusqlite over the same logical data.
    let ds = gen_text_dataset(n);
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE e (amount INTEGER);")
        .unwrap();
    let mut stmt = conn.prepare("INSERT INTO e VALUES (?1)").unwrap();
    for amount in &ds.base.amount {
        stmt.execute(rusqlite::params![*amount as i64]).unwrap();
    }
    drop(stmt);
    let (scnt, ssum): (i64, i64) = conn
        .query_row("SELECT COUNT(*), SUM(amount) FROM e", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let (cnt, sum, _, _) = agg(&t, 2);
    assert_eq!(
        (cnt, sum as i64),
        (scnt, ssum),
        "parquet fixture aggregate vs SQLite"
    );
    let _ = std::fs::remove_dir_all(&dir0);
    let _ = std::fs::remove_dir_all(&dir1);
}

#[test]
fn file_parquet_crosses_batch_boundary_and_rejects_corruption() {
    use rulite_interchange::import_parquet_file;
    use std::fs::File;
    let dir = tmpdir("pq-file");
    let path = dir.join("input.parquet");
    let src = Store::open(&dir.join("src")).unwrap();
    fill_events(&src, 65537);
    let table = src.reader().table(1).unwrap();
    export_parquet(&table, File::create(&path).unwrap()).unwrap();
    let dst = Store::open(&dir.join("dst")).unwrap();
    let before = dst.reader();
    let epoch = import_parquet_file(&dst, 1, "events", File::open(&path).unwrap()).unwrap();
    assert_eq!(epoch, before.epoch() + 1);
    assert_eq!(dst.epoch(), epoch);
    assert!(before.table(1).is_none());
    assert!(import_parquet_file(&dst, 1, "events", File::open(&path).unwrap()).is_err());
    assert_eq!(dst.reader().table(1).unwrap().checksum(), table.checksum());
    std::fs::write(&path, b"PAR1").unwrap();
    assert!(import_parquet_file(&dst, 2, "bad", File::open(&path).unwrap()).is_err());
    assert!(dst.reader().table(2).is_none());
    assert!(dst
        .create_table_with_batch(2, "bad", events_defs(), vec![])
        .is_err());
    assert_eq!(dst.epoch(), epoch);
    drop(dst);
    let reopened = Store::open(&dir.join("dst")).unwrap();
    assert_eq!(
        reopened.reader().table(1).unwrap().checksum(),
        table.checksum()
    );
    assert!(reopened.reader().table(2).is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn parquet_nulls_require_explicit_normalization() {
    use arrow_array::{Int64Array, RecordBatch, StringArray};
    use parquet::arrow::ArrowWriter;
    use std::sync::Arc;
    let dir = tmpdir("pq-null");
    let store = Store::open(&dir).unwrap();
    let epoch = store.epoch();
    for column in [
        Arc::new(Int64Array::from(vec![Some(7), None])) as arrow_array::ArrayRef,
        Arc::new(StringArray::from(vec![None, Some("name")])),
    ] {
        let batch = RecordBatch::try_from_iter([("value", column)]).unwrap();
        let mut data = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut data, batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let err = import_parquet(&store, 1, "events", Cursor::new(data)).unwrap_err();
        assert!(err.to_string().contains("null values unsupported"));
        assert_eq!(store.epoch(), epoch);
        assert!(store.reader().table(1).is_none());
    }
    std::fs::remove_dir_all(dir).unwrap();
}
