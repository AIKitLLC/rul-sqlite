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

#[cfg(feature = "arrow-parquet")]
use std::io::Cursor;
use std::path::PathBuf;

#[cfg(feature = "arrow-parquet")]
use rulite_columns::gen_text_dataset;
#[cfg(feature = "arrow-parquet")]
use rulite_interchange::{export_arrow_ipc, export_parquet, import_arrow_ipc, import_parquet};
use rulite_interchange::{ingest_csv_str, ingest_jsonl_str};
use rulite_store::{ColKind, Column, Store};
#[cfg(feature = "arrow-parquet")]
use rulite_store::{ColumnBatch, ColumnDef};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-ix-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(feature = "arrow-parquet")]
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

#[cfg(feature = "arrow-parquet")]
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
#[cfg(feature = "arrow-parquet")]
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

#[test]
fn jsonl_unicode_escape_decodes_surrogate_pairs() {
    let dir = tmpdir("jsonl-surrogate-pair");
    let store = Store::open(&dir).unwrap();
    // First, last and a common supplementary code point; BMP escapes on both
    // sides of the surrogate range.
    let jsonl = concat!(
        r#"{"t": "a\ud83d\ude00b"}"#,
        "\n",
        r#"{"t": "\uD800\uDC00\uDBFF\uDFFF"}"#,
        "\n",
        r#"{"t": "\u0041\ud7ff\ue000"}"#,
        "\n",
    );
    ingest_jsonl_str(&store, 1, "e", jsonl).unwrap();
    let table = store.reader().table(1).unwrap();
    let Column::Text(text) = &table.columns[0] else {
        panic!("expected a TEXT column");
    };
    assert_eq!(text.value_at(0), "a😀b");
    assert_eq!(text.value_at(1), "\u{10000}\u{10FFFF}");
    assert_eq!(text.value_at(2), "A\u{D7FF}\u{E000}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jsonl_unicode_escape_requires_four_hex_digits() {
    let dir = tmpdir("jsonl-hex4");
    let store = Store::open(&dir).unwrap();
    for bad in [
        r"\u+041",
        r"\u-041",
        r"\u 041",
        r"\u004g",
        r"\u041",
        r"\ud83d\u+e00",
    ] {
        let jsonl = format!("{{\"t\": \"ok\"}}\n{{\"t\": \"{bad}\"}}\n");
        let err = ingest_jsonl_str(&store, 1, "e", &jsonl)
            .expect_err(bad)
            .to_string();
        assert!(err.contains("row 2"), "{bad}: got {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jsonl_unicode_escape_rejects_lone_surrogates() {
    let dir = tmpdir("jsonl-lone-surrogate");
    let store = Store::open(&dir).unwrap();
    for bad in [
        r"\ud83d",
        r"\ude00",
        r"\ud83dx",
        r"\ud83d\n",
        r"\ud83d\u0041",
        r"\ud83d\ud83d",
        r"\ude00\ud83d",
    ] {
        let jsonl = format!("{{\"t\": \"ok\"}}\n{{\"t\": \"{bad}\"}}\n");
        let err = ingest_jsonl_str(&store, 1, "e", &jsonl)
            .expect_err(bad)
            .to_string();
        assert!(err.contains("row 2"), "{bad}: got {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// (c) -----------------------------------------------------------------
#[cfg(feature = "arrow-parquet")]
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

#[cfg(feature = "arrow-parquet")]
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

#[cfg(feature = "arrow-parquet")]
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

#[test]
fn csv_and_tsv_preserve_integers_beyond_f64_exact_range() {
    use rulite_interchange::{ingest_csv_file, ingest_tsv_str};
    let dir = tmpdir("int53");
    let csv_path = dir.join("txs.csv");
    let csv = concat!(
        "safe_pos,safe_neg,plus_one,minus_one,even_over,wei_18,u256_max,mixed_wei,float_col\n",
        "9007199254740992,-9007199254740992,9007199254740993,-9007199254740993,9007199254740994,1000000000000000001,115792089237316195423570985008687907853269984665640564039457584007913129639935,100,123.45\n",
        "42,-42,100,-100,200,2000000000000000002,7,1000000000000000001,1.5e-3\n",
    );
    std::fs::write(&csv_path, csv).unwrap();

    let store = Store::open(&dir.join("store")).unwrap();
    ingest_csv_file(&store, 1, "txs", &csv_path).unwrap();
    let t = store.reader().table(1).unwrap();
    let kinds: Vec<ColKind> = t.defs.iter().map(|d| d.kind).collect();
    assert_eq!(
        kinds,
        vec![
            ColKind::F64,  // 2^53 exact
            ColKind::F64,  // -2^53 exact
            ColKind::Text, // 2^53 + 1 must not round to 2^53
            ColKind::Text, // -(2^53 + 1) must not round to -2^53
            ColKind::Text, // > 2^53 integer token stays lossless Text
            ColKind::Text, // 18-decimal wei
            ColKind::Text, // > i128 (u256 max)
            ColKind::Text, // mixed small + large in same column
            ColKind::F64,  // fractional & scientific floats unchanged
        ]
    );
    assert_eq!(t.columns[0].as_f64()[0], 9_007_199_254_740_992.0);
    assert_eq!(t.columns[1].as_f64()[0], -9_007_199_254_740_992.0);
    let expect_text = |col: usize, r0: &str, r1: &str| match &t.columns[col] {
        Column::Text(tc) => {
            assert_eq!(tc.value_at(0), r0);
            assert_eq!(tc.value_at(1), r1);
        }
        other => panic!("column {col} must be Text, got {other:?}"),
    };
    expect_text(2, "9007199254740993", "100");
    expect_text(3, "-9007199254740993", "-100");
    expect_text(4, "9007199254740994", "200");
    expect_text(5, "1000000000000000001", "2000000000000000002");
    expect_text(
        6,
        "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        "7",
    );
    expect_text(7, "100", "1000000000000000001");
    assert_eq!(t.columns[8].as_f64(), &[123.45, 1.5e-3]);

    // TSV shares the exact same rule.
    let tsv = "#safe\twei\n9007199254740992\t1000000000000000001\n";
    ingest_tsv_str(&store, 2, "txs_tsv", tsv).unwrap();
    let t2 = store.reader().table(2).unwrap();
    assert_eq!(t2.defs[0].kind, ColKind::F64);
    assert_eq!(t2.defs[1].kind, ColKind::Text);
    match &t2.columns[1] {
        Column::Text(tc) => assert_eq!(tc.value_at(0), "1000000000000000001"),
        other => panic!("expected Text for TSV wei column, got {other:?}"),
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn csv_ingest_with_refinements_enforces_eth_wei_erc20_addresses_and_safe_int53() {
    use rulite_interchange::{
        ingest_csv_file_with_refinements, ingest_csv_str_with_refinements, FixedSizeBinaryColumn,
        FixedWidth, RefinementKind, U256Column, U256,
    };

    let dir = tmpdir("refinement_csv");
    let csv_path = dir.join("eth_erc20.csv");
    let tx_hash_0 = "0x4e3a3754410177e6937ef1f84bba68ea139e8d1a2258c5f85db9f1cd715a1bdd";
    let tx_hash_1 = "0x9fc76417374aa880d4449a1f7f31ec597f00b1f6f3dd2d66f4c9c6c445836d8b";
    let addr_0 = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045";
    let addr_1 = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
    // Note: small_erc20 has only small values ("42", "0") in this batch, yet pinning to U256
    // MUST keep it as ColKind::Text (preventing schema drift across partitions!).
    let csv = format!(
        "block_num,wei_value,erc20_amount,small_erc20,from_addr,tx_hash,gas_price\n\
         9007199254740992,1000000000000000001,1000000000000000000000000,42,{addr_0},{tx_hash_0},15.25\n\
         21450000,345678901234567890123,115792089237316195423570985008687907853269984665640564039457584007913129639935,0,{addr_1},{tx_hash_1},18.5\n"
    );
    std::fs::write(&csv_path, &csv).unwrap();

    let refinements = [
        ("block_num", RefinementKind::SafeInt53),
        ("wei_value", RefinementKind::U256),
        ("erc20_amount", RefinementKind::U256),
        ("small_erc20", RefinementKind::U256),
        (
            "from_addr",
            RefinementKind::FixedSizeBinary(FixedWidth::Address20),
        ),
        (
            "tx_hash",
            RefinementKind::FixedSizeBinary(FixedWidth::Hash32),
        ),
    ];

    let store = Store::open(&dir.join("store")).unwrap();
    ingest_csv_file_with_refinements(&store, 1, "eth_erc20", &csv_path, &refinements).unwrap();

    let t = store.reader().table(1).unwrap();
    let kinds: Vec<ColKind> = t.defs.iter().map(|d| d.kind).collect();
    assert_eq!(
        kinds,
        vec![
            ColKind::F64,  // SafeInt53
            ColKind::Text, // U256 wei
            ColKind::Text, // U256 ERC-20 max
            ColKind::Text, // U256 pinned even for small integers
            ColKind::Text, // FixedSizeBinary(20) validated
            ColKind::Text, // FixedSizeBinary(32) validated
            ColKind::F64,  // unlisted column inferred as F64
        ]
    );
    assert_eq!(
        t.columns[0].as_f64(),
        &[9_007_199_254_740_992.0, 21_450_000.0]
    );
    assert_eq!(t.columns[6].as_f64(), &[15.25, 18.5]);

    // Round-trip ingested lossless strings into compact U256Column & FixedSizeBinaryColumn.
    let mut wei_col = U256Column::new();
    let mut addr_col = FixedSizeBinaryColumn::new(FixedWidth::Address20);
    let mut hash_col = FixedSizeBinaryColumn::new(FixedWidth::Hash32);
    match (&t.columns[1], &t.columns[4], &t.columns[5]) {
        (Column::Text(w), Column::Text(a), Column::Text(h)) => {
            for r in 0..2 {
                wei_col.push_decimal_str(w.value_at(r)).unwrap();
                addr_col.push_hex(a.value_at(r)).unwrap();
                hash_col.push_hex(h.value_at(r)).unwrap();
            }
        }
        _ => panic!("expected lossless Text columns for refined U256/FixedSizeBinary"),
    }
    assert_eq!(
        wei_col.get(0).unwrap(),
        U256::from_decimal_str("1000000000000000001").unwrap()
    );
    assert_eq!(
        wei_col.get(1).unwrap(),
        U256::from_decimal_str("345678901234567890123").unwrap()
    );
    assert_eq!(addr_col.len(), 2);
    assert_eq!(hash_col.len(), 2);

    // Fail-closed checks: SafeInt53 overflow, U256 overflow, short address, unknown column.
    let err_i53 = ingest_csv_str_with_refinements(
        &store,
        2,
        "bad_i53",
        "block_num\n9007199254740993\n",
        &[("block_num", RefinementKind::SafeInt53)],
    )
    .unwrap_err();
    assert!(err_i53.to_string().contains("SafeInt53"), "{err_i53}");

    let err_u256 = ingest_csv_str_with_refinements(
        &store,
        3,
        "bad_u256",
        "wei\n115792089237316195423570985008687907853269984665640564039457584007913129639936\n",
        &[("wei", RefinementKind::U256)],
    )
    .unwrap_err();
    assert!(err_u256.to_string().contains("U256"), "{err_u256}");

    let err_addr = ingest_csv_str_with_refinements(
        &store,
        4,
        "bad_addr",
        "addr\n0xdeadbeef\n",
        &[(
            "addr",
            RefinementKind::FixedSizeBinary(FixedWidth::Address20),
        )],
    )
    .unwrap_err();
    assert!(
        err_addr.to_string().contains("FixedSizeBinary"),
        "{err_addr}"
    );

    let err_unknown = ingest_csv_str_with_refinements(
        &store,
        5,
        "bad_col",
        "a\n1\n",
        &[("missing_col", RefinementKind::U256)],
    )
    .unwrap_err();
    assert!(
        err_unknown.to_string().contains("missing_col"),
        "{err_unknown}"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn csv_ingest_with_refinements_exhaustive_boundaries_atomicity_and_10k_stress() {
    use rulite_interchange::{
        ingest_csv_str_with_refinements, FixedSizeBinaryColumn, FixedWidth, RefinementKind,
        U256Column, MAX_SAFE_INT53, U256,
    };

    let dir = tmpdir("refinement_csv_intensive");
    let store = Store::open(&dir.join("store")).unwrap();

    // 1. SafeInt53 exact endpoints [-2^53, +2^53] and leading '+'.
    let ok_i53 = format!("v\n-{MAX_SAFE_INT53}\n0\n+42\n{MAX_SAFE_INT53}\n");
    ingest_csv_str_with_refinements(
        &store,
        10,
        "safe_i53_bounds",
        &ok_i53,
        &[("v", RefinementKind::SafeInt53)],
    )
    .unwrap();
    let t10 = store.reader().table(10).unwrap();
    assert_eq!(t10.defs[0].kind, ColKind::F64);
    assert_eq!(
        t10.columns[0].as_f64(),
        &[-(MAX_SAFE_INT53 as f64), 0.0, 42.0, MAX_SAFE_INT53 as f64,]
    );
    assert_eq!(t10.columns[0].as_f64()[0] as i128, -MAX_SAFE_INT53);
    assert_eq!(t10.columns[0].as_f64()[3] as i128, MAX_SAFE_INT53);

    // Every invalid SafeInt53 token fails closed AND writes NO table to store.
    for (idx, bad) in [
        format!("-{}", MAX_SAFE_INT53 + 1),
        format!("{}", MAX_SAFE_INT53 + 1),
        "1.5".to_string(),
        "1e10".to_string(),
        "NaN".to_string(),
        "\"\"".to_string(),
        " 42 ".to_string(),
        "42abc".to_string(),
        "9999999999999999999999999999999999999999".to_string(),
    ]
    .iter()
    .enumerate()
    {
        let tid = 100 + idx as u64;
        let csv = format!("v\n42\n{bad}\n42\n");
        let err = ingest_csv_str_with_refinements(
            &store,
            tid,
            "bad_i53",
            &csv,
            &[("v", RefinementKind::SafeInt53)],
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("row 3") && msg.contains("SafeInt53"),
            "bad={bad:?} err={msg}"
        );
        assert!(
            store.reader().table(tid).is_none(),
            "failed ingest must not commit table {tid} for {bad:?}"
        );
    }

    // 2. U256 rejects negative, overflow, decimal float, hex, and empty while keeping atomic rollback.
    for (idx, bad) in [
        "-1",
        "115792089237316195423570985008687907853269984665640564039457584007913129639936",
        "1.0",
        "0x10",
        "\"\"",
    ]
    .iter()
    .enumerate()
    {
        let tid = 200 + idx as u64;
        let csv = format!("wei\n1\n{bad}\n1\n");
        let err = ingest_csv_str_with_refinements(
            &store,
            tid,
            "bad_u256",
            &csv,
            &[("wei", RefinementKind::U256)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("row 3") && err.to_string().contains("U256"));
        assert!(store.reader().table(tid).is_none());
    }

    // 3. FixedSizeBinary accepts 0x, 0X, and unprefixed hex; rejects odd len, non-hex, wrong width.
    let addr_lower = "0xd8da6bf26964af9d7eed9e03e53415d37aa96045";
    let addr_upper = "0XD8DA6BF26964AF9D7EED9E03E53415D37AA96045";
    let addr_bare = "d8dA6BF26964aF9D7eEd9e03E53415D37aA96045";
    let hash32 = "0x4e3a3754410177e6937ef1f84bba68ea139e8d1a2258c5f85db9f1cd715a1bdd";
    ingest_csv_str_with_refinements(
        &store,
        11,
        "hex_forms",
        &format!("addr,h\n{addr_lower},{hash32}\n{addr_upper},{hash32}\n{addr_bare},{hash32}\n"),
        &[
            (
                "addr",
                RefinementKind::FixedSizeBinary(FixedWidth::Address20),
            ),
            ("h", RefinementKind::FixedSizeBinary(FixedWidth::Hash32)),
        ],
    )
    .unwrap();
    for (idx, bad_addr) in [
        "0x123",
        "0xzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        hash32, // 32 bytes into Address20
        "\"\"",
    ]
    .iter()
    .enumerate()
    {
        let tid = 300 + idx as u64;
        assert!(ingest_csv_str_with_refinements(
            &store,
            tid,
            "bad_hex",
            &format!("addr\n{addr_lower}\n{bad_addr}\n{addr_lower}\n"),
            &[(
                "addr",
                RefinementKind::FixedSizeBinary(FixedWidth::Address20)
            )],
        )
        .is_err());
        assert!(store.reader().table(tid).is_none());
    }
    // 20-byte address into Hash32 must fail.
    assert!(ingest_csv_str_with_refinements(
        &store,
        310,
        "wrong_width_32",
        &format!("h\n{addr_lower}\n"),
        &[("h", RefinementKind::FixedSizeBinary(FixedWidth::Hash32))],
    )
    .is_err());

    // 4. Structural fail-closed cases: empty CSV, empty header, duplicate refinement, jagged row, header-only 0 rows.
    assert!(ingest_csv_str_with_refinements(&store, 400, "empty", "", &[]).is_err());
    assert!(ingest_csv_str_with_refinements(&store, 401, "bad_hdr", "a,,c\n1,2,3\n", &[]).is_err());
    assert!(ingest_csv_str_with_refinements(
        &store,
        402,
        "dup_ref",
        "a\n1\n",
        &[
            ("a", RefinementKind::U256),
            ("a", RefinementKind::SafeInt53)
        ],
    )
    .is_err());
    assert!(ingest_csv_str_with_refinements(
        &store,
        403,
        "jagged",
        "a,b\n1,2\n3\n",
        &[("a", RefinementKind::SafeInt53)],
    )
    .is_err());
    // Header-only 0-row CSV succeeds with pinned refinement schema.
    ingest_csv_str_with_refinements(
        &store,
        12,
        "zero_rows",
        "blk,wei,addr\n",
        &[
            ("blk", RefinementKind::SafeInt53),
            ("wei", RefinementKind::U256),
            (
                "addr",
                RefinementKind::FixedSizeBinary(FixedWidth::Address20),
            ),
        ],
    )
    .unwrap();
    let t12 = store.reader().table(12).unwrap();
    assert_eq!(t12.rows(), 0);
    assert_eq!(
        t12.defs.iter().map(|d| d.kind).collect::<Vec<_>>(),
        vec![ColKind::F64, ColKind::Text, ColKind::Text]
    );

    // 5. Unlisted column still obeys #361 lossless fallback (> 2^53 -> Text) + CRLF + quoted fields.
    ingest_csv_str_with_refinements(
        &store,
        13,
        "crlf_fallback",
        "blk,big_unlisted,note\r\n12,9007199254740993,\"hello, world\"\r\n",
        &[("blk", RefinementKind::SafeInt53)],
    )
    .unwrap();
    let t13 = store.reader().table(13).unwrap();
    assert_eq!(
        t13.defs.iter().map(|d| d.kind).collect::<Vec<_>>(),
        vec![ColKind::F64, ColKind::Text, ColKind::Text]
    );
    match (&t13.columns[1], &t13.columns[2]) {
        (Column::Text(b), Column::Text(n)) => {
            assert_eq!(b.value_at(0), "9007199254740993");
            assert_eq!(n.value_at(0), "hello, world");
        }
        _ => panic!("expected Text fallback & quoted Text note"),
    }

    // 6. Cross-partition schema parity (small-int batch vs huge-wei batch) & 10,000-row stress.
    let mut big_csv = String::from("blk,wei,addr,tx\n");
    for i in 0..10_000u64 {
        let wei = (1u128 << 100) + i as u128;
        let addr = format!("0x{i:040x}");
        let tx = format!("0x{i:064x}");
        big_csv.push_str(&format!("{i},{wei},{addr},{tx}\n"));
    }
    ingest_csv_str_with_refinements(
        &store,
        14,
        "stress_10k",
        &big_csv,
        &[
            ("blk", RefinementKind::SafeInt53),
            ("wei", RefinementKind::U256),
            (
                "addr",
                RefinementKind::FixedSizeBinary(FixedWidth::Address20),
            ),
            ("tx", RefinementKind::FixedSizeBinary(FixedWidth::Hash32)),
        ],
    )
    .unwrap();
    let t14 = store.reader().table(14).unwrap();
    assert_eq!(t14.rows(), 10_000);
    assert_eq!(
        t14.defs.iter().map(|d| d.kind).collect::<Vec<_>>(),
        vec![ColKind::F64, ColKind::Text, ColKind::Text, ColKind::Text]
    );
    let mut u256_col = U256Column::new();
    let mut addr_col = FixedSizeBinaryColumn::new(FixedWidth::Address20);
    let mut tx_col = FixedSizeBinaryColumn::new(FixedWidth::Hash32);
    match (&t14.columns[1], &t14.columns[2], &t14.columns[3]) {
        (Column::Text(w), Column::Text(a), Column::Text(h)) => {
            for r in [0usize, 5_000, 9_999] {
                u256_col.push_decimal_str(w.value_at(r)).unwrap();
                addr_col.push_hex(a.value_at(r)).unwrap();
                tx_col.push_hex(h.value_at(r)).unwrap();
            }
        }
        _ => panic!("expected Text columns"),
    }
    assert_eq!(
        u256_col.get(2).unwrap(),
        U256::from_decimal_str(&((1u128 << 100) + 9_999).to_string()).unwrap()
    );
    assert_eq!(addr_col.len(), 3);
    assert_eq!(tx_col.len(), 3);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn csv_preserves_trailing_quoted_empty_row_and_drops_blank_final_line() {
    use rulite_interchange::{ingest_csv_str, ingest_csv_str_with_refinements, RefinementKind};

    let dir = tmpdir("csv_trailing_quoted_empty");
    let store = Store::open(&dir.join("store")).unwrap();

    // Quoted empty 1-column trailing row must NOT be dropped (with or without trailing LF / CRLF).
    for (tid, name, csv) in [
        (1, "quoted_lf", "v\n\"\"\n"),
        (2, "quoted_eof", "v\n\"\""),
        (3, "quoted_crlf", "v\r\n\"\"\r\n"),
        (4, "quoted_then_blank", "v\n\"\"\n\n"),
    ] {
        ingest_csv_str(&store, tid, name, csv).unwrap();
        let t = store.reader().table(tid).unwrap();
        assert_eq!(t.rows(), 1, "case {name} must preserve quoted empty row");
        match &t.columns[0] {
            Column::Text(c) => assert_eq!(c.value_at(0), "", "case {name}"),
            other => panic!("case {name}: expected Text column, got {other:?}"),
        }
        // Fail-closed refinement checks must also see that trailing quoted empty row.
        assert!(
            ingest_csv_str_with_refinements(
                &store,
                tid + 100,
                &format!("bad_{name}"),
                csv,
                &[("v", RefinementKind::SafeInt53)],
            )
            .is_err(),
            "case {name}: SafeInt53 must reject trailing quoted empty row"
        );
        assert!(store.reader().table(tid + 100).is_none());
    }

    // Unquoted blank trailing line must still be dropped.
    ingest_csv_str(&store, 10, "blank_final", "v\n42\n\n").unwrap();
    let t10 = store.reader().table(10).unwrap();
    assert_eq!(t10.rows(), 1);
    assert_eq!(t10.columns[0].as_f64(), &[42.0]);

    // Header followed by unquoted blank line yields 0 rows.
    ingest_csv_str(&store, 11, "hdr_blank", "v\n\n").unwrap();
    assert_eq!(store.reader().table(11).unwrap().rows(), 0);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn csv_adversarial_quotes_headers_collisions_utf8_and_500_fuzz_sweep() {
    use rulite_interchange::{
        ingest_csv_file_with_refinements, ingest_csv_str, ingest_csv_str_with_refinements,
        FixedWidth, RefinementKind, MAX_SAFE_INT53,
    };

    let dir = tmpdir("csv_aggressive_matrix");
    let store = Store::open(&dir.join("store")).unwrap();

    // 1. Multi-column trailing empty/quoted rows, bare CR, escaped quotes, and UTF-8 / BOM / NUL.
    for (tid, name, csv, want_rows, want_first, want_second) in [
        (1, "multi_quoted", "a,b\n\"\",\"\"\n", 1, "", ""),
        (2, "multi_unquoted", "a,b\n,\n", 1, "", ""),
        (3, "multi_mixed_eof", "a,b\n1,\"\"", 1, "1", ""),
        (4, "bare_cr_quoted", "v\r\"\"\r", 1, "", ""),
        (5, "escaped_quote", "v\n\"\"\"\"\n", 1, "\"", ""),
        (
            6,
            "utf8_emoji_cjk",
            "a,b\n\"héllo, 🚀\",\"日本語\n行2\"\n",
            1,
            "héllo, 🚀",
            "日本語\n行2",
        ),
        (7, "quoted_then_crlf_blank", "v\r\n\"\"\r\n\r\n", 1, "", ""),
        (
            8,
            "multiline_escaped",
            "a,b\n\"x\"\"y\nz\",ok\n",
            1,
            "x\"y\nz",
            "ok",
        ),
    ] {
        ingest_csv_str(&store, tid, name, csv).unwrap();
        let t = store.reader().table(tid).unwrap();
        assert_eq!(t.rows(), want_rows, "case {name}");
        match &t.columns[0] {
            Column::Text(c) => assert_eq!(c.value_at(0), want_first, "case {name} col 0"),
            Column::F64(v) => {
                assert_eq!(v[0].to_string(), want_first, "case {name} col 0")
            }
            other => panic!("case {name} col 0 unexpected: {other:?}"),
        }
        if t.columns.len() > 1 {
            match &t.columns[1] {
                Column::Text(c) => assert_eq!(c.value_at(0), want_second, "case {name} col 1"),
                other => panic!("case {name} col 1 unexpected: {other:?}"),
            }
        }
    }

    // 2. Unterminated quotes across multiple lines report the starting row number.
    let unterm = ingest_csv_str(&store, 50, "unterm", "a,b\nok,1\n\"line1\nline2\nline3")
        .unwrap_err()
        .to_string();
    assert!(
        unterm.contains("row 3") && unterm.contains("unterminated"),
        "expected row 3 unterminated error, got: {unterm}"
    );
    assert!(store.reader().table(50).is_none());

    // 3. Duplicate CSV header fails closed with no partial table (even when refined!).
    let dup_hdr = ingest_csv_str_with_refinements(
        &store,
        51,
        "dup_hdr",
        "a,a\n1,9007199254740993\n",
        &[("a", RefinementKind::SafeInt53)],
    )
    .unwrap_err()
    .to_string();
    assert!(dup_hdr.contains("duplicate column"), "got: {dup_hdr}");
    assert!(store.reader().table(51).is_none());

    // 4. Existing table ID collision: failed refinement ingest must NOT corrupt or delete table 52.
    ingest_csv_str_with_refinements(
        &store,
        52,
        "original_good",
        "blk,wei\n100,999999999999999999999\n",
        &[
            ("blk", RefinementKind::SafeInt53),
            ("wei", RefinementKind::U256),
        ],
    )
    .unwrap();
    let bad_overwrite = ingest_csv_str_with_refinements(
        &store,
        52,
        "bad_overwrite",
        "blk,wei\n9007199254740993,1\n",
        &[
            ("blk", RefinementKind::SafeInt53),
            ("wei", RefinementKind::U256),
        ],
    );
    assert!(bad_overwrite.is_err());
    let preserved = store.reader().table(52).unwrap();
    assert_eq!(preserved.rows(), 1);
    assert_eq!(preserved.columns[0].as_f64(), &[100.0]);
    match &preserved.columns[1] {
        Column::Text(c) => assert_eq!(c.value_at(0), "999999999999999999999"),
        other => panic!("expected preserved Text column, got {other:?}"),
    }

    // 5. Refinement edge/DoS tokens: -0, +0, leading zeros, 1,000-digit integer, non-ASCII hex.
    let ok_zero_edges =
        "i,u\n-0,00000000000000000000000000000000000000000000000001\n+0,0\n00,000\n";
    ingest_csv_str_with_refinements(
        &store,
        53,
        "zero_edges",
        ok_zero_edges,
        &[
            ("i", RefinementKind::SafeInt53),
            ("u", RefinementKind::U256),
        ],
    )
    .unwrap();
    assert_eq!(store.reader().table(53).unwrap().rows(), 3);

    let huge_1000 = "9".repeat(1000);
    for (idx, bad) in [huge_1000.as_str(), "０x", "0x\u{00}", "NaN", "inf", "-inf"]
        .iter()
        .enumerate()
    {
        let tid = 600 + idx as u64;
        assert!(ingest_csv_str_with_refinements(
            &store,
            tid,
            "bad_i53_dos",
            &format!("v\n{bad}\n"),
            &[("v", RefinementKind::SafeInt53)],
        )
        .is_err());
        assert!(store.reader().table(tid).is_none());
        assert!(ingest_csv_str_with_refinements(
            &store,
            tid + 50,
            "bad_u256_dos",
            &format!("v\n{bad}\n"),
            &[("v", RefinementKind::U256)],
        )
        .is_err());
        assert!(store.reader().table(tid + 50).is_none());
    }

    // 6. FixedSizeBinary exact off-by-one widths, full-width Unicode digits, and embedded newline.
    let addr_39 = format!("0x{}", "a".repeat(39));
    let addr_41 = format!("0x{}", "a".repeat(41));
    let hash_63 = format!("0x{}", "b".repeat(63));
    let hash_65 = format!("0x{}", "b".repeat(65));
    let addr_fullwidth = format!("0x{}", "０".repeat(40));
    let addr_nl = format!("\"0x{}\n\"", "a".repeat(40));
    let addr_signed = format!("+0x{}", "a".repeat(40));
    for (idx, (width, bad)) in [
        (FixedWidth::Address20, addr_39.as_str()),
        (FixedWidth::Address20, addr_41.as_str()),
        (FixedWidth::Address20, addr_fullwidth.as_str()),
        (FixedWidth::Address20, addr_nl.as_str()),
        (FixedWidth::Address20, addr_signed.as_str()),
        (FixedWidth::Hash32, hash_63.as_str()),
        (FixedWidth::Hash32, hash_65.as_str()),
    ]
    .iter()
    .enumerate()
    {
        let tid = 700 + idx as u64;
        assert!(
            ingest_csv_str_with_refinements(
                &store,
                tid,
                "bad_fsb",
                &format!("h\n{bad}\n"),
                &[("h", RefinementKind::FixedSizeBinary(*width))],
            )
            .is_err(),
            "expected reject for {width:?}: {bad:?}"
        );
        assert!(store.reader().table(tid).is_none());
    }

    // 7. Late failure on row 10,000 in multi-column mixed refinement rolls back atomically.
    let mut late_fail = String::from("blk,wei,addr\n");
    for i in 0..9_999u64 {
        late_fail.push_str(&format!("{i},{i},0x{i:040x}\n"));
    }
    late_fail.push_str(&format!(
        "{},999,0x0000000000000000000000000000000000000000\n",
        MAX_SAFE_INT53 + 1
    ));
    let late_err = ingest_csv_str_with_refinements(
        &store,
        799,
        "late_fail_10k",
        &late_fail,
        &[
            ("blk", RefinementKind::SafeInt53),
            ("wei", RefinementKind::U256),
            (
                "addr",
                RefinementKind::FixedSizeBinary(FixedWidth::Address20),
            ),
        ],
    )
    .unwrap_err()
    .to_string();
    assert!(
        late_err.contains("row 10001") && late_err.contains("SafeInt53"),
        "expected row 10001 SafeInt53 error, got: {late_err}"
    );
    assert!(store.reader().table(799).is_none());

    // 8. File-backed wrapper: missing file and invalid UTF-8 bytes fail closed without committing.
    assert!(ingest_csv_file_with_refinements(
        &store,
        800,
        "missing_file",
        &dir.join("does_not_exist.csv"),
        &[],
    )
    .is_err());
    assert!(store.reader().table(800).is_none());

    let bad_utf8 = dir.join("bad_utf8.csv");
    std::fs::write(&bad_utf8, [b'v', b'\n', 0xff, 0xfe, b'\n']).unwrap();
    assert!(ingest_csv_file_with_refinements(
        &store,
        801,
        "bad_utf8",
        &bad_utf8,
        &[("v", RefinementKind::U256)],
    )
    .is_err());
    assert!(store.reader().table(801).is_none());

    // 9. Deterministic xorshift64 fuzz sweep (500 adversarial CSV payloads):
    //    zero panics, exact atomic visibility on Err vs Ok.
    let mut seed: u64 = 0x5EED_CAFE_BABE_1234;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let tokens = [
        "",
        "\"\"",
        "\"\"\"\"",
        "0",
        "-0",
        "42",
        "9007199254740992",
        "9007199254740993",
        "-9007199254740993",
        "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        "115792089237316195423570985008687907853269984665640564039457584007913129639936",
        "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045",
        "0xdeadbeef",
        "\"a,b\"",
        "\"a\nb\"",
        "\"unterm",
        "héllo",
        "🚀",
        "NaN",
        "inf",
    ];
    let seps = ["\n", "\r\n", "\r"];
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    for case_idx in 0..500u64 {
        let ncols = (next_u64() % 3 + 1) as usize;
        let nrows = (next_u64() % 5) as usize;
        let sep = seps[(next_u64() as usize) % seps.len()];
        let mut csv = (0..ncols)
            .map(|c| format!("c{c}"))
            .collect::<Vec<_>>()
            .join(",");
        csv.push_str(sep);
        for _ in 0..nrows {
            let mut row = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                let tok = tokens[(next_u64() as usize) % tokens.len()];
                row.push(tok);
            }
            csv.push_str(&row.join(","));
            if next_u64() % 4 != 0 {
                csv.push_str(sep);
            }
        }
        let kind = match next_u64() % 4 {
            0 => RefinementKind::SafeInt53,
            1 => RefinementKind::U256,
            2 => RefinementKind::FixedSizeBinary(FixedWidth::Address20),
            _ => RefinementKind::FixedSizeBinary(FixedWidth::Hash32),
        };
        let tid = 10_000 + case_idx;
        let res = ingest_csv_str_with_refinements(&store, tid, "fuzz", &csv, &[("c0", kind)]);
        match res {
            Ok(_) => {
                ok_count += 1;
                assert!(
                    store.reader().table(tid).is_some(),
                    "fuzz case {case_idx} Ok must commit table"
                );
            }
            Err(_) => {
                err_count += 1;
                assert!(
                    store.reader().table(tid).is_none(),
                    "fuzz case {case_idx} Err must not commit table for {csv:?}"
                );
            }
        }
    }
    assert!(
        ok_count > 0 && err_count > 0,
        "fuzz must hit both Ok and Err"
    );

    std::fs::remove_dir_all(dir).unwrap();
}
