//! F4 SQL-frontend test — APPROX_COUNT_DISTINCT (issue #6).
//!
//! This file is deliberately SEPARATE from `sqlite_parity.rs`: the
//! 228-statement parity suite asserts EXACT equality vs SQLite, and
//! an approximate function has no business in it. Here the reference
//! is the same database's own exact `COUNT(DISTINCT ...)` (through
//! rulite-sql itself, cross-checked in the parity suite against
//! SQLite), and the assertion is the F4 error bound (< 2%), never
//! equality.

use rulite_sql::{ExecResult, SqlDb, Value};

fn build_db(n: usize) -> SqlDb {
    let mut db = SqlDb::new();
    db.execute("CREATE TABLE t (id INTEGER, cat INTEGER, amount REAL, city TEXT)")
        .unwrap();
    // Insert in batches of 1,000 VALUES rows. Deterministic data:
    // cat has 16 distinct values, amount 10,000, city 50.
    let cities: Vec<String> = (0..50).map(|i| format!("City{i:02}")).collect();
    let mut batch: Vec<String> = Vec::new();
    for i in 0..n {
        batch.push(format!(
            "({i}, {}, {}, '{}')",
            i % 16,
            1 + (i * 37) % 10_000,
            cities[i % 50]
        ));
        if batch.len() == 1_000 || i + 1 == n {
            db.execute(&format!("INSERT INTO t VALUES {}", batch.join(",")))
                .unwrap();
            batch.clear();
        }
    }
    db
}

fn num(db: &mut SqlDb, sql: &str) -> f64 {
    match db.execute(sql).unwrap() {
        ExecResult::Rows(rows) => match &rows[0][0] {
            Value::Num(v) => *v,
            other => panic!("expected Num for {sql}, got {other:?}"),
        },
        other => panic!("expected Rows for {sql}, got {other:?}"),
    }
}

#[test]
fn approx_count_distinct_within_bound_and_exact_stays_exact() {
    let n = 100_000;
    let mut db = build_db(n);
    for (col, exact_want) in [("cat", 16.0), ("amount", 10_000.0), ("city", 50.0)] {
        let exact = num(&mut db, &format!("SELECT COUNT(DISTINCT {col}) FROM t"));
        assert_eq!(
            exact, exact_want,
            "exact COUNT(DISTINCT {col}) must stay exact"
        );
        let approx = num(
            &mut db,
            &format!("SELECT APPROX_COUNT_DISTINCT({col}) FROM t"),
        );
        let rel = (approx - exact).abs() / exact;
        println!(
            "APPROX_COUNT_DISTINCT({col}): exact={exact} approx={approx:.1} rel_err={:.4}%",
            rel * 100.0
        );
        assert!(rel < 0.02, "{col}: rel error {rel} >= 2%");
        assert_ne!(
            approx, exact,
            "{col}: approx must be an estimate, not the exact path in disguise (cat/amount scale)"
        );
    }
    // WHERE-filtered selection: approx tracks the exact count of the
    // selection (cat = 3 → amount distinct within that slice).
    let exact = num(
        &mut db,
        "SELECT COUNT(DISTINCT amount) FROM t WHERE cat = 3",
    );
    let approx = num(
        &mut db,
        "SELECT APPROX_COUNT_DISTINCT(amount) FROM t WHERE cat = 3",
    );
    let rel = (approx - exact).abs() / exact;
    println!(
        "filtered: exact={exact} approx={approx:.1} rel_err={:.4}%",
        rel * 100.0
    );
    assert!(rel < 0.02, "filtered rel error {rel} >= 2%");
    // Empty selection: HLL of nothing is 0 (exact COUNT DISTINCT is 0 too).
    assert_eq!(
        num(
            &mut db,
            "SELECT APPROX_COUNT_DISTINCT(amount) FROM t WHERE cat = 99"
        ),
        0.0
    );
    // The DISTINCT keyword inside the approx function is not a
    // spelling we accept — one name, one meaning.
    assert!(db
        .execute("SELECT APPROX_COUNT_DISTINCT(DISTINCT amount) FROM t")
        .is_err());
    // And the approx name does not leak into the exact aggregate set.
    assert!(db.execute("SELECT APPROX_SUM(amount) FROM t").is_err());
}
