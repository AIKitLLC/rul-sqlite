//! Integration tests for feature-gated read-only SQLite bulk import (#229 Part 2).
#![cfg(all(feature = "import-sqlite", not(target_arch = "wasm32")))]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rulite_columns::gen_text_dataset;
use rulite_interchange::{import_sqlite_table, ingest_csv_file, list_sqlite_tables, IxError};
use rulite_store::{ColKind, Column, Store};
use rusqlite::{params, Connection};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

fn tmpdir(tag: &str) -> PathBuf {
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("rulite-sqlite-ix-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn dir_entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn sqlite_import_parity_types_unicode_and_special_table_names() {
    let dir = tmpdir("parity");
    let db_path = dir.join("sample.db");
    let special_table = "order items";
    let injection_table = "a\"b; DROP TABLE keep; --";

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE keep (id INTEGER);
             INSERT INTO keep VALUES (42);
             CREATE TABLE \"order items\" (
                 id INTEGER,
                 qty INT,
                 price REAL,
                 city TEXT,
                 note VARCHAR(64)
             );
             CREATE TABLE \"a\"\"b; DROP TABLE keep; --\" (
                 k INTEGER,
                 label TEXT
             );",
        )
        .unwrap();

        let cities = ["Zürich", "", "São Paulo", "東京", "a,\"b\nc"];
        let mut stmt = conn
            .prepare("INSERT INTO \"order items\" VALUES (?1, ?2, ?3, ?4, ?5)")
            .unwrap();
        for i in 0..200i64 {
            let price = if i == 0 {
                -0.0_f64
            } else {
                (i as f64) * 1.25 - 10.5
            };
            let city = cities[(i as usize) % cities.len()];
            let note = format!("note-{i}");
            stmt.execute(params![i, i * 3, price, city, note]).unwrap();
        }
        drop(stmt);
        conn.execute(
            "INSERT INTO \"a\"\"b; DROP TABLE keep; --\" VALUES (?1, ?2)",
            params![7i64, "safe"],
        )
        .unwrap();
    }

    let tables = list_sqlite_tables(&db_path).unwrap();
    assert_eq!(tables, vec![injection_table, "keep", special_table]);

    let store = Store::open(&dir.join("store")).unwrap();
    let epoch_before = store.epoch();
    let epoch_after = import_sqlite_table(&store, 1, "order_items", &db_path, special_table)
        .expect("import special table");
    assert_eq!(epoch_after, epoch_before + 1);
    assert_eq!(store.epoch(), epoch_after);

    let imported = store.reader().table(1).unwrap();
    assert_eq!(imported.rows(), 200);
    assert_eq!(
        imported
            .defs
            .iter()
            .map(|d| (d.name.as_str(), d.kind))
            .collect::<Vec<_>>(),
        vec![
            ("id", ColKind::F64),
            ("qty", ColKind::F64),
            ("price", ColKind::F64),
            ("city", ColKind::Text),
            ("note", ColKind::Text),
        ]
    );

    // Bit-exact -0.0 preservation and numeric/text parity vs independent SQLite read.
    assert_eq!(
        imported.columns[2].as_f64()[0].to_bits(),
        (-0.0_f64).to_bits()
    );
    let conn = Connection::open(&db_path).unwrap();
    let (scnt, ssum, smin, smax): (i64, f64, f64, f64) = conn
        .query_row(
            "SELECT COUNT(*), SUM(price), MIN(price), MAX(price) FROM \"order items\"",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    let prices = imported.columns[2].as_f64();
    let sum: f64 = prices.iter().sum();
    let min = prices.iter().copied().fold(f64::INFINITY, f64::min);
    let max = prices.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    assert_eq!(prices.len() as i64, scnt);
    assert_eq!(sum.to_bits(), ssum.to_bits());
    assert_eq!(min.to_bits(), smin.to_bits());
    assert_eq!(max.to_bits(), smax.to_bits());

    let cities = ["Zürich", "", "São Paulo", "東京", "a,\"b\nc"];
    match &imported.columns[3] {
        Column::Text(tc) => {
            for i in 0..200 {
                assert_eq!(tc.value_at(i), cities[i % cities.len()]);
            }
        }
        _ => panic!("city must be TEXT"),
    }

    // Quoted/injection table name imports cleanly and `keep` remains intact.
    import_sqlite_table(&store, 2, "quoted", &db_path, injection_table).unwrap();
    let q = store.reader().table(2).unwrap();
    assert_eq!(q.rows(), 1);
    assert_eq!(q.columns[0].as_f64(), &[7.0]);
    match &q.columns[1] {
        Column::Text(tc) => assert_eq!(tc.value_at(0), "safe"),
        _ => panic!("label must be TEXT"),
    }
    let keep_val: i64 = conn
        .query_row("SELECT id FROM keep", [], |r| r.get(0))
        .unwrap();
    assert_eq!(keep_val, 42);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_import_is_read_only_and_source_file_is_byte_identical() {
    let dir = tmpdir("readonly");
    let db_dir = dir.join("db");
    std::fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("source.db");

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE items (id INTEGER, score REAL, name TEXT);
             INSERT INTO items VALUES (1, 9.5, 'alpha'), (2, 4.25, 'beta');",
        )
        .unwrap();
    }

    let bytes_before = std::fs::read(&db_path).unwrap();
    let entries_before = dir_entries(&db_dir);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&db_path).unwrap().permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&db_path, perms).unwrap();
    }

    let store = Store::open(&dir.join("store")).unwrap();
    assert_eq!(list_sqlite_tables(&db_path).unwrap(), vec!["items"]);
    import_sqlite_table(&store, 1, "items", &db_path, "items").unwrap();
    assert_eq!(store.reader().rows(1), Some(2));

    let bytes_after = std::fs::read(&db_path).unwrap();
    let entries_after = dir_entries(&db_dir);
    assert_eq!(
        bytes_before, bytes_after,
        "source .db must be byte-identical"
    );
    assert_eq!(
        entries_before, entries_after,
        "no sidecar -wal/-shm/-journal files may be created"
    );

    // Non-existent path must fail cleanly and must not create a file.
    let missing_path = db_dir.join("does_not_exist.db");
    let err = import_sqlite_table(&store, 2, "missing", &missing_path, "items").unwrap_err();
    assert!(matches!(err, IxError::Format(_)), "unexpected err: {err}");
    assert!(!missing_path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&db_path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&db_path, perms).unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_import_rejects_missing_blob_null_mismatch_and_supports_empty_table() {
    let dir = tmpdir("errors");
    let db_path = dir.join("cases.db");

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE empty_tbl (id INTEGER, amount REAL, tag TEXT);
             CREATE TABLE blob_empty (id INTEGER, payload BLOB);
             CREATE TABLE blob_filled (id INTEGER, payload BLOB);
             INSERT INTO blob_filled VALUES (1, X'010203');
             CREATE TABLE dynamic_blob (id INTEGER, note TEXT);
             INSERT INTO dynamic_blob VALUES (1, 'ok'), (2, X'DEADBEEF');
             CREATE TABLE null_int (id INTEGER, amount INTEGER);
             INSERT INTO null_int VALUES (1, 10), (2, NULL);
             CREATE TABLE null_real (id INTEGER, score REAL);
             INSERT INTO null_real VALUES (1, NULL);
             CREATE TABLE null_text (id INTEGER, city TEXT);
             INSERT INTO null_text VALUES (1, 'Paris'), (2, NULL);
             CREATE TABLE untyped_tbl (x);
             CREATE TABLE bad_num (id INTEGER);
             INSERT INTO bad_num VALUES ('oops');
             CREATE TABLE bad_real (score REAL);
             INSERT INTO bad_real VALUES ('oops');
             CREATE TABLE bad_col_name (\"order note\" TEXT);",
        )
        .unwrap();
    }

    let store = Store::open(&dir.join("store")).unwrap();

    // Empty table with valid schema succeeds with 0 rows.
    import_sqlite_table(&store, 1, "empty_tbl", &db_path, "empty_tbl").unwrap();
    let empty = store.reader().table(1).unwrap();
    assert_eq!(empty.rows(), 0);
    assert_eq!(empty.defs.len(), 3);
    let epoch = store.epoch();

    // Missing table -> IxError::Format, epoch unchanged, table ID free.
    let err = import_sqlite_table(&store, 2, "nope", &db_path, "missing_tbl").unwrap_err();
    assert!(
        matches!(err, IxError::Format(ref m) if m.contains("not found")),
        "{err}"
    );
    assert_eq!(store.epoch(), epoch);
    assert!(store.reader().table(2).is_none());

    // Declared BLOB (empty and populated) and dynamic BLOB cell -> IxError::Format.
    for tbl in ["blob_empty", "blob_filled", "dynamic_blob"] {
        let err = import_sqlite_table(&store, 2, "bad", &db_path, tbl).unwrap_err();
        assert!(
            matches!(err, IxError::Format(ref m) if m.contains("BLOB")),
            "{tbl}: {err}"
        );
        assert_eq!(store.epoch(), epoch);
        assert!(store.reader().table(2).is_none());
    }

    // NULL in INTEGER, REAL, TEXT -> IxError::Format naming row + column.
    for (tbl, expected_col, expected_row) in [
        ("null_int", "amount", "row 2"),
        ("null_real", "score", "row 1"),
        ("null_text", "city", "row 2"),
    ] {
        let err = import_sqlite_table(&store, 2, "bad", &db_path, tbl).unwrap_err();
        assert!(
            matches!(
                err,
                IxError::Format(ref m)
                    if m.contains("null values unsupported")
                        && m.contains(expected_col)
                        && m.contains(expected_row)
            ),
            "{tbl}: {err}"
        );
        assert_eq!(store.epoch(), epoch);
        assert!(store.reader().table(2).is_none());
    }

    // Unsupported declared type and dynamic typing mismatches.
    // Note: SQLite TEXT affinity coerces numeric literals to TEXT on insert,
    // so only NULL/BLOB (tested above) appear as non-TEXT cells in a TEXT column.
    for tbl in ["untyped_tbl", "bad_num", "bad_real"] {
        let err = import_sqlite_table(&store, 2, "bad", &db_path, tbl).unwrap_err();
        assert!(matches!(err, IxError::Format(_)), "{tbl}: {err}");
        assert_eq!(store.epoch(), epoch);
        assert!(store.reader().table(2).is_none());
    }

    // NUL byte in identifier rejected cleanly.
    let err = import_sqlite_table(&store, 2, "bad", &db_path, "foo\0bar").unwrap_err();
    assert!(matches!(err, IxError::Format(_)), "{err}");
    assert_eq!(store.epoch(), epoch);

    // SQLite column name violating store's [A-Za-z0-9_-]+ rule fails cleanly.
    let err = import_sqlite_table(&store, 2, "bad", &db_path, "bad_col_name").unwrap_err();
    assert!(matches!(err, IxError::Store(_)), "{err}");
    assert_eq!(store.epoch(), epoch);
    assert!(store.reader().table(2).is_none());

    // Existing destination table ID cannot be overwritten.
    assert!(import_sqlite_table(&store, 1, "dup", &db_path, "empty_tbl").is_err());
    assert_eq!(store.epoch(), epoch);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_import_vs_csv_ingest_timing_report() {
    let n = 20_000usize;
    let dir = tmpdir("timing");
    let db_path = dir.join("events.db");
    let csv_path = dir.join("events.csv");

    let ds = gen_text_dataset(n);
    let cities = ds.city.decode_all();
    let statuses = ds.status.decode_all();

    let mut csv = String::with_capacity(n * 40);
    csv.push_str("id,category,amount,city,status\n");
    for i in 0..n {
        csv.push_str(&format!(
            "{},{},{},{},{}\n",
            ds.base.id[i] as i64,
            ds.base.category[i] as i64,
            ds.base.amount[i] as i64,
            cities[i],
            statuses[i]
        ));
    }
    std::fs::write(&csv_path, &csv).unwrap();

    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE events (id INTEGER, category INTEGER, amount INTEGER, city TEXT, status TEXT);",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        {
            let mut stmt = tx
                .prepare("INSERT INTO events VALUES (?1, ?2, ?3, ?4, ?5)")
                .unwrap();
            for i in 0..n {
                stmt.execute(params![
                    ds.base.id[i] as i64,
                    ds.base.category[i] as i64,
                    ds.base.amount[i] as i64,
                    &cities[i],
                    &statuses[i]
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    let db_bytes = std::fs::metadata(&db_path).unwrap().len();
    let csv_bytes = std::fs::metadata(&csv_path).unwrap().len();

    let s_sqlite = Store::open(&dir.join("s_sqlite")).unwrap();
    let t0 = Instant::now();
    import_sqlite_table(&s_sqlite, 1, "events", &db_path, "events").unwrap();
    let sqlite_ms = t0.elapsed().as_secs_f64() * 1_000.0;

    let s_csv = Store::open(&dir.join("s_csv")).unwrap();
    let t1 = Instant::now();
    ingest_csv_file(&s_csv, 1, "events", &csv_path).unwrap();
    let csv_ms = t1.elapsed().as_secs_f64() * 1_000.0;

    let t_sqlite = s_sqlite.reader().table(1).unwrap();
    let t_csv = s_csv.reader().table(1).unwrap();
    assert_eq!(t_sqlite.rows(), n);
    assert_eq!(t_csv.rows(), n);
    assert_eq!(
        t_sqlite.checksum(),
        t_csv.checksum(),
        "SQLite and CSV imports must produce identical store checksums"
    );

    eprintln!(
        "ingest_timing rows={n} sqlite_bytes={db_bytes} csv_bytes={csv_bytes} sqlite_ms={sqlite_ms:.2} ({:.0} rows/s) csv_ms={csv_ms:.2} ({:.0} rows/s)",
        n as f64 / (sqlite_ms / 1_000.0),
        n as f64 / (csv_ms / 1_000.0),
    );

    std::fs::remove_dir_all(dir).unwrap();
}
