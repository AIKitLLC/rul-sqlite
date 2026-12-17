//! L3 parity suite: the SAME statements run against rulite-sql and
//! real SQLite (rusqlite, bundled) on identical data; results must be
//! exactly equal — ordered comparison where the statement has an
//! ORDER BY (flagged per statement), multiset comparison otherwise.
//!
//! Data follows the project convention: integer-valued numbers, so
//! f64 results are exact in both engines (see crates/sql docs).
//! Float caveat: none for this data — SUMs are integers < 2^53 and
//! AVG is the same exact sum divided by the same count in both
//! engines. Non-integer data is out of the project's exactness
//! convention and is not claimed here.

use rulite_sql::{ExecResult, SqlDb, SqlError, Value};

const CITIES: [&str; 5] = ["Oslo", "Zürich", "", "New York", "Đà Nẵng"];
const STATUSES: [&str; 3] = ["paid", "unpaid", "pending"];

fn setup_sql() -> String {
    let mut s = String::new();
    s.push_str("CREATE TABLE events (id INTEGER, category INTEGER, amount INTEGER, bucket INTEGER, city TEXT, status TEXT);\n");
    s.push_str("CREATE TABLE dim (k INTEGER, bonus INTEGER, tier INTEGER, label TEXT);\n");
    s.push_str("CREATE TABLE facts (bucket INTEGER, score INTEGER);\n");
    s.push_str("CREATE TABLE empty_t (id INTEGER, amount INTEGER, city TEXT);\n");
    // 60 events: categories 0..3, buckets 0..4, amounts integer cents.
    let mut rows = Vec::new();
    for i in 0..60usize {
        rows.push(format!(
            "({},{},{},{},'{}','{}')",
            i,
            i % 4,
            (i * 37) % 900 + 10,
            i % 5,
            CITIES[i % 5],
            STATUSES[i % 3]
        ));
    }
    s.push_str(&format!("INSERT INTO events VALUES {};\n", rows.join(",")));
    // dim keys 0..4: key 4 matches no event (inner join drops it).
    s.push_str("INSERT INTO dim VALUES (0,10,0,'alpha'),(1,20,0,'beta'),(2,30,1,'gamma'),(3,40,1,'delta'),(4,50,2,'orphan');\n");
    // facts: duplicate buckets on the right side too (fan-out).
    s.push_str("INSERT INTO facts VALUES (0,5),(0,7),(1,11),(2,13),(2,17),(2,19),(4,23),(9,29);\n");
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

/// (sql, has ORDER BY → compare ordered)
fn positive_suite() -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = Vec::new();
    let mut add = |sql: &str, ordered: bool| v.push((sql.to_string(), ordered));

    // --- aggregates × predicates (single table) ---
    let aggs = [
        "COUNT(*)",
        "COUNT(amount)",
        "SUM(amount)",
        "MIN(amount)",
        "MAX(amount)",
        "AVG(amount)",
        "COUNT(DISTINCT category)",
        "COUNT(DISTINCT city)",
    ];
    let wheres = [
        "",
        " WHERE amount > 400",
        " WHERE amount >= 400",
        " WHERE amount < 200",
        " WHERE amount <= 200",
        " WHERE amount = 410",
        " WHERE amount != 410",
        " WHERE category = 2",
        " WHERE category IN (1, 3)",
        " WHERE category IN (7)",
        " WHERE amount BETWEEN 300 AND 600",
        " WHERE amount > 100 AND category = 1 AND id < 50",
        " WHERE city = 'Oslo'",
        " WHERE city = ''",
        " WHERE city IN ('Oslo', 'Zürich', 'Nowhere')",
        " WHERE city IN ()",
        " WHERE status != 'paid'",
        " WHERE city = 'Oslo' AND amount >= 500",
        " WHERE status = 'paid' AND city IN ('Oslo', 'New York') AND amount BETWEEN 50 AND 950",
        " WHERE amount > 999999",
        " WHERE city BETWEEN 'A' AND 'P'",
        " WHERE 400 < amount",
    ];
    for a in aggs {
        for w in wheres {
            add(&format!("SELECT {a} FROM events{w}"), false);
        }
    }
    // combined aggregates in one statement
    add(
        "SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events",
        false,
    );
    add(
        "SELECT COUNT(*), SUM(amount) FROM events WHERE city = 'Zürich' AND category IN (0, 2)",
        false,
    );
    add("SELECT MIN(city), MAX(city) FROM events", false);
    add(
        "SELECT MIN(city), MAX(city) FROM events WHERE amount > 999999",
        false,
    );
    add(
        "SELECT SUM(amount) AS total, COUNT(*) AS n FROM events WHERE status = 'pending'",
        false,
    );

    // --- GROUP BY ---
    add(
        "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category",
        false,
    );
    add("SELECT category, COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events GROUP BY category ORDER BY category", true);
    add(
        "SELECT city, COUNT(*), SUM(amount) FROM events GROUP BY city",
        false,
    );
    add(
        "SELECT city, COUNT(*) FROM events GROUP BY city ORDER BY city",
        true,
    );
    add(
        "SELECT status, COUNT(*) FROM events GROUP BY status ORDER BY status",
        true,
    );
    add(
        "SELECT category, status, COUNT(*), SUM(amount) FROM events GROUP BY category, status",
        false,
    );
    add("SELECT category, status, COUNT(*) FROM events GROUP BY category, status ORDER BY category, status", true);
    add("SELECT city, category, COUNT(*) FROM events GROUP BY city, category ORDER BY city, category", true);
    add("SELECT category, SUM(amount) AS s FROM events WHERE amount > 300 GROUP BY category ORDER BY s DESC", true);
    add("SELECT category, SUM(amount) AS s FROM events GROUP BY category ORDER BY s ASC, category LIMIT 2", true);
    add(
        "SELECT city, COUNT(*) AS n FROM events GROUP BY city ORDER BY n DESC, city LIMIT 3",
        true,
    );
    add("SELECT category, COUNT(*) FROM events WHERE city = 'Oslo' GROUP BY category ORDER BY category", true);
    add(
        "SELECT category, COUNT(DISTINCT city) FROM events GROUP BY category ORDER BY category",
        true,
    );
    add(
        "SELECT bucket, AVG(amount) FROM events GROUP BY bucket ORDER BY bucket",
        true,
    );
    add(
        "SELECT category, COUNT(*) FROM events WHERE amount > 999999 GROUP BY category",
        false,
    );

    // --- row output, ORDER BY / LIMIT / DISTINCT ---
    add(
        "SELECT id, amount FROM events WHERE category = 1 ORDER BY amount, id",
        true,
    );
    add(
        "SELECT id, city FROM events WHERE amount BETWEEN 800 AND 900 ORDER BY id",
        true,
    );
    add("SELECT * FROM dim ORDER BY k", true);
    add("SELECT id FROM events ORDER BY id DESC LIMIT 5", true);
    add("SELECT id FROM events ORDER BY id LIMIT 5 OFFSET 55", true);
    add(
        "SELECT id, amount FROM events WHERE city = 'Đà Nẵng' ORDER BY amount DESC, id LIMIT 3",
        true,
    );
    add(
        "SELECT DISTINCT category FROM events ORDER BY category",
        true,
    );
    add("SELECT DISTINCT status FROM events", false);
    add("SELECT DISTINCT city, status FROM events", false);
    add(
        "SELECT amount FROM events WHERE status = 'unpaid' ORDER BY amount, id LIMIT 4 OFFSET 2",
        true,
    );
    add(
        "SELECT id AS x, amount AS y FROM events WHERE id IN (3, 1, 2) ORDER BY x",
        true,
    );
    add("SELECT id FROM events ORDER BY 1 DESC LIMIT 3", true);

    // --- joins: events ⋈ dim on category = k ---
    add(
        "SELECT COUNT(*) FROM events JOIN dim ON events.category = dim.k",
        false,
    );
    add(
        "SELECT SUM(events.amount), SUM(dim.bonus) FROM events JOIN dim ON category = k",
        false,
    );
    add(
        "SELECT COUNT(*) FROM events e JOIN dim d ON e.category = d.k WHERE e.amount > 500",
        false,
    );
    add(
        "SELECT COUNT(*) FROM events JOIN dim ON category = k WHERE label = 'gamma'",
        false,
    );
    add("SELECT tier, COUNT(*), SUM(amount) FROM events JOIN dim ON category = k GROUP BY tier ORDER BY tier", true);
    add(
        "SELECT label, COUNT(*) FROM events JOIN dim ON category = k GROUP BY label ORDER BY label",
        true,
    );
    add("SELECT category, SUM(bonus) FROM events JOIN dim ON category = k GROUP BY category ORDER BY category", true);
    add("SELECT e.id, d.label FROM events e JOIN dim d ON e.category = d.k WHERE e.id < 4 ORDER BY e.id", true);
    add(
        "SELECT AVG(bonus), MIN(bonus), MAX(bonus) FROM events JOIN dim ON category = k",
        false,
    );
    add(
        "SELECT COUNT(*) FROM events JOIN dim ON category = k WHERE city = 'Oslo' AND tier = 1",
        false,
    );
    // fan-out join: events ⋈ facts on bucket (duplicates both sides)
    add(
        "SELECT COUNT(*), SUM(score) FROM events JOIN facts ON events.bucket = facts.bucket",
        false,
    );
    add("SELECT events.bucket, COUNT(*), SUM(score) FROM events JOIN facts ON events.bucket = facts.bucket GROUP BY events.bucket ORDER BY events.bucket", true);
    add("SELECT COUNT(*) FROM events JOIN facts ON events.bucket = facts.bucket WHERE amount > 999999", false);

    // --- empty table / empty selections ---
    add("SELECT COUNT(*) FROM empty_t", false);
    add(
        "SELECT SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM empty_t",
        false,
    );
    add("SELECT COUNT(DISTINCT city) FROM empty_t", false);
    add("SELECT id, amount FROM empty_t ORDER BY id", true);
    add("SELECT city, COUNT(*) FROM empty_t GROUP BY city", false);
    add("SELECT COUNT(*) FROM events WHERE city = 'Atlantis'", false);
    add(
        "SELECT AVG(amount) FROM events WHERE city = 'Atlantis'",
        false,
    );
    v
}

