//! Non-TPC analytical suite (#317): a compact set of analytical query
//! shapes *inspired by* the shape families in sqlbench-ds (multi-predicate
//! filters, grouped aggregates, distinct counts, one equi-join, ranked
//! top-N), restricted to the L3 subset of `rulite-sql`.
//!
//! This is NOT a TPC benchmark and makes no TPC claim: the dataset is a
//! small synthetic in-memory fixture, the queries are original to this
//! repo, and no TPC result is reported or implied. Every supported query
//! is checked for EXACT equality against real SQLite (rusqlite, bundled)
//! on identical data, following the project convention of integer-valued
//! numbers so f64 results are exact in both engines. Inspired shapes
//! that fall outside L3 are asserted to return `SqlError::Unsupported`
//! and are tallied explicitly — never silently skipped.

use rulite_sql::{ExecResult, SqlDb, SqlError, Value};

fn setup_sql() -> String {
    let mut s = String::new();
    s.push_str("CREATE TABLE sales (id INTEGER, region INTEGER, category INTEGER, customer INTEGER, amount INTEGER, qty INTEGER, status TEXT);\n");
    s.push_str("CREATE TABLE regions (k INTEGER, name TEXT, tier INTEGER);\n");
    // 48 sales rows: regions 0..3, categories 0..2, customers 0..7,
    // integer amounts; region key 4 in `regions` matches nothing.
    let statuses = ["paid", "unpaid", "pending"];
    let mut rows = Vec::new();
    for i in 0..48usize {
        rows.push(format!(
            "({},{},{},{},{},{},'{}')",
            i,
            i % 4,
            i % 3,
            i % 8,
            (i * 53) % 800 + 20,
            (i % 5) + 1,
            statuses[i % 3]
        ));
    }
    s.push_str(&format!("INSERT INTO sales VALUES {};\n", rows.join(",")));
    s.push_str("INSERT INTO regions VALUES (0,'north',0),(1,'south',0),(2,'east',1),(3,'west',1),(4,'orphan',2);\n");
    s
}

fn rulite_db() -> SqlDb {
    let mut db = SqlDb::new();
    db.execute_script(&setup_sql()).expect("rulite setup");
    db
}

fn sqlite_db() -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(&setup_sql()).unwrap();
    conn
}

fn sqlite_rows(conn: &rusqlite::Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let ncol = stmt.column_count();
    let rows = stmt
        .query_map([], |row| {
            let mut out = Vec::new();
            for i in 0..ncol {
                out.push(match row.get::<_, rusqlite::types::Value>(i)? {
                    rusqlite::types::Value::Integer(n) => Value::Num(n as f64),
                    rusqlite::types::Value::Real(x) => Value::Num(x),
                    rusqlite::types::Value::Text(t) => Value::Text(t),
                    rusqlite::types::Value::Null => Value::Null,
                    other => panic!("unexpected sqlite value {other:?}"),
                });
            }
            Ok(out)
        })
        .unwrap();
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

fn rulite_rows(db: &mut SqlDb, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(ExecResult::Rows(r)) => r,
        other => panic!("rulite failed on `{sql}`: {other:?}"),
    }
}

fn canon(rows: &[Vec<Value>]) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|x| match x {
                    Value::Num(n) => format!("N{n:?}"),
                    Value::Text(t) => format!("T{t}"),
                    Value::Null => "NULL".to_string(),
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    v.sort();
    v
}

