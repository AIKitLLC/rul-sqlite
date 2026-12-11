//! L1 edge cases: exact equality vs SQLite (rusqlite, in-memory) on
//! a small hand-built text table covering the cases the 1M-row
//! harness gates cannot isolate: empty string, unicode (incl. a
//! case-differing probe that must NOT match), a duplicate-heavy
//! column, values missing from the dictionary, empty IN lists.

use rulite_engine::{Agg, Dataset, TextColumn, TextDataset, TextEngine, COL_CITY, COL_STATUS};
use rusqlite::{params, Connection};

const CITIES: [&str; 10] = [
    "",
    "Zürich",
    "Zürich",
    "Đà Nẵng",
    "",
    "☕ville",
    "Zürich",
    "Oslo",
    "Oslo",
    "Zürich",
];
const STATUSES: [&str; 10] = [
    "paid", "paid", "paid", "paid", "paid", "paid", "paid", "paid", "paid", "unpaid",
];

fn build() -> (TextEngine, Connection) {
    let n = CITIES.len();
    let base = Dataset {
        n,
        id: (0..n).map(|i| i as f64).collect(),
        category: vec![0.0; n],
        amount: (0..n).map(|i| (i as f64 + 1.0) * 10.0).collect(),
    };
    let engine = TextEngine::new(TextDataset {
        base,
        city: TextColumn::from_strs(&CITIES),
        status: TextColumn::from_strs(&STATUSES),
    });
    let conn = Connection::open_in_memory().expect("sqlite mem");
    conn.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, city TEXT NOT NULL, status TEXT NOT NULL, amount REAL NOT NULL);",
    )
    .expect("schema");
    for i in 0..n {
        conn.execute(
            "INSERT INTO t(id, city, status, amount) VALUES (?1, ?2, ?3, ?4)",
            params![i as i64, CITIES[i], STATUSES[i], (i as f64 + 1.0) * 10.0],
        )
        .expect("insert");
    }
    (engine, conn)
}

fn sqlite_agg(
    conn: &Connection,
    col: &str,
    value: &str,
) -> (i64, Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let sql = format!("SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM t WHERE {col} = ?1");
    conn.query_row(&sql, params![value], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .expect("sqlite agg")
}

#[test]
fn equality_all_aggs_exact_incl_edges() {
    let (e, conn) = build();
    // present values, empty string, unicode — and probes that must
    // NOT match: a missing value and a case-differing value (L1
    // equality is exact; case-insensitive compare is unsupported,
    // never silently folded).
    for probe in [
        "",
        "Zürich",
        "Đà Nẵng",
        "☕ville",
        "Oslo",
        "missing",
        "zürich",
        "ZÜRICH",
    ] {
        let (c, s, mn, mx, av) = sqlite_agg(&conn, "city", probe);
        assert_eq!(
            e.text_eq_agg(COL_CITY, probe, Agg::Count),
            Some(c as f64),
            "count {probe:?}"
        );
        assert_eq!(e.text_eq_agg(COL_CITY, probe, Agg::Sum), s, "sum {probe:?}");
        assert_eq!(
            e.text_eq_agg(COL_CITY, probe, Agg::Min),
            mn,
            "min {probe:?}"
        );
        assert_eq!(
            e.text_eq_agg(COL_CITY, probe, Agg::Max),
            mx,
            "max {probe:?}"
        );
        assert_eq!(
            e.text_eq_agg(COL_CITY, probe, Agg::Avg),
            av,
            "avg {probe:?}"
        );
        let glue = e.text_eq_agg_glue(COL_CITY, probe);
        assert_eq!(glue.count, c, "glue count {probe:?}");
        assert_eq!(glue.avg(), av, "glue avg {probe:?}");
    }
    // duplicate-heavy column: 9 of 10 rows share one status
    let (c, s, ..) = sqlite_agg(&conn, "status", "paid");
    assert_eq!(c, 9);
    assert_eq!(e.text_eq_agg(COL_STATUS, "paid", Agg::Count), Some(9.0));
    assert_eq!(e.text_eq_agg(COL_STATUS, "paid", Agg::Sum), s);
}

#[test]
fn in_filter_exact_incl_edges() {
    let (e, conn) = build();
    for values in [
        vec!["Zürich", "Oslo"],
        vec!["missing"],
        vec![],
        vec!["", "☕ville"],
        vec!["Zürich", "missing", "Đà Nẵng"],
    ] {
        let (c, s, mn, mx, av) = if values.is_empty() {
            (0, None, None, None, None) // SQLite has no IN (); empty = empty selection
        } else {
            let ph = values
                .iter()
                .enumerate()
                .map(|(i, _)| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM t WHERE city IN ({ph})");
            let ps: Vec<&dyn rusqlite::ToSql> =
                values.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
            conn.query_row(&sql, &ps[..], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .expect("sqlite in")
        };
        assert_eq!(
            e.text_in_agg(COL_CITY, &values, Agg::Count),
            Some(c as f64),
            "count {values:?}"
        );
        assert_eq!(
            e.text_in_agg(COL_CITY, &values, Agg::Sum),
            s,
            "sum {values:?}"
        );
        assert_eq!(
            e.text_in_agg(COL_CITY, &values, Agg::Min),
            mn,
            "min {values:?}"
        );
        assert_eq!(
            e.text_in_agg(COL_CITY, &values, Agg::Max),
            mx,
            "max {values:?}"
        );
        assert_eq!(
            e.text_in_agg(COL_CITY, &values, Agg::Avg),
            av,
            "avg {values:?}"
        );
    }
}

#[test]
fn group_by_and_point_exact() {
    let (e, conn) = build();
    for (col, name) in [(COL_CITY, "city"), (COL_STATUS, "status")] {
        let sql =
            format!("SELECT {name}, COUNT(*), SUM(amount) FROM t GROUP BY {name} ORDER BY {name}");
        let mut stmt = conn.prepare(&sql).expect("prep");
        let sq: Vec<(String, i64, f64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("q")
            .collect::<Result<_, _>>()
            .expect("rows");
        drop(stmt);
        assert_eq!(e.text_group_by(col), sq, "group by {name}");
    }
    // point lookup: first row (smallest id) carrying the key
    for probe in ["", "Zürich", "Đà Nẵng", "☕ville", "Oslo", "missing"] {
        let sq: Option<(i64, f64)> = conn
            .query_row(
                "SELECT id, amount FROM t WHERE city = ?1 ORDER BY id LIMIT 1",
                params![probe],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let got = e
            .text_point(COL_CITY, probe)
            .map(|(row, amt)| (row as i64, amt));
        assert_eq!(got, sq, "point {probe:?}");
        // rows-for-key count matches SQLite
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM t WHERE city = ?1",
                params![probe],
                |r| r.get(0),
            )
            .expect("cnt");
        assert_eq!(
            e.text_rows(COL_CITY, probe).len() as i64,
            cnt,
            "rows {probe:?}"
        );
    }
}

#[test]
fn unsupported_ops_return_errors() {
    let (e, _conn) = build();
    assert!(e.text_like_agg(COL_CITY, "Zür%", Agg::Count).is_err());
    assert!(e.text_substring_agg(COL_CITY, "ür", Agg::Count).is_err());
    assert!(e.text_ilike_agg(COL_CITY, "zürich", Agg::Count).is_err());
}