#[test]
fn parity_suite_vs_sqlite() {
    let mut db = rulite_db();
    let conn = sqlite_db();
    let suite = positive_suite();
    let mut passed = 0usize;
    for (sql, ordered) in &suite {
        let want = sqlite_rows(&conn, sql);
        let got = rulite_rows(&mut db, sql);
        if *ordered {
            assert_eq!(got, want, "ordered mismatch: {sql}");
        } else {
            assert_eq!(canon(&got), canon(&want), "multiset mismatch: {sql}");
        }
        passed += 1;
    }
    println!(
        "L3 parity suite: {passed}/{} statements exact vs SQLite",
        suite.len()
    );
    assert_eq!(passed, suite.len());
    assert!(
        suite.len() >= 100,
        "suite must cover >= 100 statements, has {}",
        suite.len()
    );
}

#[test]
fn update_delete_script_matches_sqlite() {
    let mut db = rulite_db();
    let conn = sqlite_db();
    let steps = [
        "UPDATE events SET amount = 999 WHERE id = 3",
        "UPDATE events SET category = 0 WHERE city = 'Oslo' AND amount < 300",
        "UPDATE dim SET label = 'zed' WHERE k = 2",
        "DELETE FROM events WHERE amount > 900",
        "DELETE FROM events WHERE city = '' AND status = 'paid'",
        "UPDATE events SET status = 'paid' WHERE status != 'paid' AND category IN (1, 2)",
        "DELETE FROM facts WHERE bucket = 2",
        "DELETE FROM empty_t WHERE id > 0",
    ];
    for step in steps {
        let want = conn.execute(step, []).unwrap();
        match db.execute(step) {
            Ok(ExecResult::Affected(n)) => assert_eq!(n, want, "affected mismatch: {step}"),
            other => panic!("rulite failed on `{step}`: {other:?}"),
        }
        // full-content comparison after every step
        for t in ["events", "dim", "facts", "empty_t"] {
            let q = format!("SELECT * FROM {t}");
            let w = sqlite_rows(&conn, &q);
            let g = rulite_rows(&mut db, &q);
            assert_eq!(
                canon(&g),
                canon(&w),
                "content mismatch after `{step}` on {t}"
            );
        }
    }
}