/// (name, sql, has ORDER BY → compare ordered)
fn analytical_suite() -> Vec<(&'static str, &'static str, bool)> {
    vec![
        // A1: single-table multi-predicate WHERE (AND + BETWEEN + IN + =)
        ("A1-filter-agg", "SELECT COUNT(*), SUM(amount), AVG(amount) FROM sales WHERE amount BETWEEN 100 AND 600 AND region IN (0, 2) AND status = 'paid'", false),
        // A2: GROUP BY with COUNT(DISTINCT col)
        ("A2-group-distinct", "SELECT region, COUNT(*), COUNT(DISTINCT customer), SUM(qty) FROM sales GROUP BY region ORDER BY region", true),
        // A3: two-column GROUP BY + filter
        ("A3-group-two-col", "SELECT region, category, COUNT(*), SUM(amount) FROM sales WHERE status != 'unpaid' GROUP BY region, category ORDER BY region, category", true),
        // A4: single two-table inner equi-join + grouped aggregate
        ("A4-join-group", "SELECT name, COUNT(*), SUM(amount) FROM sales JOIN regions ON sales.region = regions.k WHERE tier = 1 GROUP BY name ORDER BY name", true),
        // A5: join + whole-table aggregates
        ("A5-join-agg", "SELECT COUNT(*), SUM(sales.amount), SUM(regions.tier) FROM sales JOIN regions ON region = k", false),
        // A6: ranked top-N (ORDER BY aggregate DESC + LIMIT)
        ("A6-topn", "SELECT category, SUM(amount) AS s FROM sales GROUP BY category ORDER BY s DESC, category LIMIT 2", true),
        // A7: row-level ORDER BY + LIMIT over a BETWEEN slice
        ("A7-rows-limit", "SELECT id, amount FROM sales WHERE amount BETWEEN 700 AND 820 ORDER BY amount DESC, id LIMIT 4", true),
        // A8: grouped MIN/MAX/AVG per status
        ("A8-group-minmax", "SELECT status, MIN(amount), MAX(amount), AVG(qty), COUNT(DISTINCT region) FROM sales GROUP BY status ORDER BY status", true),
    ]
}

/// Inspired shapes outside the L3 subset: must be UNSUPPORTED, tallied.
fn unsupported_suite() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "U1-left-join",
            "SELECT COUNT(*) FROM sales LEFT JOIN regions ON region = k",
        ),
        (
            "U2-having",
            "SELECT region, COUNT(*) FROM sales GROUP BY region HAVING COUNT(*) > 5",
        ),
        (
            "U3-union",
            "SELECT COUNT(*) FROM sales UNION SELECT COUNT(*) FROM regions",
        ),
        ("U4-window", "SELECT SUM(amount) OVER () FROM sales"),
        (
            "U5-subquery",
            "SELECT COUNT(*) FROM sales WHERE amount > (SELECT AVG(amount) FROM sales)",
        ),
        (
            "U6-or",
            "SELECT COUNT(*) FROM sales WHERE region = 1 OR category = 2",
        ),
    ]
}

#[test]
fn non_tpc_analytical_exact_vs_sqlite() {
    let mut db = rulite_db();
    let conn = sqlite_db();
    let suite = analytical_suite();
    assert!(
        suite.len() >= 5 && suite.len() <= 10,
        "suite must be 5–10 queries, has {}",
        suite.len()
    );
    let mut passed = 0usize;
    for (name, sql, ordered) in &suite {
        let want = sqlite_rows(&conn, sql);
        let got = rulite_rows(&mut db, sql);
        if *ordered {
            assert_eq!(got, want, "ordered mismatch {name}: {sql}");
        } else {
            assert_eq!(canon(&got), canon(&want), "multiset mismatch {name}: {sql}");
        }
        passed += 1;
    }
    println!(
        "Non-TPC analytical suite: {passed}/{} queries exact vs SQLite",
        suite.len()
    );
    assert_eq!(passed, suite.len());
}

#[test]
fn non_tpc_unsupported_shapes_tallied() {
    let mut db = rulite_db();
    let cases = unsupported_suite();
    let mut tally = 0usize;
    for (name, sql) in &cases {
        match db.execute(sql) {
            Err(SqlError::Unsupported(msg)) => {
                assert!(
                    !msg.is_empty(),
                    "UNSUPPORTED must name the construct {name}: {sql}"
                );
                tally += 1;
            }
            other => panic!("expected UNSUPPORTED for {name} `{sql}`, got {other:?}"),
        }
    }
    println!(
        "Non-TPC unsupported tally: {tally}/{} shapes UNSUPPORTED (L3 subset)",
        cases.len()
    );
    assert_eq!(tally, cases.len());
}
