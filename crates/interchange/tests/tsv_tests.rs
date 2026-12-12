//! TSV ingest acceptance tests (issue #130): the PostgreSQL
//! COPY-style dialect behind the NHTSA vPIC dump.
//!
//! The oracle is cell-by-cell parity against the source text — the
//! same gate the Phase 1 spike ran over all 113 vPIC tables
//! (2,421,618 rows, 0 diffs). The sample below is vPIC-shaped on
//! purpose: a `#id` header, a literal `\N`, an empty field, and a
//! text value containing `"` characters (the case CSV quote handling
//! silently corrupts).

use std::path::PathBuf;

use rulite_interchange::{ingest_tsv_file, ingest_tsv_str};
use rulite_store::{ColKind, Column, Store};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-ix-tsv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Render a stored table back to a string matrix: f64 cells as
/// integers when integral (the vPIC id columns), text verbatim.
fn matrix(store: &Store, id: u64) -> (Vec<String>, Vec<Vec<String>>) {
    let t = store.reader().table(id).unwrap();
    let names = t.defs.iter().map(|d| d.name.clone()).collect();
    let mut cols: Vec<Vec<String>> = Vec::new();
    for col in t.columns.iter() {
        match col {
            Column::F64(v) => cols.push(
                v.iter()
                    .map(|&x| {
                        if x == x.trunc() && x.abs() < 1e15 {
                            format!("{}", x as i64)
                        } else {
                            format!("{x}")
                        }
                    })
                    .collect(),
            ),
            Column::Text(tc) => cols.push(tc.decode_all()),
            Column::Vector(_) => panic!("unexpected vector column"),
        }
    }
    let rows = (0..t.rows())
        .map(|r| cols.iter().map(|c| c[r].clone()).collect())
        .collect();
    (names, rows)
}

const WMI_SAMPLE: &str = "#id\twmi\tmanufacturerid\ttrucktypeid\tname\n\
    1\t1HG\t544\t\\N\tHonda\n\
    2\t5YJ\t977\t2\tTesla\n\
    3\tZMA\t123\t\\N\t\"ZMA\" Inc. (Russia)\n";

#[test]
fn vpic_shaped_sample_cell_parity() {
    let dir = tmpdir("parity");
    let store = Store::open(&dir).unwrap();
    ingest_tsv_str(&store, 1, "wmi", WMI_SAMPLE).unwrap();

    let (names, rows) = matrix(&store, 1);
    // '#' stripped from the header's first column name.
    assert_eq!(
        names,
        ["id", "wmi", "manufacturerid", "trucktypeid", "name"]
    );
    // Every cell verbatim: the literal \N is stored as the two
    // characters it is in the file, and the quotes in the
    // manufacturer name survive untouched (no CSV quote handling).
    assert_eq!(
        rows,
        [
            ["1", "1HG", "544", "\\N", "Honda"],
            ["2", "5YJ", "977", "2", "Tesla"],
            ["3", "ZMA", "123", "\\N", "\"ZMA\" Inc. (Russia)"],
        ]
    );

    // Whole-column inference, identical to CSV ingest: id and
    // manufacturerid are all-numeric -> f64; trucktypeid contains a
    // \N so it lands as TEXT (values still exact).
    let t = store.reader().table(1).unwrap();
    let kinds: Vec<ColKind> = t.defs.iter().map(|d| d.kind).collect();
    assert_eq!(
        kinds,
        [
            ColKind::F64,
            ColKind::Text,
            ColKind::F64,
            ColKind::Text,
            ColKind::Text
        ]
    );
}

#[test]
fn wrong_field_count_error_carries_row_number() {
    let dir = tmpdir("badrow");
    let store = Store::open(&dir).unwrap();
    let text = "#id\tname\n1\tA\n2\n";
    let err = ingest_tsv_str(&store, 1, "t", text).unwrap_err();
    assert!(
        err.to_string().contains("row 3"),
        "error should name the 1-based file row: {err}"
    );
}

#[test]
fn empty_input_and_empty_column_name_are_errors() {
    let dir = tmpdir("empty");
    let store = Store::open(&dir).unwrap();
    assert!(ingest_tsv_str(&store, 1, "t", "").is_err());
    assert!(ingest_tsv_str(&store, 2, "t", "#\tname\n1\tA\n").is_err());
}

#[test]
fn header_only_table_lands_empty() {
    let dir = tmpdir("headeronly");
    let store = Store::open(&dir).unwrap();
    ingest_tsv_str(&store, 1, "t", "#id\tname\n").unwrap();
    let t = store.reader().table(1).unwrap();
    assert_eq!(t.rows(), 0);
    assert_eq!(t.defs.len(), 2);
}

#[test]
fn ingest_tsv_file_round_trip() {
    let dir = tmpdir("file");
    let path = dir.join("wmi.tsv");
    std::fs::write(&path, WMI_SAMPLE).unwrap();
    let store = Store::open(&dir.join("store")).unwrap();
    ingest_tsv_file(&store, 7, "wmi", &path).unwrap();
    let (_, rows) = matrix(&store, 7);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0][1], "1HG");
}

#[test]
fn quality_duplicate_headers() {
    let path = tmpdir("duplicate");
    let store = Store::open(&path).unwrap();
    let epoch = store.epoch();
    assert!(ingest_tsv_str(&store, 1, "t", "#a\ta\n1\t2").is_err());
    assert!(rulite_interchange::ingest_csv_str(&store, 1, "t", "a,a\n1,2").is_err());
    assert_eq!(store.epoch(), epoch);
    std::fs::remove_dir_all(path).unwrap();
}