#[test]
fn insert_variants_match_sqlite() {
    let mut db = SqlDb::new();
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let script = "CREATE TABLE t (a INTEGER, b TEXT);\
        INSERT INTO t VALUES (1, 'x'), (2, 'y');\
        INSERT INTO t (b, a) VALUES ('z', 3);\
        INSERT INTO t VALUES (-4, 'neg'), (5, '');";
    db.execute_script(script).unwrap();
    conn.execute_batch(script).unwrap();
    let w = sqlite_rows(&conn, "SELECT * FROM t ORDER BY a");
    let g = rulite_rows(&mut db, "SELECT * FROM t ORDER BY a");
    assert_eq!(g, w);
}

fn negative_suite() -> Vec<&'static str> {
    vec![
        "SELECT COUNT(*) FROM events WHERE amount > 1 OR category = 2",
        "SELECT COUNT(*) FROM events WHERE city LIKE 'O%'",
        "SELECT COUNT(*) FROM events WHERE amount > (SELECT AVG(amount) FROM events)",
        "SELECT COUNT(*) FROM events, (SELECT 1) x",
        "SELECT COUNT(*) FROM events LEFT JOIN dim ON category = k",
        "SELECT COUNT(*) FROM events CROSS JOIN dim",
        "SELECT COUNT(*) FROM events JOIN dim ON amount > bonus",
        "SELECT COUNT(*) FROM events JOIN dim ON category = k JOIN facts ON bucket = facts.bucket",
        "SELECT category, COUNT(*) FROM events GROUP BY category HAVING COUNT(*) > 1",
        "SELECT COUNT(*) FROM events UNION SELECT COUNT(*) FROM dim",
        "SELECT SUM(amount) OVER () FROM events",
        "SELECT amount + 1 FROM events",
        "SELECT ABS(amount) FROM events",
        "SELECT COUNT(*) FROM events WHERE city IS NULL",
        "SELECT COUNT(*) FROM events WHERE category NOT IN (1, 2)",
        "SELECT CASE WHEN amount > 1 THEN 1 ELSE 0 END FROM events",
        "WITH c AS (SELECT 1) SELECT COUNT(*) FROM events",
        "INSERT INTO events SELECT * FROM dim",
        "CREATE TABLE blob_t (x BLOB)",
        "SELECT COUNT(*) FROM events WHERE NOT category = 1",
        "SELECT SUM(DISTINCT amount) FROM events",
        "DROP TABLE events",
        "SELECT COUNT(*) FROM events WHERE amount BETWEEN 1 AND 2 OR category = 1",
        "SELECT COUNT(*) FROM events GROUP BY category + 1",
    ]
}

#[test]
fn negative_suite_all_unsupported() {
    let mut db = rulite_db();
    let cases = negative_suite();
    let mut passed = 0usize;
    for sql in &cases {
        match db.execute(sql) {
            Err(SqlError::Unsupported(msg)) => {
                assert!(
                    !msg.is_empty(),
                    "UNSUPPORTED must name the construct: {sql}"
                );
                passed += 1;
            }
            other => panic!("expected UNSUPPORTED for `{sql}`, got {other:?}"),
        }
    }
    println!(
        "L3 negative suite: {passed}/{} statements returned UNSUPPORTED",
        cases.len()
    );
    assert_eq!(passed, cases.len());
    assert!(cases.len() >= 10);
}

/// #269: an out-of-range ORDER BY ordinal must be a normal error on
/// every path (grouped, aggregate, plain row) — never a panic, never
/// silently unsorted — with SQLite's out-of-range wording; in-range
/// ordinals keep sorting exactly as SQLite does.
#[test]
fn order_by_ordinal_out_of_range_is_error_not_panic() {
    let mut db = rulite_db();
    let conn = sqlite_db();
    for sql in [
        // Grouped path (panicked before the fix).
        "SELECT category, SUM(amount) FROM events GROUP BY category ORDER BY 99",
        // Aggregate without GROUP BY (same output-row sorter).
        "SELECT COUNT(*), SUM(amount) FROM events ORDER BY 3",
        // Plain row path (silently accepted before the fix).
        "SELECT id, amount FROM events ORDER BY 99",
        // Star projection: width is the expanded column count (6).
        "SELECT * FROM dim ORDER BY 5",
        // Second term out of range.
        "SELECT id, amount FROM events ORDER BY 1, 3",
    ] {
        // SQLite rejects every one of these.
        assert!(
            sqlite_rows_err(&conn, sql),
            "SQLite unexpectedly accepted `{sql}`"
        );
        match db.execute(sql) {
            Err(SqlError::Schema(msg)) => {
                assert!(
                    msg.contains("ORDER BY term out of range"),
                    "rulite error for `{sql}` should mirror SQLite wording, got: {msg}"
                );
            }
            other => panic!("expected Schema error for `{sql}`, got {other:?}"),
        }
    }
    // In-range ordinals still sort, exactly as SQLite.
    for sql in [
        "SELECT category, SUM(amount) AS s FROM events GROUP BY category ORDER BY 2 DESC, 1",
        "SELECT id, amount FROM events ORDER BY 2 DESC, 1 LIMIT 5",
        "SELECT * FROM dim ORDER BY 4",
    ] {
        assert_eq!(
            rulite_rows(&mut db, sql),
            sqlite_rows(&conn, sql),
            "in-range ordinal sort diverged for `{sql}`"
        );
    }
}

fn sqlite_rows_err(conn: &rusqlite::Connection, sql: &str) -> bool {
    conn.prepare(sql)
        .and_then(|mut stmt| stmt.query([]).map(|_| ()))
        .is_err()
        || conn.execute(sql, []).is_err()
}
